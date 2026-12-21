//! Opaque sealed secret handles and host-side redaction for `user_script`.
//! Secret bytes stay exclusively in host memory (`SecretVault`), are zeroized on
//! drop across their full allocation capacity, and are substituted only at the
//! moment of an allowed tool/MCP call.

use crate::schema::ToolResultDetails;
use monty_types::{
    MontyObject, MontyUuid, ObjectRef,
    unstable::{MontyNode, child, node},
};
use serde_json::{Map, Value, json};
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    fmt,
    path::PathBuf,
    sync::atomic::{Ordering, compiler_fence},
};
use tokio_util::sync::CancellationToken;

pub(super) const REDACTED: &str = "[secret]";
const MAX_SECRET_LEN: usize = 64 * 1024;
const MAX_VAULT_TOKENS: usize = 64;
const MAX_VAULT_BYTES: usize = 4 * 1024 * 1024;
const MAX_FORMAT_SECRET_CALLS: usize = 1024;
const MAX_FORMAT_ARGS: usize = 64;
const MAX_FORMAT_PLAIN_BYTES: usize = 32 * 1024;
const MAX_FORMAT_SECRET_SLOTS: usize = 8;
const MAX_EXTRACT_NODES: usize = 4096;
const MAX_EXTRACT_BYTES: usize = 4 * 1024 * 1024;
pub(super) const MAX_FORMAT_ARGS_LIMIT: usize = MAX_FORMAT_ARGS;

/// Sealed Python prelude prepended ONLY to `user_script` runs (never agent `script`).
/// Wraps the host-supplied `__cockpit_user__` namespace so `user.secret()` and
/// `user.format_secret()` return `_CockpitSecret` instances whose Python dunders
/// fail loudly on conversion, printing, comparison, slicing, hashing, or arithmetic.
pub(super) const USER_SCRIPT_PRELUDE: &str = r#"
def _cockpit_build_user(_host):
    def _deny(op):
        raise TypeError(f"secret values cannot be used with {op}; pass the handle directly to a tool or user.format_secret")
    class _CockpitSecret:
        __hash__ = None
        def __init__(self, tok):
            self._t = tok
        def __str__(self): _deny("str()")
        def __repr__(self): _deny("repr()")
        def __format__(self, spec): _deny("format()")
        def __eq__(self, other): _deny("==")
        def __ne__(self, other): _deny("!=")
        def __lt__(self, other): _deny("<")
        def __le__(self, other): _deny("<=")
        def __gt__(self, other): _deny(">")
        def __ge__(self, other): _deny(">=")
        def __bool__(self): _deny("bool()")
        def __len__(self): _deny("len()")
        def __int__(self): _deny("int()")
        def __float__(self): _deny("float()")
        def __index__(self): _deny("index()")
        def __getitem__(self, k): _deny("indexing")
        def __setitem__(self, k, v): _deny("item assignment")
        def __delitem__(self, k): _deny("item deletion")
        def __iter__(self): _deny("iteration")
        def __contains__(self, item): _deny("membership tests")
        def __add__(self, other): _deny("+")
        def __radd__(self, other): _deny("+")
        def __mul__(self, other): _deny("*")
        def __rmul__(self, other): _deny("*")
        def __mod__(self, other): _deny("%")
        def __rmod__(self, other): _deny("%")
    class _CockpitUser:
        def secret(self, prompt):
            return _CockpitSecret(_host.secret(prompt=prompt))
        def text(self, prompt, default=None):
            return _host.text(prompt=prompt, default=default)
        def confirm(self, prompt):
            return _host.confirm(prompt=prompt)
        def choose(self, prompt, options, multiple=False, allow_custom=False):
            return _host.choose(prompt=prompt, options=options, multiple=multiple, allow_custom=allow_custom)
        def format_secret(self, template, *args, **kwargs):
            return _CockpitSecret(_host.format_secret(template=template, args=list(args), kwargs=kwargs))
    return _CockpitUser()
user = _cockpit_build_user(__cockpit_user__)
_cockpit_build_user = None
__cockpit_user__ = None
"#;

pub(super) fn zeroize_string_full(s: &mut String) {
    zeroize_bytes_full(std::mem::take(s).into_bytes());
}

/// Zeroizes `bytes`' whole allocation, then frees it.
pub(super) fn zeroize_bytes_full(mut bytes: Vec<u8>) {
    let cap = bytes.capacity();
    let ptr = bytes.as_mut_ptr();
    // SAFETY: `ptr` points to a valid allocation of `cap` bytes owned by `bytes`.
    unsafe {
        for i in 0..cap {
            std::ptr::write_volatile(ptr.add(i), 0);
        }
    }
    compiler_fence(Ordering::SeqCst);
    bytes.clear();
}

pub(super) fn zeroize_json_value(value: &mut Value) {
    match value {
        Value::String(s) => zeroize_string_full(s),
        Value::Array(items) => {
            for item in items {
                zeroize_json_value(item);
            }
        }
        Value::Object(map) => {
            for v in map.values_mut() {
                zeroize_json_value(v);
            }
        }
        _ => {}
    }
}

/// Zeroized-on-drop secret string whose `Debug`/`Display` never expose its bytes.
pub(super) struct SecretString(String);

