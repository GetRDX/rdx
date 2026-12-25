//! Colours and sizes, resolved from what the system says: light or dark, the accent, a
//! high-contrast scheme and the text size, and from the app's own look (the Grid design
//! that `rdx_app::look` holds for both shells). [`SystemAppearance`] is plain data, read at
//! the Windows edge (`win::appearance`); [`Theme::resolve`] is a pure function of it.

use super::draw::Weight;

/// A colour, straight (not premultiplied) alpha.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rgba {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Rgba {
    pub const fn rgb(r: u8, g: u8, b: u8) -> Rgba {
        Rgba { r, g, b, a: 255 }
    }

    pub const fn with_alpha(self, a: u8) -> Rgba {
        Rgba { a, ..self }
    }

    pub const TRANSPARENT: Rgba = Rgba {
        r: 0,
        g: 0,
        b: 0,
        a: 0,
    };
    pub const WHITE: Rgba = Rgba::rgb(255, 255, 255);
    pub const BLACK: Rgba = Rgba::rgb(0, 0, 0);

    /// This colour moved `t` (0 to 1) of the way to `other`, alpha kept.
    pub fn mix(self, other: Rgba, t: f32) -> Rgba {
        let channel = |a: u8, b: u8| (a as f32 + (b as f32 - a as f32) * t).round() as u8;
        Rgba {
            r: channel(self.r, other.r),
            g: channel(self.g, other.g),
            b: channel(self.b, other.b),
            a: self.a,
        }
    }

    /// This colour laid over an opaque `background`.
    pub fn over(self, background: Rgba) -> Rgba {
        let t = self.a as f32 / 255.0;
        Rgba {
            a: 255,
            ..background.mix(self, t)
        }
    }

    /// Relative luminance as WCAG defines it.
    pub fn luminance(self) -> f32 {
        let linear = |c: u8| {
            let c = c as f32 / 255.0;
            if c <= 0.03928 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * linear(self.r) + 0.7152 * linear(self.g) + 0.0722 * linear(self.b)
    }

    /// WCAG contrast ratio between two opaque colours.
    pub fn contrast(self, other: Rgba) -> f32 {
        let (a, b) = (self.luminance(), other.luminance());
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    /// Black or white, whichever reads better on this colour.
    pub fn readable_on(self) -> Rgba {
        if Rgba::WHITE.contrast(self) >= Rgba::BLACK.contrast(self) {
            Rgba::WHITE
        } else {
            Rgba::BLACK
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scheme {
    Light,
    Dark,
}

/// The colours of the system's high-contrast scheme, by the role Windows gives them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HighContrastColors {
    pub window: Rgba,
    pub window_text: Rgba,
    pub gray_text: Rgba,
    pub highlight: Rgba,
    pub highlight_text: Rgba,
    pub button_face: Rgba,
    pub button_text: Rgba,
}

/// The colours of the Grid look in one appearance, by the roles `rdx_app::look::Palette`
/// gives them. Every one is opaque.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GridColors {
    /// The window's ground.
    pub ground: Rgba,
    /// A raised surface: a menu, a sheet, a field.
    pub card: Rgba,
    /// Text, icons and the heavy rule that closes a section heading.
    pub ink: Rgba,
    /// Secondary text: a row's words that matter less than its title.
    pub ink2: Rgba,
    /// Muted text: a caption, a label beside a value, a placeholder.
    pub muted: Rgba,
    /// The hairline between rows.
    pub line: Rgba,
    /// A skeleton bar on the page. High contrast replaces it with GrayText.
    pub skeleton: Rgba,
    /// A field's outline and a screen's outline.
    pub line_strong: Rgba,
    /// A recessed area: the selected row, a screen's picture well.
    pub sunk: Rgba,
    /// A row or a control under the pointer.
    pub hover: Rgba,
    /// The one inverted block of a page, its words and its quieter words.
    pub inverse: Rgba,
    pub on_inverse: Rgba,
    pub on_inverse_muted: Rgba,
    /// A skeleton bar on the inverted block. High contrast replaces it with GrayText.
    pub skeleton_on_inverse: Rgba,
    /// The one primary button, a switch that is on, the selected tab's rule.
    pub accent: Rgba,
    /// Text on the accent.
    pub on_accent: Rgba,
    /// The accent as text: a link.
    pub accent_text: Rgba,
    /// The mark of a host that is hosting or a computer that is ready, and its words.
    pub live: Rgba,
    pub live_text: Rgba,
    /// The mark and words of a computer that is not there.
    pub idle: Rgba,
    /// The mark and words of something that needs a person.
    pub warning: Rgba,
    /// The mark and words of something in progress: a computer that is in use.
    pub progress: Rgba,
    /// A failure's mark and its sentence.
    pub failure: Rgba,
    /// The live mark as it sits on the inverted block.
    pub live_on_inverse: Rgba,
}

/// One type role of the Grid look: its size in DIPs before the text size setting grows it,
/// and its weight (100 to 900).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GridRole {
    pub size: f32,
    pub weight: u16,
}

/// The Grid look's type roles, by the names `rdx_app::look::TypeScale` gives them. Every role
/// is in the system's sans but `label`, which is in its monospace.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GridType {
    /// A big figure in a ruled grid of figures.
    pub figure: GridRole,
    pub page_title: GridRole,
    /// The inverted block's sentence.
    pub lead: GridRole,
    pub section: GridRole,
    pub row_title: GridRole,
    pub body: GridRole,
    pub meta: GridRole,
    /// Status words, labels and a row's meta line.
    pub label: GridRole,
}

