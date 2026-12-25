//! What the facade's threads and the session's share of the application's window: the newest
//! state the host sent of it and the size the shell asked for, and how a state reads in the
//! facade's words.

use crate::facade::{AppWindow, AppWindowEnd, AppWindowError, AppWindowPhase};
use rdx_input::app_window::{
    encode_size, EndReason, Icon, Phase, Size, SizeRequests, State, MAX_ICON_PIXELS,
};
use std::time::Duration;

/// What decoding one icon may allocate: its pixels are at most 256 by 256 of four bytes, and
/// the decoder's own buffers are a few rows beside them.
const ICON_DECODE_BYTES: usize = 1024 * 1024;

/// The application's window as the session knows it.
#[derive(Default)]
pub(crate) struct AppWindowCell {
    /// The application the session was started for (`StartOptions::app`).
    pub app: Option<String>,
    /// The application's icon as a PNG the core wrote, once the host sent one it could read.
    pub icon: Option<Vec<u8>>,
    /// The newest state the host sent, in the facade's words.
    pub window: Option<AppWindow>,
    /// The sizes the shell asked for, until they go.
    pub sizes: SizeRequests,
}

impl AppWindowCell {
    /// The shell asks for `size` at `now`.
    pub(crate) fn ask(&mut self, size: Size, now: Duration) -> Result<(), AppWindowError> {
        if self.app.is_none() {
            return Err(AppWindowError::NotStreaming);
        }
        encode_size(size).map_err(|_| AppWindowError::InvalidSize)?;
        self.sizes.offer(size, now);
        Ok(())
    }
}

fn end_of(reason: EndReason) -> AppWindowEnd {
    match reason {
        EndReason::WindowClosed => AppWindowEnd::WindowClosed,
        EndReason::AppQuit => AppWindowEnd::AppQuit,
        EndReason::OpenFailed => AppWindowEnd::OpenFailed,
        EndReason::NoWindow => AppWindowEnd::NoWindow,
        EndReason::CaptureFailed => AppWindowEnd::CaptureFailed,
        EndReason::Other(_) => AppWindowEnd::Other,
    }
}

/// A state the host sent, as the facade gives it.
pub(crate) fn window_of(state: State) -> AppWindow {
    let phase = match state.phase {
        Phase::Opening => AppWindowPhase::Opening,
        Phase::Shown => AppWindowPhase::Shown,
        Phase::Ended(reason) => AppWindowPhase::Ended {
            reason: end_of(reason),
        },
    };
    AppWindow {
        phase,
        width_pt: state.width_pt,
        height_pt: state.height_pt,
        scale_percent: state.scale_percent,
        title_bar_pt: state.title_bar_pt,
        title: shown_title(&state.title),
    }
}

/// A title as the shell may show it: without what draws nothing or reorders the text around
/// it, the set a computer's name may never hold, so that a window cannot pass itself off as
/// another or look untitled. The host's title is the person's, so nothing else is changed.
fn shown_title(title: &str) -> String {
    title
        .chars()
        .filter(|&c| !rdx_session::peer_name::is_hidden(c))
        .collect()
}

/// What the person is told of a window's session that ended for `reason`.
pub(crate) fn told(reason: AppWindowEnd) -> &'static str {
    use rdx_words::stream;
    match reason {
        AppWindowEnd::WindowClosed => stream::WINDOW_CLOSED,
        AppWindowEnd::AppQuit => stream::APP_QUIT,
        AppWindowEnd::OpenFailed => stream::OPEN_FAILED,
        AppWindowEnd::NoWindow => stream::NO_WINDOW,
        AppWindowEnd::CaptureFailed => stream::CAPTURE_FAILED,
        AppWindowEnd::Other => stream::WINDOW_ENDED,
    }
}

/// A fixed word for `reason`, for the log.
pub(crate) fn word(reason: AppWindowEnd) -> &'static str {
    match reason {
        AppWindowEnd::WindowClosed => "window_closed",
        AppWindowEnd::AppQuit => "app_quit",
        AppWindowEnd::OpenFailed => "open_failed",
        AppWindowEnd::NoWindow => "no_window",
        AppWindowEnd::CaptureFailed => "capture_failed",
        AppWindowEnd::Other => "other",
    }
}

/// The icon's picture as a PNG this core wrote, of the pixels it read of the host's: None
/// unless the host's is a PNG of exactly `edge_px` pixels square that decodes within a bound.
pub(crate) fn icon_png(icon: &Icon) -> Option<Vec<u8>> {
    let edge = u32::from(icon.edge_px);
    let rgba = icon_rgba(&icon.png, edge)?;
    let mut png = Vec::new();
    let mut encoder = png::Encoder::new(&mut png, edge, edge);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().ok()?;
    writer.write_image_data(&rgba).ok()?;
    writer.finish().ok()?;
    Some(png)
}

