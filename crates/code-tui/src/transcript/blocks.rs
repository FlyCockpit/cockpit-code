//! Computed, view-only grouping of consecutive tool-call entries.
//!
//! `Transcript.entries` stays flat so index-based search, scroll anchors
//! and selection keep working. In condensed mode a run of consecutive
//! `Tool`/`Pending` entries (with `Reasoning` between them) is drawn as
//! one collapsible block: while running it shows only the running call;
//! when finished it shows one summary line plus the rows that must stay
//! visible (errors, refused reviews, waiting-on-user, tamper flags,
//! edited files, subagents, pending scope requests). Expanding a block
//! (or verbose mode) renders the member entries verbatim.
use super::calls::{fmt_duration, key_arg, scope_result, tamper_flag};
use super::entry::Entry;
use super::{Rendered, SPINNER, Tool};
use crate::rows::{Meta, Row};
use crate::theme::theme;
use crate::wrap::truncate;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use std::time::Duration;
use unicode_width::UnicodeWidthStr;

/// One computed run of call entries, kept in entry order.
#[derive(Clone, Debug)]
pub struct Block {
    /// First entry index of the run.
    pub start: usize,
    /// Entry indices, oldest first.
    pub members: Vec<usize>,
    /// Fold key: the first call's id (pending id or index fallback).
    pub key: String,
}

/// Whether an entry takes part in a tool-call block.
fn is_block_entry(e: &Entry) -> bool {
    e.tool().is_some() || e.pending().is_some() || e.kind_is_reasoning()
}

/// The fold key of the block starting at `start`: the first call's id,
/// else the entry index for an id-less pending row.
fn block_key(entries: &[Entry], start: usize) -> String {
    for e in &entries[start..] {
        if let Some(t) = e.tool() {
            if !t.id.is_empty() {
                return t.id.clone();
            }
            break;
        }
        if let Some(p) = e.pending() {
            if !p.id.is_empty() {
                return p.id.clone();
            }
            break;
        }
        if e.tool().is_some() || e.pending().is_some() {
            break;
        }
    }
    format!("#{start}")
}

/// The block entry `i` belongs to, looking only at its neighbours: every
/// drawn row asks this.
pub fn block_at(entries: &[Entry], i: usize) -> Option<Block> {
    let run = |e: &&Entry| is_block_entry(e);
    let start = i + 1 - entries[..=i].iter().rev().take_while(run).count();
    let len = entries[start..].iter().take_while(run).count();
    let members = start..start + len;
    let has_call = entries[members.clone()]
        .iter()
        .any(|e| !e.kind_is_reasoning());
    (members.contains(&i) && has_call).then(|| Block {
        start,
        members: members.collect(),
        key: block_key(entries, start),
    })
}
/// All blocks in `entries`, oldest first.
/// A block is a maximal run of call/reasoning
/// entries containing at least one call; pure
/// reasoning runs stay ordinary entries.
pub fn compute_blocks(entries: &[Entry]) -> Vec<Block> {
    let mut blocks = vec![];
    let mut i = 0;
    while i < entries.len() {
        if !is_block_entry(&entries[i]) {
            i += 1;
            continue;
        }
        let start = i;
        let mut has_call = false;
        while i < entries.len() && is_block_entry(&entries[i]) {
            if entries[i].tool().is_some() || entries[i].pending().is_some() {
                has_call = true;
            }
            i += 1;
        }
        if has_call {
            let members = (start..i).collect();
            blocks.push(Block {
                start,
                members,
                key: block_key(entries, start),
            });
        }
    }
    blocks
}

/// Whether a finished call must stay visible in a closed block.
fn always_visible(tool: &Tool) -> bool {
    if tool.is_error {
        return true;
    }
    if tool.wait_from.is_some() {
        return true;
    }
    if matches!(tool.name.as_str(), "question" | "escalate")
        && tool.output.is_none()
        && tool.args["blocking"] != false
    {
        return true;
    }
    if let Some(r) = &tool.review
        && let Some((safe, _, _)) = &r.result
        && !safe
    {
        return true;
    }
    if tool
        .output
        .as_deref()
        .is_some_and(|o| tamper_flag(o).0.is_some())
    {
        return true;
    }
    // Whatever the tool is called: names can be configured, and an external
    // harness reports edits under its own.
    if !tool.edits.is_empty()
        || matches!(
            tool.name.as_str(),
            "harness.edit" | "harness.delete" | "harness.move"
        )
    {
        return true;
    }
    if matches!(tool.name.as_str(), "write" | "edit")
        && let Some((status, _)) = tool.output.as_deref().and_then(scope_result)
        && status != "applied"
    {
        return true;
    }
    tool.name == "task" && tool.child.is_some()
}

