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

use futures_util::StreamExt;
use ratatui::crossterm::{
    cursor::SetCursorStyle,
    event::{
        DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
        EnableFocusChange, EnableMouseCapture, EventStream, KeyboardEnhancementFlags,
        PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
    },
    execute,
    terminal::{
        EnterAlternateScreen, LeaveAlternateScreen, SetTitle, disable_raw_mode, enable_raw_mode,
    },
};
use std::{io, path::PathBuf, time::Duration, time::Instant};

/// How long to wait for a keyboard-enhancement flags reply before treating
/// the terminal as incapable. Only gates pushing the enhancement flags;
/// the first frame never waits on it.
const ENHANCE_DEADLINE_MS: u64 = 250;

/// Scratch buffer for detecting terminal replies (keyboard flags, primary
/// device attributes, OSC 11) in raw input that precedes the event loop.
struct ReplyScan {
    buf: Vec<u8>,
}

impl ReplyScan {
    fn new() -> Self {
        Self { buf: Vec::new() }
    }
    fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }
    /// True when a flags reply (`ESC [ ? <n> u`, n >= 1) has arrived.
    fn saw_flags(&self) -> bool {
        has_csi_reply(&self.buf, b'u', true)
    }
    /// True when a primary-device-attributes reply (`ESC [ ? … c`) arrived.
    fn saw_pda(&self) -> bool {
        has_csi_reply(&self.buf, b'c', false)
    }
    /// True when an OSC 11 background reply arrived.
    fn saw_osc11(&self) -> bool {
        self.buf.windows(5).any(|w| w == b"\x1b]11;")
    }
}

/// Whether `buf` holds a `ESC [ ? <params> <fin>` CSI reply. With
/// `nonzero` the first parameter digit must be 1-9 (a `?0u` flags reply
/// means "no enhancement", so it must not count as support).
fn has_csi_reply(buf: &[u8], fin: u8, nonzero: bool) -> bool {
    let mut i = 0;
    while i + 2 < buf.len() {
        if buf[i] == 0x1b && buf[i + 1] == b'[' && buf[i + 2] == b'?' {
            let mut j = i + 3;
            let mut digits = 0;
            let mut first_nonzero = false;
            while j < buf.len() && (buf[j].is_ascii_digit() || buf[j] == b';') {
                if digits == 0 && buf[j].is_ascii_digit() {
                    first_nonzero = buf[j] != b'0';
                }
                if buf[j].is_ascii_digit() {
                    digits += 1;
                }
                j += 1;
            }
            if j < buf.len() && buf[j] == fin && digits > 0 && (!nonzero || first_nonzero) {
                return true;
            }
            i = j.max(i + 1);
        } else {
            i += 1;
        }
    }
    false
}

/// Fill the scan from the terminal (non-blocking) and check for replies.
/// Bytes that are not part of a reply stay queued for the composer;
/// reply sequences are stripped. Returns true when the probe is settled
/// (flags seen, PDA-only seen, OSC seen, or the deadline passed).
#[cfg(unix)]
fn drain_reply_probe(tty: &mut std::fs::File, scan: &mut ReplyScan, deadline: Instant) -> bool {
    use std::io::Read;
    let mut chunk = [0u8; 256];
    loop {
        match tty.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => scan.push(&chunk[..n]),
            Err(_) => break,
        }
    }
    settle_probe(scan, deadline)
}

/// Whether the enhancement/background probes can stop waiting.
#[cfg(unix)]
fn settle_probe(scan: &ReplyScan, deadline: Instant) -> bool {
    scan.saw_flags() || scan.saw_pda() || scan.saw_osc11() || Instant::now() >= deadline
}

