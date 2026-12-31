//! Safety reviews of a turn's later calls, made while earlier calls are unfinished.
//! The calls themselves still run in order: each review waits here for its call's
//! turn, and all are thrown away once an earlier call did not do what they assumed.
use super::*;
use crate::permissions::{CallKey, EarlyReview};
use futures_util::{StreamExt, future::BoxFuture, stream::FuturesUnordered};
use std::collections::BTreeMap;

/// Reviews of one turn that run, or wait for their call, at the same time.
const MAX_REVIEWS: usize = 4;
/// Arguments of the earlier calls one review is shown. With more, or with a call
/// that cannot be shown whole, the later call is reviewed at its turn.
const MAX_EARLIER_BYTES: usize = 64 * 1024;

/// Where in its turn a call is reviewed early.
pub struct EarlyTurn<'a> {
    /// The unfinished calls that run before it, in order.
    pub(crate) earlier: &'a [ToolCall],
    pub(crate) cancel: &'a CancellationToken,
    /// Cancelled when the call's turn has come and it waits for this review.
    pub(crate) due: &'a CancellationToken,
}
/// The turn-owned early reviews: nothing of them outlives the turn.
pub(crate) struct EarlyReviews<'a> {
    tools: &'a ToolBox,
    /// Shells that run in the foreground do so as part of this job.
    foreground: ToolBox,
    turn: &'a CancellationToken,
    /// Ends the reviews that rest on the calls unfinished now.
    stop: CancellationToken,
    /// The calls that got their one early review, with what tells it that it is due
    /// while it runs.
    started: BTreeMap<usize, Option<CancellationToken>>,
    running: FuturesUnordered<BoxFuture<'a, (usize, Option<EarlyReview>)>>,
    ready: BTreeMap<usize, EarlyReview>,
}
/// An early review its call may use until this drops.
pub(crate) struct Offered<'a> {
    gate: &'a dyn PermissionGate,
    key: CallKey,
}
impl Drop for Offered<'_> {
    fn drop(&mut self) {
        self.gate.drop_early(&self.key);
    }
}
impl<'a> EarlyReviews<'a> {
    pub(crate) fn new(
        tools: &'a ToolBox,
        job_id: Option<String>,
        turn: &'a CancellationToken,
    ) -> Self {
        Self {
            tools,
            foreground: tools.for_job(job_id),
            turn,
            stop: turn.child_token(),
            started: BTreeMap::new(),
            running: FuturesUnordered::new(),
            ready: BTreeMap::new(),
        }
    }
    /// Starts reviews of calls from `next` on, while those from `current` to `next`
    /// run. `runs` is a call as it will run, or `None` if it will be refused.
    pub(crate) fn look_ahead(
        &mut self,
        calls: &[ToolCall],
        current: usize,
        next: usize,
        runs: impl Fn(&ToolCall) -> Option<ToolCall>,
    ) {
        let mut earlier: Vec<ToolCall> = vec![];
        let mut bytes = 0;
        for (index, call) in calls.iter().enumerate().skip(current) {
            let Some(call) = runs(call) else { return };
            if self.running.len() + self.ready.len() >= MAX_REVIEWS {
                return;
            }
            // Reviews are kept by call id, and providers may repeat one.
            let unique = calls.iter().filter(|c| c.id == call.id).count() == 1;
            if index >= next
                && unique
                && !self.started.contains_key(&index)
                && self.independent(&call, &earlier)
            {
                self.start(index, call.clone(), earlier.clone());
            }
            if !known_effects(&call) {
                return;
            }
            bytes += call.arguments.to_string().len();
            if bytes > MAX_EARLIER_BYTES {
                return;
            }
            earlier.push(call);
        }
    }
    /// Whether nothing already rules out judging `call` before `earlier` ran. What
    /// remains, such as two shell commands, is for the reviewer to tell.
    fn independent(&self, call: &ToolCall, earlier: &[ToolCall]) -> bool {
        let writes = |c: &ToolCall| matches!(c.name.as_str(), "write" | "edit");
        match call.name.as_str() {
            // Any command may read what a write leaves, and not say so.
            "shell" => !earlier.iter().any(writes),
            "write" | "edit" => {
                let Ok(Some(target)) = self.tools.target(call) else {
                    return false;
                };
                earlier
                    .iter()
                    .filter(|c| c.name == "read" || writes(c))
                    .all(|c| {
                        self.tools.target(c).is_ok_and(|other| {
                            other.is_some_and(|other| {
                                !other.starts_with(&target) && !target.starts_with(&other)
                            })
                        })
                    })
            }
            _ => false,
        }
    }
    fn start(&mut self, index: usize, call: ToolCall, earlier: Vec<ToolCall>) {
        let due = CancellationToken::new();
        self.started.insert(index, Some(due.clone()));
        let tools = if call.name == "shell" && !starts_job(&call) {
            self.foreground.clone()
        } else {
            self.tools.clone()
        };
        let cancel = self.stop.clone();
        self.running.push(Box::pin(async move {
            let turn = EarlyTurn {
                earlier: &earlier,
                cancel: &cancel,
                due: &due,
            };
            (index, tools.review_early(call, &turn).await)
        }));
    }
    fn finished(&mut self, (index, review): (usize, Option<EarlyReview>)) {
        self.started.insert(index, None);
        self.ready.extend(review.map(|review| (index, review)));
    }
    /// Runs `work`, and the reviews as long as it takes. A new review is polled first:
    /// it notes the files its command names before `work` can change them.
    pub(crate) async fn alongside<T>(&mut self, work: impl Future<Output = T>) -> T {
        tokio::pin!(work);
        loop {
            tokio::select! {
                biased;
                Some(review) = self.running.next() => self.finished(review),
                done = &mut work => return done,
            }
        }
    }
    /// The turn of call `index` has come: waits for its early review, if it has one,
    /// and offers it to the gate until the result drops.
    pub(crate) async fn offer(&mut self, index: usize) -> Option<Offered<'a>> {
        while let Some(Some(due)) = self.started.get(&index) {
            due.cancel();
            let done = self.running.next().await?;
            self.finished(done);
        }
        let review = self.ready.remove(&index)?;
        Some(self.tools.offer_early(review))
    }
    /// Stops every review that is not used yet and waits until it has ended.
    pub(crate) async fn discard(&mut self) {
        self.stop.cancel();
        while let Some(done) = self.running.next().await {
            self.finished(done);
        }
        self.ready.clear();
        self.stop = self.turn.child_token();
    }
}
/// Whether a shell call returns before its command is done.
fn starts_job(call: &ToolCall) -> bool {
    call.arguments["background"] == true || call.arguments["tty"] == true
}
/// Whether a later call may be judged while `call` is unfinished: its arguments say
/// what it does, and its result says that it is done.
fn known_effects(call: &ToolCall) -> bool {
    match call.name.as_str() {
        "shell" => !starts_job(call),
        "write" | "edit" => true,
        _ => ToolBox::parallel(call),
    }
}
/// Whether `call`, as the later calls' reviewers were shown it, ran to its end: not
/// refused, failed, revised, moved to the background or queued.
pub(crate) fn ran_as_shown(call: &ToolCall, output: &ToolOutput) -> bool {
    let done = match call.name.as_str() {
        "shell" => output.output.starts_with("exit: 0"),
        "write" | "edit" => !output.details.edits.is_empty(),
        _ => true,
    };
    // Preparation resolves paths and matches an edit's text to the file's.
    let prepared = |key: &str| {
        matches!(key, "path" | "cwd" | "file" | "target")
            || (call.name == "edit" && matches!(key, "old_string" | "new_string"))
    };
    let ran = &output.canonical_call.arguments;
    let same = match (call.arguments.as_object(), ran.as_object()) {
        (Some(shown), Some(ran)) => shown
            .keys()
            .chain(ran.keys())
            .all(|key| prepared(key) || shown.get(key) == ran.get(key)),
        _ => call.arguments == *ran,
    };
    !output.is_error && done && same && output.details.variation_notes.is_empty()
}
/// Whether [`PreparedOperation::pre_read`] is decided first: this write or edit is
/// shown a file whose reading needs a decision too.
pub(super) fn needs_pre_read(op: &PreparedOperation) -> bool {
    (op.outside() || crate::permissions::credential_operation(op))
        && matches!(op.call.name.as_str(), "write" | "edit")
        && op.target.as_ref().is_some_and(|p| p.exists())
}
impl ToolBox {
    async fn review_early(&self, call: ToolCall, turn: &EarlyTurn<'_>) -> Option<EarlyReview> {
        let op = self.prepare_early(call, turn.cancel).await.ok()?;
        self.gate.review_early(&op, turn).await
    }
    fn offer_early(&self, review: EarlyReview) -> Offered<'_> {
        let (gate, key) = (self.gate.as_ref(), review.key.clone());
        gate.keep_early(review);
        Offered { gate, key }
    }
    /// `call` prepared as at its turn, if that takes no decision of its own first: a
    /// read of the file it replaces, or a grant of its write scope.
    async fn prepare_early(
        &self,
        call: ToolCall,
        cancel: &CancellationToken,
    ) -> Result<PreparedOperation> {
        let shells = self.shells();
        if call.name == "shell" {
            ShellLimits::new(&call.arguments)?;
            shells.select(shell_arg(&call.arguments)?)?;
        }
        let op = self.prepare(call, None, &shells)?;
        if op.call.name == "shell" {
            return Ok(op);
        }
        let control = self.control.upgrade().context("session ended")?;
        let path = op.target.as_deref().context("missing write path")?;
        if needs_pre_read(&op)
            || self.scope_permit.is_some()
            || (!op.in_space() && control.write_scope_blocked(&op.agent_id, path))
        {
            bail!("another decision comes first");
        }
        let (this, token) = (self.clone(), cancel.clone());
        tokio::task::spawn_blocking(move || this.prepare_write(op, &token)).await?
    }
}
