//! The lines that grant RDX access toward this computer in the tailnet policy file: an alias
//! for this computer's Tailscale addresses, and the grant that names it as the destination
//! and the devices the owner named as its source. Lines whose source is every device of the
//! tailnet's users are made only where that was asked for outright. With no device named
//! nothing that grants is made: the owner's devices are listed, each with what names it.
//!
//! The person pastes the lines into the policy file, so nothing in them is taken as it
//! comes: an alias is made of `a` to `z`, digits and hyphens only, and every string is
//! written by the JSON serializer. No login is in them. They hold this computer's Tailscale
//! addresses, so they are shown to the person here and go to no log.
use super::view;
use crate::discovery::tailnet::OwnDevice;
use rdx_session::access::CAPABILITY;
use std::net::IpAddr;

/// Longest alias made of a device's name.
const MAX_ALIAS: usize = 24;
/// What stands in for a name that leaves no alias.
const THIS_COMPUTER: &str = "rdx-host";
const OTHER_DEVICE: &str = "rdx-device";
/// Every signed-in device of the tailnet's users, none of the tagged ones.
const EVERY_MEMBER: &str = "autogroup:member";
const SELF_GROUP: &str = "autogroup:self";
/// The words every form of the command begins with.
const COMMAND: &str = "rdx host access snippet";

pub const INTRO: &str =
    "Lines for the tailnet policy file in the Tailscale admin console (Access controls):";

/// What the lines do not say for themselves: the first note, then the ones about aliases
/// and about who a grant admits.
const MERGE: &str = "Merge them into the \"hosts\" and \"grants\" sections your policy already has, and keep your \"acls\": the grant gives no network access by itself.";
const MERGE_GRANTS: &str = "Merge this into the \"grants\" section your policy already has, and keep your \"acls\": the grant gives no network access by itself.";
const OF_OWNERS: &str =
    "A device with the grant is admitted only if it is also one of your own, untagged devices.";
const OF_ALIASES_AND_OWNERS: [&str; 3] = [
    "An alias names one address. A device that is removed from Tailscale and added again gets a new address, and its alias has to be updated.",
    "If your policy already has one of these aliases for another address, give it another name in these lines, in \"hosts\" and in the grant.",
    OF_OWNERS,
];

/// What lines for every device have to say between those: how far their source reaches,
/// and that the one source that is wider still changes nothing for RDX.
const OF_EVERY_DEVICE: [&str; 2] = [
    "\"autogroup:member\" to \"autogroup:self\" covers every device signed in as you, including devices added later, without hardcoded IP aliases. rdx host access snippet <device> names single devices instead.",
    "\"src\": [\"*\"] also works and is wider: tagged and shared devices get the grant too, and RDX still refuses them unless delegated access is enabled.",
];

/// Whose access the lines grant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// These devices of the owner. Asked for by the names that were typed, and said of the
    /// lines by both names of each device they came to stand for.
    Devices(Vec<String>),
    /// The device of the owner that has this Tailscale node id. The interface's card asks so
    /// for the device in one of its rows. Tailscale is read again when the lines are made,
    /// and a name that is looked up again can by then stand for another device. Only the
    /// terminal interface, which does not exist on Linux, asks so.
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    Node(String),
    /// Every device of the tailnet's users.
    Everyone,
}

/// Why no lines were made. Two of the reasons go on to say how a name is typed instead, and
/// that differs with where it was typed: a shell takes a name with a blank in it between
/// quotes, and the interface's palette parts what is typed at every blank. So what follows
/// the reason is worded where it is shown: here for a terminal, and by the card for itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// A reason that is said the same wherever the lines were asked for.
    Plain(String),
    /// Words that were typed in a row are what one device calls itself, `name`, so that name
    /// was typed without its quotes. `given` is the name Tailscale gives that device, where
    /// the status lists one.
    Apart { name: String, given: Option<String> },
    /// `typed`, one of several names, is the whole name of no device. `begun` are the
    /// devices whose names begin with it, which it would have stood for by itself.
    Beginning { typed: String, begun: String },
}

impl From<String> for Refusal {
    fn from(reason: String) -> Self {
        Self::Plain(reason)
    }
}

impl Refusal {
    /// What stands in the way, in the words that are the same wherever it is shown.
    pub fn reason(&self) -> String {
        match self {
            Self::Plain(reason) => reason.clone(),
            Self::Apart { name, .. } => {
                format!("{name} is one device's name, and words typed apart name one device each.")
            }
            Self::Beginning { typed, begun } => {
                format!("{typed} is only the beginning of a name ({begun}).")
            }
        }
    }

    /// The refusal as a terminal says it, where a name between quotes is one word.
    pub fn in_terminal(&self) -> String {
        let reason = self.reason();
        match self {
            Self::Plain(_) => reason,
            Self::Apart { given: None, .. } => format!("{reason} Type it between quotes."),
            Self::Apart { given: Some(given), .. } => format!("{reason} Type it between quotes, or type its Tailscale name ({given})."),
            Self::Beginning { .. } => format!("{reason} Among several names each is typed whole, and one with a blank in it between quotes."),
        }
    }
}

/// The lines, and what has to be said beside them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snippet {
    /// The two sections, as they stand inside the braces of a policy file.
    pub json: Vec<String>,
    /// Whose access the lines grant.
    pub source: Source,
    /// What prints these lines in a terminal, for where they are shown and cannot be copied.
    /// None where a device they name has no name that is one safe word of a command, and
    /// where the command takes those words in a row for something else than these devices.
    pub command: Option<String>,
}

pub fn everyone_json_lines() -> Vec<String> {
    vec![
        "{".to_owned(),
        "  \"grants\": [".to_owned(),
        "    {".to_owned(),
        format!("      \"src\": {},", list(std::iter::once(EVERY_MEMBER))),
        format!("      \"dst\": {},", list(std::iter::once(SELF_GROUP))),
        format!("      \"app\": {{{}: [{{}}]}}", quoted(CAPABILITY)),
        "    }".to_owned(),
        "  ]".to_owned(),
        "}".to_owned(),
    ]
}

pub fn everyone_snippet() -> Snippet {
    Snippet {
        json: everyone_json_lines(),
        source: Source::Everyone,
        command: Some(format!("{COMMAND} --all")),
    }
}

pub fn pure_json_snippet(
    this: &OwnDevice,
    peers: &[OwnDevice],
    source: &Source,
) -> Result<String, Refusal> {
    Ok(Snippet::of(this, peers, source)?.pure_json())
}