/// The Grid look's spacing steps, corners, rules and type, in DIPs, by the names
/// `rdx_app::look::Metrics` gives them. The steps do not grow with the text size.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GridSizes {
    pub space_xs: f32,
    pub space_s: f32,
    pub space_m: f32,
    pub space_l: f32,
    pub space_xl: f32,
    pub space_xxl: f32,
    /// Around a page.
    pub page_margin: f32,
    /// Above a section heading.
    pub section_gap: f32,
    /// Above and below a row's words.
    pub row_padding: f32,
    /// Grid's corners are square: every radius is 0.
    pub card_radius: f32,
    pub control_radius: f32,
    pub frame_radius: f32,
    pub picture_radius: f32,
    /// The height of a button and of a row's control.
    pub control_height: f32,
    /// The hairline between rows, the heavy rule under a section heading, and the rule under
    /// the selected tab.
    pub rule_hairline: f32,
    pub rule_heavy: f32,
    pub rule_tab: f32,
    /// The side of a status's square mark.
    pub status_mark: f32,
    pub type_scale: GridType,
}

/// The app's own look, the Grid design: its colours in both appearances and its sizes. The
/// Windows edge fills it from `rdx_app::look`, so the two shells cannot drift apart.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GridLook {
    pub light: GridColors,
    pub dark: GridColors,
    pub sizes: GridSizes,
}

impl GridLook {
    pub fn colors(&self, scheme: Scheme) -> &GridColors {
        match scheme {
            Scheme::Light => &self.light,
            Scheme::Dark => &self.dark,
        }
    }
}

/// What the system says about looks, as the kit needs it, and the app's own look.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SystemAppearance {
    pub scheme: Scheme,
    pub accent: Rgba,
    pub high_contrast: Option<HighContrastColors>,
    /// The "text size" setting, 100 to 225.
    pub text_scale_percent: u32,
    pub grid: GridLook,
}

impl SystemAppearance {
    pub const DEFAULT_ACCENT: Rgba = Rgba::rgb(0, 95, 184);

    /// The system's defaults (light, its default accent, no high contrast, 100 percent
    /// text) with the app's look.
    pub const fn light(grid: GridLook) -> SystemAppearance {
        SystemAppearance {
            scheme: Scheme::Light,
            accent: SystemAppearance::DEFAULT_ACCENT,
            high_contrast: None,
            text_scale_percent: 100,
            grid,
        }
    }
}

/// Whether a surface follows the system or is always dark (the session pill sits over
/// video and is dark whatever the system says).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Variant {
    FollowSystem,
    AlwaysDark,
}

/// Fill, edge and text of a control in one state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StateColors {
    pub fill: Rgba,
    pub border: Rgba,
    pub text: Rgba,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ButtonColors {
    pub normal: StateColors,
    pub hover: StateColors,
    pub pressed: StateColors,
    pub disabled: StateColors,
}

