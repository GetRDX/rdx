//! The parts of the session chrome as trees of the kit's controls: the pill and its anchor, a
//! popover, a state card, the toast and the statistics.
//!
//! Every function here lays a part out in DIPs from what the model says, measuring text with
//! the painter so that nothing is cut off, and adds its controls to the kit under a group of
//! its own. It records which control means what in a [`Targets`] table, so that the window
//! can turn a signal of the kit into a command without looking at labels.

use std::collections::HashMap;

use rdx_app_windows::kit::win::{Host, Painter};
use rdx_app_windows::kit::{
    Align, BadgeTone, ButtonSpec, Content, ControlId, DotSpec, KitError, MeterSpec, Metrics,
    PanelShape, PanelSpec, Rect, Rgba, Shape, SliderRange, SliderSpec, TextRole, TextSpec,
    ToggleRole, ToggleSpec, Tone, AMBER,
};
use rdx_viewer_core::facade::{pill_anchor_label, pill_left, CardAction, StatRow};
use windows::core::Result;

use crate::chrome::layout::{self, PillPanel, PopoverScroll, ToastMeasure, BUTTON_SIZE};
use crate::chrome::model::{
    CardContent, MenuRow, MenuSection, PillItem, PillKind, RowAction, RowStyle,
};
use crate::chrome::words;

/// What a control of the chrome means.
#[derive(Clone, Debug, PartialEq)]
pub enum Target {
    Pill(PillKind),
    /// The pill's anchor, which a screen reader or the keyboard can press.
    Anchor,
    /// A row of a popover: its id, what it does, and whether it closes the popover.
    Row(String, RowAction, bool),
    Card(CardAction),
    /// A paging button of a popover too tall for the view.
    Scroll(Scroll),
    ToastAction(usize),
    ToastClose,
    CopyDiagnostics,
}

pub type Targets = HashMap<ControlId, Target>;

/// What a part is laid out in.
#[derive(Clone, Copy)]
pub struct Env<'a> {
    pub painter: &'a Painter,
    pub metrics: Metrics,
    /// The view's size in DIPs.
    pub view: (f32, f32),
}

impl Env<'_> {
    /// How big `text` is in `role`, in DIPs; wrapped at `within` when it is given.
    fn measure(&self, role: TextRole, text: &str, within: Option<f32>) -> (f32, f32) {
        let style = role.style(&self.metrics);
        let (width, height) = self.painter.measure(text, &style, within).unwrap_or((
            text.chars().count() as f32 * style.size * 0.6,
            style.size * 1.4,
        ));
        (width.ceil(), height.ceil())
    }
}

/// A part: its group in the kit and the rectangle it stands in, without its shadow.
#[derive(Clone, Debug)]
pub struct Built {
    pub group: ControlId,
    pub rect: Rect,
}

fn kit_error(error: KitError) -> windows::core::Error {
    windows::core::Error::new(
        windows::Win32::Foundation::E_INVALIDARG,
        format!("{error:?}"),
    )
}

/// Runs `build` on the kit and turns its failure into an error of the system's kind.
fn on_kit<R>(
    host: &Host,
    build: impl FnOnce(&mut rdx_app_windows::kit::Kit) -> std::result::Result<R, KitError>,
) -> Result<R> {
    host.update(build).map_err(kit_error)
}

// The pill.

/// The pill built: where everything stands, and which control is which button.
#[derive(Clone, Debug)]
pub struct PillBuilt {
    pub part: Built,
    pub panel: PillPanel,
    pub buttons: Vec<(PillKind, ControlId, Rect)>,
}

