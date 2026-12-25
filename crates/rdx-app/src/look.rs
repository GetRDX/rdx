//! The look shared across shells: rounded desktop panels, compact 32 pt controls, hairline row
//! dividers, status dots beside words, and signal-orange accent for primary actions, active
//! switches, and selected tab indicators. Under high contrast and forced colours, surfaces switch
//! to inverted or system frames. Nothing here draws.

/// The colours of one appearance, each `0xRRGGBB`, opaque; the scrim is laid over the page at
/// `SCRIM_OPACITY_PERCENT`.
#[cfg_attr(feature = "bindings", derive(uniffi::Record))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Palette {
    /// The window's ground.
    pub ground: u32,
    /// A raised surface: a menu, a sheet, a field.
    pub card: u32,
    /// Text, icons and the heavy rule that closes a section heading.
    pub ink: u32,
    /// Secondary text: a row's words that matter less than its title.
    pub ink2: u32,
    /// Muted text: a caption, a label beside a value.
    pub muted: u32,
    /// The hairline between rows.
    pub line: u32,
    /// A skeleton bar on the page. Its own grey, not the hairline. The 3:1 is this colour
    /// against its ground, not a contrast borrowed from the hairline. At least 3:1 and under
    /// 4.5:1 (WCAG 1.4.11). High contrast maps it to GrayText.
    pub skeleton: u32,
    /// A stronger line: a field's or a button's outline, a screen's outline.
    pub line_strong: u32,
    /// A recessed area: the selected item of a navigation list, a screen's picture well.
    pub sunk: u32,
    /// A row under the pointer or pressed.
    pub hover: u32,
    /// The one inverted block on a page (what is happening now), its words and its quieter
    /// words.
    pub inverse: u32,
    pub on_inverse: u32,
    pub on_inverse_muted: u32,
    /// A skeleton bar on the inverted block. It clears the block by at least 3:1 and stays
    /// under 4.5:1. High contrast maps it to GrayText.
    pub skeleton_on_inverse: u32,
    /// The accent's fill: the one primary button, a switch that is on, the selected tab's rule.
    pub accent: u32,
    /// Text on the accent's fill.
    pub on_accent: u32,
    /// The accent as text: a link.
    pub accent_text: u32,
    /// The mark of a host that is hosting or a computer that is ready.
    pub live: u32,
    /// The words beside that mark ("Ready", "Hosting for 2 h 14 min").
    pub live_text: u32,
    /// The mark and words of a computer that is not there or does not host.
    pub idle: u32,
    /// The mark and words of something that needs a person.
    pub warning: u32,
    /// The mark and words of something in progress: a computer that is in use.
    pub progress: u32,
    /// A failure's mark and its sentence.
    pub failure: u32,
    /// The live mark as it sits on the inverted block.
    pub live_on_inverse: u32,
    /// A screen's outline: the same colour as `line_strong` (`border/strong`), which Design
    /// merged it into; kept under its Desk name for the shells that still read it.
    pub bezel: u32,
    /// The ring around the control that has the keyboard; ink, so it clears the ground and a
    /// raised surface by at least 3:1 in both appearances. The system's accent takes its place
    /// only where that accent clears the surface beside the control by
    /// `FOCUS_RING_ACCENT_MIN_CONTRAST`; under forced colours the system's Highlight wins over
    /// both.
    pub focus_ring: u32,
    /// What dims the page behind a sheet or dialog, laid over it at `SCRIM_OPACITY_PERCENT`.
    pub scrim: u32,
}

/// How much of the page the scrim hides, in percent.
pub const SCRIM_OPACITY_PERCENT: u8 = 50;

/// The least contrast the system's accent must have against the surface beside a focused
/// control for the focus ring to take it instead of `Palette::focus_ring` (WCAG 1.4.11's 3:1).
pub const FOCUS_RING_ACCENT_MIN_CONTRAST: f32 = 3.0;

/// RDX's accent in both appearances: signal orange. The owner moved the apps off magenta on
/// 2026-10-31.
pub const ACCENT: u32 = 0xC2410C;

