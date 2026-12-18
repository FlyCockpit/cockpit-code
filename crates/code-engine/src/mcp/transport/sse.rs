//! Cockpit's legacy SSE transport, using the engine's bounded incremental frame parser.
use super::timeout::{McpTimeouts, timeout_error};
use crate::mcp::protocol::*;
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use tokio::sync::mpsc;

pub struct SseClient {
    endpoint: String,
    headers: BTreeMap<String, String>,
    http: reqwest::Client,
    next_id: u64,
    post_url: Option<String>,
    rx: Option<mpsc::Receiver<Value>>,
    pump: Option<tokio::task::JoinHandle<()>>,
}
impl SseClient {
    pub fn new(
        endpoint: String,
        headers: BTreeMap<String, String>,
        timeouts: McpTimeouts,
    ) -> Result<Self> {
        Ok(Self {
            http: super::timeout::client(timeouts, &endpoint)?,
            endpoint,
            headers,
            next_id: 1,
            post_url: None,
            rx: None,
            pump: None,
        })
    }
    fn stream_request(&self) -> reqwest::RequestBuilder {
        let mut builder = self
            .http
            .get(&self.endpoint)
            .header("Accept", "text/event-stream");
        for (k, v) in &self.headers {
            builder = builder.header(k, v.as_bytes());
        }
        builder
    }
    fn post_request(&self, url: &str) -> reqwest::RequestBuilder {
        let mut builder = self
            .http
            .post(url)
            .header("content-type", "application/json");
        for (k, v) in &self.headers {
            builder = builder.header(k, v.as_bytes());
        }
        builder
    }
    async fn connect(&mut self) -> Result<()> {
        let response = self
            .stream_request()
            .send()
            .await
            .map_err(|e| timeout_error("MCP SSE connect", e))?;
        if !response.status().is_success() {
            bail!("MCP SSE HTTP {}", response.status());
        }
        let mut stream = response.bytes_stream();
        let mut parser = crate::model::sse::Parser::default();
        let mut pending = vec![];
        while self.post_url.is_none() {
            let chunk = stream
                .next()
                .await
                .context("MCP SSE ended before endpoint")??;
            for data in parser.push(&chunk)? {
                if self.post_url.is_none() {
                    let base = super::timeout::validate_remote_endpoint(&self.endpoint)?;
                    let target = base.join(&data).context("invalid MCP SSE endpoint")?;
                    if !super::timeout::same_origin(&base, &target) {
                        bail!("MCP SSE endpoint changed origin");
                    }
                    self.post_url = Some(target.into());
                } else if let Ok(value) = serde_json::from_str::<Value>(&data) {
                    pending.push(value);
                }
            }
        }
        let (tx, rx) = mpsc::channel(128);
        self.pump = Some(tokio::spawn(async move {
            for value in pending {
                if tx.send(value).await.is_err() {
                    return;
                }
            }
            while let Some(Ok(chunk)) = stream.next().await {
                let Ok(frames) = parser.push(&chunk) else {
                    return;
                };
                for data in frames {
                    if let Ok(value) = serde_json::from_str(&data)
                        && tx.send(value).await.is_err()
                    {
                        return;
                    }
                }
            }
        }));
        self.rx = Some(rx);
        Ok(())
    }
    async fn post_bytes(&self, payload: crate::mcp::ZeroizeBuf) -> Result<()> {
        let response = self
            .post_request(self.post_url.as_ref().context("MCP SSE not connected")?)
            .body(payload.as_bytes().to_vec())
            .send()
            .await
            .map_err(|e| timeout_error("MCP SSE POST", e))?;
        drop(payload);
        if !response.status().is_success() {
            bail!("MCP SSE POST HTTP {}", response.status());
        }
        Ok(())
    }
    async fn post(&self, mut value: Value) -> Result<()> {
        let payload = crate::mcp::ZeroizeBuf::new(serde_json::to_vec(&value)?);
        crate::mcp::zeroize_value_strings(&mut value);
        self.post_bytes(payload).await
    }
    async fn request(&mut self, method: &str, params: Option<Value>) -> Result<Value> {
        let mut params_guard = crate::mcp::ZeroizeOptValue::new(params);
        if self.post_url.is_none() {
            self.connect().await?;
        }
        let id = self.next_id;
        self.next_id += 1;
        let mut req = JsonRpcRequest::new(id, method, params_guard.take());
        let payload = crate::mcp::ZeroizeBuf::new(serde_json::to_vec(&req)?);
        if let Some(v) = &mut req.params {
            crate::mcp::zeroize_value_strings(v);
        }
        self.post_bytes(payload).await?;
        let rx = self.rx.as_mut().context("MCP SSE receiver missing")?;
        while let Some(value) = rx.recv().await {
            if response_id(&value) == Some(id) {
                return serde_json::from_value::<JsonRpcResponse>(value)?.into_result();
            }
        }
        bail!("MCP SSE stream ended before response")
    }
    /// Stops the event pump and forgets the session; the next request reconnects.
    async fn disconnect(&mut self) {
        if let Some(task) = self.pump.take() {
            task.abort();
            let _ = task.await;
        }
        self.rx = None;
        self.post_url = None;
    }
}
impl Drop for SseClient {
    fn drop(&mut self) {
        if let Some(pump) = self.pump.take() {
            pump.abort();
        }
    }
}
#[async_trait]
impl McpClient for SseClient {
    fn credentials(&self) -> crate::model::provider_error::Credentials {
        let post = self.post_url.as_deref().map(|url| self.post_request(url));
        sent([self.stream_request()].into_iter().chain(post))
    }
    async fn shutdown(&mut self) {
        self.disconnect().await;
    }
    async fn initialize(&mut self) -> Result<()> {
        self.request("initialize", Some(initialize_params()))
            .await?;
        self.post(json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
            .await
    }
    async fn list_tools(&mut self) -> Result<Vec<ToolDescriptor>> {
        let mut tools = vec![];
        let mut params = None;
        let mut cursors = std::collections::BTreeSet::new();
        loop {
            let value = self.request("tools/list", params).await?;
            tools.extend(parse_tools_list(&value)?);
            let Some(cursor) = value["nextCursor"].as_str() else {
                return Ok(tools);
            };
            if !cursors.insert(cursor.to_owned()) || cursors.len() > 1000 {
                bail!("MCP tools/list cursor loop or too many pages");
            }
            params = Some(json!({"cursor":cursor}));
        }
    }
    async fn call_tool(&mut self, name: &str, args: Value) -> Result<Value> {
        self.request("tools/call", Some(json!({"name":name,"arguments":args})))
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn pending_id_only_matches_responses_from_event_queue() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0; 8192];
            let mut request = Vec::new();
            loop {
                let count = socket.read(&mut buf).await.unwrap();
                assert!(count > 0);
                request.extend_from_slice(&buf[..count]);
                if request.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
                    break;
                }
            }
            socket
                .write_all(
                    b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
        });
        let mut client = SseClient::new(
            endpoint.clone(),
            BTreeMap::new(),
            McpTimeouts::from_secs(5, 5),
        )
        .unwrap();
        let (tx, rx) = mpsc::channel(4);
        client.post_url = Some(endpoint);
        client.rx = Some(rx);
        for value in [
            json!({"id":1,"method":"sampling/createMessage"}),
            json!({"id":1}),
            json!({"id":1,"result":{"ok":true}}),
        ] {
            tx.send(value).await.unwrap();
        }
        assert_eq!(
            client.request("tools/list", None).await.unwrap(),
            json!({"ok":true})
        );
        server.await.unwrap();
    }
}
