//! The default server's sessions, windows and panes as workspaces, tabs and panes, read from
//! one `list-panes -a` record per pane. Ported from `parseDefaultTopologyV2` and
//! `defaultTopologyFormat`.
//!
//! Agent bindings are not ported (they live in the Node helper's registry), so every pane
//! carries an empty `bindings` list and a snapshot has no `orphaned_bindings`.

use crate::error::HelperError;
use crate::protocol::limits::MAX_DIMENSION;
use crate::protocol::{
    clean_bounded_text, is_pane_id, is_tab_id, is_workspace_id, PaneDescriptor, TabDescriptor,
    WorkspaceDescriptor,
};
use crate::record::{
    boolean_field, nonnegative, nonnegative_u32, positive_u32, split_escaped_fields, RECORD_INVALID,
};

/// The tag that starts every pane record.
const RECORD_TAG: &str = "STDIO_V2";
/// The tag and the 26 fields of one pane record.
const RECORD_FIELDS: usize = 27;
const MAX_TITLE_BYTES: usize = 256;
const MAX_CWD_BYTES: usize = 4 * 1024;
const MAX_COMMAND_BYTES: usize = 1_024;
const MAX_METADATA_BYTES: usize = 4 * 1024;

/// The `list-panes -a -F` format whose records `parse_topology` reads.
pub fn topology_format() -> String {
    [
        RECORD_TAG,
        "#{session_id}",
        "#{q:session_name}",
        "#{session_attached}",
        "#{session_activity}",
        "#{window_id}",
        "#{window_index}",
        "#{q:window_name}",
        "#{window_active}",
        "#{q:window_layout}",
        "#{window_zoomed_flag}",
        "#{synchronize-panes}",
        "#{pane_id}",
        "#{pane_index}",
        "#{q:@stdio_pane_name}",
        "#{q:pane_title}",
        "#{pane_active}",
        "#{pane_width}",
        "#{pane_height}",
        "#{pane_left}",
        "#{pane_top}",
        "#{q:pane_current_path}",
        "#{q:pane_current_command}",
        "#{pane_pid}",
        "#{q:pane_tty}",
        "#{q:pane_start_command}",
        "#{pane_dead}",
    ]
    .join("|")
}

/// Reads one record per pane into workspaces sorted by id, tabs sorted by index and panes
/// sorted by index. A tab linked into several workspaces appears in each, naming all of them.
/// A window linked twice into one workspace is one tab, taken from the first record.
pub fn parse_topology(lines: &[Vec<u8>]) -> Result<Vec<WorkspaceDescriptor>, HelperError> {
    let mut workspaces: Vec<WorkspaceDescriptor> = Vec::new();
    for line in lines {
        let fields = split_escaped_fields(&String::from_utf8_lossy(line));
        if fields.len() != RECORD_FIELDS || fields[0] != RECORD_TAG {
            return Err(HelperError::new(
                RECORD_INVALID,
                "tmux returned an invalid default-server pane record",
            ));
        }
        let workspace = read_workspace(&fields)?;
        let tab_id = exact(&fields[5], is_tab_id, "tab_invalid", "tab")?;
        let pane = read_pane(&fields)?;
        let tab = read_tab(&fields, tab_id)?;
        add_pane(&mut workspaces, workspace, tab, pane)?;
    }
    link_and_sort(&mut workspaces);
    Ok(workspaces)
}

/// A workspace as one record names it, with no tabs yet.
fn read_workspace(fields: &[String]) -> Result<WorkspaceDescriptor, HelperError> {
    let id = exact(
        &fields[1],
        is_workspace_id,
        "workspace_invalid",
        "workspace",
    )?;
    let title = clean_bounded_text(&fields[2], MAX_TITLE_BYTES);
    let attached_client_count = nonnegative_u32(&fields[3], "workspace attached clients")?;
    nonnegative(&fields[4], "workspace activity")?;
    Ok(WorkspaceDescriptor {
        id,
        title,
        attached: attached_client_count > 0,
        attached_client_count,
        tabs: Vec::new(),
    })
}