/// The last errored member, if any.
fn last_error<'a>(tools: &[&'a Tool]) -> Option<&'a Tool> {
    tools.iter().copied().rfind(|t| t.is_error)
}

/// One-line head of an error output (first non-empty line).
fn error_head(tool: &Tool) -> String {
    let out = tool.output.as_deref().unwrap_or_default();
    let out = out.strip_prefix("Error: ").unwrap_or(out);
    out.lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or_default()
        .trim()
        .to_string()
}

/// Short review state of a running call (empty when none).
fn review_state(tool: &Tool) -> String {
    let Some(r) = &tool.review else {
        return String::new();
    };
    match &r.result {
        None => {
            format!("reviewing with {}…", r.model)
        }
        Some((true, _, _)) => "✓ safe".to_string(),
        Some((false, verdict, _)) if verdict == "timeout" => "✗ review timed out".to_string(),
        Some((false, verdict, _)) => {
            format!("✗ {verdict}")
        }
    }
}

/// The agent's plain-words description of a shell/script call.
fn planned_desc(tool: &Tool) -> Option<String> {
    if matches!(tool.name.as_str(), "shell" | "script") {
        tool.args["description"]
            .as_str()
            .map(str::to_string)
            .filter(|s| !s.trim().is_empty())
    } else {
        None
    }
}

/// Running calls of the block, in order.
fn running_tools<'a>(entries: &'a [Entry], block: &Block) -> Vec<&'a Tool> {
    block
        .members
        .iter()
        .filter_map(|&i| entries[i].tool())
        .filter(|t| t.output.is_none())
        .collect()
}

/// Total run time of finished calls in the block.
fn total_time(tools: &[&Tool]) -> Duration {
    tools
        .iter()
        .filter(|t| t.output.is_some())
        .map(|t| t.run_time())
        .sum()
}

/// The collapsed summary rows of a block: a running block shows its
/// running call(s); a finished block shows one line plus every
/// always-visible member row.
fn summary_rows(
    entries: &[Entry],
    block: &Block,
    edits: (usize, usize),
    width: usize,
    tick: usize,
) -> Vec<Row> {
    let t = theme();
    let marker = "▸";
    let tools: Vec<&Tool> = block
        .members
        .iter()
        .filter_map(|&i| entries[i].tool())
        .collect();
    let running = running_tools(entries, block);
    let mut out: Vec<Row> = vec![];
    let head_meta = Meta::header(2);
    if !running.is_empty() {
        // One row per running call.
        for (k, tool) in running.iter().enumerate() {
            let m = if k == 0 {
                head_meta.clone()
            } else {
                Meta::gutter(2)
            };
            let mut spans = vec![
                Span::styled(
                    format!("  {} ", SPINNER[tick % SPINNER.len()]),
                    Style::default().fg(t.yellow),
                ),
                Span::styled(format!("{} ", tool.name), t.bold()),
            ];
            let desc = planned_desc(tool);
            let key = key_arg(tool);
            let mut tail = String::new();
            if tool.name == "task"
                && let Some(c) = &tool.child
            {
                tail.push_str(&format!(" · {} {}", c.label, c.status));
            }
            let waiting_on_user = (tool.wait_from.is_some() && tool.duration.is_none())
                || (matches!(tool.name.as_str(), "question" | "escalate")
                    && tool.output.is_none()
                    && tool.args["blocking"] != false);
            if waiting_on_user {
                tail.push_str(" · waiting on you");
            }
            let rs = review_state(tool);
            if !rs.is_empty() {
                tail.push_str(&format!(" · {rs}"));
            }
            tail.push_str(&format!(" · {}", fmt_duration(tool.run_time())));
            let fixed = 2 + 1 + tool.name.width() + 1 + tail.width();
            let room = width.saturating_sub(fixed + 2).max(8);
            if let Some(d) = &desc {
                // The separator takes 3 columns; keep the command
                // at least half of the room at narrow widths.
                let dw = (room / 2).min(d.width());
                let d = truncate(d, dw);
                let kr = room.saturating_sub(d.width() + 3).max(8);
                spans.push(Span::styled(format!("{d} · "), Style::default().fg(t.link)));
                spans.push(Span::styled(truncate(&key, kr), t.muted()));
            } else {
                spans.push(Span::styled(truncate(&key, room), t.muted()));
            }
            spans.push(Span::styled(tail, t.faint()));
            out.push((Line::from(spans), m));
        }
        if running.len() < tools.len() {
            let done = tools.len() - running.len();
            let what = format!(
                "  {marker} {} tool call{} · {} done",
                tools.len(),
                if tools.len() == 1 { "" } else { "s" },
                done
            );
            out.insert(
                0,
                (Line::from(Span::styled(what, t.faint())), head_meta.clone()),
            );
        }
        return out;
    }
    out.push(finished_head(&tools, edits, marker, width, head_meta));
    out
}

