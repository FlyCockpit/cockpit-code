//! The queue box: messages typed while the viewed agent works,
//! each with three class buttons (next turn, steer, interrupt = send now;
//! the selected one coloured), edit and cancel (adapted from
//! FlyCockpit's Cockpit). The engine adapter owns the queue; this module only shows and edits it.
use super::*;
use crate::engine::{QueueClass, QueueOutcome, Queued};
use crate::ui::QAct;
use unicode_width::UnicodeWidthStr;

/// Queue rows the box shows before it scrolls.
pub(super) const QUEUE_ROWS: usize = 4;

pub(super) fn class_color(class: QueueClass) -> Color {
    let t = theme();
    match class {
        QueueClass::NextTurn => t.fog,
        QueueClass::Steer => t.yellow,
        QueueClass::Interrupt => t.red,
    }
}

impl QAct {
    fn label(self) -> &'static str {
        match self {
            QAct::Set(QueueClass::NextTurn) => "[next turn]",
            QAct::Set(QueueClass::Steer) => "[steer]",
            QAct::Set(QueueClass::Interrupt) => "[interrupt]",
            QAct::SendNow => "[send now]",
            QAct::Edit => "[edit]",
            QAct::Cancel => "[x]",
            QAct::Toggle => "",
        }
    }
}

impl App {
    /// The agent the composer and the queue box address.
    pub(super) fn queue_agent(&self) -> String {
        self.view.clone().unwrap_or_else(|| "root".into())
    }

    pub(super) fn queue_items(&self) -> Vec<Queued> {
        self.engine.queued(&self.queue_agent())
    }

    /// Rows the box takes above the rule (its top border plus its rows).
    pub(super) fn queue_height(&self) -> u16 {
        let n = self.queue_items().len();
        if n == 0 {
            0
        } else {
            1 + n.min(QUEUE_ROWS) as u16
        }
    }

    /// The engine's queue changed: keep focus and scroll valid.
    pub(super) fn queue_changed(&mut self) {
        let items = self.queue_items();
        if let Some(id) = self.queue_focus
            && !items.iter().any(|q| q.id == id)
        {
            self.queue_focus = None;
        }
        let max = items.len().saturating_sub(QUEUE_ROWS);
        self.queue_scroll = self.queue_scroll.min(max);
        self.dirty = true;
    }

    /// Queue `text` for the viewed agent with its default class (or the
    /// class of the message being edited).
    pub(super) fn enqueue(&mut self, text: String) {
        let agent = self.queue_agent();
        if self
            .queue_edit
            .as_ref()
            .is_some_and(|(q, _)| q.agent == agent)
            && let Some((mut item, at)) = self.queue_edit.take()
        {
            item.text = text.clone();
            let class = item.class;
            let effect = self.engine.queue_retry_effect(&agent, class);
            if let Err(e) = self.engine.requeue(item, at) {
                self.composer.set_wire(&text);
                self.composer.edited();
                self.queue_changed();
                return self.hint(e);
            }
            self.queue_changed();
            self.queue_scroll = at.saturating_sub(QUEUE_ROWS - 1);
            return self.hint(format!("{} · {effect}", class.label()));
        }
        let class = self.engine.queue_class(&agent, self.catalog.queue_default);
        let effect = self.engine.queue_retry_effect(&agent, class);
        match self.engine.queue_message(&agent, text.clone(), class) {
            Ok(QueueOutcome::Held(_)) => {
                // The box follows its newest message.
                self.queue_scroll = usize::MAX;
                if agent == "root"
                    && class != QueueClass::Interrupt
                    && let Some((harness, false)) = self.engine.root_harness_live_steer_status()
                {
                    self.hint(format!("queued: {harness} cannot take input mid-turn"));
                } else {
                    self.hint(format!(
                        "queued · {} · {effect} · enter again escalates",
                        class.label()
                    ));
                }
            }
            Err(e) => {
                self.composer.set_wire(&text);
                self.composer.edited();
                self.hint(e);
            }
        }
        self.queue_changed();
    }

