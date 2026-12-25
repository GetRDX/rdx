//! The wait of a command that saved a host setting for the running host's word on it.
//!
//! A host that goes by a saved setting while it runs says in its report what it went by,
//! and a command that saved the setting reads that report until the word that confirms the
//! save is there, or the time for it has passed. `rdx host lan on|off` and `rdx host media
//! inside-tailscale on|off` wait by this one rule; what each word means is theirs.
use crate::host_access::rule::REPORT_WAIT;
use std::time::Duration;

/// How long a command waits for the running host to confirm the setting it saved. The host
/// reads its settings each second. What it then has to do can take longer, and then the
/// command says that nothing was confirmed.
pub const CONFIRM_WAIT: Duration = Duration::from_secs(5);
pub const POLL: Duration = Duration::from_millis(100);
/// How long a confirming word that may be older than the save has to stay before it is
/// believed. A host goes by a read of a setting that took up to three seconds, so one that
/// began before the save can still turn the host the other way until then, and the host's
/// report says so a pass of its loop later.
pub const PREDATING_WAIT: Duration = Duration::from_millis(3500);

/// What one read of the running host's report says about the setting that was saved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Heard {
    /// No host runs: there is nothing to wait for.
    NoHost,
    /// The host's word is the one that says the saved setting is in effect in it.
    Confirms,
    /// The host goes by the setting and says another word.
    Another,
    /// Nothing says what the host does: it did not say which one it is, or its report
    /// cannot be read. It may go by the setting.
    Unknown,
    /// The host's report can be read and has no word on the setting, names another host or
    /// is missing: a host that does not go by the setting while it runs.
    Silent,
}

/// The wait of a command for the running host's word on the setting it saved.
///
/// Nothing in the report says which setting the host last went by. So the word that
/// confirms the change can be one the host said before it read this setting: its report
/// still says the word from before a switch that it is only now going by, when another
/// command, or a key in the interface, saves the earlier setting again. Taken at the first
/// read, that word would have the command say that the host did what it is a moment away
/// from undoing. Only a save that changed the setting can meet such a word: saved over the
/// same setting, the host has nothing to turn.
///
/// The command therefore reads the report once before it saves. A report that said another
/// word of this host then has the confirming word from after that read, so it is taken for
/// the host's answer to the save, and a host that answers within its second is not held
/// back for the whole of [`PREDATING_WAIT`]. That is no proof: the host saves its report
/// beside its loop, so a word it owes to a read from before an earlier switch can land
/// between the two reads here. That takes a third switch at the same moment and a report
/// save that is slow, and the host goes by this save at its next read.
pub struct Wait {
    /// Whether a confirming word may be older than the save: the save changed the setting,
    /// and the report has said no other word since just before it.
    may_predate: bool,
}

impl Wait {
    /// The wait after a save, where `has_changed` is whether that changed the setting and
    /// `before` is what the report said of the host that answers now when it was read just
    /// before the save.
    pub fn new(has_changed: bool, before: Heard) -> Self {
        Self {
            may_predate: has_changed && before != Heard::Another,
        }
    }

    /// Takes one read of the host's report, `waited` after the first. Whether it is what
    /// the command says. A report that says another word shows the host at work on the
    /// change, so the confirming word after it is the host's answer. The confirming word is
    /// taken at once unless it may be older than the save: then only once it has stayed for
    /// [`PREDATING_WAIT`]. Any other word of a host that goes by the setting, or a report
    /// that cannot be read, is taken only when the wait is over. A host answers on its
    /// control channel a moment before it has saved its report, so one without a word to
    /// go by is given the time to save it.
    pub fn is_over(&mut self, heard: Heard, waited: Duration) -> bool {
        match heard {
            Heard::NoHost => true,
            Heard::Confirms => !self.may_predate || waited >= PREDATING_WAIT,
            Heard::Another => {
                self.may_predate = false;
                waited >= CONFIRM_WAIT
            }
            Heard::Unknown => waited >= CONFIRM_WAIT,
            Heard::Silent => waited >= REPORT_WAIT,
        }
    }
}
