//! Reads no plan, no Tailscale answer and no pairing.

use std::{
    fmt,
    time::{Instant, SystemTime},
};

use crate::Psk;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Control {
    ViewOnly,
    Input,
}

/// Whichever clock passes first ends the link. The monotonic clock stops while a
/// machine sleeps. The wall clock can be set back. Each covers the other's gap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Deadline {
    mono: Instant,
    wall: SystemTime,
}

impl Deadline {
    pub fn new(mono: Instant, wall: SystemTime) -> Self {
        Self { mono, wall }
    }

    pub fn passed(self, now: Now) -> bool {
        now.mono >= self.mono || now.wall >= self.wall
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Now {
    pub mono: Instant,
    pub wall: SystemTime,
}

pub struct LiveLink {
    psk: Psk,
    control: Control,
    deadline: Deadline,
}

impl LiveLink {
    pub fn new(psk: Psk, control: Control, deadline: Deadline) -> Self {
        Self {
            psk,
            control,
            deadline,
        }
    }
}

impl fmt::Debug for LiveLink {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_struct("LiveLink")
            .field("control", &self.control)
            .field("deadline", &self.deadline)
            .finish()
    }
}

/// What a host may tell its owner of a dial it refused. The guest is told none of it: every
/// refusal before admission sends it the same [`refusal_frame`](crate::refusal_frame).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuestRefusal {
    /// The id is not one this host holds, including one it turned off. It says only that an
    /// unrecognised id was dialled, never that a link was tried.
    Unknown,
    /// Message 1 opened under the link's key and the link has expired, so whoever dialled held
    /// the whole link, fragment included.
    Expired,
    /// The id is held, but message 1 did not open under its key or did not hold what a guest
    /// sends. Whoever dialled may have seen only the id in a path, so nothing more is said.
    Unproven,
}

/// A held link, live or expired. Only [`Hello::answer`](crate::host::Hello::answer) says which
/// to the owner, once message 1 has opened under its key.
pub struct Judgment {
    pub(crate) psk: Psk,
    control: Control,
    deadline: Deadline,
    pub(crate) expired: bool,
}

impl Judgment {
    pub fn control(&self) -> Control {
        self.control
    }

    pub fn deadline(&self) -> Deadline {
        self.deadline
    }
}

/// `None` is a link the host does not hold, including one it turned off, and is the only
/// refusal made here. A held link is judged whether or not it has expired, because only
/// message 1 opening under its key can show that the dialler held it.
pub fn judge(link: Option<&LiveLink>, now: Now) -> Result<Judgment, GuestRefusal> {
    let link = link.ok_or(GuestRefusal::Unknown)?;
    Ok(Judgment {
        psk: link.psk.clone(),
        control: link.control,
        deadline: link.deadline,
        expired: link.deadline.passed(now),
    })
}