/// Every colour the kit paints with, by role.
///
/// A window of the app's own draws the Grid look: ink on a plain ground, rows split by
/// hairlines, one inverted block, and the accent only on the one primary button, a link, the
/// selected tab's rule and a switch that is on. The session's chrome over the picture keeps
/// Windows 11's Fluent glass. The names follow the layers of Fluent. `surface` is the window's own
/// backdrop where it has no Mica (the colour Mica falls back to, and the colour Mica is close
/// to), `layer` is the content area that stands on it, and a `card` stands on the layer.
/// Fills of controls may be translucent: they are drawn over a layer or a card, and every
/// contrast rule is checked with them laid over the surface beneath.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Palette {
    pub surface: Rgba,
    /// The content area of a window, on its backdrop. Opaque.
    pub layer: Rgba,
    /// The content area where the system draws glass behind the window: a tint over the
    /// glass that keeps the text on it readable while the desktop shows through.
    pub layer_glass: Rgba,
    /// The edge of the content area where it meets the backdrop.
    pub layer_border: Rgba,
    /// A card on the layer: a setting, a device, a step. Translucent.
    pub card: Rgba,
    pub card_border: Rgba,
    /// A card under the pointer.
    pub card_hover: Rgba,
    pub text: Rgba,
    pub text_secondary: Rgba,
    /// The quietest text: a caption beside a value, a placeholder.
    pub text_tertiary: Rgba,
    pub standard: ButtonColors,
    pub accent: ButtonColors,
    pub subtle: ButtonColors,
    pub danger: ButtonColors,
    /// A selected list row.
    pub selected: StateColors,
    /// The short bar beside a selected row of a navigation list, and the fill of a switch
    /// that is on: the accent, in the shade the scheme reads it in.
    pub indicator: Rgba,
    pub popup_border: Rgba,
    pub focus_ring: Rgba,
    pub track: Rgba,
    /// The outline and knob of a switch that is off.
    pub switch_off: Rgba,
    /// The well of a text field: at rest, under the pointer and with the keyboard.
    /// Translucent, drawn over glass.
    pub field: Rgba,
    pub field_hover: Rgba,
    pub field_focused: Rgba,
    /// Selected text in a field that has the keyboard, and in one that does not.
    pub selection: Rgba,
    pub selection_inactive: Rgba,
    /// The mark of a device's state: ready, in a session, needing something
    /// from someone, and not there.
    pub status_ready: Rgba,
    pub status_busy: Rgba,
    pub status_attention: Rgba,
    pub status_away: Rgba,
    /// The words beside the dot of a host that is hosting.
    pub live_text: Rgba,
    /// The accent as text: a link.
    pub link: Rgba,
    /// A screen's outline.
    pub bezel: Rgba,
    /// The quiet inside of a screen's outline, where no picture is drawn.
    pub picture: Rgba,
    /// The outline of a text field.
    pub field_border: Rgba,
    /// The heavy rule that closes a section heading.
    pub rule: Rgba,
    /// The mark of a refusal, and the words of a failure.
    pub status_failure: Rgba,
    pub failure: Rgba,
    /// The one inverted block of a page (what is happening now), its words, its quieter
    /// words, and the live mark on it.
    pub inverse: Rgba,
    pub on_inverse: Rgba,
    pub on_inverse_muted: Rgba,
    pub live_on_inverse: Rgba,
    /// A placeholder bar on the page, in the hairline's colour, and one on the inverted block.
    pub placeholder: Rgba,
    pub placeholder_on_inverse: Rgba,
}

/// How roomy a surface is. The session's chrome over the picture is compact (13 pt text,
/// 28 DIP controls) so that it covers little of the remote screen; a window of the app's own
/// is comfortable, at the Grid look's sizes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Density {
    Compact,
    Comfortable,
}

/// Sizes in DIPs, grown by the text size setting. The spacing steps are the 4-unit grid
/// of the design: 8 inside the pill, 12 between groups, 16 margins, 28 rows. A window of
/// the app's own also carries the Grid look's steps, radii, rules and type ([`Metrics::grid`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Metrics {
    text_scale: f32,
    density: Density,
    grid: Option<GridSizes>,
}

impl Metrics {
    pub const GAP_INNER: f32 = 8.0;
    pub const GAP_GROUP: f32 = 12.0;
    pub const MARGIN: f32 = 16.0;
    pub const CORNER_RADIUS: f32 = 4.0;
    /// The corner of a card, a popup, a sheet and the content layer.
    pub const OVERLAY_RADIUS: f32 = 8.0;
    pub const FOCUS_RING_WIDTH: f32 = 2.0;
    pub const FOCUS_RING_GAP: f32 = 2.0;
    pub const HAIRLINE: f32 = 1.0;
    pub const POPUP_PADDING: f32 = 4.0;
    /// The dot of a status control, and the space between it and its word.
    pub const STATUS_DOT: f32 = 8.0;
    pub const STATUS_GAP: f32 = 6.0;
    const MIN_CONTROL: f32 = 28.0;
    const MIN_CONTROL_COMFORTABLE: f32 = 32.0;

