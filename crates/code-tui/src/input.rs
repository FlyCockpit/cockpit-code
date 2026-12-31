//! Persistent incremental terminal input decoder and reader.
//!
//! On Unix, a single reader thread owns raw tty reads and feeds bytes into one
//! persistent [`InputDecoder`] for the entire session (paused only around an
//! external editor). Terminal query replies (kitty keyboard flags `CSI ? <n> u`,
//! primary device attributes `CSI ? ... c`, and OSC 11 background color) are
//! tracked independently and absorbed cleanly across arbitrary read boundaries,
//! so partial replies or escape/UTF-8 fragments never leak into user input.
use crate::theme;
use ratatui::crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers, MediaKeyCode,
    ModifierKeyCode, MouseButton, MouseEvent, MouseEventKind,
};
use std::io;

/// Maximum length of a CSI parameter/intermediate section before treating it as
/// corrupt/unterminated.
const MAX_CSI_LEN: usize = 128;
/// Maximum length of an OSC 11 reply before treating it as corrupt/unterminated.
const MAX_OSC_LEN: usize = 128;
/// Idle timeout before flushing an ambiguous 1- or 2-byte escape prefix
/// (`ESC`, `ESC [`, `ESC ]`, `ESC O`) as a standalone key.
#[cfg(unix)]
const ESCAPE_FLUSH_MS: i32 = 25;

