//! What an installer is doing while it acquires a component, for a caller that shows it. The
//! library's installer (macOS, Linux) and the Windows one in the binary report the same stages,
//! so both include this one file.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstallStage {
    /// Fetching the pinned archive, which happens only when it is not cached.
    Downloading,
    /// Checking the archive against its pin.
    Verifying,
    /// Unpacking it beside the destination and checking what was unpacked.
    Extracting,
    /// Moving the checked tree into place and checking it there.
    Publishing,
}
