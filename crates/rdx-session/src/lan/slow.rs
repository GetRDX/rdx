//! What ran late in the work that keeps the approvals of LAN sessions up, for a host's own
//! output: an approval that lapsed, a store command that waited or ran long, an answer of the
//! system that came slowly. A session's approval is renewed a second before it ends, so work
//! that takes a good part of that second is noted. Nothing here names an address or a device.
//! The lines wait until the host takes them; a process that never does keeps the latest few.
use std::{collections::VecDeque, sync::Mutex, time::Duration};

/// Work that takes at least this long is noted.
pub const SLOW: Duration = Duration::from_millis(250);
/// The most lines that wait to be taken.
const KEPT: usize = 32;

/// The lines that wait to be taken, oldest first, each with whether it says that an approval
/// lapsed.
struct Held(VecDeque<(String, bool)>);

impl Held {
    const fn new() -> Self {
        Self(VecDeque::new())
    }

    /// Keeps `line`, in the place of the oldest when too many wait.
    fn note(&mut self, line: String, is_lapse: bool) {
        if self.0.len() >= KEPT {
            self.0.pop_front();
        }
        self.0.push_back((line, is_lapse));
    }

    fn take_on_lapse(&mut self) -> Vec<String> {
        if !self.0.iter().any(|(_, is_lapse)| *is_lapse) {
            return Vec::new();
        }
        self.0.drain(..).map(|(line, _)| line).collect()
    }
}

static HELD: Mutex<Held> = Mutex::new(Held::new());

fn hold(line: String, is_lapse: bool) {
    if let Ok(mut held) = HELD.lock() {
        held.note(line, is_lapse);
    }
}

/// Keeps `line`, which says what ran late, until an approval lapses.
pub fn note(line: String) {
    hold(line, false);
}

/// Keeps `line`, which says that an approval lapsed and why.
pub(crate) fn note_lapse(line: String) {
    hold(line, true);
}

/// Keeps the line `line` makes where work `took` at least [`SLOW`]. Only a host's listener and
/// store time their work.
#[cfg(feature = "host")]
pub(crate) fn note_if_slow(took: Duration, line: impl FnOnce() -> String) {
    if took >= SLOW {
        note(line());
    }
}

/// The lines kept, oldest first, once one of them says that an approval lapsed; none before.
pub fn take_on_lapse() -> Vec<String> {
    HELD.lock()
        .map(|mut held| held.take_on_lapse())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A host that is slow to hear from its system without any approval lapsing says
    /// nothing of it: what ran late is said only to explain a lapse, and then all of it.
    #[test]
    fn what_ran_late_is_given_only_with_a_lapse_and_then_in_order() {
        let mut held = Held::new();
        held.note("slow answer".into(), false);
        assert!(held.take_on_lapse().is_empty());
        held.note("slow store".into(), false);
        held.note("lapsed".into(), true);
        assert_eq!(
            held.take_on_lapse(),
            ["slow answer", "slow store", "lapsed"]
        );
        assert!(held.take_on_lapse().is_empty());
    }
}