/// A tab as one record names it, with no panes yet.
fn read_tab(fields: &[String], id: String) -> Result<TabDescriptor, HelperError> {
    Ok(TabDescriptor {
        id,
        index: nonnegative_u32(&fields[6], "tab index")?,
        title: clean_bounded_text(&fields[7], MAX_TITLE_BYTES),
        active: boolean_field(&fields[8], "tab active")?,
        layout: clean_bounded_text(&fields[9], MAX_METADATA_BYTES),
        zoomed: boolean_field(&fields[10], "tab zoomed")?,
        synchronize_panes: boolean_field(&fields[11], "tab synchronize panes")?,
        linked_workspace_ids: Vec::new(),
        panes: Vec::new(),
    })
}

fn read_pane(fields: &[String]) -> Result<PaneDescriptor, HelperError> {
    let id = exact(&fields[12], is_pane_id, "pane_invalid", "pane")?;
    let alias = optional_metadata(&fields[14], MAX_TITLE_BYTES);
    let native_title = clean_bounded_text(&fields[15], MAX_TITLE_BYTES);
    // A pane whose shell has not reported a directory yet has a relative or empty path.
    let cwd = optional_metadata(&fields[21], MAX_CWD_BYTES).filter(|cwd| cwd.starts_with('/'));
    let command = optional_metadata(&fields[22], MAX_COMMAND_BYTES);
    let tty = optional_metadata(&fields[24], MAX_METADATA_BYTES);
    let start_command = optional_metadata(&fields[25], MAX_COMMAND_BYTES);
    Ok(PaneDescriptor {
        id,
        index: nonnegative_u32(&fields[13], "pane index")?,
        title: alias.clone().unwrap_or_else(|| native_title.clone()),
        alias,
        native_title,
        active: boolean_field(&fields[16], "pane active")?,
        columns: positive_u32(&fields[17], "pane columns", MAX_DIMENSION)?,
        rows: positive_u32(&fields[18], "pane rows", MAX_DIMENSION)?,
        x: nonnegative_u32(&fields[19], "pane x")?,
        y: nonnegative_u32(&fields[20], "pane y")?,
        cwd,
        command,
        pid: Some(positive_u32(&fields[23], "pane pid", u32::MAX)?),
        tty,
        start_command,
        dead: boolean_field(&fields[26], "pane dead")?,
        bindings: Vec::new(),
    })
}

/// Adds a pane under its workspace and tab, refusing records that disagree about either.
/// A later winlink of the same window in that workspace is ignored.
fn add_pane(
    workspaces: &mut Vec<WorkspaceDescriptor>,
    workspace: WorkspaceDescriptor,
    tab: TabDescriptor,
    pane: PaneDescriptor,
) -> Result<(), HelperError> {
    let index = match workspaces.iter().position(|known| known.id == workspace.id) {
        Some(index) => index,
        None => {
            workspaces.push(workspace.clone());
            workspaces.len() - 1
        }
    };
    let known = &mut workspaces[index];
    if known.title != workspace.title
        || known.attached_client_count != workspace.attached_client_count
    {
        return Err(inconsistent(
            "tmux returned inconsistent workspace metadata",
        ));
    }
    match known
        .tabs
        .iter_mut()
        .find(|known_tab| known_tab.id == tab.id)
    {
        None => known.tabs.push(TabDescriptor {
            panes: vec![pane],
            ..tab
        }),
        Some(known_tab) => {
            // A later index is another winlink of this window in the same session.
            // The first record keeps the tab, including its panes. Either winlink
            // can be the current one.
            if known_tab.index != tab.index {
                known_tab.active |= tab.active;
                return Ok(());
            }
            let is_same_tab = known_tab.title == tab.title
                && known_tab.active == tab.active
                && known_tab.layout == tab.layout
                && known_tab.zoomed == tab.zoomed
                && known_tab.synchronize_panes == tab.synchronize_panes;
            if !is_same_tab
                || known_tab
                    .panes
                    .iter()
                    .any(|known_pane| known_pane.id == pane.id)
            {
                return Err(inconsistent("tmux returned inconsistent tab metadata"));
            }
            known_tab.panes.push(pane);
        }
    }
    Ok(())
}

