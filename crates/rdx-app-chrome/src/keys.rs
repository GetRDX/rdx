//! What the session window does with a key before the core sees it, and who has the
//! keyboard: the remote desktop or the pill.
//!
//! Keys arrive as the codes `platform_key` takes: the scan code, plus [`EXTENDED`] for a
//! key with the E0 prefix. These chords belong to the shell. They are typed with the
//! session's shortcut keys ([`ChordModifiers`]): Ctrl+Alt+Shift unless the person chose
//! another pair, and exactly those modifiers, no more and no fewer:
//! - Modifiers+T pins and unpins the pill and moves the keyboard into it or back. It is
//!   consumed here, and the key-up of it never goes to the remote computer, as its key-down
//!   never did.
//! - Modifiers+F switches fullscreen (owner decision), consumed the same way. Its
//!   modifiers went to the remote computer as they went down and go up there as they are let
//!   go.
//! - Modifiers+Escape releases input. The core reads it from the keys reported, so it
//!   is forwarded; the shell must know it too, since an ordinary loss of focus is followed by
//!   input being taken again and this is not ([`InputFocus`]).
//! - Modifiers+Left and Right cycle through the host's displays, and Modifiers+1 to 9
//!   (the number row) choose the display at that place in the host's list ([`DisplayChord`]).
//!   They are consumed here, as the pill chord is.
//! - Tab alone, while input is released, takes input back ("Click or Tab to the desktop to
//!   control").

use std::collections::BTreeSet;

/// In a code, the bit of a key with the E0 prefix.
pub const EXTENDED: u32 = 0x1_0000;

const CONTROL_LEFT: u32 = 0x1d;
const CONTROL_RIGHT: u32 = 0x1d | EXTENDED;
const SHIFT_LEFT: u32 = 0x2a;
const SHIFT_RIGHT: u32 = 0x36;
const ALT_LEFT: u32 = 0x38;
const ALT_RIGHT: u32 = 0x38 | EXTENDED;
const WINDOWS_LEFT: u32 = 0x5b | EXTENDED;
const WINDOWS_RIGHT: u32 = 0x5c | EXTENDED;
const KEY_T: u32 = 0x14;
const KEY_F: u32 = 0x21;
const KEY_M: u32 = 0x32;
const KEY_ESCAPE: u32 = 0x01;
const KEY_TAB: u32 = 0x0f;
const KEY_LEFT: u32 = 0x4b | EXTENDED;
const KEY_RIGHT: u32 = 0x4d | EXTENDED;
/// The scan codes of the number row's 1 to 9 are consecutive.
const KEY_ONE: u32 = 0x02;
const KEY_NINE: u32 = 0x0a;

/// What a display chord asks for. Which display it comes to is the model's to say
/// ([`super::displays::target`]), since it depends on the host's list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisplayChord {
    /// The next selectable display, wrapping from the last to the first.
    Next,
    /// The previous selectable display, wrapping from the first to the last.
    Previous,
    /// The display at this place in the host's list, 1 to 9, 1 being its main display.
    Place(u8),
}

impl DisplayChord {
    /// The chord a key completes, if it completes one, while the chord's modifiers are held.
    fn of(code: u32) -> Option<Self> {
        match code {
            KEY_LEFT => Some(Self::Previous),
            KEY_RIGHT => Some(Self::Next),
            KEY_ONE..=KEY_NINE => u8::try_from(code - KEY_ONE + 1).ok().map(Self::Place),
            _ => None,
        }
    }
}

/// The modifiers the shell's chords are typed with: the session's shortcut keys, by the keys
/// of this keyboard. Control is Control and Alt is Alt.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ChordModifiers {
    /// The standard chords on this platform.
    #[default]
    ControlAltShift,
    ControlAlt,
    ControlShift,
    AltShift,
}

impl ChordModifiers {
    fn required(self) -> Modifiers {
        let (control, alt, shift) = match self {
            Self::ControlAltShift => (true, true, true),
            Self::ControlAlt => (true, true, false),
            Self::ControlShift => (true, false, true),
            Self::AltShift => (false, true, true),
        };
        Modifiers {
            control,
            alt,
            shift,
            windows: false,
        }
    }
}