    /// Compact metrics, the session chrome's.
    pub fn new(text_scale_percent: u32) -> Metrics {
        Metrics::with_density(text_scale_percent, Density::Compact)
    }

    pub fn with_density(text_scale_percent: u32, density: Density) -> Metrics {
        Metrics {
            text_scale: text_scale_percent.clamp(100, 225) as f32 / 100.0,
            density,
            grid: None,
        }
    }

    fn with_grid(self, sizes: GridSizes) -> Metrics {
        Metrics {
            grid: Some(sizes),
            ..self
        }
    }

    pub fn density(&self) -> Density {
        self.density
    }

    /// The Grid look's spacing steps and radii: Some in a window of the app's own (a
    /// comfortable theme resolved from a [`SystemAppearance`]), None in the session's chrome.
    pub fn grid(&self) -> Option<GridSizes> {
        self.grid.filter(|_| self.comfortable())
    }

    /// The corner of a card, a panel, a tile, a sheet and a popup: the Grid look's card
    /// radius in a window of the app's own, 8 DIPs in the session's chrome.
    pub fn card_radius(&self) -> f32 {
        self.grid()
            .map_or(Metrics::OVERLAY_RADIUS, |d| d.card_radius)
    }

    /// The corner of a button, a field and a menu: the Grid look's control radius in a
    /// window of the app's own, 4 DIPs in the session's chrome.
    pub fn control_radius(&self) -> f32 {
        self.grid()
            .map_or(Metrics::CORNER_RADIUS, |d| d.control_radius)
    }

    /// The hairline between rows, in DIPs.
    pub fn rule_hairline(&self) -> f32 {
        self.grid().map_or(Metrics::HAIRLINE, |g| g.rule_hairline)
    }

    /// The heavy rule that closes a section heading, in DIPs.
    pub fn rule_heavy(&self) -> f32 {
        self.grid()
            .map_or(2.0 * Metrics::HAIRLINE, |g| g.rule_heavy)
    }

    /// The rule under the selected tab, in DIPs.
    pub fn rule_tab(&self) -> f32 {
        self.grid().map_or(2.0 * Metrics::HAIRLINE, |g| g.rule_tab)
    }

    /// The side of a status's square mark, in DIPs.
    pub fn status_mark(&self) -> f32 {
        self.grid().map_or(Metrics::STATUS_DOT, |g| g.status_mark)
    }

    fn comfortable(&self) -> bool {
        self.density == Density::Comfortable
    }

    /// A Grid role's size, grown by the text size setting, or `fallback` grown so outside
    /// the Grid look.
    fn grid_size(&self, role: impl Fn(&GridType) -> GridRole, fallback: f32) -> f32 {
        self.grid().map_or(fallback, |g| role(&g.type_scale).size) * self.text_scale
    }

    pub fn body_size(&self) -> f32 {
        let size = if self.comfortable() { 14.0 } else { 13.0 };
        self.grid_size(|t| t.body, size)
    }

    pub fn secondary_size(&self) -> f32 {
        let size = if self.comfortable() { 12.0 } else { 11.0 };
        self.grid_size(|t| t.meta, size)
    }

    /// A section's heading, and the title of a sheet.
    pub fn title_size(&self) -> f32 {
        let size = if self.comfortable() { 20.0 } else { 15.0 };
        self.grid_size(|t| t.section, size)
    }

    /// The title of a page.
    pub fn display_size(&self) -> f32 {
        self.grid_size(|t| t.page_title, 28.0)
    }

    /// The sentence of the inverted block.
    pub fn lead_size(&self) -> f32 {
        self.grid_size(|t| t.lead, 38.0)
    }

    /// A row's name.
    pub fn row_title_size(&self) -> f32 {
        self.grid_size(|t| t.row_title, self.body_size() / self.text_scale)
    }

    /// Status words, labels and a row's meta line, in the monospace.
    pub fn label_size(&self) -> f32 {
        self.grid_size(|t| t.label, self.secondary_size() / self.text_scale)
    }

    /// A big figure in a ruled grid of figures.
    pub fn figure_size(&self) -> f32 {
        self.grid_size(|t| t.figure, 40.0)
    }