/// Decoded item emitted by [`InputDecoder`] and [`TerminalInput`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TermInput {
    Event(Event),
    BackgroundDark(bool),
    KittySupported,
    KittySettled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Osc11State {
    Disabled,
    Pending,
    Resolved,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KittyState {
    Disabled,
    Pending,
    Supported,
    Unsupported,
}

enum Step {
    Continue,
    NeedMore,
}

/// Persistent incremental decoder shared across startup probing and the main
/// event loop. Retains incomplete escape, reply, bracketed-paste, and UTF-8
/// byte sequences across chunk boundaries.
pub(crate) struct InputDecoder {
    buf: Vec<u8>,
    paste: Option<Vec<u8>>,
    osc11: Osc11State,
    kitty: KittyState,
    saw_pda: bool,
}

impl InputDecoder {
    pub(crate) fn new(probe_osc11: bool, probe_kitty: bool) -> Self {
        Self {
            buf: Vec::with_capacity(256),
            paste: None,
            osc11: if probe_osc11 {
                Osc11State::Pending
            } else {
                Osc11State::Disabled
            },
            kitty: if probe_kitty {
                KittyState::Pending
            } else {
                KittyState::Disabled
            },
            saw_pda: false,
        }
    }

    pub(crate) fn kitty_pending(&self) -> bool {
        self.kitty == KittyState::Pending
    }

    pub(crate) fn osc11_pending(&self) -> bool {
        self.osc11 == Osc11State::Pending
    }

    #[cfg(test)]
    pub(crate) fn kitty_supported(&self) -> bool {
        self.kitty == KittyState::Supported
    }

    /// Discard any incomplete wire bytes (e.g. after returning from an external
    /// editor where `tcflush` ran) while preserving unresolved probe states.
    pub(crate) fn reset_wire_buffer(&mut self) {
        self.buf.clear();
        self.paste = None;
    }

    /// True only when the buffer holds a 1- or 2-byte escape prefix that could
    /// be a literal `Esc` or `Alt+[` / `Alt+]` / `Alt+O` keystroke rather than
    /// an already-identified CSI/OSC sequence in flight.
    pub(crate) fn has_ambiguous_escape(&self) -> bool {
        self.paste.is_none()
            && matches!(
                self.buf.as_slice(),
                b"\x1b" | b"\x1b[" | b"\x1b]" | b"\x1bO"
            )
    }

    /// Append a chunk of raw bytes and drain every complete event or reply.
    pub(crate) fn push(&mut self, bytes: &[u8]) -> Vec<TermInput> {
        self.buf.extend_from_slice(bytes);
        let mut out = Vec::new();
        while !self.buf.is_empty() {
            match self.step(&mut out) {
                Step::Continue => {}
                Step::NeedMore => break,
            }
        }
        out
    }

    /// Flush an ambiguous 1- or 2-byte escape prefix after an idle timeout.
    /// Incomplete multi-byte replies (like `ESC [ ?` or `ESC ] 11 ; ...`) and
    /// partial UTF-8 sequences are never flushed prematurely.
    pub(crate) fn flush_escape_timeout(&mut self) -> Vec<TermInput> {
        if !self.has_ambiguous_escape() {
            return Vec::new();
        }
        let key = match self.buf.as_slice() {
            b"\x1b" => KeyEvent::from(KeyCode::Esc),
            b"\x1b[" => KeyEvent::new(KeyCode::Char('['), KeyModifiers::ALT),
            b"\x1b]" => KeyEvent::new(KeyCode::Char(']'), KeyModifiers::ALT),
            b"\x1bO" => KeyEvent::new(KeyCode::Char('O'), KeyModifiers::ALT),
            _ => return Vec::new(),
        };
        self.buf.clear();
        vec![TermInput::Event(Event::Key(key))]
    }

    fn step(&mut self, out: &mut Vec<TermInput>) -> Step {
        if self.paste.is_some() {
            return self.step_paste(out);
        }
        if self.buf.is_empty() {
            return Step::NeedMore;
        }
        if self.buf[0] == 0x1b {
            return self.step_escape(out);
        }
        self.step_plain(out)
    }

    fn step_paste(&mut self, out: &mut Vec<TermInput>) -> Step {
        const END: &[u8] = b"\x1b[201~";
        if let Some(pos) = self.buf.windows(END.len()).position(|w| w == END) {
            let mut paste = self.paste.take().expect("paste active");
            paste.extend_from_slice(&self.buf[..pos]);
            self.buf.drain(..pos + END.len());
            out.push(TermInput::Event(Event::Paste(
                String::from_utf8_lossy(&paste).into_owned(),
            )));
            return Step::Continue;
        }
        // Keep only a trailing suffix that could still complete `ESC [ 201 ~`.
        let keep = (1..END.len())
            .rev()
            .find(|&len| self.buf.len() >= len && self.buf.ends_with(&END[..len]))
            .unwrap_or(0);
        let flush = self.buf.len() - keep;
        if flush > 0 {
            if let Some(paste) = &mut self.paste {
                paste.extend_from_slice(&self.buf[..flush]);
            }
            self.buf.drain(..flush);
        }
        Step::NeedMore
    }

    fn step_escape(&mut self, out: &mut Vec<TermInput>) -> Step {
        if self.buf.len() == 1 {
            return Step::NeedMore;
        }
        match self.buf[1] {
            b'[' => self.step_csi(out),
            b']' => self.step_osc(out),
            b'O' => self.step_ss3(out),
            0x1b => {
                self.buf.drain(..1);
                out.push(TermInput::Event(Event::Key(KeyCode::Esc.into())));
                Step::Continue
            }
            _ => match decode_plain(&self.buf[1..]) {
                Plain::NeedMore => Step::NeedMore,
                Plain::Invalid(n) => {
                    self.buf.drain(..1 + n);
                    Step::Continue
                }
                Plain::Key(mut key, n) => {
                    key.modifiers |= KeyModifiers::ALT;
                    self.buf.drain(..1 + n);
                    out.push(TermInput::Event(Event::Key(key)));
                    Step::Continue
                }
            },
        }
    }

    fn step_ss3(&mut self, out: &mut Vec<TermInput>) -> Step {
        if self.buf.len() < 3 {
            return Step::NeedMore;
        }
        let code = match self.buf[2] {
            b'A' => Some(KeyCode::Up),
            b'B' => Some(KeyCode::Down),
            b'C' => Some(KeyCode::Right),
            b'D' => Some(KeyCode::Left),
            b'H' => Some(KeyCode::Home),
            b'F' => Some(KeyCode::End),
            v @ b'P'..=b'S' => Some(KeyCode::F(1 + v - b'P')),
            _ => None,
        };
        self.buf.drain(..3);
        if let Some(code) = code {
            out.push(TermInput::Event(Event::Key(code.into())));
        }
        Step::Continue
    }

    fn step_osc(&mut self, out: &mut Vec<TermInput>) -> Step {
        if self.buf.len() < 3 {
            return Step::NeedMore;
        }
        let rest = &self.buf[2..];
        // Could still be the prefix of `ESC ] 11 ; ...`.
        if b"11;".starts_with(rest) {
            return Step::NeedMore;
        }
        if !rest.starts_with(b"11;") {
            // Not an OSC 11 reply (e.g. Alt+] followed by a key).
            self.buf.drain(..2);
            out.push(TermInput::Event(Event::Key(KeyEvent::new(
                KeyCode::Char(']'),
                KeyModifiers::ALT,
            ))));
            return Step::Continue;
        }
        let mut i = 5;
        let mut end = None;
        while i < self.buf.len() {
            if self.buf[i] == 0x07 {
                end = Some(i + 1);
                break;
            }
            if self.buf[i] == 0x1b {
                if i + 1 >= self.buf.len() {
                    return Step::NeedMore;
                }
                if self.buf[i + 1] == b'\\' {
                    end = Some(i + 2);
                    break;
                }
            }
            i += 1;
        }
        let Some(end) = end else {
            if self.buf.len() >= MAX_OSC_LEN {
                self.buf.clear();
                return Step::Continue;
            }
            return Step::NeedMore;
        };
        if self.osc11 == Osc11State::Pending
            && let Some(luma) = theme::parse_osc11_luma(&self.buf[..end])
        {
            self.osc11 = Osc11State::Resolved;
            out.push(TermInput::BackgroundDark(theme::luma_is_dark(luma)));
        }
        // OSC 11 is tracked independently and never settles the keyboard probe.
        self.buf.drain(..end);
        Step::Continue
    }

    fn step_csi(&mut self, out: &mut Vec<TermInput>) -> Step {
        if self.buf.len() < 3 {
            return Step::NeedMore;
        }
        // X10 normal mouse encoding: ESC [ M cb cx cy (fixed 6 bytes).
        if self.buf[2] == b'M' {
            if self.buf.len() < 6 {
                return Step::NeedMore;
            }
            let event = parse_normal_mouse(self.buf[3], self.buf[4], self.buf[5]);
            self.buf.drain(..6);
            if let Some(ev) = event {
                out.push(TermInput::Event(ev));
            }
            return Step::Continue;
        }
        // Linux console F1..F5: ESC [ [ A..E (fixed 4 bytes).
        if self.buf[2] == b'[' {
            if self.buf.len() < 4 {
                return Step::NeedMore;
            }
            let code = match self.buf[3] {
                v @ b'A'..=b'E' => Some(KeyCode::F(1 + v - b'A')),
                _ => None,
            };
            self.buf.drain(..4);
            if let Some(code) = code {
                out.push(TermInput::Event(Event::Key(code.into())));
            }
            return Step::Continue;
        }
        let mut j = 2;
        while j < self.buf.len() && !(0x40..=0x7e).contains(&self.buf[j]) {
            if j - 2 >= MAX_CSI_LEN {
                self.buf.drain(..j);
                return Step::Continue;
            }
            j += 1;
        }
        if j >= self.buf.len() {
            return Step::NeedMore;
        }
        let fin = self.buf[j];
        let params: Vec<u8> = self.buf[2..j].to_vec();
        self.buf.drain(..=j);

        // Terminal query replies: absorb cleanly and update independent probe state.
        if is_kitty_flags_reply(&params, fin) {
            if self.kitty == KittyState::Pending {
                self.kitty = KittyState::Supported;
                out.push(TermInput::KittySupported);
            }
            return Step::Continue;
        }
        if is_pda_reply(&params, fin) {
            self.saw_pda = true;
            match self.kitty {
                KittyState::Pending => {
                    self.kitty = KittyState::Unsupported;
                    out.push(TermInput::KittySettled);
                }
                KittyState::Supported => {
                    out.push(TermInput::KittySettled);
                }
                KittyState::Disabled | KittyState::Unsupported => {}
            }
            return Step::Continue;
        }
        if params == b"200" && fin == b'~' {
            self.paste = Some(Vec::new());
            return Step::Continue;
        }
        if params == b"201" && fin == b'~' {
            return Step::Continue;
        }
        if let Some(ev) = parse_csi_event(&params, fin) {
            out.push(TermInput::Event(ev));
        }
        Step::Continue
    }

    fn step_plain(&mut self, out: &mut Vec<TermInput>) -> Step {
        match decode_plain(&self.buf) {
            Plain::NeedMore => Step::NeedMore,
            Plain::Invalid(n) => {
                self.buf.drain(..n);
                Step::Continue
            }
            Plain::Key(key, n) => {
                self.buf.drain(..n);
                out.push(TermInput::Event(Event::Key(key)));
                Step::Continue
            }
        }
    }
}

/// Recognizes every valid kitty keyboard flags reply `CSI ? <digits> u`,
/// including `CSI ? 0 u` (protocol supported, 0 flags currently enabled).
fn is_kitty_flags_reply(params: &[u8], fin: u8) -> bool {
    fin == b'u'
        && params.starts_with(b"?")
        && params.len() >= 2
        && params[1..].iter().all(u8::is_ascii_digit)
}

/// Recognizes primary device attributes replies `CSI ? <digits and ';'> c`.
fn is_pda_reply(params: &[u8], fin: u8) -> bool {
    fin == b'c'
        && params.starts_with(b"?")
        && params[1..].iter().any(u8::is_ascii_digit)
        && params[1..].iter().all(|&b| b.is_ascii_digit() || b == b';')
}

enum Plain {
    NeedMore,
    Invalid(usize),
    Key(KeyEvent, usize),
}

fn decode_plain(buf: &[u8]) -> Plain {
    if buf.is_empty() {
        return Plain::NeedMore;
    }
    let b = buf[0];
    let key = match b {
        b'\r' => KeyEvent::from(KeyCode::Enter),
        b'\t' => KeyEvent::from(KeyCode::Tab),
        0x7f => KeyEvent::from(KeyCode::Backspace),
        0x00 => KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL),
        0x01..=0x1a => KeyEvent::new(KeyCode::Char((b - 1 + b'a') as char), KeyModifiers::CONTROL),
        0x1c..=0x1f => KeyEvent::new(
            KeyCode::Char((b - 0x1c + b'4') as char),
            KeyModifiers::CONTROL,
        ),
        0x20..=0x7e => char_to_key(b as char),
        0x1b => KeyEvent::from(KeyCode::Esc),
        _ => {
            let slice = &buf[..buf.len().min(4)];
            match std::str::from_utf8(slice) {
                Ok(s) => {
                    let ch = s.chars().next().expect("non-empty utf8");
                    return Plain::Key(char_to_key(ch), ch.len_utf8());
                }
                Err(err) => {
                    if err.valid_up_to() > 0 {
                        let valid =
                            std::str::from_utf8(&slice[..err.valid_up_to()]).expect("valid prefix");
                        let ch = valid.chars().next().expect("non-empty prefix");
                        return Plain::Key(char_to_key(ch), ch.len_utf8());
                    }
                    return match err.error_len() {
                        None => Plain::NeedMore,
                        Some(n) => Plain::Invalid(n),
                    };
                }
            }
        }
    };
    Plain::Key(key, 1)
}

fn char_to_key(c: char) -> KeyEvent {
    let modifiers = if c.is_uppercase() {
        KeyModifiers::SHIFT
    } else {
        KeyModifiers::NONE
    };
    KeyEvent::new(KeyCode::Char(c), modifiers)
}

