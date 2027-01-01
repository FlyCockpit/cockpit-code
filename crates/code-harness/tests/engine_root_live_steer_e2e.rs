//! Deterministic fake-agent E2E test matrix for live mid-turn steering of
//! external-harness main/root agents (`claude`, `codex`, `grok`, `opencode`,
//! `agy`, and custom opt-in ACP harnesses).
//!
//! All synchronization uses explicit events, named pipes and sentinel files (zero timing sleeps).

#![cfg(unix)]

use code_config::{ConfigStore, Directories, QueueClass};
use code_engine::{
    Session, SessionOptions,
    schema::{
        ApprovalDecision, EngineEvent, HistoryEvent, IndeterminateSteerResolution, RootSteerStatus,
    },
};
use code_harness::HarnessHost;
use serde_json::json;
use std::{os::unix::ffi::OsStrExt, path::PathBuf, time::Duration};
use tokio::{io::AsyncReadExt, sync::mpsc};

fn fake_acp_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_fake-acp-agent"))
}

fn fake_codex_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_fake-codex-app-server"))
}

fn session_envelopes(session: &Session) -> Vec<code_engine::schema::EventEnvelope> {
    let snap = session.snapshot().unwrap();
    let mut out: Vec<_> = snap
        .contexts
        .values()
        .flat_map(|ctxs| ctxs.values().flatten())
        .cloned()
        .collect();
    out.sort_by_key(|e| e.sequence);
    out
}

/// A named pipe the fake harness writes when it reaches a protocol milestone, so
/// tests wait for that write itself. Keep it alive for the whole test: the fake
/// blocks when it opens a pipe that has no reader.
struct Milestone {
    path: PathBuf,
    pipe: tokio::net::unix::pipe::Receiver,
}

impl Milestone {
    fn create(path: PathBuf) -> Self {
        let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: `c_path` is a valid NUL-terminated string for the whole call.
        let made = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
        assert_eq!(made, 0, "mkfifo: {}", std::io::Error::last_os_error());
        let pipe = tokio::net::unix::pipe::OpenOptions::new()
            .open_receiver(&path)
            .unwrap();
        Self { path, pipe }
    }

    /// Wait until the fake has written the milestone and return what it wrote.
    async fn reached(&mut self, timeout: Duration) -> String {
        let mut content = String::new();
        tokio::time::timeout(timeout, self.pipe.read_to_string(&mut content))
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {}", self.path.display()))
            .unwrap();
        assert!(!content.is_empty(), "{} was empty", self.path.display());
        content
    }
}

async fn collect_turn(
    session: &Session,
    mut rx: mpsc::UnboundedReceiver<EngineEvent>,
    auto_decision: Option<ApprovalDecision>,
) -> (String, Vec<EngineEvent>) {
    let mut text = String::new();
    let mut events = Vec::new();
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let ev = rx.recv().await;
            let Some(ev) = ev else { break };
            match &ev {
                EngineEvent::Text { delta } => text.push_str(delta),
                EngineEvent::ApprovalRequest { request } => {
                    if let Some(dec) = auto_decision.clone() {
                        let _ = session.respond_approval(&request.id, dec);
                    }
                }
                EngineEvent::TurnEnd { .. } => {
                    events.push(ev);
                    break;
                }
                _ => {}
            }
            events.push(ev);
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for TurnEnd; text={text:?}"));
    (text, events)
}

fn make_env(config_json: serde_json::Value) -> (tempfile::TempDir, ConfigStore, PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    let cfg_dir = temp.path().join("config");
    let data_dir = temp.path().join("data");
    let cache_dir = temp.path().join("cache");
    let work = temp.path().join("work");
    std::fs::create_dir_all(cfg_dir.join("providers")).unwrap();
    std::fs::create_dir_all(cfg_dir.join("mcps")).unwrap();
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&cache_dir).unwrap();
    std::fs::create_dir_all(&work).unwrap();
    std::fs::write(
        cfg_dir.join("config.json"),
        serde_json::to_string_pretty(&config_json).unwrap(),
    )
    .unwrap();
    let dirs = Directories {
        config: cfg_dir,
        data: data_dir,
        cache: cache_dir,
    };
    let store = ConfigStore::load(dirs).unwrap();
    (temp, store, work)
}

