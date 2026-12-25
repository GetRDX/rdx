//! The two sheets a Tailscale row of the Devices page opens, as the macOS app has them
//! (`docs/native-viewer.md`, "The app browser" and "Renaming a machine"): the host's apps with
//! a search field, to stream one, and a name given to the machine on this computer only.
//! Plain Rust: what the sheet shows and what a key or a button comes to. The host is asked
//! and the name saved off the window's thread, by the window.

use rdx_viewer_core::facade::{is_app_identifier, DeviceRow, HostAppEntry, HostAppList, Target};
use rdx_words::app_shell as words;

use crate::hub::Act;

/// How many apps the sheet lists at once inside its scroll view; a search finds the rest.
pub const SHOWN_APPS: usize = 24;

#[derive(Clone, Debug)]
pub enum DeviceSheet {
    Apps(AppsSheet),
    Rename(RenameSheet),
}

/// Whether a row's host can be asked for its apps: a Tailscale host that can be joined. A
/// host over the local network is not asked.
pub fn can_list_apps(row: &DeviceRow) -> bool {
    matches!(row.target, Some(Target::Tailscale { .. }))
}

/// What a row's More menu offers, as the macOS app's row menu has it: for a Tailscale
/// machine, which build its rdx runs, an update of it and the quality settings remembered for
/// it. Give it the row as the directory has it: the reset names the machine by its own name,
/// which `rdx quality` knows, never one given on this computer. A LAN row carries its
/// pairing's store handle, which `rdx update` and `rdx quality` do not take: a paired host
/// offers these on This PC, by its pairing id (several pairings can share an address).
pub fn row_acts(row: &DeviceRow) -> Vec<(&'static str, Act)> {
    let Some(Target::Tailscale { device }) = &row.target else {
        return Vec::new();
    };
    vec![
        (words::CHECK_THAT_COMPUTER, Act::CheckHost(device.clone())),
        (words::UPDATE_THAT_COMPUTER, Act::UpdateHost(device.clone())),
        (words::RESET_QUALITY, Act::ResetQuality(row.name.clone())),
    ]
}

/// Whether a row can be given a name here: a Tailscale machine. A saved LAN pairing is named
/// on This PC, in the pairing's own name.
pub fn can_rename(row: &DeviceRow) -> bool {
    row.id.starts_with("tailscale:")
}

#[derive(Clone, Debug)]
pub struct AppsSheet {
    pub row: DeviceRow,
    /// What the host answered; None while it is asked.
    pub list: Option<HostAppList>,
    /// The search field's text.
    pub query: String,
    /// The app chosen in the list, by its identifier.
    pub chosen: Option<String>,
}

/// One line of the sheet's list: a heading over running or installed apps, or an app.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AppLine {
    Heading(&'static str),
    App(HostAppEntry),
}

impl AppsSheet {
    pub fn new(row: DeviceRow) -> AppsSheet {
        AppsSheet {
            row,
            list: None,
            query: String::new(),
            chosen: None,
        }
    }

    /// The apps the search matches, by name or identifier, in the host's order (running ones
    /// first).
    pub fn matching(&self) -> Vec<&HostAppEntry> {
        let query = self.query.trim().to_lowercase();
        self.list
            .iter()
            .flat_map(|list| list.apps.iter())
            .filter(|app| {
                query.is_empty()
                    || app.name.to_lowercase().contains(&query)
                    || app.id.to_lowercase().contains(&query)
            })
            .collect()
    }

    /// The lines the list shows, at most [`SHOWN_APPS`] apps, under Running and Installed.
    pub fn lines(&self) -> Vec<AppLine> {
        let mut lines = Vec::new();
        let mut last = None;
        for app in self.matching().into_iter().take(SHOWN_APPS) {
            if last != Some(app.is_running) {
                lines.push(AppLine::Heading(if app.is_running {
                    words::APPS_RUNNING
                } else {
                    words::APPS_INSTALLED
                }));
                last = Some(app.is_running);
            }
            lines.push(AppLine::App(app.clone()));
        }
        lines
    }