fn pill_content(item: &PillItem) -> Content {
    match item.kind {
        PillKind::Path | PillKind::Agent => Content::Status {
            text: item.text.clone().unwrap_or_default(),
            dot: if item.is_amber { AMBER } else { Rgba::WHITE },
        },
        PillKind::Microphone => {
            if item.is_live {
                Content::IconBadge {
                    glyph: item.glyph,
                    badge: BadgeTone::Live,
                }
            } else if item.is_amber {
                Content::IconBadge {
                    glyph: item.glyph,
                    badge: BadgeTone::Warning,
                }
            } else {
                Content::Icon(item.glyph)
            }
        }
        // A button that has words shows them: the way out of one application's window.
        _ => item
            .text
            .clone()
            .map_or(Content::Icon(item.glyph), Content::Text),
    }
}

fn pill_widths(env: &Env<'_>, items: &[PillItem]) -> Vec<f32> {
    items
        .iter()
        .map(|item| match item.kind {
            PillKind::Path | PillKind::Agent => {
                let word = item.text.as_deref().unwrap_or_default();
                let text = if word.is_empty() {
                    0.0
                } else {
                    env.measure(TextRole::Body, word, None).0 + Metrics::STATUS_GAP
                };
                Metrics::GAP_INNER + Metrics::STATUS_DOT + text + Metrics::GAP_INNER
            }
            _ => item.text.as_deref().map_or(BUTTON_SIZE, |text| {
                (env.measure(TextRole::Body, text, None).0 + 2.0 * Metrics::GAP_INNER)
                    .max(BUTTON_SIZE)
            }),
        })
        .collect()
}

/// Where the pill hangs: from its anchor's bottom edge, centred on the anchor's place.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PillPlace {
    /// The anchor's place, as a fraction of the view's width.
    pub fraction: f64,
    pub anchor_bottom: f32,
}

pub fn build_pill(
    env: &Env<'_>,
    host: &Host,
    items: &[PillItem],
    hint: Option<&str>,
    place: PillPlace,
    targets: &mut Targets,
) -> Result<PillBuilt> {
    let widths = pill_widths(env, items);
    let (capsule_width, relative) = layout::pill_buttons(&widths);
    let hint_size = hint.map(|text| env.measure(TextRole::Secondary, text, None));
    let left = pill_left(
        f64::from(env.view.0),
        f64::from(capsule_width),
        place.fraction,
    ) as f32;
    let panel = layout::pill_panel(
        env.view.0,
        left,
        place.anchor_bottom,
        capsule_width,
        hint_size,
    );
    let capsule = panel.capsule;
    let absolute = |r: Rect| Rect::new(capsule.x + r.x, capsule.y + r.y, r.w, r.h);
    let buttons: Vec<(PillKind, Rect)> = items
        .iter()
        .zip(&relative)
        .map(|(item, rect)| (item.kind, absolute(*rect)))
        .collect();
    let (group, ids) = on_kit(host, |kit| {
        let group = kit.add_group(kit.root(), "Session controls", panel.whole)?;
        let capsule_group = kit.add_panel(
            group,
            PanelSpec {
                name: String::new(),
                bounds: capsule,
                shape: PanelShape::Pill,
                has_shadow: true,
            },
        )?;
        let mut ids = Vec::with_capacity(items.len());
        for (item, (_, rect)) in items.iter().zip(&buttons) {
            let mut spec = ButtonSpec::new(item.spoken.clone(), pill_content(item), *rect);
            spec.tone = if item.kind == PillKind::Disconnect {
                Tone::Danger
            } else {
                Tone::Subtle
            };
            spec.shape = Shape::Pill;
            ids.push(kit.add_button(capsule_group, spec)?);
        }
        if let (Some(text), Some(rect)) = (hint, panel.hint) {
            let backdrop = kit.add_panel(
                group,
                PanelSpec {
                    name: String::new(),
                    bounds: rect,
                    shape: PanelShape::Pill,
                    has_shadow: false,
                },
            )?;
            kit.add_text(
                backdrop,
                TextSpec {
                    text: text.to_owned(),
                    role: TextRole::Secondary,
                    align: Align::Center,
                    wrap: false,
                    bounds: rect,
                },
            )?;
        }
        Ok((group, ids))
    })?;
    for (item, id) in items.iter().zip(&ids) {
        targets.insert(*id, Target::Pill(item.kind));
    }
    Ok(PillBuilt {
        part: Built {
            group,
            rect: panel.whole,
        },
        panel,
        buttons: buttons
            .into_iter()
            .zip(ids)
            .map(|((kind, rect), id)| (kind, id, rect))
            .collect(),
    })
}