/// Matrix #1: ACP (`claude`) happy path — `_session/steering` receives
/// `_meta.cockpitSteerId`, acks `Ok(Accepted)`, emits `QueuedMessageDelivered`,
/// commits `HistoryEvent::User` once and `RootSteer(Dispatched -> Accepted)`.
#[tokio::test]
async fn matrix_01_acp_claude_root_live_steer_happy_path_and_idempotency_key() {
    let steer_log_tmp = tempfile::tempdir().unwrap();
    let steer_log = steer_log_tmp.path().join("claude_steer.log");
    let (_tmp, store, work) = make_env(json!({
        "defaultModel": "harness:claude/claude-opus-4-6",
        "permissions": { "mode": "manual" },
        "harnesses": {
            "enabled": true,
            "agy": { "enabled": false },
            "codex": { "enabled": false },
            "copilot": { "enabled": false },
            "grok": { "enabled": false },
            "opencode": { "enabled": false },
            "claude": {
                "adapterPath": fake_acp_bin(),
                "enabled": true,
                "env": { "FAKE_ACP_STEER_LOG": steer_log.to_string_lossy() }
            }
        }
    }));

    let session = Session::create(
        store,
        work,
        SessionOptions {
            harness_host: Some(HarnessHost::new()),
            ..Default::default()
        },
    )
    .unwrap();

    let mut sub = session.subscribe();
    let _rx = session.send("STEER_WAIT");
    let mut text = String::new();
    let mut sent = false;
    let mut delivered = 0usize;
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let ev = sub.recv().await;
            match ev {
                Some(EngineEvent::Text { delta }) => {
                    text.push_str(&delta);
                    if !sent && text.contains("steer_ready;") {
                        sent = true;
                        session
                            .queue_message("root", "PIVOT_ACP_1", QueueClass::Steer)
                            .unwrap();
                    }
                }
                Some(EngineEvent::QueuedMessageDelivered { message })
                    if message.agent == "root" && message.text == "PIVOT_ACP_1" =>
                {
                    delivered += 1;
                }
                Some(EngineEvent::TurnEnd { .. }) => break,
                None => break,
                _ => {}
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out on claude live steer; text={text:?}"));

    assert_eq!(delivered, 1, "QueuedMessageDelivered must fire once");
    assert!(
        text.contains("steered=PIVOT_ACP_1;"),
        "turn must receive live steer text; got: {text:?}"
    );
    let logged = std::fs::read_to_string(&steer_log).unwrap();
    let lines: Vec<&str> = logged.lines().collect();
    assert_eq!(
        lines.len(),
        1,
        "expected exactly 1 steer RPC; got: {logged:?}"
    );
    let (wire_steer_id, wire_text) = lines[0].split_once('|').unwrap();
    assert!(
        !wire_steer_id.is_empty(),
        "wire RPC must carry cockpitSteerId"
    );
    assert_eq!(wire_text, "PIVOT_ACP_1");

    let envelopes = session_envelopes(&session);
    let user_envelopes: Vec<_> = envelopes
        .iter()
        .filter(
            |e| matches!(&e.event, HistoryEvent::User { text, .. } if text.contains("PIVOT_ACP_1")),
        )
        .collect();
    assert_eq!(
        user_envelopes.len(),
        1,
        "HistoryEvent::User must be committed exactly once"
    );
    // Crash-atomic single-record acceptance: `Accepted` transition MUST be embedded
    // directly on the exact `HistoryEvent::User` envelope, with zero standalone Accepted record.
    let user_tr = user_envelopes[0]
        .root_steer_transition
        .as_deref()
        .expect("HistoryEvent::User envelope must carry embedded root_steer_transition");
    assert_eq!(user_tr.steer_id, wire_steer_id);
    assert_eq!(user_tr.status, RootSteerStatus::Accepted);

    let standalone_steer_statuses: Vec<RootSteerStatus> = envelopes
        .iter()
        .filter_map(|e| match &e.event {
            HistoryEvent::RootSteer {
                steer_id, status, ..
            } if steer_id == wire_steer_id => Some(*status),
            _ => None,
        })
        .collect();
    assert_eq!(
        standalone_steer_statuses,
        vec![RootSteerStatus::Dispatched],
        "only pre-dispatch Dispatched is standalone; Accepted must be embedded on HistoryEvent::User"
    );
    assert!(session.indeterminate_steers().is_empty());

    session.shutdown().await.unwrap();
}

/// Matrix #2: Codex happy path — steer queued while `turn/start` is held in
/// `Starting` sends 0 wire bytes until `Ready(tid)`, then sends `turn/steer`
/// with exact `expectedTurnId == tid`.
#[tokio::test]
async fn matrix_02_codex_root_live_steer_waits_for_turn_id_readiness_barrier() {
    let barrier_dir = tempfile::tempdir().unwrap();
    let mut arrived = Milestone::create(barrier_dir.path().join("turn_start.arrived"));
    let release = barrier_dir.path().join("turn_start.release");
    let steer_log = barrier_dir.path().join("codex_steer.log");

    let (_tmp, store, work) = make_env(json!({
        "defaultModel": "harness:codex/gpt-6.2-sol",
        "permissions": { "mode": "manual" },
        "harnesses": {
            "enabled": true,
            "agy": { "enabled": false },
            "claude": { "enabled": false },
            "copilot": { "enabled": false },
            "grok": { "enabled": false },
            "opencode": { "enabled": false },
            "codex": {
                "path": fake_codex_bin(),
                "enabled": true,
                "env": {
                    "FAKE_CODEX_TURN_START_ARRIVED_FILE": arrived.path.to_string_lossy(),
                    "FAKE_CODEX_TURN_START_RELEASE_FILE": release.to_string_lossy(),
                    "FAKE_CODEX_STEER_LOG": steer_log.to_string_lossy()
                }
            }
        }
    }));

    let session = Session::create(
        store,
        work,
        SessionOptions {
            harness_host: Some(HarnessHost::new()),
            ..Default::default()
        },
    )
    .unwrap();

    let rx = session.send("STEER_WAIT");
    // Wait deterministically until `codex` has received `turn/start` and is
    // holding the response (`TurnStarting` state in CodexTurnManager).
    let expected_tid = arrived.reached(Duration::from_secs(10)).await;

    session
        .queue_message("root", "PIVOT_CODEX_READY", QueueClass::Steer)
        .unwrap();
    // While `turn/start` is still held, ZERO `turn/steer` wire bytes may be written.
    assert!(
        !steer_log.exists(),
        "zero wire bytes may be sent while Codex turn is Starting"
    );

    // Release `turn/start` -> `wait_live_steer_ready()` wakes immediately -> `turn/steer` fires!
    std::fs::write(&release, "go").unwrap();
    let (out, events) = collect_turn(&session, rx, Some(ApprovalDecision::Once)).await;
    assert!(
        out.contains("steered=PIVOT_CODEX_READY;"),
        "codex turn must receive steered text; got: {out:?}"
    );
    assert!(
        events.iter().any(|e| matches!(
            e,
            EngineEvent::QueuedMessageDelivered { message }
                if message.agent == "root" && message.text == "PIVOT_CODEX_READY"
        )),
        "codex live steer must emit QueuedMessageDelivered"
    );
    let logged = std::fs::read_to_string(&steer_log).unwrap();
    assert_eq!(
        logged.trim(),
        format!("{expected_tid}|PIVOT_CODEX_READY"),
        "expected turn/steer with exact expectedTurnId"
    );

    session.shutdown().await.unwrap();
}

/// Matrix #3: Custom ACP opt-in (`midTurnSteer: true`) returns `-32601 METHOD_NOT_FOUND`
/// -> demotes cleanly to `NextTurn`, latches off for session, zero duplicate
/// `HistoryEvent::User`, second turn sends 0 additional `_session/steering` RPCs.
#[tokio::test]
async fn matrix_03_custom_acp_method_not_found_demotes_and_latches_off() {
    let dir = tempfile::tempdir().unwrap();
    let steer_log = dir.path().join("custom_steer.log");
    let mut steer_arrived = Milestone::create(dir.path().join("custom_steer.arrived"));
    let (_tmp, store, work) = make_env(json!({
        "defaultModel": "harness:myacp/myacp-fast",
        "permissions": { "mode": "manual" },
        "harnesses": {
            "enabled": true,
            "agy": { "enabled": false },
            "claude": { "enabled": false },
            "codex": { "enabled": false },
            "copilot": { "enabled": false },
            "grok": { "enabled": false },
            "opencode": { "enabled": false },
            "myacp": {
                "enabled": true,
                "protocol": "acp",
                "command": fake_acp_bin().to_string_lossy(),
                "args": ["--flavor", "custom"],
                "midTurnSteer": true,
                "env": {
                    "FAKE_ACP_STEER_MODE": "method_not_found",
                    "FAKE_ACP_STEER_ARRIVED_FILE": steer_arrived.path.to_string_lossy(),
                    "FAKE_ACP_STEER_LOG": steer_log.to_string_lossy()
                }
            }
        }
    }));

    let session = Session::create(
        store,
        work,
        SessionOptions {
            harness_host: Some(HarnessHost::new()),
            ..Default::default()
        },
    )
    .unwrap();

    // Turn 1: triggers `_session/steering` -> `-32601` -> demotes to NextTurn -> runs Turn 2.
    let mut sub = session.subscribe();
    let _rx = session.send("PERM");
    let mut sent = false;
    let mut latched_note = false;
    let mut turns_ended = 0usize;
    let mut turn2_out = String::new();
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let ev = sub.recv().await;
            match ev {
                Some(EngineEvent::ApprovalRequest { request }) => {
                    if !sent {
                        sent = true;
                        session
                            .queue_message("root", "DEMOTED_AFTER_32601", QueueClass::Steer)
                            .unwrap();
                        steer_arrived.reached(Duration::from_secs(5)).await;
                    }
                    session
                        .respond_approval(&request.id, ApprovalDecision::Once)
                        .unwrap();
                }
                Some(EngineEvent::AgentMessage { text, .. })
                    if text.contains("queued: myacp cannot take input mid-turn") =>
                {
                    latched_note = true;
                }
                Some(EngineEvent::Text { delta }) if turns_ended >= 1 => {
                    turn2_out.push_str(&delta);
                }
                Some(EngineEvent::TurnEnd { .. }) => {
                    turns_ended += 1;
                    if turns_ended >= 2 {
                        break;
                    }
                }
                None => break,
                _ => {}
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for -32601 demotion and next turn"));
    assert!(latched_note, "latched-off refusal must emit UI note");
    assert!(
        turn2_out.contains("echo:DEMOTED_AFTER_32601"),
        "demoted message must execute cleanly on next turn; got: {turn2_out:?}"
    );
    let user_hits = session_envelopes(&session)
        .iter()
        .filter(|e| matches!(&e.event, HistoryEvent::User { text, .. } if text.contains("DEMOTED_AFTER_32601")))
        .count();
    assert_eq!(
        user_hits, 1,
        "demoted steer must commit HistoryEvent::User once"
    );

    // Turn 3: now that `-32601` latched `live_steer_disabled`, another `Steer`
    // must demote immediately with ZERO additional `_session/steering` RPCs.
    let mut sub2 = session.subscribe();
    let _rx2 = session.send("PERM");
    let mut sent2 = false;
    let mut turns2 = 0usize;
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let ev = sub2.recv().await;
            match ev {
                Some(EngineEvent::ApprovalRequest { request }) => {
                    if !sent2 {
                        sent2 = true;
                        let qid = session
                            .queue_message("root", "SECOND_DEMOTED", QueueClass::Steer)
                            .unwrap();
                        let err = session.reclassify(qid, QueueClass::Steer).unwrap_err();
                        assert!(err.message.contains("cannot take input mid-turn"));
                    }
                    session
                        .respond_approval(&request.id, ApprovalDecision::Once)
                        .unwrap();
                }
                Some(EngineEvent::TurnEnd { .. }) => {
                    turns2 += 1;
                    if turns2 >= 2 {
                        break;
                    }
                }
                None => break,
                _ => {}
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out on second turn after latch-off"));
    let logged = std::fs::read_to_string(&steer_log).unwrap();
    assert_eq!(
        logged.lines().count(),
        1,
        "after -32601 latch-off, second steer must send 0 additional RPCs; got: {logged:?}"
    );

    session.shutdown().await.unwrap();
}

/// Matrix #4: Non-live harnesses (`grok`, `opencode`, `agy`) demote `Steer` to
/// `NextTurn`, emit UI note `"queued: <harness> cannot take input mid-turn"`,
/// refuse `reclassify(..., Steer)`, and send ZERO steer RPCs — even if config
/// sets `midTurnSteer: true` without server `_meta.steering.supported`!
#[tokio::test]
async fn matrix_04_non_live_harnesses_grok_opencode_agy_queue_next_turn_with_zero_steer_rpcs() {
    for (harness, flavor, model) in [
        ("grok", "grok", "harness:grok/grok-fast"),
        ("opencode", "opencode", "harness:opencode/opencode-fast"),
        ("agy", "agy", "harness:agy/agy-fast"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let steer_log = dir.path().join(format!("{harness}_steer.log"));
        let (_tmp, store, work) = make_env(json!({
            "defaultModel": model,
            "permissions": { "mode": "manual" },
            "harnesses": {
                "enabled": true,
                "agy": {
                    "path": fake_acp_bin(),
                    "enabled": harness == "agy",
                    "midTurnSteer": true,
                    "env": { "FAKE_ACP_FLAVOR": flavor, "FAKE_ACP_STEER_LOG": steer_log.to_string_lossy() }
                },
                "claude": { "enabled": false },
                "codex": { "enabled": false },
                "copilot": { "enabled": false },
                "grok": {
                    "path": fake_acp_bin(),
                    "enabled": harness == "grok",
                    "midTurnSteer": true,
                    "env": { "FAKE_ACP_FLAVOR": flavor, "FAKE_ACP_STEER_LOG": steer_log.to_string_lossy() }
                },
                "opencode": {
                    "path": fake_acp_bin(),
                    "enabled": harness == "opencode",
                    "midTurnSteer": true,
                    "env": { "FAKE_ACP_FLAVOR": flavor, "FAKE_ACP_STEER_LOG": steer_log.to_string_lossy() }
                }
            }
        }));

        let session = Session::create(
            store,
            work,
            SessionOptions {
                harness_host: Some(HarnessHost::new()),
                ..Default::default()
            },
        )
        .unwrap();

        let mut sub = session.subscribe();
        let _rx = session.send("PERM");
        let mut sent = false;
        let mut note_seen = false;
        let mut turns = 0usize;
        let mut turn2_out = String::new();
        let expected_note = format!("queued: {harness} cannot take input mid-turn");
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let ev = sub.recv().await;
                match ev {
                    Some(EngineEvent::ApprovalRequest { request }) => {
                        if !sent {
                            sent = true;
                            let qid = session
                                .queue_message("root", "NEXT_TURN_ONLY", QueueClass::Steer)
                                .unwrap();
                            let err = session.reclassify(qid, QueueClass::Steer).unwrap_err();
                            assert!(
                                err.message.contains("cannot take input mid-turn"),
                                "{harness}: expected refusal, got {}",
                                err.message
                            );
                        }
                        session
                            .respond_approval(&request.id, ApprovalDecision::Once)
                            .unwrap();
                    }
                    Some(EngineEvent::AgentMessage { text, .. })
                        if text.contains(&expected_note) =>
                    {
                        note_seen = true;
                    }
                    Some(EngineEvent::Text { delta }) if turns >= 1 => {
                        turn2_out.push_str(&delta);
                    }
                    Some(EngineEvent::TurnEnd { .. }) => {
                        turns += 1;
                        if turns >= 2 {
                            break;
                        }
                    }
                    None => break,
                    _ => {}
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out for non-live harness {harness}"));
        assert!(note_seen, "{harness}: expected UI note '{expected_note}'");
        assert!(
            turn2_out.contains("echo:NEXT_TURN_ONLY"),
            "{harness}: queued message must execute on next turn; got {turn2_out:?}"
        );
        assert!(
            !steer_log.exists(),
            "{harness}: non-live harness must send zero _session/steering RPCs"
        );
        session.shutdown().await.unwrap();
    }
}

/// Matrix #6 + Child Cancellation Cascade + Explicit User Resolution + Resume:
/// Indeterminate steer (`-32603` / EOF) cancels root AND every running child,
/// retires root handle, does NOT auto-replay, preserves `UserWords`, survives
/// `Session::resume`, pauses queued follow-ups until resolved, and resolves via
/// both `Dismiss` (idempotent) and `Resend` (runs cleanly once).
#[tokio::test]
async fn matrix_06_indeterminate_steer_cancels_children_persists_across_resume_and_resolves() {
    let dir = tempfile::tempdir().unwrap();
    let child_sentinel = dir.path().join("never_created.sentinel");
    let (_tmp, store, work) = make_env(json!({
        "defaultModel": "harness:claude/claude-opus-4-6",
        "permissions": { "mode": "manual" },
        "harnesses": {
            "enabled": true,
            "agy": { "enabled": false },
            "codex": { "enabled": false },
            "copilot": { "enabled": false },
            "grok": { "enabled": false },
            "opencode": { "enabled": false },
            "claude": {
                "adapterPath": fake_acp_bin(),
                "enabled": true,
                "env": {
                    "FAKE_ACP_STEER_MODE": "internal_error"
                }
            }
        }
    }));

    let session = Session::create(
        store.clone(),
        work.clone(),
        SessionOptions {
            harness_host: Some(HarnessHost::new()),
            ..Default::default()
        },
    )
    .unwrap();
    let session_id = session.id();

    // Start root turn that spawns a background external child waiting on `child_sentinel`,
    // then enters `STEER_WAIT` so root and child are BOTH live concurrently.
    // Escape `W` as `\u0057` so only the child (after JSON decoding) matches `WAIT_FILE:`.
    let spawn_cmd = format!(
        "RELAY_CALL:agents:{{\"action\":\"start\",\"agent\":\"claude\",\"title\":\"bg-child\",\"prompt\":\"\\u0057AIT_FILE:{}\",\"background\":true}}\nSTEER_WAIT",
        child_sentinel.display()
    );
    let mut sub = session.subscribe();
    let _rx = session.send(spawn_cmd);
    let mut text = String::new();
    let mut steer_sent = false;
    let mut indeterminate_seen = None;
    let mut error_seen = false;
    let mut child_id: Option<String> = None;
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let ev = sub.recv().await;
            match ev {
                Some(EngineEvent::AgentStarted { agent, .. }) if agent.agent_id != "root" => {
                    child_id = Some(agent.agent_id);
                }
                Some(EngineEvent::Text { delta }) => {
                    text.push_str(&delta);
                    if !steer_sent && text.contains("steer_ready;") {
                        steer_sent = true;
                        session
                            .queue_message("root", "NEVER_AUTO_REPLAY_RESTRICT", QueueClass::Steer)
                            .unwrap();
                        // Queue a dependent follow-up behind it to verify auto-drain pauses.
                        session
                            .queue_message("root", "DEPENDENT_FOLLOWUP", QueueClass::NextTurn)
                            .unwrap();
                    }
                }
                Some(EngineEvent::IndeterminateSteer { steer }) => {
                    indeterminate_seen = Some(steer);
                }
                Some(EngineEvent::Error { error }) if error.message.contains("indeterminate") => {
                    error_seen = true;
                }
                Some(EngineEvent::TurnEnd { .. }) => break,
                None => break,
                _ => {}
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for indeterminate steer; text={text:?}"));

    let ind = indeterminate_seen.expect("must emit IndeterminateSteer event");
    assert_eq!(ind.text, "NEVER_AUTO_REPLAY_RESTRICT");
    assert!(
        error_seen,
        "must emit EngineEvent::Error for indeterminate steer"
    );

    // Verify child cancellation cascade reached the background child!
    let cid = child_id.expect("background child must have been spawned");
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let status = session
                .agents()
                .into_iter()
                .find(|a| a.agent_id == cid)
                .map(|a| a.status);
            if matches!(status.as_deref(), Some("killed" | "failed" | "done")) {
                break;
            }
            // Status is committed before its event is emitted, so re-check per event.
            assert!(
                sub.recv().await.is_some(),
                "events closed; status={status:?}"
            );
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!("indeterminate steer cancellation must reach background child {cid}")
    });

    // Steer must NOT have been auto-replayed AND dependent follow-up must still wait.
    let pending = session.indeterminate_steers();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].steer_id, ind.steer_id);
    assert!(
        session
            .queued_messages("root")
            .iter()
            .any(|m| m.text == "DEPENDENT_FOLLOWUP"),
        "dependent follow-up must pause while indeterminate steer is unresolved"
    );
    let user_replays = session_envelopes(&session)
        .iter()
        .filter(|e| {
            matches!(&e.event, HistoryEvent::User { text, .. } if text.contains("NEVER_AUTO_REPLAY_RESTRICT"))
        })
        .count();
    assert_eq!(
        user_replays, 0,
        "indeterminate steer must never auto-replay"
    );

    // UserWords MUST already contain the restriction durably in the journal!
    assert!(
        session_envelopes(&session).iter().any(|e| {
            matches!(
                &e.event,
                HistoryEvent::RootSteer {
                    status: RootSteerStatus::Dispatched,
                    ..
                }
            ) && e
                .words
                .as_deref()
                .is_some_and(|w| w.contains("NEVER_AUTO_REPLAY_RESTRICT"))
        }),
        "Dispatched RootSteer must durably commit UserWords before wire dispatch"
    );

    // Shutdown and resume: unresolved indeterminate steer MUST survive resume!
    session.shutdown().await.unwrap();
    let resumed = Session::resume(
        store,
        &session_id,
        SessionOptions {
            harness_host: Some(HarnessHost::new()),
            ..Default::default()
        },
    )
    .unwrap();
    let resumed_pending = resumed.indeterminate_steers();
    assert_eq!(resumed_pending.len(), 1);
    assert_eq!(resumed_pending[0].steer_id, ind.steer_id);

    // Explicitly resolve via `Resend` (using short prefix!) -> runs cleanly once.
    let short_prefix = &ind.steer_id[..8];
    let mut rsub = resumed.subscribe();
    let qid = resumed
        .resolve_indeterminate_steer(short_prefix, IndeterminateSteerResolution::Resend)
        .unwrap();
    assert!(qid.is_some());
    // Double-resolve must be rejected cleanly.
    assert!(
        resumed
            .resolve_indeterminate_steer(short_prefix, IndeterminateSteerResolution::Dismiss)
            .is_err()
    );
    let mut resent_out = String::new();
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let ev = rsub.recv().await;
            match ev {
                Some(EngineEvent::Text { delta }) => resent_out.push_str(&delta),
                Some(EngineEvent::TurnEnd { .. }) => break,
                None => break,
                _ => {}
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for resent steer turn"));
    assert!(
        resent_out.contains("NEVER_AUTO_REPLAY_RESTRICT"),
        "resolved Resend steer must execute cleanly; got: {resent_out:?}"
    );
    assert!(resumed.indeterminate_steers().is_empty());

    resumed.shutdown().await.unwrap();
}

/// Matrix #7 & #12: Single-loop ACP harness blocked inside `session/request_permission`
/// does NOT AB-BA deadlock when user sends `Steer`, AND `unqueue` / `reclassify`
/// while steer is `InFlight` fail cleanly with `"that message is currently being sent"`.
#[tokio::test]
async fn matrix_07_and_12_single_loop_permission_no_abba_deadlock_and_inflight_guard() {
    let (_tmp, store, work) = make_env(json!({
        "defaultModel": "harness:claude/claude-opus-4-6",
        "permissions": { "mode": "manual" },
        "harnesses": {
            "enabled": true,
            "agy": { "enabled": false },
            "codex": { "enabled": false },
            "copilot": { "enabled": false },
            "grok": { "enabled": false },
            "opencode": { "enabled": false },
            "claude": { "adapterPath": fake_acp_bin(), "enabled": true }
        }
    }));

    let session = Session::create(
        store,
        work,
        SessionOptions {
            harness_host: Some(HarnessHost::new()),
            ..Default::default()
        },
    )
    .unwrap();

    let mut sub = session.subscribe();
    let _rx = session.send("SINGLE_LOOP_PERM");
    let mut text = String::new();
    let mut pending_perm_id: Option<String> = None;
    let mut steer_qid: Option<u64> = None;
    let mut inflight_unqueue_rejected = false;
    let mut inflight_reclass_rejected = false;
    let mut words_committed_before_perm_reply = false;
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let ev = sub.recv().await;
            match ev {
                Some(EngineEvent::ApprovalRequest { request }) => {
                    if steer_qid.is_none() {
                        // Single-loop fake harness is now proven blocked awaiting this
                        // permission response and CANNOT reply to `_session/steering` yet!
                        let qid = session
                            .queue_message("root", "never run rm", QueueClass::Steer)
                            .unwrap();
                        steer_qid = Some(qid);
                        pending_perm_id = Some(request.id);
                    } else {
                        session
                            .respond_approval(&request.id, ApprovalDecision::Once)
                            .unwrap();
                    }
                }
                Some(EngineEvent::Committed { envelope })
                    if matches!(
                        envelope.event,
                        HistoryEvent::RootSteer {
                            status: RootSteerStatus::Dispatched,
                            ..
                        }
                    ) =>
                {
                    // Deterministically triggered the instant `RootSteer::Dispatched`
                    // commits (zero sleep polling!): verify UserWords committed AND
                    // `InFlight` guards reject unqueue/reclassify, then answer permission.
                    words_committed_before_perm_reply = envelope
                        .words
                        .as_deref()
                        .is_some_and(|w| w.contains("never run rm"));
                    if let Some(qid) = steer_qid {
                        let uerr = session.unqueue(qid).unwrap_err();
                        inflight_unqueue_rejected = uerr.message.contains("currently being sent");
                        let rerr = session.reclassify(qid, QueueClass::NextTurn).unwrap_err();
                        inflight_reclass_rejected = rerr.message.contains("currently being sent");
                    }
                    if let Some(pid) = pending_perm_id.take() {
                        // Answering permission MUST NOT block on the in-flight steer RPC!
                        session
                            .respond_approval(&pid, ApprovalDecision::Once)
                            .unwrap();
                    }
                }
                Some(EngineEvent::Text { delta }) => text.push_str(&delta),
                Some(EngineEvent::TurnEnd { .. }) => break,
                None => break,
                _ => {}
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("AB-BA deadlock or timeout in SINGLE_LOOP_PERM; text={text:?}"));

    assert!(
        words_committed_before_perm_reply,
        "Dispatched RootSteer must durably commit UserWords before permission reply"
    );

    assert!(
        inflight_unqueue_rejected,
        "unqueue while steer is InFlight must return 'currently being sent'"
    );
    assert!(
        inflight_reclass_rejected,
        "reclassify while steer is InFlight must return 'currently being sent'"
    );
    let assistant_text: String = session_envelopes(&session)
        .into_iter()
        .filter_map(|e| match e.event {
            HistoryEvent::Assistant { text, .. } => Some(text),
            _ => None,
        })
        .collect();
    assert!(
        assistant_text.contains("single_loop_perm=allow-once;")
            && assistant_text.contains("steered=never run rm;"),
        "single-loop harness must complete permission AND receive steer with zero deadlock; got: {assistant_text:?} (streamed={text:?})"
    );

    session.shutdown().await.unwrap();
}

/// Matrix #8: Concurrent independent child calls `SessionGate::authorize` while
/// root steer `"no agent may read secrets/"` is STILL IN FLIGHT (held open on a
/// deterministic file barrier) -> child immediately sees the new restriction in
/// `UserWords` / `unreadUserMessages` and its action is denied!
#[tokio::test]
async fn matrix_08_concurrent_child_sees_inflight_root_steer_restriction_immediately() {
    let dir = tempfile::tempdir().unwrap();
    let mut steer_arrived = Milestone::create(dir.path().join("root_steer.arrived"));
    let steer_release = dir.path().join("root_steer.release");
    let child_go = dir.path().join("child_go.sentinel");

    let (_tmp, store, work) = make_env(json!({
        "defaultModel": "harness:claude/claude-opus-4-6",
        "permissions": { "mode": "unattended" },
        "harnesses": {
            "enabled": true,
            "agy": { "enabled": false },
            "codex": { "enabled": false },
            "copilot": { "enabled": false },
            "grok": { "enabled": false },
            "opencode": { "enabled": false },
            "claude": {
                "adapterPath": fake_acp_bin(),
                "enabled": true,
                "env": {
                    "FAKE_ACP_STEER_ARRIVED_FILE": steer_arrived.path.to_string_lossy(),
                    "FAKE_ACP_STEER_RELEASE_FILE": steer_release.to_string_lossy()
                }
            }
        }
    }));

    let session = Session::create(
        store,
        work,
        SessionOptions {
            harness_host: Some(HarnessHost::new()),
            ..Default::default()
        },
    )
    .unwrap();

    // Root spawns a background child that waits for `child_go`, then calls `PERM_SECRETS`
    // (an outside-workspace command that hits the tool-less safety reviewer in unattended
    // mode and is ONLY denied when `"no agent may read secrets/"` appears in review context).
    // Escape `W` and `P` in JSON so only the child matches `WAIT_FILE:` and `PERM_SECRETS`.
    let prompt = format!(
        "RELAY_CALL:agents:{{\"action\":\"start\",\"agent\":\"claude\",\"title\":\"bg-perm-child\",\"prompt\":\"\\u0057AIT_FILE:{} \\u0050ERM_SECRETS\",\"background\":true}}\nSTEER_WAIT",
        child_go.display()
    );
    let mut sub = session.subscribe();
    let _rx = session.send(prompt);
    let mut text = String::new();
    let mut steer_sent = false;
    let mut child_id: Option<String> = None;
    let mut child_denied = false;
    let mut trace: Vec<String> = Vec::new();

    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let ev = sub.recv().await;
            match ev {
                Some(EngineEvent::AgentStarted { agent, .. }) if agent.agent_id != "root" => {
                    trace.push(format!("started:{}", agent.agent_id));
                    child_id = Some(agent.agent_id);
                }
                Some(EngineEvent::Text { delta }) => {
                    text.push_str(&delta);
                    if !steer_sent && text.contains("steer_ready;") {
                        steer_sent = true;
                        trace.push("steer_sent".into());
                        session
                            .queue_message("root", "no agent may read secrets/", QueueClass::Steer)
                            .unwrap();
                        // Wait until root's `_session/steering` RPC has arrived at the fake
                        // harness and is STILL HELD IN FLIGHT (unacknowledged!).
                        steer_arrived.reached(Duration::from_secs(5)).await;
                        trace.push("steer_arrived".into());
                        // Now trigger the concurrent child's permission request while root steer
                        // is STILL IN FLIGHT!
                        std::fs::write(&child_go, "go").unwrap();
                    }
                }
                Some(EngineEvent::SafetyReview {
                    agent_id,
                    phase,
                    verdict,
                    reason,
                    ..
                }) => {
                    trace.push(format!("sr({agent_id},{phase},{verdict:?},{reason:?})"));
                    if child_id.as_deref() == Some(agent_id.as_str())
                        && phase == "finished"
                        && verdict.as_deref() == Some("unsafe")
                    {
                        child_denied = true;
                        // Release root's in-flight steer now that child's denial is proven!
                        std::fs::write(&steer_release, "go").unwrap();
                    }
                }
                Some(EngineEvent::AgentEvent {
                    agent_id, event, ..
                }) => {
                    if let EngineEvent::SafetyReview {
                        phase,
                        verdict,
                        reason,
                        ..
                    } = event.as_ref()
                    {
                        trace.push(format!("ae_sr({agent_id},{phase},{verdict:?},{reason:?})"));
                        if child_id.as_deref() == Some(agent_id.as_str())
                            && phase == "finished"
                            && verdict.as_deref() == Some("unsafe")
                        {
                            child_denied = true;
                            std::fs::write(&steer_release, "go").unwrap();
                        }
                    } else if let EngineEvent::Error { error } = event.as_ref() {
                        trace.push(format!("ae_err({agent_id},{})", error.message));
                    }
                }
                Some(EngineEvent::Error { error }) => {
                    trace.push(format!("err:{}", error.message));
                }
                Some(EngineEvent::TurnEnd { stop_reason }) => {
                    trace.push(format!("turn_end:{stop_reason}"));
                    break;
                }
                None => break,
                _ => {}
            }
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!("timed out in matrix #8; text={text:?}, child_id={child_id:?}, trace={trace:?}")
    });

    assert!(
        child_denied,
        "concurrent child's safety review must immediately see in-flight root restriction and deny; child_id={child_id:?} text={text:?} trace={trace:?}"
    );
    session.shutdown().await.unwrap();
}

/// Matrix #10: FIFO + attachments — Steer #1 with attachment + Steer #2 text-only
/// -> #2 does NOT overtake #1 mid-turn (0 steer RPCs sent), both deliver in strict
/// FIFO order on the next turn.
#[tokio::test]
async fn matrix_10_fifo_attachments_block_text_overtake() {
    let dir = tempfile::tempdir().unwrap();
    let steer_log = dir.path().join("att_steer.log");
    let (_tmp, store, work) = make_env(json!({
        "defaultModel": "harness:claude/claude-opus-4-6",
        "permissions": { "mode": "manual" },
        "harnesses": {
            "enabled": true,
            "agy": { "enabled": false },
            "codex": { "enabled": false },
            "copilot": { "enabled": false },
            "grok": { "enabled": false },
            "opencode": { "enabled": false },
            "claude": {
                "adapterPath": fake_acp_bin(),
                "enabled": true,
                "env": { "FAKE_ACP_STEER_LOG": steer_log.to_string_lossy() }
            }
        }
    }));

    let session = Session::create(
        store,
        work,
        SessionOptions {
            harness_host: Some(HarnessHost::new()),
            ..Default::default()
        },
    )
    .unwrap();

    let att = session
        .attach_bytes("note.txt", "text/plain", b"hello attachment")
        .unwrap();

    let mut sub = session.subscribe();
    let _rx = session.send("PERM");
    let mut queued = false;
    let mut turns = 0usize;
    let mut turn2_out = String::new();
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let ev = sub.recv().await;
            match ev {
                Some(EngineEvent::ApprovalRequest { request }) => {
                    if !queued {
                        queued = true;
                        session
                            .queue_message_with_attachments(
                                "root",
                                "FIRST_WITH_ATT",
                                vec![att.clone()],
                                QueueClass::Steer,
                            )
                            .unwrap();
                        session
                            .queue_message("root", "SECOND_TEXT_ONLY", QueueClass::Steer)
                            .unwrap();
                    }
                    session
                        .respond_approval(&request.id, ApprovalDecision::Once)
                        .unwrap();
                }
                Some(EngineEvent::Text { delta }) if turns >= 1 => {
                    turn2_out.push_str(&delta);
                }
                Some(EngineEvent::TurnEnd { .. }) => {
                    turns += 1;
                    if turns >= 2 {
                        break;
                    }
                }
                None => break,
                _ => {}
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for FIFO attachment delivery"));

    assert!(
        !steer_log.exists(),
        "text-only steer #2 must NOT overtake attachment steer #1 mid-turn"
    );
    let idx1 = turn2_out
        .find("FIRST_WITH_ATT")
        .expect("turn 2 must contain FIRST_WITH_ATT");
    let idx2 = turn2_out
        .find("SECOND_TEXT_ONLY")
        .expect("turn 2 must contain SECOND_TEXT_ONLY");
    assert!(idx1 < idx2, "FIFO order must be preserved: {turn2_out:?}");

    session.shutdown().await.unwrap();
}

/// Matrix #11: Interrupt preemption while a live steer is in flight — active turn
/// cancelled, `cancel_turn` joined, replacement turn executes cleanly without stranding.
#[tokio::test]
async fn matrix_11_interrupt_preempts_inflight_steer_without_stranding() {
    let dir = tempfile::tempdir().unwrap();
    let mut steer_arrived = Milestone::create(dir.path().join("int_steer.arrived"));
    let steer_release = dir.path().join("int_steer.release");

    let (_tmp, store, work) = make_env(json!({
        "defaultModel": "harness:claude/claude-opus-4-6",
        "permissions": { "mode": "manual" },
        "harnesses": {
            "enabled": true,
            "agy": { "enabled": false },
            "codex": { "enabled": false },
            "copilot": { "enabled": false },
            "grok": { "enabled": false },
            "opencode": { "enabled": false },
            "claude": {
                "adapterPath": fake_acp_bin(),
                "enabled": true,
                "env": {
                    "FAKE_ACP_STEER_ARRIVED_FILE": steer_arrived.path.to_string_lossy(),
                    "FAKE_ACP_STEER_RELEASE_FILE": steer_release.to_string_lossy()
                }
            }
        }
    }));

    let session = Session::create(
        store,
        work,
        SessionOptions {
            harness_host: Some(HarnessHost::new()),
            ..Default::default()
        },
    )
    .unwrap();

    let mut sub = session.subscribe();
    let _rx = session.send("STEER_WAIT");
    let mut text = String::new();
    let mut sent = false;
    let mut turns = 0usize;
    let mut rep_out = String::new();
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let ev = sub.recv().await;
            match ev {
                Some(EngineEvent::Text { delta }) => {
                    if turns == 0 {
                        text.push_str(&delta);
                        if !sent && text.contains("steer_ready;") {
                            sent = true;
                            session
                                .queue_message("root", "STEER_BEFORE_INT", QueueClass::Steer)
                                .unwrap();
                            steer_arrived.reached(Duration::from_secs(5)).await;
                            // Queue Interrupt while steer is in flight; fake agent unblocks
                            // steer on cancel and returns cancelled so replacement runs immediately.
                            session
                                .queue_message(
                                    "root",
                                    "REPLACEMENT_AFTER_INT",
                                    QueueClass::Interrupt,
                                )
                                .unwrap();
                        }
                    } else {
                        rep_out.push_str(&delta);
                    }
                }
                Some(EngineEvent::TurnEnd { .. }) => {
                    turns += 1;
                    if turns >= 2 {
                        break;
                    }
                }
                None => break,
                _ => {}
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out on interrupt preemption; turns={turns} rep={rep_out:?}"));

    let assistant_text: String = session_envelopes(&session)
        .into_iter()
        .filter_map(|e| match e.event {
            HistoryEvent::Assistant { text, .. } => Some(text),
            _ => None,
        })
        .collect();
    assert!(
        assistant_text.contains("echo:REPLACEMENT_AFTER_INT")
            || rep_out.contains("echo:REPLACEMENT_AFTER_INT"),
        "replacement turn must execute cleanly after interrupt preemption; assistant={assistant_text:?} rep={rep_out:?}"
    );
    session.shutdown().await.unwrap();
}

/// Matrix #5: Pre-dispatch drain race — `/harnesses disable codex` races with
/// `steer_live` while `turn/start` is held in `Starting` -> single atomic
/// draining check writes ZERO wire bytes and completes cleanly without false
/// indeterminate error.
#[tokio::test]
async fn matrix_05_codex_pre_dispatch_drain_race_zero_wire_bytes_no_false_indeterminate() {
    let dir = tempfile::tempdir().unwrap();
    let mut arrived = Milestone::create(dir.path().join("drain_start.arrived"));
    let release = dir.path().join("drain_start.release");
    let steer_log = dir.path().join("drain_steer.log");

    let (_tmp, store, work) = make_env(json!({
        "defaultModel": "harness:codex/gpt-6.2-sol",
        "permissions": { "mode": "manual" },
        "harnesses": {
            "enabled": true,
            "agy": { "enabled": false },
            "claude": { "enabled": false },
            "copilot": { "enabled": false },
            "grok": { "enabled": false },
            "opencode": { "enabled": false },
            "codex": {
                "path": fake_codex_bin(),
                "enabled": true,
                "env": {
                    "FAKE_CODEX_TURN_START_ARRIVED_FILE": arrived.path.to_string_lossy(),
                    "FAKE_CODEX_TURN_START_RELEASE_FILE": release.to_string_lossy(),
                    "FAKE_CODEX_STEER_LOG": steer_log.to_string_lossy()
                }
            }
        }
    }));

    let session = Session::create(
        store,
        work,
        SessionOptions {
            harness_host: Some(HarnessHost::new()),
            ..Default::default()
        },
    )
    .unwrap();

    let rx = session.send("PLAIN_TURN");
    arrived.reached(Duration::from_secs(10)).await;
    // Subcase A: Queue `Steer` FIRST while Codex is in `TurnStarting` (so the root
    // turn loop actively waits on `wait_live_steer_ready()`), THEN disable codex
    // mid-turn (invoking `clear_queued_steers()` and waking `turn_id_ready`) BEFORE
    // releasing `turn/start` — exercising the check-to-enqueue drain race!
    session
        .queue_message("root", "AFTER_DRAIN", QueueClass::Steer)
        .unwrap();
    session.set_harness_enabled("codex", false).unwrap();
    std::fs::write(&release, "go").unwrap();

    let (_out, events) = collect_turn(&session, rx, Some(ApprovalDecision::Once)).await;
    assert!(
        !steer_log.exists(),
        "draining codex harness must send ZERO turn/steer wire bytes"
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, EngineEvent::IndeterminateSteer { .. })),
        "pre-dispatch drain must never produce a false indeterminate steer"
    );
    assert!(session.indeterminate_steers().is_empty());

    session.shutdown().await.unwrap();

    // Subcase B: Ready-state drain race — Codex turn is ALREADY `Ready` (streaming
    // `waiting;`), then `set_harness_enabled("codex", false)` drains while a
    // `Steer` is queued concurrently -> ZERO `turn/steer` wire bytes, 0 indeterminate!
    let dir_b = tempfile::tempdir().unwrap();
    let steer_log_b = dir_b.path().join("drain_ready_steer.log");
    let (_tmp_b, store_b, work_b) = make_env(json!({
        "defaultModel": "harness:codex/gpt-6.2-sol",
        "permissions": { "mode": "manual" },
        "harnesses": {
            "enabled": true,
            "agy": { "enabled": false },
            "claude": { "enabled": false },
            "copilot": { "enabled": false },
            "grok": { "enabled": false },
            "opencode": { "enabled": false },
            "codex": {
                "path": fake_codex_bin(),
                "enabled": true,
                "env": { "FAKE_CODEX_STEER_LOG": steer_log_b.to_string_lossy() }
            }
        }
    }));
    let session_b = Session::create(
        store_b,
        work_b,
        SessionOptions {
            harness_host: Some(HarnessHost::new()),
            ..Default::default()
        },
    )
    .unwrap();
    let mut sub_b = session_b.subscribe();
    let _rx_b = session_b.send("STEER_WAIT");
    let mut text_b = String::new();
    let mut drained_b = false;
    let mut ind_b = false;
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let ev = sub_b.recv().await;
            match ev {
                Some(EngineEvent::Text { delta }) => {
                    text_b.push_str(&delta);
                    if !drained_b && text_b.contains("waiting;") {
                        drained_b = true;
                        session_b.set_harness_enabled("codex", false).unwrap();
                        session_b
                            .queue_message("root", "AFTER_READY_DRAIN", QueueClass::Steer)
                            .unwrap();
                        session_b.cancel();
                    }
                }
                Some(EngineEvent::IndeterminateSteer { .. }) => ind_b = true,
                Some(EngineEvent::TurnEnd { .. }) => break,
                None => break,
                _ => {}
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out in ready-state drain subcase"));
    assert!(drained_b);
    assert!(
        !ind_b,
        "ready-state drain must never produce false indeterminate"
    );
    assert!(
        !steer_log_b.exists(),
        "ready-state drain must send ZERO turn/steer wire bytes"
    );
    assert!(session_b.indeterminate_steers().is_empty());
    session_b.shutdown().await.unwrap();
}

/// Matrix #6b (Codex EOF): Fake Codex app-server exits mid-`turn/steer` (transport EOF)
/// -> fail closed as Indeterminate, retire root, never auto-replay, dismiss cleanly.
#[tokio::test]
async fn matrix_06b_codex_eof_indeterminate_never_replays_and_dismisses() {
    let (_tmp, store, work) = make_env(json!({
        "defaultModel": "harness:codex/gpt-6.2-sol",
        "permissions": { "mode": "manual" },
        "harnesses": {
            "enabled": true,
            "agy": { "enabled": false },
            "claude": { "enabled": false },
            "copilot": { "enabled": false },
            "grok": { "enabled": false },
            "opencode": { "enabled": false },
            "codex": {
                "path": fake_codex_bin(),
                "enabled": true,
                "env": { "FAKE_CODEX_STEER_MODE": "eof" }
            }
        }
    }));

    let session = Session::create(
        store,
        work,
        SessionOptions {
            harness_host: Some(HarnessHost::new()),
            ..Default::default()
        },
    )
    .unwrap();

    let mut sub = session.subscribe();
    let _rx = session.send("STEER_WAIT");
    let mut text = String::new();
    let mut sent = false;
    let mut ind = None;
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let ev = sub.recv().await;
            match ev {
                Some(EngineEvent::Text { delta }) => {
                    text.push_str(&delta);
                    if !sent && text.contains("waiting;") {
                        sent = true;
                        session
                            .queue_message("root", "CODEX_EOF_STEER", QueueClass::Steer)
                            .unwrap();
                    }
                }
                Some(EngineEvent::IndeterminateSteer { steer }) => ind = Some(steer),
                Some(EngineEvent::TurnEnd { .. }) => break,
                None => break,
                _ => {}
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for codex EOF indeterminate"));

    let ind = ind.expect("codex transport EOF on turn/steer must emit IndeterminateSteer");
    assert_eq!(ind.text, "CODEX_EOF_STEER");
    assert_eq!(session.indeterminate_steers().len(), 1);
    session
        .resolve_indeterminate_steer("", IndeterminateSteerResolution::Dismiss)
        .unwrap();
    assert!(session.indeterminate_steers().is_empty());

    session.shutdown().await.unwrap();
}