    /// The weight a Grid role is set in, or `fallback` outside the Grid look.
    pub(crate) fn grid_weight(
        &self,
        role: impl Fn(&GridType) -> GridRole,
        fallback: Weight,
    ) -> Weight {
        self.grid()
            .map_or(fallback, |g| Weight::from_css(role(&g.type_scale).weight))
    }

    pub fn code_size(&self) -> f32 {
        22.0 * self.text_scale
    }

    pub fn icon_size(&self) -> f32 {
        16.0 * self.text_scale
    }

    /// The height of a button, a menu header, a list row or a slider: the Grid look's in a
    /// window of the app's own, 28 over a session, or taller when the text size asks for more
    /// room than that.
    pub fn control_height(&self) -> f32 {
        let least = match self.grid() {
            Some(grid) => grid.control_height,
            None if self.comfortable() => Metrics::MIN_CONTROL_COMFORTABLE,
            None => Metrics::MIN_CONTROL,
        };
        least.max((self.body_size() * 1.4 + 8.0).ceil())
    }

    /// An icon button is as wide as a control is high.
    pub fn icon_button(&self) -> f32 {
        self.control_height()
    }

    pub fn slider_thumb(&self) -> f32 {
        16.0_f32.max(self.control_height() * 0.6)
    }
}

/// Palette and metrics together: what a [`Kit`](super::Kit) draws with.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Theme {
    pub palette: Palette,
    pub metrics: Metrics,
    pub is_high_contrast: bool,
}

impl Theme {
    pub fn resolve(appearance: &SystemAppearance, variant: Variant) -> Theme {
        // The chrome over a session's picture is compact; the app's own windows are not.
        let density = match variant {
            Variant::AlwaysDark => Density::Compact,
            Variant::FollowSystem => Density::Comfortable,
        };
        let metrics = Metrics::with_density(appearance.text_scale_percent, density);
        let metrics = match variant {
            Variant::FollowSystem => metrics.with_grid(appearance.grid.sizes),
            Variant::AlwaysDark => metrics,
        };
        if let Some(colors) = appearance.high_contrast {
            return Theme {
                palette: high_contrast_palette(&colors),
                metrics,
                is_high_contrast: true,
            };
        }
        // The app draws in its own accent, RDX's orange, whatever accent the system has
        // (the owner's choice, 2026-10-31); the system's is read only for high contrast,
        // which has none.
        let palette = match variant {
            Variant::AlwaysDark => scheme_palette(Scheme::Dark, &appearance.grid.dark),
            Variant::FollowSystem => grid_palette(appearance.grid.colors(appearance.scheme)),
        };
        Theme {
            palette,
            metrics,
            is_high_contrast: false,
        }
    }

    /// Whether this theme draws the Grid look: a window of the app's own, not in high
    /// contrast. Selection there is a background, never a coloured bar or edge.
    pub(crate) fn is_grid(&self) -> bool {
        self.metrics.grid().is_some() && !self.is_high_contrast
    }
}

fn state(fill: Rgba, border: Rgba, text: Rgba) -> StateColors {
    StateColors { fill, border, text }
}

/// An accent-filled control: hover moves the fill a little toward its text colour and
/// pressed a little away from it, and the text is picked again for each fill so that it
/// stays readable whatever accent the system has.
fn accent_colors(accent: Rgba, disabled: StateColors) -> ButtonColors {
    let on = |fill: Rgba| state(fill, fill, fill.readable_on());
    let toward = accent.readable_on();
    let away = if toward == Rgba::WHITE {
        Rgba::BLACK
    } else {
        Rgba::WHITE
    };
    ButtonColors {
        normal: on(accent),
        hover: on(accent.mix(toward, 0.10)),
        pressed: on(accent.mix(away, 0.10)),
        disabled,
    }
}

