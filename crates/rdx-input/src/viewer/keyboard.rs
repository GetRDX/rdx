use crate::{Action, KeyTransition, Message, PhysicalKey};
use std::collections::{BTreeMap, BTreeSet};

/// The platform of either end of a viewer session.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Platform {
    Macos,
    Windows,
    Linux,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ModifierSwap {
    offered: bool,
    active: bool,
}

impl ModifierSwap {
    /// Offers the swap when exactly one side is a Mac. Windows and Linux
    /// viewers treat an unreported host as a Mac; a Mac viewer keeps its keys.
    pub fn new(viewer: Platform, host: Option<Platform>, enabled: bool) -> Self {
        let is_mac_viewer = viewer == Platform::Macos;
        let offered = host.map_or(!is_mac_viewer, |host| {
            is_mac_viewer != (host == Platform::Macos)
        });
        Self {
            offered,
            active: offered && enabled,
        }
    }

    pub fn offered(self) -> bool {
        self.offered
    }

    pub fn active(self) -> bool {
        self.active
    }

    pub fn map(self, key: PhysicalKey) -> PhysicalKey {
        if !self.active {
            return key;
        }
        let usage = match key.usage() {
            0xe0 => 0xe3,
            0xe3 => 0xe0,
            0xe4 => 0xe7,
            0xe7 => 0xe4,
            _ => return key,
        };
        PhysicalKey::new(usage).unwrap()
    }
}

/// The modifiers held with Escape to give input up, by the physical keys: Control is
/// Control and Alt is Option on a Mac.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ReleaseChord {
    /// Control, Alt and Shift, whatever else is held.
    #[default]
    ControlAltShift,
    /// Each of these is exactly its pair: with a third modifier held, Command or Windows
    /// included, Escape goes to the host.
    ControlAlt,
    ControlShift,
    AltShift,
}

/// Maps physical key edges into input messages, retaining each press's mapping.
///
/// Feed keys only while input is enabled. Clear this state on lost focus, a lost
/// lease or a session end, alongside the scheduler's corresponding operation.
/// Route [`Message::Release`] through [`super::Scheduler::focus`] with `false`
/// so the scheduler gives up input. Flush pending Control before buttons and
/// wheel events, but leave it pending on pointer moves.
pub struct KeyboardState {
    viewer: Platform,
    chord: ReleaseChord,
    pressed: BTreeSet<PhysicalKey>,
    /// Whether Escape with the chord gives input up. A phone has no local desktop to
    /// return to, so it turns this off and Escape stays a key.
    releases: bool,
    held: BTreeMap<PhysicalKey, PhysicalKey>,
    pending_control: Option<(PhysicalKey, PhysicalKey)>,
    /// The Control that Windows reported with AltGr and that stayed local, while it is held:
    /// it is no Control of a release chord.
    altgr_control: Option<PhysicalKey>,
}

impl KeyboardState {
    pub fn new(viewer: Platform) -> Self {
        Self {
            viewer,
            chord: ReleaseChord::default(),
            pressed: BTreeSet::new(),
            releases: true,
            held: BTreeMap::new(),
            pending_control: None,
            altgr_control: None,
        }
    }

    pub fn key(
        &mut self,
        key: PhysicalKey,
        transition: KeyTransition,
        alt_graph: bool,
        swap: ModifierSwap,
    ) -> Vec<Message> {
        let usage = key.usage();
        let down = transition != KeyTransition::Up;
        if usage == 0x29 && down && self.release_chord() {
            self.clear();
            return vec![Message::Release];
        }

        let mut events = Vec::new();
        if self.pending_control.is_some() && !(usage == 0xe0 && down) {
            if usage == 0xe6 && down && alt_graph {
                self.altgr_control = self.pending_control.take().map(|(physical, _)| physical);
            } else {
                events = self.flush_pending();
            }
        }

        match transition {
            KeyTransition::Down => {
                if !self.pressed.insert(key) {
                    return events;
                }
                let mapped = swap.map(key);
                if self.held.values().any(|held| *held == mapped)
                    || self.pending_control.is_some_and(|(_, held)| held == mapped)
                {
                    return events;
                }
                if self.viewer == Platform::Windows && swap.active() && usage == 0xe0 {
                    if alt_graph {
                        self.altgr_control = Some(key);
                    } else {
                        self.pending_control = Some((key, mapped));
                    }
                } else {
                    self.held.insert(key, mapped);
                    events.push(event(mapped, transition));
                }
            }
            KeyTransition::Up => {
                self.pressed.remove(&key);
                if self.altgr_control == Some(key) {
                    self.altgr_control = None;
                }
                if let Some(mapped) = self.held.remove(&key) {
                    events.push(event(mapped, transition));
                }
            }
            KeyTransition::Repeat => {
                if let Some(&mapped) = self.held.get(&key) {
                    if !mapped.is_modifier() {
                        events.push(event(mapped, transition));
                    }
                }
            }
        }
        events
    }

    /// From this call on no release chord is recognised, whichever one is chosen
    /// ([`Self::set_release_chord`]): Escape under it is sent as typed. For a shell with
    /// nowhere to give the keyboard back to.
    pub fn suppress_release_chord(&mut self) {
        self.releases = false;
    }

    /// The chord that gives input up from the next Escape on.
    pub fn set_release_chord(&mut self, chord: ReleaseChord) {
        self.chord = chord;
    }

    /// A button or wheel event proves a deferred Control press was real.
    pub fn flush_pending(&mut self) -> Vec<Message> {
        let Some((physical, mapped)) = self.pending_control.take() else {
            return Vec::new();
        };
        self.held.insert(physical, mapped);
        vec![event(mapped, KeyTransition::Down)]
    }

    /// The keys that are down on the host's side now, each as its press was mapped. A
    /// Control held back on a Windows viewer is not among them until it is flushed.
    pub fn held_wire(&self) -> impl Iterator<Item = PhysicalKey> + '_ {
        self.held.values().copied()
    }

    /// Forgets input without emitting releases; the scheduler owns lease release.
    pub fn clear(&mut self) {
        self.pressed.clear();
        self.held.clear();
        self.pending_control = None;
        self.altgr_control = None;
    }

    fn release_chord(&self) -> bool {
        if !self.releases {
            return false;
        }
        let pressed = |left, right| {
            self.pressed
                .iter()
                .filter(|key| Some(**key) != self.altgr_control)
                .any(|key| key.usage() == left || key.usage() == right)
        };
        let control = pressed(0xe0, 0xe4);
        let alt = pressed(0xe2, 0xe6);
        let shift = pressed(0xe1, 0xe5);
        let meta = pressed(0xe3, 0xe7);
        match self.chord {
            ReleaseChord::ControlAltShift => control && alt && shift,
            ReleaseChord::ControlAlt => control && alt && !shift && !meta,
            ReleaseChord::ControlShift => control && shift && !alt && !meta,
            ReleaseChord::AltShift => alt && shift && !control && !meta,
        }
    }
}

fn event(key: PhysicalKey, transition: KeyTransition) -> Message {
    Message::Input(Action::Key { key, transition })
}
