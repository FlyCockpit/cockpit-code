//! Bottom-up subtree wrap-up, without changing a lineage's frozen tools.
use crate::{Control, Session, schema::*, sessions::Journal};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

impl Control {
    pub(crate) fn is_finalizing(&self, agent: &str) -> bool {
        self.journal.lock().unwrap().finalizing.contains(agent)
    }

    pub(crate) fn finalize_subtree(
        &self,
        caller: &str,
        target: &str,
    ) -> Result<Value, EngineError> {
        if self.flat_mode() {
            return Err(EngineError::bad(
                "agents finalize is unavailable in flat mode",
            ));
        }
        let (target, ids, all_subtree_ids, envelope, dropped_mail) = {
            // Hold queue -> journal across AgentFinalizeRequested so queued child
            // heartbeat check-ins are dropped atomically alongside in-memory terminal
            // intent (installed by Journal::metadata) before finalization is observable.
            let mut q = self.queue.lock().unwrap();
            let mut j = self.journal.lock().unwrap();
            let target = j.resolve_agent_id(target)?;
            if !crate::agents::descendant(&j, caller, &target) {
                return Err(EngineError::bad(
                    "agents finalize is limited to your descendants",
                ));
            }
            let active = |j: &Journal, id: &str| {
                j.agents.get(id).is_some_and(|a| {
                    !a.hidden()
                        && (matches!(
                            a.status.as_str(),
                            "running" | "waiting" | "compacting" | "roadblocked"
                        ) || a.status.starts_with("queued"))
                })
            };
            if !active(&j, &target) {
                return Err(EngineError::bad(
                    "target is already terminal; inspect it with agents show",
                ));
            }
            let all_subtree_ids = j
                .agents
                .keys()
                .filter(|id| **id == target || crate::agents::descendant(&j, &target, id))
                .cloned()
                .collect::<Vec<_>>();
            let mut ids = all_subtree_ids
                .iter()
                .filter(|id| active(&j, id))
                .cloned()
                .collect::<Vec<_>>();
            ids.sort_by_key(|id| std::cmp::Reverse((j.depth(id), j.agents[id].created_at.clone())));
            let envelope = j.append(
                caller,
                HistoryEvent::AgentFinalizeRequested {
                    target: target.clone(),
                    agents: ids.clone(),
                },
            )?;
            let mut dropped_mail = false;
            for id in &all_subtree_ids {
                dropped_mail |= q.drop_heartbeat_mail(Some(id), None);
            }
            (target, ids, all_subtree_ids, envelope, dropped_mail)
        };
        if dropped_mail {
            self.queue_changed();
        }
        for id in &all_subtree_ids {
            self.end_agent_heartbeats(id, HeartbeatStatus::Ended, "agent finalizing");
        }
        self.emit(EngineEvent::Committed {
            envelope: envelope.clone(),
        });
        if let Some(record) = crate::decisions::automatic(&envelope) {
            self.record_decision(record)?;
        }
        self.changed.notify_waiters();
        Ok(json!({"agentId":target,"status":"finalizing","agents":ids}))
    }

    pub(crate) async fn finalize_boundary(
        &self,
        agent: &str,
        cancel: &CancellationToken,
    ) -> Result<(), EngineError> {
        self.scheduler.park(agent);
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            // Detached mail is owned by the user at runtime, but belongs to this
            // subtree for finalize only. Ordinary parent waits retain ownership rules.
            let children = {
                let j = self.journal.lock().unwrap();
                j.agents
                    .values()
                    .filter(|child| child.parent_id.as_deref() == Some(agent))
                    .map(|child| child.agent_id.clone())
                    .collect::<Vec<_>>()
            };
            let pending = self.runtime.children_pending(agent)
                || children.iter().any(|id| !self.runtime.result_published(id));
            if !pending {
                break;
            }
            #[cfg(test)]
            self.mail_pause(agent, "finalize-wait").await;
            tokio::select! {
                _ = &mut changed => {},
                _ = cancel.cancelled() => return Err(EngineError::cancelled()),
            }
        }
        self.scheduler.wake(agent);
        self.commit(agent, HistoryEvent::AgentFinalTurn)?;
        self.commit(agent, HistoryEvent::SystemReminder { text: format!(
            "Your subtree is finalizing. All child runs have finished. This is your one final turn, with tools disabled. Write your final report to your parent now: completed work, child results, evidence, remaining work and blockers. Do not call tools.\n{}",
            crate::progress::facts(self, agent),
        ) })?;
        Ok(())
    }
}

impl Session {
    /// Request graceful bottom-up finalization of a descendant; completion arrives
    /// through ordinary child reports/jobs. Does not cancel an in-flight call.
    pub fn finalize_agent(&self, id: &str) -> Result<Value, EngineError> {
        self.control.finalize_subtree("root", id)
    }
}