fn parse_csi_event(params: &[u8], fin: u8) -> Option<Event> {
    if params.is_empty() {
        return match fin {
            b'A' => Some(Event::Key(KeyCode::Up.into())),
            b'B' => Some(Event::Key(KeyCode::Down.into())),
            b'C' => Some(Event::Key(KeyCode::Right.into())),
            b'D' => Some(Event::Key(KeyCode::Left.into())),
            b'H' => Some(Event::Key(KeyCode::Home.into())),
            b'F' => Some(Event::Key(KeyCode::End.into())),
            b'P' => Some(Event::Key(KeyCode::F(1).into())),
            b'Q' => Some(Event::Key(KeyCode::F(2).into())),
            b'R' => Some(Event::Key(KeyCode::F(3).into())),
            b'S' => Some(Event::Key(KeyCode::F(4).into())),
            b'Z' => Some(Event::Key(KeyEvent::new_with_kind(
                KeyCode::BackTab,
                KeyModifiers::SHIFT,
                KeyEventKind::Press,
            ))),
            b'I' => Some(Event::FocusGained),
            b'O' => Some(Event::FocusLost),
            _ => None,
        };
    }
    if params.starts_with(b"<") && (fin == b'M' || fin == b'm') {
        return parse_sgr_mouse(&params[1..], fin == b'm');
    }
    if fin == b'M' && params.iter().filter(|&&b| b == b';').count() == 2 {
        return parse_rxvt_mouse(params);
    }
    let s = std::str::from_utf8(params).ok()?;
    match fin {
        b'u' => parse_csi_u(s),
        b'~' => parse_csi_tilde(s),
        b'A' | b'B' | b'C' | b'D' | b'F' | b'H' | b'P' | b'Q' | b'R' | b'S' => {
            parse_csi_modified_key(s, fin)
        }
        _ => None,
    }
}

fn parse_modifiers(mask: u8) -> KeyModifiers {
    let m = mask.saturating_sub(1);
    let mut out = KeyModifiers::empty();
    if m & 1 != 0 {
        out |= KeyModifiers::SHIFT;
    }
    if m & 2 != 0 {
        out |= KeyModifiers::ALT;
    }
    if m & 4 != 0 {
        out |= KeyModifiers::CONTROL;
    }
    if m & 8 != 0 {
        out |= KeyModifiers::SUPER;
    }
    if m & 16 != 0 {
        out |= KeyModifiers::HYPER;
    }
    if m & 32 != 0 {
        out |= KeyModifiers::META;
    }
    out
}

fn parse_modifier_state(mask: u8) -> KeyEventState {
    let m = mask.saturating_sub(1);
    let mut state = KeyEventState::empty();
    if m & 64 != 0 {
        state |= KeyEventState::CAPS_LOCK;
    }
    if m & 128 != 0 {
        state |= KeyEventState::NUM_LOCK;
    }
    state
}

fn parse_event_kind(kind: u8) -> KeyEventKind {
    match kind {
        1 => KeyEventKind::Press,
        2 => KeyEventKind::Repeat,
        3 => KeyEventKind::Release,
        _ => KeyEventKind::Press,
    }
}

fn parse_mod_and_kind(part: Option<&str>) -> (KeyModifiers, KeyEventKind, KeyEventState) {
    let Some(part) = part else {
        return (KeyModifiers::NONE, KeyEventKind::Press, KeyEventState::NONE);
    };
    let mut sub = part.split(':');
    let mask = sub.next().and_then(|v| v.parse::<u8>().ok()).unwrap_or(1);
    let kind = sub
        .next()
        .and_then(|v| v.parse::<u8>().ok())
        .map(parse_event_kind)
        .unwrap_or(KeyEventKind::Press);
    (parse_modifiers(mask), kind, parse_modifier_state(mask))
}

fn parse_csi_modified_key(params: &str, fin: u8) -> Option<Event> {
    let mut parts = params.split(';');
    let first = parts.next();
    // Handle both `CSI 1 ; <mod> <fin>` (and `CSI ; <mod> <fin>`) and
    // single-parameter modified cursor keys like `CSI 5 D` (Ctrl+Left).
    let mod_part = parts.next().or(first);
    if let Some(p) = mod_part
        && !p.is_empty()
        && p.split(':')
            .next()
            .and_then(|v| v.parse::<u8>().ok())
            .is_none()
    {
        return None;
    }
    let (modifiers, kind, state) = parse_mod_and_kind(mod_part);
    let code = match fin {
        b'A' => KeyCode::Up,
        b'B' => KeyCode::Down,
        b'C' => KeyCode::Right,
        b'D' => KeyCode::Left,
        b'F' => KeyCode::End,
        b'H' => KeyCode::Home,
        b'P' => KeyCode::F(1),
        b'Q' => KeyCode::F(2),
        b'R' => KeyCode::F(3),
        b'S' => KeyCode::F(4),
        _ => return None,
    };
    Some(Event::Key(KeyEvent::new_with_kind_and_state(
        code, modifiers, kind, state,
    )))
}

fn parse_csi_tilde(params: &str) -> Option<Event> {
    let mut parts = params.split(';');
    let first = parts.next()?.parse::<u32>().ok()?;
    // xterm modifyOtherKeys: `CSI 27 ; <mod> ; <codepoint> ~`.
    if first == 27
        && let (Some(mod_part), Some(cp_part)) = (parts.next(), parts.next())
    {
        let (modifiers, kind, state) = parse_mod_and_kind(Some(mod_part));
        let cp = cp_part.parse::<u32>().ok()?;
        let code = codepoint_to_keycode(cp, modifiers)?;
        return Some(Event::Key(KeyEvent::new_with_kind_and_state(
            code, modifiers, kind, state,
        )));
    }
    let (modifiers, kind, state) = parse_mod_and_kind(parts.next());
    let code = match first {
        1 | 7 => KeyCode::Home,
        2 => KeyCode::Insert,
        3 => KeyCode::Delete,
        4 | 8 => KeyCode::End,
        5 => KeyCode::PageUp,
        6 => KeyCode::PageDown,
        v @ 11..=15 => KeyCode::F((v - 10) as u8),
        v @ 17..=21 => KeyCode::F((v - 11) as u8),
        v @ 23..=26 => KeyCode::F((v - 12) as u8),
        v @ 28..=29 => KeyCode::F((v - 15) as u8),
        v @ 31..=34 => KeyCode::F((v - 17) as u8),
        _ => return None,
    };
    Some(Event::Key(KeyEvent::new_with_kind_and_state(
        code, modifiers, kind, state,
    )))
}

fn parse_csi_u(params: &str) -> Option<Event> {
    let mut parts = params.split(';');
    let mut codepoints = parts.next()?.split(':');
    let codepoint = codepoints.next()?.parse::<u32>().ok()?;
    let (mut modifiers, kind, mod_state) = parse_mod_and_kind(parts.next());
    let (mut code, key_state) = translate_functional_key(codepoint).or_else(|| {
        codepoint_to_keycode(codepoint, modifiers).map(|c| (c, KeyEventState::empty()))
    })?;
    if let KeyCode::Modifier(m) = code {
        match m {
            ModifierKeyCode::LeftAlt | ModifierKeyCode::RightAlt => modifiers |= KeyModifiers::ALT,
            ModifierKeyCode::LeftControl | ModifierKeyCode::RightControl => {
                modifiers |= KeyModifiers::CONTROL
            }
            ModifierKeyCode::LeftShift | ModifierKeyCode::RightShift => {
                modifiers |= KeyModifiers::SHIFT
            }
            ModifierKeyCode::LeftSuper | ModifierKeyCode::RightSuper => {
                modifiers |= KeyModifiers::SUPER
            }
            ModifierKeyCode::LeftHyper | ModifierKeyCode::RightHyper => {
                modifiers |= KeyModifiers::HYPER
            }
            ModifierKeyCode::LeftMeta | ModifierKeyCode::RightMeta => {
                modifiers |= KeyModifiers::META
            }
            _ => {}
        }
    }
    if modifiers.contains(KeyModifiers::SHIFT)
        && let Some(shifted) = codepoints
            .next()
            .and_then(|s| s.parse::<u32>().ok())
            .and_then(char::from_u32)
    {
        code = KeyCode::Char(shifted);
        modifiers.remove(KeyModifiers::SHIFT);
    }
    Some(Event::Key(KeyEvent::new_with_kind_and_state(
        code,
        modifiers,
        kind,
        key_state | mod_state,
    )))
}