/// Windows 11's Fluent colours for the chrome over a session, with RDX's own accent and
/// failure colour from the look.
fn scheme_palette(scheme: Scheme, look: &GridColors) -> Palette {
    let accent = look.accent;
    // Windows 11's Fluent colours, with the translucent ones laid over the layer where a
    // rule needs an opaque colour.
    let dark = scheme == Scheme::Dark;
    let ink = if dark { Rgba::WHITE } else { Rgba::BLACK };
    let (surface, layer) = if dark {
        (Rgba::rgb(0x20, 0x20, 0x20), Rgba::rgb(0x27, 0x27, 0x27))
    } else {
        (Rgba::rgb(0xF3, 0xF3, 0xF3), Rgba::rgb(0xF9, 0xF9, 0xF9))
    };
    let (text, secondary, tertiary, disabled_text) = if dark {
        (
            Rgba::WHITE,
            Rgba::rgb(0xCF, 0xCF, 0xCF),
            Rgba::rgb(0x9D, 0x9D, 0x9D),
            Rgba::rgb(0x8C, 0x8C, 0x8C),
        )
    } else {
        (
            Rgba::rgb(0x1A, 0x1A, 0x1A),
            Rgba::rgb(0x5C, 0x5C, 0x5C),
            Rgba::rgb(0x76, 0x76, 0x76),
            Rgba::rgb(0x8A, 0x8A, 0x8A),
        )
    };
    // An accent-filled control keeps the full colour in both schemes, flat: the accent is
    // never drawn as light. As a line or a mark on a dark surface it is read lighter.
    let fill = accent;
    let accent = if dark {
        accent.mix(Rgba::WHITE, 0.35)
    } else {
        accent
    };
    let (face, face_hover, face_pressed, edge) = if dark {
        (
            Rgba::WHITE.with_alpha(0x0F),
            Rgba::WHITE.with_alpha(0x15),
            Rgba::WHITE.with_alpha(0x08),
            Rgba::WHITE.with_alpha(0x17),
        )
    } else {
        (
            Rgba::WHITE.with_alpha(0xB3),
            Rgba::rgb(0xF9, 0xF9, 0xF9).with_alpha(0x80),
            Rgba::rgb(0xF9, 0xF9, 0xF9).with_alpha(0x4D),
            Rgba::BLACK.with_alpha(0x1A),
        )
    };
    let off = state(ink.with_alpha(0x0B), ink.with_alpha(0x12), disabled_text);
    let standard = ButtonColors {
        normal: state(face, edge, text),
        hover: state(face_hover, edge, text),
        pressed: state(face_pressed, edge, secondary),
        disabled: off,
    };
    let subtle = ButtonColors {
        normal: state(Rgba::TRANSPARENT, Rgba::TRANSPARENT, text),
        hover: state(
            ink.with_alpha(if dark { 0x0F } else { 0x09 }),
            Rgba::TRANSPARENT,
            text,
        ),
        pressed: state(
            ink.with_alpha(if dark { 0x0A } else { 0x06 }),
            Rgba::TRANSPARENT,
            secondary,
        ),
        disabled: state(Rgba::TRANSPARENT, Rgba::TRANSPARENT, disabled_text),
    };
    let danger = danger_colors(subtle);
    // The look's failure colour for the appearance it is given, which is read on its surfaces.
    let failure = look.failure;
    let ready = if dark {
        Rgba::rgb(0x6C, 0xCB, 0x5F)
    } else {
        Rgba::rgb(0x0F, 0x7B, 0x0F)
    };
    Palette {
        surface,
        layer,
        layer_glass: if dark {
            Rgba::rgb(0x1C, 0x1C, 0x1C).with_alpha(0x80)
        } else {
            Rgba::WHITE.with_alpha(0x8C)
        },
        layer_border: Rgba::BLACK.with_alpha(if dark { 0x19 } else { 0x0F }),
        // Glass: a card is a pane of light over the window's backdrop, edged by a line that
        // catches the light on dark glass and a faint shadow line on light glass.
        card: if dark {
            Rgba::WHITE.with_alpha(0x10)
        } else {
            Rgba::WHITE.with_alpha(0xB3)
        },
        card_border: if dark {
            Rgba::WHITE.with_alpha(0x17)
        } else {
            Rgba::BLACK.with_alpha(0x0F)
        },
        card_hover: if dark {
            Rgba::WHITE.with_alpha(0x1A)
        } else {
            Rgba::WHITE.with_alpha(0xD9)
        },
        text,
        text_secondary: secondary,
        text_tertiary: tertiary,
        standard,
        accent: accent_colors(fill, off),
        subtle,
        danger,
        // A selected row is marked by a quiet fill and the indicator beside it, as a
        // navigation list's is.
        selected: state(
            ink.with_alpha(if dark { 0x0F } else { 0x09 }).over(layer),
            Rgba::TRANSPARENT,
            text,
        ),
        indicator: accent,
        popup_border: Rgba::BLACK
            .with_alpha(if dark { 0x33 } else { 0x0F })
            .over(surface),
        // The ring is the text's colour, which can be seen on any surface of the scheme.
        focus_ring: text,
        track: if dark {
            Rgba::rgb(0x9A, 0x9A, 0x9A)
        } else {
            Rgba::rgb(0x86, 0x86, 0x86)
        },
        switch_off: if dark {
            Rgba::rgb(0xCF, 0xCF, 0xCF)
        } else {
            Rgba::rgb(0x5C, 0x5C, 0x5C)
        },
        field: if dark {
            Rgba::BLACK.with_alpha(0x38)
        } else {
            Rgba::WHITE.with_alpha(0xB3)
        },
        field_hover: if dark {
            Rgba::BLACK.with_alpha(0x2A)
        } else {
            Rgba::WHITE.with_alpha(0xD0)
        },
        field_focused: if dark {
            Rgba::BLACK.with_alpha(0x50)
        } else {
            Rgba::WHITE.with_alpha(0xF2)
        },
        selection: fill.with_alpha(if dark { 0x8C } else { 0x59 }),
        selection_inactive: ink.with_alpha(if dark { 0x33 } else { 0x1F }),
        status_ready: ready,
        // In a session: blue, as Windows marks something in use; the accent is kept for
        // the one primary action, links, the selection and switches that are on.
        status_busy: if dark {
            Rgba::rgb(0x60, 0xCD, 0xFF)
        } else {
            Rgba::rgb(0x00, 0x5F, 0xB8)
        },
        status_attention: if dark {
            Rgba::rgb(0xFC, 0xE1, 0x00)
        } else {
            Rgba::rgb(0x9D, 0x5D, 0x00)
        },
        status_away: tertiary,
        live_text: ready,
        link: accent,
        bezel: text,
        picture: surface,
        field_border: Rgba::BLACK.with_alpha(if dark { 0x33 } else { 0x1A }),
        rule: text,
        status_failure: failure,
        failure,
        inverse: text,
        on_inverse: surface,
        on_inverse_muted: surface.mix(text, 0.4),
        live_on_inverse: ready,
        // Session chrome draws no placeholders: they take the tertiary text.
        placeholder: tertiary,
        placeholder_on_inverse: tertiary,
    }
}

