//! The finished device list as text: RDX computers first, then the other devices of the
//! tailnet under a heading of their own. Each device is a row; an RDX computer has at most one
//! line of notes under its row, and an other device has none.
//! Only the text list does this; the JSON list and the interface keep the device as it is.
use crate::discovery::{safe_line, safe_text, Device, DeviceListReport, Status};
use std::io::Write;

/// What a finished device list prints when no Tailscale or LAN devices are known.
pub const EMPTY_LIST: &str = "No known devices. On the other computer, run rdx host, then join with the name or address it shows, for example rdx join 192.0.2.20.";

/// Formats `report` as rows and warnings into `output`.
pub fn write_device_list_rows(
    output: &mut impl Write,
    report: DeviceListReport,
) -> Result<(), String> {
    let entries: Vec<_> = report.devices.iter().map(Entry::of).collect();
    write_device_table(output, &entries, &report.warnings)
}

/// The finished list: its devices with their notes, then each warning after a blank line.
pub fn write_device_table(
    output: &mut impl Write,
    entries: &[Entry],
    warnings: &[String],
) -> Result<(), String> {
    if entries.is_empty() {
        writeln!(output, "{EMPTY_LIST}").map_err(|_| crate::OUTPUT_ERROR.to_owned())?;
    } else {
        for line in lines(entries) {
            writeln!(output, "{line}").map_err(|_| crate::OUTPUT_ERROR.to_owned())?;
        }
    }
    for warning in warnings {
        writeln!(output, "\n{warning}").map_err(|_| crate::OUTPUT_ERROR.to_owned())?;
    }
    Ok(())
}

/// The heading of the table of devices that are not RDX computers.
const OTHERS_HEADING: &str = "Other devices on your tailnet (no RDX answer)";
/// What a value that is not known is shown as.
const UNKNOWN: &str = "-";
/// What the JOIN TARGET column says of a device with nothing to join.
const NO_JOIN_TARGET: &str = "Unavailable";
const GAP: &str = "  ";
const NOTE_INDENT: &str = "    ";
const NOTE_JOINER: &str = " \u{b7} ";
/// The widest a column grows, so that one long name cannot push the others off the screen.
const MAX_WIDTH: usize = 256;

/// One device as the text list says it. Every value is already the words shown.
pub struct Entry {
    pub name: String,
    pub status: String,
    /// The host did not answer an online device: what every row under the heading of the other
    /// devices says unless it has something else to say, so that row leaves it out.
    pub is_no_answer: bool,
    pub is_rdx_computer: bool,
    pub join_target: Option<String>,
    pub address: Option<String>,
    pub last_seen: String,
    /// The parts of the one line under the row, in order.
    pub notes: Vec<String>,
}

impl Entry {
    pub fn of(device: &Device) -> Self {
        Self {
            name: device.name.clone(),
            status: device.status.label().to_owned(),
            is_no_answer: matches!(device.status, Status::RdxNotResponding),
            is_rdx_computer: device.is_rdx_computer(),
            join_target: device.join_target.clone(),
            address: device.addresses.first().cloned(),
            last_seen: last_seen(device),
            notes: notes(device),
        }
    }

    /// A saved LAN computer whose check had not ended when the list did. Only the live list,
    /// which exists on macOS and Windows, makes one.
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    pub fn unchecked_lan(address: &str, status: &str) -> Self {
        Self {
            name: address.to_owned(),
            status: status.to_owned(),
            is_no_answer: false,
            is_rdx_computer: true,
            join_target: Some(address.to_owned()),
            address: Some(address.to_owned()),
            last_seen: UNKNOWN.to_owned(),
            notes: Vec::new(),
        }
    }

    /// Whether the device is joined by something the ADDRESS column does not already say.
    fn has_own_join_target(&self) -> bool {
        match (&self.join_target, &self.address) {
            (Some(target), Some(address)) => target != address,
            (Some(_), None) => true,
            (None, _) => false,
        }
    }
}

/// Tailscale's time of the last sighting as its UTC date, and a device that is connected now
/// as online. A time in another form is shown as it was given.
fn last_seen(device: &Device) -> String {
    let Some(shown) = device.last_seen_shown() else {
        return UNKNOWN.to_owned();
    };
    utc_date(shown).unwrap_or(shown).to_owned()
}

