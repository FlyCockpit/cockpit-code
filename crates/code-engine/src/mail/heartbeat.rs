//! Periodic and one-shot agent heartbeats (`heartbeat` tool), scheduler,
//! privacy-safe status summaries, and TUI/relay management APIs.
use crate::{
    Control, Session,
    schema::*,
    session_tools, sessions,
    tools::{CommitBarrier, ToolDefinition},
};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use serde_json::{Value, json};
use std::{collections::BTreeSet, path::PathBuf, sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub(crate) const MIN_INTERVAL_SECS: u64 = 300;
pub(crate) const MAX_INTERVAL_SECS: u64 = 86_400;
pub(crate) const MAX_DURATION_SECS: u64 = 7 * 86_400;
pub(crate) const MAX_COUNT: u64 = 1_000;
pub(crate) const MAX_ACTIVE_PER_AGENT: usize = 4;
pub(crate) const MAX_ACTIVE_PER_SESSION: usize = 16;
pub(crate) const MAX_LABEL_BYTES: usize = 256;
const MAX_SUMMARY_ITEMS: usize = 10;
/// Wake-latency grace so a valid scheduled fire at `next_fire_at == expires_at`
/// (including `maxDurationSecs == intervalSecs` or exact multiples) still fires cleanly.
const BOUNDARY_FIRE_GRACE_SECS: i64 = 30;

pub(crate) fn definition() -> ToolDefinition {
    ToolDefinition {
        name: "heartbeat".into(),
        description: "Schedule a recurring or one-shot check-in for yourself (allowed in every mode). Each check-in arrives as a new turn with a short status summary (waiting/answered user queue items, running/finished jobs, changed files). action='set' requires intervalSecs (integer >= 300, 5-minute floor, <= 86400) and maxDurationSecs (bounded integer >= intervalSecs, <= 604800), with optional count (>= 1; count=1 is a one-shot check-in) and label. action='list' lists active (or all) heartbeats owned by you or your descendants. action='stop' stops one by id. Heartbeats end automatically when count is reached, maxDurationSecs elapses, the goal finishes/clears, or the session ends.".into(),
        schema: json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["set", "list", "stop"]
                },
                "id": {
                    "type": "string",
                    "description": "Heartbeat id (required for stop)"
                },
                "status": {
                    "type": "string",
                    "enum": ["active", "all"],
                    "description": "Filter for list; defaults to active"
                },
                "intervalSecs": {
                    "type": "integer",
                    "minimum": MIN_INTERVAL_SECS,
                    "maximum": MAX_INTERVAL_SECS,
                    "description": "Check-in interval in seconds (minimum 300 / 5 minutes, maximum 86400 / 24 hours; required for set)"
                },
                "maxDurationSecs": {
                    "type": "integer",
                    "minimum": MIN_INTERVAL_SECS,
                    "maximum": MAX_DURATION_SECS,
                    "description": "Bounded maximum lifetime in seconds (>= intervalSecs, <= 604800 / 7 days; required for set)"
                },
                "count": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": MAX_COUNT,
                    "description": "Optional maximum number of check-ins (count=1 for a one-shot check-in)"
                },
                "label": {
                    "type": "string",
                    "description": "Optional short label describing what to check (<= 256 bytes)"
                }
            },
            "required": ["action"],
            "additionalProperties": false
        }),
    }
}

fn can_manage(j: &sessions::Journal, caller: &str, owner: &str) -> bool {
    caller == owner || crate::agents::descendant(j, caller, owner)
}

