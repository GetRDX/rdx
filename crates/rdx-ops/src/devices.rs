//! `rdx devices`: list, name and forget saved LAN pairings on this computer.
#![cfg_attr(
    not(any(target_os = "macos", target_os = "linux", target_os = "windows")),
    allow(dead_code)
)]
use crate::pairing_names;
use serde::Serialize;
use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;

/// Shortest id prefix accepted by `forget`, so a typo rarely matches another device.
const MIN_ID_PREFIX: usize = 4;

#[derive(Debug, PartialEq)]
pub enum Command {
    List {
        json: bool,
    },
    Forget {
        id: String,
    },
    /// Sets the nickname of a pairing, or clears it when there is none.
    Name {
        id: String,
        name: Option<String>,
    },
    /// Gives a Tailscale machine a name shown on this computer only, or clears it
    /// (`rdx_devices::device_names`). `id` is the machine's row id, `tailscale:<node>`.
    NameMachine {
        id: String,
        name: Option<String>,
    },
    /// Says whether this computer tells the hosts it joins what it is called, or saves that it
    /// does (`Some(true)`) or does not.
    ShareName {
        share: Option<bool>,
    },
    /// Clears the key this computer saved for a host it reaches over Tailscale.
    ForgetKey {
        device: String,
    },
    /// Shows or saves which groups the device list shows.
    Groups(crate::device_groups_cmd::Command),
}

const INVALID_ID: &str =
    "Invalid device id. Run rdx devices to list ids, then rdx devices forget <id>.";
const NAME_USAGE: &str = "Invalid device id or name. Run rdx devices to list ids, then rdx devices name <id> <name>, or rdx devices name <id> --clear.";
const SHARE_NAME_USAGE: &str = "Invalid arguments. Run rdx devices share-name to see the setting, or rdx devices share-name on or off to change it.";

/// Parses the words after `devices` (or its `pairings` alias).
pub fn parse(words: &[&str]) -> Result<Command, &'static str> {
    match words {
        [] => Ok(Command::List { json: false }),
        ["--json"] => Ok(Command::List { json: true }),
        ["forget", id] if is_id_prefix(id) => Ok(Command::Forget {
            id: id.to_ascii_lowercase(),
        }),
        ["forget", ..] => Err(INVALID_ID),
        ["name", id, name @ ..] if is_id_prefix(id) => Ok(Command::Name {
            id: id.to_ascii_lowercase(),
            name: name_argument(name)?,
        }),
        // A Tailscale machine's row id keeps its case: the node id is case-sensitive.
        ["name", id, name @ ..] if rdx_devices::device_names::is_machine_id(id) => {
            Ok(Command::NameMachine {
                id: (*id).to_owned(),
                name: name_argument(name)?,
            })
        }
        ["name", ..] => Err(NAME_USAGE),
        ["share-name"] => Ok(Command::ShareName { share: None }),
        ["share-name", "on"] => Ok(Command::ShareName { share: Some(true) }),
        ["share-name", "off"] => Ok(Command::ShareName { share: Some(false) }),
        ["share-name", ..] => Err(SHARE_NAME_USAGE),
        ["forget-key", device] => Ok(Command::ForgetKey {
            device: (*device).to_owned(),
        }),
        ["forget-key", ..] => Err(crate::host_keys::USAGE),
        ["groups", rest @ ..] => crate::device_groups_cmd::parse(rest).map(Command::Groups),
        _ => Err("Invalid arguments. Run rdx --help for supported commands."),
    }
}

/// The words after the id: `--clear` for no name, otherwise the name, whose words the shell
/// split at spaces.
fn name_argument(words: &[&str]) -> Result<Option<String>, &'static str> {
    match words {
        [] => Err(NAME_USAGE),
        ["--clear"] => Ok(None),
        words => pairing_names::clean(&words.join(" ")).map(Some),
    }
}