/// Subtle, and red under the pointer and while pressed, with white words: Disconnect.
fn danger_colors(subtle: ButtonColors) -> ButtonColors {
    let red = Rgba::rgb(0xC4, 0x2B, 0x1C);
    let on_red = |fill: Rgba| state(fill, fill, Rgba::WHITE);
    ButtonColors {
        normal: subtle.normal,
        hover: on_red(red),
        pressed: on_red(red.mix(Rgba::BLACK, 0.18)),
        disabled: subtle.disabled,
    }
}

/// How far the accent darkens under the pointer, and while pressed, so the words on it keep
/// their contrast.
const ACCENT_HOVER_MIX: f32 = 0.08;
const ACCENT_PRESSED_MIX: f32 = 0.16;
/// How opaque the ground is over the Acrylic behind the title bar and its tabs: enough that
/// ink on it keeps 4.5 to 1 over any desktop.
const GLASS_GROUND_ALPHA: u8 = 0xB3;
/// A disabled control's words: muted this far toward the ground.
const DISABLED_MIX: f32 = 0.45;
/// How strongly ink tints the text a field has selected, with the keyboard and without. Out of
/// 255.
const SELECTION_ALPHA: u8 = 0x38;
const SELECTION_INACTIVE_ALPHA: u8 = 0x1F;

