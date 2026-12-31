//! Child launch: starting, continuing and running child agents within capacity.
use super::*;

pub(super) async fn start_child(
    state: &State,
    args: &Value,
    task_call_id: &str,
    cancel: &CancellationToken,
    approved_cwd: Option<&std::path::Path>,
) -> Result<String, EngineError> {
    if state.control.flat_mode() {
        if state.agent_id != "root" {
            return Err(EngineError::bad(
                "flat-mode children cannot start subagents",
            ));
        }
        if args.get("maxDescendants").is_some() {
            return Err(EngineError::bad(
                "maxDescendants is unavailable in flat mode",
            ));
        }
    }
    let current_remaining = state.current_remaining_depth();
    if current_remaining == Some(0) {
        let j = state.control.journal.lock().unwrap();
        let depth = j.depth(&state.agent_id);
        let max = state
            .config
            .lock()
            .unwrap()
            .config()
            .subagents
            .max_depth
            .unwrap_or(depth);
        return Err(EngineError::bad(format!(
            "subagent depth exhausted: depth {depth} of {max}; cannot launch depth {}",
            depth + 1
        )));
    }
    let child_remaining = current_remaining.map(|depth| depth.saturating_sub(1));
    if task_continue(args)?.is_some() {
        return continue_child(state, args, task_call_id, cancel, child_remaining, false).await;
    }
    let resolver = paths::Resolver::new(state.cwd.clone());
    let cwd = resolver
        .resolve(args["cwd"].as_str().unwrap_or("."))
        .map_err(|e| EngineError::bad(e.to_string()))?;
    if !crate::paths::metadata(&cwd).is_ok_and(|meta| meta.is_dir()) {
        return Err(EngineError::bad("child cwd is not a directory"));
    }
    resolver
        .validate(&cwd)
        .map_err(|e| EngineError::bad(e.to_string()))?;
    // Enforced here as well as in permission metadata, so no dispatch path
    // (direct, script, repaired or not) can root a child outside the session
    // without the gate having approved that exact directory.
    let scope = state.control.journal.lock().unwrap().header.cwd.clone();
    if !cwd.starts_with(&scope) && approved_cwd != Some(cwd.as_path()) {
        return Err(EngineError::bad(
            "child cwd is outside the session directory and was not approved",
        ));
    }
    let role = field(args, "agent")?;
    let stable_prompt = match role {
        "build" => BUILD_PROMPT,
        "plan" => PLAN_PROMPT,
        "explore" => EXPLORE_PROMPT,
        _ => return Err(EngineError::bad("agent must be build, plan or explore")),
    };
    let settings = state.model_settings();
    let inherited_model = args.get("model").is_none();
    if let Some(ex) = &settings.exclusive
        && args["model"].as_str().is_some_and(|id| id != ex.model)
    {
        return Err(EngineError::bad("task model is locked by exclusive mode"));
    }
    let parent_model = settings
        .exclusive
        .as_ref()
        .map(|ex| ex.model.clone())
        .or(settings.model.clone())
        .or_else(|| state.store.config().default_model.clone());
    let from_harness_parent = parent_model
        .as_deref()
        .is_some_and(|m| state.control.is_harness_model_id(m));
    let mut model_id = match args.get("model") {
        Some(Value::String(id)) => id.clone(),
        None => parent_model.ok_or_else(|| {
            EngineError::bad(
                "parent has no current model; pass an explicit subagent-eligible model",
            )
        })?,
        _ => return Err(EngineError::bad("model must be a provider/model string")),
    };
    let prompt = field(args, "prompt")?.to_owned();
    let missing_title = args.get("title").is_none();
    let title = task_title(args, &prompt)?;
    let (mut policy, inherited_budget) = {
        let j = state.control.journal.lock().unwrap();
        (
            j.executions
                .get(&state.agent_id)
                .map(|e| e.model_policy.clone())
                .unwrap_or_default(),
            crate::subtree::remaining(&j, &state.agent_id).map(|n| n.saturating_sub(1)),
        )
    };
    if let Some(value) = args.get("models") {
        let layer: crate::ModelPolicy =
            serde_json::from_value(value.clone()).map_err(|e| EngineError::bad(e.to_string()))?;
        layer.validate()?;
        policy.push(layer);
    }
    let max_descendants = match args.get("maxDescendants") {
        Some(value) => {
            let cap = value
                .as_u64()
                .ok_or_else(|| EngineError::bad("maxDescendants must be a nonnegative integer"))?;
            Some(inherited_budget.map_or(cap, |n| n.min(cap)))
        }
        None => inherited_budget,
    };
    let context = args["context"].as_str().unwrap_or("fresh");
    if !matches!(context, "fresh" | "fork") {
        return Err(EngineError::bad("context must be fresh or fork"));
    }
    let background = args["background"] == true;
    let ready_store = code_config::ConfigStore::load(state.store.directories())
        .map_err(|e| EngineError::bad(e.to_string()))?;
    let snapshot = &ready_store;
    // When an external harness parent starts a native subagent (`build`/`plan`/`explore`)
    // without passing an explicit native model: prefer a configured native cockpit model
    // permitted by `policy`; if the user has ONLY external harnesses, run through a separate
    // tool-less session of the same harness with full capacity/scope/tree registration.
    // Canonicalize harness model IDs (`harness:<lowercase>/<trimmed>`) before
    // `subtree::permits` and persistence so mixed-case or padded defaults/options
    // can never bypass a lowercase `harness:<name>/*` policy deny.
    if let Some((harness, model)) = state.control.parse_harness_model_id(&model_id) {
        model_id = code_config::harness_model_id(&harness, &model);
    }
    let mut toolless_fallback: Option<(String, String)> = None;
    if inherited_model && state.control.is_harness_model_id(&model_id) {
        if let Some(native_id) = state.control.pick_native_auxiliary_model_with_policy(
            snapshot,
            &settings,
            true,
            Some(&policy),
        ) {
            model_id = native_id;
        } else if let Some(pair) = state.control.parse_harness_model_id(&model_id) {
            toolless_fallback = Some(pair);
        }
    }
    if !crate::subtree::permits(&policy, &model_id) {
        return Err(EngineError::bad(format!(
            "model {model_id} is disallowed by subtree policy; allowed models: {}",
            allowed_models(state, &policy).join(", ")
        )));
    }
    if toolless_fallback.is_some() {
        state.control.validate_harness_model_selection(&model_id)?;
        let has_unsupported_contract = [
            "acceptance",
            "findings",
            "rejection",
            "nonGoals",
            "assumedScope",
        ]
        .iter()
        .any(|k| !args[k].is_null())
            || args["review"].as_bool().unwrap_or(false)
            || (!args["review"].is_null() && !args["review"].is_boolean());
        if has_unsupported_contract {
            return Err(EngineError::bad(
                "tool-less harness subagent fallback does not support structured goal contracts or completion review; configure a native cockpit model for contract-checked subagents",
            ));
        }
        let id = format!("{role}-{}", Uuid::new_v4());
        let agent = AgentRecord {
            agent_id: id.clone(),
            parent_id: Some(state.agent_id.clone()),
            agent: role.into(),
            model: Some(model_id.clone()),
            status: "running".into(),
            created_at: sessions::now(),
            stable_prompt: stable_prompt.into(),
        };
        let execution = AgentExecution {
            title,
            spawning_context: state
                .control
                .journal
                .lock()
                .unwrap()
                .contexts
                .get(&state.agent_id)
                .copied(),
            max_descendants,
            model_policy: policy,
            launch_id: Uuid::new_v4().to_string(),
            original_task: prompt.clone(),
            agent_id: id.clone(),
            cwd: cwd.clone(),
            remaining_depth: child_remaining,
            task: prompt.clone(),
            background,
            reasoning_effort: None,
        };
        let children_epoch = state.control.admit_child_epoch(Some(cancel))?;
        let (run, epoch_link) = {
            let mut j = state.control.journal.lock().unwrap();
            if cancel.is_cancelled() || children_epoch.is_cancelled() {
                return Err(EngineError::cancelled());
            }
            check_capacity(&j, &state.agent_id, snapshot)?;
            let scope = crate::scopes::task_scope(&j, &state.agent_id, &id, &cwd, args)?;
            // Create and publish `AgentRun` atomically inside the admission journal lock so
            // a concurrent `stop_subtree` or indeterminate-steer cascade can never miss it.
            let run = AgentRun::new(state.agent_id.clone(), cancel);
            let epoch_link = children_epoch.link(&run.cancel);
            j.register(agent.clone())?;
            let append_res: Result<(EventEnvelope, EventEnvelope), EngineError> = (|| {
                let env1 = j.append(
                    &id,
                    HistoryEvent::AgentStarted {
                        agent: agent.clone(),
                        execution: execution.clone(),
                        task_call_id: Some(task_call_id.into()),
                    },
                )?;
                let env2 = j.append(&id, HistoryEvent::AgentScope { scope })?;
                Ok((env1, env2))
            })();
            let (env1, env2) = match append_res {
                Ok(envs) => envs,
                Err(err) => {
                    let mut failed = agent.clone();
                    failed.status = "failed".into();
                    let _ = j.update_agent(failed);
                    return Err(err);
                }
            };
            state
                .control
                .runtime
                .agents
                .lock()
                .unwrap()
                .insert(id.clone(), Arc::clone(&run));
            drop(j);
            state
                .control
                .emit(EngineEvent::Committed { envelope: env1 });
            state
                .control
                .emit(EngineEvent::Committed { envelope: env2 });
            (run, epoch_link)
        };
        let mut reservation = AgentReservation {
            control: &state.control,
            id: id.clone(),
            armed: true,
            restore_status: None,
            run: Some(Arc::clone(&run)),
        };
        state.control.emit(EngineEvent::AgentStarted {
            agent: agent.clone(),
            execution: execution.clone(),
            breadcrumb: state.control.breadcrumb(&id),
            task_call_id: Some(task_call_id.into()),
        });
        let full_prompt = if context == "fork" {
            format_toolless_fork_context(&state.history(), &prompt)
        } else {
            prompt
        };
        reservation.armed = false;
        return launch_child(
            state,
            ChildLaunch {
                input: ChildInput::Task,
                run: Some(run),
                epoch_link,
                prompt: full_prompt,
                agent,
                execution,
                checkpoint: None,
                store: snapshot.clone(),
                idle_seconds: None,
                context_decision: None,
            },
            cancel,
        )
        .await;
    }
    state.control.await_model(&model_id, cancel).await?;
    let ready_store = code_config::ConfigStore::load(state.store.directories())
        .map_err(|e| EngineError::bad(e.to_string()))?;
    let snapshot = &ready_store;
    let toggles = ModelToggles {
        disabled_models: settings.disabled_models.clone(),
        disabled_providers: settings.disabled_providers.clone(),
    };
    let (provider_id, model_name) = model_id
        .split_once('/')
        .ok_or_else(|| EngineError::bad("model must be provider/model"))?;
    let eligible = snapshot.model(&model_id).is_some_and(|(p, m)| {
        code_config::subagent_eligible(provider_id, model_name, p, m, &toggles)
    });
    if !eligible {
        return Err(EngineError::bad(if inherited_model {
            "parent's current model is not subagent-eligible; pass an explicit eligible model"
        } else {
            "model is not subagent-eligible (check capabilities, allowInSubagents and session toggles)"
        }));
    }
    let effort = match args.get("reasoningEffort") {
        Some(Value::String(effort)) => Some(effort.clone()),
        None if from_harness_parent => None,
        None => state.model()?.effort.clone(),
        _ => return Err(EngineError::bad("reasoningEffort must be a string")),
    };
    build_model_with(
        snapshot,
        &SessionSettings {
            model: Some(model_id.clone()),
            effort: effort.clone(),
            ..settings
        },
        &state.control,
    )?;
    let store = code_config::ConfigStore::load(state.store.directories())
        .map_err(|e| EngineError::bad(e.to_string()))?;
    let inherited = if context == "fork" {
        state.history()
    } else {
        vec![]
    };
    let remaining = child_remaining;
    let id = format!("{role}-{}", Uuid::new_v4());
    let agent = AgentRecord {
        agent_id: id.clone(),
        parent_id: Some(state.agent_id.clone()),
        agent: role.into(),
        model: Some(model_id.clone()),
        status: "running".into(),
        created_at: sessions::now(),
        stable_prompt: stable_prompt.into(),
    };
    let execution = AgentExecution {
        title,
        spawning_context: state
            .control
            .journal
            .lock()
            .unwrap()
            .contexts
            .get(&state.agent_id)
            .copied(),
        max_descendants,
        model_policy: policy,
        launch_id: Uuid::new_v4().to_string(),
        original_task: prompt.clone(),
        agent_id: id.clone(),
        cwd: cwd.clone(),
        remaining_depth: remaining,
        task: prompt.clone(),
        background,
        reasoning_effort: effort.clone(),
    };
    let children_epoch = state.control.admit_child_epoch(Some(cancel))?;
    let child_run = AgentRun::new(state.agent_id.clone(), cancel);
    let epoch_link = children_epoch.link(&child_run.cancel);
    let cancel = &child_run.cancel;
    // Reserve under one journal lock, so simultaneous siblings cannot exceed either cap.
    {
        let mut j = state.control.journal.lock().unwrap();
        if cancel.is_cancelled() || children_epoch.is_cancelled() {
            return Err(EngineError::cancelled());
        }
        check_capacity(&j, &state.agent_id, snapshot)?;
        let scope = crate::scopes::task_scope(&j, &state.agent_id, &id, &cwd, args)?;
        j.register(agent.clone())?;
        let envelope = j.append(
            &id,
            HistoryEvent::AgentStarted {
                agent: agent.clone(),
                execution: execution.clone(),
                task_call_id: Some(task_call_id.into()),
            },
        )?;
        state.control.emit(EngineEvent::Committed { envelope });
        let envelope = j.append(&id, HistoryEvent::AgentScope { scope })?;
        state.control.emit(EngineEvent::Committed { envelope });
    }
    let mut reservation = AgentReservation {
        control: &state.control,
        id: id.clone(),
        armed: true,
        restore_status: None,
        run: None,
    };
    state.control.emit(EngineEvent::AgentStarted {
        agent: agent.clone(),
        execution: execution.clone(),
        breadcrumb: state.control.breadcrumb(&id),
        task_call_id: Some(task_call_id.into()),
    });
    if !inherited.is_empty() {
        // Different models must replay the canonical view rather than another provider's native items.
        let mut history = inherited;
        history.retain(|event| {
            !matches!(
                event,
                HistoryEvent::PromptContext { .. }
                    | HistoryEvent::Goal { .. }
                    | HistoryEvent::GoalState { .. }
                    | HistoryEvent::SkillSuggestion { .. }
            )
        });
        for event in &mut history {
            if let HistoryEvent::Assistant { replay, .. } = event {
                *replay = None;
            }
        }
        state.control.commit(
            &id,
            HistoryEvent::HistoryReplace {
                history,
                reason: "fork parent context for child".into(),
            },
        )?;
    }
    let mut contract = crate::goal::GoalContract {
        objective: prompt.chars().take(4096).collect(),
        ..crate::goal::GoalContract::default()
    };
    contract.apply_task(args)?;
    state.control.save_contract(&id, contract)?;
    if let Some(paths) = args.get("subscribe") {
        let paths: Vec<PathBuf> =
            serde_json::from_value(paths.clone()).map_err(|e| EngineError::bad(e.to_string()))?;
        crate::subscriptions::task_subscriptions(state, &id, &paths, cancel).await?;
    }
    reservation.armed = false;
    let result = launch_child(
        state,
        ChildLaunch {
            prompt,
            agent,
            execution,
            checkpoint: None,
            store,
            idle_seconds: None,
            context_decision: None,
            input: ChildInput::Task,
            run: Some(child_run.clone()),
            epoch_link,
        },
        cancel,
    )
    .await?;
    if missing_title {
        let mut value: Value =
            serde_json::from_str(&result).map_err(|e| EngineError::bad(e.to_string()))?;
        value["warning"] = json!(
            "task.title was missing; filled from the brief's first line (at most 80 characters)"
        );
        return Ok(value.to_string());
    }
    Ok(result)
}
fn task_title(args: &Value, prompt: &str) -> Result<String, EngineError> {
    match args.get("title") {
        Some(Value::String(title)) if !title.trim().is_empty() && title.chars().count() <= 80 => {
            Ok(title.trim().into())
        }
        Some(_) => Err(EngineError::bad("task.title must contain 1–80 characters")),
        None => Ok(prompt
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("Untitled task")
            .trim()
            .chars()
            .take(80)
            .collect()),
    }
}
fn allowed_models(state: &State, policy: &[crate::ModelPolicy]) -> Vec<String> {
    let snapshot = &state.store;
    let settings = state.model_settings();
    let toggles = ModelToggles {
        disabled_models: settings.disabled_models,
        disabled_providers: settings.disabled_providers,
    };
    snapshot
        .models()
        .filter_map(|(provider, p, model, m)| {
            let id = format!("{provider}/{model}");
            (code_config::subagent_eligible(provider, model, p, m, &toggles)
                && crate::subtree::permits(policy, &id))
            .then_some(id)
        })
        .collect()
}
fn alive(agent: &AgentRecord) -> bool {
    matches!(agent.status.as_str(), "running" | "waiting" | "compacting")
        || agent.status.starts_with("queued")
}
/// Live direct children of `parent`, and live agents in the session.
fn live_agents(j: &Journal, parent: &str) -> (usize, usize) {
    let mut live = (0, 0);
    for agent in j.agents.values().filter(|a| alive(a)) {
        live.1 += 1;
        if agent.parent_id.as_deref() == Some(parent) {
            live.0 += 1;
        }
    }
    live
}
/// Children `state`'s agent may still launch under both concurrency caps.
pub(super) fn free_slots(state: &State) -> usize {
    let (children, total) = live_agents(&state.control.journal.lock().unwrap(), &state.agent_id);
    let caps = &state.store.config().subagents;
    caps.max_concurrent_children.saturating_sub(children).min(
        caps.max_total_agents
            .map_or(usize::MAX, |n| n.saturating_sub(total)),
    )
}
pub(super) fn check_capacity(
    j: &Journal,
    parent: &str,
    snapshot: &ConfigStore,
) -> Result<(), EngineError> {
    if j.finalizing
        .iter()
        .any(|ancestor| ancestor == parent || crate::agents::descendant(j, ancestor, parent))
    {
        return Err(EngineError::bad(
            "this subtree is finalizing; new launches and continuations are disabled",
        ));
    }
    if crate::subtree::remaining(j, parent) == Some(0) {
        return Err(EngineError::bad(
            "maxDescendants exhausted for this subtree; wait does not replenish the launch budget",
        ));
    }
    let (children, total) = live_agents(j, parent);
    if children >= snapshot.config().subagents.max_concurrent_children {
        return Err(EngineError::unavailable(
            "maxConcurrentChildren reached; wait for an existing child",
        ));
    }
    if snapshot
        .config()
        .subagents
        .max_total_agents
        .is_some_and(|n| total >= n)
    {
        return Err(EngineError::unavailable("maxTotalAgents reached"));
    }
    Ok(())
}
pub(super) async fn continue_child(
    state: &State,
    args: &Value,
    task_call_id: &str,
    cancel: &CancellationToken,
    remaining_depth: Option<usize>,
    // Mail has no prompt of its own. Never selected by tool arguments.
    from_mail: bool,
) -> Result<String, EngineError> {
    for key in ["agent", "model", "reasoningEffort", "cwd"] {
        if !args[key].is_null() {
            return Err(EngineError::bad(
                "continue accepts continue, prompt, background, criteria amendments, review and override",
            ));
        }
    }
    let requested_context = args["context"].as_str().unwrap_or("auto");
    if !matches!(requested_context, "auto" | "resume" | "fresh") {
        return Err(EngineError::bad(
            "continue context must be auto, resume or fresh",
        ));
    }
    let id = field(args, "continue")?;
    let prompt = field(args, "prompt")?.to_owned();
    if !from_mail {
        let is_toolless_child = state
            .control
            .journal
            .lock()
            .unwrap()
            .agents
            .get(id)
            .and_then(|a| a.model.as_deref())
            .is_some_and(|m| state.control.parse_harness_model_id(m).is_some());
        if is_toolless_child {
            let has_unsupported_contract = [
                "acceptance",
                "findings",
                "rejection",
                "nonGoals",
                "assumedScope",
            ]
            .iter()
            .any(|k| !args[k].is_null())
                || args["review"].as_bool().unwrap_or(false)
                || (!args["review"].is_null() && !args["review"].is_boolean());
            if has_unsupported_contract {
                return Err(EngineError::bad(
                    "tool-less harness subagent fallback does not support structured goal contracts or completion review; configure a native cockpit model for contract-checked subagents",
                ));
            }
        }
    }
    let store = code_config::ConfigStore::load(state.store.directories())
        .map_err(|e| EngineError::bad(e.to_string()))?;
    let mut contract = state.control.contract(id);
    let before_resolution = contract.clone();
    if !from_mail {
        contract.apply_task(args)?;
        for r in contract
            .roadblocks
            .iter_mut()
            .filter(|r| r.resolution.is_none())
        {
            let note = args["override"].as_str().unwrap_or(&prompt);
            if note.trim().is_empty() {
                return Err(EngineError::bad("roadblock pivot/override requires a note"));
            }
            r.resolution = Some(
                if args["override"].is_string() {
                    "override"
                } else {
                    "pivot"
                }
                .into(),
            );
            r.note = Some(note.into());
            r.updated = sessions::now();
            if args["override"].is_string()
                && let Some(id) = &r.criterion_id
            {
                for c in contract
                    .acceptance
                    .iter_mut()
                    .chain(&mut contract.findings)
                    .chain(&mut contract.rejection)
                    .filter(|c| &c.id == id)
                {
                    c.override_note = Some(note.into());
                    c.status = if c.status == "hit" {
                        "withdrawn"
                    } else {
                        "met"
                    }
                    .into();
                    c.evidence = note.into();
                    c.verification = "self-reported".into();
                    c.updated = sessions::now();
                }
            }
        }
    }
    contract.validate()?;
    let children_epoch = state.control.admit_child_epoch(Some(cancel))?;
    let run = AgentRun::new(
        if from_mail {
            super::MAIL_OWNER.into()
        } else {
            state.agent_id.clone()
        },
        cancel,
    );
    let epoch_link = children_epoch.link(&run.cancel);
    let mut reservation = AgentReservation {
        control: &state.control,
        id: id.into(),
        armed: false,
        restore_status: None,
        run: Some(run.clone()),
    };
    let (agent, execution, checkpoint, idle, previous_status) = {
        // Serialize all continuation flips with mail readiness and edits/unqueues.
        // This keeps the runtime snapshot current until the journal status check.
        let mut mail = state.control.queue.lock().unwrap();
        if cancel.is_cancelled() || children_epoch.is_cancelled() {
            return Err(EngineError::cancelled());
        }
        if from_mail && !mail.has_mail(id, true) {
            return Ok(String::new());
        }
        // Check runtime before journal, while queue still serializes mail admission.
        let result_published = state.control.runtime.result_published(id);
        let mut j = state.control.journal.lock().unwrap();
        let mut agent = j
            .agents
            .get(id)
            .cloned()
            .ok_or_else(|| EngineError::bad("child not found"))?;
        if agent.parent_id.as_deref() != Some(&state.agent_id) {
            return Err(EngineError::bad(
                "only the creating parent may continue a child",
            ));
        }
        if from_mail
            && (matches!(agent.status.as_str(), "running" | "waiting" | "compacting")
                || agent.status.starts_with("queued"))
        {
            return Ok(String::new());
        }
        if !(matches!(agent.status.as_str(), "done" | "failed")
            || (!from_mail && agent.status == "roadblocked"))
        {
            return Err(EngineError::bad(
                "only done, failed or roadblocked children can continue; use message to steer a running child; killed children cannot continue",
            ));
        }
        if from_mail && j.contracts.get(id).is_some_and(|c| c.roadblock().is_some()) {
            return Err(EngineError::bad(
                "child has an unresolved roadblock; its parent must continue it",
            ));
        }
        if from_mail && j.finalizing.contains(id) {
            return Err(EngineError::bad(
                "this child is finalizing; continuations are disabled",
            ));
        }
        check_capacity(&j, &state.agent_id, &state.store)?;
        // Status can become terminal just before the runner publishes its result.
        if !result_published {
            return Err(EngineError::unavailable(
                "child is still finishing; retry at the next boundary",
            ));
        }
        let mut execution = j
            .executions
            .get(id)
            .cloned()
            .ok_or_else(|| EngineError::bad("child execution metadata unavailable"))?;
        execution.launch_id = Uuid::new_v4().to_string();
        execution.spawning_context = j.contexts.get(&state.agent_id).copied();
        if args.get("title").is_some() {
            execution.title = task_title(args, &prompt)?;
        }
        if args.get("models").is_some() || args.get("maxDescendants").is_some() {
            return Err(EngineError::bad(
                "continuations retain their subtree policy and budget; set them on the original launch",
            ));
        }
        execution.remaining_depth = remaining_depth;
        if !from_mail {
            execution.task = prompt.clone();
        }
        execution.background = args["background"] == true;
        let idle = j
            .agent_updated
            .get(id)
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|ts| {
                (chrono::Utc::now() - ts.with_timezone(&chrono::Utc))
                    .num_milliseconds()
                    .max(0) as f64
                    / 1000.0
            })
            .unwrap_or(0.0);
        let scope = crate::scopes::task_scope(&j, &state.agent_id, id, &execution.cwd, args)?;
        if from_mail && agent.model.is_none() {
            return Err(EngineError::bad("child model missing"));
        }
        let previous_status = std::mem::replace(&mut agent.status, "running".into());
        reservation.restore_status = from_mail.then(|| previous_status.clone());
        reservation.armed = true;
        // Stop/finalize readers acquire journal before runtime. Publish the new
        // handle while journal hides the flip; cleanup also covers journal errors.
        state
            .control
            .runtime
            .agents
            .lock()
            .unwrap()
            .insert(id.into(), run.clone());
        j.update_agent(agent.clone())?;
        let envelope = j.append(
            id,
            HistoryEvent::AgentStarted {
                agent: agent.clone(),
                execution: execution.clone(),
                task_call_id: Some(task_call_id.into()),
            },
        )?;
        state.control.emit(EngineEvent::Committed { envelope });
        let envelope = j.append(id, HistoryEvent::AgentScope { scope })?;
        state.control.emit(EngineEvent::Committed { envelope });
        if !from_mail {
            mail.admit_parent_continuation(id);
        }
        (
            agent,
            execution,
            j.checkpoint(id).cloned(),
            idle,
            previous_status,
        )
    };
    #[cfg(test)]
    state.control.mail_pause(id, "admitted").await;
    state.control.emit(EngineEvent::AgentStarted {
        agent: agent.clone(),
        execution: execution.clone(),
        breadcrumb: state.control.breadcrumb(id),
        task_call_id: Some(task_call_id.into()),
    });
    if !from_mail {
        state.control.save_contract(id, contract.clone())?;
        state.control.record_contract_resolutions(
            &state.agent_id,
            id,
            &before_resolution,
            &contract,
        )?;
    }
    if let Some(paths) = args.get("subscribe") {
        let paths: Vec<PathBuf> =
            serde_json::from_value(paths.clone()).map_err(|e| EngineError::bad(e.to_string()))?;
        crate::subscriptions::task_subscriptions(state, id, &paths, cancel).await?;
    }
    let profile = checkpoint.as_ref().map(|p| &p.config);
    let ttl = profile.and_then(|p| p.cache_ttl_secs).unwrap_or(300);
    let minimum = profile
        .and_then(|p| p.cold_resume_min_tokens)
        .unwrap_or(20000);
    let tokens = {
        let j = state.control.journal.lock().unwrap();
        j.histories
            .get(id)
            .into_iter()
            .flatten()
            .rev()
            .find_map(|e| match e {
                HistoryEvent::Usage { usage } if usage.kind == "agent" => Some(
                    usage
                        .context_used
                        .or(usage.tokens.input_tokens)
                        .or(usage.input_estimate)
                        .unwrap_or(0)
                        .saturating_add(usage.tokens.output_tokens.unwrap_or(0)),
                ),
                _ => None,
            })
            .unwrap_or_else(|| checkpoint.as_ref().map_or(0, |p| p.request.input_estimate))
    };
    let fresh = requested_context == "fresh"
        || (requested_context == "auto" && idle > ttl as f64 && tokens > minimum);
    let reason = if requested_context != "auto" {
        format!("explicit {requested_context}")
    } else if fresh {
        format!(
            "cache likely cold (idle {idle:.0}s > {ttl}s); {tokens} input tokens > {minimum}; started a fresh context with history access"
        )
    } else {
        format!(
            "resumed context: idle {idle:.0}s, cache TTL {ttl}s, {tokens} input tokens (fresh threshold {minimum})"
        )
    };
    if fresh {
        seed_cold_context(state, id, &execution)?;
    }
    reservation.armed = false;
    launch_child(
        state,
        ChildLaunch {
            prompt,
            agent,
            execution,
            checkpoint,
            store,
            run: Some(run),
            epoch_link,
            idle_seconds: Some(idle),
            context_decision: Some((if fresh { "fresh" } else { "resume" }.into(), reason)),
            input: if from_mail {
                ChildInput::Mail(previous_status)
            } else {
                ChildInput::Task
            },
        },
        cancel,
    )
    .await
}
fn seed_cold_context(
    state: &State,
    id: &str,
    execution: &AgentExecution,
) -> Result<(), EngineError> {
    let names = state.control.tool_names(id);
    let (frozen, summary) = {
        let j = state.control.journal.lock().unwrap();
        let history = j.histories.get(id).map(Vec::as_slice).unwrap_or(&[]);
        let frozen = history
            .iter()
            .rev()
            .find(|e| matches!(e, HistoryEvent::PromptContext { .. }))
            .cloned();
        let report = history
            .iter()
            .rev()
            .find_map(|e| match e {
                HistoryEvent::Assistant {
                    text, tool_calls, ..
                } if tool_calls.is_empty() => Some(text.clone()),
                HistoryEvent::TurnError { error } => Some(format!("Error: {error}")),
                _ => None,
            })
            .unwrap_or_else(|| "No final report was recorded.".into());
        let summary = format!(
            "Cold follow-up.\nOriginal task: {}\nFinal report: {}\n{}",
            execution.original_task,
            report,
            names.rewrite(&crate::session_tools::earlier_context_footer(&j, id))
        );
        (frozen, summary)
    };
    let mut events = Vec::new();
    if let Some(mut frozen) = frozen {
        let mut retooled = None;
        if let HistoryEvent::PromptContext { context } = &mut frozen {
            let model = state.control.journal.lock().unwrap().agents[id]
                .model
                .clone();
            retooled = state.control.retool(id, model.as_deref(), context);
        }
        events.push(frozen);
        events.extend(retooled);
    }
    events.push(HistoryEvent::Compaction { summary });
    let contract = state.control.contract(id);
    events.push(HistoryEvent::Goal {
        contract: contract.clone(),
    });
    events.push(HistoryEvent::SystemReminder {
        text: format!(
            "Authoritative current criteria: {}",
            serde_json::to_string(&contract).unwrap()
        ),
    });
    events.push(HistoryEvent::SystemReminder {
        text: state.control.decision_context(id),
    });
    let envelopes = state.control.journal.lock().unwrap().rotate(id, events)?;
    for envelope in envelopes {
        state.control.emit(EngineEvent::Committed { envelope });
    }
    Ok(())
}
fn clip_toolless_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

