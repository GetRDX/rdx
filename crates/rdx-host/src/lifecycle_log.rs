//! The host's `lifecycle` log category, shared by the installed host and the development
//! session.

extern "C" {
    fn rdx_video_log_lifecycle(line: *const std::ffi::c_char);
}

/// Logs a line in the host's `lifecycle` log category, where every line is public. A line is
/// fixed names and numbers. The one exception is the refused `tailscale` lookup: fixed words
/// with paths of the lookup's own folders. Nothing of a device, an account or a peer goes here.
pub(crate) fn log_lifecycle(line: &str) {
    if let Ok(line) = std::ffi::CString::new(line) {
        unsafe { rdx_video_log_lifecycle(line.as_ptr()) };
    }
}