impl SecretString {
    pub(super) fn new(value: String) -> Self {
        Self(value)
    }

    pub(super) fn expose(&self) -> &str {
        &self.0
    }
}

impl Drop for SecretString {
    fn drop(&mut self) {
        zeroize_string_full(&mut self.0);
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(REDACTED)
    }
}

impl fmt::Display for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(REDACTED)
    }
}

struct SecretEntry {
    value: SecretString,
    /// Compositional count of raw secret slots folded into this handle (1 for raw secrets).
    secret_slots: usize,
    /// Compositional count of plain-text bytes folded into this handle (0 for raw secrets).
    plain_bytes: usize,
}

/// Host-side secret store for a single `user_script` execution.
#[derive(Default)]
pub(super) struct SecretVault {
    tokens: BTreeMap<MontyUuid, SecretEntry>,
    /// Needles from RAW user secrets ONLY (raw + JSON-escaped forms). Derived
    /// `format_secret` strings are never added to `needles` to prevent needle poisoning.
    needles: Vec<SecretString>,
    /// Raw secrets' forms in quoted remote text (`spans`) only.
    quote_needles: Vec<SecretString>,
    total_bytes: usize,
    format_calls: usize,
    secret_dispatched: bool,
}

impl SecretVault {
    pub(super) fn has_secrets(&self) -> bool {
        !self.tokens.is_empty()
    }

    /// Insert a raw user-entered secret (registers redaction needles).
    pub(super) fn insert_raw(&mut self, value: SecretString) -> Result<MontyUuid, String> {
        let len = value.expose().len();
        if len > MAX_SECRET_LEN {
            return Err("secret value exceeds 64 KiB limit".into());
        }
        if self.tokens.len() >= MAX_VAULT_TOKENS {
            return Err("secret handle limit exceeded for this user_script".into());
        }
        let mut extra = len;
        let encoded_opt = if len > 0 {
            serde_json::to_string(value.expose())
                .ok()
                .and_then(|mut enc| {
                    let inner = enc
                        .strip_prefix('"')
                        .and_then(|s| s.strip_suffix('"'))
                        .filter(|inner| !inner.is_empty() && *inner != value.expose())
                        .map(str::to_owned);
                    zeroize_string_full(&mut enc);
                    inner
                })
        } else {
            None
        };
        if len > 0 {
            extra += len;
        }
        if let Some(enc) = &encoded_opt {
            extra += enc.len();
        }
        // The forms a quote of remote text can show it in (raw and
        // JSON-escaped, each as `provider_error::forms` sees a credential),
        // matched only there (`spans`), never in other output.
        let scrub = |copy: Vec<u8>| zeroize_bytes_full(copy);
        let quoted: Vec<SecretString> = [Some(value.expose()), encoded_opt.as_deref()]
            .into_iter()
            .flatten()
            .filter(|v| !v.is_empty())
            .flat_map(|v| crate::model::provider_error::forms(v, &scrub))
            .map(SecretString::new)
            .collect();
        extra += quoted.iter().map(|q| q.expose().len()).sum::<usize>();
        if self.total_bytes.saturating_add(extra) > MAX_VAULT_BYTES {
            if let Some(mut enc) = encoded_opt {
                zeroize_string_full(&mut enc);
            }
            return Err("secret vault memory budget exceeded for this user_script".into());
        }
        let id = MontyUuid::from_bytes(*uuid::Uuid::new_v4().as_bytes());
        if len > 0 {
            self.add_needle(SecretString::new(value.expose().to_owned()));
            if let Some(enc) = encoded_opt {
                self.add_needle(SecretString::new(enc));
            }
            for form in quoted {
                self.add_quote_needle(form);
            }
        }
        self.total_bytes = self.total_bytes.saturating_add(len);
        self.tokens.insert(
            id,
            SecretEntry {
                value,
                secret_slots: 1,
                plain_bytes: 0,
            },
        );
        Ok(id)
    }

    /// Insert a derived `format_secret` handle (does NOT add attacker-controlled wrapper
    /// text to `needles`, bounds strictly by token count + compositional secret-slot &
    /// plain-byte weights rather than `secret.len()`, and does not perturb `total_bytes`
    /// so subsequent `user.secret()` calls cannot observe secret length).
    fn insert_derived(
        &mut self,
        value: SecretString,
        secret_slots: usize,
        plain_bytes: usize,
    ) -> Result<MontyUuid, String> {
        if self.tokens.len() >= MAX_VAULT_TOKENS {
            return Err("secret handle limit exceeded for this user_script".into());
        }
        let id = MontyUuid::from_bytes(*uuid::Uuid::new_v4().as_bytes());
        self.tokens.insert(
            id,
            SecretEntry {
                value,
                secret_slots,
                plain_bytes,
            },
        );
        Ok(id)
    }

    fn add_quote_needle(&mut self, needle: SecretString) {
        if needle.expose().is_empty()
            || self
                .quote_needles
                .iter()
                .any(|n| n.expose() == needle.expose())
        {
            return;
        }
        self.total_bytes = self.total_bytes.saturating_add(needle.expose().len());
        self.quote_needles.push(needle);
    }

