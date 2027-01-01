//! The device sheet a row's More… opens on the Computers page, drawn inside the home window
//! over the shared modal sheet ([`crate::sheet`]): what it offers for the row and what each
//! press comes to, decided here in plain Rust. The window (`home::device_sheet`) draws it, asks
//! the host for its apps and saves a name off the main thread, and reads the row from the
//! directory again at every press.
//!
//! What the sheet offers is the macOS row menu's, in its order (`deviceMenu` in
//! `apps/macos/Sources/RDXApp/Home/HomeView.swift`), and its addresses are the set the Mac's
//! Addresses popover lists. Update Its RDX… and Reset Quality Settings… are asked twice, as This
//! PC's acts are (`rdx_app_chrome::hub::host_arm`): the hub gives their blocks for the row
//! (`Hub::device_blocks`) and the shared renderer ([`crate::blocks`]) draws them in the Actions
//! view, with its armed block and its focus rules. The app browser and the rename are
//! `rdx_app_chrome::device_sheet`'s, which the Windows app draws too.

use rdx_app_chrome::addresses::{AddressKind, kind_of};
use rdx_app_chrome::device_sheet::{AppsSheet, RenameSheet, can_list_apps, can_rename, row_acts};
use rdx_app_chrome::hub::{Act, Block, HostArm};
use rdx_viewer_core::facade::{DeviceRow, HostAppList};
use rdx_words::{app, app_shell};

/// Whether this platform's interface streams one application's window. Only a Mac and a
/// Windows PC do: on Linux `rdx stream` and the bridge's join of one application refuse
/// (`app_stream_unavailable`), so a Linux sheet offers no Apps….
pub const STREAMS_ONE_APP: bool = cfg!(any(target_os = "macos", target_os = "windows"));

/// One action of the sheet's first view.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// The host's apps, to stream one.
    Apps,
    /// A name given to the machine on this computer.
    Rename,
    /// Clears that name.
    ResetName,
    /// The hub's `rdx update <machine> --check`, by the name a click joins.
    CheckVersion(Act),
    /// Update Its RDX… and Reset Quality Settings…, asked twice: the hub's blocks for the row
    /// (`Hub::device_blocks`), drawn by the shared renderer, not buttons of the sheet's own.
    AskedTwice,
    /// The row's addresses, to read and copy.
    Addresses,
}

impl Action {
    /// The button's label; None for the acts the hub's renderer draws.
    pub fn label(&self) -> Option<&'static str> {
        Some(match self {
            Self::Apps => app_shell::APPS_BUTTON,
            Self::Rename => app_shell::RENAME_DEVICE,
            Self::ResetName => app_shell::RESET_NAME,
            Self::CheckVersion(_) => app_shell::CHECK_THAT_COMPUTER,
            Self::Addresses => app::ADDRESSES,
            Self::AskedTwice => return None,
        })
    }
}

/// Whether a press of `act` in the sheet's asked-twice acts closes the sheet: the second press,
/// which sends the act (its answer is said on the told line). A first press and Cancel keep it.
pub fn closes_sheet(act: &Act) -> bool {
    matches!(
        act,
        Act::ConfirmHost(HostArm::UpdateDevice(_) | HostArm::ResetDeviceQuality(_))
    )
}

/// What the window knows beside the row that changes what the sheet offers.
#[derive(Clone, Copy, Debug)]
pub struct Offers {
    /// [`STREAMS_ONE_APP`], given so the rule can be read on every platform.
    pub streams_one_app: bool,
    /// The window found a settings folder to keep given names in.
    pub has_names: bool,
    /// The row's machine has a name given on this computer.
    pub has_given_name: bool,
}