fn codepoint_to_keycode(codepoint: u32, modifiers: KeyModifiers) -> Option<KeyCode> {
    let ch = char::from_u32(codepoint)?;
    Some(match ch {
        '\x1b' => KeyCode::Esc,
        '\r' => KeyCode::Enter,
        '\t' if modifiers.contains(KeyModifiers::SHIFT) => KeyCode::BackTab,
        '\t' => KeyCode::Tab,
        '\x7f' => KeyCode::Backspace,
        c => KeyCode::Char(c),
    })
}

fn translate_functional_key(codepoint: u32) -> Option<(KeyCode, KeyEventState)> {
    let keypad = match codepoint {
        57399 => Some(KeyCode::Char('0')),
        57400 => Some(KeyCode::Char('1')),
        57401 => Some(KeyCode::Char('2')),
        57402 => Some(KeyCode::Char('3')),
        57403 => Some(KeyCode::Char('4')),
        57404 => Some(KeyCode::Char('5')),
        57405 => Some(KeyCode::Char('6')),
        57406 => Some(KeyCode::Char('7')),
        57407 => Some(KeyCode::Char('8')),
        57408 => Some(KeyCode::Char('9')),
        57409 => Some(KeyCode::Char('.')),
        57410 => Some(KeyCode::Char('/')),
        57411 => Some(KeyCode::Char('*')),
        57412 => Some(KeyCode::Char('-')),
        57413 => Some(KeyCode::Char('+')),
        57414 => Some(KeyCode::Enter),
        57415 => Some(KeyCode::Char('=')),
        57416 => Some(KeyCode::Char(',')),
        57417 => Some(KeyCode::Left),
        57418 => Some(KeyCode::Right),
        57419 => Some(KeyCode::Up),
        57420 => Some(KeyCode::Down),
        57421 => Some(KeyCode::PageUp),
        57422 => Some(KeyCode::PageDown),
        57423 => Some(KeyCode::Home),
        57424 => Some(KeyCode::End),
        57425 => Some(KeyCode::Insert),
        57426 => Some(KeyCode::Delete),
        57427 => Some(KeyCode::KeypadBegin),
        _ => None,
    };
    if let Some(code) = keypad {
        return Some((code, KeyEventState::KEYPAD));
    }
    let other = match codepoint {
        57358 => KeyCode::CapsLock,
        57359 => KeyCode::ScrollLock,
        57360 => KeyCode::NumLock,
        57361 => KeyCode::PrintScreen,
        57362 => KeyCode::Pause,
        57363 => KeyCode::Menu,
        v @ 57376..=57398 => KeyCode::F((13 + v - 57376) as u8),
        57428 => KeyCode::Media(MediaKeyCode::Play),
        57429 => KeyCode::Media(MediaKeyCode::Pause),
        57430 => KeyCode::Media(MediaKeyCode::PlayPause),
        57431 => KeyCode::Media(MediaKeyCode::Reverse),
        57432 => KeyCode::Media(MediaKeyCode::Stop),
        57433 => KeyCode::Media(MediaKeyCode::FastForward),
        57434 => KeyCode::Media(MediaKeyCode::Rewind),
        57435 => KeyCode::Media(MediaKeyCode::TrackNext),
        57436 => KeyCode::Media(MediaKeyCode::TrackPrevious),
        57437 => KeyCode::Media(MediaKeyCode::Record),
        57438 => KeyCode::Media(MediaKeyCode::LowerVolume),
        57439 => KeyCode::Media(MediaKeyCode::RaiseVolume),
        57440 => KeyCode::Media(MediaKeyCode::MuteVolume),
        57441 => KeyCode::Modifier(ModifierKeyCode::LeftShift),
        57442 => KeyCode::Modifier(ModifierKeyCode::LeftControl),
        57443 => KeyCode::Modifier(ModifierKeyCode::LeftAlt),
        57444 => KeyCode::Modifier(ModifierKeyCode::LeftSuper),
        57445 => KeyCode::Modifier(ModifierKeyCode::LeftHyper),
        57446 => KeyCode::Modifier(ModifierKeyCode::LeftMeta),
        57447 => KeyCode::Modifier(ModifierKeyCode::RightShift),
        57448 => KeyCode::Modifier(ModifierKeyCode::RightControl),
        57449 => KeyCode::Modifier(ModifierKeyCode::RightAlt),
        57450 => KeyCode::Modifier(ModifierKeyCode::RightSuper),
        57451 => KeyCode::Modifier(ModifierKeyCode::RightHyper),
        57452 => KeyCode::Modifier(ModifierKeyCode::RightMeta),
        57453 => KeyCode::Modifier(ModifierKeyCode::IsoLevel3Shift),
        57454 => KeyCode::Modifier(ModifierKeyCode::IsoLevel5Shift),
        _ => return None,
    };
    Some((other, KeyEventState::empty()))
}

fn parse_mouse_cb(cb: u8) -> Option<(MouseEventKind, KeyModifiers)> {
    let button = (cb & 0b0000_0011) | ((cb & 0b1100_0000) >> 4);
    let dragging = cb & 0b0010_0000 != 0;
    let kind = match (button, dragging) {
        (0, false) => MouseEventKind::Down(MouseButton::Left),
        (1, false) => MouseEventKind::Down(MouseButton::Middle),
        (2, false) => MouseEventKind::Down(MouseButton::Right),
        (0, true) => MouseEventKind::Drag(MouseButton::Left),
        (1, true) => MouseEventKind::Drag(MouseButton::Middle),
        (2, true) => MouseEventKind::Drag(MouseButton::Right),
        (3, false) => MouseEventKind::Up(MouseButton::Left),
        (3, true) | (4, true) | (5, true) => MouseEventKind::Moved,
        (4, false) => MouseEventKind::ScrollUp,
        (5, false) => MouseEventKind::ScrollDown,
        (6, false) => MouseEventKind::ScrollLeft,
        (7, false) => MouseEventKind::ScrollRight,
        _ => return None,
    };
    let mut modifiers = KeyModifiers::empty();
    if cb & 0b0000_0100 != 0 {
        modifiers |= KeyModifiers::SHIFT;
    }
    if cb & 0b0000_1000 != 0 {
        modifiers |= KeyModifiers::ALT;
    }
    if cb & 0b0001_0000 != 0 {
        modifiers |= KeyModifiers::CONTROL;
    }
    Some((kind, modifiers))
}

fn parse_normal_mouse(cb: u8, cx: u8, cy: u8) -> Option<Event> {
    let (kind, modifiers) = parse_mouse_cb(cb.checked_sub(32)?)?;
    Some(Event::Mouse(MouseEvent {
        kind,
        column: u16::from(cx.saturating_sub(32)).saturating_sub(1),
        row: u16::from(cy.saturating_sub(32)).saturating_sub(1),
        modifiers,
    }))
}

fn parse_rxvt_mouse(params: &[u8]) -> Option<Event> {
    let s = std::str::from_utf8(params).ok()?;
    let mut parts = s.split(';');
    let cb = parts.next()?.parse::<u8>().ok()?.checked_sub(32)?;
    let (kind, modifiers) = parse_mouse_cb(cb)?;
    let column = parts.next()?.parse::<u16>().ok()?.saturating_sub(1);
    let row = parts.next()?.parse::<u16>().ok()?.saturating_sub(1);
    Some(Event::Mouse(MouseEvent {
        kind,
        column,
        row,
        modifiers,
    }))
}

fn parse_sgr_mouse(params: &[u8], released: bool) -> Option<Event> {
    let s = std::str::from_utf8(params).ok()?;
    let mut parts = s.split(';');
    let cb = parts.next()?.parse::<u8>().ok()?;
    let (mut kind, modifiers) = parse_mouse_cb(cb)?;
    let column = parts.next()?.parse::<u16>().ok()?.saturating_sub(1);
    let row = parts.next()?.parse::<u16>().ok()?.saturating_sub(1);
    if released && let MouseEventKind::Down(btn) = kind {
        kind = MouseEventKind::Up(btn);
    }
    Some(Event::Mouse(MouseEvent {
        kind,
        column,
        row,
        modifiers,
    }))
}