    fn add_needle(&mut self, needle: SecretString) {
        if self.needles.iter().any(|n| n.expose() == needle.expose()) {
            return;
        }
        self.total_bytes = self.total_bytes.saturating_add(needle.expose().len());
        self.needles.push(needle);
        self.needles
            .sort_by_key(|a| std::cmp::Reverse(a.expose().len()));
    }

    pub(super) fn mark_dispatched(&mut self) {
        self.secret_dispatched = true;
    }

    pub(super) fn was_dispatched(&self) -> bool {
        self.secret_dispatched
    }

    pub(super) fn max_needle_len(&self) -> usize {
        self.needles.first().map_or(0, |n| n.expose().len())
    }

    pub(super) fn contains(&self, id: &MontyUuid) -> bool {
        self.tokens.contains_key(id)
    }

    fn get_entry(&self, id: &MontyUuid) -> Option<&SecretEntry> {
        self.tokens.get(id)
    }

    pub(super) fn contains_any_needle(&self, input: &str) -> bool {
        if self.needles.is_empty() || input.is_empty() {
            return false;
        }
        self.needles
            .iter()
            .any(|n| !n.expose().is_empty() && input.contains(n.expose()))
    }

    pub(super) fn value_contains_needle(&self, value: &Value) -> bool {
        if self.needles.is_empty() {
            return false;
        }
        match value {
            Value::String(s) => self.contains_any_needle(s),
            Value::Number(n) => self.contains_any_needle(&n.to_string()),
            Value::Bool(b) => self.contains_any_needle(if *b { "true" } else { "false" }),
            Value::Array(items) => items.iter().any(|item| self.value_contains_needle(item)),
            Value::Object(map) => map
                .iter()
                .any(|(k, v)| self.contains_any_needle(k) || self.value_contains_needle(v)),
            _ => false,
        }
    }

    /// Byte spans of every secret in `input`, text a quote normalized
    /// (`provider_error::quote_with`): matched in the forms it can show.
    pub(crate) fn spans(&self, input: &str) -> Vec<(usize, usize)> {
        let needles = self.quote_needles.iter();
        needles
            .flat_map(|n| crate::model::provider_error::occurrences(input, n.expose()))
            .collect()
    }

    fn merged_spans(&self, input: &str, pre_covered: usize) -> Vec<(usize, usize)> {
        if (self.needles.is_empty() && pre_covered == 0) || input.is_empty() {
            return Vec::new();
        }
        let mut spans: Vec<(usize, usize)> = Vec::new();
        if pre_covered > 0 {
            spans.push((0, pre_covered.min(input.len())));
        }
        for needle in &self.needles {
            let n = needle.expose();
            if n.is_empty() {
                continue;
            }
            let mut offset = 0;
            while let Some(pos) = input[offset..].find(n) {
                let start = offset + pos;
                let end = start + n.len();
                spans.push((start, end));
                let next_char = input[start..].chars().next().map_or(1, char::len_utf8);
                offset = start + next_char;
            }
        }
        if spans.is_empty() {
            return Vec::new();
        }
        spans.sort_by_key(|&(s, e)| (s, std::cmp::Reverse(e)));
        let mut merged: Vec<(usize, usize)> = Vec::with_capacity(spans.len());
        for (s, e) in spans {
            if let Some(last) = merged.last_mut()
                && s <= last.1
            {
                last.1 = last.1.max(e);
            } else {
                merged.push((s, e));
            }
        }
        merged
    }

    /// Interval-merging redaction across all raw secret needles simultaneously.
    /// Overlapping matches (e.g. `s1 = "ABCDEF"`, `s2 = "F12345"` on `"ABCDEF12345"`)
    /// merge into one redacted span instead of leaking trailing bytes.
    pub(super) fn redact_str(&self, input: &str) -> String {
        let merged = self.merged_spans(input, 0);
        if merged.is_empty() {
            return input.to_owned();
        }
        let mut out = String::with_capacity(input.len());
        let mut cursor = 0;
        for (s, e) in merged {
            out.push_str(&input[cursor..s]);
            out.push_str(REDACTED);
            cursor = e;
        }
        out.push_str(&input[cursor..]);
        out
    }

    /// Streaming interval-merging redaction of `input[..safe_limit]` with `pre_covered`
    /// carry state so overlapping chains spanning multiple flushes never leak suffixes
    /// or emit duplicate `[secret]` markers.
    pub(super) fn redact_prefix(
        &self,
        input: &str,
        safe_limit: usize,
        pre_covered: usize,
    ) -> (String, usize, usize) {
        let limit = safe_limit.min(input.len());
        let merged = self.merged_spans(input, pre_covered);
        if merged.is_empty() {
            return (input[..limit].to_owned(), limit, 0);
        }
        let mut out = String::with_capacity(limit);
        let mut cursor = 0;
        for (s, e) in merged {
            if s >= limit {
                break;
            }
            if e > limit {
                if s > 0 {
                    out.push_str(&input[cursor..s]);
                    return (out, s, 0);
                }
                if pre_covered == 0 {
                    out.push_str(REDACTED);
                }
                return (out, limit, e - limit);
            }
            out.push_str(&input[cursor..s]);
            if !(s == 0 && pre_covered > 0) {
                out.push_str(REDACTED);
            }
            cursor = e;
        }
        out.push_str(&input[cursor..limit]);
        (out, limit, 0)
    }

