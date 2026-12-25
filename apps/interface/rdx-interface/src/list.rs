//! The computer list between the directory's passes, as the Linux shell keeps it:
//! `list_load`'s wait, the rows of the last pass, and the rows the search
//! narrows them to. Nothing here waits or reads a clock; every moment is the caller's, in
//! milliseconds on the window's monotonic clock.

use crate::faults::Faults;
use rdx_app_chrome::home::{self, HomeSection};
use rdx_app_chrome::list_load::{Face, ListLoad, ListRetry};
use rdx_viewer_core::facade::{
    DeviceDirectory, DeviceGroup, DeviceRow, GroupNotice, HiddenGroup, ListRead,
    LocalNetworkAccess, LocalNetworkAlert,
};

/// What the directory says at one moment.
pub struct Snapshot {
    pub read: ListRead,
    pub rows: Vec<DeviceRow>,
    /// The rows the search narrows the list to, when there is a search.
    pub matching: Option<Vec<DeviceRow>>,
    pub notices: Vec<GroupNotice>,
    pub hidden: Vec<HiddenGroup>,
    /// What macOS's Local Network answer leaves the person to do, where there is something.
    pub alert: Option<LocalNetworkAlert>,
}

impl Snapshot {
    /// Asks `directory`; each call returns at once (the facade's rule). The search narrows by
    /// the directory's own filter.
    pub fn of(directory: &DeviceDirectory, search: &str) -> Self {
        Self {
            read: directory.list_read(),
            rows: directory.rows(String::new()),
            matching: (!search.is_empty()).then(|| directory.rows(search.to_owned())),
            notices: directory.notices(),
            hidden: directory.hidden_groups(),
            alert: directory.local_network_alert(),
        }
    }

    /// The snapshot as the development faults have it: `list-failed` makes every read a
    /// failure with nothing in it, `list-empty` makes a read that finished find nothing (the
    /// alert is about the search, so it stays), and `local-network` makes the alert macOS's
    /// answer, on the rows the directory gave.
    pub fn with_faults(self, faults: &Faults) -> Self {
        if faults.is_list_failed() {
            return Self::nothing(ListRead::Failed, self.matching.is_some(), None);
        }
        let alert = faults
            .local_network()
            .map(faulted_alert)
            .or_else(|| self.alert.clone());
        if faults.is_list_empty() && self.read == ListRead::Read {
            return Self::nothing(ListRead::Read, self.matching.is_some(), alert);
        }
        Self { alert, ..self }
    }

    fn nothing(read: ListRead, has_search: bool, alert: Option<LocalNetworkAlert>) -> Self {
        Self {
            read,
            rows: Vec::new(),
            matching: has_search.then(Vec::new),
            notices: Vec::new(),
            hidden: Vec::new(),
            alert,
        }
    }
}

/// The alert the core builds for a search macOS does not let through (`rdx-viewer-core`'s
/// directory), made here in its words for the `local-network` fault.
fn faulted_alert(access: LocalNetworkAccess) -> LocalNetworkAlert {
    let message = match access {
        LocalNetworkAccess::Denied => rdx_words::LOCAL_NETWORK_DENIED,
        LocalNetworkAccess::Unanswered => rdx_words::LOCAL_NETWORK_UNANSWERED,
    };
    LocalNetworkAlert {
        access,
        title: rdx_words::LOCAL_NETWORK_ALERT_TITLE.to_owned(),
        message: message.to_owned(),
        action_title: rdx_words::OPEN_LOCAL_NETWORK_SETTINGS.to_owned(),
        settings_url: rdx_words::LOCAL_NETWORK_SETTINGS_URL.to_owned(),
    }
}

/// What the list area draws.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListView {
    /// The wait has not reached the skeleton: keep the place, draw nothing.
    Nothing,
    /// The inverted block saying the list is loading, over the skeleton's bars.
    Loading,
    /// The inverted block saying it is still loading, with Retry.
    StillLoading,
    /// The failure line with Retry.
    Failed,
    /// The directory could not start: a sentence and no Retry.
    Unavailable,
    /// A pass found no computer at all.
    NoComputers,
    /// The search matches none of the computers.
    NoMatches,
    /// The sections; `updating` is the quiet note while a newer pass has not answered.
    Sections { updating: bool },
}

