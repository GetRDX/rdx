//! Which of the owner's devices hold the grant toward this computer, and which of them tried
//! to reach its host and were refused.
//!
//! The grants are what the local Tailscale says now, read as a host's admission reads them
//! and through the program the host on this computer asks. The devices that tried are the
//! list the host keeps. Both name the owner's own devices, so what is made here is shown to
//! the person at this computer and goes to no log.
use super::snippet;
use crate::discovery::{
    safe_text,
    tailnet::{self, OwnDevice},
    Unread,
};
use rdx_session::access::{self, Asked, Capability, GrantedPolicy, HostLookup};
use std::borrow::Cow;
use std::time::{SystemTime, UNIX_EPOCH};

const UNNAMED: &str = "(unnamed)";
const ASKED_UNREADABLE: &str = "The devices that tried to reach this host could not be read.";
pub(super) const NO_DEVICES: &str = "No other device of yours is in Tailscale.";
const SNIPPET_HINT: &str = "rdx host access snippet <device> prints the lines that grant that device in the Tailscale admin console.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Grant {
    Granted,
    Structured(GrantedPolicy),
    NotGranted,
    NotUnderstood,
    Unknown,
}

impl Grant {
    pub(super) fn of(capability: Option<Capability>) -> Self {
        match capability {
            Some(Capability::LegacyFull) => Self::Granted,
            Some(Capability::Structured(policy)) => Self::Structured(policy),
            Some(Capability::Absent) => Self::NotGranted,
            Some(Capability::NotUnderstood) => Self::NotUnderstood,
            None => Self::Unknown,
        }
    }

    pub fn is_granted(self) -> bool {
        matches!(self, Self::Granted | Self::Structured(_))
    }

    pub fn words(self) -> Cow<'static, str> {
        match self {
            Self::Granted => Cow::Borrowed("granted"),
            Self::Structured(policy) => Cow::Owned(structured_words(policy)),
            Self::NotGranted => Cow::Borrowed("not granted"),
            Self::NotUnderstood => Cow::Borrowed("grant not understood by this RDX"),
            Self::Unknown => Cow::Borrowed("unknown"),
        }
    }
}

fn structured_words(policy: GrantedPolicy) -> String {
    let mut parts: Vec<Cow<'static, str>> = Vec::new();
    let all_features =
        policy.allow_clipboard && policy.allow_audio && policy.allow_mic && policy.allow_mcp;
    if policy.allow_control && all_features {
        parts.push(Cow::Borrowed("full"));
    } else if policy.allow_control {
        parts.push(Cow::Borrowed("control"));
    } else {
        parts.push(Cow::Borrowed("view-only"));
    }
    if !(policy.allow_control && all_features) {
        let mut features = Vec::new();
        if policy.allow_clipboard {
            features.push("clipboard");
        }
        if policy.allow_audio {
            features.push("audio");
        }
        if policy.allow_mic {
            features.push("mic");
        }
        if policy.allow_mcp {
            features.push("mcp");
        }
        if !features.is_empty() {
            parts.push(Cow::Owned(features.join("+")));
        }
    }
    if policy.delegated {
        parts.push(Cow::Borrowed("delegated"));
    }
    format!("granted ({})", parts.join(", "))
}

/// One device in the view. The name is cleaned for display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    /// What the command shows, with its placeholder where the device has no name.
    pub name: String,
    /// What the app is sent ([`app_name`]): no placeholder.
    pub own_name: Option<String>,
    /// The device's Tailscale node, by which the interface's card asks `snippet` for its
    /// lines: a name would be looked up again when they are made, and could by then stand
    /// for another device. None where no name stands for the device alone, and for one that
    /// Tailscale lists no longer: no lines can be made for either.
    pub node: Option<String>,
    pub grant: Grant,
    /// How many seconds ago the device last tried to reach this host and was refused.
    pub tried: Option<u64>,
}

/// The view, and what has to be said beside it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct View {
    pub rows: Vec<Row>,
    /// Why Tailscale could not be read, when it could not: RDX asks no program on this
    /// computer, or the program it asked gave no status.
    pub unread: Option<Unread>,
    pub is_asked_unreadable: bool,
}