/// Whether `id` is text that `forget` and `name` take for a pairing's id: the beginning of
/// one, long enough to be meant.
pub fn is_id_prefix(id: &str) -> bool {
    id.len() >= MIN_ID_PREFIX && id.chars().all(|c| c.is_ascii_hexdigit())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Relationship {
    /// A viewer allowed to control this computer.
    ControlsThisComputer,
    /// A host this computer can join.
    JoinableHost,
}
impl Relationship {
    pub fn label(self) -> &'static str {
        match self {
            Self::ControlsThisComputer => "can control this computer",
            Self::JoinableHost => "host this computer joins",
        }
    }

    /// What the list calls the group of pairings in this role.
    fn heading(self) -> &'static str {
        match self {
            Self::ControlsThisComputer => "Computers that can control this computer",
            Self::JoinableHost => "Hosts this computer joins",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Paired,
    Pending,
    Forgotten,
}
impl Status {
    pub fn label(self) -> &'static str {
        match self {
            Self::Paired => "paired",
            Self::Pending => "pending",
            Self::Forgotten => "forgotten",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Pairing {
    pub id: String,
    pub relationship: Relationship,
    pub status: Status,
    /// Last saved address of a joinable host. Hosts do not record viewer addresses.
    pub address: Option<String>,
    /// The name the pairing has on this computer, if any. Left out of the JSON when there is
    /// none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Whether a person typed that name or it was given when the pairing was made. In the JSON
    /// only beside a name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name_kind: Option<pairing_names::Kind>,
    /// The name a computer that controls this one reported to this computer's host about
    /// itself. Untrusted: a label that passed the rule for a name, never a way to choose a
    /// pairing. In the JSON only when there is one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reported_name: Option<String>,
    /// The handle a host this computer joins is kept under in the viewer's store, which names
    /// that one saved pairing to the viewer's owner. Not in the JSON.
    #[serde(skip)]
    pub handle: Option<[u8; 16]>,
}

/// Who gave the name a pairing is shown under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Giver {
    /// A person, on this computer.
    Typed,
    /// The computer itself, when it joined this one.
    Reported,
    /// Nobody: the name was given when the pairing was made.
    Automatic,
}

/// The longest name the list's NAME column holds. A longer one is cut there and printed whole
/// under its row, so a row stays within 80 columns: 27 + 12 + 9 + 21 and three gaps of two.
const NAME_COLUMN_MAX: usize = 27;
const NAME_HEADER: &str = "NAME";
const ID_COLUMN: usize = 12;
const STATUS_COLUMN: usize = 9;
/// What the list says of a pairing that nothing has a name for, in brackets so that it is not
/// taken for a name.
const UNNAMED_VIEWER: &str = "(unnamed viewer)";
const UNNAMED_HOST: &str = "(unnamed host)";
const JOIN_HINT: &str = "Run rdx join <id> to join a host listed above.";
const NAME_HINT: &str = "Run rdx devices name <id> <name> to name a pairing.";
const FORGET_HINT: &str = "Run rdx devices forget <id> to stop a device from connecting.";
const NAME_LEGEND: &str =
    "~ not typed here: the name that computer reported, or one made when it paired.";

impl Pairing {
    /// What the list's NAME column holds: the name the pairing is shown under, marked `~` when
    /// nobody typed it here, else what is known of the pairing without a name: where a host
    /// was last joined, or that it is a viewer.
    pub fn list_name(&self) -> String {
        match self.shown_name() {
            Some((name, Giver::Typed)) => name.to_owned(),
            Some((name, Giver::Reported | Giver::Automatic)) => format!("~{name}"),
            None => match (self.relationship, self.address.as_deref()) {
                (Relationship::ControlsThisComputer, _) => UNNAMED_VIEWER.to_owned(),
                (Relationship::JoinableHost, Some(address)) => {
                    let host = address.rsplit_once(':').map_or(address, |(host, _)| host);
                    format!("(host at {host})")
                }
                (Relationship::JoinableHost, None) => UNNAMED_HOST.to_owned(),
            },
        }
    }

    fn is_live(&self) -> bool {
        self.status != Status::Forgotten
    }

    /// Whether `rdx devices name` has something to do for it: it is saved and nothing names it.
    fn is_unnamed(&self) -> bool {
        self.is_live() && self.shown_name().is_none()
    }

    /// The name the pairing is shown under and who gave it: a name typed on this computer, else
    /// the one the computer reported for itself, else an automatic one.
    fn shown_name(&self) -> Option<(&str, Giver)> {
        let is_automatic = self.name_kind == Some(pairing_names::Kind::Automatic);
        let saved = self.name.as_deref();
        let typed = saved
            .filter(|_| !is_automatic)
            .map(|name| (name, Giver::Typed));
        let reported = || {
            self.reported_name
                .as_deref()
                .map(|name| (name, Giver::Reported))
        };
        let automatic = || saved.map(|name| (name, Giver::Automatic));
        typed.or_else(reported).or_else(automatic)
    }

    /// How messages call the pairing: the name it is shown under with the id, or the id alone.
    fn called(&self) -> String {
        match self.shown_name() {
            Some((name, _)) => format!("{name} ({})", self.id),
            None => self.id.clone(),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub schema_version: u8,
    pub pairings: Vec<Pairing>,
}

/// The saved pairings as listed, and why their nicknames are missing when they could not be
/// read: the list is still worth showing without them.
#[derive(Debug, Default)]
pub struct Listed {
    pub pairings: Vec<Pairing>,
    pub names_warning: Option<&'static str>,
}

/// Gives each pairing that is still saved its name. A forgotten one has none: its name went
/// with it. A name is saved by id, and one computer has the same id as a host this computer
/// joins and as a computer that controls this one. The time such a computer paired with this
/// one reads "Viewer paired", so it is no name for a host: it is left off a computer this one
/// finished pairing with as a host, in both of its rows, and off the row of a host whose
/// pairing was only begun.
fn add_names(pairings: &mut [Pairing], names: &pairing_names::Names) {
    let is_joined = |pairing: &Pairing| {
        pairing.relationship == Relationship::JoinableHost && pairing.status == Status::Paired
    };
    let joined: Vec<String> = pairings
        .iter()
        .filter(|pairing| is_joined(pairing))
        .map(|pairing| pairing.id.clone())
        .collect();
    let live = pairings
        .iter_mut()
        .filter(|pairing| pairing.status != Status::Forgotten);
    for pairing in live {
        let is_host =
            pairing.relationship == Relationship::JoinableHost || joined.contains(&pairing.id);
        let is_left_off = is_host && names.is_time_of_pairing(&pairing.id);
        let id = (!is_left_off).then_some(pairing.id.as_str());
        pairing.name = id.and_then(|id| names.get(id)).map(str::to_owned);
        pairing.name_kind = id.and_then(|id| names.kind(id));
    }
}

/// Gives each computer that controls this one and is still saved the name it reported to this
/// computer's host, by its pairing id. The names come from a file the host writes, so one that
/// is not a name as these lists hold names is left out, and a name kept for a pairing that is
/// gone, or for a host this computer joins, names nothing here.
fn add_reported(pairings: &mut [Pairing], reported: &BTreeMap<String, String>) {
    let viewers = pairings.iter_mut().filter(|pairing| {
        pairing.relationship == Relationship::ControlsThisComputer
            && pairing.status != Status::Forgotten
    });
    for pairing in viewers {
        let name = reported.get(&pairing.id);
        let is_name = |name: &&String| pairing_names::clean(name).is_ok_and(|kept| kept == **name);
        pairing.reported_name = name.filter(is_name).cloned();
    }
}

/// What `rdx join` makes of text that may be the id of a saved host.
#[derive(Debug, PartialEq, Eq)]
pub enum HostById {
    /// Not the id of any saved pairing: the text is for the join to judge as it always did.
    NotSaved,
    /// The saved host the id names: its address as typed after `rdx join`, and the pairing it
    /// is saved under, which the join is pinned to.
    Address {
        address: String,
        id: String,
        handle: [u8; 16],
    },
    /// An id of a saved pairing that cannot be joined, and why, in a sentence for the person.
    Refused(String),
}

/// The ids a name may be kept for.
fn live_ids(pairings: &[Pairing]) -> Vec<String> {
    pairings
        .iter()
        .filter(|pairing| pairing.status != Status::Forgotten)
        .map(|pairing| pairing.id.clone())
        .collect()
}

/// Whether the NAME column is cut for `name`, which is then printed whole under its row.
fn is_cut(name: &str, width: usize) -> bool {
    name.chars().count() > width
}

fn cut(name: &str, width: usize) -> String {
    if !is_cut(name, width) {
        return name.to_owned();
    }
    let kept: String = name.chars().take(width.saturating_sub(1)).collect();
    format!("{kept}…")
}

/// One group of the list: the pairings in one role, under a heading and their own header.
fn write_group(
    output: &mut impl Write,
    relationship: Relationship,
    pairings: &[&Pairing],
) -> std::io::Result<()> {
    writeln!(output, "{}", relationship.heading())?;
    let names: Vec<String> = pairings.iter().map(|pairing| pairing.list_name()).collect();
    let longest = names.iter().map(|name| name.chars().count()).max();
    let width = longest
        .unwrap_or_default()
        .clamp(NAME_HEADER.len(), NAME_COLUMN_MAX);
    writeln!(
        output,
        "{NAME_HEADER:<width$}  {:<ID_COLUMN$}  {:<STATUS_COLUMN$}  LAST ADDRESS",
        "ID", "STATUS"
    )?;
    for (pairing, name) in pairings.iter().zip(&names) {
        writeln!(
            output,
            "{:<width$}  {:<ID_COLUMN$}  {:<STATUS_COLUMN$}  {}",
            cut(name, width),
            pairing.id,
            pairing.status.label(),
            pairing.address.as_deref().unwrap_or("-"),
        )?;
        if is_cut(name, width) {
            writeln!(output, "  Name: {name}")?;
        }
    }
    Ok(())
}

/// The sentences under the list that say what can be done with it, each only where it can.
fn hints(pairings: &[Pairing]) -> Vec<&'static str> {
    let is_joinable = |pairing: &Pairing| {
        pairing.relationship == Relationship::JoinableHost
            && pairing.is_live()
            && pairing.address.is_some()
    };
    let is_marked = |pairing: &Pairing| pairing.list_name().starts_with('~');
    let wanted = [
        (pairings.iter().any(is_joinable), JOIN_HINT),
        (pairings.iter().any(Pairing::is_unnamed), NAME_HINT),
        (pairings.iter().any(Pairing::is_live), FORGET_HINT),
        (pairings.iter().any(is_marked), NAME_LEGEND),
    ];
    wanted
        .into_iter()
        .filter_map(|(is_wanted, hint)| is_wanted.then_some(hint))
        .collect()
}

pub fn write_list(output: &mut impl Write, listed: Listed, json: bool) -> std::io::Result<()> {
    let pairings = listed.pairings;
    if json {
        serde_json::to_writer_pretty(
            &mut *output,
            &Report {
                schema_version: 1,
                pairings,
            },
        )?;
        return writeln!(output);
    }
    if pairings.is_empty() {
        return writeln!(output, "No saved LAN pairings on this computer.");
    }
    // The hosts come first: they are what `rdx join <id>` takes.
    let roles = [
        Relationship::JoinableHost,
        Relationship::ControlsThisComputer,
    ];
    let mut is_first = true;
    for relationship in roles {
        let group: Vec<&Pairing> = pairings
            .iter()
            .filter(|pairing| pairing.relationship == relationship)
            .collect();
        if group.is_empty() {
            continue;
        }
        if !is_first {
            writeln!(output)?;
        }
        is_first = false;
        write_group(output, relationship, &group)?;
    }
    let hints = hints(&pairings);
    if !hints.is_empty() {
        writeln!(output)?;
    }
    for hint in hints {
        writeln!(output, "{hint}")?;
    }
    if let Some(warning) = listed.names_warning {
        writeln!(output, "\n{warning}")?;
    }
    Ok(())
}

/// Whether `typed` is the whole id of a pairing, in any case: the text `rdx devices` prints
/// in its ID column.
fn as_whole_id(typed: &str) -> Option<String> {
    let id = typed.to_ascii_lowercase();
    pairing_names::valid_id(&id).then_some(id)
}

/// Whether `typed` is shaped as a whole pairing id, which a join or `rdx update <machine>`
/// looks up among the saved pairings before it is taken for a name.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub fn is_whole_id(typed: &str) -> bool {
    as_whole_id(typed).is_some()
}

/// What a join by the id of a saved host ends with when the computer at its saved address did
/// not authenticate as that pairing: the address was probably given to another computer.
pub fn not_that_host(id: &str) -> String {
    format!(
        "The computer at the saved address of {id} did not prove to be that host, so nothing was joined. Its address may now belong to another computer. Run rdx devices for the address it was saved at, or join the host by the address its rdx host shows now."
    )
}

fn refuse_id(id: &str, why: &str) -> HostById {
    HostById::Refused(refusal_of(id, why))
}

fn refusal_of(id: &str, why: &str) -> String {
    format!("The saved pairing {id} cannot be joined by its id: {why}")
}

/// Why an id is refused whose pairing was begun and not finished.
const UNFINISHED: &str = "its pairing was not finished, so nothing says which computer it was begun with. Join its address and enter the code that rdx host shows on that host.";
/// Why an id is refused whose pairing was forgotten.
const FORGOTTEN: &str = "it was forgotten. Run rdx devices for the address it was saved at, then join that address and enter the new code that rdx host shows on that host.";

/// Whether `refusal`, what [`joinable_host`] refused the whole id `id` with, is a pairing that
/// was not finished or was forgotten: its host is joined again only by pairing with it again.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub(crate) fn needs_pairing_again(id: &str, refusal: &str) -> bool {
    [UNFINISHED, FORGOTTEN]
        .into_iter()
        .any(|why| refusal == refusal_of(id, why))
}

/// A host's saved address in the form a join takes it: an IPv4 address on this network, on
/// RDX's own port, without the port. Anything else is no address an address join would use.
fn joinable_address(address: &str) -> Option<String> {
    let route: std::net::SocketAddr = address.parse().ok()?;
    let is_private = matches!(route.ip(), std::net::IpAddr::V4(ip) if ip.is_private());
    (is_private && route.port() == rdx_control::PUBLIC_PORT).then(|| route.ip().to_string())
}

/// What `rdx join <typed>` makes of `typed` when it may be the id of a saved host.
///
/// Only a whole id counts, in any case: `forget` and `name` take the beginning of one, but a
/// join also takes Tailscale names, and a beginning of four digits can be one (`beef`). The
/// id of a host this computer joins is its saved address, and the join goes on exactly as if
/// that address had been typed, so admission stays the saved pairing's trust and nothing
/// else. An id that names no pairing at all is [`HostById::NotSaved`] and keeps being looked
/// up as a Tailscale name; one that names a pairing which cannot be joined is refused in
/// words and never looked up. One computer is often listed in both roles under one id, and
/// only its row as a host decides.
pub fn joinable_host<'a>(
    pairings: impl Iterator<Item = &'a Pairing> + Clone,
    typed: &str,
) -> HostById {
    let Some(id) = as_whole_id(typed) else {
        return HostById::NotSaved;
    };
    let named: Vec<&Pairing> = pairings.filter(|pairing| pairing.id == id).collect();
    if named.is_empty() {
        return HostById::NotSaved;
    }
    let hosts: Vec<&Pairing> = named
        .into_iter()
        .filter(|pairing| pairing.relationship == Relationship::JoinableHost)
        .collect();
    if hosts.is_empty() {
        return refuse_id(
            &id,
            "that computer controls this one; it is not a host this computer joins.",
        );
    }
    // Only a finished pairing has the key the join is pinned to.
    let paired: Vec<&Pairing> = hosts
        .iter()
        .copied()
        .filter(|pairing| pairing.status == Status::Paired)
        .collect();
    if paired.is_empty() {
        let is_pending = hosts
            .iter()
            .any(|pairing| pairing.status == Status::Pending);
        return refuse_id(&id, if is_pending { UNFINISHED } else { FORGOTTEN });
    }
    let mut found: Vec<(&str, Option<[u8; 16]>)> = paired
        .iter()
        .filter_map(|pairing| Some((pairing.address.as_deref()?, pairing.handle)))
        .collect();
    found.sort_unstable();
    found.dedup();
    match found.as_slice() {
        [] => refuse_id(
            &id,
            "it has no saved address on this network. Join it by the address its rdx host shows.",
        ),
        [(route, handle)] => match (joinable_address(route), handle) {
            (Some(address), Some(handle)) => HostById::Address {
                address,
                id,
                handle: *handle,
            },
            (Some(_), None) => refuse_id(
                &id,
                "its saved pairing cannot be told from another computer's at that address. Join it by the address its rdx host shows.",
            ),
            (None, _) => refuse_id(
                &id,
                "its saved address is not one rdx join takes. Join it by the address its rdx host shows.",
            ),
        },
        _ => refuse_id(
            &id,
            "it is saved at more than one address. Join it by the address its rdx host shows.",
        ),
    }
}