// The anchor.

/// The pill's anchor at `rect`: a chevron on a small capsule, which the window drags itself
/// and the kit only names and presses.
pub fn build_anchor(host: &Host, rect: Rect, targets: &mut Targets) -> Result<Built> {
    let (group, button) = on_kit(host, |kit| {
        let group = kit.add_panel(
            kit.root(),
            PanelSpec {
                name: String::new(),
                bounds: rect,
                shape: PanelShape::Pill,
                has_shadow: false,
            },
        )?;
        let mut spec = ButtonSpec::new(pill_anchor_label(), Content::Icon('\u{E70D}'), rect);
        spec.tone = Tone::Subtle;
        spec.shape = Shape::Pill;
        let button = kit.add_button(group, spec)?;
        Ok((group, button))
    })?;
    targets.insert(button, Target::Anchor);
    Ok(Built { group, rect })
}

/// Persistent active-microphone indicator dot beside the top-edge pill anchor.
/// Uses `BadgeTone::Live` (resolved strictly from `Theme::palette`, never a raw color) and
/// does not take focus or pointer hits.
pub fn build_mic_indicator(host: &Host, rect: Rect) -> Result<Built> {
    let group = on_kit(host, |kit| {
        let group = kit.add_group(kit.root(), words::MIC_LIVE, rect)?;
        kit.add_status_dot(
            group,
            DotSpec {
                name: words::MIC_LIVE.to_owned(),
                tone: BadgeTone::Live,
                bounds: rect,
            },
        )?;
        Ok(group)
    })?;
    Ok(Built { group, rect })
}

// A popover.

const POPOVER_PADDING: f32 = 12.0;
const POPOVER_MIN: f32 = 220.0;
const POPOVER_MAX: f32 = 320.0;
const ROW_GAP: f32 = 4.0;
const SECTION_GAP: f32 = 10.0;

/// The width a popover takes: its widest row and what its box or margin needs, within the
/// limits of the design.
fn popover_width(env: &Env<'_>, sections: &[MenuSection]) -> f32 {
    let widest = sections
        .iter()
        .flat_map(|section| &section.rows)
        .map(|row| {
            let extra = match row.style {
                RowStyle::Toggle(_) | RowStyle::Radio(_) => 36.0,
                RowStyle::Button => 2.0 * Metrics::GAP_GROUP,
                RowStyle::Slider(_) => POPOVER_MAX,
                RowStyle::Meter(_) => 140.0,
            };
            env.measure(TextRole::Body, &row.title, None).0 + extra
        })
        .fold(0.0_f32, f32::max);
    (widest + 2.0 * POPOVER_PADDING).clamp(POPOVER_MIN, POPOVER_MAX)
}

/// How tall a row stands: a slider has its title and value over it.
fn row_span(row: &MenuRow, row_height: f32) -> f32 {
    match row.style {
        RowStyle::Slider(_) => 2.0 * row_height,
        _ => row_height,
    }
}

/// Which way a popover that does not fit the view is scrolled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scroll {
    Up,
    Down,
}

