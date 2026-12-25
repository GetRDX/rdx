//! The one way an interface window is opened.

use gpui::{App, Entity, Render, Window, WindowHandle, WindowOptions};

/// The interface's id on a Linux desktop: its windows' Wayland app id and X11 class, and the name of the launcher
/// and icon its package installs (the app's launcher, scripts/release/package_linux_bundle.py). Not the RDX app's own id
/// (`io.getrdx.RDX`), which its package's launcher already names.
pub const APP_ID: &str = if matches!(rdx_control::CHANNEL.as_bytes(), b"release") {
    "io.getrdx.RDX.Interface"
} else {
    "io.getrdx.RDX.Interface.Development"
};

/// Opens an interface window. Every window of the interface goes through this function.
///
/// On Windows gpui-pre-windows shows and activates a window inside `open_window`, and gpui-pre creates the window's
/// accessibility adapter only afterwards, so Windows' first `WM_GETOBJECT` finds no adapter and Narrator stays silent
/// on every Tab until an app switch (phase 0, D13). A window therefore opens hidden there and is shown with
/// `Window::activate_window` once `open_window` has returned, whatever `options.show` asks; other platforms open it as
/// asked. On Linux a window without an app id of its own carries `APP_ID`, so its launcher can be matched to it.
pub fn open<V: 'static + Render>(
    cx: &mut App,
    mut options: WindowOptions,
    build: impl FnOnce(&mut Window, &mut App) -> Entity<V>,
) -> gpui::Result<WindowHandle<V>> {
    if cfg!(target_os = "linux") && options.app_id.is_none() {
        options.app_id = Some(APP_ID.to_owned());
    }
    let plan = plan(options.show, cfg!(target_os = "windows"));
    options.show = plan.open_shown;
    #[expect(
        clippy::disallowed_methods,
        reason = "the one call the interface makes: every window opens here, after the D13 plan"
    )]
    let handle = cx.open_window(options, build)?;
    if plan.show_after_setup {
        handle.update(cx, |_, window, _| window.activate_window())?;
    }
    Ok(handle)
}

/// How a window is opened and whether it is shown once `open_window` has returned.
#[derive(Debug, PartialEq, Eq)]
struct Plan {
    open_shown: bool,
    show_after_setup: bool,
}

fn plan(requested_show: bool, is_windows: bool) -> Plan {
    Plan {
        open_shown: requested_show && !is_windows,
        show_after_setup: requested_show && is_windows,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shown_window_on_windows_opens_hidden_and_is_shown_after_setup() {
        assert_eq!(
            plan(true, true),
            Plan {
                open_shown: false,
                show_after_setup: true
            }
        );
    }

    #[test]
    fn a_window_asked_to_stay_hidden_stays_hidden_on_windows() {
        assert_eq!(
            plan(false, true),
            Plan {
                open_shown: false,
                show_after_setup: false
            }
        );
    }

    #[test]
    fn other_platforms_pass_show_through_and_show_nothing_afterwards() {
        for requested in [true, false] {
            assert_eq!(
                plan(requested, false),
                Plan {
                    open_shown: requested,
                    show_after_setup: false
                }
            );
        }
    }
}
