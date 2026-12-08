//! JSON-RPC plumbing: the single stdout writer and the outbound request
//! registry (`session/request_permission`, `elicitation/create`).
//!
//! The registry keeps Cockpit's bounds (64 live outbound requests) and its
//! closed-connection rule: every pending request resolves with an error when
//! the peer disconnects, so no engine approval or question waits forever.
//! Cockpit's daemon attention states are not needed: the engine owns the
//! approval and question records.

use crate::codec::{MAX_FRAME_BYTES, prepare_outbound_with_limit};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::{Notify, mpsc, oneshot};

/// Live outbound requests at once (Cockpit `ACP_OUTBOUND_PERMISSION_MAX_ENTRIES_V1`).
pub const MAX_OUTBOUND: usize = 64;

pub const INVALID_PARAMS: i64 = -32602;
pub const METHOD_NOT_FOUND: i64 = -32601;
pub const INTERNAL: i64 = -32603;
pub const NOT_FOUND: i64 = -32002;
/// `session/load` hit a held lock; `data` names the fork and claim options.
pub const SESSION_LOCKED: i64 = -32050;

#[derive(Debug, Clone)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    pub data: Option<Value>,
}

impl RpcError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }
    pub fn params(message: impl Into<String>) -> Self {
        Self::new(INVALID_PARAMS, message)
    }
    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(INTERNAL, message)
    }
    fn closed() -> Self {
        Self::internal("ACP connection closed")
    }
}

pub type Reply = Result<Value, RpcError>;

enum OutSender {
    Unbounded(mpsc::UnboundedSender<String>),
    Bounded {
        tx: mpsc::Sender<String>,
        queued_bytes: Arc<AtomicUsize>,
        max_queued_bytes: usize,
    },
}

pub struct Out {
    tx: OutSender,
    pending: Mutex<HashMap<u64, oneshot::Sender<Reply>>>,
    next: AtomicU64,
    closed: AtomicBool,
    closed_notify: Notify,
    max_outbound_bytes: usize,
}

/// Decrements the outbound byte budget when a frame leaves the bounded writer queue.
#[derive(Clone)]
pub struct OutboundBudget {
    queued_bytes: Arc<AtomicUsize>,
}

impl OutboundBudget {
    pub fn release(&self, frame_bytes: usize) {
        self.queued_bytes
            .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                Some(cur.saturating_sub(frame_bytes))
            })
            .ok();
    }
}

/// Removes an outbound request when its wait ends.
struct Registered<'a> {
    out: &'a Out,
    id: u64,
}
impl Drop for Registered<'_> {
    fn drop(&mut self) {
        self.out.pending.lock().unwrap().remove(&self.id);
    }
}

/// Removes an owned outbound request when its wait ends or is dropped.
struct OwnedRegistered {
    out: Arc<Out>,
    id: u64,
}
impl Drop for OwnedRegistered {
    fn drop(&mut self) {
        self.out.pending.lock().unwrap().remove(&self.id);
    }
}

/// An outbound JSON-RPC request that has already been registered and enqueued
/// synchronously on [`Out`], ready to be awaited outside any transport lock.
pub struct PendingRequest<'a> {
    _registered: Registered<'a>,
    rx: oneshot::Receiver<Reply>,
}

impl PendingRequest<'_> {
    pub async fn wait(self) -> Reply {
        self.rx.await.unwrap_or_else(|_| Err(RpcError::closed()))
    }
}

/// Owned equivalent of [`PendingRequest`] so callers can enqueue a request
/// synchronously under a lock and await its reply inside a spawned task.
pub struct OwnedPendingRequest {
    _registered: OwnedRegistered,
    rx: oneshot::Receiver<Reply>,
}

impl OwnedPendingRequest {
    pub async fn wait(self) -> Reply {
        self.rx.await.unwrap_or_else(|_| Err(RpcError::closed()))
    }
}

impl Out {
    pub fn new(tx: mpsc::UnboundedSender<String>) -> Self {
        Self::new_with_options(tx, 0, MAX_FRAME_BYTES)
    }

