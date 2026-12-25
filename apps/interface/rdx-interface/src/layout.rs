//! The window's layout by its width: at a narrow window (40 rem) or a large text
//! size the sidebar becomes a strip across the top and a row's status and button stack under
//! its name.

/// The widest window, in rem, that takes the narrow layout.
const NARROW_REM: f32 = 40.;

/// Whether a window `width` pixels wide, with a rem of `rem` pixels, takes the narrow layout.
/// The width counts in rem, so a larger text size narrows the window as zoom narrows a page.
pub fn is_narrow(width: f32, rem: f32) -> bool {
    width <= NARROW_REM * rem
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The home window opens 980 pixels wide: wide at the normal text size, narrow at 200%
    /// (a rem of 32 pixels), where the wide row left a name one character per line. Like
    /// `max-width`, exactly 40 rem is still narrow.
    #[test]
    fn the_window_is_narrow_at_forty_rem_or_less() {
        for (width, rem, is) in [
            (980., 16., false),
            (980., 32., true),
            (640., 16., true),
            (641., 16., false),
            (1_280., 32., true),
        ] {
            assert_eq!(is_narrow(width, rem), is, "{width} px at a {rem} px rem");
        }
    }
}
