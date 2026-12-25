//! The local-API endpoint of Tailscale on Windows (the Tailscale integration design, §4.2
//! and §4.3).
//!
//! The Tailscale service listens on one named pipe,
//! `\\.\pipe\ProtectedPrefix\Administrators\Tailscale\tailscaled`
//! (`paths.DefaultTailscaledSocket` in Tailscale's source). No endpoint is selected, so the
//! lookup goes on to the command-line program, as before.
//!
//! The design's rule for the pipe is to read the owner of the opened pipe and to take
//! LocalSystem or the Administrators group. That does not yet prove who serves the
//! connection: a pipe's owner is the same for every one of its instances, the service's
//! access list lets every user write to its pipe (`windowsSDDL` in Tailscale's
//! `safesocket/pipe_windows.go`), and an account that may write to a pipe may add an
//! instance to it and answer on that. Until it is shown on hardware, with an ordinary
//! account, that Windows keeps such an account from doing so under the protected prefix,
//! the pipe is not asked. The rule and its tests are kept on the branch
//! `wip/u19-tailscale-windows-rule`.

use super::ApiEndpoint;

pub(super) fn api_endpoint() -> ApiEndpoint {
    ApiEndpoint::NotSelected
}