#[cfg(any(windows, target_os = "linux"))]
impl From<rdx_viewer_core::facade::ShortcutKeys> for ChordModifiers {
    fn from(keys: rdx_viewer_core::facade::ShortcutKeys) -> Self {
        use rdx_viewer_core::facade::ShortcutKeys;
        match keys {
            ShortcutKeys::Standard => Self::ControlAltShift,
            ShortcutKeys::ControlAlt => Self::ControlAlt,
            ShortcutKeys::ControlShift => Self::ControlShift,
            ShortcutKeys::AltShift => Self::AltShift,
        }
    }
}

/// What the shell does with one key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyAction {
    /// Report it to the core. `is_release_chord` marks the key that completes the release
    /// chord, which the shell must remember. `is_repeat` marks a press of a key the core has
    /// been told is down already: the keyboard repeating it.
    Forward {
        is_release_chord: bool,
        is_repeat: bool,
    },
    /// Report nothing: a key-up of a key that was not reported down, or the rest of a key
    /// the shell consumed.
    Swallow,
    /// The pill chord: do not report it.
    PillChord,
    /// The fullscreen chord: do not report it.
    FullscreenChord,
    /// The microphone toggle chord (`ShortcutKeys + M`): swallowed locally, never sent to host.
    MicToggleChord,
    /// A display chord: do not report it.
    DisplayChord(DisplayChord),
    /// Tab took input back: do not report it.
    TakeInput,
}

/// Which keys the remote computer has seen go down, and which modifiers are held. A key-up
/// for any other key stays local.
#[derive(Debug, Default)]
pub struct KeyTracker {
    held: BTreeSet<u32>,
    forwarded: BTreeSet<u32>,
    consumed: BTreeSet<u32>,
    /// Nothing goes to the core while the keyboard belongs to the chrome.
    is_not_forwarding: bool,
    chord: ChordModifiers,
}

impl KeyTracker {
    /// `is_input_released` says that the core reported input as given up.
    pub fn key(&mut self, code: u32, is_down: bool, is_input_released: bool) -> KeyAction {
        if !is_down {
            self.held.remove(&code);
            self.consumed.remove(&code);
            return if self.forwarded.remove(&code) {
                KeyAction::Forward {
                    is_release_chord: false,
                    is_repeat: false,
                }
            } else {
                KeyAction::Swallow
            };
        }
        // The rest of a key the shell consumed, repeated while it is held.
        if self.consumed.contains(&code) {
            return KeyAction::Swallow;
        }
        if is_modifier(code) {
            self.held.insert(code);
            return self.forwarded_key(code, false);
        }
        let held = self.modifiers();
        let is_chord = held == self.chord.required();
        match code {
            KEY_T if is_chord => {
                self.consumed.insert(code);
                KeyAction::PillChord
            }
            KEY_F if is_chord => {
                self.consumed.insert(code);
                KeyAction::FullscreenChord
            }
            KEY_M if is_chord => {
                self.consumed.insert(code);
                KeyAction::MicToggleChord
            }
            KEY_ESCAPE if is_chord => self.forwarded_key(code, true),
            KEY_TAB if is_input_released && held == Modifiers::default() => {
                self.consumed.insert(code);
                KeyAction::TakeInput
            }
            _ => match DisplayChord::of(code).filter(|_| is_chord) {
                Some(chord) => {
                    self.consumed.insert(code);
                    KeyAction::DisplayChord(chord)
                }
                None => self.forwarded_key(code, false),
            },
        }
    }

    fn forwarded_key(&mut self, code: u32, is_release_chord: bool) -> KeyAction {
        if self.is_not_forwarding {
            return KeyAction::Swallow;
        }
        let is_repeat = !self.forwarded.insert(code);
        KeyAction::Forward {
            is_release_chord,
            is_repeat,
        }
    }

    /// The modifiers the chords are typed with, from the session's shortcut keys.
    pub fn set_chord(&mut self, chord: ChordModifiers) {
        self.chord = chord;
    }

