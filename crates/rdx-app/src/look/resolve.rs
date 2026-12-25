//! The one place the GPUI interface decides a colour, a contrast mode, a focus ring, the base
//! layer, motion or a text size. A shell reads the platform into `Signals` (this module reads
//! none itself, so its decisions run the same in a test on any OS) and holds its own
//! `Choices`; `resolve` turns the two into a `Resolved`, and a window asks that for what to
//! draw, so no window re-derives a rule of its own.
//!
//! The high-contrast mapping is `look`'s, once, with two triggers: Windows forced colours
//! (every token takes the system's colour for its role) and macOS or Linux increased contrast
//! (every token takes our palette's colour for its role).

use super::{
    colour_tokens, metrics, palette, ColourToken, Palette, SystemColour,
    FOCUS_RING_ACCENT_MIN_CONTRAST, FOCUS_RING_TOKEN, STATUS_BINDINGS,
};
use crate::prefs::{TextSize, Theme};

/// The size of 1 rem at a text scale of 1.0, in logical pixels.
pub const BASE_REM_PX: f32 = 16.0;
/// The least and the most the text scale is allowed to be, whoever asks.
pub const MIN_TEXT_SCALE: f32 = 0.5;
pub const MAX_TEXT_SCALE: f32 = 3.0;

/// The relative luminance where black and white text contrast equally: sqrt(1.05 * 0.05) - 0.05.
/// A ground below it reads better with white text, so it counts as dark.
const BLACK_WHITE_CROSSOVER_LUMINANCE: f64 = 0.179_129;

/// The six Windows system colours a forced-colours theme sets (`GetSysColor`), `0xRRGGBB`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SystemColours {
    pub window: u32,
    pub window_text: u32,
    pub hot_light: u32,
    pub gray_text: u32,
    pub highlight: u32,
    pub highlight_text: u32,
}

impl SystemColours {
    /// The colour a token's `high_contrast` role names (the CSS keywords map to these).
    pub fn colour(&self, role: SystemColour) -> u32 {
        match role {
            SystemColour::Canvas => self.window,
            SystemColour::CanvasText => self.window_text,
            SystemColour::LinkText => self.hot_light,
            SystemColour::GrayText => self.gray_text,
            SystemColour::Highlight => self.highlight,
            SystemColour::HighlightText => self.highlight_text,
        }
    }
}

/// What the platform reports. `None` means this OS does not report it, which is not the same
/// as "off": a fact that is not read must not be guessed.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Signals {
    pub dark: Option<bool>,
    pub increased_contrast: Option<bool>,
    pub forced_colours: Option<bool>,
    pub system_colours: Option<SystemColours>,
    /// The system's accent colour, `0xRRGGBB`.
    pub accent: Option<u32>,
    pub reduce_motion: Option<bool>,
    pub reduce_transparency: Option<bool>,
    /// The OS's own text scale (Windows' text scale factor, GNOME's text scaling factor);
    /// macOS has none.
    pub text_scale: Option<f32>,
}

/// What the app itself decides or knows beyond the platform's signals.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Choices {
    pub theme: Theme,
    /// The in-app text size, used only where the OS gave no text scale.
    pub app_text_size: TextSize,
    /// The UI toolkit's own light or dark read, the last resort: on macOS it maps an unknown
    /// appearance to light, which is why the platform's own read comes first.
    pub toolkit_dark: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Normal,
    Increased,
    Forced,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BaseLayer {
    Translucent,
    Solid,
}

/// A block drawn with a heavy border that is only visible under high contrast.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Block {
    Inverse,
    /// Inverted in Normal; under either trigger it takes the accent block's roles.
    PrimaryButton,
    AccentButton,
    SelectedRow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Frame {
    pub fill: u32,
    pub ink: u32,
    pub border: u32,
    pub border_width: u16,
}

/// The two colours a status is drawn in: its square mark and the words beside it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatusColours {
    pub mark: u32,
    pub words: u32,
}

/// The two colours a disabled control is drawn in: its words and its outline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisabledColours {
    pub ink: u32,
    pub border: u32,
}

/// The contrast decision with the colours it carries, so Forced cannot exist without them.
#[derive(Debug, Clone, Copy)]
enum Contrast {
    Normal,
    Increased,
    Forced(SystemColours),
}

#[derive(Debug, Clone)]
pub struct Resolved {
    palette: Palette,
    tokens: [ColourToken; 28],
    dark: bool,
    contrast: Contrast,
    accent: Option<u32>,
    reduce_transparency: bool,
    reduce_motion: bool,
    text_scale: f32,
    is_text_size_from_os: bool,
}

impl Resolved {
    pub fn mode(&self) -> Mode {
        match self.contrast {
            Contrast::Normal => Mode::Normal,
            Contrast::Increased => Mode::Increased,
            Contrast::Forced(_) => Mode::Forced,
        }
    }