/// Reads the view. Without `reads_host`, which an isolated run leaves out, the list the
/// installed host keeps is not opened. Bounded by the status read and the whois budget.
pub fn load(reads_host: bool) -> View {
    let asked = if reads_host {
        access::asked()
    } else {
        Ok(Vec::new())
    };
    let is_asked_unreadable = asked.is_err();
    let asked = asked.unwrap_or_default();
    let read = tailnet::read();
    let (peers, this) = match &read {
        Ok(read) => (&read.tailnet.peers[..], Some(&read.tailnet.this)),
        Err(_) => (&[][..], None),
    };
    let devices = devices(peers, this, &asked);
    let asked_about: Vec<&OwnDevice> = devices.iter().collect();
    let held = match &read {
        Ok(read) => read.capabilities(&asked_about),
        Err(_) => vec![None; devices.len()],
    };
    View {
        rows: rows(&devices, peers, &held, &asked, now()),
        unread: read.err(),
        is_asked_unreadable,
    }
}

fn now() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0, |since| since.as_secs())
}

/// The devices of the list the host keeps that the view shows as refused, each with a time
/// under TRIED TO REACH THIS HOST: every one but this computer, whose node is `this` where
/// Tailscale said it. Its host lets it in by nothing, so it neither holds nor lacks a
/// grant, and a host of this build does not list it. A list that an earlier build kept can
/// still name it. A line that counts the devices that tried counts these.
pub fn refused_others<'a>(
    asked: &'a [Asked],
    this: Option<&'a str>,
) -> impl Iterator<Item = &'a Asked> {
    let is_other = move |refused: &&Asked| this != Some(refused.node.as_str());
    asked.iter().filter(is_other)
}

/// The devices the view is about: the owner's other devices, then each device that was
/// refused and is not among them, under the name and addresses the host kept. This computer
/// is none of them (`refused_others`).
fn devices(peers: &[OwnDevice], this: Option<&OwnDevice>, asked: &[Asked]) -> Vec<OwnDevice> {
    let mut devices = peers.to_vec();
    for refused in refused_others(asked, this.map(|this| this.node.as_str())) {
        if devices.iter().any(|device| device.node == refused.node) {
            continue;
        }
        // The host kept what the device was called, not the name Tailscale gave it.
        devices.push(OwnDevice {
            node: refused.node.clone(),
            name: safe_text(refused.name.as_deref().unwrap_or_default()),
            tailscale_name: String::new(),
            addresses: refused.addresses.clone(),
        });
    }
    devices
}

/// The rows by name: each device with what it holds and when it last tried. `peers` are the
/// ones of `devices` that Tailscale lists, which are the ones lines can be made for.
fn rows(
    devices: &[OwnDevice],
    peers: &[OwnDevice],
    held: &[Option<Capability>],
    asked: &[Asked],
    now: u64,
) -> Vec<Row> {
    let tried = |node: &str| {
        let refused = asked.iter().find(|refused| refused.node == node)?;
        Some(now.saturating_sub(refused.last_asked))
    };
    let mut rows: Vec<Row> = devices
        .iter()
        .zip(held)
        .map(|(device, capability)| Row {
            name: shown_name(device, devices),
            own_name: app_name(device, devices),
            node: snippet::name_of(device, peers).map(|_| device.node.clone()),
            grant: Grant::of(*capability),
            tried: tried(&device.node),
        })
        .collect();
    rows.sort_by_key(|row| row.name.to_lowercase());
    rows
}

pub(super) fn label(name: &str) -> String {
    let name = safe_text(name);
    if name.trim().is_empty() {
        UNNAMED.to_owned()
    } else {
        name
    }
}

/// What a device is called where a person has to tell it from the others of `devices`. Two
/// devices can report one host name, and one can report the name Tailscale gives another:
/// the name Tailscale gives the device then stands in front (`OwnDevice::told_apart_by`).
/// No two devices have that one, `snippet` takes it, and in front it is still read where a
/// narrow row cuts the name short.
pub(super) fn shown_name(device: &OwnDevice, devices: &[OwnDevice]) -> String {
    let name = label(&device.name);
    match device.told_apart_by(devices) {
        Some(unique) => format!("{unique} ({name})"),
        None => name,
    }
}