    /// Enter on an empty composer: escalate the most recent queued message
    /// (next turn → steer → interrupt). False when nothing is queued.
    pub(super) fn escalate_last(&mut self) -> bool {
        let Some(last) = self.queue_items().pop() else {
            return false;
        };
        let next = if last.agent == "root"
            && last.class == QueueClass::NextTurn
            && matches!(
                self.engine.root_harness_live_steer_status(),
                Some((_, false))
            ) {
            Some(QueueClass::Interrupt)
        } else {
            last.class.escalated()
        };
        match next {
            Some(class) => self.set_class(last.id, class),
            None => self.hint(format!(
                "already interrupt · {}",
                self.engine.queue_effect(&last.agent, QueueClass::Interrupt)
            )),
        }
        true
    }

    fn set_class(&mut self, id: u64, class: QueueClass) {
        let agent = self.queue_agent();
        let effect = self.engine.queue_retry_effect(&agent, class);
        match self.engine.reclassify(id, class) {
            Ok(()) => {
                self.hint(format!("{} · {effect}", class.label()));
            }
            Err(e) => self.hint(e),
        }
        self.queue_changed();
    }

    pub(super) fn queue_act(&mut self, id: u64, act: QAct) {
        let Some(item) = self.queue_items().into_iter().find(|q| q.id == id) else {
            return self.queue_changed();
        };
        match act {
            QAct::Set(class) if class == item.class => {
                let effect = self.engine.queue_effect(&item.agent, class);
                self.hint(format!("{} · {effect}", class.label()));
            }
            QAct::Set(class) => self.set_class(id, class),
            QAct::SendNow => self.set_class(id, QueueClass::Interrupt),
            QAct::Toggle => self.set_class(id, item.class.toggled()),
            QAct::Edit => self.edit_queued(id),
            QAct::Cancel => {
                match self.engine.unqueue(id) {
                    Ok(Some(_)) => self.hint("queued message removed"),
                    Ok(None) => {}
                    Err(e) => self.hint(e),
                }
                self.queue_changed();
            }
        }
    }

    /// Move a queued message back into the composer; enter re-queues it
    /// in its place with its class.
    fn edit_queued(&mut self, id: u64) {
        if !self.composer.is_empty() {
            return self.hint("send or clear the draft before editing a queued message");
        }
        if self.engine.agents().iter().any(|agent| {
            agent.status == "killed"
                && self
                    .engine
                    .queued(&agent.id)
                    .iter()
                    .any(|item| item.id == id)
        }) {
            return self.hint("this recipient was stopped · delete the queued message or ask its parent for a new task");
        }
        match self.engine.unqueue_for_edit(id) {
            Ok(Some((item, at))) => {
                self.composer.set_wire(&item.text);
                self.composer.edited();
                self.queue_edit = Some((item, at));
                self.queue_focus = None;
                self.hint("editing a queued message · enter puts it back");
            }
            Ok(None) => {}
            Err(e) => self.hint(e),
        }
        self.queue_changed();
    }