    /// What the sheet says under its list: that the host is asked, why there are none, that
    /// the search matches none, or that the host has more than it listed.
    pub fn sentence(&self, no_match: &str, more: &str) -> Option<String> {
        let Some(list) = &self.list else {
            return Some(words::APPS_ASKING.to_owned());
        };
        if let Some(sentence) = &list.sentence {
            return Some(sentence.clone());
        }
        let total = self.matching().len();
        if total == 0 && self.typed_identifier().is_none() {
            return Some(no_match.to_owned());
        }
        if total > SHOWN_APPS {
            return Some(rdx_words::interface::apps_truncated(SHOWN_APPS, total));
        }
        list.has_more.then(|| more.to_owned())
    }

    /// An identifier typed into the search field that the list lacks: a host that has more
    /// than it lists opens it too.
    pub fn typed_identifier(&self) -> Option<String> {
        let typed = self.query.trim();
        let listed = self
            .list
            .as_ref()
            .is_some_and(|list| list.apps.iter().any(|app| app.id == typed));
        (!listed && is_app_identifier(typed.to_owned())).then(|| typed.to_owned())
    }

    /// What Stream opens: the app chosen while the search still shows it, else an identifier
    /// typed. Return takes the first app shown too.
    pub fn to_stream(&self, is_return: bool) -> Option<String> {
        let matching = self.matching();
        let chosen = self
            .chosen
            .as_ref()
            .filter(|id| matching.iter().any(|app| &app.id == *id))
            .cloned();
        chosen
            .or_else(|| {
                is_return
                    .then(|| matching.first().map(|app| app.id.clone()))
                    .flatten()
            })
            .or_else(|| self.typed_identifier())
    }
}

#[derive(Clone, Debug)]
pub struct RenameSheet {
    pub row: DeviceRow,
    /// Whether the machine has a name given here, which Reset Name clears.
    pub has_given_name: bool,
    /// Why the last name was not saved.
    pub failure: Option<String>,
    /// A name is being saved: the buttons wait.
    pub is_saving: bool,
}

impl RenameSheet {
    pub fn new(row: DeviceRow, has_given_name: bool) -> RenameSheet {
        RenameSheet {
            row,
            has_given_name,
            failure: None,
            is_saving: false,
        }
    }

