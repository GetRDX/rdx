//! What `rdx host access snippet` prints, for a tailnet given as the local Tailscale lists
//! it. The command reads that list through the one program RDX asks on this computer, which
//! no test can put in place, so these begin where the list is a value: the words as they
//! were typed, the lines as they are printed.
use super::*;
use crate::discovery::tailnet::OwnDevice;
use serde_json::{json, Value};

const CAPABILITY: &str = "getrdx.io/cap/rdx";
/// A device name that would end a JSON string, as it is shown: the escape sequence a
/// terminal obeys was taken out when the status was read.
const HOSTILE_SHOWN: &str = "\"], \"src\": [\"*\"[31m";

/// A device with the two addresses that end in `last`. `given` is the name Tailscale gives
/// it, where the status lists one.
fn device(node: &str, name: &str, given: &str, last: u8) -> OwnDevice {
    let addresses = [format!("192.0.2.{last}"), format!("2001:db8::{last}")];
    OwnDevice {
        node: node.into(),
        name: name.into(),
        tailscale_name: given.into(),
        addresses: addresses.map(|address| address.parse().unwrap()).to_vec(),
    }
}

fn this() -> OwnDevice {
    device("self-fixture", "Synthetic host", "", 1)
}

/// The owner's other devices: one whose name would end a JSON string, one called as the
/// alias of this computer's IPv6 address is, two that report one host name, and one called
/// as an option of the command is.
fn peers() -> Vec<OwnDevice> {
    vec![
        device("studio-fixture", "Studio", "", 2),
        device("den-fixture", "Den", "", 3),
        device("hostile-fixture", HOSTILE_SHOWN, "", 4),
        device("namesake-fixture", "Synthetic host v6", "", 7),
        device("shed-fixture", "Garden Shed", "garden-shed", 8),
        device("shed-twin-fixture", "Garden Shed", "garden-shed-1", 9),
        device("option-fixture", "--all", "", 12),
    ]
}

/// What the command prints for the words after `rdx host access`.
fn printed(words: &[&str]) -> String {
    let (this, peers) = (this(), peers());
    let lines = match parse(words).expect("the words are a command") {
        Command::Show => unreachable!("the view is not made of a list alone"),
        Command::SnippetDevices => snippet::offer(&peers),
        Command::Wait(_) => unreachable!("a wait waits for the host, and is not a printed list"),
        Command::Snippet(source) => {
            let read = Snippet::of(&this, &peers, &source);
            snippet_lines(&read.expect("the names stand for devices"))
        }
    };
    lines.join("\n")
}

/// The names the printed `hosts` section gives its entries, one to a line.
fn host_aliases(lines: &str) -> Vec<&str> {
    fn name(line: &str) -> Option<&str> {
        line.trim_start().strip_prefix('"')?.split('"').next()
    }
    let section = lines.split("\"grants\"").next().unwrap_or_default();
    section.lines().skip(1).filter_map(name).collect()
}

/// What only the lines for every device say, and the lines for named devices never do.
const OF_EVERY_DEVICE: [&str; 2] = [
    "\"autogroup:member\" is every device",
    "\"src\": [\"*\"] also works and is wider",
];

/// The lines between the blank ones, as they would stand inside a policy file's braces.
/// With `is_for_every_device` they are the ones `--all` prints, and say what that means.
fn policy(printed: &str, is_for_every_device: bool) -> Value {
    let mut parts = printed.split("\n\n");
    let intro = parts.next().unwrap();
    let is_intro = intro.starts_with("Lines for the tailnet policy file");
    assert!(is_intro, "{printed}");
    let lines = parts.next().expect("the lines");
    let notes = parts.next().expect("the notes");
    for said in [
        "keep your \"acls\"",
        "alias has to be updated",
        "for another address",
        "no network access by itself",
        "one of your own, untagged devices",
    ] {
        assert!(notes.contains(said), "{said:?} missing:\n{notes}");
    }
    for said in OF_EVERY_DEVICE {
        let is_said = notes.contains(said);
        assert_eq!(is_said, is_for_every_device, "{said:?}:\n{notes}");
    }
    let has_every_device = printed.contains("autogroup");
    assert_eq!(has_every_device, is_for_every_device, "{printed}");
    // The parser keeps the last of two entries with one name and says nothing, so the
    // names are counted as they are printed.
    let aliases = host_aliases(lines);
    let distinct: std::collections::BTreeSet<&str> = aliases.iter().copied().collect();
    assert_eq!(distinct.len(), aliases.len(), "{lines}");
    serde_json::from_str(&format!("{{{lines}}}"))
        .unwrap_or_else(|error| panic!("{error}:\n{lines}"))
}

fn is_alias(name: &str) -> bool {
    let is_plain = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-';
    name.as_bytes().first().is_some_and(u8::is_ascii_lowercase) && name.bytes().all(is_plain)
}

/// The lines for every device of the tailnet's users are printed for `--all` and for
/// nothing else, and say what their source covers.
#[test]
fn the_snippet_for_every_device_is_printed_only_when_all_is_asked_for() {
    let general = printed(&["snippet", "--all"]);
    assert_eq!(
        policy(&general, true),
        json!({
            "hosts": {"synthetic-host": "192.0.2.1", "synthetic-host-v6": "2001:db8::1"},
            "grants": [{
                "src": ["autogroup:member"],
                "dst": ["synthetic-host", "synthetic-host-v6"],
                "app": { CAPABILITY: [] },
            }],
        })
    );
    // Lines for every device name none.
    assert_eq!(general.lines().nth(1), Some(""));
}