    pub(super) fn redact_value(&self, value: &mut Value) {
        if self.needles.is_empty() {
            return;
        }
        match value {
            Value::String(s) => {
                let next = self.redact_str(s);
                if next != *s {
                    zeroize_string_full(s);
                    *s = next;
                }
            }
            Value::Number(n) => {
                if self.contains_any_needle(&n.to_string()) {
                    *value = Value::String(REDACTED.into());
                }
            }
            Value::Bool(b) => {
                if self.contains_any_needle(if *b { "true" } else { "false" }) {
                    *value = Value::String(REDACTED.into());
                }
            }
            Value::Array(items) => {
                for item in items {
                    self.redact_value(item);
                }
            }
            Value::Object(map) => {
                let old = std::mem::take(map);
                for (mut k, mut v) in old {
                    self.redact_value(&mut v);
                    let rk = self.redact_str(&k);
                    if rk != k {
                        zeroize_string_full(&mut k);
                    }
                    map.insert(rk, v);
                }
            }
            _ => {}
        }
    }

    pub(super) fn redact_details(&self, details: &mut ToolResultDetails) {
        if self.needles.is_empty() {
            return;
        }
        for edit in &mut details.edits {
            edit.path = PathBuf::from(self.redact_str(&edit.path.to_string_lossy()));
            for hunk in &mut edit.hunks {
                let old_next = self.redact_str(&hunk.old_text);
                if old_next != hunk.old_text {
                    zeroize_string_full(&mut hunk.old_text);
                    hunk.old_text = old_next;
                }
                let new_next = self.redact_str(&hunk.new_text);
                if new_next != hunk.new_text {
                    zeroize_string_full(&mut hunk.new_text);
                    hunk.new_text = new_next;
                }
            }
        }
        for note in &mut details.variation_notes {
            let next = self.redact_str(note);
            if next != *note {
                zeroize_string_full(note);
                *note = next;
            }
        }
    }

    /// Safely format a secret string using ONLY simple `{}`, `{0}`, or `{name}`
    /// placeholders (forbidding attribute access, indexing, and format specs).
    /// Borrows vault slices without cloning arguments, enforces arg count and 64 KiB
    /// output caps, and requires the template to actually interpolate a secret handle.
    pub(super) fn format_secret(
        &mut self,
        template: &str,
        pos_args: &[ObjectRef<'_>],
        kw_args: &[(&str, ObjectRef<'_>)],
        cancel: &CancellationToken,
    ) -> Result<MontyUuid, String> {
        if cancel.is_cancelled() {
            return Err("script cancelled".into());
        }
        if self.format_calls >= MAX_FORMAT_SECRET_CALLS {
            return Err("user.format_secret call limit exceeded".into());
        }
        if pos_args.len().saturating_add(kw_args.len()) > MAX_FORMAT_ARGS {
            return Err("user.format_secret argument limit exceeded".into());
        }
        if template.len() > MAX_FORMAT_PLAIN_BYTES {
            return Err("user.format_secret template exceeds 32 KiB".into());
        }
        self.format_calls += 1;
        let (formatted, secret_slots, plain_bytes) = {
            let mut resolved_pos = Vec::with_capacity(pos_args.len());
            for arg in pos_args {
                resolved_pos.push(resolve_format_arg(*arg, self)?);
            }
            let mut resolved_kw = BTreeMap::new();
            for (k, v) in kw_args {
                resolved_kw.insert(*k, resolve_format_arg(*v, self)?);
            }
            render_safe_template(template, &resolved_pos, &resolved_kw)?
        };
        self.insert_derived(formatted, secret_slots, plain_bytes)
    }
}

enum FormatArg<'a> {
    Secret {
        raw: &'a str,
        secret_slots: usize,
        plain_bytes: usize,
    },
    Plain(Cow<'a, str>),
}

impl FormatArg<'_> {
    fn as_str(&self) -> &str {
        match self {
            Self::Secret { raw, .. } => raw,
            Self::Plain(c) => c.as_ref(),
        }
    }
}

fn resolve_format_arg<'a>(
    value: ObjectRef<'a>,
    vault: &'a SecretVault,
) -> Result<FormatArg<'a>, String> {
    if let Some(id) = extract_secret_id(value, vault) {
        let entry = vault
            .get_entry(&id)
            .ok_or_else(|| "unknown secret handle".to_owned())?;
        return Ok(FormatArg::Secret {
            raw: entry.value.expose(),
            secret_slots: entry.secret_slots,
            plain_bytes: entry.plain_bytes,
        });
    }
    if let Some(s) = value.as_str() {
        return Ok(FormatArg::Plain(Cow::Borrowed(s)));
    }
    if let Some(b) = value.as_bool() {
        return Ok(FormatArg::Plain(Cow::Borrowed(if b {
            "True"
        } else {
            "False"
        })));
    }
    if let Some(n) = value.as_int() {
        return Ok(FormatArg::Plain(Cow::Owned(n.to_string())));
    }
    if let Some(f) = value.as_float() {
        if !f.is_finite() {
            return Err("user.format_secret requires finite numbers".into());
        }
        return Ok(FormatArg::Plain(Cow::Owned(f.to_string())));
    }
    Err("user.format_secret values must be a secret handle, str, int, float, or bool".into())
}

