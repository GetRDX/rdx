//! The application's own icon and taskbar button for a window that shows one application's
//! window (the app-stream design): the icon the host sent, which the core read and wrote again
//! as a PNG, in place of the window class's RDX icon in the title, the taskbar and Alt+Tab, and
//! a taskbar id of the application's, so that its button stands apart from RDX's and shows that
//! icon. Both go when the window leaves the application's look, and the class's icon and RDX's
//! button come back.

use windows::core::{Result, PWSTR};
use windows::Win32::Foundation::{E_OUTOFMEMORY, HWND, LPARAM, WPARAM};
use windows::Win32::Storage::EnhancedStorage::{
    PKEY_AppUserModel_ID, PKEY_AppUserModel_PreventPinning,
};
use windows::Win32::System::Com::CoTaskMemAlloc;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Variant::VT_LPWSTR;
use windows::Win32::UI::HiDpi::GetSystemMetricsForDpi;
use windows::Win32::UI::Shell::PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateIconFromResourceEx, DestroyIcon, SendMessageW, HICON, ICON_BIG, ICON_SMALL,
    LR_DEFAULTCOLOR, SM_CXICON, SM_CXSMICON, WM_SETICON,
};

/// The version `CreateIconFromResourceEx` requires for icon resources.
const ICON_RESOURCE_VERSION: u32 = 0x0003_0000;

/// The icons a window shows of the application, at the sizes Windows asks of a window of one
/// DPI: the large one for the taskbar and Alt+Tab, the small one for the title. They are
/// destroyed with this, once no window shows them.
pub(super) struct StreamIcons {
    big: HICON,
    small: HICON,
}

impl StreamIcons {
    /// Both icons of `png` for a window of `dpi`; None when Windows makes either not.
    pub(super) fn of_png(png: &[u8], dpi: u32) -> Option<Self> {
        // SAFETY: plain queries.
        let (big, small) = unsafe {
            (
                GetSystemMetricsForDpi(SM_CXICON, dpi),
                GetSystemMetricsForDpi(SM_CXSMICON, dpi),
            )
        };
        let big = icon_at(png, big)?;
        let Some(small) = icon_at(png, small) else {
            // SAFETY: the icon made above, which nothing shows.
            let _ = unsafe { DestroyIcon(big) };
            return None;
        };
        Some(Self { big, small })
    }

    /// Gives `hwnd` these icons in place of its class's. The window must give them back
    /// ([`show_class_icons`]) before they are destroyed.
    pub(super) fn show_on(&self, hwnd: HWND) {
        set_icons(hwnd, self.big, self.small);
    }
}

impl Drop for StreamIcons {
    fn drop(&mut self) {
        // SAFETY: icons made by `of_png`, which no window shows any more.
        unsafe {
            let _ = DestroyIcon(self.big);
            let _ = DestroyIcon(self.small);
        }
    }
}

/// Gives `hwnd` its class's icons again: a window with no icons of its own shows its class's.
pub(super) fn show_class_icons(hwnd: HWND) {
    set_icons(hwnd, HICON::default(), HICON::default());
}

fn set_icons(hwnd: HWND, big: HICON, small: HICON) {
    for (which, icon) in [(ICON_BIG, big), (ICON_SMALL, small)] {
        // SAFETY: this thread's own window; it keeps no icon past the next WM_SETICON.
        unsafe {
            SendMessageW(
                hwnd,
                WM_SETICON,
                Some(WPARAM(which as usize)),
                Some(LPARAM(icon.0 as isize)),
            );
        }
    }
}

/// The icon of `png` at `size` pixels square, which Windows scales it to; None when Windows
/// makes none of it.
fn icon_at(png: &[u8], size: i32) -> Option<HICON> {
    // SAFETY: a slice that lives for the call, which only reads it.
    let made = unsafe {
        CreateIconFromResourceEx(
            png,
            true,
            ICON_RESOURCE_VERSION,
            size,
            size,
            LR_DEFAULTCOLOR,
        )
    };
    made.ok().filter(|icon| !icon.is_invalid())
}

/// Gives `hwnd` the taskbar id `id`, and keeps its button from being pinned, which would
/// pin nothing that opens the application again; None takes both away, and the window is
/// RDX's again. Set it while the window is hidden: a shown window's button moves.
pub(super) fn set_model_id(hwnd: HWND, id: Option<&str>) -> Result<()> {
    // SAFETY: this thread's own window.
    let store: IPropertyStore = unsafe { SHGetPropertyStoreForWindow(hwnd) }?;
    let (model, pinning) = match id {
        Some(id) => (text_value(id)?, PROPVARIANT::from(true)),
        None => (PROPVARIANT::default(), PROPVARIANT::default()),
    };
    // SAFETY: keys and values that live for the calls; the store copies what it keeps.
    unsafe {
        store.SetValue(&PKEY_AppUserModel_PreventPinning, &pinning)?;
        store.SetValue(&PKEY_AppUserModel_ID, &model)?;
        store.Commit()
    }
}

