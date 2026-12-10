//! Session-scoped lazy MCP connections. Remote tools never enter the model's tools array.
pub mod protocol;
mod transport;
use crate::model::provider_error::Credentials;
use anyhow::{Result, bail};
use code_config::{ConfigStore, Mcp, Transport};
use protocol::{McpClient, ToolDescriptor};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpStatus {
    pub name: String,
    pub description: String,
    pub enabled: bool,
    /// disconnected, connecting, connected, or error.
    pub connection_state: String,
    pub tool_count: usize,
    pub last_error: Option<String>,
}
struct Connection {
    client: Option<Box<dyn McpClient>>,
    tools: Vec<ToolDescriptor>,
    revision: u64,
    /// The configuration the client was (being) connected with: what its
    /// failures must not repeat, whatever the configuration is now.
    resolved: Option<code_config::ResolvedMcp>,
}
struct Entry {
    config: Mutex<Mcp>,
    revision: AtomicU64,
    configured: AtomicBool,
    status: Mutex<McpStatus>,
    connection: AsyncMutex<Connection>,
    epoch: Mutex<CancellationToken>,
}
pub(crate) struct Manager {
    entries: Mutex<BTreeMap<String, Arc<Entry>>>,
    cwd: PathBuf,
    closing: AtomicBool,
    workers: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    notices: Mutex<VecDeque<String>>,
}
impl Manager {
    pub fn new(snapshot: &ConfigStore, enabled: &BTreeSet<String>, cwd: PathBuf) -> Self {
        let manager = Self {
            entries: Mutex::default(),
            cwd,
            closing: AtomicBool::new(false),
            workers: Mutex::default(),
            notices: Mutex::default(),
        };
        manager.configure(snapshot, enabled);
        manager
    }
    pub fn configure(&self, snapshot: &ConfigStore, enabled: &BTreeSet<String>) {
        let mut entries = self.entries.lock().unwrap();
        for entry in entries.values() {
            entry.configured.store(false, Ordering::Release);
        }
        for (name, config) in snapshot.mcps() {
            let entry = entries.entry(name.clone()).or_insert_with(|| {
                Arc::new(Entry {
                    config: Mutex::new(config.clone()),
                    revision: AtomicU64::new(0),
                    configured: AtomicBool::new(true),
                    status: Mutex::new(McpStatus {
                        name: name.clone(),
                        description: config.description.clone(),
                        enabled: enabled.contains(name),
                        connection_state: "disconnected".into(),
                        tool_count: 0,
                        last_error: None,
                    }),
                    connection: AsyncMutex::new(Connection {
                        client: None,
                        tools: vec![],
                        revision: 0,
                        resolved: None,
                    }),
                    epoch: Mutex::new(CancellationToken::new()),
                })
            });
            entry.configured.store(true, Ordering::Release);
            let mut old = entry.config.lock().unwrap();
            if serde_json::to_value(&*old).ok() != serde_json::to_value(config).ok() {
                entry.revision.fetch_add(1, Ordering::AcqRel);
                let mut epoch = entry.epoch.lock().unwrap();
                epoch.cancel();
                *epoch = CancellationToken::new();
            }
            *old = config.clone();
            entry.status.lock().unwrap().description = config.description.clone();
        }
    }
    pub fn refresh(self: &Arc<Self>, snapshot: &ConfigStore, enabled: &BTreeSet<String>) {
        self.configure(snapshot, enabled);
        self.set_enabled(enabled);
    }
    fn entry(&self, name: &str) -> Result<Arc<Entry>> {
        self.entries
            .lock()
            .unwrap()
            .get(name)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("MCP server {name} is not configured"))
    }
    /// Never wait behind an in-flight call merely to prepare a model request.
    pub fn poll_health(&self) {
        let entries = self
            .entries
            .lock()
            .unwrap()
            .values()
            .cloned()
            .collect::<Vec<_>>();
        for entry in entries {
            if !entry.configured.load(Ordering::Acquire) {
                continue;
            }
            let Ok(mut connection) = entry.connection.try_lock() else {
                continue;
            };
            let mut status = entry.status.lock().unwrap();
            if !status.enabled || status.connection_state != "connected" {
                continue;
            }
            if connection
                .client
                .as_mut()
                .is_some_and(|client| client.check_health().is_err())
            {
                status.connection_state = "error".into();
                status.tool_count = 0;
                status.last_error = Some("MCP server process exited".into());
                self.notices.lock().unwrap().push_back(format!("MCP server {} crashed. Its tools are unavailable until the next call reconnects.", status.name));
            }
        }
    }
    pub fn take_notices(&self) -> Vec<String> {
        self.notices.lock().unwrap().drain(..).collect()
    }
    pub fn statuses(&self) -> Vec<McpStatus> {
        self.entries
            .lock()
            .unwrap()
            .values()
            .filter(|e| e.configured.load(Ordering::Acquire))
            .map(|e| e.status.lock().unwrap().clone())
            .collect()
    }
    pub fn has_connections(&self) -> bool {
        self.statuses()
            .iter()
            .any(|s| s.connection_state != "disconnected")
            || self
                .workers
                .lock()
                .unwrap()
                .iter()
                .any(|task| !task.is_finished())
    }
    pub fn set_enabled(self: &Arc<Self>, enabled: &BTreeSet<String>) {
        let entries = self
            .entries
            .lock()
            .unwrap()
            .iter()
            .map(|(n, e)| (n.clone(), e.clone()))
            .collect::<Vec<_>>();
        for (name, entry) in entries {
            let on = enabled.contains(&name) && entry.configured.load(Ordering::Acquire);
            let previous = {
                let mut status = entry.status.lock().unwrap();
                let previous = status.enabled;
                status.enabled = on;
                previous
            };
            if previous == on {
                continue;
            }
            self.notices.lock().unwrap().push_back(format!("MCP server {name} {}. {}", if on { "enabled" } else { "disabled" }, if on { "Its tool catalog is being connected; tools will be listed in the connection notice and are available through script as mcp.<server>.<tool>." } else { "Its tools are unavailable through script." }));
            {
                let mut epoch = entry.epoch.lock().unwrap();
                epoch.cancel();
                *epoch = CancellationToken::new();
            }
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                let manager = self.clone();
                let task = runtime.spawn(async move {
                    if on {
                        let _ = manager.catalog(&name, &CancellationToken::new()).await;
                    } else {
                        let mut connection = entry.connection.lock().await;
                        if entry.status.lock().unwrap().enabled {
                            return;
                        }
                        if let Some(mut client) = connection.client.take() {
                            client.shutdown().await;
                        }
                        connection.tools.clear();
                        let mut status = entry.status.lock().unwrap();
                        status.connection_state = "disconnected".into();
                        status.tool_count = 0;
                    }
                });
                let mut workers = self.workers.lock().unwrap();
                workers.retain(|t| !t.is_finished());
                workers.push(task);
            }
        }
    }
    async fn connect(&self, entry: &Entry, connection: &mut Connection) -> Result<()> {
        if connection.client.is_some() {
            return Ok(());
        }
        entry.status.lock().unwrap().connection_state = "connecting".into();
        let config = entry.config.lock().unwrap().clone();
        let resolved = config
            .connection()
            .ok_or_else(|| anyhow::anyhow!("MCP connection not resolved"))?;
        connection.resolved = Some(resolved.clone());
        let timeouts = transport::timeout::McpTimeouts::from_secs(
            resolved.timeouts.startup_secs,
            resolved.timeouts.call_secs,
        );
        let client: Box<dyn McpClient> = match resolved.transport {
            Transport::Stdio => Box::new(transport::stdio::StdioClient::spawn(
                resolved
                    .command
                    .as_deref()
                    .ok_or_else(|| anyhow::anyhow!("MCP command required"))?,
                &resolved.args,
                &resolved.env,
                &self.cwd,
            )?),
            Transport::Http => Box::new(transport::http::HttpClient::new(
                resolved
                    .url
                    .clone()
                    .ok_or_else(|| anyhow::anyhow!("MCP URL required"))?,
                resolved.headers.clone(),
                timeouts,
            )?),
            Transport::Sse => Box::new(transport::sse::SseClient::new(
                resolved
                    .url
                    .clone()
                    .ok_or_else(|| anyhow::anyhow!("MCP URL required"))?,
                resolved.headers.clone(),
                timeouts,
            )?),
        };
        // Publish before await so cancellation/error cleanup can always reap the child.
        connection.client = Some(client);
        let startup = async {
            let client = connection.client.as_mut().unwrap();
            client.initialize().await?;
            let tools = client.list_tools().await?;
            connection.tools = tools;
            Ok::<_, anyhow::Error>(())
        };
        tokio::time::timeout(
            Duration::from_secs(resolved.timeouts.startup_secs.max(1)),
            startup,
        )
        .await
        .map_err(|_| anyhow::anyhow!("MCP startup timed out"))??;
        let mut status = entry.status.lock().unwrap();
        status.connection_state = "connected".into();
        status.tool_count = connection.tools.len();
        status.last_error = None;
        let names = connection
            .tools
            .iter()
            .map(|t| format!("mcp.{}.{}", status.name, t.name))
            .collect::<Vec<_>>();
        self.notices.lock().unwrap().push_back(format!("MCP server {} connected or recovered. Tools available through script: {}. Discover schemas with tools.describe(name=...).", status.name, serde_json::json!(names)));
        Ok(())
    }
    async fn operate(
        &self,
        name: &str,
        call: Option<(&str, Value)>,
        cancel: &CancellationToken,
        redactor: Option<&crate::tools::SecretRedactor>,
    ) -> Result<Value> {
        let (call_tool_name, mut call_args_guard) = match call {
            Some((tool, args)) => (Some(tool), Some(ZeroizingArgs(args, redactor.is_some()))),
            None => (None, None),
        };
        let entry = self.entry(name)?;
        let epoch = entry.epoch.lock().unwrap().clone();
        let mut connection = tokio::select! { _=cancel.cancelled()=>bail!("MCP call cancelled"), _=epoch.cancelled()=>bail!("MCP enable state changed"), c=entry.connection.lock()=>c };
        if self.closing.load(Ordering::Acquire)
            || !entry.configured.load(Ordering::Acquire)
            || !entry.status.lock().unwrap().enabled
        {
            bail!("MCP server {name} is disabled or shutting down");
        }
        let revision = entry.revision.load(Ordering::Acquire);
        if connection.revision != revision {
            if let Some(mut client) = connection.client.take() {
                client.shutdown().await;
            }
            connection.tools.clear();
            connection.revision = revision;
        }
        if entry.status.lock().unwrap().connection_state == "error" {
            if let Some(mut client) = connection.client.take() {
                client.shutdown().await;
            }
            connection.tools.clear();
        }
        let seconds = entry.config.lock().unwrap().timeouts.call_secs;
        let operation = async {
            self.connect(&entry, &mut connection).await?;
            if let Some(tool) = call_tool_name {
                if !connection.tools.iter().any(|t| t.name == tool) {
                    bail!("MCP tool {name}.{tool} not found; use tools.search/describe");
                }
                let args = call_args_guard
                    .take()
                    .map(|mut g| g.take())
                    .unwrap_or(Value::Null);
                tokio::time::timeout(
                    Duration::from_secs(seconds.max(1)),
                    connection.client.as_mut().unwrap().call_tool(tool, args),
                )
                .await
                .map_err(|_| anyhow::anyhow!("MCP call timed out"))?
            } else {
                Ok(serde_json::to_value(&connection.tools)?)
            }
        };
        let result = tokio::select! { biased; _=cancel.cancelled()=>Err(anyhow::anyhow!("MCP call cancelled")), _=epoch.cancelled()=>Err(anyhow::anyhow!("MCP enable state changed")), r=operation=>r };
        if let Err(error) = &result {
            // Before cleanup awaits, during which the configuration can change:
            // what the client sent, as it built it, and both configurations.
            let sent = connection.client.as_ref().map(|c| c.credentials());
            let current = entry.config.lock().unwrap().connection().cloned();
            let message = failure(
                error,
                sent.unwrap_or_default(),
                connection.resolved.iter().chain(current.as_ref()),
                redactor,
            );
            if let Some(mut client) = connection.client.take() {
                client.shutdown().await;
            }
            connection.tools.clear();
            let mut status = entry.status.lock().unwrap();
            status.connection_state = "error".into();
            status.tool_count = 0;
            if redactor.is_some() {
                // Inside user_script, never store raw or element-wise redacted error bodies
                // in session-wide MCP status/notices (preserves share: status and avoids oracles).
                status.last_error = Some("MCP call failed during user_script".into());
                self.notices.lock().unwrap().push_back(format!(
                    "MCP server {name} became unavailable during a user script; the next call reconnects."
                ));
            } else {
                status.last_error = Some(message.clone());
                self.notices.lock().unwrap().push_back(format!("MCP server {name} became unavailable: {message}. Its tools are unavailable until recovery; the next call reconnects."));
            }
            return Err(anyhow::anyhow!(
                "MCP {name}: {message}; next call reconnects"
            ));
        }
        result
    }
    pub async fn catalog(
        &self,
        name: &str,
        cancel: &CancellationToken,
    ) -> Result<Vec<ToolDescriptor>> {
        Ok(serde_json::from_value(
            self.operate(name, None, cancel, None).await?,
        )?)
    }
    pub async fn call(
        &self,
        name: &str,
        tool: &str,
        args: Value,
        cancel: &CancellationToken,
    ) -> Result<Value> {
        self.operate(name, Some((tool, args)), cancel, None).await
    }
    pub(crate) async fn call_with_redactor(
        &self,
        name: &str,
        tool: &str,
        args: Value,
        cancel: &CancellationToken,
        redactor: Option<&crate::tools::SecretRedactor>,
    ) -> Result<Value> {
        self.operate(name, Some((tool, args)), cancel, redactor)
            .await
    }
    pub async fn shutdown(&self) {
        self.closing.store(true, Ordering::Release);
        let entries = self
            .entries
            .lock()
            .unwrap()
            .values()
            .cloned()
            .collect::<Vec<_>>();
        for entry in &entries {
            entry.epoch.lock().unwrap().cancel();
        }
        let workers = std::mem::take(&mut *self.workers.lock().unwrap());
        for task in workers {
            let _ = task.await;
        }
        for entry in entries {
            let mut c = entry.connection.lock().await;
            if let Some(mut client) = c.client.take() {
                client.shutdown().await;
            }
            c.tools.clear();
            let mut s = entry.status.lock().unwrap();
            s.connection_state = "disconnected".into();
            s.tool_count = 0;
        }
    }
}

