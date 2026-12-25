//! What one clipboard chord does in a session that syncs its clipboard. Sans-IO: the caller
//! supplies whether the session syncs and what it settled, and nothing here reads a file or
//! a clipboard.

use rdx_input::viewer::ClipboardChord;

/// How long a copy or a cut waits for the host's clipboard to change. Below the paste hold's
/// second, so that a paste right after a copy that changed nothing is still sent.
pub const COPY_WAIT_MS: u16 = 500;

/// Whether this session can move a clipboard, and whether it may ask the host if its
/// clipboard changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reach {
    pub clipboard: bool,
    pub keys: bool,
}

/// What the caller does with a chord, a change of the setting, or a loss of focus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeysStep {
    Nothing,
    /// Send this computer's clipboard, then [`KeysPolicy::release`].
    Send,
    /// Ask the host for its clipboard only if it changed, waiting at most `wait_ms`.
    Pull {
        wait_ms: u16,
    },
    /// Ask the platform for clipboard access. Once a session, the first time sync is
    /// turned on in it.
    Access,
}

/// Whether a held paste key is sent on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Release {
    Forward,
    DropPaste,
}

/// How a paste's move ended, as the policy needs it. The caller maps the engine's status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoveOutcome {
    Success,
    Unchanged,
    NothingToMove,
    Failed,
}

/// Decides chords for one session. `set_sync` may be called again with the same value: the
/// second call changes nothing.
pub struct KeysPolicy {
    sync: bool,
    reach: Reach,
    /// A copy or a cut is waiting, so leaving the view pulls once more.
    armed: bool,
    /// `set_sync(true)` has already returned [`KeysStep::Access`].
    gave_access: bool,
}

impl KeysPolicy {
    pub fn new(sync: bool, reach: Reach) -> Self {
        Self {
            sync,
            reach,
            armed: false,
            gave_access: false,
        }
    }

    pub fn sync(&self) -> bool {
        self.sync
    }

    /// A chord went down. Without sync it only goes to the host.
    pub fn chord(&mut self, chord: ClipboardChord) -> KeysStep {
        if !self.sync {
            return KeysStep::Nothing;
        }
        match chord {
            ClipboardChord::Paste if self.reach.clipboard => KeysStep::Send,
            ClipboardChord::Copy | ClipboardChord::Cut if self.reach.keys => {
                self.armed = true;
                KeysStep::Pull {
                    wait_ms: COPY_WAIT_MS,
                }
            }
            _ => KeysStep::Nothing,
        }
    }

    /// The person turned sync on or off in the session. The first time it is turned on in a
    /// session the platform is asked for access, once.
    pub fn set_sync(&mut self, sync: bool) -> KeysStep {
        if self.sync == sync {
            return KeysStep::Nothing;
        }
        self.sync = sync;
        if !sync {
            self.armed = false;
            return KeysStep::Nothing;
        }
        if self.gave_access {
            KeysStep::Nothing
        } else {
            self.gave_access = true;
            KeysStep::Access
        }
    }

    /// The view lost focus. An armed copy is pulled once more, with no wait.
    pub fn focus_lost(&mut self) -> KeysStep {
        if self.sync && self.armed && self.reach.keys {
            self.armed = false;
            KeysStep::Pull { wait_ms: 0 }
        } else {
            KeysStep::Nothing
        }
    }

    /// Whether the held paste key goes on. A failure drops it.
    pub fn release(outcome: MoveOutcome) -> Release {
        match outcome {
            MoveOutcome::Success | MoveOutcome::Unchanged | MoveOutcome::NothingToMove => {
                Release::Forward
            }
            MoveOutcome::Failed => Release::DropPaste,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BOTH: Reach = Reach {
        clipboard: true,
        keys: true,
    };

    /// Without sync no chord moves anything. Turning sync on asks for access once a
    /// session, and turning it on again or off asks nothing.
    #[test]
    fn without_sync_no_chord_moves_and_turning_it_on_asks_for_access_once() {
        let mut policy = KeysPolicy::new(false, BOTH);
        for chord in [
            ClipboardChord::Copy,
            ClipboardChord::Cut,
            ClipboardChord::Paste,
        ] {
            assert_eq!(policy.chord(chord), KeysStep::Nothing);
        }
        assert_eq!(policy.focus_lost(), KeysStep::Nothing);
        assert_eq!(policy.set_sync(true), KeysStep::Access);
        assert_eq!(policy.set_sync(true), KeysStep::Nothing);
        assert_eq!(
            policy.chord(ClipboardChord::Copy),
            KeysStep::Pull {
                wait_ms: COPY_WAIT_MS
            }
        );
        assert_eq!(policy.set_sync(false), KeysStep::Nothing);
        assert_eq!(
            policy.focus_lost(),
            KeysStep::Nothing,
            "turning sync off disarms a copy"
        );
        assert_eq!(
            policy.set_sync(true),
            KeysStep::Nothing,
            "access was asked for already"
        );
        assert!(policy.sync());
    }

    /// A paste is forwarded only after the move succeeded, the text was unchanged, or there
    /// was nothing to move. A failure drops it.
    #[test]
    fn a_paste_is_forwarded_only_for_a_move_and_a_failure_drops_it() {
        assert_eq!(KeysPolicy::release(MoveOutcome::Success), Release::Forward);
        assert_eq!(
            KeysPolicy::release(MoveOutcome::Unchanged),
            Release::Forward
        );
        assert_eq!(
            KeysPolicy::release(MoveOutcome::NothingToMove),
            Release::Forward
        );
        assert_eq!(KeysPolicy::release(MoveOutcome::Failed), Release::DropPaste);

        let mut syncing = KeysPolicy::new(true, BOTH);
        assert_eq!(syncing.chord(ClipboardChord::Paste), KeysStep::Send);
        assert_eq!(
            syncing.chord(ClipboardChord::Copy),
            KeysStep::Pull {
                wait_ms: COPY_WAIT_MS
            }
        );
        assert_eq!(syncing.focus_lost(), KeysStep::Pull { wait_ms: 0 });
        assert_eq!(syncing.focus_lost(), KeysStep::Nothing, "pulled once");
    }

    /// A host that cannot say whether its clipboard changed is never asked so: a copy only
    /// goes to it.
    #[test]
    fn a_copy_pulls_only_from_a_host_that_settled_clipboard_keys() {
        let mut policy = KeysPolicy::new(
            true,
            Reach {
                clipboard: true,
                keys: false,
            },
        );
        assert_eq!(policy.chord(ClipboardChord::Copy), KeysStep::Nothing);
        assert_eq!(policy.focus_lost(), KeysStep::Nothing);
        assert_eq!(policy.chord(ClipboardChord::Paste), KeysStep::Send);
    }
}
