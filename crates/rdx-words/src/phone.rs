//! The words of the phone app's RDX screens: its home list of paired computers and their names,
//! pairing with a computer found on this network or by a host's address and code or by the code
//! it draws, scanned, and the Connect action. The app's Swift reads them through `rdx-phone`,
//! and words none itself.

/// The home's title.
pub const HOME_TITLE: &str = "Computers";

/// The heading of the list of computers this device has paired with.
pub const PAIRED_HEADING: &str = "Paired";

/// Under a computer's name on the home: how this device reaches it, a pairing on the local
/// network. Its address follows where a name of this device's own stands in for it.
pub const ON_THIS_NETWORK: &str = "On this network";

/// A computer's address as the home shows it. Every host gives rdx's own port (`port`), so it
/// says nothing and is left out, with the brackets that only set an IPv6 address off from it;
/// any other port tells two computers at one address apart, so it stays.
pub fn readable_address(address: &str, port: u16) -> String {
    let Some(host) = address.strip_suffix(&format!(":{port}")) else {
        return address.to_owned();
    };
    host.strip_prefix('[')
        .and_then(|inner| inner.strip_suffix(']'))
        .unwrap_or(host)
        .to_owned()
}

/// What a paired computer's row says when it answered its pairing just now and can take a
/// session.
pub const ONLINE: &str = "Online";

/// What it says when it answered and another viewer has its desktop: the desktop list's word.
pub const IN_USE: &str = crate::IN_USE.full;

/// What it says when it answered and cannot take a session now: its permissions, its desktop
/// or its listener are not ready.
pub const NOT_READY: &str = "Not ready";

/// What it says when nothing answered as its pairing where it was last reached. It says no
/// more than that: the computer may be off, asleep, elsewhere, or have forgotten this device.
pub const NOT_REACHABLE: &str = "Not reachable";

/// The heading of the paired computers listed under the featured one.
pub const OTHER_COMPUTERS: &str = "Other computers";

/// The featured computer's line saying when this device last connected to it, `ago` being the
/// system's own relative time ("20 min. ago").
pub fn last_used(ago: &str) -> String {
    format!("Last used \u{b7} {ago}")
}

/// The action on a computer's row that gives it a name of this device's own, and the title of
/// the screen that does.
pub const RENAME: &str = "Rename";
/// A saved computer's Forget action, and the confirmation it asks first: this phone's pairing
/// and saved route go, and the computer keeps its own record until its owner forgets it there
/// (`rdx devices forget` on a computer does the same).
pub const FORGET: &str = "Forget";
pub const FORGET_TITLE: &str = "Forget this computer?";
pub const FORGET_MESSAGE: &str = "This device will no longer join it. To join it again, pair with a new code or scan its code again.";
/// Said where the forget was refused while a session is open, and where it did not finish.
pub const FORGET_WHILE_CONNECTED: &str = "Disconnect first, then forget this computer.";
pub const FORGET_FAILED: &str = "This computer could not be forgotten. Try again.";

/// The remote screen's statistics panel: its title. Its rows are the desktop app's.
pub const STATISTICS: &str = "Statistics";

pub const NAME_LABEL: &str = "Name";

/// Under the name field. The name is this device's only: no host is told it, and it proves
/// nothing about the computer.
pub const NAME_HINT: &str = "Shown on this device only. Leave it empty to show the \
    computer's address.";

pub const SAVE: &str = "Save";

/// The pairing screen's title over the computers found on this network.
pub const WHICH_COMPUTER: &str = "Which computer?";

/// Under that title. The names are the computers' own announcements, which nobody checked:
/// the code is what pairs.
pub const NEARBY_HINT: &str =
    "Computers sharing RDX on this network. Tap one, then enter its pairing code.";

/// Where none is announced.
pub const NEARBY_NONE: &str = "No computer on this network is sharing RDX right now.";

/// Over the address field, for a computer the list does not show.
pub const NOT_LISTED: &str = "Not listed? Enter its address";

/// Which step of the pairing screen a part is. It says "Pairing step" so that it cannot be
/// taken for onboarding's "Step 1 of 4".
pub fn step(step: u32, steps: u32) -> String {
    format!("Pairing step {step} of {steps}")
}

/// Under the pairing screen's disabled Pair button while no address is entered or chosen.
pub const PAIR_NEEDS_ADDRESS: &str = "Choose a computer or enter its address.";

/// Under that button once the address is there and the code is not.
pub const PAIR_NEEDS_CODE: &str = "Enter the code shown on your computer.";