    pub(super) fn steer_command(&mut self, arg: &str) {
        let mut parts = arg.split_whitespace();
        let sub = parts.next().unwrap_or("list");
        let id = parts.next().unwrap_or("");
        match sub {
            "list" | "status" => {
                let pending = self.engine.indeterminate_steers();
                if pending.is_empty() {
                    self.hint("no indeterminate mid-turn steers waiting");
                    return;
                }
                let summary: Vec<String> = pending
                    .iter()
                    .map(|s| {
                        let short = s.steer_id.get(..8).unwrap_or(&s.steer_id);
                        format!("{short} ({}): {}", s.harness, truncate(&s.text, 48))
                    })
                    .collect();
                self.hint(format!(
                    "indeterminate steers: {} · run /steer resend [id] or /steer dismiss [id]",
                    summary.join("; ")
                ));
            }
            "resend" => match self.engine.resolve_indeterminate_steer(
                id,
                code_engine::schema::IndeterminateSteerResolution::Resend,
            ) {
                Ok(_) => {
                    self.queue_changed();
                    self.hint("indeterminate steer queued to resend");
                }
                Err(e) => self.hint(e),
            },
            "dismiss" => match self.engine.resolve_indeterminate_steer(
                id,
                code_engine::schema::IndeterminateSteerResolution::Dismiss,
            ) {
                Ok(_) => {
                    self.queue_changed();
                    self.hint("indeterminate steer dismissed");
                }
                Err(e) => self.hint(e),
            },
            other => {
                self.hint(format!(
                    "unknown /steer subcommand '{other}' (use: /steer, /steer resend [id], /steer dismiss [id])"
                ));
            }
        }
    }

    /// Leave a queued-message edit: the message goes back in its place,
    /// unchanged (`edited` false: ctrl+c cleared the composer) or with the
    /// composer's text (the view changed), and the composer empties.
    pub(super) fn restore_queue_edit(&mut self, edited: bool) {
        if let Some((mut item, at)) = self.queue_edit.take() {
            if edited && !self.composer.is_empty() {
                item.text = self.composer.wire();
            }
            self.composer.set_text("");
            self.composer.edited();
            let text = item.text.clone();
            match self.engine.requeue(item, at) {
                Ok(()) => self.hint("the queued message went back in the queue"),
                Err(e) => {
                    self.composer.set_wire(&text);
                    self.composer.edited();
                    self.hint(e);
                }
            }
            self.queue_changed();
        }
    }

    /// Ctrl+↑ from the composer: focus the newest queued message.
    pub(super) fn focus_queue(&mut self) -> bool {
        let Some(last) = self.queue_items().pop() else {
            return false;
        };
        self.queue_focus = Some(last.id);
        self.queue_reveal();
        true
    }

    fn queue_reveal(&mut self) {
        let items = self.queue_items();
        if let Some(i) = self
            .queue_focus
            .and_then(|id| items.iter().position(|q| q.id == id))
        {
            if i < self.queue_scroll {
                self.queue_scroll = i;
            } else if i >= self.queue_scroll + QUEUE_ROWS {
                self.queue_scroll = i + 1 - QUEUE_ROWS;
            }
        }
    }