    pub fn is_dark(&self) -> bool {
        self.dark
    }

    /// Whether the resolved page base is dark. Under Forced it is the system's Window colour
    /// whatever the theme, which is what a widget kit's own light or dark mode must match.
    pub fn is_ground_dark(&self) -> bool {
        relative_luminance(self.colour("bg/base")) < BLACK_WHITE_CROSSOVER_LUMINANCE
    }

    fn token(&self, name: &str) -> &ColourToken {
        self.tokens
            .iter()
            .find(|token| token.name == name)
            .unwrap_or_else(|| panic!("look has no colour token {name}"))
    }

    /// The colour of the token `name`. A name the look does not have is a bug in the caller:
    /// it panics rather than draw a guess.
    pub fn colour(&self, name: &str) -> u32 {
        let token = self.token(name);
        match self.contrast {
            Contrast::Normal => token.value,
            Contrast::Increased => token.high_contrast.in_palette(&self.palette),
            Contrast::Forced(system) => system.colour(token.high_contrast),
        }
    }

    pub fn opacity_percent(&self, name: &str) -> u8 {
        self.token(name).opacity_percent
    }

    /// The mark and the words of the status `status`, as `look::STATUS_BINDINGS` binds them.
    /// A status the look does not have panics, like an unknown token.
    pub fn status(&self, status: &str) -> StatusColours {
        let binding = status_binding(status);
        StatusColours {
            mark: self.colour(binding.mark),
            words: self.colour(binding.words),
        }
    }

    /// The words and outline of a disabled control. The dimmed tokens play CanvasText under
    /// both triggers, which is the enabled ink, so a disabled control would look enabled;
    /// GrayText is the system's role for disabled words.
    pub fn disabled(&self) -> DisabledColours {
        let (ink, border) = match self.contrast {
            Contrast::Normal => (self.colour("fg/muted"), self.colour("border/subtle")),
            Contrast::Increased => {
                let grey = SystemColour::GrayText.in_palette(&self.palette);
                (grey, grey)
            }
            Contrast::Forced(system) => {
                let grey = system.colour(SystemColour::GrayText);
                (grey, grey)
            }
        };
        DisabledColours { ink, border }
    }

    /// The colour of the status's mark where it sits on the inverted block: the binding's own
    /// colour for that ground where it has one, else its ordinary mark.
    pub fn status_on_inverse(&self, status: &str) -> u32 {
        let binding = status_binding(status);
        self.colour(binding.mark_on_inverse.unwrap_or(binding.mark))
    }

    /// The colour of the status's square mark where it sits inside the framed block `block`.
    /// On the inverted block it is the binding's own mark for that ground. Under Increased or
    /// Forced every other block's fill plays the Highlight role (the system Highlight, or the
    /// palette's ink), on which only the block's own ink (HighlightText) reads; a status colour
    /// carries no hue under either trigger (every status maps to CanvasText or GrayText) and the
    /// words beside the mark still say the status. Normal keeps the ordinary mark.
    pub fn status_mark_in(&self, block: Block, status: &str) -> u32 {
        match (block, self.contrast) {
            (Block::Inverse, _) => self.status_on_inverse(status),
            (_, Contrast::Normal) => self.status(status).mark,
            (_, Contrast::Increased | Contrast::Forced(_)) => self.frame(block).ink,
        }
    }

    /// The border is always reserved, so layout never shifts between modes; it is seen only
    /// under high contrast, where the block's fill would otherwise melt into the page. The
    /// primary button is the exception to the inverted block's tokens under either trigger: it
    /// takes the accent's.
    pub fn frame(&self, block: Block) -> Frame {
        // Under either trigger `bg/inverse` plays Canvas, the page itself, so a primary drawn
        // with it would be an outline like any other button; the accent's roles mark the one
        // primary action.
        let (fill, ink) = match (block, self.contrast) {
            (Block::PrimaryButton, Contrast::Increased | Contrast::Forced(_)) => {
                ("accent", "accent/on")
            }
            (Block::Inverse | Block::PrimaryButton, _) => ("bg/inverse", "fg/on-inverse"),
            (Block::AccentButton, _) => ("accent", "accent/on"),
            (Block::SelectedRow, _) => ("bg/selected", "fg/on-selected"),
        };
        let (fill, ink) = (self.colour(fill), self.colour(ink));
        let border = match self.contrast {
            Contrast::Normal => fill,
            Contrast::Increased | Contrast::Forced(_) => ink,
        };
        Frame {
            fill,
            ink,
            border,
            border_width: metrics().rule_heavy,
        }
    }

    /// The ring around the focused control that sits on the token `surface`.
    pub fn focus_ring_on(&self, surface: &str) -> u32 {
        match self.contrast {
            Contrast::Forced(system) => system.colour(SystemColour::Highlight),
            Contrast::Increased => self.colour(FOCUS_RING_TOKEN),
            Contrast::Normal => self.accent_ring_on(surface),
        }
    }

