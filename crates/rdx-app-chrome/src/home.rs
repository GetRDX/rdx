//! What the home window decides from the core's rows: which groups are drawn, what a row
//! does, and what a row says of itself. Every sentence comes with the rows; nothing here
//! words anything, and nothing here prints a row (names and addresses are private, and the
//! generated types print them whole).

use rdx_viewer_core::facade::{
    DeviceGroup, DeviceRow, DeviceStatus, GroupNotice, HiddenGroup, TailscaleFilterMode, Target,
};

pub fn filter_mode_label(mode: TailscaleFilterMode) -> &'static str {
    match mode {
        TailscaleFilterMode::All => "All",
        TailscaleFilterMode::Tracked => "Tracked",
        TailscaleFilterMode::RdxHosts => "RDX Hosts",
    }
}

pub fn is_tailscale_row(row: &DeviceRow) -> bool {
    row.id.starts_with("tailscale:")
}

/// One group of the list as drawn: the lines that stand in its place, then its rows.
#[derive(Clone, PartialEq, Eq)]
pub struct HomeSection {
    pub group: DeviceGroup,
    pub notices: Vec<String>,
    pub rows: Vec<DeviceRow>,
}

/// What choosing a row does.
#[derive(Clone, PartialEq, Eq)]
pub enum RowAction {
    Connect(Target),
    Pair,
    /// The sentence the core gives for a host that refused this device, said in full.
    ShowRefusal(String),
    None,
}

/// A group is drawn when it has rows or a line in their place; a notice never moves to
/// another group. The core's order inside a group is kept, and the groups come in `rdx tui`'s
/// order. A group the person hid is drawn as its heading and the core's line of how many it
/// holds, and not at all while it holds nothing.
pub fn sections(
    rows: &[DeviceRow],
    notices: &[GroupNotice],
    hidden: &[HiddenGroup],
) -> Vec<HomeSection> {
    DeviceGroup::ALL
        .into_iter()
        .filter_map(|group| {
            if let Some(hidden) = hidden.iter().find(|hidden| hidden.group == group) {
                // A hidden group that holds nothing is not drawn, as on the Mac.
                return (hidden.count > 0).then(|| HomeSection {
                    group,
                    notices: vec![hidden.sentence.clone()],
                    rows: Vec::new(),
                });
            }
            let of_group: Vec<DeviceRow> = rows
                .iter()
                .filter(|row| row.group == group)
                .cloned()
                .collect();
            let lines: Vec<String> = notices
                .iter()
                .filter(|notice| notice.group == group)
                .map(|notice| notice.sentence.clone())
                .collect();
            (!of_group.is_empty() || !lines.is_empty()).then_some(HomeSection {
                group,
                notices: lines,
                rows: of_group,
            })
        })
        .collect()
}

/// The group an item of the filter menu stands for, and whether choosing it hides it.
pub fn filter_choice(index: usize, hidden: &[HiddenGroup]) -> Option<(DeviceGroup, bool)> {
    let group = *DeviceGroup::ALL.get(index)?;
    Some((group, is_group_shown(group, hidden)))
}

/// Whether the list shows `group`: every group but the ones the person hid.
pub fn is_group_shown(group: DeviceGroup, hidden: &[HiddenGroup]) -> bool {
    !hidden.iter().any(|hidden| hidden.group == group)
}

/// A host that refused this device is never joined, whatever else its row holds.
pub fn action_for(row: &DeviceRow) -> RowAction {
    if let Some(refusal) = &row.refusal {
        return RowAction::ShowRefusal(refusal.clone());
    }
    if let Some(target) = &row.target {
        return RowAction::Connect(target.clone());
    }
    if row.can_pair {
        RowAction::Pair
    } else {
        RowAction::None
    }
}

/// A name that the computer announced of itself on this network: unauthenticated text that
/// anybody on the network can send. The Local group holds only such rows, the saved pairings
/// and the hosts offered a Pair; a Tailscale name is the tailnet's own. The core does not
/// say this per row, so the group stands for it.
pub fn is_name_a_hint(row: &DeviceRow) -> bool {
    row.group == DeviceGroup::Local
}