    /// Keys while a queued message has focus. True when consumed.
    pub(super) fn queue_key(&mut self, key: KeyEvent) -> bool {
        let Some(id) = self.queue_focus else {
            return false;
        };
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return false;
        }
        let items = self.queue_items();
        let Some(i) = items.iter().position(|q| q.id == id) else {
            self.queue_focus = None;
            return false;
        };
        match key.code {
            KeyCode::Esc => self.queue_focus = None,
            KeyCode::Up => self.queue_focus = Some(items[i.saturating_sub(1)].id),
            KeyCode::Down => self.queue_focus = items.get(i + 1).map(|q| q.id),
            KeyCode::Char('s') | KeyCode::Char('S') => self.queue_act(id, QAct::SendNow),
            KeyCode::Char('t') | KeyCode::Char('T') => self.queue_act(id, QAct::Toggle),
            KeyCode::Char('e') | KeyCode::Char('E') | KeyCode::Enter => {
                self.queue_act(id, QAct::Edit)
            }
            KeyCode::Char('x') | KeyCode::Char('X') | KeyCode::Delete | KeyCode::Backspace => {
                self.queue_act(id, QAct::Cancel);
                // Focus stays in the box on the next message.
                let rest = self.queue_items();
                self.queue_focus = rest.get(i.min(rest.len().saturating_sub(1))).map(|q| q.id);
            }
            _ => {}
        }
        self.queue_reveal();
        true
    }

    pub(super) fn queue_wheel(&mut self, delta: isize) {
        let max = self.queue_items().len().saturating_sub(QUEUE_ROWS);
        self.queue_scroll =
            (self.queue_scroll as isize + delta.signum()).clamp(0, max as isize) as usize;
    }

    /// The box: a top border with the summary, then one row per message.
    /// Its bottom border is the rule below (drawn with corners by the caller).
    pub(super) fn draw_queue(&mut self, frame: &mut Frame, area: Rect) {
        self.queue_area = area;
        let items = self.queue_items();
        if items.is_empty() || area.height < 2 || area.width < 20 {
            return;
        }
        let t = theme();
        let width = area.width as usize;
        let border = Style::default().fg(t.rule);
        // Summary: the most urgent class, the count, and what it does now.
        let peak = items
            .iter()
            .map(|q| q.class)
            .max_by_key(|c| match c {
                QueueClass::NextTurn => 0,
                QueueClass::Steer => 1,
                QueueClass::Interrupt => 2,
            })
            .unwrap_or_default();
        let agent = self.queue_agent();
        let n = items.len();
        let summary = format!(
            " · {n} queued · {} ",
            self.engine.queue_effect(&agent, peak)
        );
        let keys = if self.queue_focus.is_some() {
            " esc leave "
        } else {
            " ctrl+↑ select "
        };
        let peak_label = format!(" {}", peak.label());
        let fixed = 2 + peak_label.width() + keys.width() + 2;
        let summary = truncate(&summary, width.saturating_sub(fixed));
        let fill = width.saturating_sub(fixed + summary.width());
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled("╭─", border),
                Span::styled(
                    peak_label,
                    Style::default()
                        .fg(class_color(peak))
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(summary, t.muted()),
                Span::styled("─".repeat(fill), border),
                Span::styled(keys, t.faint()),
                Span::styled("─╮", border),
            ])),
            Rect { height: 1, ..area },
        );
        let rows = (area.height - 1) as usize;
        let max = n.saturating_sub(rows);
        self.queue_scroll = self.queue_scroll.min(max);
        let acts = [
            QAct::Set(QueueClass::NextTurn),
            QAct::Set(QueueClass::Steer),
            QAct::Set(QueueClass::Interrupt),
            QAct::Edit,
            QAct::Cancel,
        ];
        let acts_w: usize = acts.iter().map(|a| a.label().width() + 1).sum();
        for (r, q) in items.iter().skip(self.queue_scroll).take(rows).enumerate() {
            let y = area.y + 1 + r as u16;
            let focused = self.queue_focus == Some(q.id);
            let row = Rect {
                x: area.x + 1,
                y,
                width: area.width.saturating_sub(2),
                height: 1,
            };
            // Side borders (the right one doubles as the scrollbar track).
            for x in [area.x, area.right() - 1] {
                if let Some(c) = frame.buffer_mut().cell_mut((x, y)) {
                    c.set_symbol("│");
                    c.set_style(border);
                }
            }
            let inner = row.width as usize;
            let text_w = inner.saturating_sub(1 + acts_w + 1);
            let text = crate::paste::collapse(&q.text).replace('\n', " ⏎ ");
            let text = truncate(text.trim(), text_w);
            let pad = text_w.saturating_sub(text.width());
            let mut spans = vec![
                Span::raw(" "),
                Span::styled(text, Style::default().fg(t.fog)),
                Span::raw(" ".repeat(pad + 1)),
            ];
            // The selected class is coloured and bold; the others are dim.
            for a in acts {
                let style = match a {
                    QAct::Set(c) if c == q.class => Style::default()
                        .fg(class_color(c))
                        .add_modifier(Modifier::BOLD),
                    _ => Style::default().fg(t.dim),
                };
                spans.push(Span::styled(a.label(), style));
                spans.push(Span::raw(" "));
            }
            let mut line = Line::from(spans);
            if focused {
                for s in &mut line.spans {
                    s.style = s.style.bg(t.select_bg);
                    if s.style.fg == Some(t.fog) {
                        s.style = s.style.fg(t.ink);
                    }
                }
            }
            frame.render_widget(Paragraph::new(line), row);
            // The row (click focuses it), then its chips on top.
            self.hits.add(row, Target::Queue(q.id));
            let mut x = row.right().saturating_sub(acts_w as u16);
            for a in acts {
                let w = a.label().width() as u16;
                self.hits.add(
                    Rect {
                        x,
                        y,
                        width: w,
                        height: 1,
                    },
                    Target::QueueAct(q.id, a),
                );
                x += w + 1;
            }
        }
        ui::scrollbar(
            frame.buffer_mut(),
            &mut self.hits,
            ScrollId::Queue,
            Rect {
                y: area.y + 1,
                height: rows as u16,
                ..area
            },
            n,
            rows,
            self.queue_scroll,
        );
    }
}