impl Snippet {
    /// The lines for the computer `this`, with `source` as the source of their grant.
    /// `peers` are the owner's other devices, which the names of `source` stand for. Both
    /// come from the Tailscale that the host on this computer asks, so the lines name the
    /// device that host is.
    pub fn of(this: &OwnDevice, peers: &[OwnDevice], source: &Source) -> Result<Self, Refusal> {
        if matches!(source, Source::Everyone) {
            return Ok(everyone_snippet());
        }
        let made = made(this, peers, source)?;
        Ok(Self {
            json: lines(&made.this, &made.src),
            source: made.source,
            command: made.command,
        })
    }

    pub fn pure_json(&self) -> String {
        self.json.join("\n")
    }

    pub fn pure_json_lines(&self) -> Vec<String> {
        self.json.clone()
    }

    /// What stands above lines that grant access to named devices: which devices those
    /// are. A typed name can stand for another device than the person meant, and the alias
    /// in the lines does not show that by itself.
    pub fn source_line(&self) -> Option<String> {
        let Source::Devices(devices) = &self.source else {
            return None;
        };
        Some(match &devices[..] {
            [device] => format!("They grant access to one device: {device}."),
            devices => {
                let (count, names) = (devices.len(), devices.join(", "));
                format!("They grant access to {count} devices: {names}.")
            }
        })
    }

    /// What stands under the lines. Lines for every member device name this computer among
    /// their sources too, and that needs no note: a host lets its own computer in by
    /// nothing.
    pub fn notes(&self) -> Vec<&str> {
        match self.source {
            Source::Everyone => [&[MERGE_GRANTS][..], &OF_EVERY_DEVICE, &[OF_OWNERS]].concat(),
            Source::Devices(_) | Source::Node(_) => [&[MERGE][..], &OF_ALIASES_AND_OWNERS].concat(),
        }
    }
}

/// Said of a device whose lines the interface's card asked for by its node: Tailscale lists
/// it no longer, or lists no name that tells it from another one.
pub const NOT_NAMED: &str =
    "No name in Tailscale stands for that device alone now, so no lines can be made for it.";

const NOTHING_NAMED: &str = "No device was named, so no lines were printed and nothing is granted. Each of your other Tailscale devices, with the command that prints the lines granting it RDX access to this computer:";
/// Said in a device's row in place of a command: no name stands for it that every shell
/// takes as one word. The interface, where there is one, makes the lines for a device that
/// is selected and needs no name typed.
const NOT_TYPED: &str = "(no name of it can be typed as one safe word)";
const SEVERAL_OR_ALL: &str = "Several names print the lines for all of them. rdx host access snippet --all prints the lines for every device of your tailnet's users instead.";

/// What `snippet` prints when no device is named: nothing that grants, and for each of
/// `peers`, the owner's other devices, the command whose lines name it.
pub fn offer(peers: &[OwnDevice]) -> Vec<String> {
    let command = |device: &OwnDevice| match name_of(device, peers).and_then(shell_word) {
        Some(word) => format!("{COMMAND} {word}"),
        None => NOT_TYPED.to_owned(),
    };
    let rows = peers
        .iter()
        .map(|device| (view::shown_name(device, peers), command(device)));
    let rows: Vec<(String, String)> = rows.collect();
    let width = rows.iter().map(|(name, _)| name.chars().count()).max();
    let width = width.unwrap_or(0);
    let mut lines = vec![NOTHING_NAMED.to_owned(), String::new()];
    lines.extend(
        rows.iter()
            .map(|(name, command)| format!("  {name:<width$}  {command}")),
    );
    if rows.is_empty() {
        lines.push(view::NO_DEVICES.to_owned());
    }
    lines.extend([String::new(), SEVERAL_OR_ALL.to_owned()]);
    lines
}

/// A name that `pick` takes for `device` and for no other of `peers`, the owner's devices
/// that Tailscale lists: the one Tailscale gives it or, where the status holds none, its
/// own. None where neither stands for it alone, and for a device that is not among them.
pub(crate) fn name_of<'a>(device: &'a OwnDevice, peers: &[OwnDevice]) -> Option<&'a str> {
    let names = [device.tailscale_name.as_str(), device.name.as_str()];
    let is_its_own = |name: &&str| {
        let picked = pick(peers, name);
        !name.trim().is_empty() && picked.is_ok_and(|picked| picked.node == device.node)
    };
    names.into_iter().find(is_its_own)
}

/// `name` as one word of a command line: as it is or, where it holds blanks, between double
/// quotes. None for a name that some shell would read as more than text, or as an option. A
/// device sets its own name, and a command made of it is pasted into a shell.
pub(crate) fn shell_word(name: &str) -> Option<String> {
    let is_text = |c: char| c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | ' ');
    if name.starts_with('-') || !name.chars().all(is_text) {
        return None;
    }
    Some(if name.contains(' ') {
        format!("\"{name}\"")
    } else {
        name.to_owned()
    })
}

/// Who the grant names as its source.
#[derive(Debug, PartialEq, Eq)]
enum Src {
    /// Every device of the tailnet's users.
    Everyone,
    /// The devices these aliases stand for, in the order the devices were named.
    Aliases(Vec<(String, IpAddr)>),
}

/// The aliases the lines give, with the address each stands for.
struct Made {
    this: Vec<(String, IpAddr)>,
    src: Src,
    /// Whose access that is: each device that was named, by both of its names.
    source: Source,
    /// What prints these lines again (`Snippet::command`).
    command: Option<String>,
}

impl Made {
    /// The aliases of lines whose source is every device of the tailnet's users.
    fn for_everyone(this: Vec<(String, IpAddr)>) -> Self {
        Self {
            this,
            src: Src::Everyone,
            source: Source::Everyone,
            command: Some(format!("{COMMAND} --all")),
        }
    }
}

