//! ACP session usage and cost reconciliation across streamed updates and
//! concurrent prompt responses.

use crate::types::HarnessUsage;

/// Reconciles ACP streamed `usage_update` notifications, final
/// `PromptResponse.usage` payloads (including concurrent AGY steers), and
/// session-cumulative USD totals (`totalCostUsd` / `total_cost_usd`) so neither
/// tokens nor costs are double-counted within a turn, across mixed cost formats,
/// or under out-of-order concurrent responses.
#[derive(Default)]
pub(super) struct AcpUsageTracker {
    /// Total USD cost already emitted across this ACP session (`None` until
    /// cost is explicitly reported so an initial `$0.0` snapshot is preserved).
    emitted_session_cost_usd: Option<f64>,
    /// Session cost emitted before the current turn started.
    turn_start_cost_usd: f64,
    /// Monotonic prompt dispatch sequence across the session (gives causal
    /// provenance between concurrent prompts' cumulative and per-turn finals).
    next_prompt_seq: u64,
    /// Highest prompt sequence whose cumulative final snapshot has been
    /// reconciled in the current turn (`0` before any cumulative final).
    turn_cum_seq: u64,
    /// Turn-relative cost covered through `turn_cum_seq`.
    turn_cum_covered_usd: f64,
    /// Per-turn finals `(prompt_seq, cost_usd)` reconciled after `turn_cum_seq`.
    turn_per_turn_finals: Vec<(u64, f64)>,
    /// True when an explicit `$0.0` streamed cost awaits final reconciliation.
    turn_streamed_zero_pending: bool,
    turn_had_streamed_tokens: bool,
    turn_streamed_input: u64,
    turn_streamed_output: u64,
    turn_streamed_cache_read: u64,
    turn_streamed_cache_write: u64,
    turn_streamed_reasoning: u64,
}

impl AcpUsageTracker {
    pub(super) fn reset_turn(&mut self) {
        self.turn_start_cost_usd = self.emitted_session_cost_usd.unwrap_or(0.0);
        self.turn_cum_seq = 0;
        self.turn_cum_covered_usd = 0.0;
        self.turn_per_turn_finals.clear();
        self.turn_streamed_zero_pending = false;
        self.turn_had_streamed_tokens = false;
        self.turn_streamed_input = 0;
        self.turn_streamed_output = 0;
        self.turn_streamed_cache_read = 0;
        self.turn_streamed_cache_write = 0;
        self.turn_streamed_reasoning = 0;
    }

    /// Allocate a strictly monotonic dispatch sequence number for a newly sent
    /// `session/prompt` request so out-of-order cumulative and per-turn final
    /// responses can distinguish overlapping vs. disjoint coverage.
    pub(super) fn begin_prompt(&mut self) -> u64 {
        self.next_prompt_seq = self.next_prompt_seq.saturating_add(1);
        self.next_prompt_seq
    }

    fn turn_reconciled_cost(&self) -> f64 {
        let later: f64 = self
            .turn_per_turn_finals
            .iter()
            .filter(|(seq, _)| *seq > self.turn_cum_seq)
            .map(|(_, cost)| *cost)
            .sum();
        self.turn_cum_covered_usd + later
    }

    fn turn_streamed_credit(&self) -> f64 {
        let total_turn_emitted =
            (self.emitted_session_cost_usd.unwrap_or(0.0) - self.turn_start_cost_usd).max(0.0);
        (total_turn_emitted - self.turn_reconciled_cost()).max(0.0)
    }

    fn record_streamed_tokens(&mut self, u: &HarnessUsage) {
        if u.has_token_usage() {
            self.turn_had_streamed_tokens = true;
            self.turn_streamed_input = self
                .turn_streamed_input
                .saturating_add(u.input_tokens.unwrap_or(0));
            self.turn_streamed_output = self
                .turn_streamed_output
                .saturating_add(u.output_tokens.unwrap_or(0));
            self.turn_streamed_cache_read = self
                .turn_streamed_cache_read
                .saturating_add(u.cache_read_tokens.unwrap_or(0));
            self.turn_streamed_cache_write = self
                .turn_streamed_cache_write
                .saturating_add(u.cache_write_tokens.unwrap_or(0));
            self.turn_streamed_reasoning = self
                .turn_streamed_reasoning
                .saturating_add(u.reasoning_tokens.unwrap_or(0));
        }
    }

