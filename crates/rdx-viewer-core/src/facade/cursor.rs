//! A session's call for the host's cursor. What the host's cursor looks like arrives as
//! [`SessionEvents::on_cursor`](super::SessionEvents::on_cursor).

use super::session::ViewerSession;
use super::CursorMode;

/// A block of its own, as an exported block is read whole.
#[cfg_attr(feature = "bindings", uniffi::export)]
impl ViewerSession {
    /// Who draws the cursor: this computer (`Local`, the host stops drawing its own into
    /// the video, and the shell sets the system cursor from `on_cursor`) or the host
    /// (`Remote`, and the shell hides the system cursor over the picture while input is
    /// live). `Remote` until this is called: a shell that does nothing with `on_cursor`
    /// has the host's cursor in the video, and a shell that shows the shapes calls this
    /// with `Local` once it can. A host sends shapes only while the mode is `Local`.
    ///
    /// Only a session that settled the `cursor` feature has the choice
    /// ([`Self::features`]): toward any other host this changes nothing, the host draws its
    /// cursor into the video, and no cursor event arrives. The host is told once it has
    /// greeted and only when the choice changed, so calling this again with the same mode
    /// sends nothing. A session without input leaves the cursor to the host whatever is
    /// chosen here.
    pub fn cursor_mode(&self, mode: CursorMode) {
        self.guarded((), |shared| shared.set_cursor_mode(mode));
    }
}