fn is_simple_ident(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn push_template_lit<'a>(
    pieces: &mut Vec<&'a str>,
    plain_bytes: &mut usize,
    exact_len: &mut usize,
    slice: &'a str,
) -> Result<(), String> {
    if slice.is_empty() {
        return Ok(());
    }
    *plain_bytes = plain_bytes.saturating_add(slice.len());
    if *plain_bytes > MAX_FORMAT_PLAIN_BYTES {
        return Err("user.format_secret plain text exceeds 32 KiB limit".into());
    }
    *exact_len = exact_len.saturating_add(slice.len());
    pieces.push(slice);
    Ok(())
}

fn push_template_arg<'a>(
    pieces: &mut Vec<&'a str>,
    plain_bytes: &mut usize,
    secret_slots: &mut usize,
    exact_len: &mut usize,
    arg: &'a FormatArg<'a>,
) -> Result<(), String> {
    let s = arg.as_str();
    match arg {
        FormatArg::Secret {
            secret_slots: add_slots,
            plain_bytes: add_plain,
            ..
        } => {
            *secret_slots = secret_slots.saturating_add(*add_slots);
            if *secret_slots > MAX_FORMAT_SECRET_SLOTS {
                return Err("user.format_secret allows at most 8 secret placeholders".into());
            }
            *plain_bytes = plain_bytes.saturating_add(*add_plain);
            if *plain_bytes > MAX_FORMAT_PLAIN_BYTES {
                return Err("user.format_secret plain text exceeds 32 KiB limit".into());
            }
        }
        FormatArg::Plain(_) => {
            *plain_bytes = plain_bytes.saturating_add(s.len());
            if *plain_bytes > MAX_FORMAT_PLAIN_BYTES {
                return Err("user.format_secret plain text exceeds 32 KiB limit".into());
            }
        }
    }
    *exact_len = exact_len.saturating_add(s.len());
    pieces.push(s);
    Ok(())
}

fn render_safe_template<'a>(
    template: &'a str,
    pos: &'a [FormatArg<'a>],
    kw: &'a BTreeMap<&'a str, FormatArg<'a>>,
) -> Result<(SecretString, usize, usize), String> {
    // Pass 1: parse into borrowed slices and validate plain-text byte budget (<= 32 KiB)
    // and secret slot count (1..=8) independently of secret lengths (no length oracle!),
    // then allocate exact capacity once (zero reallocations, zero wasted slab capacity).
    let mut pieces: Vec<&'a str> = Vec::new();
    let mut plain_bytes: usize = 0;
    let mut secret_slots: usize = 0;
    let mut exact_len: usize = 0;
    let mut auto_idx: usize = 0;
    let mut used_auto = false;
    let mut used_manual = false;
    let bytes = template.as_bytes();
    let mut i = 0;
    let mut lit_start = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'{' => {
                push_template_lit(
                    &mut pieces,
                    &mut plain_bytes,
                    &mut exact_len,
                    &template[lit_start..i],
                )?;
                if i + 1 < bytes.len() && bytes[i + 1] == b'{' {
                    push_template_lit(&mut pieces, &mut plain_bytes, &mut exact_len, "{")?;
                    i += 2;
                    lit_start = i;
                    continue;
                }
                let start = i + 1;
                let Some(rel_end) = template[start..].find('}') else {
                    return Err("unmatched '{' in user.format_secret template".into());
                };
                let field = &template[start..start + rel_end];
                i = start + rel_end + 1;
                lit_start = i;
                if field.is_empty() {
                    if used_manual {
                        return Err("cannot mix automatic {} and explicit {0} placeholders".into());
                    }
                    used_auto = true;
                    let val = pos.get(auto_idx).ok_or_else(|| {
                        "positional placeholder index out of range in user.format_secret".to_owned()
                    })?;
                    auto_idx += 1;
                    push_template_arg(
                        &mut pieces,
                        &mut plain_bytes,
                        &mut secret_slots,
                        &mut exact_len,
                        val,
                    )?;
                } else if field.chars().all(|ch| ch.is_ascii_digit()) {
                    if used_auto {
                        return Err("cannot mix automatic {} and explicit {0} placeholders".into());
                    }
                    used_manual = true;
                    let idx: usize = field.parse().map_err(|_| {
                        "invalid placeholder index in user.format_secret".to_owned()
                    })?;
                    let val = pos.get(idx).ok_or_else(|| {
                        "positional placeholder index out of range in user.format_secret".to_owned()
                    })?;
                    push_template_arg(
                        &mut pieces,
                        &mut plain_bytes,
                        &mut secret_slots,
                        &mut exact_len,
                        val,
                    )?;
                } else if is_simple_ident(field) {
                    // Static error message: never echo caller-controlled field names.
                    let val = kw.get(field).ok_or_else(|| {
                        "missing keyword argument in user.format_secret".to_owned()
                    })?;
                    push_template_arg(
                        &mut pieces,
                        &mut plain_bytes,
                        &mut secret_slots,
                        &mut exact_len,
                        val,
                    )?;
                } else {
                    return Err("user.format_secret only supports simple {}, {0}, or {name} placeholders; attribute access, indexing, and format specs are forbidden".into());
                }
            }
            b'}' => {
                push_template_lit(
                    &mut pieces,
                    &mut plain_bytes,
                    &mut exact_len,
                    &template[lit_start..i],
                )?;
                if i + 1 < bytes.len() && bytes[i + 1] == b'}' {
                    push_template_lit(&mut pieces, &mut plain_bytes, &mut exact_len, "}")?;
                    i += 2;
                    lit_start = i;
                } else {
                    return Err("unmatched '}' in user.format_secret template".into());
                }
            }
            _ => {
                i += 1;
            }
        }
    }
    push_template_lit(
        &mut pieces,
        &mut plain_bytes,
        &mut exact_len,
        &template[lit_start..],
    )?;
    if secret_slots == 0 {
        return Err("user.format_secret template must reference at least one secret handle".into());
    }
    let mut out = SecretString::new(String::with_capacity(exact_len));
    for piece in pieces {
        out.0.push_str(piece);
    }
    Ok((out, secret_slots, plain_bytes))
}