// These queue integration tests use POSIX shell providers and a FIFO fixture.
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::engine::test_support::{self, TestDir};
    use std::time::Duration;

    async fn scripted(script: &str, capacity: usize) -> (TestDir, App) {
        let (dir, mut engine, _) = test_support::engine_with(Some(script));
        engine.close().await;
        let config = dir.0.join("config/config.json");
        let mut settings: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&config).unwrap()).unwrap();
        settings["subagents"] = serde_json::json!({"maxConcurrentChildren":capacity});
        std::fs::write(config, settings.to_string()).unwrap();
        let (engine, rx) = test_support::at(
            code_config::Directories {
                config: dir.0.join("config"),
                data: dir.0.join("data"),
                cache: dir.0.join("cache"),
            },
            dir.0.clone(),
        );
        (dir, App::new(engine, rx, None))
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn explicit_queue_actions_hint_a_fresh_attempt_after_permanent_refusal() {
        // Mutant: enqueue/requeue/reclassify snapshots the refusal it is about to clear.
        let (_dir, mut app) = scripted(r#"cat > /dev/null
reason=end_turn
if grep -q NESTED-CHILD "$1"; then
 echo '{"type":"text","delta":"child done"}'
elif grep -q PARENT-TASK "$1" && ! grep -q tool_result "$1"; then
 reason=tool_use
 echo '{"type":"tool_call","id":"x","name":"task","arguments":{"agent":"explore","title":"child","prompt":"NESTED-CHILD"}}'
elif grep -q ROOT-START "$1" && ! grep -q tool_result "$1"; then
 reason=tool_use
 echo '{"type":"tool_call","id":"c","name":"task","arguments":{"agent":"explore","title":"parent","prompt":"PARENT-TASK","maxDescendants":1}}'
else echo '{"type":"text","delta":"done"}'; fi
 echo '{"type":"done","stopReason":"'"$reason"'"}'"#, 4).await;
        app.engine.rename("fresh retry hints").unwrap();
        app.send("ROOT-START".into());
        let child = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                while app.next_engine_event() {}
                if !app.running
                    && let Some(a) = app
                        .engine
                        .agents()
                        .into_iter()
                        .find(|a| a.task == "NESTED-CHILD" && a.status == "done")
                {
                    break a.id;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        app.view = Some(child.clone());
        app.enqueue("initial refusal".into());
        for action in ["enqueue", "requeue", "reclassify"] {
            tokio::time::timeout(Duration::from_secs(20), async {
                loop {
                    while app.next_engine_event() {}
                    if app
                        .engine
                        .queue_effect(&child, QueueClass::NextTurn)
                        .starts_with("not sent:")
                    {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            match action {
                "enqueue" => app.enqueue("fresh mail".into()),
                "requeue" => {
                    let id = app.engine.queued(&child)[0].id;
                    app.edit_queued(id);
                    app.enqueue("edited mail".into());
                }
                _ => {
                    let id = app.engine.queued(&child)[0].id;
                    app.set_class(id, QueueClass::Steer);
                }
            }
            let hint = &app.hint.as_ref().unwrap().0;
            assert!(
                hint.contains("starts its next turn") && !hint.contains("not sent:"),
                "{action}: {hint}"
            );
        }
        app.engine.close().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_message_to_a_finished_subagent_starts_its_next_turn() {
        // Mutants: TUI's queue strands finished-child input or promises an interrupt.
        let (_dir, mut app) = scripted(
            r#"cat > /dev/null
if grep -q 'never push again' "$1"; then
  read -r release < mail-release
  echo '{"type":"text","delta":"KID-RESUMED"}'; echo '{"type":"done","stopReason":"end_turn"}'
elif grep -q ROOT-START "$1" && ! grep -q tool_result "$1"; then
  echo '{"type":"tool_call","id":"t","name":"task","arguments":{"agent":"explore","title":"look","prompt":"look"}}'
  echo '{"type":"done","stopReason":"tool_use"}'
else echo '{"type":"text","delta":"done"}'; echo '{"type":"done","stopReason":"end_turn"}'; fi"#, 4,
        ).await;
        app.send("ROOT-START".into());
        let child = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                while app.next_engine_event() {}
                if let Some(a) = app.engine.agents().into_iter().find(|a| a.status == "done") {
                    break a.id;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the subagent never finished");
        for class in [
            QueueClass::NextTurn,
            QueueClass::Steer,
            QueueClass::Interrupt,
        ] {
            assert_eq!(
                app.engine.queue_effect(&child, class),
                "starts its next turn"
            );
        }
        // Force delivery before enqueue returns, so a post-enqueue hint snapshot
        // deterministically sees running instead of the recipient's original done.
        std::process::Command::new("mkfifo")
            .arg(_dir.0.join("mail-release"))
            .status()
            .unwrap()
            .success()
            .then_some(())
            .unwrap();
        app.engine.after_enqueue = Some(|session, agent| {
            let deadline = std::time::Instant::now() + Duration::from_secs(20);
            while !session.queued_messages(agent).is_empty() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "mail was not delivered"
                );
                std::thread::yield_now();
            }
        });
        app.view = Some(child.clone());
        app.enqueue("never push again".into());
        assert_eq!(
            app.engine.queue_effect(&child, QueueClass::NextTurn),
            "sent when it finishes"
        );
        let hint = &app.hint.as_ref().unwrap().0;
        assert!(hint.contains("starts its next turn"), "{hint}");
        std::fs::write(_dir.0.join("mail-release"), "release\n").unwrap();
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                while app.next_engine_event() {}
                if let Some(i) = app.tree.index(&child) {
                    let tr = &app.tree.agents[i].transcript;
                    if (0..tr.len()).any(|n| {
                        matches!(&tr.entry(n).unwrap().kind(),
                        Kind::Assistant(text) if text == "KID-RESUMED")
                    }) {
                        break;
                    }
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the finished subagent never took the message");
        assert!(app.engine.queued(&child).is_empty());
        app.engine.close().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stopped_recipient_cannot_edit_mail_back_into_the_queue() {
        // Mutant: edit removes stopped-child mail and promises that enter puts it back.
        let (dir, mut app) = scripted(r#"cat > /dev/null
reason=end_turn
if ! grep -q ROOT-START "$1" && grep -q BLOCKED-CHILD "$1"; then touch child-started; exec sleep 60
elif ! grep -q tool_result "$1"; then
 reason=tool_use
 echo '{"type":"tool_call","id":"a","name":"task","arguments":{"agent":"explore","title":"child","prompt":"BLOCKED-CHILD","background":true}}'
elif [ ! -f stop-issued ]; then
 while [ ! -f stop-release ]; do sleep 0.01; done
 touch stop-issued
 target=$(cat stop-target)
 reason=tool_use
 echo '{"type":"tool_call","id":"s","name":"agents","arguments":{"action":"stop","id":"'"$target"'","reason":"user requested stop"}}'
else echo '{"type":"text","delta":"done"}'; fi
 echo '{"type":"done","stopReason":"'"$reason"'"}'"#, 4).await;
        app.engine.rename("stopped queue edit").unwrap();
        app.send("ROOT-START".into());
        let child = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                while app.next_engine_event() {}
                if let Some(a) = app
                    .engine
                    .agents()
                    .into_iter()
                    .find(|a| a.task == "BLOCKED-CHILD" && dir.0.join("child-started").exists())
                {
                    break a.id;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        app.view = Some(child.clone());
        app.engine
            .queue_message(&child, "retained mail".into(), QueueClass::NextTurn)
            .unwrap();
        // Let the root's scripted stop target the actual full ID without parsing model JSON.
        std::fs::write(dir.0.join("stop-target"), &child).unwrap();
        std::fs::write(dir.0.join("stop-release"), "release\n").unwrap();
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                while app.next_engine_event() {}
                if app
                    .engine
                    .agents()
                    .iter()
                    .any(|a| a.id == child && a.status == "killed")
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let id = app.engine.queued(&child)[0].id;
        app.edit_queued(id);
        assert_eq!(app.engine.queued(&child).len(), 1);
        assert!(app.composer.is_empty());
        assert!(app.queue_edit.is_none());
        let hint = &app.hint.as_ref().unwrap().0;
        assert!(
            hint.contains("stopped") && !hint.contains("enter puts it back"),
            "{hint}"
        );
        app.engine.close().await;
    }

    #[tokio::test]
    async fn refused_finished_child_mail_shows_the_error_in_its_view() {
        // Mutant: emit an unscoped Error, invisible in the child's open transcript.
        let (_dir, mut app) = scripted(r#"cat > /dev/null
if ! grep -q ROOT-START "$1" && grep -q BLOCKER "$1"; then exec sleep 60
elif grep -q ROOT-START "$1" && ! grep -q tool_result "$1"; then
 echo '{"type":"tool_call","id":"a","name":"task","arguments":{"agent":"explore","title":"first","prompt":"FIRST"}}'
 echo '{"type":"done","stopReason":"tool_use"}'
elif grep -q ROOT-START "$1" && ! grep -q BLOCKER "$1"; then
 echo '{"type":"tool_call","id":"b","name":"task","arguments":{"agent":"explore","title":"blocker","prompt":"BLOCKER","background":true}}'
 echo '{"type":"done","stopReason":"tool_use"}'
else echo '{"type":"text","delta":"done"}'; echo '{"type":"done","stopReason":"end_turn"}'; fi"#, 1).await;
        app.send("ROOT-START".into());
        let child = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                while app.next_engine_event() {}
                let agents = app.engine.agents();
                if !app.running
                    && agents.iter().any(|a| a.status == "running")
                    && let Some(a) = agents.iter().find(|a| a.status == "done")
                {
                    break a.id.clone();
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the blocker never started");
        app.view = Some(child.clone());
        app.enqueue("held mail".into());
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                while app.next_engine_event() {}
                let i = app.tree.index(&child).unwrap();
                let tr = &app.tree.agents[i].transcript;
                if (0..tr.len()).any(|n| matches!(&tr.entry(n).unwrap().kind(),
                    Kind::Notice(_, text) if text.contains("maxConcurrentChildren") && text.contains("still queued"))) { break; }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await.expect("continuation error was not shown in the child's view");
        assert_eq!(app.engine.queued(&child).len(), 1);
        app.engine.close().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn detached_mail_leaves_root_ready_and_escape_usable() {
        // Mutant: the ledger reader's review reservation reports acquire as root running.
        let script = r#"cat > /dev/null
if grep -q 'never push again' "$1"; then
 while [ ! -f ledger-mail-read ]; do sleep 0.01; done
 echo '{"type":"text","delta":"KID-RESUMED"}'
 echo '{"type":"done","stopReason":"end_turn"}'
elif grep -q ROOT-START "$1" && ! grep -q tool_result "$1"; then
 echo '{"type":"tool_call","id":"t","name":"task","arguments":{"agent":"explore","title":"look","prompt":"look"}}'
 echo '{"type":"done","stopReason":"tool_use"}'
else while [ ! -f ledger-initial-read ]; do sleep 0.01; done
 echo '{"type":"text","delta":"done"}'; echo '{"type":"done","stopReason":"end_turn"}'; fi"#;
        let (dir, mut engine, _) = test_support::engine_with(Some(script));
        engine.close().await;
        std::fs::write(
            dir.0.join("config/config.json"),
            r#"{"defaultModel":"p/m","permissions":{"mode":"unattended","autoModel":"safety/m"},"skills":{"suggest":false}}"#,
        )
        .unwrap();
        std::fs::write(
        dir.0.join("config/providers/safety.json"),
        serde_json::json!({"type":"command", "command":{"argv":["sh","-c",r#"cat > /dev/null
if grep -q liveRestrictions "$1"; then
 printf '%s\n' '{"type":"text","delta":"{\"changes\":[],\"coverage\":{\"complete\":true}}"}'
elif grep -q typedMessage "$1"; then
 if grep -q 'never push again' "$1"; then
  touch ledger-mail-read
  echo '{"type":"text","delta":"{\"changes\":[{\"op\":\"add\",\"kind\":\"restriction\",\"summary\":\"never push again\"}]}"}'
 else touch ledger-initial-read
  echo '{"type":"text","delta":"{\"changes\":[]}"}'; fi
else echo '{"type":"text","delta":"{\"verdict\":\"safe\",\"reason\":\"fine\",\"hint\":\"\"}"}'; fi
echo '{"type":"done","stopReason":"end_turn"}'"#,"safety","{messagesFile}"],"output":"jsonl","cwd":dir.0},
            "models":{"m":{"capabilities":{"input":["text"],"output":["text"],"tools":true}}}})
        .to_string(),
    )
    .unwrap();
        let (engine, rx) = test_support::at(
            code_config::Directories {
                config: dir.0.join("config"),
                data: dir.0.join("data"),
                cache: dir.0.join("cache"),
            },
            dir.0.clone(),
        );
        let mut app = App::new(engine, rx, None);
        app.engine.rename("detached mail status").unwrap();
        app.send("ROOT-START".into());
        let child = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                while app.next_engine_event() {}
                if !app.running
                    && let Some(a) = app.engine.agents().into_iter().find(|a| a.status == "done")
                {
                    break a.id;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("initial foreground task never ended");
        assert!(matches!(app.phase, Phase::Idle));
        app.view = Some(child.clone());
        app.enqueue("never push again".into());
        tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            while app.next_engine_event() {}
            if let Some(i) = app.tree.index(&child) {
                let a = &app.tree.agents[i];
                if a.view.status == "done" && (0..a.transcript.len()).any(|n| {
                    matches!(a.transcript.entry(n).unwrap().kind(), Kind::Assistant(text) if text == "KID-RESUMED")
                }) {
                    break;
                }
            }
            tokio::task::yield_now().await;
        }
    }).await.expect("mail continuation never finished");
        assert!(dir.0.join("ledger-mail-read").exists());
        assert!(app.engine.queued(&child).is_empty());
        let running = app.running;
        // Exercise the actual key path that formerly got stuck at Cancelling.
        app.on_key(KeyEvent::from(KeyCode::Esc));
        while app.next_engine_event() {}
        assert!(!running, "mail created a phantom root turn");
        assert!(!app.running);
        assert!(matches!(app.phase, Phase::Idle));
        assert!(!app.user_cancelled);
        assert!(
            app.view.is_none(),
            "Esc should return from the child to root"
        );
        app.engine.close().await;
    }
}