/// The home's paste pill, the same word whether or not the clipboard holds text: the system's
/// paste control draws its own "Paste" while there is text, and the app's cover draws this.
pub const PASTE: &str = "Paste";

/// What a tap on the paste pill says while the clipboard holds no text.
pub const PASTE_NEEDS_LINK: &str = "Copy a guest link first, then paste it here.";

/// Over the code's boxes once a computer is chosen by the name it announced.
pub fn code_on(name: &str) -> String {
    format!("Code on {name}")
}

/// What the home says while it has no pairing to list.
pub const EMPTY_TITLE: &str = "No computers yet";

/// How pairing goes, under that title.
pub const EMPTY_MESSAGE: &str = "Pair this device once with a computer running RDX on this \
    network. Open RDX on that computer to show a pairing code, or scan its QR code. After that, \
    it connects without a code.";

/// The action that opens the pairing screen, and that screen's title.
pub const PAIR_A_COMPUTER: &str = "Pair a Computer";

pub const ADDRESS_LABEL: &str = "Address";

/// Under the address field.
pub const ADDRESS_HINT: &str = "The network address and port shown by RDX on that computer.";

pub const CODE_LABEL: &str = "Code";

/// Under the code field.
pub const CODE_HINT: &str = "The eight-character pairing code shown in RDX on that computer. It \
    works once, for a few minutes.";

/// While the host has the code and has not answered.
pub const PAIRING: &str = "Pairing\u{2026}";

/// What a pairing that was cancelled ends with. The host may still have taken the code, so it
/// does not say that nothing was paired.
pub const PAIRING_CANCELLED: &str = "Pairing was cancelled.";

/// The title of the screen a pairing ends on when the host took the code.
pub const PAIRED_TITLE: &str = "Paired";

/// What that screen says of the host at `address`.
pub fn paired_message(address: &str) -> String {
    format!("This device connects to {address} without a code from now on.")
}

pub const DONE: &str = "Done";

/// What an address the pairing refused says, for a host on `port`.
pub fn invalid_address(port: u16) -> String {
    format!(
        "Enter the address as the host prints it: a private address on this network with port {port}."
    )
}

/// What a code the pairing refused says.
pub const INVALID_CODE: &str = "Enter the code as the host shows it: eight letters and digits.";

/// The pairing screen's action that scans the QR code a host draws instead of typing.
pub const SCAN_CODE: &str = "Scan Code";

/// Over the camera while it looks for the code.
pub const SCAN_HINT: &str =
    "Point the camera at the QR code shown in RDX on the computer you want to pair.";

/// What a scanned code that is not a host's pairing code says.
pub const NOT_A_PAIRING_CODE: &str = "That is not an RDX pairing code. Scan the code the host \
    shows, or type its address and code.";

/// What a scanned code says whose address is not one a host gives for a pairing, for a host on
/// `port`.
pub fn scanned_address(port: u16) -> String {
    format!(
        "That code names an address this device does not pair with. A host on this network gives a private address with port {port}."
    )
}

/// What scanning says where the camera cannot be used: none, or not allowed.
pub const CAMERA_UNAVAILABLE: &str = "Scanning needs the camera. Allow RDX to use it in \
    Settings, or type the address and code.";

pub const CONNECT: &str = "Connect";

/// What Connect says where no session could be started, so that nothing was sent.
pub const SESSION_NOT_STARTED: &str = "The connection could not be started. Try again.";

/// The computer at `address` answered this device's pairing that it cannot take a session:
/// it lacks Screen Recording (`screen`) or Accessibility (`accessibility`), and drops a
/// session's request until both are allowed there, so trying again here does not help until
/// then. None where it lacks neither.
pub fn grants_missing(address: &str, screen: bool, accessibility: bool) -> Option<String> {
    let missing = match (screen, accessibility) {
        (true, true) => format!(
            "Screen Recording and {} are",
            crate::mac_settings::ControlPane::Either.name()
        ),
        (true, false) => "Screen Recording is".to_owned(),
        (false, true) => format!("{} is", crate::mac_settings::ControlPane::Either.name()),
        (false, false) => return None,
    };
    Some(format!(
        "Reached {address}, but it cannot take a session: {missing} not granted to RDX Host \
         there. On that computer, allow RDX Host in System Settings > Privacy & Security, then \
         restart hosting in RDX. Then tap {CONNECT} again."
    ))
}

/// A row's second line: the id `rdx` lists the pairing under.
pub fn host_id(id: &str) -> String {
    format!("ID {id}")
}

/// What a session that shows its host's desktop says until its first picture is on the screen.
pub const PRESENTING: &str = "Connected. The remote screen appears in a moment.";