    /// Client-side writer starting request IDs at `start_id` with an explicit byte cap.
    pub fn new_with_options(
        tx: mpsc::UnboundedSender<String>,
        start_id: u64,
        max_outbound_bytes: usize,
    ) -> Self {
        Self {
            tx: OutSender::Unbounded(tx),
            pending: Mutex::new(HashMap::new()),
            next: AtomicU64::new(start_id),
            closed: AtomicBool::new(false),
            closed_notify: Notify::new(),
            max_outbound_bytes,
        }
    }

    /// Client-side writer backed by a bounded message AND byte-budgeted queue so
    /// a stalled child that stops reading stdin cannot exhaust host memory.
    pub fn new_bounded(
        tx: mpsc::Sender<String>,
        start_id: u64,
        max_outbound_bytes: usize,
        max_queued_bytes: usize,
    ) -> (Self, OutboundBudget) {
        let queued_bytes = Arc::new(AtomicUsize::new(0));
        let budget = OutboundBudget {
            queued_bytes: Arc::clone(&queued_bytes),
        };
        let out = Self {
            tx: OutSender::Bounded {
                tx,
                queued_bytes,
                max_queued_bytes,
            },
            pending: Mutex::new(HashMap::new()),
            next: AtomicU64::new(start_id),
            closed: AtomicBool::new(false),
            closed_notify: Notify::new(),
            max_outbound_bytes,
        };
        (out, budget)
    }

    /// Whether the outbound connection has been closed (explicitly or via
    /// queue/byte-budget exhaustion).
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// Completes once [`Out::close`] has been called (immediately if already closed).
    pub async fn wait_closed(&self) {
        loop {
            let notified = self.closed_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.closed.load(Ordering::Acquire) {
                return;
            }
            notified.await;
        }
    }

