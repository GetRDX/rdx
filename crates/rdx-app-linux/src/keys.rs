//! What the session view does with each key, by its evdev code (`KEY_*`: GDK's hardware
//! keycode less 8, on X11 and Wayland alike), before the core's `platform_key` maps it.
//!
//! Every key goes to the core while the view has the keyboard, whether or not input is being
//! sent: the core reads the release chord (the session's shortcut keys and Escape) from them
//! and gives input up, and Escape alone goes to the host. The shell's own part is small: a
//! press of a key that is down already is the keyboard repeating it; after the release chord a
//! click or Tab takes input back, and Tab is then not sent; and a window that gets the keyboard
//! back takes input again unless the release chord gave it up. The pill and its chords come
//! with the pill.

use std::collections::BTreeSet;

const KEY_ESC: u32 = 1;
const KEY_1: u32 = 2;
const KEY_9: u32 = 10;
const KEY_TAB: u32 = 15;
const KEY_T: u32 = 20;
const KEY_LEFTCTRL: u32 = 29;
const KEY_F: u32 = 33;
const KEY_LEFTSHIFT: u32 = 42;
pub const KEY_M: u32 = 50;
const KEY_RIGHTSHIFT: u32 = 54;
const KEY_LEFTALT: u32 = 56;
const KEY_RIGHTCTRL: u32 = 97;
const KEY_RIGHTALT: u32 = 100;
const KEY_LEFT: u32 = 105;
const KEY_RIGHT: u32 = 106;
const KEY_LEFTMETA: u32 = 125;
const KEY_RIGHTMETA: u32 = 126;

/// GDK's hardware keycode as the evdev code: XKB numbers keys from 8. None for a keycode
/// below that, which names no key.
pub fn evdev_code(keycode: u32) -> Option<u32> {
    keycode.checked_sub(8)
}

/// The modifiers of the session's own chords (`ShortcutKeys`), which the release chord is
/// Escape with.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ChordModifiers {
    /// Control, Alt and Shift.
    #[default]
    Standard,
    ControlAlt,
    ControlShift,
    AltShift,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Modifiers {
    control: bool,
    alt: bool,
    shift: bool,
    meta: bool,
}

impl ChordModifiers {
    /// Whether `held` completes the chord with Escape, as the core reads it
    /// (`rdx_input::viewer`'s keyboard): the standard chord whatever Meta does, a chord of two
    /// with exactly its pair and nothing else held.
    fn is_held(self, held: Modifiers) -> bool {
        let Modifiers {
            control,
            alt,
            shift,
            meta,
        } = held;
        match self {
            Self::Standard => control && alt && shift && !meta,
            Self::ControlAlt => control && alt && !shift && !meta,
            Self::ControlShift => control && shift && !alt && !meta,
            Self::AltShift => alt && shift && !control && !meta,
        }
    }
}

/// Which host display a local `ShortcutKeys + Left/Right/1..9` chord asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisplayChord {
    Previous,
    Next,
    /// 1-based place in the host's display list.
    Place(u8),
}

/// What the view does with one key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyAction {
    /// Report it to the core. `is_release_chord` marks the Escape that completes the release
    /// chord; `is_repeat` a press of a key the core was told is down already.
    Forward {
        is_release_chord: bool,
        is_repeat: bool,
    },
    /// Report nothing: the release of a key the core was not told of, or the rest of Tab.
    Swallow,
    /// Tab took input back: report nothing of it.
    TakeInput,
    /// The microphone toggle / Hold-to-Talk chord (`ShortcutKeys + M`): swallowed locally,
    /// never sent to the host.
    MicToggleChord,
    /// The toolbar pin chord (`ShortcutKeys + T`): swallowed locally.
    PillChord,
    /// The fullscreen toggle chord (`ShortcutKeys + F`): swallowed locally.
    FullscreenChord,
    /// A display-switch chord (`ShortcutKeys + Left/Right/1..9`): swallowed locally.
    DisplayChord(DisplayChord),
}