/// Strip terminal replies from `bytes`, keeping user keystrokes. Only the
/// sequences our probes elicit are removed; anything else passes through.
fn strip_replies(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b && i + 1 < bytes.len() {
            match bytes[i + 1] {
                b'[' => {
                    // CSI: ESC [ params/intermediates final(0x40..=0x7e)
                    let mut j = i + 2;
                    while j < bytes.len() && !(0x40..=0x7e).contains(&bytes[j]) {
                        j += 1;
                    }
                    if j < bytes.len() {
                        let params = &bytes[i + 2..j];
                        let fin = bytes[j];
                        let is_flags_reply = fin == b'u'
                            && params.first() == Some(&b'?')
                            && params.len() >= 2
                            && params[1].is_ascii_digit();
                        let is_pda_reply = fin == b'c'
                            && params.first() == Some(&b'?')
                            && params.iter().any(|b| b.is_ascii_digit());
                        if !(is_flags_reply || is_pda_reply) {
                            out.extend_from_slice(&bytes[i..=j]);
                        }
                        i = j + 1;
                        continue;
                    }
                }
                b']' => {
                    // OSC: ESC ] … (BEL | ESC \)
                    let mut j = i + 2;
                    let mut end = None;
                    while j < bytes.len() {
                        if bytes[j] == 0x07 {
                            end = Some(j + 1);
                            break;
                        }
                        if bytes[j] == 0x1b && j + 1 < bytes.len() && bytes[j + 1] == b'\\' {
                            end = Some(j + 2);
                            break;
                        }
                        j += 1;
                    }
                    if let Some(e) = end {
                        let body = &bytes[i + 2..e];
                        if !(body.starts_with(b"11;") && body.windows(4).any(|w| w == b"rgb:")) {
                            out.extend_from_slice(&bytes[i..e]);
                        }
                        i = e;
                        continue;
                    }
                }
                _ => {}
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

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

/// Run `$VISUAL` (else `$EDITOR`) on `text` with the TUI suspended: input
/// reading stopped, mouse capture, bracketed paste, keyboard flags, the
/// alternate screen and raw mode all released, then restored. Ok(None)
/// when the editor exited unsuccessfully (the text is left unchanged).
async fn external_edit(
    mouse: bool,
    enhance: bool,
    text: String,
    ext: &str,
) -> Result<Option<String>, String> {
    use std::io::Write;
    #[cfg(unix)]
    use std::os::unix::fs::OpenOptionsExt;
    let editor = ["VISUAL", "EDITOR"]
        .iter()
        .find_map(|v| std::env::var(v).ok().filter(|e| !e.trim().is_empty()))
        .ok_or("set $VISUAL or $EDITOR to edit in an external editor")?;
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
    let mut typed = early.end();
    let (engine, events, issue) = started?;
    let catalog = engine.catalog();
    let theme_setting = catalog.theme;
    enable_raw_mode().map_err(|e| e.to_string())?;
    let (dark, more) = theme::detect_dark(&theme_setting);
    typed.extend(more);
    theme::init(dark);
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
    // Ask for keyboard enhancement without waiting on it: crossterm's
    // synchronous query polls up to 2s for a flags reply (measured first
    // draw at ~2.2s vs ~0.22s answered). The probe runs on /dev/tty (the
    // same device crossterm's own query uses) and is fully settled before
    // the event loop starts, so there is never a second reader.
    let mut enhance_probe = start_enhance_probe();
    enhance_probe.settle();
    typed.extend(enhance_probe.typed());
    if enhance_probe.confirmed {
        let _ = execute!(
            stdout,
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        );
        enhance_probe.pushed = true;
    }
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore();
        hook(info);
    }));
    let mut app = app::App::new(engine, events, issue);
    let result = event_loop(&mut app, &typed, &mut enhance_probe).await;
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

/// A pending keyboard-enhancement probe: the query was sent, replies are
/// collected until they settle, then the loop stops reading raw input.
struct EnhanceProbe {
    #[cfg(unix)]
    tty: Option<std::fs::File>,
    scan: ReplyScan,
    deadline: Instant,
    /// Re-push the flags when reclaiming the terminal from the editor.
    confirmed: bool,
    /// The flags were already pushed (in run_inner); event_loop must not push again.
    pushed: bool,
    /// The probe has stopped reading; the event loop owns the terminal.
    stopped: bool,
}

#[cfg(unix)]
fn start_enhance_probe() -> EnhanceProbe {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut probe = EnhanceProbe {
        tty: None,
        scan: ReplyScan::new(),
        deadline: Instant::now() + Duration::from_millis(ENHANCE_DEADLINE_MS),
        confirmed: false,
        pushed: false,
        stopped: false,
    };
    if !theme::term_capable() {
        probe.stopped = true;
        return probe;
    }
    // ESC [ ? u (flags) ESC [ c (primary device attributes)
    let Ok(mut tty) = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open("/dev/tty")
    else {
        probe.stopped = true;
        return probe;
    };
    let _ = tty.write_all(b"\x1b[?u\x1b[c");
    let _ = tty.flush();
    probe.tty = Some(tty);
    probe
}

#[cfg(not(unix))]
fn start_enhance_probe() -> EnhanceProbe {
    EnhanceProbe {
        scan: ReplyScan::new(),
        deadline: Instant::now() + Duration::from_millis(ENHANCE_DEADLINE_MS),
        confirmed: false,
        pushed: false,
        stopped: true,
    }
}

impl EnhanceProbe {
    /// Block (in short non-blocking reads) until the probe settles: flags
    /// confirmed, PDA-only, or the deadline passed. Called before the
    /// event loop starts, so crossterm's reader never races this one.
    /// The deadline bounds it; a flags reply settles in ~ms.
    fn settle(&mut self) {
        if self.stopped {
            return;
        }
        #[cfg(unix)]
        if let Some(mut tty) = self.tty.take() {
            while !drain_reply_probe(&mut tty, &mut self.scan, self.deadline) {
                std::thread::sleep(Duration::from_millis(5));
            }
            self.stopped = true;
            self.confirmed = self.scan.saw_flags();
            return;
        }
        self.stopped = true;
    }

    /// User keystrokes collected during the probe (replies stripped).
    fn typed(&self) -> Vec<u8> {
        strip_replies(&self.scan.buf)
    }
}

async fn event_loop(
    app: &mut app::App,
    typed: &[u8],
    probe: &mut EnhanceProbe,
) -> Result<(), String> {
    // The probe has already settled (see run_inner): push the flags now,
    // before the first draw and before EventStream reads anything.
    if probe.confirmed && !probe.pushed {
        let _ = execute!(
            io::stdout(),
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        );
    }
    let backend = ratatui::backend::CrosstermBackend::new(io::stdout());
    let mut terminal = ratatui::Terminal::new(backend).map_err(|e| e.to_string())?;
    let mut input = Some(EventStream::new());
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    let mut cursor = SetCursorStyle::DefaultUserShape;
    let mut title = String::new();
    let mut early = Some(typed);
    loop {
        #[cfg(windows)]
        if let Some(error) = app.console_decision_error.take() {
            return Err(error);
        }
        if app.wants_editor() {
            // The editor owns the terminal: stop reading input first.
            drop(input.take());
            let mouse = app.mouse;
            let enhance = probe.confirmed;
            let (input, terminal, cursor) = (&mut input, &mut terminal, &mut cursor);
            let ext = app.editor_ext();
            // The terminal is restored before the result is applied.
            app.run_editor(|text| async move {
                let result = external_edit(mouse, enhance, text, ext).await;
                *input = Some(EventStream::new());
                let _ = repaint_all(terminal);
                *cursor = SetCursorStyle::DefaultUserShape;
                result
            })
            .await;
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
            continue;
        }
        let (engine_rx, term_rx) = app.channels();
        tokio::select! {
            ev = async {
                match input.as_mut() {
                    Some(i) => i.next().await,
                    None => std::future::pending().await,
                }
            } => match ev {
                Some(Ok(ev)) => app.on_term(ev),
                Some(Err(e)) => return Err(e.to_string()),
                None => break,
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

    #[test]
    fn reply_scan_detects_flags_pda_and_osc11() {
        let mut scan = ReplyScan::new();
        assert!(!scan.saw_flags() && !scan.saw_pda() && !scan.saw_osc11());
        scan.push(b"hello\x1b[?1u\x1b[?64;1c");
        assert!(scan.saw_flags());
        assert!(scan.saw_pda());
        // A zero flags reply is not support.
        let mut zero = ReplyScan::new();
        zero.push(b"\x1b[?0u");
        assert!(!zero.saw_flags());
        // PDA-only does not imply flags.
        let mut pda = ReplyScan::new();
        pda.push(b"\x1b[?64c");
        assert!(pda.saw_pda() && !pda.saw_flags());
        let mut osc = ReplyScan::new();
        osc.push(b"\x1b]11;rgb:0000/0000/0000\x07");
        assert!(osc.saw_osc11());
    }

    #[test]
    fn strip_replies_keeps_typed_bytes() {
        assert_eq!(
            strip_replies(b"ab\x1b[?1u\x1b[?64;1cxy\x1b]11;rgb:ffff/ffff/ffff\x07z"),
            b"abxyz"
        );
        // Unrelated sequences pass through untouched.
        assert_eq!(strip_replies(b"\x1b[Ac"), b"\x1b[Ac");
        assert_eq!(
            strip_replies(b"\x1b]8;;http://x\x07link"),
            b"\x1b]8;;http://x\x07link"
        );
    }
}
