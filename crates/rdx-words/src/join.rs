//! What `rdx join` says of a join to a Tailscale host that failed, once it asked that host
//! itself what went wrong: which step failed, why, and what to do. The viewer's own reason
//! names none of these, because its owner reports only a fixed code.
//!
//! Every sentence takes the host as [`host`] wrote it; the caller puts the name and the
//! addresses in.

use std::net::SocketAddr;

use crate::mac_settings::ControlPane;

/// The host a sentence is about: the name the join was typed with, when it was typed as a
/// name, at the addresses that were tried.
pub fn host(name: Option<&str>, addresses: &[SocketAddr]) -> String {
    let addresses = addresses
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(" or ");
    match name {
        Some(name) => format!("{name} at {addresses}"),
        None => addresses,
    }
}

/// The connection was refused, or closed before the host said anything: nothing listens for
/// RDX there, or what listens is not answering as a host.
pub fn nothing_accepted(host: &str) -> String {
    format!(
        "Could not connect to {host}: nothing accepted the connection, or it was closed before RDX answered. Check that rdx host is running on that computer."
    )
}

/// Nothing answered the connection on RDX's `port` at all: the computer is off or offline,
/// or a firewall or the tailnet policy drops the connection without a word, which a closed
/// port behind a firewall also does while a ping still answers.
pub fn no_answer(host: &str, port: u16) -> String {
    format!(
        "Could not connect to {host}: it did not answer on the RDX port. Check that it is on and connected to Tailscale, that rdx host is running there, and that the tailnet policy and its firewall allow port {port}."
    )
}

/// The host was reached and the RDX exchange did not complete, which is what a host of
/// another session protocol version does.
pub fn other_version(host: &str) -> String {
    format!(
        "Reached {host}, but its RDX does not speak this version's protocol, or the exchange did not complete. Update both computers to the same RDX build."
    )
}

/// The host was reached and did not prove to be the device the join named.
pub fn not_that_device(host: &str) -> String {
    format!(
        "Reached {host}, but host identity verification failed. Check that it is the device you meant and one of your own Tailscale devices."
    )
}

/// The host was reached at a Tailscale device whose key this computer saved, and did not
/// prove to hold that key, or did not prove to be the device the join named, and gave no
/// signed build report that says it runs another version. `device` is what
/// `rdx devices forget-key` and `rdx update` are given for it: the name or address the join
/// was typed with, or the device's node.
pub fn not_the_saved_key(host: &str, device: &str) -> String {
    format!(
        "Reached {host}, but it did not prove to be the host whose key this computer saved, it is not the device you meant, or it runs another RDX version (rdx update {device}). If RDX's pairing storage on that computer was reset, clear the saved key with rdx devices forget-key {device}, or /forget-key {device} in rdx tui, and join again."
    )
}

/// [`not_the_saved_key`] in the terminal interface, which names its own commands.
pub fn not_the_saved_key_here(host: &str, device: &str) -> String {
    format!(
        "Reached {host}, but it did not prove to be the host whose key this computer saved, it is not the device you meant, or it runs another RDX version (/update {device}). If RDX's pairing storage on that computer was reset, clear the saved key with /forget-key {device}, and join again."
    )
}

/// [`not_the_saved_key`] on an app's card, beside its Clear Saved Key.
pub fn not_the_saved_key_in_app(host: &str) -> String {
    format!(
        "Reached {host}, but it did not prove to be the computer this one saved a key for. It may not be the computer you meant, or it runs another version of RDX. If RDX on that computer was set up again, clear the saved key and try again."
    )
}

/// A Tailscale device whose key this computer saved closed the connection before it answered
/// a request, as a host that stops does and as a connection that is cut ends: nothing says
/// that its key changed.
pub fn not_answered_as_saved(host: &str) -> String {
    format!(
        "{host} did not answer as the host whose key this computer saved (or the connection was cut). Try again in a moment."
    )
}

/// The host was reached at a Tailscale device, and this computer's saved host keys cannot be
/// read, so no host is believed over Tailscale until they are cleared. `device` is as for
/// [`not_the_saved_key`].
pub fn saved_keys_unreadable(host: &str, device: &str) -> String {
    format!(
        "Reached {host}, but this computer's saved host keys cannot be read, so it believes no host over Tailscale. Clear them with rdx devices forget-key {device}, or /forget-key {device} in rdx tui, which clears every saved key, and join again."
    )
}

/// [`saved_keys_unreadable`] in the terminal interface, which clears the keys with its command.
pub fn saved_keys_unreadable_here(host: &str, device: &str) -> String {
    format!(
        "Reached {host}, but this computer's saved host keys cannot be read, so it believes no host over Tailscale. Clear them with /forget-key {device}, which clears every saved key, and join again."
    )
}

/// [`saved_keys_unreadable`] on an app's card, beside its Clear Saved Key.
pub fn saved_keys_unreadable_in_app(host: &str) -> String {
    format!(
        "Reached {host}, but the keys this computer saved for your computers on Tailscale cannot be read, so it trusts none of them. Clear the saved keys, which clears every one, and try again."
    )
}

