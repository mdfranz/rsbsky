//! Colour themes (port of Go `internal/tui/theme.go`) and the `themes` preview.
//!
//! Differences: Go asks the terminal for its background colour (OSC 11) to resolve
//! "adaptive" colours; here the background is guessed from `COLORFGBG` and defaults to dark.
//! `NO_COLOR` (non-empty) removes every colour; bold/italic/reverse remain.

use std::io::Write;

use ratatui::style::{Color, Modifier, Style};
use thiserror::Error;

/// Theme names in preview/help order.
pub const NAMES: [&str; 6] = ["auto", "dark", "light", "ansi", "dracula", "catppuccin"];

#[derive(Debug, Error, PartialEq, Eq)]
#[error("unknown theme {0:?} (choose from: {list})", list = NAMES.join(", "))]
pub struct UnknownTheme(pub String);

/// Finds a theme by name, ignoring case; returns its canonical name.
pub fn by_name(name: &str) -> Result<&'static str, UnknownTheme> {
    let lower = name.to_lowercase();
    NAMES
        .iter()
        .copied()
        .find(|n| *n == lower)
        .ok_or_else(|| UnknownTheme(name.to_string()))
}

/// Picks the theme from the `--theme` flag, else the environment, else `auto`.
pub fn resolve(flag: Option<&str>, env: &str) -> Result<&'static str, UnknownTheme> {
    match flag.filter(|f| !f.is_empty()) {
        Some(f) => by_name(f),
        None if !env.is_empty() => by_name(env),
        None => by_name("auto"),
    }
}

/// The colour roles the UI draws with. `None` means "terminal default".
#[derive(Debug, Clone, PartialEq)]
pub struct Theme {
    pub name: &'static str,
    pub text: Option<Color>,
    pub dim: Option<Color>,
    pub warn: Option<Color>,
    pub error: Option<Color>,
    pub ok: Option<Color>,
    pub heading: Option<Color>,
    pub accent: Option<Color>,
    /// Selected-row foreground; overrides default text colour when set.
    pub sel_fg: Option<Color>,
    /// Selected-row background; `None` selects with reverse video.
    pub sel_bg: Option<Color>,
    /// Fade ramp for freshly inserted posts, brightest first.
    pub fresh: Vec<Color>,
    /// Brief pulse ramp for a freshly liked post's `♥`, brightest first.
    pub like_pulse: Vec<Color>,
    /// False under NO_COLOR: every colour above is cleared but the fade ramp keeps its length.
    pub color: bool,
}

fn idx(values: &[u8]) -> Vec<Color> {
    values.iter().map(|v| Color::Indexed(*v)).collect()
}

fn hex(s: &str) -> Color {
    let n = u32::from_str_radix(s.trim_start_matches('#'), 16).expect("hex colour");
    Color::Rgb((n >> 16) as u8, (n >> 8) as u8, n as u8)
}

fn pick(dark_bg: bool, dark: &str, light: &str) -> Option<Color> {
    Some(hex(if dark_bg { dark } else { light }))
}

const DARK_FRESH: [u8; 9] = [213, 177, 141, 105, 69, 61, 60, 59, 238];
const LIGHT_FRESH: [u8; 9] = [201, 165, 129, 93, 63, 103, 145, 188, 252];
const DARK_LIKE_PULSE: [u8; 3] = [213, 204, 196];
const LIGHT_LIKE_PULSE: [u8; 3] = [198, 197, 160];

fn ansi_theme(
    name: &'static str,
    sel_fg: Option<Color>,
    sel_bg: Option<Color>,
    fresh: Vec<Color>,
    like_pulse: Vec<Color>,
) -> Theme {
    Theme {
        name,
        text: None,
        dim: Some(Color::Indexed(8)),
        warn: Some(Color::Indexed(3)),
        error: Some(Color::Indexed(1)),
        ok: Some(Color::Indexed(2)),
        heading: Some(Color::Indexed(6)),
        accent: Some(Color::Indexed(5)),
        sel_fg,
        sel_bg,
        fresh,
        like_pulse,
        color: true,
    }
}

