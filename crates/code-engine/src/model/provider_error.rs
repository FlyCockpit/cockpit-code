//! What a provider's error response means, and what of it a message may say.
use crate::schema::{EngineError, ErrorKind};
use serde_json::Value;

pub(crate) fn is_provider_error(value: &Value) -> bool {
    value.get("error").is_some_and(|error| !error.is_null()) || value["type"] == "error"
}

/// Longest remote text a message quotes.
const REASON_CHARS: usize = 200;
/// Longest remote text quoted at all (`quote_with`).
pub(crate) const QUOTE_BYTES: usize = 64 * 1024;

/// Headers that cannot carry a credential; any other a request sends can.
const PLAIN_HEADERS: [&str; 7] = [
    "accept",
    "accept-encoding",
    "anthropic-version",
    "content-length",
    "content-type",
    "host",
    "user-agent",
];

/// What authenticated a request as it was actually sent, which a provider's
/// error must not repeat: header values (including a login's bearer token and
/// the Basic header reqwest makes of URL user info) and URL query values.
/// Values under 8 bytes stay, so ordinary words stay readable.
#[derive(Default)]
pub(crate) struct Credentials(Vec<String>);

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Credentials({} redacted)", self.0.len())
    }
}

impl Credentials {
    /// `rejected`: a login token the server refused before this request.
    pub(crate) fn sent(request: &reqwest::Request, rejected: Option<&str>) -> Self {
        let headers = request.headers().iter();
        let headers = headers.filter(|(name, _)| !PLAIN_HEADERS.contains(&name.as_str()));
        let mut values: Vec<String> = vec![];
        // From bytes: a header value may hold UTF-8, which `to_str` refuses.
        let headers = headers.map(|(_, v)| String::from_utf8_lossy(v.as_bytes()).into_owned());
        // reqwest adds the proxy's own as it sends, as `Proxy-Authorization`.
        let proxy = crate::http_client::proxy_credentials(request.url());
        for value in headers.chain(proxy) {
            push_header_value(&mut values, &value);
        }
        values.extend(rejected.map(str::to_owned));
        push_url(&mut values, request.url());
        Self::of(values)
    }
    /// Credentials a configured provider may carry in its secrets, headers,
    /// connection URL, or command environment.
    pub(crate) fn for_provider(provider: &code_config::Provider) -> Self {
        let mut values: Vec<String> = provider.connection_secrets().to_vec();
        for (name, value) in provider.connection_headers() {
            if !PLAIN_HEADERS.contains(&name.to_ascii_lowercase().as_str()) {
                push_header_value(&mut values, value);
            }
        }
        if let Some(url) = provider
            .connection_url()
            .and_then(|u| url::Url::parse(u).ok())
        {
            push_url(&mut values, &url);
        }
        if let Some(env) = provider.command_env() {
            values.extend(env.values().cloned());
        }
        Self::of(values)
    }
    /// These and `configured`: values the configuration expanded into the
    /// connection from credential-named variables, wherever they were put.
    pub(crate) fn with(self, configured: &[String]) -> Self {
        Self::sorted(self.0.into_iter().chain(Self::forms(configured)).collect())
    }
    /// These and `other`'s.
    pub(crate) fn and(self, other: Self) -> Self {
        Self::sorted(self.0.into_iter().chain(other.0).collect())
    }
    fn of(values: Vec<String>) -> Self {
        Self::sorted(Self::forms(&values).collect())
    }
    /// Each value of at least 8 bytes (shorter ones stay, so ordinary words
    /// stay readable) in every form a quote can show it in (`forms`).
    fn forms(values: &[String]) -> impl Iterator<Item = String> + '_ {
        let values = values.iter().filter(|v| v.len() >= 8);
        values.flat_map(|v| forms(v, &drop))
    }
    fn sorted(mut values: Vec<String>) -> Self {
        values.retain(|v| !v.is_empty());
        values.sort_unstable();
        values.dedup();
        Self(values)
    }
    /// Where in `text` a credential is (`occurrences`).
    fn spans(&self, text: &str) -> Vec<(usize, usize)> {
        self.0.iter().flat_map(|c| occurrences(text, c)).collect()
    }
}