/// What a row shows at its end: its status, then its route and its note, or Pair for a host
/// that can be paired.
pub fn detail(row: &DeviceRow, pair_word: &str) -> String {
    if row.can_pair {
        return pair_word.to_owned();
    }
    [
        Some(row.status_label.as_str()),
        row.route.as_deref(),
        row.note.as_deref(),
    ]
    .into_iter()
    .flatten()
    .filter(|part| !part.is_empty())
    .collect::<Vec<_>>()
    .join(" · ")
}

/// A row whose name is a hint is marked as `rdx tui` marks it, and read out without the
/// mark.
pub fn shown_name(row: &DeviceRow, mark: &str) -> String {
    if is_name_a_hint(row) {
        format!("{mark}{}", row.name)
    } else {
        row.name.clone()
    }
}

/// What a screen reader says for a row, as one name: the name without the hint mark, then
/// the status, route and note. One name says everything once (VoiceOver speaks a focused
/// item's name, Orca its name and description). The comma stands where [`detail`] has a
/// middle dot, which a screen reader may name aloud; the row's place in its list is the
/// list's to say.
pub fn spoken_name(row: &DeviceRow) -> String {
    spoken_name_given(row, None)
}

/// The two names a row is drawn with when the person gave the machine a name on this
/// computer: the given one as its title, and the machine's own beside it, quietly. The
/// machine's own name is no hint then, since the person named the machine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowTitle {
    pub title: String,
    /// The machine's own name, drawn beside the given title; None for a row with no given name.
    pub own: Option<String>,
}

/// A row's title, with `given`, the name given on this computer, if any. Without one it is
/// [`shown_name`].
pub fn row_title(row: &DeviceRow, given: Option<&str>, mark: &str) -> RowTitle {
    match given {
        Some(given) => RowTitle {
            title: given.to_owned(),
            own: Some(row.name.clone()),
        },
        None => RowTitle {
            title: shown_name(row, mark),
            own: None,
        },
    }
}

/// [`spoken_name`] for a row with the name `given` on this computer: it leads with the given
/// name, then says the machine's own, then the rest as before.
pub fn spoken_name_given(row: &DeviceRow, given: Option<&str>) -> String {
    given
        .into_iter()
        .chain([row.name.as_str()])
        .chain([
            row.status_label.as_str(),
            row.route.as_deref().unwrap_or_default(),
            row.note.as_deref().unwrap_or_default(),
        ])
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(", ")
}

pub fn shows_empty_computers(sections: &[HomeSection], search: &str) -> bool {
    search.is_empty() && sections.is_empty()
}

/// The rows of the sections, in the order they are drawn.
pub fn flat(sections: &[HomeSection]) -> Vec<&DeviceRow> {
    sections
        .iter()
        .flat_map(|section| section.rows.iter())
        .collect()
}

/// Which square mark a status is drawn with, beside its words: each shell maps it to the
/// shared palette (`rdx_app::look`), so a state has one colour on every platform.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mark {
    /// Ready, or hosting.
    Live,
    /// In progress: a computer that is in use.
    Progress,
    /// Waiting on a person: needs permission.
    Warning,
    /// Refused.
    Failure,
    /// Not there, not answering, or not known.
    Idle,
}

