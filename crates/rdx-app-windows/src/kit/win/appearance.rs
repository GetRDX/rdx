//! What Windows says about looks, read into [`SystemAppearance`] with the app's own look
//! from `rdx_app::look`, and the process-wide per-monitor DPI setting.

use std::ffi::c_void;
use std::mem::size_of;

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::ERROR_SUCCESS;
use windows::Win32::Graphics::Gdi::{
    GetSysColor, COLOR_BTNFACE, COLOR_BTNTEXT, COLOR_GRAYTEXT, COLOR_HIGHLIGHT,
    COLOR_HIGHLIGHTTEXT, COLOR_WINDOW, COLOR_WINDOWTEXT, SYS_COLOR_INDEX,
};
use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
use windows::Win32::UI::Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW};
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::WindowsAndMessaging::{
    SystemParametersInfoW, SPI_GETHIGHCONTRAST, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
};

use rdx_app::look;

use crate::kit::{
    GridColors, GridLook, GridRole, GridSizes, GridType, HighContrastColors, Rgba, Scheme,
    SystemAppearance,
};

/// Makes this process per-monitor DPI aware (version 2), which is what the kit's DIP
/// layout assumes. An application whose manifest already says so gets `false` back, as
/// the setting can be made once.
pub fn enable_per_monitor_dpi() -> bool {
    // SAFETY: a plain call with a context constant; it touches only this process's setting.
    unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) }.is_ok()
}

fn dword(subkey: PCWSTR, value: PCWSTR) -> Option<u32> {
    let mut data = 0u32;
    let mut size = size_of::<u32>() as u32;
    // SAFETY: `data` and `size` are live locals of the size the call is told, and the two
    // names are NUL-terminated wide literals.
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            subkey,
            value,
            RRF_RT_REG_DWORD,
            None,
            Some(std::ptr::from_mut(&mut data).cast::<c_void>()),
            Some(&mut size),
        )
    };
    (status == ERROR_SUCCESS).then_some(data)
}

fn system_color(index: SYS_COLOR_INDEX) -> Rgba {
    // SAFETY: a plain query of a system colour.
    let colorref = unsafe { GetSysColor(index) };
    Rgba::rgb(
        colorref as u8,
        (colorref >> 8) as u8,
        (colorref >> 16) as u8,
    )
}

