//! What a provider's error response means, and what of it a message may say.
use crate::schema::{EngineError, ErrorKind};
use serde_json::Value;

pub(super) fn is_provider_error(value: &Value) -> bool {
    value.get("error").is_some_and(|error| !error.is_null()) || value["type"] == "error"
}

/// Longest provider reason a rejected request's message quotes.
const REASON_CHARS: usize = 200;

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
        use base64::{Engine, engine::general_purpose::STANDARD};
        let headers = request.headers().iter();
        let headers = headers.filter(|(name, _)| !PLAIN_HEADERS.contains(&name.as_str()));
        let mut values: Vec<String> = vec![];
        // From bytes: a header value may hold UTF-8, which `to_str` refuses.
        let headers = headers.map(|(_, v)| String::from_utf8_lossy(v.as_bytes()).into_owned());
        // reqwest adds the proxy's own as it sends, as `Proxy-Authorization`.
        let proxy = crate::http_client::proxy_credentials(request.url());
        for value in headers.chain(proxy) {
            let value = value.as_str();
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
        values.extend(rejected.map(str::to_owned));
        let url = request.url();
        values.extend([url.username(), url.password().unwrap_or("")].map(str::to_owned));
        values.extend(url.query_pairs().map(|(_, v)| v.into_owned()));
        // As sent, too: a server can quote the URL it was asked for.
        let raw = url.query().into_iter().flat_map(|q| q.split('&'));
        values.extend(
            raw.filter_map(|p| p.split_once('='))
                .map(|(_, v)| v.to_owned()),
        );
        Self::of(values)
    }
    /// These and `configured`: values the configuration expanded into the
    /// connection from credential-named variables, wherever they were put.
    pub(crate) fn with(self, configured: &[String]) -> Self {
        Self::sorted(self.0.into_iter().chain(Self::forms(configured)).collect())
    }
    fn of(values: Vec<String>) -> Self {
        Self::sorted(Self::forms(&values).collect())
    }
    /// A value as the canonical message can show it: decoded from the one
    /// URL encoding the message is decoded from (`canonical`), and as it was
    /// when that encoding escaped its own `%` (`visible`).
    fn forms(values: &[String]) -> impl Iterator<Item = String> + '_ {
        values.iter().flat_map(|v| [visible(v), canonical(v)])
    }
    /// `values` in the forms a canonical message can show them in.
    fn sorted(mut values: Vec<String>) -> Self {
        values.retain(|v| v.len() >= 8);
        values.sort_unstable();
        values.dedup();
        // Longer first, so a shorter value cannot leave part of a longer one.
        values.sort_by_key(|v| std::cmp::Reverse(v.len()));
        Self(values)
    }
    /// `text` in canonical form, with every credential replaced.
    fn redact(&self, text: &str) -> String {
        let mut text = text.to_owned();
        for credential in &self.0 {
            text = text.replace(credential.as_str(), "[redacted]");
        }
        text
    }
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
fn visible(text: &str) -> String {
    use unicode_general_category::{GeneralCategory, get_general_category};
    text.chars()
        .filter_map(|c| match get_general_category(c) {
            GeneralCategory::Control => Some(' '),
            GeneralCategory::Format => None,
            _ => Some(c),
        })
        .collect()
}

/// The provider's own reason for rejecting a request, as one bounded line.
/// Only an error message field is read, never the raw body: servers echo the
/// request in bodies, and can quote parts of it in the message, hence the cap.
/// Credentials are redacted before the cap can split one. A provider that
/// re-encodes a credential some other way (hex, base64) is not matched: it
/// holds the credential already, and quotes at most one bounded field.
fn provider_reason(body: &str, credentials: &Credentials) -> Option<String> {
    let value: Value = serde_json::from_str(body).ok()?;
    let error = &value["error"];
    let message = [
        &error["message"],
        error,
        &value["message"],
        &value["detail"],
    ]
    .into_iter()
    .find_map(Value::as_str)?;
    let line = credentials.redact(&canonical(message));
    let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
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

pub(super) fn classify(status: u16, body: &str, credentials: &Credentials) -> EngineError {
    let lower = body.to_ascii_lowercase();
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
    } else if lower.contains("invalid_request_error") && !lower.contains("context") {
        ErrorKind::BadRequest
    } else if lower.contains("context_length")
        || lower.contains("context window")
        || lower.contains("too many tokens")
        || lower.contains("prompt is too long")
    {
        ErrorKind::ContextOverflow
    } else {
        match status {
            401 | 403 => ErrorKind::Auth,
            429 => ErrorKind::RateLimit,
            408 | 500..=599 => ErrorKind::Unavailable,
            _ => ErrorKind::BadRequest,
        }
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
                ErrorKind::BadRequest => match provider_reason(body, credentials) {
                    Some(reason) => format!("request rejected: {reason}"),
                    None => "request rejected (check provider/model configuration)".into(),
                },
                ErrorKind::Unavailable => "service unavailable".into(),
                ErrorKind::LockConflict | ErrorKind::ReadOnly => "session unavailable".into(),
            }
        ),
        retryable: !usage_limited && matches!(kind, ErrorKind::RateLimit | ErrorKind::Unavailable),
        retry_after_secs: None,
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
            .header("x-utf8-key", "clé-secrète-0042")
            .header("proxy-authorization", format!("Basic {basic}"))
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
}