/// A row's mark, from its status.
pub fn mark_for(row: &DeviceRow) -> Mark {
    match row.status {
        DeviceStatus::Available => Mark::Live,
        DeviceStatus::InUse => Mark::Progress,
        DeviceStatus::NeedsPermission => Mark::Warning,
        DeviceStatus::NotAuthorized => Mark::Failure,
        DeviceStatus::NotResponding | DeviceStatus::Offline | DeviceStatus::Unknown => Mark::Idle,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdx_viewer_core::facade::DeviceGlyph;

    fn row(
        id: &str,
        group: DeviceGroup,
        target: Option<Target>,
        can_pair: bool,
        refusal: Option<&str>,
    ) -> DeviceRow {
        DeviceRow {
            id: id.to_owned(),
            group,
            name: format!("Name {id}"),
            glyph: DeviceGlyph::Unknown,
            status: DeviceStatus::Available,
            status_label: "Available".to_owned(),
            route: None,
            note: None,
            addresses: Vec::new(),
            target,
            can_pair,
            refusal: refusal.map(str::to_owned),
        }
    }

    fn local(id: &str) -> DeviceRow {
        row(id, DeviceGroup::Local, None, false, None)
    }

    fn ids(rows: &[DeviceRow]) -> Vec<&str> {
        rows.iter().map(|row| row.id.as_str()).collect()
    }

    #[test]
    fn groups_come_in_the_lists_order_whatever_order_they_arrive_in() {
        let rows = [
            row("o", DeviceGroup::Offline, None, false, None),
            row("t1", DeviceGroup::Tailscale, None, false, None),
            local("l1"),
            row("t2", DeviceGroup::Tailscale, None, false, None),
        ];
        let sections = sections(&rows, &[], &[]);
        let groups: Vec<_> = sections.iter().map(|section| section.group).collect();
        assert_eq!(
            groups,
            [
                DeviceGroup::Local,
                DeviceGroup::Tailscale,
                DeviceGroup::Offline
            ]
        );
        assert_eq!(ids(&sections[1].rows), ["t1", "t2"]);
    }

    #[test]
    fn a_hidden_group_with_no_rows_is_not_an_empty_list() {
        let sentence = rdx_words::hidden_devices(2);
        let hidden = [HiddenGroup {
            group: DeviceGroup::Local,
            count: 2,
            sentence: sentence.clone(),
        }];
        let built = sections(&[], &[], &hidden);
        assert_eq!(built.len(), 1);
        assert!(built[0].rows.is_empty());
        assert_eq!(built[0].notices, [sentence]);
        assert!(!shows_empty_computers(&built, ""));
        assert!(shows_empty_computers(&[], ""));
    }

    #[test]
    fn a_notice_with_no_rows_is_not_an_empty_list() {
        let notice = GroupNotice {
            group: DeviceGroup::Tailscale,
            sentence: "Tailscale is not installed".to_owned(),
        };
        let built = sections(&[], &[notice], &[]);
        assert_eq!(built.len(), 1);
        assert!(built[0].rows.is_empty());
        assert_eq!(built[0].notices, ["Tailscale is not installed"]);
        assert!(!shows_empty_computers(&built, ""));
        assert!(!shows_empty_computers(&[], "desk"));
    }

    #[test]
    fn a_group_with_neither_rows_nor_notice_is_not_drawn_and_a_notice_alone_keeps_its_group() {
        let notice = GroupNotice {
            group: DeviceGroup::Tailscale,
            sentence: "A sentence".to_owned(),
        };
        let sections = sections(&[local("l1")], &[notice], &[]);
        let groups: Vec<_> = sections.iter().map(|section| section.group).collect();
        assert_eq!(groups, [DeviceGroup::Local, DeviceGroup::Tailscale]);
        assert_eq!(sections[1].notices, ["A sentence"]);
        assert!(sections[1].rows.is_empty());
    }

    #[test]
    fn a_notice_stands_beside_rows_of_its_group_and_never_moves_to_another() {
        let notice = GroupNotice {
            group: DeviceGroup::Local,
            sentence: "Denied".to_owned(),
        };
        let rows = [
            local("l1"),
            row("t1", DeviceGroup::Tailscale, None, false, None),
        ];
        let sections = sections(&rows, &[notice], &[]);
        assert_eq!(sections[0].notices, ["Denied"]);
        assert_eq!(ids(&sections[0].rows), ["l1"]);
        assert!(sections[1].notices.is_empty());
    }

    /// A silent host has its own group, between Tailscale and Offline; a hidden group is drawn
    /// as its heading and the line of how many it holds, without its rows or its notice; and
    /// the filter menu marks the shown groups and turns the one chosen.
    #[test]
    fn a_hidden_group_is_its_heading_and_count_and_the_filter_turns_the_group_chosen() {
        let rows = [
            row("o", DeviceGroup::Offline, None, false, None),
            row("s", DeviceGroup::NotResponding, None, false, None),
            local("l1"),
        ];
        let shown = sections(&rows, &[], &[]);
        let groups: Vec<_> = shown.iter().map(|section| section.group).collect();
        let order = [
            DeviceGroup::Local,
            DeviceGroup::NotResponding,
            DeviceGroup::Offline,
        ];
        assert_eq!(groups, order);
        let notice = GroupNotice {
            group: DeviceGroup::Offline,
            sentence: "A sentence".to_owned(),
        };
        let hidden = [HiddenGroup {
            group: DeviceGroup::Offline,
            count: 1,
            sentence: "1 device hidden".to_owned(),
        }];
        let built = sections(&rows[1..], &[notice], &hidden);
        assert_eq!(built[2].group, DeviceGroup::Offline);
        assert_eq!(built[2].notices, ["1 device hidden"]);
        assert!(built[2].rows.is_empty());
        assert_eq!(
            filter_choice(3, &hidden),
            Some((DeviceGroup::Offline, false))
        );
        assert_eq!(
            filter_choice(2, &hidden),
            Some((DeviceGroup::NotResponding, true))
        );
        assert_eq!(filter_choice(4, &hidden), None);
        let empty = [HiddenGroup {
            count: 0,
            sentence: "Hidden".to_owned(),
            ..hidden[0].clone()
        }];
        let built = sections(&rows[1..], &[], &empty);
        assert!(built
            .iter()
            .all(|section| section.group != DeviceGroup::Offline));
    }

    #[test]
    fn what_a_row_does() {
        let device = || Target::Tailscale {
            device: "device".to_owned(),
        };
        let group = DeviceGroup::Tailscale;
        assert!(matches!(
            action_for(&row("a", group, Some(device()), false, None)),
            RowAction::Connect(Target::Tailscale { .. })
        ));
        assert!(matches!(
            action_for(&row("b", DeviceGroup::Local, None, true, None)),
            RowAction::Pair
        ));
        assert!(matches!(
            action_for(&row("c", group, None, false, Some("Not allowed"))),
            RowAction::ShowRefusal(sentence) if sentence == "Not allowed"
        ));
        // A host that refused this device is never joined, whatever else its row holds.
        assert!(matches!(
            action_for(&row("d", group, Some(device()), false, Some("Not allowed"))),
            RowAction::ShowRefusal(_)
        ));
        assert!(matches!(
            action_for(&row("e", group, None, false, None)),
            RowAction::None
        ));
    }

    #[test]
    fn only_a_name_a_computer_announced_itself_is_drawn_as_a_hint() {
        let lan = Target::lan("192.0.2.1:1".to_owned());
        assert!(is_name_a_hint(&row(
            "paired",
            DeviceGroup::Local,
            Some(lan),
            false,
            None
        )));
        assert!(is_name_a_hint(&row(
            "nearby",
            DeviceGroup::Local,
            None,
            true,
            None
        )));
        let tailnet = Target::Tailscale {
            device: "device".to_owned(),
        };
        assert!(!is_name_a_hint(&row(
            "tailnet",
            DeviceGroup::Tailscale,
            Some(tailnet),
            false,
            None
        )));
        assert!(!is_name_a_hint(&row(
            "away",
            DeviceGroup::Offline,
            None,
            false,
            None
        )));
    }

    #[test]
    fn a_hint_is_marked_and_the_mark_is_not_part_of_what_is_read_out() {
        let nearby = row("n", DeviceGroup::Local, None, true, None);
        assert_eq!(shown_name(&nearby, "~"), "~Name n");
        let tailnet = row("t", DeviceGroup::Tailscale, None, false, None);
        assert_eq!(shown_name(&tailnet, "~"), "Name t");
    }

    /// A name given on this computer is the title, with the machine's own beside it and no hint
    /// mark on that (the person named the machine); a row with no given name is titled as
    /// before. Even a nearby host's hint keeps its mark when nothing was given.
    #[test]
    fn a_given_name_is_the_title_and_the_machines_own_stands_beside_it() {
        let tailnet = row("t", DeviceGroup::Tailscale, None, false, None);
        assert_eq!(
            row_title(&tailnet, Some("Studio"), "~"),
            RowTitle {
                title: "Studio".to_owned(),
                own: Some("Name t".to_owned()),
            }
        );
        assert_eq!(
            row_title(&tailnet, None, "~"),
            RowTitle {
                title: "Name t".to_owned(),
                own: None,
            }
        );
        let nearby = row("n", DeviceGroup::Local, None, true, None);
        assert_eq!(row_title(&nearby, None, "~").title, "~Name n");
        assert_eq!(
            row_title(&nearby, Some("Desk"), "~"),
            RowTitle {
                title: "Desk".to_owned(),
                own: Some("Name n".to_owned()),
            }
        );
    }

    /// The given name leads what is read out, then the machine's own, then the status, route
    /// and note; with none given the reading is unchanged.
    #[test]
    fn a_given_name_leads_what_is_read_out_before_the_machines_own() {
        let mut tailscale = row("t", DeviceGroup::Tailscale, None, false, None);
        tailscale.route = Some("direct".to_owned());
        assert_eq!(
            spoken_name_given(&tailscale, Some("Studio")),
            "Studio, Name t, Available, direct"
        );
        assert_eq!(spoken_name_given(&tailscale, None), spoken_name(&tailscale));
    }

    #[test]
    fn a_group_is_shown_unless_the_person_hid_it() {
        let hidden = [HiddenGroup {
            group: DeviceGroup::Offline,
            count: 0,
            sentence: String::new(),
        }];
        assert!(!is_group_shown(DeviceGroup::Offline, &hidden));
        assert!(is_group_shown(DeviceGroup::Local, &hidden));
        assert!(is_group_shown(DeviceGroup::Offline, &[]));
    }

    #[test]
    fn a_rows_detail_is_its_status_and_route_or_pair() {
        let mut available = row("a", DeviceGroup::Tailscale, None, false, None);
        assert_eq!(detail(&available, "Pair"), "Available");
        available.route = Some("direct".to_owned());
        assert_eq!(detail(&available, "Pair"), "Available · direct");
        let nearby = row("n", DeviceGroup::Local, None, true, None);
        assert_eq!(
            detail(&nearby, "Pair"),
            "Pair",
            "Pair stands where a status would"
        );
    }

    #[test]
    fn a_rows_spoken_name_is_its_name_status_route_and_note_without_the_mark() {
        let mut nearby = local("l");
        nearby.route = Some(String::new());
        assert!(is_name_a_hint(&nearby));
        assert_eq!(spoken_name(&nearby), "Name l, Available");

        let mut tailscale = row("t", DeviceGroup::Tailscale, None, false, None);
        tailscale.route = Some("direct".to_owned());
        tailscale.note = Some("Last seen today".to_owned());
        assert_eq!(
            spoken_name(&tailscale),
            "Name t, Available, direct, Last seen today"
        );

        let pairable = row("p", DeviceGroup::Local, None, true, None);
        assert_eq!(
            spoken_name(&pairable),
            "Name p, Available",
            "the Pair button speaks for itself"
        );
    }

    #[test]
    fn the_rows_of_the_sections_are_one_list_in_drawing_order() {
        let rows = [
            row("o", DeviceGroup::Offline, None, false, None),
            local("l1"),
            row("t1", DeviceGroup::Tailscale, None, false, None),
            local("l2"),
        ];
        let sections = sections(&rows, &[], &[]);
        let flat: Vec<_> = flat(&sections).iter().map(|row| row.id.as_str()).collect();
        assert_eq!(flat, ["l1", "l2", "t1", "o"]);
    }

    fn with_status(id: &str, status: DeviceStatus) -> DeviceRow {
        let mut row = row(id, DeviceGroup::Tailscale, None, false, None);
        row.status = status;
        row
    }

    /// Each status has one mark.
    #[test]
    fn a_rows_mark_follows_its_status() {
        for (status, mark) in [
            (DeviceStatus::Available, Mark::Live),
            (DeviceStatus::InUse, Mark::Progress),
            (DeviceStatus::NeedsPermission, Mark::Warning),
            (DeviceStatus::NotAuthorized, Mark::Failure),
            (DeviceStatus::NotResponding, Mark::Idle),
            (DeviceStatus::Offline, Mark::Idle),
            (DeviceStatus::Unknown, Mark::Idle),
        ] {
            let row = with_status("r", status);
            assert_eq!(mark_for(&row), mark, "{status:?}");
        }
    }
}