struct ZeroizingArgs(Value, bool);

impl ZeroizingArgs {
    fn take(&mut self) -> Value {
        std::mem::take(&mut self.0)
    }
}

impl Drop for ZeroizingArgs {
    fn drop(&mut self) {
        if self.1 {
            zeroize_value_strings(&mut self.0);
        }
    }
}

pub(super) struct ZeroizeBuf(Vec<u8>);

impl ZeroizeBuf {
    pub(super) fn new(buf: Vec<u8>) -> Self {
        Self(buf)
    }

    pub(super) fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

pub(super) struct ZeroizeOptValue(Option<Value>);

impl ZeroizeOptValue {
    pub(super) fn new(val: Option<Value>) -> Self {
        Self(val)
    }

    pub(super) fn take(&mut self) -> Option<Value> {
        self.0.take()
    }
}

impl Drop for ZeroizeOptValue {
    fn drop(&mut self) {
        if let Some(v) = &mut self.0 {
            zeroize_value_strings(v);
        }
    }
}

impl Drop for ZeroizeBuf {
    fn drop(&mut self) {
        let cap = self.0.capacity();
        let ptr = self.0.as_mut_ptr();
        // SAFETY: `ptr` points to a valid allocation of `cap` bytes owned by `self.0`.
        unsafe {
            for i in 0..cap {
                std::ptr::write_volatile(ptr.add(i), 0);
            }
        }
        std::sync::atomic::compiler_fence(Ordering::SeqCst);
        self.0.clear();
    }
}

pub(super) fn zeroize_value_strings(value: &mut Value) {
    match value {
        Value::String(s) => {
            let mut bytes = std::mem::take(s).into_bytes();
            let cap = bytes.capacity();
            let ptr = bytes.as_mut_ptr();
            // SAFETY: `ptr` points to a valid allocation of `cap` bytes owned by `bytes`.
            unsafe {
                for i in 0..cap {
                    std::ptr::write_volatile(ptr.add(i), 0);
                }
            }
            std::sync::atomic::compiler_fence(Ordering::SeqCst);
            bytes.clear();
        }
        Value::Array(items) => {
            for item in items {
                zeroize_value_strings(item);
            }
        }
        Value::Object(map) => {
            for val in map.values_mut() {
                zeroize_value_strings(val);
            }
        }
        _ => {}
    }
}

/// What an MCP failure may say: a transport error only by category (its
/// URL can carry credentials); anything else, such as a server's JSON-RPC
/// error or a redirect target, as one bounded line without the credentials
/// the server's configuration sends (`provider_error::quote`).
fn failure<'a>(
    error: &anyhow::Error,
    sent: Credentials,
    resolved: impl IntoIterator<Item = &'a code_config::ResolvedMcp>,
    redactor: Option<&crate::tools::SecretRedactor>,
) -> String {
    if error.chain().any(|e| e.is::<reqwest::Error>()) {
        return "MCP network request failed".into();
    }
    let credentials = resolved
        .into_iter()
        .map(configured)
        .fold(sent, Credentials::and);
    crate::model::provider_error::quote_with(&error.to_string(), &credentials, redactor)
        .unwrap_or_else(|| "MCP call failed".into())
}