impl Theme {
    /// Builds a named theme. `dark_bg` resolves adaptive colours; `color` false (NO_COLOR)
    /// strips them all.
    pub fn named(name: &str, dark_bg: bool, color: bool) -> Theme {
        let name = by_name(name).unwrap_or("auto");
        let mut t = match name {
            "dark" => ansi_theme(
                "dark",
                Some(Color::Indexed(255)),
                Some(Color::Indexed(236)),
                idx(&DARK_FRESH),
                idx(&DARK_LIKE_PULSE),
            ),
            "light" => ansi_theme(
                "light",
                Some(Color::Indexed(232)),
                Some(Color::Indexed(254)),
                idx(&LIGHT_FRESH),
                idx(&LIGHT_LIKE_PULSE),
            ),
            "ansi" => ansi_theme("ansi", None, None, idx(&[13, 5, 8]), idx(&[13, 9, 1])),
            "dracula" => Theme {
                name: "dracula",
                text: Some(hex("#f8f8f2")),
                dim: Some(hex("#6272a4")),
                warn: Some(hex("#f1fa8c")),
                error: Some(hex("#ff5555")),
                ok: Some(hex("#50fa7b")),
                heading: Some(hex("#8be9fd")),
                accent: Some(hex("#ff79c6")),
                sel_fg: None,
                sel_bg: Some(hex("#44475a")),
                fresh: ["#ff79c6", "#bd93f9", "#6272a4", "#44475a"]
                    .map(hex)
                    .to_vec(),
                like_pulse: ["#ff92df", "#ff79c6", "#ff6e6e"].map(hex).to_vec(),
                color: true,
            },
            "catppuccin" => Theme {
                name: "catppuccin",
                text: pick(dark_bg, "#cdd6f4", "#4c4f69"),
                dim: pick(dark_bg, "#6c7086", "#9ca0b0"),
                warn: pick(dark_bg, "#f9e2af", "#df8e1d"),
                error: pick(dark_bg, "#f38ba8", "#d20f39"),
                ok: pick(dark_bg, "#a6e3a1", "#40a02b"),
                heading: pick(dark_bg, "#89dceb", "#04a5e5"),
                accent: pick(dark_bg, "#cba6f7", "#8839ef"),
                sel_fg: None,
                sel_bg: pick(dark_bg, "#313244", "#ccd0da"),
                fresh: [
                    ("#f5c2e7", "#ea76cb"),
                    ("#cba6f7", "#8839ef"),
                    ("#6c7086", "#9ca0b0"),
                    ("#313244", "#ccd0da"),
                ]
                .iter()
                .map(|(d, l)| hex(if dark_bg { d } else { l }))
                .collect(),
                like_pulse: if dark_bg {
                    ["#f5e0dc", "#f5c2e7", "#f38ba8"]
                } else {
                    ["#ea76cb", "#e64553", "#d20f39"]
                }
                .map(hex)
                .to_vec(),
                color: true,
            },
            _ => {
                // auto: ANSI roles, adaptive selection and fade ramp
                let fresh = if dark_bg { DARK_FRESH } else { LIGHT_FRESH };
                let like_pulse = if dark_bg {
                    DARK_LIKE_PULSE
                } else {
                    LIGHT_LIKE_PULSE
                };
                ansi_theme(
                    "auto",
                    Some(Color::Indexed(if dark_bg { 255 } else { 232 })),
                    Some(Color::Indexed(if dark_bg { 236 } else { 254 })),
                    idx(&fresh),
                    idx(&like_pulse),
                )
            }
        };
        if !color {
            t.text = None;
            t.dim = None;
            t.warn = None;
            t.error = None;
            t.ok = None;
            t.heading = None;
            t.accent = None;
            t.sel_fg = None;
            t.sel_bg = None;
            t.color = false;
        }
        t
    }

    fn fg(c: Option<Color>) -> Style {
        c.map_or_else(Style::new, |c| Style::new().fg(c))
    }