/// The saved host a paired LAN host's row id names, as `rdx list --json` (and the agent's
/// `list_hosts`) gives it: `lan:` and its pairing's handle in hex. Text without that prefix
/// is for the other lookups; text with it that names no pairing saved now is refused rather
/// than taken for a name. The pairing's rules are its id's ([`joinable_host`]).
#[cfg(feature = "agent-mcp")]
pub fn joinable_row<'a>(
    pairings: impl Iterator<Item = &'a Pairing> + Clone,
    typed: &str,
) -> HostById {
    let is_row = typed
        .get(..ROW_PREFIX.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(ROW_PREFIX));
    if !is_row {
        return HostById::NotSaved;
    }
    let gone = || {
        HostById::Refused(format!(
            "{typed} is the row of no host this computer has saved now. Ask list_hosts again and connect by a row it shows."
        ))
    };
    let Some(handle) = row_handle(&typed[ROW_PREFIX.len()..]) else {
        return gone();
    };
    let named = pairings.filter(move |pairing| pairing.handle == Some(handle));
    match named.clone().next() {
        Some(pairing) => joinable_host(named, &pairing.id),
        None => gone(),
    }
}

/// How a paired LAN host's row id begins (`rdx_devices::discovery::merge_owner_devices`).
#[cfg(feature = "agent-mcp")]
const ROW_PREFIX: &str = "lan:";

/// A pairing's handle from its 32 hex digits, in either case.
#[cfg(feature = "agent-mcp")]
fn row_handle(digits: &str) -> Option<[u8; 16]> {
    if digits.len() != 32 || !digits.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let mut handle = [0; 16];
    for (index, byte) in handle.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&digits[2 * index..2 * index + 2], 16).ok()?;
    }
    Some(handle)
}

/// The distinct ids that `prefix` selects among pairings that can still be forgotten.
pub fn matching_ids(pairings: &[Pairing], prefix: &str) -> Vec<String> {
    let mut ids: Vec<_> = pairings
        .iter()
        .filter(|pairing| pairing.status != Status::Forgotten && pairing.id.starts_with(prefix))
        .map(|pairing| pairing.id.clone())
        .collect();
    ids.sort();
    ids.dedup();
    ids
}

/// The one pairing id that `prefix` names, or what to tell the person when it names none or
/// several. `forget` and `name` share it, so both take the same ids.
pub fn resolve(pairings: &[Pairing], prefix: &str) -> Result<String, String> {
    match matching_ids(pairings, prefix).as_slice() {
        [] => Err(format!(
            "No saved pairing matches {prefix}. Run rdx devices to list them."
        )),
        [id] => Ok(id.clone()),
        ids => Err(format!(
            "{prefix} matches more than one device: {}. Use a longer id.",
            ids.join(", ")
        )),
    }
}

/// Saves `name` as the name of the pairing `id`, as one a person typed, or clears the name it
/// has when there is none, and returns what to tell the person. Names of pairings that are no
/// longer saved are dropped with the same write, so the file never outgrows the pairings.
/// `live` reads the ids that are still saved, and is asked while the names are held: a list
/// read before that could lack a pairing made since, whose automatic name would then be
/// dropped as one of a pairing that is gone. When it cannot say, no name is dropped.
/// `still_shown` says under which name that computer reported for itself the pairing is shown,
/// which clearing leaves as it is.
fn save_name(
    dir: &Path,
    live: impl FnOnce() -> Option<Vec<String>>,
    id: &str,
    name: Option<&str>,
    still_shown: Option<&str>,
) -> Result<String, String> {
    let saved = pairing_names::update(dir, |names| {
        let message = match name {
            Some(name) => {
                names.set(id, name)?;
                format!("{id} is now named {name}.")
            }
            None if names.remove(id) => cleared_message(id, true, still_shown),
            // Nothing to change, so nothing is written.
            None => return Ok((cleared_message(id, false, still_shown), false)),
        };
        if let Some(live) = live() {
            names.keep_only(&live);
        }
        Ok((message, true))
    });
    saved.map_err(|refused| match refused {
        pairing_names::Refused::Reason(reason) => reason.to_owned(),
        pairing_names::Refused::Save(error) => {
            format!("The pairing name could not be saved: {error}.")
        }
    })
}

const MACHINE_NAMES_ISOLATED: &str =
    "Names given to Tailscale machines are not kept while RDX_STATE_DIR is set.";

/// Saves or clears the name of the Tailscale machine `id` in `dir`, and says what changed.
fn machine_name_message(dir: &Path, id: &str, name: Option<&str>) -> Result<String, String> {
    use rdx_devices::device_names;
    let had = device_names::read(dir)?.of(id).is_some();
    device_names::set(dir, id, name)?;
    Ok(match name {
        Some(name) => format!(
            "{id} is now shown as {}.",
            device_names::cleaned(name).unwrap_or_default()
        ),
        None if had => format!("{id} shows its own name again."),
        None => format!("{id} has no name given on this computer."),
    })
}

/// What the line about a pairing whose saved name was cleared says after its id. The terminal
/// interface leads that line with the name that went.
pub const NO_LONGER_NAMED: &str = "no longer has a name.";

/// What clearing the name of the pairing `id` says, by whether a name was saved to clear. Only
/// a name saved here is cleared: a name that computer reported for itself stays, and the
/// pairing is shown under it, so the answer adds `still_shown` instead of calling the pairing
/// nameless.
fn cleared_message(id: &str, was_saved: bool, still_shown: Option<&str>) -> String {
    let cleared = match (was_saved, still_shown) {
        (true, _) => format!("{id} {NO_LONGER_NAMED}"),
        (false, None) => format!("{id} has no name."),
        (false, Some(_)) => format!("{id} has no saved name."),
    };
    match still_shown {
        Some(sentence) => format!("{cleared} {sentence}"),
        None => cleared,
    }
}

/// What the answer to clearing the name of the pairing `id` says of the name that computer
/// reported for itself, if it reported one. Only its row as a computer that controls this one
/// shows that name, so where this computer also joins it as a host, whose row then shows no
/// name, the sentence says which row it is.
fn reported_after_clearing(pairings: &[Pairing], id: &str) -> Option<String> {
    let live = || {
        let rows = pairings.iter().filter(move |pairing| pairing.id == id);
        rows.filter(|pairing| pairing.status != Status::Forgotten)
    };
    let name = live().find_map(|pairing| pairing.reported_name.as_deref())?;
    let is_also_host = live().any(|pairing| pairing.relationship == Relationship::JoinableHost);
    let shown = if is_also_host {
        "As a computer that controls this one, it"
    } else {
        "It"
    };
    Some(format!(
        "{shown} is shown as {name}, the name that computer reported."
    ))
}

/// A forgotten pairing's name goes with it, so the same computer paired again later does not
/// come back under a name nobody gave that pairing.
fn drop_name(dir: &Path, id: &str) -> Result<(), String> {
    let dropped = pairing_names::update(dir, |names| Ok(((), names.remove(id))));
    dropped.map_err(|refused| match refused {
        pairing_names::Refused::Reason(reason) => reason.to_owned(),
        pairing_names::Refused::Save(error) => format!("{error}."),
    })
}

pub fn forgotten_message(pairing: &Pairing) -> String {
    match pairing.relationship {
        Relationship::ControlsThisComputer => format!(
            "Forgot viewer {}. It can no longer connect to this computer. To pair it again, forget this computer on that device too, then enter the new code that rdx host shows here.",
            pairing.called()
        ),
        Relationship::JoinableHost => format!(
            "Forgot host {}. This computer will no longer join it. To pair again, join it and enter the new code that rdx host shows on that host.",
            pairing.called()
        ),
    }
}

pub fn in_use_message(relationship: Relationship) -> &'static str {
    match relationship {
        Relationship::ControlsThisComputer => "The running RDX host owns its pairings and cannot forget devices while it runs. Run rdx host down, run this command again, then start hosting again.",
        Relationship::JoinableHost => "An RDX viewer on this computer is open and owns its saved hosts. Close it, then run this command again.",
    }
}