/// Create an opaque attribute-less host class instance representing a secret handle.
/// Each token uses a unique `class_type` UUID so even bare tokens never compare equal
/// across secrets and carry zero secret bytes inside the Monty VM heap.
pub(super) fn make_secret_token(id: MontyUuid) -> MontyObject {
    let class = MontyObject::class_type(
        "SecretToken",
        MontyUuid::from_bytes(*uuid::Uuid::new_v4().as_bytes()),
        true,
        false,
        [],
    );
    MontyObject::class_instance(class, id, [])
}

/// Identify whether `value` is a secret handle (either `_CockpitSecret` wrapping a
/// vault token in `_t`, or a bare `SecretToken` host class instance).
pub(super) fn extract_secret_id(value: ObjectRef<'_>, vault: &SecretVault) -> Option<MontyUuid> {
    let MontyNode::ClassInstance {
        instance_id, attrs, ..
    } = node(value)
    else {
        return None;
    };
    if vault.contains(instance_id) {
        return Some(*instance_id);
    }
    for (k_id, v_id) in attrs {
        if child(value, *k_id).as_str() == Some("_t") {
            let inner = child(value, *v_id);
            if let MontyNode::ClassInstance {
                instance_id: inner_id,
                ..
            } = node(inner)
                && vault.contains(inner_id)
            {
                return Some(*inner_id);
            }
        }
    }
    None
}

/// Both the redacted JSON view (safe for logs/events) and the resolved JSON view
/// (used strictly at tool/MCP invocation time, zeroized on drop when `has_secret`).
pub(super) struct DualValue {
    pub(super) redacted: Value,
    pub(super) resolved: Value,
    pub(super) has_secret: bool,
    pub(super) secret_keys: BTreeSet<String>,
}

impl Drop for DualValue {
    fn drop(&mut self) {
        if self.has_secret {
            zeroize_json_value(&mut self.resolved);
        }
    }
}

/// RAII guard for a `serde_json::Value` being assembled during extraction so any
/// early error still zeroizes resolved secret strings already inserted.
pub(super) struct ZeroizingValueGuard {
    pub(super) value: Value,
    pub(super) has_secret: bool,
}

impl ZeroizingValueGuard {
    pub(super) fn new_object() -> Self {
        Self {
            value: Value::Object(Map::new()),
            has_secret: false,
        }
    }

    pub(super) fn new_array(cap: usize) -> Self {
        Self {
            value: Value::Array(Vec::with_capacity(cap)),
            has_secret: false,
        }
    }

    pub(super) fn take_inner(&mut self) -> Value {
        self.has_secret = false;
        std::mem::take(&mut self.value)
    }
}

impl Drop for ZeroizingValueGuard {
    fn drop(&mut self) {
        if self.has_secret {
            zeroize_json_value(&mut self.value);
        }
    }
}

pub(super) struct ExtractBudget {
    nodes: usize,
    bytes: usize,
}

impl ExtractBudget {
    pub(super) fn new() -> Self {
        Self {
            nodes: MAX_EXTRACT_NODES,
            bytes: MAX_EXTRACT_BYTES,
        }
    }

    fn remaining_nodes(&self) -> usize {
        self.nodes
    }

    fn charge(&mut self, bytes: usize) -> Result<(), String> {
        if self.nodes == 0 {
            return Err("argument structure exceeds node limit".into());
        }
        self.nodes -= 1;
        if bytes > self.bytes {
            return Err("argument size exceeds memory budget".into());
        }
        self.bytes -= bytes;
        Ok(())
    }
}

