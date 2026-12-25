//! Send Keys: the keys a shell cannot type for the person, and modifiers latched for the
//! next key (viewer shell design, section 7). Keys are HID usages of the left-hand keys; the
//! host's modifier swap does not apply to them, since they are named by what the host sees.

use std::collections::BTreeSet;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transition {
    Down,
    Up,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyEvent {
    pub usage: u16,
    pub transition: Transition,
}

/// A modifier the person latched for the next key typed. In the order of their usages.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum LatchedModifier {
    Control,
    Shift,
    Alt,
    /// The key with the Windows logo, which a Mac host takes for Command.
    Windows,
}

impl LatchedModifier {
    pub const ALL: [LatchedModifier; 4] = [
        LatchedModifier::Control,
        LatchedModifier::Shift,
        LatchedModifier::Alt,
        LatchedModifier::Windows,
    ];

    /// The HID usage of the left key.
    pub fn usage(self) -> u16 {
        match self {
            LatchedModifier::Control => 0xe0,
            LatchedModifier::Shift => 0xe1,
            LatchedModifier::Alt => 0xe2,
            LatchedModifier::Windows => 0xe3,
        }
    }
}

/// The platform of the host, which decides the list of keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostKind {
    Macos,
    Windows,
    Linux,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SendKeysItem {
    pub title: &'static str,
    /// Modifiers in the order they go down, then the key.
    pub chord: Vec<u16>,
}

/// The keys this computer takes for itself or keeps from the remote session: a fixed list
/// for each platform of the host, none while the host is not known.
pub fn items(host: Option<HostKind>) -> Vec<SendKeysItem> {
    let control = LatchedModifier::Control.usage();
    let shift = LatchedModifier::Shift.usage();
    let alt = LatchedModifier::Alt.usage();
    let gui = LatchedModifier::Windows.usage();
    let item = |title, chord: &[u16]| SendKeysItem {
        title,
        chord: chord.to_vec(),
    };
    match host {
        Some(HostKind::Macos) => vec![
            item("⌘Tab", &[gui, USAGE_TAB]),
            item("⌘Space", &[gui, USAGE_SPACE]),
            item("⌃Space", &[control, USAGE_SPACE]),
            item("⌘Q", &[gui, USAGE_Q]),
            item("⌃⌘Q", &[control, gui, USAGE_Q]),
            item("Mission Control", &[control, USAGE_UP_ARROW]),
        ],
        Some(HostKind::Windows) => vec![
            item("Alt+Tab", &[alt, USAGE_TAB]),
            item("Windows key", &[gui]),
            item("Ctrl+Shift+Esc", &[control, shift, USAGE_ESCAPE]),
            item("Alt+F4", &[alt, USAGE_F4]),
        ],
        Some(HostKind::Linux) => vec![
            item("Alt+Tab", &[alt, USAGE_TAB]),
            item("Super key", &[gui]),
            item("Alt+F4", &[alt, USAGE_F4]),
        ],
        None => Vec::new(),
    }
}

const USAGE_TAB: u16 = 0x2b;
const USAGE_SPACE: u16 = 0x2c;
const USAGE_Q: u16 = 0x14;
const USAGE_UP_ARROW: u16 = 0x52;
const USAGE_ESCAPE: u16 = 0x29;
const USAGE_F4: u16 = 0x3d;

/// The key at the end goes down and up with every modifier before it held.
pub fn events(chord: &[u16]) -> Vec<KeyEvent> {
    let Some((key, modifiers)) = chord.split_last() else {
        return Vec::new();
    };
    let event = |usage, transition| KeyEvent { usage, transition };
    modifiers
        .iter()
        .map(|usage| event(*usage, Transition::Down))
        .chain([event(*key, Transition::Down), event(*key, Transition::Up)])
        .chain(
            modifiers
                .iter()
                .rev()
                .map(|usage| event(*usage, Transition::Up)),
        )
        .collect()
}

/// Modifiers latched for the next key: they go down with it and up when it is released,
/// and serve that one key.
#[derive(Debug, Default)]
pub struct LatchedKeys {
    modifiers: BTreeSet<LatchedModifier>,
    serving: Option<(u32, Vec<u16>)>,
}

impl LatchedKeys {
    pub fn modifiers(&self) -> &BTreeSet<LatchedModifier> {
        &self.modifiers
    }

    pub fn set(&mut self, modifier: LatchedModifier, is_on: bool) {
        if is_on {
            self.modifiers.insert(modifier);
        } else {
            self.modifiers.remove(&modifier);
        }
    }

    /// The modifiers to put down before the press of `code`.
    pub fn begin(&mut self, code: u32, is_repeat: bool) -> Vec<KeyEvent> {
        if is_repeat || self.modifiers.is_empty() {
            return Vec::new();
        }
        let usages: Vec<u16> = std::mem::take(&mut self.modifiers)
            .into_iter()
            .map(LatchedModifier::usage)
            .collect();
        let downs = usages
            .iter()
            .map(|usage| KeyEvent {
                usage: *usage,
                transition: Transition::Down,
            })
            .collect();
        self.serving = Some((code, usages));
        downs
    }

    /// Input was given up: the core put up what was held, the latched modifiers among it,
    /// so the key's release has nothing left to put up.
    pub fn cancel_serving(&mut self) {
        self.serving = None;
    }

