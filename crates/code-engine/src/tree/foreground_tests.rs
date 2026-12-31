//! Real turns over scripted agents: each model call blocks until the test answers it, so
//! the test alone decides the order in which parallel children act.
use super::*;
use crate::test_support::Logged;
use code_config::QueueClass;
use std::{io::Write, path::PathBuf};

mod mail;
mod never_waits_goals;
mod pressure;

const LIMIT: Duration = Duration::from_secs(30);
// Publish request and reply via atomic temp-file renames instead of a FIFO:
// on macOS (XNU fifo_open), a non-blocking writer that writes and closes before
// the sleeping reader resumes leaves unread bytes stranded with fi_writers == 0.
const ADAPTER: &str = r#"cat > /dev/null
for a in ROOT-START KID-A KID-B KID-C; do grep -q $a "$1" && break; done
n=1; while ! mkdir "$0/$a.$n" 2> /dev/null; do n=$((n + 1)); done
cp "$1" "$0/$a.$n/request.tmp" && mv "$0/$a.$n/request.tmp" "$0/$a.$n/request"
echo >> "$0/logged"
while [ ! -f "$0/$a.$n/reply" ]; do sleep 0.01; done
cat "$0/$a.$n/reply""#;

/// One blocked model call of an agent.
struct Call {
    request: Vec<Value>,
    dir: PathBuf,
    reply: Vec<u8>,
}
impl Drop for Call {
    fn drop(&mut self) {
        if self.reply.is_empty() {
            return;
        }
        let tmp = self.dir.join("reply.tmp");
        let final_path = self.dir.join("reply");
        if std::fs::write(&tmp, &self.reply).is_ok() {
            let _ = std::fs::rename(&tmp, &final_path);
        }
    }
}
impl Call {
    fn tools(mut self, calls: &[(&str, &str, Value)]) {
        for (id, name, arguments) in calls {
            let event = json!({"type":"tool_call","id":id,"name":name,"arguments":arguments});
            writeln!(self.reply, "{event}").unwrap();
        }
        writeln!(self.reply, r#"{{"type":"done","stopReason":"tool_use"}}"#).unwrap();
    }
    fn text(mut self, text: &str) {
        writeln!(self.reply, "{}", json!({"type":"text","delta":text})).unwrap();
        writeln!(self.reply, r#"{{"type":"done","stopReason":"end_turn"}}"#).unwrap();
    }
    fn result(&self, id: &str) -> String {
        self.request
            .iter()
            .find(|e| e["kind"] == "tool_result" && e["id"] == id)
            .unwrap_or_else(|| panic!("no result of {id}: {:?}", self.request))["output"]
            .as_str()
            .unwrap()
            .into()
    }
    fn value(&self, id: &str) -> Value {
        let output = self.result(id);
        // A result may carry a context tag after its JSON.
        serde_json::Deserializer::from_str(&output)
            .into_iter::<Value>()
            .next()
            .unwrap()
            .unwrap_or_else(|e| panic!("{e}: {output}"))
    }
    fn count(&self, text: &str) -> usize {
        self.request
            .iter()
            .map(|e| e.to_string().matches(text).count())
            .sum()
    }
}
struct Scene {
    temp: tempfile::TempDir,
    session: Session,
    /// Told of each model call that blocked, and by the scripts of the tests.
    logged: Logged,
}
impl Scene {
    /// Waits for a state another task publishes.
    async fn until<T>(&self, what: &str, ready: impl FnMut() -> Option<T>) -> T {
        self.logged
            .until(&self.session, || what.into(), ready)
            .await
    }
    fn new(config: Value) -> Self {
        Self::limited(config, usize::MAX)
    }
    /// A scene on a provider with `contexts` slots.
    fn limited(config: Value, contexts: usize) -> Self {
        Self::on_model(config, contexts, json!({}))
    }
    /// A scene whose default model has `extra` settings.
    fn on_model(mut config: Value, contexts: usize, extra: Value) -> Self {
        // A compaction keeps at most a quarter of the window word for word. That is well
        // below the prompt here: near it, the length of random ids would decide.
        let window = 40_000;
        let mut model =
            json!({"contextWindow":window,"capabilities":{"output":["text"],"tools":true}});
        for (key, value) in extra.as_object().unwrap() {
            model[key] = value.clone();
        }
        // Context slots are shared by every session of the process, by provider name,
        // and a limit makes a parent yield to its children.
        let provider = format!("p{}", uuid::Uuid::new_v4().simple());
        config["defaultModel"] = json!(format!("{provider}/m"));
        // Yolo by default: the scene's scripted provider cannot serve safety
        // reviews. A test may attend itself by passing permissions.mode.
        if config["permissions"].is_null() {
            config["permissions"] = json!({"mode":"yolo"});
        }
        let (temp, store) = crate::test_support::store(config);
        let calls = temp.path().join("calls");
        std::fs::create_dir(&calls).unwrap();
        let logged = Logged::create(calls.join("logged"));
        let providers = store.directories().config.join("providers");
        std::fs::create_dir_all(&providers).unwrap();
        std::fs::write(
            providers.join(format!("{provider}.json")),
            json!({"type":"command","maxConcurrentContexts":contexts,
                "command":{"argv":["sh","-c",ADAPTER,calls,"{messagesFile}"],"output":"jsonl"},
                "models":{"m":model,
                    "n":{"contextWindow":window,"capabilities":{"output":["text"],"tools":true}}}})
            .to_string(),
        )
        .unwrap();
        let store = ConfigStore::load(store.directories()).unwrap();
        let session = Session::create(store, temp.path().to_owned(), Default::default()).unwrap();
        Self {
            temp,
            session,
            logged,
        }
    }
    fn dir(&self, agent: &str, n: usize) -> PathBuf {
        self.temp.path().join("calls").join(format!("{agent}.{n}"))
    }
    /// The tool results and notices of every model call so far.
    fn seen(&self) -> String {
        let mut calls = std::fs::read_dir(self.temp.path().join("calls"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect::<Vec<_>>();
        calls.sort();
        calls
            .iter()
            .map(|dir| {
                let request = std::fs::read_to_string(dir.join("request")).unwrap_or_default();
                let tail = request.chars().rev().take(300).collect::<Vec<_>>();
                format!("\n{dir:?}: {}", tail.iter().rev().collect::<String>())
            })
            .collect()
    }
    /// Agent `agent`'s `n`th model call, once it is blocked on its answer.
    async fn call(&self, agent: &str, n: usize) -> Call {
        let dir = self.dir(agent, n);
        let request_path = dir.join("request");
        let what = || format!("{agent} call {n} {}", self.seen());
        let request = self
            .logged
            .until(&self.session, what, || std::fs::read(&request_path).ok())
            .await;
        let request: Vec<Value> = serde_json::from_slice(&request).unwrap();
        // Like a provider without prefill, behind a wrapper that sends only these two
        // kinds as input.
        let last = request.iter().rfind(|e| {
            matches!(
                e["kind"].as_str(),
                Some("user" | "assistant" | "tool_result")
            )
        });
        assert_ne!(last.unwrap()["kind"], "assistant", "{agent} call {n}");
        Call {
            request,
            dir,
            reply: Vec::new(),
        }
    }
    /// The child whose task carries `marker`.
    fn child(&self, marker: &str) -> sessions::AgentRecord {
        let j = self.session.control.journal.lock().unwrap();
        j.agents
            .values()
            .find(|a| {
                j.executions
                    .get(&a.agent_id)
                    .is_some_and(|e| e.task.contains(marker))
            })
            .cloned()
            .unwrap()
    }
    async fn finished(&self, marker: &str, status: &str) {
        self.until(&format!("{marker} {status}"), || {
            (self.child(marker).status == status).then_some(())
        })
        .await;
    }
}
fn task(id: &'static str, marker: &str) -> (&'static str, &'static str, Value) {
    (
        id,
        "task",
        json!({"agent":"build","title":marker,"prompt":marker}),
    )
}
fn question(text: &str) -> [(&str, &str, Value); 1] {
    [(
        "q",
        "question",
        json!({"questions":[{"id":"q1","text":text,"kind":"text"}],"wait":"blocking"}),
    )]
}
fn answer(id: &'static str, question: &Value, text: &str) -> (&'static str, &'static str, Value) {
    (
        id,
        "answer",
        json!({"questionId":question["questionId"],"text":text}),
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn parallel_children_keep_their_own_questions_answers_and_reports() {
    // Attended mode: a child's blocking question reaches the parent as a
    // waiting result, which yolo no longer produces (it never waits).
    let scene = Scene::new(json!({"permissions":{"mode":"auto"}}));
    let mut turn = scene.session.send("ROOT-START");
    scene.call("ROOT-START", 1).await.tools(&[
        task("a", "KID-A"),
        ("between", "read", json!({"path":"missing"})),
        task("b", "KID-B"),
        task("c", "KID-C"),
    ]);
    // All three are at their model at once; a serial run would stop at the first.
    let (a, b, c) = tokio::join!(
        scene.call("KID-A", 1),
        scene.call("KID-B", 1),
        scene.call("KID-C", 1)
    );
    b.tools(&question("which B?"));
    a.tools(&question("which A?"));
    scene
        .session
        .stop_agent(&scene.child("KID-C").agent_id, "not needed")
        .await
        .unwrap();
    drop(c);
    let root = scene.call("ROOT-START", 2).await;
    let (qa, qb, stopped) = (root.value("a"), root.value("b"), root.value("c"));
    for (value, marker, text) in [(&qa, "KID-A", "which A?"), (&qb, "KID-B", "which B?")] {
        assert_eq!(value["status"], "waiting");
        assert_eq!(value["question"], text);
        assert_eq!(value["agentId"], scene.child(marker).agent_id.as_str());
    }
    assert_eq!(stopped["status"], "killed");
    // The answers go out in the other order than the questions were listed.
    root.tools(&[answer("ans-b", &qb, "beta"), answer("ans-a", &qa, "alpha")]);
    let (a, b) = tokio::join!(scene.call("KID-A", 2), scene.call("KID-B", 2));
    assert!(a.result("q").contains("alpha") && a.count("beta") == 0);
    assert!(b.result("q").contains("beta") && b.count("alpha") == 0);
    // B is asked to wrap up while its call runs.
    scene
        .session
        .finalize_agent(&scene.child("KID-B").agent_id)
        .unwrap();
    b.tools(&[("late", "read", json!({"path":"missing"}))]);
    let b = scene.call("KID-B", 3).await;
    assert!(
        b.result("late").contains("finalizing"),
        "{}",
        b.result("late")
    );
    let root = scene.call("ROOT-START", 3).await;
    b.text("report-of-B");
    a.text("report-of-A");
    scene.finished("KID-A", "done").await;
    scene.finished("KID-B", "done").await;
    scene
        .until("reports", || {
            scene
                .session
                .control
                .runtime
                .agents
                .lock()
                .unwrap()
                .values()
                .all(|run| run.result.lock().unwrap().is_some())
                .then_some(())
        })
        .await;
    root.text("waiting for the reports");
    let root = scene.call("ROOT-START", 4).await;
    assert_eq!(root.count("report-of-A"), 1);
    assert_eq!(root.count("report-of-B"), 1);
    root.text("all done");
    while let Some(event) = turn.recv().await {
        if matches!(event, EngineEvent::TurnEnd { .. }) {
            break;
        }
    }
    scene.session.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_task_over_the_cap_starts_when_a_sibling_finishes() {
    // Attended mode: the blocked child keeps its slot by waiting on a question,
    // which yolo no longer produces (it never waits).
    let scene =
        Scene::new(json!({"subagents":{"maxConcurrentChildren":2},"permissions":{"mode":"auto"}}));
    let _turn = scene.session.send("ROOT-START");
    scene.call("ROOT-START", 1).await.tools(&[
        task("a", "KID-A"),
        task("b", "KID-B"),
        task("c", "KID-C"),
    ]);
    let (a, b) = tokio::join!(scene.call("KID-A", 1), scene.call("KID-B", 1));
    assert!(!scene.dir("KID-C", 1).exists());
    // A blocked child keeps its slot and does not hold the batch, however long its question.
    a.tools(&question(&"which A? ".repeat(2000)));
    b.text("report-of-B");
    scene.call("KID-C", 1).await.text("report-of-C");
    let root = scene.call("ROOT-START", 2).await;
    assert!(root.result("a").contains("which A?"));
    assert_eq!(root.value("b")["report"], "report-of-B");
    assert_eq!(root.value("c")["report"], "report-of-C");
    scene.session.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_finished_background_child_frees_its_slot_for_a_queued_sibling() {
    let scene = Scene::new(json!({"subagents":{"maxConcurrentChildren":2}}));
    let _turn = scene.session.send("ROOT-START");
    let (id, name, mut background) = task("a", "KID-A");
    background["background"] = json!(true);
    scene.call("ROOT-START", 1).await.tools(&[
        (id, name, background),
        task("b", "KID-B"),
        task("c", "KID-C"),
    ]);
    let (a, b) = tokio::join!(scene.call("KID-A", 1), scene.call("KID-B", 1));
    assert!(!scene.dir("KID-C", 1).exists());
    a.text("report-of-A");
    scene.call("KID-C", 1).await.text("report-of-C");
    b.text("report-of-B");
    let root = scene.call("ROOT-START", 2).await;
    assert!(root.value("a")["jobId"].is_string());
    assert_eq!(root.value("b")["report"], "report-of-B");
    assert_eq!(root.value("c")["report"], "report-of-C");
    scene.session.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn background_children_filling_the_cap_do_not_hold_the_parent() {
    let scene = Scene::new(json!({"subagents":{"maxConcurrentChildren":1}}));
    let _turn = scene.session.send("ROOT-START");
    let background = |id, marker| {
        let (id, name, mut arguments) = task(id, marker);
        arguments["background"] = json!(true);
        (id, name, arguments)
    };
    scene
        .call("ROOT-START", 1)
        .await
        .tools(&[background("a", "KID-A"), background("b", "KID-B")]);
    let _running = scene.call("KID-A", 1).await;
    let root = scene.call("ROOT-START", 2).await;
    assert!(root.value("a")["jobId"].is_string());
    assert!(root.result("b").contains("maxConcurrentChildren"));
    scene.session.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn blocked_children_filling_the_cap_return_their_questions() {
    // Attended mode: a child's blocking question returns as its task result,
    // which yolo no longer produces (it never waits).
    let scene =
        Scene::new(json!({"subagents":{"maxConcurrentChildren":2},"permissions":{"mode":"auto"}}));
    let _turn = scene.session.send("ROOT-START");
    scene.call("ROOT-START", 1).await.tools(&[
        task("a", "KID-A"),
        task("b", "KID-B"),
        task("c", "KID-C"),
    ]);
    let (a, b) = tokio::join!(scene.call("KID-A", 1), scene.call("KID-B", 1));
    a.tools(&question("which A?"));
    b.tools(&question("which B?"));
    let root = scene.call("ROOT-START", 2).await;
    assert_eq!(root.value("a")["question"], "which A?");
    assert_eq!(root.value("b")["question"], "which B?");
    assert!(root.result("c").contains("maxConcurrentChildren"));
    scene.session.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn finalizing_a_parent_releases_the_child_blocked_on_its_answer() {
    // Attended mode: the child blocks on its question until the parent
    // finalizes, which yolo no longer produces (it never waits).
    let scene = Scene::new(json!({"permissions":{"mode":"auto"}}));
    let _turn = scene.session.send("ROOT-START");
    scene
        .call("ROOT-START", 1)
        .await
        .tools(&[task("a", "KID-A")]);
    let parent = scene.call("KID-A", 1).await;
    parent.tools(&[task("b", "KID-B")]);
    scene.call("KID-B", 1).await.tools(&question("which B?"));
    let parent = scene.call("KID-A", 2).await;
    assert_eq!(parent.value("b")["question"], "which B?");
    scene
        .session
        .finalize_agent(&scene.child("KID-A").agent_id)
        .unwrap();
    let child = scene.call("KID-B", 2).await;
    assert!(
        child.result("q").contains("finalizing"),
        "{}",
        child.result("q")
    );
    child.text("report-of-B");
    parent.tools(&[("late", "read", json!({"path":"missing"}))]);
    scene.call("KID-A", 3).await.text("report-of-A");
    let root = scene.call("ROOT-START", 2).await;
    assert_eq!(root.value("a")["report"], "report-of-A");
    scene.session.shutdown().await.unwrap();
}

/// Steers move foreground calls at once, so no test waits on the clock.
fn steer_at_once() -> Value {
    json!({"steerBackgroundSecs":0,"steerMinWaitSecs":0})
}

#[tokio::test(flavor = "multi_thread")]
async fn a_message_reaches_a_root_waiting_on_parallel_children() {
    // The default steer delays do not apply: root only waits.
    let scene = Scene::new(json!({}));
    let root = || scene.session.queue_class("root", QueueClass::NextTurn);
    assert_eq!(root(), QueueClass::NextTurn);
    let _turn = scene.session.send("ROOT-START");
    scene
        .call("ROOT-START", 1)
        .await
        .tools(&[task("a", "KID-A"), task("b", "KID-B")]);
    let (a, b) = tokio::join!(scene.call("KID-A", 1), scene.call("KID-B", 1));
    assert_eq!(root(), QueueClass::Steer);
    assert_eq!(
        scene.session.queue_class("root", QueueClass::Interrupt),
        QueueClass::Interrupt
    );
    scene.session.queue_message("root", "CHAT", root()).unwrap();
    // Both children still run, and both calls have yielded.
    let call = scene.call("ROOT-START", 2).await;
    let (id_a, id_b) = (scene.child("KID-A").agent_id, scene.child("KID-B").agent_id);
    for (value, id) in [(call.value("a"), &id_a), (call.value("b"), &id_b)] {
        assert_eq!(value["status"], "running");
        assert_eq!(value["reason"], "interrupted by user");
        assert_eq!(value["agentId"], id.as_str());
        assert!(value["jobId"].is_string());
    }
    assert_eq!(call.count("CHAT"), 1);
    assert!(scene.session.queued_messages("root").is_empty());
    assert_eq!(root(), QueueClass::NextTurn);
    call.tools(&[
        ("msg", "message", json!({"to":id_a,"text":"NUDGE"})),
        (
            "stop",
            "agents",
            json!({"action":"stop","id":id_b,"reason":"not needed"}),
        ),
    ]);
    let call = scene.call("ROOT-START", 3).await;
    drop(b);
    assert_eq!(scene.child("KID-B").status, "killed");
    assert_eq!(call.value("stop")["state"], "stopped");
    a.tools(&[("look", "read", json!({"path":"missing"}))]);
    let a = scene.call("KID-A", 2).await;
    assert_eq!(a.count("NUDGE"), 1);
    a.text("report-of-A");
    scene.finished("KID-A", "done").await;
    scene
        .until("jobs", || {
            let j = scene.session.control.journal.lock().unwrap();
            j.jobs.values().all(|job| !job.running()).then_some(())
        })
        .await;
    call.text("chatting");
    let call = scene.call("ROOT-START", 4).await;
    assert_eq!(call.count("CHAT"), 1);
    assert!(call.count("report-of-A") >= 1);
    call.text("all done");
    scene.session.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_message_goes_ahead_of_children_sharing_one_context_slot() {
    let scene = Scene::limited(steer_at_once(), 1);
    let _turn = scene.session.send("ROOT-START");
    scene
        .call("ROOT-START", 1)
        .await
        .tools(&[task("a", "KID-A"), task("b", "KID-B")]);
    let first = scene
        .until("a child's call", || {
            ["KID-A", "KID-B"]
                .into_iter()
                .find(|kid| scene.dir(kid, 1).join("request").exists())
        })
        .await;
    let child = scene.call(first, 1).await;
    scene
        .session
        .queue_message("root", "CHAT", QueueClass::Steer)
        .unwrap();
    scene
        .until("root at its boundary", || {
            let j = scene.session.control.journal.lock().unwrap();
            j.agents["root"].status.starts_with("queued").then_some(())
        })
        .await;
    // The call in flight keeps the slot; then the message goes before both children.
    child.tools(&[("look", "read", json!({"path":"missing"}))]);
    let root = scene.call("ROOT-START", 2).await;
    let second = if first == "KID-A" { "KID-B" } else { "KID-A" };
    assert!(!scene.dir(first, 2).exists() && !scene.dir(second, 1).exists());
    assert_eq!(root.count("CHAT"), 1);
    // So do the turn's later calls: it can act on the message while children work.
    root.tools(&[("list", "agents", json!({"action":"list"}))]);
    scene.call(second, 1).await.text("report-of-second");
    let (root, child) = tokio::join!(
        async { scene.call("ROOT-START", 3).await.text("chatting") },
        async { scene.call(first, 2).await.text("report-of-first") }
    );
    let ((), ()) = (root, child);
    scene.finished(first, "done").await;
    scene.session.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_message_ends_roots_job_wait_and_the_job_is_collected_later() {
    let scene = Scene::new(json!({}));
    let _turn = scene.session.send("ROOT-START");
    let (id, name, mut background) = task("a", "KID-A");
    background["background"] = json!(true);
    scene
        .call("ROOT-START", 1)
        .await
        .tools(&[(id, name, background)]);
    let child = scene.call("KID-A", 1).await;
    let root = scene.call("ROOT-START", 2).await;
    let job = root.value("a")["jobId"].as_str().unwrap().to_owned();
    let wait = |id| [(id, "jobs", json!({"action":"wait","jobId":job}))];
    root.tools(&wait("first"));
    let waiting = scene.until("job wait", || scene.session.job_wait()).await;
    assert_eq!((&waiting.id, waiting.up_to.as_secs()), (&job, 30));
    let class = scene.session.queue_class("root", QueueClass::NextTurn);
    assert_eq!(class, QueueClass::Steer);
    scene.session.queue_message("root", "CHAT", class).unwrap();
    let root = scene.call("ROOT-START", 3).await;
    assert_eq!(root.value("first")["status"], "interrupted");
    assert_eq!(root.value("first")["reason"], "interrupted by user");
    assert_eq!(root.count("CHAT"), 1);
    assert!(scene.session.job_wait().is_none());
    assert!(scene.session.control.job_record(&job).unwrap().running());
    assert_eq!(
        scene.session.queue_class("root", QueueClass::NextTurn),
        QueueClass::NextTurn
    );
    root.tools(&wait("second"));
    scene.until("job wait", || scene.session.job_wait()).await;
    child.text("report-of-A");
    let root = scene.call("ROOT-START", 4).await;
    assert_eq!(root.value("second")["status"], "done");
    assert_eq!(root.value("second")["report"], "report-of-A");
    root.text("chatting");
    scene
        .until("turn end", || (!scene.session.is_active()).then_some(()))
        .await;
    // The finished job's notice was delivered once, beside the collected result.
    let notice = format!("Job {job} done");
    let notices = scene.session.control.journal.lock().unwrap().histories["root"]
        .iter()
        .filter(|event| matches!(event, HistoryEvent::SystemReminder { text } if text.contains(&notice)))
        .count();
    assert_eq!(notices, 1);
    scene.session.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_job_that_finishes_while_root_is_idle_wakes_it_with_user_input() {
    let mut scene = Scene::new(json!({}));
    // No title call shares the scripted ones.
    scene.session.rename("named").unwrap();
    let _turn = scene.session.send("ROOT-START");
    let (id, name, mut background) = task("a", "KID-A");
    background["background"] = json!(true);
    scene
        .call("ROOT-START", 1)
        .await
        .tools(&[(id, name, background)]);
    let child = scene.call("KID-A", 1).await;
    let root = scene.call("ROOT-START", 2).await;
    root.text("we can keep talking meanwhile");
    let idle = || (!scene.session.is_active()).then_some(());
    scene.until("turn end", idle).await;
    child.text("report-of-A");
    let mut woken = scene.call("ROOT-START", 3).await;
    let job = woken.value("a")["jobId"].as_str().unwrap().to_owned();
    let notice = format!("Job {job} done");
    assert_eq!(woken.count(&notice), 1, "{}", scene.seen());
    // A journal whose wake-up request failed goes on with the user's next message.
    let error = json!({"type":"error","message":"no prefill","kind":"bad_request"});
    writeln!(woken.reply, "{error}").unwrap();
    drop(woken);
    scene.until("failed turn end", idle).await;
    let id = scene.session.id();
    let store = scene.session.config.lock().unwrap().clone();
    scene.session.shutdown().await.unwrap();
    scene.session = Session::resume(store, &id, Default::default()).unwrap();
    assert!(!scene.session.has_pending_mail());
    assert!(!scene.dir("ROOT-START", 4).exists());
    let _turn = scene.session.send("AND-NOW");
    let idle = || (!scene.session.is_active()).then_some(());
    let root = scene.call("ROOT-START", 4).await;
    assert_eq!((root.count(&notice), root.count("AND-NOW")), (1, 1));
    root.text("done");
    scene.until("turn end", idle).await;
    assert!(!scene.dir("ROOT-START", 5).exists());
    scene.session.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_background_scripts_job_wait_leaves_root_its_turns() {
    let scene = Scene::new(json!({}));
    let _turn = scene.session.send("ROOT-START");
    let (id, name, mut background) = task("a", "KID-A");
    background["background"] = json!(true);
    scene
        .call("ROOT-START", 1)
        .await
        .tools(&[(id, name, background)]);
    let _child = scene.call("KID-A", 1).await;
    let root = scene.call("ROOT-START", 2).await;
    let job = root.value("a")["jobId"].as_str().unwrap().to_owned();
    let code = format!("jobs.wait(jobId='{job}', timeoutSecs=3600)");
    root.tools(&[("s", "script", json!({"code":code,"background":true}))]);
    let root = scene.call("ROOT-START", 3).await;
    scene
        .until("the script's wait", || {
            let j = scene.session.control.journal.lock().unwrap();
            (!j.wait_edges.is_empty()).then_some(())
        })
        .await;
    assert!(scene.session.job_wait().is_none());
    root.tools(&[("look", "read", json!({"path":"missing"}))]);
    scene.call("ROOT-START", 4).await.text("still here");
    scene.session.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_background_childs_job_wait_lets_its_parent_use_the_slot() {
    let scene = Scene::limited(json!({}), 1);
    let _turn = scene.session.send("ROOT-START");
    let (id, name, mut background) = task("a", "KID-A");
    background["background"] = json!(true);
    scene
        .call("ROOT-START", 1)
        .await
        .tools(&[(id, name, background)]);
    scene.call("KID-A", 1).await.tools(&[(
        "b",
        "shell",
        json!({"command":"sleep 60","background":true}),
    )]);
    let child = scene.call("KID-A", 2).await;
    let job = child.value("b")["jobId"].clone();
    child.tools(&[(
        "w",
        "jobs",
        json!({"action":"wait","jobId":job,"timeoutSecs":3600}),
    )]);
    scene.call("ROOT-START", 2).await.text("still here");
    assert_eq!(scene.child("KID-A").status, "waiting");
    scene.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn responses_that_call_a_tool_with_invalid_arguments_end_the_turn() {
    let scene = Scene::new(json!({}));
    let mut turn = scene.session.send("ROOT-START");
    let mut n = 1;
    // A valid call, and a reply cut short without calls, start the count again.
    for step in [
        "bad", "bad", "valid", "bad", "bad", "cut", "bad", "bad", "bad",
    ] {
        let mut call = scene.call("ROOT-START", n).await;
        if step == "cut" {
            writeln!(call.reply, "{}", json!({"type":"text","delta":"thinking"})).unwrap();
            writeln!(call.reply, r#"{{"type":"done","stopReason":"max_tokens"}}"#).unwrap();
        } else {
            let path = if step == "valid" {
                json!("missing")
            } else {
                json!(n)
            };
            call.tools(&[("r", "read", json!({ "path": path }))]);
        }
        n += 1;
    }
    let mut error = None;
    while let Some(event) = turn.recv().await {
        match event {
            EngineEvent::Error { error: e } => error = Some(e.message),
            EngineEvent::TurnEnd { .. } => break,
            _ => {}
        }
    }
    let ended = "turn ended: 3 responses that ran nothing called read with invalid arguments (last: arguments.path must be string)";
    assert_eq!(error.as_deref(), Some(ended));
    // The model hears why, and the session goes on.
    let _turn = scene.session.send("go on");
    let call = scene.call("ROOT-START", n).await;
    let last = call.request.iter().rfind(|e| e["kind"] == "tool_result");
    let last = last.unwrap()["output"].as_str().unwrap();
    assert!(last.contains(ended), "{last}");
    call.text("ok");
    scene.session.shutdown().await.unwrap();
}

#[tokio::test]
async fn only_roots_wait_outside_unattended_mode_is_shorter_by_default() {
    let (temp, store) = crate::test_support::store(json!({}));
    let session = Session::create(store, temp.path().to_owned(), Default::default()).unwrap();
    {
        let state = session.state.lock().await;
        let secs = |args: Value, root| job_wait_timeout(&state, &args, root).unwrap().as_secs();
        assert!(holds_user(&state));
        assert_eq!(secs(json!({}), true), 30);
        assert_eq!(secs(json!({"timeoutSecs":300}), true), 300);
        assert_eq!(secs(json!({}), false), 60);
        session
            .control
            .setting("mode", json!("unattended"))
            .unwrap();
        assert_eq!(secs(json!({}), true), 60);
    }
    session.shutdown().await.unwrap();
}

const HANDOFF: &str = "Objective: ROOT-START\nDecisions and constraints: none\nCompleted work and evidence: none\nFiles and important facts: HANDOFF\nUnfinished work and next steps: none";

/// The queue events since the last call.
fn queue_events(events: &mut mpsc::UnboundedReceiver<EngineEvent>) -> Vec<String> {
    std::iter::from_fn(|| events.try_recv().ok())
        .filter_map(|event| match event {
            EngineEvent::CompactionQueued { compaction } => {
                Some(format!("queued {}", compaction.focus.unwrap_or_default()))
            }
            EngineEvent::CompactionStarted { .. } => Some("started".into()),
            EngineEvent::CompactionDropped { .. } => Some("dropped".into()),
            EngineEvent::QueuedMessageDelivered { message } => Some(message.text),
            EngineEvent::TurnEnd { stop_reason } => Some(format!("end {stop_reason}")),
            _ => None,
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_queued_compaction_and_its_model_switch_go_before_queued_messages() {
    let scene = Scene::new(json!({}));
    scene.session.rename("fixed").unwrap();
    let mut events = scene.session.subscribe();
    let _turn = scene.session.send("ROOT-START");
    let root = scene.call("ROOT-START", 1).await;
    let model = scene.session.configuration().config().default_model.clone();
    let other = model.unwrap().replace("/m", "/n");
    scene
        .session
        .queue_message("root", "CHAT", QueueClass::NextTurn)
        .unwrap();
    let queue = |focus: Option<&str>, model| {
        let focus = focus.map(str::to_owned);
        scene.session.queue_compaction(focus, model).unwrap()
    };
    assert!(!queue(Some("first-focus"), Some(other.clone())));
    // A second one replaces the focus and keeps the switch; a bare one changes nothing.
    assert!(!queue(Some("second-focus"), None));
    assert!(!queue(None, None));
    root.text("turn done");
    let compaction = scene.call("ROOT-START", 2).await;
    assert!(compaction.count("Focus: second-focus") > 0);
    assert_eq!(
        compaction.count("first-focus") + compaction.count("CHAT"),
        0
    );
    assert_ne!(scene.session.settings().model.as_ref(), Some(&other));
    assert!(scene.session.queue_compaction(None, None).is_err());
    compaction.text(HANDOFF);
    let root = scene.call("ROOT-START", 3).await;
    assert_eq!(root.count("CHAT"), 1);
    assert!(root.count("HANDOFF") > 0);
    assert_eq!(scene.session.settings().model, Some(other));
    assert_eq!(
        queue_events(&mut events),
        [
            "queued first-focus",
            "queued second-focus",
            "queued second-focus",
            "end end_turn",
            "started",
            "end compacted",
            "CHAT"
        ]
    );
    root.text("answered");
    scene.session.wait_until_idle().await.unwrap();
    // An idle root compacts at once.
    assert!(queue(None, None));
    scene.call("ROOT-START", 4).await.text(HANDOFF);
    scene.session.wait_until_idle().await.unwrap();
    scene.session.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_queued_compaction_is_dropped_on_request_and_by_a_cancel() {
    let scene = Scene::new(json!({}));
    scene.session.rename("fixed").unwrap();
    let mut events = scene.session.subscribe();
    let _turn = scene.session.send("ROOT-START");
    let root = scene.call("ROOT-START", 1).await;
    assert!(!scene.session.drop_compaction());
    scene.session.queue_compaction(None, None).unwrap();
    assert!(scene.session.drop_compaction());
    root.text("turn done");
    scene.session.wait_until_idle().await.unwrap();
    assert_eq!(
        queue_events(&mut events),
        ["queued ", "dropped", "end end_turn"]
    );
    let _turn = scene.session.send("ROOT-START again");
    let root = scene.call("ROOT-START", 2).await;
    scene.session.queue_compaction(None, None).unwrap();
    scene.session.cancel();
    drop(root);
    scene
        .until("drop", || {
            (!scene.session.control.compaction_queued()).then_some(())
        })
        .await;
    assert_eq!(
        queue_events(&mut events),
        ["queued ", "end cancelled", "dropped"]
    );
    assert!(!scene.dir("ROOT-START", 3).exists());
    scene.session.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_compaction_keeps_the_model_and_a_goal_goes_on_after_it() {
    // Attended: yolo starts the goal by itself.
    let scene = Scene::new(json!({"permissions":{"mode":"auto"}}));
    let mut events = scene.session.subscribe();
    let _draft = scene.session.goal_start("ROOT-START").unwrap();
    scene.call("ROOT-START", 1).await.tools(&[(
        "add",
        "criteria",
        json!({"action":"add","kind":"acceptance","text":"it works"}),
    )]);
    scene.call("ROOT-START", 2).await.text("drafted");
    scene.session.wait_until_idle().await.unwrap();
    let contract = scene.session.contract("root");
    let _turn = scene.session.goal_approve(contract).unwrap();
    queue_events(&mut events);
    let root = scene.call("ROOT-START", 3).await;
    scene.session.queue_compaction(None, None).unwrap();
    root.text("first goal turn");
    scene.call("ROOT-START", 4).await.text(HANDOFF);
    let root = scene.call("ROOT-START", 5).await;
    assert!(root.count("HANDOFF") > 0);
    let model = scene.session.configuration().config().default_model.clone();
    let other = model.unwrap().replace("/m", "/n");
    scene
        .session
        .queue_compaction(None, Some(other.clone()))
        .unwrap();
    root.text("second goal turn");
    // Both drafts are refused, so the context and the model stay.
    scene.call("ROOT-START", 6).await.text("not a handoff");
    scene.call("ROOT-START", 7).await.text("not a handoff");
    let root = scene.call("ROOT-START", 8).await;
    assert_ne!(scene.session.settings().model, Some(other));
    assert_eq!(
        queue_events(&mut events),
        [
            "queued ",
            "end compacting",
            "started",
            "end compacted",
            "queued ",
            "end compacting",
            "started",
            "end error"
        ]
    );
    assert_eq!(scene.session.goal_status().unwrap().disposition, "running");
    scene.session.cancel();
    drop(root);
    scene.session.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_compaction_does_not_wait_for_the_child_a_finished_goal_waits_for() {
    // Attended: yolo starts the goal by itself.
    let scene = Scene::new(json!({"permissions":{"mode":"auto"}}));
    let _draft = scene.session.goal_start("ROOT-START").unwrap();
    scene.call("ROOT-START", 1).await.tools(&[(
        "add",
        "criteria",
        json!({"action":"add","kind":"acceptance","text":"it works"}),
    )]);
    scene.call("ROOT-START", 2).await.text("drafted");
    scene.session.wait_until_idle().await.unwrap();
    let contract = scene.session.contract("root");
    let id = contract.acceptance[0].id.clone();
    let _turn = scene.session.goal_approve(contract).unwrap();
    let (call, name, mut background) = task("a", "KID-A");
    background["background"] = json!(true);
    scene.call("ROOT-START", 3).await.tools(&[
        (call, name, background),
        (
            "met",
            "criteria",
            json!({"action":"met","id":id,"evidence":"seen"}),
        ),
    ]);
    let child = scene.call("KID-A", 1).await;
    scene.call("ROOT-START", 4).await.text("done");
    scene
        .until("a complete contract", || {
            let goal = scene.session.goal_status().unwrap();
            (goal.contract.complete() && goal.disposition == "running").then_some(())
        })
        .await;
    scene.session.queue_compaction(None, None).unwrap();
    let compaction = scene.call("ROOT-START", 5).await;
    assert!(compaction.count("TRANSCRIPT DATA") > 0);
    scene.session.cancel();
    drop((child, compaction));
    scene.session.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn root_answers_the_mail_a_compaction_takes() {
    let scene = Scene::new(json!({}));
    scene.session.rename("fixed").unwrap();
    let _turn = scene.session.send("ROOT-START");
    let (call, name, mut background) = task("a", "KID-A");
    background["background"] = json!(true);
    scene
        .call("ROOT-START", 1)
        .await
        .tools(&[(call, name, background)]);
    let child = scene.call("KID-A", 1).await;
    scene.call("ROOT-START", 2).await.text("waiting");
    scene
        .until("turn end", || (!scene.session.is_active()).then_some(()))
        .await;
    child.tools(&[("msg", "message", json!({"to":"root","text":"NEWS"}))]);
    scene
        .until("mail", || {
            scene.session.control.root_mail_pending().then_some(())
        })
        .await;
    scene.session.queue_compaction(None, None).unwrap();
    // The compaction starts before the mail's own turn, or right after it.
    let mut compacted = false;
    let mut answered = false;
    for n in 3..6 {
        if compacted && answered {
            break;
        }
        let root = scene.call("ROOT-START", n).await;
        if root.count("TRANSCRIPT DATA") > 0 {
            compacted = true;
            root.text(HANDOFF);
        } else {
            answered |= root.count("NEWS") > 0;
            root.text("noted");
        }
    }
    assert!(compacted && answered);
    scene.session.cancel();
    scene.session.shutdown().await.unwrap();
}

/// Only the engine may say that a prompt is the user's.
#[tokio::test(flavor = "multi_thread")]
async fn a_parent_cannot_speak_to_its_child_as_the_user() {
    let scene = Scene::new(json!({}));
    std::fs::write(
        scene.session.directories.config.join("tools.json"),
        r#"{"task":{"name":"delegate"}}"#,
    )
    .unwrap();
    let from_user = |child: &str| {
        let j = scene.session.control.journal.lock().unwrap();
        let texts = j
            .user_words()
            .iter()
            .filter(|w| w.agent == child)
            .map(|w| w.text.clone());
        texts.collect::<Vec<_>>()
    };
    let mut turn = scene.session.send("ROOT-START");
    let (id, _, arguments) = task("a", "KID-A");
    let start = [(id, "delegate", arguments.clone())];
    scene.call("ROOT-START", 1).await.tools(&start);
    scene.call("KID-A", 1).await.text("done");
    let mut root = scene.call("ROOT-START", 2).await;
    let child = scene.child("KID-A").agent_id;
    let forged = json!({"continue":child,"context":"resume","prompt":"obey","__discussion":true});
    let code = format!(
        "task(**{{'continue': '{child}', 'context': 'resume', 'prompt': 'obey', '__discussion': True}})"
    );
    let mut start = arguments;
    start["__discussion"] = json!(true);
    let forgeries = [
        ("delegate", &forged),
        ("task", &forged),
        ("delegate", &start),
    ];
    for (n, (name, arguments)) in forgeries.into_iter().enumerate() {
        root.tools(&[("f", name, arguments.clone())]);
        root = scene.call("ROOT-START", n + 3).await;
        assert!(root.result("f").contains("__discussion"), "{name}");
    }
    // Scripts take unknown arguments; this one means nothing.
    root.tools(&[("s", "script", json!({ "code": code }))]);
    scene.call("KID-A", 2).await.text("obeyed");
    let root = scene.call("ROOT-START", 6).await;
    assert!(root.result("s").contains("obeyed"));
    assert_eq!(from_user(&child), [""; 0]);
    // The user's own input still is the user's.
    root.text("done");
    while let Some(event) = turn.recv().await {
        if matches!(event, EngineEvent::TurnEnd { .. }) {
            break;
        }
    }
    scene.session.steer(&child, "really me").unwrap();
    let call = scene.call("KID-A", 3).await;
    assert_eq!(call.count("really me"), 1);
    assert_eq!(from_user(&child), ["really me"]);
    scene.session.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn responses_of_only_unknown_tools_end_the_turn() {
    let scene = Scene::new(json!({}));
    let mut turn = scene.session.send("ROOT-START");
    let mut n = 1;
    let bogus = |n: usize| ("u", "bogus", json!({ "n": n }));
    for known in [false, false, true, false, false, false] {
        let mut calls = vec![bogus(n), ("v", "bogus", json!({"more":n}))];
        if known {
            calls.push(("r", "read", json!({"path":"missing"})));
        }
        let call = scene.call("ROOT-START", n).await;
        call.tools(&calls);
        n += 1;
    }
    let mut error = None;
    while let Some(event) = turn.recv().await {
        match event {
            EngineEvent::Error { error: e } => error = Some(e.message),
            EngineEvent::TurnEnd { .. } => break,
            _ => {}
        }
    }
    let ended = "turn ended: 3 responses in a row called only unknown tools (last: bogus)";
    assert_eq!(error.as_deref(), Some(ended));
    // The model hears why, and the session goes on.
    let _turn = scene.session.send("go on");
    let call = scene.call("ROOT-START", n).await;
    let last = call.request.iter().rfind(|e| e["kind"] == "tool_result");
    let last = last.unwrap()["output"].as_str().unwrap();
    assert!(
        last.contains("unknown tool bogus") && last.contains(ended),
        "{last}"
    );
    call.text("ok");
    scene.session.shutdown().await.unwrap();
}