const LIGHT: Palette = Palette {
    ground: 0xFCFCFB,
    card: 0xFFFFFF,
    ink: 0x0B0B0B,
    ink2: 0x3B3B3B,
    muted: 0x626262,
    line: 0xE4E4E1,
    skeleton: 0x8E8E8C,
    line_strong: 0xCFCFCB,
    sunk: 0xF3F3F1,
    hover: 0xF6F6F4,
    inverse: 0x0B0B0B,
    on_inverse: 0xF2F2F0,
    on_inverse_muted: 0xB5B5B1,
    skeleton_on_inverse: 0x606060,
    accent: ACCENT,
    on_accent: 0xFFFFFF,
    accent_text: 0xB8420B,
    live: 0x0B7A3E,
    live_text: 0x0B7A3E,
    idle: 0x666666,
    warning: 0x8A5100,
    progress: 0x2F64D2,
    failure: 0xC4250E,
    live_on_inverse: 0x4FD58B,
    bezel: 0xCFCFCB,
    focus_ring: 0x0B0B0B,
    scrim: 0x0B0B0B,
};

const DARK: Palette = Palette {
    ground: 0x0B0B0B,
    card: 0x121212,
    ink: 0xF2F2F0,
    ink2: 0xC9C9C6,
    muted: 0x9B9B98,
    line: 0x252524,
    skeleton: 0x626262,
    line_strong: 0x363634,
    sunk: 0x171716,
    hover: 0x161615,
    inverse: 0xF2F2F0,
    on_inverse: 0x0B0B0B,
    on_inverse_muted: 0x4A4A48,
    skeleton_on_inverse: 0x888888,
    accent: ACCENT,
    on_accent: 0xFFFFFF,
    accent_text: 0xFF8A4C,
    live: 0x4FD58B,
    live_text: 0x4FD58B,
    idle: 0x9B9B98,
    warning: 0xF2B24F,
    progress: 0x7AA2F7,
    failure: 0xFF6A4D,
    live_on_inverse: 0x0B7A3E,
    bezel: 0x363634,
    focus_ring: 0xF2F2F0,
    scrim: 0x000000,
};

/// The colours for the system's light or dark appearance.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn palette(dark: bool) -> Palette {
    if dark {
        DARK
    } else {
        LIGHT
    }
}

/// A colour of the system's own that a token gives way to under Windows high contrast and CSS
/// forced colours. These are the CSS keywords, which Chromium maps to Windows' high-contrast
/// colours (Canvas = Window, CanvasText = WindowText, LinkText = HotLight, GrayText, Highlight,
/// HighlightText).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SystemColour {
    Canvas,
    CanvasText,
    LinkText,
    GrayText,
    Highlight,
    HighlightText,
}

impl SystemColour {
    pub const ALL: [SystemColour; 6] = [
        Self::Canvas,
        Self::CanvasText,
        Self::LinkText,
        Self::GrayText,
        Self::Highlight,
        Self::HighlightText,
    ];

    /// Our own palette's colour in this system colour's place: what a token mapped to it takes
    /// under increased contrast (`prefers-contrast: more`), where forced colours take the
    /// system's own. Highlight is ink and HighlightText the ground, not the accent and its
    /// words: white on the accent is about 5:1, which would weaken a selected row's 17:1.
    pub const fn in_palette(self, p: &Palette) -> u32 {
        match self {
            Self::Canvas => p.ground,
            Self::CanvasText => p.ink,
            Self::LinkText => p.accent_text,
            Self::GrayText => p.muted,
            Self::Highlight => p.ink,
            Self::HighlightText => p.ground,
        }
    }

    pub const fn css(self) -> &'static str {
        match self {
            Self::Canvas => "Canvas",
            Self::CanvasText => "CanvasText",
            Self::LinkText => "LinkText",
            Self::GrayText => "GrayText",
            Self::Highlight => "Highlight",
            Self::HighlightText => "HighlightText",
        }
    }
}

/// One colour of a palette under its semantic name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ColourToken {
    pub name: &'static str,
    pub value: u32,
    pub opacity_percent: u8,
    /// The system colour this token plays under high contrast. One mapping serves two
    /// triggers: forced colours take the system's own colour, and increased contrast takes
    /// `SystemColour::in_palette`.
    pub high_contrast: SystemColour,
}

const FOCUS_RING_TOKEN: &str = "focus-ring";

const fn colour(name: &'static str, value: u32, high_contrast: SystemColour) -> ColourToken {
    ColourToken {
        name,
        value,
        opacity_percent: 100,
        high_contrast,
    }
}

