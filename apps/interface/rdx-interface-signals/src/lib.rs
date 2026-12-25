//! The platform signals GPUI 0.3.11 does not report, read natively per OS: increased contrast,
//! forced colours and the system colours that go with them, the accent colour, reduced motion,
//! reduced transparency and the text size. On macOS it also reads the appearance itself,
//! because GPUI maps an appearance name it does not know to Light. It decides nothing: the
//! resolver in `rdx-app` decides colours from a [`Reading`]. Nothing here changes a setting.
//!
//! What each OS reads, and the evidence from phase 0 (P0.3):
//!
//! - macOS: NSWorkspace's accessibility display options, the application's effective
//!   appearance and the control accent colour. The change watch fired within 0.2-0.4 s of each
//!   Increase Contrast flip. Under Increase Contrast the appearance name stayed Aqua or
//!   DarkAqua on macOS 27.0.1. A running process's accent read did not track an Increase
//!   Contrast flip, so treat `accent` as stale across one.
//! - Windows: `SPI_GETHIGHCONTRAST` and `GetSysColor` for forced colours, WinRT `UISettings`
//!   for the text scale, transparency and accent. Values have been read on a Windows machine
//!   (the 2026-11-13 run read forced colours and text size at launch). The watch's sources are
//!   the four `UISettings` events (colour values, text size, transparency effects,
//!   animations), each started on its own; `AccessibilitySettings` cannot be subscribed to in
//!   a desktop app. On the PC (2026-11-13, console session), `ColorValuesChanged` fired within
//!   0.1 s of a contrast theme being turned on and again of it being turned off. A live
//!   text-size change has not been seen: writing `TextScaleFactor` to the registry, as a
//!   script can, does not raise `TextScaleFactorChanged`.
//! - Linux: the XDG settings portal through ashpd, with GNOME's own keys as the fallback. Read
//!   hands-on against the gtk portal backend, whose watch fired on a live text-size change. A
//!   missing bus or portal gives `None` within a second. The GNOME backend (which serves
//!   `accent-color` and `reduced-motion`) was not tried.
//!
//! A field is `None` when the OS has no such setting or the read failed or timed out; it is
//! never a guessed default.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "windows")]
mod windows;

#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(target_os = "macos")]
use macos as platform;
#[cfg(target_os = "windows")]
use windows as platform;

/// The six system colours a forced-colours (Windows contrast theme) mapping draws with, each
/// `0xRRGGBB`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SystemColours {
    pub window: u32,
    pub window_text: u32,
    pub hot_light: u32,
    pub gray_text: u32,
    pub highlight: u32,
    pub highlight_text: u32,
}

/// What the system says. `None` means not read on this OS, or the read failed: never a
/// guessed default.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Reading {
    pub dark: Option<bool>,
    pub appearance_name: Option<String>,
    pub increased_contrast: Option<bool>,
    pub forced_colours: Option<bool>,
    pub system_colours: Option<SystemColours>,
    /// `0xRRGGBB`.
    pub accent: Option<u32>,
    pub reduce_motion: Option<bool>,
    pub reduce_transparency: Option<bool>,
    pub text_scale: Option<f32>,
}

/// Reads every signal this OS has.
///
/// - macOS: call it on the main thread, inside the running app: the appearance and the accent
///   are read only on the main thread (`None` off it), and the appearance only once the app has
///   made its NSApplication (`None` before), since reading it earlier would make a plain one
///   and GPUI's own application class would then fail.
/// - Linux: it asks the settings portal over D-Bus and can take up to about a second, with
///   `None` for what did not answer. Call it off the UI thread.
/// - Windows: call it off the UI thread too; nothing in it needs that thread.
pub fn read() -> Reading {
    #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
    return platform::read();
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    Reading::default()
}