/// `text` as the string value the shell's properties take (`VT_LPWSTR`), in memory the value
/// frees when it is dropped.
fn text_value(text: &str) -> Result<PROPVARIANT> {
    let wide: Vec<u16> = text.encode_utf16().chain([0]).collect();
    // SAFETY: an allocation of the string's size, which the value owns from here on.
    let memory = unsafe { CoTaskMemAlloc(wide.len() * std::mem::size_of::<u16>()) }.cast::<u16>();
    if memory.is_null() {
        return Err(E_OUTOFMEMORY.into());
    }
    let mut value = PROPVARIANT::default();
    // SAFETY: the string is copied into memory of its size, and the value's type and pointer
    // are set together, so that PropVariantClear frees it.
    unsafe {
        std::ptr::copy_nonoverlapping(wide.as_ptr(), memory, wide.len());
        let inner = &mut *value.Anonymous.Anonymous;
        inner.vt = VT_LPWSTR;
        inner.Anonymous.pwszVal = PWSTR(memory);
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::core::w;
    use windows::Win32::Graphics::Gdi::{DeleteObject, GetObjectW, BITMAP, HGDIOBJ};
    use windows::Win32::Storage::EnhancedStorage::PKEY_AppUserModel_ID;
    use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
    use windows::Win32::UI::Shell::PropertiesSystem::{
        IPropertyStore, SHGetPropertyStoreForWindow,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyIcon, DestroyWindow, GetIconInfo, ICONINFO, WINDOW_EX_STYLE,
        WS_OVERLAPPED,
    };

    /// A PNG of `edge` pixels square, every pixel opaque.
    fn png_of(edge: u32) -> Vec<u8> {
        let mut png = Vec::new();
        let mut encoder = png::Encoder::new(&mut png, edge, edge);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().unwrap();
        let pixels: Vec<u8> = (0..edge * edge)
            .flat_map(|at| [at as u8, 90, 160, 255])
            .collect();
        writer.write_image_data(&pixels).unwrap();
        writer.finish().unwrap();
        png
    }

    fn color_width(icon: HICON) -> i32 {
        let mut info = ICONINFO::default();
        // SAFETY: a live icon and a live local the call fills.
        unsafe { GetIconInfo(icon, &mut info) }.expect("icon info");
        let mut bitmap = BITMAP::default();
        // SAFETY: a live local of the size the call is told; the bitmaps are this test's.
        unsafe {
            GetObjectW(
                HGDIOBJ(info.hbmColor.0),
                std::mem::size_of::<BITMAP>() as i32,
                Some((&mut bitmap as *mut BITMAP).cast()),
            );
            let _ = DeleteObject(HGDIOBJ(info.hbmColor.0));
            let _ = DeleteObject(HGDIOBJ(info.hbmMask.0));
        }
        bitmap.bmWidth
    }

    /// Windows makes an icon of the core's PNG at each size it asks of a window, larger or
    /// smaller than the picture, and none of bytes that are no picture.
    #[test]
    fn the_cores_png_becomes_an_icon_of_each_size_windows_asks() {
        let png = png_of(64);
        for size in [16, 20, 24, 32, 48, 64, 96] {
            let icon = icon_at(&png, size).unwrap_or_else(|| panic!("no icon at {size}"));
            assert_eq!(color_width(icon), size, "size {size}");
            // SAFETY: the icon was made above and is not used again.
            let _ = unsafe { DestroyIcon(icon) };
        }
        assert!(icon_at(b"\x89PNG\r\n\x1a\nnot a picture", 32).is_none());
        assert!(StreamIcons::of_png(&png, 144).is_some(), "both icons");
    }

    fn model_id_of(hwnd: HWND) -> String {
        // SAFETY: this thread's own window.
        let store: IPropertyStore = unsafe { SHGetPropertyStoreForWindow(hwnd) }.unwrap();
        // SAFETY: a key that lives for the call.
        let value = unsafe { store.GetValue(&PKEY_AppUserModel_ID) }.unwrap();
        if value.is_empty() {
            return String::new();
        }
        windows::core::BSTR::try_from(&value).unwrap().to_string()
    }

    /// The taskbar id a window is given is the one its property store holds, and taking it
    /// away leaves none.
    #[test]
    fn a_window_takes_the_taskbar_id_and_gives_it_back() {
        // SAFETY: this test thread's apartment, for the shell's property store.
        let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        // SAFETY: a hidden window of the system's own class, destroyed below.
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("STATIC"),
                w!(""),
                WS_OVERLAPPED,
                0,
                0,
                100,
                100,
                None,
                None,
                None,
                None,
            )
        }
        .unwrap();
        set_model_id(hwnd, Some("RDX.Stream.com.apple.MobileSMS")).unwrap();
        assert_eq!(model_id_of(hwnd), "RDX.Stream.com.apple.MobileSMS");
        set_model_id(hwnd, None).unwrap();
        assert_eq!(model_id_of(hwnd), "");
        // SAFETY: the window made above.
        let _ = unsafe { DestroyWindow(hwnd) };
    }
}
