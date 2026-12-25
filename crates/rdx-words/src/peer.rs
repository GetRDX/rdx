//! What `rdx host` and the interface's Host tab say of a device that just tried to reach the
//! running host or joined it (the QR Tailscale pairing design, §4). The caller puts in what
//! the host's own records say of the device: the name and system Tailscale gave the host, or
//! the id of a LAN pairing and the name that computer reported for itself. Every line is
//! said in a terminal or the interface, never in a log.

/// A device of the owner's that Tailscale told the host about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Device<'a> {
    /// What Tailscale calls it, where it gave a name.
    pub name: Option<&'a str>,
    /// The system it reports, as a person reads it ("iOS").
    pub os: Option<&'a str>,
}

impl Device<'_> {
    /// `iphone-17 (iOS)`, or what stands for it without a name.
    fn called(self, unnamed: &str) -> String {
        let name = self.name.unwrap_or(unnamed);
        match self.os {
            Some(os) => format!("{name} ({os})"),
            None => name.to_owned(),
        }
    }
}

/// How a terminal is told to let in a device that has no grant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LetIn<'a> {
    /// `rdx host access snippet` with this word, which a shell takes as the device's name.
    Command(&'a str),
    /// No name of the device is one safe word of a command: the command with no device
    /// lists every device with the command for it.
    Choose,
}

const LET_IN: &str = " To let it in: ";
const SNIPPET: &str = "rdx host access snippet ";
const THEN_ADD: &str = ", then add the lines in the Tailscale admin console.";
const CHOOSE: &str =
    "run rdx host access snippet, find it there and add its lines in the Tailscale admin console.";
/// The interface's way to the same lines: the access card, the device, and its lines.
const IN_INTERFACE: &str =
    "press t, select it and press s, then add the lines in the Tailscale admin console.";
const SEE_IN_TERMINAL: &str = " Run rdx host access to see it.";
const SEE_IN_INTERFACE: &str = " Press t to see it.";
const UNNAMED_TAILSCALE: &str = "One of your Tailscale devices";

/// A device of the owner's that the host let in over Tailscale by its grant.
pub fn joined_over_tailscale(device: Device) -> String {
    format!(
        "{} joined over Tailscale.",
        device.called(UNNAMED_TAILSCALE)
    )
}

/// A device of the owner's that the host refused over Tailscale because it holds no grant.
pub fn refused_not_granted(device: Device, let_in: LetIn) -> String {
    let who = match device.name {
        Some(_) => format!("{}, one of your Tailscale devices,", device.called("")),
        None => device.called(UNNAMED_TAILSCALE),
    };
    let how = match let_in {
        LetIn::Command(word) => format!("{SNIPPET}{word}{THEN_ADD}"),
        LetIn::Choose => CHOOSE.to_owned(),
    };
    format!("{who} tried to join and has no RDX grant.{LET_IN}{how}")
}

/// A device of the owner's that the host refused because its grant holds a value this build
/// cannot read, which lets it in nowhere.
pub fn refused_not_understood(device: Device) -> String {
    let who = match device.name {
        Some(_) => format!("{}, one of your Tailscale devices,", device.called("")),
        None => device.called(UNNAMED_TAILSCALE),
    };
    format!(
        "{who} tried to join, and its RDX grant has a value this RDX cannot read.{SEE_IN_TERMINAL}"
    )
}

/// A computer that the host paired over the local network with its one-time code. It is
/// known only by the id its pairing is listed under.
pub fn paired_over_lan(device_id: &str) -> String {
    format!(
        "A device paired over the local network ({}).",
        short(device_id)
    )
}

/// A paired computer that joined over the local network. `reported` is the name it gave
/// itself, which nobody checked, so it is marked `~`.
pub fn joined_over_lan(reported: Option<&str>, device_id: &str) -> String {
    let who = match reported {
        Some(name) => format!("~{name}"),
        None => "A paired device".to_owned(),
    };
    format!(
        "{who} ({}) joined over the local network.",
        short(device_id)
    )
}

/// `device 3f9a…`: enough of a pairing's id to find it in `rdx devices`.
fn short(device_id: &str) -> String {
    let start: String = device_id.chars().take(4).collect();
    format!("device {start}…")
}

/// A line of these as the interface says it, where it names what to do in a terminal: the
/// interface names its own keys. None for any other line.
pub fn in_interface(line: &str) -> Option<String> {
    if let Some(head) = line.strip_suffix(SEE_IN_TERMINAL) {
        return Some(format!("{head}{SEE_IN_INTERFACE}"));
    }
    // A command's word holds no colon, so the last of these is the line's own.
    let (head, how) = line.rsplit_once(LET_IN)?;
    let word = how
        .strip_prefix(SNIPPET)
        .and_then(|rest| rest.strip_suffix(THEN_ADD));
    let is_terminal = how == CHOOSE || word.is_some_and(|word| !word.contains(':'));
    is_terminal.then(|| format!("{head}{LET_IN}{IN_INTERFACE}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PHONE: Device = Device {
        name: Some("iphone-17"),
        os: Some("iOS"),
    };

    /// The terminal names a command; the interface its keys, for the same device.
    #[test]
    fn a_refused_device_is_let_in_by_the_command_in_a_terminal_and_by_keys_in_the_interface() {
        let terminal = refused_not_granted(PHONE, LetIn::Command("iphone-17"));
        assert_eq!(
            terminal,
            "iphone-17 (iOS), one of your Tailscale devices, tried to join and has no RDX grant. \
             To let it in: rdx host access snippet iphone-17, then add the lines in the \
             Tailscale admin console."
        );
        let keys = "iphone-17 (iOS), one of your Tailscale devices, tried to join and has no \
            RDX grant. To let it in: press t, select it and press s, then add the lines in the \
            Tailscale admin console.";
        assert_eq!(in_interface(&terminal).as_deref(), Some(keys));
        // A name can hold the words that come before the command; it is still that device's.
        let named = Device {
            name: Some("a. To let it in: rdx host access snippet b"),
            os: None,
        };
        let terminal = refused_not_granted(named, LetIn::Choose);
        let interface = in_interface(&terminal).unwrap();
        assert!(interface.starts_with("a. To let it in: rdx host access snippet b, one of"));
        assert!(interface.ends_with(IN_INTERFACE));
        let unread = refused_not_understood(PHONE);
        assert!(in_interface(&unread)
            .unwrap()
            .ends_with(" Press t to see it."));
        for other in [
            joined_over_tailscale(PHONE),
            paired_over_lan("3f9a0b1c2d3e"),
        ] {
            assert_eq!(in_interface(&other), None);
        }
    }
}