/// Watches the signals [`read`] reads and calls `on_change` when one may have changed; the
/// call means only "read again". It may run on any thread and must not block. Dropping the
/// `Watch` stops watching; `on_change` may still run once after the drop (a notification
/// already queued on the macOS main queue, a WinRT call already under way), which is safe.
///
/// Start it where [`read`] is called: on macOS on the main thread; on Linux off the UI thread,
/// since the start waits up to a second for the portal's first answer. A `Watch` stays on the
/// thread that made it: it is neither `Send` nor `Sync` on any OS.
///
/// Light and dark are not watched here: the app takes those from GPUI's
/// `observe_window_appearance` (on macOS the appearance name and `dark` are re-read on that
/// event too).
pub struct Watch {
    #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
    _inner: platform::Watch,
    /// Neither `Send` nor `Sync` on every OS, as on macOS and Windows already, so code that
    /// moves a watch to another thread compiles nowhere.
    _not_send: std::marker::PhantomData<*const ()>,
}

impl Watch {
    /// The sources of change this watch could not follow, each named in its error; the others
    /// are followed. Always empty on macOS and Linux, whose watches start whole or not at all.
    pub fn not_followed(&self) -> &[std::io::Error] {
        #[cfg(target_os = "windows")]
        return self._inner.not_followed();
        #[cfg(not(target_os = "windows"))]
        &[]
    }
}

/// Starts a [`Watch`]. It fails when nothing at all could be followed, and an OS this crate
/// does not read refuses with `Unsupported`. A start that followed only some sources succeeds,
/// and [`Watch::not_followed`] lists the rest.
pub fn watch(on_change: impl Fn() + Send + Sync + 'static) -> std::io::Result<Watch> {
    #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
    return platform::watch(std::sync::Arc::new(on_change)).map(|inner| Watch {
        _inner: inner,
        _not_send: std::marker::PhantomData,
    });
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        drop(on_change);
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "no platform signals are read on this OS",
        ))
    }
}

const NOT_READ: &str = "not read on this OS";

/// One line naming every field; a field that was not read says "not read on this OS".
pub fn describe(reading: &Reading) -> String {
    let flag = |value: Option<bool>| match value {
        Some(true) => "on".to_owned(),
        Some(false) => "off".to_owned(),
        None => NOT_READ.to_owned(),
    };
    let colour = |value: Option<u32>| value.map_or(NOT_READ.to_owned(), |c| format!("#{c:06X}"));
    let colours = reading.system_colours.map_or(NOT_READ.to_owned(), |c| {
        format!(
            "[window #{:06X} window_text #{:06X} hot_light #{:06X} gray_text #{:06X} highlight #{:06X} highlight_text #{:06X}]",
            c.window, c.window_text, c.hot_light, c.gray_text, c.highlight, c.highlight_text
        )
    });
    format!(
        "dark={} appearance_name={} increased_contrast={} forced_colours={} system_colours={} accent={} reduce_motion={} reduce_transparency={} text_scale={}",
        flag(reading.dark),
        reading.appearance_name.as_deref().unwrap_or(NOT_READ),
        flag(reading.increased_contrast),
        flag(reading.forced_colours),
        colours,
        colour(reading.accent),
        flag(reading.reduce_motion),
        flag(reading.reduce_transparency),
        reading
            .text_scale
            .map_or(NOT_READ.to_owned(), |s| format!("{s:.2}")),
    )
}

// The pure conversions below are compiled on every OS, so `cargo test` on any machine covers
// them, though each is used only by the readers of some OSes.

/// A Win32 `COLORREF` (`0x00BBGGRR`) as `0xRRGGBB`.
#[cfg_attr(
    all(not(test), not(target_os = "windows")),
    expect(
        dead_code,
        reason = "used by the Windows reader; compiled everywhere for its tests"
    )
)]
fn rgb_from_colorref(colorref: u32) -> u32 {
    let [red, green, blue, _] = colorref.to_le_bytes();
    u32::from_be_bytes([0, red, green, blue])
}