fn format_toolless_fork_context(history: &[HistoryEvent], prompt: &str) -> String {
    const MAX_FORK_ENTRY_BYTES: usize = 3072;
    const MAX_FORK_TOTAL_BYTES: usize = 24 * 1024;
    let mut fork_lines = Vec::new();
    let mut total_bytes = 0usize;
    for ev in history.iter().rev() {
        let line = match ev {
            HistoryEvent::Compaction { summary } if !summary.trim().is_empty() => Some(format!(
                "Compacted summary: {}",
                clip_toolless_utf8(summary, MAX_FORK_ENTRY_BYTES * 2)
            )),
            HistoryEvent::User { text, .. } if !text.trim().is_empty() => Some(format!(
                "User: {}",
                clip_toolless_utf8(text, MAX_FORK_ENTRY_BYTES)
            )),
            HistoryEvent::Assistant {
                text,
                native_reason,
                ..
            } if native_reason != "notice" && !text.trim().is_empty() => Some(format!(
                "Assistant: {}",
                clip_toolless_utf8(text, MAX_FORK_ENTRY_BYTES)
            )),
            HistoryEvent::AgentReport { report, .. } if !report.trim().is_empty() => Some(format!(
                "Subagent report: {}",
                clip_toolless_utf8(report, MAX_FORK_ENTRY_BYTES)
            )),
            _ => None,
        };
        if let Some(entry) = line {
            if total_bytes + entry.len() > MAX_FORK_TOTAL_BYTES && !fork_lines.is_empty() {
                break;
            }
            total_bytes += entry.len() + 2;
            fork_lines.push(entry);
            if fork_lines.len() >= 12 {
                break;
            }
        }
    }
    fork_lines.reverse();
    if fork_lines.is_empty() {
        prompt.to_owned()
    } else {
        format!(
            "[Forked parent context]\n{}\n[End forked context]\n\n{prompt}",
            fork_lines.join("\n\n")
        )
    }
}