/// One thing a popover shows, `y` from its top before it is scrolled.
#[derive(Clone, Copy)]
enum Placed<'a> {
    Heading(&'a str, f32, f32),
    Note(&'a str, f32, f32),
    Row(&'a MenuRow, f32, f32),
}

impl Placed<'_> {
    fn span(self) -> (f32, f32) {
        match self {
            Placed::Heading(_, y, h) | Placed::Note(_, y, h) | Placed::Row(_, y, h) => (y, h),
        }
    }

    fn shifted(self, scroll: f32) -> Self {
        match self {
            Placed::Heading(text, y, h) => Placed::Heading(text, y - scroll, h),
            Placed::Note(text, y, h) => Placed::Note(text, y - scroll, h),
            Placed::Row(row, y, h) => Placed::Row(row, y - scroll, h),
        }
    }
}

struct PopoverLayout<'a> {
    placed: Vec<Placed<'a>>,
    /// Where the paging buttons stand, if the popover scrolls.
    buttons_y: Option<f32>,
    height: f32,
    page: PopoverScroll,
}

/// Lays every row out, then keeps the panel inside `available`. A menu that is taller
/// scrolls from `scroll`, and the paging buttons stand at the bottom.
fn layout_popover<'a>(
    env: &Env<'_>,
    sections: &'a [MenuSection],
    inner: f32,
    scroll: f32,
    available: f32,
) -> PopoverLayout<'a> {
    let row_height = env.metrics.control_height();
    let all = place_rows(env, sections, inner);
    let spans: Vec<(f32, f32)> = all.iter().copied().map(Placed::span).collect();
    let page = layout::popover_scroll(
        &spans,
        POPOVER_PADDING,
        row_height,
        SECTION_GAP,
        available,
        scroll,
    );
    let placed = page
        .shown
        .iter()
        .map(|&index| all[index].shifted(page.scroll))
        .collect();
    PopoverLayout {
        buttons_y: page.buttons_y,
        height: page.height,
        placed,
        page,
    }
}

/// Every section's heading, note and rows, including note-only sections with no rows.
fn place_rows<'a>(env: &Env<'_>, sections: &'a [MenuSection], inner: f32) -> Vec<Placed<'a>> {
    let row_height = env.metrics.control_height();
    let mut placed = Vec::new();
    let mut y = POPOVER_PADDING;
    let mut has_emitted_section = false;
    for section in sections {
        let has_content =
            section.heading.is_some() || section.note.is_some() || !section.rows.is_empty();
        if !has_content {
            continue;
        }
        if has_emitted_section {
            y += SECTION_GAP;
        }
        if let Some(text) = section.heading.as_deref() {
            let h = env.measure(TextRole::Heading, text, Some(inner)).1;
            placed.push(Placed::Heading(text, y, h));
            y += h + ROW_GAP;
        }
        if let Some(text) = section.note.as_deref() {
            let h = env.measure(TextRole::Secondary, text, Some(inner)).1;
            placed.push(Placed::Note(text, y, h));
            y += h + ROW_GAP;
        }
        for row in &section.rows {
            let span = row_span(row, row_height);
            placed.push(Placed::Row(row, y, span));
            y += span + ROW_GAP;
        }
        has_emitted_section = true;
    }
    placed
}

/// A popover built: its part, the control of each row that has one, the text that says
/// where a slider stands, both by the row's id, and which rows stand.
pub struct PopoverBuilt {
    pub part: Built,
    pub rows: Vec<(String, ControlId)>,
    pub labels: Vec<(String, ControlId)>,
    pub page: PopoverScroll,
}

/// The controls one row made.
struct RowControls {
    control: Option<ControlId>,
    label: Option<ControlId>,
}