/// Names every workspace a tab is linked into, then sorts workspaces by id and tabs and
/// panes by index, keeping tmux's order between equals.
fn link_and_sort(workspaces: &mut [WorkspaceDescriptor]) {
    workspaces.sort_by_key(|workspace| numeric_id(&workspace.id));
    let links: Vec<(String, String)> = workspaces
        .iter()
        .flat_map(|workspace| {
            workspace
                .tabs
                .iter()
                .map(|tab| (tab.id.clone(), workspace.id.clone()))
        })
        .collect();
    for workspace in workspaces.iter_mut() {
        workspace.tabs.sort_by_key(|tab| tab.index);
        for tab in &mut workspace.tabs {
            tab.linked_workspace_ids = links
                .iter()
                .filter(|(tab_id, _)| *tab_id == tab.id)
                .map(|(_, workspace_id)| workspace_id.clone())
                .collect();
            tab.panes.sort_by_key(|pane| pane.index);
        }
    }
}

fn numeric_id(id: &str) -> u64 {
    id[1..].parse().unwrap_or(u64::MAX)
}

fn exact(
    value: &str,
    is_exact: fn(&str) -> bool,
    code: &'static str,
    kind: &str,
) -> Result<String, HelperError> {
    if is_exact(value) {
        Ok(value.to_owned())
    } else {
        Err(HelperError::new(
            code,
            format!("tmux returned an invalid {kind} ID"),
        ))
    }
}

fn optional_metadata(value: &str, maximum_bytes: usize) -> Option<String> {
    let cleaned = clean_bounded_text(value, maximum_bytes);
    (!cleaned.is_empty()).then_some(cleaned)
}