fn build_toolless_child_prompt(history: &[HistoryEvent]) -> String {
    const MAX_ENTRY_BYTES: usize = 3072;
    const MAX_PRIOR_BYTES: usize = 24 * 1024;
    let split = history
        .iter()
        .rposition(|e| {
            matches!(e, HistoryEvent::Compaction { .. })
                || matches!(
                    e,
                    HistoryEvent::Assistant { native_reason, .. } if native_reason != "notice"
                )
        })
        .map_or(0, |i| i + 1);
    let prior = &history[..split];
    let current = &history[split..];

    let mut current_parts = Vec::new();
    for ev in current {
        match ev {
            HistoryEvent::User { text, .. } if !text.trim().is_empty() => {
                current_parts.push(text.clone());
            }
            HistoryEvent::SystemReminder { text } if !text.trim().is_empty() => {
                current_parts.push(text.clone());
            }
            _ => {}
        }
    }
    let current_text = if current_parts.is_empty() {
        "Continue.".to_owned()
    } else {
        current_parts.join("\n\n")
    };

    if prior.is_empty() {
        return current_text;
    }

    let compaction_idx = prior
        .iter()
        .rposition(|e| matches!(e, HistoryEvent::Compaction { .. }));
    let mut compaction_section: Option<String> = None;
    let recent_start = match compaction_idx {
        Some(idx) => {
            if let HistoryEvent::Compaction { summary } = &prior[idx] {
                compaction_section = Some(format!("Compacted summary:\n{summary}"));
            }
            idx + 1
        }
        None => 0,
    };
    let mut recent = Vec::new();
    for ev in &prior[recent_start..] {
        match ev {
            HistoryEvent::User { text, .. } if !text.trim().is_empty() => {
                recent.push(format!(
                    "User: {}",
                    clip_toolless_utf8(text, MAX_ENTRY_BYTES)
                ));
            }
            HistoryEvent::Assistant {
                text,
                native_reason,
                ..
            } if native_reason != "notice" && !text.trim().is_empty() => {
                recent.push(format!(
                    "Assistant: {}",
                    clip_toolless_utf8(text, MAX_ENTRY_BYTES)
                ));
            }
            HistoryEvent::SystemReminder { text } if !text.trim().is_empty() => {
                recent.push(clip_toolless_utf8(text, MAX_ENTRY_BYTES));
            }
            _ => {}
        }
    }
    let mut kept = Vec::new();
    let mut total = 0usize;
    for entry in recent.into_iter().rev() {
        if total + entry.len() > MAX_PRIOR_BYTES && !kept.is_empty() {
            break;
        }
        total += entry.len() + 2;
        kept.push(entry);
    }
    kept.reverse();
    if let Some(summary) = compaction_section {
        kept.insert(0, summary);
    }
    if kept.is_empty() {
        current_text
    } else {
        format!(
            "[Prior subagent history]\n{}\n[End prior history]\n\n{current_text}",
            kept.join("\n\n")
        )
    }
}

