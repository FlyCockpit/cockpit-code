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
#[derive(Deserialize)]
pub(crate) struct Model {
    id: String,
    #[serde(default, alias = "contextWindow")]
    context_window: Option<u64>,
    #[serde(default, alias = "maxOutputTokens")]
    max_output_tokens: Option<u64>,
    #[serde(default, alias = "modalities")]
    capabilities: serde_json::Value,
}
impl Model {
    pub(crate) fn into_config(self) -> (String, serde_json::Value) {
        let mut caps = serde_json::json!({"input":["text"],"output":["text"],"tools":true});
        for key in ["input", "output"] {
            if let Some(values) = self.capabilities.get(key).and_then(|v| v.as_array()) {
                let allowed: Vec<_> = values
                    .iter()
                    .filter_map(|v| v.as_str())
                    .filter(|v| matches!(*v, "text" | "image" | "audio" | "video" | "pdf" | "file"))
                    .collect();
                if !allowed.is_empty() {
                    caps[key] = serde_json::json!(allowed);
                }
            }
        }
        if let Some(tools) = self.capabilities.get("tools").and_then(|v| v.as_bool()) {
            caps["tools"] = tools.into();
        }
        let mut config = serde_json::json!({"capabilities":caps});
        if let Some(n) = self.context_window.filter(|n| *n > 0) {
            config["contextWindow"] = n.into();
        }
        if let Some(n) = self.max_output_tokens.filter(|n| *n > 0) {
            config["maxOutputTokens"] = n.into();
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