/// The aliases for the lines of the computer `local`: its own and, where `source` names
/// devices, those of the ones of `peers`, the owner's other devices, that the names stand
/// for, or of the one that has the node it gives. Only a `source` that says so outright
/// gives every device as the source: a name or a node that stands for no device is an
/// error, and never leaves the lines to stand for all of them.
fn made(local: &OwnDevice, peers: &[OwnDevice], source: &Source) -> Result<Made, Refusal> {
    let this = alias_of(local, THIS_COMPUTER);
    let this = aliases(this, &local.addresses, &given_names(peers.iter()));
    if this.is_empty() {
        let unlisted = "Tailscale lists no address for this computer.";
        return Err(Refusal::Plain(unlisted.into()));
    }
    let devices = match source {
        Source::Everyone => return Ok(Made::for_everyone(this)),
        Source::Devices(typed) => picked(peers, typed)?,
        Source::Node(node) => vec![by_node(peers, node)?],
    };
    let from = source_aliases(&devices, local, peers, &this)?;
    let names = devices.iter().map(|device| both_names(device));
    Ok(Made {
        this,
        src: Src::Aliases(from),
        source: Source::Devices(names.collect()),
        command: command_for(&devices, peers),
    })
}

/// The device of `peers`, the owner's other devices as Tailscale lists them now, that has
/// `node`: the one a row of the card was read for. A device that Tailscale lists no longer
/// gets no lines, whatever its name stands for by now. Neither does one that no name stands
/// for alone any more, as the card offers the lines only for a row that has such a name
/// (`name_of`): the line above them has to tell the device from the owner's others.
fn by_node<'a>(peers: &'a [OwnDevice], node: &str) -> Result<&'a OwnDevice, Refusal> {
    let device = peers.iter().find(|peer| peer.node == node);
    let named = device.filter(|device| name_of(device, peers).is_some());
    named.ok_or_else(|| Refusal::Plain(NOT_NAMED.to_owned()))
}

/// The one device of `peers` that the name `typed` stands for, by the rules the names of
/// `snippet` are judged by. A name that stands for none or for more than one is refused with
/// the reason the command gives for lines.
pub(super) fn device_for<'a>(
    peers: &'a [OwnDevice],
    typed: &str,
) -> Result<&'a OwnDevice, Refusal> {
    let mut devices = picked(peers, &[typed.to_owned()])?;
    match (devices.pop(), devices.is_empty()) {
        (Some(device), true) => Ok(device),
        _ => Err(Refusal::Plain(unknown(typed))),
    }
}

/// The command whose lines name `devices`: each by the word that the list of the owner's
/// devices gives for it (`offer`), which is a whole name and stands for that device alone.
/// None where one of them has no such word, and where the names do not give these devices
/// back once they are typed in a row: the names of two devices can together be what a third
/// calls itself (`typed_apart`), and the command would then make no lines.
fn command_for(devices: &[&OwnDevice], peers: &[OwnDevice]) -> Option<String> {
    let names = devices.iter().map(|device| name_of(device, peers));
    let names = names.collect::<Option<Vec<&str>>>()?;
    let words = names.iter().map(|name| shell_word(name));
    let words = words.collect::<Option<Vec<String>>>()?;
    let typed: Vec<String> = names.into_iter().map(str::to_owned).collect();
    let is_these = |named: Vec<&OwnDevice>| {
        let named = named.iter().map(|device| &device.node);
        named.eq(devices.iter().map(|device| &device.node))
    };
    let names_them = picked(peers, &typed).is_ok_and(is_these);
    (names_them && !words.is_empty()).then(|| format!("{COMMAND} {}", words.join(" ")))
}

/// The devices the typed names stand for, in the order they were typed. Two names can stand
/// for one device, which is then named once.
///
/// One name may be the beginning of a device's name (`pick`), and the lines say which device
/// it came to stand for. Several names are each a whole one. What is typed is parted at its
/// blanks, by a shell where the quotes were left out and always by the palette, so the words
/// of one device's name can arrive as names of their own. By the beginning of a name each
/// could then stand for another device, and the lines would grant devices nobody named.
fn picked<'a>(peers: &'a [OwnDevice], typed: &[String]) -> Result<Vec<&'a OwnDevice>, Refusal> {
    if let [name] = typed {
        return Ok(vec![pick(peers, name)?]);
    }
    if let Some(refusal) = typed_apart(peers, typed) {
        return Err(refusal);
    }
    let mut devices: Vec<&OwnDevice> = Vec::new();
    for name in typed {
        let device = whole(peers, name)?.ok_or_else(|| not_whole(peers, name))?;
        if !devices.iter().any(|named| named.node == device.node) {
            devices.push(device);
        }
    }
    Ok(devices)
}

/// What to answer where words that were typed in a row are what one device calls itself:
/// that name was typed without its quotes, and no lines are made. This holds also where
/// each of the words is the whole name of a device too, since nothing says which reading
/// was meant. A name that several devices share is answered as it is between quotes. None
/// where no device's name of several words stands among `typed`.
fn typed_apart(peers: &[OwnDevice], typed: &[String]) -> Option<Refusal> {
    let typed: Vec<String> = typed.iter().map(|word| word.to_lowercase()).collect();
    let is_apart = |peer: &&OwnDevice| {
        let name = peer.name.to_lowercase();
        let words: Vec<&str> = name.split_whitespace().collect();
        words.len() > 1 && typed.windows(words.len()).any(|run| *run == words[..])
    };
    let name = &peers.iter().find(is_apart)?.name;
    Some(match whole(peers, name).transpose()? {
        Ok(device) => apart(device),
        Err(shared) => Refusal::Plain(shared),
    })
}

/// Why no lines were made for `device`, whose name was typed apart, with what else names it.
fn apart(device: &OwnDevice) -> Refusal {
    let given = Some(device.tailscale_name.clone());
    Refusal::Apart {
        name: view::label(&device.name),
        given: given.filter(|given| !given.is_empty()),
    }
}

/// Why `typed`, one of several names, stands for no device: it is the whole name of none.
/// The devices whose names begin with it are named back, since those are what it would
/// have stood for by itself.
fn not_whole(peers: &[OwnDevice], typed: &str) -> Refusal {
    let typed_lower = typed.to_lowercase();
    let begun = those(peers, |peer| begins_so(peer, &typed_lower));
    if begun.is_empty() {
        return Refusal::Plain(unknown(typed));
    }
    Refusal::Beginning {
        typed: typed.to_owned(),
        begun: called(&begun, &typed_lower, peers),
    }
}