/// The one-line head of a finished block: call count, total time, the
/// last failure, edit counts. Truncated to the width so a narrow view
/// cuts the tail visibly instead of overflowing.
fn finished_head(
    tools: &[&Tool],
    edits: (usize, usize),
    marker: &str,
    width: usize,
    head_meta: Meta,
) -> Row {
    let t = theme();
    let total = total_time(tools);
    let mut text = format!(
        "  {marker} {} tool call{} · {}",
        tools.len(),
        if tools.len() == 1 { "" } else { "s" },
        fmt_duration(total)
    );
    if let Some(e) = last_error(tools) {
        let n = tools.iter().filter(|x| x.is_error).count();
        let head_room = width.saturating_sub(2 + text.width() + 30).clamp(8, 60);
        text.push_str(&format!(
            " · {} failed: {}",
            n,
            truncate(&error_head(e), head_room)
        ));
    }
    if edits.0 > 0 {
        text.push_str(&format!(" · +{}", edits.0));
    }
    if edits.1 > 0 {
        text.push_str(&format!(" -{}", edits.1));
    }
    let color = if last_error(tools).is_some() {
        Style::default().fg(t.red)
    } else {
        t.faint()
    };
    let text = truncate(&text, width.saturating_sub(1));
    (Line::from(Span::styled(text, color)), head_meta)
}

/// Whether a closed block draws this member's own rows: a call that must stay
/// visible, or one the model is still writing.
pub fn stays_visible(entry: &Entry, no_calls: bool) -> bool {
    match (entry.tool(), entry.pending()) {
        (Some(tool), _) => tool.output.is_some() && always_visible(tool),
        (_, Some(pending)) => no_calls || pending.abandoned.is_none(),
        _ => false,
    }
}

/// How many rows [`block_rows`] draws. Every redraw asks this for the whole
/// transcript, so a finished block answers from its members' cached heights.
pub fn block_height(
    entries: &mut [Entry],
    block: &Block,
    open: bool,
    width: usize,
    tick: usize,
) -> usize {
    let finished = |e: &Entry| e.tool().is_none_or(|t| t.output.is_some());
    let has_call = block.members.iter().any(|&i| entries[i].tool().is_some());
    if !open && !(has_call && block.members.iter().all(|&i| finished(&entries[i]))) {
        return block_rows(entries, block, open, width, tick).lines.len();
    }
    let mut rows = 1;
    for &i in &block.members {
        if open {
            rows += entries[i].height_view(width, tick, true);
        } else if stays_visible(&entries[i], false) {
            rows += entries[i].height(width, tick);
        }
    }
    rows
}

