//! Executes the kit's drawing operations with Direct2D and DirectWrite. What to draw was
//! decided by the controls; this only turns DIPs into the same pixels hit-testing uses and
//! issues the calls.

use std::cell::RefCell;
use std::collections::HashMap;

use windows::core::{w, Result, BOOL, HSTRING};
use windows::Win32::Graphics::Direct2D::Common::{D2D1_COLOR_F, D2D1_GRADIENT_STOP, D2D_RECT_F};
use windows::Win32::Graphics::Direct2D::{
    ID2D1RenderTarget, D2D1_DRAW_TEXT_OPTIONS_CLIP, D2D1_EXTEND_MODE_CLAMP, D2D1_GAMMA_2_2,
    D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES, D2D1_ROUNDED_RECT,
};
use windows::Win32::Graphics::DirectWrite::{
    DWriteCreateFactory, IDWriteFactory, IDWriteTextFormat, IDWriteTextFormat3,
    DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_AXIS_TAG_WEIGHT, DWRITE_FONT_AXIS_VALUE,
    DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT_BOLD,
    DWRITE_FONT_WEIGHT_MEDIUM, DWRITE_FONT_WEIGHT_REGULAR, DWRITE_FONT_WEIGHT_SEMI_BOLD,
    DWRITE_MEASURING_MODE_NATURAL, DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
    DWRITE_PARAGRAPH_ALIGNMENT_NEAR, DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING,
    DWRITE_TEXT_ALIGNMENT_TRAILING, DWRITE_TEXT_METRICS, DWRITE_TRIMMING,
    DWRITE_TRIMMING_GRANULARITY_CHARACTER, DWRITE_WORD_WRAPPING_NO_WRAP, DWRITE_WORD_WRAPPING_WRAP,
};

use crate::kit::{Align, DrawOp, Face, PxRect, Rect, Rgba, Scale, TextStyle, Weight};

/// The system faces tried for each role, best first: the Grid look sets its words in the
/// system's own sans and monospace. Windows 11 has the first of each pair; an older Windows
/// draws the second.
const UI_FACES: [&str; 2] = ["Segoe UI Variable Text", "Segoe UI"];
const DISPLAY_FACES: [&str; 2] = ["Segoe UI Variable Display", "Segoe UI"];
const ICON_FACES: [&str; 2] = ["Segoe Fluent Icons", "Segoe MDL2 Assets"];
const MONO_FACES: [&str; 2] = ["Cascadia Mono", "Consolas"];

/// Face, weight, size in pixels, alignment, whether it wraps, and whether a line too long
/// ends in an ellipsis.
type FormatKey = (Face, Weight, u32, Align, bool, bool);