/// The aliases of `devices`, which are named as the source in the lines of the computer
/// `local`, whose own aliases are `this`. In a policy file one alias stands for one address,
/// so none of them is the name Tailscale gives another of the owner's devices, one of
/// `this`, or an alias of a device that was named before it.
fn source_aliases(
    devices: &[&OwnDevice],
    local: &OwnDevice,
    peers: &[OwnDevice],
    this: &[(String, IpAddr)],
) -> Result<Vec<(String, IpAddr)>, String> {
    let mut made: Vec<(String, IpAddr)> = Vec::new();
    for device in devices {
        let others = peers.iter().filter(|peer| peer.node != device.node);
        let mut taken = given_names(others.chain([local]));
        taken.extend(this.iter().chain(&made).map(|(alias, _)| alias.clone()));
        let own = aliases(alias_of(device, OTHER_DEVICE), &device.addresses, &taken);
        if own.is_empty() {
            let device = both_names(device);
            return Err(format!("Tailscale lists no address for {device}."));
        }
        made.extend(own);
    }
    Ok(made)
}

/// The names Tailscale gives `devices`. Each of them is the first alias in that device's
/// own lines, so no alias that is made for another device may be one of them.
fn given_names<'a>(devices: impl Iterator<Item = &'a OwnDevice>) -> Vec<String> {
    let names = devices.map(|device| device.tailscale_name.clone());
    names.filter(|name| !name.is_empty()).collect()
}

/// A device by the name Tailscale gives it, which its alias is made of, with its own name
/// in brackets where that is another one.
fn both_names(device: &OwnDevice) -> String {
    let name = view::label(&device.name);
    let given = device.tailscale_name.as_str();
    if given.is_empty() || name.to_lowercase() == given {
        name
    } else {
        format!("{given} ({name})")
    }
}

/// The first alias of a device: the name Tailscale gives it, which no other of the owner's
/// devices in the status has. The lines printed on each of the owner's computers go into
/// one policy file, where an alias stands for one address, and made of what the devices
/// call themselves two of them could get one alias: two that report one name, or names
/// that are the same in the characters an alias keeps. That name is kept whole, since two
/// can differ in their last characters only, and it is already made as an alias is but for
/// its first character, which `fallback` stands in front of. Only where the status lists
/// no such name is the alias made of the device's own, or is `fallback`.
///
/// Only the name itself is one no other device has. What is made from it (behind
/// `fallback`, with a number, or as the alias of the IPv6 address) can be the name
/// Tailscale gives another device, so `aliases` holds each of those against the names of
/// the owner's other devices. The names of other users' devices and of tagged ones are
/// not in the status that is read here, which is why the note about an alias the policy
/// already has stays.
fn alias_of(device: &OwnDevice, fallback: &str) -> String {
    let unique = device.tailscale_name.as_str();
    if unique.is_empty() {
        return alias(&device.name, fallback);
    }
    if unique.starts_with(|c: char| c.is_ascii_lowercase()) {
        return unique.to_owned();
    }
    format!("{fallback}-{unique}")
}

/// The devices of `peers` that `is_meant` holds for.
fn those(peers: &[OwnDevice], is_meant: impl Fn(&OwnDevice) -> bool) -> Vec<&OwnDevice> {
    peers.iter().filter(|peer| is_meant(peer)).collect()
}

/// The one device `typed` names where it is the only name that was typed. Case is ignored.
/// A whole name (`whole`) comes before the beginning of one, which stands for the only
/// device with a name that begins so (`by_beginning`).
fn pick<'a>(peers: &'a [OwnDevice], typed: &str) -> Result<&'a OwnDevice, String> {
    match whole(peers, typed)? {
        Some(device) => Ok(device),
        None => by_beginning(peers, typed, &typed.to_lowercase()),
    }
}

/// The one device that has `typed` as a whole name, case ignored, in this order. None where
/// no device has, and an error where the name does not tell which of several is meant.
///
/// 1. The device the view shows by that name: by its own or, where that does not tell it
///    from another device, by the one Tailscale gives it. A device sets its own name, so
///    one that calls itself what Tailscale names another is never taken for that one.
/// 2. The only device that has the name as its own. A name that several devices have
///    names none of them.
/// 3. The device Tailscale gives that name. It is what the admin console shows and what
///    the aliases of these lines are made of, and no other device can take it. So it is
///    never passed over for a device whose own name merely begins with it: the lines
///    would then grant another device than the one that was typed.
fn whole<'a>(peers: &'a [OwnDevice], typed: &str) -> Result<Option<&'a OwnDevice>, String> {
    let typed_lower = typed.to_lowercase();
    let is_shown_by = |peer: &OwnDevice| match peer.told_apart_by(peers) {
        Some(unique) => unique == typed_lower,
        None => peer.name.to_lowercase() == typed_lower,
    };
    match those(peers, is_shown_by)[..] {
        [] => {}
        [device] => return Ok(Some(device)),
        _ => return Err(format!("{typed} is the name of more than one device, and Tailscale lists no name that tells them apart.")),
    }
    match those(peers, |peer| peer.name.to_lowercase() == typed_lower)[..] {
        [] => {}
        [device] => return Ok(Some(device)),
        ref many => return Err(shared_name(typed, many)),
    }
    match those(peers, |peer| peer.tailscale_name == typed_lower)[..] {
        [device] => Ok(Some(device)),
        _ => Ok(None),
    }
}

/// Whether the device's own name begins with what was typed.
fn is_called_so(device: &OwnDevice, typed_lower: &str) -> bool {
    device.name.to_lowercase().starts_with(typed_lower)
}

/// Whether one of the device's names begins with what was typed. Both count, since the
/// person may have either in mind.
fn begins_so(device: &OwnDevice, typed_lower: &str) -> bool {
    is_called_so(device, typed_lower) || device.tailscale_name.starts_with(typed_lower)
}

/// The only device with a name that begins with what was typed. What could stand for more
/// than one device stands for none: they are named back, and none is chosen by a beginning.
fn by_beginning<'a>(
    peers: &'a [OwnDevice],
    typed: &str,
    typed_lower: &str,
) -> Result<&'a OwnDevice, String> {
    match those(peers, |peer| begins_so(peer, typed_lower))[..] {
        [device] => Ok(device),
        [] => Err(unknown(typed)),
        ref many => Err(several(typed, many, peers)),
    }
}

/// Why `typed` names no device at all.
fn unknown(typed: &str) -> String {
    format!("No other Tailscale device of yours is named {typed}.")
}

/// Why `typed` names none of `devices`, which all have a name that begins with it.
fn several(typed: &str, devices: &[&OwnDevice], peers: &[OwnDevice]) -> String {
    let names = called(devices, &typed.to_lowercase(), peers);
    format!("{typed} matches more than one device: {names}. Type more of the name.")
}

