//! Windows: the contrast theme and its system colours (Win32), client-area animation, and the
//! WinRT `UISettings` text scale, transparency effects and accent. Windows has contrast themes
//! only, which are forced colours, so `increased_contrast` stays `None`; GPUI infers dark or
//! light itself, so `dark` stays `None` too. Any failed read leaves its field `None`.
//!
//! GPUI does not forward the high-contrast `WM_SETTINGCHANGE`, so the watch takes WinRT's
//! `UISettings` events instead (colour values, which carry contrast themes, text size,
//! transparency effects and animations), each started on its own so that one that cannot
//! start leaves the others followed. `AccessibilitySettings::HighContrastChanged` cannot be
//! subscribed to in a desktop app.

use std::sync::Arc;

use windows::Foundation::TypedEventHandler;
use windows::UI::ViewManagement::{
    UIColorType, UISettings, UISettingsAnimationsEnabledChangedEventArgs,
};
use windows::core::{IInspectable, Ref};
use windows_sys::Win32::Graphics::Gdi::{
    COLOR_GRAYTEXT, COLOR_HIGHLIGHT, COLOR_HIGHLIGHTTEXT, COLOR_HOTLIGHT, COLOR_WINDOW,
    COLOR_WINDOWTEXT, GetSysColor, SYS_COLOR_INDEX,
};
use windows_sys::Win32::UI::Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    SPI_GETCLIENTAREAANIMATION, SPI_GETHIGHCONTRAST, SystemParametersInfoW,
};

use crate::{Reading, SystemColours};

pub(crate) fn read() -> Reading {
    let settings = UISettings::new().ok();
    let settings = settings.as_ref();
    Reading {
        forced_colours: high_contrast(),
        system_colours: Some(system_colours()),
        reduce_motion: client_area_animation().map(|animates| !animates),
        text_scale: settings
            .and_then(|s| s.TextScaleFactor().ok())
            .and_then(crate::text_scale),
        reduce_transparency: settings
            .and_then(|s| s.AdvancedEffectsEnabled().ok())
            .map(|enabled| !enabled),
        accent: settings
            .and_then(|s| s.GetColorValue(UIColorType::Accent).ok())
            .map(|c| u32::from_be_bytes([0, c.R, c.G, c.B])),
        ..Reading::default()
    }
}

fn high_contrast() -> Option<bool> {
    let mut contrast = HIGHCONTRASTW {
        cbSize: size_of::<HIGHCONTRASTW>() as u32,
        dwFlags: 0,
        lpszDefaultScheme: std::ptr::null_mut(),
    };
    // SAFETY: the buffer is a HIGHCONTRASTW whose cbSize names its size, as the call asks.
    let is_read = unsafe {
        SystemParametersInfoW(
            SPI_GETHIGHCONTRAST,
            contrast.cbSize,
            (&mut contrast as *mut HIGHCONTRASTW).cast(),
            0,
        )
    } != 0;
    is_read.then_some(contrast.dwFlags & HCF_HIGHCONTRASTON != 0)
}

fn client_area_animation() -> Option<bool> {
    let mut animates: i32 = 1;
    // SAFETY: SPI_GETCLIENTAREAANIMATION writes one BOOL.
    let is_read = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            (&mut animates as *mut i32).cast(),
            0,
        )
    } != 0;
    is_read.then_some(animates != 0)
}

/// GetSysColor cannot fail for these indices (it returns 0 only for an index it does not know).
fn system_colours() -> SystemColours {
    let colour = |index: SYS_COLOR_INDEX| {
        // SAFETY: GetSysColor takes any index and reads no memory of ours.
        crate::rgb_from_colorref(unsafe { GetSysColor(index) })
    };
    SystemColours {
        window: colour(COLOR_WINDOW),
        window_text: colour(COLOR_WINDOWTEXT),
        hot_light: colour(COLOR_HOTLIGHT),
        gray_text: colour(COLOR_GRAYTEXT),
        highlight: colour(COLOR_HIGHLIGHT),
        highlight_text: colour(COLOR_HIGHLIGHTTEXT),
    }
}

/// Undoes one handler registration. Each holds its own reference to the settings object,
/// which must stay alive for its events to arrive.
type Removal = Box<dyn FnOnce() -> windows::core::Result<()>>;

/// The handlers registered, removed on drop, and the sources that could not be followed.
pub(crate) struct Watch {
    removals: Vec<Removal>,
    not_followed: Vec<std::io::Error>,
}

impl Watch {
    pub(crate) fn not_followed(&self) -> &[std::io::Error] {
        &self.not_followed
    }

