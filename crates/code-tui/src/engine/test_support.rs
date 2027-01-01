use super::*;
use std::sync::atomic::{AtomicU64, Ordering};

pub(crate) fn engine_event(event: EngineEvent) -> Option<UiEvent> {
    translate(event, None, "root")
}

pub(crate) struct TestDir(pub PathBuf);

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A new session on `directories`, opened like `Engine::start` does.
pub(crate) fn at(directories: Directories, cwd: PathBuf) -> (Engine, EventRx) {
    at_with_options(directories, cwd, None)
}

/// A new session on `directories` with an injected external harness host.
pub(crate) fn at_with_harness_host(
    directories: Directories,
    cwd: PathBuf,
    host: std::sync::Arc<dyn code_engine::harness_api::ExternalHarnessHost>,
) -> (Engine, EventRx) {
    at_with_options(directories, cwd, Some(host))
}

fn at_with_options(
    directories: Directories,
    cwd: PathBuf,
    harness_host: Option<std::sync::Arc<dyn code_engine::harness_api::ExternalHarnessHost>>,
) -> (Engine, EventRx) {
    let path = directories.config.join("config.json");
    let mut config: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    if config["skills"].get("suggest").is_none() {
        config["skills"]["suggest"] = serde_json::json!(false);
        std::fs::write(&path, config.to_string()).unwrap();
    }
    let store = ConfigStore::load(directories.clone()).unwrap();
    let session = Session::create(
        store.clone(),
        cwd.clone(),
        SessionOptions {
            harness_host: harness_host.clone(),
            ..SessionOptions::default()
        },
    )
    .unwrap();
    let rx = subscribe(&session, cwd.clone());
    let mut engine = Engine::for_test(directories, store, session, cwd);
    if let Some(host) = harness_host {
        engine = engine.with_harness_host(host);
    }
    engine.discovery_updated();
    (engine, rx)
}

/// A resumed session with a large completed journal and a small current one.
pub(crate) async fn paged_session(items: usize) -> (TestDir, Engine, EventRx) {
    use std::io::Write;
    let (dir, mut engine, _) = engine();
    engine.rename("paged history").unwrap();
    let id = engine.session_id();
    engine.close().await;
    let contexts = dir
        .0
        .join("data/sessions")
        .join(&id)
        .join("agents/root/contexts");
    let mut sequence = 0;
    let mut write_context = |number: u32, events: Vec<HistoryEvent>| {
        let file = std::fs::File::create(contexts.join(format!("{number:04}.jsonl"))).unwrap();
        let mut file = std::io::BufWriter::new(file);
        for event in events {
            sequence += 1;
            let envelope = EventEnvelope {
                version: 1,
                id: format!("event-{sequence}"),
                session_id: id.clone(),
                agent_id: "root".into(),
                turn_id: None,
                attempt_id: None,
                sequence,
                ts: "2026-01-01T00:00:00Z".into(),
                words: None,
                root_steer_transition: None,
                event,
            };
            serde_json::to_writer(&mut file, &envelope).unwrap();
            file.write_all(b"\n").unwrap();
        }
    };
    let mut old: Vec<_> = (0..items)
        .map(|i| HistoryEvent::User {
            text: format!("history-{i:05}"),
            attachments: vec![],
        })
        .collect();
    old.push(HistoryEvent::Compaction {
        summary: "saved summary".into(),
    });
    write_context(1, old);
    let mut current = vec![HistoryEvent::Compaction {
        summary: "saved summary".into(),
    }];
    current.extend((0..80).map(|i| HistoryEvent::User {
        text: format!("current-{i:03}"),
        attachments: vec![],
    }));
    write_context(2, current);
    let directories = Directories {
        config: dir.0.join("config"),
        data: dir.0.join("data"),
        cache: dir.0.join("cache"),
    };
    let (mut engine, _) = at(directories, dir.0.clone());
    let rx = match engine.switch(Target::Resume(id)) {
        Ok(rx) => rx,
        Err(OpenError::Other(e)) => panic!("resume paged session: {e}"),
        Err(OpenError::Locked(_)) => panic!("paged session is still locked"),
    };
    (dir, engine, rx)
}

pub(crate) fn engine() -> (TestDir, Engine, EventRx) {
    engine_with(None)
}