/// The same for the app, without the command's placeholder: the device's own name, the name
/// Tailscale gives it in front where that tells it apart (or alone, where it has no name of its
/// own), and None where it has neither.
fn app_name(device: &OwnDevice, devices: &[OwnDevice]) -> Option<String> {
    let name = safe_text(&device.name);
    let own = (!name.trim().is_empty()).then_some(name);
    match (device.told_apart_by(devices), own) {
        (Some(unique), Some(own)) => Some(format!("{unique} ({own})")),
        (Some(unique), None) => Some(unique.to_owned()),
        (None, own) => own,
    }
}

pub use rdx_words::ago;

/// What stands beside the rows: why they are missing. Where RDX asks no Tailscale program
/// that is said once, in the words `rdx doctor` and `rdx list` say it in.
pub fn notes(view: &View) -> Vec<&str> {
    let mut notes = view.unread.as_ref().map_or_else(Vec::new, Unread::lines);
    if view.unread.is_none() && view.rows.is_empty() {
        notes.push(NO_DEVICES);
    }
    if view.is_asked_unreadable {
        notes.push(ASKED_UNREADABLE);
    }
    notes
}

/// The devices under their headings, in columns as wide as their widest cell. No line when
/// there is no device.
fn columns(rows: &[Row]) -> Vec<String> {
    const HEADINGS: [&str; 3] = ["DEVICE", "GRANT", "TRIED TO REACH THIS HOST"];
    if rows.is_empty() {
        return Vec::new();
    }
    let cells = |row: &Row| {
        let tried = row.tried.map(ago).unwrap_or_default();
        [row.name.clone(), row.grant.words().into_owned(), tried]
    };
    let mut table: Vec<[String; 3]> = vec![HEADINGS.map(str::to_owned)];
    table.extend(rows.iter().map(cells));
    let width = |column: usize| table.iter().map(|row| row[column].chars().count()).max();
    let (name, grant) = (width(0).unwrap_or(0), width(1).unwrap_or(0));
    let line = |[device, held, tried]: &[String; 3]| {
        let line = format!("{device:<name$}  {held:<grant$}  {tried}");
        line.trim_end().to_owned()
    };
    table.iter().map(line).collect()
}

