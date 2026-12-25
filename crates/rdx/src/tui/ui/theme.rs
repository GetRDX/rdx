//! Colour themes. Every status also carries a text label, so a theme may drop colour entirely.
use crate::tui::model::Tone;
use ratatui::style::{Color, Modifier, Style};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThemeKind {
    Night,
    Day,
    Terminal,
}

impl ThemeKind {
    /// The exact names `/theme` and `RDX_TUI_THEME` accept, in any case.
    pub fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "night" => Some(Self::Night),
            "day" => Some(Self::Day),
            "terminal" => Some(Self::Terminal),
            _ => None,
        }
    }

    /// The name `parse` takes, and the saved settings keep.
    pub fn name(self) -> &'static str {
        match self {
            Self::Night => "night",
            Self::Day => "day",
            Self::Terminal => "terminal",
        }
    }

    /// The theme after this one in the Settings card, which comes round again.
    pub fn next(self) -> Self {
        match self {
            Self::Night => Self::Day,
            Self::Day => Self::Terminal,
            Self::Terminal => Self::Night,
        }
    }

    /// The theme before this one.
    pub fn previous(self) -> Self {
        self.next().next()
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Theme {
    pub kind: ThemeKind,
    pub is_colored: bool,
}

struct Palette {
    background: Option<Color>,
    foreground: Option<Color>,
    dim: Option<Color>,
    accent: Option<Color>,
    border: Option<Color>,
    good: Option<Color>,
    warn: Option<Color>,
    bad: Option<Color>,
    selection: Option<Color>,
}

fn indexed(value: u8) -> Option<Color> {
    Some(Color::Indexed(value))
}

impl Palette {
    /// No colour at all; styles fall back to bold, dim and reverse video.
    fn plain() -> Self {
        Self {
            background: None,
            foreground: None,
            dim: None,
            accent: None,
            border: None,
            good: None,
            warn: None,
            bad: None,
            selection: None,
        }
    }

    /// Neutral dark with a magenta accent, from the 256-colour cube so it works everywhere.
    fn night() -> Self {
        Self {
            background: indexed(233),
            foreground: indexed(252),
            dim: indexed(244),
            accent: indexed(170),
            border: indexed(240),
            good: indexed(78),
            warn: indexed(179),
            bad: indexed(203),
            selection: indexed(236),
        }
    }

    fn day() -> Self {
        Self {
            background: indexed(255),
            foreground: indexed(235),
            dim: indexed(243),
            accent: indexed(127),
            border: indexed(247),
            good: indexed(28),
            warn: indexed(130),
            bad: indexed(160),
            selection: indexed(254),
        }
    }

    /// The terminal's own background and default text; only named ANSI colours.
    fn terminal() -> Self {
        Self {
            background: None,
            foreground: None,
            dim: Some(Color::DarkGray),
            accent: Some(Color::Magenta),
            border: Some(Color::DarkGray),
            good: Some(Color::Green),
            warn: Some(Color::Yellow),
            bad: Some(Color::Red),
            selection: None,
        }
    }
}

impl Theme {
    /// `NO_COLOR` (set and non-empty) wins over the named theme.
    pub fn resolve(name: Option<&str>, no_color: Option<&str>) -> Self {
        if no_color.is_some_and(|value| !value.is_empty()) {
            return Self {
                kind: ThemeKind::Terminal,
                is_colored: false,
            };
        }
        let kind = name.and_then(ThemeKind::parse).unwrap_or(ThemeKind::Night);
        Self {
            kind,
            is_colored: true,
        }
    }

    /// Switches the look while keeping colour off when `NO_COLOR` turned it off at startup.
    pub fn with_kind(self, kind: ThemeKind) -> Self {
        Self {
            kind: if self.is_colored { kind } else { self.kind },
            is_colored: self.is_colored,
        }
    }

    fn palette(self) -> Palette {
        match (self.is_colored, self.kind) {
            (false, _) => Palette::plain(),
            (true, ThemeKind::Night) => Palette::night(),
            (true, ThemeKind::Day) => Palette::day(),
            (true, ThemeKind::Terminal) => Palette::terminal(),
        }
    }

    fn paint(foreground: Option<Color>, modifier: Modifier) -> Style {
        let style = Style::default().add_modifier(modifier);
        foreground.map_or(style, |color| style.fg(color))
    }

    pub fn base(self) -> Style {
        let palette = self.palette();
        let style = Style::default();
        let style = palette.foreground.map_or(style, |color| style.fg(color));
        palette.background.map_or(style, |color| style.bg(color))
    }

    pub fn dim(self) -> Style {
        Self::paint(self.palette().dim, Modifier::DIM)
    }

    pub fn accent(self) -> Style {
        Self::paint(self.palette().accent, Modifier::BOLD)
    }

    pub fn border(self) -> Style {
        Self::paint(self.palette().border, Modifier::empty())
    }

    /// Reverse video stands in for the highlight where the theme has no selection colour.
    pub fn selected(self) -> Style {
        match self.palette().selection {
            Some(color) => Style::default().bg(color).add_modifier(Modifier::BOLD),
            None => Style::default().add_modifier(Modifier::REVERSED),
        }
    }

    pub fn tone(self, tone: Tone) -> Style {
        let palette = self.palette();
        match tone {
            Tone::Good => Self::paint(palette.good, Modifier::empty()),
            Tone::Warn => Self::paint(palette.warn, Modifier::BOLD),
            Tone::Bad => Self::paint(palette.bad, Modifier::BOLD),
            Tone::Muted => Self::paint(palette.dim, Modifier::DIM),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_theme_comes_from_the_name_and_no_color_wins() {
        let cases = [
            (None, None, ThemeKind::Night, true),
            (Some("night"), None, ThemeKind::Night, true),
            (Some("DAY"), None, ThemeKind::Day, true),
            (Some("terminal"), None, ThemeKind::Terminal, true),
            (Some("neon"), None, ThemeKind::Night, true),
            (Some("day"), Some("1"), ThemeKind::Terminal, false),
            (None, Some("1"), ThemeKind::Terminal, false),
            (Some("night"), Some(""), ThemeKind::Night, true),
        ];
        for (name, no_color, kind, is_colored) in cases {
            let theme = Theme::resolve(name, no_color);
            assert_eq!(
                (theme.kind, theme.is_colored),
                (kind, is_colored),
                "{name:?} {no_color:?}"
            );
        }
    }

    #[test]
    fn switching_the_look_never_turns_colour_back_on() {
        let coloured = Theme::resolve(None, None).with_kind(ThemeKind::Day);
        assert_eq!((coloured.kind, coloured.is_colored), (ThemeKind::Day, true));
        let plain = Theme::resolve(None, Some("1")).with_kind(ThemeKind::Day);
        assert_eq!((plain.kind, plain.is_colored), (ThemeKind::Terminal, false));
        assert_eq!(ThemeKind::parse(" Terminal "), Some(ThemeKind::Terminal));
        assert_eq!(ThemeKind::parse("neon"), None);
    }
}