/// Unresolved startup probes that should be re-queried after resuming from an
/// external editor.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct PendingProbes {
    osc11: bool,
    kitty: bool,
}

impl PendingProbes {
    pub(crate) fn osc11(self) -> bool {
        self.osc11
    }

    pub(crate) fn kitty(self) -> bool {
        self.kitty
    }
}

/// Persistent terminal input stream.
///
/// On Unix, a dedicated thread reads a `FD_CLOEXEC`, `O_NONBLOCK` tty
/// descriptor through a single [`InputDecoder`]. [`TerminalInput::pause`] stops
/// tty reads and joins the thread while retaining both queued events and the
/// decoder's probe state; [`TerminalInput::resume`] restarts reading without
/// losing buffered events.
#[cfg(unix)]
pub(crate) struct TerminalInput {
    tx: tokio::sync::mpsc::UnboundedSender<Option<io::Result<TermInput>>>,
    rx: tokio::sync::mpsc::UnboundedReceiver<Option<io::Result<TermInput>>>,
    state: UnixInputState,
    closed: bool,
}

#[cfg(unix)]
enum UnixInputState {
    Running {
        wake_write: std::os::fd::OwnedFd,
        thread: std::thread::JoinHandle<InputDecoder>,
    },
    Paused(Option<InputDecoder>),
}

#[cfg(unix)]
impl TerminalInput {
    pub(crate) fn start(probe_osc11: bool, probe_kitty: bool) -> io::Result<Self> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let tty_fd = open_tty_read_fd()?;
        let state = spawn_unix_reader(
            tty_fd,
            InputDecoder::new(probe_osc11, probe_kitty),
            tx.clone(),
        )?;
        Ok(Self {
            tx,
            rx,
            state,
            closed: false,
        })
    }

    #[cfg(test)]
    fn start_with_fd(
        tty_fd: std::os::fd::OwnedFd,
        probe_osc11: bool,
        probe_kitty: bool,
    ) -> io::Result<Self> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let state = spawn_unix_reader(
            tty_fd,
            InputDecoder::new(probe_osc11, probe_kitty),
            tx.clone(),
        )?;
        Ok(Self {
            tx,
            rx,
            state,
            closed: false,
        })
    }

    pub(crate) async fn next(&mut self) -> Option<io::Result<TermInput>> {
        if self.closed {
            return None;
        }
        match self.rx.recv().await {
            Some(Some(Ok(item))) => Some(Ok(item)),
            Some(Some(Err(err))) => {
                self.closed = true;
                Some(Err(err))
            }
            Some(None) | None => {
                self.closed = true;
                None
            }
        }
    }

    /// Stop reading the tty and join the reader thread while preserving all
    /// queued events and the decoder's unresolved probe state.
    pub(crate) fn pause(&mut self) {
        let prev = std::mem::replace(&mut self.state, UnixInputState::Paused(None));
        let UnixInputState::Running { wake_write, thread } = prev else {
            self.state = prev;
            return;
        };
        signal_wake(&wake_write);
        drop(wake_write);
        let decoder = thread.join().ok();
        self.state = UnixInputState::Paused(decoder);
    }

    /// Resume reading from the tty with the preserved decoder and event queue.
    /// Returns any startup probes that are still unresolved so the caller can
    /// re-issue their queries.
    pub(crate) fn resume(&mut self) -> io::Result<PendingProbes> {
        self.resume_with_fd(open_tty_read_fd()?)
    }

    fn resume_with_fd(&mut self, tty_fd: std::os::fd::OwnedFd) -> io::Result<PendingProbes> {
        if matches!(self.state, UnixInputState::Running { .. }) {
            return Ok(PendingProbes::default());
        }
        let mut decoder = match &mut self.state {
            UnixInputState::Paused(slot) => slot
                .take()
                .unwrap_or_else(|| InputDecoder::new(false, false)),
            UnixInputState::Running { .. } => unreachable!(),
        };
        decoder.reset_wire_buffer();
        let pending = PendingProbes {
            osc11: decoder.osc11_pending(),
            kitty: decoder.kitty_pending(),
        };
        self.state = spawn_unix_reader(tty_fd, decoder, self.tx.clone())?;
        self.closed = false;
        Ok(pending)
    }
}

#[cfg(unix)]
impl Drop for TerminalInput {
    fn drop(&mut self) {
        self.pause();
    }
}

#[cfg(unix)]
fn spawn_unix_reader(
    tty_fd: std::os::fd::OwnedFd,
    decoder: InputDecoder,
    tx: tokio::sync::mpsc::UnboundedSender<Option<io::Result<TermInput>>>,
) -> io::Result<UnixInputState> {
    let (wake_read, wake_write) = make_wake_pipe()?;
    let thread = std::thread::Builder::new()
        .name("tui-input".into())
        .spawn(move || run_unix_reader(tty_fd, wake_read, decoder, tx))?;
    Ok(UnixInputState::Running { wake_write, thread })
}

#[cfg(unix)]
fn signal_wake(wake_write: &std::os::fd::OwnedFd) {
    use std::os::fd::AsRawFd;
    let byte = 1u8;
    unsafe {
        let _ = libc::write(wake_write.as_raw_fd(), (&byte as *const u8).cast(), 1);
    }
}

#[cfg(unix)]
fn make_wake_pipe() -> io::Result<(std::os::fd::OwnedFd, std::os::fd::OwnedFd)> {
    use std::os::fd::FromRawFd;
    let mut fds = [0 as libc::c_int; 2];
    #[cfg(target_os = "linux")]
    {
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: pipe2 returned 0 with two fresh owned descriptors.
        let read = unsafe { std::os::fd::OwnedFd::from_raw_fd(fds[0]) };
        let write = unsafe { std::os::fd::OwnedFd::from_raw_fd(fds[1]) };
        Ok((read, write))
    }
    #[cfg(not(target_os = "linux"))]
    {
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: pipe returned 0 with two fresh owned descriptors; OwnedFd
        // guarantees closure on any subsequent error.
        let read = unsafe { std::os::fd::OwnedFd::from_raw_fd(fds[0]) };
        let write = unsafe { std::os::fd::OwnedFd::from_raw_fd(fds[1]) };
        set_cloexec(&read)?;
        set_cloexec(&write)?;
        set_nonblocking(&read)?;
        set_nonblocking(&write)?;
        Ok((read, write))
    }
}

