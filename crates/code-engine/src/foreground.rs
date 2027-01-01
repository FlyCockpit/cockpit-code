//! Owned foreground runners: conversion transfers ownership; execution never restarts.
use crate::{
    Control, State,
    schema::*,
    tools::{CommitBarrier, ToolOutput},
};
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

struct Sink {
    spool: File,
    job: Option<Arc<crate::jobs::JobHandle>>,
}
/// Which way a foreground run returned before its worker finished.
#[derive(Clone, Copy, PartialEq)]
enum Early {
    Background,
    Question,
}
pub(crate) struct Output {
    sink: Mutex<Sink>,
    early: OnceLock<Early>,
    /// Child reports this run waits for.
    waits: AtomicUsize,
    changed: tokio::sync::Notify,
    child: Mutex<Option<String>>,
    canonical: Mutex<Option<ToolCall>>,
    variation_notes: Mutex<Vec<String>>,
    yield_at: Mutex<Option<Instant>>,
}
impl Output {
    fn new(call: &ToolCall) -> std::io::Result<Self> {
        let output = Self {
            sink: Mutex::new(Sink {
                spool: tempfile::tempfile()?,
                job: None,
            }),
            early: OnceLock::new(),
            waits: AtomicUsize::new(0),
            changed: tokio::sync::Notify::new(),
            child: Mutex::default(),
            canonical: Mutex::default(),
            variation_notes: Mutex::default(),
            yield_at: Mutex::default(),
        };
        *output.canonical.lock().unwrap() = Some(call.clone());
        Ok(output)
    }
    /// The dispatcher's resolved form of this run's call replaces the provisional one.
    pub fn revise(&self, call: &ToolCall, notes: &[String]) {
        let mut canonical = self.canonical.lock().unwrap();
        if canonical
            .as_ref()
            .is_some_and(|current| current.id == call.id)
        {
            *canonical = Some(call.clone());
            *self.variation_notes.lock().unwrap() = notes.to_vec();
        }
    }
    fn variation_notes(&self) -> Vec<String> {
        self.variation_notes.lock().unwrap().clone()
    }
    /// Whether `id` is this run's own call, not one a script in it makes.
    pub fn owns(&self, id: &str) -> bool {
        self.canonical
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|call| call.id == id)
    }
    /// This run's own command has started: it moves to the background if it is
    /// still running after `wait`. Time spent on approval does not count.
    pub fn started(&self, wait: std::time::Duration) {
        *self.yield_at.lock().unwrap() = Instant::now().checked_add(wait);
        self.changed.notify_waiters();
    }
    fn is_task(&self) -> bool {
        self.canonical
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|call| call.name == "task")
    }
    /// A foreground `task` run remembers the child agent it launched.
    pub fn launched_child(&self, id: &str) {
        if self.is_task() {
            *self.child.lock().unwrap() = Some(id.into());
        }
    }
    pub fn wait_child(&self, waiting: bool) {
        if waiting {
            self.waits.fetch_add(1, Ordering::AcqRel);
        } else {
            self.waits.fetch_sub(1, Ordering::AcqRel);
        }
    }
    /// Only the first claim holds, so a run never both moves to a job and returns a question.
    fn claim(&self, early: Early) -> bool {
        *self.early.get_or_init(|| early) == early
    }
    /// A script may call `task` again after a question, so only a `task` run is bound by it.
    pub fn yield_to_question(&self) -> bool {
        !self.is_task() || self.claim(Early::Question)
    }
    /// Starts the job this run moves into with `start(call, command, child agent)`;
    /// returns it with the call as it now stands.
    fn start_job<J>(
        &self,
        call: &ToolCall,
        start: impl FnOnce(&ToolCall, String, Option<String>) -> Result<J, EngineError>,
    ) -> Result<(ToolCall, J), EngineError> {
        let child = self.child.lock().unwrap().clone();
        let canonical = self
            .canonical
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(|| call.clone());
        let command = canonical.arguments["command"]
            .as_str()
            .or(canonical.arguments["code"].as_str())
            .or(canonical.arguments["prompt"].as_str())
            .unwrap_or("")
            .into();
        let job = start(&canonical, command, child)?;
        Ok((canonical, job))
    }
    /// The result of a call that moved into job `id`; message and agents stop take agentId.
    fn moved(&self, id: &str, reason: &str) -> String {
        let mut moved = serde_json::json!({"jobId":id, "status":"running"});
        if reason == crate::queue::INTERRUPTED {
            moved["reason"] = reason.into();
        }
        if let Some(child) = self.child.lock().unwrap().clone() {
            moved["agentId"] = child.into();
        }
        moved.to_string()
    }
    pub fn append(&self, bytes: &[u8]) -> std::io::Result<()> {
        let mut sink = self.sink.lock().unwrap();
        if let Some(job) = &sink.job {
            job.append(bytes)
        } else {
            sink.spool.write_all(bytes)
        }
    }
    fn adopt(&self, job: Arc<crate::jobs::JobHandle>) -> std::io::Result<()> {
        let mut sink = self.sink.lock().unwrap();
        sink.spool.seek(SeekFrom::Start(0))?;
        let mut buf = [0; 8192];
        loop {
            let n = sink.spool.read(&mut buf)?;
            if n == 0 {
                break;
            }
            job.append(&buf[..n])?;
        }
        sink.job = Some(job);
        self.changed.notify_waiters();
        Ok(())
    }
    fn yield_passed(&self) -> bool {
        self.yield_at
            .lock()
            .unwrap()
            .is_some_and(|at| at <= Instant::now())
    }
    /// Waits until the command has started and its wait is over.
    async fn yield_due(&self) {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let at = *self.yield_at.lock().unwrap();
            match at {
                Some(at) => return tokio::time::sleep_until(at).await,
                None => changed.await,
            }
        }
    }
    pub fn is_background(&self) -> bool {
        self.sink.lock().unwrap().job.is_some()
    }
    /// Runs `work` unless the run moved to the background; until `work` is done it cannot.
    pub fn in_foreground<T>(&self, work: impl FnOnce() -> T) -> Option<T> {
        let sink = self.sink.lock().unwrap();
        sink.job.is_none().then(work)
    }
    pub async fn backgrounded(&self) {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if self.sink.lock().unwrap().job.is_some() {
                return;
            }
            changed.await;
        }
    }
}
fn failure(call: ToolCall, error: impl std::fmt::Display) -> ToolOutput {
    ToolOutput {
        details: Default::default(),
        canonical_call: call,
        output: format!("Error: {error}"),
        is_error: true,
    }
}
/// Counts a foreground run among its owner's until it returns.
struct Registered<'a> {
    control: &'a Control,
    output: Arc<Output>,
}
impl Drop for Registered<'_> {
    fn drop(&mut self) {
        self.control
            .foreground
            .lock()
            .unwrap()
            .retain(|(_, output)| !Arc::ptr_eq(output, &self.output));
    }
}
impl<'a> Registered<'a> {
    fn new(control: &'a Control, owner: &str, output: Arc<Output>) -> Self {
        control
            .foreground
            .lock()
            .unwrap()
            .push((owner.into(), output.clone()));
        Self { control, output }
    }
}
impl Control {
    /// Whether `agent` runs foreground tasks, launching ones included.
    pub(crate) fn foreground_tasks(&self, agent: &str) -> bool {
        self.foreground
            .lock()
            .unwrap()
            .iter()
            .any(|(owner, output)| {
                owner == agent && (output.is_task() || output.waits.load(Ordering::Acquire) > 0)
            })
    }
    /// Shows `agent` waiting while any of its foreground calls waits for a child's report.
    /// The lock keeps parallel calls from publishing a status their sibling has outdated.
    pub(crate) fn settle_wait_status(&self, agent: &str) -> Result<(), EngineError> {
        let foreground = self.foreground.lock().unwrap();
        let waiting = foreground
            .iter()
            .any(|(owner, output)| owner == agent && output.waits.load(Ordering::Acquire) > 0);
        self.agent_status(agent, if waiting { "waiting" } else { "running" })
    }
}
pub(crate) async fn execute(
    state: &State,
    call: ToolCall,
    cancel: CancellationToken,
    parent_barrier: Arc<CommitBarrier>,
) -> ToolOutput {
    let started = state.tools.batch_started().unwrap_or_else(Instant::now);
    let output = match Output::new(&call) {
        Ok(output) => Arc::new(output),
        Err(error) => return failure(call, error),
    };
    let registered = Registered::new(&state.control, &state.agent_id, output.clone());
    let token = CancellationToken::new();
    let barrier = Arc::new(CommitBarrier::linked(parent_barrier));
    let mut owned = state.for_script(state.job_id.clone());
    owned.script_depth = state.script_depth;
    owned.tools = state.tools.for_foreground(output.clone());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let control = state.control.clone();
    let owner = state.agent_id.clone();
    let relay = tokio::spawn(async move {
        while let Some(event) = rx.recv().await {
            control.emit_for(&owner, event);
        }
    });
    let worker_call = call.clone();
    let worker_token = token.clone();
    let worker_barrier = barrier.clone();
    let mut worker = tokio::spawn(async move {
        crate::execute_raw(&owned, worker_call, worker_token, worker_barrier, &tx).await
    });
    loop {
        let changed = state.control.changed.notified();
        tokio::pin!(changed);
        changed.as_mut().enable();
        let config = state.config.lock().unwrap().config().clone();
        let deadline = if output.early.get() == Some(&Early::Question) {
            None
        } else {
            state
                .control
                .background_deadline(&state.agent_id, started, &config, output.is_task())
        };
        let due = async {
            let steered = async {
                match deadline {
                    Some((at, _)) => tokio::time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                _ = steered => {},
                _ = output.yield_due() => {},
            }
        };
        tokio::select! {
            biased;
            result = &mut worker => { let _ = relay.await; return result.unwrap_or_else(|error| failure(call, error)); }
            _ = cancel.cancelled() => {
                barrier.revoke(); token.cancel();
                let result = worker.await;
                let _ = relay.await;
                return result.unwrap_or_else(|error| failure(call, error));
            }
            _ = &mut changed => {},
            _ = due => {
                // Recheck after timer wake: edit, cancellation and reclassification can withdraw it.
                let steer = state.control.background_deadline(&state.agent_id, started, &config, output.is_task()).filter(|(at, _)| *at <= Instant::now());
                let Some(reason) = steer.map(|(_, reason)| reason).or_else(|| output.yield_passed().then_some("still running")) else { continue; };
                if !output.claim(Early::Background) { continue; }
                let (mut canonical, job) = match output.start_job(&call, |canonical, command, child| state.control.start_job(&state.agent_id, &canonical.name, command, child, token.clone(), barrier.clone())) {
                    Ok(started) => started,
                    Err(error) => { barrier.revoke(); token.cancel(); let _ = worker.await; let _ = relay.await; return failure(call, error); }
                };
                state.control.guidance_job(&call.id, &job.id);
                if let Err(error) = output.adopt(job.clone()) {
                    barrier.revoke(); token.cancel(); let _ = worker.await; let _ = relay.await;
                    let _ = state.control.finish_job(&job.id, "failed", error.to_string(), None);
                    return failure(call, error);
                }
                if cancel.is_cancelled() || barrier.detach().is_err() {
                    barrier.revoke(); token.cancel(); let result = worker.await; let _ = relay.await;
                    let _ = state.control.finish_job(&job.id, "killed", "Cancelled before background adoption".into(), None);
                    return result.unwrap_or_else(|error| failure(call, error));
                }
                drop(registered);
                let _ = state.control.settle_wait_status(&state.agent_id);
                canonical.arguments["background"] = true.into();
                // The reducer updates both the logical call and provider-native replay before first replay.
                if let Err(error) = state.control.commit(&state.agent_id, HistoryEvent::CallUpdate {call: canonical.clone(), reason: format!("moved to background ({reason})")}) {
                    token.cancel(); barrier.revoke(); let _ = worker.await; let _ = relay.await;
                    let _ = state.control.finish_job(&job.id, "failed", error.to_string(), None);
                    return failure(call, error);
                }
                state.control.emit_for(&state.agent_id, EngineEvent::MovedToBackground {call_id: call.id, job_id: job.id.clone(), reason: reason.into()});
                let control = state.control.clone();
                let runner = job.clone();
                let streamed = canonical.name == "shell";
                *job.task.lock().await = Some(tokio::spawn(async move {
                    let result = worker.await;
                    let _ = relay.await;
                    let (report, error) = match result {Ok(result) => (result.output, result.is_error), Err(error) => (error.to_string(), true)};
                    let task_status = serde_json::from_str::<serde_json::Value>(&report).ok().and_then(|v| v["status"].as_str().map(str::to_owned));
                    let status = if token.is_cancelled() || task_status.as_deref() == Some("killed") {"killed"} else if error || task_status.as_deref() == Some("failed") {"failed"} else {"done"};
                    let transcript = serde_json::from_str::<serde_json::Value>(&report).ok().and_then(|v| v["transcript"].as_str().map(str::to_owned));
                    // A shell command's raw output is already in the job's file.
                    if !streamed { let _ = runner.append(report.as_bytes()); }
                    let _ = control.finish_job(&runner.id, status, report, transcript);
                }));
                let details = ToolResultDetails {
                    variation_notes: output.variation_notes(),
                    ..Default::default()
                };
                let yielded = if canonical.name == "shell" {
                    job.set_input(crate::jobs::Input::Closed).await;
                    state.control.yielded_output(&job.id)
                } else {
                    Ok(output.moved(&job.id, reason))
                };
                return match yielded {
                    Ok(output) => ToolOutput { details, canonical_call: canonical, output, is_error: false },
                    Err(error) => failure(canonical, error),
                };
            }
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::test_support::{Milestone, hold_clock};
    use serde_json::{Value, json};

    async fn session(mode: &str) -> (tempfile::TempDir, crate::Session) {
        let (temp, store) = crate::test_support::store(json!({"permissions":{"mode":mode}}));
        let session =
            crate::Session::create(store, temp.path().to_owned(), Default::default()).unwrap();
        (temp, session)
    }
    async fn run(state: &State, name: &str, arguments: Value) -> ToolOutput {
        let call = ToolCall {
            id: "call-1".into(),
            name: name.into(),
            arguments,
            complete: true,
        };
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        crate::execute(state, call, CancellationToken::new(), Arc::default(), &tx).await
    }
    fn result(output: &ToolOutput) -> Value {
        assert!(!output.is_error, "{}", output.output);
        serde_json::from_str(&output.output).unwrap()
    }
    async fn finished(session: &crate::Session, id: &str) -> JobRecord {
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            loop {
                let changed = session.control.changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                let job = session.control.job_record(id).unwrap();
                if !job.running() {
                    return job;
                }
                changed.await;
            }
        })
        .await
        .expect("the job did not finish")
    }

    #[tokio::test]
    async fn nothing_is_delivered_once_a_run_moved_to_the_background() {
        let (_temp, session) = session("yolo").await;
        let call = ToolCall {
            id: "s".into(),
            name: "script".into(),
            arguments: json!({"code":"1"}),
            complete: true,
        };
        let output = Output::new(&call).unwrap();
        assert_eq!(output.in_foreground(|| 1), Some(1));
        let control = &session.control;
        let text = "saved".into();
        control
            .commit("root", HistoryEvent::SystemReminder { text })
            .unwrap();
        let (cancel, barrier) = Default::default();
        let job = control
            .start_job("root", "script", "1".into(), None, cancel, barrier)
            .unwrap();
        output.adopt(job.clone()).unwrap();
        assert_eq!(output.in_foreground(|| 1), None);
        control
            .finish_job(&job.id, "done", String::new(), None)
            .unwrap();
        session.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_command_still_running_after_yield_ms_becomes_a_job() {
        let (temp, session) = session("yolo").await;
        let state = session.state.lock().await;
        let output = run(
            &state,
            "shell",
            json!({"command":"echo first; while [ ! -e go ]; do sleep 0.02; done; echo second","yieldMs":1000}),
        )
        .await;
        assert_eq!(output.canonical_call.arguments["background"], true);
        let value = result(&output);
        assert_eq!(value["status"], "running");
        assert_eq!(value["output"], "first\n");
        let note = value["note"].as_str().unwrap();
        for action in ["jobs wait", "jobs output", "jobs kill"] {
            assert!(note.contains(action), "{note}");
        }
        assert_eq!(note.lines().count(), 1);
        let id = value["jobId"].as_str().unwrap();
        // It was started without stdin, so input is refused instead of waiting.
        let error = session
            .control
            .write_job_input(Some("root"), id, "x")
            .await
            .unwrap_err();
        assert!(error.message.contains("without input"), "{}", error.message);
        std::fs::write(temp.path().join("go"), "").unwrap();
        let job = finished(&session, id).await;
        assert_eq!(job.status, "done");
        assert!(job.report.unwrap().starts_with("exit: 0\n"));
        let page: Value =
            serde_json::from_str(&session.control.jobs_output(id, 0, 8192).unwrap()).unwrap();
        assert_eq!(page["output"], "first\nsecond\n");
        drop(state);
        session.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_wait_in_a_script_that_moved_away_leaves_roots_next_wait_alone() {
        let (_temp, session) = session("yolo").await;
        let control = &session.control;
        let text = "test".into();
        control
            .commit("root", HistoryEvent::SystemReminder { text })
            .unwrap();
        let wait = |id: &str| crate::JobWait {
            id: id.into(),
            up_to: std::time::Duration::from_secs(30),
        };
        let call = ToolCall {
            id: "call-1".into(),
            name: "script".into(),
            arguments: json!({}),
            complete: true,
        };
        let script = Arc::new(Output::new(&call).unwrap());
        let older = crate::tree::RootWait::new(control, wait("older"), Some(script.clone()));
        assert_eq!(session.job_wait().unwrap().id, "older");
        let (token, barrier) = (CancellationToken::new(), Arc::default());
        let job = control.start_job("root", "script", "".into(), None, token, barrier);
        let job = job.unwrap();
        script.adopt(job.clone()).unwrap();
        assert!(session.job_wait().is_none());
        let newer = crate::tree::RootWait::new(control, wait("newer"), None);
        drop(older);
        assert_eq!(session.job_wait().unwrap().id, "newer");
        drop(newer);
        assert!(session.job_wait().is_none());
        control
            .finish_job(&job.id, "done", "".into(), None)
            .unwrap();
        session.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_command_that_ends_before_the_yield_returns_its_plain_result() {
        let (_temp, session) = session("yolo").await;
        let state = session.state.lock().await;
        for arguments in [
            json!({"command":"echo done"}),
            json!({"command":"echo done; cat","yieldMs":600000}),
        ] {
            let output = run(&state, "shell", arguments).await;
            assert!(
                output.output.starts_with("exit: 0\nstdout:\ndone"),
                "{}",
                output.output
            );
        }
        assert!(session.jobs().is_empty());
        drop(state);
        session.shutdown().await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn the_default_yield_is_fifteen_seconds_from_the_start() {
        let _clock = hold_clock();
        let (_temp, session) = session("yolo").await;
        let state = session.state.lock().await;
        let call = ToolCall {
            id: "call-1".into(),
            name: "shell".into(),
            arguments: json!({"command":"true"}),
            complete: true,
        };
        let output = Arc::new(Output::new(&call).unwrap());
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let before = Instant::now();
        let result = state
            .tools
            .for_foreground(output.clone())
            .execute(call, CancellationToken::new(), Arc::default(), &tx)
            .await;
        assert!(!result.is_error, "{}", result.output);
        let wait = std::time::Duration::from_secs(15);
        let at = output.yield_at.lock().unwrap().unwrap();
        assert_eq!(at, before + wait);
        drop(state);
        session.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn timeout_secs_kills_background_commands_too() {
        let (_temp, session) = session("yolo").await;
        let state = session.state.lock().await;
        for arguments in [
            json!({"command":"sleep 60","yieldMs":0,"timeout_secs":1}),
            json!({"command":"sleep 60","background":true,"timeout_secs":1}),
        ] {
            let value = result(&run(&state, "shell", arguments).await);
            assert_eq!(value["status"], "running");
            let job = finished(&session, value["jobId"].as_str().unwrap()).await;
            assert_eq!(job.status, "failed");
            assert!(job.report.unwrap().contains("(timed out)"));
        }
        drop(state);
        session.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn timeout_secs_leaves_no_time_to_a_command_that_ignores_interrupts() {
        let (temp, session) = session("yolo").await;
        // Every process of the commands holds this open, so it ends with the last one.
        let mut alive = Milestone::create(temp.path().join("alive"));
        let state = session.state.lock().await;
        let value = result(
            &run(
                &state,
                "shell",
                json!({"command":"exec 3>alive; trap '' INT; echo ready >&3; sleep 2; touch late","yieldMs":0,"timeout_secs":1}),
            )
            .await,
        );
        let job = finished(&session, value["jobId"].as_str().unwrap()).await;
        assert_eq!(job.status, "failed");
        assert_eq!(alive.line().await.as_deref(), Some("ready"));
        assert_eq!(alive.line().await, None);
        assert!(!temp.path().join("late").exists());
        // An interrupt's grace does not outlast the deadline either.
        let mut alive = Milestone::create(temp.path().join("alive2"));
        let value = result(
            &run(
                &state,
                "shell",
                json!({"command":"exec 3>alive2; trap '' INT; echo ready >&3; sleep 2; touch late","background":true,"timeout_secs":1}),
            )
            .await,
        );
        assert_eq!(alive.line().await.as_deref(), Some("ready"));
        let id = value["jobId"].as_str().unwrap();
        session.control.kill_job("root", id).await.unwrap();
        assert_eq!(finished(&session, id).await.status, "killed");
        assert_eq!(alive.line().await, None);
        assert!(!temp.path().join("late").exists());
        drop(state);
        session.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn timeout_secs_ends_a_job_with_blocked_input() {
        let (_temp, session) = session("yolo").await;
        let state = session.state.lock().await;
        // The child ignores SIGINT and never reads, so the write fills the pipe.
        let value = result(
            &run(
                &state,
                "shell",
                json!({"command":"(trap '' INT; sleep 60) & wait","background":true,"timeout_secs":1}),
            )
            .await,
        );
        let id = value["jobId"].as_str().unwrap();
        let chars = "x".repeat(64 * 1024);
        let write = async {
            for _ in 0..3 {
                session
                    .control
                    .write_job_input(Some("root"), id, &chars)
                    .await?;
            }
            Ok::<(), EngineError>(())
        };
        let (written, job) = tokio::join!(write, finished(&session, id));
        assert!(written.is_err());
        assert_eq!(job.status, "failed");
        assert!(job.report.unwrap().contains("(timed out)"));
        drop(state);
        session.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn shell_limits_out_of_range_are_refused() {
        let (_temp, session) = session("yolo").await;
        let state = session.state.lock().await;
        for (key, value) in [
            ("yieldMs", json!(600_001)),
            ("yieldMs", json!(-1)),
            ("timeout_secs", json!(0)),
            ("timeout_secs", json!(86_401)),
        ] {
            let mut arguments = json!({"command":"true","tty":true});
            arguments[key] = value;
            let output = run(&state, "shell", arguments).await;
            assert!(
                output.is_error && output.output.contains(key),
                "{}",
                output.output
            );
        }
        assert!(session.jobs().is_empty());
        drop(state);
        session.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn yielded_background_job_preserves_variation_notes_in_details() {
        struct NoteGate;
        #[async_trait::async_trait]
        impl crate::tools::PermissionGate for NoteGate {
            async fn revise(
                &self,
                op: &crate::tools::PreparedOperation,
                improve: bool,
                _cancel: &CancellationToken,
            ) -> anyhow::Result<Option<(ToolCall, String)>> {
                Ok(improve.then(|| {
                    (
                        op.call.clone(),
                        "improved 3 candidates; applied variation 1: safer flags".into(),
                    )
                }))
            }
            async fn authorize(
                &self,
                _op: &crate::tools::PreparedOperation,
                _cancel: &CancellationToken,
            ) -> anyhow::Result<()> {
                Ok(())
            }
        }
        let (temp, session) = session("yolo").await;
        let mut state = session.state.lock().await;
        state
            .control
            .commit(
                "root",
                HistoryEvent::User {
                    text: "go".into(),
                    attachments: vec![],
                },
            )
            .unwrap();
        state.gate = Arc::new(NoteGate);
        state.tools = state.tools.clone().with_gate(state.gate.clone());
        let output = run(
            &state,
            "shell",
            json!({"command":"while [ ! -e go ]; do sleep 0.02; done","yieldMs":100}),
        )
        .await;
        let value = result(&output);
        assert_eq!(value["status"], "running");
        assert!(!output.output.contains("improved 3 candidates"));
        assert_eq!(
            output.details.variation_notes,
            vec!["improved 3 candidates; applied variation 1: safer flags"]
        );
        std::fs::write(temp.path().join("go"), "").unwrap();
        let _ = finished(&session, value["jobId"].as_str().unwrap()).await;
        drop(state);
        session.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn script_shell_waits_for_the_end_unless_it_asks_to_yield() {
        let (temp, session) = session("yolo").await;
        let state = session.state.lock().await;
        let output = run(
            &state,
            "script",
            json!({"code":"[shell(command='echo end'), shell(command='while [ ! -e go ]; do sleep 0.02; done', yieldMs=0)]"}),
        )
        .await;
        assert!(!output.is_error, "{}", output.output);
        assert!(output.output.contains("exit: 0"), "{}", output.output);
        let jobs = session.jobs();
        let job = jobs.iter().find(|j| j.kind == "shell").unwrap();
        assert!(job.running());
        std::fs::write(temp.path().join("go"), "").unwrap();
        assert_eq!(finished(&session, &job.id).await.status, "done");
        drop(state);
        session.shutdown().await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn waiting_for_approval_does_not_count_towards_the_yield() {
        let (temp, session) = session("manual").await;
        let mut events = session.subscribe();
        let state = session.state.lock().await;
        let mut call = Box::pin(run(
            &state,
            "shell",
            json!({"command":"touch made; while [ ! -e go ]; do sleep 0.02; done","yieldMs":0}),
        ));
        let id = loop {
            tokio::select! {
                output = &mut call => panic!("returned before approval: {}", output.output),
                event = events.recv() => if let Some(EngineEvent::ApprovalRequest { request }) = event { break request.id },
            }
        };
        tokio::select! {
            output = &mut call => panic!("returned before approval: {}", output.output),
            _ = tokio::time::sleep(std::time::Duration::from_secs(60)) => {}
        }
        assert!(session.jobs().is_empty());
        // From here on real processes take real time.
        tokio::time::resume();
        session
            .respond_approval(&id, ApprovalDecision::Once)
            .unwrap();
        let value = result(&call.as_mut().await);
        drop(call);
        assert_eq!(value["status"], "running");
        std::fs::write(temp.path().join("go"), "").unwrap();
        finished(&session, value["jobId"].as_str().unwrap()).await;
        drop(state);
        session.shutdown().await.unwrap();
    }
}