/// The view as `rdx host access` prints it. `host_lookup` is what the running host's own
/// report says its lookup gave, where it found no Tailscale program to ask
/// (`rule::host_lookup`), which is said first under the rows: they are what this command
/// reads, which can differ from what that host would, since an elevated Windows host never
/// asks a Scoop install that a command without elevation asks.
pub fn table(view: &View, host_lookup: Option<&HostLookup>) -> Vec<String> {
    let mut lines = columns(&view.rows);
    let host = host_lookup.map_or_else(Vec::new, super::rule::lookup_lines);
    lines.extend(host.into_iter().map(str::to_owned));
    lines.extend(notes(view).into_iter().map(str::to_owned));
    lines.push(SNIPPET_HINT.to_owned());
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdx_session::access::Refusal;

    /// A device Tailscale lists under the name `given`, which its node id here is made of.
    fn device(given: &str, name: &str) -> OwnDevice {
        OwnDevice {
            node: format!("node-{given}"),
            name: name.into(),
            tailscale_name: given.into(),
            addresses: vec!["192.0.2.7".parse().unwrap()],
        }
    }

    fn refused(node: &str, name: Option<&str>, last_asked: u64) -> Asked {
        Asked {
            node: node.into(),
            name: name.map(str::to_owned),
            addresses: vec!["192.0.2.9".parse().unwrap()],
            first_asked: 1_000,
            last_asked,
            reason: Refusal::NotGranted,
            os: None,
        }
    }

    /// A device that was refused is in the view once: as the device Tailscale lists or, when
    /// Tailscale lists it no longer, as the host kept it. This computer is not in the view,
    /// also when a list kept by an earlier build names it. Two devices can report one host
    /// name: the name Tailscale gives each then stands in front, or nothing would say which
    /// of the two holds the grant or was refused.
    ///
    /// Each row also holds the node by which `snippet` is asked for the lines of its device,
    /// and never a name: a name is looked up again when the lines are made. A device
    /// Tailscale lists no longer has none, also where the host kept it under the name of
    /// one that is listed: the lines would otherwise grant another device than the row
    /// shows.
    #[test]
    fn each_device_shows_what_it_holds_and_when_it_was_last_refused() {
        let peers = [
            device("studio", "Studio"),
            device("den", "Den"),
            device("loft", "Loft"),
            device("loft-1", "Loft"),
        ];
        let this = device("self", "Synthetic host");
        let asked = [
            refused("node-den", Some("Den"), 9_700),
            refused("node-self", None, 9_990),
            refused("gone", None, 1_000),
            refused("node-loft-1", Some("Loft"), 9_940),
            refused("studio-before", Some("Studio"), 5_000),
        ];
        let devices = devices(&peers, Some(&this), &asked);
        let nodes: Vec<&str> = devices.iter().map(|device| device.node.as_str()).collect();
        let listed = [
            "node-studio",
            "node-den",
            "node-loft",
            "node-loft-1",
            "gone",
            "studio-before",
        ];
        assert_eq!(nodes, listed);
        assert_eq!(devices[4].addresses, asked[2].addresses);
        let (granted, absent) = (Some(Capability::LegacyFull), Some(Capability::Absent));
        let held = [granted, absent, granted, absent, None, None];
        let rows = rows(&devices, &peers, &held, &asked, 10_000);
        let shown: Vec<(&str, Option<&str>, Grant, Option<u64>)> = rows
            .iter()
            .map(|row| (row.name.as_str(), row.node.as_deref(), row.grant, row.tried))
            .collect();
        let loft_1 = Some("node-loft-1");
        assert_eq!(
            shown,
            [
                ("(unnamed)", None, Grant::Unknown, Some(9_000)),
                ("Den", Some("node-den"), Grant::NotGranted, Some(300)),
                ("loft (Loft)", Some("node-loft"), Grant::Granted, None),
                ("loft-1 (Loft)", loft_1, Grant::NotGranted, Some(60)),
                ("Studio", None, Grant::Unknown, Some(5_000)),
                ("studio (Studio)", Some("node-studio"), Grant::Granted, None),
            ]
        );
    }

    #[test]
    fn structured_grants_format_mode_features_and_delegated() {
        let view_only = GrantedPolicy {
            allow_view: true,
            ..GrantedPolicy::empty()
        };
        let view_audio_delegated = GrantedPolicy {
            allow_view: true,
            allow_audio: true,
            delegated: true,
            ..GrantedPolicy::empty()
        };
        let full_delegated = GrantedPolicy {
            delegated: true,
            ..GrantedPolicy::legacy_owner_full()
        };
        let control_clip = GrantedPolicy {
            allow_view: true,
            allow_control: true,
            allow_clipboard: true,
            ..GrantedPolicy::empty()
        };
        assert_eq!(
            Grant::of(Some(Capability::Structured(view_only))).words(),
            "granted (view-only)"
        );
        assert_eq!(
            Grant::of(Some(Capability::Structured(view_audio_delegated))).words(),
            "granted (view-only, audio, delegated)"
        );
        assert_eq!(
            Grant::of(Some(Capability::Structured(full_delegated))).words(),
            "granted (full, delegated)"
        );
        assert_eq!(
            Grant::of(Some(Capability::Structured(control_clip))).words(),
            "granted (control, clipboard)"
        );
        assert!(Grant::Structured(view_only).is_granted());
    }

    /// The app is sent each device's own name, never the command's placeholder for none: a
    /// device with no name of its own has none, unless the name Tailscale gives it tells it
    /// from another, which it then goes by alone. What the command shows is as before.
    #[test]
    fn the_app_gets_each_devices_own_name_and_never_the_placeholder() {
        let peers = [
            device("garden", ""),
            device("garden-1", " "),
            device("loft", "Loft"),
            device("loft-1", "Loft"),
            device("den", "Den"),
        ];
        let asked = [refused("gone", None, 9_000)];
        let devices = devices(&peers, None, &asked);
        let held = vec![None; devices.len()];
        let rows = rows(&devices, &peers, &held, &asked, 10_000);
        let names: Vec<(&str, Option<&str>)> = rows
            .iter()
            .map(|row| (row.name.as_str(), row.own_name.as_deref()))
            .collect();
        assert_eq!(
            names,
            [
                ("(unnamed)", None),
                ("Den", Some("Den")),
                ("garden ((unnamed))", Some("garden")),
                ("garden-1 ((unnamed))", Some("garden-1")),
                ("loft (Loft)", Some("loft (Loft)")),
                ("loft-1 (Loft)", Some("loft-1 (Loft)")),
            ]
        );
    }

    /// The Host tab counts the devices that tried and points to this view. The count is
    /// the number of rows the view gives a time. This computer, which a list kept by an
    /// earlier build names, is in neither once Tailscale says which node it is, and in
    /// both while Tailscale cannot be read and the view has only the list to show.
    #[test]
    fn the_count_of_devices_that_tried_is_the_number_of_rows_with_a_time() {
        let peers = [device("studio", "Studio"), device("den", "Den")];
        let this = device("self", "Synthetic host");
        let asked = [
            refused("node-den", Some("Den"), 9_700),
            refused("node-self", None, 9_990),
            refused("gone", None, 1_000),
        ];
        for (peers, this, expected) in [(&peers[..], Some(&this), 2), (&[][..], None, 3)] {
            let devices = devices(peers, this, &asked);
            let held = vec![None; devices.len()];
            let rows = rows(&devices, peers, &held, &asked, 10_000);
            let timed = rows.iter().filter(|row| row.tried.is_some()).count();
            let node = this.map(|this| this.node.as_str());
            let counted = refused_others(&asked, node).count();
            assert_eq!((counted, timed), (expected, expected));
        }
    }

    #[test]
    fn the_table_names_every_state_and_says_what_it_could_not_read() {
        let row = |name: &str, grant, tried| Row {
            name: name.into(),
            own_name: Some(name.into()),
            node: None,
            grant,
            tried,
        };
        let view = View {
            rows: vec![
                row("Den", Grant::NotGranted, Some(125)),
                row("Studio", Grant::Granted, None),
                row("Synthetic host", Grant::NotUnderstood, Some(7_300)),
                row("Loft", Grant::Unknown, Some(200_000)),
            ],
            unread: None,
            is_asked_unreadable: true,
        };
        assert_eq!(
            table(&view, None),
            [
                "DEVICE          GRANT                             TRIED TO REACH THIS HOST",
                "Den             not granted                       2 min ago",
                "Studio          granted",
                "Synthetic host  grant not understood by this RDX  2 h ago",
                "Loft            unknown                           2 days ago",
                ASKED_UNREADABLE,
                SNIPPET_HINT,
            ]
        );
        let unread = View {
            unread: Some(Unread::Failed(rdx_words::TAILSCALE_NOT_RUNNING)),
            ..View::default()
        };
        assert_eq!(
            table(&unread, None),
            [rdx_words::TAILSCALE_NOT_RUNNING, SNIPPET_HINT]
        );
        assert_eq!(table(&View::default(), None), [NO_DEVICES, SNIPPET_HINT]);
        assert_eq!([ago(5), ago(86_400)], ["just now", "1 day ago"]);
    }

    /// Where RDX asks no Tailscale program no grant is read through any other: the view
    /// says so once and lists no grant. A program that is there and refused is not said to
    /// be missing: the host's own line says what is wrong with it. Both sentences speak of
    /// a host that starts now, and not of the host that runs: the rule above the table says
    /// what is known of that one, and it may be a host from before the lookup, or one that
    /// began to listen while a program was there and asked, which it goes on asking. The
    /// devices the host refused are still shown, as the host kept them.
    #[test]
    fn a_view_without_a_tailscale_to_ask_says_why_and_shows_no_grant() {
        use crate::discovery::NoProgram;
        const NOT_FOUND: &str = "RDX finds no Tailscale program where it looks for one, so it lists and joins no Tailscale devices, and a host that starts now lets nobody in over Tailscale.";
        const NOT_ASKED: &str = "RDX found a Tailscale program where it looks for one and does not ask it, so it lists and joins no Tailscale devices, and a host of this version that starts now lets nobody in over Tailscale:";
        const LINE: &str = "RDX does not use /usr/local/bin/tailscale: the program belongs to another account. Tailscale stays unavailable until that is corrected or Tailscale.app is installed.";
        let said = |none: NoProgram, rows: Vec<Row>| {
            let view = View {
                rows,
                unread: Some(Unread::NoProgram(none)),
                is_asked_unreadable: false,
            };
            table(&view, None)
        };
        let unfound = said(NoProgram::NotFound, Vec::new());
        assert_eq!(unfound, [NOT_FOUND, SNIPPET_HINT]);
        let unasked = said(NoProgram::Refused(LINE.to_owned()), Vec::new());
        assert_eq!(unasked, [NOT_ASKED, LINE, SNIPPET_HINT]);
        assert!(!unasked.join(" ").contains("finds no Tailscale program"));
        // An endpoint that is not used is said as that, and not as a program that was found.
        const NOT_USED: &str = "RDX found the local Tailscale's own endpoint and does not use it, so it lists and joins no Tailscale devices, and a host of this version that starts now lets nobody in over Tailscale:";
        const ENDPOINT: &str = "RDX does not use the local Tailscale's own endpoint: another account could replace it. Tailscale stays unavailable until that is corrected.";
        let unused = said(NoProgram::Endpoint(ENDPOINT.to_owned()), Vec::new());
        assert_eq!(unused, [NOT_USED, ENDPOINT, SNIPPET_HINT]);
        assert!(!unused.join(" ").contains("Tailscale program"));
        let asked = [refused("gone", Some("Den"), 9_700)];
        let devices = devices(&[], None, &asked);
        let rows = rows(&devices, &[], &[None], &asked, 10_000);
        let kept = said(NoProgram::NotFound, rows);
        let row: Vec<&str> = kept[1].split_whitespace().collect();
        assert_eq!(row.join(" "), "Den unknown 5 min ago");
        assert_eq!(kept[2..], [NOT_FOUND, SNIPPET_HINT]);
    }

    /// An elevated Windows host never asks a Scoop install that this command, without
    /// elevation, asks and reads the grants through. Where the host's own report says that it
    /// found no program to ask, the view says so first, in the host's words: without it the
    /// grants would read as ones that host goes by, and nothing would say that it lets nobody
    /// in. Where this command finds none to ask either, what it says of itself follows.
    #[test]
    fn a_view_says_what_the_running_host_found_where_its_report_says_it_asks_no_tailscale() {
        use crate::discovery::NoProgram;
        use rdx_words::{HOST_NO_PROGRAM, HOST_REFUSED_PROGRAM, NO_PROGRAM, REFUSED_PROGRAM};
        const LINE: &str = r"RDX does not use ~\scoop\apps\tailscale\current\tailscale.exe: an elevated RDX does not run a program from the account's own folders. Tailscale stays unavailable to it until Tailscale is installed with its own installer.";
        let row = Row {
            name: "Studio".into(),
            own_name: Some("Studio".into()),
            node: Some("node-studio".into()),
            grant: Grant::Granted,
            tried: None,
        };
        let refused = HostLookup::Refused { line: LINE.into() };
        let view = View {
            rows: vec![row],
            ..View::default()
        };
        let said = table(&view, Some(&refused));
        assert_eq!(said[2..], [HOST_REFUSED_PROGRAM, LINE, SNIPPET_HINT]);
        let both = View {
            unread: Some(Unread::NoProgram(NoProgram::Refused(LINE.into()))),
            ..View::default()
        };
        let said = [
            HOST_REFUSED_PROGRAM,
            LINE,
            REFUSED_PROGRAM,
            LINE,
            SNIPPET_HINT,
        ];
        assert_eq!(table(&both, Some(&refused)), said);
        let none = View {
            unread: Some(Unread::NoProgram(NoProgram::NotFound)),
            ..View::default()
        };
        let not_found = Some(&HostLookup::NotFound);
        assert_eq!(
            table(&none, not_found),
            [HOST_NO_PROGRAM, NO_PROGRAM, SNIPPET_HINT]
        );
    }
}
