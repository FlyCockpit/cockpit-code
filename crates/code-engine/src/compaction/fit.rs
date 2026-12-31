//! Makes the compacted context fit: the summary, the kept steps and what is
//! restated beside them. Nothing here changes the journal's context.
use super::{
    Failure, draft,
    fork::fork,
    notice,
    tail::{self, Size},
};
use crate::{State, context::FrozenContext, model, model::EventSender, progress, schema::*};
use tokio_util::sync::CancellationToken;

/// The next request adds a few notices.
const MARGIN: Size = Size {
    tokens: 1024,
    bytes: 4096,
};
/// How large a handoff is, before one is written.
const HANDOFF: Size = Size {
    tokens: 512,
    bytes: 2048,
};

/// A new context that fits, ready to replace the old one.
pub(crate) struct Fitted {
    pub summary: String,
    pub events: Vec<HistoryEvent>,
    pub context: FrozenContext,
    pub model: model::Model,
    /// Input tokens of its first request.
    pub estimate: u64,
}

/// What to keep word for word, less with every try.
#[derive(Clone, Copy, PartialEq)]
enum Stage {
    Full,
    Half,
    Shortened,
    Nothing,
}
struct Kept {
    /// The handoff covers the history before this.
    start: usize,
    events: Vec<HistoryEvent>,
    last: bool,
}
struct Plan<'a> {
    history: &'a [HistoryEvent],
    stage: Stage,
    /// What the first try may keep, and after it half of what it kept.
    budget: Size,
    context: u32,
}
impl Plan<'_> {
    /// The next smaller choice within `limit`; the last one again at the end.
    fn next(&mut self, limit: Size, names: &crate::tool_names::Names) -> Kept {
        let history = self.history;
        let cut = |history: &[HistoryEvent], budget: Size| {
            tail::tail_start(history, budget.tokens, budget.bytes)
        };
        while self.stage != Stage::Nothing {
            let budget = self.budget.min(limit);
            let stage = self.stage;
            let short;
            let (source, start) = match stage {
                Stage::Full => {
                    let start = cut(history, budget);
                    // With nothing to halve, a long tool result may be in the way.
                    self.stage = if start == history.len() {
                        Stage::Shortened
                    } else {
                        self.budget = tail::total(&history[start..]).over(2);
                        Stage::Half
                    };
                    (history, start)
                }
                Stage::Half => {
                    self.stage = Stage::Shortened;
                    (history, cut(history, budget))
                }
                Stage::Shortened => {
                    self.stage = Stage::Nothing;
                    let result = limit.over(16).max(Size {
                        tokens: 256,
                        bytes: 1024,
                    });
                    short = tail::shortened(history, result, names, self.context);
                    (&short[..], cut(&short, budget))
                }
                Stage::Nothing => unreachable!(),
            };
            if start < history.len() {
                return Kept {
                    start,
                    events: tail::copy(source, start),
                    last: false,
                };
            }
        }
        Kept {
            start: history.len(),
            events: vec![],
            last: true,
        }
    }
}

/// The new context around one handoff, and the size of its first request.
struct Attempt {
    fitted: Fitted,
    size: Size,
    max_bytes: u64,
}
impl Attempt {
    fn fits_tokens(&self, more: u64) -> bool {
        !self
            .fitted
            .model
            .budget_full(self.size.tokens.saturating_add(more))
    }
    fn fits(&self, more: Size) -> bool {
        self.fits_tokens(more.tokens) && self.size.plus(more).bytes <= self.max_bytes
    }
    /// What is left for a handoff.
    fn room(&self) -> Size {
        let window = self.fitted.model.effective_window();
        let reserve = self.fitted.model.output_reservation();
        let used = self.size.plus(MARGIN);
        Size {
            tokens: window.map_or(u64::MAX, |window| {
                window.saturating_sub(reserve).saturating_sub(used.tokens)
            }),
            bytes: self.max_bytes.saturating_sub(used.bytes),
        }
    }
}