#[cfg(all(unix, not(target_os = "linux")))]
fn set_cloexec(fd: &std::os::fd::OwnedFd) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let raw = fd.as_raw_fd();
    let flags = unsafe { libc::fcntl(raw, libc::F_GETFD) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(raw, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(all(unix, not(target_os = "linux")))]
fn set_nonblocking(fd: &std::os::fd::OwnedFd) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let raw = fd.as_raw_fd();
    let flags = unsafe { libc::fcntl(raw, libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(raw, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(unix)]
fn open_nonblocking_cloexec(path: &std::path::Path) -> io::Result<std::os::fd::OwnedFd> {
    use std::os::unix::fs::OpenOptionsExt;
    Ok(std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)?
        .into())
}

#[cfg(unix)]
fn open_verified_tty(
    path: &std::path::Path,
    expected: Option<&libc::stat>,
) -> io::Result<std::os::fd::OwnedFd> {
    use std::os::fd::AsRawFd;
    let fd = open_nonblocking_cloexec(path)?;
    if let Some(st) = expected {
        let opened = fstat_raw(fd.as_raw_fd())?;
        if opened.st_dev != st.st_dev || opened.st_rdev != st.st_rdev {
            return Err(io::Error::other("terminal device does not match stdin"));
        }
    }
    Ok(fd)
}

/// Open an independent `FD_CLOEXEC`, `O_NONBLOCK` tty descriptor so reads can
/// never hang if a panic hook restores canonical mode, and `O_NONBLOCK` never
/// mutates the shared `STDIN_FILENO` / `STDOUT_FILENO` file description.
/// Never falls back to duplicating a blocking shared `STDIN_FILENO`.
#[cfg(unix)]
fn open_tty_read_fd() -> io::Result<std::os::fd::OwnedFd> {
    let stdin_is_tty = unsafe { libc::isatty(libc::STDIN_FILENO) } == 1;
    if !stdin_is_tty {
        return open_nonblocking_cloexec(std::path::Path::new("/dev/tty"));
    }
    let stdin_stat = fstat_raw(libc::STDIN_FILENO)?;
    let mut first_err: Option<io::Error> = None;
    if let Some(path) = stdin_tty_path() {
        match open_verified_tty(&path, Some(&stdin_stat)) {
            Ok(fd) => return Ok(fd),
            Err(err) => first_err = Some(err),
        }
    }
    #[cfg(target_os = "linux")]
    match open_verified_tty(std::path::Path::new("/proc/self/fd/0"), Some(&stdin_stat)) {
        Ok(fd) => return Ok(fd),
        Err(err) => {
            first_err.get_or_insert(err);
        }
    }
    match open_verified_tty(std::path::Path::new("/dev/tty"), Some(&stdin_stat)) {
        Ok(fd) => Ok(fd),
        Err(err) => Err(first_err.unwrap_or(err)),
    }
}

#[cfg(unix)]
fn stdin_tty_path() -> Option<std::path::PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    let mut buf = [0u8; 256];
    let rc = unsafe { libc::ttyname_r(libc::STDIN_FILENO, buf.as_mut_ptr().cast(), buf.len()) };
    if rc != 0 {
        return None;
    }
    let len = buf.iter().position(|&b| b == 0)?;
    if len == 0 {
        return None;
    }
    Some(std::path::PathBuf::from(std::ffi::OsString::from_vec(
        buf[..len].to_vec(),
    )))
}

#[cfg(unix)]
fn fstat_raw(fd: libc::c_int) -> io::Result<libc::stat> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(st)
}

#[cfg(unix)]
enum Ready {
    Tty,
    Wake,
    Timeout,
}