fn push_header_value(values: &mut Vec<String>, value: &str) {
    use base64::{Engine, engine::general_purpose::STANDARD};
    values.push(value.to_owned());
    values.extend(value.split_whitespace().map(str::to_owned));
    // Basic is `user:password`, the password free to hold colons;
    // schemes are case-insensitive.
    let basic = value
        .split_once(' ')
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("basic"));
    let basic = basic.and_then(|(_, b)| STANDARD.decode(b.trim()).ok());
    if let Some(pair) = basic.and_then(|b| String::from_utf8(b).ok()) {
        if let Some((user, password)) = pair.split_once(':') {
            values.extend([user, password].map(str::to_owned));
        }
        values.push(pair);
    }
}

fn push_url(values: &mut Vec<String>, url: &url::Url) {
    values.extend([url.username(), url.password().unwrap_or("")].map(str::to_owned));
    values.extend(url.query_pairs().map(|(_, v)| v.into_owned()));
    // As sent, too: a server can quote the URL it was asked for.
    let raw = url.query().into_iter().flat_map(|q| q.split('&'));
    values.extend(
        raw.filter_map(|p| p.split_once('='))
            .map(|(_, v)| v.to_owned()),
    );
}

/// Every occurrence of `needle` in `text`, overlapping ones too, as byte
/// spans; overlapping occurrences come back merged, so a periodic needle in
/// a long text costs one span per run.
pub(crate) fn occurrences(text: &str, needle: &str) -> Vec<(usize, usize)> {
    let mut spans: Vec<(usize, usize)> = vec![];
    if needle.is_empty() {
        return spans;
    }
    let mut from = 0;
    while let Some(at) = text[from..].find(needle) {
        let (start, end) = (from + at, from + at + needle.len());
        match spans.last_mut() {
            Some(last) if start <= last.1 => last.1 = end,
            _ => spans.push((start, end)),
        }
        from = start + text[start..].chars().next().map_or(1, char::len_utf8);
    }
    spans
}

/// The forms a quote can show `value` in: as sent, and with the quote's one
/// URL decode applied, each with invisible formatting removed, controls
/// made spaces and on one line (`normalize`). A service that re-encodes it
/// any other way (hex, base64, some of its escapes but not others) is not
/// matched: it holds the value already. Every intermediate buffer is
/// allocated at its final size and handed to `scrub` (a script secret's
/// are zeroized), so none is released holding the value.
pub(crate) fn forms(value: &str, scrub: &dyn Fn(Vec<u8>)) -> [String; 2] {
    let seen = visible(value);
    let as_sent = one_line(&seen);
    scrub(seen.into_bytes());
    // Decoding never lengthens the text; invalid UTF-8 is replaced as
    // `String::from_utf8_lossy` would, into a buffer of its own.
    let mut bytes = Vec::with_capacity(value.len());
    bytes.extend(percent_encoding::percent_decode_str(value));
    let decoded = match String::from_utf8(bytes) {
        Ok(decoded) => decoded,
        Err(invalid) => {
            let bytes = invalid.into_bytes();
            let mut decoded = String::with_capacity(bytes.len() * 3);
            for chunk in bytes.utf8_chunks() {
                decoded.push_str(chunk.valid());
                if !chunk.invalid().is_empty() {
                    decoded.push(char::REPLACEMENT_CHARACTER);
                }
            }
            scrub(bytes);
            decoded
        }
    };
    let seen = visible(&decoded);
    scrub(decoded.into_bytes());
    let decoded = one_line(&seen);
    scrub(seen.into_bytes());
    [as_sent, decoded]
}