/// The Grid look in one appearance: every colour from `rdx_app::look`. A secondary control is
/// an ink outline on no fill, a row or a control under the pointer takes the hover tint and a
/// pressed or selected one the sunk tint; the accent fills only the primary button, the
/// selected tab's rule and a switch that is on.
fn grid_palette(c: &GridColors) -> Palette {
    let disabled_text = c.muted.mix(c.ground, DISABLED_MIX);
    let off = state(Rgba::TRANSPARENT, c.line_strong, disabled_text);
    let standard = ButtonColors {
        normal: state(Rgba::TRANSPARENT, c.ink, c.ink),
        hover: state(c.hover, c.ink, c.ink),
        pressed: state(c.sunk, c.ink, c.ink),
        disabled: off,
    };
    let on_accent = |fill: Rgba| state(fill, fill, c.on_accent);
    let accent = ButtonColors {
        normal: on_accent(c.accent),
        hover: on_accent(c.accent.mix(Rgba::BLACK, ACCENT_HOVER_MIX)),
        pressed: on_accent(c.accent.mix(Rgba::BLACK, ACCENT_PRESSED_MIX)),
        disabled: off,
    };
    let subtle = ButtonColors {
        normal: state(Rgba::TRANSPARENT, Rgba::TRANSPARENT, c.ink),
        hover: state(c.hover, Rgba::TRANSPARENT, c.ink),
        pressed: state(c.sunk, Rgba::TRANSPARENT, c.ink),
        disabled: state(Rgba::TRANSPARENT, Rgba::TRANSPARENT, disabled_text),
    };
    Palette {
        surface: c.ground,
        layer: c.ground,
        layer_glass: c.ground.with_alpha(GLASS_GROUND_ALPHA),
        layer_border: c.line,
        card: c.card,
        card_border: c.line,
        card_hover: c.hover,
        text: c.ink,
        text_secondary: c.ink2,
        text_tertiary: c.muted,
        standard,
        accent,
        subtle,
        danger: danger_colors(subtle),
        selected: state(c.sunk, Rgba::TRANSPARENT, c.ink),
        indicator: c.accent,
        popup_border: c.ink,
        focus_ring: c.ink,
        track: c.line_strong,
        switch_off: c.muted,
        field: c.card,
        field_hover: c.card,
        field_focused: c.card,
        selection: c.ink.with_alpha(SELECTION_ALPHA),
        selection_inactive: c.ink.with_alpha(SELECTION_INACTIVE_ALPHA),
        status_ready: c.live,
        status_busy: c.progress,
        status_attention: c.warning,
        status_away: c.idle,
        live_text: c.live_text,
        link: c.accent_text,
        bezel: c.line_strong,
        picture: c.sunk,
        field_border: c.line_strong,
        rule: c.ink,
        status_failure: c.failure,
        failure: c.failure,
        inverse: c.inverse,
        on_inverse: c.on_inverse,
        on_inverse_muted: c.on_inverse_muted,
        live_on_inverse: c.live_on_inverse,
        placeholder: c.skeleton,
        placeholder_on_inverse: c.skeleton_on_inverse,
    }
}

/// Only the system's own colours, in the pairs Windows gives for them. Hover and
/// selection use Highlight and HighlightText; disabled text is GrayText.
fn high_contrast_palette(c: &HighContrastColors) -> Palette {
    let plain = state(c.button_face, c.button_text, c.button_text);
    let hot = state(c.highlight, c.highlight_text, c.highlight_text);
    let off = state(c.button_face, c.gray_text, c.gray_text);
    let buttons = ButtonColors {
        normal: plain,
        hover: hot,
        pressed: hot,
        disabled: off,
    };
    let subtle = ButtonColors {
        normal: state(c.window, c.window, c.window_text),
        hover: hot,
        pressed: hot,
        disabled: state(c.window, c.window, c.gray_text),
    };
    Palette {
        surface: c.window,
        layer: c.window,
        layer_glass: c.window,
        layer_border: c.window_text,
        card: c.window,
        card_border: c.window_text,
        card_hover: c.window,
        text: c.window_text,
        text_secondary: c.window_text,
        text_tertiary: c.window_text,
        standard: buttons,
        accent: ButtonColors {
            normal: hot,
            hover: state(c.highlight_text, c.highlight, c.highlight),
            pressed: hot,
            disabled: off,
        },
        subtle,
        danger: subtle,
        selected: hot,
        indicator: c.highlight,
        popup_border: c.window_text,
        focus_ring: c.window_text,
        track: c.window_text,
        switch_off: c.window_text,
        field: c.window,
        field_hover: c.window,
        field_focused: c.window,
        selection: c.highlight,
        selection_inactive: c.highlight,
        status_ready: c.window_text,
        status_busy: c.window_text,
        status_attention: c.window_text,
        status_away: c.gray_text,
        live_text: c.window_text,
        link: c.window_text,
        bezel: c.window_text,
        picture: c.window,
        field_border: c.window_text,
        rule: c.window_text,
        status_failure: c.window_text,
        failure: c.window_text,
        inverse: c.window,
        on_inverse: c.window_text,
        on_inverse_muted: c.window_text,
        live_on_inverse: c.window_text,
        placeholder: c.gray_text,
        placeholder_on_inverse: c.gray_text,
    }
}