/// The `YYYY-MM-DD` of a UTC time written `YYYY-MM-DDTHH:MM:SS...Z`.
fn utc_date(time: &str) -> Option<&str> {
    let (date, clock) = time.split_once('T')?;
    let is_digit_at = |index: usize, byte: u8| match index {
        4 | 7 => byte == b'-',
        _ => byte.is_ascii_digit(),
    };
    let is_date = date.len() == 10 && date.bytes().enumerate().all(|(i, b)| is_digit_at(i, b));
    (is_date && clock.ends_with('Z')).then_some(date)
}

/// What is worth saying under a row: that it was an RDX host, how this computer reaches it,
/// and the state of its desktop when that is not the idle one. A host that serves no session
/// is said to offer no Direct session, in the words a join to it ends with, naming it as
/// `rdx update` takes it.
fn notes(device: &Device) -> Vec<String> {
    let mut notes = Vec::new();
    notes.extend(device.seen_line().map(str::to_owned));
    notes.extend(device.path.as_ref().map(|path| path.line()));
    // An idle, reachable host is always pending desktop verification; only other states add
    // information.
    if let Some(snapshot) = device
        .host_status
        .as_ref()
        .filter(|snapshot| snapshot.desktop != "verification_pending")
    {
        notes.push(match snapshot.desktop.as_str() {
            "not_served" => {
                let machine = device.join_target.as_deref().unwrap_or("<machine>");
                rdx_words::direct_unavailable(machine)
            }
            desktop => format!("checked just now; desktop {}", desktop.replace('_', " ")),
        });
    }
    notes
}

/// The text of the list: a table of the RDX computers, and after a blank line a table of the
/// other devices under its heading. A table without rows is left out.
pub fn lines(entries: &[Entry]) -> Vec<String> {
    let (computers, others): (Vec<_>, Vec<_>) =
        entries.iter().partition(|entry| entry.is_rdx_computer);
    let mut lines = table(&computers, false);
    if !others.is_empty() {
        if !lines.is_empty() {
            lines.push(String::new());
        }
        lines.push(OTHERS_HEADING.to_owned());
        lines.extend(table(&others, true));
    }
    lines
}

/// One table: its columns, and each row with the line of its notes unless it is one of the
/// other devices, whose rows stand alone.
fn table(entries: &[&Entry], are_others: bool) -> Vec<String> {
    if entries.is_empty() {
        return Vec::new();
    }
    let columns = Columns::of(entries, are_others);
    let headings = columns.headings();
    let rows: Vec<_> = entries.iter().map(|entry| columns.cells(entry)).collect();
    let widths = column_widths(&headings, &rows);
    let mut lines = vec![row_line(headings.iter().copied(), &widths)];
    for (entry, row) in entries.iter().zip(&rows) {
        lines.push(row_line(row.iter().map(String::as_str), &widths));
        if !are_others {
            lines.extend(note_line(&entry.notes));
        }
    }
    lines
}

/// Which optional columns a table has. The other devices leave out the status that their
/// heading says, and so the column where no row has another; JOIN TARGET is there only where
/// a row has a join target that the address does not say.
struct Columns {
    are_others: bool,
    has_status: bool,
    has_join_target: bool,
}

impl Columns {
    fn of(entries: &[&Entry], are_others: bool) -> Self {
        let has_status = entries
            .iter()
            .any(|entry| !(are_others && entry.is_no_answer));
        Self {
            are_others,
            has_status,
            has_join_target: entries.iter().any(|entry| entry.has_own_join_target()),
        }
    }

    fn headings(&self) -> Vec<&'static str> {
        let mut headings = vec!["NAME"];
        headings.extend(self.has_status.then_some("STATUS"));
        headings.extend(self.has_join_target.then_some("JOIN TARGET"));
        headings.extend(["ADDRESS", "LAST SEEN"]);
        headings
    }

    fn cells(&self, entry: &Entry) -> Vec<String> {
        let mut cells = vec![entry.name.clone()];
        if self.has_status {
            let is_said = self.are_others && entry.is_no_answer;
            cells.push(if is_said { "" } else { &entry.status }.to_owned());
        }
        if self.has_join_target {
            let target = entry.join_target.as_deref();
            cells.push(target.unwrap_or(NO_JOIN_TARGET).to_owned());
        }
        cells.push(entry.address.as_deref().unwrap_or(UNKNOWN).to_owned());
        cells.push(entry.last_seen.clone());
        // The list goes to a terminal: whatever made a value, nothing in it may act there.
        cells.into_iter().map(|cell| safe_text(&cell)).collect()
    }
}