/// `text` with every byte of every span (from any matcher, on this very
/// text) replaced: overlapping and adjacent spans merge into one marker, a
/// script secret's (`secret`) if any of them is one, so no replacement can
/// leave part of another match.
fn redact(
    text: &str,
    credentials: Vec<(usize, usize)>,
    secrets: Vec<(usize, usize)>,
    secret: &str,
) -> String {
    let mut spans: Vec<_> = (credentials.into_iter().map(|(s, e)| (s, e, false)))
        .chain(secrets.into_iter().map(|(s, e)| (s, e, true)))
        .collect();
    spans.sort_unstable();
    let mut merged: Vec<(usize, usize, bool)> = vec![];
    for (start, end, is_secret) in spans {
        match merged.last_mut() {
            Some(last) if start <= last.1 => {
                last.1 = last.1.max(end);
                last.2 |= is_secret;
            }
            _ => merged.push((start, end, is_secret)),
        }
    }
    let (mut out, mut cursor) = (String::with_capacity(text.len()), 0);
    for (start, end, is_secret) in merged {
        out.push_str(&text[cursor..start]);
        out.push_str(if is_secret { secret } else { "[redacted]" });
        cursor = end;
    }
    out.push_str(&text[cursor..]);
    out
}

/// The one form remote text is matched and quoted in: `canonical`, on one
/// line. Secrets are matched in this form too (`Credentials::forms`, the
/// script vault's needles), so a match never depends on how it was encoded.
pub(crate) fn normalize(text: &str) -> String {
    one_line(&canonical(text))
}

/// Built in place, never longer than `text`: no growth leaves a copy behind.
fn one_line(text: &str) -> String {
    let mut line = String::with_capacity(text.len());
    for word in text.split_whitespace() {
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
    }
    line
}

/// The form messages are compared with credentials in: URL escapes decoded
/// once (`%5E`, `%5e`), then `visible`. A credential is held both in this
/// form and in its `visible` one, so a quote of it matches whether the
/// provider gave it as sent or URL-encoded, even when it holds a literal `%xx`.
fn canonical(text: &str) -> String {
    visible(&percent_encoding::percent_decode_str(text).decode_utf8_lossy())
}

/// `text` with invisible formatting characters (Unicode Cf), which reorder
/// or hide text or split a credential, removed, and control characters (Cc),
/// which break lines, made spaces.
/// Built in place, never longer than `text` (a control is at least one
/// byte): no growth leaves a copy behind.
fn visible(text: &str) -> String {
    use unicode_general_category::{GeneralCategory, get_general_category};
    let mut seen = String::with_capacity(text.len());
    for c in text.chars() {
        match get_general_category(c) {
            GeneralCategory::Control => seen.push(' '),
            GeneralCategory::Format => {}
            _ => seen.push(c),
        }
    }
    seen
}

/// The provider's own reason for rejecting a request, as one bounded line
/// (`quote`) of its error message field.
pub(crate) fn reason(value: &Value, credentials: &Credentials) -> Option<String> {
    quote(error_message(value)?, credentials)
}

/// The one field of an error body a message may quote. Never the raw body:
/// servers echo the request in bodies, and can quote parts of it in the
/// message too, hence `quote`'s cap.
pub(crate) fn error_message(value: &Value) -> Option<&str> {
    let error = &value["error"];
    [
        &error["message"],
        error,
        &value["message"],
        &value["detail"],
    ]
    .into_iter()
    .find_map(Value::as_str)
}

/// The one form in which text a remote service sent may reach the model or
/// the user: canonical, every credential the request sent redacted, one line
/// of at most `REASON_CHARS` characters, `None` when nothing is left.
/// Credentials are redacted before the cap can split one. A service that
/// re-encodes a credential some other way (hex, base64) is not matched: it
/// holds the credential already, and is quoted at most one bounded field.
pub(crate) fn quote(text: &str, credentials: &Credentials) -> Option<String> {
    quote_with(text, credentials, None)
}

