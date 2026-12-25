//! When the low-level keyboard hook is held, and what it makes of each key.
//!
//! The hook is what gives the remote computer every key in fullscreen (owner decision: in
//! fullscreen only, all keystrokes). A low-level hook is called for every key of the desktop,
//! so it is held only while all of [`HookInputs`] hold and is removed at the first that does
//! not.
//!
//! While it is held the session takes its keys from the hook alone. Windows does not call a
//! process's low-level hook while that process is registered for raw keyboard input, unless
//! another process holds one too (seen on real hardware: such a hook was called for none of six
//! injected keys, and for all six once the registration was removed), so the window's raw
//! registration is removed for as long as the hook is held and made again when it goes
//! (`input::win::take_keyboard`, `give_back_keyboard`). The hook swallows every key it can
//! name ([`hook_event_key`]) that the wire carries ([`forwarded_key`]) and posts it to the
//! window, which hands it to the core as it would a raw record: the Windows keys, Alt+Tab,
//! Alt+Escape, Control+Escape, Print Screen and Alt+F4 all reach the remote computer. The
//! shell's Ctrl+Alt+Shift chords (the pill, fullscreen with Ctrl+Alt+Shift+F, which is the way
//! out of fullscreen, release with Ctrl+Alt+Shift+Escape, the displays) still work: every key
//! still goes through the window's key tracker.
//!
//! Left to the system: Ctrl+Alt+Del and Win+L, which it reserves and no hook sees; Pause and
//! the volume, media and other keys the RDXI wire has no usage for (`rdx-input`'s
//! `viewer/key_tables.rs`), which were the desktop's before the hook too; an event that names
//! no key; and a key whose post failed, rather than lose it. A release whose press the system
//! saw (the key went down before the hook) is forwarded and also passed on, so that the system
//! does not hold the key down after the hook goes (`input::win`'s procedure decides that from
//! the system's own key state).
//!
//! What this rests on: Windows removes a low-level hook whose procedure was slow to return and
//! tells nobody, and with raw input removed the window would then get no key until the gate
//! next changes. At the moment the hook goes on or off a key in flight can be lost: one that
//! moves between the raw registration's removal and the hook's install reaches neither.

use super::cursor::Held;
use super::raw_keys::{Key, EXTENDED};

// `KBDLLHOOKSTRUCT` flags. `LLKHF_INJECTED` (0x10) is not read: a key another program
// injected is forwarded like any other, as raw input forwarded it before the hook took the
// keyboard.
/// `LLKHF_EXTENDED`: the key is an extended one (the E0 prefix).
pub const FLAG_EXTENDED: u32 = 0x01;
/// `LLKHF_UP`: the key went up.
pub const FLAG_UP: u32 = 0x80;

const VK_TAB: u32 = 0x09;
const VK_PAUSE: u32 = 0x13;
const VK_ESCAPE: u32 = 0x1b;
const VK_SNAPSHOT: u32 = 0x2c;
const VK_LWIN: u32 = 0x5b;
const VK_RWIN: u32 = 0x5c;
const VK_F4: u32 = 0x73;
const VK_NUMLOCK: u32 = 0x90;
const VK_RSHIFT: u32 = 0xa1;
/// A character typed through `SendInput` with `KEYEVENTF_UNICODE`: its "scan code" is the
/// character, not a key.
const VK_PACKET: u32 = 0xe7;
/// The virtual key of an event that is no key.
const NO_VIRTUAL_KEY: u32 = 0xff;
/// The keyboard's overrun code, and the first value that is no set-1 scan code at all.
const OVERRUN: u32 = 0xff;
const LEFT_SHIFT: u32 = 0x2a;
const RIGHT_SHIFT: u32 = 0x36;
const NUM_LOCK: u32 = 0x45;

/// The keys the system acts on, by virtual key, with their codes as raw input gives them.
/// They are named by virtual key alone, so that one injected without a scan code is still
/// forwarded, as it was when these five were all the hook took. Print Screen is always the
/// key's own code (scan code 0x37 with the E0 prefix), also with Alt held, where a keyboard
/// sends SysRq's 0x54, which the wire does not carry.
const HOOK_KEYS: [(u32, u32); 5] = [
    (VK_TAB, 0x0f),
    (VK_ESCAPE, 0x01),
    (VK_LWIN, 0x5b | EXTENDED),
    (VK_RWIN, 0x5c | EXTENDED),
    (VK_SNAPSHOT, 0x37 | EXTENDED),
];

/// Everything that must hold for the hook to be held.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HookInputs {
    /// The person's setting for system shortcuts.
    pub is_enabled: bool,
    pub is_fullscreen: bool,
    /// The session window is the foreground window.
    pub is_foreground: bool,
    pub is_minimised: bool,
    /// The session view has the keyboard.
    pub has_focus: bool,
    /// What the core said of input (`on_input`).
    pub held: Held,
    /// The session has not failed or ended.
    pub is_session_live: bool,
}

