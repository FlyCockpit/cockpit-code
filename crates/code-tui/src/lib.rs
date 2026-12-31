//! Ratatui front end for cockpit-code.
mod agents;
mod agentsview;
mod app;
mod attach;
mod clipboard;
mod composer;
mod criteria;
mod decisionsview;
mod dialog;
mod diff;
mod diffview;
mod engine;
mod forkchat;
mod git;
mod heartbeatview;
mod highlight;
mod input;
mod ledgerview;
mod links;
mod list;
mod login;
mod markdown;
mod pager;
mod paste;
mod picker;
mod questions;
mod queueview;
mod rows;
mod scriptview;
mod termview;
mod textbuf;
mod theme;
mod transcript;
mod ui;
mod usage;
mod vim;
#[cfg(windows)]
mod windows;
mod wrap;

use ratatui::crossterm::{
    cursor::SetCursorStyle,
    event::{
        DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
        EnableFocusChange, EnableMouseCapture, Event, KeyboardEnhancementFlags,
        PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
    },
    execute,
    terminal::{
        EnterAlternateScreen, LeaveAlternateScreen, SetTitle, disable_raw_mode, enable_raw_mode,
    },
};
use std::{io, path::PathBuf, time::Duration};

/// How long startup waits for OSC 11 / kitty keyboard replies before painting
/// the first frame. Replies that arrive later are still handled by the same
/// persistent input decoder in `event_loop`.
const INITIAL_PROBE_MS: u64 = 50;

/// Startup options; the session flags match headless `-p`.
pub struct Options {
    pub model: Option<String>,
    pub effort: Option<String>,
    pub cwd: PathBuf,
    pub resume: Option<String>,
    pub continue_session: bool,
    pub fork: Option<String>,
    pub claim_lock: bool,
    pub mode: Option<String>,
    pub flat: bool,
    pub harness_host: Option<std::sync::Arc<dyn code_engine::harness_api::ExternalHarnessHost>>,
}

/// Coalesce a bounded burst so drawing and input get another select turn.
fn drain_burst(mut next: impl FnMut() -> bool) {
    for _ in 0..256 {
        if !next() {
            break;
        }
    }
}

/// The cursor shape for vim's state: `None` off, else whether it inserts.
fn cursor_style(vim_insert: Option<bool>) -> SetCursorStyle {
    match vim_insert {
        Some(true) => SetCursorStyle::BlinkingBar,
        Some(false) => SetCursorStyle::SteadyBlock,
        None => SetCursorStyle::DefaultUserShape,
    }
}

fn restore() {
    let _ = execute!(
        io::stdout(),
        PopKeyboardEnhancementFlags,
        DisableBracketedPaste,
        DisableFocusChange,
        DisableMouseCapture,
        SetCursorStyle::DefaultUserShape,
        LeaveAlternateScreen
    );
    let _ = disable_raw_mode();
}

/// Take the terminal back after the external editor (the inverse of
/// [`restore`]). `enhance` re-pushes the keyboard flags; only true when
/// support was confirmed at startup (or a prior session reclaimed one).
fn reclaim(mouse: bool, enhance: bool) -> io::Result<()> {
    // Drop input the editor left unread (answers to its terminal queries),
    // so it is not parsed as keys.
    #[cfg(unix)]
    unsafe {
        libc::tcflush(libc::STDIN_FILENO, libc::TCIFLUSH);
    }
    #[cfg(windows)]
    windows::flush_input();
    enable_raw_mode()?;
    let mut out = io::stdout();
    execute!(
        out,
        EnterAlternateScreen,
        EnableBracketedPaste,
        EnableFocusChange,
        SetCursorStyle::DefaultUserShape
    )?;
    if mouse {
        execute!(out, EnableMouseCapture)?;
    }
    if enhance {
        let _ = execute!(
            out,
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        );
    }
    Ok(())
}

/// Clear the screen and make the next draw repaint everything, as after the
/// external editor. `Terminal::clear` first asks the terminal for the cursor
/// position, and after the editor that reply can be lost (seen on every second
/// round trip): the query fails, nothing is cleared and only changed cells
/// were redrawn.
fn repaint_all<B: ratatui::backend::Backend>(
    terminal: &mut ratatui::Terminal<B>,
) -> Result<(), B::Error> {
    terminal
        .backend_mut()
        .clear_region(ratatui::backend::ClearType::All)?;
    // A swap resets the buffer it leaves behind, so two swaps reset both.
    terminal.swap_buffers();
    terminal.swap_buffers();
    Ok(())
}