/// What the sheet offers for `row`, in the Mac's menu order. A row offered nothing gets no
/// More….
pub fn actions(row: &DeviceRow, offers: Offers) -> Vec<Action> {
    let mut actions = Vec::new();
    if offers.streams_one_app && can_list_apps(row) {
        actions.push(Action::Apps);
    }
    if offers.has_names && can_rename(row) {
        actions.push(Action::Rename);
        if offers.has_given_name {
            actions.push(Action::ResetName);
        }
    }
    let acts: Vec<Act> = row_acts(row).into_iter().map(|(_, act)| act).collect();
    let check = acts.iter().find(|act| matches!(act, Act::CheckHost(_)));
    actions.extend(check.cloned().map(Action::CheckVersion));
    // After Check Its RDX Version, as the Mac's menu has them. The sheet never sends the
    // one-press `Act::UpdateHost` or `Act::ResetQuality`: the hub's blocks carry their first
    // presses (`Act::ArmHost`).
    if acts
        .iter()
        .any(|act| matches!(act, Act::UpdateHost(_) | Act::ResetQuality(_)))
    {
        actions.push(Action::AskedTwice);
    }
    if !row.addresses.is_empty() {
        actions.push(Action::Addresses);
    }
    actions
}

pub fn has_actions(row: &DeviceRow, offers: Offers) -> bool {
    can_list_apps(row) || (offers.has_names && can_rename(row)) || !row.addresses.is_empty()
}

/// Whether the plan locks streaming one app, by the hub's `unlocks`: only a plan that says so
/// does. One not read yet counts as unlocked, as on Windows, and the bridge's join refuses a
/// locked one anyway.
pub fn is_apps_locked(unlocks: Option<bool>) -> bool {
    unlocks == Some(false)
}

/// The Addresses view's lines: every address the row has, in its order, each with its kind.
pub fn address_lines(row: &DeviceRow) -> Vec<(AddressKind, String)> {
    row.addresses
        .iter()
        .map(|address| (kind_of(address), address.clone()))
        .collect()
}

/// What Done (or Return in the name field) comes to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RenameDone {
    /// The field is empty: Done waits.
    Waits,
    /// The name shown stays as it is: the sheet closes and nothing is written.
    Unchanged,
    /// The name to save, or None to clear the one given.
    Save(Option<String>),
}

/// Done for what the field holds (`typed`), for `row` whose machine has the name `given` here.
/// The machine's own name typed is no name given.
pub fn rename_done(typed: &str, row: &DeviceRow, given: Option<&str>) -> RenameDone {
    let Some(name) = RenameSheet::name_for(typed) else {
        return RenameDone::Waits;
    };
    if Some(name.as_str()) == given {
        return RenameDone::Unchanged;
    }
    if name == row.name {
        return match given {
            Some(_) => RenameDone::Save(None),
            None => RenameDone::Unchanged,
        };
    }
    RenameDone::Save(Some(name))
}

/// What a wake of the directory comes to while the sheet is open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Follow {
    /// Nothing changes.
    Stays,
    /// The arm of the row's acts that stands is cancelled: the row as the directory has it now
    /// no longer draws it, so it never comes back with its second press live.
    Disarms,
    /// The row went: the sheet closes (cancelling an arm that stands) and says so.
    Closes,
}

/// What a wake comes to, by the hub's blocks for the sheet's row as the directory has it now
/// (`row_blocks`, None where the row went) and whether an arm of a row's acts stands in the hub.
/// Leaving the Actions view cancels its arm, so one that stands is drawn there or nowhere.
pub fn follows(row_blocks: Option<&[Block]>, is_arm_standing: bool) -> Follow {
    let Some(blocks) = row_blocks else {
        return Follow::Closes;
    };
    let is_drawn = blocks.iter().any(|block| matches!(block, Block::Armed(_)));
    if is_arm_standing && !is_drawn {
        Follow::Disarms
    } else {
        Follow::Stays
    }
}

/// The sheet's views: the actions it opens on, and the three an action opens.
#[derive(Clone, Debug)]
pub enum View {
    Actions,
    Apps(AppsSheet),
    Rename(RenameSheet),
    Addresses {
        /// Which address row was most recently copied, if any.
        copied_index: Option<usize>,
    },
}

