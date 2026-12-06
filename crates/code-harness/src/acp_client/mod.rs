//! ACP v1 client module for driving external ACP harnesses (`agy`, `claude`, `grok`, `opencode`).

pub mod parse;
pub mod session;

pub use session::AcpSession;