/// What an MCP server's configuration holds that its error must not repeat:
/// its URL (also as parsed, and its user info and query values), env and
/// header values, the headers read as a
/// request's are (schemes split off, Basic decoded). What its requests send,
/// URL user info included, is the client's to say (`McpClient::credentials`).
fn configured(resolved: &code_config::ResolvedMcp) -> Credentials {
    let mut headers = reqwest::Request::new(
        reqwest::Method::POST,
        reqwest::Url::parse("http://localhost/").unwrap(),
    );
    for (name, value) in &resolved.headers {
        if let (Ok(name), Ok(value)) = (
            reqwest::header::HeaderName::from_bytes(name.as_bytes()),
            reqwest::header::HeaderValue::from_bytes(value.as_bytes()),
        ) {
            headers.headers_mut().append(name, value);
        }
    }
    let url = resolved
        .url
        .as_deref()
        .and_then(|u| reqwest::Url::parse(u).ok());
    // The URL as parsed, and the secrets it holds: user info and query values.
    let parsed = url.iter().flat_map(|url| {
        let secrets = [url.username(), url.password().unwrap_or("")].map(str::to_owned);
        let query = url.query_pairs().map(|(_, value)| value.into_owned());
        [url.as_str().to_owned()]
            .into_iter()
            .chain(secrets)
            .chain(query)
    });
    let values: Vec<String> = resolved
        .url
        .iter()
        .cloned()
        .chain(parsed)
        .chain(resolved.env.values().cloned())
        .chain(resolved.headers.values().cloned())
        .collect();
    Credentials::sent(&headers, None).with(&values)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_server_error_is_one_bounded_line_without_configured_credentials() {
        let resolved = code_config::ResolvedMcp {
            transport: Transport::Http,
            command: None,
            args: vec![],
            env: [("TOKEN".into(), "env-secret-0042".into())].into(),
            url: Some("http://user:url-pass-0042@127.0.0.1:9/v1?key=query-secret-77".into()),
            headers: [("authorization".into(), "Bearer hdr-secret-0042".into())].into(),
            timeouts: Default::default(),
        };
        let reply: protocol::JsonRpcResponse = serde_json::from_value(serde_json::json!({
            "jsonrpc":"2.0", "id":1,
            "error":{"code":-32000, "data":{"echo":"SECRET PROMPT"}, "message":format!(
                "denied\u{202e} hdr-secret-0042 env-secret-0042 url-pass-0042 query%2Dsecret-77\r\n{}",
                "x".repeat(600)
            )},
        }))
        .unwrap();
        let error = reply.into_result().unwrap_err();
        let message = failure(&error, Credentials::default(), [&resolved], None);
        assert!(
            message.starts_with("MCP error -32000: denied [redacted] [redacted] "),
            "{message}"
        );
        assert_eq!(message.chars().count(), 200);
        assert!(
            !message.contains("SECRET") && !message.contains("secret"),
            "{message}"
        );
        // A redirect target the client refused is bounded the same way.
        let refused = anyhow::anyhow!("refusing MCP redirect to {}", "y".repeat(600));
        let message = failure(&refused, Credentials::default(), [&resolved], None);
        assert_eq!(message.chars().count(), 200);
        let message = failure(&anyhow::anyhow!(" \n "), Credentials::default(), [], None);
        assert_eq!(message, "MCP call failed");
    }

    /// What each remote transport authenticates with is read from the
    /// requests it builds, so the URL user info reqwest turns into a Basic
    /// header is redacted as sent, even a password reqwest drops.
    #[test]
    fn a_transports_credentials_are_those_of_the_requests_it_builds() {
        let headers: BTreeMap<String, String> =
            [("x-api-key".into(), "hdr-secret-0042".into())].into();
        for url in [
            "http://user-0042:url-pass-0042@127.0.0.1:9/mcp?key=query-secret-77",
            "http://user-0042:pa%FFss-0042@127.0.0.1:9/mcp",
        ] {
            let timeouts = transport::timeout::McpTimeouts::from_secs(5, 5);
            let clients: [Box<dyn McpClient>; 2] = [
                Box::new(
                    transport::http::HttpClient::new(url.into(), headers.clone(), timeouts)
                        .unwrap(),
                ),
                Box::new(
                    transport::sse::SseClient::new(url.into(), headers.clone(), timeouts).unwrap(),
                ),
            ];
            // The Basic header reqwest itself makes of this URL.
            let request = reqwest::Client::builder()
                .no_proxy()
                .build()
                .unwrap()
                .post(url)
                .build()
                .unwrap();
            let basic = request.headers()["authorization"]
                .to_str()
                .unwrap()
                .to_owned();
            for client in clients {
                let error = anyhow::anyhow!("denied {basic} hdr-secret-0042");
                let message = failure(&error, client.credentials(), [], None);
                assert_eq!(message, "denied [redacted] [redacted]", "{url}");
            }
        }
    }

    #[test]
    fn a_failure_redacts_the_connected_and_current_configuration_and_script_secrets() {
        let config = |token: &str| code_config::ResolvedMcp {
            transport: Transport::Http,
            command: None,
            args: vec![],
            env: Default::default(),
            url: Some("https://mcp.invalid/v1".into()),
            headers: [("authorization".into(), format!("Bearer {token}"))].into(),
            timeouts: Default::default(),
        };
        let (connected, current) = (config("old-token-0042"), config("new-token-0042"));
        let vault = |text: &str| text.replace("vault-secret-0042", "[secret]");
        let redactor = crate::tools::SecretRedactor::new(
            std::sync::Arc::new(vault),
            std::sync::Arc::new(|text: &str, _, _| (text.to_owned(), 0, 0)),
            std::sync::Arc::new(|| 0),
        )
        .with_spans(
            "[secret]",
            std::sync::Arc::new(|text: &str| {
                let needle = "vault-secret-0042";
                text.match_indices(needle)
                    .map(|(at, _)| (at, at + needle.len()))
                    .collect()
            }),
        );
        let pad = "x".repeat(170);
        let error = anyhow::anyhow!("{pad} old-token-0042 new-token-0042 vault%2Dsecret-0042 tail");
        let message = failure(
            &error,
            Credentials::default(),
            [&connected, &current],
            Some(&redactor),
        );
        assert!(
            !message.contains("token") && !message.contains("vault"),
            "{message}"
        );
        assert!(message.contains("[redacted] [redacted] [secr"), "{message}");
    }
}