fn resolve_editor() -> Result<String, String> {
    ["VISUAL", "EDITOR"]
        .iter()
        .find_map(|v| std::env::var(v).ok().filter(|e| !e.trim().is_empty()))
        .ok_or_else(|| "set $VISUAL or $EDITOR to edit in an external editor".into())
}

fn write_startup_queries(out: &mut impl io::Write, osc11: bool, kitty: bool) {
    if !osc11 && !kitty {
        return;
    }
    if osc11 {
        let _ = out.write_all(b"\x1b]11;?\x1b\\");
    }
    if kitty {
        let _ = out.write_all(b"\x1b[?u\x1b[c");
    }
    let _ = out.flush();
}

/// Run `$VISUAL` (else `$EDITOR`) on `text` with the TUI suspended: input
/// reading stopped, mouse capture, bracketed paste, keyboard flags, the
/// alternate screen and raw mode all released, then restored. Ok(None)
/// when the editor exited unsuccessfully (the text is left unchanged).
async fn external_edit(
    editor: String,
    mouse: bool,
    enhance: bool,
    text: String,
    ext: &str,
) -> Result<Option<String>, String> {
    use std::io::Write;
    #[cfg(unix)]
    use std::os::unix::fs::OpenOptionsExt;
    let path = std::env::temp_dir().join(format!("cockpit-code-{}.{ext}", paste::fresh_id("")));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    opts.mode(0o600);
    opts.open(&path)
        .and_then(|mut f| f.write_all(text.as_bytes()))
        .map_err(|e| format!("editor: temp file: {e}"))?;
    restore();
    let p = path.clone();
    let status = tokio::task::spawn_blocking(move || {
        #[cfg(windows)]
        return windows::editor_command(&editor)?.arg(&p).status();
        #[cfg(not(windows))]
        std::process::Command::new("sh")
            .arg("-c")
            .arg(format!("{editor} \"$1\""))
            .arg("sh")
            .arg(&p)
            .status()
    })
    .await;
    let reclaimed = reclaim(mouse, enhance);
    let result = match status {
        Ok(Ok(s)) if s.success() => std::fs::read_to_string(&path)
            .map(|t| Some(t.strip_suffix('\n').unwrap_or(&t).to_string()))
            .map_err(|e| format!("editor: reading the temp file: {e}")),
        Ok(Ok(s)) => {
            let _ = s;
            Ok(None)
        }
        Ok(Err(e)) => Err(format!("editor: {e}")),
        Err(e) => Err(format!("editor: {e}")),
    };
    let _ = std::fs::remove_file(&path);
    reclaimed.map_err(|e| format!("terminal restore: {e}"))?;
    result
}

/// Keystrokes typed while the session opens: the terminal stops echoing
/// and line-buffering them (signals still work, so Ctrl+C still quits),
/// and they are collected for the composer once the UI is up.
#[cfg(unix)]
struct EarlyInput(Option<libc::termios>);

#[cfg(unix)]
impl EarlyInput {
    fn begin() -> Self {
        unsafe {
            if libc::isatty(libc::STDIN_FILENO) == 0 {
                return Self(None);
            }
            let mut saved: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(libc::STDIN_FILENO, &mut saved) != 0 {
                return Self(None);
            }
            let mut t = saved;
            t.c_lflag &= !(libc::ICANON | libc::ECHO);
            t.c_cc[libc::VMIN] = 0;
            t.c_cc[libc::VTIME] = 0;
            libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &t);
            Self(Some(saved))
        }
    }
    /// Read what was typed, then give the terminal back as it was (raw mode
    /// saves and restores the original settings).
    fn end(self) -> Vec<u8> {
        let mut out = vec![];
        if let Some(saved) = self.0 {
            let mut chunk = [0u8; 256];
            loop {
                let n = unsafe {
                    libc::read(libc::STDIN_FILENO, chunk.as_mut_ptr().cast(), chunk.len())
                };
                if n <= 0 {
                    break;
                }
                out.extend_from_slice(&chunk[..n as usize]);
            }
            unsafe {
                libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &saved);
            }
        }
        out
    }
}