    /// The name to save for what the field holds: an empty field clears the name given.
    pub fn name_for(text: &str) -> Option<String> {
        let name = text.trim();
        (!name.is_empty()).then(|| name.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdx_viewer_core::facade::{DeviceGlyph, DeviceGroup, DeviceStatus};

    fn row() -> DeviceRow {
        DeviceRow {
            id: "tailscale:node-a".to_owned(),
            name: "studio".to_owned(),
            group: DeviceGroup::Tailscale,
            glyph: DeviceGlyph::Unknown,
            status: DeviceStatus::Available,
            status_label: "Available".to_owned(),
            route: None,
            note: None,
            refusal: None,
            addresses: Vec::new(),
            target: Some(Target::Tailscale {
                device: "studio".to_owned(),
            }),
            can_pair: false,
        }
    }

    /// A Tailscale row offers its rdx and its quality by the names a click joins; a LAN row
    /// and a row with nothing to join offer nothing here.
    #[test]
    fn a_rows_more_menu_names_the_machine_as_a_click_joins_it() {
        let tailscale = row();
        assert_eq!(
            row_acts(&tailscale),
            vec![
                (words::CHECK_THAT_COMPUTER, Act::CheckHost("studio".into())),
                (
                    words::UPDATE_THAT_COMPUTER,
                    Act::UpdateHost("studio".into())
                ),
                (words::RESET_QUALITY, Act::ResetQuality("studio".into())),
            ]
        );
        let lan = DeviceRow {
            id: "lan:0a1b".into(),
            target: Some(Target::Lan {
                address: "192.0.2.7".into(),
                pairing: Some("0a1b".into()),
            }),
            ..row()
        };
        assert!(row_acts(&lan).is_empty());
        let nothing = DeviceRow {
            target: None,
            ..row()
        };
        assert!(row_acts(&nothing).is_empty());
    }

    fn app(id: &str, name: &str, is_running: bool) -> HostAppEntry {
        HostAppEntry {
            id: id.to_owned(),
            name: name.to_owned(),
            is_running,
        }
    }

    /// The list keeps the host's order under Running and Installed; the search matches a name
    /// or an identifier; Stream takes the chosen app while it is shown, Return the first
    /// shown, and an identifier the list lacks can be streamed as typed.
    #[test]
    fn the_app_browser_searches_the_hosts_apps_and_streams_the_one_chosen_or_typed() {
        let mut sheet = AppsSheet::new(row());
        assert_eq!(
            sheet.sentence("none", "more").as_deref(),
            Some(words::APPS_ASKING)
        );
        assert_eq!(sheet.to_stream(true), None);
        sheet.list = Some(HostAppList {
            apps: vec![
                app("com.example.Notes", "Notes", true),
                app("com.example.Maps", "Maps", false),
                app("com.example.Mail", "Mail", false),
            ],
            has_more: true,
            sentence: None,
        });
        assert_eq!(
            sheet.lines(),
            [
                AppLine::Heading(words::APPS_RUNNING),
                AppLine::App(app("com.example.Notes", "Notes", true)),
                AppLine::Heading(words::APPS_INSTALLED),
                AppLine::App(app("com.example.Maps", "Maps", false)),
                AppLine::App(app("com.example.Mail", "Mail", false)),
            ]
        );
        assert_eq!(sheet.sentence("none", "more").as_deref(), Some("more"));
        assert_eq!(sheet.to_stream(false), None, "nothing chosen");
        assert_eq!(sheet.to_stream(true).as_deref(), Some("com.example.Notes"));

        sheet.query = "ma".to_owned();
        let names: Vec<_> = sheet.matching().iter().map(|a| a.name.clone()).collect();
        assert_eq!(names, ["Maps", "Mail"]);
        sheet.chosen = Some("com.example.Notes".to_owned());
        assert_eq!(
            sheet.to_stream(true).as_deref(),
            Some("com.example.Maps"),
            "a choice the search hides is not streamed"
        );
        sheet.chosen = Some("com.example.Mail".to_owned());
        assert_eq!(sheet.to_stream(false).as_deref(), Some("com.example.Mail"));

        sheet.query = "com.example.Photos".to_owned();
        sheet.chosen = None;
        assert!(sheet.matching().is_empty());
        assert_eq!(sheet.sentence("none", "more").as_deref(), Some("more"));
        assert_eq!(
            sheet.to_stream(false).as_deref(),
            Some("com.example.Photos")
        );
        sheet.query = "no such app".to_owned();
        assert_eq!(sheet.sentence("none", "more").as_deref(), Some("none"));
        assert_eq!(sheet.to_stream(true), None);

        sheet.list = Some(HostAppList {
            apps: Vec::new(),
            has_more: false,
            sentence: Some("The host lists no apps.".to_owned()),
        });
        assert_eq!(
            sheet.sentence("none", "more").as_deref(),
            Some("The host lists no apps.")
        );
    }

    /// Only a Tailscale host is asked for its apps or given a name here.
    #[test]
    fn only_a_tailscale_row_lists_apps_or_takes_a_name() {
        let tailscale = row();
        assert!(can_list_apps(&tailscale) && can_rename(&tailscale));
        let mut lan = row();
        lan.id = "lan:pairing-1".to_owned();
        lan.group = DeviceGroup::Local;
        lan.target = None;
        assert!(!can_list_apps(&lan) && !can_rename(&lan));
        assert_eq!(
            RenameSheet::name_for("  Studio "),
            Some("Studio".to_owned())
        );
        assert_eq!(RenameSheet::name_for("   "), None);
    }
}
