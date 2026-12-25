//! What the headed agent asks of a session window (`rdx_app::app::AgentWindow`): its next
//! picture, from the window's presenter, and that the window look again at its agent.
//!
//! The app calls [`AgentPort::grab`] on a thread of its own, which may wait, and
//! [`AgentPort::agent_changed`] on any thread, which only tells the window's inbox. The
//! window closes the port before it closes its presenter and waits for a grab that runs
//! before it destroys it: no grab starts after, and the presenter's close ends one that waits.

use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

use rdx_app::app::{AgentFrame, AgentWindow};

use super::bridge::{Event, Inbox};
use super::presenter::grab::Grab;
use super::presenter::Presenter;

struct Port {
    /// The window's presenter, until the window lets go of it.
    presenter: Option<Presenter>,
    is_grabbing: bool,
}

// SAFETY: the presenter's grab is for any thread but the window's, and the port hands the
// handle out only between the window's `open` and `close` of the port; the window waits for
// a grab that runs (`wait_idle`) before it destroys the presenter.
unsafe impl Send for Port {}

pub struct AgentPort {
    port: Mutex<Port>,
    idle: Condvar,
    inbox: Arc<Inbox>,
}

impl AgentPort {
    pub fn new(presenter: Presenter, inbox: Arc<Inbox>) -> Self {
        let port = Port {
            presenter: Some(presenter),
            is_grabbing: false,
        };
        Self {
            port: Mutex::new(port),
            idle: Condvar::new(),
            inbox,
        }
    }

    fn port(&self) -> MutexGuard<'_, Port> {
        self.port.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// No grab starts from now on. Window thread, before the presenter's close.
    pub fn close(&self) {
        self.port().presenter = None;
    }

    /// Installs a recreated `presenter` after a GPU device-lost recovery, once [`Self::close`]
    /// and [`Self::wait_idle`] have drained any grab on the previous presenter. Window thread.
    pub fn reopen(&self, presenter: Presenter) {
        self.port().presenter = Some(presenter);
    }

    /// Returns once no grab waits on the presenter, which the window has closed meanwhile so
    /// that a waiting grab ends at once. Window thread, before the presenter is destroyed.
    pub fn wait_idle(&self) {
        let mut port = self.port();
        while port.is_grabbing {
            port = self.idle.wait(port).unwrap_or_else(PoisonError::into_inner);
        }
    }
}

impl AgentWindow for AgentPort {
    fn grab(&self, timeout_ms: u32) -> Option<AgentFrame> {
        let presenter = {
            let mut port = self.port();
            if port.is_grabbing {
                return None;
            }
            let presenter = port.presenter?;
            port.is_grabbing = true;
            presenter
        };
        let grabbed = presenter.grab(timeout_ms);
        // The copy outlives the presenter: the window may destroy it from here on.
        self.port().is_grabbing = false;
        self.idle.notify_all();
        grabbed.ok().as_ref().and_then(frame_of)
    }

    fn agent_changed(&self) {
        self.inbox.push(Event::AgentChanged);
    }
}

/// The picture packed row after row, without the presenter's padding; None for one whose
/// description does not hold together.
fn frame_of(grab: &Grab) -> Option<AgentFrame> {
    let (width, height) = grab.size();
    let (columns, rows) = (usize::try_from(width).ok()?, usize::try_from(height).ok()?);
    let y = packed(grab.luma(), columns, rows)?;
    let uv = packed(grab.chroma(), columns.div_ceil(2) * 2, rows.div_ceil(2))?;
    Some(AgentFrame {
        frame_id: u64::from(grab.frame_id()),
        width,
        height,
        matrix: grab.matrix(),
        full_range: grab.is_full_range(),
        y,
        uv,
    })
}

/// `rows` rows of `row_bytes` each, from a plane whose rows start `stride` apart.
fn packed((plane, stride): (&[u8], usize), row_bytes: usize, rows: usize) -> Option<Vec<u8>> {
    if rows == 0 || row_bytes == 0 || stride < row_bytes {
        return None;
    }
    let mut packed = Vec::with_capacity(row_bytes * rows);
    for row in 0..rows {
        let start = row * stride;
        packed.extend_from_slice(plane.get(start..start + row_bytes)?);
    }
    Some(packed)
}
