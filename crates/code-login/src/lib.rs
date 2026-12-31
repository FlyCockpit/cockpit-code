//! `login wsmp`: connect cockpit-code to a ws-model-proxy (wsmp) instance.
//!
//! The pieces, in order of a login:
//! - [`parse_instance`]: a host or URL becomes an [`Origin`]; HTTPS only,
//!   plain HTTP only for `localhost`, `127.0.0.1` and `[::1]`.
//! - [`discover`]: the instance's authorization server metadata (RFC 8414)
//!   and its wsmp marker document; every endpoint must be on the origin.
//! - [`choose_flow`]: loopback + PKCE (RFC 7636, RFC 8252) when a local
//!   browser can open, the device grant (RFC 8628) otherwise or when forced.
//! - The credential store: the OS keychain where there is one (not macOS for
//!   now), else a 0600 file in the data directory; one interface.
//!   Windows credential operations return an error until private, durable
//!   storage is available.
//! - [`access_token`]: the token layer the model client calls per request:
//!   refreshes shortly before expiry or once after a 401, saves the rotated
//!   refresh token before it uses the new access token, single-flight per
//!   provider across processes, `invalid_grant` means logged out.
//! - [`login`] / [`logout`]: the whole command, driven through [`LoginUi`]
//!   so the CLI and the TUI share it. Logout revokes (RFC 7009).
//! - [`refresh`]: re-fetch the model list with the stored login and merge it
//!   into the provider file (server values replace earlier server values;
//!   hand-set values survive). Silent when the server is unreachable.
//!
//! No token is ever formatted into an error, a notice or a log line: secrets
//! are [`Secret`]s, whose `Debug` and `Display` print `[redacted]`.
use code_config::CredentialStoreKind;
use std::path::PathBuf;

/// A token or other secret. `Debug` and `Display` never show the value.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);
impl Secret {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }
    /// The value, for the one place it is sent (a header or a form field).
    pub fn expose(&self) -> &str {
        &self.0
    }
}
impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[redacted]")
    }
}
impl std::fmt::Display for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[redacted]")
    }
}

/// Why a login or logout failed. Messages say what to do next and never
/// contain a token, a code or a server response body.
#[derive(Debug, thiserror::Error)]
pub enum LoginError {
    #[error("{0}")]
    Instance(String),
    #[error("{0}")]
    Discovery(String),
    #[error("login cancelled")]
    Cancelled,
    #[error("{0}")]
    Denied(String),
    #[error("{0}")]
    TimedOut(String),
    #[error("{0}")]
    Protocol(String),
    #[error("{0}")]
    Network(String),
    #[error("{0}")]
    Store(String),
    #[error("{0}")]
    Config(String),
}

/// Why the token layer could not supply an access token.
#[derive(Debug, Clone, thiserror::Error)]
pub enum TokenError {
    /// The grant ended (expired, revoked, refresh refused) or there is no
    /// credential. Not retryable; the user logs in again.
    #[error(
        "the wsmp login for provider {provider_id} has ended (expired, revoked or missing); run /login wsmp (or cockpit-code login wsmp) again"
    )]
    LoggedOut { provider_id: String },
    /// The instance could not be reached or answered with a server error. Retryable.
    #[error("{0}")]
    Unavailable(String),
    /// The credential store failed (keychain locked, file unreadable…). Not retryable.
    #[error("{0}")]
    Store(String),
}

mod contract;
mod discovery;
mod flow;
mod http;
mod origin;
mod owned;
mod persistence;
mod provider;
mod session;
mod store;
mod tokens;

pub use discovery::{Instance, discover};
pub use flow::choose_flow;
pub use origin::{Origin, parse_instance};
pub use owned::{SHUTDOWN_TIMEOUT, finish_work};
pub use session::{login, logout, refresh};
pub use tokens::{access_token, describe, drain, reject};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flow {
    /// Authorization code + PKCE with a loopback redirect.
    Loopback,
    /// Device authorization grant (RFC 8628).
    Device,
}

/// Something to show the user while a login runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Notice {
    /// The approval URL; `opened` says whether a browser was started.
    Browser { url: String, opened: bool },
    /// The device flow: go to `verification_uri` and type `user_code`.
    DeviceCode {
        verification_uri: String,
        user_code: String,
        expires_in_secs: u64,
    },
    /// Progress text.
    Status(String),
}

/// A yes/no question; the answer `false` stops (or keeps, for removal).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Question {
    /// Log in to this exact origin? Asked before any browser step.
    ConfirmOrigin { origin: String },
    /// Replace the existing provider file `providers/<id>.json`?
    ReplaceProvider { id: String },
    /// Logout: remove the provider file `providers/<id>.json` too?
    RemoveProvider { id: String },
}

/// The front end of a login (CLI prompts or TUI dialogs).
#[async_trait::async_trait]
pub trait LoginUi: Send + Sync {
    async fn ask(&self, question: Question) -> bool;
    fn notice(&self, notice: Notice);
    /// Open `url` in a local browser; `false` if none could be started.
    fn open_browser(&self, url: &str) -> bool;
}

pub struct LoginRequest {
    /// Host or URL as the user typed it.
    pub instance: String,
    pub force_device: bool,
    /// Provider id to write; default `wsmp`, or `wsmp-<host>` if taken.
    pub provider_id: Option<String>,
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    /// Self-reported machine name shown on the consent screen (default: hostname).
    pub machine_name: Option<String>,
}

#[derive(Clone, Debug)]
pub struct LoginOutcome {
    pub provider_id: String,
    pub origin: String,
    pub models: Vec<String>,
    pub store: CredentialStoreKind,
    pub flow: Flow,
}

pub struct LogoutRequest {
    /// Default `wsmp`.
    pub provider_id: Option<String>,
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
}

#[derive(Clone, Debug)]
pub struct LogoutOutcome {
    pub provider_id: String,
    /// The server accepted the revocation (false: unreachable, or nothing stored).
    pub revoked: bool,
    pub provider_removed: bool,
    /// False when a store could not be cleaned; unlock it and repeat logout.
    pub credential_deleted: bool,
}

#[cfg(test)]
#[path = "../tests/security/mod.rs"]
mod security_tests;