fn inconsistent(message: &str) -> HelperError {
    HelperError::new(RECORD_INVALID, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A record in the test's short form: the 21 fields the Node tests write, with layout
    /// flags, pid, tty and start command filled in as the Node tests' `line` helper does.
    fn line(fields: [&str; 21]) -> Vec<u8> {
        let mut full: Vec<&str> = fields[..9].to_vec();
        full.extend(["0", "0"]);
        full.extend(&fields[9..20]);
        full.extend(["1000", "/dev/ttys001", "node server.js", fields[20]]);
        record(&full)
    }

    fn record(fields: &[&str]) -> Vec<u8> {
        assert_eq!(fields.len(), RECORD_FIELDS - 1);
        format!("{RECORD_TAG}|{}", fields.join("|")).into_bytes()
    }

    #[test]
    fn sessions_become_workspaces_windows_tabs_and_panes_panes_in_tmux_order() {
        let workspaces = parse_topology(&[
            line([
                "$1",
                "ops",
                "0",
                "200",
                "@4",
                "2",
                "logs",
                "0",
                "layout-logs",
                "%8",
                "0",
                "",
                "tail",
                "1",
                "90",
                "20",
                "0",
                "0",
                "/var/log",
                "tail",
                "0",
            ]),
            line([
                "$0",
                "dev",
                "1",
                "300",
                "@0",
                "1",
                "node",
                "1",
                "layout-node",
                "%0",
                "1",
                "Claude Code",
                "shell",
                "1",
                "80",
                "24",
                "0",
                "0",
                "/repo",
                "node",
                "0",
            ]),
            line([
                "$0",
                "dev",
                "1",
                "300",
                "@0",
                "1",
                "node",
                "1",
                "layout-node",
                "%1",
                "0",
                "",
                "tests",
                "0",
                "40",
                "24",
                "40",
                "0",
                "/repo",
                "pnpm",
                "0",
            ]),
        ])
        .unwrap();

        let ids: Vec<&str> = workspaces.iter().map(|w| w.id.as_str()).collect();
        assert_eq!(ids, ["$0", "$1"]);
        let dev = &workspaces[0];
        assert_eq!(dev.title, "dev");
        assert!(dev.attached);
        assert_eq!(dev.attached_client_count, 1);
        assert!(!workspaces[1].attached);
        let tab = &dev.tabs[0];
        assert_eq!(
            (tab.id.as_str(), tab.index, tab.title.as_str()),
            ("@0", 1, "node")
        );
        assert!(tab.active && !tab.zoomed && !tab.synchronize_panes);
        assert_eq!(tab.linked_workspace_ids, ["$0"]);
        let panes: Vec<&str> = tab.panes.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(panes, ["%1", "%0"]);
        let aliased = &tab.panes[1];
        assert_eq!(aliased.title, "Claude Code");
        assert_eq!(aliased.alias.as_deref(), Some("Claude Code"));
        assert_eq!(aliased.native_title, "shell");
        assert_eq!(aliased.pid, Some(1000));
        assert_eq!(aliased.tty.as_deref(), Some("/dev/ttys001"));
        assert_eq!(aliased.start_command.as_deref(), Some("node server.js"));
        assert_eq!(aliased.cwd.as_deref(), Some("/repo"));
        assert_eq!(
            (aliased.columns, aliased.rows, aliased.x, aliased.y),
            (80, 24, 0, 0)
        );
        let plain = &tab.panes[0];
        assert_eq!(
            (plain.title.as_str(), plain.alias.as_deref()),
            ("tests", None)
        );
        assert!(plain.bindings.is_empty());
    }

    #[test]
    fn a_linked_window_names_every_workspace_and_keeps_zoom_sync_and_client_counts() {
        let shared = [
            "@4",
            "2",
            "shared",
            "1",
            "layout-shared",
            "1",
            "1",
            "%8",
            "0",
            "",
            "native",
            "1",
            "90",
            "20",
            "0",
            "0",
            "/repo",
            "zsh",
            "4000",
            "/dev/ttys004",
            "zsh",
            "0",
        ];
        let with = |workspace: [&str; 4]| record(&[&workspace[..], &shared[..]].concat());
        let workspaces = parse_topology(&[
            with(["$10", "ops", "0", "200"]),
            with(["$2", "dev", "2", "300"]),
        ])
        .unwrap();
        assert_eq!(workspaces[0].id, "$2");
        assert_eq!(workspaces[0].attached_client_count, 2);
        for workspace in &workspaces {
            let tab = &workspace.tabs[0];
            assert!(tab.zoomed && tab.synchronize_panes);
            assert_eq!(tab.linked_workspace_ids, ["$2", "$10"]);
        }
    }

    #[test]
    fn a_window_linked_twice_in_one_session_is_one_tab_from_the_first_winlink() {
        let first = line([
            "$0",
            "dev",
            "1",
            "1",
            "@4",
            "1",
            "first",
            "1",
            "layout-first",
            "%1",
            "0",
            "",
            "zsh",
            "1",
            "80",
            "24",
            "0",
            "0",
            "/repo",
            "zsh",
            "0",
        ]);
        let second_link = line([
            "$0",
            "dev",
            "1",
            "1",
            "@4",
            "4",
            "second",
            "0",
            "layout-second",
            "%2",
            "0",
            "",
            "vim",
            "1",
            "80",
            "24",
            "0",
            "0",
            "/other",
            "vim",
            "0",
        ]);
        let another_pane = line([
            "$0",
            "dev",
            "1",
            "1",
            "@4",
            "1",
            "first",
            "1",
            "layout-first",
            "%3",
            "1",
            "",
            "shell",
            "0",
            "40",
            "24",
            "40",
            "0",
            "/repo",
            "shell",
            "0",
        ]);
        let workspaces = parse_topology(&[first, second_link, another_pane]).unwrap();
        assert_eq!(workspaces.len(), 1);
        assert_eq!(workspaces[0].tabs.len(), 1);
        let tab = &workspaces[0].tabs[0];
        assert_eq!(tab.id, "@4");
        assert_eq!(tab.index, 1);
        assert_eq!(tab.title, "first");
        assert_eq!(tab.layout, "layout-first");
        assert!(tab.active);
        assert_eq!(
            tab.panes
                .iter()
                .map(|pane| pane.id.as_str())
                .collect::<Vec<_>>(),
            ["%1", "%3"]
        );
        assert_eq!(tab.linked_workspace_ids, ["$0"]);
    }

    #[test]
    fn a_current_second_winlink_marks_the_one_tab_active() {
        let first = line([
            "$0", "dev", "1", "1", "@0", "0", "shell", "0", "layout", "%0", "0", "", "title", "1",
            "80", "24", "0", "0", "/repo", "zsh", "0",
        ]);
        let second = line([
            "$0", "dev", "1", "1", "@0", "7", "shell", "1", "layout", "%0", "0", "", "title", "1",
            "80", "24", "0", "0", "/repo", "zsh", "0",
        ]);
        let workspaces = parse_topology(&[first, second]).unwrap();
        assert_eq!(workspaces.len(), 1);
        assert_eq!(workspaces[0].tabs.len(), 1);
        let tab = &workspaces[0].tabs[0];
        assert_eq!(tab.index, 0);
        assert_eq!(tab.title, "shell");
        assert!(tab.active);
        assert_eq!(tab.panes.len(), 1);
        assert_eq!(tab.panes[0].id, "%0");
    }

    #[test]
    fn metadata_is_cleaned_and_cut_within_its_bounds_without_splitting_a_character() {
        let title = "T".repeat(300);
        let command = "C".repeat(1_200);
        let workspaces = parse_topology(&[line([
            "$0",
            &title,
            "1",
            "1",
            "@0",
            "0",
            &title,
            "1",
            "lay\u{7}out",
            "%0",
            "0",
            &title,
            "fallback",
            "1",
            "80",
            "24",
            "0",
            "0",
            "relative/path",
            &command,
            "0",
        ])])
        .unwrap();
        let tab = &workspaces[0].tabs[0];
        let pane = &tab.panes[0];
        assert_eq!(workspaces[0].title, "T".repeat(256));
        assert_eq!(tab.title, "T".repeat(256));
        assert_eq!(tab.layout, "lay out");
        assert_eq!(pane.title, "T".repeat(256));
        assert_eq!(pane.command.as_deref(), Some("C".repeat(1_024).as_str()));
        assert_eq!(pane.cwd, None);

        let wide = "\u{800}".repeat(86);
        let cut = parse_topology(&[line([
            "$0", &wide, "1", "1", "@0", "0", "t", "1", "layout", "%0", "0", "", "n", "1", "80",
            "24", "0", "0", "/repo", "zsh", "0",
        ])])
        .unwrap();
        assert_eq!(cut[0].title, "\u{800}".repeat(85));
    }

    #[test]
    fn empty_optional_metadata_is_omitted() {
        let workspaces = parse_topology(&[record(&[
            "$0", "dev", "0", "1", "@0", "0", "t", "1", "layout", "0", "0", "%0", "0", "", "n",
            "1", "80", "24", "0", "0", "", "", "77", "", "", "1",
        ])])
        .unwrap();
        let pane = &workspaces[0].tabs[0].panes[0];
        assert_eq!(
            (&pane.cwd, &pane.command, &pane.tty, &pane.start_command),
            (&None, &None, &None, &None)
        );
        assert_eq!(pane.pid, Some(77));
        assert!(pane.dead);
    }

    #[test]
    fn records_that_break_the_hierarchy_or_the_envelope_are_refused() {
        let good = [
            "$0", "dev", "1", "300", "@0", "0", "node", "1", "layout-a", "%0", "0", "", "shell",
            "1", "80", "24", "0", "0", "/repo", "zsh", "0",
        ];
        let with = |index: usize, value: &'static str| {
            let mut fields = good;
            fields[index] = value;
            line(fields)
        };
        let renamed_tab = {
            let mut fields = good;
            fields[6] = "renamed";
            fields[9] = "%1";
            line(fields)
        };
        let retitled_workspace = {
            let mut fields = good;
            fields[1] = "other";
            fields[9] = "%1";
            line(fields)
        };
        for (lines, message) in [
            (
                vec![line(good), renamed_tab],
                "tmux returned inconsistent tab metadata",
            ),
            (
                vec![line(good), line(good)],
                "tmux returned inconsistent tab metadata",
            ),
            (
                vec![line(good), retitled_workspace],
                "tmux returned inconsistent workspace metadata",
            ),
            (
                vec![with(14, "1001")],
                "tmux returned an invalid pane columns",
            ),
            (vec![with(15, "0")], "tmux returned an invalid pane rows"),
            (vec![with(13, "2")], "tmux returned an invalid pane active"),
            (
                vec![b"STDIO_V2|$0".to_vec()],
                "tmux returned an invalid default-server pane record",
            ),
            (
                vec![String::from_utf8(line(good))
                    .unwrap()
                    .replace("STDIO_V2", "STDIO_V1")
                    .into_bytes()],
                "tmux returned an invalid default-server pane record",
            ),
        ] {
            assert_eq!(parse_topology(&lines).unwrap_err().message, message);
        }
        for (index, value, code) in [
            (0, "dev", "workspace_invalid"),
            (4, "@01", "tab_invalid"),
            (9, "%x", "pane_invalid"),
        ] {
            assert_eq!(
                parse_topology(&[with(index, value)]).unwrap_err().code,
                code
            );
        }
    }
}