fn local_chord(code: u32) -> Option<KeyAction> {
    match code {
        KEY_M => Some(KeyAction::MicToggleChord),
        KEY_T => Some(KeyAction::PillChord),
        KEY_F => Some(KeyAction::FullscreenChord),
        KEY_LEFT => Some(KeyAction::DisplayChord(DisplayChord::Previous)),
        KEY_RIGHT => Some(KeyAction::DisplayChord(DisplayChord::Next)),
        KEY_1..=KEY_9 => Some(KeyAction::DisplayChord(DisplayChord::Place(
            (code - KEY_1 + 1) as u8,
        ))),
        _ => None,
    }
}

/// Which keys the host has seen go down, and which modifiers are held.
#[derive(Debug, Default)]
pub struct KeyTracker {
    held: BTreeSet<u32>,
    forwarded: BTreeSet<u32>,
    consumed: BTreeSet<u32>,
    chord: ChordModifiers,
}

impl KeyTracker {
    /// `is_input_released` says that the core reported input as given up.
    pub fn key(&mut self, code: u32, is_down: bool, is_input_released: bool) -> KeyAction {
        if !is_down {
            self.held.remove(&code);
            self.consumed.remove(&code);
            return if self.forwarded.remove(&code) {
                Self::forward(false, false)
            } else {
                KeyAction::Swallow
            };
        }
        // The rest of a key the shell took, repeated while it is held.
        if self.consumed.contains(&code) {
            return KeyAction::Swallow;
        }
        if is_modifier(code) {
            self.held.insert(code);
        }
        let held = self.modifiers();
        match code {
            KEY_TAB if is_input_released && held == Modifiers::default() => {
                self.consumed.insert(code);
                KeyAction::TakeInput
            }
            _ => {
                if self.chord.is_held(held) {
                    if let Some(action) = local_chord(code) {
                        self.consumed.insert(code);
                        return action;
                    }
                }
                let is_release_chord = code == KEY_ESC && self.chord.is_held(held);
                let is_repeat = !self.forwarded.insert(code);
                Self::forward(is_release_chord, is_repeat)
            }
        }
    }

    fn forward(is_release_chord: bool, is_repeat: bool) -> KeyAction {
        KeyAction::Forward {
            is_release_chord,
            is_repeat,
        }
    }

    pub fn set_chord(&mut self, chord: ChordModifiers) {
        self.chord = chord;
    }

    /// Whether a press of `code` would take input back when input is released (plain Tab,
    /// not repeating a consumed Tab, with no modifier held).
    pub fn would_take_input(&self, code: u32) -> bool {
        code == KEY_TAB
            && !self.consumed.contains(&code)
            && self.modifiers() == Modifiers::default()
    }

    /// Whether a press of `code` completes any local session chord (`ShortcutKeys` + M/T/F/Left/Right/1..9).
    pub fn would_trigger_local_chord(&self, code: u32) -> bool {
        !self.consumed.contains(&code)
            && self.chord.is_held(self.modifiers())
            && local_chord(code).is_some()
    }

    /// Whether `code` was already consumed locally (e.g. a held `Tab` or `ShortcutKeys + M`
    /// chord whose auto-repeats must also be swallowed while input is released).
    pub fn is_consumed(&self, code: u32) -> bool {
        self.consumed.contains(&code)
    }

    /// Follows a modifier key that GTK kept locally (on a card, popover, or while released)
    /// without marking the key as forwarded to the host.
    pub fn track_modifier(&mut self, code: u32, is_down: bool) {
        if is_modifier(code) {
            if is_down {
                self.held.insert(code);
            } else {
                self.held.remove(&code);
            }
        }
    }

    /// Input was given up: the core put every key up, so none is down on the host.
    pub fn release_all(&mut self) {
        self.forwarded.clear();
    }

    /// The window lost the keyboard: what is held now is not seen to go up, so nothing is
    /// taken to be held.
    pub fn keyboard_lost(&mut self) {
        self.held.clear();
        self.consumed.clear();
        self.forwarded.clear();
    }