/// A popover hung under the button at `anchor`, below `pill`, at most as tall as the view
/// leaves room for. A taller one is scrolled by `scroll` and keeps buttons to page.
pub fn build_popover(
    env: &Env<'_>,
    host: &Host,
    sections: &[MenuSection],
    anchor: Rect,
    pill: Rect,
    scroll: f32,
    targets: &mut Targets,
) -> Result<PopoverBuilt> {
    let width = popover_width(env, sections);
    let inner = width - 2.0 * POPOVER_PADDING;
    let row_height = env.metrics.control_height();
    let available = (env.view.1 - layout::MARGIN - (pill.bottom() + layout::BUTTON_GAP)).max(0.0);
    let plan = layout_popover(env, sections, inner, scroll, available);
    let rect = layout::popover_frame(anchor, pill, env.view, (width, plan.height));
    let (group, added, scrolls) = on_kit(host, |kit| {
        let group = kit.add_panel(
            kit.root(),
            PanelSpec {
                name: "Options".to_owned(),
                bounds: rect,
                shape: PanelShape::Rounded(8),
                has_shadow: true,
            },
        )?;
        let x = rect.x + POPOVER_PADDING;
        let mut added: Vec<(RowControls, MenuRow)> = Vec::new();
        for item in &plan.placed {
            match item {
                Placed::Heading(text, y, h) | Placed::Note(text, y, h) => {
                    let role = if matches!(item, Placed::Heading(..)) {
                        TextRole::Heading
                    } else {
                        TextRole::Secondary
                    };
                    kit.add_text(
                        group,
                        TextSpec {
                            text: (*text).to_owned(),
                            role,
                            align: Align::Start,
                            wrap: true,
                            bounds: Rect::new(x, rect.y + y, inner, *h),
                        },
                    )?;
                }
                Placed::Row(row, y, span) => {
                    let bounds = Rect::new(x, rect.y + y, inner, *span);
                    let controls = add_row(kit, group, row, bounds)?;
                    added.push((controls, (*row).clone()));
                }
            }
        }
        let mut scrolls = Vec::new();
        if let Some(y) = plan.buttons_y {
            let half = (inner - Metrics::GAP_INNER) / 2.0;
            for (direction, glyph, name, is_enabled, left) in [
                (
                    Scroll::Up,
                    '\u{E70E}',
                    words::PREVIOUS_OPTIONS,
                    plan.page.page_delta(false).is_some(),
                    x,
                ),
                (
                    Scroll::Down,
                    '\u{E70D}',
                    words::MORE_OPTIONS,
                    plan.page.page_delta(true).is_some(),
                    x + half + Metrics::GAP_INNER,
                ),
            ] {
                let mut spec = ButtonSpec::new(
                    name,
                    Content::Icon(glyph),
                    Rect::new(left, rect.y + y, half, row_height),
                );
                spec.tone = Tone::Subtle;
                spec.enabled = is_enabled;
                scrolls.push((kit.add_button(group, spec)?, direction));
            }
        }
        Ok((group, added, scrolls))
    })?;
    let mut rows = Vec::with_capacity(added.len() + scrolls.len());
    let mut labels = Vec::new();
    for (controls, row) in added {
        if let Some(label) = controls.label {
            labels.push((row.id.clone(), label));
        }
        if let Some(id) = controls.control {
            rows.push((row.id.clone(), id));
            targets.insert(id, Target::Row(row.id, row.action, row.closes_popover));
        }
    }
    for (id, direction) in scrolls {
        rows.push((scroll_id(direction).to_owned(), id));
        targets.insert(id, Target::Scroll(direction));
    }
    Ok(PopoverBuilt {
        part: Built { group, rect },
        rows,
        labels,
        page: plan.page,
    })
}

/// The id the paging button of `direction` goes by among a popover's controls.
pub fn scroll_id(direction: Scroll) -> &'static str {
    match direction {
        Scroll::Up => "scroll-up",
        Scroll::Down => "scroll-down",
    }
}