/// Every colour of a palette under its semantic name, with the system colour it plays under
/// high contrast. This is the one high-contrast mapping, which serves both triggers (forced
/// colours and increased contrast) and which shells take rather than derive their own. `bezel`
/// is not listed: it is `border/strong`.
pub fn colour_tokens(p: &Palette) -> [ColourToken; 28] {
    use SystemColour::{Canvas, CanvasText, GrayText, Highlight, HighlightText, LinkText};
    // No `..`: a colour added to `Palette` does not compile until it has a token here.
    let Palette {
        ground,
        card,
        ink,
        ink2,
        muted,
        line,
        skeleton,
        line_strong,
        sunk,
        hover,
        inverse,
        on_inverse,
        on_inverse_muted,
        skeleton_on_inverse,
        accent,
        on_accent,
        accent_text,
        live,
        live_text,
        idle,
        warning,
        progress,
        failure,
        live_on_inverse,
        bezel: _,
        focus_ring,
        scrim,
    } = *p;
    [
        colour("bg/base", ground, Canvas),
        colour("bg/raised", card, Canvas),
        colour("fg/primary", ink, CanvasText),
        colour("fg/secondary", ink2, CanvasText),
        colour("fg/muted", muted, CanvasText),
        colour("border/subtle", line, CanvasText),
        colour("bg/skeleton", skeleton, GrayText),
        colour("border/strong", line_strong, CanvasText),
        colour("bg/sunken", sunk, Canvas),
        colour("bg/hover", hover, Canvas),
        // A selected row is the sunk fill with the accent's bar beside it, and every word on it
        // is `fg/on-selected`, so it reads where forced colours make the fill Highlight.
        colour("bg/selected", sunk, Highlight),
        colour("fg/on-selected", ink, HighlightText),
        colour("bg/inverse", inverse, Canvas),
        colour("fg/on-inverse", on_inverse, CanvasText),
        colour("fg/on-inverse-muted", on_inverse_muted, CanvasText),
        colour("bg/skeleton-on-inverse", skeleton_on_inverse, GrayText),
        colour("accent", accent, Highlight),
        colour("accent/on", on_accent, HighlightText),
        colour("accent/text", accent_text, LinkText),
        colour("status/live", live, CanvasText),
        colour("status/live-text", live_text, CanvasText),
        colour("status/idle", idle, GrayText),
        colour("status/warning", warning, CanvasText),
        colour("status/progress", progress, CanvasText),
        colour("status/failure", failure, CanvasText),
        colour("status/live-on-inverse", live_on_inverse, CanvasText),
        colour(FOCUS_RING_TOKEN, focus_ring, Highlight),
        ColourToken {
            opacity_percent: SCRIM_OPACITY_PERCENT,
            ..colour("bg/scrim", scrim, Canvas)
        },
    ]
}

/// The hue a status is drawn in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hue {
    Green,
    Red,
    Amber,
    Blue,
    Grey,
}

impl Hue {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Green => "green",
            Self::Red => "red",
            Self::Amber => "amber",
            Self::Blue => "blue",
            Self::Grey => "grey",
        }
    }
}

/// How each status binds to the shared status semantics: the hue its mark and words are
/// drawn in and what it means. A status is always said in words beside its colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatusBinding {
    pub status: &'static str,
    pub hue: Hue,
    pub meaning: &'static str,
    /// The colour token of the status's square mark.
    pub mark: &'static str,
    /// The colour token of the words beside the mark.
    pub words: &'static str,
    /// The mark's colour token where it sits on the inverted block, if it differs.
    pub mark_on_inverse: Option<&'static str>,
}

pub const STATUS_BINDINGS: [StatusBinding; 5] = [
    StatusBinding {
        status: "live",
        hue: Hue::Green,
        meaning: "done",
        mark: "status/live",
        words: "status/live-text",
        mark_on_inverse: Some("status/live-on-inverse"),
    },
    StatusBinding {
        status: "failure",
        hue: Hue::Red,
        meaning: "error",
        mark: "status/failure",
        words: "status/failure",
        mark_on_inverse: None,
    },
    StatusBinding {
        status: "warning",
        hue: Hue::Amber,
        meaning: "attention",
        mark: "status/warning",
        words: "status/warning",
        mark_on_inverse: None,
    },
    StatusBinding {
        status: "progress",
        hue: Hue::Blue,
        meaning: "in progress",
        mark: "status/progress",
        words: "status/progress",
        mark_on_inverse: None,
    },
    StatusBinding {
        status: "idle",
        hue: Hue::Grey,
        meaning: "hold",
        mark: "status/idle",
        words: "status/idle",
        mark_on_inverse: None,
    },
];

