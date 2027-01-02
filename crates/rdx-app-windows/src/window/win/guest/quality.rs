use std::collections::HashMap;

use rdx_viewer_core::facade::{QualityAvailability, QualitySettings, QualityStatus};
use rdx_words::quality as words;
use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DeleteMenu, DestroyMenu, GetMenuItemCount, GetSystemMenu,
    TrackPopupMenuEx, HMENU, MF_BYPOSITION, MF_CHECKED, MF_ENABLED, MF_GRAYED, MF_POPUP,
    MF_SEPARATOR, MF_STRING, TPM_LEFTALIGN, TPM_NONOTIFY, TPM_RETURNCMD, TPM_TOPALIGN,
};

use crate::chrome::model::{host_quality_sections, RowAction, RowStyle, SliderRow};

pub(super) struct QualityMenu {
    menu: HMENU,
    actions: HashMap<usize, QualitySettings>,
    is_open: bool,
}

impl QualityMenu {
    pub(super) fn new(hwnd: HWND) -> windows::core::Result<Self> {
        // SAFETY: the caller owns this window on this thread.
        let parent = unsafe { GetSystemMenu(hwnd, false) };
        Ok(Self {
            menu: popup(parent, words::QUALITY, true)?,
            actions: HashMap::new(),
            is_open: false,
        })
    }

    pub(super) fn contains(&self, menu: usize) -> bool {
        self.menu.0 as usize == menu
    }

    pub(super) fn opened(&mut self) {
        self.is_open = true;
    }

    pub(super) fn closed(&mut self) {
        self.is_open = false;
    }

    pub(super) fn action(&self, command: usize) -> Option<QualitySettings> {
        self.actions.get(&command).copied()
    }

    pub(super) fn show_popup(&mut self, hwnd: HWND, x: i32, y: i32) -> Option<QualitySettings> {
        self.is_open = true;
        let flags = (TPM_LEFTALIGN | TPM_TOPALIGN | TPM_RETURNCMD | TPM_NONOTIFY).0;
        let chosen = unsafe { TrackPopupMenuEx(self.menu, flags, x, y, hwnd, None) };
        self.is_open = false;
        if chosen.0 > 0 {
            self.action(chosen.0 as usize)
        } else {
            None
        }
    }

    pub(super) fn refresh(
        &mut self,
        status: QualityStatus,
        ended: bool,
    ) -> windows::core::Result<()> {
        if self.is_open {
            return Ok(());
        }
        // SAFETY: these items and their submenus belong to this guest window.
        unsafe {
            while GetMenuItemCount(Some(self.menu)) > 0 {
                DeleteMenu(self.menu, 0, MF_BYPOSITION)?;
            }
        }
        self.actions.clear();
        let settings = status.requested;
        let scale = SliderRow {
            min: 10,
            max: 100,
            step: 5,
            large_step: 10,
            value: u32::from(settings.scale_permille).div_ceil(50) * 5,
            text: words::quality_percent(u32::from(settings.scale_permille) / 10),
        };
        let sections =
            host_quality_sections(settings, Some(status), status.sound_point.is_some(), scale);
        let available = !ended && status.availability == QualityAvailability::Available;
        for (index, section) in sections.into_iter().enumerate() {
            if index != 0 {
                separator(self.menu)?;
            }
            if let Some(note) = section.note {
                item(self.menu, &note, 0, false, false)?;
            }
            for row in section.rows {
                let enabled = available && row.is_enabled;
                match (row.action, row.style) {
                    (RowAction::SetQuality(settings), style) => {
                        let checked =
                            matches!(style, RowStyle::Radio(true) | RowStyle::Toggle(true));
                        self.choice(self.menu, &row.title, settings, enabled, checked)?;
                    }
                    (RowAction::Slide(field), RowStyle::Slider(slider)) => {
                        let submenu = popup(
                            self.menu,
                            &format!("{}, {}", row.title, slider.text),
                            enabled,
                        )?;
                        for value in (slider.min..=slider.max).step_by(slider.step as usize) {
                            let settings = field.apply(settings, value);
                            self.choice(
                                submenu,
                                &field.text(settings),
                                settings,
                                enabled,
                                value == slider.value,
                            )?;
                        }
                    }
                    _ => {}
                }
            }
        }
        separator(self.menu)?;
        item(self.menu, words::CURRENT_OUTPUT, 0, false, false)?;
        if status.pending {
            item(self.menu, words::APPLYING, 0, false, false)?;
        }
        if let (Some(width), Some(height)) = (status.capture_width, status.capture_height) {
            item(
                self.menu,
                &format!("{}, {width} × {height}", words::QUALITY_RESOLUTION),
                0,
                false,
                false,
            )?;
        }
        if let Some(fps) = status.fps_cap {
            item(
                self.menu,
                &format!(
                    "{}, {}",
                    words::ENFORCED_FRAME_LIMIT,
                    words::quality_fps(fps)
                ),
                0,
                false,
                false,
            )?;
        }
        if let Some(kbps) = status.target_bitrate_kbps {
            let value = if kbps == 0 {
                words::UNAVAILABLE.to_owned()
            } else {
                words::quality_mbps(kbps)
            };
            item(
                self.menu,
                &format!("{}, {value}", words::TARGET_BITRATE),
                0,
                false,
                false,
            )?;
        }
        Ok(())
    }

    fn choice(
        &mut self,
        menu: HMENU,
        text: &str,
        settings: QualitySettings,
        enabled: bool,
        checked: bool,
    ) -> windows::core::Result<()> {
        let command = 0x100 + self.actions.len() * 0x10;
        item(menu, text, command, enabled, checked)?;
        self.actions.insert(command, settings);
        Ok(())
    }
}

fn separator(menu: HMENU) -> windows::core::Result<()> {
    // SAFETY: a menu of this window, on its UI thread.
    unsafe { AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null()) }
}

fn item(
    menu: HMENU,
    text: &str,
    command: usize,
    enabled: bool,
    checked: bool,
) -> windows::core::Result<()> {
    let flags = MF_STRING
        | if enabled { MF_ENABLED } else { MF_GRAYED }
        | if checked { MF_CHECKED } else { MF_ENABLED };
    // SAFETY: the menu and temporary string live throughout the call.
    unsafe { AppendMenuW(menu, flags, command, &HSTRING::from(text)) }
}

fn popup(parent: HMENU, text: &str, enabled: bool) -> windows::core::Result<HMENU> {
    // SAFETY: the caller owns the parent menu on its UI thread. Appending transfers ownership.
    unsafe {
        let menu = CreatePopupMenu()?;
        let flags = MF_POPUP | MF_STRING | if enabled { MF_ENABLED } else { MF_GRAYED };
        if let Err(error) = AppendMenuW(parent, flags, menu.0 as usize, &HSTRING::from(text)) {
            let _ = DestroyMenu(menu);
            return Err(error);
        }
        Ok(menu)
    }
}