#[cfg(windows)]
use windows::EarlyInput;

#[cfg(not(any(unix, windows)))]
struct EarlyInput;

#[cfg(not(any(unix, windows)))]
impl EarlyInput {
    fn begin() -> Self {
        EarlyInput
    }
    fn end(self) -> Vec<u8> {
        vec![]
    }
}

/// Run the TUI until the user quits.
pub async fn run(options: Options) -> Result<(), String> {
    let mut drained = false;
    let result = run_inner(options, &mut drained).await;
    if !drained {
        login::finish(&mut login::State::default()).await;
    }
    result
}

async fn run_inner(options: Options, drained: &mut bool) -> Result<(), String> {
    let early = EarlyInput::begin();
    let started = engine::Engine::start(engine::Launch {
        model: options.model,
        effort: options.effort,
        cwd: options.cwd,
        resume: options.resume,
        continue_session: options.continue_session,
        fork: options.fork,
        claim_lock: options.claim_lock,
        mode: options.mode,
        flat: options.flat,
        harness_host: options.harness_host,
    });
    let typed = early.end();
    let (mut engine, events, issue) = started?;
    // Already-logged-in wsmp providers quietly repair their model lists
    // (images, context sizes, reasoning levels) without a new login.
    engine.refresh_login_models();
    let catalog = engine.catalog();
    let initial_theme = theme::initial_theme(&catalog.theme);
    let allow_late_theme = matches!(initial_theme, theme::InitialTheme::ProbeOsc11);
    theme::init(match initial_theme {
        theme::InitialTheme::Fixed(dark) => dark,
        theme::InitialTheme::ProbeOsc11 => true,
    });
    enable_raw_mode().map_err(|e| e.to_string())?;
    let mut stdout = io::stdout();
    let setup = execute!(
        stdout,
        EnterAlternateScreen,
        EnableBracketedPaste,
        EnableFocusChange
    );
    let setup = setup.and_then(|()| {
        if catalog.mouse {
            execute!(stdout, EnableMouseCapture)
        } else {
            Ok(())
        }
    });
    if let Err(e) = setup {
        restore();
        return Err(e.to_string());
    }
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore();
        hook(info);
    }));
    // One persistent input reader & incremental decoder owns raw terminal
    // input from startup probing straight through the event loop, so split
    // or delayed replies never leak fragments into user input and late OSC 11
    // / kitty replies can still be applied cleanly after the first frame.
    let probe_kitty = cfg!(unix) && theme::term_capable();
    let mut input = match input::TerminalInput::start(allow_late_theme, probe_kitty) {
        Ok(i) => i,
        Err(e) => {
            restore();
            return Err(e.to_string());
        }
    };
    write_startup_queries(&mut stdout, allow_late_theme, probe_kitty);
    let probe_deadline = tokio::time::Instant::now() + Duration::from_millis(INITIAL_PROBE_MS);
    let mut app = app::App::new(engine, events, issue);
    let mut waiting_osc11 = allow_late_theme;
    let mut waiting_kitty = probe_kitty;
    let mut enhance_confirmed = false;
    let mut pending_events = Vec::new();
    let mut startup_outcome: Option<Result<(), String>> = None;
    while waiting_osc11 || waiting_kitty {
        match tokio::time::timeout_at(probe_deadline, input.next()).await {
            Ok(Some(Ok(item))) => match item {
                input::TermInput::BackgroundDark(dark) => {
                    if allow_late_theme {
                        theme::set_dark(dark);
                        waiting_osc11 = false;
                    }
                }
                input::TermInput::KittySupported => {
                    if !enhance_confirmed {
                        let _ = execute!(
                            stdout,
                            PushKeyboardEnhancementFlags(
                                KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                            )
                        );
                        enhance_confirmed = true;
                    }
                }
                input::TermInput::KittySettled => {
                    waiting_kitty = false;
                }
                input::TermInput::Event(ev) => pending_events.push(ev),
            },
            Ok(Some(Err(e))) => {
                startup_outcome = Some(Err(e.to_string()));
                break;
            }
            Ok(None) => {
                startup_outcome = Some(Ok(()));
                break;
            }
            Err(_) => break,
        }
    }
    let result = match startup_outcome {
        Some(outcome) => outcome,
        None => {
            event_loop(
                &mut app,
                &typed,
                pending_events,
                input,
                allow_late_theme,
                enhance_confirmed,
            )
            .await
        }
    };
    restore();
    let hint = app.resume_hint();
    app.shutdown().await;
    *drained = true;
    if result.is_ok()
        && let Some(id) = hint
    {
        println!("resume this session with: cockpit-code --resume {id}");
    }
    result
}