fn add_row(
    kit: &mut rdx_app_windows::kit::Kit,
    group: ControlId,
    row: &MenuRow,
    bounds: Rect,
) -> std::result::Result<RowControls, KitError> {
    let only = |control| RowControls {
        control: Some(control),
        label: None,
    };
    match &row.style {
        RowStyle::Toggle(is_on) | RowStyle::Radio(is_on) => {
            let role = if matches!(row.style, RowStyle::Radio(_)) {
                ToggleRole::Radio
            } else {
                ToggleRole::CheckBox
            };
            let mut spec = ToggleSpec::new(
                row.title.clone(),
                Content::Text(row.title.clone()),
                role,
                bounds,
            );
            spec.on = *is_on;
            spec.enabled = row.is_enabled;
            kit.add_toggle(group, spec).map(only)
        }
        RowStyle::Button => {
            let mut spec =
                ButtonSpec::new(row.title.clone(), Content::Row(row.title.clone()), bounds);
            spec.tone = Tone::Subtle;
            spec.enabled = row.is_enabled;
            kit.add_button(group, spec).map(only)
        }
        RowStyle::Slider(slider) => {
            // The title and where the slider stands over it, which the sync keeps current.
            let line = bounds.h / 2.0;
            let half = bounds.w / 2.0;
            kit.add_text(
                group,
                TextSpec {
                    text: row.title.clone(),
                    role: TextRole::Body,
                    align: Align::Start,
                    wrap: false,
                    bounds: Rect::new(bounds.x, bounds.y, half, line),
                },
            )?;
            let label = kit.add_text(
                group,
                TextSpec {
                    text: slider.text.clone(),
                    role: TextRole::Secondary,
                    align: Align::End,
                    wrap: false,
                    bounds: Rect::new(bounds.x + half, bounds.y, bounds.w - half, line),
                },
            )?;
            let control = kit.add_slider(
                group,
                SliderSpec {
                    name: row.spoken.clone(),
                    range: SliderRange {
                        min: f64::from(slider.min),
                        max: f64::from(slider.max),
                        step: f64::from(slider.step),
                        large_step: f64::from(slider.large_step),
                    },
                    value: f64::from(slider.value),
                    bounds: Rect::new(bounds.x, bounds.y + line, bounds.w, line),
                    enabled: row.is_enabled,
                },
            )?;
            Ok(RowControls {
                control: Some(control),
                label: Some(label),
            })
        }
        RowStyle::Meter(percent) => {
            let label_w = (bounds.w * 0.34).min(84.0);
            let gap = Metrics::GAP_INNER;
            let label = kit.add_text(
                group,
                TextSpec {
                    text: row.title.clone(),
                    role: TextRole::Secondary,
                    align: Align::Start,
                    wrap: false,
                    bounds: Rect::new(bounds.x, bounds.y, label_w, bounds.h),
                },
            )?;
            let meter_x = bounds.x + label_w + gap;
            let meter_w = (bounds.w - label_w - gap).max(24.0);
            let control = kit.add_meter(
                group,
                MeterSpec {
                    name: row.spoken.clone(),
                    value: *percent,
                    max: 100,
                    bounds: Rect::new(meter_x, bounds.y, meter_w, bounds.h),
                    enabled: row.is_enabled,
                },
            )?;
            Ok(RowControls {
                control: Some(control),
                label: Some(label),
            })
        }
    }
}

// A state card.

const CARD_PADDING: f32 = 20.0;
const CARD_MAX_WIDTH: f32 = 420.0;
const CARD_GAP: f32 = 12.0;
const CARD_BUTTON_MIN: f32 = 80.0;