    /// Whether keys go to the core. They do not while the keyboard is in the pill: the
    /// modifiers are still followed, for the chord that brings it back.
    pub fn set_forwarding(&mut self, is_forwarding: bool) {
        self.is_not_forwarding = !is_forwarding;
    }

    fn modifiers(&self) -> Modifiers {
        let any = |codes: [u32; 2]| codes.iter().any(|code| self.held.contains(code));
        Modifiers {
            control: any([CONTROL_LEFT, CONTROL_RIGHT]),
            alt: any([ALT_LEFT, ALT_RIGHT]),
            shift: any([SHIFT_LEFT, SHIFT_RIGHT]),
            windows: any([WINDOWS_LEFT, WINDOWS_RIGHT]),
        }
    }

    /// Input was given up: the core put every key up, so none is down any more. The
    /// modifiers may still be held by hand, and so may the key the shell consumed (the
    /// chord's own, repeating): it stays the shell's until it is let go.
    pub fn release_all(&mut self) {
        self.forwarded.clear();
    }

    /// The keyboard came back: what is held now, as the system says, replaces what was
    /// seen. A modifier let go while another window had the keyboard was never seen to go
    /// up, and would otherwise make every later key a chord; a key the shell consumed that
    /// was let go meanwhile would otherwise stay consumed.
    pub fn resync_modifiers(&mut self, held: impl IntoIterator<Item = u32>) {
        self.held = held.into_iter().filter(|code| is_modifier(*code)).collect();
        self.consumed.clear();
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Modifiers {
    control: bool,
    alt: bool,
    shift: bool,
    windows: bool,
}

fn is_modifier(code: u32) -> bool {
    [
        CONTROL_LEFT,
        CONTROL_RIGHT,
        SHIFT_LEFT,
        SHIFT_RIGHT,
        ALT_LEFT,
        ALT_RIGHT,
        WINDOWS_LEFT,
        WINDOWS_RIGHT,
    ]
    .contains(&code)
}

/// What a pill chord asks of the window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChordOutcome {
    /// Tell the pill's machine to toggle its pin.
    pub toggles_pin: bool,
    /// The keyboard goes into the pill; otherwise it goes back to the desktop.
    pub enters_pill: bool,
}

/// Whether the pill is pinned by the chord and whether the keyboard is in it.
#[derive(Debug, Default)]
pub struct PillFocus {
    is_pinned: bool,
    is_inside: bool,
}

impl PillFocus {
    pub fn is_inside(&self) -> bool {
        self.is_inside
    }

    /// The chord pinned the pill, whether or not the keyboard is in it now.
    pub fn is_pinned(&self) -> bool {
        self.is_pinned
    }

    /// The chord was typed. A pill that Escape left pinned is entered again; the chord
    /// unpins it from inside.
    pub fn chord(&mut self) -> ChordOutcome {
        if self.is_pinned && !self.is_inside {
            self.is_inside = true;
            return ChordOutcome {
                toggles_pin: false,
                enters_pill: true,
            };
        }
        self.is_pinned = !self.is_pinned;
        self.is_inside = self.is_pinned;
        ChordOutcome {
            toggles_pin: true,
            enters_pill: self.is_pinned,
        }
    }

    /// Escape inside the pill: the keyboard goes back, the pin stays.
    pub fn escape(&mut self) {
        self.is_inside = false;
    }

    /// The pin and the keyboard both go: whether there was a pin.
    pub fn unpin(&mut self) -> bool {
        self.is_inside = false;
        std::mem::replace(&mut self.is_pinned, false)
    }
}

/// Who may take input again, and when. Input is the lease the window holds on the remote
/// keyboard. Losing the keyboard puts it down; getting the keyboard back takes it up again,
/// unless the person gave it up on purpose with the release chord (then only a click or Tab
/// does), or the keyboard is in the pill.
#[derive(Debug, Default)]
pub struct InputFocus {
    is_released_by_chord: bool,
    is_in_pill: bool,
}

impl InputFocus {
    /// The window got the keyboard: take input unless the chord released it or the pill has
    /// the keyboard.
    pub fn window_got_keyboard(&self) -> bool {
        !self.is_released_by_chord && !self.is_in_pill
    }