    fn write(&self, value: Value) -> Result<(), RpcError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(RpcError::closed());
        }
        let text = value.to_string();
        prepare_outbound_with_limit(&text, self.max_outbound_bytes).map_err(|e| {
            eprintln!("acp: dropped outbound frame: {e}");
            RpcError::internal(format!("invalid outbound frame: {e}"))
        })?;
        match &self.tx {
            OutSender::Unbounded(tx) => tx.send(text).map_err(|_| RpcError::closed()),
            OutSender::Bounded {
                tx,
                queued_bytes,
                max_queued_bytes,
            } => {
                let len = text.len();
                let reserved =
                    queued_bytes.try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                        let next = cur.checked_add(len)?;
                        (next <= *max_queued_bytes).then_some(next)
                    });
                if reserved.is_err() {
                    self.close();
                    return Err(RpcError::internal("outbound writer byte budget exhausted"));
                }
                if let Err(err) = tx.try_send(text) {
                    queued_bytes
                        .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                            Some(cur.saturating_sub(len))
                        })
                        .ok();
                    self.close();
                    return Err(match err {
                        mpsc::error::TrySendError::Full(_) => {
                            RpcError::internal("outbound writer queue full")
                        }
                        mpsc::error::TrySendError::Closed(_) => RpcError::closed(),
                    });
                }
                Ok(())
            }
        }
    }

    /// Unchecked send; `run` uses an empty string as the writer's stop sentinel.
    pub(crate) fn raw_send(&self, frame: String) -> Result<(), ()> {
        match &self.tx {
            OutSender::Unbounded(tx) => tx.send(frame).map_err(|_| ()),
            OutSender::Bounded { tx, .. } => tx.try_send(frame).map_err(|_| ()),
        }
    }

    /// Enqueue the empty-string stop sentinel so the writer thread exits cleanly.
    pub fn send_stop_sentinel(&self) {
        match &self.tx {
            OutSender::Unbounded(tx) => {
                let _ = tx.send(String::new());
            }
            OutSender::Bounded { tx, .. } => {
                let _ = tx.try_send(String::new());
            }
        }
    }

    pub fn respond(&self, id: &Value, result: Value) {
        let _ = self.write(json!({"jsonrpc": "2.0", "id": id, "result": result}));
    }

    pub fn fail(&self, id: &Value, error: RpcError) {
        let mut body = json!({"code": error.code, "message": error.message});
        if let Some(data) = error.data {
            body["data"] = data;
        }
        let _ = self.write(json!({"jsonrpc": "2.0", "id": id, "error": body}));
    }

    pub fn reply(&self, id: &Value, reply: Reply) {
        match reply {
            Ok(result) => self.respond(id, result),
            Err(error) => self.fail(id, error),
        }
    }

    pub fn notify(&self, method: &str, params: Value) {
        let _ = self.write(json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }

    /// Send a JSON-RPC notification without a `params` field (e.g. Codex `initialized`).
    pub fn notify_empty(&self, method: &str) -> Result<(), RpcError> {
        self.write(json!({"jsonrpc": "2.0", "method": method}))
    }

    /// Send a JSON-RPC notification and surface channel/frame errors to the caller.
    pub fn try_notify(&self, method: &str, params: Value) -> Result<(), RpcError> {
        self.write(json!({"jsonrpc": "2.0", "method": method, "params": params}))
    }

    /// One `session/update` notification.
    pub fn update(&self, session_id: &str, update: Value) {
        let params = json!({"sessionId": session_id, "update": update});
        conforms::<agent_client_protocol_schema::v1::SessionNotification>(
            "session/update",
            &params,
        );
        self.notify("session/update", params);
    }

    fn register_and_write(
        &self,
        method: &str,
        params: Value,
    ) -> Result<(u64, oneshot::Receiver<Reply>), RpcError> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        {
            let mut pending = self.pending.lock().unwrap();
            // Registration and close's drain must share this lock, so a
            // request can never slip into the registry after it was drained.
            if self.closed.load(Ordering::Acquire) {
                return Err(RpcError::closed());
            }
            if pending.len() >= MAX_OUTBOUND {
                return Err(RpcError::internal("outbound_request_capacity_exhausted"));
            }
            pending.insert(id, tx);
        }
        if let Err(err) =
            self.write(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
        {
            self.pending.lock().unwrap().remove(&id);
            return Err(err);
        }
        Ok((id, rx))
    }

    /// Synchronously register and enqueue an outbound JSON-RPC request so callers
    /// can serialize dispatch with state/drain locks before awaiting the reply.
    pub fn start_request(
        &self,
        method: &str,
        params: Value,
    ) -> Result<PendingRequest<'_>, RpcError> {
        let (id, rx) = self.register_and_write(method, params)?;
        Ok(PendingRequest {
            _registered: Registered { out: self, id },
            rx,
        })
    }

    /// Owned equivalent of [`Out::start_request`] for spawned tasks.
    pub fn start_request_owned(
        self: &Arc<Self>,
        method: &str,
        params: Value,
    ) -> Result<OwnedPendingRequest, RpcError> {
        let (id, rx) = self.register_and_write(method, params)?;
        Ok(OwnedPendingRequest {
            _registered: OwnedRegistered {
                out: Arc::clone(self),
                id,
            },
            rx,
        })
    }

    /// Send a request to the client and wait for its response.
    pub async fn request(&self, method: &str, params: Value) -> Reply {
        self.start_request(method, params)?.wait().await
    }

    #[cfg(test)]
    pub fn waiting(&self) -> usize {
        self.pending.lock().unwrap().len()
    }

    /// Route a response frame to its waiting request; unknown ids are ignored.
    pub fn on_response(&self, frame: &Value) {
        let Some(id) = frame.get("id").and_then(Value::as_u64) else {
            return;
        };
        let Some(tx) = self.pending.lock().unwrap().remove(&id) else {
            return;
        };
        let reply = match frame.get("error").filter(|v| !v.is_null()) {
            Some(error) => Err(RpcError {
                code: error["code"].as_i64().unwrap_or(INTERNAL),
                message: error["message"].as_str().unwrap_or("error").to_string(),
                data: error.get("data").cloned(),
            }),
            None => Ok(frame.get("result").cloned().unwrap_or(Value::Null)),
        };
        let _ = tx.send(reply);
    }

    /// The peer is gone: fail every pending request, refuse all future writes,
    /// and wake any `wait_closed` listeners.
    pub fn close(&self) {
        let mut pending = self.pending.lock().unwrap();
        self.closed.store(true, Ordering::Release);
        for (_, tx) in pending.drain() {
            let _ = tx.send(Err(RpcError::closed()));
        }
        drop(pending);
        self.closed_notify.notify_waiters();
    }
}