    fn modifiers(&self) -> Modifiers {
        let any = |codes: [u32; 2]| codes.iter().any(|code| self.held.contains(code));
        Modifiers {
            control: any([KEY_LEFTCTRL, KEY_RIGHTCTRL]),
            alt: any([KEY_LEFTALT, KEY_RIGHTALT]),
            shift: any([KEY_LEFTSHIFT, KEY_RIGHTSHIFT]),
            meta: any([KEY_LEFTMETA, KEY_RIGHTMETA]),
        }
    }
}

fn is_modifier(code: u32) -> bool {
    [
        KEY_LEFTCTRL,
        KEY_RIGHTCTRL,
        KEY_LEFTSHIFT,
        KEY_RIGHTSHIFT,
        KEY_LEFTALT,
        KEY_RIGHTALT,
        KEY_LEFTMETA,
        KEY_RIGHTMETA,
    ]
    .contains(&code)
}

/// Whether getting the keyboard back takes input: not after the release chord gave it up,
/// until a click or Tab takes it.
#[derive(Debug, Default)]
pub struct InputFocus {
    is_released_by_chord: bool,
}

impl InputFocus {
    pub fn window_got_keyboard(&self) -> bool {
        !self.is_released_by_chord
    }

    pub fn release_chord_typed(&mut self) {
        self.is_released_by_chord = true;
    }