async fn event_loop(
    app: &mut app::App,
    typed: &[u8],
    pending_events: Vec<Event>,
    mut input: input::TerminalInput,
    allow_late_theme: bool,
    mut enhance_confirmed: bool,
) -> Result<(), String> {
    let backend = ratatui::backend::CrosstermBackend::new(io::stdout());
    let mut terminal = ratatui::Terminal::new(backend).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    let mut winch =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::window_change()).ok();
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    let mut cursor = SetCursorStyle::DefaultUserShape;
    let mut title = String::new();
    let mut early = Some(typed);
    let mut pending_events = pending_events;
    loop {
        #[cfg(windows)]
        if let Some(error) = app.console_decision_error.take() {
            return Err(error);
        }
        if app.wants_editor() {
            let mut input_error: Option<String> = None;
            let mouse = app.mouse;
            let enhance = enhance_confirmed;
            let (input_ref, terminal, cursor, input_error_ref) =
                (&mut input, &mut terminal, &mut cursor, &mut input_error);
            let ext = app.editor_ext();
            // Resolve $VISUAL/$EDITOR before pausing input so an unset editor
            // never disrupts queued keystrokes or pending probes; when resuming,
            // keep buffered events and re-query any still-unresolved probes.
            app.run_editor(|text| async move {
                let editor = resolve_editor()?;
                input_ref.pause();
                let result = external_edit(editor, mouse, enhance, text, ext).await;
                let _ = repaint_all(terminal);
                *cursor = SetCursorStyle::DefaultUserShape;
                match input_ref.resume() {
                    Ok(pending) => {
                        write_startup_queries(&mut io::stdout(), pending.osc11(), pending.kitty());
                    }
                    Err(e) => {
                        *input_error_ref = Some(format!("terminal input restore: {e}"));
                    }
                }
                result
            })
            .await;
            if let Some(err) = input_error {
                return Err(err);
            }
        }
        let want_title = app.window_title();
        if want_title != title {
            title = want_title;
            let _ = execute!(io::stdout(), SetTitle(&title));
        }
        if let Some(mouse) = app.take_mouse_change() {
            let _ = if mouse {
                execute!(io::stdout(), EnableMouseCapture)
            } else {
                execute!(io::stdout(), DisableMouseCapture)
            };
        }
        if app.redraw(&mut terminal)? && cursor_style(app.vim_insert()) != cursor {
            cursor = cursor_style(app.vim_insert());
            let _ = execute!(io::stdout(), cursor);
        }
        if app.quit {
            break;
        }
        if let Some(typed) = early.take() {
            app.early_input(typed);
            for ev in pending_events.drain(..) {
                app.on_term(ev);
            }
            continue;
        }
        let (engine_rx, term_rx) = app.channels();
        tokio::select! {
            ev = input.next() => match ev {
                Some(Ok(input::TermInput::Event(ev))) => app.on_term(ev),
                Some(Ok(input::TermInput::BackgroundDark(dark))) => {
                    if allow_late_theme {
                        app.apply_theme_dark(dark);
                    }
                }
                Some(Ok(input::TermInput::KittySupported)) => {
                    if !enhance_confirmed {
                        let _ = execute!(
                            io::stdout(),
                            PushKeyboardEnhancementFlags(
                                KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                            )
                        );
                        enhance_confirmed = true;
                    }
                }
                Some(Ok(input::TermInput::KittySettled)) => {}
                Some(Err(e)) => return Err(e.to_string()),
                None => break,
            },
            _ = async {
                #[cfg(unix)]
                match winch.as_mut() {
                    Some(sig) => sig.recv().await,
                    None => std::future::pending().await,
                }
                #[cfg(not(unix))]
                std::future::pending::<Option<()>>().await
            } => {
                if let Ok((cols, rows)) = ratatui::crossterm::terminal::size() {
                    app.on_term(Event::Resize(cols, rows));
                }
            },
            ev = app::recv(engine_rx) => {
                app.on_engine(ev);
                // Coalesce bursts of stream deltas into one frame.
                drain_burst(|| app.next_engine_event());
            },
            msg = app::recv_term(term_rx) => {
                app.on_term_msg(msg);
                drain_burst(|| app.next_term_msg());
            },
            _ = tick.tick() => {
                app.on_timer();
                if let Some(signal) = app.take_signal() {
                    use std::io::Write;
                    let mut out = io::stdout();
                    let _ = out.write_all(signal.as_bytes());
                    let _ = out.flush();
                }
            },
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A terminal that can't report its cursor position, like one whose
    /// reply was lost; it counts the cells each draw sends.
    struct NoCursorQuery {
        inner: ratatui::backend::TestBackend,
        drawn: Vec<usize>,
        cleared: usize,
    }

    impl ratatui::backend::Backend for NoCursorQuery {
        type Error = io::Error;
        fn draw<'a, I>(&mut self, content: I) -> io::Result<()>
        where
            I: Iterator<Item = (u16, u16, &'a ratatui::buffer::Cell)>,
        {
            let cells: Vec<_> = content.collect();
            self.drawn.push(cells.len());
            self.inner.draw(cells.into_iter()).map_err(io::Error::other)
        }
        fn hide_cursor(&mut self) -> io::Result<()> {
            Ok(())
        }
        fn show_cursor(&mut self) -> io::Result<()> {
            Ok(())
        }
        fn get_cursor_position(&mut self) -> io::Result<ratatui::layout::Position> {
            Err(io::Error::other("no cursor position reply"))
        }
        fn set_cursor_position<P: Into<ratatui::layout::Position>>(
            &mut self,
            _: P,
        ) -> io::Result<()> {
            Ok(())
        }
        fn clear(&mut self) -> io::Result<()> {
            self.clear_region(ratatui::backend::ClearType::All)
        }
        fn clear_region(&mut self, kind: ratatui::backend::ClearType) -> io::Result<()> {
            self.cleared += 1;
            self.inner.clear_region(kind).map_err(io::Error::other)
        }
        fn size(&self) -> io::Result<ratatui::layout::Size> {
            self.inner.size().map_err(io::Error::other)
        }
        fn window_size(&mut self) -> io::Result<ratatui::backend::WindowSize> {
            self.inner.window_size().map_err(io::Error::other)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn the_cursor_shape_follows_the_vim_mode() {
        assert_eq!(cursor_style(None), SetCursorStyle::DefaultUserShape);
        assert_eq!(cursor_style(Some(true)), SetCursorStyle::BlinkingBar);
        assert_eq!(cursor_style(Some(false)), SetCursorStyle::SteadyBlock);
    }

    #[test]
    fn repaint_all_redraws_the_screen_without_a_cursor_query() {
        let backend = NoCursorQuery {
            inner: ratatui::backend::TestBackend::new(6, 2),
            drawn: vec![],
            cleared: 0,
        };
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        let text = |f: &mut ratatui::Frame| {
            f.render_widget(ratatui::widgets::Paragraph::new("abc\ndef"), f.area())
        };
        terminal.draw(text).unwrap();
        terminal.draw(text).unwrap();
        assert!(
            terminal.clear().is_err(),
            "Terminal::clear needs the cursor position"
        );
        repaint_all(&mut terminal).unwrap();
        terminal.draw(text).unwrap();
        let backend = terminal.backend();
        assert_eq!(backend.cleared, 1);
        // An unchanged frame sends nothing; after the repaint every nonblank
        // cell is sent again, as on the first draw.
        assert_eq!(backend.drawn, [6, 0, 6]);
        backend.inner.assert_buffer_lines(["abc   ", "def   "]);
    }

    #[test]
    fn burst_returns_with_backlog_and_preserves_order() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        for i in 0..600 {
            tx.send(i).unwrap();
        }
        let mut received = vec![];
        drain_burst(|| match rx.try_recv() {
            Ok(value) => {
                received.push(value);
                true
            }
            Err(_) => false,
        });
        assert_eq!(received, (0..256).collect::<Vec<_>>());
        assert_eq!(rx.try_recv().unwrap(), 256);
    }

    #[test]
    fn burst_stops_when_receiver_is_empty() {
        let mut calls = 0;
        drain_burst(|| {
            calls += 1;
            false
        });
        assert_eq!(calls, 1);
    }
}
