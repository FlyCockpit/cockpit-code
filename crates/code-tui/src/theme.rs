//! Palette, lifted from Cockpit's instrument-panel tokens (dark) with a
//! matching light variant. Truecolor RGB is used when `COLORTERM` advertises
//! it; otherwise each token falls back to its paired 256-color index.
use ratatui::style::{Color, Modifier, Style};
use std::sync::{
    OnceLock,
    atomic::{AtomicBool, Ordering},
};

#[derive(Clone, Copy, Debug)]
pub struct Theme {
    /// Primary text.
    pub ink: Color,
    /// Secondary text.
    pub fog: Color,
    /// Dimmest text: reasoning, disabled.
    pub dim: Color,
    /// Accent: selection, caret, user bar.
    pub accent: Color,
    /// Borders and rules.
    pub rule: Color,
    /// Selected-row wash; also the hover wash (Cockpit's `HOVER_BG`).
    pub select_bg: Color,
    /// Hover/selection foreground for chips and selected rows (Cockpit's
    /// `BRASS`; darkened in the light theme for contrast).
    pub hover_fg: Color,
    /// Lifted surface (status line, dialogs).
    pub surface: Color,
    pub red: Color,
    pub green: Color,
    pub yellow: Color,
    pub heading: Color,
    pub link: Color,
    pub code_fg: Color,
    pub code_bg: Color,
    pub keyword: Color,
    pub string: Color,
    pub comment: Color,
    pub number: Color,
    pub diff_add_bg: Color,
    pub diff_del_bg: Color,
}

fn truecolor() -> bool {
    std::env::var("COLORTERM")
        .map(|v| {
            let v = v.to_ascii_lowercase();
            v.contains("truecolor") || v.contains("24bit")
        })
        .unwrap_or(false)
}

fn pick(tc: bool, rgb: (u8, u8, u8), index: u8) -> Color {
    if tc {
        Color::Rgb(rgb.0, rgb.1, rgb.2)
    } else {
        Color::Indexed(index)
    }
}

impl Theme {
    pub fn new(dark: bool) -> Self {
        let tc = truecolor();
        let c = |rgb, idx| pick(tc, rgb, idx);
        if dark {
            Self {
                ink: c((0xF4, 0xEF, 0xE6), 255),
                fog: c((0x8A, 0x9B, 0xB0), 109),
                dim: c((0x60, 0x6E, 0x7C), 242),
                accent: c((0xE0, 0xB1, 0x56), 179),
                rule: c((0x4A, 0x5A, 0x6A), 240),
                select_bg: c((0x2C, 0x38, 0x46), 236),
                hover_fg: c((0xE0, 0xB1, 0x56), 179),
                surface: c((0x1C, 0x26, 0x30), 235),
                red: c((0xD9, 0x6A, 0x6A), 167),
                green: c((0x7F, 0xC9, 0x8A), 114),
                yellow: c((0xE0, 0xB1, 0x56), 179),
                heading: c((0x6C, 0xC8, 0xF0), 81),
                link: c((0x5F, 0xAF, 0xFF), 75),
                code_fg: c((0xF0, 0xE6, 0xA8), 229),
                code_bg: c((0x24, 0x2C, 0x36), 236),
                keyword: c((0xC6, 0x8C, 0xF0), 177),
                string: c((0x9C, 0xD6, 0x8A), 150),
                comment: c((0x6A, 0x7A, 0x8A), 245),
                number: c((0xF0, 0xA0, 0x6A), 216),
                diff_add_bg: c((0x1E, 0x3A, 0x28), 22),
                diff_del_bg: c((0x45, 0x22, 0x26), 52),
            }
        } else {
            Self {
                ink: c((0x1F, 0x24, 0x2B), 235),
                fog: c((0x56, 0x63, 0x73), 243),
                dim: c((0x8C, 0x96, 0xA2), 246),
                accent: c((0xA8, 0x6B, 0x00), 136),
                rule: c((0xB8, 0xC0, 0xC8), 250),
                // #8A5700 on #DCE3EB is 4.7:1 (WCAG AA); the accent itself is 3.4:1.
                select_bg: c((0xDC, 0xE3, 0xEB), 254),
                hover_fg: c((0x8A, 0x57, 0x00), 94),
                surface: c((0xEE, 0xF1, 0xF4), 255),
                red: c((0xB4, 0x32, 0x32), 124),
                green: c((0x2E, 0x7D, 0x32), 28),
                yellow: c((0x9A, 0x6A, 0x00), 136),
                heading: c((0x00, 0x5F, 0x9E), 25),
                link: c((0x1A, 0x5F, 0xB4), 26),
                code_fg: c((0x5A, 0x3E, 0x00), 94),
                code_bg: c((0xF2, 0xEE, 0xE2), 255),
                keyword: c((0x7A, 0x2E, 0xA8), 91),
                string: c((0x2E, 0x6E, 0x1E), 28),
                comment: c((0x80, 0x8A, 0x96), 245),
                number: c((0xA8, 0x4A, 0x00), 130),
                diff_add_bg: c((0xDD, 0xF4, 0xDD), 194),
                diff_del_bg: c((0xFA, 0xDD, 0xDD), 224),
            }
        }
    }
    pub fn text(&self) -> Style {
        Style::default().fg(self.ink)
    }
    pub fn muted(&self) -> Style {
        Style::default().fg(self.fog)
    }
    pub fn faint(&self) -> Style {
        Style::default().fg(self.dim)
    }
    pub fn bold(&self) -> Style {
        Style::default().fg(self.ink).add_modifier(Modifier::BOLD)
    }
}