/// The remote screen's control that ends the session and leaves the screen.
pub const DISCONNECT: &str = "Disconnect";

/// What VoiceOver calls the remote computer's screen.
pub const REMOTE_SCREEN: &str = "Remote screen";

/// What VoiceOver says the remote screen's touches do in touch mode, where a touch acts where
/// it lands.
pub const REMOTE_SCREEN_HINT: &str = "Tap to click, tap with two fingers to right-click, drag \
    to drag, move two fingers to scroll, and pinch to zoom.";

/// What VoiceOver says the remote screen's touches do in mouse mode, where the screen is a
/// trackpad for a pointer drawn over the picture.
pub const REMOTE_SCREEN_MOUSE_HINT: &str = "Drag to move the pointer, tap to click, tap with \
    two fingers to right-click, tap then drag to drag, move two fingers to scroll, and pinch \
    to zoom.";

/// The remote screen's control that switches between touch mode and mouse mode; its value is
/// the mode the screen is in.
pub const INPUT_MODE: &str = "Input mode";

/// The input mode control's value in touch mode, where a touch acts where it lands; choosing
/// the control turns mouse mode on.
pub const TOUCH_MODE: &str = "Touch mode";

/// The input mode control's value in mouse mode; choosing the control turns touch mode on.
pub const MOUSE_MODE: &str = "Mouse mode";

/// The remote screen's control that opens the system keyboard and the key bar.
pub const KEYBOARD: &str = "Keyboard";

/// The remote screen's button that opens and closes its tools: sound, the clipboard and the
/// keyboard.
pub const CONTROLS: &str = "Controls";

/// The remote screen's control, where the window is wide enough, that puts a terminal beside
/// the remote computer's picture.
pub const SHOW_TERMINAL: &str = "Show terminal";

/// The remote screen's control that takes the terminal beside the picture away again; the
/// terminal's connection stays open in Connections.
pub const HIDE_TERMINAL: &str = "Hide terminal";

/// The desk trackpad's button that clicks at the cursor, as a tap on the trackpad does.
pub const CLICK: &str = "Click";

/// The desk trackpad's button that right-clicks at the cursor, as a two-finger tap does.
pub const RIGHT_CLICK: &str = "Right-click";

/// The key bar's control that closes the keyboard and lets go of every key the bar holds.
pub const HIDE_KEYBOARD: &str = "Hide keyboard";

/// The key bar's first page, with Escape, Tab, the arrows and the modifiers; its title is
/// also the control that turns to the next page.
pub const KEYS_PAGE: &str = "Keys";

/// The key bar's page of Page Up, Page Down, Home, End, Insert and Forward Delete.
pub const NAVIGATION_PAGE: &str = "Navigation";

/// The key bar's page of F1 to F12.
pub const FUNCTION_PAGE: &str = "Function keys";

/// A modifier's value for VoiceOver while it waits for no key.
pub const MODIFIER_OFF: &str = "off";

/// A modifier's value for VoiceOver while it will go down with the next key only.
pub const MODIFIER_ARMED: &str = "armed";

/// A modifier's value for VoiceOver while it is held down until it is tapped again.
pub const MODIFIER_LOCKED: &str = "locked";

/// What VoiceOver says a modifier of the key bar does. A second tap locks it only when it
/// follows the first quickly; a slower one turns it off again.
pub const MODIFIER_HINT: &str =
    "Tap to hold it for the next key. Tap twice quickly to lock it down until you tap it again.";

/// The key bar's caps of the four modifiers, as a Mac's keyboard prints them.
pub const SHIFT_CAP: &str = "\u{21e7}";
/// See [`SHIFT_CAP`].
pub const CONTROL_CAP: &str = "\u{2303}";
/// See [`SHIFT_CAP`].
pub const OPTION_CAP: &str = "\u{2325}";
/// See [`SHIFT_CAP`].
pub const COMMAND_CAP: &str = "\u{2318}";

/// What VoiceOver calls the modifiers of the key bar; also the modifier in [`lock_key`],
/// [`unlock_key`] and [`send_combo`].
pub const SHIFT: &str = "Shift";
/// See [`SHIFT`].
pub const CONTROL: &str = "Control";
/// See [`SHIFT`].
pub const OPTION: &str = "Option";
/// See [`SHIFT`].
pub const COMMAND: &str = "Command";