/// The rows of a block as drawn at the head entry: summary rows (in
/// `heads`) plus member rows, each tagged with its owning
/// `(entry, row)`. Open blocks render members expanded *without*
/// persisting that (see [`Entry::render_view`]), so verbose mode still
/// shows each member with its own fold state.
pub fn block_rows(
    entries: &mut [Entry],
    block: &Block,
    open: bool,
    width: usize,
    tick: usize,
) -> Rendered {
    let edits = block.members.iter().fold((0, 0), |(a, r), &i| {
        let (added, removed) = entries[i].edit_counts();
        (a + added, r + removed)
    });
    let tools: Vec<&Tool> = block
        .members
        .iter()
        .filter_map(|&i| entries[i].tool())
        .collect();
    if open {
        let mut r = Rendered::default();
        // A ▾ head row keeps the block collapsible by mouse and keyboard.
        let head = finished_head(&tools, edits, "▾", width, Meta::header(2));
        r.owners.push(Some((block.start, 0)));
        r.heads.push(r.lines.len());
        r.lines.push(head.0);
        r.meta.push(head.1);
        for &i in &block.members {
            let m = entries[i].render_view(width, tick, true);
            if let Some(b) = m.boxinfo {
                r.boxes.push((i, b));
            }
            for j in 0..m.lines.len() {
                r.owners.push(Some((i, j)));
            }
            r.lines.extend(m.lines);
            r.meta.extend(m.meta);
        }
        return r;
    }
    // Before the first call runs, only its pending row is drawn.
    let summary = if tools.is_empty() {
        vec![]
    } else {
        summary_rows(entries, block, edits, width, tick)
    };
    let summary_len = summary.len();
    let mut r = Rendered::default();
    // Summary rows belong to the block head a click toggles.
    for (line, meta) in summary {
        r.owners.push(Some((block.start, r.lines.len())));
        r.lines.push(line);
        r.meta.push(meta);
    }
    r.heads = (0..summary_len).collect();
    // What must stay visible is drawn even while siblings are still running.
    for &i in &block.members {
        if !stays_visible(&entries[i], summary_len == 0) {
            continue;
        }
        let m = entries[i].render(width, tick).clone();
        if let Some(b) = m.boxinfo {
            r.boxes.push((i, b));
        }
        for j in 0..m.lines.len() {
            r.owners.push(Some((i, j)));
        }
        r.lines.extend(m.lines);
        r.meta.extend(m.meta);
    }
    r
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::transcript::{Kind, Transcript};
    use code_config::ToolView;

    fn shell(id: &str, cmd: &str) -> Tool {
        Tool {
            id: id.into(),
            name: "shell".into(),
            args: serde_json::json!({ "command": cmd }),
            output: None,
            is_error: false,
            started: std::time::Instant::now(),
            duration: None,
            replayed: false,
            child: None,
            review: None,
            inner: vec![],
            edits: vec![],
            variation_notes: vec![],
            moved: None,
            waited: Duration::ZERO,
            wait_from: None,
            local: false,
        }
    }

    #[test]
    fn a_block_answers_its_place_and_height_like_the_full_drawing() {
        let mut tr = Transcript::default();
        let edit = |id: &str| {
            let mut t = shell(id, "");
            t.name = "edit".into();
            t.args = serde_json::json!({"path": "a.rs", "old_string": "x", "new_string": "y"});
            t
        };
        let boxed_done = |mut t: Tool, is_error: bool| {
            t.output = Some("Error: broken".into());
            t.is_error = is_error;
            Box::new(t)
        };
        tr.push(Kind::Reasoning("alone".into()));
        tr.push(Kind::Assistant("first".into()));
        tr.push(Kind::Reasoning("think".into()));
        tr.push(Kind::Tool(boxed_done(shell("a", "ls"), false)));
        tr.push(Kind::Tool(boxed_done(shell("b", "ls"), true)));
        tr.push(Kind::Tool(boxed_done(edit("c"), false)));
        tr.push(Kind::Assistant("second".into()));
        tr.push(Kind::Tool(boxed_done(shell("d", "ls"), false)));
        tr.push(Kind::Tool(Box::new(shell("e", "sleep 9"))));
        let all = compute_blocks(&tr.entries);
        assert_eq!(all.len(), 2);
        for i in 0..tr.len() {
            let found = block_at(&tr.entries, i).map(|b| (b.start, b.members, b.key));
            let expected = all.iter().find(|b| b.members.contains(&i));
            let expected = expected.map(|b| (b.start, b.members.clone(), b.key.clone()));
            assert_eq!(found, expected, "entry {i}");
        }
        for b in &all {
            for open in [false, true] {
                let rows = block_rows(&mut tr.entries, b, open, 60, 0).lines.len();
                assert_eq!(block_height(&mut tr.entries, b, open, 60, 0), rows);
            }
        }
        for open in [false, true] {
            if open {
                tr.toggle_block("a");
            }
            let drawn: Vec<usize> = (0..tr.len())
                .map(|i| tr.rows_at(i, 60, 0).lines.len())
                .collect();
            assert_eq!(tr.heights(60, 0), drawn);
        }
    }

    #[test]
    fn a_closed_block_shows_edits_of_any_tool_and_skips_what_it_only_counts() {
        let mut tr = Transcript::default();
        let mut push = |id: &str, name: &str| {
            let mut t = shell(id, "");
            t.name = name.into();
            t.output = Some("ok".into());
            tr.push(Kind::Tool(Box::new(t)));
        };
        push("a", "read");
        push("b", "read");
        push("c", "harness.edit");
        let drawn = |tr: &Transcript| (0..3).map(|i| tr.is_drawn(i)).collect::<Vec<_>>();
        assert_eq!(drawn(&tr), [true, false, true]);
        // What a search opened, leaving the search closes again.
        assert!(tr.open_earlier(1));
        assert_eq!(drawn(&tr), [true, true, true]);
        tr.collapse(1);
        assert_eq!(drawn(&tr), [true, false, true]);
    }

    fn flat(tr: &mut Transcript) -> Vec<String> {
        let mut out = vec![];
        for i in 0..tr.len() {
            let r = tr.rows_at(i, 100, 0);
            if r.lines.is_empty() {
                continue;
            }
            for l in &r.lines {
                out.push(
                    l.spans
                        .iter()
                        .map(|s| s.content.as_ref())
                        .collect::<String>(),
                );
            }
        }
        out
    }

    #[test]
    fn running_block_shows_only_running_calls() {
        let mut tr = Transcript::default();
        tr.push(Kind::User("go".into()));
        tr.tool_start(
            "a".into(),
            "shell".into(),
            serde_json::json!({
                "command": "cargo build",
                "description": "build the workspace"
            }),
        );
        tr.tool_start(
            "b".into(),
            "read".into(),
            serde_json::json!({ "path": "src/lib.rs" }),
        );
        tr.tool_end("b", "ok".into(), false, Default::default());
        assert_eq!(tr.blocks().len(), 1);
        let lines = flat(&mut tr);
        let joined = lines.join("\n");
        // The running shell call, with the description beside the command.
        assert!(joined.contains("cargo build"), "{joined}");
        assert!(joined.contains("build the workspace"), "{joined}");
        // The finished read call is folded away (count row shows it).
        assert!(!joined.contains("src/lib.rs"), "{joined}");
        assert!(joined.contains("2 tool calls"), "{joined}");
    }

    #[test]
    fn finished_block_is_one_summary_line() {
        let mut tr = Transcript::default();
        tr.tool_start(
            "a".into(),
            "read".into(),
            serde_json::json!({ "path": "a.rs" }),
        );
        tr.tool_end("a", "contents".into(), false, Default::default());
        tr.tool_start(
            "b".into(),
            "grep".into(),
            serde_json::json!({ "pattern": "x" }),
        );
        tr.tool_end("b", "match".into(), false, Default::default());
        let lines = flat(&mut tr);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("2 tool calls"));
        assert!(lines[0].contains("▸"));
        // Expanding shows the verbatim rows.
        let key = tr.blocks()[0].key.clone();
        assert!(tr.toggle_block(&key));
        let lines = flat(&mut tr);
        assert!(lines.iter().any(|l| l.contains("a.rs")));
        assert!(lines.iter().any(|l| l.contains("match")));
    }

    #[test]
    fn failed_and_refused_calls_stay_visible() {
        let mut tr = Transcript::default();
        tr.tool_start(
            "a".into(),
            "shell".into(),
            serde_json::json!({ "command": "false" }),
        );
        tr.tool_end(
            "a",
            "Error: exit: 1\nstdout:\nboom".into(),
            true,
            Default::default(),
        );
        tr.tool_start(
            "b".into(),
            "shell".into(),
            serde_json::json!({ "command": "rm -rf /" }),
        );
        tr.review(
            "b",
            "safety".into(),
            None,
            Some((false, "refused".into(), "dangerous".into())),
            Some(Duration::from_secs(1)),
        );
        tr.tool_end("b", "no".into(), true, Default::default());
        let lines = flat(&mut tr);
        let joined = lines.join("\n");
        assert!(joined.contains("2 tool calls"), "{joined}");
        assert!(joined.contains("2 failed"), "{joined}");
        // The refused review's row is kept verbatim.
        assert!(joined.contains("refused"), "{joined}");
        // The block still ends in one line (plus the visible error rows).
        assert!(lines[0].contains("failed:"));
    }

    #[test]
    fn edit_blocks_show_diff_counts() {
        let mut tr = Transcript::default();
        tr.tool_start(
            "a".into(),
            "edit".into(),
            serde_json::json!({
                "path": "lib.rs",
                "old_string": "old line\n",
                "new_string": "new line\nnewer\n"
            }),
        );
        tr.tool_end("a", "applied".into(), false, Default::default());
        let lines = flat(&mut tr);
        assert!(lines[0].contains("+2"), "{lines:?}");
        assert!(lines[0].contains("-1"), "{lines:?}");
    }

    #[test]
    fn waiting_and_subagent_rows_stay_visible() {
        let mut tr = Transcript::default();
        // A question waiting on the user.
        tr.tool_start(
            "q".into(),
            "question".into(),
            serde_json::json!({ "text": "Continue?", "blocking": true }),
        );
        // A task row with a linked child.
        tr.tool_start(
            "t".into(),
            "task".into(),
            serde_json::json!({ "prompt": "go go", "title": "worker" }),
        );
        tr.link_task(
            1,
            crate::transcript::ChildLink {
                id: "child1".into(),
                label: "worker".into(),
                status: "running".into(),
                follow_up: false,
            },
        );
        let lines = flat(&mut tr);
        let joined = lines.join("\n");
        assert!(joined.contains("Continue?"), "{joined}");
        assert!(joined.contains("worker"), "{joined}");
        assert!(joined.contains("running"), "{joined}");
    }

    #[test]
    fn scope_request_rows_stay_visible() {
        let mut tr = Transcript::default();
        tr.tool_start(
            "a".into(),
            "write".into(),
            serde_json::json!({ "path": "/etc/hosts", "content": "x" }),
        );
        tr.tool_end(
            "a",
            "{\"requestId\":\"r1\",\"owner\":\"root\",\"status\":\"pending\",\"applied\":false}"
                .into(),
            false,
            Default::default(),
        );
        let lines = flat(&mut tr);
        let joined = lines.join("\n");
        assert!(joined.contains("requested from"), "{joined}");
        assert!(joined.contains("not applied"), "{joined}");
    }

    #[test]
    fn tamper_flag_rows_stay_visible() {
        let mut tr = Transcript::default();
        tr.tool_start(
            "a".into(),
            "shell".into(),
            serde_json::json!({ "command": "make" }),
        );
        tr.tool_end("a",
            "ok [REVIEWER-GUIDANCE TAMPER: file changed without a user-approved write; reverted; approval asked]"
            .into(), false, Default::default());
        let lines = flat(&mut tr);
        let joined = lines.join("\n");
        assert!(joined.contains("reviewer guidance"), "{joined}");
    }

    #[test]
    fn verbose_mode_renders_every_call() {
        let mut tr = Transcript::default();
        tr.tool_start(
            "a".into(),
            "read".into(),
            serde_json::json!({ "path": "a.rs" }),
        );
        tr.tool_end("a", "A".into(), false, Default::default());
        tr.tool_start(
            "b".into(),
            "read".into(),
            serde_json::json!({ "path": "b.rs" }),
        );
        tr.tool_end("b", "B".into(), false, Default::default());
        tr.set_mode(ToolView::Verbose);
        assert!(tr.blocks().is_empty());
        let lines = flat(&mut tr);
        assert!(lines.iter().any(|l| l.contains("a.rs")));
        assert!(lines.iter().any(|l| l.contains("b.rs")));
    }

    #[test]
    fn narrow_width_keeps_counts_and_failure_readable() {
        let mut tr = Transcript::default();
        tr.tool_start(
            "a".into(),
            "read".into(),
            serde_json::json!({ "path": "a.rs" }),
        );
        tr.tool_end("a", "ok".into(), false, Default::default());
        tr.tool_start(
            "b".into(),
            "shell".into(),
            serde_json::json!({ "command": "false" }),
        );
        tr.tool_end("b", "Error: exit: 1".into(), true, Default::default());
        for w in [40usize, 60, 100] {
            let r = tr.rows_at(0, w, 0);
            assert_eq!(r.lines.len(), r.meta.len());
            assert_eq!(r.lines.len(), r.owners.len());
            let lines = &r.lines;
            let head: String = lines[0].spans.iter().map(|s| s.content.as_ref()).collect();
            let used: usize = lines[0].spans.iter().map(|s| s.content.width()).sum();
            assert!(used <= w, "width {w}: head '{head}' is {used} wide");
            assert!(head.contains("2 tool calls"), "{head}");
            assert!(head.contains("failed"), "{head}");
        }
    }

    #[test]
    fn choosing_the_condensed_view_closes_blocks_opened_by_hand() {
        let mut tr = Transcript::default();
        for id in ["a", "b"] {
            tr.tool_start(
                id.into(),
                "read".into(),
                serde_json::json!({ "path": format!("{id}.rs") }),
            );
            tr.tool_end(id, "text".into(), false, Default::default());
        }
        let closed = flat(&mut tr);
        let key = tr.blocks()[0].key.clone();
        assert!(tr.toggle_block(&key));
        assert_ne!(flat(&mut tr), closed);
        tr.set_mode(ToolView::Condensed);
        assert_eq!(flat(&mut tr), closed);
    }

    #[test]
    fn search_in_closed_block_opens_it() {
        let mut tr = Transcript::default();
        tr.tool_start(
            "a".into(),
            "read".into(),
            serde_json::json!({ "path": "needle.rs" }),
        );
        tr.tool_end("a", "text".into(), false, Default::default());
        tr.tool_start(
            "b".into(),
            "read".into(),
            serde_json::json!({ "path": "other.rs" }),
        );
        tr.tool_end("b", "text".into(), false, Default::default());
        // The match is inside the closed block: search finds it (the
        // member rows are rendered for matching) and opens the block.
        let matches = tr.search("needle", 100, 0);
        assert!(!matches.is_empty());
        let (mi, _) = matches[0];
        assert!(tr.open_earlier(mi));
        let lines = flat(&mut tr);
        assert!(lines.iter().any(|l| l.contains("needle.rs")));
    }

    #[test]
    fn assistant_text_ends_a_block_and_pure_reasoning_stays() {
        let mut tr = Transcript::default();
        tr.tool_start(
            "a".into(),
            "read".into(),
            serde_json::json!({ "path": "a.rs" }),
        );
        tr.tool_end("a", "ok".into(), false, Default::default());
        tr.append_text("Here is what I found.");
        tr.append_reasoning("thinking about it");
        assert_eq!(tr.blocks().len(), 1);
        assert_eq!(tr.blocks()[0].members, vec![0]);
    }

    #[test]
    fn block_rows_carry_their_member_owner_not_the_head() {
        // The finding: a finished read (1 row) followed by a failed shell
        // drew every block row as if it belonged to the read head, so
        // meta[1] indexed past the head's 1-row render.
        let mut tr = Transcript::default();
        tr.tool_start(
            "a".into(),
            "read".into(),
            serde_json::json!({ "path": "a.rs" }),
        );
        tr.tool_end("a", "ok".into(), false, Default::default());
        tr.tool_start(
            "b".into(),
            "shell".into(),
            serde_json::json!({ "command": "false" }),
        );
        tr.tool_end(
            "b",
            "Error: exit 1\nstdout:\nboom".into(),
            true,
            Default::default(),
        );
        for w in [40usize, 100] {
            let r = tr.rows_at(0, w, 0);
            assert_eq!(r.lines.len(), r.meta.len(), "width {w}");
            assert_eq!(r.lines.len(), r.owners.len(), "width {w}");
            // Every owner is a real member of the block, never an
            // out-of-range index into the head's own render.
            for (owner, meta) in r.owners.iter().zip(r.meta.iter()) {
                let (oi, _oj) = owner.expect("block rows carry owners");
                assert!(oi == 0 || oi == 1, "owner {oi:?} outside the block");
                assert!(tr.entry(oi).is_some(), "owner entry {oi:?} does not exist");
                let _ = meta;
            }
            // The error row belongs to the shell member, not the head.
            let err_rows: Vec<_> = r
                .owners
                .iter()
                .enumerate()
                .filter(|(_, o)| **o == Some((1, 0)))
                .collect();
            assert!(!err_rows.is_empty(), "the shell row must be drawn");
        }
    }

    #[test]
    fn two_parallel_running_calls_render_two_rows_without_panicking() {
        let mut tr = Transcript::default();
        tr.tool_start(
            "a".into(),
            "shell".into(),
            serde_json::json!({ "command": "sleep 1" }),
        );
        tr.tool_start(
            "b".into(),
            "shell".into(),
            serde_json::json!({ "command": "sleep 2" }),
        );
        let r = tr.rows_at(0, 100, 0);
        assert_eq!(r.lines.len(), r.meta.len());
        assert_eq!(r.lines.len(), r.owners.len());
        // One row per running call, and every row is a real row of a
        // real entry (the old head-attribution panicked on meta[1]).
        assert!(r.lines.len() >= 2, "one row per running call");
        for (owner, _) in r.owners.iter().zip(r.meta.iter()) {
            let (oi, _) = owner.expect("owner");
            assert!(tr.entry(oi).is_some(), "owner {oi} exists");
        }
    }

    #[test]
    fn running_block_keeps_a_finished_error_visible() {
        let mut tr = Transcript::default();
        tr.tool_start(
            "a".into(),
            "shell".into(),
            serde_json::json!({ "command": "false" }),
        );
        tr.tool_end("a", "Error: exit 1".into(), true, Default::default());
        tr.tool_start(
            "b".into(),
            "shell".into(),
            serde_json::json!({ "command": "sleep 5" }),
        );
        let lines: Vec<String> = {
            let r = tr.rows_at(0, 100, 0);
            r.lines
                .iter()
                .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
                .collect()
        };
        let joined = lines.join("\n");
        assert!(joined.contains("exit 1"), "{joined}");
    }

    #[test]
    fn opening_a_block_does_not_persist_member_expansion() {
        let mut tr = Transcript::default();
        tr.tool_start(
            "a".into(),
            "read".into(),
            serde_json::json!({ "path": "a.rs" }),
        );
        tr.tool_end("a", "secret-output".into(), false, Default::default());
        // Expanded block: the body shows.
        let key = tr.blocks()[0].key.clone();
        assert!(tr.toggle_block(&key));
        let open: Vec<String> = {
            let r = tr.rows_at(0, 100, 0);
            r.lines
                .iter()
                .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
                .collect()
        };
        assert!(open.join("\n").contains("secret-output"), "{open:?}");
        // Verbose (today's view) shows the member collapsed again: the
        // expansion was view-only, not persisted.
        tr.set_mode(ToolView::Verbose);
        let verbose: Vec<String> = {
            let r = tr.rows_at(0, 100, 0);
            r.lines
                .iter()
                .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
                .collect()
        };
        assert!(!verbose.join("\n").contains("secret-output"), "{verbose:?}");
    }

    #[test]
    fn search_goto_resolves_to_the_drawn_row_inside_the_block() {
        let mut tr = Transcript::default();
        tr.tool_start(
            "a".into(),
            "read".into(),
            serde_json::json!({ "path": "needle.rs" }),
        );
        tr.tool_end("a", "text".into(), false, Default::default());
        tr.tool_start(
            "b".into(),
            "grep".into(),
            serde_json::json!({ "pattern": "x" }),
        );
        tr.tool_end("b", "match".into(), false, Default::default());
        // Search matches the member's opened-block rendering...
        let matches = tr.search("match", 100, 0);
        assert_eq!(matches, vec![(1, 1)]);
        // ...and once the block is open (search_show opens it), the
        // (member, row) maps back to a drawn row of the block.
        let key = tr.blocks()[0].key.clone();
        assert!(tr.toggle_block(&key));
        let (group, pos) = tr.drawn_offset(1, 1, 100, 0).expect("drawn");
        assert_eq!(group, 0);
        let r = tr.rows_at(0, 100, 0);
        assert_eq!(
            r.owners.get(pos),
            Some(&Some((1, 1))),
            "drawn_offset must land on the grep output row"
        );
    }

    #[test]
    fn drawn_resolves_block_members_to_their_own_rows() {
        let mut tr = Transcript::default();
        tr.tool_start(
            "a".into(),
            "read".into(),
            serde_json::json!({ "path": "a.rs" }),
        );
        tr.tool_end("a", "ok".into(), false, Default::default());
        tr.tool_start(
            "b".into(),
            "shell".into(),
            serde_json::json!({ "command": "false" }),
        );
        tr.tool_end("b", "Error: exit 1".into(), true, Default::default());
        // The drawn row that shows the error is owned by the shell entry.
        let r = tr.rows_at(0, 100, 0);
        let err_index = r
            .lines
            .iter()
            .rposition(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
                    .contains("exit 1")
            })
            .expect("error row drawn");
        let (oi, oj) = r.owners[err_index].expect("owner");
        assert_eq!(oi, 1, "the error row belongs to the shell member");
        let (roi, roj, _, _) = tr.drawn(0, err_index, 100, 0).expect("drawn");
        assert_eq!((roi, roj), (oi, oj));
    }

    #[test]
    fn pending_rows_join_the_block() {
        let mut tr = Transcript::default();
        tr.tool_delta(
            0,
            Some("x".into()),
            Some("shell".into()),
            "{\"command\": \"sleep 1\"",
        );
        assert_eq!(tr.blocks().len(), 1);
        let lines = flat(&mut tr);
        let joined = lines.join("\n");
        assert!(joined.contains("sleep 1"), "{joined}");
    }
}
