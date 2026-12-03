//! Front-end-only session operations: user steering of a
//! running subagent and user kill of any background job.
use crate::{Session, schema::*};

impl Session {
    /// Queue the user's mail for a child, starting its next turn if finished.
    pub fn steer(&self, agent_id: &str, text: impl Into<String>) -> Result<(), EngineError> {
        let agent_id = self.resolve_agent_id(agent_id)?;
        {
            let j = self.control.journal.lock().unwrap();
            let target = j
                .agents
                .get(&agent_id)
                .ok_or_else(|| EngineError::bad("agent not found"))?;
            if target.parent_id.is_none() {
                return Err(EngineError::bad(
                    "only a subagent can be steered; send to root instead",
                ));
            }
            if target.status == "killed" {
                return Err(EngineError::bad(format!(
                    "{agent_id} was stopped and cannot take messages; ask its parent to start a new task"
                )));
            }
            if !matches!(
                target.status.as_str(),
                "running" | "waiting" | "compacting" | "done" | "failed"
            ) && !target.status.starts_with("queued")
            {
                return Err(EngineError::bad(
                    "only a running or finished subagent can be steered",
                ));
            }
        }
        self.queue_message(&agent_id, text, code_config::QueueClass::Steer)
            .map(|_| ())
    }

    /// Kill a running background job on the user's behalf, whoever owns it,
    /// and wait until it has fully stopped.
    pub async fn kill_job(&self, id: &str) -> Result<(), EngineError> {
        let id = self.resolve_job_id(id)?;
        let id = id.as_str();
        let owner = self.control.job_record(id)?.owner;
        // The user acted on the agent's work: what they allowed it for one time ends;
        // the job is killed all the same.
        let ended = self.control.user_acted(&owner, false);
        let killed = self.control.kill_job(&owner, id).await;
        ended.and(killed)
    }
}