/// The key bar's caps of its other keys, short as a terminal's key bar prints them, each
/// followed by what VoiceOver calls the key.
pub const ESCAPE_CAP: &str = "esc";
/// See [`ESCAPE_CAP`].
pub const ESCAPE: &str = "Escape";
/// See [`ESCAPE_CAP`].
pub const TAB_CAP: &str = "tab";
/// See [`ESCAPE_CAP`].
pub const TAB: &str = "Tab";
/// See [`ESCAPE_CAP`].
pub const UP_CAP: &str = "up";
/// See [`ESCAPE_CAP`].
pub const UP: &str = "Up arrow";
/// See [`ESCAPE_CAP`].
pub const DOWN_CAP: &str = "down";
/// See [`ESCAPE_CAP`].
pub const DOWN: &str = "Down arrow";
/// See [`ESCAPE_CAP`].
pub const LEFT_CAP: &str = "left";
/// See [`ESCAPE_CAP`].
pub const LEFT: &str = "Left arrow";
/// See [`ESCAPE_CAP`].
pub const RIGHT_CAP: &str = "right";
/// See [`ESCAPE_CAP`].
pub const RIGHT: &str = "Right arrow";
/// See [`ESCAPE_CAP`].
pub const PAGE_UP_CAP: &str = "PgUp";
/// See [`ESCAPE_CAP`].
pub const PAGE_UP: &str = "Page Up";
/// See [`ESCAPE_CAP`].
pub const PAGE_DOWN_CAP: &str = "PgDn";
/// See [`ESCAPE_CAP`].
pub const PAGE_DOWN: &str = "Page Down";
/// See [`ESCAPE_CAP`]; the cap and the name are the same word.
pub const HOME_KEY: &str = "Home";
/// See [`ESCAPE_CAP`]; the cap and the name are the same word.
pub const END_KEY: &str = "End";
/// See [`ESCAPE_CAP`].
pub const INSERT_CAP: &str = "Ins";
/// See [`ESCAPE_CAP`].
pub const INSERT: &str = "Insert";
/// See [`ESCAPE_CAP`].
pub const FORWARD_DELETE_CAP: &str = "Del";
/// See [`ESCAPE_CAP`].
pub const FORWARD_DELETE: &str = "Forward Delete";

/// The key bar's cap of function key `number` (1 to 12).
pub fn function_key_cap(number: u8) -> String {
    format!("F{number}")
}

/// What VoiceOver calls function key `number` (1 to 12).
pub fn function_key(number: u8) -> String {
    format!("Function key F{number}")
}

/// The VoiceOver action that locks the modifier `name` (one of [`SHIFT`] and the rest) down.
pub fn lock_key(name: &str) -> String {
    format!("Lock {name}")
}

/// The VoiceOver action that lets go of the modifier `name` while it is locked.
pub fn unlock_key(name: &str) -> String {
    format!("Unlock {name}")
}

/// The VoiceOver action that sends `character` with the modifier `name` held, such as
/// "Send Control C".
pub fn send_combo(name: &str, character: &str) -> String {
    format!("Send {name} {character}")
}

/// What a session that is over says where the core gives no sentence of its own.
pub const DISCONNECTED: &str = "Disconnected.";

// What a scanned code comes to, over the LAN or over Tailscale, of the computer `name`: the
// short name the code carries, or its address (the QR Tailscale design, section 5).

/// The host on this network took the scanned code.
pub fn paired_over_lan(name: &str) -> String {
    format!("Paired with {name}. It's saved on this iPhone.")
}

/// While a scanned code's Tailscale route is joined.
pub fn connecting_over_tailscale(name: &str) -> String {
    format!("Connecting to {name} over Tailscale\u{2026}")
}

/// The host let this device in over Tailscale and proved the key the code carries.
pub fn joined_over_tailscale(name: &str) -> String {
    format!("Connected to {name} over Tailscale. It's saved on this iPhone.")
}

/// The host let this device in over Tailscale and proved the key, and this device could not
/// save its route.
pub fn joined_not_saved(name: &str) -> String {
    format!(
        "Connected to {name} over Tailscale, but this iPhone couldn't save it. Scan the code \
         again to save it."
    )
}

/// The computer answered over Tailscale that it does not let this device in. Nothing proves
/// who answered so, so the words say what the computer answered. Where the screen offers
/// another try, they end by naming it.
pub fn tailscale_refused(name: &str, offers_try_again: bool) -> String {
    let refused = format!(
        "{name} doesn't let this device in over Tailscale yet. Add an RDX grant for it in the \
         Tailscale admin console (open Access in RDX on {name} to copy the rule)."
    );
    if offers_try_again {
        format!("{refused} Then tap {}.", crate::app::TRY_AGAIN)
    } else {
        refused
    }
}