/// The sheet while it is open: the row it was opened for (read again at every press), and
/// which view it shows.
#[derive(Clone, Debug)]
pub struct Opened {
    pub row: DeviceRow,
    pub view: View,
    /// This view's number: what the host or a name save answers for an earlier one is dropped.
    pub generation: u64,
}

/// What came of a Rename view's name save once its background thread answered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NameSaved {
    /// The save succeeded for the open Rename view and closed the sheet.
    Closed,
    /// The save failed for the open Rename view; the failure is shown inside the view.
    FailedInView,
    /// The Rename view is no longer open (for example, the row disappeared while saving).
    /// Any failure sentence is carried back so the window can tell it instead of dropping it.
    Deferred(Option<String>),
}

/// The device sheet, open or closed.
#[derive(Debug, Default)]
pub struct DeviceSheet {
    opened: Option<Opened>,
    generation: u64,
}

impl DeviceSheet {
    pub fn opened(&self) -> Option<&Opened> {
        self.opened.as_ref()
    }

    pub fn opened_mut(&mut self) -> Option<&mut Opened> {
        self.opened.as_mut()
    }

    pub fn is_open(&self) -> bool {
        self.opened.is_some()
    }

    /// Whether the Rename view currently has a name save in flight: Escape/cancel must not
    /// dismiss the sheet while it is saving.
    pub fn is_saving_rename(&self) -> bool {
        matches!(
            self.opened.as_ref().map(|opened| &opened.view),
            Some(View::Rename(rename)) if rename.is_saving
        )
    }

    /// Opens the sheet for `row` on its actions.
    pub fn open(&mut self, row: DeviceRow) {
        self.generation += 1;
        self.opened = Some(Opened {
            row,
            view: View::Actions,
            generation: self.generation,
        });
    }

    /// Shows `view` for the row the sheet is open for, as of the directory now (`row`). Its
    /// number, which the answers it waits for carry; None where the sheet is closed.
    pub fn show(&mut self, row: DeviceRow, view: View) -> Option<u64> {
        let opened = self.opened.as_mut()?;
        self.generation += 1;
        *opened = Opened {
            row,
            view,
            generation: self.generation,
        };
        Some(self.generation)
    }

    /// Closes the sheet: the row it was open for, whose More… takes the keyboard back.
    pub fn close(&mut self) -> Option<DeviceRow> {
        self.opened.take().map(|opened| opened.row)
    }

    /// The host's apps, for the view numbered `generation`: taken only by the Apps view of that
    /// number that has none yet. True when taken.
    pub fn listed(&mut self, generation: u64, list: HostAppList) -> bool {
        let Some(Opened {
            view: View::Apps(apps),
            generation: shown,
            ..
        }) = self.opened.as_mut()
        else {
            return false;
        };
        if *shown != generation || apps.list.is_some() {
            return false;
        }
        apps.list = Some(list);
        true
    }