/// Draws operation lists. One per UI thread: it caches text formats.
pub struct Painter {
    factory: IDWriteFactory,
    /// The family each face is drawn in: text, icons, monospace and titles.
    families: [&'static str; 4],
    formats: RefCell<HashMap<FormatKey, IDWriteTextFormat>>,
}

fn color(c: Rgba) -> D2D1_COLOR_F {
    D2D1_COLOR_F {
        r: f32::from(c.r) / 255.0,
        g: f32::from(c.g) / 255.0,
        b: f32::from(c.b) / 255.0,
        a: f32::from(c.a) / 255.0,
    }
}

impl Painter {
    pub fn new() -> Result<Painter> {
        // SAFETY: creating the shared factory has no preconditions.
        let factory: IDWriteFactory = unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)? };
        let families = [
            installed_family(&factory, &UI_FACES)?,
            installed_family(&factory, &ICON_FACES)?,
            installed_family(&factory, &MONO_FACES)?,
            installed_family(&factory, &DISPLAY_FACES)?,
        ];
        Ok(Painter {
            factory,
            families,
            formats: RefCell::new(HashMap::new()),
        })
    }

    /// Issues the calls for `ops` on a target between its `BeginDraw` and `EndDraw`, which
    /// belong to the caller along with clearing the background.
    pub fn paint(&self, target: &ID2D1RenderTarget, scale: Scale, ops: &[DrawOp]) -> Result<()> {
        self.paint_at(target, scale, ops, (0, 0))
    }

    /// As [`Painter::paint`], on a target whose origin is `origin` pixels away from the
    /// window's: a surface that holds one part of the window. Every rectangle is moved by
    /// whole pixels after it is rounded, so the pixels are the ones hit-testing uses.
    pub fn paint_at(
        &self,
        target: &ID2D1RenderTarget,
        scale: Scale,
        ops: &[DrawOp],
        origin: (i32, i32),
    ) -> Result<()> {
        let px = |rect: Rect| shifted(scale.rect(rect), origin);
        // SAFETY: the colour is a live local.
        let brush = unsafe { target.CreateSolidColorBrush(&color(Rgba::BLACK), None)? };
        for op in ops {
            match op {
                DrawOp::Fill {
                    rect,
                    radius,
                    color: c,
                } => {
                    let shape = rounded(rect_f(px(*rect)), radius * scale.factor());
                    // SAFETY: the brush is ours and `shape` is a live local.
                    unsafe {
                        brush.SetColor(&color(*c));
                        target.FillRoundedRectangle(&shape, &brush);
                    }
                }
                DrawOp::Stroke {
                    rect,
                    radius,
                    width,
                    color: c,
                } => {
                    let (shape, stroke) = stroked(scale, origin, *rect, *radius, *width);
                    // SAFETY: the brush is ours and `shape` is a live local.
                    unsafe {
                        brush.SetColor(&color(*c));
                        target.DrawRoundedRectangle(&shape, &brush, stroke, None);
                    }
                }
                DrawOp::Gradient {
                    rect,
                    radius,
                    top,
                    bottom,
                } => {
                    let area = rect_f(px(*rect));
                    let shape = rounded(area, radius * scale.factor());
                    let stops = [
                        D2D1_GRADIENT_STOP {
                            position: 0.0,
                            color: color(*top),
                        },
                        D2D1_GRADIENT_STOP {
                            position: 1.0,
                            color: color(*bottom),
                        },
                    ];
                    // Top to bottom, down the rectangle's left edge.
                    let mut line = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES::default();
                    line.startPoint.X = area.left;
                    line.startPoint.Y = area.top;
                    line.endPoint.X = area.left;
                    line.endPoint.Y = area.bottom;
                    // SAFETY: the stops and the line are live locals; the brush is used
                    // here and released with it.
                    unsafe {
                        let collection = target.CreateGradientStopCollection(
                            &stops,
                            D2D1_GAMMA_2_2,
                            D2D1_EXTEND_MODE_CLAMP,
                        )?;
                        let gradient =
                            target.CreateLinearGradientBrush(&line, None, &collection)?;
                        target.FillRoundedRectangle(&shape, &gradient);
                    }
                }
                DrawOp::Text {
                    rect,
                    text,
                    style,
                    align,
                    color: c,
                }
                | DrawOp::Paragraph {
                    rect,
                    text,
                    style,
                    align,
                    color: c,
                } => {
                    let wraps = matches!(op, DrawOp::Paragraph { .. });
                    let format = self.format(scale, style, *align, wraps, true)?;
                    let mut layout = rect_f(px(*rect));
                    // A text is sized by its measure in DIPs, and rounding its edges to pixels
                    // can take up to a pixel off: that pixel is given back where it would
                    // trim a line that fits, at the end of a line that starts at its start and
                    // under a paragraph's last line.
                    if *align == Align::Start {
                        layout.right += 1.0;
                    }
                    if wraps {
                        layout.bottom += 1.0;
                    }
                    let wide: Vec<u16> = text.encode_utf16().collect();
                    // SAFETY: the brush and format are ours and `layout` is a live local.
                    unsafe {
                        brush.SetColor(&color(*c));
                        target.DrawText(
                            &wide,
                            &format,
                            &layout,
                            &brush,
                            D2D1_DRAW_TEXT_OPTIONS_CLIP,
                            DWRITE_MEASURING_MODE_NATURAL,
                        );
                    }
                }
            }
        }
        Ok(())
    }

    /// How big `text` is in `style`, in DIPs: its widest line and its height. With `within`
    /// it wraps at that width, and is as high as the lines it needs; without, it is one
    /// line. Used to size what is drawn before it is placed.
    pub fn measure(
        &self,
        text: &str,
        style: &TextStyle,
        within: Option<f32>,
    ) -> Result<(f32, f32)> {
        // Measured at 96 dpi, where a DIP is a pixel: the result is in DIPs whatever the
        // window's scale is.
        let wraps = within.is_some();
        let format = self.format(Scale::IDENTITY, style, Align::Start, wraps, true)?;
        let wide: Vec<u16> = text.encode_utf16().collect();
        let width = within.unwrap_or(f32::MAX / 4.0);
        // SAFETY: the format is ours; the layout is made and read here.
        let layout = unsafe {
            self.factory
                .CreateTextLayout(&wide, &format, width, f32::MAX / 4.0)?
        };
        let mut metrics = DWRITE_TEXT_METRICS::default();
        // SAFETY: `metrics` is a live local.
        unsafe { layout.GetMetrics(&mut metrics)? };
        Ok((metrics.widthIncludingTrailingWhitespace, metrics.height))
    }

    fn format(
        &self,
        scale: Scale,
        style: &TextStyle,
        align: Align,
        wraps: bool,
        trims: bool,
    ) -> Result<IDWriteTextFormat> {
        let size_px = style.size * scale.factor();
        let key = (
            style.face,
            style.weight,
            size_px.to_bits(),
            align,
            wraps,
            trims,
        );
        if let Some(found) = self.formats.borrow().get(&key) {
            return Ok(found.clone());
        }
        let family = match style.face {
            Face::Ui => self.families[0],
            Face::Icons => self.families[1],
            Face::Mono => self.families[2],
            Face::Display => self.families[3],
        };
        let weight = match style.weight {
            Weight::Regular => DWRITE_FONT_WEIGHT_REGULAR,
            Weight::Medium => DWRITE_FONT_WEIGHT_MEDIUM,
            Weight::SemiBold => DWRITE_FONT_WEIGHT_SEMI_BOLD,
            Weight::Bold => DWRITE_FONT_WEIGHT_BOLD,
        };
        // SAFETY: the family and locale are NUL-terminated wide strings that outlive the call;
        // no collection is given, so the system's is used.
        let format = unsafe {
            self.factory.CreateTextFormat(
                &HSTRING::from(family),
                None,
                weight,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                size_px,
                w!("en-us"),
            )?
        };
        configure(&self.factory, &format, align, wraps, trims)?;
        if style.face != Face::Icons {
            // A family with no weight axis (Segoe UI, Consolas) may refuse it, and then keeps
            // the nearest named weight the format was made with: only this step falls short,
            // never the format.
            set_weight_axis(&format, style.weight).unwrap_or_default();
        }
        self.formats.borrow_mut().insert(key, format.clone());
        Ok(format)
    }
}