/// What the list area draws for `face`, given the sections the search leaves and the search.
pub fn list_view(face: Face, shown: &[HomeSection], search: &str) -> ListView {
    match face {
        Face::Holding => ListView::Nothing,
        Face::Skeleton => ListView::Loading,
        Face::StillLoading => ListView::StillLoading,
        Face::Failed => ListView::Failed,
        Face::Unavailable => ListView::Unavailable,
        Face::Rows { .. } if home::shows_empty_computers(shown, search) => ListView::NoComputers,
        Face::Rows { .. } if shown.is_empty() => ListView::NoMatches,
        Face::Rows { updating } => ListView::Sections { updating },
    }
}

/// The list's wait and rows.
pub struct List {
    load: ListLoad,
    /// A pass has read the list: until then an empty list is not a list of no computers.
    has_seen_pass: bool,
    matching: Option<Vec<HomeSection>>,
    /// The groups the person hid, as the latest snapshot said, so a hidden group's section
    /// is known by the same word the sections were made from.
    hidden: Vec<HiddenGroup>,
}

impl List {
    /// A directory that started and has shown nothing yet, at `now`.
    pub fn waiting(animations: bool, now: u64) -> Self {
        Self::with(ListLoad::waiting(animations, now))
    }

    /// The directory could not start.
    pub fn unavailable() -> Self {
        Self::with(ListLoad::unavailable())
    }

    fn with(load: ListLoad) -> Self {
        Self {
            load,
            has_seen_pass: false,
            matching: None,
            hidden: Vec::new(),
        }
    }

    pub fn load(&mut self) -> &mut ListLoad {
        &mut self.load
    }

    /// The directory said something changed: a pass answered, or its read failed.
    pub fn read(&mut self, snapshot: Snapshot, now: u64) {
        match snapshot.read {
            ListRead::Failed => self.load.failed(),
            ListRead::Read => self.has_seen_pass = true,
            ListRead::Waiting => {}
        }
        if !self.has_seen_pass {
            return;
        }
        let sections = home::sections(&snapshot.rows, &snapshot.notices, &snapshot.hidden);
        // The pass's rows narrowed by the search, as a search change narrows them.
        self.search(snapshot);
        self.load.arrived(sections, now);
    }

    /// The search changed. Only the rows it narrows the list to are taken from `snapshot`;
    /// no pass answered, so the wait is not told one did.
    pub fn search(&mut self, snapshot: Snapshot) {
        self.hidden = snapshot.hidden.clone();
        self.matching = snapshot
            .matching
            .map(|rows| home::sections(&rows, &snapshot.notices, &snapshot.hidden));
    }

    /// Whether the person hid `group`, as the snapshot the list was last given says.
    pub fn is_hidden(&self, group: DeviceGroup) -> bool {
        !home::is_group_shown(group, &self.hidden)
    }

    /// The sections the list draws: the search's, else the pass's.
    pub fn shown(&self) -> &[HomeSection] {
        self.matching
            .as_deref()
            .unwrap_or_else(|| self.load.sections())
    }