/// The pixels of a PNG of `edge` pixels square as eight-bit RGBA rows; None for any other
/// picture, and for one that does not decode within [`ICON_DECODE_BYTES`].
fn icon_rgba(png: &[u8], edge: u32) -> Option<Vec<u8>> {
    if !(1..=u32::from(MAX_ICON_PIXELS)).contains(&edge) {
        return None;
    }
    let limits = png::Limits {
        bytes: ICON_DECODE_BYTES,
    };
    let mut decoder = png::Decoder::new_with_limits(std::io::Cursor::new(png), limits);
    // Eight bits a sample, a palette looked up, and an alpha channel whatever the file has.
    decoder.set_transformations(
        png::Transformations::normalize_to_color8() | png::Transformations::ALPHA,
    );
    let mut reader = decoder.read_info().ok()?;
    // Before anything is allocated for the pixels: the size is the one the host said.
    if reader.info().size() != (edge, edge) {
        return None;
    }
    let mut pixels = vec![0; reader.output_buffer_size()?];
    let frame = reader.next_frame(&mut pixels).ok()?;
    if (frame.width, frame.height) != (edge, edge) || frame.bit_depth != png::BitDepth::Eight {
        return None;
    }
    pixels.truncate(frame.buffer_size());
    let rgba: Vec<u8> = match frame.color_type {
        png::ColorType::Rgba => pixels,
        png::ColorType::GrayscaleAlpha => pixels
            .as_chunks::<2>()
            .0
            .iter()
            .flat_map(|&[grey, alpha]| [grey, grey, grey, alpha])
            .collect(),
        _ => return None,
    };
    let expected = usize::try_from(edge * edge * 4).ok()?;
    (rgba.len() == expected).then_some(rgba)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png_of(width: u32, height: u32, color: png::ColorType, depth: png::BitDepth) -> Vec<u8> {
        let samples = match color {
            png::ColorType::Rgba => 4,
            png::ColorType::Rgb => 3,
            png::ColorType::GrayscaleAlpha => 2,
            _ => 1,
        };
        let bytes = if depth == png::BitDepth::Sixteen {
            2
        } else {
            1
        };
        let length = (width * height) as usize * samples * bytes;
        let pixels: Vec<u8> = (0..length).map(|at| (at * 7) as u8).collect();
        let mut png = Vec::new();
        let mut encoder = png::Encoder::new(&mut png, width, height);
        encoder.set_color(color);
        encoder.set_depth(depth);
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(&pixels).unwrap();
        writer.finish().unwrap();
        png
    }

    fn rgba_of(png: &[u8]) -> (png::OutputInfo, Vec<u8>) {
        let mut reader = png::Decoder::new(std::io::Cursor::new(png))
            .read_info()
            .unwrap();
        let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut pixels).unwrap();
        pixels.truncate(info.buffer_size());
        (info, pixels)
    }

    /// A title from the host reaches the shell without what draws nothing or reorders the text
    /// around it (the set a computer's name may never hold), so a window cannot pass itself off
    /// as another or look untitled; every other character, any script's, stays as it was sent.
    #[test]
    fn a_window_title_is_given_without_what_draws_nothing_or_reorders_it() {
        let state = |title: &str| State {
            phase: Phase::Shown,
            width_pt: 800,
            height_pt: 600,
            scale_percent: 200,
            title_bar_pt: 28,
            title: title.to_owned(),
        };
        for (sent, given) in [
            ("Invoice \u{202e}fdp.exe", "Invoice fdp.exe"),
            ("\u{200b}\u{2066}Notes\u{2069}\u{feff}", "Notes"),
            ("line\none\u{7}", "lineone"),
            ("tag\u{e0041}\u{e007f}", "tag"),
            ("\u{2800}\u{3164}", ""),
            (
                "Büro – 日本 \u{2600}\u{fe0f} שלום",
                "Büro – 日本 \u{2600}\u{fe0f} שלום",
            ),
        ] {
            assert_eq!(window_of(state(sent)).title, given, "{sent:?}");
        }
    }

    /// What the shell is given is always eight-bit RGBA of the edge the host said, whatever
    /// kind of PNG the host sent; grey becomes its three equal channels.
    #[test]
    fn an_icon_is_given_as_eight_bit_rgba_of_its_edge() {
        use png::{BitDepth, ColorType};
        for (color, depth) in [
            (ColorType::Rgba, BitDepth::Eight),
            (ColorType::Rgb, BitDepth::Eight),
            (ColorType::Rgba, BitDepth::Sixteen),
            (ColorType::GrayscaleAlpha, BitDepth::Eight),
        ] {
            let png = png_of(32, 32, color, depth);
            let given = icon_png(&Icon { png, edge_px: 32 }).expect("read");
            let (info, pixels) = rgba_of(&given);
            let case = format!("{color:?} {depth:?}");
            assert_eq!((info.width, info.height), (32, 32), "{case}");
            assert_eq!(
                (info.color_type, info.bit_depth),
                (ColorType::Rgba, BitDepth::Eight),
                "{case}"
            );
            assert_eq!(pixels.len(), 32 * 32 * 4, "{case}");
        }
        let rgba = png_of(16, 16, ColorType::Rgba, BitDepth::Eight);
        let given = icon_png(&Icon {
            png: rgba.clone(),
            edge_px: 16,
        })
        .unwrap();
        assert_eq!(rgba_of(&given).1, rgba_of(&rgba).1, "the same pixels");
    }

    /// A picture that is not square, not of the edge the host said, larger than 256 pixels or
    /// not a PNG that decodes is given to no shell.
    #[test]
    fn an_icon_that_is_not_a_square_png_of_its_edge_is_refused() {
        use png::{BitDepth, ColorType};
        let square = png_of(64, 64, ColorType::Rgba, BitDepth::Eight);
        let mut cut = square.clone();
        cut.truncate(square.len() - 20);
        let mut not_png = square.clone();
        not_png[0] = 0;
        let cases = [
            (png_of(64, 32, ColorType::Rgba, BitDepth::Eight), 64),
            (square.clone(), 32),
            (png_of(257, 257, ColorType::Rgba, BitDepth::Eight), 257),
            (cut, 64),
            (not_png, 64),
        ];
        for (png, edge_px) in cases {
            assert_eq!(icon_png(&Icon { png, edge_px }), None, "{edge_px}");
        }
    }
}