pub(super) fn extract_dual_value(
    value: ObjectRef<'_>,
    vault: &SecretVault,
    depth: usize,
    budget: &mut ExtractBudget,
    cancel: &CancellationToken,
) -> Result<DualValue, String> {
    if cancel.is_cancelled() {
        return Err("script cancelled".into());
    }
    if depth > 64 {
        return Err("value is cyclic or exceeds 64 nesting levels".into());
    }
    if let Some(id) = extract_secret_id(value, vault) {
        let entry = vault
            .get_entry(&id)
            .ok_or_else(|| "unknown secret handle".to_owned())?;
        // Charge secret-length-independent compositional worst-case weight so
        // MAX_EXTRACT_BYTES never leaks `len(secret)` via failed vs completed status.
        let weight = entry
            .plain_bytes
            .saturating_add(entry.secret_slots.saturating_mul(MAX_SECRET_LEN));
        budget.charge(weight)?;
        return Ok(DualValue {
            redacted: Value::String(REDACTED.into()),
            resolved: Value::String(entry.value.expose().to_owned()),
            has_secret: true,
            secret_keys: BTreeSet::new(),
        });
    }
    if value.type_name() == "NoneType" {
        budget.charge(0)?;
        return Ok(DualValue {
            redacted: Value::Null,
            resolved: Value::Null,
            has_secret: false,
            secret_keys: BTreeSet::new(),
        });
    }
    if let Some(b) = value.as_bool() {
        budget.charge(1)?;
        return Ok(DualValue {
            redacted: json!(b),
            resolved: json!(b),
            has_secret: false,
            secret_keys: BTreeSet::new(),
        });
    }
    if let Some(i) = value.as_int() {
        budget.charge(8)?;
        return Ok(DualValue {
            redacted: json!(i),
            resolved: json!(i),
            has_secret: false,
            secret_keys: BTreeSet::new(),
        });
    }
    if let Some(f) = value.as_float() {
        if !f.is_finite() {
            return Err("non-finite float cannot be passed to a tool".into());
        }
        budget.charge(8)?;
        return Ok(DualValue {
            redacted: json!(f),
            resolved: json!(f),
            has_secret: false,
            secret_keys: BTreeSet::new(),
        });
    }
    if let Some(s) = value.as_str() {
        budget.charge(s.len())?;
        // Do NOT run content-dependent `vault.redact_str` on ordinary caller-supplied
        // strings here (prevents secret-comparison oracle); output/recording boundaries
        // handle whole-value suppression separately.
        return Ok(DualValue {
            redacted: Value::String(s.to_owned()),
            resolved: Value::String(s.to_owned()),
            has_secret: false,
            secret_keys: BTreeSet::new(),
        });
    }
    // Traverse borrowed `MontyNode` collection IDs directly and enforce `remaining_nodes()`
    // BEFORE allocating any `Vec`/`Map` (avoids eager `Vec<ObjectRef>` allocation in `items()`/`pairs()`).
    match node(value) {
        MontyNode::Dict(pairs) => {
            budget.charge(0)?;
            if pairs.len() > budget.remaining_nodes() {
                return Err("argument structure exceeds node limit".into());
            }
            let mut redacted = Map::new();
            let mut resolved_guard = ZeroizingValueGuard::new_object();
            let mut secret_keys = BTreeSet::new();
            for (k_id, v_id) in pairs {
                let k = child(value, *k_id);
                let v = child(value, *v_id);
                if extract_secret_id(k, vault).is_some() {
                    return Err("secret handles cannot be used as dict keys".into());
                }
                let key = k
                    .as_str()
                    .ok_or_else(|| "dict keys passed to tools must be strings".to_owned())?;
                budget.charge(key.len())?;
                let mut child_val = extract_dual_value(v, vault, depth + 1, budget, cancel)?;
                if child_val.has_secret {
                    resolved_guard.has_secret = true;
                    secret_keys.insert(key.to_owned());
                }
                redacted.insert(key.to_owned(), std::mem::take(&mut child_val.redacted));
                resolved_guard
                    .value
                    .as_object_mut()
                    .unwrap()
                    .insert(key.to_owned(), std::mem::take(&mut child_val.resolved));
                child_val.has_secret = false;
            }
            let has_secret = resolved_guard.has_secret;
            return Ok(DualValue {
                redacted: Value::Object(redacted),
                resolved: resolved_guard.take_inner(),
                has_secret,
                secret_keys,
            });
        }
        MontyNode::List(ids)
        | MontyNode::Tuple(ids)
        | MontyNode::Set(ids)
        | MontyNode::FrozenSet(ids)
        | MontyNode::NamedTuple { values: ids, .. } => {
            budget.charge(0)?;
            if ids.len() > budget.remaining_nodes() {
                return Err("argument structure exceeds node limit".into());
            }
            let mut redacted = Vec::with_capacity(ids.len());
            let mut resolved_guard = ZeroizingValueGuard::new_array(ids.len());
            for id in ids {
                let mut child_val =
                    extract_dual_value(child(value, *id), vault, depth + 1, budget, cancel)?;
                resolved_guard.has_secret |= child_val.has_secret;
                redacted.push(std::mem::take(&mut child_val.redacted));
                resolved_guard
                    .value
                    .as_array_mut()
                    .unwrap()
                    .push(std::mem::take(&mut child_val.resolved));
                child_val.has_secret = false;
            }
            let has_secret = resolved_guard.has_secret;
            return Ok(DualValue {
                redacted: Value::Array(redacted),
                resolved: resolved_guard.take_inner(),
                has_secret,
                secret_keys: BTreeSet::new(),
            });
        }
        _ => {}
    }
    Err("value of unsupported type cannot be passed to a tool".into())
}

