//! The wsmp v1 wire contract; unknown server fields are deliberately ignored.
use crate::{LoginError, Secret};
use serde::Deserialize;

const SERVICE: &str = "wsmp-model-api";
const VERSION: u64 = 1;
pub(crate) const CLIENT_ID: &str = "cockpit-code";
const SCOPES: [&str; 2] = ["models:invoke", "offline_access"];
const CALLBACK_PATH: &str = "/callback";
pub(crate) fn models_url(base: &str) -> String {
    format!("{}/models", base.trim_end_matches('/'))
}
pub(crate) fn resource(origin: &str) -> String {
    format!("{origin}/v1")
}

pub(crate) const MARKER_PATH: &str = "/.well-known/wsmp-model-api";
pub(crate) const DEVICE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";
pub(crate) const DEVICE_DISABLED: &str =
    "the instance admin turned device login off; use a machine with a browser, or ask the admin";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Marker {
    service: String,
    version: u64,
    origin: String,
    model_api_base_url: String,
    oauth: Option<OAuth>,
}
impl Marker {
    pub(crate) fn validate(self, origin: &str) -> Result<(String, OAuth), LoginError> {
        if self.version > VERSION {
            return Err(LoginError::Discovery(
                "this instance uses a newer login contract; update cockpit-code".into(),
            ));
        }
        if self.service != SERVICE || self.version != VERSION || self.origin != origin {
            return Err(LoginError::Discovery(
                "not a wsmp instance at this origin; check the instance URL".into(),
            ));
        }
        let oauth = self.oauth.ok_or_else(|| {
            LoginError::Discovery(
                "this instance has OAuth turned off; create an API key instead".into(),
            )
        })?;
        if oauth.client_id != CLIENT_ID
            || oauth.scopes != SCOPES
            || oauth.loopback_redirect_path != CALLBACK_PATH
        {
            return Err(LoginError::Discovery(
                "unsupported wsmp OAuth settings; contact the instance admin".into(),
            ));
        }
        Ok((self.model_api_base_url, oauth))
    }
}
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OAuth {
    issuer: String,
    authorization_server_metadata_url: String,
    client_id: String,
    resource: String,
    scopes: Vec<String>,
    loopback_redirect_path: String,
    device_authorization: bool,
    verification_uri: String,
}
impl OAuth {
    pub(crate) fn issuer(&self) -> &str {
        &self.issuer
    }
    pub(crate) fn metadata_url(&self) -> &str {
        &self.authorization_server_metadata_url
    }
    pub(crate) fn client_id(&self) -> &str {
        &self.client_id
    }
    pub(crate) fn resource(&self) -> &str {
        &self.resource
    }
    pub(crate) fn scope(&self) -> String {
        self.scopes.join(" ")
    }
    pub(crate) fn redirect_path(&self) -> &str {
        &self.loopback_redirect_path
    }
    pub(crate) fn device_enabled(&self) -> bool {
        self.device_authorization
    }
    pub(crate) fn verification_uri(&self) -> &str {
        &self.verification_uri
    }
}
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct Metadata {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    revocation_endpoint: Option<String>,
    device_authorization_endpoint: Option<String>,
    code_challenge_methods_supported: Vec<String>,
}
impl Metadata {
    pub(crate) fn issuer(&self) -> &str {
        &self.issuer
    }
    pub(crate) fn authorize(&self) -> &str {
        &self.authorization_endpoint
    }
    pub(crate) fn token(&self) -> &str {
        &self.token_endpoint
    }
    pub(crate) fn revoke(&self) -> Option<&str> {
        self.revocation_endpoint.as_deref()
    }
    pub(crate) fn device(&self) -> Option<&str> {
        self.device_authorization_endpoint.as_deref()
    }
    pub(crate) fn supports_s256(&self) -> bool {
        self.code_challenge_methods_supported
            .iter()
            .any(|m| m == "S256")
    }
}
#[derive(Deserialize)]
pub(crate) struct TokenResponse {
    access_token: String,
    token_type: String,
    #[serde(default = "default_expiry")]
    expires_in: u64,
    refresh_token: Option<String>,
    #[serde(default)]
    scope: String,
}
fn default_expiry() -> u64 {
    600
}
impl TokenResponse {
    pub(crate) fn into_tokens(self) -> Result<(Secret, Secret, u64, String), LoginError> {
        let refresh = self.refresh_token.filter(|s| !s.is_empty()).ok_or_else(|| LoginError::Protocol("the instance did not rotate the refresh token; log in again or contact the instance admin".into()))?;
        if !self.token_type.eq_ignore_ascii_case("bearer") || self.access_token.is_empty() {
            return Err(LoginError::Protocol(
                "invalid token response; contact the instance admin".into(),
            ));
        }
        Ok((
            Secret::new(self.access_token),
            Secret::new(refresh),
            self.expires_in.clamp(1, 600),
            self.scope,
        ))
    }
}
#[derive(Deserialize)]
pub(crate) struct OAuthError {
    error: String,
}
impl OAuthError {
    // Never reflect unknown values: a malicious server could put a secret here.
    pub(crate) fn code(&self) -> &'static str {
        match self.error.as_str() {
            "invalid_grant" => "invalid_grant",
            "invalid_client" => "invalid_client",
            "authorization_pending" => "authorization_pending",
            "slow_down" => "slow_down",
            "rate_limited" => "rate_limited",
            "access_denied" => "access_denied",
            "expired_token" => "expired_token",
            "unauthorized_client" => "unauthorized_client",
            "invalid_scope" => "invalid_scope",
            "invalid_target" => "invalid_target",
            _ => "unknown_oauth_error",
        }
    }
}
#[derive(Deserialize)]
pub(crate) struct DeviceResponse {
    device_code: String,
    user_code: String,
    verification_uri: String,
    expires_in: u64,
    #[serde(default = "default_interval")]
    interval: u64,
}
fn default_interval() -> u64 {
    5
}
impl DeviceResponse {
    pub(crate) fn into_parts(self) -> (Secret, String, String, u64, u64) {
        (
            Secret::new(self.device_code),
            self.user_code,
            self.verification_uri,
            self.expires_in.min(600),
            self.interval.clamp(1, 600),
        )
    }
}
#[derive(Deserialize)]
pub(crate) struct ModelList {
    data: Vec<Model>,
}
impl ModelList {
    pub(crate) fn models(self) -> Vec<Model> {
        self.data
    }
}
/// One `/v1/models` entry. The names follow the shapes real servers send:
/// wsmp's `architecture` modalities (the same names OpenRouter uses),
/// `supports_vision`, and a short list of context-size / answer-size names
/// (`context_length`, `context_window`, `max_model_len`,
/// `top_provider.max_completion_tokens`, `max_output_tokens`). Unknown or
/// extra fields are ignored; a known field of the wrong type is a protocol
/// error.
#[derive(Deserialize)]
pub(crate) struct Model {
    id: String,
    #[serde(default, alias = "contextWindow")]
    context_window: Option<u64>,
    #[serde(default)]
    context_length: Option<u64>,
    #[serde(default)]
    max_model_len: Option<u64>,
    #[serde(default, alias = "maxOutputTokens")]
    max_output_tokens: Option<u64>,
    #[serde(default)]
    top_provider: Option<TopProvider>,
    #[serde(default)]
    architecture: Option<Architecture>,
    #[serde(default)]
    capabilities: Option<ServerCapabilities>,
    #[serde(default)]
    supports_vision: Option<bool>,
    #[serde(default)]
    supports_tools: Option<bool>,
    #[serde(default)]
    supports_reasoning: Option<bool>,
    #[serde(default)]
    reasoning_levels: Option<Vec<String>>,
    #[serde(default)]
    default_reasoning_level: Option<String>,
}
#[derive(Deserialize)]
pub(crate) struct Architecture {
    #[serde(default)]
    input_modalities: Option<Vec<String>>,
    #[serde(default)]
    output_modalities: Option<Vec<String>>,
}
#[derive(Deserialize)]
pub(crate) struct TopProvider {
    #[serde(default, alias = "maxCompletionTokens")]
    max_completion_tokens: Option<u64>,
}
#[derive(Deserialize)]
pub(crate) struct ServerCapabilities {
    #[serde(default)]
    tools: Option<bool>,
    #[serde(default)]
    reasoning_levels: Option<Vec<String>>,
    #[serde(default)]
    default_reasoning_level: Option<String>,
}
impl Model {
    pub(crate) fn into_config(self) -> (String, serde_json::Value) {
        fn modalities(values: Option<&Vec<String>>) -> Option<Vec<String>> {
            let mut allowed: Vec<String> = Vec::new();
            for value in values? {
                let value = value.to_ascii_lowercase();
                if matches!(
                    value.as_str(),
                    "text" | "image" | "audio" | "video" | "pdf" | "file"
                ) && !allowed.contains(&value)
                {
                    allowed.push(value);
                }
            }
            (!allowed.is_empty()).then_some(allowed)
        }
        let architecture = self.architecture.as_ref();
        let from_architecture = architecture.and_then(|a| a.input_modalities.as_ref());
        let mut input = modalities(from_architecture).unwrap_or_else(|| vec!["text".into()]);
        // Without architecture modalities, a vision flag still adds images.
        if from_architecture.is_none()
            && self.supports_vision == Some(true)
            && !input.iter().any(|v| v == "image")
        {
            input.push("image".into());
        }
        let output = modalities(architecture.and_then(|a| a.output_modalities.as_ref()))
            .unwrap_or_else(|| vec!["text".into()]);
        let tools = self
            .capabilities
            .as_ref()
            .and_then(|caps| caps.tools)
            .or(self.supports_tools)
            .unwrap_or(true);
        let mut config = serde_json::json!({
            "capabilities": {"input": input, "output": output, "tools": tools}
        });
        let context = self
            .context_length
            .or(self.context_window)
            .or(self.max_model_len)
            .filter(|n| *n > 0);
        if let Some(n) = context {
            config["contextWindow"] = n.into();
        }
        let max_output = self
            .top_provider
            .as_ref()
            .and_then(|top| top.max_completion_tokens)
            .or(self.max_output_tokens)
            .filter(|n| *n > 0);
        if let Some(n) = max_output {
            config["maxOutputTokens"] = n.into();
        }
        // Reasoning levels go into the config's `reasoning` field when the
        // server sends any; nothing is written when it does not, so the
        // config default (no efforts) stays valid.
        if self.supports_reasoning != Some(false) {
            let caps = self.capabilities.as_ref();
            let levels: Vec<String> = self
                .reasoning_levels
                .or_else(|| caps.and_then(|caps| caps.reasoning_levels.clone()))
                .unwrap_or_default()
                .into_iter()
                .filter(|level| !level.is_empty())
                .collect();
            if !levels.is_empty() {
                let default = self
                    .default_reasoning_level
                    .or_else(|| caps.and_then(|caps| caps.default_reasoning_level.clone()))
                    .filter(|level| levels.contains(level));
                config["reasoning"] = serde_json::json!({"efforts": levels, "default": default});
            }
        }
        (self.id, config)
    }
}