/// The computer closed the connection over Tailscale before it said anything.
pub fn tailscale_closed(name: &str) -> String {
    format!(
        "{name} didn't let this iPhone in. Over Tailscale, RDX admits only the computer owner's \
         own devices that have an RDX grant."
    )
}

/// The computer that answered over Tailscale holds another key than the scanned code.
pub const KEY_MISMATCH: &str =
    "The computer that answered isn't the one that showed this code. Nothing was sent to it.";

/// The computer answered over Tailscale without a key it signed.
pub fn no_signed_key(name: &str) -> String {
    format!(
        "RDX on {name} is too old to prove who it is over Tailscale. Update it, or join the same \
         Wi-Fi."
    )
}

/// Neither the computer's network nor Tailscale is there to reach it by.
pub fn no_route(name: &str) -> String {
    format!(
        "This iPhone isn't on {name}'s network, and Tailscale isn't on. Join that Wi-Fi or turn \
         on Tailscale."
    )
}

/// The computer's pairing is no longer saved on this device, so nothing was dialed: pairing
/// again is the only way back.
pub fn pairing_gone(name: &str) -> String {
    format!(
        "This device no longer has a saved pairing with {name}. Pair it again with a new pairing \
         code from RDX on that computer."
    )
}

/// The computer's network is not this device's, and its code carries no Tailscale route, so
/// joining that network is the only way to it.
pub fn not_on_network(name: &str) -> String {
    format!(
        "This iPhone isn't on {name}'s network, and the code has no Tailscale address. Join \
         that Wi-Fi."
    )
}

/// The scanned code is a host's code-free one, which joins only over Tailscale, and Tailscale
/// isn't on.
pub fn tailscale_off(name: &str) -> String {
    format!(
        "This code joins {name} only over Tailscale, and Tailscale isn't on. Turn on Tailscale."
    )
}

/// Nothing answered at the computer's Tailscale address, which RDX listens on at `port`.
pub fn no_answer(name: &str, port: u16) -> String {
    format!(
        "{name} didn't answer over Tailscale. Check that RDX is hosting there and that your \
         tailnet policy lets this device reach port {port}."
    )
}

/// A computer's line on the home where it is reached over Tailscale.
pub const OVER_TAILSCALE: &str = "Over Tailscale";

/// The search field's placeholder. Search finds the open sessions, the computers, the saved
/// connections and the snippets together.
pub const SEARCH_PROMPT: &str = "Computers, connections, snippets";

/// What search says before anything is typed.
pub const SEARCH_EMPTY: &str = "Find a computer, session, connection or snippet.";

/// The title search shows when nothing matches.
pub const SEARCH_NO_MATCHES: &str = "No matches";

/// The heading of the open sessions among search's results.
pub const SEARCH_SESSIONS_HEADING: &str = "Your sessions";

/// The line under `SEARCH_NO_MATCHES`, naming what was typed.
pub fn search_no_match(query: &str) -> String {
    format!("Nothing matches \"{query}\".")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The port every host gives is not told on the home; a port that differs is what tells two
    /// computers at one address apart, so it stays.
    #[test]
    fn only_the_default_port_is_left_out_of_an_address() {
        for (address, shown) in [
            ("192.0.2.10:49379", "192.0.2.10"),
            ("192.0.2.10:5000", "192.0.2.10:5000"),
            ("192.0.2.10:149379", "192.0.2.10:149379"),
            ("192.0.2.10", "192.0.2.10"),
            ("[2001:db8::1]:49379", "2001:db8::1"),
            ("[2001:db8::1]:5000", "[2001:db8::1]:5000"),
        ] {
            assert_eq!(readable_address(address, 49379), shown, "{address}");
        }
    }

    /// What search says when nothing matches names what was typed, as it was typed.
    #[test]
    fn search_names_the_query_that_matched_nothing() {
        assert_eq!(search_no_match("prod box"), "Nothing matches \"prod box\".");
    }

    /// The mobile app has no terminal: its pairing and connection copy never names CLI commands
    /// or flags.
    #[test]
    fn mobile_words_never_name_cli_commands_or_flags() {
        let samples = [
            EMPTY_MESSAGE.to_owned(),
            ADDRESS_HINT.to_owned(),
            CODE_HINT.to_owned(),
            SCAN_HINT.to_owned(),
            grants_missing("192.0.2.10:49379", true, true).unwrap(),
            tailscale_refused("studio", true),
            pairing_gone("studio"),
            no_answer("studio", 49379),
        ];
        for text in samples {
            assert!(!text.contains("rdx "), "{text}");
            assert!(!text.contains("--"), "{text}");
        }
    }
}
