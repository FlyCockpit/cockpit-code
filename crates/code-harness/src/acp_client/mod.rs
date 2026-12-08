//! ACP v1 client module for driving external ACP harnesses (`agy`, `claude`, `grok`, `opencode`).

pub mod parse;
pub mod session;
mod tool_cache;
mod usage;

pub use session::AcpSession;