/// Reject any value containing a secret handle anywhere inside its object graph
/// (including custom class attributes, tuples, sets, lists, and dicts), bounded by
/// `ExtractBudget` and cancellation so exponential shared DAGs cannot stall the host.
pub(super) fn reject_if_secret(
    value: ObjectRef<'_>,
    vault: &SecretVault,
    depth: usize,
    budget: &mut ExtractBudget,
    cancel: &CancellationToken,
) -> Result<(), String> {
    if cancel.is_cancelled() {
        return Err("script cancelled".into());
    }
    if depth > 64 {
        return Err("value is cyclic or exceeds 64 nesting levels".into());
    }
    budget.charge(0)?;
    if extract_secret_id(value, vault).is_some() {
        return Err("secret handles cannot be stored, returned, or used here".into());
    }
    match node(value) {
        MontyNode::List(ids)
        | MontyNode::Tuple(ids)
        | MontyNode::Set(ids)
        | MontyNode::FrozenSet(ids)
        | MontyNode::NamedTuple { values: ids, .. } => {
            if ids.len() > budget.remaining_nodes() {
                return Err("argument structure exceeds node limit".into());
            }
            for id in ids {
                reject_if_secret(child(value, *id), vault, depth + 1, budget, cancel)?;
            }
        }
        MontyNode::Dict(pairs) => {
            if pairs.len() > budget.remaining_nodes() {
                return Err("argument structure exceeds node limit".into());
            }
            for (k, v) in pairs {
                reject_if_secret(child(value, *k), vault, depth + 1, budget, cancel)?;
                reject_if_secret(child(value, *v), vault, depth + 1, budget, cancel)?;
            }
        }
        MontyNode::ClassInstance { attrs, .. } => {
            if attrs.len() > budget.remaining_nodes() {
                return Err("argument structure exceeds node limit".into());
            }
            for (k, v) in attrs {
                reject_if_secret(child(value, *k), vault, depth + 1, budget, cancel)?;
                reject_if_secret(child(value, *v), vault, depth + 1, budget, cancel)?;
            }
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod quote_tests {
    use super::*;
    use crate::model::provider_error::{Credentials, quote_with};
    use std::sync::{Arc, Mutex};

    /// The redactor a user script gives MCP, as `user_terminal::script` makes it.
    fn redactor(vault: &Arc<Mutex<SecretVault>>) -> crate::tools::SecretRedactor {
        let (rv, sv) = (vault.clone(), vault.clone());
        crate::tools::SecretRedactor::new(
            Arc::new(move |text: &str| rv.lock().unwrap().redact_str(text)),
            Arc::new(|text: &str, _, _| (text.to_owned(), 0, 0)),
            Arc::new(|| 0),
            REDACTED,
            Arc::new(move |text: &str| sv.lock().unwrap().spans(text)),
        )
    }

    /// A script secret is redacted from a quoted remote error in every form
    /// a quote can show it (as sent, JSON-escaped, URL-encoded once), even
    /// holding controls, invisible characters, runs of spaces, backslashes
    /// or a literal escape, with a credential overlapping it, and before the
    /// cap can cut it; ordinary script output is not matched in those forms.
    #[test]
    fn a_script_secret_is_redacted_in_every_form_a_quote_can_show() {
        use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
        for secret in [
            "vault\u{0}secret\u{200b}-0042  end",
            "va\\ult%41\"q-0042 end",
        ] {
            let vault = Arc::new(Mutex::new(SecretVault::default()));
            vault
                .lock()
                .unwrap()
                .insert_raw(SecretString::new(secret.into()))
                .unwrap();
            vault.lock().unwrap().mark_dispatched();
            let redactor = redactor(&vault);
            let credentials = Credentials::default().with(&["0042 end-cred-77".into()]);
            let json = serde_json::to_string(secret).unwrap();
            let json = json.trim_matches('"');
            let pad = "x".repeat(190);
            for echoed in [
                secret.to_owned(),
                json.to_owned(),
                utf8_percent_encode(secret, NON_ALPHANUMERIC).to_string(),
            ] {
                for text in [
                    format!("bad {echoed}-cred-77 tail"),
                    format!("{pad} {echoed} tail"),
                ] {
                    let line = quote_with(&text, &credentials, Some(&redactor)).unwrap();
                    assert!(
                        !line.contains("ult") && !line.contains("0042") && !line.contains("cred"),
                        "{secret:?} as {echoed:?}: {line}"
                    );
                }
                // The vault's own marker, as its redaction elsewhere shows it.
                let line = quote_with(&format!("bad {echoed} tail"), &credentials, Some(&redactor));
                assert_eq!(line.as_deref(), Some("bad [secret] tail"), "{echoed:?}");
            }
            // Only quotes match the decoded forms.
            let decoded = crate::model::provider_error::normalize(secret);
            if decoded != secret {
                assert_eq!(vault.lock().unwrap().redact_str(&decoded), decoded);
            }
        }
    }
}
