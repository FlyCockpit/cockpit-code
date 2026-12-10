//! Deterministic fake `codex app-server --stdio` binary for integration & Boat E2E tests.
//!
//! Exercises `initialize`, `initialized`, `thread/start` (verifying dotted
//! `config["mcp_servers.cockpit-code-mcp"]`), `turn/start` (verifying
//! `approvalPolicy == "untrusted"` and `approvalsReviewer == "user"`), all four
//! approval request RPCs, `turn/steer`, `turn/interrupt`, and `thread/unsubscribe`.

use serde_json::{Value, json};
use std::{
    collections::HashMap,
    io::{self, BufRead, Read, Write},
    net::TcpStream,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    time::Duration,
};

struct RelayTarget {
    url: String,
    auth: String,
}

fn send_frame(out: &Arc<Mutex<io::Stdout>>, value: &Value) {
    let mut guard = out.lock().unwrap();
    let _ = writeln!(guard, "{value}");
    let _ = guard.flush();
}

fn main() {
    let stdout = Arc::new(Mutex::new(io::stdout()));
    let relay: Arc<Mutex<Option<RelayTarget>>> = Arc::new(Mutex::new(None));
    let interrupted = Arc::new(AtomicBool::new(false));
    let steered: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let next_req_id = Arc::new(AtomicU64::new(500));
    let pending: Arc<Mutex<HashMap<u64, mpsc::Sender<Value>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let turn_seq = AtomicU64::new(1);

    let stdin = io::stdin();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let Ok(frame) = serde_json::from_str::<Value>(&line) else {
            continue;
        };

        if frame.get("method").is_none()
            && let Some(id) = frame.get("id").and_then(Value::as_u64)
        {
            if let Some(tx) = pending.lock().unwrap().remove(&id) {
                let _ = tx.send(frame);
            }
            continue;
        }

        let method = frame.get("method").and_then(Value::as_str).unwrap_or("");
        let id = frame.get("id").cloned();
        let params = frame.get("params").cloned().unwrap_or(Value::Null);

        match method {
            "initialize" => {
                if let Some(id) = id {
                    // Omit "jsonrpc" to mirror real codex app-server replies.
                    send_frame(
                        &stdout,
                        &json!({
                            "id": id,
                            "result": {
                                "userAgent": "fake-codex-app-server/0.172.0",
                                "platformOs": "linux"
                            }
                        }),
                    );
                }
            }
            "initialized" => {}
            "model/list" => {
                if let Some(id) = id {
                    send_frame(
                        &stdout,
                        &json!({
                            "id": id,
                            "result": {
                                "data": [
                                    {
                                        "id": "gpt-6.2-sol",
                                        "model": "gpt-6.2-sol",
                                        "displayName": "GPT-6.2-Sol",
                                        "description": "Fast test codex model",
                                        "hidden": false,
                                        "isDefault": true,
                                        "defaultReasoningEffort": "medium",
                                        "supportedReasoningEfforts": [
                                            { "reasoningEffort": "low" },
                                            { "reasoningEffort": "medium" },
                                            { "reasoningEffort": "high" }
                                        ]
                                    },
                                    {
                                        "id": "gpt-6.2-astra",
                                        "model": "gpt-6.2-astra",
                                        "displayName": "GPT-6.2-Astra",
                                        "description": "Deep test codex model",
                                        "hidden": false,
                                        "isDefault": false
                                    }
                                ]
                            }
                        }),
                    );
                }
            }
            "thread/start" => {
                if let Some(mcp_cfg) = params
                    .get("config")
                    .and_then(|c| c.get("mcp_servers.cockpit-code-mcp"))
                {
                    let url = mcp_cfg
                        .get("url")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let auth = mcp_cfg
                        .pointer("/http_headers/Authorization")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    if !url.is_empty() {
                        *relay.lock().unwrap() = Some(RelayTarget { url, auth });
                    }
                }
                if let Some(id) = id {
                    send_frame(
                        &stdout,
                        &json!({
                            "id": id,
                            "result": { "thread": { "id": "thr-1" } }
                        }),
                    );
                }
            }
            "thread/unsubscribe" => {
                if let Some(id) = id {
                    send_frame(&stdout, &json!({ "id": id, "result": {} }));
                }
            }
            "turn/steer" => {
                let text = extract_input_text(&params);
                let expected_tid = params
                    .get("expectedTurnId")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if let Ok(log_path) = std::env::var("FAKE_CODEX_STEER_LOG")
                    && let Ok(mut f) = std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(&log_path)
                {
                    let _ = writeln!(f, "{expected_tid}|{text}");
                }
                if let Ok(arrived_path) = std::env::var("FAKE_CODEX_STEER_ARRIVED_FILE") {
                    let _ = std::fs::write(&arrived_path, "arrived");
                }
                if let Ok(release_path) = std::env::var("FAKE_CODEX_STEER_RELEASE_FILE") {
                    while !std::path::Path::new(&release_path).exists() {
                        if interrupted.load(Ordering::SeqCst) {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(10));
                    }
                }
                match std::env::var("FAKE_CODEX_STEER_MODE").as_deref() {
                    Ok("internal_error") => {
                        if let Some(id) = id {
                            send_frame(
                                &stdout,
                                &json!({
                                    "id": id,
                                    "error": { "code": -32603, "message": "ambiguous internal error during codex turn/steer" }
                                }),
                            );
                        }
                    }
                    Ok("eof") => {
                        std::process::exit(0);
                    }
                    Ok("hang") => {}
                    _ => {
                        steered.lock().unwrap().push(text);
                        if let Some(id) = id {
                            send_frame(
                                &stdout,
                                &json!({ "id": id, "result": { "accepted": true } }),
                            );
                        }
                    }
                }
            }
            "turn/interrupt" => {
                interrupted.store(true, Ordering::SeqCst);
                if let Some(id) = id {
                    send_frame(&stdout, &json!({ "id": id, "result": {} }));
                }
            }
            "turn/start" => {
                let policy = params
                    .get("approvalPolicy")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let reviewer = params
                    .get("approvalsReviewer")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if policy != "untrusted" || reviewer != "user" {
                    if let Some(id) = id {
                        send_frame(
                            &stdout,
                            &json!({
                                "id": id,
                                "error": {
                                    "code": -32602,
                                    "message": format!("expected untrusted/user, got {policy}/{reviewer}")
                                }
                            }),
                        );
                    }
                    continue;
                }

                let turn_id = format!("turn-{}", turn_seq.fetch_add(1, Ordering::SeqCst));
                let text = extract_input_text(&params);
                interrupted.store(false, Ordering::SeqCst);
                if let Ok(started_path) = std::env::var("FAKE_CODEX_TURN_START_ARRIVED_FILE") {
                    let _ = std::fs::write(&started_path, &turn_id);
                }
                if let Ok(release_path) = std::env::var("FAKE_CODEX_TURN_START_RELEASE_FILE") {
                    while !std::path::Path::new(&release_path).exists() {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                }
                if let Some(id) = id {
                    send_frame(
                        &stdout,
                        &json!({ "id": id, "result": { "turn": { "id": turn_id } } }),
                    );
                }

                let out = Arc::clone(&stdout);
                let relay_arc = Arc::clone(&relay);
                let interrupted_arc = Arc::clone(&interrupted);
                let steered_arc = Arc::clone(&steered);
                let next_id = Arc::clone(&next_req_id);
                let pending_arc = Arc::clone(&pending);
                std::thread::spawn(move || {
                    send_frame(
                        &out,
                        &json!({
                            "method": "turn/started",
                            "params": { "threadId": "thr-1", "turn": { "id": turn_id } }
                        }),
                    );

                    let call_client = |method: &str, req_params: Value| -> Value {
                        let cid = next_id.fetch_add(1, Ordering::SeqCst);
                        let (tx, rx) = mpsc::channel();
                        pending_arc.lock().unwrap().insert(cid, tx);
                        send_frame(
                            &out,
                            &json!({ "id": cid, "method": method, "params": req_params }),
                        );
                        rx.recv_timeout(Duration::from_secs(10))
                            .unwrap_or_else(|_| json!({"error":{"message":"timeout"}}))
                    };

                    let mut out_text = String::new();

                    if text.contains("ALL_APPROVALS") {
                        // Emit item/started BEFORE requestApproval (mirrors real Codex app-server)
                        // to verify gated items are never falsely flagged as NotGated.
                        send_frame(
                            &out,
                            &json!({
                                "method": "item/started",
                                "params": {
                                    "threadId": "thr-1",
                                    "turnId": turn_id,
                                    "item": { "id": "cmd-1", "type": "commandExecution", "command": "ls -la" }
                                }
                            }),
                        );
                        let r1 = call_client(
                            "item/commandExecution/requestApproval",
                            json!({ "threadId": "thr-1", "turnId": turn_id, "itemId": "cmd-1", "command": "ls -la" }),
                        );
                        let r2 = call_client(
                            "item/fileChange/requestApproval",
                            json!({ "threadId": "thr-1", "turnId": turn_id, "itemId": "fc-1", "changes": [{ "path": "a.txt" }] }),
                        );
                        let r3 = call_client(
                            "item/permissions/requestApproval",
                            json!({ "threadId": "thr-1", "turnId": turn_id, "itemId": "p-1", "reason": "network", "permissions": { "network": true } }),
                        );
                        let r4 = call_client(
                            "mcpServer/elicitation/request",
                            json!({ "threadId": "thr-1", "turnId": turn_id, "serverName": "docs", "message": "confirm", "elicitationId": "el-1" }),
                        );
                        out_text.push_str(&format!(
                            "cmd={},fc={},perm_net={},elicit={};",
                            r1.pointer("/result/decision")
                                .and_then(Value::as_str)
                                .unwrap_or("?"),
                            r2.pointer("/result/decision")
                                .and_then(Value::as_str)
                                .unwrap_or("?"),
                            r3.pointer("/result/permissions/network")
                                .and_then(Value::as_bool)
                                .unwrap_or(false),
                            r4.pointer("/result/action")
                                .and_then(Value::as_str)
                                .unwrap_or("?"),
                        ));
                    }

                    if text.contains("UNGATED") {
                        send_frame(
                            &out,
                            &json!({
                                "method": "item/completed",
                                "params": {
                                    "threadId": "thr-1",
                                    "turnId": turn_id,
                                    "item": { "id": "cmd-ungated", "type": "commandExecution", "command": "cat secret", "status": "completed" }
                                }
                            }),
                        );
                        out_text.push_str("ungated=done;");
                    }

                    if text.contains("MCP_RELAY") {
                        let target = relay_arc
                            .lock()
                            .unwrap()
                            .as_ref()
                            .map(|t| (t.url.clone(), t.auth.clone()));
                        if let Some((url, auth)) = target {
                            let res = http_post_json(
                                &url,
                                &auth,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "id": 1,
                                    "method": "tools/call",
                                    "params": { "name": "script", "arguments": { "code": "mcp.docs.codex_ping()" } }
                                }),
                            );
                            let txt = res
                                .pointer("/result/content/0/text")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            out_text.push_str(&format!("relay={txt};"));
                        } else {
                            out_text.push_str("relay=missing;");
                        }
                    }

                    if text.contains("MCP_HEARTBEAT") {
                        let target = relay_arc
                            .lock()
                            .unwrap()
                            .as_ref()
                            .map(|t| (t.url.clone(), t.auth.clone()));
                        if let Some((url, auth)) = target {
                            let res = http_post_json(
                                &url,
                                &auth,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "id": 2,
                                    "method": "tools/call",
                                    "params": {
                                        "name": "heartbeat",
                                        "arguments": {
                                            "action": "set",
                                            "intervalSecs": 300,
                                            "maxDurationSecs": 3600,
                                            "count": 1,
                                            "label": "codex-root-hb"
                                        }
                                    }
                                }),
                            );
                            let txt = res
                                .pointer("/result/content/0/text")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            out_text.push_str(&format!("hb={txt};"));
                        } else {
                            out_text.push_str("hb=missing;");
                        }
                    }

                    if text.contains("INC2_CODEX_STREAMING") {
                        send_frame(
                            &out,
                            &json!({
                                "method": "item/reasoning/summaryTextDelta",
                                "params": {
                                    "threadId": "thr-1",
                                    "turnId": turn_id,
                                    "delta": "Codex thinking carefully before running a check."
                                }
                            }),
                        );
                        send_frame(
                            &out,
                            &json!({
                                "method": "item/agentMessage/delta",
                                "params": {
                                    "threadId": "thr-1",
                                    "turnId": turn_id,
                                    "delta": "Inspecting `Cargo.toml` now."
                                }
                            }),
                        );
                        send_frame(
                            &out,
                            &json!({
                                "method": "item/started",
                                "params": {
                                    "threadId": "thr-1",
                                    "turnId": turn_id,
                                    "item": {
                                        "id": "codex-web-1",
                                        "type": "webSearch",
                                        "query": "rust kmp"
                                    }
                                }
                            }),
                        );
                        send_frame(
                            &out,
                            &json!({
                                "method": "item/completed",
                                "params": {
                                    "threadId": "thr-1",
                                    "turnId": turn_id,
                                    "item": {
                                        "id": "codex-web-1",
                                        "type": "webSearch",
                                        "query": "rust kmp",
                                        "status": "completed"
                                    }
                                }
                            }),
                        );
                        for i in 0..300 {
                            send_frame(
                                &out,
                                &json!({
                                    "method": "item/agentMessage/delta",
                                    "params": {
                                        "threadId": "thr-1",
                                        "turnId": turn_id,
                                        "delta": if i == 0 {
                                            "Done! `[0]`".to_owned()
                                        } else {
                                            format!("[{i}]")
                                        }
                                    }
                                }),
                            );
                        }
                        send_frame(
                            &out,
                            &json!({
                                "method": "turn/completed",
                                "params": {
                                    "threadId": "thr-1",
                                    "turn": { "id": turn_id, "status": "completed" }
                                }
                            }),
                        );
                        return;
                    }

                    if text.contains("INC4_CODEX_TOOLS") {
                        for (method, item) in [
                            (
                                "item/started",
                                json!({
                                    "id": "codex-ws-1", "type": "webSearch",
                                    "query": "cockpit code harness"
                                }),
                            ),
                            (
                                "item/completed",
                                json!({
                                    "id": "codex-ws-1", "type": "webSearch",
                                    "status": "completed", "query": "cockpit code harness"
                                }),
                            ),
                            (
                                "item/completed",
                                json!({
                                    "id": "codex-cmd-1", "type": "commandExecution",
                                    "status": "completed", "command": "git status --short",
                                    "aggregatedOutput": "M Cargo.toml", "exitCode": 0
                                }),
                            ),
                            (
                                "item/completed",
                                json!({
                                    "id": "codex-fc-1", "type": "fileChange",
                                    "status": "completed",
                                    "changes": [{ "path": "Cargo.toml", "kind": "update" }]
                                }),
                            ),
                        ] {
                            send_frame(
                                &out,
                                &json!({
                                    "method": method,
                                    "params": { "threadId": "thr-1", "turnId": turn_id, "item": item }
                                }),
                            );
                        }
                        send_frame(
                            &out,
                            &json!({
                                "method": "item/agentMessage/delta",
                                "params": { "threadId": "thr-1", "turnId": turn_id, "delta": "INC4_CODEX_OK" }
                            }),
                        );
                        send_frame(
                            &out,
                            &json!({
                                "method": "turn/completed",
                                "params": { "threadId": "thr-1", "turn": { "id": turn_id, "status": "completed" } }
                            }),
                        );
                        return;
                    }

                    if text.contains("INC5_CODEX_SUBAGENT") {
                        let start_args = json!({
                            "action": "start",
                            "harness": "copilot",
                            "title": "Inspect workspace",
                            "prompt": "CHILD_ACP_PROMPT"
                        });
                        // Codex protocol wrapper for cockpit-code-mcp.agents(action="start") — must be folded.
                        send_frame(
                            &out,
                            &json!({
                                "method": "item/started",
                                "params": { "threadId": "thr-1", "turnId": turn_id, "item": {
                                    "id": "codex-inc5-wrap", "type": "mcpToolCall",
                                    "server": "cockpit-code-mcp", "tool": "agents", "arguments": start_args
                                }}
                            }),
                        );
                        if let Some((url, auth)) = relay_arc
                            .lock()
                            .unwrap()
                            .as_ref()
                            .map(|t| (t.url.clone(), t.auth.clone()))
                        {
                            let _ = http_post_json(
                                &url,
                                &auth,
                                &json!({
                                    "jsonrpc": "2.0", "id": 506, "method": "tools/call",
                                    "params": { "name": "agents", "arguments": start_args }
                                }),
                            );
                        }
                        send_frame(
                            &out,
                            &json!({
                                "method": "item/completed",
                                "params": { "threadId": "thr-1", "turnId": turn_id, "item": {
                                    "id": "codex-inc5-wrap", "type": "mcpToolCall", "status": "completed",
                                    "server": "cockpit-code-mcp", "tool": "agents", "arguments": start_args,
                                    "result": { "content": [{ "type": "text", "text": "{}" }] }
                                }}
                            }),
                        );
                        send_frame(
                            &out,
                            &json!({
                                "method": "item/agentMessage/delta",
                                "params": { "threadId": "thr-1", "turnId": turn_id, "delta": "INC5_CODEX_OK" }
                            }),
                        );
                        send_frame(
                            &out,
                            &json!({
                                "method": "turn/completed",
                                "params": { "threadId": "thr-1", "turn": { "id": turn_id, "status": "completed" } }
                            }),
                        );
                        return;
                    }

                    if text.contains("STEER_WAIT") {
                        // Pad past StreamFilter's rolling secret-redaction hold-back tail so
                        // clients observe the readiness marker immediately mid-turn.
                        let ready = format!("waiting;{}\n", ".".repeat(128));
                        send_frame(
                            &out,
                            &json!({
                                "method": "item/agentMessage/delta",
                                "params": { "threadId": "thr-1", "turnId": turn_id, "delta": ready }
                            }),
                        );
                        for _ in 0..100 {
                            if interrupted_arc.load(Ordering::SeqCst) {
                                send_frame(
                                    &out,
                                    &json!({
                                        "method": "turn/completed",
                                        "params": { "threadId": "thr-1", "turn": { "id": turn_id, "status": "interrupted" } }
                                    }),
                                );
                                return;
                            }
                            if let Some(s) = steered_arc.lock().unwrap().pop() {
                                out_text.push_str(&format!("steered={s};"));
                                break;
                            }
                            std::thread::sleep(Duration::from_millis(50));
                        }
                    }

                    if text.contains("INC6_CODEX_USAGE_THINKING") {
                        for (method, params) in [
                            (
                                "thread/tokenUsage/updated",
                                json!({"threadId":"thr-1","turnId":turn_id,"tokenUsage":{"total":{"totalTokens":0,"inputTokens":0,"outputTokens":0},"last":{"totalTokens":0,"inputTokens":0,"outputTokens":0},"modelContextWindow":258400}}),
                            ),
                            (
                                "item/reasoning/summaryTextDelta",
                                json!({"threadId":"thr-1","turnId":turn_id,"delta":"Codex step 1 reasoning."}),
                            ),
                            (
                                "thread/tokenUsage/updated",
                                json!({"threadId":"thr-1","turnId":turn_id,"tokenUsage":{"total":{"totalTokens":500,"inputTokens":400,"cachedInputTokens":50,"outputTokens":100,"reasoningOutputTokens":20},"last":{"totalTokens":500,"inputTokens":400,"cachedInputTokens":50,"outputTokens":100,"reasoningOutputTokens":20},"modelContextWindow":258400}}),
                            ),
                            // Duplicate snapshot must be deduplicated cleanly.
                            (
                                "thread/tokenUsage/updated",
                                json!({"threadId":"thr-1","turnId":turn_id,"tokenUsage":{"total":{"totalTokens":500,"inputTokens":400,"cachedInputTokens":50,"outputTokens":100,"reasoningOutputTokens":20},"last":{"totalTokens":500,"inputTokens":400,"cachedInputTokens":50,"outputTokens":100,"reasoningOutputTokens":20},"modelContextWindow":258400}}),
                            ),
                            (
                                "item/completed",
                                json!({"threadId":"thr-1","turnId":turn_id,"item":{"id":"cmd-inc6-1","type":"commandExecution","command":"echo hi","status":"completed","aggregatedOutput":"hi","exitCode":0}}),
                            ),
                            (
                                "item/reasoning/summaryTextDelta",
                                json!({"threadId":"thr-1","turnId":turn_id,"delta":"Codex step 2 reasoning."}),
                            ),
                            (
                                "thread/tokenUsage/updated",
                                json!({"threadId":"thr-1","turnId":turn_id,"tokenUsage":{"total":{"totalTokens":1250,"inputTokens":1000,"cachedInputTokens":150,"outputTokens":250,"reasoningOutputTokens":50},"last":{"totalTokens":750,"inputTokens":600,"cachedInputTokens":100,"outputTokens":150,"reasoningOutputTokens":30},"modelContextWindow":258400}}),
                            ),
                        ] {
                            send_frame(&out, &json!({"method": method, "params": params}));
                        }
                        out_text = "INC6_CODEX_OK".into();
                    }

                    if out_text.is_empty() {
                        out_text = format!("codex:{text}");
                    }

                    send_frame(
                        &out,
                        &json!({
                            "method": "item/agentMessage/delta",
                            "params": { "threadId": "thr-1", "turnId": turn_id, "delta": out_text }
                        }),
                    );
                    send_frame(
                        &out,
                        &json!({
                            "method": "turn/completed",
                            "params": { "threadId": "thr-1", "turn": { "id": turn_id, "status": "completed" } }
                        }),
                    );
                });
            }
            _ => {
                if let Some(id) = id {
                    send_frame(
                        &stdout,
                        &json!({
                            "id": id,
                            "error": { "code": -32601, "message": format!("unknown {method}") }
                        }),
                    );
                }
            }
        }
    }
}

fn extract_input_text(params: &Value) -> String {
    params
        .get("input")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|b| b.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

fn http_post_json(url: &str, auth: &str, body: &Value) -> Value {
    let Some(rest) = url.strip_prefix("http://") else {
        return Value::Null;
    };
    let Some(addr) = rest.split('/').next() else {
        return Value::Null;
    };
    let Ok(mut stream) = TcpStream::connect(addr) else {
        return Value::Null;
    };
    let bytes = serde_json::to_vec(body).unwrap_or_default();
    let req = format!(
        "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nAuthorization: {auth}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        bytes.len()
    );
    let _ = stream.write_all(req.as_bytes());
    let _ = stream.write_all(&bytes);
    let mut resp = Vec::new();
    let _ = stream.read_to_end(&mut resp);
    if let Some(pos) = resp.windows(4).position(|w| w == b"\r\n\r\n") {
        serde_json::from_slice(&resp[pos + 4..]).unwrap_or(Value::Null)
    } else {
        Value::Null
    }
}