/// `devices`, which all have a name that begins with what was typed, as an answer names
/// them. Each is called as the view shows it. One that is listed only for the name
/// Tailscale gives it is called by both names, so that the person sees why it is among
/// them.
fn called(devices: &[&OwnDevice], typed_lower: &str, peers: &[OwnDevice]) -> String {
    let name = |device: &&OwnDevice| {
        if is_called_so(device, typed_lower) {
            view::shown_name(device, peers)
        } else {
            both_names(device)
        }
    };
    devices.iter().map(name).collect::<Vec<_>>().join(", ")
}

/// Why `typed` names none of `devices`, which all have that name, and what names each: the
/// name Tailscale gives it, by which the view shows a device that shares its own.
fn shared_name(typed: &str, devices: &[&OwnDevice]) -> String {
    let names = devices.iter().map(|device| device.tailscale_name.as_str());
    let names = names.collect::<Vec<_>>().join(", ");
    format!("{typed} is the name of more than one device. Type the Tailscale name of the one you mean: {names}.")
}

/// A policy alias from a device's name: lower case, each run of anything else a hyphen, and
/// `fallback` where that leaves nothing that begins with a letter.
fn alias(name: &str, fallback: &str) -> String {
    let mut alias = String::new();
    for c in name.chars().map(|c| c.to_ascii_lowercase()) {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            alias.push(c);
        } else if !alias.is_empty() && !alias.ends_with('-') {
            alias.push('-');
        }
    }
    alias.truncate(MAX_ALIAS);
    let alias = alias.trim_end_matches('-');
    if alias.starts_with(|c: char| c.is_ascii_lowercase()) {
        alias.to_owned()
    } else {
        fallback.to_owned()
    }
}

/// `name`, or `name` with the first number behind it that is not among `taken`: in a
/// policy file one alias stands for one address.
fn unused(name: String, taken: &[String]) -> String {
    let mut unused = name.clone();
    let mut number = 1;
    while taken.contains(&unused) {
        number += 1;
        unused = format!("{name}-{number}");
    }
    unused
}

/// The aliases of a device with the address each stands for: `alias` for the first of its
/// Tailscale `addresses`, which is the one a grant is judged by, and its `-v6` form for the
/// first IPv6 address beside it. `taken` are the names that stand for another device: the
/// names Tailscale gives the owner's other devices, and the aliases these lines already
/// hold. An alias that is one of them gets a number. The name Tailscale gives this device
/// is none of them, so it stays as it is, and only what is made from a name is numbered.
fn aliases(alias: String, addresses: &[IpAddr], taken: &[String]) -> Vec<(String, IpAddr)> {
    let Some(first) = addresses.first().copied() else {
        return Vec::new();
    };
    let name = unused(alias, taken);
    let rest = addresses.iter().skip(1);
    let v6 = rest.copied().find(IpAddr::is_ipv6);
    let v6 = v6.map(|address| (unused(format!("{name}-v6"), taken), address));
    std::iter::once((name, first)).chain(v6).collect()
}

/// A JSON string. Aliases, addresses and the capability's name are written through this and
/// nothing else, so no character of them can end the string it stands in.
fn quoted(text: &str) -> String {
    serde_json::Value::from(text).to_string()
}

fn list<'a>(items: impl Iterator<Item = &'a str>) -> String {
    let items: Vec<String> = items.map(quoted).collect();
    format!("[{}]", items.join(", "))
}

fn lines(this: &[(String, IpAddr)], src: &Src) -> Vec<String> {
    let from: &[(String, IpAddr)] = match src {
        Src::Everyone => return everyone_json_lines(),
        Src::Aliases(from) => from,
    };
    let mut out = vec!["{".to_owned()];
    out.extend(hosts(this.iter().chain(from)));
    out.extend(grant(this, src));
    out.push("}".to_owned());
    out
}

fn hosts<'a>(aliases: impl Iterator<Item = &'a (String, IpAddr)>) -> Vec<String> {
    let entry = |(alias, address): &(String, IpAddr)| {
        format!("    {}: {}", quoted(alias), quoted(&address.to_string()))
    };
    let mut entries: Vec<String> = aliases.map(entry).collect();
    let last = entries.len().saturating_sub(1);
    entries[..last].iter_mut().for_each(|entry| entry.push(','));
    let mut lines = vec!["  \"hosts\": {".to_owned()];
    lines.append(&mut entries);
    lines.push("  },".to_owned());
    lines
}