/// What `forget` does after asking the running host to revoke a viewer.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
#[derive(Debug, PartialEq, Eq)]
enum HostStep {
    /// The host revoked it in its own store and closed any session from it.
    Forgotten,
    /// No host owns the store, or the host predates this request: revoke the store directly.
    Direct,
    Failed(&'static str),
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn host_step(result: rdx_control::HostForget) -> HostStep {
    use rdx_control::{ForgetOutcome, HostForget};
    match result {
        HostForget::Answered(ForgetOutcome::Forgotten(_)) => HostStep::Forgotten,
        HostForget::Answered(ForgetOutcome::NotOwned)
        | HostForget::NotRunning
        | HostForget::Unsupported => HostStep::Direct,
        HostForget::Answered(ForgetOutcome::Changed) => HostStep::Failed(CHANGED_MESSAGE),
        HostForget::Answered(ForgetOutcome::Failed) => HostStep::Failed(
            "The running RDX host could not forget this device. Run rdx devices to check it, then try again.",
        ),
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
const CHANGED_MESSAGE: &str =
    "The saved pairing changed while it was being forgotten. Run rdx devices and try again.";

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
mod local {
    use super::*;
    use rdx_session::lan::pairings::{
        forget_installed, forget_under, installed_pairings, pairings_under, ForgetError,
        LocalPairing, PairingRole, PairingStatus,
    };
    use std::path::PathBuf;
    use std::time::Duration;

    /// How long `forget` waits for a store that a running host or viewer owns.
    const OWNER_WAIT: Duration = Duration::from_secs(2);

    fn view(pairing: &LocalPairing) -> Pairing {
        Pairing {
            id: pairing.id(),
            relationship: match pairing.role() {
                PairingRole::Host => Relationship::ControlsThisComputer,
                PairingRole::Viewer => Relationship::JoinableHost,
            },
            status: match pairing.status() {
                PairingStatus::Paired => Status::Paired,
                PairingStatus::Pending => Status::Pending,
                PairingStatus::Forgotten => Status::Forgotten,
            },
            address: pairing.route().map(|route| route.to_string()),
            name: None,
            name_kind: None,
            reported_name: None,
            handle: pairing.handle().copied(),
        }
    }

    /// The LAN store inside an isolated state directory, which replaces the installed store.
    fn isolated_store() -> Option<PathBuf> {
        crate::discovery::state_dir_override().map(|dir| dir.join("LAN"))
    }

    /// The names the computers that control this one reported to its host, which keeps them
    /// beside its store. A file that cannot be read holds none, and says nothing: the names
    /// are labels, and the list is whole without them.
    fn reported_names() -> BTreeMap<String, String> {
        use rdx_session::lan::pairings::{installed_viewer_names, viewer_names_under};
        match isolated_store() {
            Some(root) => viewer_names_under(&root),
            None => installed_viewer_names(),
        }
    }

    /// Every saved pairing as `view` gives it, with the name each computer that controls this
    /// one reported.
    fn reported_views(saved: &[LocalPairing]) -> Vec<Pairing> {
        let mut pairings: Vec<Pairing> = saved.iter().map(view).collect();
        add_reported(&mut pairings, &reported_names());
        pairings
    }

    fn load() -> Result<Vec<LocalPairing>, String> {
        match isolated_store() {
            Some(root) => pairings_under(&root),
            None => installed_pairings(),
        }
        .map_err(|error| format!("Saved LAN pairings could not be read: {error}."))
    }

    /// The saved pairings with their nicknames and the names computers reported, and why the
    /// nicknames are missing if they could not be read. A computer without pairings has nothing
    /// to name, so nothing is read.
    fn listed(saved: &[LocalPairing]) -> Listed {
        if saved.is_empty() {
            return Listed::default();
        }
        let mut pairings = reported_views(saved);
        let names = pairing_names::dir().and_then(|dir| pairing_names::read(&dir));
        if let Ok(names) = &names {
            add_names(&mut pairings, names);
        }
        Listed {
            pairings,
            names_warning: names.err(),
        }
    }

    /// What `rdx join <typed>` makes of `typed` when it may be the id of a saved host. The
    /// pairings are read only for a whole id, so every other join reads nothing here.
    pub fn host_by_id(typed: &str) -> HostById {
        if as_whole_id(typed).is_none() {
            return HostById::NotSaved;
        }
        match load() {
            Ok(saved) => {
                let views: Vec<Pairing> = saved.iter().map(view).collect();
                joinable_host(views.iter(), typed)
            }
            Err(reason) => HostById::Refused(reason),
        }
    }

    /// The saved host a paired LAN host's row id names ([`joinable_row`]), read from the store
    /// only for text shaped as one.
    #[cfg(feature = "agent-mcp")]
    pub fn host_by_row(typed: &str) -> HostById {
        if joinable_row(std::iter::empty(), typed) == HostById::NotSaved {
            return HostById::NotSaved;
        }
        match load() {
            Ok(saved) => {
                let views: Vec<Pairing> = saved.iter().map(view).collect();
                joinable_row(views.iter(), typed)
            }
            Err(reason) => HostById::Refused(reason),
        }
    }

    /// Every saved pairing, for the terminal interface to show without printing.
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    pub fn saved() -> Result<Listed, String> {
        Ok(listed(&load()?))
    }

    pub fn run(command: Command, output: &mut impl Write) -> Result<(), String> {
        match command {
            Command::List { json } => {
                write_list(output, listed(&load()?), json).map_err(|_| crate::OUTPUT_ERROR.into())
            }
            Command::Forget { id } => forget(&id, output),
            Command::Name { id, name } => rename(&id, name, output),
            Command::NameMachine { id, name } => name_machine(&id, name, output),
            Command::ShareName { share } => crate::share_name::run(share, output),
            Command::ForgetKey { device } => crate::host_keys::run(&device, output),
            Command::Groups(command) => crate::device_groups_cmd::run(command, output),
        }
    }

    fn written(result: std::io::Result<()>) -> Result<(), String> {
        result.map_err(|_| crate::OUTPUT_ERROR.to_string())
    }

    /// `name <id> <name>` and `name <id> --clear`. A name given here is one a person typed,
    /// whatever name the pairing had. Only the names file changes: the pairing
    /// store is read for the id and never opened for writing, so this works while a host or
    /// viewer owns it.
    fn rename(prefix: &str, name: Option<String>, output: &mut impl Write) -> Result<(), String> {
        let views = || -> Result<Vec<Pairing>, String> { Ok(load()?.iter().map(view).collect()) };
        let shown = reported_views(&load()?);
        let id = resolve(&shown, prefix)?;
        let live = || views().ok().map(|views| live_ids(&views));
        let still_shown = reported_after_clearing(&shown, &id);
        let dir = pairing_names::dir()?;
        let message = save_name(&dir, live, &id, name.as_deref(), still_shown.as_deref())?;
        written(writeln!(output, "{message}"))
    }

    /// `name tailscale:<node> <name>` and `--clear`: the name this computer shows for a
    /// Tailscale machine, in the channel's folder where the RDX app keeps it too. Nothing on
    /// that machine or in Tailscale changes. An isolated run (`RDX_STATE_DIR`) keeps none.
    fn name_machine(id: &str, name: Option<String>, output: &mut impl Write) -> Result<(), String> {
        let dir = crate::discovery::names_directory().ok_or(MACHINE_NAMES_ISOLATED)?;
        let message = machine_name_message(&dir, id, name.as_deref())?;
        written(writeln!(output, "{message}"))
    }

    fn forget(prefix: &str, output: &mut impl Write) -> Result<(), String> {
        let saved = load()?;
        let views = listed(&saved).pairings;
        let id = resolve(&views, prefix)?;
        forget_roles(&saved, &views, &id, output)?;
        // The pairing is forgotten by now, so a name that could not be removed is said in a
        // line of its own and does not turn the command into a failure.
        let dropped = pairing_names::dir()
            .map_err(str::to_owned)
            .and_then(|dir| drop_name(&dir, &id));
        if let Err(reason) = dropped {
            written(writeln!(
                output,
                "The name of {id} could not be removed: {reason}"
            ))?;
        }
        Ok(())
    }

    fn forget_roles(
        saved: &[LocalPairing],
        views: &[Pairing],
        id: &str,
        output: &mut impl Write,
    ) -> Result<(), String> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|_| "Could not start pairing storage.".to_string())?;
        let isolated = isolated_store();
        // One device can appear in both roles when each computer paired with the other.
        let mut live = saved
            .iter()
            .zip(views)
            .filter(|(_, shown)| shown.id == id && shown.status != Status::Forgotten);
        let forgotten = live.try_for_each(|(pairing, shown)| {
            forget_role(&runtime, isolated.as_deref(), pairing, shown, output)
        });
        // Forgetting a viewer in the store also removes the name it reported, which waits for
        // the disk no longer than the forget was given. A runtime that is just dropped waits
        // for a removal still going then, however long it takes: this would not return. The
        // command ends such a removal by exiting. The terminal interface runs this in its own
        // process, where the removal goes on and keeps the store's owner until it ends or the
        // interface quits. The pairing is forgotten by now. A name left behind belongs to no
        // pairing: nothing reads it as one, and the next save of the names drops it, as it
        // removes the temporary file of a save that its process did not live to finish.
        runtime.shutdown_background();
        forgotten
    }

    fn forget_role(
        runtime: &tokio::runtime::Runtime,
        isolated: Option<&Path>,
        pairing: &LocalPairing,
        shown: &Pairing,
        output: &mut impl Write,
    ) -> Result<(), String> {
        // The running host owns the installed store, never an isolated one. It is asked over
        // its control socket, or its control pipe on Windows.
        if shown.relationship == Relationship::ControlsThisComputer && isolated.is_none() {
            let asked =
                rdx_control::forget_on_running_host(pairing.peer_key(), pairing.generation());
            match host_step(asked) {
                HostStep::Forgotten => {
                    return written(writeln!(output, "{}", forgotten_message(shown)))
                }
                HostStep::Failed(message) => return Err(message.into()),
                HostStep::Direct => {}
            }
        }
        let until = tokio::time::Instant::now() + OWNER_WAIT;
        let forgotten = match isolated {
            Some(root) => runtime.block_on(forget_under(root.to_path_buf(), pairing, until)),
            None => runtime.block_on(forget_installed(pairing, until)),
        };
        match forgotten {
            Ok(_) => written(writeln!(output, "{}", forgotten_message(shown))),
            Err(error) => Err(not_forgotten(error, shown.relationship)),
        }
    }

    /// Why a pairing in this role is still saved, in the words the command ends with.
    fn not_forgotten(error: ForgetError, relationship: Relationship) -> String {
        match error {
            ForgetError::InUse => in_use_message(relationship).into(),
            ForgetError::Changed => CHANGED_MESSAGE.into(),
            ForgetError::Storage(error) => {
                format!("The saved pairing could not be forgotten: {error}.")
            }
        }
    }
}

#[cfg(all(
    feature = "agent-mcp",
    any(target_os = "macos", target_os = "linux", target_os = "windows")
))]
pub use local::host_by_row;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub use local::{host_by_id, run, saved};

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
pub fn run(_command: Command, _output: &mut impl Write) -> Result<(), String> {
    Err("Saved LAN pairing management is not available on this platform yet.".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state_file::test_support::TempDir;

    fn pairing(id: &str, relationship: Relationship, status: Status) -> Pairing {
        Pairing {
            id: id.into(),
            relationship,
            status,
            address: (relationship == Relationship::JoinableHost).then(|| "192.0.2.4:49379".into()),
            name: None,
            name_kind: None,
            reported_name: None,
            handle: (relationship == Relationship::JoinableHost).then_some(HANDLE),
        }
    }

    fn listed(pairings: Vec<Pairing>) -> Listed {
        Listed {
            pairings,
            names_warning: None,
        }
    }

    fn text_of(listed: Listed, json: bool) -> String {
        let mut output = Vec::new();
        write_list(&mut output, listed, json).unwrap();
        String::from_utf8(output).unwrap()
    }

    /// Saves a name while `pairings` are the ones that are still saved, as `rename` does.
    fn name_among(
        dir: &Path,
        pairings: &[Pairing],
        id: &str,
        name: Option<&str>,
    ) -> Result<String, String> {
        let still_shown = reported_after_clearing(pairings, id);
        let live = || Some(live_ids(pairings));
        save_name(dir, live, id, name, still_shown.as_deref())
    }

    const HANDLE: [u8; 16] = [7; 16];
    const VIEWER: &str = "a1b2c3d4e5f6";
    const HOST: &str = "0f0f0f0f0f0f";

    fn two_pairings() -> Vec<Pairing> {
        vec![
            pairing(VIEWER, Relationship::ControlsThisComputer, Status::Paired),
            pairing(HOST, Relationship::JoinableHost, Status::Paired),
        ]
    }

    #[test]
    fn name_takes_an_id_and_a_name_of_several_words_or_clear() {
        let named = |name: &str| {
            Ok(Command::Name {
                id: "a1b2c3".into(),
                name: Some(name.into()),
            })
        };
        assert_eq!(parse(&["name", "A1B2c3", "Studio"]), named("Studio"));
        assert_eq!(parse(&["name", "a1b2c3", "Büro", "Mac"]), named("Büro Mac"));
        // The interface passes a name with spaces as one word.
        assert_eq!(parse(&["name", "a1b2c3", " Büro Mac "]), named("Büro Mac"));
        assert_eq!(
            parse(&["name", "a1b2c3", "--clear"]),
            Ok(Command::Name {
                id: "a1b2c3".into(),
                name: None
            })
        );
        for invalid in [
            &["name"][..],
            &["name", "a1b2c3"],
            &["name", "a1b", "Studio"],
            &["name", "not-hex", "Studio"],
        ] {
            assert_eq!(parse(invalid), Err(NAME_USAGE), "{invalid:?}");
        }
        let long = "x".repeat(pairing_names::MAX_NAME_CHARS + 1);
        let rejected: [&[&str]; 4] = [
            &["--clear", "extra"],
            &["--claer"],
            &[long.as_str()],
            &["a\u{1b}b"],
        ];
        for name in rejected {
            let words: Vec<&str> = ["name", "a1b2c3"].iter().chain(name).copied().collect();
            assert_eq!(parse(&words), Err(pairing_names::INVALID_NAME), "{name:?}");
        }
    }

    #[test]
    fn name_takes_a_tailscale_machine_by_its_row_id_as_it_was_typed() {
        assert_eq!(
            parse(&["name", "tailscale:nAbC123", "Studio", "Mac"]),
            Ok(Command::NameMachine {
                id: "tailscale:nAbC123".into(),
                name: Some("Studio Mac".into()),
            })
        );
        assert_eq!(
            parse(&["name", "tailscale:nAbC123", "--clear"]),
            Ok(Command::NameMachine {
                id: "tailscale:nAbC123".into(),
                name: None,
            })
        );
        for invalid in [
            &["name", "tailscale:"][..],
            &["name", "tailscale:n a", "Studio"],
        ] {
            assert_eq!(parse(invalid), Err(NAME_USAGE), "{invalid:?}");
        }
    }

    #[test]
    fn a_machine_name_is_said_as_saved_and_clearing_says_whether_one_was_there() {
        let state = TempDir::new();
        let id = "tailscale:nAbC123";
        let named = machine_name_message(&state.0, id, Some(" Studio ")).unwrap();
        assert_eq!(named, format!("{id} is now shown as Studio."));
        let cleared = machine_name_message(&state.0, id, None).unwrap();
        assert_eq!(cleared, format!("{id} shows its own name again."));
        let nothing = machine_name_message(&state.0, id, None).unwrap();
        assert_eq!(nothing, format!("{id} has no name given on this computer."));
    }

    #[test]
    fn a_list_without_names_leads_with_what_each_pairing_is_and_groups_them_by_relationship() {
        let mut pairings = two_pairings();
        pairings[1].status = Status::Forgotten;
        assert_eq!(
            text_of(listed(pairings.clone()), false),
            "Hosts this computer joins\n\
             NAME                 ID            STATUS     LAST ADDRESS\n\
             (host at 192.0.2.4)  0f0f0f0f0f0f  forgotten  192.0.2.4:49379\n\
             \n\
             Computers that can control this computer\n\
             NAME              ID            STATUS     LAST ADDRESS\n\
             (unnamed viewer)  a1b2c3d4e5f6  paired     -\n\
             \nRun rdx devices name <id> <name> to name a pairing.\n\
             Run rdx devices forget <id> to stop a device from connecting.\n"
        );
        assert_eq!(
            text_of(listed(pairings), true),
            r#"{
  "schema_version": 1,
  "pairings": [
    {
      "id": "a1b2c3d4e5f6",
      "relationship": "controls_this_computer",
      "status": "paired",
      "address": null
    },
    {
      "id": "0f0f0f0f0f0f",
      "relationship": "joinable_host",
      "status": "forgotten",
      "address": "192.0.2.4:49379"
    }
  ]
}
"#
        );
    }

    #[test]
    fn a_name_leads_its_row_and_is_an_optional_json_field() {
        let mut names = pairing_names::Names::default();
        names.set(HOST, "Studio").unwrap();
        let mut pairings = two_pairings();
        add_names(&mut pairings, &names);
        let text = text_of(listed(pairings.clone()), false);
        assert!(
            text.contains("\nStudio  0f0f0f0f0f0f  paired     192.0.2.4:49379\n"),
            "{text}"
        );
        // Only the pairing nobody named is called by what is known of it.
        assert!(text.contains("(unnamed viewer)  a1b2c3d4e5f6"), "{text}");
        assert!(!text.contains('~'), "{text}");
        let value: serde_json::Value =
            serde_json::from_str(&text_of(listed(pairings), true)).unwrap();
        assert_eq!(value["schema_version"], 1);
        assert_eq!(value["pairings"][1]["name"], "Studio");
        assert_eq!(value["pairings"][1]["name_kind"], "typed");
        let unnamed = &value["pairings"][0];
        assert!(unnamed.get("name").is_none() && unnamed.get("name_kind").is_none());
    }

    #[test]
    fn an_automatic_name_is_marked_in_the_list_and_in_the_json() {
        let mut pairings = two_pairings();
        pairings[0].name = Some("Viewer paired 1 Oct 14:02".into());
        pairings[0].name_kind = Some(pairing_names::Kind::Automatic);
        let text = text_of(listed(pairings.clone()), false);
        assert!(
            text.contains("\n~Viewer paired 1 Oct 14:02  a1b2c3d4e5f6  paired     -\n"),
            "{text}"
        );
        assert!(text.contains(LEGEND), "{text}");
        let value: serde_json::Value =
            serde_json::from_str(&text_of(listed(pairings), true)).unwrap();
        assert_eq!(value["pairings"][0]["name"], "Viewer paired 1 Oct 14:02");
        assert_eq!(value["pairings"][0]["name_kind"], "automatic");
    }

    fn reported(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        let pairs = pairs
            .iter()
            .map(|(id, name)| (id.to_string(), name.to_string()));
        pairs.collect()
    }

    #[test]
    fn the_name_a_computer_reported_comes_after_a_typed_one_and_before_an_automatic_one() {
        let shown = |pairings: &[Pairing]| text_of(listed(pairings.to_vec()), false);
        let mut pairings = two_pairings();
        add_reported(&mut pairings, &reported(&[(VIEWER, "studio-mac")]));
        let text = shown(&pairings);
        assert!(
            text.contains("\n~studio-mac  a1b2c3d4e5f6  paired     -\n"),
            "{text}"
        );
        assert!(text.contains(LEGEND), "{text}");
        assert!(forgotten_message(&pairings[0])
            .starts_with("Forgot viewer studio-mac (a1b2c3d4e5f6). "));
        // The JSON keeps the saved name and the reported one apart, and has the second only
        // where there is one.
        let value: serde_json::Value =
            serde_json::from_str(&text_of(listed(pairings.clone()), true)).unwrap();
        assert_eq!(value["pairings"][0]["reported_name"], "studio-mac");
        assert!(value["pairings"][0].get("name").is_none());
        assert!(value["pairings"][1].get("reported_name").is_none());

        // The time this computer saw it pair is only a fallback.
        pairings[0].name = Some("Viewer paired 1 Oct 14:02".into());
        pairings[0].name_kind = Some(pairing_names::Kind::Automatic);
        assert!(shown(&pairings).contains("\n~studio-mac  a1b2c3d4e5f6"));
        // A name a person typed wins.
        pairings[0].name = Some("Den".into());
        pairings[0].name_kind = Some(pairing_names::Kind::Typed);
        let text = shown(&pairings);
        assert!(
            text.contains("\nDen   a1b2c3d4e5f6  paired     -\n"),
            "{text}"
        );
        assert!(
            !text.contains("studio-mac") && !text.contains('~'),
            "{text}"
        );
        assert!(forgotten_message(&pairings[0]).starts_with("Forgot viewer Den (a1b2c3d4e5f6). "));
    }

    #[test]
    fn only_a_saved_computer_that_controls_this_one_shows_a_name_it_reported() {
        const OTHER: &str = "77aa88bb99cc";
        let mut pairings = vec![
            pairing(VIEWER, Relationship::ControlsThisComputer, Status::Paired),
            pairing(VIEWER, Relationship::JoinableHost, Status::Paired),
            pairing(HOST, Relationship::ControlsThisComputer, Status::Forgotten),
            pairing(OTHER, Relationship::ControlsThisComputer, Status::Pending),
        ];
        let kept = reported(&[
            (VIEWER, "studio-mac"),
            (HOST, "gone-mac"),
            (OTHER, "esc\u{1b}[31m"),
        ]);
        add_reported(&mut pairings, &kept);
        let names: Vec<Option<&str>> = pairings
            .iter()
            .map(|pairing| pairing.reported_name.as_deref())
            .collect();
        // The host's file is not this program's to trust: a name the lists would not hold is
        // left out, as is one kept for a pairing that is forgotten, and a host this computer
        // joins was told nothing by this computer's host.
        assert_eq!(names, [Some("studio-mac"), None, None, None]);
    }

    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    #[test]
    fn the_time_a_computer_paired_is_never_the_name_of_a_host_this_computer_joins() {
        const TIMED: &str = "Viewer paired 1 Oct 14:02";
        // One computer in both roles, which have one id and so one saved name.
        let both = |as_host: Status| {
            vec![
                pairing(VIEWER, Relationship::ControlsThisComputer, Status::Paired),
                pairing(VIEWER, Relationship::JoinableHost, as_host),
            ]
        };
        let automatic = |name: &str| {
            let mut names = pairing_names::Names::default();
            names.set_automatic(VIEWER, name).unwrap();
            names
        };
        let named = |mut pairings: Vec<Pairing>, names: &pairing_names::Names| {
            add_names(&mut pairings, names);
            let names = pairings.iter().map(|pairing| pairing.name.as_deref());
            names
                .map(|name| name.map(str::to_owned))
                .collect::<Vec<_>>()
        };
        let timed = Some(TIMED.to_owned());
        // It reads "Viewer paired": no name for the host, in either of its rows.
        assert_eq!(named(both(Status::Paired), &automatic(TIMED)), [None, None]);
        // A pairing with it as a host that was only begun, or was forgotten, does not make
        // it a host this computer joins: the computer that controls this one keeps the time,
        // and the unfinished pairing's own row is not called a viewer.
        for as_host in [Status::Pending, Status::Forgotten] {
            let names = named(both(as_host), &automatic(TIMED));
            assert_eq!(names, [timed.clone(), None], "{as_host:?}");
        }
        // What the host announced is its name in both rows, and so is whatever a person typed.
        let den = Some("Synthetic den".to_owned());
        let names = named(both(Status::Paired), &automatic("Synthetic den"));
        assert_eq!(names, [den.clone(), den]);
        let mut typed = pairing_names::Names::default();
        typed.set(VIEWER, TIMED).unwrap();
        let names = named(both(Status::Paired), &typed);
        assert_eq!(names, [timed.clone(), timed]);

        // So the list, the JSON and the line of `forget` have no name for such a host.
        let mut pairings = both(Status::Paired);
        add_names(&mut pairings, &automatic(TIMED));
        let said = forgotten_message(&pairings[1]);
        assert!(said.starts_with("Forgot host a1b2c3d4e5f6. "), "{said}");
        assert!(!text_of(listed(pairings.clone()), false).contains(TIMED));
        assert!(!text_of(listed(pairings), true).contains("name"));
    }

    #[test]
    fn unreadable_names_are_one_warning_under_the_list_and_never_in_the_json() {
        let unreadable = |pairings| Listed {
            pairings,
            names_warning: Some(pairing_names::UNREADABLE),
        };
        let text = text_of(unreadable(two_pairings()), false);
        assert!(text.ends_with(&format!("\n\n{}\n", pairing_names::UNREADABLE)));
        assert_eq!(
            text_of(unreadable(two_pairings()), true),
            text_of(listed(two_pairings()), true)
        );
        // A name a computer reported is not kept in that file, so it is still shown, and the
        // warning does not say that no name is.
        let mut pairings = two_pairings();
        add_reported(&mut pairings, &reported(&[(VIEWER, "studio-mac")]));
        let text = text_of(unreadable(pairings), false);
        assert!(text.contains("\n~studio-mac  a1b2c3d4e5f6"), "{text}");
        assert!(
            text.ends_with("\n\nSaved names could not be read, so none are shown.\n"),
            "{text}"
        );
    }

    #[test]
    fn clearing_says_which_name_is_shown_then_only_where_a_computer_reported_one() {
        let state = TempDir::new();
        let mut pairings = two_pairings();
        add_reported(&mut pairings, &reported(&[(VIEWER, "studio-mac")]));
        let clear = |id: &str| name_among(&state.0, &pairings, id, None);
        // Nothing is saved here to clear, and the reported name stays what it is shown as.
        assert_eq!(
            clear(VIEWER).as_deref(),
            Ok("a1b2c3d4e5f6 has no saved name. It is shown as studio-mac, the name that computer reported.")
        );
        name_among(&state.0, &pairings, VIEWER, Some("Den")).unwrap();
        assert_eq!(
            clear(VIEWER).as_deref(),
            Ok("a1b2c3d4e5f6 no longer has a name. It is shown as studio-mac, the name that computer reported.")
        );
        // A host this computer joins reported nothing to it.
        name_among(&state.0, &pairings, HOST, Some("Studio")).unwrap();
        assert_eq!(
            clear(HOST).as_deref(),
            Ok("0f0f0f0f0f0f no longer has a name.")
        );

        // A computer paired in both roles shows that name only in its row as a computer that
        // controls this one: its row as a host shows no name once the saved one is cleared.
        let mut both = vec![
            pairing(VIEWER, Relationship::ControlsThisComputer, Status::Paired),
            pairing(VIEWER, Relationship::JoinableHost, Status::Paired),
        ];
        add_reported(&mut both, &reported(&[(VIEWER, "studio-mac")]));
        let clear = || name_among(&state.0, &both, VIEWER, None);
        let still_shown = "As a computer that controls this one, it is shown as studio-mac, the name that computer reported.";
        name_among(&state.0, &both, VIEWER, Some("Den")).unwrap();
        let cleared = format!("a1b2c3d4e5f6 no longer has a name. {still_shown}");
        assert_eq!(clear(), Ok(cleared));
        let unsaved = format!("a1b2c3d4e5f6 has no saved name. {still_shown}");
        assert_eq!(clear(), Ok(unsaved));
    }

    #[test]
    fn a_forgotten_pairing_shows_no_name_and_its_id_cannot_be_named() {
        let mut names = pairing_names::Names::default();
        names.set(HOST, "Studio").unwrap();
        let mut pairings = two_pairings();
        pairings[1].status = Status::Forgotten;
        add_names(&mut pairings, &names);
        assert_eq!(pairings[1].name, None);
        assert!(resolve(&pairings, "0f0f")
            .unwrap_err()
            .starts_with("No saved pairing matches 0f0f"));
        assert_eq!(resolve(&pairings, "a1b2").as_deref(), Ok(VIEWER));
    }

    #[test]
    fn naming_saves_replaces_and_clears_and_drops_names_of_pairings_that_are_gone() {
        let state = TempDir::new();
        let pairings = two_pairings();
        let saved = |id: &str| {
            let names = pairing_names::read(&state.0).unwrap();
            names.get(id).map(str::to_owned)
        };
        assert_eq!(
            name_among(&state.0, &pairings, VIEWER, None).as_deref(),
            Ok("a1b2c3d4e5f6 has no name.")
        );
        assert_eq!(std::fs::read_dir(&state.0).unwrap().count(), 0);

        let message = name_among(&state.0, &pairings, VIEWER, Some("Laptop")).unwrap();
        assert_eq!(message, "a1b2c3d4e5f6 is now named Laptop.");
        name_among(&state.0, &pairings, HOST, Some("Studio")).unwrap();
        name_among(&state.0, &pairings, VIEWER, Some("Den")).unwrap();
        assert_eq!(saved(VIEWER).as_deref(), Some("Den"));

        // While the saved pairings cannot be read, nothing says which names are of pairings
        // that are gone, so every name stays.
        save_name(&state.0, || None, VIEWER, Some("Laptop"), None).unwrap();
        assert_eq!(saved(HOST).as_deref(), Some("Studio"));

        // The host was forgotten meanwhile: the next save leaves its name behind.
        let message = name_among(&state.0, &pairings[..1], VIEWER, None).unwrap();
        assert_eq!(message, "a1b2c3d4e5f6 no longer has a name.");
        assert_eq!((saved(VIEWER), saved(HOST)), (None, None));
    }

    #[test]
    fn forgetting_removes_the_name_and_says_it_in_the_message() {
        let state = TempDir::new();
        let mut pairings = two_pairings();
        name_among(&state.0, &pairings, VIEWER, Some("Laptop")).unwrap();
        name_among(&state.0, &pairings, HOST, Some("Studio")).unwrap();
        add_names(&mut pairings, &pairing_names::read(&state.0).unwrap());
        assert!(forgotten_message(&pairings[1]).starts_with("Forgot host Studio (0f0f0f0f0f0f). "));
        pairings[0].name = None;
        assert!(forgotten_message(&pairings[0]).starts_with("Forgot viewer a1b2c3d4e5f6. "));

        drop_name(&state.0, HOST).unwrap();
        let names = pairing_names::read(&state.0).unwrap();
        assert_eq!((names.get(HOST), names.get(VIEWER)), (None, Some("Laptop")));
    }

    #[test]
    fn names_that_cannot_be_read_are_never_written_over() {
        let state = TempDir::new();
        let path = state.0.join("pairing-names.json");
        std::fs::write(&path, "{not json").unwrap();
        let pairings = two_pairings();
        for result in [
            name_among(&state.0, &pairings, VIEWER, Some("Laptop")).map(drop),
            name_among(&state.0, &pairings, VIEWER, None).map(drop),
            drop_name(&state.0, VIEWER),
        ] {
            assert!(result.unwrap_err().contains("nothing was changed"));
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{not json");
    }

    #[test]
    fn parses_list_forget_and_rejects_everything_else() {
        assert_eq!(parse(&[]), Ok(Command::List { json: false }));
        assert_eq!(parse(&["--json"]), Ok(Command::List { json: true }));
        assert_eq!(
            parse(&["forget", "A1B2c3"]),
            Ok(Command::Forget {
                id: "a1b2c3".into()
            })
        );
        assert_eq!(
            parse(&["forget-key", "studio.example.ts.net"]),
            Ok(Command::ForgetKey {
                device: "studio.example.ts.net".into()
            })
        );
        for invalid in [
            &["forget-key"][..],
            &["forget-key", "studio", "laptop"],
            &["forget"],
            &["forget", "a1b"],
            &["forget", "not-hex"],
            &["forget", "a1b2", "extra"],
            &["list"],
            &["--json", "extra"],
        ] {
            assert!(parse(invalid).is_err(), "{invalid:?}");
        }
    }

    #[test]
    fn share_name_shows_the_setting_or_turns_it_on_or_off_and_takes_nothing_else() {
        let shares = |share| Ok(Command::ShareName { share });
        assert_eq!(parse(&["share-name"]), shares(None));
        assert_eq!(parse(&["share-name", "on"]), shares(Some(true)));
        assert_eq!(parse(&["share-name", "off"]), shares(Some(false)));
        for invalid in [
            &["share-name", "yes"][..],
            &["share-name", "ON"],
            &["share-name", "on", "off"],
            &["share-name", "--json"],
        ] {
            assert_eq!(parse(invalid), Err(SHARE_NAME_USAGE), "{invalid:?}");
        }
    }

    #[test]
    fn lists_rows_json_and_empty_state() {
        let pairings = vec![
            pairing(
                "a1b2c3d4e5f6",
                Relationship::ControlsThisComputer,
                Status::Paired,
            ),
            pairing(
                "0f0f0f0f0f0f",
                Relationship::JoinableHost,
                Status::Forgotten,
            ),
        ];
        let text = text_of(listed(pairings.clone()), false);
        assert!(text.starts_with("Hosts this computer joins\nNAME "));
        assert!(text.contains("\nComputers that can control this computer\nNAME "));
        assert!(text.contains("  a1b2c3d4e5f6  paired     -\n"));
        assert!(text.contains("  0f0f0f0f0f0f  forgotten  192.0.2.4:49379\n"));
        assert!(text.contains("rdx devices forget <id>"));

        let value: serde_json::Value =
            serde_json::from_str(&text_of(listed(pairings), true)).unwrap();
        assert_eq!(value["schema_version"], 1);
        assert_eq!(
            value["pairings"][0]["relationship"],
            "controls_this_computer"
        );
        assert_eq!(value["pairings"][0]["address"], serde_json::Value::Null);
        assert_eq!(value["pairings"][1]["status"], "forgotten");

        assert_eq!(
            text_of(Listed::default(), false),
            "No saved LAN pairings on this computer.\n"
        );
    }

    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    #[test]
    fn forget_uses_the_running_host_and_falls_back_only_when_it_does_not_own_the_store() {
        use rdx_control::{ForgetOutcome, HostForget};
        assert_eq!(
            host_step(HostForget::Answered(ForgetOutcome::Forgotten(2))),
            HostStep::Forgotten
        );
        for direct in [
            HostForget::NotRunning,
            HostForget::Unsupported,
            HostForget::Answered(ForgetOutcome::NotOwned),
        ] {
            assert_eq!(host_step(direct), HostStep::Direct);
        }
        assert_eq!(
            host_step(HostForget::Answered(ForgetOutcome::Changed)),
            HostStep::Failed(CHANGED_MESSAGE)
        );
        assert!(matches!(
            host_step(HostForget::Answered(ForgetOutcome::Failed)),
            HostStep::Failed(message) if message.contains("could not forget")
        ));
    }

    #[test]
    fn forget_matches_unique_live_prefixes_across_roles() {
        let pairings = vec![
            pairing(
                "a1b2c3d4e5f6",
                Relationship::ControlsThisComputer,
                Status::Paired,
            ),
            pairing("a1b2c3d4e5f6", Relationship::JoinableHost, Status::Paired),
            pairing("a1b29999aaaa", Relationship::JoinableHost, Status::Pending),
            pairing(
                "ffff00001111",
                Relationship::JoinableHost,
                Status::Forgotten,
            ),
        ];
        assert_eq!(matching_ids(&pairings, "a1b2c3"), vec!["a1b2c3d4e5f6"]);
        assert_eq!(
            matching_ids(&pairings, "a1b2"),
            vec!["a1b29999aaaa", "a1b2c3d4e5f6"]
        );
        assert!(matching_ids(&pairings, "ffff").is_empty());
        assert!(matching_ids(&pairings, "1234").is_empty());
    }

    const LEGEND: &str =
        "~ not typed here: the name that computer reported, or one made when it paired.";

    /// An address on this network, built here because a fixture may not spell one out.
    fn lan(last: u8) -> String {
        let ip = std::net::Ipv4Addr::new(10, 0, 0, last);
        format!("{ip}:{}", rdx_control::PUBLIC_PORT)
    }

    fn host_at(id: &str, status: Status, address: Option<String>) -> Pairing {
        Pairing {
            address,
            ..pairing(id, Relationship::JoinableHost, status)
        }
    }

    #[test]
    fn a_name_too_long_for_its_column_is_cut_there_and_printed_whole_under_its_row() {
        let mut pairings = two_pairings();
        let long = "n".repeat(pairing_names::MAX_NAME_CHARS);
        pairings[1].name = Some(long.clone());
        pairings[1].name_kind = Some(pairing_names::Kind::Typed);
        let widest = std::net::Ipv4Addr::new(10, 255, 255, 255);
        pairings[1].address = Some(format!("{widest}:{}", rdx_control::PUBLIC_PORT));
        let text = text_of(listed(pairings), false);
        let cut = format!("{}…", "n".repeat(26));
        assert!(text.contains(&format!("\n{cut}  0f0f0f0f0f0f")), "{text}");
        assert!(text.contains(&format!("\n  Name: {long}\n")), "{text}");
        for line in text.lines().filter(|line| !line.starts_with("  Name:")) {
            assert!(line.chars().count() <= 80, "{line}");
        }
    }

    #[test]
    fn an_id_in_both_roles_is_listed_in_each_group_with_the_status_of_that_role() {
        const BOTH: &str = "ba337c857364";
        let pairings = vec![
            pairing(BOTH, Relationship::ControlsThisComputer, Status::Forgotten),
            host_at(BOTH, Status::Paired, Some(lan(20))),
        ];
        let text = text_of(listed(pairings), false);
        let (hosts, viewers) = text
            .split_once("Computers that can control this computer")
            .unwrap();
        assert!(hosts.contains(&format!("{BOTH}  paired")), "{text}");
        assert!(viewers.contains(&format!("{BOTH}  forgotten")), "{text}");
        assert!(
            text.contains("Run rdx join <id> to join a host listed above."),
            "{text}"
        );
    }

    #[test]
    fn a_hint_is_given_only_for_what_can_be_done() {
        let pairings = vec![
            host_at(HOST, Status::Forgotten, Some(lan(20))),
            host_at(VIEWER, Status::Paired, None),
        ];
        let text = text_of(listed(pairings), false);
        assert!(!text.contains("rdx join"), "{text}");
        let mut named = two_pairings();
        for pairing in &mut named {
            pairing.name = Some("Synthetic den".into());
            pairing.name_kind = Some(pairing_names::Kind::Typed);
        }
        assert!(!text_of(listed(named), false).contains("rdx devices name"));
    }

    fn id_of(pairings: &[Pairing], typed: &str) -> HostById {
        joinable_host(pairings.iter(), typed)
    }

    fn address(id: &str, last: u8) -> HostById {
        HostById::Address {
            address: std::net::Ipv4Addr::new(10, 0, 0, last).to_string(),
            id: id.to_owned(),
            handle: HANDLE,
        }
    }

    fn refusal(found: HostById) -> String {
        match found {
            HostById::Refused(sentence) => sentence,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_full_id_of_a_saved_host_is_its_address_whatever_its_case() {
        let pairings = vec![host_at(HOST, Status::Paired, Some(lan(20)))];
        assert_eq!(id_of(&pairings, HOST), address(HOST, 20));
        assert_eq!(
            id_of(&pairings, &HOST.to_ascii_uppercase()),
            address(HOST, 20)
        );
    }

    #[test]
    fn an_id_names_the_pairing_so_the_join_can_be_pinned_to_it() {
        // The address a host was saved at is a hint that goes stale: another paired host can
        // be given it. The id therefore carries the pairing the join must reach.
        let mut own = host_at(HOST, Status::Paired, Some(lan(20)));
        own.handle = Some([9; 16]);
        let neighbour = Pairing {
            handle: Some([5; 16]),
            ..host_at("123456789abc", Status::Paired, Some(lan(20)))
        };
        let pairings = vec![neighbour, own];
        let found = id_of(&pairings, HOST);
        let HostById::Address { handle, id, .. } = found else {
            panic!("{found:?}");
        };
        assert_eq!((handle, id.as_str()), ([9; 16], HOST));
        // A pairing that is not finished has no key to pin the join to, so an id does not
        // stand for it: the address it was begun at may be a paired host's by now.
        let pending = vec![host_at(HOST, Status::Pending, Some(lan(21)))];
        let said = refusal(id_of(&pending, HOST));
        assert!(
            said.contains(HOST) && said.contains("not finished"),
            "{said}"
        );
        // A pairing finished and still without a handle cannot be told from another either.
        let mut unkeyed = host_at(HOST, Status::Paired, Some(lan(20)));
        unkeyed.handle = None;
        assert!(refusal(id_of(&[unkeyed], HOST)).contains(HOST));
    }

    #[test]
    fn only_the_whole_id_is_an_id_so_a_shorter_text_or_a_name_stays_what_it_was() {
        let pairings = vec![host_at(HOST, Status::Paired, Some(lan(20)))];
        // `forget` takes the beginning of an id. A join does not: a beginning of four digits
        // can be a Tailscale name such as `beef`, which must keep being looked up there.
        let literal = lan(20).replace(&format!(":{}", rdx_control::PUBLIC_PORT), "");
        for typed in [
            "0f0f",
            "0f0f0f0f0f0",
            "0f0f0f0f0f0f0",
            "studio",
            &literal,
            "",
        ] {
            assert_eq!(id_of(&pairings, typed), HostById::NotSaved, "{typed}");
        }
        // The id of no saved pairing is not refused: it may be a Tailscale name of that shape.
        assert_eq!(id_of(&pairings, "123456789abc"), HostById::NotSaved);
        assert_eq!(id_of(&[], HOST), HostById::NotSaved);
    }

    #[test]
    fn a_forgotten_host_or_one_that_only_controls_this_computer_is_refused_in_words() {
        let forgotten = vec![host_at(HOST, Status::Forgotten, Some(lan(20)))];
        let said = refusal(id_of(&forgotten, HOST));
        assert!(said.contains(HOST) && said.contains("forgotten"), "{said}");
        // The address it was saved at is listed by `rdx devices`, and is not repeated here.
        assert!(said.contains("rdx devices"), "{said}");
        assert!(!said.contains(&lan(20)), "{said}");
        for status in [Status::Paired, Status::Forgotten] {
            let viewer = vec![pairing(VIEWER, Relationship::ControlsThisComputer, status)];
            let said = refusal(id_of(&viewer, VIEWER));
            assert!(
                said.contains(VIEWER) && said.contains("controls this"),
                "{said}"
            );
        }
    }

    /// The app bridge's join fails a refused id as one that needs pairing only where pairing
    /// again is what joins the host: a pairing not finished, or forgotten. Every other refusal
    /// is something else.
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    #[test]
    fn only_an_unfinished_or_forgotten_pairing_needs_pairing_again() {
        let mut unkeyed = host_at(HOST, Status::Paired, Some(lan(20)));
        unkeyed.handle = None;
        let cases = [
            (vec![host_at(HOST, Status::Pending, Some(lan(20)))], true),
            (vec![host_at(HOST, Status::Forgotten, Some(lan(20)))], true),
            (
                vec![pairing(
                    HOST,
                    Relationship::ControlsThisComputer,
                    Status::Paired,
                )],
                false,
            ),
            (vec![host_at(HOST, Status::Paired, None)], false),
            (vec![unkeyed], false),
            (
                vec![
                    host_at(HOST, Status::Paired, Some(lan(20))),
                    host_at(HOST, Status::Paired, Some(lan(21))),
                ],
                false,
            ),
        ];
        for (pairings, needs) in cases {
            let said = refusal(id_of(&pairings, HOST));
            assert_eq!(needs_pairing_again(HOST, &said), needs, "{said}");
        }
        // An unreadable store is not a pairing to make again.
        let unreadable = "Saved LAN pairings could not be read: the store is locked.";
        assert!(!needs_pairing_again(HOST, unreadable));
    }

    #[test]
    fn one_id_in_two_roles_joins_the_host_whichever_way_the_other_role_stands() {
        for viewer_status in [Status::Paired, Status::Pending, Status::Forgotten] {
            let pairings = vec![
                pairing(HOST, Relationship::ControlsThisComputer, viewer_status),
                host_at(HOST, Status::Paired, Some(lan(20))),
            ];
            let found = id_of(&pairings, HOST);
            assert_eq!(found, address(HOST, 20), "{viewer_status:?}");
        }
        // A forgotten host is not revived by the viewer role of the same computer.
        let pairings = vec![
            pairing(HOST, Relationship::ControlsThisComputer, Status::Paired),
            host_at(HOST, Status::Forgotten, Some(lan(20))),
        ];
        assert!(refusal(id_of(&pairings, HOST)).contains("forgotten"));
        // A pairing made again after it was forgotten is the live one.
        let again = vec![
            host_at(HOST, Status::Forgotten, Some(lan(19))),
            host_at(HOST, Status::Paired, Some(lan(20))),
        ];
        assert_eq!(id_of(&again, HOST), address(HOST, 20));
    }

    /// The id `rdx list --json` gives a paired LAN host's row, as that list makes it.
    #[cfg(feature = "agent-mcp")]
    fn row_id_of(handle: [u8; 16], last: u8) -> String {
        use rdx_devices::discovery::{
            merge_owner_devices, DeviceListReport, SavedDeviceState, SavedLan, SavedLanDevice,
        };
        let mut report = DeviceListReport {
            schema_version: 2,
            devices: Vec::new(),
            warnings: Vec::new(),
        };
        let device = SavedLanDevice {
            handle,
            route: Ok(lan(last).parse().unwrap()),
            state: SavedDeviceState::Unreachable {},
        };
        let devices = vec![device];
        merge_owner_devices(
            &mut report,
            Ok(SavedLan {
                devices,
                partial: false,
            }),
        );
        report.devices[0].id.clone()
    }

    /// An agent joins the row `list_hosts` showed it by the row's id, which names its pairing:
    /// the join is pinned to that pairing, not to another saved at the same address.
    #[cfg(feature = "agent-mcp")]
    #[test]
    fn a_rows_id_is_the_saved_host_of_its_pairing_and_no_other_at_its_address() {
        let mut own = host_at(HOST, Status::Paired, Some(lan(20)));
        own.handle = Some([9; 16]);
        let neighbour = Pairing {
            handle: Some([5; 16]),
            ..host_at("123456789abc", Status::Paired, Some(lan(20)))
        };
        let pairings = [neighbour, own];
        let row = row_id_of([9; 16], 20);
        let found = joinable_row(pairings.iter(), &row);
        let HostById::Address {
            address, handle, ..
        } = found
        else {
            panic!("{found:?}");
        };
        assert_eq!(handle, [9; 16]);
        assert_eq!(address, std::net::Ipv4Addr::new(10, 0, 0, 20).to_string());
        assert_eq!(
            joinable_row(pairings.iter(), &row.to_ascii_uppercase()),
            joinable_row(pairings.iter(), &row)
        );
        // A row of a pairing this computer no longer has, or text shaped as no row's id,
        // names no host: neither is taken for a name, which would join something else.
        let gone = refusal(joinable_row(pairings.iter(), &row_id_of([3; 16], 20)));
        assert!(gone.contains("list_hosts"), "{gone}");
        for typed in [
            "lan:",
            "lan:0909",
            &format!("{row}0"),
            &row.replace('9', "g"),
        ] {
            assert!(matches!(
                joinable_row(pairings.iter(), typed),
                HostById::Refused(_)
            ));
        }
        // Anything else is for the other lookups, as before.
        for typed in [HOST, "studio", ""] {
            assert_eq!(joinable_row(pairings.iter(), typed), HostById::NotSaved);
        }
        // The pairing's own rules hold for its row as for its id.
        let forgotten = [Pairing {
            handle: Some([9; 16]),
            ..host_at(HOST, Status::Forgotten, Some(lan(20)))
        }];
        assert!(refusal(joinable_row(forgotten.iter(), &row)).contains("forgotten"));
    }

    #[test]
    fn an_address_that_an_address_join_would_not_use_is_not_used_for_an_id_either() {
        let other_port = format!("{}:5900", std::net::Ipv4Addr::new(10, 0, 0, 20));
        let saved = [
            None,
            Some("192.0.2.4:49379".to_owned()),
            Some(other_port),
            Some("[2001:db8::1]:49379".to_owned()),
        ];
        for saved in saved {
            let pairings = vec![host_at(HOST, Status::Paired, saved.clone())];
            let said = refusal(id_of(&pairings, HOST));
            assert!(said.contains(HOST), "{saved:?}: {said}");
            assert!(
                !said.contains("192.0.2") && !said.contains("5900"),
                "{said}"
            );
        }
        // Two paired rows of one host at different addresses name none of them.
        let pairings = vec![
            host_at(HOST, Status::Paired, Some(lan(20))),
            host_at(HOST, Status::Paired, Some(lan(21))),
        ];
        assert!(refusal(id_of(&pairings, HOST)).contains("more than one address"));
        // The same pairing twice, and a begun pairing beside a finished one, are one host.
        let twice = vec![
            host_at(HOST, Status::Paired, Some(lan(20))),
            host_at(HOST, Status::Paired, Some(lan(20))),
            host_at(HOST, Status::Pending, Some(lan(21))),
        ];
        assert_eq!(id_of(&twice, HOST), address(HOST, 20));
    }
}