fn high_contrast() -> Option<HighContrastColors> {
    let mut state = HIGHCONTRASTW {
        cbSize: size_of::<HIGHCONTRASTW>() as u32,
        ..HIGHCONTRASTW::default()
    };
    // SAFETY: `state` is a HIGHCONTRASTW whose `cbSize` is set, as the query requires.
    let queried = unsafe {
        SystemParametersInfoW(
            SPI_GETHIGHCONTRAST,
            state.cbSize,
            Some(std::ptr::from_mut(&mut state).cast::<c_void>()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    let is_on = queried.is_ok() && state.dwFlags.0 & HCF_HIGHCONTRASTON.0 != 0;
    is_on.then(|| HighContrastColors {
        window: system_color(COLOR_WINDOW),
        window_text: system_color(COLOR_WINDOWTEXT),
        gray_text: system_color(COLOR_GRAYTEXT),
        highlight: system_color(COLOR_HIGHLIGHT),
        highlight_text: system_color(COLOR_HIGHLIGHTTEXT),
        button_face: system_color(COLOR_BTNFACE),
        button_text: system_color(COLOR_BTNTEXT),
    })
}

/// The system's accent as the registry keeps it: 0xAABBGGRR.
fn accent() -> Rgba {
    dword(w!(r"Software\Microsoft\Windows\DWM"), w!("AccentColor"))
        .map_or(SystemAppearance::DEFAULT_ACCENT, |abgr| {
            Rgba::rgb(abgr as u8, (abgr >> 8) as u8, (abgr >> 16) as u8)
        })
}

/// A colour of the look, `0xRRGGBB`.
fn look_color(rgb: u32) -> Rgba {
    Rgba::rgb((rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8)
}

fn grid_colors(p: look::Palette) -> GridColors {
    GridColors {
        ground: look_color(p.ground),
        card: look_color(p.card),
        ink: look_color(p.ink),
        ink2: look_color(p.ink2),
        muted: look_color(p.muted),
        line: look_color(p.line),
        skeleton: look_color(p.skeleton),
        line_strong: look_color(p.line_strong),
        sunk: look_color(p.sunk),
        hover: look_color(p.hover),
        inverse: look_color(p.inverse),
        on_inverse: look_color(p.on_inverse),
        on_inverse_muted: look_color(p.on_inverse_muted),
        skeleton_on_inverse: look_color(p.skeleton_on_inverse),
        accent: look_color(p.accent),
        on_accent: look_color(p.on_accent),
        accent_text: look_color(p.accent_text),
        live: look_color(p.live),
        live_text: look_color(p.live_text),
        idle: look_color(p.idle),
        warning: look_color(p.warning),
        progress: look_color(p.progress),
        failure: look_color(p.failure),
        live_on_inverse: look_color(p.live_on_inverse),
    }
}

fn grid_role(role: look::TypeRole) -> GridRole {
    GridRole {
        size: f32::from(role.size),
        weight: role.weight,
    }
}

/// The app's own look, the Grid design, as both shells draw it.
fn grid_look() -> GridLook {
    let m = look::metrics();
    let t = look::type_scale();
    GridLook {
        light: grid_colors(look::palette(false)),
        dark: grid_colors(look::palette(true)),
        sizes: GridSizes {
            space_xs: f32::from(m.space_xs),
            space_s: f32::from(m.space_s),
            space_m: f32::from(m.space_m),
            space_l: f32::from(m.space_l),
            space_xl: f32::from(m.space_xl),
            space_xxl: f32::from(m.space_xxl),
            page_margin: f32::from(m.page_margin),
            section_gap: f32::from(m.section_gap),
            row_padding: f32::from(m.row_padding),
            card_radius: f32::from(m.card_radius),
            control_radius: f32::from(m.control_radius),
            frame_radius: f32::from(m.frame_radius),
            picture_radius: f32::from(m.picture_radius),
            control_height: f32::from(m.control_height),
            rule_hairline: f32::from(m.rule_hairline),
            rule_heavy: f32::from(m.rule_heavy),
            rule_tab: f32::from(m.rule_tab),
            status_mark: f32::from(m.status_mark),
            type_scale: GridType {
                figure: grid_role(t.figure),
                page_title: grid_role(t.page_title),
                lead: grid_role(t.lead),
                section: grid_role(t.section),
                row_title: grid_role(t.row_title),
                body: grid_role(t.body),
                meta: grid_role(t.meta),
                label: grid_role(t.label),
            },
        },
    }
}

/// Reads the system's current looks. Anything Windows does not say keeps its default: light,
/// the default accent, no high contrast, 100 percent text.
pub fn system_appearance() -> SystemAppearance {
    let apps_use_light = dword(
        w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"),
        w!("AppsUseLightTheme"),
    );
    let text_scale = dword(
        w!(r"Software\Microsoft\Accessibility"),
        w!("TextScaleFactor"),
    );
    SystemAppearance {
        scheme: if apps_use_light == Some(0) {
            Scheme::Dark
        } else {
            Scheme::Light
        },
        accent: accent(),
        high_contrast: high_contrast(),
        text_scale_percent: text_scale.unwrap_or(100),
        grid: grid_look(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The look the Windows app draws is `rdx_app::look`'s, colour for colour, step for step
    /// and role for role, so the two shells cannot drift apart.
    #[test]
    fn the_app_draws_the_look_both_shells_share() {
        let grid = grid_look();
        for (dark, colors) in [(false, grid.light), (true, grid.dark)] {
            let p = look::palette(dark);
            let pairs = [
                (colors.ground, p.ground),
                (colors.card, p.card),
                (colors.ink, p.ink),
                (colors.ink2, p.ink2),
                (colors.muted, p.muted),
                (colors.line, p.line),
                (colors.skeleton, p.skeleton),
                (colors.line_strong, p.line_strong),
                (colors.sunk, p.sunk),
                (colors.hover, p.hover),
                (colors.inverse, p.inverse),
                (colors.on_inverse, p.on_inverse),
                (colors.on_inverse_muted, p.on_inverse_muted),
                (colors.skeleton_on_inverse, p.skeleton_on_inverse),
                (colors.accent, p.accent),
                (colors.on_accent, p.on_accent),
                (colors.accent_text, p.accent_text),
                (colors.live, p.live),
                (colors.live_text, p.live_text),
                (colors.idle, p.idle),
                (colors.warning, p.warning),
                (colors.progress, p.progress),
                (colors.failure, p.failure),
                (colors.live_on_inverse, p.live_on_inverse),
            ];
            for (drawn, said) in pairs {
                let hex =
                    (u32::from(drawn.r) << 16) | (u32::from(drawn.g) << 8) | u32::from(drawn.b);
                assert_eq!((hex, drawn.a), (said, 255), "dark: {dark}");
            }
        }
        let (s, m) = (grid.sizes, look::metrics());
        let steps = [
            (s.space_xs, m.space_xs),
            (s.space_s, m.space_s),
            (s.space_m, m.space_m),
            (s.space_l, m.space_l),
            (s.space_xl, m.space_xl),
            (s.space_xxl, m.space_xxl),
            (s.page_margin, m.page_margin),
            (s.section_gap, m.section_gap),
            (s.row_padding, m.row_padding),
            (s.card_radius, m.card_radius),
            (s.control_radius, m.control_radius),
            (s.frame_radius, m.frame_radius),
            (s.picture_radius, m.picture_radius),
            (s.control_height, m.control_height),
            (s.rule_hairline, m.rule_hairline),
            (s.rule_heavy, m.rule_heavy),
            (s.rule_tab, m.rule_tab),
            (s.status_mark, m.status_mark),
        ];
        for (drawn, said) in steps {
            assert_eq!(drawn, f32::from(said));
        }
        let (k, t) = (s.type_scale, look::type_scale());
        for (drawn, said) in [
            (k.figure, t.figure),
            (k.page_title, t.page_title),
            (k.lead, t.lead),
            (k.section, t.section),
            (k.row_title, t.row_title),
            (k.body, t.body),
            (k.meta, t.meta),
            (k.label, t.label),
        ] {
            assert_eq!(
                (drawn.size, drawn.weight),
                (f32::from(said.size), said.weight)
            );
        }
        assert_eq!(system_appearance().grid, grid);
    }
}