/// `quote`, with a script's `secrets` also redacted before the cap, in the
/// same single pass over the normalized text as the credentials (the vault
/// matches its secrets' normalized forms too), so no replacement can leave
/// part of another match.
pub(crate) fn quote_with(
    text: &str,
    credentials: &Credentials,
    secrets: Option<&crate::tools::SecretRedactor>,
) -> Option<String> {
    // Longer text is not quoted at all: matching stays cheap, and nothing
    // is cut before it is redacted.
    if text.len() > QUOTE_BYTES {
        return None;
    }
    let line = normalize(text);
    let found = secrets.map(|s| s.spans(&line)).unwrap_or_default();
    let marker = secrets.map_or("[redacted]", |s| s.marker());
    let line = redact(&line, credentials.spans(&line), found, marker);
    if line.is_empty() {
        return None;
    }
    if line.chars().count() <= REASON_CHARS {
        return Some(line);
    }
    let mut cut: String = line.chars().take(REASON_CHARS - 1).collect();
    cut.push('…');
    Some(cut)
}

/// vLLM's limit, from "This model's maximum context length is 4096 tokens".
fn vllm_limit(lower: &str) -> Option<u64> {
    lower
        .match_indices("maximum context length")
        .find_map(|(at, _)| {
            let rest = &lower[at + "maximum context length".len()..];
            let digits = rest.trim_start_matches(|c: char| !c.is_ascii_digit());
            let end = digits
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(digits.len());
            if end == 0 {
                return None;
            }
            digits[..end].parse::<u64>().ok().filter(|n| *n > 1)
        })
}