enum ChildInput {
    Task,
    Mail(String),
}
struct ChildLaunch {
    run: Option<Arc<AgentRun>>,
    epoch_link: Option<crate::EpochLinkGuard>,
    context_decision: Option<(String, String)>,
    input: ChildInput,
    prompt: String,
    agent: AgentRecord,
    execution: AgentExecution,
    checkpoint: Option<model::ChildRequest>,
    store: ConfigStore,
    idle_seconds: Option<f64>,
}
async fn launch_child(
    state: &State,
    launch: ChildLaunch,
    cancel: &CancellationToken,
) -> Result<String, EngineError> {
    let ChildLaunch {
        run: reserved_run,
        epoch_link,
        input,
        prompt,
        agent,
        execution,
        checkpoint,
        store,
        idle_seconds,
        context_decision,
    } = launch;
    let effort = execution.reasoning_effort.clone();
    let id = agent.agent_id.clone();
    let mut reservation = AgentReservation {
        control: &state.control,
        id: id.clone(),
        armed: true,
        run: reserved_run.clone(),
        restore_status: match &input {
            ChildInput::Mail(status) => Some(status.clone()),
            ChildInput::Task => None,
        },
    };
    let model_id = agent
        .model
        .clone()
        .ok_or_else(|| EngineError::bad("child model missing"))?;
    let cwd = execution.cwd.clone();
    let remaining = execution.remaining_depth;
    let background = execution.background;
    let mail = matches!(input, ChildInput::Mail(_));
    if !mail {
        state.tools.launched_child(&id);
    }
    let child = reserved_run.unwrap_or_else(|| {
        AgentRun::new(
            if mail {
                super::MAIL_OWNER.into()
            } else {
                state.agent_id.clone()
            },
            cancel,
        )
    });
    let token = child.cancel.clone();
    let barrier = child.barrier.clone();
    let control = state.control.clone();
    let fresh = context_decision
        .as_ref()
        .is_some_and(|(mode, _)| mode == "fresh");
    let shed = control.journal.lock().unwrap().shed_since_request(&id);
    let anchor = control
        .journal
        .lock()
        .unwrap()
        .histories
        .get(&id)
        .filter(|_| !shed)
        .and_then(|history| {
            history.iter().rev().find_map(|event| {
                if let HistoryEvent::Usage { usage } = event {
                    (usage.kind == "agent" && !usage.partial)
                        .then(|| usage.tokens.input_tokens.zip(usage.input_estimate))
                        .flatten()
                } else {
                    None
                }
            })
        });
    control.watch_reviewer_guidance(&cwd)?;
    let mut child_state = State {
        store,
        tools: state
            .tools
            .fork_for_agent(id.clone(), control.breadcrumb(&id), cwd.clone()),
        gate: state.gate.clone(),
        config: state.config.clone(),
        control: control.clone(),
        cwd,
        anchor: if fresh { None } else { anchor },
        agent_id: id.clone(),
        remaining_depth: remaining,
        model_override: Some(model_id),
        effort_override: effort,
        compact_request: Arc::new(Mutex::new(None)),
        job_id: None,
        script_depth: 0,
        parent_call_id: None,
        warned_context: checkpoint.as_ref().is_some_and(|p| p.warned_context),
        compacted_estimate: if fresh {
            None
        } else {
            checkpoint.as_ref().and_then(|p| p.compacted_estimate)
        },
        child_profile: checkpoint,
        continuing: idle_seconds.is_some() && !fresh,
        guidance_turn: control.guidance_turn(&id),
        guidance_notices: Arc::default(),
        context_state: context::BoundaryState::default(),
        active_model: None,
        model_cache: Arc::default(),
        heartbeat_epoch: control.heartbeat_epoch(),
    };
    // Route harness-backed tool-less native subagent fallback (both initial
    // starts and follow-up continuations / mail wakeups) through the same tracked
    // child lifecycle without invoking native `build_model`.
    if let Some((harness_name, harness_model)) = child_state
        .model_override
        .as_deref()
        .and_then(|m| state.control.parse_harness_model_id(m))
    {
        let full_id = code_config::harness_model_id(&harness_name, &harness_model);
        state.control.validate_harness_model_selection(&full_id)?;
        if token.is_cancelled() {
            return Err(EngineError::cancelled());
        }
        let job = if background && !mail {
            Some(state.control.start_job(
                &state.agent_id,
                "task",
                prompt.clone(),
                Some(id.clone()),
                token.clone(),
                barrier.clone(),
            )?)
        } else {
            None
        };
        let finished = CancellationToken::new();
        if !mail {
            state.tools.launched_run(finished.clone());
        }
        state
            .control
            .runtime
            .agents
            .lock()
            .unwrap()
            .entry(id.clone())
            .or_insert_with(|| child.clone());
        let job_id = job.as_ref().map(|j| j.id.clone());
        child_state.job_id = job_id.clone();
        control
            .journal
            .lock()
            .unwrap()
            .activities
            .insert(id.clone(), (Uuid::new_v4().to_string(), None));

        let result_context = context_decision.clone();
        let run_handle = child.clone();
        let run_id = id.clone();
        let role_label = format!("native subagent '{}'", agent.agent);
        let stable_prompt = agent.stable_prompt.clone();
        let task = tokio::spawn(async move {
            let _epoch_link = epoch_link;
            let delivery = if mail {
                child_state.deliver_mail(&token)
            } else {
                Ok(true)
            };
            if let ChildInput::Mail(previous_status) = &input
                && !matches!(delivery, Ok(true))
                && !token.is_cancelled()
            {
                // Empty input and failed delivery preserve the previous report; a
                // delivery failure is permanent until an explicit user action.
                if let Err(error) = &delivery {
                    control.refuse_mail(&run_id, error);
                }
                let status = control
                    .finish_agent_status(&run_id, previous_status, &token)
                    .unwrap_or_else(|_| previous_status.clone());
                if status != "killed" {
                    control.journal.lock().unwrap().activities.remove(&run_id);
                    *run_handle.result.lock().unwrap() =
                        Some(Ok(json!({"agentId": run_id, "status": status})));
                    finished.cancel();
                    control.resume_for_mail(None);
                    run_handle.done.notify_waiters();
                    control.changed.notify_waiters();
                    return;
                }
            }
            let mut result: Result<String, EngineError> = match delivery {
                Ok(_) if token.is_cancelled() => Err(EngineError::cancelled()),
                Ok(_) => Ok(String::new()),
                Err(e) => Err(e),
            };
            if result.is_ok() && !mail && !prompt.trim().is_empty() {
                result = control
                    .commit(
                        &run_id,
                        HistoryEvent::User {
                            text: prompt.clone(),
                            attachments: vec![],
                        },
                    )
                    .map(|_| String::new());
            }
            if result.is_ok() {
                result = if mail {
                    child_state.drain_mailbox().map(|()| String::new())
                } else {
                    child_state
                        .deliver_queue(true)
                        .and_then(|_| child_state.drain_mailbox())
                        .map(|()| String::new())
                };
            }
            let mut final_reply = String::new();
            while result.is_ok() && !token.is_cancelled() {
                let turn_prompt = build_toolless_child_prompt(&child_state.history());
                match control
                    .run_toolless_harness_prompt(
                        &harness_name,
                        &harness_model,
                        &role_label,
                        &stable_prompt,
                        &turn_prompt,
                        &token,
                    )
                    .await
                {
                    Ok(reply) => {
                        final_reply = reply.clone();
                        if let Err(e) = control.commit(
                            &run_id,
                            HistoryEvent::Assistant {
                                text: reply,
                                reasoning: vec![],
                                tool_calls: vec![],
                                replay: None,
                                status: CompletionStatus::EndTurn,
                                native_reason: "end_turn".into(),
                            },
                        ) {
                            result = Err(e);
                            break;
                        }
                        // Consume any follow-up queue or mailbox messages that arrived
                        // while the auxiliary run was executing; propagate commit/drain errors.
                        if let Err(e) = child_state
                            .deliver_queue(true)
                            .and_then(|_| child_state.drain_mailbox())
                        {
                            result = Err(e);
                            break;
                        }
                        let has_more = {
                            let h = child_state.history();
                            let last_asst = h
                                .iter()
                                .rposition(|e| matches!(e, HistoryEvent::Assistant { .. }))
                                .map_or(0, |i| i + 1);
                            h[last_asst..].iter().any(|e| {
                                matches!(
                                    e,
                                    HistoryEvent::User { .. } | HistoryEvent::SystemReminder { .. }
                                )
                            })
                        };
                        if !has_more {
                            break;
                        }
                    }
                    Err(e) => {
                        result = Err(e);
                        break;
                    }
                }
            }
            if result.is_ok() && !token.is_cancelled() && final_reply.trim().is_empty() {
                result = Err(EngineError::bad("Child returned an empty final report"));
            }
            let status = if token.is_cancelled() {
                "killed"
            } else if result.is_ok() {
                "done"
            } else {
                "failed"
            };
            let status = control
                .finish_agent_status(&run_id, status, &token)
                .unwrap_or_else(|_| status.into());
            let report = match &result {
                Ok(_) => final_reply,
                Err(e) => {
                    let _ = control.commit(&run_id, HistoryEvent::TurnError { error: e.clone() });
                    format!("Error: {e}")
                }
            };
            let transcript = String::new();
            let _ = control.commit(
                &run_id,
                HistoryEvent::AgentReport {
                    report: report.clone(),
                    transcript: transcript.clone(),
                },
            );
            control.journal.lock().unwrap().activities.remove(&run_id);
            control.emit(EngineEvent::AgentFinished {
                agent_id: run_id.clone(),
                status: status.clone(),
                report: report.clone(),
                transcript: transcript.clone(),
                breadcrumb: control.breadcrumb(&run_id),
            });
            if let Some(job) = job {
                let _ = job.append(report.as_bytes());
                let _ =
                    control.finish_job(&job.id, &status, report.clone(), Some(transcript.clone()));
            }
            let detached = {
                let mut res = run_handle.result.lock().unwrap();
                *res = Some(Ok(json!({
                    "agentId": run_id,
                    "status": status,
                    "report": report,
                    "transcript": transcript,
                    "idleSeconds": idle_seconds,
                    "context": result_context.as_ref().map(|c| &c.0),
                    "contextReason": result_context.as_ref().map(|c| &c.1),
                })));
                finished.cancel();
                run_handle.detached_for_question.load(Ordering::Acquire)
            };
            if !matches!(status.as_str(), "done" | "failed") {
                control.fallback_pending_user_queue_deliveries(&run_id);
            }
            control.resume_for_mail(None);
            if detached {
                let _ = control.message(
                    &run_id,
                    &run_handle.parent,
                    format!("Child {run_id} {status}: {report}"),
                );
            }
            run_handle.done.notify_waiters();
            control.changed.notify_waiters();
        });
        *child.task.lock().await = Some(task);
        child.done.notify_waiters();
        reservation.armed = false;
        if mail {
            return Ok(String::new());
        }
        if let Some(job_id) = job_id {
            return Ok(json!({
                "agentId": id,
                "jobId": job_id,
                "status": "running",
                "idleSeconds": idle_seconds,
                "context": context_decision.as_ref().map(|c| &c.0),
                "contextReason": context_decision.as_ref().map(|c| &c.1),
            })
            .to_string());
        }
        state.tools.wait_child(true);
        if !state.tools.in_background() {
            state.control.settle_wait_status(&state.agent_id)?;
        }
        let result = child
            .wait_foreground(&state.control, &id, cancel, || {
                state.tools.yield_to_question()
            })
            .await;
        state.tools.wait_child(false);
        if !state.tools.in_background() {
            state.control.settle_wait_status(&state.agent_id)?;
        }
        return result.map(|v| v.to_string());
    }
    // Finish fallible setup before publishing a job or an unfinished runtime child.
    let target = scheduler::Target::model(&child_state.model()?);
    let job = if background && !mail {
        Some(state.control.start_job(
            &state.agent_id,
            "task",
            prompt.clone(),
            Some(id.clone()),
            token.clone(),
            barrier.clone(),
        )?)
    } else {
        None
    };
    let finished = CancellationToken::new();
    if !mail {
        state.tools.launched_run(finished.clone());
    }
    // New children are registered here; continuations already published this handle.
    state
        .control
        .runtime
        .agents
        .lock()
        .unwrap()
        .entry(id.clone())
        .or_insert_with(|| child.clone());
    let job_id = job.as_ref().map(|j| j.id.clone());
    child_state.job_id = job_id.clone();
    let turn = Uuid::new_v4().to_string();
    control
        .journal
        .lock()
        .unwrap()
        .activities
        .insert(id.clone(), (turn, None));
    let result_context = context_decision.clone();
    let run_handle = child.clone();
    let run_id = id.clone();
    // User mail owns this run independently of the creating agent. In particular,
    // it must not yield an ancestor's slot or report an ancestor as waiting.
    let scheduler_parent = (!mail).then_some(state.agent_id.as_str());
    let slot = control
        .scheduler
        .register(id.clone(), id.clone(), target, scheduler_parent);
    let task = tokio::spawn(async move {
        let _epoch_link = epoch_link;
        let skills_guard = crate::skill_commands::RunGuard::new(control.clone(), run_id.clone());
        let (tx, mut rx) = mpsc::unbounded_channel();
        let relay_control = control.clone();
        let relay_id = run_id.clone();
        let relay = tokio::spawn(async move {
            while let Some(event) = rx.recv().await {
                relay_control.emit_for(&relay_id, event);
            }
        });
        #[cfg(test)]
        if mail {
            control.mail_pause(&run_id, "started").await;
        }
        let delivery = if mail {
            child_state.deliver_mail(&token)
        } else {
            Ok(true)
        };
        #[cfg(test)]
        if mail {
            control.mail_pause(&run_id, "delivered").await;
        }
        if let ChildInput::Mail(previous_status) = &input
            && !matches!(delivery, Ok(true))
            && !token.is_cancelled()
        {
            // Empty input and failed delivery preserve the previous report. A
            // delivery failure is permanent until an explicit user action.
            if let Err(error) = &delivery {
                #[cfg(test)]
                control.mail_pause(&run_id, "delivery-failed").await;
                control.refuse_mail(&run_id, error);
            }
            #[cfg(test)]
            control.mail_pause(&run_id, "terminal").await;
            let status = control
                .finish_agent_status(&run_id, previous_status, &token)
                .unwrap_or_else(|_| previous_status.clone());
            if status != "killed" {
                control.journal.lock().unwrap().activities.remove(&run_id);
                drop(tx);
                let _ = relay.await;
                drop(slot);
                drop(skills_guard);
                *run_handle.result.lock().unwrap() =
                    Some(Ok(json!({"agentId":run_id,"status":status})));
                finished.cancel();
                #[cfg(test)]
                control.mail_pause(&run_id, "published").await;
                control.resume_for_mail(None);
                run_handle.done.notify_waiters();
                control.changed.notify_waiters();
                return;
            }
        }
        let input = match input {
            ChildInput::Task => Some((prompt, vec![])),
            ChildInput::Mail(_) => None,
        };
        let contract = control.contract(&run_id);
        if contract.criteria().next().is_some() || contract.roadblock().is_some() {
            let _ = control.commit(
                &run_id,
                HistoryEvent::SystemReminder {
                    text: format!(
                        "Use criteria only for multi-step work or work needing proof. If your parent passed no criteria, do this task and answer without creating criteria. Passed criteria are parent-owned; update and meet them with evidence. Only long-running children need partial reports. Your contract: {}",
                        serde_json::to_string(&contract).unwrap()
                    ),
                },
            );
        }
        let mut result = match delivery {
            Ok(_) if token.is_cancelled() => Err(EngineError::cancelled()),
            Ok(_) => run(&mut child_state, input, &tx, &token, barrier.clone()).await,
            Err(error) => Err(error),
        };
        // Finish startup cleanup before publishing a result that can launch another run.
        drop(skills_guard);
        if result.is_ok()
            && !control.is_finalizing(&run_id)
            && control.contract(&run_id).review
            && control.contract(&run_id).has_completion_criteria()
            && control.contract(&run_id).roadblock().is_none()
            && !token.is_cancelled()
        {
            let policy = child_state.store.config().goal.clone();
            for round in 0..policy.max_review_rounds {
                match crate::goal_review::panel(&child_state, &token, barrier.clone()).await {
                    Ok((gaps, _)) if gaps.is_empty() => break,
                    Ok((gaps, next)) => {
                        if round + 1 >= policy.max_review_rounds {
                            let mut c = control.contract(&run_id);
                            c.roadblocks.push(crate::goal::Roadblock {
                                id: Uuid::new_v4().to_string(),
                                criterion_id: None,
                                reason: format!("Child review cap reached: {}", gaps.join("; "))
                                    .chars()
                                    .take(4096)
                                    .collect(),
                                options: vec![],
                                resolution: None,
                                note: None,
                                created: sessions::now(),
                                updated: sessions::now(),
                            });
                            if let Err(error) = control.save_contract(&run_id, c) {
                                result = Err(error);
                            }
                            break;
                        }
                        let _ = control.commit(
                            &run_id,
                            HistoryEvent::SystemReminder {
                                text: format!(
                                    "Goal review found gaps: {}. Next step: {}",
                                    serde_json::json!(gaps),
                                    next.unwrap_or_default()
                                ),
                            },
                        );
                        result = run(&mut child_state, None, &tx, &token, barrier.clone()).await;
                        if result.is_err() || control.contract(&run_id).roadblock().is_some() {
                            break;
                        }
                    }
                    Err(e) => {
                        result = Err(e);
                        break;
                    }
                }
            }
        }
        if !token.is_cancelled()
            && control.is_finalizing(&run_id)
            && !result.as_ref().is_ok_and(|reason| reason == "finalized")
        {
            result = run(&mut child_state, None, &tx, &token, barrier.clone()).await;
        }
        let final_text = child_state
            .history()
            .iter()
            .rev()
            .find_map(|e| match e {
                HistoryEvent::Assistant {
                    text, tool_calls, ..
                } => Some(if tool_calls.is_empty() {
                    text.clone()
                } else {
                    String::new()
                }),
                _ => None,
            })
            .unwrap_or_default();
        if result.is_ok()
            && final_text.trim().is_empty()
            && !control.is_finalizing(&run_id)
            && !token.is_cancelled()
            && control.contract(&run_id).roadblock().is_none()
        {
            result = Err(EngineError::bad(
                "Child returned an empty final report after one reminder",
            ));
        }
        if let Err(error) = &result {
            control.emit_for(
                &run_id,
                EngineEvent::Error {
                    error: error.clone(),
                },
            );
        }
        control.finish_owned(&run_id).await;
        drop(tx);
        let _ = relay.await;
        let status = if token.is_cancelled() {
            "killed"
        } else if control.contract(&run_id).roadblock().is_some() {
            "roadblocked"
        } else if result.is_ok() {
            "done"
        } else {
            "failed"
        };
        #[cfg(test)]
        control.mail_pause(&run_id, "terminal").await;
        let status = control
            .finish_agent_status(&run_id, status, &token)
            .unwrap_or_else(|_| status.into());
        let mut report = match &result {
            Err(e) => format!("Error: {e}"),
            Ok(_) => final_text,
        };
        if status != "done" || report.trim().is_empty() {
            report.push_str(&format!(
                "\n\nPartial progress (from the child's durable journal):\n{}",
                crate::progress::facts(&control, &run_id)
            ));
        }
        report.push_str(&control.contract(&run_id).report());
        report.push_str(&control.flat_question_report(&run_id));
        let transcript = control
            .journal
            .lock()
            .unwrap()
            .dir
            .join("agents")
            .join(&run_id)
            .join("contexts")
            .to_string_lossy()
            .into_owned();
        let _ = control.commit(
            &run_id,
            HistoryEvent::AgentReport {
                report: report.clone(),
                transcript: transcript.clone(),
            },
        );
        if control.is_finalizing(&run_id) {
            let _ = control.commit(&run_id, HistoryEvent::AgentFinalized);
        }
        control.journal.lock().unwrap().activities.remove(&run_id);
        control.emit(EngineEvent::AgentFinished {
            agent_id: run_id.clone(),
            status: status.clone(),
            report: report.clone(),
            transcript: transcript.clone(),
            breadcrumb: control.breadcrumb(&run_id),
        });
        if let Some(job) = job {
            let _ = job.append(report.as_bytes());
            let _ = control.finish_job(&job.id, &status, report.clone(), Some(transcript.clone()));
        }
        #[cfg(test)]
        control.mail_finish_pause(&run_id).await;
        drop(slot);
        let detached = {
            let mut result = run_handle.result.lock().unwrap();
            *result = Some(Ok(
                json!({"agentId":run_id,"status":status,"report":report,"transcript":transcript,"idleSeconds":idle_seconds,"context":result_context.as_ref().map(|c| &c.0),"contextReason":result_context.as_ref().map(|c| &c.1)}),
            ));
            // Before the call can return: a batch must not see its slot as kept.
            finished.cancel();
            run_handle.detached_for_question.load(Ordering::Acquire)
        };
        #[cfg(test)]
        control.mail_pause(&run_id, "published").await;
        if !matches!(status.as_str(), "done" | "failed") {
            control.fallback_pending_user_queue_deliveries(&run_id);
        }
        control.resume_for_mail(None);
        if detached {
            let _ = control.message(
                &run_id,
                &run_handle.parent,
                format!("Child {run_id} {status}: {report}\nTranscript: {transcript}"),
            );
        }
        run_handle.done.notify_waiters();
        control.changed.notify_waiters();
    });
    *child.task.lock().await = Some(task);
    child.done.notify_waiters();
    reservation.armed = false;
    if mail {
        return Ok(String::new());
    }
    if let Some(job_id) = job_id {
        return Ok(
            json!({"agentId":id,"jobId":job_id,"status":"running","idleSeconds":idle_seconds,"context":context_decision.as_ref().map(|c| &c.0),"contextReason":context_decision.as_ref().map(|c| &c.1)})
                .to_string(),
        );
    }
    state.tools.wait_child(true);
    if !state.tools.in_background() {
        state.control.settle_wait_status(&state.agent_id)?;
    }
    let result = child
        .wait_foreground(&state.control, &id, cancel, || {
            state.tools.yield_to_question()
        })
        .await;
    state.tools.wait_child(false);
    if !state.tools.in_background() {
        state.control.settle_wait_status(&state.agent_id)?;
    }
    result.map(|v| v.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn failed_child_preparation_publishes_no_pending_run_or_job() {
        for bad_guidance in [false, true] {
            for background in [false, true] {
                let (temp, store) = crate::test_support::store(json!({}));
                let session =
                    Session::create(store.clone(), temp.path().to_owned(), Default::default())
                        .unwrap();
                let cwd = temp.path().join("child");
                std::fs::create_dir(&cwd).unwrap();
                if bad_guidance {
                    std::fs::create_dir_all(cwd.join(".cockpit-code/reviewer-guidance.md"))
                        .unwrap();
                }
                let mut agent = session.control.journal.lock().unwrap().agents["root"].clone();
                agent.agent_id = "build-child".into();
                agent.parent_id = Some("root".into());
                agent.model = Some("missing/model".into());
                agent.status = "running".into();
                session
                    .control
                    .journal
                    .lock()
                    .unwrap()
                    .register(agent.clone())
                    .unwrap();
                let execution: AgentExecution = serde_json::from_value(json!({
                    "launchId":"launch-1", "agentId":agent.agent_id, "cwd":cwd,
                    "title":"", "modelPolicy":[],
                    "remainingDepth":null, "originalTask":"task", "task":"task", "background":background
                })).unwrap();
                let result = launch_child(
                    &*session.state.lock().await,
                    ChildLaunch {
                        input: ChildInput::Task,
                        run: None,
                        epoch_link: None,
                        prompt: "task".into(),
                        agent,
                        execution,
                        checkpoint: None,
                        store,
                        idle_seconds: None,
                        context_decision: None,
                    },
                    &CancellationToken::new(),
                )
                .await;
                assert!(result.is_err());
                assert!(!session.control.runtime.has_unfinished());
                assert!(!session.control.runtime.children_pending("root"));
                assert!(session.control.runtime.agents.lock().unwrap().is_empty());
                assert!(session.control.runtime.jobs.lock().unwrap().is_empty());
                {
                    let journal = session.control.journal.lock().unwrap();
                    assert_eq!(journal.agents["build-child"].status, "failed");
                    assert!(journal.jobs.is_empty());
                }
                tokio::time::timeout(Duration::from_secs(5), session.shutdown())
                    .await
                    .unwrap()
                    .unwrap();
            }
        }
    }
}