/// A resumed session whose journal holds one agent usage record: the meter a
/// reopened session starts from.
pub(crate) async fn session_with_usage(
    used: u64,
    window: Option<u64>,
) -> (TestDir, Engine, EventRx) {
    use std::io::Write;
    let (dir, mut engine, _) = engine();
    let id = engine.session_id();
    engine.rename("usage resume").unwrap();
    engine.close().await;
    // The usage names model `p/m`; make that the resumed session's model.
    let providers = dir.0.join("config/providers");
    std::fs::create_dir_all(&providers).unwrap();
    std::fs::write(
        dir.0.join("config/config.json"),
        r#"{"defaultModel":"p/m","skills":{"suggest":false}}"#,
    )
    .unwrap();
    std::fs::write(
        providers.join("p.json"),
        serde_json::json!({"type":"openai-chat","baseUrl":"http://127.0.0.1:9",
            "models":{"m":{"capabilities":{"input":["text"],"output":["text"],"tools":true}}}})
        .to_string(),
    )
    .unwrap();
    let contexts = dir
        .0
        .join("data/sessions")
        .join(&id)
        .join("agents/root/contexts");
    std::fs::create_dir_all(&contexts).unwrap();
    let record = HistoryEvent::Usage {
        usage: code_engine::schema::UsageRecord {
            call_id: "call".into(),
            session_id: id.clone(),
            agent_id: "root".into(),
            provider: "p".into(),
            endpoint: "e".into(),
            attempt: 0,
            input_estimate: None,
            // The model the session resumes with (`defaultModel`).
            model: "p/m".into(),
            kind: "agent".into(),
            tokens: Default::default(),
            cost_usd: None,
            partial: false,
            context_used: Some(used),
            context_window: window,
            quota: None,
        },
    };
    let envelope = EventEnvelope {
        version: 1,
        id: "event-1".into(),
        session_id: id.clone(),
        agent_id: "root".into(),
        turn_id: None,
        attempt_id: None,
        sequence: 1,
        ts: "2026-01-01T00:00:00Z".into(),
        words: None,
        root_steer_transition: None,
        event: record,
    };
    let file = std::fs::File::create(contexts.join("0001.jsonl")).unwrap();
    let mut file = std::io::BufWriter::new(file);
    serde_json::to_writer(&mut file, &envelope).unwrap();
    file.write_all(b"\n").unwrap();
    drop(file);
    let directories = Directories {
        config: dir.0.join("config"),
        data: dir.0.join("data"),
        cache: dir.0.join("cache"),
    };
    let (mut engine, _) = at(directories, dir.0.clone());
    let rx = match engine.switch(Target::Resume(id)) {
        Ok(rx) => rx,
        Err(OpenError::Other(e)) => panic!("resume session with usage: {e}"),
        Err(OpenError::Locked(_)) => panic!("resumed session is still locked"),
    };
    (dir, engine, rx)
}

/// A new directory that no other test has: making it fails when it exists, as one
/// left by a killed run whose process id came round again does.
fn own_dir() -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    loop {
        let path = std::env::temp_dir().join(format!(
            "code-tui-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        match std::fs::create_dir(&path) {
            Ok(()) => return path,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => panic!("{}: {e}", path.display()),
        }
    }
}

/// Waits until a background worker has sent its `answer` or is gone; the channel
/// returned then holds what it sent, for the code that polls it.
pub(crate) async fn answered<T: Send + 'static>(
    answer: std_mpsc::Receiver<T>,
) -> std_mpsc::Receiver<T> {
    let wait = move || answer.recv_timeout(std::time::Duration::from_secs(20));
    let sent = tokio::task::spawn_blocking(wait).await.unwrap();
    let (tx, rx) = std_mpsc::channel();
    match sent {
        Ok(sent) => tx.send(sent).unwrap(),
        Err(std_mpsc::RecvTimeoutError::Disconnected) => {}
        Err(std_mpsc::RecvTimeoutError::Timeout) => panic!("the background worker never answered"),
    }
    rx
}

/// Waits until the model selection in progress, if any, has its result to poll.
pub(crate) async fn model_selection_answered(engine: &mut Engine) {
    if let Some(selection) = engine.model_selection.take() {
        engine.model_selection = Some(answered(selection).await);
    }
}

/// An engine whose default model is a `sh` script over the messages file (`$1`).
pub(crate) fn engine_with(model: Option<&str>) -> (TestDir, Engine, EventRx) {
    let path = own_dir();
    let directories = Directories {
        config: path.join("config"),
        data: path.join("data"),
        cache: path.join("cache"),
    };
    std::fs::create_dir_all(&directories.config).unwrap();
    std::fs::write(
        directories.config.join("config.json"),
        r#"{"skills":{"suggest":false}}"#,
    )
    .unwrap();
    if let Some(script) = model {
        let providers = directories.config.join("providers");
        std::fs::create_dir_all(&providers).unwrap();
        std::fs::write(
            directories.config.join("config.json"),
            r#"{"defaultModel":"p/m","permissions":{"mode":"yolo"},"skills":{"suggest":false}}"#,
        )
        .unwrap();
        std::fs::write(
            providers.join("p.json"),
            serde_json::json!({"type":"command",
                "command":{"argv":["sh","-c",script,"sh","{messagesFile}"],"output":"jsonl"},
                "models":{"m":{"capabilities":{"output":["text"],"tools":true}}}})
            .to_string(),
        )
        .unwrap();
    }
    let (engine, _) = at(directories, path.clone());
    let (_, rx) = mpsc::unbounded_channel();
    (TestDir(path), engine, rx)
}