/// The spacing steps, rules and corner radii, in points (macOS) or device-independent
/// pixels (Windows): one 4-point grid, the same as the site's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Metrics {
    pub space_xs: u16,
    pub space_s: u16,
    pub space_m: u16,
    pub space_l: u16,
    pub space_xl: u16,
    pub space_xxl: u16,
    /// Around a page.
    pub page_margin: u16,
    /// Above a section heading.
    pub section_gap: u16,
    /// Above and below a row's words.
    pub row_padding: u16,
    /// Corner radii for panels, controls, frames, and pictures.
    pub card_radius: u16,
    pub control_radius: u16,
    pub frame_radius: u16,
    pub picture_radius: u16,
    /// The width of a screen's outline: the gap between a frame's edge and its picture.
    pub bezel: u16,
    /// The height of a button and of a row's control.
    pub control_height: u16,
    /// The smallest a thing that takes a click or a tap is, either way.
    pub target: u16,
    /// The hairline between rows, the heavy rule that closes a section heading, and the
    /// rule under the selected tab.
    pub rule_hairline: u16,
    pub rule_heavy: u16,
    pub rule_tab: u16,
    /// The side of a status's square mark.
    pub status_mark: u16,
}

pub fn metrics() -> Metrics {
    Metrics {
        space_xs: 4,
        space_s: 8,
        space_m: 12,
        space_l: 16,
        space_xl: 24,
        space_xxl: 32,
        page_margin: 24,
        section_gap: 20,
        row_padding: 8,
        card_radius: 8,
        control_radius: 6,
        frame_radius: 8,
        picture_radius: 6,
        bezel: 2,
        control_height: 32,
        target: 36,
        rule_hairline: 1,
        rule_heavy: 2,
        rule_tab: 3,
        status_mark: 8,
    }
}

/// Every metric under its semantic name, in field order.
pub fn metric_tokens(m: &Metrics) -> [(&'static str, u16); 20] {
    // No `..`: a metric added to `Metrics` does not compile until it has a token here.
    let Metrics {
        space_xs,
        space_s,
        space_m,
        space_l,
        space_xl,
        space_xxl,
        page_margin,
        section_gap,
        row_padding,
        card_radius,
        control_radius,
        frame_radius,
        picture_radius,
        bezel,
        control_height,
        target,
        rule_hairline,
        rule_heavy,
        rule_tab,
        status_mark,
    } = *m;
    [
        ("space/xs", space_xs),
        ("space/s", space_s),
        ("space/m", space_m),
        ("space/l", space_l),
        ("space/xl", space_xl),
        ("space/xxl", space_xxl),
        ("space/page-margin", page_margin),
        ("space/section-gap", section_gap),
        ("space/row-padding", row_padding),
        ("radius/card", card_radius),
        ("radius/control", control_radius),
        ("radius/frame", frame_radius),
        ("radius/picture", picture_radius),
        ("rule/frame", bezel),
        ("size/control-height", control_height),
        ("size/target", target),
        ("rule/hairline", rule_hairline),
        ("rule/heavy", rule_heavy),
        ("rule/tab", rule_tab),
        ("size/status-mark", status_mark),
    ]
}

/// Which typeface a role is set in: the system's own sans (SF Pro, Segoe UI Variable), or
/// its monospace (SF Mono, Cascadia Mono) for status words, labels, codes and addresses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Face {
    Sans,
    Mono,
}

impl Face {
    /// The CSS font stack for a web-drawn interface: the system's own faces named above. A
    /// bundled mono may be put first in a later phase.
    pub const fn css_family(self) -> &'static str {
        match self {
            Self::Sans => {
                "system-ui, -apple-system, \"Segoe UI Variable Text\", \"Segoe UI\", sans-serif"
            }
            Self::Mono => {
                "ui-monospace, \"SF Mono\", \"Cascadia Mono\", Menlo, Consolas, monospace"
            }
        }
    }
}

