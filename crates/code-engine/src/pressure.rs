//! Context hints are appended once at delivery, preserving historical request bytes.
use crate::{
    Control, SessionSettings, State, model,
    schema::{EngineError, HistoryEvent},
};
use code_config::{ModelConfig, PermissionMode};

/// The part of the window at which an agent on `model` compacts by itself.
fn compact_at(
    settings: &SessionSettings,
    model: Option<&str>,
    config: Option<&ModelConfig>,
) -> f64 {
    model
        .and_then(|id| settings.compact_at.get(id).copied())
        .or_else(|| config.and_then(|m| m.compact_at))
        .unwrap_or(0.8)
}

/// `compact_at` is `None` for an agent that never compacts by itself.
pub(crate) fn tag(percent: u64, child: bool, compact_at: Option<f64>) -> String {
    let near = compact_at
        .filter(|at| percent as f64 >= at * 100.0 - 10.0)
        .map(|at| (at * 100.0).round());
    let hint = if let Some(at) = near.filter(|_| child) {
        format!(" - self-compact soon (auto at {at})")
    } else if let Some(at) = near {
        format!(" - consider delegating to subagents (this context is compacted by itself at {at})")
    } else if child && percent >= 50 {
        " - pick a good point to compact".into()
    } else if !child && compact_at.is_none() && percent >= 70 {
        " - consider delegating to subagents or asking the user to /compact".into()
    } else {
        String::new()
    };
    let id = &uuid::Uuid::new_v4().simple().to_string()[..4];
    format!("\n<ctxPercentage id=\"{id}\">{percent}{hint}</ctxPercentage id=\"{id}\">")
}
/// `text` as it was sent, before its tag was appended.
pub(crate) fn untagged(text: &str) -> &str {
    let untag = || {
        let (text, tag) = text.rsplit_once("\n<ctxPercentage id=\"")?;
        let (id, _) = tag.split_once("\">")?;
        tag.ends_with(&format!("</ctxPercentage id=\"{id}\">"))
            .then_some(text)
    };
    untag().unwrap_or(text)
}
impl Control {
    pub(crate) fn context_tag(&self, agent: &str, incoming: &str) -> String {
        let names = self.tool_names(agent);
        let attended = agent == "root" && self.mode() == PermissionMode::Manual;
        let config = self.config.lock().unwrap().clone();
        let j = self.journal.lock().unwrap();
        let history = j.histories.get(agent).map(Vec::as_slice).unwrap_or(&[]);
        let checkpoint = j
            .checkpoint(agent)
            .filter(|p| j.contexts.get(agent) == Some(&p.context));
        let id = if agent == "root" {
            j.settings
                .model
                .as_deref()
                .or(config.config().default_model.as_deref())
        } else {
            j.agents.get(agent).and_then(|a| a.model.as_deref())
        };
        let found = id.and_then(|id| config.model(id));
        let model_config = checkpoint.map(|p| &p.config).or(found.map(|(_, m)| m));
        let latest_only = found
            .zip(model_config)
            .is_some_and(|((provider, _), m)| provider.latest_history_only(m));
        let window = id
            .and_then(|id| self.learned_window(id))
            .or_else(|| model_config.and_then(|m| m.context_window));
        let compact_at =
            (!attended && !latest_only).then(|| compact_at(&j.settings, id, model_config));
        let start = checkpoint.map_or(0, |p| p.history_len.min(history.len()));
        let delta = history[start..]
            .iter()
            .filter(|e| {
                matches!(
                    e,
                    HistoryEvent::User { .. }
                        | HistoryEvent::Assistant { .. }
                        | HistoryEvent::ToolResult { .. }
                        | HistoryEvent::SystemReminder { .. }
                        | HistoryEvent::Compaction { .. }
                )
            })
            .collect::<Vec<_>>();
        let base = checkpoint.map_or(0, |p| {
            history
                .iter()
                .rev()
                .find_map(|e| match e {
                    HistoryEvent::Usage { usage } if usage.kind == "agent" => {
                        usage.tokens.input_tokens
                    }
                    _ => None,
                })
                .unwrap_or(p.request.input_estimate)
        });
        let used = base
            + model::count_tokens(&serde_json::to_vec(&delta).unwrap_or_default())
            + model::count_tokens(incoming.as_bytes());
        names.rewrite(&tag(
            window.map_or(0, |w| used.saturating_mul(100) / w.max(1)),
            agent != "root",
            compact_at,
        ))
    }
}