    /// Keeps a started source, or records why it could not be followed, so that one source
    /// that cannot start leaves the others registered.
    fn take(&mut self, source: &str, started: windows::core::Result<Removal>) {
        match started {
            Ok(removal) => self.removals.push(removal),
            Err(error) => self
                .not_followed
                .push(std::io::Error::other(format!("{source}: {error}"))),
        }
    }
}

/// Fails only when no source could be followed.
pub(crate) fn watch(on_change: Arc<dyn Fn() + Send + Sync>) -> std::io::Result<Watch> {
    let mut watch = Watch {
        removals: Vec::new(),
        not_followed: Vec::new(),
    };
    match UISettings::new() {
        Ok(ui) => {
            watch.take(
                "colours and contrast themes",
                follow_colours(&ui, &on_change),
            );
            watch.take("text size", follow_text_size(&ui, &on_change));
            watch.take("transparency effects", follow_transparency(&ui, &on_change));
            watch.take("animations", follow_animations(&ui, &on_change));
        }
        Err(error) => watch
            .not_followed
            .push(std::io::Error::other(format!("display settings: {error}"))),
    }
    if watch.removals.is_empty() {
        let reasons: Vec<String> = watch.not_followed.iter().map(ToString::to_string).collect();
        return Err(std::io::Error::other(reasons.join("; ")));
    }
    Ok(watch)
}

// `AccessibilitySettings::HighContrastChanged` is not subscribed to: it fails with 0x80070490 in a
// desktop app on any apartment (measured on the PC in session 0 and in the console session,
// 2026-11-13), being a UWP event. A contrast theme changes the system colours, which arrive as
// ColorValuesChanged.

fn ui_handler(
    on_change: &Arc<dyn Fn() + Send + Sync>,
) -> TypedEventHandler<UISettings, IInspectable> {
    let on_change = on_change.clone();
    TypedEventHandler::new(move |_: Ref<UISettings>, _: Ref<IInspectable>| {
        on_change();
        Ok(())
    })
}

// Contrast themes, the system colours and the accent all arrive as ColorValuesChanged.
fn follow_colours(
    ui: &UISettings,
    on_change: &Arc<dyn Fn() + Send + Sync>,
) -> windows::core::Result<Removal> {
    let token = ui.ColorValuesChanged(&ui_handler(on_change))?;
    let settings = ui.clone();
    Ok(Box::new(move || settings.RemoveColorValuesChanged(token)))
}

fn follow_text_size(
    ui: &UISettings,
    on_change: &Arc<dyn Fn() + Send + Sync>,
) -> windows::core::Result<Removal> {
    let token = ui.TextScaleFactorChanged(&ui_handler(on_change))?;
    let settings = ui.clone();
    Ok(Box::new(move || {
        settings.RemoveTextScaleFactorChanged(token)
    }))
}

fn follow_transparency(
    ui: &UISettings,
    on_change: &Arc<dyn Fn() + Send + Sync>,
) -> windows::core::Result<Removal> {
    let token = ui.AdvancedEffectsEnabledChanged(&ui_handler(on_change))?;
    let settings = ui.clone();
    Ok(Box::new(move || {
        settings.RemoveAdvancedEffectsEnabledChanged(token)
    }))
}

fn follow_animations(
    ui: &UISettings,
    on_change: &Arc<dyn Fn() + Send + Sync>,
) -> windows::core::Result<Removal> {
    let on_change = on_change.clone();
    let token = ui.AnimationsEnabledChanged(&TypedEventHandler::new(
        move |_: Ref<UISettings>, _: Ref<UISettingsAnimationsEnabledChangedEventArgs>| {
            on_change();
            Ok(())
        },
    ))?;
    let settings = ui.clone();
    Ok(Box::new(move || {
        settings.RemoveAnimationsEnabledChanged(token)
    }))
}

impl Drop for Watch {
    fn drop(&mut self) {
        for remove in self.removals.drain(..) {
            // A removal that fails has nothing left to undo: the settings object it held is
            // released right after, and the handler with it. A drop cannot return it, so it is
            // logged.
            if let Err(error) = remove() {
                log::warn!("a display settings handler was not removed: {error}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Cargo's test threads make no COM call, exactly like the app's signals thread, so this is
    // the start the app makes.
    #[test]
    fn a_watch_from_a_thread_that_made_no_com_call_follows_every_source() {
        let started = watch(Arc::new(|| {})).expect("the watch starts");
        assert!(
            started.not_followed().is_empty(),
            "{:?}",
            started.not_followed()
        );
    }
}