/// What a new context states beside the handoff, whatever is kept.
struct Surroundings<'a> {
    history: &'a [HistoryEvent],
    unanswered: Option<usize>,
    facts: String,
    git: String,
    context: u32,
}
impl Surroundings<'_> {
    fn appendix(&self, window: u64) -> String {
        let git = &self.git;
        let appendix = format!("Deterministic journal appendix:\n{}\n{git}", self.facts);
        // Keep a bounded appendix and an explicit history pointer if unusually large.
        let limit = (window / 10).max(128);
        let mut end = appendix.len();
        while model::count_tokens(&appendix.as_bytes()[..end]) > limit {
            end = appendix.floor_char_boundary(end * 3 / 4);
        }
        if end == appendix.len() {
            return appendix;
        }
        format!(
            "{}\n[Appendix abbreviated; complete facts remain in earlier context history.]\n{git}",
            &appendix[..end]
        )
    }
    /// The new context with `brief` as its handoff. A restated request takes
    /// at most `request`.
    fn assemble(
        &self,
        state: &mut State,
        window: u64,
        kept: &Kept,
        request: Size,
        brief: &str,
    ) -> Result<Attempt, EngineError> {
        let names = state.control.tool_names(&state.agent_id);
        let footer = crate::session_tools::earlier_context_footer(
            &state.control.journal.lock().unwrap(),
            &state.agent_id,
        );
        let summary = format!(
            "{brief}\n\n{}\n\n{}\n\n{}",
            self.appendix(window),
            names.rewrite(&footer),
            notice(tail::steps(&kept.events))
        );
        state.freeze_context()?;
        let mut context = state.context_state.frozen.as_ref().unwrap().clone();
        let mut model = state.model()?;
        let retooled = state
            .control
            .retool(&state.agent_id, Some(&model.id()), &mut context);
        let prompt = if retooled.is_some() {
            "only the tool section of the session system prompt changed"
        } else {
            "the session system prompt is unchanged"
        };
        let mut events = vec![
            HistoryEvent::PromptContext {
                context: Box::new(context.clone()),
            },
            HistoryEvent::SystemReminder {
                text: format!(
                    "cwd: {}. {} Continue from this compacted context; {prompt}.",
                    state.cwd.display(),
                    state.control.spaces.scratch_notice()
                ),
            },
            HistoryEvent::Compaction {
                summary: summary.clone(),
            },
        ];
        events.extend(retooled);
        let contract = state.control.contract(&state.agent_id);
        events.push(HistoryEvent::Goal {
            contract: contract.clone(),
        });
        for text in [
            format!(
                "Your current contract (authoritative after compaction): {}",
                serde_json::to_string(&contract).unwrap()
            ),
            state.control.decision_context(&state.agent_id),
            state.control.background_snapshot(&state.agent_id),
            state.control.scope_context_snapshot(&state.agent_id),
        ] {
            events.push(HistoryEvent::SystemReminder { text });
        }
        if let Some(at) = self.unanswered.filter(|at| *at < kept.start) {
            events.push(tail::restated(
                &self.history[at],
                request,
                &names,
                self.context,
            ));
            // Only restore frames dropped with this unanswered request. Retained
            // events keep their original order, including any suggestion copies.
            events.extend(
                self.history[at + 1..kept.start]
                    .iter()
                    .filter(|event| matches!(event, HistoryEvent::SkillSuggestion { .. }))
                    .cloned(),
            );
        }
        events.extend(kept.events.iter().cloned());
        if let Some(limit) = state.control.learned_window(&model.id()) {
            model.learn_ceiling(limit);
        }
        // Sized with the new tools, which replace the old ones only once rotated,
        // and with the wrappers that rotating puts around notices.
        let mut planner = state.for_script(None);
        planner.context_state.frozen = Some(context.clone());
        let mut sent = events.clone();
        for event in &mut sent {
            crate::injection::canonicalize_fresh(event, "");
        }
        let request = planner.prepare(&model, &planner.definitions(), &sent)?;
        Ok(Attempt {
            size: Size {
                tokens: request.input_estimate,
                bytes: request.body.len() as u64,
            },
            max_bytes: state.control.request_limits.get(&model.id()),
            fitted: Fitted {
                summary,
                events,
                context,
                model,
                estimate: request.input_estimate,
            },
        })
    }
}