fn column_widths(headings: &[&str], rows: &[Vec<String>]) -> Vec<usize> {
    let mut widths: Vec<_> = headings.iter().map(|heading| heading.len()).collect();
    for row in rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    widths.iter().map(|width| (*width).min(MAX_WIDTH)).collect()
}

fn row_line<'a>(cells: impl Iterator<Item = &'a str>, widths: &[usize]) -> String {
    let cells: Vec<_> = cells
        .zip(widths)
        .map(|(cell, width)| format!("{cell:<width$}"))
        .collect();
    cells.join(GAP).trim_end().to_owned()
}

/// The notes of a device as one indented line, each part without its full stop.
fn note_line(notes: &[String]) -> Option<String> {
    let cleaned = notes.iter().map(|note| safe_line(note));
    let parts: Vec<_> = cleaned
        .filter(|note| !note.is_empty())
        .map(|note| note.trim_end_matches('.').to_owned())
        .collect();
    let line = parts.join(NOTE_JOINER);
    let mut letters = line.chars();
    let first = letters.next()?;
    Some(format!(
        "{NOTE_INDENT}{}{}",
        first.to_uppercase(),
        letters.as_str()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, address: &str) -> Entry {
        Entry {
            name: name.into(),
            status: "Available".into(),
            is_no_answer: false,
            is_rdx_computer: true,
            join_target: Some(address.into()),
            address: Some(address.into()),
            last_seen: "Online".into(),
            notes: Vec::new(),
        }
    }

    fn other(name: &str, address: &str, status: &str) -> Entry {
        Entry {
            status: status.into(),
            is_no_answer: status == "RDX not responding",
            is_rdx_computer: false,
            ..entry(name, address)
        }
    }

    fn rendered(entries: &[Entry]) -> String {
        lines(entries).join("\n")
    }

    /// RDX computers and the rest are two tables, the second under a heading and after a
    /// blank line. Columns are two spaces apart, sized to their widest value, and a join
    /// target that is only the address is not a column of its own.
    #[test]
    fn rdx_computers_come_first_and_the_other_devices_follow_under_a_heading() {
        let mut desk = entry("Desk with a long name", "192.0.2.10");
        desk.status = "In use".into();
        let entries = [
            desk,
            entry("Laptop", "192.0.2.11"),
            other("camera", "192.0.2.20", "RDX not responding"),
            other("kvm", "192.0.2.21", "Offline"),
        ];
        let expected = "\
NAME                   STATUS     ADDRESS     LAST SEEN
Desk with a long name  In use     192.0.2.10  Online
Laptop                 Available  192.0.2.11  Online

Other devices on your tailnet (no RDX answer)
NAME    STATUS   ADDRESS     LAST SEEN
camera           192.0.2.20  Online
kvm     Offline  192.0.2.21  Online";
        assert_eq!(rendered(&entries), expected);
    }

    /// A list of RDX computers only has no second table, and a list without any has no first
    /// one, nor a blank line before the heading.
    #[test]
    fn a_section_without_rows_is_left_out() {
        let only_rdx = [entry("Laptop", "192.0.2.11")];
        assert!(!rendered(&only_rdx).contains("Other devices"));
        let only_others = [other("kvm", "192.0.2.21", "Offline")];
        let text = rendered(&only_others);
        assert!(text.starts_with("Other devices on your tailnet (no RDX answer)\nNAME"));
        assert_eq!(text.matches("NAME").count(), 1);
    }

    /// JOIN TARGET is a column of a table only when one of its rows is joined by something
    /// other than its address, or has a join target and no address.
    #[test]
    fn join_target_is_a_column_only_where_it_says_something_the_address_does_not() {
        let mut named = entry("Laptop", "192.0.2.11");
        named.join_target = Some("laptop".into());
        let mut unreachable = entry("Saved", "192.0.2.12");
        unreachable.join_target = None;
        let expected = "\
NAME    STATUS     JOIN TARGET  ADDRESS     LAST SEEN
Laptop  Available  laptop       192.0.2.11  Online
Saved   Available  Unavailable  192.0.2.12  Online";
        assert_eq!(rendered(&[named, unreachable]), expected);
        let mut no_target = entry("Saved", "192.0.2.12");
        no_target.join_target = None;
        assert!(!rendered(&[entry("Desk", "192.0.2.13"), no_target]).contains("JOIN TARGET"));
        let mut addressless = entry("Nameless", "192.0.2.13");
        addressless.address = None;
        let text = rendered(&[addressless]);
        assert!(text.contains("JOIN TARGET") && text.contains("192.0.2.13"));
        assert!(text.lines().nth(1).unwrap().contains(" - "), "{text}");
    }

    /// Under the heading of the other devices a row says its status only when it is not the
    /// one the heading already says; where no row has anything else to say, the column is
    /// gone. RDX computers always say theirs.
    #[test]
    fn the_other_devices_say_a_status_only_where_it_is_not_the_headings() {
        let silent = [
            other("camera", "192.0.2.20", "RDX not responding"),
            other("speaker", "192.0.2.22", "RDX not responding"),
        ];
        let text = rendered(&silent);
        assert!(
            !text.contains("STATUS") && !text.contains("RDX not responding"),
            "{text}"
        );
        let mixed = [
            other("camera", "192.0.2.20", "RDX not responding"),
            other("kvm", "192.0.2.21", "Offline"),
            other("tv", "192.0.2.23", "Unknown"),
        ];
        let text = rendered(&mixed);
        assert!(
            text.contains("STATUS") && !text.contains("RDX not responding"),
            "{text}"
        );
        for status in ["Offline", "Unknown"] {
            assert_eq!(text.matches(status).count(), 1, "{text}");
        }
    }

    /// A device has one line of notes under its row, indented four spaces, its parts joined
    /// by a middle dot, without the full stop at the end of each, and starting with a capital.
    #[test]
    fn a_device_has_one_line_of_notes_under_its_row() {
        let mut desk = entry("Desk", "192.0.2.10");
        desk.notes = vec![
            "Connected directly over Tailscale".into(),
            "checked just now; desktop preflight verified.".into(),
        ];
        let mut laptop = entry("Laptop", "192.0.2.11");
        laptop.notes = vec!["checked just now; desktop operation failed.".into()];
        let quiet = entry("Quiet", "192.0.2.12");
        let text = rendered(&[desk, laptop, quiet]);
        let lines: Vec<_> = text.lines().collect();
        assert_eq!(
            lines[2],
            "    Connected directly over Tailscale \u{b7} checked just now; desktop preflight verified"
        );
        assert_eq!(lines[4], "    Checked just now; desktop operation failed");
        assert!(lines[5].starts_with("Quiet") && lines.len() == 6, "{text}");
    }

    /// The list is printed to a terminal, so no value in it, however it was made, can carry
    /// an escape sequence, a line break or a mark that reorders or hides what is drawn.
    #[test]
    fn no_value_reaches_the_terminal_with_a_control_or_a_hidden_character() {
        let hostile = "\u{1b}]0;x\u{7}\u{1b}]52;c;aGk=\u{7}\r\n\u{202e}\u{200f}";
        let mut desk = entry(&format!("Desk{hostile}"), &format!("192.0.2.10{hostile}"));
        desk.status = format!("In use{hostile}");
        desk.join_target = Some(format!("desk{hostile}"));
        desk.last_seen = format!("Online{hostile}");
        desk.notes = vec![format!("checked just now; desktop {hostile}busy")];
        let mut camera = other(&format!("camera{hostile}"), "192.0.2.20", "Offline");
        camera.address = Some(format!("192.0.2.20{hostile}"));
        let text = rendered(&[desk, camera]);
        let is_unsafe = |c: char| c != '\n' && rdx_session::peer_name::is_hidden(c);
        assert!(!text.chars().any(is_unsafe), "{text:?}");
        assert_eq!(text.lines().count(), 7, "{text}");
        assert!(text.contains("Desk]0;x]52;c;aGk="), "{text}");
    }

    /// An other device is one row with no note line under it, even one with a route: the
    /// heading says the devices did not answer, so the list leaves their notes out.
    #[test]
    fn an_other_device_with_a_path_has_no_note_line() {
        let mut camera = other("camera", "192.0.2.20", "Offline");
        camera.notes = vec!["Relayed through Tailscale (fra): expect higher latency".into()];
        let text = rendered(&[camera]);
        assert_eq!(text.lines().count(), 3, "{text}");
        assert!(!text.contains("Relayed through"), "{text}");
    }
}