    /// The ring around a focused control that sits inside the framed block `block` (a Retry
    /// button in the inverted block). `focus_ring_on` would fall back to the `focus-ring`
    /// token, which in Normal is the same ink as the inverted block's fill and so cannot be
    /// seen; the block's own ink always clears its fill. Under Forced the ring is the system
    /// Highlight, except in a block whose fill is that Highlight (`accent` and `bg/selected`
    /// both map to it): there the ring would vanish, so it is the block's ink (HighlightText).
    pub fn focus_ring_in(&self, block: Block) -> u32 {
        let frame = self.frame(block);
        match self.contrast {
            Contrast::Forced(system) => {
                let highlight = system.colour(SystemColour::Highlight);
                if frame.fill == highlight {
                    frame.ink
                } else {
                    highlight
                }
            }
            Contrast::Normal | Contrast::Increased => frame.ink,
        }
    }

    fn accent_ring_on(&self, surface: &str) -> u32 {
        let surface = self.colour(surface);
        let min = f64::from(FOCUS_RING_ACCENT_MIN_CONTRAST);
        self.accent
            .filter(|accent| contrast_ratio(*accent, surface) >= min)
            .unwrap_or_else(|| self.colour(FOCUS_RING_TOKEN))
    }

    /// Solid where transparency would cost legibility or the user asked for none.
    pub fn base_layer(&self) -> BaseLayer {
        match self.contrast {
            Contrast::Normal if !self.reduce_transparency => BaseLayer::Translucent,
            _ => BaseLayer::Solid,
        }
    }

    pub fn animates(&self) -> bool {
        !self.reduce_motion
    }

    pub fn text_scale(&self) -> f32 {
        self.text_scale
    }

    pub fn rem_size(&self) -> f32 {
        BASE_REM_PX * self.text_scale
    }

    /// Whether the text scale is the operating system's. When it is not, the in-app text
    /// size is what sets it, so a shell shows its text size control only then.
    pub fn is_text_size_from_os(&self) -> bool {
        self.is_text_size_from_os
    }
}

fn status_binding(status: &str) -> &'static super::StatusBinding {
    STATUS_BINDINGS
        .iter()
        .find(|binding| binding.status == status)
        .unwrap_or_else(|| panic!("look has no status {status}"))
}

/// Forced colours win over increased contrast; forced colours the platform cannot read fall
/// back to our palette per role (Increased), never to Normal, because the user asked for
/// more contrast than the normal look gives.
fn decide_contrast(signals: &Signals) -> Contrast {
    if signals.forced_colours == Some(true) {
        return match signals.system_colours {
            Some(system) => Contrast::Forced(system),
            None => Contrast::Increased,
        };
    }
    if signals.increased_contrast == Some(true) {
        Contrast::Increased
    } else {
        Contrast::Normal
    }
}

fn decide_dark(signals: &Signals, choices: &Choices) -> bool {
    match choices.theme {
        Theme::Light => false,
        Theme::Dark => true,
        Theme::System => signals.dark.unwrap_or(choices.toolkit_dark),
    }
}

/// The OS's text scale, or None where it gave none or gave a value that is not a positive
/// number.
fn os_text_scale(signals: &Signals) -> Option<f32> {
    signals
        .text_scale
        .filter(|scale| scale.is_finite() && *scale > 0.0)
}

pub fn resolve(signals: &Signals, choices: &Choices) -> Resolved {
    let dark = decide_dark(signals, choices);
    let palette = palette(dark);
    let os_scale = os_text_scale(signals);
    Resolved {
        palette,
        tokens: colour_tokens(&palette),
        dark,
        contrast: decide_contrast(signals),
        accent: signals.accent,
        reduce_transparency: signals.reduce_transparency == Some(true),
        reduce_motion: signals.reduce_motion == Some(true),
        // The OS factor, else the app's step (macOS has no system text size).
        text_scale: os_scale
            .unwrap_or_else(|| choices.app_text_size.scale())
            .clamp(MIN_TEXT_SCALE, MAX_TEXT_SCALE),
        is_text_size_from_os: os_scale.is_some(),
    }
}

/// WCAG 2.x relative luminance of an sRGB `0xRRGGBB` colour.
fn relative_luminance(rgb: u32) -> f64 {
    let linear = |channel: u32| {
        let c = f64::from(channel & 0xFF) / 255.0;
        if c <= 0.03928 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * linear(rgb >> 16) + 0.7152 * linear(rgb >> 8) + 0.0722 * linear(rgb)
}

/// WCAG 2.x contrast ratio, 1.0 to 21.0.
fn contrast_ratio(a: u32, b: u32) -> f64 {
    let (a, b) = (relative_luminance(a), relative_luminance(b));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

#[cfg(test)]
mod tests;