// Form keys and grant values stay here with the discovery schema.
pub(crate) fn authorization_query<'a>(
    client: &'a str,
    redirect: &'a str,
    scope: &'a str,
    resource: &'a str,
    state: &'a str,
    challenge: &'a str,
    machine: &'a str,
) -> [(&'static str, &'a str); 9] {
    [
        ("response_type", "code"),
        ("client_id", client),
        ("redirect_uri", redirect),
        ("scope", scope),
        ("resource", resource),
        ("state", state),
        ("code_challenge", challenge),
        ("code_challenge_method", "S256"),
        ("machine_name", machine),
    ]
}
pub(crate) fn code_form<'a>(
    client: &'a str,
    resource: &'a str,
    code: &'a str,
    redirect: &'a str,
    verifier: &'a str,
) -> [(&'static str, &'a str); 6] {
    [
        ("grant_type", "authorization_code"),
        ("client_id", client),
        ("resource", resource),
        ("code", code),
        ("redirect_uri", redirect),
        ("code_verifier", verifier),
    ]
}
pub(crate) fn refresh_form<'a>(
    client: &'a str,
    resource: &'a str,
    token: &'a str,
) -> [(&'static str, &'a str); 4] {
    [
        ("grant_type", "refresh_token"),
        ("client_id", client),
        ("resource", resource),
        ("refresh_token", token),
    ]
}
pub(crate) fn device_form<'a>(
    client: &'a str,
    resource: &'a str,
    scope: &'a str,
    machine: &'a str,
) -> [(&'static str, &'a str); 4] {
    [
        ("client_id", client),
        ("resource", resource),
        ("scope", scope),
        ("machine_name", machine),
    ]
}
pub(crate) fn device_token_form<'a>(
    client: &'a str,
    resource: &'a str,
    code: &'a str,
) -> [(&'static str, &'a str); 4] {
    [
        ("grant_type", DEVICE_GRANT),
        ("client_id", client),
        ("resource", resource),
        ("device_code", code),
    ]
}
pub(crate) fn revocation_form<'a>(client: &'a str, token: &'a str) -> [(&'static str, &'a str); 3] {
    [
        ("client_id", client),
        ("token", token),
        ("token_type_hint", "refresh_token"),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    fn parse_config(entry: serde_json::Value) -> serde_json::Value {
        let list: ModelList = serde_json::from_value(serde_json::json!({"data": [entry]})).unwrap();
        list.models().into_iter().next().unwrap().into_config().1
    }
    #[test]
    fn real_wsmp_entry_gives_image_reasoning_and_sizes() {
        let config = parse_config(serde_json::json!({
            "id": "kapic/deepseek-v41-flash-uncensored",
            "object": "model",
            "created": 0,
            "owned_by": "kapic",
            "supports_vision": true,
            "supports_video_input": false,
            "supports_audio_input": false,
            "supports_tools": true,
            "supports_reasoning": true,
            "reasoning_levels": ["none", "low", "high", "max"],
            "default_reasoning_level": "high",
            "capabilities": {"embeddings": false, "vision": true, "video_input": false, "audio_input": false, "tools": true, "reasoning": true, "reasoning_levels": ["none", "low", "high", "max"], "default_reasoning_level": "high"},
            "architecture": {"input_modalities": ["text", "image"], "output_modalities": ["text"], "modality": "text+image->text"},
            "context_window": 131072,
            "max_output_tokens": 16384
        }));
        assert_eq!(
            config["capabilities"],
            serde_json::json!({"input": ["text", "image"], "output": ["text"], "tools": true})
        );
        assert_eq!(config["contextWindow"], 131072);
        assert_eq!(config["maxOutputTokens"], 16384);
        assert_eq!(
            config["reasoning"],
            serde_json::json!({"efforts": ["none", "low", "high", "max"], "default": "high"})
        );
    }
    #[test]
    fn minimal_entry_stays_text_only_without_reasoning() {
        let config = parse_config(serde_json::json!({"id": "minimal"}));
        assert_eq!(
            config["capabilities"],
            serde_json::json!({"input": ["text"], "output": ["text"], "tools": true})
        );
        assert!(config.get("reasoning").is_none());
        assert!(config.get("contextWindow").is_none());
        assert!(config.get("maxOutputTokens").is_none());
    }
    #[test]
    fn openrouter_names_and_vision_flag() {
        let config = parse_config(serde_json::json!({
            "id": "or/x",
            "context_length": 200000,
            "top_provider": {"max_completion_tokens": 8192},
            "supports_vision": true
        }));
        assert_eq!(
            config["capabilities"]["input"],
            serde_json::json!(["text", "image"])
        );
        assert_eq!(config["contextWindow"], 200000);
        assert_eq!(config["maxOutputTokens"], 8192);
    }
    #[test]
    fn sizes_fall_back_in_order_and_tools_can_be_false() {
        let config = parse_config(serde_json::json!({
            "id": "x",
            "context_length": 100,
            "context_window": 200,
            "max_model_len": 300,
            "capabilities": {"tools": false}
        }));
        assert_eq!(config["contextWindow"], 100);
        assert_eq!(config["capabilities"]["tools"], false);
        let config = parse_config(serde_json::json!({"id": "x", "max_model_len": 300}));
        assert_eq!(config["contextWindow"], 300);
    }
    #[test]
    fn unknown_fields_never_fail_parsing() {
        let config = parse_config(serde_json::json!({
            "id": "x",
            "something_new": {"nested": [1, "two", null, true]},
            "architecture": {"input_modalities": ["text"], "future_field": 42}
        }));
        assert_eq!(config["capabilities"]["input"], serde_json::json!(["text"]));
    }
}