fn format_ts(ts: DateTime<Utc>) -> String {
    ts.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn parse_ts(s: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

fn sanitize_line(s: &str, max_bytes: usize) -> String {
    let cleaned: String = s
        .chars()
        .filter_map(|c| match c {
            '\n' | '\r' | '\t' => Some(' '),
            c if c.is_control() => None,
            c => Some(c),
        })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.len() <= max_bytes {
        trimmed.to_owned()
    } else {
        let mut end = max_bytes;
        while end > 0 && !trimmed.is_char_boundary(end) {
            end -= 1;
        }
        trimmed[..end].to_owned()
    }
}

fn heartbeat_summary(hb: &HeartbeatRecord) -> Value {
    json!({
        "heartbeatId": hb.id,
        "agentId": hb.agent_id,
        "breadcrumb": hb.breadcrumb,
        "label": hb.label,
        "intervalSecs": hb.interval_secs,
        "maxDurationSecs": hb.max_duration_secs,
        "count": hb.max_count,
        "firedCount": hb.fired_count,
        "remainingCount": hb.max_count.map(|m| m.saturating_sub(hb.fired_count)),
        "status": hb.status,
        "createdAt": hb.created_at,
        "nextFireAt": hb.next_fire_at,
        "expiresAt": hb.expires_at,
        "updatedAt": hb.updated_at,
        "endReason": hb.end_reason,
    })
}

pub(crate) fn execute(
    control: &Arc<Control>,
    agent_id: &str,
    heartbeat_epoch: u64,
    args: &Value,
    cancel: &CancellationToken,
    barrier: &CommitBarrier,
) -> Result<String, EngineError> {
    let action = args["action"]
        .as_str()
        .ok_or_else(|| EngineError::bad("heartbeat requires action: set, list, or stop"))?;
    match action {
        "set" => execute_set(control, agent_id, heartbeat_epoch, args, cancel, barrier),
        "list" => execute_list(control, agent_id, args),
        "stop" => execute_stop(control, agent_id, args, cancel, barrier),
        other => Err(EngineError::bad(format!(
            "unknown heartbeat action: {other} (expected set, list, or stop)"
        ))),
    }
}

fn execute_set(
    control: &Arc<Control>,
    agent_id: &str,
    heartbeat_epoch: u64,
    args: &Value,
    cancel: &CancellationToken,
    barrier: &CommitBarrier,
) -> Result<String, EngineError> {
    if cancel.is_cancelled() || control.health_cancel.is_cancelled() {
        return Err(EngineError::bad("turn was cancelled"));
    }
    let interval_secs = args["intervalSecs"]
        .as_u64()
        .filter(|n| (MIN_INTERVAL_SECS..=MAX_INTERVAL_SECS).contains(n))
        .ok_or_else(|| {
            EngineError::bad(format!(
                "intervalSecs is required and must be an integer between {MIN_INTERVAL_SECS} (5 minutes) and {MAX_INTERVAL_SECS} (24 hours)"
            ))
        })?;
    let max_duration_secs = args["maxDurationSecs"]
        .as_u64()
        .filter(|n| *n >= interval_secs && *n <= MAX_DURATION_SECS)
        .ok_or_else(|| {
            EngineError::bad(format!(
                "maxDurationSecs is required and must be an integer >= intervalSecs ({interval_secs}) and <= {MAX_DURATION_SECS} (7 days)"
            ))
        })?;
    let max_count = match args.get("count") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let n = v
                .as_u64()
                .filter(|n| (1..=MAX_COUNT).contains(n))
                .ok_or_else(|| {
                    EngineError::bad(format!(
                        "count must be an integer between 1 and {MAX_COUNT}"
                    ))
                })?;
            Some(n)
        }
    };
    let label = match args.get("label") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            if s.len() > MAX_LABEL_BYTES {
                return Err(EngineError::bad(format!(
                    "label must be at most {MAX_LABEL_BYTES} bytes"
                )));
            }
            let cleaned = sanitize_line(s, MAX_LABEL_BYTES);
            (!cleaned.is_empty()).then_some(cleaned)
        }
        Some(_) => return Err(EngineError::bad("label must be a string")),
    };

    let now = Utc::now();
    let now_str = format_ts(now);
    let expires_at = format_ts(now + ChronoDuration::seconds(max_duration_secs as i64));
    let next_fire_at = format_ts(now + ChronoDuration::seconds(interval_secs as i64));

    let committed = barrier
        .commit(|| -> anyhow::Result<(EventEnvelope, HeartbeatRecord, usize)> {
            if cancel.is_cancelled() || control.health_cancel.is_cancelled() {
                anyhow::bail!("turn was cancelled");
            }
            let mut j = control.journal.lock().unwrap();
            if j.read_only || j.is_closed() {
                anyhow::bail!("session is closed or read-only");
            }
            if heartbeat_epoch != j.goal_generation() {
                anyhow::bail!("goal finished; cannot schedule new heartbeats");
            }
            if agent_id != "root" && j.finalizing.contains(agent_id) {
                anyhow::bail!("agent is finalizing and cannot schedule new heartbeats");
            }
            if j.active_heartbeat_count_for(agent_id) >= MAX_ACTIVE_PER_AGENT {
                anyhow::bail!(
                    "agent already has the maximum of {MAX_ACTIVE_PER_AGENT} active heartbeats; stop one first"
                );
            }
            if j.active_heartbeat_count() >= MAX_ACTIVE_PER_SESSION {
                anyhow::bail!(
                    "session already has the maximum of {MAX_ACTIVE_PER_SESSION} active heartbeats; stop one first"
                );
            }
            let hb = HeartbeatRecord {
                id: format!("hb-{}", Uuid::new_v4()),
                agent_id: agent_id.to_owned(),
                breadcrumb: session_tools::breadcrumb(&j.agents, agent_id),
                label,
                interval_secs,
                max_duration_secs,
                max_count,
                fired_count: 0,
                status: HeartbeatStatus::Active,
                created_at: now_str.clone(),
                expires_at,
                next_fire_at,
                last_check_at: now_str.clone(),
                updated_at: now_str,
                end_reason: None,
            };
            let agent = if j.agents.contains_key(&hb.agent_id) {
                hb.agent_id.clone()
            } else {
                "root".into()
            };
            let envelope = j
                .append(
                    &agent,
                    HistoryEvent::HeartbeatUpserted {
                        heartbeat: Box::new(hb.clone()),
                    },
                )
                .map_err(|e| anyhow::anyhow!(e.message))?;
            let active = j.active_heartbeat_count();
            Ok((envelope, hb, active))
        })
        .map_err(|e| EngineError::bad(e.to_string()))?;

    let (envelope, hb, active_count) = committed;
    control.emit(EngineEvent::Committed { envelope });
    control.emit(EngineEvent::HeartbeatChanged {
        heartbeat: Box::new(hb.clone()),
        active_count,
    });
    control.heartbeat_notify.notify_waiters();
    control.changed.notify_waiters();
    Ok(heartbeat_summary(&hb).to_string())
}

fn execute_list(
    control: &Arc<Control>,
    agent_id: &str,
    args: &Value,
) -> Result<String, EngineError> {
    let filter = match args.get("status") {
        None | Some(Value::Null) => "active",
        Some(Value::String(s)) if matches!(s.as_str(), "active" | "all") => s.as_str(),
        _ => return Err(EngineError::bad("status must be 'active' or 'all'")),
    };
    let j = control.journal.lock().unwrap();
    let items: Vec<Value> = j
        .heartbeats()
        .into_iter()
        .filter(|hb| can_manage(&j, agent_id, &hb.agent_id))
        .filter(|hb| filter == "all" || j.heartbeat_is_live(&hb.id))
        .map(|hb| heartbeat_summary(&j.effective_heartbeat(&hb)))
        .collect();
    Ok(json!({ "heartbeats": items }).to_string())
}