    pub fn base(&self) -> Style {
        Self::fg(self.text)
    }
    pub fn title(&self) -> Style {
        self.base().add_modifier(Modifier::BOLD)
    }
    pub fn dim_style(&self) -> Style {
        Self::fg(self.dim)
    }
    /// Attachments and link cards: italic keeps them apart from prose without colour too.
    pub fn attach_style(&self) -> Style {
        self.dim_style().add_modifier(Modifier::ITALIC)
    }
    pub fn warn_style(&self) -> Style {
        Self::fg(self.warn)
    }
    pub fn err_style(&self) -> Style {
        Self::fg(self.error)
    }
    pub fn ok_style(&self) -> Style {
        Self::fg(self.ok)
    }
    pub fn heading_style(&self) -> Style {
        Self::fg(self.heading).add_modifier(Modifier::BOLD)
    }
    pub fn accent_style(&self) -> Style {
        Self::fg(self.accent)
    }
    /// Background of the selected row (reverse video when the theme has none).
    pub fn sel_style(&self) -> Style {
        match self.sel_bg {
            Some(bg) => {
                let st = self.base().bg(bg);
                match self.sel_fg {
                    Some(fg) => st.fg(fg),
                    None => st,
                }
            }
            None => self.base().add_modifier(Modifier::REVERSED),
        }
    }
}

/// Whether colour output is wanted (`NO_COLOR` set and non-empty turns it off).
pub fn color_enabled() -> bool {
    std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty())
}

/// Best guess at a dark terminal background: `COLORFGBG` ("fg;bg"), else dark.
pub fn dark_background() -> bool {
    std::env::var("COLORFGBG")
        .ok()
        .and_then(|v| v.rsplit(';').next().and_then(|b| b.parse::<u8>().ok()))
        .is_none_or(|bg| bg < 7 || bg == 8)
}

/// The active theme for `name`, honouring `NO_COLOR` and the background guess.
pub fn active(name: &str) -> Theme {
    Theme::named(name, dark_background(), color_enabled())
}

fn sgr(style: Style) -> String {
    let mut codes: Vec<String> = Vec::new();
    let m = style.add_modifier;
    if m.contains(Modifier::BOLD) {
        codes.push("1".into());
    }
    if m.contains(Modifier::ITALIC) {
        codes.push("3".into());
    }
    if m.contains(Modifier::REVERSED) {
        codes.push("7".into());
    }
    let color = |c: Color, bg: bool| -> Option<String> {
        let base = if bg { 48 } else { 38 };
        match c {
            Color::Indexed(n) => Some(format!("{base};5;{n}")),
            Color::Rgb(r, g, b) => Some(format!("{base};2;{r};{g};{b}")),
            _ => None,
        }
    };
    codes.extend(style.fg.and_then(|c| color(c, false)));
    codes.extend(style.bg.and_then(|c| color(c, true)));
    if codes.is_empty() {
        String::new()
    } else {
        format!("\x1b[{}m", codes.join(";"))
    }
}

fn paint(style: Style, text: &str, ansi: bool) -> String {
    let start = if ansi { sgr(style) } else { String::new() };
    if start.is_empty() {
        text.to_string()
    } else {
        format!("{start}{text}\x1b[0m")
    }
}