    /// Retry, as the shells do it: rows that are up stay while the list reads again, and a
    /// list with no rows waits again. A directory that never started is the caller's to start
    /// again (`ListRetry::Restart`).
    pub fn retry(&mut self, now: u64) -> ListRetry {
        let plan = self.load.retry_plan();
        match plan {
            ListRetry::Restart => {}
            ListRetry::Keep => self.load.reread(now),
            ListRetry::Cold => self.load.retry(now),
        }
        plan
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdx_app_chrome::hold::HOLD_MS;
    use rdx_app_chrome::list_load::STILL_MS;
    use rdx_viewer_core::facade::{DeviceGlyph, DeviceGroup, DeviceStatus};

    fn row(name: &str) -> DeviceRow {
        DeviceRow {
            id: format!("tailscale:{name}"),
            group: DeviceGroup::Tailscale,
            name: name.to_owned(),
            glyph: DeviceGlyph::Mac,
            status: DeviceStatus::Available,
            status_label: "Available".to_owned(),
            route: None,
            note: None,
            addresses: Vec::new(),
            target: None,
            can_pair: false,
            refusal: None,
        }
    }

    fn section(names: &[&str]) -> Vec<HomeSection> {
        let rows: Vec<DeviceRow> = names.iter().map(|name| row(name)).collect();
        home::sections(&rows, &[], &[])
    }

    #[test]
    fn rows_with_none_shown_say_no_computers_or_no_matches_by_the_search() {
        let rows = Face::Rows { updating: false };
        assert_eq!(list_view(rows, &[], ""), ListView::NoComputers);
        assert_eq!(list_view(rows, &[], "stu"), ListView::NoMatches);
        assert_eq!(
            list_view(rows, &section(&["studio"]), "stu"),
            ListView::Sections { updating: false }
        );
        assert_eq!(
            list_view(Face::Rows { updating: true }, &section(&["studio"]), ""),
            ListView::Sections { updating: true }
        );
    }

    /// Only the rows decide "no computers": a wait, a failure or a directory that never
    /// started says so in its own words, whatever the search.
    #[test]
    fn a_face_without_rows_is_never_an_empty_list() {
        for (face, view) in [
            (Face::Holding, ListView::Nothing),
            (Face::Skeleton, ListView::Loading),
            (Face::StillLoading, ListView::StillLoading),
            (Face::Failed, ListView::Failed),
            (Face::Unavailable, ListView::Unavailable),
        ] {
            assert_eq!(list_view(face, &[], ""), view, "{face:?}");
        }
    }

    fn pass(names: &[&str], search: &str) -> Snapshot {
        let rows: Vec<DeviceRow> = names.iter().map(|name| row(name)).collect();
        let matching = (!search.is_empty()).then(|| {
            rows.iter()
                .filter(|row| row.name.contains(search))
                .cloned()
                .collect()
        });
        Snapshot {
            read: ListRead::Read,
            rows,
            matching,
            notices: Vec::new(),
            hidden: Vec::new(),
            alert: None,
        }
    }

    fn shown_names(list: &List) -> Vec<&str> {
        list.shown()
            .iter()
            .flat_map(|section| section.rows.iter())
            .map(|row| row.name.as_str())
            .collect()
    }

    /// A keystroke in the search is not a pass answering: after a Retry over rows that are
    /// up, the quiet "Updating" note and the wait for the long sentence stay while the search
    /// narrows the rows.
    #[test]
    fn a_search_keeps_a_retry_waiting_for_its_pass() {
        let mut list = List::waiting(true, 0);
        list.read(pass(&["studio", "laptop"], ""), 0);
        assert_eq!(list.retry(1_000), ListRetry::Keep);
        list.search(pass(&["studio", "laptop"], "stu"));
        assert_eq!(list.load().face(2_000), Face::Rows { updating: true });
        assert_eq!(list.load().wake_in(2_000), Some(STILL_MS - 1_000));
        assert_eq!(shown_names(&list), ["studio"]);
    }

    /// A pass that answered while the skeleton was up stays behind it for the whole hold;
    /// typing in the search meanwhile does not bring the rows forward early.
    #[test]
    fn a_search_does_not_cut_the_skeleton_hold_short() {
        let mut list = List::waiting(true, 0);
        assert_eq!(list.load().face(HOLD_MS), Face::Skeleton);
        list.read(pass(&["studio"], ""), HOLD_MS + 10);
        list.search(pass(&["studio"], "stu"));
        assert_eq!(list.load().face(HOLD_MS + 20), Face::Skeleton);
        assert_eq!(
            list.load().face(2 * HOLD_MS),
            Face::Rows { updating: false }
        );
    }

    /// A hidden group is known as the latest snapshot said it, whether a pass or a search
    /// brought that snapshot: the sections draw a Show button for it by this.
    #[test]
    fn a_group_is_hidden_as_the_latest_snapshot_says() {
        let mut list = List::waiting(true, 0);
        let mut hiding = pass(&["studio"], "");
        hiding.hidden = vec![HiddenGroup {
            group: DeviceGroup::Offline,
            count: 2,
            sentence: "2 devices hidden".to_owned(),
        }];
        list.read(hiding, 0);
        assert!(list.is_hidden(DeviceGroup::Offline));
        assert!(!list.is_hidden(DeviceGroup::Tailscale));
        list.search(pass(&["studio"], "stu"));
        assert!(!list.is_hidden(DeviceGroup::Offline));
    }

    #[cfg(feature = "development")]
    fn snapshot(read: ListRead) -> Snapshot {
        Snapshot {
            read,
            rows: vec![row("studio")],
            matching: Some(vec![row("studio")]),
            notices: vec![GroupNotice {
                group: DeviceGroup::Local,
                sentence: "Notice".to_owned(),
            }],
            hidden: Vec::new(),
            alert: None,
        }
    }

    #[cfg(feature = "development")]
    fn faults(kinds: &[&str]) -> Faults {
        let mut faults = Faults::default();
        for kind in kinds {
            faults.add(kind).expect("a known fault");
        }
        faults
    }

    #[cfg(feature = "development")]
    #[test]
    fn list_failed_makes_every_read_a_failure_with_nothing_in_it() {
        for read in [ListRead::Waiting, ListRead::Read, ListRead::Failed] {
            let faulted = snapshot(read).with_faults(&faults(&["list-failed"]));
            assert_eq!(faulted.read, ListRead::Failed);
            assert!(faulted.rows.is_empty() && faulted.notices.is_empty());
            assert_eq!(faulted.matching.map(|rows| rows.len()), Some(0));
        }
    }

    #[cfg(feature = "development")]
    #[test]
    fn list_empty_empties_only_a_read_that_finished() {
        let faulted = snapshot(ListRead::Read).with_faults(&faults(&["list-empty"]));
        assert_eq!(faulted.read, ListRead::Read);
        assert!(faulted.rows.is_empty() && faulted.notices.is_empty());
        assert_eq!(faulted.matching.map(|rows| rows.len()), Some(0));
        let waiting = snapshot(ListRead::Waiting).with_faults(&faults(&["list-empty"]));
        assert_eq!(waiting.read, ListRead::Waiting);
        assert_eq!(waiting.rows.len(), 1);
    }

    /// `local-network:<state>` makes the alert macOS's answer in the core's own words, over
    /// whatever alert the directory had, and leaves the rows as the directory gave them.
    #[cfg(feature = "development")]
    #[test]
    fn local_network_makes_the_alert_the_cores_words_for_its_state() {
        let cases = [
            (
                "local-network:denied",
                LocalNetworkAccess::Denied,
                rdx_words::LOCAL_NETWORK_DENIED,
            ),
            (
                "local-network:unanswered",
                LocalNetworkAccess::Unanswered,
                rdx_words::LOCAL_NETWORK_UNANSWERED,
            ),
        ];
        let directorys = LocalNetworkAlert {
            access: LocalNetworkAccess::Unanswered,
            title: "the directory's".to_owned(),
            message: "the directory's".to_owned(),
            action_title: "the directory's".to_owned(),
            settings_url: "the directory's".to_owned(),
        };
        for (kind, access, message) in cases {
            for before in [None, Some(directorys.clone())] {
                let mut start = snapshot(ListRead::Read);
                start.alert = before;
                let faulted = start.with_faults(&faults(&[kind]));
                let expected = LocalNetworkAlert {
                    access,
                    title: rdx_words::LOCAL_NETWORK_ALERT_TITLE.to_owned(),
                    message: message.to_owned(),
                    action_title: rdx_words::OPEN_LOCAL_NETWORK_SETTINGS.to_owned(),
                    settings_url: rdx_words::LOCAL_NETWORK_SETTINGS_URL.to_owned(),
                };
                assert_eq!(faulted.alert, Some(expected), "{kind}");
                assert_eq!(faulted.rows.len(), 1, "{kind}");
            }
        }
    }

    /// A failed read has nothing in it, an alert included; a read that found nothing keeps
    /// the alert, which is about the search and not about the rows.
    #[cfg(feature = "development")]
    #[test]
    fn an_alert_goes_with_a_failed_read_but_not_with_an_empty_one() {
        let failed =
            snapshot(ListRead::Read).with_faults(&faults(&["list-failed", "local-network:denied"]));
        assert_eq!(failed.alert, None);
        let empty =
            snapshot(ListRead::Read).with_faults(&faults(&["list-empty", "local-network:denied"]));
        assert!(empty.rows.is_empty());
        assert_eq!(
            empty.alert.map(|alert| alert.access),
            Some(LocalNetworkAccess::Denied)
        );
    }
}