/// Sets a variable face's weight axis to `weight` exactly: Segoe UI Variable carries 500 on its
/// axis but no named face of it, so asked by name alone a row's name would be drawn semi-bold.
/// A Windows whose DirectWrite cannot set an axis (older than Windows 10 1809) draws the
/// nearest named weight.
fn set_weight_axis(format: &IDWriteTextFormat, weight: Weight) -> Result<()> {
    let Ok(axes) = windows::core::Interface::cast::<IDWriteTextFormat3>(format) else {
        return Ok(());
    };
    let value = match weight {
        Weight::Regular => 400.0,
        Weight::Medium => 500.0,
        Weight::SemiBold => 600.0,
        Weight::Bold => 700.0,
    };
    // SAFETY: the format is ours and the value a live local.
    unsafe {
        axes.SetFontAxisValues(&[DWRITE_FONT_AXIS_VALUE {
            axisTag: DWRITE_FONT_AXIS_TAG_WEIGHT,
            value,
        }])
    }
}

/// The first of `candidates` the system has, or the last.
fn installed_family(factory: &IDWriteFactory, candidates: &[&'static str]) -> Result<&'static str> {
    let mut collection = None;
    // SAFETY: `collection` is a live out parameter.
    unsafe { factory.GetSystemFontCollection(&mut collection, false)? };
    let Some(collection) = collection else {
        return Ok(candidates[candidates.len() - 1]);
    };
    for family in candidates {
        let (mut index, mut exists) = (0u32, BOOL(0));
        // SAFETY: the name is a NUL-terminated wide string and both outs are live locals.
        unsafe { collection.FindFamilyName(&HSTRING::from(*family), &mut index, &mut exists)? };
        if exists.as_bool() {
            return Ok(family);
        }
    }
    Ok(candidates[candidates.len() - 1])
}

fn configure(
    factory: &IDWriteFactory,
    format: &IDWriteTextFormat,
    align: Align,
    wraps: bool,
    trims: bool,
) -> Result<()> {
    let alignment = match align {
        Align::Start => DWRITE_TEXT_ALIGNMENT_LEADING,
        Align::Center => DWRITE_TEXT_ALIGNMENT_CENTER,
        Align::End => DWRITE_TEXT_ALIGNMENT_TRAILING,
    };
    let trimming = DWRITE_TRIMMING {
        granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
        ..DWRITE_TRIMMING::default()
    };
    // SAFETY: the format is ours; the trimming sign is created for it and kept by it.
    unsafe {
        format.SetTextAlignment(alignment)?;
        format.SetParagraphAlignment(if wraps {
            DWRITE_PARAGRAPH_ALIGNMENT_NEAR
        } else {
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER
        })?;
        format.SetWordWrapping(if wraps {
            DWRITE_WORD_WRAPPING_WRAP
        } else {
            DWRITE_WORD_WRAPPING_NO_WRAP
        })?;
        if trims {
            let sign = factory.CreateEllipsisTrimmingSign(format)?;
            format.SetTrimming(&trimming, &sign)?;
        }
    }
    Ok(())
}

/// A rectangle moved so that `origin`, a point of the window, becomes the target's corner.
fn shifted(r: PxRect, origin: (i32, i32)) -> PxRect {
    PxRect {
        left: r.left - origin.0,
        top: r.top - origin.1,
        right: r.right - origin.0,
        bottom: r.bottom - origin.1,
    }
}

fn rect_f(r: PxRect) -> D2D_RECT_F {
    D2D_RECT_F {
        left: r.left as f32,
        top: r.top as f32,
        right: r.right as f32,
        bottom: r.bottom as f32,
    }
}

fn rounded(rect: D2D_RECT_F, radius_px: f32) -> D2D1_ROUNDED_RECT {
    D2D1_ROUNDED_RECT {
        rect,
        radiusX: radius_px,
        radiusY: radius_px,
    }
}

/// A stroke is drawn on its centre line: the outer edge is snapped to pixels like any
/// rectangle, and the line then sits half its width inside it.
fn stroked(
    scale: Scale,
    origin: (i32, i32),
    rect: Rect,
    radius: f32,
    width: f32,
) -> (D2D1_ROUNDED_RECT, f32) {
    let outer = Rect::new(
        rect.x - width / 2.0,
        rect.y - width / 2.0,
        rect.w + width,
        rect.h + width,
    );
    let outer = shifted(scale.rect(outer), origin);
    let stroke_px = (width * scale.factor()).round().max(1.0);
    let half = stroke_px / 2.0;
    let centre = D2D_RECT_F {
        left: outer.left as f32 + half,
        top: outer.top as f32 + half,
        right: outer.right as f32 - half,
        bottom: outer.bottom as f32 - half,
    };
    (rounded(centre, radius * scale.factor()), stroke_px)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn style(face: Face, weight: Weight) -> TextStyle {
        TextStyle {
            size: 16.0,
            face,
            weight,
        }
    }

    fn family_of(format: &IDWriteTextFormat) -> String {
        // SAFETY: the buffer is as long as the name and its terminator, as asked.
        unsafe {
            let length = format.GetFontFamilyNameLength() as usize;
            let mut buffer = vec![0u16; length + 1];
            format
                .GetFontFamilyName(&mut buffer)
                .expect("the family name");
            String::from_utf16_lossy(&buffer[..length])
        }
    }

    /// Whether the format draws from the system's own fonts: a format made with no collection
    /// of its own is given the system's.
    fn is_system(painter: &Painter, format: &IDWriteTextFormat) -> bool {
        let mut system = None;
        // SAFETY: `system` is a live out parameter.
        unsafe { painter.factory.GetSystemFontCollection(&mut system, false) }
            .expect("the system's fonts");
        // SAFETY: a plain getter of the format's own collection.
        let used = unsafe { format.GetFontCollection() }.expect("the format's collection");
        Some(used) == system
    }

    fn format_of(painter: &Painter, face: Face) -> IDWriteTextFormat {
        painter
            .format(
                Scale::IDENTITY,
                &style(face, Weight::Regular),
                Align::Start,
                false,
                true,
            )
            .expect("a text format")
    }

    /// The Grid look sets its words in the system's own faces: Segoe UI Variable for text and
    /// titles, Cascadia Mono for status words and codes, each with its fallback, and nothing
    /// the app carries itself.
    #[test]
    fn every_face_is_the_systems_own() {
        let painter = Painter::new().expect("a painter");
        for (face, faces) in [
            (Face::Ui, &UI_FACES[..]),
            (Face::Display, &DISPLAY_FACES[..]),
            (Face::Mono, &MONO_FACES[..]),
            (Face::Icons, &ICON_FACES[..]),
        ] {
            let format = format_of(&painter, face);
            let family = family_of(&format);
            assert!(faces.contains(&family.as_str()), "{face:?}: {family}");
            assert!(is_system(&painter, &format), "{face:?} is the system's");
        }
    }

    /// A row's name is set at 500 and a figure at 700: each weight is a face of its own, wider
    /// than the one below it.
    #[test]
    fn heavier_weights_are_drawn_wider() {
        let painter = Painter::new().expect("a painter");
        // 500 is a weight of its own only in the variable face; with the fallback it is drawn
        // as the nearest named weight.
        let is_variable = painter.families[0] == UI_FACES[0];
        let text = "Connect to this computer";
        let width = |weight| {
            painter
                .measure(text, &style(Face::Ui, weight), None)
                .expect("a width")
                .0
        };
        let widths = [
            width(Weight::Regular),
            width(Weight::Medium),
            width(Weight::SemiBold),
            width(Weight::Bold),
        ];
        let [regular, medium, semibold, bold] = widths;
        assert!(regular < semibold && semibold < bold, "{widths:?}");
        if is_variable {
            assert!(regular < medium && medium < semibold, "{widths:?}");
        } else {
            assert!(regular <= medium && medium <= semibold, "{widths:?}");
        }
    }
}