    /// The modifiers to put up after the release of `code`.
    pub fn end(&mut self, code: u32) -> Vec<KeyEvent> {
        match self.serving.take_if(|(served, _)| *served == code) {
            Some((_, usages)) => usages
                .into_iter()
                .rev()
                .map(|usage| KeyEvent {
                    usage,
                    transition: Transition::Up,
                })
                .collect(),
            None => Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const COMMAND: u16 = 0xe3;
    const TAB: u16 = 0x2b;

    fn down(usage: u16) -> KeyEvent {
        KeyEvent {
            usage,
            transition: Transition::Down,
        }
    }

    fn up(usage: u16) -> KeyEvent {
        KeyEvent {
            usage,
            transition: Transition::Up,
        }
    }

    #[test]
    fn the_modifiers_are_the_left_hand_keys_in_the_order_of_their_usages() {
        let usages: Vec<u16> = LatchedModifier::ALL.iter().map(|m| m.usage()).collect();
        assert_eq!(usages, [0xe0, 0xe1, 0xe2, 0xe3]);
        let mut sorted = LatchedModifier::ALL;
        sorted.sort();
        assert_eq!(sorted, LatchedModifier::ALL);
    }

    #[test]
    fn send_keys_put_the_modifiers_down_in_order_and_up_in_reverse() {
        assert_eq!(
            events(&[COMMAND, TAB]),
            [down(COMMAND), down(TAB), up(TAB), up(COMMAND)]
        );
        assert_eq!(events(&[COMMAND]), [down(COMMAND), up(COMMAND)]);
        assert!(events(&[]).is_empty());
    }

    #[test]
    fn each_host_has_its_own_keys_and_an_unknown_host_has_none() {
        let titles = |host| -> Vec<&str> { items(host).iter().map(|item| item.title).collect() };
        assert_eq!(
            titles(Some(HostKind::Macos)),
            ["⌘Tab", "⌘Space", "⌃Space", "⌘Q", "⌃⌘Q", "Mission Control"]
        );
        assert_eq!(
            titles(Some(HostKind::Windows)),
            ["Alt+Tab", "Windows key", "Ctrl+Shift+Esc", "Alt+F4"]
        );
        assert_eq!(
            titles(Some(HostKind::Linux)),
            ["Alt+Tab", "Super key", "Alt+F4"]
        );
        assert!(items(None).is_empty());
    }

    /// The chords are what the titles say, by HID usage: ⌘Tab is the left GUI key and Tab,
    /// Mission Control is Control and Up Arrow, Ctrl+Shift+Esc is those and Escape.
    #[test]
    fn the_chords_are_the_keys_their_titles_name() {
        let chord = |host, title: &str| {
            items(Some(host))
                .into_iter()
                .find(|item| item.title == title)
                .map(|item| item.chord)
        };
        assert_eq!(chord(HostKind::Macos, "⌘Tab"), Some(vec![0xe3, 0x2b]));
        assert_eq!(chord(HostKind::Macos, "⌘Space"), Some(vec![0xe3, 0x2c]));
        assert_eq!(chord(HostKind::Macos, "⌃Space"), Some(vec![0xe0, 0x2c]));
        assert_eq!(chord(HostKind::Macos, "⌃⌘Q"), Some(vec![0xe0, 0xe3, 0x14]));
        assert_eq!(
            chord(HostKind::Macos, "Mission Control"),
            Some(vec![0xe0, 0x52])
        );
        assert_eq!(chord(HostKind::Windows, "Alt+Tab"), Some(vec![0xe2, 0x2b]));
        assert_eq!(chord(HostKind::Windows, "Windows key"), Some(vec![0xe3]));
        assert_eq!(
            chord(HostKind::Windows, "Ctrl+Shift+Esc"),
            Some(vec![0xe0, 0xe1, 0x29])
        );
        assert_eq!(chord(HostKind::Windows, "Alt+F4"), Some(vec![0xe2, 0x3d]));
        assert_eq!(chord(HostKind::Linux, "Super key"), Some(vec![0xe3]));
    }

    #[test]
    fn latched_modifiers_go_down_with_the_next_key_and_up_with_its_release() {
        let mut latch = LatchedKeys::default();
        assert!(latch.begin(0x1e, false).is_empty(), "nothing is latched");
        latch.set(LatchedModifier::Windows, true);
        latch.set(LatchedModifier::Control, true);
        assert!(
            latch.begin(0x1e, true).is_empty(),
            "a repeat is not the next key"
        );
        assert_eq!(latch.begin(0x1e, false), [down(0xe0), down(0xe3)]);
        assert!(latch.modifiers().is_empty(), "a latch serves one key");
        assert!(
            latch.end(0x30).is_empty(),
            "another key's release is not this one's"
        );
        assert_eq!(latch.end(0x1e), [up(0xe3), up(0xe0)]);
        assert!(latch.end(0x1e).is_empty());
    }

    #[test]
    fn a_latch_can_be_taken_off_before_it_serves() {
        let mut latch = LatchedKeys::default();
        latch.set(LatchedModifier::Shift, true);
        latch.set(LatchedModifier::Alt, true);
        latch.set(LatchedModifier::Shift, false);
        assert_eq!(
            latch.modifiers().iter().copied().collect::<Vec<_>>(),
            [LatchedModifier::Alt]
        );
    }

    #[test]
    fn giving_up_input_leaves_no_latched_key_to_put_up_later() {
        let mut latch = LatchedKeys::default();
        latch.set(LatchedModifier::Windows, true);
        assert!(!latch.begin(0x1e, false).is_empty());
        latch.cancel_serving();
        assert!(latch.end(0x1e).is_empty());
    }
}
