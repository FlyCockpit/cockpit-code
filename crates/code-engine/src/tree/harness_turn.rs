//! External harness turn launch, continuation, and reservation rollback guard.

use super::*;
use crate::harness_api::{ExternalHarnessEntry, QueuedHarnessMessage};
use serde_json::{Value, json};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

pub(super) struct ExternalReservationGuard {
    pub(super) control: Arc<Control>,
    pub(super) id: String,
    pub(super) run: Arc<AgentRun>,
    pub(super) entry: Option<Arc<ExternalHarnessEntry>>,
    pub(super) armed: bool,
}

impl Drop for ExternalReservationGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut had_queue_items = false;
        if let Some(entry) = self.entry.take() {
            let drained = entry.force_deactivate();
            had_queue_items = drained.iter().any(|m| m.source_queue_item_id.is_some());
        }
        let st = if self.run.cancel.is_cancelled() {
            "killed"
        } else {
            "failed"
        };
        let _ = self.control.agent_status(&self.id, st);
        *self.run.result.lock().unwrap() =
            Some(Err(EngineError::bad("external harness launch aborted")));
        self.run.done.notify_waiters();
        self.control.changed.notify_waiters();
        if had_queue_items {
            self.control
                .fallback_pending_user_queue_deliveries(&self.id);
        }
        self.control.resume_for_mail(None);
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn spawn_and_await_external_turn(
    control: Arc<Control>,
    id: String,
    parent_id: String,
    harness_name: Option<String>,
    parent_tools: Option<&crate::tools::ToolBox>,
    run: Arc<AgentRun>,
    entry: Arc<ExternalHarnessEntry>,
    prompt: String,
    job_id: Option<String>,
    background: bool,
    cancel: &CancellationToken,
) -> Result<String, EngineError> {
    let finished = CancellationToken::new();
    if let Some(tools) = parent_tools {
        if !background {
            tools.launched_child(&id);
        }
        tools.launched_run(finished.clone());
    }

    let initial = QueuedHarnessMessage {
        text: prompt,
        source_queue_item_id: None,
        heartbeat_meta: None,
    };
    let task_handle = tokio::spawn(Arc::clone(&control).run_external_turn_task(
        id.clone(),
        parent_id.clone(),
        Arc::clone(&run),
        entry,
        initial,
        job_id.clone(),
        finished,
    ));
    *run.task.lock().await = Some(task_handle);
    run.done.notify_waiters();

    if background {
        let mut resp = json!({
            "agentId": id,
            "id": crate::ids::short(&id),
            "jobId": job_id,
            "status": "running",
        });
        if let Some(h) = harness_name {
            resp["harness"] = json!(h);
        }
        return Ok(resp.to_string());
    }

    if let Some(tools) = parent_tools {
        tools.wait_child(true);
        if !tools.in_background() {
            control.settle_wait_status(&parent_id)?;
        }
        let result = run
            .wait_foreground(&control, &id, cancel, || tools.yield_to_question())
            .await;
        tools.wait_child(false);
        if !tools.in_background() {
            control.settle_wait_status(&parent_id)?;
        }
        return result.map(|v| v.to_string());
    }

    let result = run.wait(cancel).await?;
    Ok(result.to_string())
}