    /// Input is taken, by a click or by Tab.
    pub fn input_taken(&mut self) {
        self.is_released_by_chord = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY_A: u32 = 30;
    const DOWN: bool = true;
    const UP: bool = false;
    const HELD: bool = false;
    const RELEASED: bool = true;

    fn forward(is_release_chord: bool, is_repeat: bool) -> KeyAction {
        KeyAction::Forward {
            is_release_chord,
            is_repeat,
        }
    }

    #[test]
    fn a_key_pressed_again_before_it_is_let_go_is_a_repeat() {
        let mut keys = KeyTracker::default();
        assert_eq!(evdev_code(38), Some(KEY_A));
        assert_eq!(evdev_code(7), None);
        assert_eq!(keys.key(KEY_A, DOWN, HELD), forward(false, false));
        assert_eq!(keys.key(KEY_A, DOWN, HELD), forward(false, true));
        assert_eq!(keys.key(KEY_A, UP, HELD), forward(false, false));
        assert_eq!(
            keys.key(KEY_A, UP, HELD),
            KeyAction::Swallow,
            "it went up already"
        );

        // Once input is given up the host has every key up: a release then is not sent.
        keys.key(KEY_A, DOWN, HELD);
        keys.release_all();
        assert_eq!(keys.key(KEY_A, UP, RELEASED), KeyAction::Swallow);
        // The keyboard lost and back: a press is a press again.
        keys.key(KEY_A, DOWN, HELD);
        keys.keyboard_lost();
        assert_eq!(keys.key(KEY_A, DOWN, HELD), forward(false, false));
    }

    /// After the release chord, Tab with no modifier takes input back and none of it reaches
    /// the host; at any other time Tab is the host's.
    #[test]
    fn tab_takes_input_back_only_while_input_is_released() {
        let mut keys = KeyTracker::default();
        assert_eq!(keys.key(KEY_TAB, DOWN, RELEASED), KeyAction::TakeInput);
        assert_eq!(
            keys.key(KEY_TAB, DOWN, HELD),
            KeyAction::Swallow,
            "its repeat"
        );
        assert_eq!(keys.key(KEY_TAB, UP, HELD), KeyAction::Swallow);
        assert_eq!(keys.key(KEY_TAB, DOWN, HELD), forward(false, false));
        assert_eq!(keys.key(KEY_TAB, UP, HELD), forward(false, false));
        keys.key(KEY_LEFTCTRL, DOWN, RELEASED);
        assert_eq!(keys.key(KEY_TAB, DOWN, RELEASED), forward(false, false));
    }

    /// Escape completes the release chord as the core reads it (`rdx_input::viewer`): the
    /// standard chord with Control, Alt and Shift whatever Meta does, a chord of two with
    /// exactly that pair. A window that gets the keyboard back after it does not take input
    /// until a click or Tab.
    #[test]
    fn escape_with_the_chord_modifiers_is_the_release_chord() {
        let mut keys = KeyTracker::default();
        for modifier in [KEY_LEFTCTRL, KEY_RIGHTALT, KEY_LEFTSHIFT] {
            assert_eq!(keys.key(modifier, DOWN, HELD), forward(false, false));
        }
        assert_eq!(keys.key(KEY_ESC, DOWN, HELD), forward(true, false));
        keys.key(KEY_ESC, UP, HELD);
        keys.key(KEY_LEFTMETA, DOWN, HELD);
        assert_eq!(
            keys.key(KEY_ESC, DOWN, HELD),
            forward(false, false),
            "Meta too"
        );
        keys.key(KEY_ESC, UP, HELD);
        keys.key(KEY_LEFTMETA, UP, HELD);
        keys.key(KEY_LEFTSHIFT, UP, HELD);
        assert_eq!(
            keys.key(KEY_ESC, DOWN, HELD),
            forward(false, false),
            "no Shift"
        );

        let mut keys = KeyTracker::default();
        keys.set_chord(ChordModifiers::AltShift);
        keys.key(KEY_LEFTALT, DOWN, HELD);
        keys.key(KEY_RIGHTSHIFT, DOWN, HELD);
        assert_eq!(keys.key(KEY_ESC, DOWN, HELD), forward(true, false));
        keys.key(KEY_ESC, UP, HELD);
        keys.key(KEY_RIGHTMETA, DOWN, HELD);
        assert_eq!(
            keys.key(KEY_ESC, DOWN, HELD),
            forward(false, false),
            "Meta held"
        );

        let mut keys = KeyTracker::default();
        keys.set_chord(ChordModifiers::ControlAlt);
        keys.key(KEY_RIGHTCTRL, DOWN, HELD);
        keys.key(KEY_LEFTALT, DOWN, HELD);
        assert_eq!(keys.key(KEY_ESC, DOWN, HELD), forward(true, false));
        keys.key(KEY_ESC, UP, HELD);
        keys.key(KEY_RIGHTSHIFT, DOWN, HELD);
        assert_eq!(
            keys.key(KEY_ESC, DOWN, HELD),
            forward(false, false),
            "Shift too"
        );
        assert_eq!(keys.key(KEY_ESC, UP, HELD), forward(false, false));
        keys.key(KEY_RIGHTSHIFT, UP, HELD);
        keys.key(KEY_RIGHTCTRL, UP, HELD);
        assert_eq!(
            keys.key(KEY_ESC, DOWN, HELD),
            forward(false, false),
            "Alt alone"
        );

        let mut focus = InputFocus::default();
        assert!(focus.window_got_keyboard());
        focus.release_chord_typed();
        assert!(!focus.window_got_keyboard());
        focus.input_taken();
        assert!(focus.window_got_keyboard());
    }

    /// `ShortcutKeys + M` triggers `MicToggleChord` locally, swallows key repeats and release so
    /// `M` never leaks to the host, while plain `M` still forwards normally.
    #[test]
    fn shortcut_plus_m_triggers_mic_toggle_chord_and_swallows_repeat_and_release() {
        let mut keys = KeyTracker::default();
        assert_eq!(keys.key(KEY_M, DOWN, HELD), forward(false, false));
        assert_eq!(keys.key(KEY_M, UP, HELD), forward(false, false));

        for modifier in [KEY_LEFTCTRL, KEY_LEFTALT, KEY_LEFTSHIFT] {
            keys.key(modifier, DOWN, HELD);
        }
        assert!(keys.would_trigger_local_chord(KEY_M));
        assert_eq!(keys.key(KEY_M, DOWN, HELD), KeyAction::MicToggleChord);
        assert!(keys.is_consumed(KEY_M));
        assert_eq!(
            keys.key(KEY_M, DOWN, HELD),
            KeyAction::Swallow,
            "held repeat swallowed locally"
        );
        assert_eq!(
            keys.key(KEY_M, UP, HELD),
            KeyAction::Swallow,
            "release swallowed locally"
        );
        assert!(!keys.is_consumed(KEY_M));

        // While input is released, holding ShortcutKeys+M still marks KEY_M consumed so repeats
        // are swallowed instead of leaking to GTK widgets.
        assert!(keys.would_trigger_local_chord(KEY_M));
        assert_eq!(keys.key(KEY_M, DOWN, RELEASED), KeyAction::MicToggleChord);
        assert!(keys.is_consumed(KEY_M));
        assert_eq!(keys.key(KEY_M, DOWN, RELEASED), KeyAction::Swallow);
        assert_eq!(keys.key(KEY_M, UP, RELEASED), KeyAction::Swallow);
        assert!(!keys.is_consumed(KEY_M));

        // Alternative chord pair (Control+Alt) matches only without Shift/Meta.
        let mut alt = KeyTracker::default();
        alt.set_chord(ChordModifiers::ControlAlt);
        alt.key(KEY_LEFTCTRL, DOWN, HELD);
        alt.key(KEY_LEFTALT, DOWN, HELD);
        assert_eq!(alt.key(KEY_M, DOWN, HELD), KeyAction::MicToggleChord);
        assert_eq!(alt.key(KEY_M, UP, HELD), KeyAction::Swallow);
        alt.key(KEY_LEFTSHIFT, DOWN, HELD);
        assert_eq!(
            alt.key(KEY_M, DOWN, HELD),
            forward(false, false),
            "extra Shift breaks ControlAlt chord"
        );
    }

    #[test]
    fn shortcut_chords_control_pill_fullscreen_and_displays_locally() {
        let mut keys = KeyTracker::default();
        for modifier in [KEY_LEFTCTRL, KEY_LEFTALT, KEY_LEFTSHIFT] {
            keys.key(modifier, DOWN, HELD);
        }
        for (code, expected) in [
            (KEY_T, KeyAction::PillChord),
            (KEY_F, KeyAction::FullscreenChord),
            (KEY_LEFT, KeyAction::DisplayChord(DisplayChord::Previous)),
            (KEY_RIGHT, KeyAction::DisplayChord(DisplayChord::Next)),
            (KEY_1, KeyAction::DisplayChord(DisplayChord::Place(1))),
            (KEY_9, KeyAction::DisplayChord(DisplayChord::Place(9))),
        ] {
            assert!(keys.would_trigger_local_chord(code));
            assert_eq!(keys.key(code, DOWN, HELD), expected);
            assert_eq!(keys.key(code, DOWN, HELD), KeyAction::Swallow);
            assert_eq!(keys.key(code, UP, HELD), KeyAction::Swallow);
        }
        // Chords also work while input is released.
        assert!(keys.would_trigger_local_chord(KEY_T));
        assert_eq!(keys.key(KEY_T, DOWN, RELEASED), KeyAction::PillChord);
        assert_eq!(keys.key(KEY_T, UP, RELEASED), KeyAction::Swallow);
    }

    #[test]
    fn standard_chord_requires_no_meta_for_release_and_local_chords() {
        let mut keys = KeyTracker::default();
        for modifier in [KEY_LEFTCTRL, KEY_LEFTALT, KEY_LEFTSHIFT, KEY_LEFTMETA] {
            keys.key(modifier, DOWN, HELD);
        }
        assert!(!keys.would_trigger_local_chord(KEY_T));
        assert!(!keys.would_trigger_local_chord(KEY_M));
        assert_eq!(keys.key(KEY_T, DOWN, HELD), forward(false, false));
        assert_eq!(keys.key(KEY_T, UP, HELD), forward(false, false));
        assert_eq!(keys.key(KEY_ESC, DOWN, HELD), forward(false, false));
        assert_eq!(keys.key(KEY_ESC, UP, HELD), forward(false, false));

        keys.key(KEY_LEFTMETA, UP, HELD);
        assert!(keys.would_trigger_local_chord(KEY_T));
        assert_eq!(keys.key(KEY_T, DOWN, HELD), KeyAction::PillChord);
        assert_eq!(keys.key(KEY_T, UP, HELD), KeyAction::Swallow);
        assert_eq!(keys.key(KEY_ESC, DOWN, HELD), forward(true, false));
        assert_eq!(keys.key(KEY_ESC, UP, HELD), forward(false, false));
    }
}