fn execute_stop(
    control: &Arc<Control>,
    agent_id: &str,
    args: &Value,
    cancel: &CancellationToken,
    barrier: &CommitBarrier,
) -> Result<String, EngineError> {
    if cancel.is_cancelled() || control.health_cancel.is_cancelled() {
        return Err(EngineError::bad("turn was cancelled"));
    }
    let id = args["id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| EngineError::bad("heartbeat stop requires a non-empty id"))?;
    let (envelope_opt, hb, active, already_ended) = barrier
        .commit(
            || -> anyhow::Result<(Option<EventEnvelope>, HeartbeatRecord, usize, bool)> {
                if cancel.is_cancelled() || control.health_cancel.is_cancelled() {
                    anyhow::bail!("turn was cancelled");
                }
                let mut q = control.queue.lock().unwrap();
                let mut j = control.journal.lock().unwrap();
                if j.read_only || j.is_closed() {
                    anyhow::bail!("session is closed or read-only");
                }
                let Some(mut hb) = j.heartbeat(id) else {
                    anyhow::bail!("heartbeat not found: {id}");
                };
                if !can_manage(&j, agent_id, &hb.agent_id) {
                    anyhow::bail!("cannot stop a heartbeat owned by an agent outside your subtree");
                }
                if !j.heartbeat_is_live(&hb.id) {
                    let active = j.active_heartbeat_count();
                    let effective = j.effective_heartbeat(&hb);
                    Ok((None, effective, active, true))
                } else {
                    hb.status = HeartbeatStatus::Stopped;
                    hb.updated_at = format_ts(Utc::now());
                    hb.end_reason = Some("stopped by agent".into());
                    let agent = if j.agents.contains_key(&hb.agent_id) {
                        hb.agent_id.clone()
                    } else {
                        "root".into()
                    };
                    let envelope = j
                        .append(
                            &agent,
                            HistoryEvent::HeartbeatUpserted {
                                heartbeat: Box::new(hb.clone()),
                            },
                        )
                        .map_err(|e| anyhow::anyhow!(e.message))?;
                    q.drop_heartbeat_mail(Some(&hb.agent_id), Some(&hb.id));
                    let active = j.active_heartbeat_count();
                    Ok((Some(envelope), hb, active, false))
                }
            },
        )
        .map_err(|e| EngineError::bad(e.to_string()))?;
    if let Some(envelope) = envelope_opt {
        control.emit(EngineEvent::Committed { envelope });
        control.emit(EngineEvent::HeartbeatChanged {
            heartbeat: Box::new(hb.clone()),
            active_count: active,
        });
        control.queue_changed();
        control.heartbeat_notify.notify_waiters();
        control.changed.notify_waiters();
    }
    let mut out = heartbeat_summary(&hb);
    if already_ended && let Some(map) = out.as_object_mut() {
        map.insert("alreadyEnded".into(), json!(true));
    }
    Ok(out.to_string())
}

impl Session {
    pub fn heartbeats(&self) -> Vec<HeartbeatRecord> {
        let j = self.control.journal.lock().unwrap();
        j.heartbeats()
            .into_iter()
            .map(|hb| j.effective_heartbeat(&hb))
            .collect()
    }

    pub fn active_heartbeat_count(&self) -> usize {
        self.control
            .journal
            .lock()
            .unwrap()
            .active_heartbeat_count()
    }

    pub fn cancel_heartbeat(&self, id: &str) -> Result<HeartbeatRecord, EngineError> {
        self.control.check_owner()?;
        let (envelope_opt, hb, active) = {
            let mut q = self.control.queue.lock().unwrap();
            let mut j = self.control.journal.lock().unwrap();
            if j.read_only || j.is_closed() {
                return Err(EngineError::bad("session is closed or read-only"));
            }
            let Some(mut hb) = j.heartbeat(id) else {
                return Err(EngineError::bad(format!("heartbeat not found: {id}")));
            };
            if !j.heartbeat_is_live(&hb.id) {
                let active = j.active_heartbeat_count();
                let effective = j.effective_heartbeat(&hb);
                (None, effective, active)
            } else {
                hb.status = HeartbeatStatus::Cancelled;
                hb.updated_at = format_ts(Utc::now());
                hb.end_reason = Some("cancelled by user".into());
                let agent = if j.agents.contains_key(&hb.agent_id) {
                    hb.agent_id.clone()
                } else {
                    "root".into()
                };
                let envelope = j.append(
                    &agent,
                    HistoryEvent::HeartbeatUpserted {
                        heartbeat: Box::new(hb.clone()),
                    },
                )?;
                q.drop_heartbeat_mail(Some(&hb.agent_id), Some(&hb.id));
                let active = j.active_heartbeat_count();
                (Some(envelope), hb, active)
            }
        };
        if let Some(envelope) = envelope_opt {
            self.control.emit(EngineEvent::Committed { envelope });
            self.control.emit(EngineEvent::HeartbeatChanged {
                heartbeat: Box::new(hb.clone()),
                active_count: active,
            });
            self.control.queue_changed();
            self.control.heartbeat_notify.notify_waiters();
            self.control.changed.notify_waiters();
        }
        Ok(hb)
    }

    pub(crate) fn watch_heartbeats(&self) {
        if tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        let control = self.control.clone();
        let lifetime = Arc::downgrade(&self._lifetime);
        tokio::spawn(async move {
            loop {
                let notified = control.heartbeat_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if control.health_cancel.is_cancelled() || lifetime.strong_count() == 0 {
                    break;
                }
                let next_wait = control.process_due_heartbeats(Utc::now());
                match next_wait {
                    None => {
                        tokio::select! {
                            _ = control.health_cancel.cancelled() => break,
                            _ = &mut notified => {}
                        }
                    }
                    Some(dur) => {
                        let sleep_for = dur.min(Duration::from_secs(60));
                        tokio::select! {
                            _ = control.health_cancel.cancelled() => break,
                            _ = &mut notified => {}
                            _ = tokio::time::sleep(sleep_for) => {}
                        }
                    }
                }
            }
        });
    }
}

struct SummaryDraft {
    waiting_queue: usize,
    answered_queue: Vec<String>,
    running_jobs: usize,
    finished_jobs: Vec<String>,
    candidate_paths: Vec<PathBuf>,
}

impl Control {
    pub(crate) fn end_all_heartbeats(&self, reason: &str) {
        let (updates, dropped_mail, failed_ids) = {
            let mut q = self.queue.lock().unwrap();
            let mut j = self.journal.lock().unwrap();
            if j.read_only || j.is_closed() {
                return;
            }
            // Record in-memory terminal intent and invalidate pending unread heartbeat
            // check-ins before attempting durable writes; earlier preserved reasons
            // (e.g. "previous session ended" or "agent finalizing") are never overwritten.
            let dropped_mail = q.drop_heartbeat_mail(None, None)
                | j.mark_all_active_heartbeats_ended(HeartbeatStatus::Ended, reason);
            let active: Vec<HeartbeatRecord> = j
                .heartbeats()
                .into_iter()
                .filter(|hb| hb.status.is_active())
                .collect();
            let now_str = format_ts(Utc::now());
            let mut out = Vec::with_capacity(active.len());
            let mut failed_ids = Vec::new();
            for mut hb in active {
                let (term_status, term_reason) = j
                    .pending_heartbeat_end(&hb.id)
                    .map(|(st, r)| (st, r.to_owned()))
                    .unwrap_or((HeartbeatStatus::Ended, reason.to_owned()));
                hb.status = term_status;
                hb.updated_at = now_str.clone();
                hb.end_reason = Some(term_reason);
                let agent = if j.agents.contains_key(&hb.agent_id) {
                    hb.agent_id.clone()
                } else {
                    "root".into()
                };
                match j.append(
                    &agent,
                    HistoryEvent::HeartbeatUpserted {
                        heartbeat: Box::new(hb.clone()),
                    },
                ) {
                    Ok(envelope) => {
                        let count = j.active_heartbeat_count();
                        out.push((envelope, hb, count));
                    }
                    Err(_) => {
                        failed_ids.push(hb.id);
                    }
                }
            }
            (out, dropped_mail, failed_ids)
        };
        if !failed_ids.is_empty() {
            let retry_at = Utc::now() + ChronoDuration::seconds(5);
            let mut backoff = self.heartbeat_backoff.lock().unwrap();
            for id in &failed_ids {
                backoff.insert(id.clone(), retry_at);
            }
        }
        if !updates.is_empty() || dropped_mail || !failed_ids.is_empty() {
            for (envelope, hb, active_count) in updates {
                self.heartbeat_backoff.lock().unwrap().remove(&hb.id);
                self.emit(EngineEvent::Committed { envelope });
                self.emit(EngineEvent::HeartbeatChanged {
                    heartbeat: Box::new(hb),
                    active_count,
                });
            }
            self.queue_changed();
            self.heartbeat_notify.notify_waiters();
            self.changed.notify_waiters();
        }
    }

    pub(crate) fn end_stale_heartbeats_on_resume(&self) {
        // Invalidate all recovered active heartbeats in memory BEFORE starting any
        // watcher or attempting durable writes, so even a transient storage failure
        // on resume can never reactivate a previous-session heartbeat.
        {
            let mut q = self.queue.lock().unwrap();
            let mut j = self.journal.lock().unwrap();
            q.drop_heartbeat_mail(None, None);
            j.mark_all_active_heartbeats_ended(HeartbeatStatus::Ended, "previous session ended");
        }
        self.end_all_heartbeats("previous session ended");
    }

    pub(crate) fn end_agent_heartbeats(
        &self,
        agent_id: &str,
        status: HeartbeatStatus,
        reason: &str,
    ) {
        let (updates, dropped_mail, failed_ids) = {
            let mut q = self.queue.lock().unwrap();
            let mut j = self.journal.lock().unwrap();
            if j.read_only || j.is_closed() {
                return;
            }
            let dropped_mail = q.drop_heartbeat_mail(Some(agent_id), None)
                | j.mark_agent_heartbeats_ended(agent_id, status, reason);
            let targets: Vec<HeartbeatRecord> = j
                .heartbeats()
                .into_iter()
                .filter(|hb| hb.status.is_active() && hb.agent_id == agent_id)
                .collect();
            let now_str = format_ts(Utc::now());
            let mut out = Vec::with_capacity(targets.len());
            let mut failed_ids = Vec::new();
            for mut hb in targets {
                let (term_status, term_reason) = j
                    .pending_heartbeat_end(&hb.id)
                    .map(|(st, r)| (st, r.to_owned()))
                    .unwrap_or((status, reason.to_owned()));
                hb.status = term_status;
                hb.updated_at = now_str.clone();
                hb.end_reason = Some(term_reason);
                let agent = if j.agents.contains_key(&hb.agent_id) {
                    hb.agent_id.clone()
                } else {
                    "root".into()
                };
                match j.append(
                    &agent,
                    HistoryEvent::HeartbeatUpserted {
                        heartbeat: Box::new(hb.clone()),
                    },
                ) {
                    Ok(envelope) => {
                        let count = j.active_heartbeat_count();
                        out.push((envelope, hb, count));
                    }
                    Err(_) => failed_ids.push(hb.id),
                }
            }
            (out, dropped_mail, failed_ids)
        };
        if !failed_ids.is_empty() {
            let retry_at = Utc::now() + ChronoDuration::seconds(5);
            let mut backoff = self.heartbeat_backoff.lock().unwrap();
            for id in &failed_ids {
                backoff.insert(id.clone(), retry_at);
            }
        }
        if !updates.is_empty() || dropped_mail || !failed_ids.is_empty() {
            for (envelope, hb, active_count) in updates {
                self.heartbeat_backoff.lock().unwrap().remove(&hb.id);
                self.emit(EngineEvent::Committed { envelope });
                self.emit(EngineEvent::HeartbeatChanged {
                    heartbeat: Box::new(hb),
                    active_count,
                });
            }
            self.queue_changed();
            self.heartbeat_notify.notify_waiters();
            self.changed.notify_waiters();
        }
    }

    fn persist_heartbeat_update(&self, mut hb: HeartbeatRecord) -> Option<usize> {
        let hb_id = hb.id.clone();
        let (envelope, active) = {
            let mut j = self.journal.lock().unwrap();
            if j.read_only || j.is_closed() {
                return None;
            }
            if !j
                .heartbeat(&hb.id)
                .is_some_and(|cur| cur.status.is_active())
            {
                return None;
            }
            if let Some((term_status, term_reason)) = j.pending_heartbeat_end(&hb.id) {
                hb.status = term_status;
                hb.end_reason = Some(term_reason.to_owned());
            }
            let agent = if j.agents.contains_key(&hb.agent_id) {
                hb.agent_id.clone()
            } else {
                "root".into()
            };
            let envelope = j
                .append(
                    &agent,
                    HistoryEvent::HeartbeatUpserted {
                        heartbeat: Box::new(hb.clone()),
                    },
                )
                .ok()?;
            let active = j.active_heartbeat_count();
            (envelope, active)
        };
        self.heartbeat_backoff.lock().unwrap().remove(&hb_id);
        self.emit(EngineEvent::Committed { envelope });
        self.emit(EngineEvent::HeartbeatChanged {
            heartbeat: Box::new(hb),
            active_count: active,
        });
        self.changed.notify_waiters();
        Some(active)
    }

    fn collect_summary_draft(&self, hb: &HeartbeatRecord) -> Option<SummaryDraft> {
        let j = self.journal.lock().unwrap();
        if j.read_only || j.is_closed() {
            return None;
        }
        let since = parse_ts(&hb.last_check_at);
        let mut waiting_queue = 0usize;
        let mut answered_queue = Vec::new();
        for item in j.user_queue() {
            if !can_manage(&j, &hb.agent_id, &item.agent_id) {
                continue;
            }
            if item.status.is_waiting() {
                waiting_queue += 1;
            } else if item.status.is_final()
                && since
                    .zip(parse_ts(&item.updated_at))
                    .is_some_and(|(s, u)| u >= s)
                && answered_queue.len() < MAX_SUMMARY_ITEMS
            {
                let kind = match item.kind {
                    UserActionKind::Terminal { .. } => "terminal",
                    UserActionKind::UserScript { .. } => "user_script",
                };
                answered_queue.push(format!(
                    "{} ({kind}, {:?}, {})",
                    item.id, item.status, item.agent_id
                ));
            }
        }
        let mut running_jobs = 0usize;
        let mut finished_jobs = Vec::new();
        for job in j.jobs.values() {
            if !can_manage(&j, &hb.agent_id, &job.owner) {
                continue;
            }
            if job.running() {
                running_jobs += 1;
            } else if since
                .zip(parse_ts(&job.updated))
                .is_some_and(|(s, u)| u >= s)
                && finished_jobs.len() < MAX_SUMMARY_ITEMS
            {
                finished_jobs.push(format!("{} ({}, {})", job.id, job.kind, job.status));
            }
        }
        let mut seen_paths = BTreeSet::new();
        let mut candidate_paths = Vec::new();
        if let Some(pending) = j.subscription_pending.get(&hb.agent_id) {
            for path in pending.changes.keys() {
                if seen_paths.insert(path.clone()) {
                    candidate_paths.push(path.clone());
                }
            }
        }
        let managed_agents: Vec<String> = j
            .agents
            .keys()
            .filter(|id| can_manage(&j, &hb.agent_id, id))
            .cloned()
            .collect();
        for agent_id in managed_agents {
            for path in j.changed_files_since(&agent_id, &hb.last_check_at) {
                if seen_paths.insert(path.clone()) {
                    candidate_paths.push(path);
                }
                if candidate_paths.len() >= MAX_SUMMARY_ITEMS * 4 {
                    break;
                }
            }
        }
        Some(SummaryDraft {
            waiting_queue,
            answered_queue,
            running_jobs,
            finished_jobs,
            candidate_paths,
        })
    }

    fn format_checkin_text(&self, hb: &HeartbeatRecord, now: DateTime<Utc>) -> String {
        let draft = self.collect_summary_draft(hb);
        // Filter private paths OUTSIDE the journal lock (preserves subscription_watch -> journal order).
        let changed_files: Vec<String> = draft
            .as_ref()
            .map(|d| {
                d.candidate_paths
                    .iter()
                    .filter(|p| !self.is_private_path(p))
                    .take(MAX_SUMMARY_ITEMS)
                    .map(|p| sanitize_line(&p.display().to_string(), 120))
                    .collect()
            })
            .unwrap_or_default();

        let fire_num = hb.fired_count + 1;
        let fire_label = match hb.max_count {
            Some(max) => format!("fire {fire_num}/{max}"),
            None => format!("fire #{fire_num}"),
        };
        let remaining_secs = parse_ts(&hb.expires_at)
            .map(|exp| (exp - now).num_seconds().max(0))
            .unwrap_or(0);
        let mut lines = Vec::new();
        let header = match &hb.label {
            Some(label) => format!(
                "Heartbeat check-in ({}, {fire_label}, {remaining_secs}s left): {label}",
                hb.id
            ),
            None => format!(
                "Heartbeat check-in ({}, {fire_label}, {remaining_secs}s left)",
                hb.id
            ),
        };
        lines.push(header);
        if let Some(d) = draft {
            let answered = if d.answered_queue.is_empty() {
                "none".into()
            } else {
                d.answered_queue.join("; ")
            };
            lines.push(format!(
                "- User queue: {} waiting; recently answered: {answered}",
                d.waiting_queue
            ));
            let finished = if d.finished_jobs.is_empty() {
                "none".into()
            } else {
                d.finished_jobs.join("; ")
            };
            lines.push(format!(
                "- Jobs: {} running; recently finished: {finished}",
                d.running_jobs
            ));
            let files = if changed_files.is_empty() {
                "none".into()
            } else {
                changed_files.join(", ")
            };
            lines.push(format!("- Changed files: {files}"));
        }
        lines.join("\n")
    }

    pub(crate) fn process_due_heartbeats(self: &Arc<Self>, now: DateTime<Utc>) -> Option<Duration> {
        if self.health_cancel.is_cancelled() {
            return None;
        }
        let active: Vec<HeartbeatRecord> = {
            let j = self.journal.lock().unwrap();
            if j.read_only || j.is_closed() {
                return None;
            }
            j.heartbeats()
                .into_iter()
                .filter(|hb| hb.status.is_active())
                .collect()
        };
        if active.is_empty() {
            return None;
        }
        let now_str = format_ts(now);
        let retry_at = now + ChronoDuration::seconds(5);
        for mut hb in active {
            if self
                .heartbeat_backoff
                .lock()
                .unwrap()
                .get(&hb.id)
                .is_some_and(|&until| now < until)
            {
                continue;
            }
            // 0. Never fire a heartbeat with pending terminal intent (ended previous
            //    session, superseded goal, or finalizing/stopped agent whose durable
            //    ending write transiently failed); retry persisting that exact terminal
            //    status and reason instead.
            let pending_end = self
                .journal
                .lock()
                .unwrap()
                .pending_heartbeat_end(&hb.id)
                .map(|(st, r)| (st, r.to_owned()));
            if let Some((term_status, term_reason)) = pending_end {
                let hb_id = hb.id.clone();
                hb.status = term_status;
                hb.updated_at = now_str.clone();
                hb.end_reason = Some(term_reason);
                if self.persist_heartbeat_update(hb).is_none() {
                    self.heartbeat_backoff
                        .lock()
                        .unwrap()
                        .insert(hb_id, retry_at);
                }
                continue;
            }

            let expires_dt = parse_ts(&hb.expires_at).unwrap_or(now);
            let next_dt = parse_ts(&hb.next_fire_at).unwrap_or(now);
            let boundary_due = next_dt <= expires_dt
                && now >= next_dt
                && now <= expires_dt + ChronoDuration::seconds(BOUNDARY_FIRE_GRACE_SECS);

            // 1. Check non-root owner liveness/resumability BEFORE coalescing or expiry
            //    so stopped/killed/finalizing/refused children never stick in coalescing.
            if hb.agent_id != "root" {
                let has_ext_entry = self.external_harnesses.get_entry(&hb.agent_id).is_some();
                let dead_reason = {
                    let q = self.queue.lock().unwrap();
                    let j = self.journal.lock().unwrap();
                    if j.finalizing.contains(&hb.agent_id) {
                        Some((HeartbeatStatus::Ended, "agent finalizing"))
                    } else if q.refusal(&hb.agent_id).is_some() {
                        Some((HeartbeatStatus::Ended, "agent not resumable"))
                    } else {
                        match j.agents.get(&hb.agent_id) {
                            None => Some((HeartbeatStatus::Ended, "agent ended")),
                            Some(agent) => match agent.status.as_str() {
                                "killed" => Some((HeartbeatStatus::Stopped, "agent killed")),
                                "stopped" => Some((HeartbeatStatus::Stopped, "agent stopped")),
                                "roadblocked" => {
                                    Some((HeartbeatStatus::Ended, "agent roadblocked"))
                                }
                                "done" | "failed" => {
                                    let is_external_role = !matches!(
                                        agent.agent.as_str(),
                                        "build" | "plan" | "explore" | "root"
                                    );
                                    if is_external_role {
                                        if !has_ext_entry {
                                            Some((HeartbeatStatus::Ended, "agent not resumable"))
                                        } else {
                                            None
                                        }
                                    } else if !j.executions.contains_key(&hb.agent_id)
                                        || !q.has_resume()
                                    {
                                        Some((HeartbeatStatus::Ended, "agent not resumable"))
                                    } else {
                                        None
                                    }
                                }
                                _ => None,
                            },
                        }
                    }
                };
                if let Some((term_status, reason)) = dead_reason {
                    self.end_agent_heartbeats(&hb.agent_id, term_status, reason);
                    continue;
                }
            }

            // 2. Expire without firing once past the lifetime window (or no scheduled fire <= expires_dt).
            if now >= expires_dt && !boundary_due {
                let hb_id = hb.id.clone();
                hb.status = HeartbeatStatus::Expired;
                hb.updated_at = now_str.clone();
                hb.end_reason = Some("max duration reached".into());
                if self.persist_heartbeat_update(hb).is_none() {
                    self.heartbeat_backoff
                        .lock()
                        .unwrap()
                        .insert(hb_id, retry_at);
                }
                continue;
            }

            if now < next_dt {
                continue;
            }

            // 3. Build privacy-safe summary outside the journal lock, then atomically validate,
            //    coalesce/update, and enqueue/commit under one critical section.
            let text = self.format_checkin_text(&hb, now);
            let step = ChronoDuration::seconds(hb.interval_secs as i64);
            let mut next_after_fire = next_dt + step;
            while next_after_fire <= now {
                next_after_fire += step;
            }
            let mut next_hb = hb.clone();
            next_hb.fired_count += 1;
            next_hb.last_check_at = now_str.clone();
            next_hb.updated_at = now_str.clone();
            if next_hb
                .max_count
                .is_some_and(|max| next_hb.fired_count >= max)
            {
                next_hb.status = HeartbeatStatus::Completed;
                next_hb.end_reason = Some("count reached".into());
            } else if next_after_fire > expires_dt {
                next_hb.status = HeartbeatStatus::Expired;
                next_hb.end_reason = Some("max duration reached".into());
            } else {
                next_hb.next_fire_at = format_ts(next_after_fire);
            }

            let mut coalesced_hb = hb.clone();
            coalesced_hb.updated_at = now_str.clone();
            if next_after_fire > expires_dt {
                coalesced_hb.status = HeartbeatStatus::Expired;
                coalesced_hb.end_reason = Some("max duration reached".into());
            } else {
                coalesced_hb.next_fire_at = format_ts(next_after_fire);
            }

            if hb.agent_id == "root" {
                enum RootOutcome {
                    Fired {
                        hb_env: Box<EventEnvelope>,
                        msg_env: Box<EventEnvelope>,
                        hb: Box<HeartbeatRecord>,
                        active: usize,
                        text: String,
                    },
                    Coalesced {
                        hb_env: Box<EventEnvelope>,
                        hb: Box<HeartbeatRecord>,
                        active: usize,
                    },
                    WriteFailed,
                    Skip,
                }
                let outcome = {
                    let q = self.queue.lock().unwrap();
                    let mut j = self.journal.lock().unwrap();
                    if self.health_cancel.is_cancelled()
                        || j.read_only
                        || j.is_closed()
                        || !j.heartbeat_is_live(&hb.id)
                    {
                        RootOutcome::Skip
                    } else if j.root_mail_suspended
                        || j.has_pending_heartbeat_mail("root")
                        || !j
                            .indeterminate_steers(|sid| q.is_steer_in_flight(sid))
                            .is_empty()
                    {
                        match j.append(
                            "root",
                            HistoryEvent::HeartbeatUpserted {
                                heartbeat: Box::new(coalesced_hb.clone()),
                            },
                        ) {
                            Ok(hb_env) => RootOutcome::Coalesced {
                                hb_env: Box::new(hb_env),
                                hb: Box::new(coalesced_hb),
                                active: j.active_heartbeat_count(),
                            },
                            Err(_) => RootOutcome::WriteFailed,
                        }
                    } else {
                        let msg_event = HistoryEvent::Message {
                            from: "jobs".into(),
                            to: "root".into(),
                            text: text.clone(),
                        };
                        match j.append_pair(
                            "root",
                            HistoryEvent::HeartbeatUpserted {
                                heartbeat: Box::new(next_hb.clone()),
                            },
                            msg_event,
                        ) {
                            Ok((hb_env, msg_env)) => RootOutcome::Fired {
                                hb_env: Box::new(hb_env),
                                msg_env: Box::new(msg_env),
                                hb: Box::new(next_hb),
                                active: j.active_heartbeat_count(),
                                text,
                            },
                            Err(_) => RootOutcome::WriteFailed,
                        }
                    }
                };
                match outcome {
                    RootOutcome::Fired {
                        hb_env,
                        msg_env,
                        hb,
                        active,
                        text,
                    } => {
                        self.heartbeat_backoff.lock().unwrap().remove(&hb.id);
                        self.emit(EngineEvent::Committed { envelope: *hb_env });
                        self.emit(EngineEvent::HeartbeatChanged {
                            heartbeat: hb,
                            active_count: active,
                        });
                        self.emit(EngineEvent::Committed { envelope: *msg_env });
                        self.emit(EngineEvent::AgentMessage {
                            from: "jobs".into(),
                            to: "root".into(),
                            text,
                            breadcrumb: self.breadcrumb("root"),
                        });
                        self.changed.notify_waiters();
                    }
                    RootOutcome::Coalesced { hb_env, hb, active } => {
                        self.heartbeat_backoff.lock().unwrap().remove(&hb.id);
                        self.emit(EngineEvent::Committed { envelope: *hb_env });
                        self.emit(EngineEvent::HeartbeatChanged {
                            heartbeat: hb,
                            active_count: active,
                        });
                        self.changed.notify_waiters();
                    }
                    RootOutcome::WriteFailed => {
                        self.heartbeat_backoff
                            .lock()
                            .unwrap()
                            .insert(hb.id.clone(), retry_at);
                    }
                    RootOutcome::Skip => {}
                }
            } else {
                enum ChildOutcome {
                    Fired {
                        hb_env: Box<EventEnvelope>,
                        hb: Box<HeartbeatRecord>,
                        active: usize,
                    },
                    FiredExternal {
                        hb_env: Box<EventEnvelope>,
                        hb: Box<HeartbeatRecord>,
                        active: usize,
                        text: String,
                        goal_gen: u64,
                    },
                    Coalesced {
                        hb_env: Box<EventEnvelope>,
                        hb: Box<HeartbeatRecord>,
                        active: usize,
                    },
                    EndAgent(HeartbeatStatus, &'static str),
                    WriteFailed,
                    Skip,
                }
                let ext_entry = self.external_harnesses.get_entry(&hb.agent_id);
                let outcome = {
                    let mut q = self.queue.lock().unwrap();
                    let mut j = self.journal.lock().unwrap();
                    if self.health_cancel.is_cancelled()
                        || j.read_only
                        || j.is_closed()
                        || !j.heartbeat_is_live(&hb.id)
                    {
                        ChildOutcome::Skip
                    } else if j.finalizing.contains(&hb.agent_id) {
                        ChildOutcome::EndAgent(HeartbeatStatus::Ended, "agent finalizing")
                    } else if q.refusal(&hb.agent_id).is_some() {
                        ChildOutcome::EndAgent(HeartbeatStatus::Ended, "agent not resumable")
                    } else if q.has_heartbeat_mail(&hb.agent_id)
                        || ext_entry
                            .as_ref()
                            .is_some_and(|e| e.has_pending_heartbeat())
                        || (ext_entry.is_none() && j.has_pending_heartbeat_mail(&hb.agent_id))
                        || !j
                            .indeterminate_steers(|sid| q.is_steer_in_flight(sid))
                            .is_empty()
                    {
                        let agent = if j.agents.contains_key(&hb.agent_id) {
                            hb.agent_id.clone()
                        } else {
                            "root".into()
                        };
                        match j.append(
                            &agent,
                            HistoryEvent::HeartbeatUpserted {
                                heartbeat: Box::new(coalesced_hb.clone()),
                            },
                        ) {
                            Ok(hb_env) => ChildOutcome::Coalesced {
                                hb_env: Box::new(hb_env),
                                hb: Box::new(coalesced_hb),
                                active: j.active_heartbeat_count(),
                            },
                            Err(_) => ChildOutcome::WriteFailed,
                        }
                    } else if let Some(entry) = ext_entry {
                        let harness_name = entry.handle().harness_name().to_owned();
                        let parent_id = j
                            .agents
                            .get(&hb.agent_id)
                            .and_then(|a| a.parent_id.clone())
                            .unwrap_or_else(|| "root".into());
                        let capacity_outcome = if !entry.is_active() {
                            match self.check_external_idle_capacity(&j, &parent_id) {
                                Ok(()) => None,
                                Err(e)
                                    if e.kind == crate::schema::ErrorKind::Unavailable
                                        || e.retryable =>
                                {
                                    // Transient capacity full: defer without advancing `fired_count`
                                    // or marking a final (`count: 1` / `Expired`) record terminal.
                                    Some(ChildOutcome::WriteFailed)
                                }
                                Err(_) => {
                                    // Permanent refusal (e.g. maxDescendants exhausted or finalizing):
                                    // end heartbeat without recording a false fire.
                                    Some(ChildOutcome::EndAgent(
                                        HeartbeatStatus::Ended,
                                        "agent not resumable",
                                    ))
                                }
                            }
                        } else {
                            None
                        };
                        if entry.is_closed()
                            || entry.is_draining()
                            || j.settings.exclusive.is_some()
                            || !self.is_harness_enabled_with_journal(&j, &harness_name)
                        {
                            ChildOutcome::EndAgent(HeartbeatStatus::Ended, "agent not resumable")
                        } else if let Some(cap_out) = capacity_outcome {
                            cap_out
                        } else {
                            let agent = if j.agents.contains_key(&hb.agent_id) {
                                hb.agent_id.clone()
                            } else {
                                "root".into()
                            };
                            let goal_gen = j.goal_generation();
                            match j.append(
                                &agent,
                                HistoryEvent::HeartbeatUpserted {
                                    heartbeat: Box::new(next_hb.clone()),
                                },
                            ) {
                                Ok(hb_env) => ChildOutcome::FiredExternal {
                                    hb_env: Box::new(hb_env),
                                    hb: Box::new(next_hb),
                                    active: j.active_heartbeat_count(),
                                    text,
                                    goal_gen,
                                },
                                Err(_) => ChildOutcome::WriteFailed,
                            }
                        }
                    } else if j.agents.get(&hb.agent_id).is_some_and(|a| {
                        !matches!(a.agent.as_str(), "build" | "plan" | "explore" | "root")
                    }) {
                        ChildOutcome::EndAgent(HeartbeatStatus::Ended, "agent not resumable")
                    } else {
                        let status = j.agents.get(&hb.agent_id).map(|a| a.status.as_str());
                        let has_exec = j.executions.contains_key(&hb.agent_id);
                        let is_live = !self.runtime.result_published(&hb.agent_id)
                            && status.is_some_and(|s| {
                                matches!(s, "running" | "waiting" | "compacting")
                                    || s.starts_with("queued")
                            });
                        let resumable_ended = matches!(status, Some("done" | "failed")) && has_exec;
                        let can_queue = (is_live || resumable_ended)
                            && (is_live || (q.has_resume() && q.refusal(&hb.agent_id).is_none()));
                        if !can_queue {
                            let term_status = if matches!(status, Some("killed" | "stopped")) {
                                HeartbeatStatus::Stopped
                            } else {
                                HeartbeatStatus::Ended
                            };
                            ChildOutcome::EndAgent(term_status, "agent not resumable")
                        } else {
                            let agent = if j.agents.contains_key(&hb.agent_id) {
                                hb.agent_id.clone()
                            } else {
                                "root".into()
                            };
                            let goal_gen = j.goal_generation();
                            match j.append(
                                &agent,
                                HistoryEvent::HeartbeatUpserted {
                                    heartbeat: Box::new(next_hb.clone()),
                                },
                            ) {
                                Ok(hb_env) => {
                                    q.push_heartbeat_mail(
                                        &hb.agent_id,
                                        text,
                                        hb.id.clone(),
                                        goal_gen,
                                    );
                                    q.request_continuation(&hb.agent_id);
                                    ChildOutcome::Fired {
                                        hb_env: Box::new(hb_env),
                                        hb: Box::new(next_hb),
                                        active: j.active_heartbeat_count(),
                                    }
                                }
                                Err(_) => ChildOutcome::WriteFailed,
                            }
                        }
                    }
                };
                match outcome {
                    ChildOutcome::Fired { hb_env, hb, active } => {
                        self.heartbeat_backoff.lock().unwrap().remove(&hb.id);
                        let target = hb.agent_id.clone();
                        self.emit(EngineEvent::Committed { envelope: *hb_env });
                        self.emit(EngineEvent::HeartbeatChanged {
                            heartbeat: hb,
                            active_count: active,
                        });
                        self.resume_for_mail(Some(&target));
                        self.queue_changed();
                        self.changed.notify_waiters();
                    }
                    ChildOutcome::FiredExternal {
                        hb_env,
                        hb,
                        active,
                        text,
                        goal_gen,
                    } => {
                        self.heartbeat_backoff.lock().unwrap().remove(&hb.id);
                        let target = hb.agent_id.clone();
                        let hb_id = hb.id.clone();
                        self.emit(EngineEvent::Committed { envelope: *hb_env });
                        self.emit(EngineEvent::HeartbeatChanged {
                            heartbeat: hb,
                            active_count: active,
                        });
                        match self.deliver_external_harness_heartbeat(
                            &target,
                            text.clone(),
                            hb_id.clone(),
                            goal_gen,
                        ) {
                            Ok(true) => {}
                            Err(err)
                                if err.kind == crate::schema::ErrorKind::Unavailable
                                    || err.retryable =>
                            {
                                // Transient capacity race after `next_hb` was persisted:
                                // retain this admitted firing in the mail queue so
                                // `resume_for_mail` delivers it as soon as a slot opens,
                                // even if `next_hb` already reached `Completed`/`Expired`.
                                let mut q = self.queue.lock().unwrap();
                                q.push_heartbeat_mail(&target, text, hb_id, goal_gen);
                                q.request_continuation(&target);
                                drop(q);
                                self.resume_for_mail(Some(&target));
                            }
                            _ => {
                                self.end_agent_heartbeats(
                                    &target,
                                    HeartbeatStatus::Ended,
                                    "agent not resumable",
                                );
                            }
                        }
                        self.queue_changed();
                        self.changed.notify_waiters();
                    }
                    ChildOutcome::Coalesced { hb_env, hb, active } => {
                        self.heartbeat_backoff.lock().unwrap().remove(&hb.id);
                        self.emit(EngineEvent::Committed { envelope: *hb_env });
                        self.emit(EngineEvent::HeartbeatChanged {
                            heartbeat: hb,
                            active_count: active,
                        });
                        self.changed.notify_waiters();
                    }
                    ChildOutcome::EndAgent(status, reason) => {
                        self.end_agent_heartbeats(&hb.agent_id, status, reason);
                    }
                    ChildOutcome::WriteFailed => {
                        self.heartbeat_backoff
                            .lock()
                            .unwrap()
                            .insert(hb.id.clone(), retry_at);
                    }
                    ChildOutcome::Skip => {}
                }
            }
        }

        // Compute sleep duration until the earliest remaining active heartbeat's next wake point.
        let j = self.journal.lock().unwrap();
        if j.read_only || j.is_closed() {
            return None;
        }
        let mut backoff = self.heartbeat_backoff.lock().unwrap();
        backoff.retain(|id, _| j.heartbeat(id).is_some_and(|hb| hb.status.is_active()));
        let mut earliest: Option<DateTime<Utc>> = None;
        for hb in j
            .heartbeats()
            .into_iter()
            .filter(|hb| hb.status.is_active())
        {
            let wake = if let Some(&retry_until) = backoff.get(&hb.id) {
                retry_until
            } else if j.has_pending_heartbeat_end(&hb.id) {
                now + ChronoDuration::seconds(5)
            } else {
                match (parse_ts(&hb.next_fire_at), parse_ts(&hb.expires_at)) {
                    (Some(n), Some(e)) => n.min(e),
                    (Some(n), None) => n,
                    (None, Some(e)) => e,
                    (None, None) => now,
                }
            };
            earliest = Some(match earliest {
                Some(cur) => cur.min(wake),
                None => wake,
            });
        }
        earliest.map(|wake| {
            let delta = (wake - Utc::now())
                .to_std()
                .unwrap_or(Duration::from_millis(50));
            delta.max(Duration::from_millis(50))
        })
    }
}