/// One type role: its face, size in points, weight (100 to 900), tracking in thousandths
/// of the size (negative is tighter) and whether its digits are tabular.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TypeRole {
    pub face: Face,
    pub size: u16,
    pub weight: u16,
    pub tracking_milli: i16,
    pub tabular: bool,
}

/// The type roles, largest first. A page uses `page_title` once, `section` for each heading,
/// `row_title` for a row's name, `body` and `meta` for sentences and `label` for status words.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TypeScale {
    /// A big figure in a ruled grid of figures.
    pub figure: TypeRole,
    pub page_title: TypeRole,
    /// The inverted block's sentence.
    pub lead: TypeRole,
    pub section: TypeRole,
    pub row_title: TypeRole,
    pub body: TypeRole,
    pub meta: TypeRole,
    pub label: TypeRole,
}

const fn role(face: Face, size: u16, weight: u16, tracking_milli: i16, tabular: bool) -> TypeRole {
    TypeRole {
        face,
        size,
        weight,
        tracking_milli,
        tabular,
    }
}

pub fn type_scale() -> TypeScale {
    TypeScale {
        figure: role(Face::Sans, 48, 700, -40, true),
        page_title: role(Face::Sans, 24, 600, -20, false),
        lead: role(Face::Sans, 18, 600, -15, false),
        section: role(Face::Sans, 16, 600, -10, false),
        row_title: role(Face::Sans, 15, 500, 0, false),
        body: role(Face::Sans, 14, 400, 0, false),
        meta: role(Face::Sans, 13, 400, 0, false),
        label: role(Face::Mono, 12, 400, 0, false),
    }
}