/// Three channels in [0, 1] as `0xRRGGBB`, each rounded to the nearest of 256 steps. A
/// channel outside [0, 1] (or not a number) means the colour is unset: `None`. The settings
/// portal sends an out-of-range triple for "no accent".
#[cfg_attr(
    all(not(test), target_os = "windows"),
    expect(
        dead_code,
        reason = "used by the macOS and Linux readers; compiled everywhere for its tests"
    )
)]
fn rgb_from_unit(red: f64, green: f64, blue: f64) -> Option<u32> {
    let byte = |channel: f64| {
        // `contains` is false for NaN too.
        (0.0..=1.0)
            .contains(&channel)
            .then(|| (channel * 255.0).round() as u8)
    };
    Some(u32::from_be_bytes([
        0,
        byte(red)?,
        byte(green)?,
        byte(blue)?,
    ]))
}

/// The smallest and largest text scale either OS documents: GNOME's `text-scaling-factor`
/// runs 0.5 to 3, Windows' `TextScaleFactor` 1 to 2.25.
const TEXT_SCALE_RANGE: std::ops::RangeInclusive<f64> = 0.5..=3.0;

/// A text scale factor as the OS gave it, or `None` when it is not a factor any OS sets.
#[cfg_attr(
    all(not(test), target_os = "macos"),
    expect(
        dead_code,
        reason = "used by the Windows and Linux readers; compiled everywhere for its tests"
    )
)]
fn text_scale(factor: f64) -> Option<f32> {
    TEXT_SCALE_RANGE.contains(&factor).then_some(factor as f32)
}

/// Reduced motion on Linux: the portal's `reduced-motion` key when it answered, else the
/// inverse of GNOME's `enable-animations`.
#[cfg_attr(
    all(not(test), not(target_os = "linux")),
    expect(
        dead_code,
        reason = "used by the Linux reader; compiled everywhere for its tests"
    )
)]
fn reduce_motion_from(portal: Option<bool>, gnome_enable_animations: Option<bool>) -> Option<bool> {
    portal.or(gnome_enable_animations.map(|enabled| !enabled))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_colorref_is_read_blue_green_red_from_its_low_byte_up() {
        assert_eq!(rgb_from_colorref(0x0033_2211), 0x11_2233);
        assert_eq!(rgb_from_colorref(0x0000_00FF), 0xFF_0000);
        assert_eq!(rgb_from_colorref(0x00FF_0000), 0x00_00FF);
    }

    #[test]
    fn unit_channels_round_to_the_nearest_byte() {
        assert_eq!(rgb_from_unit(0.0, 0.5, 1.0), Some(0x00_80FF));
        // 0.2 * 255 = 51.0; 0.498 * 255 = 126.99 rounds up, not down to 126.
        assert_eq!(rgb_from_unit(0.2, 0.498, 0.0), Some(0x33_7F00));
    }

    #[test]
    fn any_channel_outside_zero_to_one_means_no_colour() {
        // The portal's "no accent" is an out-of-range triple; it must not clamp to a colour.
        assert_eq!(rgb_from_unit(-1.0, -1.0, -1.0), None);
        assert_eq!(rgb_from_unit(0.5, 1.01, 0.5), None);
        assert_eq!(rgb_from_unit(0.5, 0.5, f64::NAN), None);
    }

    #[test]
    fn a_text_scale_is_kept_only_inside_the_range_an_os_sets() {
        assert_eq!(text_scale(1.0), Some(1.0));
        assert_eq!(text_scale(2.25), Some(2.25));
        assert_eq!(text_scale(0.5), Some(0.5));
        for bad in [0.0, -1.0, 0.49, 3.01, f64::NAN, f64::INFINITY] {
            assert_eq!(text_scale(bad), None, "{bad}");
        }
    }

    #[test]
    fn reduced_motion_takes_the_portal_first_and_inverts_gnome_animations() {
        // The portal answered "no preference": that is an answer, GNOME is not asked.
        assert_eq!(reduce_motion_from(Some(false), Some(false)), Some(false));
        assert_eq!(reduce_motion_from(Some(true), Some(true)), Some(true));
        // No portal key: animations off means motion reduced.
        assert_eq!(reduce_motion_from(None, Some(false)), Some(true));
        assert_eq!(reduce_motion_from(None, Some(true)), Some(false));
        assert_eq!(reduce_motion_from(None, None), None);
    }
}