/// A request at its agent's threshold: compacting may make room.
pub(crate) struct Pressure {
    /// Input tokens, corrected by what the provider last counted.
    used: u64,
    /// The same as estimated, comparable between contexts.
    estimate: u64,
    margin: u64,
}
impl Pressure {
    /// Whether a new context of `estimate` tokens is worth replacing the old one: it frees more
    /// than a little and leaves room to work in. If the old one no longer
    /// fits, any that does is.
    pub(crate) fn relieved_by(&self, model: &model::Model, estimate: u64) -> bool {
        model.budget_full(self.used)
            || self.estimate.saturating_sub(estimate) >= self.margin
                && !model.budget_full(estimate.saturating_add(self.margin))
    }
}
/// What came of a compaction. Either way the agent then only watches until
/// its context has really grown (`State::compacted_estimate`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Outcome {
    Rotated,
    /// The current context stays.
    NotUseful,
}
/// How much a context grows, or shrinks, before that counts.
fn margin(window: u64) -> u64 {
    (window / 20).max(256)
}

impl State {
    /// Root leaves it to the user in manual mode. A helper that keeps the
    /// history itself reports a size that compacting here does not change.
    fn compacts_itself(&self, model: &model::Model) -> bool {
        !model.command_latest()
            && (self.agent_id != "root" || self.control.mode() != PermissionMode::Manual)
    }
    /// Whether `request` is large enough to compact before it is sent, and
    /// has grown since the last time that was tried.
    pub(crate) fn pressure(
        &self,
        model: &model::Model,
        request: &model::PreparedRequest,
    ) -> Option<Pressure> {
        if !self.compacts_itself(model) {
            return None;
        }
        // Learned-first: a provider-stated ceiling `model` does not carry counts.
        let window = self.control.effective_window_for(model)?;
        let threshold = compact_at(
            &self.model_settings(),
            Some(&model.id()),
            Some(&model.config),
        );
        let estimate = request.input_estimate;
        let used = self.context_used(estimate).0;
        let high = used as f64 / window.max(1) as f64 >= threshold
            || used.saturating_add(model.output_reservation()) >= window;
        let margin = margin(window);
        let grown = self
            .compacted_estimate
            .is_none_or(|previous| estimate > previous.saturating_add(margin));
        (high && grown).then_some(Pressure {
            used,
            estimate,
            margin,
        })
    }
    pub(crate) fn suggest_root_compaction(
        &self,
        model: &model::Model,
    ) -> Result<bool, EngineError> {
        if self.agent_id != "root" || self.compacts_itself(model) {
            return Ok(false);
        }
        let meter = self.control.meter.lock().unwrap().clone();
        let Some(window) = meter.window.filter(|w| *w > 0) else {
            return Ok(false);
        };
        let threshold = model.config.root_compact_suggest_at.unwrap_or(0.75);
        let context = self.control.journal.lock().unwrap().contexts["root"];
        let key = format!("{}:{context}", model.id());
        let high = meter.used as f64 / window as f64 >= threshold;
        let fire = {
            let mut crossing = self.control.compact_suggestion.lock().unwrap();
            let previous = crossing
                .as_ref()
                .is_some_and(|(k, high)| *k == key && *high);
            *crossing = Some((key, high));
            high && !previous
        };
        if fire {
            self.control.commit("root", HistoryEvent::SystemReminder { text: format!("Root context is at {}% ({}/{window} tokens). You may ask the user to run /compact at a suitable stopping point. Only the user chooses to compact the root; continue the current work.", meter.used.saturating_mul(100) / window, meter.used) })?;
            self.control
                .emit(crate::schema::EngineEvent::RootCompactionSuggested {
                    used: meter.used,
                    window,
                    threshold,
                });
        }
        Ok(fire)
    }
}

#[cfg(test)]
mod tests {
    use super::tag;

    #[test]
    fn a_tag_says_who_compacts() {
        let asks = |percent, child, at| tag(percent, child, at).contains("asking the user");
        let itself = |percent, child, at| tag(percent, child, at).contains("by itself at 80");
        assert!(asks(70, false, None) && !asks(69, false, None));
        assert!(itself(70, false, Some(0.8)) && !asks(70, false, Some(0.8)));
        assert!(!itself(69, false, Some(0.8)));
        assert!(tag(70, true, Some(0.8)).contains("self-compact soon (auto at 80)"));
    }
}