/// Writes the handoff for `history` and finds how much of its recent part can
/// stay beside it. `overflow`: a request just failed to fit.
pub(crate) async fn fit(
    state: &mut State,
    model: &model::Model,
    history: Vec<HistoryEvent>,
    focus: Option<String>,
    overflow: bool,
    tx: &EventSender,
    cancel: &CancellationToken,
) -> Result<Fitted, Failure> {
    let history = &history[..];
    let context = state.control.journal.lock().unwrap().contexts[&state.agent_id];
    let around = Surroundings {
        history,
        unanswered: tail::unanswered(history, &state.agent_id),
        facts: progress::facts(&state.control, &state.agent_id),
        git: git(&state.cwd, cancel).await?,
        context,
    };
    let everything = Size {
        tokens: u64::MAX,
        bytes: u64::MAX,
    };
    let mut plan = Plan {
        history,
        stage: Stage::Full,
        // What just failed is above the real limit, which may be unknown.
        budget: if overflow {
            tail::total(history).over(4)
        } else {
            everything
        },
        context,
    };
    #[cfg(test)]
    let mut forced = state
        .control
        .skill_compaction_tail_start
        .lock()
        .unwrap()
        .take();
    let focused = focus.unwrap_or_else(|| "all unfinished work".into());
    let mut forkable = !overflow;
    // The last handoff and the start of what it does not cover.
    let mut written: Option<(usize, String)> = None;
    let mut last_failed = false;
    let mut bounds = 0;
    loop {
        let window = state.control.effective_window_for(model).unwrap_or(65536);
        // Bytes can be scarcer than tokens.
        let quarter = Size {
            tokens: window,
            bytes: state.control.request_limits.get(&model.id()),
        }
        .over(4);
        let names = state.control.tool_names(&state.agent_id);
        #[allow(unused_mut)]
        let mut kept = plan.next(quarter, &names);
        #[cfg(test)]
        if let Some(start) = forced.take() {
            kept = Kept {
                start,
                events: tail::copy(history, start),
                last: false,
            };
        }
        let expected = written
            .as_ref()
            .map_or(HANDOFF, |(_, brief)| Size::of(brief));
        // Without kept steps, a long request gives way too, to a handoff of usual size.
        let mut request = quarter;
        let mut bare = around.assemble(state, window, &kept, request, "")?;
        while kept.last && around.unanswered.is_some() && !bare.fits(HANDOFF) {
            let less = request.over(2);
            if less.tokens < 256 || less.bytes < 1024 {
                break;
            }
            request = less;
            bare = around.assemble(state, window, &kept, request, "")?;
        }
        let bounded = !bare.fits(expected) || last_failed;
        if bounded && !kept.last {
            continue;
        }
        let mut focus = focused.clone();
        let mut hopeless = false;
        if bounded {
            let room = bare.room();
            if room.tokens == 0 {
                return Err(does_not_fit());
            }
            if room.bytes == 0 {
                hopeless = true;
            } else {
                bounds += 1;
                // Escapes take bytes too; the second time, ask for half.
                let bound = room.tokens.saturating_mul(3).min(room.bytes) / 10 * 9 / bounds;
                focus = format!("{focused}. Keep the whole handoff under {bound} bytes");
                written = None;
            }
        }
        let brief = match written.take().filter(|(start, _)| *start == kept.start) {
            Some((_, brief)) => brief,
            None => {
                // The fork reuses the provider's cache; the transcript draft is the fallback.
                let forked = if forkable {
                    fork(state, model, history, kept.start, &focus, tx, cancel).await?
                } else {
                    None
                };
                forkable &= forked.is_some();
                match forked {
                    Some(brief) => brief,
                    None => {
                        let before = &history[..kept.start];
                        draft(state, model, before, Some(&focus), tx, cancel).await?
                    }
                }
            }
        };
        // Drafting may have taught a lower limit.
        let window = state.control.effective_window_for(model).unwrap_or(65536);
        let attempt = around.assemble(state, window, &kept, request, &brief)?;
        // Kept steps make room for the notices that follow; with none left, any fit will do.
        if attempt.fits(if kept.last { Size::default() } else { MARGIN }) {
            return Ok(attempt.fitted);
        }
        if hopeless || bounds == 2 {
            // The byte limit is below what was rejected, so a little more may still do.
            return if attempt.fits_tokens(0) {
                Ok(attempt.fitted)
            } else {
                Err(does_not_fit())
            };
        }
        last_failed = kept.last;
        written = Some((kept.start, brief));
    }
}
fn does_not_fit() -> Failure {
    super::unhelpful(
        "the compacted summary and the authoritative criteria do not fit even without recent steps; current context retained",
    )
}
async fn git(cwd: &std::path::Path, cancel: &CancellationToken) -> Result<String, EngineError> {
    let git = compaction_git_status(cwd).output();
    let result = tokio::select! {
        _ = cancel.cancelled() => return Err(EngineError::cancelled()),
        result = tokio::time::timeout(std::time::Duration::from_secs(3), git) => result,
    };
    Ok(match result {
        Ok(Ok(output)) if output.status.success() => {
            let text = String::from_utf8_lossy(&output.stdout);
            format!(
                "Git: {}; dirty entries: {}",
                text.lines().next().unwrap_or("unknown branch"),
                text.lines().skip(1).count()
            )
        }
        _ => "Git: unavailable (not a repository, timeout, or command error)".into(),
    })
}
pub(crate) fn compaction_git_status(cwd: &std::path::Path) -> tokio::process::Command {
    let mut command = tokio::process::Command::new("git");
    command
        .args([
            "--no-optional-locks",
            "status",
            "--porcelain=v1",
            "--branch",
            "--untracked-files=normal",
        ])
        .current_dir(cwd)
        .kill_on_drop(true);
    command
}