    fn cumulative_cost_delta(&self, c: f64, has_tokens: bool) -> Option<f64> {
        match self.emitted_session_cost_usd {
            None => Some(c),
            Some(prev) if c > prev + 1e-12 => Some(c - prev),
            Some(prev) if (c - prev).abs() <= 1e-12 && has_tokens => Some(0.0),
            Some(_) => None,
        }
    }

    pub(super) fn on_stream_update(&mut self, mut usage: HarnessUsage) -> Option<HarnessUsage> {
        let was_cumulative = std::mem::take(&mut usage.cost_is_cumulative);
        if let Some(c) = usage.cost_usd {
            let delta = if was_cumulative {
                self.cumulative_cost_delta(c, usage.has_token_usage())
            } else {
                Some(c)
            };
            usage.cost_usd = delta;
            if let Some(d) = delta {
                self.emitted_session_cost_usd =
                    Some(self.emitted_session_cost_usd.unwrap_or(0.0) + d);
                if d <= 1e-12 {
                    self.turn_streamed_zero_pending = true;
                }
            }
        }
        if !(usage.has_reported_usage()
            || usage.context_used.is_some()
            || usage.context_window.is_some())
        {
            return None;
        }
        self.record_streamed_tokens(&usage);
        Some(usage)
    }

    #[cfg(test)]
    fn on_prompt_response(&mut self, usage: HarnessUsage) -> Option<HarnessUsage> {
        let seq = self.begin_prompt();
        self.on_prompt_response_for(seq, usage)
    }