/// The row of the device shown as `name` in what `snippet` prints when no device is
/// named, without the name.
fn offered<'a>(listed: &'a str, name: &str) -> &'a str {
    let rows = listed.lines().map(str::trim_start);
    let row = rows.filter_map(|row| row.strip_prefix(name));
    let mut row = row.filter(|rest| rest.starts_with("  "));
    let found = row.next();
    found.map_or_else(|| panic!("{name:?} missing:\n{listed}"), str::trim)
}

/// With no device named, the command grants nothing: it prints no line of a policy file,
/// and says for each of the owner's devices what to run for the lines that name it. Each
/// of those commands names the device it stands beside.
#[test]
fn the_snippet_without_a_device_lists_what_to_run_for_each_and_grants_nothing() {
    let listed = printed(&["snippet"]);
    for granting in [
        "\"grants\"",
        "\"hosts\"",
        "autogroup",
        CAPABILITY,
        "192.0.2.",
        "2001:db8",
    ] {
        assert!(!listed.contains(granting), "{granting:?}:\n{listed}");
    }
    assert!(listed.contains("rdx host access snippet --all"), "{listed}");
    for (shown, typed, last) in [
        ("Studio", "Studio", 2),
        ("Den", "Den", 3),
        ("garden-shed (Garden Shed)", "garden-shed", 8),
        ("garden-shed-1 (Garden Shed)", "garden-shed-1", 9),
        ("Synthetic host v6", "Synthetic host v6", 7),
    ] {
        // A name with a blank in it is one word of a command only between quotes.
        let word = if typed.contains(' ') {
            format!("\"{typed}\"")
        } else {
            typed.to_owned()
        };
        let command = format!("rdx host access snippet {word}");
        assert_eq!(offered(&listed, shown), command, "{shown}");
        let named = policy(&printed(&["snippet", typed]), false);
        let first = named["grants"][0]["src"][0].as_str().unwrap();
        assert_eq!(named["hosts"][first], format!("192.0.2.{last}"), "{shown}");
    }
    // No command is made of a name that a shell would not take as one word.
    let hostile = offered(&listed, HOSTILE_SHOWN);
    assert!(!hostile.contains("rdx host access snippet"), "{hostile}");
    // Nor of one that the command would take for an option: a device sets its own name,
    // and the lines for every device are never what a device's name stands for.
    let option = offered(&listed, "--all");
    assert_eq!(option, "(no name of it can be typed as one safe word)");
}

#[test]
fn the_snippet_names_the_typed_devices_as_its_source_whatever_they_are_called() {
    // Named by the beginning of its name, which is the hostile one's.
    let narrow = policy(&printed(&["snippet", "\"]"]), false);
    let hosts = narrow["hosts"].as_object().unwrap();
    assert!(hosts.keys().all(|alias| is_alias(alias)), "{hosts:?}");
    assert_eq!(hosts["src-31m"], "192.0.2.4");
    assert_eq!(hosts["src-31m-v6"], "2001:db8::4");
    assert_eq!(narrow["grants"][0]["src"], json!(["src-31m", "src-31m-v6"]));
    let this_computer = json!(["synthetic-host", "synthetic-host-v6"]);
    assert_eq!(narrow["grants"][0]["dst"], this_computer);
    assert_eq!(narrow["grants"].as_array().unwrap().len(), 1);

    // A device called as the alias of this computer's IPv6 address gets a name of its
    // own, so `dst` still stands for this computer and `src` for the device.
    let namesake = policy(&printed(&["snippet", "Synthetic host v6"]), false);
    let hosts = namesake["hosts"].as_object().unwrap();
    assert_eq!(hosts.len(), 4, "{hosts:?}");
    assert_eq!(hosts["synthetic-host-v6"], "2001:db8::1");
    let grant = &namesake["grants"][0];
    assert_eq!(grant["dst"], this_computer);
    let from: Vec<&Value> = grant["src"].as_array().unwrap().iter().collect();
    let addresses = from.iter().map(|alias| &hosts[alias.as_str().unwrap()]);
    assert_eq!(addresses.collect::<Vec<_>>(), ["192.0.2.7", "2001:db8::7"]);

    // Every device that is named is a source, once, however often it is named.
    let output = printed(&["snippet", "Studio", "den", "studio"]);
    let source = "They grant access to 2 devices: Studio, Den.";
    assert_eq!(output.lines().nth(1), Some(source));
    let several = policy(&output, false);
    assert_eq!(
        several["hosts"],
        json!({
            "synthetic-host": "192.0.2.1", "synthetic-host-v6": "2001:db8::1",
            "studio": "192.0.2.2", "studio-v6": "2001:db8::2",
            "den": "192.0.2.3", "den-v6": "2001:db8::3",
        })
    );
    let both = json!(["studio", "studio-v6", "den", "den-v6"]);
    assert_eq!(several["grants"][0]["src"], both);
    assert_eq!(several["grants"].as_array().unwrap().len(), 1);
}