pub(super) fn classify(status: u16, body: &str, credentials: &Credentials) -> EngineError {
    let lower = body.to_ascii_lowercase();
    let value = serde_json::from_str::<Value>(body).ok();
    let usage_limited = status == 402
        || [
            "insufficient_quota",
            "insufficient credits",
            "credit balance",
            "usage_limit",
            "usage limit",
            "quota exceeded",
        ]
        .iter()
        .any(|s| lower.contains(s));
    // A provider that names a context ceiling is talking about the context,
    // whatever its wording and error type say; the field's value 1 means
    // unknown (wsmp: `error.details.effectiveContextCeilingTokens`).
    let ceiling = value
        .as_ref()
        .and_then(|value| value["error"]["details"]["effectiveContextCeilingTokens"].as_u64())
        .filter(|n| *n > 1);
    let context_words = lower.contains("context_length")
        || lower.contains("context length")
        || lower.contains("context window")
        || lower.contains("context too long")
        || lower.contains("exceed_context_size_error")
        || lower.contains("too many tokens")
        || lower.contains("prompt is too long");
    let kind = if status == 413 {
        ErrorKind::ContextOverflow
    } else if lower.contains("authentication_error") || lower.contains("invalid_api_key") {
        ErrorKind::Auth
    } else if usage_limited {
        ErrorKind::Billing
    } else if lower.contains("overloaded") || lower.contains("overload_error") {
        ErrorKind::Unavailable
    } else if lower.contains("rate_limit_error") {
        ErrorKind::RateLimit
    } else if ceiling.is_some() || context_words {
        // Checked before `invalid_request_error`: vLLM and OpenAI send a
        // too-long request as an invalid_request_error, and llama.cpp's
        // `exceed_context_size_error` is its own type.
        ErrorKind::ContextOverflow
    } else if lower.contains("invalid_request_error") && !lower.contains("context") {
        ErrorKind::BadRequest
    } else {
        match status {
            401 | 403 => ErrorKind::Auth,
            429 => ErrorKind::RateLimit,
            408 | 500..=599 => ErrorKind::Unavailable,
            _ => ErrorKind::BadRequest,
        }
    };
    let context_limit = if matches!(kind, ErrorKind::ContextOverflow) {
        ceiling.or_else(|| vllm_limit(&lower))
    } else {
        None
    };
    EngineError {
        kind,
        message: format!(
            "provider HTTP {status}: {}",
            match kind {
                ErrorKind::Auth => "authentication failed".into(),
                ErrorKind::Billing => "billing or usage limit reached".into(),
                ErrorKind::Network => "network unavailable".into(),
                ErrorKind::RateLimit => "rate limited".into(),
                ErrorKind::ContextOverflow if status == 413 => "request too large".into(),
                ErrorKind::ContextOverflow =>
                    "context limit reached; compact or start a new session".into(),
                ErrorKind::BadRequest => match serde_json::from_str::<Value>(body)
                    .ok()
                    .and_then(|value| reason(&value, credentials))
                {
                    Some(reason) => format!("request rejected: {reason}"),
                    None => "request rejected (check provider/model configuration)".into(),
                },
                ErrorKind::Unavailable => "service unavailable".into(),
                ErrorKind::LockConflict | ErrorKind::ReadOnly => "session unavailable".into(),
            }
        ),
        retryable: !usage_limited && matches!(kind, ErrorKind::RateLimit | ErrorKind::Unavailable),
        retry_after_secs: None,
        context_limit,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn message(status: u16, body: Value) -> String {
        classify(status, &body.to_string(), &Credentials::default()).message
    }

    /// What a request with these credentials in every place reqwest takes
    /// them actually sent.
    fn sent() -> Credentials {
        let client = reqwest::Client::new();
        let url = "http://user-name:pass-word-123@127.0.0.1/v1?api-version=2024-02-01&key=query-secret-77";
        let request = client
            .post(url)
            .header("authorization", "Bearer sk-live-0123456789")
            .header("x-api-key", "static-key-4567")
            .header("content-type", "application/json")
            .build()
            .unwrap();
        Credentials::sent(&request, None)
    }

    #[test]
    fn a_rejection_quotes_only_the_error_message_field() {
        let reason = "`tools` must not be an empty array. (parameter=tools)";
        let expected = format!("provider HTTP 400: request rejected: {reason}");
        for body in [
            // vLLM and SGLang.
            json!({"object":"error","message":reason,"type":"BadRequestError","param":"tools","code":400}),
            // OpenAI and Anthropic.
            json!({"error":{"message":reason,"type":"invalid_request_error","param":"tools"}}),
            json!({"type":"error","error":{"type":"invalid_request_error","message":reason}}),
            // Ollama and FastAPI servers.
            json!({"error":reason}),
            json!({"detail":reason}),
        ] {
            assert_eq!(message(400, body.clone()), expected, "{body}");
        }
        // An SSE error event hands over its error object.
        let event = json!({"message":reason,"code":400});
        assert_eq!(message(400, event), expected);
    }

    #[test]
    fn a_rejection_without_a_message_keeps_the_generic_text() {
        let generic = "provider HTTP 400: request rejected (check provider/model configuration)";
        for body in [
            "Bad Request: messages[0] = SECRET PROMPT".to_owned(),
            json!({"error":{"message":7}}).to_string(),
            json!({"detail":[{"msg":"bad","input":"SECRET PROMPT"}]}).to_string(),
            json!({"error":{"message":" \n\t "}}).to_string(),
            String::new(),
        ] {
            let message = classify(400, &body, &Credentials::default()).message;
            assert_eq!(message, generic, "{body}");
        }
    }

    #[test]
    fn a_reason_is_one_bounded_line_without_echoed_input_or_credentials() {
        let body = json!({
            "error":{"message":"bad\u{202e} value\r\nfor key sk-live-01234\u{200b}56789\u{0}\u{13430}end"},
            "messages":[{"role":"user","content":"SECRET PROMPT"}],
        });
        let message = classify(400, &body.to_string(), &sent()).message;
        assert_eq!(
            message,
            "provider HTTP 400: request rejected: bad value for key [redacted] end"
        );
        // A credential across the cut is redacted before cutting.
        let long = format!(
            "{}sk-live-0123456789{}",
            "x".repeat(REASON_CHARS - 5),
            "y".repeat(300)
        );
        let message = classify(400, &json!({"message":long}).to_string(), &sent()).message;
        let reason = message
            .strip_prefix("provider HTTP 400: request rejected: ")
            .unwrap();
        assert_eq!(reason.chars().count(), REASON_CHARS);
        assert!(reason.ends_with("x[red…"), "{reason}");
        assert!(!message.contains("sk-live"));
    }

    #[test]
    fn every_credential_the_request_sent_is_redacted() {
        let echoed = "Bearer sk-live-0123456789 static-key-4567 user-name pass-word-123 \
            query-secret-77 dXNlci1uYW1lOnBhc3Mtd29yZC0xMjM= application/json";
        let message = classify(400, &json!({"message":echoed}).to_string(), &sent()).message;
        assert_eq!(
            message,
            "provider HTTP 400: request rejected: [redacted] [redacted] [redacted] \
            [redacted] [redacted] [redacted] application/json"
        );
        assert_eq!(format!("{:?}", sent()), "Credentials(10 redacted)");
    }

    #[test]
    fn a_basic_password_is_redacted_whole_whatever_its_colons_or_scheme_case() {
        let client = reqwest::Client::new();
        let pair = STANDARD_PAIR;
        for request in [
            client.post("http://u:pk_123:sk_456@127.0.0.1/v1"),
            client
                .post("http://127.0.0.1/v1")
                .header("authorization", format!("basic {pair}")),
        ] {
            let credentials = Credentials::sent(&request.build().unwrap(), None);
            let echo = json!({"message":"bad password pk_123:sk_456"});
            assert_eq!(
                classify(400, &echo.to_string(), &credentials).message,
                "provider HTTP 400: request rejected: bad password [redacted]"
            );
        }
    }
    /// `u:pk_123:sk_456`, as Basic authorization carries it.
    const STANDARD_PAIR: &str = "dTpwa18xMjM6c2tfNDU2";

    #[test]
    fn a_credential_is_redacted_in_the_url_encoding_the_provider_quotes() {
        let credentials = sent().with(&["gw^secret-0042".into()]);
        for path in ["gw^secret-0042", "gw%5Esecret-0042", "gw%5esecret-0042"] {
            let body = json!({"error":{"message":format!("Invalid URL (POST /{path}/v1 for %73k-live-0123456789)")}});
            assert_eq!(
                classify(404, &body.to_string(), &credentials).message,
                "provider HTTP 404: request rejected: Invalid URL (POST /[redacted]/v1 for [redacted])",
                "{path}"
            );
        }
        // Text that only looks like an escape stays.
        let body = json!({"message":"100% of 50%zz used"});
        assert_eq!(
            classify(400, &body.to_string(), &credentials).message,
            "provider HTTP 400: request rejected: 100% of 50%zz used"
        );
    }

    #[test]
    fn a_credential_matches_in_every_form_it_and_the_message_can_take() {
        use base64::{Engine, engine::general_purpose::STANDARD};
        let basic = STANDARD.encode("user:pass\u{200b}word-77");
        let request = reqwest::Client::new()
            .post("http://127.0.0.1/v1")
            .header("x-api-key", "pass%41word-0042")
            .header("x-utf8-key", "clé-secrète-0042".as_bytes())
            .header("proxy-authorization", format!("Basic {basic}").as_bytes())
            .build()
            .unwrap();
        let credentials = Credentials::sent(&request, None);
        for echoed in [
            "pass%41word-0042",
            "passAword-0042",
            "pass%2541word-0042",
            "pass%2541word%2D0042",
            "clé-secrète-0042",
            "cl%C3%A9-secr%C3%A8te-0042",
            "pass\u{200b}word-77",
            "password-77",
        ] {
            let body = json!({"message":format!("bad {echoed} here")});
            assert_eq!(
                classify(400, &body.to_string(), &credentials).message,
                "provider HTTP 400: request rejected: bad [redacted] here",
                "{echoed}"
            );
        }
    }

    #[test]
    fn only_rejections_quote_the_provider() {
        let body = json!({"error":{"message":"PROVIDER TEXT"}});
        for (status, expected) in [
            (401, "provider HTTP 401: authentication failed"),
            (429, "provider HTTP 429: rate limited"),
            (500, "provider HTTP 500: service unavailable"),
            (413, "provider HTTP 413: request too large"),
        ] {
            assert_eq!(message(status, body.clone()), expected);
        }
    }

    #[test]
    fn every_context_overflow_wording_is_classified_with_its_stated_limit() {
        let limit = |status: u16, body: Value| {
            let error = classify(status, &body.to_string(), &Credentials::default());
            assert_eq!(error.kind, ErrorKind::ContextOverflow, "{body}");
            error.context_limit
        };
        // vLLM: the limit is in the message, often as an invalid_request_error.
        assert_eq!(
            limit(
                400,
                json!({"error":{"message":"This model's maximum context length is 8192 tokens. However, you requested 9000 tokens (5000 in the messages, 4000 in the completion). Please reduce the length of the messages or completion.","type":"BadRequestError","code":400}})
            ),
            Some(8192)
        );
        assert_eq!(
            limit(
                400,
                json!({"error":{"message":"This model's maximum context length is 4096 tokens","type":"invalid_request_error","param":"messages","code":400}})
            ),
            Some(4096)
        );
        // llama.cpp: its own error type, no number to take.
        let llama = classify(
            400,
            &json!({"error":{"message":"the request exceeds the available context size. Try increasing the context size via -c / --ctx-size","type":"exceed_context_size_error","code":400}}).to_string(),
            &Credentials::default(),
        );
        assert_eq!(llama.kind, ErrorKind::ContextOverflow);
        assert_eq!(llama.context_limit, None);
        // wsmp: a structured ceiling; 1 means unknown.
        assert_eq!(
            limit(
                400,
                json!({"error":{"message":"context too long","details":{"effectiveContextCeilingTokens":64000}}})
            ),
            Some(64000)
        );
        assert_eq!(
            limit(
                400,
                json!({"error":{"message":"context too long","details":{"effectiveContextCeilingTokens":1}}})
            ),
            None
        );
        assert_eq!(
            limit(400, json!({"error":{"message":"context too long"}})),
            None
        );
        // An invalid_request_error without context wording stays a BadRequest,
        // with no limit learned.
        let rejected = classify(
            400,
            &json!({"error":{"message":"`tools` must not be an empty array","type":"invalid_request_error"}}).to_string(),
            &Credentials::default(),
        );
        assert_eq!(rejected.kind, ErrorKind::BadRequest);
        assert_eq!(rejected.context_limit, None);
    }

    #[test]
    fn a_value_has_its_forms_as_sent_and_decoded_once_with_every_buffer_scrubbed() {
        let scrubbed = std::cell::RefCell::new(vec![]);
        let scrub = |bytes: Vec<u8>| scrubbed.borrow_mut().push(bytes.capacity());
        assert_eq!(
            forms("ab%FF\u{200b}cd  %2541-0042", &scrub),
            [
                "ab%FFcd %2541-0042".to_owned(),
                "ab\u{FFFD}cd %41-0042".into()
            ]
        );
        // Both visible copies, the decoded bytes, and the decoded text.
        assert_eq!(scrubbed.borrow().len(), 4);
    }

    #[test]
    fn overlapping_credentials_are_redacted_whole() {
        let credentials = Credentials::default().with(&[
            "AAAAAAAA-BBBB".into(),
            "BBBB-CCCCCCCC".into(),
            "abababab".into(),
            "inner-12".into(),
            "outer-inner-12-x".into(),
        ]);
        for (text, expected) in [
            // Intersecting, either order of matching.
            ("x AAAAAAAA-BBBB-CCCCCCCC y", "x [redacted] y"),
            // Overlapping occurrences of one value.
            ("x ababababab y", "x [redacted] y"),
            // Contained, and adjacent.
            ("outer-inner-12-x inner-12inner-12", "[redacted] [redacted]"),
        ] {
            assert_eq!(
                quote(text, &credentials).as_deref(),
                Some(expected),
                "{text}"
            );
        }
    }
}