pub fn build_card(
    env: &Env<'_>,
    host: &Host,
    card: &CardContent,
    targets: &mut Targets,
) -> Result<Built> {
    let width = (env.view.0 - 2.0 * layout::MARGIN).clamp(200.0, CARD_MAX_WIDTH);
    let inner = width - 2.0 * CARD_PADDING;
    let title = card
        .title
        .as_deref()
        .map(|text| (text, env.measure(TextRole::Title, text, Some(inner)).1));
    let sentence = card
        .sentence
        .as_deref()
        .map(|text| (text, env.measure(TextRole::Body, text, Some(inner)).1));
    let button_height = env.metrics.control_height();
    let blocks: Vec<f32> = [
        title.map(|t| t.1),
        sentence.map(|s| s.1),
        (!card.buttons.is_empty()).then_some(button_height),
    ]
    .into_iter()
    .flatten()
    .collect();
    let gaps = blocks.len().saturating_sub(1) as f32 * CARD_GAP;
    let height = 2.0 * CARD_PADDING + blocks.iter().sum::<f32>() + gaps;
    let rect = layout::card_frame(env.view, (width, height));
    let widths: Vec<f32> = card
        .buttons
        .iter()
        .map(|b| {
            (env.measure(TextRole::Body, &b.title, None).0 + 2.0 * Metrics::GAP_GROUP)
                .max(CARD_BUTTON_MIN)
        })
        .collect();
    let row_width: f32 =
        widths.iter().sum::<f32>() + Metrics::GAP_INNER * widths.len().saturating_sub(1) as f32;
    let (group, ids) = on_kit(host, |kit| {
        let group = kit.add_panel(
            kit.root(),
            PanelSpec {
                name: "Session status".to_owned(),
                bounds: rect,
                shape: PanelShape::Rounded(12),
                has_shadow: true,
            },
        )?;
        let mut y = rect.y + CARD_PADDING;
        for (text, h, role) in [
            title.map(|(t, h)| (t, h, TextRole::Title)),
            sentence.map(|(t, h)| (t, h, TextRole::Body)),
        ]
        .into_iter()
        .flatten()
        {
            kit.add_text(
                group,
                TextSpec {
                    text: text.to_owned(),
                    role,
                    align: Align::Center,
                    wrap: true,
                    bounds: Rect::new(rect.x + CARD_PADDING, y, inner, h),
                },
            )?;
            y += h + CARD_GAP;
        }
        let mut ids = Vec::new();
        let mut x = rect.x + (width - row_width) / 2.0;
        for (button, w) in card.buttons.iter().zip(&widths) {
            let spec = ButtonSpec::new(
                button.title.clone(),
                Content::Text(button.title.clone()),
                Rect::new(x, y, *w, button_height),
            );
            ids.push((kit.add_button(group, spec)?, button.action));
            x += w + Metrics::GAP_INNER;
        }
        Ok((group, ids))
    })?;
    for (id, action) in ids {
        targets.insert(id, Target::Card(action));
    }
    Ok(Built { group, rect })
}

// The statistics.

const STATS_WIDTH: f32 = 230.0;
const STATS_PADDING: f32 = 10.0;
const STATS_ROW: f32 = 16.0;

pub fn stats_height(env: &Env<'_>, rows: usize) -> f32 {
    2.0 * STATS_PADDING + rows as f32 * STATS_ROW + 4.0 + env.metrics.control_height() - 4.0
}

/// How many rows the panel under `pill` can hold and still stand inside the view with its
/// button and a margin.
pub fn stats_capacity(env: &Env<'_>, pill: Rect) -> usize {
    let available = env.view.1 - layout::MARGIN - (pill.bottom() + layout::GAP);
    let fixed = stats_height(env, 0);
    ((available - fixed) / STATS_ROW).floor().max(0.0) as usize
}

