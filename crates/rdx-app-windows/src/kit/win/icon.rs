//! The RDX window icon, embedded from the one artwork file the viewers share.

use windows::Win32::UI::WindowsAndMessaging::{CreateIconFromResourceEx, HICON, LR_DEFAULTCOLOR};

/// The multi-size `.ico` rendered from the getrdx.io favicon.
static ICON_FILE: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../assets/icon/rdx.ico"
));

/// The version `CreateIconFromResourceEx` requires for icon and cursor resources.
const RESOURCE_VERSION: u32 = 0x0003_0000;
const HEADER_LEN: usize = 6;
const ENTRY_LEN: usize = 16;

/// The icon at `size` pixels square, or an empty handle when the artwork cannot be
/// loaded: a missing icon must never stop a window from opening, so callers treat the
/// default handle as "no icon".
pub fn app_icon(size: i32) -> HICON {
    let Some(image) = entry_for(ICON_FILE, size) else {
        return HICON::default();
    };
    // SAFETY: `image` is a live slice of the embedded file that the call only reads.
    unsafe { CreateIconFromResourceEx(image, true, RESOURCE_VERSION, size, size, LR_DEFAULTCOLOR) }
        .unwrap_or_default()
}

/// The image bytes of the smallest entry of the `.ico` file that is at least `size`
/// pixels, else the largest. Windows' own lookup expects a resource directory, which a
/// raw `.ico` file is not, so the file's directory is read here.
fn entry_for(file: &[u8], size: i32) -> Option<&[u8]> {
    let count = usize::from(u16::from_le_bytes(
        file.get(4..HEADER_LEN)?.try_into().ok()?,
    ));
    let mut chosen: Option<(i32, &[u8])> = None;
    for index in 0..count {
        let at = HEADER_LEN + index * ENTRY_LEN;
        let entry = file.get(at..at + ENTRY_LEN)?;
        // A width byte of 0 means 256.
        let width = if entry[0] == 0 {
            256
        } else {
            i32::from(entry[0])
        };
        let len = u32::from_le_bytes(entry[8..12].try_into().ok()?) as usize;
        let offset = u32::from_le_bytes(entry[12..16].try_into().ok()?) as usize;
        let image = file.get(offset..offset.checked_add(len)?)?;
        if is_better(chosen.map(|(best, _)| best), width, size) {
            chosen = Some((width, image));
        }
    }
    chosen.map(|(_, image)| image)
}

fn is_better(best: Option<i32>, width: i32, size: i32) -> bool {
    match best {
        None => true,
        Some(best) if best >= size => width >= size && width < best,
        Some(best) => width > best,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Graphics::Gdi::{DeleteObject, GetObjectW, BITMAP, HGDIOBJ};
    use windows::Win32::UI::WindowsAndMessaging::{DestroyIcon, GetIconInfo, ICONINFO};

    fn color_width(icon: HICON) -> i32 {
        let mut info = ICONINFO::default();
        // SAFETY: `icon` is a live icon and `info` a live local the call fills.
        unsafe { GetIconInfo(icon, &mut info) }.expect("icon info");
        let mut bitmap = BITMAP::default();
        // SAFETY: `bitmap` is a live local of the size the call is told.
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

    fn png_width(image: &[u8]) -> u32 {
        u32::from_be_bytes(image[16..20].try_into().unwrap())
    }

    #[test]
    fn the_nearest_entry_at_or_above_the_size_is_chosen() {
        for (size, width) in [(16, 16), (30, 32), (1000, 256)] {
            let image = entry_for(ICON_FILE, size).expect("an entry");
            assert_eq!(png_width(image), width, "size {size}");
        }
    }

    #[test]
    fn the_embedded_artwork_loads_at_each_size() {
        for size in [16, 32, 256] {
            let icon = app_icon(size);
            assert!(!icon.is_invalid(), "no icon at {size}");
            assert_eq!(color_width(icon), size);
            // SAFETY: the icon was created above and is not used again.
            let _ = unsafe { DestroyIcon(icon) };
        }
    }
}