/// Previews every theme (the `themes` command). Colour is used only when `ansi` is true.
pub fn print_themes(out: &mut dyn Write, ansi: bool) -> std::io::Result<()> {
    let color = color_enabled();
    let dark = dark_background();
    for name in NAMES {
        let t = Theme::named(name, dark, color);
        let ramp: String = t
            .fresh
            .iter()
            .map(|c| {
                paint(
                    Style::new().fg(*c).add_modifier(Modifier::BOLD),
                    "┃",
                    ansi && t.color,
                )
            })
            .collect();
        write!(
            out,
            "{}\n  {} {} {}\n{}\n  {}  {}  {}  fresh {}\n\n",
            t.name,
            paint(t.dim_style(), "4m", ansi),
            paint(t.title(), "Sample post", ansi),
            paint(t.accent_style(), "@you.bsky.social", ansi),
            paint(t.sel_style(), "▸ 4m Sample post @you.bsky.social", ansi),
            paint(t.warn_style(), "status", ansi),
            paint(t.err_style(), "error", ansi),
            paint(t.ok_style(), "kept", ansi),
            ramp
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn precedence() {
        assert_eq!(resolve(None, "").unwrap(), "auto");
        assert_eq!(resolve(None, "Dark").unwrap(), "dark");
        assert_eq!(resolve(Some("light"), "dark").unwrap(), "light");
        assert_eq!(resolve(Some(""), "dracula").unwrap(), "dracula");
        assert!(resolve(None, "nope").is_err());
        assert_eq!(
            by_name("x").unwrap_err().to_string(),
            "unknown theme \"x\" (choose from: auto, dark, light, ansi, dracula, catppuccin)"
        );
    }

    #[test]
    fn adaptive_and_no_color() {
        assert_eq!(
            Theme::named("auto", true, true).sel_bg,
            Some(Color::Indexed(236))
        );
        assert_eq!(
            Theme::named("auto", false, true).sel_bg,
            Some(Color::Indexed(254))
        );
        assert_eq!(Theme::named("ansi", true, true).sel_bg, None);
        assert!(
            Theme::named("ansi", true, true)
                .sel_style()
                .add_modifier
                .contains(Modifier::REVERSED)
        );
        let plain = Theme::named("dracula", true, false);
        assert!(
            !plain.color && plain.fresh.len() == 4 && plain.dim.is_none() && plain.text.is_none()
        );
        assert_eq!(Theme::named("dark", true, true).fresh.len(), 9);
        assert_eq!(
            Theme::named("catppuccin", false, true).accent,
            Some(Color::Rgb(0x88, 0x39, 0xef))
        );
    }

    #[test]
    fn ansi256_selection_uses_paired_colours() {
        for (name, dark, fg, bg) in [
            ("dark", false, 255, 236),
            ("light", true, 232, 254),
            ("auto", true, 255, 236),
            ("auto", false, 232, 254),
        ] {
            let t = Theme::named(name, dark, true);
            assert_eq!(t.sel_fg, Some(Color::Indexed(fg)), "{name} dark={dark}");
            assert_eq!(t.sel_bg, Some(Color::Indexed(bg)), "{name} dark={dark}");
            let st = t.sel_style();
            assert_eq!(st.fg, Some(Color::Indexed(fg)), "{name} dark={dark}");
            assert_eq!(st.bg, Some(Color::Indexed(bg)), "{name} dark={dark}");
            let rendered = sgr(st);
            assert!(
                rendered.contains(&format!("38;5;{fg}"))
                    && rendered.contains(&format!("48;5;{bg}")),
                "{name} dark={dark} rendered {rendered:?}"
            );
        }
        for name in ["ansi", "dracula", "catppuccin"] {
            assert!(Theme::named(name, true, true).sel_fg.is_none(), "{name}");
            assert!(Theme::named(name, false, true).sel_fg.is_none(), "{name}");
        }
        for name in NAMES {
            assert!(
                Theme::named(name, true, false).sel_fg.is_none(),
                "{name} NO_COLOR"
            );
        }
    }

    #[test]
    fn plain_preview_has_no_escapes() {
        let mut buf = Vec::new();
        print_themes(&mut buf, false).unwrap();
        let s = String::from_utf8(buf).unwrap();
        assert!(!s.contains('\x1b'));
        assert!(s.starts_with("auto\n  4m Sample post @you.bsky.social\n▸ 4m Sample post"));
        assert_eq!(s.matches("fresh ").count(), 6);
    }

    #[test]
    fn all_themes_have_like_pulse_ramp() {
        for name in NAMES {
            for dark_bg in [true, false] {
                let t = Theme::named(name, dark_bg, true);
                assert!(
                    !t.like_pulse.is_empty(),
                    "{name} dark_bg={dark_bg} missing like_pulse"
                );
            }
        }
    }
}