#[cfg(unix)]
fn wait_readable(
    tty_fd: libc::c_int,
    wake_fd: libc::c_int,
    deadline: Option<std::time::Instant>,
) -> io::Result<Ready> {
    loop {
        let timeout_ms = if let Some(d) = deadline {
            let now = std::time::Instant::now();
            if now >= d {
                return Ok(Ready::Timeout);
            }
            remaining_escape_ms(Some(d), now)
        } else {
            None
        };
        #[cfg(target_os = "macos")]
        let res = wait_macos(tty_fd, wake_fd, timeout_ms);
        #[cfg(not(target_os = "macos"))]
        let res = wait_poll(tty_fd, wake_fd, timeout_ms);
        match res {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            other => return other,
        }
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
fn wait_poll(
    tty_fd: libc::c_int,
    wake_fd: libc::c_int,
    timeout_ms: Option<i32>,
) -> io::Result<Ready> {
    let mut fds = [
        libc::pollfd {
            fd: tty_fd,
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: wake_fd,
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout_ms.unwrap_or(-1)) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    if rc == 0 {
        return Ok(Ready::Timeout);
    }
    if fds[1].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
        return Ok(Ready::Wake);
    }
    if fds[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
        return Ok(Ready::Tty);
    }
    Ok(Ready::Timeout)
}

#[cfg(target_os = "macos")]
fn wait_macos(
    tty_fd: libc::c_int,
    wake_fd: libc::c_int,
    timeout_ms: Option<i32>,
) -> io::Result<Ready> {
    if tty_fd >= 0
        && wake_fd >= 0
        && (tty_fd as usize) < libc::FD_SETSIZE
        && (wake_fd as usize) < libc::FD_SETSIZE
    {
        return wait_select(tty_fd, wake_fd, timeout_ms);
    }
    // Avoid FD_SET panics when descriptors reach FD_SETSIZE (1024).
    let mut fds = [
        libc::pollfd {
            fd: tty_fd,
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: wake_fd,
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout_ms.unwrap_or(-1)) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    if rc == 0 {
        return Ok(Ready::Timeout);
    }
    if fds[1].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
        return Ok(Ready::Wake);
    }
    if fds[0].revents & libc::POLLNVAL != 0 {
        // /dev/tty does not support poll(2) on macOS: wait briefly on wake_fd
        // (capped to the remaining escape deadline) and let the O_NONBLOCK read
        // probe the tty without blocking.
        if timeout_ms == Some(0) {
            return Ok(Ready::Timeout);
        }
        let slice = timeout_ms.map_or(10, |ms| ms.clamp(1, 10));
        let mut wake = [libc::pollfd {
            fd: wake_fd,
            events: libc::POLLIN,
            revents: 0,
        }];
        let wrc = unsafe { libc::poll(wake.as_mut_ptr(), 1, slice) };
        if wrc < 0 {
            return Err(io::Error::last_os_error());
        }
        if wrc > 0 && wake[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
            return Ok(Ready::Wake);
        }
        return Ok(Ready::Tty);
    }
    if fds[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
        return Ok(Ready::Tty);
    }
    Ok(Ready::Timeout)
}

#[cfg(target_os = "macos")]
fn wait_select(
    tty_fd: libc::c_int,
    wake_fd: libc::c_int,
    timeout_ms: Option<i32>,
) -> io::Result<Ready> {
    debug_assert!(tty_fd >= 0 && (tty_fd as usize) < libc::FD_SETSIZE);
    debug_assert!(wake_fd >= 0 && (wake_fd as usize) < libc::FD_SETSIZE);
    let mut readfds: libc::fd_set = unsafe { std::mem::zeroed() };
    unsafe {
        libc::FD_ZERO(&mut readfds);
        libc::FD_SET(tty_fd, &mut readfds);
        libc::FD_SET(wake_fd, &mut readfds);
    }
    let nfds = tty_fd.max(wake_fd) + 1;
    let mut tv = timeout_ms.map(|ms| libc::timeval {
        tv_sec: (ms / 1000) as libc::time_t,
        tv_usec: ((ms % 1000) * 1000) as libc::suseconds_t,
    });
    let tv_ptr = tv
        .as_mut()
        .map_or(std::ptr::null_mut(), |t| t as *mut libc::timeval);
    let rc = unsafe {
        libc::select(
            nfds,
            &mut readfds,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            tv_ptr,
        )
    };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    if rc == 0 {
        return Ok(Ready::Timeout);
    }
    if unsafe { libc::FD_ISSET(wake_fd, &readfds) } {
        return Ok(Ready::Wake);
    }
    if unsafe { libc::FD_ISSET(tty_fd, &readfds) } {
        return Ok(Ready::Tty);
    }
    Ok(Ready::Timeout)
}

#[cfg(unix)]
fn remaining_escape_ms(
    deadline: Option<std::time::Instant>,
    now: std::time::Instant,
) -> Option<i32> {
    let deadline = deadline?;
    let rem = deadline.saturating_duration_since(now);
    let ms = rem.as_nanos().div_ceil(1_000_000);
    Some(ms.min(i32::MAX as u128) as i32)
}

#[cfg(unix)]
fn run_unix_reader(
    tty_fd: std::os::fd::OwnedFd,
    wake_fd: std::os::fd::OwnedFd,
    mut decoder: InputDecoder,
    tx: tokio::sync::mpsc::UnboundedSender<Option<io::Result<TermInput>>>,
) -> InputDecoder {
    use std::os::fd::AsRawFd;
    use std::time::{Duration, Instant};
    let tty_raw = tty_fd.as_raw_fd();
    let wake_raw = wake_fd.as_raw_fd();
    let mut chunk = [0u8; 1024];
    let mut escape_deadline: Option<Instant> = None;
    loop {
        // Preserve a single escape deadline across `EINTR` and `WouldBlock`
        // probes (e.g. macOS `POLLNVAL` fallback) so standalone `Esc` expires.
        let deadline = if decoder.has_ambiguous_escape() {
            let d = *escape_deadline.get_or_insert_with(|| {
                Instant::now() + Duration::from_millis(ESCAPE_FLUSH_MS as u64)
            });
            Some(d)
        } else {
            escape_deadline = None;
            None
        };
        match wait_readable(tty_raw, wake_raw, deadline) {
            Ok(Ready::Wake) => break,
            Ok(Ready::Timeout) => {
                escape_deadline = None;
                for item in decoder.flush_escape_timeout() {
                    if tx.send(Some(Ok(item))).is_err() {
                        return decoder;
                    }
                }
            }
            Ok(Ready::Tty) => {
                let n = unsafe { libc::read(tty_raw, chunk.as_mut_ptr().cast(), chunk.len()) };
                if n < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::Interrupted
                        || err.kind() == io::ErrorKind::WouldBlock
                    {
                        continue;
                    }
                    let _ = tx.send(Some(Err(err)));
                    break;
                }
                if n == 0 {
                    for item in decoder.flush_escape_timeout() {
                        let _ = tx.send(Some(Ok(item)));
                    }
                    let _ = tx.send(None);
                    break;
                }
                escape_deadline = None;
                for item in decoder.push(&chunk[..n as usize]) {
                    if tx.send(Some(Ok(item))).is_err() {
                        return decoder;
                    }
                }
            }
            Err(err) => {
                let _ = tx.send(Some(Err(err)));
                break;
            }
        }
    }
    decoder
}

#[cfg(not(unix))]
pub(crate) struct TerminalInput {
    stream: Option<ratatui::crossterm::event::EventStream>,
    closed: bool,
}

#[cfg(not(unix))]
impl TerminalInput {
    pub(crate) fn start(_probe_osc11: bool, _probe_kitty: bool) -> io::Result<Self> {
        Ok(Self {
            stream: Some(ratatui::crossterm::event::EventStream::new()),
            closed: false,
        })
    }

    pub(crate) async fn next(&mut self) -> Option<io::Result<TermInput>> {
        use futures_util::StreamExt;
        if self.closed {
            return None;
        }
        match self.stream.as_mut() {
            Some(stream) => match stream.next().await {
                Some(Ok(ev)) => Some(Ok(TermInput::Event(ev))),
                Some(Err(err)) => {
                    self.closed = true;
                    Some(Err(err))
                }
                None => {
                    self.closed = true;
                    None
                }
            },
            None => std::future::pending().await,
        }
    }

    pub(crate) fn pause(&mut self) {
        self.stream = None;
    }

    pub(crate) fn resume(&mut self) -> io::Result<PendingProbes> {
        if self.stream.is_none() {
            self.stream = Some(ratatui::crossterm::event::EventStream::new());
            self.closed = false;
        }
        Ok(PendingProbes::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_kitty_flags_including_zero_are_recognized() {
        for reply in [b"\x1b[?0u".as_slice(), b"\x1b[?1u", b"\x1b[?31u"] {
            let mut dec = InputDecoder::new(false, true);
            assert!(dec.kitty_pending());
            let items = dec.push(reply);
            assert_eq!(items, vec![TermInput::KittySupported], "reply={reply:?}");
            assert!(dec.kitty_supported());
            assert!(!dec.kitty_pending());
        }
        // PDA alone without a flags reply means kitty is unsupported.
        let mut pda_only = InputDecoder::new(false, true);
        let items = pda_only.push(b"\x1b[?64;1c");
        assert_eq!(items, vec![TermInput::KittySettled]);
        assert!(!pda_only.kitty_supported());
        assert!(!pda_only.kitty_pending());
    }

    #[test]
    fn split_probe_reply_never_leaks_fragments_into_user_input() {
        let mut dec = InputDecoder::new(false, true);
        // First read delivers flags reply plus partial PDA prefix `ESC [ ?`.
        let first = dec.push(b"\x1b[?1u\x1b[?");
        assert_eq!(first, vec![TermInput::KittySupported]);
        // Partial CSI `?` must not be flushed as a keystroke on escape timeout.
        assert!(!dec.has_ambiguous_escape());
        assert!(dec.flush_escape_timeout().is_empty());
        // Second read delivers the tail of PDA followed by a user keystroke.
        let second = dec.push(b"64;1ca");
        assert_eq!(
            second,
            vec![
                TermInput::KittySettled,
                TermInput::Event(Event::Key(KeyEvent::new(
                    KeyCode::Char('a'),
                    KeyModifiers::NONE
                ))),
            ]
        );
    }

    #[test]
    fn split_zero_flags_and_pda_never_leaks_fragments() {
        let mut dec = InputDecoder::new(false, true);
        assert_eq!(dec.push(b"\x1b[?0u\x1b[?"), vec![TermInput::KittySupported]);
        assert_eq!(dec.push(b"64;1;2c"), vec![TermInput::KittySettled]);
    }

    #[test]
    fn split_utf8_across_read_boundaries_decodes_cleanly() {
        let mut dec = InputDecoder::new(false, false);
        // 4-byte emoji 🚀 (F0 9F 9A 80) + 2-byte é (C3 A9) split mid-char.
        assert!(dec.push(&[0xf0, 0x9f]).is_empty());
        assert!(dec.push(&[0x9a]).is_empty());
        assert_eq!(
            dec.push(&[0x80, 0xc3]),
            vec![TermInput::Event(Event::Key(KeyEvent::new(
                KeyCode::Char('🚀'),
                KeyModifiers::NONE
            )))]
        );
        assert_eq!(
            dec.push(&[0xa9]),
            vec![TermInput::Event(Event::Key(KeyEvent::new(
                KeyCode::Char('é'),
                KeyModifiers::NONE
            )))]
        );
    }

    #[test]
    fn split_user_escape_sequences_decode_cleanly() {
        let mut dec = InputDecoder::new(false, false);
        // Split arrow key `ESC` + `[A`.
        assert!(dec.push(b"\x1b").is_empty());
        assert!(dec.has_ambiguous_escape());
        assert_eq!(
            dec.push(b"[A"),
            vec![TermInput::Event(Event::Key(KeyCode::Up.into()))]
        );
        // Split Shift+Enter CSI u `ESC[13` + `;2u`.
        assert!(dec.push(b"\x1b[13").is_empty());
        assert_eq!(
            dec.push(b";2u"),
            vec![TermInput::Event(Event::Key(KeyEvent::new_with_kind(
                KeyCode::Enter,
                KeyModifiers::SHIFT,
                KeyEventKind::Press,
            )))]
        );
        // Split SGR mouse `ESC[<0;10` + `;20M`.
        assert!(dec.push(b"\x1b[<0;10").is_empty());
        assert_eq!(
            dec.push(b";20M"),
            vec![TermInput::Event(Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 9,
                row: 19,
                modifiers: KeyModifiers::NONE,
            }))]
        );
        // Split bracketed paste with end sequence split across chunks.
        assert!(dec.push(b"\x1b[200~hello \x1b[20").is_empty());
        assert_eq!(
            dec.push(b"1~"),
            vec![TermInput::Event(Event::Paste("hello ".into()))]
        );
        // Standalone Esc flushes on timeout.
        assert!(dec.push(b"\x1b").is_empty());
        assert_eq!(
            dec.flush_escape_timeout(),
            vec![TermInput::Event(Event::Key(KeyCode::Esc.into()))]
        );
    }

    #[test]
    fn single_and_two_param_modified_cursor_keys_decode_correctly() {
        let mut dec = InputDecoder::new(false, false);
        assert_eq!(
            dec.push(b"\x1b[5D"),
            vec![TermInput::Event(Event::Key(KeyEvent::new_with_kind(
                KeyCode::Left,
                KeyModifiers::CONTROL,
                KeyEventKind::Press,
            )))]
        );
        assert_eq!(
            dec.push(b"\x1b[2C"),
            vec![TermInput::Event(Event::Key(KeyEvent::new_with_kind(
                KeyCode::Right,
                KeyModifiers::SHIFT,
                KeyEventKind::Press,
            )))]
        );
        assert_eq!(
            dec.push(b"\x1b[1;5D"),
            vec![TermInput::Event(Event::Key(KeyEvent::new_with_kind(
                KeyCode::Left,
                KeyModifiers::CONTROL,
                KeyEventKind::Press,
            )))]
        );
        assert_eq!(
            dec.push(b"\x1b[D"),
            vec![TermInput::Event(Event::Key(KeyCode::Left.into()))]
        );
    }

    #[test]
    fn osc11_never_terminates_keyboard_detection() {
        let mut dec = InputDecoder::new(true, true);
        // OSC 11 arrives first (split across chunks, including ST).
        assert!(dec.push(b"\x1b]11;rgb:ffff/ff").is_empty());
        assert!(dec.push(b"ff/ffff\x1b").is_empty());
        assert_eq!(dec.push(b"\\"), vec![TermInput::BackgroundDark(false)]);
        assert!(!dec.osc11_pending());
        // Keyboard probe must still be pending and accept a subsequent `?0u`.
        assert!(dec.kitty_pending());
        assert_eq!(
            dec.push(b"\x1b[?0u\x1b[?64;1c"),
            vec![TermInput::KittySupported, TermInput::KittySettled]
        );
        assert!(dec.kitty_supported());
        assert!(!dec.kitty_pending());
    }

    #[test]
    fn late_osc11_updates_theme_and_requests_redraw_unless_fixed() {
        // Auto mode: kitty settles first, then late OSC 11 arrives after paint.
        let mut dec = InputDecoder::new(true, true);
        assert_eq!(
            dec.push(b"\x1b[?1u\x1b[?64;1c"),
            vec![TermInput::KittySupported, TermInput::KittySettled]
        );
        assert!(dec.osc11_pending());
        let late = dec.push(b"\x1b]11;rgb:ffff/ffff/ffff\x07");
        assert_eq!(late, vec![TermInput::BackgroundDark(false)]);
        assert!(!dec.osc11_pending());

        // Applying the late luminance flips an isolated ThemeSlot and flags redraw.
        let slot = theme::ThemeSlot::new();
        assert!(slot.is_dark());
        let mut dirty = false;
        if let [TermInput::BackgroundDark(dark)] = late.as_slice()
            && slot.set_dark(*dark)
        {
            dirty = true;
        }
        assert!(!slot.is_dark());
        assert!(dirty);

        // Explicit theme override (`probe_osc11 = false`): late OSC 11 is absorbed
        // cleanly without emitting a theme update or leaking bytes.
        let mut fixed = InputDecoder::new(false, true);
        assert!(fixed.push(b"\x1b]11;rgb:ffff/ffff/ffff\x07").is_empty());
        assert!(fixed.kitty_pending());
    }

    #[cfg(unix)]
    #[test]
    fn wake_pipe_and_nonblocking_open_set_cloexec() {
        use std::os::fd::AsRawFd;
        let (r, w) = make_wake_pipe().unwrap();
        let devnull = open_nonblocking_cloexec(std::path::Path::new("/dev/null")).unwrap();
        for fd in [r.as_raw_fd(), w.as_raw_fd(), devnull.as_raw_fd()] {
            let fd_flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
            assert_ne!(fd_flags & libc::FD_CLOEXEC, 0, "fd missing FD_CLOEXEC");
            let fl_flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
            assert_ne!(fl_flags & libc::O_NONBLOCK, 0, "fd missing O_NONBLOCK");
        }
    }

    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn escape_deadline_remaining_shrinks_to_zero_without_resetting() {
        use std::time::Duration;
        // The paused clock stands still: only the offsets below move the time.
        let start = tokio::time::Instant::now().into_std();
        let deadline = start + Duration::from_millis(25);
        assert_eq!(remaining_escape_ms(None, start), None);
        assert_eq!(remaining_escape_ms(Some(deadline), start), Some(25));
        assert_eq!(
            remaining_escape_ms(Some(deadline), start + Duration::from_millis(10)),
            Some(15)
        );
        assert_eq!(
            remaining_escape_ms(Some(deadline), start + Duration::from_millis(25)),
            Some(0)
        );
        assert_eq!(
            remaining_escape_ms(Some(deadline), start + Duration::from_millis(40)),
            Some(0)
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn eof_and_reader_error_latch_so_subsequent_next_never_blocks() {
        use std::os::fd::AsRawFd;
        use std::time::Duration;
        // EOF latches across repeated calls to `next()`.
        let (r, w) = make_wake_pipe().unwrap();
        let mut input = TerminalInput::start_with_fd(r, false, false).unwrap();
        drop(w);
        assert!(
            tokio::time::timeout(Duration::from_secs(1), input.next())
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(200), input.next())
                .await
                .unwrap()
                .is_none(),
            "second next() after EOF must return None immediately"
        );
        // Standalone Esc flushes via deadline on the real reader thread.
        let (r2, w2) = make_wake_pipe().unwrap();
        let mut esc_input = TerminalInput::start_with_fd(r2, false, false).unwrap();
        unsafe {
            assert_eq!(libc::write(w2.as_raw_fd(), b"\x1b".as_ptr().cast(), 1), 1);
        }
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), esc_input.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
            TermInput::Event(Event::Key(KeyCode::Esc.into()))
        );
        // Error latches across repeated calls to `next()`.
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let _ = tx.send(Some(Err(io::Error::other("injected read failure"))));
        let mut err_input = TerminalInput {
            tx,
            rx,
            state: UnixInputState::Paused(None),
            closed: false,
        };
        assert!(err_input.next().await.unwrap().is_err());
        assert!(
            tokio::time::timeout(Duration::from_millis(200), err_input.next())
                .await
                .unwrap()
                .is_none(),
            "second next() after reader error must return None immediately"
        );
        drop(w2);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pause_and_resume_preserve_queued_events_and_pending_probes() {
        use std::os::fd::AsRawFd;
        let (r1, w1) = make_wake_pipe().unwrap();
        let mut input = TerminalInput::start_with_fd(r1, true, true).unwrap();
        // Queue two keystrokes before pausing; consume only the first.
        unsafe {
            assert_eq!(libc::write(w1.as_raw_fd(), b"xy".as_ptr().cast(), 2), 2);
        }
        assert_eq!(
            input.next().await.unwrap().unwrap(),
            TermInput::Event(Event::Key(KeyEvent::new(
                KeyCode::Char('x'),
                KeyModifiers::NONE
            )))
        );
        // Pause before consuming 'y' and while both OSC 11 and kitty are unresolved.
        input.pause();
        drop(w1);
        // Resume on a fresh descriptor: 'y' must still be queued and both probes still pending.
        let (r2, w2) = make_wake_pipe().unwrap();
        let pending = input.resume_with_fd(r2).unwrap();
        assert_eq!(
            pending,
            PendingProbes {
                osc11: true,
                kitty: true
            }
        );
        assert_eq!(
            input.next().await.unwrap().unwrap(),
            TermInput::Event(Event::Key(KeyEvent::new(
                KeyCode::Char('y'),
                KeyModifiers::NONE
            )))
        );
        // Late replies on the resumed reader still resolve both probes cleanly.
        let reply = b"\x1b]11;rgb:ffff/ffff/ffff\x07\x1b[?0u\x1b[?64;1c";
        unsafe {
            assert_eq!(
                libc::write(w2.as_raw_fd(), reply.as_ptr().cast(), reply.len()),
                reply.len() as isize
            );
        }
        assert_eq!(
            input.next().await.unwrap().unwrap(),
            TermInput::BackgroundDark(false)
        );
        assert_eq!(
            input.next().await.unwrap().unwrap(),
            TermInput::KittySupported
        );
        assert_eq!(
            input.next().await.unwrap().unwrap(),
            TermInput::KittySettled
        );
        drop(w2);
        assert!(input.next().await.is_none(), "EOF must terminate stream");
        drop(input);
    }
}
