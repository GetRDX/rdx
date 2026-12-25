//! What only a `development` build has: fault injection and the latency probe's window.

use super::session::ViewerSession;
use crate::fault::FaultError;

/// A window content size.
#[cfg_attr(feature = "bindings", derive(uniffi::Record))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProbeWindow {
    pub width: u32,
    pub height: u32,
}

/// Whether `fault` is one [`ViewerSession::inject_fault`] takes, for a shell that checks its
/// `--fault` argument before it has a session. The core's answer is the only one, so the
/// shell keeps no list of kinds that could drift from it. Only a `development` build has
/// this call.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn check_fault(fault: &str) -> Result<(), FaultError> {
    crate::fault::parse(fault).map(drop)
}

/// The calls only a `development` build has. They stand in a block of their own because an
/// exported block is read whole: a `cfg` on one method of it is not seen.
#[cfg_attr(feature = "bindings", uniffi::export)]
impl ViewerSession {
    /// Arms a development fault for this run, as `<kind>[:after_ms[:param]]` (a shell's
    /// `--fault` argument): `drop_all`, `drop_ratio` (percent), `size_ceiling` (bytes),
    /// `probe_fail` (a path class code), `grant_drop`, `signal_stall`, `route` (the tunnel's
    /// route, as `route:relayed`) and `impair` (a profile of the impairment simulator, as
    /// `impair:0:loss5`; its profile's times count from each attempt's start, or, with
    /// `session` last as in `impair:0:ratestep:session`, from the first attempt's). The presenter's
    /// own `decode_error` is not the core's. Faults live as long as the session and are
    /// never saved. Only a `development` build has this call.
    pub fn inject_fault(&self, fault: String) -> Result<(), FaultError> {
        let fault = crate::fault::parse(&fault)?;
        self.guarded((), |shared| shared.inject_fault(fault));
        Ok(())
    }

    /// The window content size in points that the latency probe's request asks for, which
    /// the shell applies. None without an armed probe, or when it asks for none. Only a
    /// `development` build has this call.
    pub fn probe_window(&self) -> Option<ProbeWindow> {
        let (width, height) = self.shared.dev.probe_window()?;
        Some(ProbeWindow { width, height })
    }
}