pub(super) async fn continue_external_harness(
    state: &State,
    target_id: &str,
    args: &Value,
    task_call_id: &str,
    cancel: &CancellationToken,
) -> Result<String, EngineError> {
    if args.get("models").is_some() || args.get("maxDescendants").is_some() {
        return Err(EngineError::bad(
            "continuations retain their subtree policy and budget; set them on the original launch",
        ));
    }
    let prompt = args["prompt"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| EngineError::bad("prompt required"))?
        .to_owned();
    let background = args["background"] == true;

    let children_epoch_cancel = state.control.admit_child_epoch(Some(cancel))?;
    let mut rollback_agent_id: Option<String> = None;
    let cont_res: Result<
        (
            String,
            Arc<ExternalHarnessEntry>,
            Arc<AgentRun>,
            AgentExecution,
        ),
        EngineError,
    > = (|| {
        let mut j = state.control.journal.lock().unwrap();
        if j.settings.exclusive.is_some() {
            return Err(EngineError::bad(
                "external harnesses cannot be continued in exclusive mode",
            ));
        }
        let resolved = j.resolve_agent_id(target_id)?;
        let mut agent = j
            .agents
            .get(&resolved)
            .cloned()
            .ok_or_else(|| EngineError::bad("child not found"))?;
        if agent.parent_id.as_deref() != Some(&state.agent_id) {
            return Err(EngineError::bad(
                "only the creating parent may continue a child",
            ));
        }
        if !matches!(agent.status.as_str(), "done" | "failed") {
            return Err(EngineError::bad(
                "only done or failed children can continue; use message to steer a running child; killed children cannot continue",
            ));
        }
        if j.finalizing.contains(&resolved) {
            return Err(EngineError::bad(
                "this child is finalizing; continuations are disabled",
            ));
        }
        if !state.control.runtime.result_published(&resolved) {
            return Err(EngineError::unavailable(
                "child is still finishing; retry at the next boundary",
            ));
        }
        super::launch::check_capacity(&j, &state.agent_id, &state.store)?;
        let entry = state
            .control
            .external_harnesses
            .get_entry(&resolved)
            .ok_or_else(|| {
                EngineError::bad(format!(
                    "external harness child {resolved} is no longer running; start a new task"
                ))
            })?;
        let harness_name = entry.handle().harness_name().to_owned();
        if !state
            .control
            .is_harness_enabled_with_journal(&j, &harness_name)
        {
            return Err(EngineError::bad(format!(
                "external harness '{harness_name}' is disabled for this session"
            )));
        }
        let child_model = entry.handle().model_name().map(str::to_owned).or_else(|| {
            agent
                .model
                .as_deref()
                .and_then(|m| code_config::parse_harness_model_id(m).map(|(_, model)| model))
        });
        state.control.check_harness_subagent_toggles_with_journal(
            &j,
            &harness_name,
            child_model.as_deref(),
            false,
        )?;
        let mut execution = j
            .executions
            .get(&resolved)
            .cloned()
            .ok_or_else(|| EngineError::bad("child execution metadata unavailable"))?;
        execution.launch_id = Uuid::new_v4().to_string();
        execution.spawning_context = j.contexts.get(&state.agent_id).copied();
        execution.task = prompt.clone();
        execution.background = background;
        let prev_eff = crate::scopes::effective(&j, &resolved);
        let prev_read_only = prev_eff.paths.is_empty() && prev_eff.grants.is_empty();
        let scope =
            crate::scopes::task_scope(&j, &state.agent_id, &resolved, &execution.cwd, args)?;
        let new_read_only = scope.paths.is_empty() && scope.grants.is_empty();
        if new_read_only != prev_read_only {
            return Err(EngineError::bad(
                "cannot change between read-only and writable scope when continuing a live external harness child; start a fresh child instead",
            ));
        }
        if cancel.is_cancelled() || children_epoch_cancel.is_cancelled() {
            return Err(EngineError::cancelled());
        }
        // Claim turn ownership ONLY after all fallible preconditions succeed.
        if !entry.try_begin_turn() {
            return Err(EngineError::unavailable(
                "child is still finishing; retry at the next boundary",
            ));
        }
        let prev_agent = agent.clone();
        agent.status = "running".into();
        let journal_res: Result<(EventEnvelope, EventEnvelope, EventEnvelope), EngineError> =
            (|| {
                j.update_agent(agent.clone())?;
                let env1 = j.append(
                    &resolved,
                    HistoryEvent::AgentStarted {
                        agent: agent.clone(),
                        execution: execution.clone(),
                        task_call_id: Some(task_call_id.to_owned()),
                    },
                )?;
                let env2 = j.append(&resolved, HistoryEvent::AgentScope { scope })?;
                let env3 = j.append(
                    &resolved,
                    HistoryEvent::User {
                        text: prompt.clone(),
                        attachments: vec![],
                    },
                )?;
                Ok((env1, env2, env3))
            })();
        let (env1, env2, env3) = match journal_res {
            Ok(envs) => envs,
            Err(err) => {
                // Revert cleanly while `j` is still held — NEVER drop
                // `ExternalReservationGuard` while holding `journal`.
                let _ = j.update_agent(prev_agent);
                let drained = entry.force_deactivate();
                if drained.iter().any(|m| m.source_queue_item_id.is_some()) {
                    rollback_agent_id = Some(resolved.clone());
                }
                return Err(err);
            }
        };
        let run = AgentRun::new(state.agent_id.clone(), &children_epoch_cancel.child_token());
        state
            .control
            .runtime
            .agents
            .lock()
            .unwrap()
            .insert(resolved.clone(), Arc::clone(&run));
        drop(j);
        state
            .control
            .emit(EngineEvent::Committed { envelope: env1 });
        state
            .control
            .emit(EngineEvent::Committed { envelope: env2 });
        state
            .control
            .emit(EngineEvent::Committed { envelope: env3 });
        state.control.emit(EngineEvent::AgentStarted {
            agent,
            execution: execution.clone(),
            breadcrumb: state.control.breadcrumb(&resolved),
            task_call_id: Some(task_call_id.to_owned()),
        });
        state.control.emit(EngineEvent::AgentStatus {
            agent_id: resolved.clone(),
            status: "running".into(),
            question_id: None,
            breadcrumb: state.control.breadcrumb(&resolved),
        });
        state.control.changed.notify_waiters();
        Ok((resolved, entry, run, execution))
    })();
    let (resolved, entry, run, execution) = match cont_res {
        Ok(v) => v,
        Err(err) => {
            if let Some(rid) = rollback_agent_id {
                state.control.fallback_pending_user_queue_deliveries(&rid);
            }
            return Err(err);
        }
    };
    // Armed strictly AFTER `journal` lock is released so drop rollback can never deadlock.
    let mut reservation = ExternalReservationGuard {
        control: Arc::clone(&state.control),
        id: resolved.clone(),
        run: Arc::clone(&run),
        entry: Some(Arc::clone(&entry)),
        armed: true,
    };

    let job_id = if background {
        let job = state.control.start_job(
            &state.agent_id,
            "task",
            format!("continue ({})", execution.title),
            Some(resolved.clone()),
            run.cancel.clone(),
            run.barrier.clone(),
        )?;
        Some(job.id.clone())
    } else {
        None
    };

    reservation.armed = false;
    spawn_and_await_external_turn(
        Arc::clone(&state.control),
        resolved,
        state.agent_id.clone(),
        None,
        Some(&state.tools),
        run,
        entry,
        prompt,
        job_id,
        background,
        cancel,
    )
    .await
}