fn grant(this: &[(String, IpAddr)], src: &Src) -> Vec<String> {
    let names =
        |aliases: &[(String, IpAddr)]| list(aliases.iter().map(|(alias, _)| alias.as_str()));
    let (src_list, dst_list) = match src {
        Src::Everyone => (
            list(std::iter::once(EVERY_MEMBER)),
            list(std::iter::once(SELF_GROUP)),
        ),
        Src::Aliases(from) => (names(from), names(this)),
    };
    vec![
        "  \"grants\": [".to_owned(),
        "    {".to_owned(),
        format!("      \"src\": {src_list},"),
        format!("      \"dst\": {dst_list},"),
        format!("      \"app\": {{{}: [{{}}]}}", quoted(CAPABILITY)),
        "    }".to_owned(),
        "  ]".to_owned(),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_alias_holds_only_letters_digits_and_hyphens_whatever_the_device_is_called() {
        for (name, expected) in [
            ("Studio", "studio"),
            ("Synthetic host", "synthetic-host"),
            ("Büro Mac", "b-ro-mac"),
            ("den_2", "den-2"),
            ("\"], \"src\": [\"*\"", "src"),
            ("a\u{1b}[31m\nb", "a-31m-b"),
            ("9 lives", "rdx-host"),
            ("---", "rdx-host"),
            ("", "rdx-host"),
            ("日本語", "rdx-host"),
        ] {
            assert_eq!(alias(name, "rdx-host"), expected, "{name:?}");
        }
        let long = alias(&"long-name-".repeat(8), "rdx-host");
        assert!(long.len() <= MAX_ALIAS && !long.ends_with('-'), "{long}");
    }

    fn addresses(last: u8) -> Vec<IpAddr> {
        let addresses = [format!("192.0.2.{last}"), format!("2001:db8::{last}")];
        addresses.map(|address| address.parse().unwrap()).to_vec()
    }

    /// A device by its node id, with what it calls itself and what Tailscale calls it.
    fn named(node: &str, name: &str, tailscale_name: &str) -> OwnDevice {
        OwnDevice {
            node: node.into(),
            name: name.into(),
            tailscale_name: tailscale_name.into(),
            addresses: Vec::new(),
        }
    }

    /// A wait is for one device: the name stands for it by the rules the lines are made by,
    /// and a name that stands for none or for two is refused as it is for the lines.
    #[test]
    fn a_wait_names_one_device_by_the_rules_of_the_lines() {
        let peers = [
            named("a", "Garden Shed", "garden-shed"),
            named("b", "Garden Shed", "garden-shed-1"),
            named("c", "Studio", "studio"),
        ];
        let node = |typed| device_for(&peers, typed).map(|device| device.node.as_str());
        assert_eq!(node("Studio"), Ok("c"));
        assert_eq!(node("garden-shed-1"), Ok("b"));
        assert_eq!(node("stu"), Ok("c"));
        for typed in ["Garden Shed", "nothing"] {
            let refused = node(typed).unwrap_err().reason();
            assert!(refused.contains(typed), "{refused}");
        }
    }

    /// Two devices can report one host name, which then names neither. Tailscale gives each
    /// a name no other device has, and that one names the device, whole, before the
    /// beginning of any name: `stu` is the device Tailscale calls so, though two others are
    /// called Studio. The beginning of a name stands for a device only where no other
    /// device has a name, its own or Tailscale's, that begins the same way.
    #[test]
    fn a_typed_name_stands_for_one_device_or_for_none() {
        let peers = [
            named("a", "Top Loft", "top-loft"),
            named("b", "Top Loft", "top-loft-1"),
            named("c", "Studio", "studio"),
            named("d", "studio", "studio-1"),
            named("e", "Den", "workshop"),
            named("f", "Den annex", "den-annex"),
            named("g", "top-loft-1 annex", "stu"),
        ];
        for (typed, expected) in [
            ("den", Ok("e")),
            ("den a", Ok("f")),
            ("DEN ANNEX", Ok("f")),
            ("Top-Loft", Ok("a")),
            ("top-loft-1", Ok("b")),
            ("studio-1", Ok("d")),
            ("studio", Ok("c")),
            ("workshop", Ok("e")),
            ("work", Ok("e")),
            ("stu", Ok("g")),
            ("garret", Err("No other Tailscale device of yours is named garret.")),
            ("Top Loft", Err("Top Loft is the name of more than one device. Type the Tailscale name of the one you mean: top-loft, top-loft-1.")),
            ("top", Err("top matches more than one device: top-loft (Top Loft), top-loft-1 (Top Loft), top-loft-1 annex. Type more of the name.")),
            ("st", Err("st matches more than one device: studio (Studio), studio-1 (studio), stu (top-loft-1 annex). Type more of the name.")),
        ] {
            let expected = expected.map_err(str::to_owned);
            let picked = pick(&peers, typed).map(|device| device.node.as_str());
            assert_eq!(picked, expected, "{typed}");
        }
        // Where Tailscale lists no name for either, nothing can be typed, and that is said.
        let nameless = [named("a", "Studio", ""), named("b", "Studio", "")];
        let said = pick(&nameless, "studio").unwrap_err();
        assert_eq!(said, "studio is the name of more than one device, and Tailscale lists no name that tells them apart.");
    }

    /// A device sets its own host name, and can set it to the name Tailscale gives another
    /// device. That name still stands for the device Tailscale gives it to, which no device
    /// can take, and the one that calls itself so is shown and named by its own.
    #[test]
    fn a_host_name_never_stands_in_for_the_name_tailscale_gives_another_device() {
        let twins = [
            named("a", "Garden Shed", "garden-shed"),
            named("b", "Garden Shed", "garden-shed-1"),
            named("c", "garden-shed", "garden-shed-2"),
        ];
        let lone = [twins[0].clone(), twins[2].clone()];
        for (peers, typed, expected) in [
            (&twins[..], "garden-shed", Ok("a")),
            (&twins[..], "garden-shed-1", Ok("b")),
            (&twins[..], "garden-shed-2", Ok("c")),
            (&twins[..], "Garden Shed", Err("Garden Shed is the name of more than one device. Type the Tailscale name of the one you mean: garden-shed, garden-shed-1.")),
            (&twins[..], "gar", Err("gar matches more than one device: garden-shed (Garden Shed), garden-shed-1 (Garden Shed), garden-shed-2 (garden-shed). Type more of the name.")),
            (&lone[..], "garden-shed", Ok("a")),
            (&lone[..], "Garden Shed", Ok("a")),
            (&lone[..], "garden-shed-2", Ok("c")),
            (&lone[..], "gar", Err("gar matches more than one device: garden-shed (Garden Shed), garden-shed-2 (garden-shed). Type more of the name.")),
        ] {
            let expected = expected.map_err(str::to_owned);
            let picked = pick(peers, typed).map(|device| device.node.as_str());
            assert_eq!(picked, expected, "{typed} among {}", peers.len());
        }
        // A device Tailscale lists no name for cannot be told from the one whose name it took.
        let unlisted = [twins[0].clone(), named("c", "garden-shed", "")];
        let said = pick(&unlisted, "garden-shed").unwrap_err();
        assert_eq!(said, "garden-shed is the name of more than one device, and Tailscale lists no name that tells them apart.");
    }

    /// A device can also call itself something that only begins with the name Tailscale
    /// gives another one, which reads like a name Tailscale numbered. The name the admin
    /// console shows for the first still stands for the first: the lines for the second
    /// would grant a device the owner did not type.
    #[test]
    fn the_name_tailscale_gives_a_device_is_not_passed_over_for_one_that_begins_with_it() {
        let peers = [
            named("a", "Garden Shed", "garden-shed"),
            named("r", "garden-shed-pi", "garden-shed-pi"),
        ];
        for (typed, expected) in [
            ("garden-shed", Ok("a")),
            ("garden-shed-pi", Ok("r")),
            ("garden-she", Err("garden-she matches more than one device: garden-shed (Garden Shed), garden-shed-pi. Type more of the name.")),
        ] {
            let expected = expected.map_err(str::to_owned);
            let picked = pick(&peers, typed).map(|device| device.node.as_str());
            assert_eq!(picked, expected, "{typed}");
        }
    }

    /// Made of what the devices call themselves, the aliases of two of them can be one name
    /// for two addresses once the lines printed on each computer are in the one policy
    /// file: two that report one name, two whose names are the same in the characters an
    /// alias keeps, two whose names leave none. So an alias is the name Tailscale gives the
    /// device, which no other has, for this computer as for a device in `src`, and whole:
    /// two can differ in their last characters only, which the length other aliases are
    /// cut to would drop. Only a device the status lists no such name for gets an alias of
    /// its own name.
    #[test]
    fn an_alias_is_the_name_tailscale_gives_a_device_wherever_the_status_lists_one() {
        const LONG: &str = "Synthetic host with a long name";
        for (name, tailscale_name, as_host, as_device) in [
            (
                LONG,
                "synthetic-host-with-a-long-name-1",
                "synthetic-host-with-a-long-name-1",
                "synthetic-host-with-a-long-name-1",
            ),
            ("Den_2", "den-2", "den-2", "den-2"),
            ("Den 2", "den-2-1", "den-2-1", "den-2-1"),
            ("Den", "workshop", "workshop", "workshop"),
            (
                "日本語",
                "9-lives",
                "rdx-host-9-lives",
                "rdx-device-9-lives",
            ),
            (
                "9 Lives",
                "9-lives-1",
                "rdx-host-9-lives-1",
                "rdx-device-9-lives-1",
            ),
            (
                LONG,
                "",
                "synthetic-host-with-a-lo",
                "synthetic-host-with-a-lo",
            ),
            ("日本語", "", "rdx-host", "rdx-device"),
        ] {
            let device = named("a", name, tailscale_name);
            let made = [THIS_COMPUTER, OTHER_DEVICE].map(|fallback| alias_of(&device, fallback));
            assert_eq!(made, [as_host, as_device], "{name:?} {tailscale_name:?}");
        }
    }

    /// The names of `aliases`, in their order.
    fn names(aliases: &[(String, IpAddr)]) -> Vec<String> {
        aliases.iter().map(|(name, _)| name.clone()).collect()
    }

    /// A device's name can give the alias of this computer's first address or of its IPv6
    /// address, and its `-v6` form can give this computer's first one. Two entries of one
    /// name in `hosts` would leave `dst` or `src` standing for the wrong address.
    #[test]
    fn a_devices_aliases_are_none_of_this_computers() {
        for (this, other, expected) in [
            ("Studio", "Den", ["den", "den-v6"]),
            ("Studio", "studio", ["studio-2", "studio-2-v6"]),
            ("Studio", "Studio v6", ["studio-v6-2", "studio-v6-2-v6"]),
            ("studio_v6", "Studio", ["studio", "studio-v6-2"]),
            (
                "日本語",
                "rdx host v6",
                ["rdx-host-v6-2", "rdx-host-v6-2-v6"],
            ),
            ("日本語", "---", ["rdx-device", "rdx-device-v6"]),
        ] {
            let this = names(&aliases(alias(this, THIS_COMPUTER), &addresses(1), &[]));
            let from = names(&aliases(alias(other, OTHER_DEVICE), &addresses(2), &this));
            assert_eq!(from, expected, "{this:?}");
            let distinct: std::collections::BTreeSet<&String> = this.iter().chain(&from).collect();
            assert_eq!(distinct.len(), 4, "{this:?} {from:?}");
        }
    }

    /// A device by its node id and names, with the addresses that end in `last`.
    fn listed(node: &str, name: &str, tailscale_name: &str, last: u8) -> OwnDevice {
        OwnDevice {
            addresses: addresses(last),
            ..named(node, name, tailscale_name)
        }
    }

    /// The lines printed on each of the owner's computers go into the one policy file. The
    /// first alias of a device is the name Tailscale gives it, which no other has. The
    /// aliases made from that name can be the name Tailscale gives another device, whose
    /// own lines put it beside that device's address: one name would then stand twice in
    /// `hosts`. So what is made from a name yields, and the name itself stays.
    #[test]
    fn an_alias_made_from_a_name_is_never_the_name_tailscale_gives_another_device() {
        let den = listed("a", "Den", "den", 1);
        let den_v6 = listed("b", "Den v6", "den-v6", 2);
        let peers = std::slice::from_ref(&den_v6);
        let for_one = made(&den, peers, &typed(&["den-v6"])).unwrap();
        assert_eq!(names(&for_one.this), ["den", "den-v6-2"]);
        assert_eq!(names(from(&for_one)), ["den-v6", "den-v6-v6"]);
        assert_eq!(for_one.source, typed(&["den-v6 (Den v6)"]));

        let on_den_v6 = made(&den_v6, std::slice::from_ref(&den), &typed(&["den"])).unwrap();
        assert_eq!(names(&on_den_v6.this), ["den-v6", "den-v6-v6"]);

        let nine = listed("c", "9 lives", "9-lives", 3);
        let prefixed = listed("d", "Prefixed", "rdx-host-9-lives", 4);
        let on_nine = made(&nine, &[prefixed], &typed(&["prefixed"])).unwrap();
        let expected = ["rdx-host-9-lives-2", "rdx-host-9-lives-2-v6"];
        assert_eq!(names(&on_nine.this), expected);

        let everyone = pure_json_snippet(&den, peers, &Source::Everyone).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&everyone).unwrap();
        assert_eq!(
            parsed,
            serde_json::json!({
                "grants": [{
                    "src": ["autogroup:member"],
                    "dst": ["autogroup:self"],
                    "app": { CAPABILITY: [{}] }
                }]
            })
        );
    }

    fn typed(names: &[&str]) -> Source {
        Source::Devices(names.iter().map(ToString::to_string).collect())
    }

    /// The aliases of the devices the lines name as their source.
    fn from(made: &Made) -> &[(String, IpAddr)] {
        match &made.src {
            Src::Aliases(from) => from,
            Src::Everyone => panic!("the source is every device"),
        }
    }

    /// Several devices are named as the source in one `hosts` section, where each alias
    /// stands once. What is made from one device's name can be the name Tailscale gives
    /// another that is named beside it, in either order, and two names can stand for one
    /// device, which is then a source once.
    #[test]
    fn the_aliases_of_several_named_devices_each_stand_for_one_address() {
        let host = listed("h", "Synthetic host", "synthetic-host", 1);
        let peers = [
            listed("a", "Den", "den", 2),
            listed("b", "Den v6", "den-v6", 3),
            listed("c", "Studio", "", 4),
        ];
        let expected = ["den", "den-v6-2", "den-v6", "den-v6-v6"];
        let several = made(&host, &peers, &typed(&["den", "den-v6", "DEN"])).unwrap();
        assert_eq!(names(from(&several)), expected);
        assert_eq!(several.source, typed(&["Den", "den-v6 (Den v6)"]));
        let turned = made(&host, &peers, &typed(&["den-v6", "den"])).unwrap();
        assert_eq!(
            names(from(&turned)),
            ["den-v6", "den-v6-v6", "den", "den-v6-2"]
        );
        // One name that stands for no device leaves no lines for the others either.
        let unknown = made(&host, &peers, &typed(&["den", "attic"]));
        let refusal = "No other Tailscale device of yours is named attic.";
        assert_eq!(unknown.err(), Some(Refusal::Plain(refusal.into())));
    }

    /// What is typed is parted at its blanks: by a shell where the quotes were left out, and
    /// always by the palette, which has none. The words of one device's name then stand
    /// apart, and by the beginning of a name each could stand for another device, so that
    /// the lines would grant devices nobody named. Among several names each is therefore a
    /// whole one, and the words of one device's name in a row are that name typed apart,
    /// also where each of them is a device's name too. One name by itself may still be the
    /// beginning of a name.
    #[test]
    fn several_names_are_whole_names_and_never_the_words_of_one_devices_name() {
        const APART: &str = "and words typed apart name one device each. Type it between quotes";
        let peers = [
            named("a", "Office", "office"),
            named("b", "Office Mac", "office-mac"),
            named("c", "MacBook Air", "macbook-air"),
            named("d", "Work MacBook", ""),
            named("e", "Mac", "mac"),
        ];
        let without_mac = &peers[..4];
        let office_mac = format!(
            "Office Mac is one device's name, {APART}, or type its Tailscale name (office-mac)."
        );
        let work_macbook = format!("Work MacBook is one device's name, {APART}.");
        let beginning = "macb is only the beginning of a name (MacBook Air). Among several names each is typed whole, and one with a blank in it between quotes.";
        for (peers, names, expected) in [
            (without_mac, &["Office", "Mac"][..], Err(&office_mac[..])),
            (without_mac, &["Work", "MacBook"], Err(&work_macbook[..])),
            (&peers[..], &["office", "mac"], Err(&office_mac[..])),
            (without_mac, &["office", "macb"], Err(beginning)),
            (
                without_mac,
                &["Office Mac", "office", "macbook-air"],
                Ok(vec!["b", "a", "c"]),
            ),
            (&peers[..], &["mac", "office"], Ok(vec!["e", "a"])),
            (without_mac, &["mac"], Ok(vec!["c"])),
        ] {
            let typed: Vec<String> = names.iter().map(ToString::to_string).collect();
            let picked = picked(peers, &typed).map(|devices| {
                let nodes = devices.into_iter().map(|device| device.node.as_str());
                nodes.collect::<Vec<_>>()
            });
            let said = picked.map_err(|refusal| refusal.in_terminal());
            assert_eq!(said, expected.map_err(str::to_owned), "{names:?}");
        }
    }

    /// The card asks for the lines of the device in one of its rows, and Tailscale is read
    /// again when they are made. A device that left the owner's devices meanwhile gets none,
    /// whatever its name stands for by then: another device can begin with that name, or
    /// have it as its own. So the card asks by the device's node. A device that was given
    /// another name meanwhile is still the device of that row, and the lines say its name.
    #[test]
    fn the_lines_for_a_row_of_the_card_are_for_its_device_or_are_not_made() {
        let host = listed("h", "Synthetic host", "synthetic-host", 1);
        let not_named = Refusal::Plain(NOT_NAMED.into());
        for (gone, left) in [
            (
                listed("a", "Den", "den", 2),
                listed("b", "Den annex", "den-annex", 3),
            ),
            (
                listed("c", "Studio", "studio", 4),
                listed("d", "Studio", "studio-1", 5),
            ),
        ] {
            let read = [gone.clone(), left.clone()];
            let asked = Source::Node(gone.node.clone());
            let for_row = made(&host, &read, &asked).unwrap();
            assert_eq!(from(&for_row)[0].1, gone.addresses[0]);
            let left = std::slice::from_ref(&left);
            let later = made(&host, left, &asked).map(|made| names(from(&made)));
            assert_eq!(later, Err(not_named.clone()), "{}", gone.name);
        }
        let renamed = [listed("a", "Den", "attic", 2)];
        let for_row = made(&host, &renamed, &Source::Node("a".into())).unwrap();
        assert_eq!(for_row.source, typed(&["attic (Den)"]));
        // Two devices of one name that Tailscale lists no name for: the row of neither says
        // which it is, and neither do lines for it.
        let twins = [listed("a", "Studio", "", 2), listed("b", "Studio", "", 3)];
        let unnamed = made(&host, &twins, &Source::Node("a".into()));
        assert_eq!(unnamed.err(), Some(not_named));
    }

    /// Under its lines the card names the command that prints them in a terminal, each
    /// device by the word the command's own list gives for it: the name Tailscale gives it,
    /// or its own between quotes where the status lists none, and no word for a name that
    /// a shell would read as more than text. The command is named only where it gives
    /// these devices back. The names Tailscale gives two devices can, in a row, be what a
    /// third calls itself, and the command then takes them for that name typed apart and
    /// makes no lines.
    #[test]
    fn the_command_under_the_lines_is_one_that_prints_them_or_is_left_out() {
        let host = listed("h", "Synthetic host", "synthetic-host", 1);
        let peers = [
            listed("a", "Den", "office", 2),
            listed("b", "Loft", "mac", 3),
            listed("c", "Work MacBook", "", 4),
            listed("d", "Dan's Mac", "", 5),
        ];
        let office_mac = listed("e", "Office Mac", "office-mac", 6);
        let with_both_words = [peers[0].clone(), peers[1].clone(), office_mac];
        for (peers, source, expected) in [
            (&peers[..], typed(&["den"]), Some("office")),
            (&peers[..], typed(&["work"]), Some("\"Work MacBook\"")),
            (&peers[..], typed(&["Dan's Mac"]), None),
            (
                &peers[..],
                typed(&["Den", "Loft", "Work MacBook"]),
                Some("office mac \"Work MacBook\""),
            ),
            (&peers[..], Source::Node("b".into()), Some("mac")),
            (&peers[..], Source::Everyone, Some("--all")),
            (&with_both_words[..], typed(&["Den", "Loft"]), None),
            (
                &with_both_words[..],
                typed(&["Loft", "Den"]),
                Some("mac office"),
            ),
        ] {
            let expected = expected.map(|words| format!("rdx host access snippet {words}"));
            let made = made(&host, peers, &source).unwrap();
            assert_eq!(made.command, expected, "{source:?}");
        }
    }
}