/// Debug builds check outbound payloads against the pinned ACP schema types,
/// reporting mismatches on stderr (stdout carries protocol frames only).
pub fn conforms<T: DeserializeOwned>(what: &str, value: &Value) {
    if cfg!(debug_assertions)
        && let Err(e) = serde_json::from_value::<T>(value.clone())
    {
        eprintln!("acp: {what} does not match the ACP v1 schema: {e}");
    }
}

/// Decode request params with the pinned ACP schema type.
pub fn decode<T: DeserializeOwned>(params: &Value) -> Result<T, RpcError> {
    serde_json::from_value(params.clone()).map_err(|e| RpcError::params(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::Arc, time::Duration};
    use tokio::time::timeout;

    const DEADLINE: Duration = Duration::from_secs(2);

    #[tokio::test]
    async fn failed_channel_write_removes_the_pending_request() {
        let (tx, rx) = mpsc::unbounded_channel();
        let out = Out::new(tx);
        drop(rx);

        let error = timeout(DEADLINE, out.request("test", Value::Null))
            .await
            .expect("failed write must not hang")
            .unwrap_err();
        assert_eq!(error.message, "ACP connection closed");
        assert!(out.pending.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn invalid_frame_removes_the_pending_request() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let out = Out::new(tx);
        let oversized = Value::String("x".repeat(crate::codec::MAX_FRAME_BYTES));

        let error = timeout(DEADLINE, out.request("test", oversized))
            .await
            .expect("rejected frame must not hang")
            .unwrap_err();
        assert!(error.message.contains("invalid outbound frame"));
        assert!(out.pending.lock().unwrap().is_empty());
        assert!(rx.try_recv().is_err());
        // A rejected request does not poison the connection.
        let request = out.request("test", Value::Null);
        let response = async {
            let frame: Value = serde_json::from_str(&rx.recv().await.unwrap()).unwrap();
            out.on_response(&json!({"id": frame["id"], "result": "ok"}));
        };
        let (reply, ()) = timeout(DEADLINE, async { tokio::join!(request, response) })
            .await
            .expect("next valid request must complete");
        assert_eq!(reply.unwrap(), json!("ok"));
        assert!(out.pending.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn request_after_close_fails_promptly_without_sending() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let out = Out::new(tx);
        out.close();

        let error = timeout(DEADLINE, out.request("test", Value::Null))
            .await
            .expect("request after close must not hang")
            .unwrap_err();
        assert_eq!(error.message, "ACP connection closed");
        assert!(out.pending.lock().unwrap().is_empty());
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn close_drains_requests_registered_before_it() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let out = Arc::new(Out::new(tx));
        let requester = out.clone();
        let request = tokio::spawn(async move { requester.request("test", Value::Null).await });
        timeout(DEADLINE, rx.recv())
            .await
            .expect("request must be sent")
            .unwrap();
        assert_eq!(out.pending.lock().unwrap().len(), 1);

        out.close();
        let error = timeout(DEADLINE, request)
            .await
            .expect("close must release the waiter")
            .unwrap()
            .unwrap_err();
        assert_eq!(error.message, "ACP connection closed");
        assert!(out.pending.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn bounded_exhaustion_closes_out_rejects_future_writes_and_wakes_waiters() {
        let (tx, _rx) = mpsc::channel(4);
        let (out, _budget) = Out::new_bounded(tx, 1, 1024, 128);
        let out = Arc::new(out);
        let waiter_out = Arc::clone(&out);
        let waiter = tokio::spawn(async move {
            waiter_out.wait_closed().await;
        });

        let err = out
            .try_notify("big", json!({"data": "x".repeat(200)}))
            .unwrap_err();
        assert!(err.message.contains("exhausted"));
        assert!(out.is_closed());
        timeout(DEADLINE, waiter)
            .await
            .expect("wait_closed must wake on exhaustion")
            .unwrap();

        // Subsequent smaller notifications must also be rejected once closed.
        let after = out.try_notify("tiny", json!({})).unwrap_err();
        assert_eq!(after.message, "ACP connection closed");
    }
}