impl HookInputs {
    pub fn wants_hook(self) -> bool {
        self.is_enabled
            && self.is_fullscreen
            && self.is_foreground
            && !self.is_minimised
            && self.has_focus
            && self.held == Held::Controlling
            && self.is_session_live
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HookStep {
    Install,
    Remove,
}

/// Follows whether the hook is held, and says what to do when that must change.
#[derive(Default)]
pub struct HookGate {
    is_installed: bool,
}

impl HookGate {
    /// What to do now that the inputs are these. The caller does it at once; an install the
    /// system refused is reported with [`Self::install_failed`].
    pub fn settle(&mut self, inputs: HookInputs) -> Option<HookStep> {
        let is_wanted = inputs.wants_hook();
        if is_wanted == self.is_installed {
            return None;
        }
        self.is_installed = is_wanted;
        Some(if is_wanted {
            HookStep::Install
        } else {
            HookStep::Remove
        })
    }

    pub fn install_failed(&mut self) {
        self.is_installed = false;
    }

    /// The caller removed the hook around a call that blocks the window's thread for long.
    /// The hook runs on a thread of its own, which such a call cannot stall, so this keeps it
    /// from posting keys the window would only read late. The next [`Self::settle`] installs
    /// it again.
    pub fn suspended(&mut self) {
        self.is_installed = false;
    }

    pub fn is_installed(&self) -> bool {
        self.is_installed
    }
}

/// The key a low-level hook event names, as the code raw input gives the same key
/// ([`super::raw_keys`]), or None for an event that names none. Plain numbers from
/// `KBDLLHOOKSTRUCT`: `vkCode`, `scanCode` and `flags`.
///
/// The hook's fields differ from raw input's in a few documented ways, which this undoes:
/// - Num Lock comes with the extended flag, which raw input does not give it;
/// - Right Shift can come with the extended flag (the keyboard layouts mark `VK_RSHIFT` so);
///   raw input gives it scan code 0x36 without the prefix;
/// - Pause comes as `VK_PAUSE` with Num Lock's scan code, and the wire has no Pause;
/// - a character typed through `SendInput` is `VK_PACKET`, and the fake Left Control that
///   Windows adds for AltGr has a scan code above a byte (0x21d): neither is a key.
///
/// The shifts a keyboard makes up around Print Screen and the navigation keys (E0 2A, E0 36)
/// are no key, as for raw input. Raw input names them with no virtual key (0xff), and this
/// relies on the hook naming them the same way, so that a Right Shift with the extended flag
/// can be told from them by `VK_RSHIFT`; a made-up shift named `VK_LSHIFT` or `VK_SHIFT` is
/// dropped too. None of these four hook-side rules has been watched on a real keyboard.
pub fn hook_event_key(vk: u32, scan: u32, flags: u32) -> Option<Key> {
    let is_down = flags & FLAG_UP == 0;
    if let Some((_, code)) = HOOK_KEYS.iter().find(|(key, _)| *key == vk) {
        return Some(Key {
            code: *code,
            is_down,
        });
    }
    let is_no_key =
        vk == VK_PAUSE || vk == VK_PACKET || vk >= NO_VIRTUAL_KEY || scan == 0 || scan >= OVERRUN;
    if is_no_key {
        return None;
    }
    let is_extended = flags & FLAG_EXTENDED != 0;
    let code = match scan {
        RIGHT_SHIFT if vk == VK_RSHIFT => RIGHT_SHIFT,
        NUM_LOCK if vk == VK_NUMLOCK => NUM_LOCK,
        LEFT_SHIFT | RIGHT_SHIFT if is_extended => return None,
        _ if is_extended => scan | EXTENDED,
        _ => scan,
    };
    Some(Key { code, is_down })
}

/// The key the hook swallows and posts to the window, or None for an event it passes on: one
/// that names no key, or a key the wire has no usage for (the volume and media keys, Break),
/// which would reach nobody and stays the desktop's.
#[cfg(windows)]
pub fn forwarded_key(vk: u32, scan: u32, flags: u32) -> Option<Key> {
    hook_event_key(vk, scan, flags).filter(|key| {
        let scan_code = (key.code & !EXTENDED) as u16;
        rdx_input::viewer::windows_key_usage(scan_code, key.code & EXTENDED != 0).is_some()
    })
}

/// Whether the window must not see this key of an Alt combination as its own: Alt+F4 while
/// the hook is held goes to the remote computer only and does not close the window. The hook
/// swallows F4 itself, so this is for an F4 that reached the window all the same: its post
/// failed, or Windows dropped the hook without a word.
pub fn keeps_alt_f4_from_window(is_hook_held: bool, vk: u32) -> bool {
    is_hook_held && vk == VK_F4
}