    pub fn release_chord_typed(&mut self) {
        self.is_released_by_chord = true;
    }

    /// Input is taken, by a click, by Tab or by the keyboard coming back from the pill.
    pub fn input_taken(&mut self) {
        self.is_released_by_chord = false;
    }

    /// Going fullscreen is an explicit act that takes input, as a click does: it ends the
    /// release chord and the pill's hold on the keyboard. Says whether input is taken, which
    /// needs a presenting session and the window to have the keyboard.
    pub fn fullscreen_entered(&mut self, is_presenting: bool, has_keyboard: bool) -> bool {
        if !is_presenting || !has_keyboard {
            return false;
        }
        self.left_pill();
        true
    }

    pub fn entered_pill(&mut self) {
        self.is_in_pill = true;
    }

    /// The keyboard goes back to the desktop, which takes input.
    pub fn left_pill(&mut self) {
        self.is_in_pill = false;
        self.input_taken();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: u32 = KEY_T;

    fn press(tracker: &mut KeyTracker, code: u32) -> KeyAction {
        tracker.key(code, true, false)
    }

    fn release(tracker: &mut KeyTracker, code: u32) -> KeyAction {
        tracker.key(code, false, false)
    }

    fn forward() -> KeyAction {
        KeyAction::Forward {
            is_release_chord: false,
            is_repeat: false,
        }
    }

    fn repeat() -> KeyAction {
        KeyAction::Forward {
            is_release_chord: false,
            is_repeat: true,
        }
    }

    fn hold(tracker: &mut KeyTracker, modifiers: &[u32]) {
        for code in modifiers {
            assert_eq!(press(tracker, *code), forward());
        }
    }

    #[test]
    fn a_key_that_went_down_is_put_up_once_and_one_that_never_did_stays_local() {
        let mut keys = KeyTracker::default();
        assert_eq!(press(&mut keys, 0x1e), forward());
        assert_eq!(
            press(&mut keys, 0x1e),
            repeat(),
            "a repeat is reported again, as one"
        );
        assert_eq!(release(&mut keys, 0x1e), forward());
        assert_eq!(release(&mut keys, 0x1e), KeyAction::Swallow);
        assert_eq!(
            release(&mut keys, 0x30),
            KeyAction::Swallow,
            "it never went down there"
        );
    }

    #[test]
    fn giving_up_input_leaves_no_key_to_put_up() {
        let mut keys = KeyTracker::default();
        hold(&mut keys, &[CONTROL_LEFT, ALT_LEFT]);
        keys.release_all();
        assert_eq!(release(&mut keys, CONTROL_LEFT), KeyAction::Swallow);
        assert_eq!(release(&mut keys, ALT_LEFT), KeyAction::Swallow);
    }

    #[test]
    fn the_pill_chord_is_control_alt_shift_t_on_either_side_and_nothing_more() {
        for (control, alt, shift) in [
            (CONTROL_LEFT, ALT_LEFT, SHIFT_LEFT),
            (CONTROL_RIGHT, ALT_RIGHT, SHIFT_RIGHT),
            (CONTROL_LEFT, ALT_RIGHT, SHIFT_RIGHT),
        ] {
            let mut keys = KeyTracker::default();
            hold(&mut keys, &[control, alt, shift]);
            assert_eq!(press(&mut keys, T), KeyAction::PillChord);
            assert_eq!(press(&mut keys, T), KeyAction::Swallow, "not repeated");
            assert_eq!(
                release(&mut keys, T),
                KeyAction::Swallow,
                "its release stays local"
            );
        }
        let mut short = KeyTracker::default();
        hold(&mut short, &[CONTROL_LEFT, ALT_LEFT]);
        assert_eq!(press(&mut short, T), forward(), "no shift");
        let mut more = KeyTracker::default();
        hold(
            &mut more,
            &[CONTROL_LEFT, ALT_LEFT, SHIFT_LEFT, WINDOWS_LEFT],
        );
        assert_eq!(press(&mut more, T), forward(), "the Windows key too");
        let mut other = KeyTracker::default();
        hold(&mut other, &[CONTROL_LEFT, ALT_LEFT, SHIFT_LEFT]);
        assert_eq!(press(&mut other, 0x1e), forward(), "another key");
    }

    /// Ctrl+Alt+Shift+F is the shell's fullscreen switch: consumed like the pill chord, so
    /// neither its press, its repeats nor its release reach the remote computer.
    #[test]
    fn the_fullscreen_chord_is_control_alt_shift_f_and_stays_local() {
        let mut keys = KeyTracker::default();
        hold(&mut keys, &[CONTROL_RIGHT, ALT_LEFT, SHIFT_RIGHT]);
        assert_eq!(press(&mut keys, KEY_F), KeyAction::FullscreenChord);
        assert_eq!(press(&mut keys, KEY_F), KeyAction::Swallow, "not repeated");
        assert_eq!(release(&mut keys, KEY_F), KeyAction::Swallow);

        let mut short = KeyTracker::default();
        hold(&mut short, &[CONTROL_LEFT, SHIFT_LEFT]);
        assert_eq!(press(&mut short, KEY_F), forward(), "no Alt: the host's");
    }

    /// ShortcutKeys + M is the viewer's local mic toggle chord: swallowed on press, repeat,
    /// and release so it never reaches the remote host, while plain M or other modifier
    /// combinations forward normally.
    #[test]
    fn the_mic_toggle_chord_matches_shortcut_keys_plus_m_and_stays_local() {
        let mut keys = KeyTracker::default();
        hold(&mut keys, &[CONTROL_LEFT, ALT_RIGHT, SHIFT_LEFT]);
        assert_eq!(press(&mut keys, KEY_M), KeyAction::MicToggleChord);
        assert_eq!(press(&mut keys, KEY_M), KeyAction::Swallow, "not repeated");
        assert_eq!(
            release(&mut keys, KEY_M),
            KeyAction::Swallow,
            "release swallowed"
        );

        let mut custom = KeyTracker::default();
        custom.set_chord(ChordModifiers::ControlAlt);
        hold(&mut custom, &[CONTROL_LEFT, ALT_LEFT]);
        assert_eq!(press(&mut custom, KEY_M), KeyAction::MicToggleChord);
        assert_eq!(release(&mut custom, KEY_M), KeyAction::Swallow);

        let mut plain = KeyTracker::default();
        assert_eq!(press(&mut plain, KEY_M), forward());
        assert_eq!(release(&mut plain, KEY_M), forward());
    }

    /// Ctrl+Alt+Shift with Left, Right or a number-row digit chooses a display and stays
    /// local, like the pill chord: neither the press, its repeats nor its release reach the
    /// remote computer. The same keys without all three modifiers are the host's.
    #[test]
    fn the_display_chords_are_control_alt_shift_with_an_arrow_or_a_digit_and_stay_local() {
        let chords = [
            (KEY_LEFT, DisplayChord::Previous),
            (KEY_RIGHT, DisplayChord::Next),
            (0x02, DisplayChord::Place(1)),
            (0x06, DisplayChord::Place(5)),
            (0x0a, DisplayChord::Place(9)),
        ];
        for (code, chord) in chords {
            let mut keys = KeyTracker::default();
            hold(&mut keys, &[CONTROL_RIGHT, ALT_LEFT, SHIFT_RIGHT]);
            assert_eq!(press(&mut keys, code), KeyAction::DisplayChord(chord));
            assert_eq!(press(&mut keys, code), KeyAction::Swallow, "not repeated");
            assert_eq!(release(&mut keys, code), KeyAction::Swallow, "{code:#x}");
            assert_eq!(
                press(&mut keys, code),
                KeyAction::DisplayChord(chord),
                "typed again"
            );
        }

        for code in [KEY_LEFT, KEY_RIGHT, 0x02] {
            let mut short = KeyTracker::default();
            hold(&mut short, &[CONTROL_LEFT, ALT_LEFT]);
            assert_eq!(press(&mut short, code), forward(), "no shift");
            let mut more = KeyTracker::default();
            hold(
                &mut more,
                &[CONTROL_LEFT, ALT_LEFT, SHIFT_LEFT, WINDOWS_LEFT],
            );
            assert_eq!(press(&mut more, code), forward(), "the Windows key too");
        }
        let mut in_pill = KeyTracker::default();
        in_pill.set_forwarding(false);
        for code in [CONTROL_LEFT, ALT_LEFT, SHIFT_LEFT] {
            assert_eq!(press(&mut in_pill, code), KeyAction::Swallow);
        }
        assert_eq!(
            press(&mut in_pill, KEY_RIGHT),
            KeyAction::DisplayChord(DisplayChord::Next),
            "the pill having the keyboard does not stop it"
        );
        // The number row's neighbours and the keypad's keys are not the chords' digits.
        for code in [0x01, 0x0b, 0x4b, 0x4d, 0x4f] {
            let mut keys = KeyTracker::default();
            hold(&mut keys, &[CONTROL_LEFT, ALT_LEFT, SHIFT_LEFT]);
            assert!(
                !matches!(press(&mut keys, code), KeyAction::DisplayChord(_)),
                "{code:#x}"
            );
        }
    }

    /// Every chord is typed with exactly the session's shortcut keys: the pair chosen and
    /// nothing else, whether it is a pair or all three. The standard three do not make a
    /// chord of the pair, and the pair does not make one of the three.
    #[test]
    fn the_chords_are_typed_with_exactly_the_chosen_shortcut_keys() {
        let chosen = [
            (
                ChordModifiers::ControlAltShift,
                vec![CONTROL_LEFT, ALT_LEFT, SHIFT_LEFT],
            ),
            (ChordModifiers::ControlAlt, vec![CONTROL_LEFT, ALT_RIGHT]),
            (
                ChordModifiers::ControlShift,
                vec![CONTROL_RIGHT, SHIFT_LEFT],
            ),
            (ChordModifiers::AltShift, vec![ALT_LEFT, SHIFT_RIGHT]),
        ];
        let chords = [
            (KEY_T, KeyAction::PillChord),
            (KEY_F, KeyAction::FullscreenChord),
            (KEY_LEFT, KeyAction::DisplayChord(DisplayChord::Previous)),
            (KEY_RIGHT, KeyAction::DisplayChord(DisplayChord::Next)),
            (0x03, KeyAction::DisplayChord(DisplayChord::Place(2))),
        ];
        let escape = KeyAction::Forward {
            is_release_chord: true,
            is_repeat: false,
        };
        for (chord, held) in &chosen {
            for (code, action) in chords {
                let mut keys = KeyTracker::default();
                keys.set_chord(*chord);
                hold(&mut keys, held);
                assert_eq!(press(&mut keys, code), action, "{chord:?} {code:#x}");
            }
            let mut keys = KeyTracker::default();
            keys.set_chord(*chord);
            hold(&mut keys, held);
            assert_eq!(press(&mut keys, KEY_ESCAPE), escape, "{chord:?} release");

            for (other, other_held) in &chosen {
                if other == chord {
                    continue;
                }
                let mut keys = KeyTracker::default();
                keys.set_chord(*chord);
                hold(&mut keys, other_held);
                assert_eq!(
                    press(&mut keys, KEY_T),
                    forward(),
                    "{chord:?} with {other:?}"
                );
                assert_eq!(
                    press(&mut keys, KEY_ESCAPE),
                    KeyAction::Forward {
                        is_release_chord: false,
                        is_repeat: false
                    },
                    "{chord:?} with {other:?} does not release"
                );
            }
        }
    }

    #[test]
    fn a_modifier_let_go_before_the_chord_is_not_held() {
        let mut keys = KeyTracker::default();
        hold(&mut keys, &[CONTROL_LEFT, ALT_LEFT, SHIFT_LEFT]);
        assert_eq!(release(&mut keys, SHIFT_LEFT), forward());
        assert_eq!(press(&mut keys, T), forward());
    }

    /// The window sees keys only while it has the keyboard: a modifier let go in another
    /// window is never seen to go up, and the system's word on what is held replaces it.
    #[test]
    fn a_modifier_let_go_while_another_window_had_the_keyboard_is_not_held_on_return() {
        let mut keys = KeyTracker::default();
        hold(&mut keys, &[CONTROL_LEFT, ALT_LEFT, SHIFT_LEFT]);
        keys.release_all();
        keys.resync_modifiers([CONTROL_LEFT, ALT_LEFT]);
        assert_eq!(press(&mut keys, T), forward(), "shift is not held any more");
        keys.resync_modifiers([CONTROL_LEFT, ALT_LEFT, SHIFT_LEFT, 0x1e]);
        keys.release_all();
        assert_eq!(press(&mut keys, 0x30), forward());
        keys.release_all();
        assert_eq!(
            release(&mut keys, ALT_LEFT),
            KeyAction::Swallow,
            "the core put it up when input was given up"
        );
        keys.resync_modifiers([CONTROL_LEFT, ALT_LEFT, SHIFT_LEFT]);
        assert_eq!(
            press(&mut keys, KEY_ESCAPE),
            KeyAction::Forward {
                is_release_chord: true,
                is_repeat: false
            },
            "held by hand across the release, and still a chord"
        );
    }

    #[test]
    fn while_the_keyboard_is_in_the_chrome_nothing_is_forwarded_but_the_chord_still_counts() {
        let mut keys = KeyTracker::default();
        keys.set_forwarding(false);
        for code in [CONTROL_LEFT, ALT_LEFT, SHIFT_LEFT] {
            assert_eq!(press(&mut keys, code), KeyAction::Swallow);
        }
        assert_eq!(press(&mut keys, 0x1e), KeyAction::Swallow);
        assert_eq!(press(&mut keys, T), KeyAction::PillChord);
        keys.set_forwarding(true);
        assert_eq!(
            release(&mut keys, 0x1e),
            KeyAction::Swallow,
            "it never went down there"
        );
        assert_eq!(press(&mut keys, 0x30), forward());
        assert_eq!(release(&mut keys, 0x30), forward());
    }

    /// Entering the pill gives input up, which must not make the chord's own key, still held
    /// and repeating, a second chord.
    #[test]
    fn the_chords_key_repeating_after_input_was_given_up_is_not_a_second_chord() {
        let mut keys = KeyTracker::default();
        hold(&mut keys, &[CONTROL_LEFT, ALT_LEFT, SHIFT_LEFT]);
        assert_eq!(press(&mut keys, T), KeyAction::PillChord);
        keys.release_all();
        assert_eq!(
            press(&mut keys, T),
            KeyAction::Swallow,
            "the keyboard repeats it"
        );
        assert_eq!(release(&mut keys, T), KeyAction::Swallow);
        assert_eq!(press(&mut keys, T), KeyAction::PillChord, "typed again");

        // Let go while another window had the keyboard: it is not held back from the desktop.
        keys.release_all();
        keys.resync_modifiers([]);
        assert_eq!(press(&mut keys, T), forward());
    }

    #[test]
    fn the_release_chord_is_forwarded_and_marked() {
        let mut keys = KeyTracker::default();
        hold(&mut keys, &[CONTROL_LEFT, ALT_LEFT, SHIFT_LEFT]);
        assert_eq!(
            press(&mut keys, KEY_ESCAPE),
            KeyAction::Forward {
                is_release_chord: true,
                is_repeat: false
            }
        );
        assert_eq!(release(&mut keys, KEY_ESCAPE), forward());
        let mut less = KeyTracker::default();
        hold(&mut less, &[CONTROL_LEFT, ALT_LEFT]);
        assert_eq!(
            press(&mut less, KEY_ESCAPE),
            forward(),
            "Escape goes remote"
        );
    }

    #[test]
    fn tab_takes_input_only_alone_and_only_while_it_is_released() {
        let mut keys = KeyTracker::default();
        assert_eq!(keys.key(KEY_TAB, true, true), KeyAction::TakeInput);
        assert_eq!(
            keys.key(KEY_TAB, false, true),
            KeyAction::Swallow,
            "never went down there"
        );
        assert_eq!(keys.key(KEY_TAB, true, false), forward(), "input is live");
        assert_eq!(keys.key(KEY_TAB, false, false), forward());

        let mut held = KeyTracker::default();
        hold(&mut held, &[ALT_LEFT]);
        assert_eq!(
            held.key(KEY_TAB, true, true),
            forward(),
            "Alt+Tab is the host's"
        );
    }

    #[test]
    fn the_chord_pins_and_enters_then_unpins_and_leaves() {
        let mut pill = PillFocus::default();
        assert_eq!(
            pill.chord(),
            ChordOutcome {
                toggles_pin: true,
                enters_pill: true
            }
        );
        assert!(pill.is_inside());
        assert_eq!(
            pill.chord(),
            ChordOutcome {
                toggles_pin: true,
                enters_pill: false
            }
        );
        assert!(!pill.is_inside());
    }

    /// Escape returns to the desktop and leaves the pill pinned; the chord then enters it
    /// again without unpinning, and only from inside does the chord unpin.
    #[test]
    fn a_pill_that_escape_left_pinned_is_entered_again_by_the_chord() {
        let mut pill = PillFocus::default();
        pill.chord();
        pill.escape();
        assert!(!pill.is_inside());
        assert_eq!(
            pill.chord(),
            ChordOutcome {
                toggles_pin: false,
                enters_pill: true
            }
        );
        assert!(pill.is_inside());
    }

    /// One application's window keeps no pill pinned behind the person: Escape or a click
    /// into the application unpins it, from inside or not, and says whether there was a pin
    /// to take down; a pill opened again after that is entered again.
    #[test]
    fn unpinning_takes_the_pin_and_the_keyboard_and_says_whether_there_was_one() {
        let mut pill = PillFocus::default();
        assert!(!pill.unpin(), "nothing pinned");
        pill.chord();
        assert!(pill.unpin());
        assert!(!pill.is_pinned());
        assert!(!pill.is_inside());
        pill.chord();
        pill.escape();
        assert!(pill.unpin(), "pinned with the keyboard out");
        assert_eq!(
            pill.chord(),
            ChordOutcome {
                toggles_pin: true,
                enters_pill: true
            }
        );
    }

    #[test]
    fn an_ordinary_loss_of_the_keyboard_is_followed_by_taking_input_again() {
        let focus = InputFocus::default();
        assert!(focus.window_got_keyboard());
    }

    #[test]
    fn after_the_release_chord_only_taking_input_retakes_it_not_the_keyboard_coming_back() {
        let mut focus = InputFocus::default();
        focus.release_chord_typed();
        assert!(
            !focus.window_got_keyboard(),
            "Alt+Tab away and back is not a click"
        );
        focus.input_taken();
        assert!(focus.window_got_keyboard());
    }

    #[test]
    fn the_keyboard_in_the_pill_is_not_taken_by_the_window_and_comes_back_taking_input() {
        let mut focus = InputFocus::default();
        focus.entered_pill();
        assert!(!focus.window_got_keyboard());
        focus.release_chord_typed();
        focus.left_pill();
        assert!(
            focus.window_got_keyboard(),
            "leaving the pill gives the keyboard to the desktop, which takes input"
        );
    }

    #[test]
    fn going_fullscreen_takes_input_even_after_the_release_chord_or_from_the_pill() {
        let mut focus = InputFocus::default();
        focus.release_chord_typed();
        focus.entered_pill();
        assert!(!focus.fullscreen_entered(false, true), "not presenting");
        assert!(
            !focus.fullscreen_entered(true, false),
            "window lacks the keyboard"
        );
        assert!(
            !focus.window_got_keyboard(),
            "a refused take changes nothing"
        );
        assert!(focus.fullscreen_entered(true, true));
        assert!(focus.window_got_keyboard());
    }
}