    /// A name save of the Rename view numbered `generation` ended, with why it failed. A save
    /// that went through closes the sheet; a failure keeps the view with its sentence; and an
    /// answer for a view that closed meanwhile returns `Deferred` with any failure so the window
    /// can surface it instead of silently swallowing it.
    pub fn name_saved(&mut self, generation: u64, failure: Option<String>) -> NameSaved {
        let Some(Opened {
            view: View::Rename(rename),
            generation: shown,
            ..
        }) = self.opened.as_mut()
        else {
            return NameSaved::Deferred(failure);
        };
        if *shown != generation {
            return NameSaved::Deferred(failure);
        }
        rename.is_saving = false;
        if failure.is_some() {
            rename.failure = failure;
            return NameSaved::FailedInView;
        }
        self.opened = None;
        NameSaved::Closed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdx_app_chrome::addresses::AddressKind;
    use rdx_app_chrome::hub::{Hub, Page};
    use rdx_viewer_core::facade::{DeviceGlyph, DeviceGroup, DeviceStatus, HostAppEntry, Target};

    fn tailscale(addresses: &[&str]) -> DeviceRow {
        DeviceRow {
            id: "tailscale:node-a".to_owned(),
            name: "studio".to_owned(),
            group: DeviceGroup::Tailscale,
            glyph: DeviceGlyph::Mac,
            status: DeviceStatus::Available,
            status_label: "Available".to_owned(),
            route: None,
            note: None,
            refusal: None,
            addresses: addresses.iter().map(|text| (*text).to_owned()).collect(),
            target: Some(Target::Tailscale {
                device: "studio".to_owned(),
            }),
            can_pair: false,
        }
    }

    fn lan(addresses: &[&str]) -> DeviceRow {
        DeviceRow {
            id: "lan:0a1b".to_owned(),
            group: DeviceGroup::Local,
            target: Some(Target::Lan {
                address: "192.0.2.7".to_owned(),
                pairing: Some("0a1b".to_owned()),
            }),
            ..tailscale(addresses)
        }
    }

    const ALL: Offers = Offers {
        streams_one_app: true,
        has_names: true,
        has_given_name: false,
    };

    /// What a row's More… offers: a Tailscale machine its apps (where this platform streams
    /// one), a name (with Reset Name while one is given, and none where no names are kept),
    /// its RDX version, then its update and quality reset asked twice, and its addresses where
    /// it has any; a saved LAN pairing only its addresses, and a row with neither nothing, so
    /// it gets no More….
    #[test]
    fn a_rows_more_offers_what_its_machine_can_do_in_the_macs_order() {
        let check = Action::CheckVersion(Act::CheckHost("studio".to_owned()));
        let addressed = tailscale(&["192.0.2.7"]);
        let given = Offers {
            has_given_name: true,
            ..ALL
        };
        let no_names = Offers {
            has_names: false,
            has_given_name: false,
            ..ALL
        };
        let on_linux = Offers {
            streams_one_app: false,
            ..ALL
        };
        let cases = [
            (
                &addressed,
                ALL,
                vec![
                    Action::Apps,
                    Action::Rename,
                    check.clone(),
                    Action::AskedTwice,
                    Action::Addresses,
                ],
            ),
            (
                &addressed,
                given,
                vec![
                    Action::Apps,
                    Action::Rename,
                    Action::ResetName,
                    check.clone(),
                    Action::AskedTwice,
                    Action::Addresses,
                ],
            ),
            (
                &addressed,
                no_names,
                vec![
                    Action::Apps,
                    check.clone(),
                    Action::AskedTwice,
                    Action::Addresses,
                ],
            ),
            (
                &addressed,
                on_linux,
                vec![
                    Action::Rename,
                    check.clone(),
                    Action::AskedTwice,
                    Action::Addresses,
                ],
            ),
            (
                &tailscale(&[]),
                ALL,
                vec![
                    Action::Apps,
                    Action::Rename,
                    check.clone(),
                    Action::AskedTwice,
                ],
            ),
            (&lan(&["192.0.2.7"]), given, vec![Action::Addresses]),
            (&lan(&[]), ALL, Vec::new()),
        ];
        for (index, (row, offers, expected)) in cases.into_iter().enumerate() {
            assert_eq!(actions(row, offers), expected, "case {index}");
            assert_eq!(
                has_actions(row, offers),
                !expected.is_empty(),
                "has_actions case {index}"
            );
        }
        let offline_tailscale = DeviceRow {
            target: None,
            ..tailscale(&[])
        };
        assert!(has_actions(&offline_tailscale, ALL));
        assert_eq!(
            has_actions(&offline_tailscale, ALL),
            !actions(&offline_tailscale, ALL).is_empty()
        );
        assert!(!has_actions(&offline_tailscale, no_names));
        assert_eq!(
            has_actions(&offline_tailscale, no_names),
            !actions(&offline_tailscale, no_names).is_empty()
        );
    }

    /// Only the second press of an asked-twice act closes the sheet: its first press and its
    /// Cancel leave the sheet open, with the keyboard in it.
    #[test]
    fn only_a_second_press_closes_the_sheet() {
        let update = HostArm::UpdateDevice("studio".to_owned());
        let reset = HostArm::ResetDeviceQuality("studio".to_owned());
        for target in [update, reset] {
            assert!(
                closes_sheet(&Act::ConfirmHost(target.clone())),
                "{target:?}"
            );
            assert!(!closes_sheet(&Act::ArmHost(target.clone())), "{target:?}");
        }
        assert!(!closes_sheet(&Act::CancelHostArm));
    }

    /// Only a plan that says app streaming is locked locks Apps…: one not read yet does not.
    #[test]
    fn only_a_plan_that_locks_app_streaming_sends_apps_to_the_account() {
        assert!(is_apps_locked(Some(false)));
        assert!(!is_apps_locked(Some(true)));
        assert!(!is_apps_locked(None));
    }

    /// The Addresses view lists exactly the row's addresses, address for address, in the row's
    /// order and with any repeated, each named by its kind (a binding condition of Design: the
    /// set the Mac's popover listed).
    #[test]
    fn the_addresses_view_lists_every_address_of_the_row_in_its_order() {
        let row = tailscale(&[
            "198.51.100.4",
            "192.0.2.7",
            "2001:db8::1",
            "192.0.2.7",
            "studio.example",
        ]);
        let lines = address_lines(&row);
        let listed: Vec<&str> = lines.iter().map(|(_, address)| address.as_str()).collect();
        assert_eq!(listed, row.addresses);
        let kinds: Vec<AddressKind> = lines.iter().map(|(kind, _)| *kind).collect();
        assert_eq!(
            kinds,
            [
                AddressKind::OtherV4,
                AddressKind::OtherV4,
                AddressKind::OtherV6,
                AddressKind::OtherV4,
                AddressKind::Text,
            ]
        );
        assert!(address_lines(&tailscale(&[])).is_empty());
    }

    /// Done saves what the field holds; an empty field waits; the name already shown changes
    /// nothing; the machine's own name typed clears a name given and gives none where none
    /// was.
    #[test]
    fn done_saves_a_new_name_and_takes_the_machines_own_as_no_name() {
        let row = tailscale(&[]);
        assert_eq!(rename_done("  ", &row, None), RenameDone::Waits);
        assert_eq!(rename_done("  ", &row, Some("Desk")), RenameDone::Waits);
        assert_eq!(
            rename_done(" Desk ", &row, None),
            RenameDone::Save(Some("Desk".to_owned()))
        );
        assert_eq!(
            rename_done("Office", &row, Some("Desk")),
            RenameDone::Save(Some("Office".to_owned()))
        );
        assert_eq!(
            rename_done("Desk", &row, Some("Desk")),
            RenameDone::Unchanged
        );
        assert_eq!(rename_done("studio", &row, None), RenameDone::Unchanged);
        assert_eq!(
            rename_done("studio", &row, Some("Desk")),
            RenameDone::Save(None)
        );
    }

    fn apps() -> HostAppList {
        HostAppList {
            apps: vec![HostAppEntry {
                id: "com.example.Notes".to_owned(),
                name: "Notes".to_owned(),
                is_running: true,
            }],
            has_more: false,
            sentence: None,
        }
    }

    fn shown_list(sheet: &DeviceSheet) -> Option<HostAppList> {
        match &sheet.opened()?.view {
            View::Apps(apps) => apps.list.clone(),
            _ => None,
        }
    }

    /// The host's apps reach only the Apps view that asked for them: an answer for a sheet that
    /// was closed, or opened again since, is dropped, and so is a second answer.
    #[test]
    fn an_apps_answer_reaches_only_the_view_that_asked() {
        let row = tailscale(&[]);
        let mut sheet = DeviceSheet::default();
        assert_eq!(sheet.show(row.clone(), View::Actions), None, "closed");
        sheet.open(row.clone());
        let first = sheet.show(row.clone(), View::Apps(AppsSheet::new(row.clone())));
        let first = first.expect("open");
        assert_eq!(sheet.close().map(|row| row.id), Some(row.id.clone()));
        assert!(!sheet.listed(first, apps()), "closed since");
        sheet.open(row.clone());
        let second = sheet.show(row.clone(), View::Apps(AppsSheet::new(row.clone())));
        let second = second.expect("open");
        assert!(!sheet.listed(first, apps()), "opened again since");
        assert_eq!(shown_list(&sheet), None);
        assert!(sheet.listed(second, apps()));
        assert_eq!(shown_list(&sheet), Some(apps()));
        let mut other = apps();
        other.has_more = true;
        assert!(!sheet.listed(second, other));
        assert_eq!(shown_list(&sheet), Some(apps()));
    }

    /// A name that was not saved keeps the Rename view with the sentence and lets its buttons
    /// go again; one that was closes the sheet; a save of a view since gone changes nothing.
    #[test]
    fn a_name_save_closes_the_sheet_or_says_why_it_failed() {
        let row = tailscale(&[]);
        let mut sheet = DeviceSheet::default();
        sheet.open(row.clone());
        let mut rename = RenameSheet::new(row.clone(), false);
        rename.is_saving = true;
        let renaming = sheet.show(row.clone(), View::Rename(rename.clone()));
        let renaming = renaming.expect("open");
        assert!(sheet.is_saving_rename());
        assert_eq!(
            sheet.name_saved(renaming, Some("Not saved.".to_owned())),
            NameSaved::FailedInView
        );
        assert!(!sheet.is_saving_rename());
        let Some(View::Rename(failed)) = sheet.opened().map(|opened| &opened.view) else {
            panic!("the Rename view stays");
        };
        assert_eq!(failed.failure.as_deref(), Some("Not saved."));
        assert!(!failed.is_saving);
        assert_eq!(
            sheet.name_saved(renaming + 1, Some("Late error.".to_owned())),
            NameSaved::Deferred(Some("Late error.".to_owned())),
            "another view's failure is deferred instead of dropped"
        );
        assert!(sheet.is_open());
        assert_eq!(sheet.name_saved(renaming, None), NameSaved::Closed);
        assert!(!sheet.is_open());
        assert_eq!(
            sheet.name_saved(renaming, Some("Closed error.".to_owned())),
            NameSaved::Deferred(Some("Closed error.".to_owned())),
            "closed"
        );
    }

    /// A wake with the sheet open, against the hub the interface makes: a row that went closes
    /// the sheet; an arm of the row's acts that stands but that the row as the directory has it
    /// now no longer draws (its machine has nothing to join any more, or another machine took
    /// the row) is cancelled; one still drawn stays, and so does a sheet with no arm standing.
    #[test]
    fn a_wake_closes_the_sheet_of_a_row_that_went_and_cancels_an_arm_it_no_longer_draws() {
        let mut hub = Hub::with_settings_hosting()
            .with_guest_arming()
            .with_host_arming()
            .with_reset_all_arming();
        hub.opened(Page::Devices);
        hub.set_clock(0);
        let row = tailscale(&[]);
        let offline = DeviceRow {
            target: None,
            ..row.clone()
        };
        let moved = DeviceRow {
            target: Some(Target::Tailscale {
                device: "other".to_owned(),
            }),
            ..row.clone()
        };
        let wake = |hub: &Hub, row: Option<&DeviceRow>| {
            let blocks = row.map(|row| hub.device_blocks(row, "studio"));
            follows(blocks.as_deref(), hub.is_device_arm_standing())
        };
        assert_eq!(wake(&hub, Some(&row)), Follow::Stays, "nothing armed");
        assert_eq!(wake(&hub, Some(&offline)), Follow::Stays, "nothing armed");
        assert_eq!(wake(&hub, None), Follow::Closes, "nothing armed");

        let update = Act::ArmHost(HostArm::UpdateDevice("studio".to_owned()));
        assert!(hub.act(Page::Devices, update, "", "").is_empty());
        assert_eq!(wake(&hub, Some(&row)), Follow::Stays);
        assert_eq!(wake(&hub, Some(&offline)), Follow::Disarms);
        assert_eq!(wake(&hub, Some(&moved)), Follow::Disarms);
        assert_eq!(wake(&hub, None), Follow::Closes);
    }
}
