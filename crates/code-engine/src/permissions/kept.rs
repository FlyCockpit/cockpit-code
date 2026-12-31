//! Reviews kept until the call they judged is decided: the last one of the call
//! itself, or an early one, made while earlier calls of its turn were unfinished.
use super::*;
use crate::subscriptions::{FileStamp, file_stamp};
use crate::tools::EarlyTurn;
use crate::user_terminal::ModeFence;

type Named = BTreeMap<PathBuf, Option<FileStamp>>;
/// What an early review was told, compared when its call's turn comes.
struct Told {
    model: String,
    instructions: String,
    /// What the command names, as it was before the review.
    named: Named,
    took: std::time::Duration,
}
pub(super) struct Kept {
    /// [`SessionGate::review_key`] of the operation it judged.
    reviewed: String,
    review: Review,
    fence: ModeFence,
    early: Option<Told>,
}
/// A verdict on a call whose earlier calls in the turn were unfinished. It counts
/// only at that call's own turn, once, and only while nothing it rests on changed.
pub struct EarlyReview {
    pub(crate) key: CallKey,
    kept: Kept,
}

impl SessionGate {
    /// Keeps the review of `op` for its authorization. `fence` is from before the
    /// review: a mode change since then ends it.
    pub(super) fn remember(
        &self,
        op: &PreparedOperation,
        fence: ModeFence,
        stamp: Stamp,
        review: Review,
    ) {
        let kept = Kept {
            reviewed: Self::review_key(op, stamp),
            review,
            fence,
            early: None,
        };
        self.keep(call_key(op), kept);
    }
    fn keep(&self, key: CallKey, kept: Kept) {
        let mut prechecks = self.prechecks.lock().unwrap();
        if prechecks.len() >= 256 {
            prechecks.clear();
        }
        prechecks.insert(key, kept);
    }
    pub(super) fn keep_early_review(&self, review: EarlyReview) {
        self.keep(review.key, review.kept);
    }
    pub(super) fn drop_early_review(&self, key: &CallKey) {
        let mut prechecks = self.prechecks.lock().unwrap();
        if prechecks.get(key).is_some_and(|kept| kept.early.is_some()) {
            prechecks.remove(key);
        }
    }
    /// Takes what is kept for `op`, if it answers for the same operation in the same
    /// mode and saw the ledger as it is `now`. An early one also needs the files it
    /// saw unchanged; [`Self::decide`] itself withdraws any other approval.
    fn take_kept(&self, op: &PreparedOperation, now: Stamp, mode: PermissionMode) -> Option<Kept> {
        let kept = self.prechecks.lock().unwrap().remove(&call_key(op))?;
        let same = kept.fence.holds(mode) && kept.reviewed == Self::review_key(op, now);
        let intact = || match &kept.review {
            Ok(verdict) if kept.early.is_some() => {
                verdict.pins.broken(|| self.referenced(op)).is_none()
            }
            _ => true,
        };
        (same && intact()).then_some(kept)
    }
    /// The call's own last review.
    pub(super) fn take_review(
        &self,
        op: &PreparedOperation,
        now: Stamp,
        mode: PermissionMode,
    ) -> Option<Review> {
        self.take_kept(op, now, mode)
            .filter(|kept| kept.early.is_none())
            .map(|kept| kept.review)
    }
    /// The early review of `op`, now recorded as its review, unless the reviewer would
    /// be another one or told something else by now.
    pub(super) async fn adopt_early(
        &self,
        op: &PreparedOperation,
        mode: PermissionMode,
        cancel: &CancellationToken,
    ) -> Option<(SafetyVerdict, Stamp, Arc<Clock>)> {
        let now = self.stamp();
        let kept = self.take_kept(op, now, mode)?;
        let (told, verdict) = (kept.early?, kept.review.ok()?);
        let snapshot = self.config.lock().unwrap().clone();
        let clock = self.review_clock();
        let instructions = self.review_instructions(op, &snapshot, true, cancel, &clock);
        if self.native_reviewer(&snapshot)? != told.model
            || instructions.await.ok()? != told.instructions
            || self.named_now(op)? != told.named
        {
            return None;
        }
        self.record_verdict(op, &verdict).ok()?;
        self.emit_review(
            op,
            &told.model,
            "finished",
            Some(verdict.verdict.name().into()),
            Some(verdict.reason.clone()),
            Some(told.took),
        );
        Some((verdict, now, clock))
    }
    /// Every path a shell command may name, and what is there now: pins hold only what
    /// the reviewer read, and an earlier call may have changed what it did not. `None`
    /// if the words of the command do not say what it names.
    fn named_now(&self, op: &PreparedOperation) -> Option<Named> {
        /// More words than this wait for the call's turn.
        const MAX_WORDS: usize = 64;
        /// So do more directories than this.
        const MAX_DIRS: usize = 32;
        let Some(command) = op.command.as_deref().filter(|_| op.call.name == "shell") else {
            return Some(Named::new());
        };
        let mut words = classify::path_words_in(&op.shell, command);
        words.sort();
        words.dedup();
        if command.contains(['$', '`', '*', '?', '[', '{', '~']) || words.len() > MAX_WORDS {
            return None;
        }
        let resolve = |dir: &Path| {
            let resolver = crate::paths::Resolver::new(dir.to_owned());
            let candidates = words.iter().flat_map(|word| path_candidates(word));
            candidates
                .filter_map(|word| resolver.resolve_literal(word).ok())
                .collect::<BTreeSet<_>>()
        };
        // Any word may be a directory the command changes to (`cd x && cd y && ./z`).
        let mut paths = BTreeSet::new();
        let mut dirs = BTreeSet::from([op.effective_cwd().to_owned()]);
        let mut open: Vec<PathBuf> = dirs.iter().cloned().collect();
        while let Some(dir) = open.pop() {
            for path in resolve(&dir) {
                if path.is_dir() && dirs.insert(path.clone()) {
                    open.push(path.clone());
                }
                paths.insert(path);
            }
            if dirs.len() > MAX_DIRS {
                return None;
            }
        }
        let referenced = self.referenced(op).resolutions.into_iter();
        paths.extend(referenced.filter_map(|(_, path)| path));
        let stamped = paths.into_iter().map(|path| {
            let stamp = file_stamp(&path);
            (path, stamp)
        });
        Some(stamped.collect())
    }
    /// The safety model, if it is known and reviews with tools of its own.
    fn native_reviewer(&self, snapshot: &ConfigStore) -> Option<String> {
        let id = crate::exclusive::safety(&self.control.journal.lock().unwrap().settings);
        let id = match self.harness_safety_fallback(snapshot, id.as_deref()) {
            None => id?,
            Some(native) => native.ok()?,
        };
        validate_model(snapshot, &id).ok().map(|()| id)
    }
    /// Reviews `op` ahead of its turn. `None`: it is reviewed when its turn comes.
    pub(super) async fn early_review(
        &self,
        op: &PreparedOperation,
        turn: &EarlyTurn<'_>,
    ) -> Option<EarlyReview> {
        let fence = self.control.mode_fence();
        let key = call_key(op);
        if !matches!(self.output_policy(op), Ok(None))
            || self.credential_op(op)
            || self.protected(op).is_some()
            || !self.reviewed_in(op, fence.mode())
            || self.final_checks.lock().unwrap().contains_key(&key)
        {
            return None;
        }
        let snapshot = self.config.lock().unwrap().clone();
        let model = self.native_reviewer(&snapshot)?;
        let named = self.named_now(op)?;
        let started = std::time::Instant::now();
        let stop = turn.cancel.child_token();
        let mut judge = Box::pin(self.judge_early(op, turn.earlier, &snapshot, &model, &stop));
        let mut shown = false;
        let judged = loop {
            tokio::select! {
                biased;
                _ = fence.changed(), if !stop.is_cancelled() => stop.cancel(),
                judged = &mut judge => break judged,
                // Only now does the call wait for it.
                _ = turn.due.cancelled(), if !shown => {
                    shown = true;
                    self.emit_review(op, &model, "started", None, None, None);
                }
            }
        };
        drop(judge);
        let (verdict, instructions, stamp) = judged.ok().filter(|_| !stop.is_cancelled())?;
        let kept = Kept {
            reviewed: Self::review_key(op, stamp),
            review: Ok(verdict),
            fence,
            early: Some(Told {
                model,
                instructions,
                named,
                took: started.elapsed(),
            }),
        };
        Some(EarlyReview { key, kept })
    }
    /// One try: whatever fails here is judged at the call's turn, with its retries.
    async fn judge_early(
        &self,
        op: &PreparedOperation,
        earlier: &[ToolCall],
        snapshot: &ConfigStore,
        model: &str,
        cancel: &CancellationToken,
    ) -> Result<(SafetyVerdict, String, Stamp)> {
        let clock = self.review_clock();
        let instructions = self
            .review_instructions(op, snapshot, true, cancel, &clock)
            .await?;
        let (mut context, stamp) = self.seen_by_review(op, Some(model), cancel, &clock).await?;
        context["earlierCalls"] = earlier.iter().map(identity::reviewer_call).collect();
        let early = Some(instructions.as_str());
        let verdict = self
            .sidecar_request(op, context, cancel, Some(model), &clock, &|| {}, early)
            .await?;
        Ok((verdict, instructions, stamp))
    }
    /// Records the verdict `op` is decided by.
    pub(super) fn record_verdict(
        &self,
        op: &PreparedOperation,
        verdict: &SafetyVerdict,
    ) -> Result<()> {
        let approval_id = uuid::Uuid::new_v4().to_string();
        self.control.commit(
            &op.agent_id,
            HistoryEvent::Approval {
                id: approval_id.clone(),
                granted: matches!(verdict.verdict, Verdict::Safe | Verdict::Improve),
                reason: verdict.reason.clone(),
                verdict: Some(verdict.verdict.name().into()),
                hint: Some(verdict.hint.clone()),
            },
        )?;
        let choice = if matches!(verdict.verdict, Verdict::Safe | Verdict::Improve) {
            "approve"
        } else {
            "reject"
        };
        let mut record = crate::DecisionRecord::new(
            "safety",
            &op.agent_id,
            format!(
                "Allow {}{}?",
                op.call.name,
                op.target
                    .as_ref()
                    .map(|p| format!(" {}", p.display()))
                    .unwrap_or_default()
            ),
            choice.into(),
            vec![
                if choice == "approve" {
                    "reject"
                } else {
                    "approve"
                }
                .into(),
            ],
            verdict.reason.clone(),
        );
        record.id = format!("safety-{approval_id}");
        record.affected_files = op
            .target
            .iter()
            .cloned()
            .chain(op.edits.iter().map(|e| e.path.clone()))
            .collect();
        record.affected_files.sort();
        record.affected_files.dedup();
        self.control.record_decision(record)?;
        Ok(())
    }
}
