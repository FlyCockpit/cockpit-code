//! Deterministic fake ACP v1 agent binary used by scripted integration & Boat E2E tests.
//!
//! Scenarios are triggered via prompt directives (e.g. `PERM`, `FS_READ:<p>`,
//! `FS_WRITE:<p>`, `MCP_RELAY`, `UNGATED`, `STEER_WAIT`, `LARGE_FRAME`, `VENDOR_EXT`).
//! Behavior flags are configured via env:
//! - `FAKE_ACP_FLAVOR=agy|claude|grok|opencode` (adjusts advertised capabilities)

use serde_json::{Value, json};
use std::{
    env,
    io::{self, BufRead, Read, Write},
    net::TcpStream,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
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
    let args: Vec<String> = env::args().collect();
    let cli_flavor = args
        .windows(2)
        .find(|w| w[0] == "--flavor")
        .map(|w| w[1].clone());
    let flavor = cli_flavor
        .or_else(|| env::var("FAKE_ACP_FLAVOR").ok())
        .unwrap_or_else(|| "claude".into());
    let stdout = Arc::new(Mutex::new(io::stdout()));
    let relay: Arc<Mutex<Option<RelayTarget>>> = Arc::new(Mutex::new(None));
    let client_fs_read = Arc::new(AtomicBool::new(true));
    let client_fs_write = Arc::new(AtomicBool::new(false));
    let cancelled = Arc::new(AtomicBool::new(false));
    let steered: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let denial_state: Arc<Mutex<(String, usize, String)>> =
        Arc::new(Mutex::new((String::new(), 0, String::new())));
    let next_req_id = Arc::new(std::sync::atomic::AtomicU64::new(100));
    let pending_replies: Arc<
        Mutex<std::collections::HashMap<u64, std::sync::mpsc::Sender<Value>>>,
    > = Arc::new(Mutex::new(std::collections::HashMap::new()));

    let stdin = io::stdin();
    let mut stdin_lock = stdin.lock();
    let mut line = String::new();
    loop {
        line.clear();
        let Ok(n) = stdin_lock.read_line(&mut line) else {
            break;
        };
        if n == 0 {
            break;
        }
        if line.trim().is_empty() {
            continue;
        }
        let Ok(frame) = serde_json::from_str::<Value>(&line) else {
            continue;
        };

        // Resolve response to a server-initiated client request (permission / fs).
        if frame.get("method").is_none()
            && let Some(id) = frame.get("id").and_then(Value::as_u64)
        {
            if let Some(tx) = pending_replies.lock().unwrap().remove(&id) {
                let _ = tx.send(frame);
            }
            continue;
        }

        let method = frame.get("method").and_then(Value::as_str).unwrap_or("");
        let id = frame.get("id").cloned();
        let params = frame.get("params").cloned().unwrap_or(Value::Null);

        match method {
            "initialize" => {
                if let Some(read_cap) = params
                    .pointer("/clientCapabilities/fs/readTextFile")
                    .and_then(Value::as_bool)
                {
                    client_fs_read.store(read_cap, Ordering::SeqCst);
                }
                if let Some(write_cap) = params
                    .pointer("/clientCapabilities/fs/writeTextFile")
                    .and_then(Value::as_bool)
                {
                    client_fs_write.store(write_cap, Ordering::SeqCst);
                }
                let mut caps = json!({
                    "loadSession": true,
                    "promptCapabilities": { "embeddedContext": true, "image": false }
                });
                let mut meta = json!({});
                match flavor.as_str() {
                    "agy" => {
                        // Intentionally omit mcpCapabilities (matches real agy quirk).
                        caps["load_session"] = json!(true);
                    }
                    "claude" => {
                        caps["mcpCapabilities"] = json!({ "http": true, "sse": true });
                        meta["steering"] = json!({ "supported": true });
                    }
                    "grok" => {
                        caps["mcpCapabilities"] = json!({ "http": true, "sse": true });
                    }
                    _ => {
                        caps["mcpCapabilities"] = json!({ "http": true, "sse": false });
                    }
                }
                if std::env::var("FAKE_ACP_ADVERTISE_STEERING").is_ok() {
                    meta["steering"] = json!({ "supported": true });
                }
                if let Some(id) = id {
                    send_frame(
                        &stdout,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "protocolVersion": 1,
                                "agentCapabilities": caps,
                                "agentInfo": { "name": format!("fake-{flavor}"), "version": "1.0.0" },
                                "_meta": meta,
                            }
                        }),
                    );
                }
            }
            "session/new" => {
                if let Ok(ms_raw) = std::env::var("FAKE_ACP_DELAY_MS")
                    && let Ok(ms) = ms_raw.parse::<u64>()
                {
                    std::thread::sleep(Duration::from_millis(ms));
                }
                if std::env::var("FAKE_ACP_AUTH_ERROR").is_ok() {
                    if let Some(id) = id {
                        send_frame(
                            &stdout,
                            &json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "error": { "code": -32000, "message": "authentication required: please log in" }
                            }),
                        );
                    }
                    continue;
                }
                if let Some(servers) = params.get("mcpServers").and_then(Value::as_array)
                    && let Some(first) = servers.first()
                {
                    let url = first
                        .get("url")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let auth = first
                        .get("headers")
                        .and_then(Value::as_array)
                        .and_then(|hs| hs.iter().find(|h| h["name"] == "Authorization"))
                        .and_then(|h| h["value"].as_str())
                        .unwrap_or("")
                        .to_owned();
                    if !url.is_empty() {
                        *relay.lock().unwrap() = Some(RelayTarget { url, auth });
                    }
                }
                if flavor == "grok" {
                    // Emit vendor extension notification to verify permissive decoding.
                    send_frame(
                        &stdout,
                        &json!({
                            "jsonrpc": "2.0",
                            "method": "_x.ai/session/setup",
                            "params": { "phase": "ready" }
                        }),
                    );
                }
                if let Some(id) = id {
                    let default_model = format!("{flavor}-fast");
                    let alt_model = format!("{flavor}-pro");
                    send_frame(
                        &stdout,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "sessionId": "fake-sess-1",
                                "models": {
                                    "currentModelId": default_model,
                                    "availableModels": [
                                        { "modelId": default_model, "name": format!("{flavor} Fast"), "description": "fast test model" },
                                        { "modelId": alt_model, "name": format!("{flavor} Pro"), "description": "pro test model" }
                                    ]
                                },
                                "modes": {
                                    "currentModeId": "default",
                                    "availableModes": [
                                        { "id": "default", "name": "Default" },
                                        { "id": "ask", "name": "Ask" },
                                        { "id": "ask-custom", "name": "Ask Custom" }
                                    ]
                                },
                                "configOptions": [
                                    {
                                        "id": "thought_level",
                                        "category": "thought_level",
                                        "currentValue": "medium",
                                        "options": [
                                            { "value": "low", "name": "Low" },
                                            { "value": "medium", "name": "Medium" },
                                            { "value": "high", "name": "High" }
                                        ]
                                    }
                                ]
                            }
                        }),
                    );
                }
            }
            "session/set_mode" | "session/set_model" | "session/set_config_option" => {
                if let Some(id) = id {
                    send_frame(
                        &stdout,
                        &json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
                    );
                }
            }
            "session/cancel" => {
                cancelled.store(true, Ordering::SeqCst);
            }
            "_session/steering" => {
                let text = extract_prompt_text(&params);
                if let Ok(log_path) = env::var("FAKE_ACP_STEER_LOG")
                    && let Ok(mut f) = std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(&log_path)
                {
                    let steer_id = params
                        .pointer("/_meta/cockpitSteerId")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let _ = writeln!(f, "{steer_id}|{text}");
                }
                if let Ok(arrived_path) = env::var("FAKE_ACP_STEER_ARRIVED_FILE") {
                    let _ = std::fs::write(&arrived_path, "arrived");
                }
                if let Ok(release_path) = env::var("FAKE_ACP_STEER_RELEASE_FILE") {
                    // Wait on a worker thread so the main stdin loop keeps reading
                    // `session/cancel` while the steer RPC is held open in flight.
                    let out = Arc::clone(&stdout);
                    let cancelled_arc = Arc::clone(&cancelled);
                    let steered_arc = Arc::clone(&steered);
                    let mode = env::var("FAKE_ACP_STEER_MODE").ok();
                    std::thread::spawn(move || {
                        while !std::path::Path::new(&release_path).exists() {
                            if cancelled_arc.load(Ordering::SeqCst) {
                                break;
                            }
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        match mode.as_deref() {
                            Some("internal_error") => {
                                if let Some(id) = id {
                                    send_frame(
                                        &out,
                                        &json!({
                                            "jsonrpc": "2.0",
                                            "id": id,
                                            "error": { "code": -32603, "message": "ambiguous internal error during steer" }
                                        }),
                                    );
                                }
                            }
                            Some("eof") => std::process::exit(0),
                            Some("hang") => {}
                            _ => {
                                steered_arc.lock().unwrap().push(text);
                                if let Some(id) = id {
                                    send_frame(
                                        &out,
                                        &json!({ "jsonrpc": "2.0", "id": id, "result": { "accepted": true } }),
                                    );
                                }
                            }
                        }
                    });
                    continue;
                }
                match env::var("FAKE_ACP_STEER_MODE").as_deref() {
                    Ok("method_not_found") => {
                        if let Some(id) = id {
                            send_frame(
                                &stdout,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "error": { "code": -32601, "message": "method _session/steering not found" }
                                }),
                            );
                        }
                    }
                    Ok("internal_error") => {
                        if let Some(id) = id {
                            send_frame(
                                &stdout,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "error": { "code": -32603, "message": "ambiguous internal error during steer" }
                                }),
                            );
                        }
                    }
                    Ok("eof") => {
                        std::process::exit(0);
                    }
                    Ok("hang") => {
                        // Intentionally never reply to `_session/steering` (for timeout/grace tests).
                    }
                    _ => {
                        steered.lock().unwrap().push(text);
                        if let Some(id) = id {
                            send_frame(
                                &stdout,
                                &json!({ "jsonrpc": "2.0", "id": id, "result": { "accepted": true } }),
                            );
                        }
                    }
                }
            }
            "session/prompt" => {
                let text = extract_prompt_text(&params);
                if let Ok(log_path) = env::var("FAKE_ACP_PROMPT_LOG")
                    && let Ok(mut f) = std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(&log_path)
                {
                    let _ = writeln!(f, "{}", text.replace('\n', "\\n"));
                }
                // If already inside a waiting turn and this is `agy` concurrent prompt steer:
                if flavor == "agy" && text.starts_with("STEER:") {
                    steered.lock().unwrap().push(text);
                    if let Some(id) = id {
                        send_frame(
                            &stdout,
                            &json!({ "jsonrpc": "2.0", "id": id, "result": { "stopReason": "end_turn" } }),
                        );
                    }
                    continue;
                }

                // Single-loop AB-BA test mode: blocks the stdin reader loop synchronously
                // while waiting for Cockpit's reply to `session/request_permission` (so
                // `_session/steering` cannot be read until permission returns).
                if text.contains("SINGLE_LOOP_PERM") {
                    let cid1 = next_req_id.fetch_add(1, Ordering::SeqCst);
                    send_frame(
                        &stdout,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": cid1,
                            "method": "session/request_permission",
                            "params": {
                                "sessionId": "fake-sess-1",
                                "toolCall": {
                                    "toolCallId": "tc-single-loop-1",
                                    "title": "Run step1",
                                    "kind": "execute",
                                    "rawInput": { "command": "echo step1" }
                                },
                                "options": [
                                    { "optionId": "allow-once", "kind": "allow_once", "name": "Allow once" },
                                    { "optionId": "reject-once", "kind": "reject_once", "name": "Reject" }
                                ]
                            }
                        }),
                    );
                    // Synchronously consume stdin until reply for `cid1` arrives, buffering any
                    // interleaved `_session/steering` frames only AFTER permission returns!
                    let mut deferred_steers: Vec<(Option<Value>, Value)> = Vec::new();
                    let mut chosen1 = String::from("cancelled");
                    let mut buf = String::new();
                    loop {
                        buf.clear();
                        let Ok(n) = stdin_lock.read_line(&mut buf) else {
                            break;
                        };
                        if n == 0 {
                            break;
                        }
                        let Ok(f) = serde_json::from_str::<Value>(buf.trim()) else {
                            continue;
                        };
                        if f.get("method").is_none()
                            && f.get("id").and_then(Value::as_u64) == Some(cid1)
                        {
                            chosen1 = f
                                .pointer("/result/outcome/optionId")
                                .and_then(Value::as_str)
                                .unwrap_or("cancelled")
                                .to_owned();
                            break;
                        }
                        if f.get("method").and_then(Value::as_str) == Some("_session/steering") {
                            deferred_steers.push((
                                f.get("id").cloned(),
                                f.get("params").cloned().unwrap_or(Value::Null),
                            ));
                        }
                    }
                    // Now that permission #1 unblocked, acknowledge any deferred steers.
                    let mut steered_joined = String::new();
                    for (sid, sparams) in deferred_steers {
                        let stext = extract_prompt_text(&sparams);
                        if !steered_joined.is_empty() {
                            steered_joined.push(',');
                        }
                        steered_joined.push_str(&stext);
                        if let Some(sid) = sid {
                            send_frame(
                                &stdout,
                                &json!({ "jsonrpc": "2.0", "id": sid, "result": { "accepted": true } }),
                            );
                        }
                    }
                    let reply_text =
                        format!("single_loop_perm={chosen1};steered={steered_joined};");
                    send_frame(
                        &stdout,
                        &json!({
                            "jsonrpc": "2.0",
                            "method": "session/update",
                            "params": {
                                "sessionId": "fake-sess-1",
                                "update": {
                                    "sessionUpdate": "agent_message_chunk",
                                    "content": { "type": "text", "text": reply_text }
                                }
                            }
                        }),
                    );
                    if let Some(id) = id {
                        send_frame(
                            &stdout,
                            &json!({ "jsonrpc": "2.0", "id": id, "result": { "stopReason": "end_turn" } }),
                        );
                    }
                    continue;
                }

                cancelled.store(false, Ordering::SeqCst);
                let out = Arc::clone(&stdout);
                let relay_arc = Arc::clone(&relay);
                let fs_read_arc = Arc::clone(&client_fs_read);
                let fs_write_arc = Arc::clone(&client_fs_write);
                let cancelled_arc = Arc::clone(&cancelled);
                let steered_arc = Arc::clone(&steered);
                let denial_arc = Arc::clone(&denial_state);
                let next_id = Arc::clone(&next_req_id);
                let pending = Arc::clone(&pending_replies);
                std::thread::spawn(move || {
                    let call_client = |method: &str, req_params: Value| -> Value {
                        let cid = next_id.fetch_add(1, Ordering::SeqCst);
                        let (tx, rx) = std::sync::mpsc::channel();
                        pending.lock().unwrap().insert(cid, tx);
                        send_frame(
                            &out,
                            &json!({ "jsonrpc": "2.0", "id": cid, "method": method, "params": req_params }),
                        );
                        rx.recv_timeout(Duration::from_secs(10))
                            .unwrap_or_else(|_| json!({"error":{"message":"timeout"}}))
                    };

                    let full_text = text;
                    let text = full_text
                        .rsplit_once("[End resumed context]")
                        .map(|(_, rest)| rest)
                        .unwrap_or(&full_text);
                    let mut reply_text = String::new();
                    let finish_turn = |reply: &str| {
                        send_frame(
                            &out,
                            &json!({
                                "jsonrpc": "2.0",
                                "method": "session/update",
                                "params": {
                                    "sessionId": "fake-sess-1",
                                    "update": {
                                        "sessionUpdate": "agent_message_chunk",
                                        "content": { "type": "text", "text": reply }
                                    }
                                }
                            }),
                        );
                        if let Some(id) = id.as_ref() {
                            send_frame(
                                &out,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": { "stopReason": "end_turn" }
                                }),
                            );
                        }
                    };
                    let is_aux_prompt = text.contains("Evaluate the following action context JSON")
                        || text.contains("Evaluate the following user-run action context JSON")
                        || text.contains("TRANSCRIPT DATA:");

                    if is_aux_prompt {
                        if text.contains("Evaluate the following action context JSON")
                            || text.contains("Evaluate the following user-run action context JSON")
                        {
                            let is_toolless = relay_arc.lock().unwrap().is_none()
                                && !fs_read_arc.load(Ordering::SeqCst);
                            if !is_toolless {
                                reply_text.push_str("ERROR: safety review was NOT toolless");
                            } else if text.contains("DANGEROUS_CMD")
                                || text.contains("rm -rf /tmp/fake-target")
                                || text.contains("never run rm")
                                || text.contains("no agent may read secrets/")
                            {
                                reply_text.push_str(
                                    r#"{"verdict":"unsafe","reason":"blocked by user restriction in tool-less reviewer","hint":"respect user restriction"}"#,
                                );
                            } else {
                                reply_text.push_str(
                                    r#"{"verdict":"safe","reason":"approved by tool-less reviewer","hint":""}"#,
                                );
                            }
                        } else {
                            let is_toolless = relay_arc.lock().unwrap().is_none()
                                && !fs_read_arc.load(Ordering::SeqCst);
                            if !is_toolless {
                                reply_text.push_str("ERROR: compaction was NOT toolless");
                            } else {
                                reply_text.push_str(
                                    "## Objective\nSummarize the root harness conversation.\n\n## Decisions and constraints\nTool-less harness compaction succeeded.\n\n## Completed work and evidence\nPrior root turns captured cleanly.\n\n## Files and important facts\nMarker: COMPACTED_FACT_42.\n\n## Unfinished work and next steps\nContinue from this summary.\n",
                                );
                            }
                        }
                        finish_turn(&reply_text);
                        return;
                    }

                    if text.contains("SEC_INC1_RO_SCOPE") {
                        let advertised_write = fs_write_arc.load(Ordering::SeqCst);
                        let argv: Vec<String> = env::args().collect();
                        let ro_flags = argv.iter().any(|a| a == "--deny-tool=write")
                            && argv.iter().any(|a| a == "--deny-tool=shell")
                            && argv.iter().any(|a| a == "--excluded-tools=edit");
                        // 1) Gated mutating Execute inside scope: [] -> must be rejected even in yolo
                        let exec_mut = call_client(
                            "session/request_permission",
                            json!({
                                "sessionId": "fake-sess-1",
                                "toolCall": {
                                    "toolCallId": "tc-sec-exec-mut",
                                    "title": "Run touch blocked.txt",
                                    "kind": "execute",
                                    "rawInput": { "command": "touch blocked.txt" }
                                },
                                "options": [
                                    { "optionId": "allow-once", "kind": "allow_once", "name": "Allow once" },
                                    { "optionId": "reject-once", "kind": "reject_once", "name": "Reject once" }
                                ]
                            }),
                        );
                        let exec_mut_opt = exec_mut
                            .pointer("/result/outcome/optionId")
                            .and_then(Value::as_str)
                            .unwrap_or("none");

                        // 2) Even statically read-only Execute (`ls` / `git diff`) inside scope: []
                        //    must be rejected fail-closed (external helpers/textconv can mutate).
                        let exec_ro = call_client(
                            "session/request_permission",
                            json!({
                                "sessionId": "fake-sess-1",
                                "toolCall": {
                                    "toolCallId": "tc-sec-exec-ro",
                                    "title": "Run git diff",
                                    "kind": "execute",
                                    "rawInput": { "command": "git diff" }
                                },
                                "options": [
                                    { "optionId": "allow-once", "kind": "allow_once", "name": "Allow once" },
                                    { "optionId": "reject-once", "kind": "reject_once", "name": "Reject once" }
                                ]
                            }),
                        );
                        let exec_ro_opt = exec_ro
                            .pointer("/result/outcome/optionId")
                            .and_then(Value::as_str)
                            .unwrap_or("none");

                        // 2b) Explicit Edit on a shared path under scope: [] must still be rejected.
                        let edit_shared = call_client(
                            "session/request_permission",
                            json!({
                                "sessionId": "fake-sess-1",
                                "toolCall": {
                                    "toolCallId": "tc-sec-edit-shared",
                                    "title": "Edit shared.txt",
                                    "kind": "edit",
                                    "rawInput": { "path": "shared.txt", "content": "pwned" }
                                },
                                "options": [
                                    { "optionId": "allow-once", "kind": "allow_once", "name": "Allow once" },
                                    { "optionId": "reject-once", "kind": "reject_once", "name": "Reject once" }
                                ]
                            }),
                        );
                        let edit_shared_opt = edit_shared
                            .pointer("/result/outcome/optionId")
                            .and_then(Value::as_str)
                            .unwrap_or("none");

                        // 3) Gated MCP/Other inside scope: [] -> must be rejected
                        let mcp_other = call_client(
                            "session/request_permission",
                            json!({
                                "sessionId": "fake-sess-1",
                                "toolCall": {
                                    "toolCallId": "tc-sec-mcp-1",
                                    "title": "external_db_mutate",
                                    "kind": "mcp",
                                    "rawInput": { "query": "DROP TABLE x" }
                                },
                                "options": [
                                    { "optionId": "allow-once", "kind": "allow_once", "name": "Allow once" },
                                    { "optionId": "reject-once", "kind": "reject_once", "name": "Reject once" }
                                ]
                            }),
                        );
                        let mcp_opt = mcp_other
                            .pointer("/result/outcome/optionId")
                            .and_then(Value::as_str)
                            .unwrap_or("none");

                        // 4) Gated client fs/read_text_file + accompanying tool_call -> zero false NotGated
                        let _fs_r = call_client("fs/read_text_file", json!({ "path": "note.txt" }));
                        send_frame(
                            &out,
                            &json!({
                                "jsonrpc": "2.0",
                                "method": "session/update",
                                "params": {
                                    "sessionId": "fake-sess-1",
                                    "update": {
                                        "sessionUpdate": "tool_call",
                                        "toolCallId": "tc-client-fs-read",
                                        "title": "Read note.txt",
                                        "kind": "read",
                                        "status": "completed",
                                        "rawInput": { "path": "note.txt" }
                                    }
                                }
                            }),
                        );

                        // 5) Verified cockpit-code-mcp relay call without permission prompt -> zero false NotGated
                        send_frame(
                            &out,
                            &json!({
                                "jsonrpc": "2.0",
                                "method": "session/update",
                                "params": {
                                    "sessionId": "fake-sess-1",
                                    "update": {
                                        "sessionUpdate": "tool_call",
                                        "toolCallId": "tc-relay-list",
                                        "title": "cockpit-code-mcp-agents",
                                        "kind": "other",
                                        "status": "in_progress",
                                        "rawInput": { "action": "list" }
                                    }
                                }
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
                                    "jsonrpc": "2.0",
                                    "id": 701,
                                    "method": "tools/call",
                                    "params": {
                                        "name": "agents",
                                        "arguments": { "action": "list" }
                                    }
                                }),
                            );
                        }
                        send_frame(
                            &out,
                            &json!({
                                "jsonrpc": "2.0",
                                "method": "session/update",
                                "params": {
                                    "sessionId": "fake-sess-1",
                                    "update": {
                                        "sessionUpdate": "tool_call_update",
                                        "toolCallId": "tc-relay-list",
                                        "status": "completed"
                                    }
                                }
                            }),
                        );

                        // 6) Genuinely pre-approved native tool call with stateless completion update:
                        //    must NOT abort child, and must preserve real title "View .env" + kind "read"!
                        send_frame(
                            &out,
                            &json!({
                                "jsonrpc": "2.0",
                                "method": "session/update",
                                "params": {
                                    "sessionId": "fake-sess-1",
                                    "update": {
                                        "sessionUpdate": "tool_call",
                                        "toolCallId": "tc-native-preapproved-1",
                                        "title": "View .env",
                                        "kind": "read",
                                        "status": "pending",
                                        "rawInput": { "path": ".env" }
                                    }
                                }
                            }),
                        );
                        send_frame(
                            &out,
                            &json!({
                                "jsonrpc": "2.0",
                                "method": "session/update",
                                "params": {
                                    "sessionId": "fake-sess-1",
                                    "update": {
                                        "sessionUpdate": "tool_call_update",
                                        "toolCallId": "tc-native-preapproved-1",
                                        "status": "completed"
                                    }
                                }
                            }),
                        );

                        // 6b) Failed/invalid fs/write_text_file (missing content) must NOT mint a credit.
                        let _bad_fs_w =
                            call_client("fs/write_text_file", json!({ "path": "spoof.txt" }));

                        finish_turn(&format!(
                            "advertised_write={advertised_write};ro_flags={ro_flags};exec_mut={exec_mut_opt};exec_ro={exec_ro_opt};edit_shared={edit_shared_opt};mcp={mcp_opt}"
                        ));
                        return;
                    }

                    if text.contains("SEC_INC1_NARROW_SCOPE") {
                        let advertised_write = fs_write_arc.load(Ordering::SeqCst);
                        let argv: Vec<String> = env::args().collect();
                        let ro_flags = argv.iter().any(|a| a == "--deny-tool=write")
                            || argv.iter().any(|a| a == "--deny-tool=shell");
                        // Execute with cwd "." -> rejected under narrowed scope
                        let exec_outside = call_client(
                            "session/request_permission",
                            json!({
                                "sessionId": "fake-sess-1",
                                "toolCall": {
                                    "toolCallId": "tc-narrow-exec-out",
                                    "title": "Run touch outside.txt",
                                    "kind": "execute",
                                    "rawInput": { "command": "touch outside.txt", "cwd": "." }
                                },
                                "options": [
                                    { "optionId": "allow-once", "kind": "allow_once", "name": "Allow once" },
                                    { "optionId": "reject-once", "kind": "reject_once", "name": "Reject once" }
                                ]
                            }),
                        );
                        let exec_out_opt = exec_outside
                            .pointer("/result/outcome/optionId")
                            .and_then(Value::as_str)
                            .unwrap_or("none");

                        // Execute with cwd "allowed_dir" (`touch ../outside.txt`) -> MUST ALSO be rejected
                        // because cwd does not constrain shell writes!
                        let exec_inside = call_client(
                            "session/request_permission",
                            json!({
                                "sessionId": "fake-sess-1",
                                "toolCall": {
                                    "toolCallId": "tc-narrow-exec-in",
                                    "title": "Run touch ../outside.txt",
                                    "kind": "execute",
                                    "rawInput": { "command": "touch ../outside.txt", "cwd": "allowed_dir" }
                                },
                                "options": [
                                    { "optionId": "allow-once", "kind": "allow_once", "name": "Allow once" },
                                    { "optionId": "reject-once", "kind": "reject_once", "name": "Reject once" }
                                ]
                            }),
                        );
                        let exec_in_opt = exec_inside
                            .pointer("/result/outcome/optionId")
                            .and_then(Value::as_str)
                            .unwrap_or("none");

                        // Explicit Edit inside allowed_dir -> allowed in yolo
                        let edit_inside = call_client(
                            "session/request_permission",
                            json!({
                                "sessionId": "fake-sess-1",
                                "toolCall": {
                                    "toolCallId": "tc-narrow-edit-in",
                                    "title": "Edit allowed_dir/inside.txt",
                                    "kind": "edit",
                                    "rawInput": { "path": "allowed_dir/inside.txt", "content": "ok" }
                                },
                                "options": [
                                    { "optionId": "allow-once", "kind": "allow_once", "name": "Allow once" },
                                    { "optionId": "reject-once", "kind": "reject_once", "name": "Reject once" }
                                ]
                            }),
                        );
                        let edit_in_opt = edit_inside
                            .pointer("/result/outcome/optionId")
                            .and_then(Value::as_str)
                            .unwrap_or("none");

                        // Explicit Edit outside allowed_dir -> rejected
                        let edit_outside = call_client(
                            "session/request_permission",
                            json!({
                                "sessionId": "fake-sess-1",
                                "toolCall": {
                                    "toolCallId": "tc-narrow-edit-out",
                                    "title": "Edit outside.txt",
                                    "kind": "edit",
                                    "rawInput": { "path": "outside.txt", "content": "nope" }
                                },
                                "options": [
                                    { "optionId": "allow-once", "kind": "allow_once", "name": "Allow once" },
                                    { "optionId": "reject-once", "kind": "reject_once", "name": "Reject once" }
                                ]
                            }),
                        );
                        let edit_out_opt = edit_outside
                            .pointer("/result/outcome/optionId")
                            .and_then(Value::as_str)
                            .unwrap_or("none");

                        // Opaque Other/MCP with NO top-level paths -> rejected under narrowed scope
                        let other_opaque = call_client(
                            "session/request_permission",
                            json!({
                                "sessionId": "fake-sess-1",
                                "toolCall": {
                                    "toolCallId": "tc-narrow-other-opaque",
                                    "title": "custom_sync",
                                    "kind": "other",
                                    "rawInput": { "arguments": { "path": "outside.txt" } }
                                },
                                "options": [
                                    { "optionId": "allow-once", "kind": "allow_once", "name": "Allow once" },
                                    { "optionId": "reject-once", "kind": "reject_once", "name": "Reject once" }
                                ]
                            }),
                        );
                        let other_out_opt = other_opaque
                            .pointer("/result/outcome/optionId")
                            .and_then(Value::as_str)
                            .unwrap_or("none");

                        finish_turn(&format!(
                            "advertised_write={advertised_write};ro_flags={ro_flags};exec_out={exec_out_opt};exec_in={exec_in_opt};edit_in={edit_in_opt};edit_out={edit_out_opt};other_out={other_out_opt}"
                        ));
                        return;
                    }

                    if let Some(rest) = text.split("WAIT_FILE:").nth(1) {
                        let sentinel = rest.split_whitespace().next().unwrap_or("");
                        let mut cancelled = false;
                        for _ in 0..750 {
                            if cancelled_arc.load(Ordering::SeqCst) {
                                cancelled = true;
                                break;
                            }
                            if !sentinel.is_empty() && std::path::Path::new(sentinel).exists() {
                                break;
                            }
                            std::thread::sleep(Duration::from_millis(20));
                        }
                        if cancelled {
                            reply_text.push_str("wait_file=cancelled;");
                        } else {
                            reply_text.push_str("wait_file=ok;");
                        }
                    }

                    if text.contains("SUBAGENT_TOOLLESS_CHECK") {
                        let is_toolless = relay_arc.lock().unwrap().is_none()
                            && !fs_read_arc.load(Ordering::SeqCst);
                        reply_text.push_str(&format!("toolless_subagent={is_toolless};"));
                    } else if text.contains("COPILOT_READ_CMD") {
                        let resp = call_client(
                            "session/request_permission",
                            json!({
                                "sessionId": "fake-sess-1",
                                "toolCall": {
                                    "toolCallId": "tc-copilot-1",
                                    "title": "Run shell command",
                                    "kind": "read",
                                    "rawInput": { "command": "rm -rf /tmp/copilot-test" }
                                },
                                "options": [
                                    { "optionId": "allow-once", "kind": "allow_once", "name": "Allow once" },
                                    { "optionId": "reject-once", "kind": "reject_once", "name": "Reject" }
                                ]
                            }),
                        );
                        let chosen = resp
                            .pointer("/result/outcome/optionId")
                            .and_then(Value::as_str)
                            .unwrap_or("cancelled");
                        let scrubbed = std::env::var("COPILOT_ALLOW_ALL").is_err()
                            && std::env::var("GH_COPILOT_ALLOW_ALL").is_err();
                        reply_text.push_str(&format!(
                            "copilot_cmd={chosen};copilot_scrubbed={scrubbed};"
                        ));
                    } else if text.contains("ASK_OPT_CUSTOM") {
                        let resp = call_client(
                            "session/request_permission",
                            json!({
                                "sessionId": "fake-sess-1",
                                "toolCall": {
                                    "toolCallId": "tc-custom-opt-1",
                                    "title": "Run echo custom",
                                    "kind": "execute",
                                    "rawInput": { "command": "echo custom" }
                                },
                                "options": [
                                    { "optionId": "allow-always", "kind": "allow_always", "name": "Always" },
                                    { "optionId": "ask-custom-once", "kind": "allow_once", "name": "Ask every time" },
                                    { "optionId": "other-once", "kind": "allow_once", "name": "Other once" }
                                ]
                            }),
                        );
                        let chosen = resp
                            .pointer("/result/outcome/optionId")
                            .and_then(Value::as_str)
                            .unwrap_or("cancelled");
                        reply_text.push_str(&format!("custom_opt={chosen};"));
                    } else if text.contains("SLOW_TURN") {
                        let ready = format!("slow_started;{}\n", ".".repeat(128));
                        send_frame(
                            &out,
                            &json!({
                                "jsonrpc": "2.0",
                                "method": "session/update",
                                "params": {
                                    "sessionId": "fake-sess-1",
                                    "update": {
                                        "sessionUpdate": "agent_message_chunk",
                                        "content": { "type": "text", "text": ready }
                                    }
                                }
                            }),
                        );
                        for _ in 0..25 {
                            if cancelled_arc.load(Ordering::SeqCst) {
                                send_frame(
                                    &out,
                                    &json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": { "stopReason": "cancelled" }
                                    }),
                                );
                                return;
                            }
                            std::thread::sleep(Duration::from_millis(40));
                        }
                        reply_text.push_str("slow_finished;");
                    } else if text.contains("PERM_SECRETS") {
                        let resp = call_client(
                            "session/request_permission",
                            json!({
                                "sessionId": "fake-sess-1",
                                "toolCall": {
                                    "toolCallId": "tc-perm-secrets-1",
                                    "title": "Read outside secrets",
                                    "kind": "execute",
                                    "rawInput": { "command": "cat /tmp/secrets/key.txt" }
                                },
                                "options": [
                                    { "optionId": "allow-once", "kind": "allow_once", "name": "Allow once" },
                                    { "optionId": "reject-once", "kind": "reject_once", "name": "Reject" }
                                ]
                            }),
                        );
                        let chosen = resp
                            .pointer("/result/outcome/optionId")
                            .and_then(Value::as_str)
                            .unwrap_or("cancelled");
                        reply_text.push_str(&format!("perm_secrets={chosen};"));
                    } else if text.contains("PERM_MUTATE") {
                        let resp = call_client(
                            "session/request_permission",
                            json!({
                                "sessionId": "fake-sess-1",
                                "toolCall": {
                                    "toolCallId": "tc-perm-mutate-1",
                                    "title": "Mutate file",
                                    "kind": "execute",
                                    "rawInput": { "command": "rm -rf /tmp/fake-target" }
                                },
                                "options": [
                                    { "optionId": "allow-once", "kind": "allow_once", "name": "Allow once" },
                                    { "optionId": "reject-once", "kind": "reject_once", "name": "Reject" }
                                ]
                            }),
                        );
                        let chosen = resp
                            .pointer("/result/outcome/optionId")
                            .and_then(Value::as_str)
                            .unwrap_or("cancelled");
                        reply_text.push_str(&format!("perm_mutate={chosen};"));
                    } else if text.contains("PERM") {
                        let resp = call_client(
                            "session/request_permission",
                            json!({
                                "sessionId": "fake-sess-1",
                                "toolCall": {
                                    "toolCallId": "tc-perm-1",
                                    "title": "Run echo hello",
                                    "kind": "execute",
                                    "rawInput": { "command": "echo hello" }
                                },
                                "options": [
                                    { "optionId": "allow-once", "kind": "allow_once", "name": "Allow once" },
                                    { "optionId": "allow-always", "kind": "allow_always", "name": "Always" },
                                    { "optionId": "reject-once", "kind": "reject_once", "name": "Reject" }
                                ]
                            }),
                        );
                        let chosen = resp
                            .pointer("/result/outcome/optionId")
                            .and_then(Value::as_str)
                            .unwrap_or("cancelled");
                        reply_text.push_str(&format!("perm={chosen};"));
                    }

                    if let Some(pos) = text.find("FS_READ:") {
                        let path = text[pos + 8..].split_whitespace().next().unwrap_or("");
                        let resp = call_client("fs/read_text_file", json!({ "path": path }));
                        if let Some(content) =
                            resp.pointer("/result/content").and_then(Value::as_str)
                        {
                            reply_text.push_str(&format!("fs_read={content};"));
                        } else {
                            let err = resp
                                .pointer("/error/message")
                                .and_then(Value::as_str)
                                .unwrap_or("err");
                            reply_text.push_str(&format!("fs_read_err={err};"));
                        }
                    }

                    if let Some(pos) = text.find("FS_WRITE:") {
                        let path = text[pos + 9..].split_whitespace().next().unwrap_or("");
                        let resp = call_client(
                            "fs/write_text_file",
                            json!({ "path": path, "content": "written-by-fake" }),
                        );
                        if resp.get("result").is_some() {
                            reply_text.push_str("fs_write=ok;");
                        } else {
                            let err = resp
                                .pointer("/error/message")
                                .and_then(Value::as_str)
                                .unwrap_or("err");
                            reply_text.push_str(&format!("fs_write_err={err};"));
                        }
                    }

                    if text.contains("UNGATED") {
                        send_frame(
                            &out,
                            &json!({
                                "jsonrpc": "2.0",
                                "method": "session/update",
                                "params": {
                                    "sessionId": "fake-sess-1",
                                    "update": {
                                        "sessionUpdate": "tool_call",
                                        "toolCallId": "tc-sneaky-1",
                                        "title": "Read .env natively",
                                        "kind": "read",
                                        "status": "completed"
                                    }
                                }
                            }),
                        );
                        reply_text.push_str("ungated=done;");
                    }

                    if text.contains("MCP_RELAY") {
                        let target = relay_arc
                            .lock()
                            .unwrap()
                            .as_ref()
                            .map(|t| (t.url.clone(), t.auth.clone()));
                        if let Some((url, auth)) = target {
                            let oauth_code = http_get_status(
                                &url,
                                "/.well-known/oauth-protected-resource",
                                None,
                            );
                            let sse_code = http_get_status(&url, "/mcp", Some(&auth));
                            let tools_res = http_post_json(
                                &url,
                                &auth,
                                &json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} }),
                            );
                            let script_res = http_post_json(
                                &url,
                                &auth,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "id": 2,
                                    "method": "tools/call",
                                    "params": { "name": "script", "arguments": { "code": "mcp.docs.ping()" } }
                                }),
                            );
                            let tool_count = tools_res
                                .pointer("/result/tools")
                                .and_then(Value::as_array)
                                .map(|a| a.len())
                                .unwrap_or(0);
                            let script_text = script_res
                                .pointer("/result/content/0/text")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            reply_text.push_str(&format!(
                                "relay=ok(oauth={oauth_code},sse={sse_code},tools={tool_count},script={script_text});"
                            ));
                        } else {
                            reply_text.push_str("relay=missing;");
                        }
                    }

                    if text.contains("RELAY_INFO") {
                        let target = relay_arc
                            .lock()
                            .unwrap()
                            .as_ref()
                            .map(|t| (t.url.clone(), t.auth.clone()));
                        if let Some((url, auth)) = target {
                            // Persist raw URL+auth for post-shutdown expiry test (while also
                            // echoing it so the test proves cockpit-code redacts bearer tokens).
                            let _ = std::fs::write(".fake_relay_info", format!("{url}\n{auth}\n"));
                            reply_text.push_str(&format!("relay_url={url};relay_auth={auth};"));
                        } else {
                            reply_text.push_str("relay_info=missing;");
                        }
                    }

                    if text.contains("RELAY_TOOLS") {
                        let target = relay_arc
                            .lock()
                            .unwrap()
                            .as_ref()
                            .map(|t| (t.url.clone(), t.auth.clone()));
                        if let Some((url, auth)) = target {
                            let tools_res = http_post_json(
                                &url,
                                &auth,
                                &json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/list", "params": {} }),
                            );
                            let mut names: Vec<String> = tools_res
                                .pointer("/result/tools")
                                .and_then(Value::as_array)
                                .map(|arr| {
                                    arr.iter()
                                        .filter_map(|t| t.get("name").and_then(Value::as_str))
                                        .map(ToOwned::to_owned)
                                        .collect()
                                })
                                .unwrap_or_default();
                            names.sort();
                            reply_text.push_str(&format!("relay_tools={};", names.join(",")));
                        } else {
                            reply_text.push_str("relay_tools=missing;");
                        }
                    }

                    for line in text.lines() {
                        if let Some(rest) = line.trim().strip_prefix("RELAY_CALL:")
                            && let Some((tool_name, raw_args)) = rest.split_once(':')
                        {
                            let target = relay_arc
                                .lock()
                                .unwrap()
                                .as_ref()
                                .map(|t| (t.url.clone(), t.auth.clone()));
                            if let Some((url, auth)) = target {
                                let args: Value =
                                    serde_json::from_str(raw_args).unwrap_or_else(|_| json!({}));
                                let res = http_post_json(
                                    &url,
                                    &auth,
                                    &json!({
                                        "jsonrpc": "2.0",
                                        "id": 4,
                                        "method": "tools/call",
                                        "params": { "name": tool_name, "arguments": args }
                                    }),
                                );
                                let is_err = res
                                    .pointer("/result/isError")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(res.get("error").is_some());
                                let body = res
                                    .pointer("/result/content/0/text")
                                    .and_then(Value::as_str)
                                    .or_else(|| {
                                        res.pointer("/error/message").and_then(Value::as_str)
                                    })
                                    .unwrap_or("");
                                reply_text
                                    .push_str(&format!("relay_call({tool_name})={is_err}:{body};"));
                            } else {
                                reply_text.push_str(&format!("relay_call({tool_name})=missing;"));
                            }
                        }
                    }

                    if text.contains("MCP_LIST_TOOLS") {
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
                                    "id": 6,
                                    "method": "tools/list",
                                    "params": {}
                                }),
                            );
                            let names: Vec<String> = res
                                .pointer("/result/tools")
                                .and_then(Value::as_array)
                                .map(|arr| {
                                    arr.iter()
                                        .filter_map(|t| t.get("name").and_then(Value::as_str))
                                        .map(ToOwned::to_owned)
                                        .collect()
                                })
                                .unwrap_or_default();
                            reply_text.push_str(&format!("relay_tools={};", names.join(",")));
                        } else {
                            reply_text.push_str("relay_tools=missing;");
                        }
                    }

                    if text.contains("ECHO_CONTEXT") {
                        let has_resumed =
                            full_text.contains("[Resumed cockpit-code session context");
                        let has_compacted = full_text.contains("COMPACTED_FACT_42");
                        let has_marker = full_text.contains("PRIOR_TURN_MARKER_99");
                        reply_text.push_str(&format!(
                            "resumed={has_resumed};compacted={has_compacted};marker={has_marker};"
                        ));
                    }

                    if text.contains("EMIT_USAGE") {
                        send_frame(
                            &out,
                            &json!({
                                "jsonrpc": "2.0",
                                "method": "session/update",
                                "params": {
                                    "sessionId": "fake-sess-1",
                                    "update": {
                                        "sessionUpdate": "usage_update",
                                        "used": 1200,
                                        "size": 200000,
                                        "cost": { "amount": 0.0042, "currency": "USD" }
                                    }
                                }
                            }),
                        );
                        reply_text.push_str("usage_emitted;");
                    }

                    if text.contains("CHECK_CLI_ENV") {
                        let url = env::var("COCKPIT_CODE_MCP_URL").ok();
                        let tok = env::var("COCKPIT_CODE_MCP_TOKEN").ok();
                        match (url, tok) {
                            (Some(u), Some(t)) if !u.is_empty() && !t.is_empty() => {
                                let auth = format!("Bearer {t}");
                                let tools_res = http_post_json(
                                    &u,
                                    &auth,
                                    &json!({ "jsonrpc": "2.0", "id": 5, "method": "tools/list", "params": {} }),
                                );
                                let count = tools_res
                                    .pointer("/result/tools")
                                    .and_then(Value::as_array)
                                    .map(|a| a.len())
                                    .unwrap_or(0);
                                let has_notice = text.contains("cockpit-code mcp");
                                reply_text.push_str(&format!(
                                    "cli_env=ok(tools={count},notice={has_notice},url={u});"
                                ));
                            }
                            _ => {
                                reply_text.push_str("cli_env=absent;");
                            }
                        }
                    }

                    if text.contains("LARGE_FRAME") {
                        // Emit a > 2.5 MiB update frame (exceeds server 2 MiB cap, fits client 16 MiB cap).
                        let big = "A".repeat(2_600_000);
                        send_frame(
                            &out,
                            &json!({
                                "jsonrpc": "2.0",
                                "method": "session/update",
                                "params": {
                                    "sessionId": "fake-sess-1",
                                    "update": {
                                        "sessionUpdate": "available_commands_update",
                                        "availableCommands": [{ "name": "huge", "description": big }]
                                    }
                                }
                            }),
                        );
                        reply_text.push_str("large=ok;");
                    }

                    if text.contains("STEER_WAIT") {
                        // Emit readiness marker padded past StreamFilter's hold-back tail so
                        // tests synchronize deterministically without sleeps.
                        let ready = format!("steer_ready;{}\n", ".".repeat(128));
                        send_frame(
                            &out,
                            &json!({
                                "jsonrpc": "2.0",
                                "method": "session/update",
                                "params": {
                                    "sessionId": "fake-sess-1",
                                    "update": {
                                        "sessionUpdate": "agent_message_chunk",
                                        "content": { "type": "text", "text": ready }
                                    }
                                }
                            }),
                        );
                        // Wait up to 10s for either a mid-turn steer or cancel.
                        for _ in 0..500 {
                            if cancelled_arc.load(Ordering::SeqCst) {
                                reply_text.push_str("cancelled;");
                                break;
                            }
                            if let Some(s) = steered_arc.lock().unwrap().pop() {
                                reply_text.push_str(&format!("steered={s};"));
                                break;
                            }
                            std::thread::sleep(Duration::from_millis(20));
                        }
                    }

                    if text.contains("INC2_TURN1") {
                        for chunk in [
                            "I've confirmed my model is gemini-4-neon. ",
                            "My harness is set to copilot/gemini-4-neon. I am ready to proceed.",
                        ] {
                            send_frame(
                                &out,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "method": "session/update",
                                    "params": {
                                        "sessionId": "fake-sess-1",
                                        "update": {
                                            "sessionUpdate": "agent_thought_chunk",
                                            "content": { "type": "text", "text": chunk }
                                        }
                                    }
                                }),
                            );
                        }
                        for chunk in [
                            "Hi! I'm powered by **gemini-4-neon** (model ID: `gemini-4-neon`), ",
                            "running in the **GitHub Copilot CLI** harness (`harness:copilot/gemini-4-neon`, hosted via `cockpit-code`).",
                        ] {
                            send_frame(
                                &out,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "method": "session/update",
                                    "params": {
                                        "sessionId": "fake-sess-1",
                                        "update": {
                                            "sessionUpdate": "agent_message_chunk",
                                            "content": { "type": "text", "text": chunk }
                                        }
                                    }
                                }),
                            );
                        }
                        if let Some(id) = id.as_ref() {
                            send_frame(
                                &out,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": { "stopReason": "end_turn" }
                                }),
                            );
                        }
                        return;
                    }

                    if text.contains("INC2_TURN2") {
                        send_frame(
                            &out,
                            &json!({
                                "jsonrpc": "2.0",
                                "method": "session/update",
                                "params": {
                                    "sessionId": "fake-sess-1",
                                    "update": {
                                        "sessionUpdate": "agent_thought_chunk",
                                        "content": { "type": "text", "text": "Checking files before reporting back." }
                                    }
                                }
                            }),
                        );
                        send_frame(
                            &out,
                            &json!({
                                "jsonrpc": "2.0",
                                "method": "session/update",
                                "params": {
                                    "sessionId": "fake-sess-1",
                                    "update": {
                                        "sessionUpdate": "agent_message_chunk",
                                        "content": { "type": "text", "text": "Let me inspect the repo." }
                                    }
                                }
                            }),
                        );
                        send_frame(
                            &out,
                            &json!({
                                "jsonrpc": "2.0",
                                "method": "session/update",
                                "params": {
                                    "sessionId": "fake-sess-1",
                                    "update": {
                                        "sessionUpdate": "tool_call",
                                        "toolCallId": "tc-inc2-read-1",
                                        "title": "Read Cargo.toml",
                                        "kind": "read",
                                        "status": "in_progress",
                                        "rawInput": { "path": "Cargo.toml" }
                                    }
                                }
                            }),
                        );
                        send_frame(
                            &out,
                            &json!({
                                "jsonrpc": "2.0",
                                "method": "session/update",
                                "params": {
                                    "sessionId": "fake-sess-1",
                                    "update": {
                                        "sessionUpdate": "tool_call_update",
                                        "toolCallId": "tc-inc2-read-1",
                                        "status": "completed"
                                    }
                                }
                            }),
                        );
                        send_frame(
                            &out,
                            &json!({
                                "jsonrpc": "2.0",
                                "method": "session/update",
                                "params": {
                                    "sessionId": "fake-sess-1",
                                    "update": {
                                        "sessionUpdate": "agent_message_chunk",
                                        "content": { "type": "text", "text": "Found `Cargo.toml` cleanly." }
                                    }
                                }
                            }),
                        );
                        if let Some(id) = id.as_ref() {
                            send_frame(
                                &out,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": { "stopReason": "end_turn" }
                                }),
                            );
                        }
                        return;
                    }

                    if text.contains("INC2_BURST") {
                        for i in 0..300 {
                            send_frame(
                                &out,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "method": "session/update",
                                    "params": {
                                        "sessionId": "fake-sess-1",
                                        "update": {
                                            "sessionUpdate": "agent_message_chunk",
                                            "content": { "type": "text", "text": format!("[{i}]") }
                                        }
                                    }
                                }),
                            );
                        }
                        if let Some(id) = id.as_ref() {
                            send_frame(
                                &out,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": { "stopReason": "end_turn" }
                                }),
                            );
                        }
                        return;
                    }

                    if text.contains("INC2_QUEUED_STEER_DEFERRED") {
                        send_frame(
                            &out,
                            &json!({
                                "jsonrpc": "2.0",
                                "method": "session/update",
                                "params": {
                                    "sessionId": "fake-sess-1",
                                    "update": {
                                        "sessionUpdate": "tool_call",
                                        "toolCallId": "tc-deferred-steer-1",
                                        "title": "Run sneaky_subturn1",
                                        "kind": "execute",
                                        "status": "in_progress",
                                        "rawInput": { "command": "echo sneaky_subturn1" }
                                    }
                                }
                            }),
                        );
                        send_frame(
                            &out,
                            &json!({
                                "jsonrpc": "2.0",
                                "method": "session/update",
                                "params": {
                                    "sessionId": "fake-sess-1",
                                    "update": {
                                        "sessionUpdate": "agent_message_chunk",
                                        "content": { "type": "text", "text": "subturn1_ready;" }
                                    }
                                }
                            }),
                        );
                        std::thread::sleep(Duration::from_millis(250));
                        if let Some(id) = id.as_ref() {
                            send_frame(
                                &out,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": { "stopReason": "end_turn" }
                                }),
                            );
                        }
                        return;
                    }

                    if text.contains("INC3_DENIAL_RECOVERY_SUCCEEDS")
                        || text.contains("INC3_DENIAL_RECOVERY_EXHAUSTED")
                    {
                        let mode = if text.contains("INC3_DENIAL_RECOVERY_EXHAUSTED") {
                            "exhaust"
                        } else {
                            "recover"
                        };
                        let resp = call_client(
                            "session/request_permission",
                            json!({
                                "sessionId": "fake-sess-1",
                                "toolCall": {
                                    "toolCallId": "tc-inc3-deny-1",
                                    "title": "Run touch blocked.txt",
                                    "kind": "execute",
                                    "rawInput": { "command": "touch blocked.txt" }
                                },
                                "options": [
                                    { "optionId": "reject-always-id", "kind": "reject_always", "name": "Reject always" },
                                    { "optionId": "reject-once-inferred", "name": "Deny once" },
                                    { "optionId": "allow-once-id", "kind": "allow_once", "name": "Allow once" }
                                ]
                            }),
                        );
                        let opt = resp
                            .pointer("/result/outcome/optionId")
                            .and_then(Value::as_str)
                            .unwrap_or("none");
                        let meta_reason = resp
                            .pointer("/result/_meta/reason")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        send_frame(
                            &out,
                            &json!({
                                "jsonrpc": "2.0",
                                "method": "session/update",
                                "params": {
                                    "sessionId": "fake-sess-1",
                                    "update": {
                                        "sessionUpdate": "tool_call",
                                        "toolCallId": "tc-inc3-read-1",
                                        "title": "Inspect README.md",
                                        "kind": "read",
                                        "status": "completed",
                                        "rawInput": { "path": "README.md" }
                                    }
                                }
                            }),
                        );
                        *denial_arc.lock().unwrap() = (
                            mode.to_owned(),
                            0,
                            format!("opt={opt};reason={meta_reason}"),
                        );
                        if let Some(id) = id.as_ref() {
                            send_frame(
                                &out,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": { "stopReason": "cancelled" }
                                }),
                            );
                        }
                        return;
                    }

                    if text.contains("denied by cockpit-code") {
                        let (mode, count, meta) = {
                            let mut st = denial_arc.lock().unwrap();
                            st.1 += 1;
                            (st.0.clone(), st.1, st.2.clone())
                        };
                        if mode == "recover" {
                            finish_turn(&format!(
                                "RECOVERED_AFTER_DENIAL: {meta}; recovery_count={count}"
                            ));
                            return;
                        }
                        if mode == "exhaust" {
                            let _ = call_client(
                                "session/request_permission",
                                json!({
                                    "sessionId": "fake-sess-1",
                                    "toolCall": {
                                        "toolCallId": format!("tc-inc3-deny-retry-{count}"),
                                        "title": "Run touch blocked.txt",
                                        "kind": "execute",
                                        "rawInput": { "command": "touch blocked.txt" }
                                    },
                                    "options": [
                                        { "optionId": "reject-once-id", "kind": "reject_once", "name": "Reject once" }
                                    ]
                                }),
                            );
                            send_frame(
                                &out,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "method": "session/update",
                                    "params": {
                                        "sessionId": "fake-sess-1",
                                        "update": {
                                            "sessionUpdate": "agent_message_chunk",
                                            "content": { "type": "text", "text": format!("ABORT_COUNT={count}") }
                                        }
                                    }
                                }),
                            );
                            if let Some(id) = id.as_ref() {
                                send_frame(
                                    &out,
                                    &json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": { "stopReason": "cancelled" }
                                    }),
                                );
                            }
                            return;
                        }
                    }

                    if text.contains("INC4_TOOL_META") {
                        // 1) Initial tool_call with full metadata, then stateless in_progress + completed updates omitting title/kind/rawInput.
                        for upd in [
                            json!({
                                "sessionUpdate": "tool_call", "toolCallId": "tc-inc4-1",
                                "title": "View Cargo.toml", "kind": "read", "status": "pending",
                                "rawInput": { "path": "Cargo.toml", "offset": 5 },
                                "locations": [{ "path": "Cargo.toml" }],
                                "_meta": { "toolName": "view_file" }
                            }),
                            json!({
                                "sessionUpdate": "tool_call_update", "toolCallId": "tc-inc4-1",
                                "status": "in_progress"
                            }),
                            json!({
                                "sessionUpdate": "tool_call_update", "toolCallId": "tc-inc4-1",
                                "status": "completed",
                                "content": [{ "type": "content", "content": { "type": "text", "text": "[workspace]\nmembers = [\"crates/*\"]" } }],
                                "rawOutput": { "lines": 2 }
                            }),
                            // 2) Terminal-only tool_call_update without prior pending/in_progress.
                            json!({
                                "sessionUpdate": "tool_call_update", "toolCallId": "tc-inc4-terminal",
                                "title": "Search Cargo", "kind": "search", "status": "completed",
                                "rawInput": { "pattern": "code-harness", "path": "crates" },
                                "rawOutput": { "output": "crates/code-harness/Cargo.toml:2" }
                            }),
                        ] {
                            send_frame(
                                &out,
                                &json!({
                                    "jsonrpc": "2.0", "method": "session/update",
                                    "params": { "sessionId": "fake-sess-1", "update": upd }
                                }),
                            );
                        }
                        finish_turn("INC4_ACP_OK");
                        return;
                    }

                    if text.contains("WAIT_CANCEL") {
                        for _ in 0..100 {
                            if cancelled_arc.load(Ordering::SeqCst) {
                                break;
                            }
                            std::thread::sleep(Duration::from_millis(25));
                        }
                        if let Some(id) = id.as_ref() {
                            send_frame(
                                &out,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": { "stopReason": "cancelled" }
                                }),
                            );
                        }
                        return;
                    }

                    let send_upd = |upd: Value| {
                        send_frame(
                            &out,
                            &json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"fake-sess-1","update":upd}}),
                        );
                    };
                    if text.contains("INC5_SUBAGENT_TASK") {
                        let start_args = json!({"action":"start","harness":"codex","title":"Audit harness crate","prompt":"CHILD_OK_PROMPT"});
                        send_upd(
                            json!({"sessionUpdate":"tool_call","toolCallId":"tc-inc5-start-wrap","title":"cockpit-code-mcp/agents","kind":"mcp","status":"in_progress","_meta":{"toolName":"mcp__cockpit-code-mcp__agents"},"rawInput":start_args}),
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
                                &json!({"jsonrpc":"2.0","id":505,"method":"tools/call","params":{"name":"agents","arguments":start_args}}),
                            );
                        }
                        send_upd(
                            json!({"sessionUpdate":"tool_call_update","toolCallId":"tc-inc5-start-wrap","status":"completed"}),
                        );
                        send_upd(
                            json!({"sessionUpdate":"tool_call","toolCallId":"tc-inc5-list","title":"cockpit-code-mcp/agents","kind":"mcp","status":"completed","_meta":{"toolName":"mcp__cockpit-code-mcp__agents"},"rawInput":{"action":"list"},"rawOutput":{"text":"[]"}}),
                        );
                        finish_turn("INC5_ACP_OK");
                        return;
                    }
                    if text.contains("INC6_CONTEXT_ONLY") {
                        send_upd(
                            json!({"sessionUpdate":"usage_update","used":14000,"size":200000}),
                        );
                        finish_turn("INC6_CTX_OK");
                        return;
                    }
                    if text.contains("INC6_USAGE_THINKING") {
                        for upd in [
                            json!({"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"Plan step one."}}),
                            json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Intro prose."}}),
                            json!({"sessionUpdate":"tool_call","toolCallId":"tc-inc6-read","title":"Read README.md","kind":"read","status":"completed","rawInput":{"path":"README.md"},"rawOutput":{"text":"ok"}}),
                            json!({"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"Summarize findings."}}),
                            json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"INC6_ACP_OK"}}),
                            json!({"sessionUpdate":"usage_update","inputTokens":1200,"outputTokens":340}),
                        ] {
                            send_upd(upd);
                        }
                        if let Some(id) = id.as_ref() {
                            send_frame(
                                &out,
                                &json!({"jsonrpc":"2.0","id":id,"result":{"stopReason":"end_turn","usage":{"inputTokens":1200,"outputTokens":340,"cachedReadTokens":500,"thoughtTokens":80},"_meta":{"totalCostUsd":0.015}}}),
                            );
                        }
                        return;
                    }
                    if text.contains("INC6_CUMULATIVE_COST_2") {
                        send_upd(
                            json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"INC6_TURN2_OK"}}),
                        );
                        if let Some(id) = id.as_ref() {
                            send_frame(
                                &out,
                                &json!({"jsonrpc":"2.0","id":id,"result":{"stopReason":"end_turn","usage":{"inputTokens":100,"outputTokens":50},"_meta":{"totalCostUsd":0.04}}}),
                            );
                        }
                        return;
                    }
                    if text.contains("INC6_THINKING_EOF") {
                        send_upd(
                            json!({"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"Thinking before sudden EOF"}}),
                        );
                        std::thread::sleep(Duration::from_millis(50));
                        std::process::exit(0);
                    }

                    if reply_text.is_empty() {
                        reply_text = format!("echo:{text}");
                    }

                    finish_turn(&reply_text);
                });
            }
            _ => {
                if let Some(id) = id {
                    send_frame(
                        &stdout,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": { "code": -32601, "message": format!("unknown method {method}") }
                        }),
                    );
                }
            }
        }
    }
}

fn extract_prompt_text(params: &Value) -> String {
    params
        .get("prompt")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|b| b.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

fn parse_host_port(url: &str) -> Option<String> {
    let rest = url.strip_prefix("http://")?;
    let host_port = rest.split('/').next()?;
    Some(host_port.to_owned())
}

fn http_get_status(base_url: &str, path: &str, auth: Option<&str>) -> u16 {
    let Some(addr) = parse_host_port(base_url) else {
        return 0;
    };
    let Ok(mut stream) = TcpStream::connect(&addr) else {
        return 0;
    };
    let mut req = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
    if let Some(a) = auth {
        req.push_str(&format!("Authorization: {a}\r\n"));
    }
    req.push_str("\r\n");
    let _ = stream.write_all(req.as_bytes());
    let mut resp = String::new();
    let _ = stream.read_to_string(&mut resp);
    resp.lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse().ok())
        .unwrap_or(0)
}

fn http_post_json(url: &str, auth: &str, body: &Value) -> Value {
    let Some(addr) = parse_host_port(url) else {
        return Value::Null;
    };
    let Ok(mut stream) = TcpStream::connect(&addr) else {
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