/// The host was reached at a Tailscale device, and the folder that holds this computer's saved
/// host keys could have been written by another user of this computer, or cannot be found, so
/// no key is read from it and none can be saved there: clearing a key would mend nothing.
pub fn saved_keys_unprotected(host: &str) -> String {
    format!(
        "Reached {host}, but this computer cannot check that it is the host it saved a key for: another user of this computer could change RDX's folder that holds the saved host keys, so they are not read. Make that folder private to this account, then join again."
    )
}

/// What clearing the saved key of `device` says once it is gone, from `rdx devices
/// forget-key` and from the app.
pub fn key_forgotten(device: &str) -> String {
    format!("Cleared the key saved for {device}. The next time this computer reaches it over Tailscale, it saves the key that host signs with.")
}

/// What clearing the saved key of `device` says where none was saved.
pub fn no_key_saved(device: &str) -> String {
    format!("No key is saved for {device}.")
}

/// What clearing a saved host key says where the saved keys could not be read, so they were
/// all cleared.
pub const KEYS_ALL_FORGOTTEN: &str = "The saved host keys could not be read, so they were all cleared. Each Tailscale host is saved again the next time this computer reaches it.";

/// What clearing a saved host key answers in a run that `RDX_STATE_DIR` isolates, from
/// `rdx devices forget-key` and from the app: the keys are the installed RDX's.
pub const KEYS_ISOLATED: &str = "The host keys this computer saved belong to the installed RDX, so they are not changed while RDX_STATE_DIR is set.";

/// What clearing a saved host key answers where the saved keys could not be changed.
/// The raw OS error text is never echoed because it may contain local paths or usernames.
pub fn keys_not_changed(error: &str) -> String {
    let lower = error.to_ascii_lowercase();
    if lower.contains("permission denied") || lower.contains("access is denied") {
        "The saved host keys could not be changed because permission was denied. Check the folder's permissions and try again.".to_owned()
    } else {
        "The saved host keys could not be changed. Check that RDX's folder is writable and try again.".to_owned()
    }
}

/// The join failed for `reason` and the host answered when it was asked just after.
pub fn answers_now(reason: &str, host: &str) -> String {
    format!("{reason} Asked again just now, {host} answered, so try again.")
}

/// The join failed for `reason` and asking the host just after ended in `found`.
pub fn found(reason: &str, host: &str, found: &str) -> String {
    format!("{reason} Asking {host} again found: {found}.")
}

/// The host was reached and told that it cannot take a session because it lacks a grant it
/// needs, which asking again does not change. `screen` and `accessibility` say which of the
/// two it reported as not granted; None where neither is. A macOS host is the only one that
/// reports a grant as not granted, so the settings path is macOS's. The host's macOS version
/// is not known here, so the control pane is named both ways.
pub fn grants_missing(host: &str, screen: bool, accessibility: bool) -> Option<String> {
    let missing = match (screen, accessibility) {
        (true, true) => format!("Screen Recording and {} are", ControlPane::Either.name()),
        (true, false) => "Screen Recording is".to_owned(),
        (false, true) => format!("{} is", ControlPane::Either.name()),
        (false, false) => return None,
    };
    Some(format!(
        "Reached {host}, but it cannot take a session: {missing} not granted to RDX Host there. On that computer, allow RDX Host in System Settings > Privacy & Security, then restart rdx host there."
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_grant_names_only_what_is_missing() {
        let host = "macmini at 192.0.2.1:49379";
        let said = |screen, accessibility| grants_missing(host, screen, accessibility);
        let tail = "not granted to RDX Host there. On that computer, allow RDX Host in System Settings > Privacy & Security, then restart rdx host there.";
        assert_eq!(
            said(true, false),
            Some(format!(
                "Reached {host}, but it cannot take a session: Screen Recording is {tail}"
            ))
        );
        assert_eq!(
            said(false, true),
            Some(format!(
                "Reached {host}, but it cannot take a session: Accessibility (Device Control and Data Access on macOS 27) is {tail}"
            ))
        );
        assert_eq!(
            said(true, true),
            Some(format!("Reached {host}, but it cannot take a session: Screen Recording and Accessibility (Device Control and Data Access on macOS 27) are {tail}"))
        );
        assert_eq!(said(false, false), None);
    }

    #[test]
    fn keys_not_changed_never_echoes_raw_os_errors_or_paths() {
        let home_prefix = ["", "Users", ""].join("/");
        let leaked = format!(
            "{home_prefix}example/Library/RDX/host-keys.json: os error 13 (Permission denied)"
        );
        let denied = keys_not_changed(&leaked);
        assert!(denied.contains("permission was denied"), "{denied}");
        assert!(!denied.contains(&home_prefix), "{denied}");
        assert!(!denied.contains("host-keys.json"), "{denied}");

        let generic = keys_not_changed("custom internal sqlite error at /tmp/secret");
        assert!(!generic.contains("sqlite"), "{generic}");
        assert!(!generic.contains("/tmp/secret"), "{generic}");
    }
}