/// Every type role under its semantic name, largest first.
pub fn type_tokens(t: &TypeScale) -> [(&'static str, TypeRole); 8] {
    // No `..`: a role added to `TypeScale` does not compile until it has a token here.
    let TypeScale {
        figure,
        page_title,
        lead,
        section,
        row_title,
        body,
        meta,
        label,
    } = *t;
    [
        ("type/figure", figure),
        ("type/page-title", page_title),
        ("type/lead", lead),
        ("type/section", section),
        ("type/row-title", row_title),
        ("type/body", body),
        ("type/meta", meta),
        ("type/label", label),
    ]
}

pub mod resolve;

#[cfg(test)]
mod tests {
    use super::*;

    fn luminance(rgb: u32) -> f64 {
        let linear = |c: u32| {
            let c = f64::from(c & 0xFF) / 255.0;
            if c <= 0.03928 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * linear(rgb >> 16) + 0.7152 * linear(rgb >> 8) + 0.0722 * linear(rgb)
    }

    fn contrast(a: u32, b: u32) -> f64 {
        let (a, b) = (luminance(a), luminance(b));
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    /// Every colour that is read as text passes WCAG AA (4.5:1) on every surface it sits
    /// on, in both appearances, and every mark or line that must be seen passes 3:1.
    #[test]
    fn every_text_colour_reads_on_its_surface_in_both_appearances() {
        for dark in [false, true] {
            let p = palette(dark);
            let mut text = vec![
                ("button words on accent".to_owned(), p.on_accent, p.accent),
                (
                    "words on the inverted block".to_owned(),
                    p.on_inverse,
                    p.inverse,
                ),
                (
                    "quiet words on the inverted block".to_owned(),
                    p.on_inverse_muted,
                    p.inverse,
                ),
                (
                    "words on a selected row".to_owned(),
                    token_value(&p, "fg/on-selected"),
                    token_value(&p, "bg/selected"),
                ),
            ];
            for (surface_name, surface) in [
                ("ground", p.ground),
                ("card", p.card),
                ("sunk", p.sunk),
                ("hover", p.hover),
            ] {
                for (what, colour) in [
                    ("ink", p.ink),
                    ("ink2", p.ink2),
                    ("muted", p.muted),
                    ("link", p.accent_text),
                    ("live words", p.live_text),
                    ("idle words", p.idle),
                    ("warning words", p.warning),
                    ("failure words", p.failure),
                ] {
                    text.push((format!("{what} on {surface_name}"), colour, surface));
                }
            }
            for (what, colour, surface) in text {
                let ratio = contrast(colour, surface);
                assert!(ratio >= 4.5, "{what} (dark: {dark}) is {ratio:.2}:1");
            }
            for (what, colour, surface) in [
                ("accent fill on ground", p.accent, p.ground),
                (
                    "live mark on the inverted block",
                    p.live_on_inverse,
                    p.inverse,
                ),
                ("heavy rule on ground", p.ink, p.ground),
                ("focus ring on ground", p.focus_ring, p.ground),
                ("focus ring on card", p.focus_ring, p.card),
                (
                    "selection bar beside a selected row",
                    token_value(&p, "accent"),
                    token_value(&p, "bg/selected"),
                ),
            ] {
                let ratio = contrast(colour, surface);
                assert!(ratio >= 3.0, "{what} (dark: {dark}) is {ratio:.2}:1");
            }
        }
    }

    /// Both skeleton bars clear their ground by at least 3:1 and stay under 4.5:1, in both
    /// appearances. That is the non-text bar of WCAG 1.4.11. Under 4.5:1, a bar is not read
    /// as the words beside it. The page hairline is quieter than 3:1, so the page bar is not
    /// that colour.
    #[test]
    fn a_skeleton_clears_its_ground_by_three_to_one() {
        for dark in [false, true] {
            let p = palette(dark);
            for (what, colour, ground) in [
                ("page", p.skeleton, p.ground),
                ("inverted block", p.skeleton_on_inverse, p.inverse),
            ] {
                let ratio = contrast(colour, ground);
                assert!(
                    ratio >= 3.0,
                    "dark: {dark}, {what} skeleton is {ratio:.3}:1"
                );
                assert!(
                    ratio < 4.5,
                    "dark: {dark}, {what} skeleton is {ratio:.3}:1, which reads as text"
                );
            }
            let hairline = contrast(p.line, p.ground);
            assert!(
                hairline < 3.0,
                "dark: {dark}, the hairline is {hairline:.3}:1, so the skeleton cannot alias it"
            );
            assert_ne!(
                p.skeleton, p.line,
                "dark: {dark}, the skeleton is its own grey"
            );
        }
    }

    /// The accent is the same in both appearances, whatever accent the system has, and it is
    /// no longer the Desk design's magenta.
    #[test]
    fn the_accent_is_rdx_orange_in_both_appearances() {
        assert_eq!(palette(false).accent, ACCENT);
        assert_eq!(palette(true).accent, ACCENT);
        assert_ne!(ACCENT, 0xB32BBE);
    }

    #[test]
    fn desktop_corners_use_refined_radii() {
        let m = metrics();
        assert_eq!(m.card_radius, 8);
        assert_eq!(m.control_radius, 6);
        assert_eq!(m.frame_radius, 8);
        assert_eq!(m.picture_radius, 6);
    }

    /// A screen is drawn as its outline: the shells fill the frame with the bezel's colour
    /// and the picture inside it, inset by `bezel`, so a zero inset would let the picture
    /// cover the outline and the screen would vanish into the page.
    #[test]
    fn a_screen_keeps_a_visible_outline() {
        let m = metrics();
        assert!(m.bezel >= m.rule_hairline, "bezel {}", m.bezel);
        for dark in [false, true] {
            let p = palette(dark);
            assert_ne!(p.bezel, p.ground);
            // The exporter drops `bezel` for `border/strong`: a bezel that drifted from it
            // would vanish from the interface without a trace.
            assert_eq!(p.bezel, p.line_strong, "dark: {dark}");
        }
    }

    /// Hue (degrees), saturation and lightness of an `0xRRGGBB` colour.
    fn hsl(rgb: u32) -> (f64, f64, f64) {
        let channel = |shift: u32| f64::from((rgb >> shift) & 0xFF) / 255.0;
        let (r, g, b) = (channel(16), channel(8), channel(0));
        let (max, min) = (r.max(g).max(b), r.min(g).min(b));
        let l = (max + min) / 2.0;
        let d = max - min;
        if d == 0.0 {
            return (0.0, 0.0, l);
        }
        let s = d / (1.0 - (2.0 * l - 1.0).abs());
        let h = if max == r {
            ((g - b) / d).rem_euclid(6.0)
        } else if max == g {
            (b - r) / d + 2.0
        } else {
            (r - g) / d + 4.0
        };
        (h * 60.0, s, l)
    }

    fn token_value(p: &Palette, name: &str) -> u32 {
        colour_tokens(p)
            .iter()
            .find(|t| t.name == name)
            .unwrap_or_else(|| panic!("no colour token named {name}"))
            .value
    }

    /// Design's sign-off table: live is green and means done, failure is red and means error,
    /// warning is amber and means attention, progress is blue and means in progress, idle is
    /// grey and means hold; and every colour a status names is drawn in that hue in both
    /// appearances.
    #[test]
    fn each_status_is_drawn_in_its_bound_hue() {
        let table: Vec<_> = STATUS_BINDINGS
            .iter()
            .map(|b| (b.status, b.hue, b.meaning))
            .collect();
        assert_eq!(
            table,
            [
                ("live", Hue::Green, "done"),
                ("failure", Hue::Red, "error"),
                ("warning", Hue::Amber, "attention"),
                ("progress", Hue::Blue, "in progress"),
                ("idle", Hue::Grey, "hold"),
            ]
        );
        for dark in [false, true] {
            let p = palette(dark);
            for binding in STATUS_BINDINGS {
                let names = [
                    Some(binding.mark),
                    Some(binding.words),
                    binding.mark_on_inverse,
                ];
                for name in names.into_iter().flatten() {
                    let (h, s, _) = hsl(token_value(&p, name));
                    let what = format!("{name} (dark: {dark}) h {h:.0} s {s:.2}");
                    match binding.hue {
                        Hue::Green => assert!((90.0..=165.0).contains(&h) && s >= 0.35, "{what}"),
                        Hue::Red => assert!((h >= 345.0 || h <= 20.0) && s >= 0.35, "{what}"),
                        Hue::Amber => assert!((25.0..=50.0).contains(&h) && s >= 0.35, "{what}"),
                        Hue::Blue => assert!((200.0..=240.0).contains(&h) && s >= 0.35, "{what}"),
                        Hue::Grey => assert!(s <= 0.10, "{what}"),
                    }
                }
            }
        }
    }

    /// The interface names a CSS variable `--rdx-<name with / as ->`, so a name must be CSS
    /// safe and stay unique once the slashes are dashes.
    #[test]
    fn token_names_are_unique_and_css_safe() {
        let colours = colour_tokens(&palette(false)).map(|t| t.name);
        let metrics = metric_tokens(&metrics()).map(|(name, _)| name);
        let types = type_tokens(&type_scale()).map(|(name, _)| name);
        let mut seen = std::collections::HashSet::new();
        for name in colours.into_iter().chain(metrics).chain(types) {
            assert!(
                name.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '/' || c == '-'),
                "{name} has a character a CSS variable name should not"
            );
            assert!(
                !name.starts_with(['/', '-']) && !name.ends_with(['/', '-']),
                "{name} starts or ends with a separator"
            );
            assert!(seen.insert(name.replace('/', "-")), "{name} is not unique");
        }
    }

    /// Every text token with the surface token it is read on, as names: the on-page texts on
    /// each page surface, then the texts that sit on the accent, the inverted block and a
    /// selected row.
    fn text_pairs() -> Vec<(&'static str, &'static str)> {
        let on_page = [
            "fg/primary",
            "fg/secondary",
            "fg/muted",
            "accent/text",
            "status/live-text",
            "status/idle",
            "status/warning",
            "status/progress",
            "status/failure",
        ];
        let mut pairs = Vec::new();
        for surface in ["bg/base", "bg/raised", "bg/sunken", "bg/hover"] {
            pairs.extend(on_page.map(|text| (text, surface)));
        }
        pairs.push(("accent/on", "accent"));
        pairs.push(("fg/on-inverse", "bg/inverse"));
        pairs.push(("fg/on-inverse-muted", "bg/inverse"));
        pairs.push(("fg/on-selected", "bg/selected"));
        pairs
    }

    /// Under forced colours every text sits on a system pair that reads: CanvasText, LinkText
    /// or GrayText on Canvas, or HighlightText on Highlight. Mapping a surface or the accent
    /// to Highlight while its text stays CanvasText would be unreadable under high contrast.
    #[test]
    fn under_forced_colours_every_text_sits_on_its_system_pair() {
        use SystemColour::{Canvas, CanvasText, GrayText, Highlight, HighlightText, LinkText};
        let tokens = colour_tokens(&palette(false));
        let forced = |name: &str| {
            tokens
                .iter()
                .find(|t| t.name == name)
                .unwrap_or_else(|| panic!("no colour token named {name}"))
                .high_contrast
        };
        for (text, surface) in text_pairs() {
            let (text_colour, surface_colour) = (forced(text), forced(surface));
            let reads = matches!(
                (text_colour, surface_colour),
                (CanvasText | LinkText | GrayText, Canvas) | (HighlightText, Highlight)
            );
            assert!(
                reads,
                "{text} ({}) on {surface} ({}) does not read under forced colours",
                text_colour.css(),
                surface_colour.css()
            );
        }
    }

    /// Increased contrast is our palette strengthened: under it every text reads at 4.5:1 and
    /// every mark, line and outline at 3:1 (the hairline included, quieter than that
    /// normally), and no pair that reads at 7:1 (WCAG AAA) normally falls below it.
    #[test]
    fn under_increased_contrast_every_pair_reads_and_none_falls_below_aaa() {
        let marks = [
            ("accent", "bg/base"),
            ("status/live", "bg/base"),
            ("status/live-on-inverse", "bg/inverse"),
            ("border/strong", "bg/base"),
            ("border/subtle", "bg/base"),
            (FOCUS_RING_TOKEN, "bg/base"),
            (FOCUS_RING_TOKEN, "bg/raised"),
            ("bg/skeleton", "bg/base"),
            ("bg/skeleton-on-inverse", "bg/inverse"),
        ];
        let bars = [(text_pairs(), 4.5), (marks.to_vec(), 3.0)];
        for dark in [false, true] {
            let p = palette(dark);
            let tokens = colour_tokens(&p);
            let token = |name: &str| *tokens.iter().find(|t| t.name == name).expect(name);
            for (pairs, bar) in &bars {
                for &(front, back) in pairs {
                    let (front, back) = (token(front), token(back));
                    let normal = contrast(front.value, back.value);
                    let increased = contrast(
                        front.high_contrast.in_palette(&p),
                        back.high_contrast.in_palette(&p),
                    );
                    let what = format!(
                        "{} on {} (dark: {dark}) is {normal:.2}:1 normally and {increased:.2}:1 \
                         under increased contrast",
                        front.name, back.name
                    );
                    assert!(increased >= *bar, "{what}, below {bar}:1");
                    assert!(normal < 7.0 || increased >= 7.0, "{what}, below AAA");
                }
            }
        }
    }

    /// The type roles get smaller from the figure down to the label, the label is the only
    /// monospace role, and only the figure has tabular digits.
    #[test]
    fn the_type_roles_step_down_and_only_labels_are_mono() {
        let t = type_scale();
        let order = [
            t.figure,
            t.page_title,
            t.lead,
            t.section,
            t.row_title,
            t.body,
            t.meta,
            t.label,
        ];
        for pair in order.windows(2) {
            assert!(pair[0].size >= pair[1].size, "{pair:?}");
        }
        for r in &order[..order.len() - 1] {
            assert_eq!(r.face, Face::Sans);
            assert!((100..=900).contains(&r.weight));
        }
        assert_eq!(t.label.face, Face::Mono);
        assert!(t.figure.tabular);
    }

    /// Every step sits on the 4-point grid.
    #[test]
    fn every_metric_sits_on_the_four_point_grid() {
        let m = metrics();
        for value in [
            m.space_xs,
            m.space_s,
            m.space_m,
            m.space_l,
            m.space_xl,
            m.space_xxl,
            m.page_margin,
            m.section_gap,
            m.row_padding,
            m.card_radius,
            m.control_radius,
            m.frame_radius,
            m.picture_radius,
            m.bezel,
            m.control_height,
            m.target,
            m.rule_heavy,
            m.status_mark,
        ] {
            assert_eq!(value % 2, 0, "{value}");
        }
        for value in [
            m.space_xs,
            m.space_s,
            m.space_m,
            m.space_l,
            m.space_xl,
            m.space_xxl,
        ] {
            assert_eq!(value % 4, 0, "{value}");
        }
    }
}