pub(crate) struct ThemeSlot {
    dark: OnceLock<Theme>,
    light: OnceLock<Theme>,
    is_dark: AtomicBool,
}

impl ThemeSlot {
    pub(crate) const fn new() -> Self {
        Self {
            dark: OnceLock::new(),
            light: OnceLock::new(),
            is_dark: AtomicBool::new(true),
        }
    }

    /// Switch the active palette (dark vs light). Returns `true` if the value changed.
    pub(crate) fn set_dark(&self, dark: bool) -> bool {
        self.is_dark.swap(dark, Ordering::AcqRel) != dark
    }

    pub(crate) fn is_dark(&self) -> bool {
        self.is_dark.load(Ordering::Acquire)
    }

    pub(crate) fn current(&self) -> &Theme {
        if self.is_dark() {
            self.dark.get_or_init(|| Theme::new(true))
        } else {
            self.light.get_or_init(|| Theme::new(false))
        }
    }
}

static THEME: ThemeSlot = ThemeSlot::new();

pub fn init(dark: bool) {
    THEME.set_dark(dark);
}

/// Switch the active dark/light palette. Returns `true` if it actually changed.
pub fn set_dark(dark: bool) -> bool {
    THEME.set_dark(dark)
}

pub fn is_dark() -> bool {
    THEME.is_dark()
}

pub fn theme() -> &'static Theme {
    THEME.current()
}

/// Whether the terminal looks able to answer escape queries at all.
pub(crate) fn term_capable() -> bool {
    match std::env::var("TERM") {
        Ok(t) => !t.is_empty() && t != "dumb",
        Err(_) => false,
    }
}

/// Startup theme decision: either already resolved (explicit user override,
/// `COLORFGBG`, Windows console palette, or non-queryable terminal) or needing
/// an OSC 11 background query whose reply may arrive before or after initial paint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InitialTheme {
    Fixed(bool),
    ProbeOsc11,
}

/// Resolve `auto|light|dark` without blocking on the terminal.
pub fn initial_theme(setting: &str) -> InitialTheme {
    match setting {
        "light" => return InitialTheme::Fixed(false),
        "dark" => return InitialTheme::Fixed(true),
        _ => {}
    }
    if let Ok(v) = std::env::var("COLORFGBG")
        && let Some(bg) = v.rsplit(';').next().and_then(|s| s.parse::<u8>().ok())
    {
        return InitialTheme::Fixed(!matches!(bg, 7 | 15));
    }
    #[cfg(windows)]
    {
        let dark = crate::windows::background_luma()
            .map(luma_is_dark)
            .unwrap_or(true);
        return InitialTheme::Fixed(dark);
    }
    #[cfg(unix)]
    {
        if term_capable() {
            InitialTheme::ProbeOsc11
        } else {
            InitialTheme::Fixed(true)
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        InitialTheme::Fixed(true)
    }
}

/// Whether an OSC 11 background luminance counts as dark.
pub(crate) fn luma_is_dark(luma: f32) -> bool {
    luma < 0.5
}

/// Luminance of an OSC 11 reply (`ESC ] 11 ; rgb:RR/GG/BB`), if it parses.
pub(crate) fn parse_osc11_luma(reply: &[u8]) -> Option<f32> {
    let text = String::from_utf8_lossy(reply);
    let rgb = text.split("rgb:").nth(1)?;
    let parts: Vec<f32> = rgb
        .split(['/', '\x07', '\x1b'])
        .take(3)
        .filter_map(|p| {
            let hex: String = p.chars().take_while(|c| c.is_ascii_hexdigit()).collect();
            if hex.is_empty() {
                return None;
            }
            let max = 16f32.powi(hex.len() as i32) - 1.0;
            u32::from_str_radix(&hex, 16).ok().map(|v| v as f32 / max)
        })
        .collect();
    if parts.len() != 3 {
        return None;
    }
    Some(0.2126 * parts[0] + 0.7152 * parts[1] + 0.0722 * parts[2])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn osc11_reply_luminance() {
        assert_eq!(
            parse_osc11_luma(b"\x1b]11;rgb:0000/0000/0000\x07"),
            Some(0.0)
        );
        assert!(parse_osc11_luma(b"\x1b]11;rgb:ffff/ffff/ffff\x1b\\").is_some_and(|l| l > 0.99));
        assert_eq!(parse_osc11_luma(b"hello"), None);
        assert_eq!(parse_osc11_luma(b"\x1b]11;rgb:ff/ff\x07"), None);
    }

    #[test]
    fn explicit_themes_never_query() {
        assert_eq!(initial_theme("light"), InitialTheme::Fixed(false));
        assert_eq!(initial_theme("dark"), InitialTheme::Fixed(true));
    }

    #[test]
    fn theme_slot_updates_palette_on_late_switch() {
        let slot = ThemeSlot::new();
        assert!(slot.is_dark());
        let dark_ink = slot.current().ink;
        assert!(!slot.set_dark(true));
        assert!(slot.set_dark(false));
        assert!(!slot.is_dark());
        assert_ne!(slot.current().ink, dark_ink);
        assert!(slot.set_dark(true));
        assert_eq!(slot.current().ink, dark_ink);
    }
}