pub fn build_stats(
    env: &Env<'_>,
    host: &Host,
    rows: &[StatRow],
    pill: Rect,
    is_copied: bool,
    targets: &mut Targets,
) -> Result<(Built, Vec<ControlId>, ControlId)> {
    let height = stats_height(env, rows.len());
    let rect = layout::stats_frame(env.view.0, pill, (STATS_WIDTH, height));
    let inner = STATS_WIDTH - 2.0 * STATS_PADDING;
    let copy_label = if is_copied {
        words::DIAGNOSTICS_COPIED
    } else {
        words::COPY_DIAGNOSTICS
    };
    let (group, values, copy) = on_kit(host, |kit| {
        let group = kit.add_panel(
            kit.root(),
            PanelSpec {
                name: "Statistics".to_owned(),
                bounds: rect,
                shape: PanelShape::Rounded(8),
                has_shadow: true,
            },
        )?;
        let mut y = rect.y + STATS_PADDING;
        let mut values = Vec::new();
        for row in rows {
            let x = rect.x + STATS_PADDING;
            kit.add_text(
                group,
                TextSpec {
                    text: row.label.clone(),
                    role: TextRole::Secondary,
                    align: Align::Start,
                    wrap: false,
                    bounds: Rect::new(x, y, inner / 2.0, STATS_ROW),
                },
            )?;
            values.push(kit.add_text(
                group,
                TextSpec {
                    text: row.value.clone(),
                    role: TextRole::Mono,
                    align: Align::End,
                    wrap: false,
                    bounds: Rect::new(x + inner / 2.0, y, inner / 2.0, STATS_ROW),
                },
            )?);
            y += STATS_ROW;
        }
        let mut spec = ButtonSpec::new(
            copy_label,
            Content::Row(copy_label.to_owned()),
            Rect::new(
                rect.x + STATS_PADDING,
                y + 4.0,
                inner,
                env.metrics.control_height() - 4.0,
            ),
        );
        spec.tone = Tone::Subtle;
        let copy = kit.add_button(group, spec)?;
        Ok((group, values, copy))
    })?;
    targets.insert(copy, Target::CopyDiagnostics);
    Ok((Built { group, rect }, values, copy))
}

// The toast.

/// What the toast says and offers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToastContent {
    pub id: u64,
    pub message: String,
    pub actions: Vec<String>,
}

pub fn build_toast(
    env: &Env<'_>,
    host: &Host,
    toast: &ToastContent,
    pill: Rect,
    targets: &mut Targets,
) -> Result<Built> {
    let (message_width, line_height) = env.measure(TextRole::Body, &toast.message, None);
    let action_widths: Vec<f32> = toast
        .actions
        .iter()
        .map(|a| env.measure(TextRole::Body, a, None).0 + 2.0 * Metrics::GAP_INNER)
        .collect();
    let wrapped_height = |width: f32| env.measure(TextRole::Body, &toast.message, Some(width)).1;
    let plan = layout::toast_plan(
        env.view.0,
        pill,
        &ToastMeasure {
            message_width,
            wrapped_height: &wrapped_height,
            line_height,
            action_widths: &action_widths,
        },
    );
    let rect = plan.frame;
    let (group, actions, close) = on_kit(host, |kit| {
        let group = kit.add_panel(
            kit.root(),
            PanelSpec {
                name: "Connection".to_owned(),
                bounds: rect,
                shape: if plan.is_pill {
                    PanelShape::Pill
                } else {
                    PanelShape::Rounded(12)
                },
                has_shadow: true,
            },
        )?;
        kit.add_text(
            group,
            TextSpec {
                text: "●".to_owned(),
                role: TextRole::Warning,
                align: Align::Center,
                wrap: false,
                bounds: plan.dot,
            },
        )?;
        kit.add_text(
            group,
            TextSpec {
                text: toast.message.clone(),
                role: TextRole::Body,
                align: Align::Start,
                wrap: !plan.is_pill,
                bounds: plan.message,
            },
        )?;
        let mut actions = Vec::new();
        for (title, bounds) in toast.actions.iter().zip(&plan.actions) {
            let mut spec = ButtonSpec::new(title.clone(), Content::Text(title.clone()), *bounds);
            spec.tone = Tone::Subtle;
            spec.shape = Shape::Pill;
            actions.push(kit.add_button(group, spec)?);
        }
        let mut close_spec = ButtonSpec::new(words::CLOSE, Content::Icon('\u{E711}'), plan.close);
        close_spec.tone = Tone::Subtle;
        close_spec.shape = Shape::Pill;
        let close = kit.add_button(group, close_spec)?;
        Ok((group, actions, close))
    })?;
    for (index, id) in actions.into_iter().enumerate() {
        targets.insert(id, Target::ToastAction(index));
    }
    targets.insert(close, Target::ToastClose);
    Ok(Built { group, rect })
}