    pub(super) fn on_prompt_response_for(
        &mut self,
        prompt_seq: u64,
        mut usage: HarnessUsage,
    ) -> Option<HarnessUsage> {
        let was_cumulative = std::mem::take(&mut usage.cost_is_cumulative);
        if self.turn_had_streamed_tokens {
            let consume = |final_v: Option<u64>, streamed: &mut u64| -> Option<u64> {
                let v = final_v?;
                let used = v.min(*streamed);
                *streamed -= used;
                let rem = v - used;
                (rem > 0).then_some(rem)
            };
            let d_in = consume(usage.input_tokens, &mut self.turn_streamed_input);
            let d_out = consume(usage.output_tokens, &mut self.turn_streamed_output);
            let d_cr = consume(usage.cache_read_tokens, &mut self.turn_streamed_cache_read);
            let d_cw = consume(
                usage.cache_write_tokens,
                &mut self.turn_streamed_cache_write,
            );
            let d_r = consume(usage.reasoning_tokens, &mut self.turn_streamed_reasoning);
            if self.turn_streamed_input == 0
                && self.turn_streamed_output == 0
                && self.turn_streamed_cache_read == 0
                && self.turn_streamed_cache_write == 0
                && self.turn_streamed_reasoning == 0
            {
                self.turn_had_streamed_tokens = false;
            }
            if d_in.is_some()
                || d_out.is_some()
                || d_cr.is_some()
                || d_cw.is_some()
                || d_r.is_some()
            {
                usage.input_tokens = d_in.or(usage.input_tokens.map(|_| 0));
                usage.output_tokens = d_out.or(usage.output_tokens.map(|_| 0));
                usage.cache_read_tokens = d_cr;
                usage.cache_write_tokens = d_cw;
                usage.reasoning_tokens = d_r;
            } else {
                usage.input_tokens = None;
                usage.output_tokens = None;
                usage.cache_read_tokens = None;
                usage.cache_write_tokens = None;
                usage.reasoning_tokens = None;
            }
        }
        if let Some(c) = usage.cost_usd {
            let has_tokens = usage.has_token_usage();
            let delta = if was_cumulative {
                self.turn_streamed_zero_pending = false;
                let covered = (c - self.turn_start_cost_usd).max(0.0);
                if prompt_seq >= self.turn_cum_seq {
                    let subsumed: f64 = self
                        .turn_per_turn_finals
                        .iter()
                        .filter(|(seq, _)| *seq <= prompt_seq)
                        .map(|(_, cost)| *cost)
                        .sum();
                    self.turn_cum_seq = prompt_seq;
                    self.turn_cum_covered_usd = (self.turn_cum_covered_usd + subsumed).max(covered);
                    self.turn_per_turn_finals
                        .retain(|(seq, _)| *seq > prompt_seq);
                }
                let implied_session_total = self.turn_start_cost_usd + self.turn_reconciled_cost();
                let delta = self.cumulative_cost_delta(implied_session_total, has_tokens);
                if let Some(d) = delta {
                    self.emitted_session_cost_usd =
                        Some(self.emitted_session_cost_usd.unwrap_or(0.0) + d);
                }
                delta
            } else if prompt_seq <= self.turn_cum_seq {
                self.turn_streamed_zero_pending = false;
                has_tokens.then_some(0.0)
            } else {
                let credit = self.turn_streamed_credit();
                let consumed = c.min(credit);
                let rem = (c - consumed).max(0.0);
                let delta = if rem > 1e-12 {
                    Some(rem)
                } else if credit > 1e-12 || self.turn_streamed_zero_pending {
                    self.turn_streamed_zero_pending = false;
                    has_tokens.then_some(0.0)
                } else {
                    Some(c)
                };
                if let Some(d) = delta {
                    self.emitted_session_cost_usd =
                        Some(self.emitted_session_cost_usd.unwrap_or(0.0) + d);
                }
                self.turn_per_turn_finals.push((prompt_seq, c));
                delta
            };
            usage.cost_usd = delta;
        }
        (usage.has_reported_usage()
            || usage.context_used.is_some()
            || usage.context_window.is_some())
        .then_some(usage)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acp_usage_tracker_reconciles_streamed_final_and_cumulative_cost() {
        let upd = |v: serde_json::Value| HarnessUsage::from_json_object(&v).unwrap();
        let resp = |v: serde_json::Value| HarnessUsage::from_acp_prompt_response(&v).unwrap();
        let sc = |t: &mut AcpUsageTracker, v| t.on_stream_update(upd(v)).and_then(|u| u.cost_usd);
        let fc =
            |t: &mut AcpUsageTracker, v| t.on_prompt_response(resp(v)).and_then(|u| u.cost_usd);
        let eq = |got: Option<f64>, exp: f64| assert!((got.unwrap() - exp).abs() < 1e-12);

        // Streamed 100/20 + final repeat with cumulative total_cost_usd $0.01 -> no token double-count.
        let mut tracker = AcpUsageTracker::default();
        tracker.reset_turn();
        let e1 = tracker
            .on_stream_update(upd(
                serde_json::json!({"inputTokens": 100, "outputTokens": 20}),
            ))
            .unwrap();
        assert_eq!((e1.input_tokens, e1.output_tokens), (Some(100), Some(20)));
        let e2 = tracker
            .on_prompt_response(resp(serde_json::json!({
                "usage": {"inputTokens": 100, "outputTokens": 20},
                "_meta": {"claudeCode": {"total_cost_usd": 0.01}}
            })))
            .unwrap();
        assert_eq!((e2.input_tokens, e2.output_tokens), (None, None));
        eq(e2.cost_usd, 0.01);

        // Turn 2: cumulative $0.03 emits delta $0.02 (total $0.03, not $0.04).
        tracker.reset_turn();
        let e3 = tracker
            .on_prompt_response(resp(serde_json::json!({
                "usage": {"inputTokens": 50, "outputTokens": 10},
                "_meta": {"totalCostUsd": 0.03}
            })))
            .unwrap();
        assert_eq!((e3.input_tokens, e3.output_tokens), (Some(50), Some(10)));
        eq(e3.cost_usd, 0.02);

        // Cost-only nested claudeCode metadata.
        let mut cc = AcpUsageTracker::default();
        eq(
            fc(
                &mut cc,
                serde_json::json!({"_meta": {"claudeCode": {"total_cost_usd": 0.005}}}),
            ),
            0.005,
        );

        // Out-of-order concurrent cumulative snapshots ($0.03 before $0.01, then Turn 2 $0.05).
        let mut ooo = AcpUsageTracker::default();
        ooo.reset_turn();
        eq(
            fc(
                &mut ooo,
                serde_json::json!({"_meta": {"totalCostUsd": 0.03}}),
            ),
            0.03,
        );
        assert!(
            fc(
                &mut ooo,
                serde_json::json!({"_meta": {"totalCostUsd": 0.01}})
            )
            .is_none()
        );
        ooo.reset_turn();
        eq(
            fc(
                &mut ooo,
                serde_json::json!({"_meta": {"totalCostUsd": 0.05}}),
            ),
            0.02,
        );

        // Mixed directions: per-turn stream -> cum final, cum stream -> per-turn final, cum -> cum.
        let (mut ma, mut mb, mut cum) = (
            AcpUsageTracker::default(),
            AcpUsageTracker::default(),
            AcpUsageTracker::default(),
        );
        eq(sc(&mut ma, serde_json::json!({"costUsd": 0.01})), 0.01);
        eq(
            fc(
                &mut ma,
                serde_json::json!({"_meta": {"totalCostUsd": 0.03}}),
            ),
            0.02,
        );
        eq(sc(&mut mb, serde_json::json!({"totalCostUsd": 0.01})), 0.01);
        eq(
            fc(&mut mb, serde_json::json!({"_meta": {"costUsd": 0.03}})),
            0.02,
        );
        eq(
            sc(&mut cum, serde_json::json!({"totalCostUsd": 0.01})),
            0.01,
        );
        eq(
            fc(
                &mut cum,
                serde_json::json!({"_meta": {"totalCostUsd": 0.03}}),
            ),
            0.02,
        );

        let fc_seq = |t: &mut AcpUsageTracker, seq: u64, v| {
            t.on_prompt_response_for(seq, resp(v))
                .and_then(|u| u.cost_usd)
        };

        // Stale cumulative final preserves remaining streamed credit for sibling per-turn final:
        // stream cum $0.03 -> A stale cum $0.01 -> B per-turn $0.02 => $0.03, unstreamed C $0.04 => $0.07.
        let mut sm = AcpUsageTracker::default();
        sm.reset_turn();
        let (sa, sb, sc_seq) = (sm.begin_prompt(), sm.begin_prompt(), sm.begin_prompt());
        eq(sc(&mut sm, serde_json::json!({"totalCostUsd": 0.03})), 0.03);
        assert!(
            fc_seq(
                &mut sm,
                sa,
                serde_json::json!({"_meta": {"totalCostUsd": 0.01}})
            )
            .is_none()
        );
        assert!(fc_seq(&mut sm, sb, serde_json::json!({"_meta": {"costUsd": 0.02}})).is_none());
        eq(
            fc_seq(
                &mut sm,
                sc_seq,
                serde_json::json!({"_meta": {"costUsd": 0.04}}),
            ),
            0.04,
        );

        // Per-turn final before overlapping stale cumulative final MUST NOT deduct A's credit twice:
        // stream cum $0.06 -> A per-turn $0.01 -> B stale cum $0.03 (A+B) -> C per-turn $0.03 => $0.06.
        let mut sm2 = AcpUsageTracker::default();
        sm2.reset_turn();
        let (sa2, sb2, sc2) = (sm2.begin_prompt(), sm2.begin_prompt(), sm2.begin_prompt());
        eq(
            sc(&mut sm2, serde_json::json!({"totalCostUsd": 0.06})),
            0.06,
        );
        assert!(
            fc_seq(
                &mut sm2,
                sa2,
                serde_json::json!({"_meta": {"costUsd": 0.01}})
            )
            .is_none()
        );
        assert!(
            fc_seq(
                &mut sm2,
                sb2,
                serde_json::json!({"_meta": {"totalCostUsd": 0.03}})
            )
            .is_none()
        );
        assert!(
            fc_seq(
                &mut sm2,
                sc2,
                serde_json::json!({"_meta": {"costUsd": 0.03}})
            )
            .is_none()
        );

        // Reverse disjoint order: stream cum $0.03 (A=$0.01, B=$0.02) -> B per-turn $0.02 ->
        // A stale cum $0.01 -> unstreamed C per-turn $0.04 => $0.07 total (no leftover credit).
        let mut sm3 = AcpUsageTracker::default();
        sm3.reset_turn();
        let (sa3, sb3, sc3) = (sm3.begin_prompt(), sm3.begin_prompt(), sm3.begin_prompt());
        eq(
            sc(&mut sm3, serde_json::json!({"totalCostUsd": 0.03})),
            0.03,
        );
        assert!(
            fc_seq(
                &mut sm3,
                sb3,
                serde_json::json!({"_meta": {"costUsd": 0.02}})
            )
            .is_none()
        );
        assert!(
            fc_seq(
                &mut sm3,
                sa3,
                serde_json::json!({"_meta": {"totalCostUsd": 0.01}})
            )
            .is_none()
        );
        eq(
            fc_seq(
                &mut sm3,
                sc3,
                serde_json::json!({"_meta": {"costUsd": 0.04}}),
            ),
            0.04,
        );

        // Reverse overlapping order: stream cum $0.06 -> B stale cum $0.03 (A+B) ->
        // A per-turn $0.01 (already covered by B) -> C per-turn $0.03 => $0.06 total.
        let mut sm4 = AcpUsageTracker::default();
        sm4.reset_turn();
        let (sa4, sb4, sc4) = (sm4.begin_prompt(), sm4.begin_prompt(), sm4.begin_prompt());
        eq(
            sc(&mut sm4, serde_json::json!({"totalCostUsd": 0.06})),
            0.06,
        );
        assert!(
            fc_seq(
                &mut sm4,
                sb4,
                serde_json::json!({"_meta": {"totalCostUsd": 0.03}})
            )
            .is_none()
        );
        assert!(
            fc_seq(
                &mut sm4,
                sa4,
                serde_json::json!({"_meta": {"costUsd": 0.01}})
            )
            .is_none()
        );
        assert!(
            fc_seq(
                &mut sm4,
                sc4,
                serde_json::json!({"_meta": {"costUsd": 0.03}})
            )
            .is_none()
        );

        // Disjoint reverse order WITHOUT streaming: B per-turn $0.02 -> A cumulative $0.01 ->
        // C per-turn $0.04 MUST emit $0.02 + $0.01 + $0.04 = $0.07 (not $0.06).
        let mut sm5 = AcpUsageTracker::default();
        sm5.reset_turn();
        let (sa5, sb5, sc5) = (sm5.begin_prompt(), sm5.begin_prompt(), sm5.begin_prompt());
        eq(
            fc_seq(
                &mut sm5,
                sb5,
                serde_json::json!({"_meta": {"costUsd": 0.02}}),
            ),
            0.02,
        );
        eq(
            fc_seq(
                &mut sm5,
                sa5,
                serde_json::json!({"_meta": {"totalCostUsd": 0.01}}),
            ),
            0.01,
        );
        eq(
            fc_seq(
                &mut sm5,
                sc5,
                serde_json::json!({"_meta": {"costUsd": 0.04}}),
            ),
            0.04,
        );

        // Explicit cumulative $0.0 is preserved on first report (streamed or final, with or without
        // tokens), while duplicate cost-only $0.0 snapshots are suppressed.
        let mut zs = AcpUsageTracker::default();
        assert_eq!(
            sc(&mut zs, serde_json::json!({"totalCostUsd": 0.0})),
            Some(0.0)
        );
        assert!(sc(&mut zs, serde_json::json!({"totalCostUsd": 0.0})).is_none());
        assert!(fc(&mut zs, serde_json::json!({"_meta": {"totalCostUsd": 0.0}})).is_none());
        let mut zf = AcpUsageTracker::default();
        let zf1 = zf
            .on_prompt_response(resp(serde_json::json!({
                "usage": {"inputTokens": 40, "outputTokens": 10},
                "_meta": {"totalCostUsd": 0.0}
            })))
            .unwrap();
        assert_eq!(
            (zf1.input_tokens, zf1.output_tokens, zf1.cost_usd),
            (Some(40), Some(10), Some(0.0))
        );
        assert!(fc(&mut zf, serde_json::json!({"_meta": {"totalCostUsd": 0.0}})).is_none());

        // Independent concurrent AGY prompt responses (no streaming) each count in full.
        let mut agy = AcpUsageTracker::default();
        let p = resp(serde_json::json!({"usage": {"inputTokens": 100, "outputTokens": 20}}));
        let (r1, r2) = (
            agy.on_prompt_response(p.clone()).unwrap(),
            agy.on_prompt_response(p).unwrap(),
        );
        assert_eq!(
            (
                r1.input_tokens,
                r1.output_tokens,
                r2.input_tokens,
                r2.output_tokens
            ),
            (Some(100), Some(20), Some(100), Some(20))
        );
    }
}
