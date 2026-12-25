//! Which name this computer's System Settings gives the pane that holds RDX Host's permission to
//! control it. Read at the edge, so that every sentence takes the answer as a parameter.

use rdx_words::mac_settings::ControlPane;

/// The pane this computer's operating system shows. A Mac reports its real version, and where
/// it cannot be read both names are given; other systems have no such pane and keep the
/// service's own name.
pub fn running_control_pane() -> ControlPane {
    #[cfg(target_os = "macos")]
    {
        ControlPane::for_macos(macos_major_version())
    }
    #[cfg(not(target_os = "macos"))]
    {
        ControlPane::Accessibility
    }
}

#[cfg(target_os = "macos")]
fn macos_major_version() -> Option<u32> {
    let mut version = [0u8; 32];
    let mut length = version.len();
    // `kern.osproductversion` is the product version, for example "27.0.1".
    // SAFETY: the name is NUL-terminated, and the output buffer holds length bytes.
    let status = unsafe {
        libc::sysctlbyname(
            c"kern.osproductversion".as_ptr(),
            version.as_mut_ptr().cast(),
            &mut length,
            std::ptr::null_mut(),
            0,
        )
    };
    if status != 0 || length > version.len() {
        return None;
    }
    let version = std::ffi::CStr::from_bytes_with_nul(&version[..length]).ok()?;
    major_of(version.to_str().ok()?)
}

#[cfg(any(target_os = "macos", test))]
fn major_of(version: &str) -> Option<u32> {
    version.split('.').next()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_major_version_is_the_number_before_the_first_dot() {
        assert_eq!(major_of("27.0.1"), Some(27));
        assert_eq!(major_of("26"), Some(26));
        assert_eq!(major_of(""), None);
        assert_eq!(major_of("beta"), None);
    }

    /// A Mac that answers its version is never given both names.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_mac_names_the_pane_it_shows() {
        assert_ne!(running_control_pane(), ControlPane::Either);
    }
}
