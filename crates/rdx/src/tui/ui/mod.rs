//! Drawing. Nothing here changes state.
mod access;
mod account;
mod detail;
mod devices;
mod doctor;
mod footer;
mod header;
mod host;
pub mod layout;
mod log;
mod modal;
mod pairings;
mod prompt;
pub mod text;
pub mod theme;
mod track;

use super::state::{Overlay, State, Tab};
use ratatui::{
    text::Line,
    widgets::{Block, BorderType},
    Frame,
};
use theme::Theme;

/// A rounded, dim-bordered card that every pane and overlay uses.
fn card(title: Line<'_>, theme: Theme) -> Block<'_> {
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(theme.border())
        .title(title)
}

/// Marks the selected row of a list; other rows pass through unchanged.
fn highlight(line: Line<'static>, is_selected: bool, theme: Theme) -> Line<'static> {
    if is_selected {
        line.style(theme.selected())
    } else {
        line
    }
}

pub fn render(frame: &mut Frame, state: &State) {
    let theme = state.theme;
    let area = frame.area();
    frame.render_widget(Block::new().style(theme.base()), area);
    if state.is_too_small() {
        modal::too_small(frame, area, state.size, theme);
        return;
    }
    let areas = layout::areas(area, state.notice_rows());
    header::render_title(frame, areas.title, state, theme);
    header::render_tabs(frame, areas.tabs, state, theme);
    match state.tab {
        Tab::Devices => devices::render(frame, areas.body, state, theme),
        Tab::Pairings => pairings::render(frame, areas.body, state, theme),
        Tab::Doctor => doctor::render(frame, areas.body, state, theme),
        Tab::Host => host::render(frame, areas.body, state, theme),
    }
    prompt::render_notice(frame, areas.notice, state, theme);
    prompt::render_prompt(frame, areas.prompt, state, theme);
    footer::render(frame, areas.footer, state, theme);
    match &state.overlay {
        Some(Overlay::Help) => modal::help(frame, area, state.is_join_available, theme),
        Some(Overlay::Palette(palette)) => {
            prompt::render_palette(frame, areas.prompt, state, palette, theme)
        }
        Some(Overlay::Confirm(card)) => modal::confirm(frame, area, card, theme),
        Some(Overlay::Name(card)) => modal::name(frame, area, card, theme),
        Some(Overlay::Track(card)) => track::render(frame, areas.body, state, card, theme),
        Some(Overlay::Access(card)) => access::render(frame, areas.body, state, card, theme),
        Some(Overlay::QuitSession(card)) => modal::quit_session(frame, area, card, theme),
        Some(Overlay::QuitHosting(card)) => {
            let host = modal::QuitHost {
                has_session: state.session.is_active(),
                is_hosting: state.foreground.is_hosting(),
                can_move: crate::tui::foreground::can_move(state),
                has_guest: state.guest.is_live(),
            };
            modal::quit_hosting(frame, area, card, host, theme)
        }
        Some(Overlay::Log(view)) => log::render(frame, areas.body, state, *view, theme),
        Some(Overlay::Picker(card)) => modal::picker(frame, area, card, theme),
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        Some(Overlay::Apps(card)) => modal::apps(frame, area, card, theme),
        Some(Overlay::Settings(card)) => modal::settings(frame, area, state, *card, theme),
        Some(Overlay::SignIn(card)) => account::sign_in(frame, area, card, theme),
        Some(Overlay::WebPassword(card)) => account::web_password(frame, area, card, theme),
        Some(Overlay::Code) => modal::code(frame, area, state, theme),
        Some(Overlay::HostCode {
            code,
            lan_address,
            expires_at,
            qr,
            shows_qr,
            ..
        }) => {
            let card = modal::HostCode {
                code,
                lan_address,
                remaining: expires_at.saturating_duration_since(state.now),
                qr: qr.as_deref(),
                shows_qr: *shows_qr,
            };
            modal::host_code(frame, area, &card, theme)
        }
        Some(Overlay::HostQr(card)) => modal::host_qr(frame, area, card, theme),
        Some(Overlay::Guest) => {
            if let Some(card) = state.guest.card() {
                modal::guest_link(frame, area, &card, theme);
            }
        }
        Some(Overlay::QuitGuest(card)) => {
            modal::quit_guest(frame, area, card, state.guest.is_guest_in(), theme)
        }
        None => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::host_status::{HostInfo, HostStatus};
    use crate::tui::model::{
        DeviceRow, DoctorInfo, DoctorRow, HostRow, Incomplete, NearbyRow, NearbyTrust, PairingRow,
        SilentRow, SourceKind, StatusKind, TailscaleView, Tone,
    };
    use crate::tui::state::{
        ConfirmCard, LogEntry, LogView, NameCard, Naming, Overlay, PaletteState, Reload,
        ReportedLine, RunningCommand, Session, Tab,
    };
    use ratatui::backend::TestBackend;
    use ratatui::buffer::Buffer;
    use ratatui::layout::Size;
    use ratatui::style::{Color, Modifier};
    use ratatui::Terminal;
    use rdx_control::{
        HostEndpoint, HostLifetime, HostSnapshot, HostTransport, PairingAvailability,
    };
    use std::time::Instant;
    use theme::ThemeKind;

    fn device(name: &str, status: StatusKind, index: usize) -> DeviceRow {
        DeviceRow {
            id: format!("device-{index}"),
            name: name.into(),
            status,
            status_label: "Available",
            is_answered: true,
            source: SourceKind::Tailscale,
            observation: None,
            lan: None,
            join_target: Some(format!("synthetic-{index}")),
            addresses: vec![format!("192.0.2.{index}"), "198.51.100.7".into()],
            last_seen: Some("just now".into()),
            host: Some(HostRow {
                listener: "listening".into(),
                screen_capture: "granted".into(),
                accessibility: "granted".into(),
                desktop: "verification_pending".into(),
                occupancy: "vacant".into(),
            }),
            route_line: None,
            handshake_line: None,
            was_rdx_host: false,
        }
    }

    fn state(width: u16, height: u16) -> State {
        let mut state = State::new(Instant::now(), Size::new(width, height));
        state.is_join_available = true;
        state.tailscale = TailscaleView::Running;
        state.host = HostStatus::NotHosting;
        state.devices.load.is_loaded = true;
        state.has_lan_report = true;
        state.pairings.load.is_loaded = true;
        state.doctor.load.is_loaded = true;
        state.devices.items = vec![
            device("Synthetic host", StatusKind::Available, 1),
            device("Synthetic second", StatusKind::InUse, 2),
        ];
        state.pairings.items = vec![PairingRow::from_pairing(&crate::devices::Pairing {
            id: "a1b2c3d4e5f6".into(),
            relationship: crate::devices::Relationship::JoinableHost,
            status: crate::devices::Status::Paired,
            address: Some("192.0.2.4:49379".into()),
            name: None,
            name_kind: None,
            reported_name: None,
            handle: None,
        })];
        state.doctor.items = vec![DoctorRow {
            name: "device listing".into(),
            glyph: "●",
            state: "available",
            tone: Tone::Good,
            detail: Some("synthetic detail".into()),
        }];
        state.doctor_info = Some(DoctorInfo {
            summary: "RDX 0.0.0 · synthetic x86".into(),
            note: crate::tui::model::DOCTOR_FOOTER.into(),
        });
        state
    }

    fn draw(state: &State) -> Buffer {
        let size = state.size;
        let mut terminal = Terminal::new(TestBackend::new(size.width, size.height)).unwrap();
        terminal.draw(|frame| render(frame, state)).unwrap();
        terminal.backend().buffer().clone()
    }

    fn rows(buffer: &Buffer) -> Vec<String> {
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect()
            })
            .collect()
    }

    fn rows_of(buffer: &Buffer) -> String {
        rows(buffer).join("\n")
    }

    fn screen(state: &State) -> String {
        rows_of(&draw(state))
    }

    /// A line a host started here reported that says nothing of LAN hosting.
    fn plain(text: String) -> ReportedLine {
        ReportedLine { text, lan: None }
    }

    fn line_with<'a>(screen: &'a str, needle: &str) -> &'a str {
        screen
            .lines()
            .find(|line| line.contains(needle))
            .unwrap_or_else(|| panic!("{needle:?} not on screen:\n{screen}"))
    }

    #[test]
    fn devices_tab_shows_header_list_detail_and_footer() {
        let screen = screen(&state(80, 24));
        for needle in [
            "rdx",
            "Tailscale",
            "running",
            "Local (0)",
            "Tailscale (2)",
            "Offline (0)",
            "Synthetic host",
            "Status",
            "Tailscale",
            "synthetic-1",
            "192.0.2.1",
            "198.51.100.7",
            "just now",
            "Screen capture",
            "Idle (not captured yet)",
            "Enter join",
        ] {
            assert!(screen.contains(needle), "{needle:?} missing:\n{screen}");
        }
        for tab in ["Devices", "Pairings", "Doctor", "Host"] {
            assert!(line_with(&screen, "1 Devices").contains(tab));
        }
    }

    #[test]
    fn every_status_shows_its_glyph_and_word_on_the_device_row() {
        // An offline machine says how it would be reached: its group says it is offline.
        let cases = [
            (StatusKind::Available, "●", "available"),
            (StatusKind::InUse, "◐", "in use"),
            (StatusKind::Offline, "◌", "Tailscale"),
            (StatusKind::NeedsPermission, "!", "needs perm"),
            (StatusKind::NotResponding, "?", "no reply"),
            (StatusKind::NotAllowed, "!", "no access"),
            (StatusKind::Unknown, "?", "unknown"),
        ];
        let mut state = state(80, 24);
        state.devices.items = cases
            .iter()
            .enumerate()
            .map(|(index, (kind, _, _))| device(&format!("Host {index}"), *kind, index))
            .collect();
        let listed = screen(&state);
        for (index, (_, glyph, word)) in cases.iter().enumerate() {
            let row = line_with(&listed, &format!("{glyph} Host {index}"));
            assert!(row.contains(word), "{row}");
        }
    }

    fn remote(name: &str, status: StatusKind, index: usize) -> DeviceRow {
        let mut row = device(name, status, index);
        row.host = None;
        row
    }

    /// A saved pairing at `192.0.2.<index>` with what its check found; a remembered entry
    /// when there was no check.
    fn saved(index: usize, check: Option<crate::discovery::LanCheck>) -> DeviceRow {
        let address = format!("192.0.2.{index}");
        let mut row = remote(&address, StatusKind::Unknown, index);
        row.source = SourceKind::PairedLan;
        row.addresses = vec![address];
        row.lan = check;
        row
    }

    fn hosting_instance(seed: char) -> rdx_control::HostInstance {
        seed.to_string().repeat(64).parse().unwrap()
    }

    fn answered(index: usize, seed: char) -> Option<crate::discovery::LanCheck> {
        Some(crate::discovery::LanCheck::Reachable {
            handle: [index as u8; 16],
            route: format!("192.0.2.{index}:49379").parse().unwrap(),
            instance: hosting_instance(seed),
        })
    }

    fn heading_row(screen: &str, heading: &str) -> usize {
        let mut lines = screen.lines();
        lines
            .position(|line| line.contains(heading))
            .unwrap_or_else(|| panic!("{heading:?} not on screen:\n{screen}"))
    }

    #[test]
    fn the_devices_tab_stacks_three_groups_and_an_offline_row_says_how_it_is_reached() {
        let mut state = state(80, 24);
        let mut old = saved(8, None);
        old.name = "Old desk".into();
        state.devices.items = vec![
            remote("Mac online", StatusKind::Available, 1),
            remote("Mac asleep", StatusKind::Offline, 2),
            saved(4, answered(4, 'a')),
            saved(6, Some(crate::discovery::LanCheck::Pending)),
            saved(7, Some(crate::discovery::LanCheck::Unreachable)),
            old,
        ];
        let screen = screen(&state);
        let headings = ["╭ Local (1)", "╭ Tailscale (1)", "╭ Offline (4)"];
        let rows = headings.map(|heading| heading_row(&screen, heading));
        assert!(rows[0] < rows[1] && rows[1] < rows[2], "{screen}");
        let row_of = |needle: &str| heading_row(&screen, needle);
        assert!(
            (rows[0]..rows[1]).contains(&row_of("? 192.0.2.4")),
            "{screen}"
        );
        assert!(
            (rows[1]..rows[2]).contains(&row_of("● Mac online")),
            "{screen}"
        );
        for (name, reach) in [
            ("◌ Mac asleep", "Tailscale"),
            ("? 192.0.2.6", "pending"),
            ("? 192.0.2.7", "Local"),
            ("? Old desk", "remembered"),
        ] {
            assert!(row_of(name) > rows[2], "{name}:\n{screen}");
            assert!(
                line_with(&screen, name).contains(reach),
                "{name}:\n{screen}"
            );
        }
    }

    #[test]
    fn one_computer_listed_two_ways_is_marked_on_both_rows_and_named_in_the_detail_pane() {
        for (width, height) in [(80, 24), (60, 16)] {
            let mut state = state(width, height);
            let mut studio = remote("Studio", StatusKind::Available, 1);
            studio.observation = Some(crate::tui::model::Observation {
                host: rdx_session::HostIdentity {
                    node: "synthetic-node".into(),
                    instance: hosting_instance('a'),
                },
                address: "192.0.2.1:49379".parse().unwrap(),
            });
            let other = remote("Other", StatusKind::Available, 2);
            let mut pairing = saved(4, answered(4, 'a'));
            pairing.status = StatusKind::Available;
            state.devices.items = vec![studio, other, pairing];
            let on_lan = screen(&state);
            assert!(line_with(&on_lan, "● 192.0.2.4").contains('↔'), "{on_lan}");
            assert!(line_with(&on_lan, "● Studio").contains('↔'), "{on_lan}");
            assert!(!line_with(&on_lan, "● Other").contains('↔'), "{on_lan}");
            assert!(on_lan.contains("Also on Tailscale as Studio"), "{on_lan}");
            state.devices.selected = 1;
            let on_tailscale = self::screen(&state);
            // The sentence wraps where the pane is narrow.
            assert!(on_tailscale.contains("Also reachable on this"));
            assert!(on_tailscale.contains("as 192.0.2.4"), "{on_tailscale}");
            state.devices.selected = 2;
            assert!(!self::screen(&state).contains("Also "));
        }
    }

    #[test]
    fn every_group_keeps_its_heading_and_the_cursor_row_is_drawn_at_the_smallest_size() {
        let mut state = state(60, 16);
        let named = |prefix: &str, index: usize| format!("{prefix} {index}");
        state.devices.items = (0..5)
            .flat_map(|index| {
                let mut near = saved(10 + index, answered(10 + index, 'a'));
                near.name = named("Near", index);
                [
                    near,
                    remote(&named("Tail", index), StatusKind::Available, 20 + index),
                    remote(&named("Gone", index), StatusKind::Offline, 30 + index),
                ]
            })
            .collect();
        tracking(&mut state, 3, 2);
        state.warnings = (0..3).map(|index| format!("Warning {index}.")).collect();
        state.notice = Some(notice(&"A long notice that takes three rows. ".repeat(5)));
        // Each row as the list draws it; the detail pane shows the name without the glyph.
        let walked = ["? Near", "● Tail", "◌ Gone"]
            .iter()
            .flat_map(|prefix| (0..5).map(|index| named(prefix, index)));
        for (index, row) in walked.enumerate() {
            crate::tui::sections::select(&mut state, index);
            let screen = screen(&state);
            for heading in [" Local (5) ", " Tailscale (5) ", " Offline (5) "] {
                assert!(screen.contains(heading), "{heading:?} at {row}:\n{screen}");
            }
            assert!(screen.contains(&row), "{row}:\n{screen}");
            // Boxes would leave no row for the rows themselves.
            assert!(!screen.contains("╭ Local"), "{screen}");
        }
    }

    #[test]
    fn the_detail_pane_follows_the_selection() {
        let mut state = state(80, 24);
        state.devices.selected = 1;
        let screen = screen(&state);
        assert!(line_with(&screen, "╭ Synthetic second").contains("╮"));
        assert!(screen.contains("synthetic-2"));
        assert!(!screen.contains("synthetic-1"));
    }

    #[test]
    fn discovery_warnings_are_shown_quietly_below_the_list() {
        let mut state = state(80, 24);
        state.warnings = vec!["Saved LAN pairings are in use by another RDX process.".into()];
        let screen = screen(&state);
        assert!(screen.contains("Saved LAN pairings are in use"));
        assert!(screen.contains("Synthetic host"));
    }

    #[test]
    fn surplus_warnings_collapse_into_a_count() {
        let mut state = state(80, 24);
        state.warnings = (0..5)
            .map(|index| format!("Synthetic warning {index}."))
            .collect();
        let screen = screen(&state);
        assert!(screen.contains("Synthetic warning 0."));
        assert!(screen.contains("+3 more"));
        assert!(!screen.contains("Synthetic warning 4."));
    }

    /// The reason a stopped Tailscale is said with, which a narrow screen shows whole while
    /// the next step after it can run past the edge.
    fn tailscale_stopped_reason() -> &'static str {
        let reason = rdx_words::TAILSCALE_NOT_RUNNING
            .split_inclusive(". ")
            .next();
        reason
            .unwrap_or(rdx_words::TAILSCALE_NOT_RUNNING)
            .trim_end()
    }

    #[test]
    fn empty_and_loading_devices_explain_themselves() {
        let mut state = state(80, 24);
        state.devices.items.clear();
        let screen_empty = screen(&state);
        assert!(line_with(&screen_empty, "None found on this network.").contains("│"));
        assert!(screen_empty.contains("None online."));
        state.tailscale = TailscaleView::NotRunning;
        assert!(screen(&state).contains(tailscale_stopped_reason()));
        // Nor is a computer where RDX asks no Tailscale program a tailnet without machines.
        for (tailscale, said) in [
            (TailscaleView::NotFound, "No Tailscale program found."),
            (TailscaleView::Refused, "Tailscale program not asked."),
            (
                TailscaleView::EndpointRefused,
                "Tailscale endpoint not used.",
            ),
        ] {
            state.tailscale = tailscale;
            let shown = screen(&state);
            assert!(shown.contains(said), "{shown}");
            assert!(!shown.contains("None online."), "{shown}");
        }

        state.devices.load.is_loaded = false;
        state.devices.load.begin();
        assert_eq!(screen(&state).matches("Checking…").count(), 2);
    }

    /// The host's line about a `tailscale` it will not ask, as the lookup words it.
    const REFUSAL: &str = "RDX does not use /opt/homebrew/bin/tailscale: a folder in its path can be changed by a group other than admin (/opt/homebrew/Cellar). Tailscale stays unavailable until that is corrected or Tailscale.app is installed.";

    /// The lookup's line about its own endpoint that it will not use.
    const ENDPOINT_REFUSAL: &str = "RDX does not use the local Tailscale's own endpoint: what answers there does not run as the system. Tailscale stays unavailable until that is corrected.";

    /// The three cases in which RDX asks no Tailscale: what a read of Tailscale gives then,
    /// what the header's check makes of it, and the row that says it.
    fn unasked_cases() -> [(crate::discovery::Unread, TailscaleView, &'static str); 3] {
        use crate::discovery::{NoProgram, Unread};
        [
            (
                Unread::NoProgram(NoProgram::NotFound),
                TailscaleView::NotFound,
                "No Tailscale program found: /host access says more.",
            ),
            (
                Unread::NoProgram(NoProgram::Refused(REFUSAL.into())),
                TailscaleView::Refused,
                "Tailscale program not asked: /host access says why.",
            ),
            (
                Unread::NoProgram(NoProgram::Endpoint(ENDPOINT_REFUSAL.into())),
                TailscaleView::EndpointRefused,
                "Tailscale endpoint not used: /host access says why.",
            ),
        ]
    }

    /// A list that holds no Tailscale machine because RDX asks no program, with the warning
    /// it comes with, as `rdx list` prints it, under a header whose check says `header`.
    fn unasked_list(
        (width, height): (u16, u16),
        header: TailscaleView,
        unread: &crate::discovery::Unread,
    ) -> State {
        let mut state = state(width, height);
        state.devices.items.clear();
        state.tailscale = header;
        state.warnings = vec![unread.to_string()];
        state
    }

    /// The sentences a command prints where RDX asks no Tailscale program are longer than
    /// any row under the list, and the one about a refused program, cut to a row, said only
    /// that a program was found. So the list says the fact in a row of its own that fits the
    /// narrowest window, with where the rest is said, and the long warning is left out. A
    /// failed refresh and other warnings do not fold that row into the count of the rest.
    /// The list says it by its own warning too, and so does its empty group: a reload of
    /// the devices alone brings that warning before the header's check is next made.
    #[test]
    fn a_list_without_a_tailscale_to_ask_says_so_in_a_row_that_is_never_cut() {
        for size in [(80, 24), (60, 16)] {
            for (unread, tailscale, row) in unasked_cases() {
                for header in [tailscale, TailscaleView::Running] {
                    let mut state = unasked_list(size, header, &unread);
                    let shown = screen(&state);
                    assert!(!line_with(&shown, row).contains('…'), "{size:?}:\n{shown}");
                    let is_cut = shown.contains("where it looks for one");
                    assert!(!is_cut, "{size:?}:\n{shown}");
                    assert!(!shown.contains("None online."), "{size:?}:\n{shown}");
                    state.devices.load.error = Some("Synthetic refresh failure.".into());
                    let others = ["Synthetic warning one.", "Synthetic warning two."];
                    state.warnings.extend(others.map(String::from));
                    let crowded = screen(&state);
                    assert!(crowded.contains(row), "{size:?}:\n{crowded}");
                    assert!(crowded.contains("Synthetic refresh failure."), "{size:?}");
                    assert!(crowded.contains("+2 more"), "{size:?}:\n{crowded}");
                }
            }
        }
    }

    /// The sentence about an incomplete search takes two of the three rows under the list
    /// at both sizes. The row about Tailscale takes the third, with the number of the other
    /// notes after it: counted among them, it was folded into "+2 more" by one warning, and
    /// nothing under the list then named the card that says why.
    #[test]
    fn the_row_about_tailscale_stands_beside_an_incomplete_search_whatever_else_is_noted() {
        let whole = "Wait, or press r to search again.";
        for size in [(80, 24), (60, 16)] {
            for (unread, tailscale, row) in unasked_cases() {
                let mut state = unasked_list(size, tailscale, &unread);
                state.warnings.push("Synthetic warning.".into());
                let incomplete = heard(Vec::new(), Some(Incomplete::Unexplained));
                crate::tui::app::update(&mut state, incomplete);
                let shown = screen(&state);
                assert!(words(&shown).contains(whole), "{size:?}:\n{shown}");
                let is_counted_after = line_with(&shown, row).contains("+1 more");
                assert!(is_counted_after, "{size:?}:\n{shown}");
            }
        }
    }

    /// The Doctor tab's row has 14 columns for what the read found in the narrowest window.
    /// The words for a program that is not asked are whole there, and say that first.
    #[test]
    fn the_doctor_tab_says_in_whole_words_that_no_tailscale_program_is_asked() {
        use crate::discovery::{NoProgram, TailscaleReport, TailscaleState};
        let refused = NoProgram::Refused(REFUSAL.into());
        let unused = NoProgram::Endpoint(ENDPOINT_REFUSAL.into());
        for (state_read, none, words) in [
            (TailscaleState::NotFound, NoProgram::NotFound, "not found"),
            (TailscaleState::Refused, refused, "not asked"),
            (TailscaleState::EndpointRefused, unused, "not used"),
        ] {
            let mut report = crate::doctor();
            let read = TailscaleReport {
                state: state_read,
                no_program: Some(none),
                source: None,
                facts: None,
                prefs: None,
                grants: None,
            };
            crate::record_tailscale(&mut report, read);
            let rows = crate::tui::model::DoctorData::from_report(&report).rows;
            for (width, height) in [(80, 24), (60, 16)] {
                let mut state = state(width, height);
                state.tab = Tab::Doctor;
                state.doctor.items = rows.clone();
                let shown = screen(&state);
                let row = line_with(&shown, " tailscale ");
                let said: Vec<&str> = row.split_whitespace().collect();
                let expected = format!("◌ tailscale unavailable {words}");
                assert!(said.join(" ").contains(&expected), "{width}:\n{shown}");
            }
        }
    }

    #[test]
    fn an_empty_local_group_says_nothing_of_this_network_until_discovery_first_reports() {
        use crate::tui::app::{update, Msg};
        // The Local group once `report` is the first thing the worker says of discovery. The
        // devices are loaded before that: the worker launches the viewer first.
        let after = |report: Msg| {
            let mut state = state(80, 24);
            state.has_lan_report = false;
            let waiting = screen(&state);
            assert!(line_with(&waiting, "Checking…").contains("│"), "{waiting}");
            assert!(!waiting.contains("on this network."), "{waiting}");
            update(&mut state, report);
            screen(&state)
        };
        let searched = after(heard(Vec::new(), None));
        assert!(searched.contains("None found on this network."));
        let reason = "LAN discovery unavailable: synthetic reason";
        let stopped = after(Msg::LanUnavailable(reason.into()));
        assert!(stopped.contains("Discovery is not running."), "{stopped}");
        assert!(!stopped.contains("Checking…"), "{stopped}");

        // A search that begins again is as unknown as the first: what the one before found,
        // or why none was running, is not said of it.
        for before in [heard(Vec::new(), None), Msg::LanUnavailable(reason.into())] {
            let mut state = state(80, 24);
            update(&mut state, before);
            update(&mut state, Msg::LanSearching);
            let again = screen(&state);
            assert!(line_with(&again, "Checking…").contains("│"), "{again}");
            assert!(!again.contains("on this network."), "{again}");
            assert!(!again.contains("Discovery is not running."), "{again}");
            assert!(!again.contains(reason), "{again}");
        }
    }

    #[test]
    fn a_refresh_keeps_the_previous_list_and_says_it_is_checking() {
        let mut state = state(80, 24);
        state.devices.load.begin();
        let screen = screen(&state);
        assert!(screen.contains("Synthetic host"));
        assert!(screen.contains("checking"));
    }

    #[test]
    fn a_failed_load_is_reported_without_hiding_the_list() {
        let mut state = state(80, 24);
        state.devices.load.error = Some("Device history is invalid.".into());
        let screen = screen(&state);
        assert!(screen.contains("Device history is invalid."));
        assert!(screen.contains("Synthetic host"));
    }

    #[test]
    fn pairings_tab_lists_each_saved_pairing() {
        let mut state = state(80, 24);
        state.tab = Tab::Pairings;
        let screen = screen(&state);
        for needle in [
            "Pairings (1)",
            "NAME",
            "a1b2c3d4e5f6",
            "joined host",
            "paired",
            "192.0.2.4:49379",
        ] {
            assert!(screen.contains(needle), "{needle:?} missing:\n{screen}");
        }
        // A wide screen has room for the CLI's own wording.
        let mut wide = self::state(120, 24);
        wide.tab = Tab::Pairings;
        assert!(self::screen(&wide).contains("host this computer joins"));
        state.pairings.items.clear();
        assert!(self::screen(&state).contains("No saved LAN pairings"));
    }

    fn saved_pairing(id: &str, relationship: crate::devices::Relationship) -> PairingRow {
        let is_host = relationship == crate::devices::Relationship::JoinableHost;
        PairingRow::from_pairing(&crate::devices::Pairing {
            id: id.into(),
            relationship,
            status: crate::devices::Status::Paired,
            address: is_host.then(|| "192.0.2.4:49379".into()),
            name: None,
            name_kind: None,
            reported_name: None,
            handle: None,
        })
    }

    /// The longest name a pairing gets by itself, and its mark: the widest the column grows.
    const PAIRED_AT: &str = "Viewer paired 31 Dec 23:59";

    /// A viewer nobody named, a host under a nickname, a host this computer has only an
    /// announced name for, and a viewer under the name it got when it paired.
    fn named_pairings(state: &mut State) {
        use crate::devices::Relationship::{ControlsThisComputer, JoinableHost};
        let mut studio = saved_pairing("18d8d129deb1", JoinableHost);
        studio.nickname = Some("Studio".into());
        let mut announced = saved_pairing("0f0f0f0f0f0f", JoinableHost);
        announced.address = Some("192.0.2.9:49379".into());
        let mut paired = saved_pairing("c0c0c0c0c0c0", ControlsThisComputer);
        paired.automatic = Some(PAIRED_AT.into());
        state.pairings.items = vec![
            saved_pairing("77aa88bb99cc", ControlsThisComputer),
            studio,
            announced,
            paired,
        ];
        let mut listed = device("192.0.2.9", StatusKind::Available, 9);
        listed.source = SourceKind::PairedLan;
        listed.addresses = vec!["192.0.2.9".into()];
        listed.lan = Some(crate::discovery::LanCheck::Reachable {
            handle: [9; 16],
            route: "192.0.2.9:49379".parse().unwrap(),
            instance: "a1".repeat(32).parse().unwrap(),
        });
        state.devices.items.push(listed);
        let mut seen = nearby("Den iMac", NearbyTrust::Paired, 9);
        seen.saved = Some([9; 16]);
        state.nearby_seen = vec![seen];
    }

    #[test]
    fn the_pairings_tab_puts_the_name_first_and_says_which_names_nobody_gave() {
        for width in [80, 60] {
            let mut state = state(width, 24);
            state.tab = Tab::Pairings;
            named_pairings(&mut state);
            let screen = screen(&state);
            let header = line_with(&screen, "NAME");
            assert!(header.find("NAME") < header.find("ID"), "{header}");
            let nicknamed = line_with(&screen, "18d8d129deb1");
            assert!(
                nicknamed.find("Studio") < nicknamed.find("18d8"),
                "{nicknamed}"
            );
            let automatic = line_with(&screen, "0f0f0f0f0f0f");
            assert!(automatic.contains("~Den iMac"), "{automatic}");
            // A name saved when the pairing was made is whole from 80 columns on, where the
            // address column gives way to it, and is cut only below that.
            let saved = line_with(&screen, "c0c0c0c0c0c0");
            let is_whole = saved.contains(&format!("~{PAIRED_AT} c0c0"));
            assert_eq!(is_whole, width == 80, "{saved}");
            assert!(saved.contains("~Viewer paired 31"), "{saved}");
            let dim = modifier_of(&draw(&state), "~Viewer paired");
            assert!(dim.contains(Modifier::DIM));
            let unnamed = line_with(&screen, "77aa88bb99cc");
            assert!(unnamed.contains("Unnamed viewer"), "{unnamed}");
            assert!(unnamed.contains("controls this"), "{unnamed}");
            // The unnamed viewer is selected, so the card says how to name it.
            assert!(screen.contains("n names the selected pairing"), "{screen}");
        }
        let mut state = state(80, 24);
        state.tab = Tab::Pairings;
        named_pairings(&mut state);
        state.pairings.cursor.selected = 1;
        let named = screen(&state);
        assert!(!named.contains("n names the selected pairing"));
        assert!(line_with(&named, "f forget").contains("n name"), "{named}");
        // Why no names are shown is whole on the card's edge, also at the smallest width.
        let mut narrow = self::state(60, 16);
        narrow.tab = Tab::Pairings;
        let warning = crate::pairing_names::UNREADABLE;
        for state in [&mut state, &mut narrow] {
            state.pairings_note = Some(warning.into());
            assert!(screen(state).contains(warning), "{}", screen(state));
        }
    }

    #[test]
    fn the_pairings_tab_shows_the_name_a_computer_reported_dim_and_after_a_nickname() {
        use crate::devices::Relationship::ControlsThisComputer;
        let mut state = state(80, 24);
        state.tab = Tab::Pairings;
        let mut nicknamed = saved_pairing("c0c0c0c0c0c0", ControlsThisComputer);
        nicknamed.saved.reported_name = Some("den-mac".into());
        nicknamed.nickname = Some("Den".into());
        let mut reporting = saved_pairing("77aa88bb99cc", ControlsThisComputer);
        reporting.saved.reported_name = Some("studio-mac".into());
        reporting.automatic = Some(PAIRED_AT.into());
        state.pairings.items = vec![nicknamed, reporting];
        let screen = screen(&state);
        // What that computer said of itself comes before the time this one saw it pair, and is
        // marked as a name nobody here gave.
        let reported = line_with(&screen, "77aa88bb99cc");
        assert!(reported.contains(" ~studio-mac "), "{reported}");
        assert!(!reported.contains("Viewer paired"), "{reported}");
        let buffer = draw(&state);
        assert!(modifier_of(&buffer, "~studio-mac").contains(Modifier::DIM));
        let nicknamed = line_with(&screen, "c0c0c0c0c0c0");
        assert!(nicknamed.contains(" Den "), "{nicknamed}");
        assert!(!nicknamed.contains("den-mac"), "{nicknamed}");
        assert!(!modifier_of(&buffer, "Den ").contains(Modifier::DIM));
    }

    #[test]
    fn a_paired_lan_computer_shows_under_the_name_of_its_pairing_on_the_devices_tab() {
        let mut state = state(100, 24);
        named_pairings(&mut state);
        // The saved pairing answered on this network, so its row is the first of Local.
        state.devices.selected = 0;
        let screen = screen(&state);
        // Once in the list, in place of the address, and once as the title of the detail pane.
        assert_eq!(screen.matches("Den iMac").count(), 2, "{screen}");
        assert!(line_with(&screen, "╭ Den iMac").contains("╮"), "{screen}");
        // The address stays where it says what it is.
        assert!(line_with(&screen, "Address").contains("192.0.2.9"));
        // Nobody typed that name, so it is dim in the pane's title and in the list; a
        // nickname is not.
        let (title, listed) = ("Den iMac ─", "Den iMac  ");
        let drawn = draw(&state);
        for needle in [title, listed] {
            assert!(
                modifier_of(&drawn, needle).contains(Modifier::DIM),
                "{needle}"
            );
        }
        state.pairings.items[2].nickname = Some("Den iMac".into());
        let drawn = draw(&state);
        for needle in [title, listed] {
            assert!(
                !modifier_of(&drawn, needle).contains(Modifier::DIM),
                "{needle}"
            );
        }
    }

    #[test]
    fn the_name_card_shows_the_pairing_what_was_typed_and_its_keys() {
        const CLOSES: &str = "Closes by itself after a minute";
        let kept = [
            "Esc or empty keeps the automatic name",
            "Esc keep automatic name",
            CLOSES,
        ];
        let unnamed = [
            "Esc or empty leaves it unnamed",
            "Esc leave unnamed",
            CLOSES,
        ];
        let (host, viewer) = ("Name this computer", "Name the computer that just paired");
        let joined = |has_automatic| Naming::JoinedHost { has_automatic };
        let paired = |has_automatic| Naming::PairedViewer { has_automatic };
        let asked = ["empty clears the name", "Esc cancel", "computer only"];
        let (keeps, leaves) = ("Enter keep", "Enter leave unnamed");
        // The title, what the card says of leaving it, the key hint under it, for a card
        // that opened by itself that it will not stay, and the hint for Enter on a name
        // nobody typed: nothing is kept where the pairing has no automatic name.
        let cases = [
            (Naming::Asked, "Name this pairing", asked, keeps),
            (joined(true), host, kept, keeps),
            (joined(false), host, unnamed, leaves),
            (paired(true), viewer, kept, keeps),
            (paired(false), viewer, unnamed, leaves),
        ];
        for ((width, height), (occasion, title, words, enter)) in [(80, 24), (60, 16)]
            .into_iter()
            .flat_map(|size| cases.map(|case| (size, case)))
        {
            let mut state = state(width, height);
            state.tab = Tab::Pairings;
            state.overlay = Some(Overlay::Name(NameCard {
                id: "18d8d129deb1".into(),
                relationship: "can control this computer".into(),
                input: "Stud".into(),
                is_edited: true,
                suggested: Some("Studio".into()),
                has_saved_name: true,
                shows_reported: false,
                occasion,
                closes_at: None,
                guard_until: None,
            }));
            let screen = screen(&state);
            let always = [
                "18d8d129deb1 · can control this computer",
                "Name: Stud",
                "Enter save",
                title,
            ];
            for needle in always.into_iter().chain(words) {
                assert!(screen.contains(needle), "{needle:?} missing:\n{screen}");
            }
            let closes_by_itself = occasion != Naming::Asked;
            assert_eq!(screen.contains(CLOSES), closes_by_itself, "{occasion:?}");
            assert!(screen.contains("Enter saves ·"), "{screen}");

            // While the field holds the automatic name it was given, Enter saves nothing:
            // the card says what it does instead, and the key hint no longer says "save".
            if let Some(Overlay::Name(card)) = &mut state.overlay {
                card.input = "Studio".into();
            }
            let screen = self::screen(&state);
            let enters = if closes_by_itself {
                "Enter, Esc or empty"
            } else {
                "Enter keeps it automatic ·"
            };
            let untyped = ["Name: Studio", enters, enter, title];
            for needle in untyped.into_iter().chain(words) {
                assert!(screen.contains(needle), "{needle:?} missing:\n{screen}");
            }
            assert!(!screen.contains("Enter save"), "{screen}");
            assert_eq!(screen.contains(keeps), enter == keeps, "{screen}");

            // Over an empty field of a card that opened by itself, Enter does what leaving
            // does, and the key hint says that and not "save".
            if let Some(Overlay::Name(card)) = &mut state.overlay {
                card.input.clear();
            }
            let screen = self::screen(&state);
            let hint = screen.lines().last().unwrap_or_default();
            assert_eq!(hint.contains(enter), closes_by_itself, "{hint}");
            assert!(!hint.contains("Enter save"), "{hint}");
        }

        // The card of `n` over a field that is empty as it opened: Enter clears nothing
        // there, so the card says what does. Over a pairing without a saved name nothing
        // does, and the card offers no clearing at all, whatever the field holds.
        let asked = |input: &str, is_edited, has_saved_name| {
            let mut state = state(60, 16);
            state.overlay = Some(Overlay::Name(NameCard {
                id: "18d8d129deb1".into(),
                relationship: "can control this computer".into(),
                input: input.into(),
                is_edited,
                suggested: None,
                has_saved_name,
                shows_reported: false,
                occasion: Naming::Asked,
                closes_at: None,
                guard_until: None,
            }));
            screen(&state)
        };
        let screen = asked("", false, true);
        assert!(screen.contains("Ctrl+U, Enter clears it"), "{screen}");
        assert!(!screen.contains("empty clears the name"), "{screen}");
        for (input, is_edited) in [("", false), ("Stud", true)] {
            let screen = asked(input, is_edited, false);
            assert!(screen.contains("Enter saves a typed name"), "{screen}");
            assert!(!screen.contains("clears"), "{screen}");
        }
        // The key hint under the card offers Enter only where Enter does something: it saves
        // what was typed, and on a field the person emptied it clears a saved name. On a
        // field that is empty as it opened, and where no name is saved, it changes nothing.
        let hints = |input: &str, is_edited, has_saved_name| {
            let screen = asked(input, is_edited, has_saved_name);
            screen.lines().last().unwrap_or_default().trim().to_owned()
        };
        for has_saved_name in [true, false] {
            assert_eq!(hints("", false, has_saved_name), "Esc cancel");
            let typed = hints("Stud", true, has_saved_name);
            assert_eq!(typed, "Enter save · Esc cancel");
        }
        assert_eq!(hints("", true, true), "Enter clear · Esc cancel");
        assert_eq!(hints("", true, false), "Esc cancel");
    }

    #[test]
    fn a_name_card_over_the_name_a_computer_reported_says_that_it_keeps_that_name() {
        // Leaving the card keeps the name that computer reported, which the notice after it and
        // `rdx devices` call reported and not automatic: the card's words must agree.
        let card = |occasion, input: &str, has_saved_name| {
            let mut state = state(60, 16);
            state.overlay = Some(Overlay::Name(NameCard {
                id: "18d8d129deb1".into(),
                relationship: "can control this computer".into(),
                input: input.into(),
                is_edited: input != "studio-mac",
                suggested: Some("studio-mac".into()),
                has_saved_name,
                shows_reported: true,
                occasion,
                closes_at: None,
                guard_until: None,
            }));
            screen(&state)
        };
        let paired = Naming::PairedViewer {
            has_automatic: true,
        };
        let cases = [
            (
                card(paired, "studio-mac", false),
                "Enter, Esc or empty keeps the reported name",
            ),
            (
                card(paired, "Den", false),
                "Enter saves · Esc or empty keeps the reported name",
            ),
            (
                card(Naming::Asked, "studio-mac", false),
                "Enter keeps the reported name",
            ),
            (
                card(Naming::Asked, "studio-mac", true),
                "Enter keeps the reported name ·",
            ),
        ];
        for (screen, needle) in cases {
            assert!(screen.contains(needle), "{needle:?} missing:\n{screen}");
            assert!(!screen.contains("automatic"), "{screen}");
        }
        let hint = card(paired, "studio-mac", false);
        let hint = hint.lines().last().unwrap_or_default().trim().to_owned();
        assert_eq!(hint, "Enter keep · Esc keep reported name");
    }

    #[test]
    fn the_forget_card_names_the_pairing_in_its_title() {
        let mut state = state(80, 24);
        state.overlay = Some(Overlay::Confirm(ConfirmCard {
            title: "Forget Studio (18d8…)?".into(),
            detail: Some("18d8d129deb1 (host this computer joins)".into()),
            lines: vec!["Pairing it again needs a new code.".into()],
            argv: Vec::new(),
            label: "forget 18d8d129deb1".into(),
            reload: Reload::Pairings,
            selected: ConfirmCard::CANCEL,
            guard_until: None,
        }));
        let screen = screen(&state);
        assert!(screen.contains("Forget Studio (18d8…)?"), "{screen}");
        // The id is a detail under the name: dim, and above what forgetting means.
        let id = "18d8d129deb1 (host this computer joins)";
        let rows: Vec<&str> = screen.lines().collect();
        let at = |needle: &str| rows.iter().position(|row| row.contains(needle));
        assert!(
            at(id) < at("Pairing it again needs a new code."),
            "{screen}"
        );
        assert!(modifier_of(&draw(&state), id).contains(Modifier::DIM));
        let body = modifier_of(&draw(&state), "Pairing it again");
        assert!(!body.contains(Modifier::DIM));
    }

    #[test]
    fn the_doctor_tab_shows_its_rows_and_says_what_doctor_does_not_check() {
        for (width, height) in [(80, 24), (60, 16)] {
            let mut state = state(width, height);
            state.tab = Tab::Doctor;
            let data = crate::tui::model::DoctorData::from_report(&crate::doctor());
            state.doctor.items = data.rows;
            state.doctor_info = Some(data.info);
            let screen = screen(&state);
            for needle in ["device listing", "diagnostics", "available", "RDX "] {
                assert!(screen.contains(needle), "{needle:?} missing:\n{screen}");
            }
            // The footer wraps, so it is compared without the line breaks and borders.
            let flat: String = screen.split_whitespace().collect::<Vec<_>>().join(" ");
            for needle in [
                "not part of doctor:",
                "Host tab (4)",
                "Devices tab (1) for each device.",
            ] {
                assert!(flat.contains(needle), "{needle:?} missing:\n{screen}");
            }
            for absent in [
                "not implemented",
                "unknown",
                "permission checks",
                "authenticated readiness",
            ] {
                assert!(!screen.contains(absent), "{absent:?} shown:\n{screen}");
            }
        }
    }

    #[test]
    fn the_help_card_lists_the_keys_and_changes_the_footer() {
        let mut state = state(80, 24);
        state.overlay = Some(Overlay::Help);
        let screen = screen(&state);
        for needle in [
            "Help", "Ctrl+C", "Esc", "refresh", "Mouse", "/", "log", "forget", "Host tab",
        ] {
            assert!(screen.contains(needle), "{needle:?} missing:\n{screen}");
        }
        assert!(screen.contains("Esc close"));
        let has_firewall_key = cfg!(all(target_os = "windows", feature = "windows-host-catalog"));
        assert_eq!(screen.contains("firewall"), has_firewall_key);
    }

    #[test]
    fn the_footer_asks_for_a_second_press_and_never_advertises_unbound_keys() {
        let mut state = state(80, 24);
        state.tab = Tab::Host;
        let plain = screen(&state);
        assert!(!plain.contains("Press again to quit"));
        assert!(!plain.contains("Enter"));
        state.quit_armed_at = Some(Instant::now());
        assert!(screen(&state).contains("Press again to quit"));
    }

    #[test]
    fn the_armed_footer_warns_that_a_command_is_still_running() {
        let mut state = state(100, 24);
        state.quit_armed_at = Some(Instant::now());
        state.running = Some(RunningCommand {
            label: "host detach".into(),
            reload: Reload::Host,
        });
        assert!(screen(&state).contains("A command is still running. Press again to quit anyway."));
    }

    #[test]
    fn a_small_terminal_gets_a_card_instead_of_a_broken_layout() {
        for (width, height) in [(59, 24), (80, 15), (20, 5)] {
            let screen = screen(&state(width, height));
            assert!(
                screen.contains("too small") || width < 40,
                "{width}x{height}:\n{screen}"
            );
            assert!(!screen.contains("Synthetic host"), "{width}x{height}");
        }
        assert!(screen(&state(59, 24)).contains("60x16"));
    }

    #[test]
    fn the_minimum_size_renders_every_tab() {
        for (tab, needle) in [
            (Tab::Devices, "Synthetic host"),
            (Tab::Pairings, "a1b2c3d4e5f6"),
            (Tab::Doctor, "device listing"),
            (Tab::Host, "Not hosting"),
        ] {
            let mut state = state(60, 16);
            state.tab = tab;
            let screen = screen(&state);
            assert!(screen.contains(needle), "{tab:?}:\n{screen}");
            assert!(screen.contains("Ctrl+C"), "{tab:?}:\n{screen}");
        }
    }

    #[test]
    fn hostile_text_from_the_network_renders_inert() {
        let hostile = "evil\u{1b}[31mred\u{202e}rtl\u{7}\r\n";
        let mut state = state(80, 24);
        state.devices.items[0].name = hostile.into();
        state.devices.items[0].addresses = vec![hostile.into()];
        state.devices.items[0].host.as_mut().unwrap().listener = hostile.into();
        state.warnings = vec![hostile.into()];
        state.nearby = vec![nearby(hostile, NearbyTrust::Unverified, 9)];
        state.pairings.items[0].id = hostile.into();
        state.pairings.items[0].nickname = Some(hostile.into());
        state.pairings.items[0].address = Some(hostile.into());
        state.notice = Some(notice(hostile));
        state.log.push_front(LogEntry {
            label: hostile.into(),
            has_succeeded: true,
            lines: vec![hostile.into()],
        });
        let mut info = host_info(HostLifetime::Native {});
        info.listener = hostile.into();
        info.endpoints = vec![("LAN", hostile.into())];
        state.host = HostStatus::Hosting(Box::new(info));
        for tab in Tab::ALL {
            state.tab = tab;
            let buffer = draw(&state);
            for row in rows(&buffer) {
                assert!(
                    !row.chars()
                        .any(|c| c.is_control() || ('\u{202a}'..='\u{202e}').contains(&c)),
                    "{tab:?}: {row:?}"
                );
            }
        }
        state.tab = Tab::Devices;
        assert!(screen(&state).contains("evil[31mredrtl"));
        state.overlay = Some(Overlay::Log(LogView { scroll: 0 }));
        for row in rows(&draw(&state)) {
            assert!(!row.chars().any(char::is_control), "{row:?}");
        }
        assert!(screen(&state).contains("evil[31mredrtl"));
    }

    fn notice(text: &str) -> crate::tui::state::Notice {
        crate::tui::state::Notice {
            text: text.into(),
            tone: Tone::Good,
            expires: Instant::now(),
            is_lan_answer: false,
        }
    }

    fn host_info(lifetime: HostLifetime) -> HostInfo {
        HostInfo::new(
            "a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1",
            &HostSnapshot {
                endpoints: vec![
                    HostEndpoint {
                        transport: HostTransport::Lan,
                        address: "192.0.2.20:49379".parse().unwrap(),
                    },
                    HostEndpoint {
                        transport: HostTransport::Tailscale,
                        address: "198.51.100.7:49379".parse().unwrap(),
                    },
                ],
                pairing: PairingAvailability::Open,
                listener: "listening".into(),
                screen_capture: "granted".into(),
                accessibility: "granted".into(),
                event_posting: "not_granted".into(),
                desktop: "verification_pending".into(),
                occupancy: "vacant".into(),
                ..HostSnapshot::default()
            },
            Some(lifetime),
        )
    }

    /// The key hint of a start where no host runs: Linux has no background start.
    const START_HINT: &str = if cfg!(target_os = "linux") {
        "h host here"
    } else {
        "s start"
    };

    fn hosting(state: &mut State, lifetime: HostLifetime) {
        state.host = HostStatus::Hosting(Box::new(host_info(lifetime)));
    }

    #[test]
    fn the_prompt_bar_is_always_there_and_the_palette_lists_matching_commands() {
        let mut state = state(80, 24);
        let idle = screen(&state);
        assert!(line_with(&idle, "›").contains("Type / for commands"));
        state.overlay = Some(Overlay::Palette(PaletteState {
            input: "ho".into(),
            selected: 1,
        }));
        let open = screen(&state);
        assert!(line_with(&open, "›").contains("/ho"));
        for needle in ["host down", "Commands"] {
            assert!(open.contains(needle), "{needle:?} missing:\n{open}");
        }
        // The list holds eight rows at this size; `/host detach` ranks below them for "ho".
        assert!(open.contains("host lan"), "{open}");
        assert!(open.contains("Turn LAN hosting on or off"), "{open}");
        // Listed only where the interface can host by itself.
        assert_eq!(open.contains("host up"), crate::tui::foreground::CAN_START);
        assert!(!open.contains("join"));

        state.overlay = Some(Overlay::Palette(PaletteState {
            input: "zzzz".into(),
            selected: 0,
        }));
        assert!(screen(&state).contains("No matching command"));

        state.overlay = Some(Overlay::Palette(PaletteState {
            input: format!("{}the-end", "x".repeat(100)),
            selected: 0,
        }));
        let long = screen(&state);
        assert!(
            line_with(&long, "›").contains("…xxx") && line_with(&long, "›").contains("the-end")
        );
    }

    /// A long name gives way before the id, which is what a choice fills in, and before the
    /// way the pairing goes.
    #[test]
    fn the_palette_lists_the_saved_pairings_after_forget_and_name_at_both_sizes() {
        use crate::devices::{Pairing, Relationship, Status};
        let saved = |id: &str, relationship, name: &str| {
            PairingRow::from_pairing(&Pairing {
                id: id.into(),
                relationship,
                status: Status::Paired,
                address: None,
                name: Some(name.into()),
                name_kind: None,
                reported_name: None,
                handle: None,
            })
        };
        for (width, height) in [(80, 24), (60, 16)] {
            let mut state = state(width, height);
            let long = "Synthetic den with a name of forty chars";
            state.pairings.items = vec![
                saved("a1b2c3d4e5f6", Relationship::JoinableHost, "Studio"),
                saved("77aa88bb99cc", Relationship::ControlsThisComputer, long),
            ];
            for command in ["forget ", "name "] {
                state.overlay = Some(Overlay::Palette(PaletteState {
                    input: command.into(),
                    selected: 1,
                }));
                let open = screen(&state);
                let size = format!("{width}x{height} {command:?}:\n{open}");
                assert!(open.contains("Saved pairings"), "{size}");
                let first = line_with(&open, "a1b2c3d4e5f6");
                assert!(
                    first.contains("Studio") && first.contains("joined host"),
                    "{size}"
                );
                let second = line_with(&open, "77aa88bb99cc");
                assert!(second.contains("▸") && !first.contains("▸"), "{size}");
                assert!(second.contains("Synthetic den"), "{size}");
                assert!(second.contains("controls this"), "{size}");
                let hints = line_with(&open, "Esc close");
                assert!(hints.contains("Tab fill in id"), "{size}");
                assert!(hints.contains("Enter fill in id"), "{size}");
                assert!(line_with(&open, "›").contains(command.trim_end()), "{size}");
            }
            // On the command alone the card still lists commands, and the hint says that
            // Enter goes on to the pairings, which is where its row leads.
            state.overlay = Some(Overlay::Palette(PaletteState {
                input: "forget".into(),
                selected: 0,
            }));
            let bare = screen(&state);
            assert!(bare.contains("Commands"), "{bare}");
            let hints = line_with(&bare, "Esc close");
            assert!(hints.contains("Enter list pairings"), "{bare}");
            // What is typed narrows the list, and an id that is typed is run by Enter. A
            // highlight left past the rows that fit is drawn on the last of them.
            state.overlay = Some(Overlay::Palette(PaletteState {
                input: "forget a1b2".into(),
                selected: 1,
            }));
            let narrowed = screen(&state);
            assert!(
                line_with(&narrowed, "a1b2c3d4e5f6").contains("▸"),
                "{narrowed}"
            );
            assert!(!narrowed.contains("77aa88bb99cc"), "{narrowed}");
            assert!(line_with(&narrowed, "Esc close").contains("Enter run"));
        }
    }

    #[test]
    fn the_palette_marks_the_selected_command() {
        let mut state = state(80, 24);
        state.overlay = Some(Overlay::Palette(PaletteState {
            input: String::new(),
            selected: 1,
        }));
        let open = screen(&state);
        assert!(line_with(&open, "/devices").contains("▸"), "{open}");
        assert!(!line_with(&open, "/refresh").contains("▸"));
    }

    /// A command's row is where the palette says what the command takes. Cut short, the row
    /// of `/host access snippet` did not list `--all`, the only way to the lines for every
    /// device, at any size. So no usage is cut, down to the smallest window.
    #[test]
    fn the_palette_shows_the_usage_of_every_command_whole_at_both_sizes() {
        use crate::tui::palette;
        for (width, height) in [(80, 24), (60, 16)] {
            let mut state = state(width, height);
            for entry in palette::matches("") {
                let found = palette::matches(entry.name);
                let selected = found.iter().position(|found| found.name == entry.name);
                state.overlay = Some(Overlay::Palette(PaletteState {
                    input: entry.name.into(),
                    selected: selected.expect("a command is found by its name"),
                }));
                let usage = match entry.arg {
                    Some(arg) => format!("▸/{} {arg} ", entry.name),
                    None => format!("▸/{} ", entry.name),
                };
                let open = screen(&state);
                assert!(open.contains(&usage), "{width}x{height} {usage:?}:\n{open}");
            }
        }
    }

    #[test]
    fn the_notice_strip_shows_a_running_command_then_the_result() {
        let mut state = state(80, 24);
        state.running = Some(RunningCommand {
            label: "host detach".into(),
            reload: Reload::Host,
        });
        assert!(screen(&state).contains("Running: host detach"));
        state.running = None;
        state.notice = Some(notice("Forgot host a1b2c3d4e5f6."));
        assert!(screen(&state).contains("Forgot host a1b2c3d4e5f6."));
    }

    /// A Windows background start, and `/host allow-firewall`, can raise Windows' consent
    /// prompt for RDX's firewall rules while it runs, and the line in which the command says so
    /// shows only once it ends: the running line says it, whole, at every size.
    #[cfg(all(target_os = "windows", feature = "windows-host-catalog"))]
    #[test]
    fn a_command_that_may_add_firewall_rules_says_while_it_runs_that_windows_may_ask() {
        const MAY_ASK: &str =
            "Windows may ask for administrator approval to add RDX's firewall rules.";
        let running = |width, height, label: &str| {
            let mut state = state(width, height);
            state.running = Some(RunningCommand {
                label: label.into(),
                reload: Reload::Host,
            });
            screen(&state)
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        };
        for (width, height) in [(80, 24), (60, 16)] {
            for label in ["host detach", "host daemon", "host allow-firewall"] {
                let shown = running(width, height, label);
                assert!(
                    shown.contains(&format!("Running: {label}… {MAY_ASK}")),
                    "{shown}"
                );
            }
        }
        assert!(!running(80, 24, "host down").contains("administrator approval"));
    }

    #[test]
    fn a_confirmation_card_shows_its_choices_with_the_selection_marked() {
        let mut state = state(80, 24);
        state.overlay = Some(Overlay::Confirm(ConfirmCard {
            title: "Stop hosting?".into(),
            detail: None,
            lines: vec!["Stops RDX hosting on this computer.".into()],
            argv: vec!["host".into(), "down".into()],
            label: "host down".into(),
            reload: Reload::Host,
            selected: ConfirmCard::CANCEL,
            guard_until: None,
        }));
        let card = screen(&state);
        for needle in ["Stop hosting?", "Stops RDX hosting", "Confirm", "Cancel"] {
            assert!(card.contains(needle), "{needle:?} missing:\n{card}");
        }
        assert!(line_with(&card, "Cancel").contains("› Cancel"));
        assert!(!line_with(&card, "Confirm").contains("›"));
        assert!(card.contains("Esc cancel") && card.contains("y confirm"));
        if let Some(Overlay::Confirm(open)) = &mut state.overlay {
            open.selected = ConfirmCard::CONFIRM;
        }
        assert!(line_with(&screen(&state), "Confirm").contains("› Confirm"));
    }

    #[test]
    fn the_host_tab_in_each_state() {
        let mut state = state(80, 24);
        state.tab = Tab::Host;

        state.host = HostStatus::NotHosting;
        let idle = screen(&state);
        assert!(idle.contains("Not hosting"));
        assert!(idle.contains(START_HINT));
        // A build that can ask a host for a code says this only about a background host; a
        // Windows build that cannot host shows it always, as its standing explanation.
        assert_eq!(
            idle.contains("No pairing code was requested"),
            cfg!(all(
                target_os = "windows",
                not(feature = "windows-host-catalog")
            ))
        );
        assert!(!idle.contains("192.0.2.20"));

        hosting(&mut state, HostLifetime::Native {});
        let native = screen(&state);
        for needle in [
            "Hosting in the background",
            "Listener",
            "Listening",
            "No one connected",
            "A code is active",
            "Tailscale",
            "198.51.100.7:49379",
            "LAN",
            "192.0.2.20:49379",
        ] {
            assert!(native.contains(needle), "{needle:?} missing:\n{native}");
        }
        // A Windows host reports no permission or desktop state, so it gets no rows for them.
        // Event posting is missing, so Accessibility is not said to be granted.
        for needle in [
            "Screen capture",
            rdx_control::running_control_pane().label(),
            "Not granted",
            "Desktop",
        ] {
            assert_eq!(
                native.contains(needle),
                !cfg!(target_os = "windows"),
                "{needle:?}"
            );
        }

        hosting(
            &mut state,
            HostLifetime::Terminal {
                transfer_ready: false,
            },
        );
        assert!(screen(&state).contains("Hosting in a terminal"));
        hosting(&mut state, HostLifetime::Stopping {});
        assert!(screen(&state).contains("Stopping"));

        state.host = HostStatus::Unreachable("permission denied".into());
        let failed = screen(&state);
        assert!(failed.contains("could not be read") && failed.contains("permission denied"));

        state.host = HostStatus::Checking;
        assert!(screen(&state).contains("Checking"));
    }

    /// The Host tab in one state of the host, with what must and must not be on screen at
    /// every size, and what the tab's own list of keys says where it has room to be seen.
    struct HostKeys {
        arrange: fn(&mut State),
        shown: &'static [&'static str],
        hidden: &'static [&'static str],
        listed: &'static [&'static str],
    }

    fn assert_host_keys(name: &str, keys: &HostKeys) {
        for (width, height) in [(100, 40), (80, 24), (60, 16)] {
            let mut state = state(width, height);
            state.tab = Tab::Host;
            state.has_read_lan_hosting = true;
            (keys.arrange)(&mut state);
            let screen = screen(&state);
            let at = format!("{name} at {width}x{height}:\n{screen}");
            for needle in keys.shown {
                assert!(screen.contains(needle), "{needle:?} missing, {at}");
            }
            for needle in keys.hidden {
                assert!(!screen.contains(needle), "{needle:?} shown, {at}");
            }
            for needle in keys.listed.iter().filter(|_| height == 40) {
                assert!(screen.contains(needle), "{needle:?} missing, {at}");
            }
        }
    }

    #[cfg(any(
        target_os = "macos",
        target_os = "linux",
        all(target_os = "windows", feature = "windows-host-catalog")
    ))]
    fn own_host(state: &mut State) {
        use crate::tui::host_status::HostMode;
        let mut info = host_info(HostLifetime::Native {});
        info.mode = HostMode::Interface;
        state.host = HostStatus::Hosting(Box::new(info));
        state.foreground = crate::tui::state::Foreground::Hosting { run: 1 };
        state.own_host_moves = crate::tui::foreground::CAN_MOVE_TO_BACKGROUND;
    }

    const STARTS: [&str; 5] = [
        "start hosting in the background",
        "host from this interface until",
        "s start",
        "h host here",
        "s background",
    ];

    #[test]
    fn a_background_host_is_offered_a_stop_and_no_start() {
        let keys = HostKeys {
            arrange: |state| hosting(state, HostLifetime::Native {}),
            shown: &["Hosting in the background", "x stop"],
            hidden: &STARTS,
            listed: &[
                "stop hosting",
                "host at every sign-in",
                "remove sign-in startup",
            ],
        };
        assert_host_keys("background", &keys);
        // Only macOS and Linux can ask a background host for a code.
        let mut state = state(80, 24);
        state.tab = Tab::Host;
        hosting(&mut state, HostLifetime::Native {});
        let can_ask = cfg!(any(target_os = "macos", target_os = "linux"));
        assert_eq!(screen(&state).contains("c code"), can_ask);
    }

    #[test]
    fn no_host_is_offered_a_start_and_nothing_that_needs_a_host() {
        let keys = HostKeys {
            arrange: |state| state.host = HostStatus::NotHosting,
            shown: &["Not hosting", "s start"],
            hidden: &[
                "x stop",
                "stop hosting",
                "c code",
                "show a pairing code",
                "s background",
            ],
            listed: &["start hosting in the background", "host at every sign-in"],
        };
        assert_host_keys("not hosting", &keys);
    }

    #[cfg(any(
        target_os = "macos",
        target_os = "linux",
        all(target_os = "windows", feature = "windows-host-catalog")
    ))]
    #[test]
    fn a_host_started_here_is_offered_a_stop_and_a_code_and_no_second_start() {
        let keys = HostKeys {
            arrange: own_host,
            shown: &["Hosting from this interface", "x stop", "c code"],
            hidden: &[
                "start hosting in the background",
                "host from this interface until",
                "s start",
                "h host here",
            ],
            listed: &["stop hosting", "show a pairing code"],
        };
        assert_host_keys("own", &keys);
        // Only a macOS host can be handed to the background while it runs.
        let mut state = state(100, 40);
        state.tab = Tab::Host;
        own_host(&mut state);
        let can_move = crate::tui::foreground::CAN_MOVE_TO_BACKGROUND;
        assert_eq!(
            screen(&state).contains("move hosting to the background"),
            can_move
        );
        assert_eq!(screen(&state).contains("s background"), can_move);
    }

    /// It is stopped from here and, where a host has the LAN hosting setting, follows that
    /// setting like any other host. Its code and its startup are its terminal's.
    #[test]
    fn a_host_in_another_terminal_is_offered_a_stop_and_told_where_its_code_is() {
        let terminal = |state: &mut State| {
            let transfer_ready = false;
            hosting(state, HostLifetime::Terminal { transfer_ready });
        };
        let keys = HostKeys {
            arrange: terminal,
            shown: &[
                "Hosting in a terminal",
                "x stop",
                #[cfg(target_os = "macos")]
                "L LAN",
            ],
            hidden: &[
                "s start",
                "h host here",
                "c code",
                "d startup",
                "s background",
                "host at every sign-in",
            ],
            listed: &["stop hosting", "its pairing code"],
        };
        assert_host_keys("terminal", &keys);
    }

    #[test]
    fn a_host_that_is_stopping_is_offered_no_key_and_the_tab_says_why() {
        let keys = HostKeys {
            arrange: |state| hosting(state, HostLifetime::Stopping {}),
            shown: &["Stopping"],
            hidden: &[
                "x stop",
                "stop hosting",
                "s start",
                "h host here",
                "c code",
                "d startup",
                "host at every sign-in",
            ],
            listed: &["The host is stopping."],
        };
        assert_host_keys("stopping", &keys);
    }

    /// The rows inside the card that fills the body, without the key hints under it, each run
    /// of spaces as one.
    fn card_words(state: &State) -> String {
        let screen = screen(state);
        let inside = screen.lines().filter(|line| line.starts_with('│'));
        let words = inside.map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "));
        words.collect::<Vec<_>>().join("\n")
    }

    /// Every key that applies to the host is in the Host tab's own card, by its words there or
    /// by the shorter ones of the key hints.
    fn assert_keys_in_card(state: &State) -> String {
        let card = card_words(state);
        let actions = crate::tui::host_actions::host_actions(state);
        assert!(!actions.keys.is_empty());
        for action in &actions.keys {
            let is_named = |words: &str| card.contains(&format!("{} {words}", action.key));
            let size = state.size;
            assert!(
                is_named(action.label) || is_named(action.hint),
                "{} missing at {size}:\n{card}",
                action.key
            );
        }
        card
    }

    #[test]
    fn the_host_tab_keeps_its_keys_in_the_card_at_the_common_and_the_smallest_size() {
        for (width, height) in [(80, 24), (60, 16)] {
            let mut state = state(width, height);
            state.tab = Tab::Host;
            state.has_read_lan_hosting = true;
            let idle = assert_keys_in_card(&state);
            assert!(idle.contains("Status ◌ Not hosting"), "{idle}");

            // A host with more endpoints than the window has rows for.
            let mut info = host_info(HostLifetime::Native {});
            let address = |index: usize| format!("192.0.2.{}:49379", 20 + index);
            info.endpoints = (0..10).map(|index| ("LAN", address(index))).collect();
            state.host = HostStatus::Hosting(Box::new(info));
            let many = assert_keys_in_card(&state);
            for needle in ["Hosting in the background", "Occupancy", "Pairing"] {
                assert!(many.contains(needle), "{needle:?} missing:\n{many}");
            }
            if height == 24 {
                assert!(many.contains(&address(0)), "{many}");
                let shown = (0..10).filter(|index| many.contains(&address(*index)));
                let counted = format!("… and {} more", 10 - shown.count());
                let is_whole = many.contains(&address(9));
                assert!(
                    is_whole || many.contains(&counted),
                    "{counted:?} missing:\n{many}"
                );
            }
        }
    }

    #[cfg(any(
        target_os = "macos",
        target_os = "linux",
        all(target_os = "windows", feature = "windows-host-catalog")
    ))]
    #[test]
    fn a_host_started_here_keeps_its_keys_and_its_newest_report_in_the_card() {
        let reported = |number: usize| format!("synthetic report {number}.");
        for (width, height) in [(80, 24), (60, 16)] {
            let mut state = state(width, height);
            state.tab = Tab::Host;
            state.has_read_lan_hosting = true;
            own_host(&mut state);
            state.foreground_lines = (0..8).map(reported).map(plain).collect();
            let card = assert_keys_in_card(&state);
            assert!(card.contains("Hosting from this interface"), "{card}");
            assert!(card.contains(&reported(7)) || height == 16, "{card}");
        }
    }

    /// The start reports a line once, and LAN hosting can be switched while the host runs.
    /// The tab draws no reported line that the host has made false since: beside a host
    /// that listens on this network, not the one that says to press `L` "to turn it on".
    #[cfg(any(
        target_os = "macos",
        target_os = "linux",
        all(target_os = "windows", feature = "windows-host-catalog")
    ))]
    #[test]
    fn the_host_tab_leaves_out_a_reported_line_about_lan_hosting_that_is_no_longer_so() {
        use crate::tui::state::LanClaim;
        let mut state = state(100, 30);
        state.tab = Tab::Host;
        state.has_read_lan_hosting = true;
        own_host(&mut state);
        let reported = |text: &str, claim| ReportedLine {
            text: text.into(),
            lan: Some(claim),
        };
        state.foreground_lines = vec![
            reported(
                "LAN hosting is off. Press L on the Host tab to turn it on.",
                LanClaim::Off,
            ),
            reported(
                "  This network:            rdx join 192.0.2.20",
                LanClaim::On,
            ),
        ];
        let shown = screen(&state);
        assert!(shown.contains("This network:"), "{shown}");
        assert!(!shown.contains("to turn it on"), "{shown}");
    }

    /// The modifiers of the first cell of `needle`, which must be on screen in full.
    fn modifier_of(buffer: &Buffer, needle: &str) -> Modifier {
        let found = rows(buffer).into_iter().enumerate().find_map(|(y, row)| {
            let before = row.split(needle).next().filter(|_| row.contains(needle))?;
            Some((before.chars().count() as u16, y as u16))
        });
        let position = found.unwrap_or_else(|| panic!("{needle:?} not on screen"));
        buffer[position].modifier
    }

    // A Windows host reports no desktop state, so its Host tab has no row for it.
    #[cfg(not(target_os = "windows"))]
    fn reporting(state: &mut State, change: impl FnOnce(&mut HostSnapshot)) {
        let mut snapshot = HostSnapshot {
            listener: "listening".into(),
            screen_capture: "granted".into(),
            accessibility: "granted".into(),
            event_posting: "granted".into(),
            desktop: "verification_pending".into(),
            pairing: PairingAvailability::Closed,
            ..HostSnapshot::default()
        };
        change(&mut snapshot);
        let info = HostInfo::new("a1a1", &snapshot, Some(HostLifetime::Native {}));
        state.host = HostStatus::Hosting(Box::new(info));
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn an_idle_host_reads_as_idle_and_a_failed_one_stands_out() {
        for (width, height) in [(80, 24), (60, 16)] {
            let mut state = state(width, height);
            state.tab = Tab::Host;
            reporting(&mut state, |_| {});
            let idle = draw(&state);
            let shown = rows_of(&idle);
            assert!(!shown.contains("pending"), "{shown}");
            assert!(line_with(&shown, "Desktop").contains("Idle (not captured yet)"));
            assert!(line_with(&shown, "Occupancy").contains("No one connected"));
            // The short window has no room for the Pairing row under the note about codes.
            if height == 24 {
                assert!(line_with(&shown, "Pairing   ").contains("Ready (no code active)"));
            }
            assert!(modifier_of(&idle, "Idle (not captured yet)").contains(Modifier::DIM));

            reporting(&mut state, |snapshot| {
                snapshot.desktop = "operation_failed".into();
                snapshot.screen_capture = "not_granted".into();
            });
            let failed = draw(&state);
            let shown = rows_of(&failed);
            assert!(line_with(&shown, "Screen capture").contains("Not granted"));
            assert!(modifier_of(&failed, "Capture or input failed").contains(Modifier::BOLD));
            assert!(modifier_of(&failed, "Not granted").contains(Modifier::BOLD));
        }
    }

    /// The host card says the guest links the running host says it holds, and whether a guest
    /// is in, only while it holds one.
    #[cfg(not(target_os = "windows"))]
    #[test]
    fn the_host_card_says_its_guest_links_only_while_the_host_holds_one() {
        use rdx_control::guest::{GuestLinks, GuestPresence};
        let mut state = state(80, 24);
        state.tab = Tab::Host;
        reporting(&mut state, |_| {});
        assert!(!rows_of(&draw(&state)).contains("Guest links"));
        reporting(&mut state, |snapshot| {
            snapshot.guest_links = Some(GuestLinks {
                live: 1,
                guest: Some(GuestPresence {
                    input: false,
                    sound: true,
                }),
            });
        });
        let shown = rows_of(&draw(&state));
        assert!(
            line_with(&shown, "Guest links")
                .contains("1 live; a guest sees this screen and may hear its sound"),
            "{shown}"
        );
    }

    #[test]
    fn the_detail_pane_words_a_remote_host_the_same_way() {
        let mut state = state(80, 24);
        let idle = draw(&state);
        let shown = rows_of(&idle);
        assert!(!shown.contains("pending"), "{shown}");
        assert!(line_with(&shown, "Desktop").contains("Idle (not captured yet)"));
        assert!(modifier_of(&idle, "Idle (not captured yet)").contains(Modifier::DIM));

        let host = state.devices.items[0].host.as_mut().unwrap();
        host.desktop = "operation_failed".into();
        host.occupancy = "brand_new\u{1b}_state".into();
        let failed = draw(&state);
        let shown = rows_of(&failed);
        assert!(modifier_of(&failed, "Capture or input failed").contains(Modifier::BOLD));
        assert!(line_with(&shown, "Occupancy").contains("brand new state"));
        assert!(modifier_of(&failed, "brand new state").contains(Modifier::DIM));

        // Half the width: the wording is cut, never the raw value.
        let shown = screen(&self::state(60, 16));
        assert!(!shown.contains("pending"), "{shown}");
    }

    fn host_code_card(state: &mut State, seconds_left: u64) {
        state.overlay = Some(Overlay::HostCode {
            code: Box::new(crate::tui::session::SecretCode(
                rdx_control::client_owner::wire::PairingCode::parse(b"ABCD2345").unwrap(),
            )),
            lan_address: "192.0.2.20".into(),
            expires_at: state.now + std::time::Duration::from_secs(seconds_left),
            shown: crate::tui::state::ShownAnswer(None),
            is_own: false,
            qr: None,
            shows_qr: false,
        });
    }

    #[test]
    fn the_pairing_code_card_shows_the_code_the_address_and_a_countdown() {
        let mut state = state(80, 24);
        state.tab = Tab::Host;
        hosting(&mut state, HostLifetime::Native {});
        host_code_card(&mut state, 118);
        let shown = screen(&state);
        for needle in [
            "Pairing code",
            "On the other computer run:",
            "rdx join 192.0.2.20",
            "Single use. Expires in 1:58.",
            "Esc closes",
        ] {
            assert!(shown.contains(needle), "{needle:?} missing:\n{shown}");
        }
        // The hyphen the host prints between the groups.
        assert!(shown.contains("ABCD-2345"));

        host_code_card(&mut state, 1);
        assert!(screen(&state).contains("Expires in 0:01."));
        host_code_card(&mut state, 120);
        assert!(screen(&state).contains("Expires in 2:00."));
    }

    /// The invitation of the card's code as a QR code. Only a private address can be invited
    /// to, so the fixture builds one from numbers.
    fn qr_invitation() -> Box<crate::tui::session::SecretQr> {
        use rdx_control::invitation::{qr::QrInvitation, Invitation};
        let mut host_key = vec![0x66; 44];
        host_key[..12].copy_from_slice(&[0x30, 0x2a, 0x30, 5, 6, 3, 0x2b, 0x65, 0x70, 3, 0x21, 0]);
        host_key[12] = 0x58;
        let address = std::net::Ipv4Addr::new(10, 0, 0, 10);
        let invitation = Invitation {
            instance: "a".repeat(64).parse().unwrap(),
            nonce: "b".repeat(64),
            pairing_instance: [3; 16],
            address: std::net::SocketAddr::new(address.into(), rdx_control::PUBLIC_PORT),
            host_key,
            code: *b"ABCD2345",
            expires_after_seconds: 120,
        };
        let qr = QrInvitation::from_private(&invitation).unwrap();
        Box::new(crate::tui::session::SecretQr(qr))
    }

    fn qr_card(state: &mut State, wants_qr: bool) {
        host_code_card(state, 90);
        if let Some(Overlay::HostCode { qr, shows_qr, .. }) = &mut state.overlay {
            *qr = Some(qr_invitation());
            *shows_qr = wants_qr;
        }
    }

    /// Rows whose cells are black on bright white, each with how many such cells it has.
    fn inked_rows(buffer: &Buffer) -> Vec<usize> {
        let is_ink = |x, y| {
            let cell: &ratatui::buffer::Cell = &buffer[(x, y)];
            cell.fg == Color::Black && cell.bg == Color::White
        };
        (0..buffer.area.height)
            .map(|y| (0..buffer.area.width).filter(|x| is_ink(*x, y)).count())
            .filter(|cells| *cells > 0)
            .collect()
    }

    #[test]
    fn the_pairing_code_card_draws_its_qr_code_where_it_fits_and_no_theme_repaints_it() {
        let (columns, rows) = qr_invitation().0.dimensions().unwrap();
        // The colourless theme leaves the code's ink as it is too. That the terminal writer
        // then keeps it under `NO_COLOR` is `tui::run`'s part, which no buffer can show.
        for theme in [Theme::resolve(None, None), Theme::resolve(None, Some("1"))] {
            let mut large = state(100, 40);
            large.theme = theme;
            qr_card(&mut large, true);
            let drawn = draw(&large);
            assert_eq!(
                inked_rows(&drawn),
                vec![usize::from(columns); usize::from(rows)]
            );
            let shown = rows_of(&drawn);
            assert!(shown.contains("ABCD-2345") && shown.contains("Expires in 1:30"));
            assert!(shown.contains("q shows the command"), "{shown}");
        }

        // Not asked for, the card is the plain one and says which key shows the QR code.
        let mut plain = state(100, 40);
        qr_card(&mut plain, false);
        let drawn = draw(&plain);
        assert!(inked_rows(&drawn).is_empty());
        assert!(rows_of(&drawn).contains("q shows a QR code"));

        // Asked for where it cannot fit, the card keeps the code and says what it needs.
        let mut small = state(80, 24);
        qr_card(&mut small, true);
        let drawn = draw(&small);
        assert!(inked_rows(&drawn).is_empty());
        let shown = rows_of(&drawn);
        let needed = format!("QR needs a terminal of {}x{}.", columns + 2, rows + 5);
        assert!(shown.contains(&needed), "{shown}");
        assert!(shown.contains("ABCD-2345") && shown.contains("rdx join 192.0.2.20"));
    }

    /// The code-free QR card of a host on Tailscale alone: the route it names and that it
    /// holds no code, around the QR code drawn black on bright white, or the size it needs.
    #[test]
    fn the_code_free_qr_card_draws_its_qr_code_and_says_it_holds_no_code() {
        use crate::tui::tailscale_qr::Card;
        use rdx_control::invitation::qr::{HostQr, TailscaleRoute};
        let mut key = [0x66; 44];
        key[..12].copy_from_slice(&[0x30, 0x2a, 0x30, 5, 6, 3, 0x2b, 0x65, 0x70, 3, 0x21, 0]);
        let tailnet = std::net::Ipv4Addr::new(100, 64, 0, 7);
        let address = std::net::SocketAddr::new(tailnet.into(), rdx_control::PUBLIC_PORT);
        let card = || {
            let route = TailscaleRoute::new(address, Some("studio")).unwrap();
            Box::new(Card {
                qr: HostQr::new(&key, route).unwrap(),
                address: tailnet.to_string(),
                name: Some("studio".into()),
            })
        };
        let (columns, rows) = card().qr.dimensions().unwrap();
        let mut large = state(100, 40);
        large.overlay = Some(Overlay::HostQr(card()));
        let drawn = draw(&large);
        assert_eq!(
            inked_rows(&drawn),
            vec![usize::from(columns); usize::from(rows)]
        );
        let shown = rows_of(&drawn);
        for needle in [
            "Join over Tailscale",
            "Scan this with the RDX app to join",
            "over Tailscale.",
            &format!("studio · {tailnet}"),
            "No pairing code: only a device with",
            "an RDX grant gets in.",
            "Esc closes",
        ] {
            assert!(shown.contains(needle), "{needle:?} missing:\n{shown}");
        }

        let mut small = state(80, 24);
        small.overlay = Some(Overlay::HostQr(card()));
        let drawn = draw(&small);
        assert!(inked_rows(&drawn).is_empty());
        let shown = rows_of(&drawn);
        let needed = format!("QR needs a terminal of {}x{}.", columns + 2, rows + 8);
        assert!(shown.contains(&needed), "{shown}");
        assert!(shown.contains("No pairing code"), "{shown}");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_host_tab_shows_lan_hosting_and_a_host_started_here_that_can_be_kept() {
        use crate::tui::host_status::HostMode;
        use crate::tui::state::{Foreground, HostQuitCard};
        let mut state = state(100, 30);
        state.tab = Tab::Host;
        let idle = screen(&state);
        // Before the first read nothing is known, no fault is claimed, and `L` would be refused.
        assert!(idle.contains("h host here") && !idle.contains("L LAN"));
        assert!(line_with(&idle, "LAN hosting").contains("checking"));
        state.has_read_lan_hosting = true;
        state.lan_running = Some(crate::host_lan::Answer::NoHost);
        let read = screen(&state);
        assert!(read.contains("L LAN"), "{read}");
        assert!(line_with(&read, "LAN hosting").contains("not readable"));
        state.lan_hosting = Some(false);
        assert!(line_with(&screen(&state), "LAN hosting").contains("off at the next start"));
        state.lan_hosting = Some(true);
        assert!(line_with(&screen(&state), "LAN hosting").contains("on at the next start"));

        state.foreground = Foreground::Hosting { run: 1 };
        state.own_host_moves = true;
        let mut info = host_info(HostLifetime::Native {});
        info.mode = HostMode::Interface;
        state.host = HostStatus::Hosting(Box::new(info));
        let owned = screen(&state);
        for needle in [
            "Hosting from this interface",
            "move hosting to the background",
            "s background",
            "c code",
        ] {
            assert!(owned.contains(needle), "{needle:?} missing:\n{owned}");
        }

        let selected = HostQuitCard::CANCEL;
        state.overlay = Some(Overlay::QuitHosting(HostQuitCard { selected }));
        let asked = screen(&state);
        assert!(asked.contains("Keep hosting in the background and quit"));
        assert!(!asked.contains("Available once the host is running."));
        state.foreground = Foreground::Starting { run: 1 };
        assert!(screen(&state).contains("Available once the host is running."));

        // A lease that cannot move (a Windows interface inside a job that could end its host)
        // is offered no move, and the card says why under the choice it does not offer.
        state.foreground = Foreground::Hosting { run: 1 };
        state.own_host_moves = false;
        let kept = screen(&state);
        assert!(
            kept.contains(rdx_words::host::TUI_KEEP_KEPT_IN_JOB),
            "{kept}"
        );
        assert!(
            !kept.contains("Available once the host is running."),
            "{kept}"
        );
        state.overlay = None;
        let tab = screen(&state);
        for needle in ["move hosting to the background", "s background"] {
            assert!(!tab.contains(needle), "{needle:?} shown:\n{tab}");
        }
    }

    /// The line about the media of Tailscale sessions stands directly under the LAN hosting
    /// line, with the key that changes it once the setting has been read. It says what the
    /// running host does about the setting by that host's report, and of a host whose
    /// report has no word on it, that the host does not follow it. The sizes at which no
    /// row is left over for it are held by the tests of the rows that must not give way.
    #[test]
    fn the_media_route_line_stands_under_the_lan_hosting_line_with_its_key() {
        use crate::host_media::Answer;
        use rdx_session::access::media::MediaRoute;
        use rdx_session::access::MediaState;
        let mut state = state(100, 30);
        followed_host(&mut state, Some(crate::host_lan::Answer::Keeps));
        let unread = card_words(&state);
        assert!(unread.contains("│ Tailscale media checking… │"), "{unread}");
        for (saved, running, words) in [
            (
                MediaRoute::InsideTailscale,
                Answer::Follows(MediaState::Inside),
                "kept inside Tailscale",
            ),
            (
                MediaRoute::InsideTailscale,
                Answer::NotFollowed,
                "kept inside, host does not follow",
            ),
            (
                MediaRoute::Any,
                Answer::Unknown,
                "may use LAN, running host not checked",
            ),
        ] {
            state.media_route = Some(saved);
            state.media_running = Some(running);
            let card = card_words(&state);
            let lines: Vec<&str> = card.lines().collect();
            let lan = lines.iter().position(|line| line.contains("LAN hosting"));
            let under = lines[lan.expect("the LAN hosting line") + 1];
            let line = format!("│ Tailscale media {words} · M changes it │");
            assert_eq!(under, line, "{saved:?} {running:?}:\n{card}");
        }
    }

    /// The line about sharing this computer's sound stands directly under the media line,
    /// with the key that changes it once the setting has been read. It says what the running
    /// host does about the setting by that host's report, and of a host whose report has no
    /// word on it, that the host does not follow it.
    #[test]
    fn the_sound_line_stands_under_the_media_line_with_its_key() {
        use crate::host_audio::Answer;
        use rdx_session::access::audio::AudioSetting::{Off, On};
        use rdx_session::access::HostAudio;
        let mut state = state(100, 30);
        followed_host(&mut state, Some(crate::host_lan::Answer::Keeps));
        let unread = card_words(&state);
        assert!(unread.contains("│ Sound checking… │"), "{unread}");
        for (saved, running, words) in [
            (On, Answer::Follows(HostAudio::On), "shared"),
            (Off, Answer::Follows(HostAudio::Off), "not shared"),
            (On, Answer::NotFollowed, "saved on, host does not follow"),
            (Off, Answer::Unknown, "saved off, running host not checked"),
        ] {
            state.sound.saved = Some(saved);
            state.sound.running = Some(running);
            let card = card_words(&state);
            let lines: Vec<&str> = card.lines().collect();
            let media = lines
                .iter()
                .position(|line| line.contains("Tailscale media"));
            let under = lines[media.expect("the media line") + 1];
            let line = format!("│ Sound {words} · A changes it │");
            assert_eq!(under, line, "{saved:?} {running:?}:\n{card}");
        }
    }

    /// On macOS and Windows the direct peer-to-peer row stands directly under the sound line with
    /// its key once read; on Linux, where the host has no direct P2P setting, the row is omitted.
    #[test]
    fn the_p2p_line_stands_under_the_sound_line_where_supported() {
        let mut state = state(100, 30);
        followed_host(&mut state, Some(crate::host_lan::Answer::Keeps));
        let unread = card_words(&state);
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        assert!(!unread.contains("Direct P2P"), "{unread}");
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        {
            use crate::tui::host_p2p::Answer;
            use rdx_session::access::guest_p2p::GuestDirectP2pSetting::{Off, On};
            use rdx_session::access::GuestDirectP2pState;
            assert!(unread.contains("│ Direct P2P checking… │"), "{unread}");
            for (saved, running, words) in [
                (On, Answer::Follows(GuestDirectP2pState::On), "allowed"),
                (
                    Off,
                    Answer::Follows(GuestDirectP2pState::Off),
                    "off (relayed)",
                ),
                (On, Answer::NotFollowed, "saved on, host does not follow"),
                (Off, Answer::Unknown, "saved off, running host not checked"),
            ] {
                state.p2p.saved = Some(saved);
                state.p2p.running = Some(running);
                let card = card_words(&state);
                let lines: Vec<&str> = card.lines().collect();
                let sound = lines.iter().position(|line| line.contains("│ Sound "));
                let under = lines[sound.expect("the sound line") + 1];
                let line = format!("│ Direct P2P {words} · P changes it │");
                assert_eq!(under, line, "{saved:?} {running:?}:\n{card}");
            }
        }
    }

    /// Everything `rdx host status` says of this computer's own host is in the Host tab: with
    /// the words of the command, whether the host starts at sign-in and, of a Windows host,
    /// whether it runs with administrator rights. A line the host's report did not carry
    /// (a macOS host has no token, a build that cannot ask has no startup) is not drawn.
    #[test]
    fn the_host_tab_says_what_the_status_command_says_of_sign_in_startup_and_rights() {
        use crate::own_host::{Elevation, SignIn};
        let flat = |state: &State| {
            let card = card_words(state).replace('│', "");
            card.split_whitespace().collect::<Vec<_>>().join(" ")
        };
        let mut state = state(100, 40);
        followed_host(&mut state, Some(crate::host_lan::Answer::Keeps));
        let with = |state: &mut State, sign_in, elevation| {
            state.host_sign_in = sign_in;
            let HostStatus::Hosting(info) = &mut state.host else {
                panic!("a host that runs");
            };
            info.elevation = elevation;
        };
        let bare = flat(&state);
        assert!(!bare.contains("start at sign-in"), "{bare}");
        assert!(!bare.contains("administrator rights"), "{bare}");
        for (sign_in, words) in [
            (SignIn::On, "It is registered to start at every sign-in."),
            (SignIn::Off, "It is not registered to start at sign-in."),
            (
                SignIn::NeedsApproval,
                "Starting at sign-in waits for approval in System Settings > General > Login Items.",
            ),
            (
                SignIn::Unread,
                "Whether it is registered to start at sign-in could not be read.",
            ),
        ] {
            with(&mut state, sign_in, None);
            let card = flat(&state);
            assert!(card.contains(words), "{words:?} missing:\n{card}");
        }
        for (elevation, words) in [
            (Elevation::Elevated, rdx_words::host::STATUS_ELEVATED),
            (Elevation::NotElevated, rdx_words::host::STATUS_NOT_ELEVATED),
            (Elevation::Unread, rdx_words::host::STATUS_ELEVATION_UNREAD),
        ] {
            with(&mut state, SignIn::NotRead, Some(elevation));
            let card = flat(&state);
            assert!(card.contains(words), "{words:?} missing:\n{card}");
        }
    }

    /// `rdx host status` says whether the installed host starts at sign-in also when no host
    /// runs, so that after `D` the tab says it is not registered. The administrator-rights line
    /// is about a running host's token and stays with a host that runs. (On Windows the keys
    /// still offer a start with administrator rights, which is not that line.)
    #[test]
    fn the_host_tab_says_whether_sign_in_startup_is_registered_also_when_no_host_runs() {
        use crate::own_host::SignIn;
        use rdx_words::host::{STATUS_ELEVATED, STATUS_ELEVATION_UNREAD, STATUS_NOT_ELEVATED};
        for host in [
            HostStatus::NotHosting,
            HostStatus::Unreachable("timed out".into()),
        ] {
            let mut state = state(100, 40);
            state.tab = Tab::Host;
            state.host = host;
            state.host_sign_in = SignIn::Off;
            let card = card_words(&state);
            assert!(
                card.contains("It is not registered to start at sign-in."),
                "{card}"
            );
            let words = card.replace('│', "");
            let words = words.split_whitespace().collect::<Vec<_>>().join(" ");
            for line in [
                STATUS_ELEVATED,
                STATUS_NOT_ELEVATED,
                STATUS_ELEVATION_UNREAD,
            ] {
                assert!(!words.contains(line), "{line:?} in:\n{card}");
            }
        }
    }

    /// The two lines take only rows that nothing else needs: in the smallest window every
    /// key and the host's state stay, and the lines give way.
    #[test]
    fn the_sign_in_and_rights_lines_give_way_in_the_smallest_window() {
        use crate::own_host::{Elevation, SignIn};
        let mut state = state(60, 16);
        followed_host(&mut state, Some(crate::host_lan::Answer::Keeps));
        state.host_sign_in = SignIn::On;
        let HostStatus::Hosting(info) = &mut state.host else {
            panic!("a host that runs");
        };
        info.elevation = Some(Elevation::Elevated);
        let card = assert_keys_in_card(&state);
        assert!(card.contains("Status ● Hosting"), "{card}");
        assert!(!card.contains("registered to start"), "{card}");
    }

    /// The sign-in and rights lines never take a row from the media and sound lines: with one
    /// or two rows to spare those two are shown, as they are without the lines, and the
    /// lines are left out.
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    #[test]
    fn the_sign_in_and_rights_lines_never_take_the_row_of_the_media_and_sound_lines() {
        use crate::own_host::{Elevation, SignIn};
        let shown = |height: u16, sign_in: SignIn| {
            let mut state = state(100, height);
            followed_host(&mut state, Some(crate::host_lan::Answer::Keeps));
            state.host_sign_in = sign_in;
            let HostStatus::Hosting(info) = &mut state.host else {
                panic!("a host that runs");
            };
            info.elevation = (sign_in != SignIn::NotRead).then_some(Elevation::Elevated);
            let card = card_words(&state);
            (
                card.contains("Tailscale media"),
                card.contains("Sound "),
                card.contains("start at every sign-in"),
            )
        };
        let (mut has_spare_row, mut has_lines) = (false, false);
        for height in 14..=40 {
            let (media, sound, _) = shown(height, SignIn::NotRead);
            let (media_with, sound_with, lines) = shown(height, SignIn::On);
            assert_eq!(
                (media, sound),
                (media_with, sound_with),
                "media and sound at {height} rows"
            );
            has_spare_row |= (media || sound) && !lines;
            has_lines |= lines;
        }
        assert!(has_spare_row && has_lines);
    }

    /// The help card is a reference of every key and fits a twenty-row terminal; the sound
    /// key stands on the row of the other Host tab settings, unwrapped.
    #[test]
    fn the_help_card_lists_the_sound_key_beside_the_other_settings() {
        let mut state = state(80, 20);
        state.overlay = Some(Overlay::Help);
        let screen = screen(&state);
        assert!(screen.contains("; sound"), "{screen}");
        assert!(
            screen.contains("click a row or tab, wheel scrolls"),
            "{screen}"
        );
    }

    /// A background host with a viewer, where `running` is what that host is taken to do
    /// about the saved LAN hosting setting.
    fn followed_host(state: &mut State, running: Option<crate::host_lan::Answer>) {
        let mut info = host_info(HostLifetime::Native {});
        info.occupancy = "in_use".into();
        state.tab = Tab::Host;
        state.host = HostStatus::Hosting(Box::new(info));
        state.has_read_lan_hosting = true;
        state.lan_running = running;
    }

    /// A host that follows the saved setting says in its report where LAN hosting stands.
    /// The line says that whole, beside the access line and every key, also in the smallest
    /// window. There a macOS host reports more rows of state than fit, and the row that
    /// only says the host is listening gives way to the line, and so does the count of
    /// refused devices: `L` is offered, so the tab says what it would turn around, and `t`
    /// is among the keys for the devices. A Windows host reports fewer rows, which all fit.
    /// Of a host that keeps the setting it started with, the line says what the next start
    /// reads, and of a host that may follow the setting it never says that. A Linux host
    /// reports its rows as a macOS host does.
    #[test]
    fn the_lan_hosting_line_follows_the_running_host_at_the_common_and_the_smallest_size() {
        use crate::host_access::rule::Standing;
        use crate::host_lan::Answer::{Follows, Keeps, Unknown};
        use crate::tui::host_access::Reading;
        use rdx_session::access::LanState::{Off, On, Pending};
        for (width, height) in [(80, 24), (60, 16)] {
            let mut state = state(width, height);
            // A device that was refused is the ordinary case beside ungranted devices.
            state.host_access = Some(Reading::Read {
                standing: Standing::Confirmed,
                tried: Some(1),
                lookup: None,
            });
            for (saved, running, words) in [
                (Some(true), Some(Follows(On)), "on"),
                (Some(true), Some(Follows(Pending)), "turning on…"),
                (Some(true), Some(Follows(Off)), "turning on…"),
                (Some(false), Some(Follows(Off)), "off (Tailscale only)"),
                (Some(false), Some(Follows(Pending)), "turning off…"),
                (Some(false), Some(Follows(On)), "turning off…"),
                (
                    None,
                    Some(Follows(Off)),
                    "not readable, so off (Tailscale only)",
                ),
                (None, Some(Follows(On)), "not readable, so turning off…"),
                (Some(true), Some(Keeps), "on at the next start"),
                (
                    Some(false),
                    Some(Keeps),
                    "off at the next start (Tailscale only)",
                ),
                (None, Some(Keeps), "not readable, so off at the next start"),
                (Some(true), Some(Unknown), "on, running host not checked"),
                (Some(false), Some(Unknown), "off, running host not checked"),
                (
                    None,
                    Some(Unknown),
                    "not readable, running host not checked",
                ),
                // A host that only just answered has not yet shown which kind it is.
                (Some(true), None, "checking…"),
            ] {
                followed_host(&mut state, running);
                state.lan_hosting = saved;
                let card = assert_keys_in_card(&state);
                let at = format!("{saved:?} {running:?} at {width}x{height}:\n{card}");
                let line = format!("│ LAN hosting {words} │");
                assert!(card.contains(&line), "{line:?} missing, {at}");
                for needle in ["Status ● Hosting", "Occupancy", "Tailscale access"] {
                    assert!(card.contains(needle), "{needle:?} missing, {at}");
                }
                // Only a window with a row to spare says what the first row says already,
                // and counts what the card of `t` lists.
                let has_room = height == 24 || cfg!(target_os = "windows");
                assert_eq!(card.contains("Listener Listening"), has_room, "{at}");
                let counts = card.contains("1 device tried to reach this host");
                assert_eq!(counts, has_room, "{at}");
            }
        }
    }

    /// A host without Tailscale has no address left once LAN hosting is off, and says that
    /// its listener is starting for as long as that lasts. In the smallest window that row
    /// gives way to the line that says why, as the row of a host that listens does. A host
    /// that is starting for any other reason keeps the row.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_lan_hosting_line_stays_beside_a_host_that_has_no_address_left_to_listen_on() {
        use crate::host_lan::Answer::Follows;
        use rdx_session::access::LanState::{Off, Pending};
        let without_address = |state: &mut State, running| {
            let snapshot = HostSnapshot {
                listener: "starting".into(),
                screen_capture: "granted".into(),
                accessibility: "granted".into(),
                event_posting: "granted".into(),
                desktop: "verification_pending".into(),
                occupancy: "vacant".into(),
                ..HostSnapshot::default()
            };
            let instance = "a1".repeat(32);
            let info = HostInfo::new(&instance, &snapshot, Some(HostLifetime::Native {}));
            state.tab = Tab::Host;
            state.host = HostStatus::Hosting(Box::new(info));
            state.has_read_lan_hosting = true;
            state.lan_hosting = Some(false);
            state.lan_running = Some(Follows(running));
        };
        for (width, height) in [(80, 24), (60, 16)] {
            let mut state = state(width, height);
            without_address(&mut state, Off);
            let card = assert_keys_in_card(&state);
            let at = format!("{width}x{height}:\n{card}");
            assert!(
                card.contains("│ LAN hosting off (Tailscale only) │"),
                "{at}"
            );
            assert!(card.contains("Tailscale access"), "{at}");
            assert_eq!(card.contains("Listener Starting"), height == 24, "{at}");
            without_address(&mut state, Pending);
            let card = assert_keys_in_card(&state);
            assert!(
                card.contains("Listener Starting"),
                "{width}x{height}:\n{card}"
            );
        }
    }

    /// The cell of each row of `screen` that a card drawn over the tab fills, as one text.
    fn card_text(screen: &str) -> String {
        fn widest(row: &str) -> Option<&str> {
            row.split('│').max_by_key(|cell| cell.chars().count())
        }
        let cells = screen.lines().filter_map(widest);
        let words: Vec<&str> = cells.flat_map(str::split_whitespace).collect();
        words.join(" ")
    }

    /// Turning LAN hosting off under a viewer asks first, in the words for what is known of
    /// the host, and the answer of the host that took the setting is the notice. Both are
    /// whole in the smallest window too.
    #[test]
    fn the_question_and_the_answer_of_a_live_lan_switch_are_whole_at_both_sizes() {
        use crate::host_lan::Answer::{Follows, Unknown};
        use crate::tui::app::{update, Msg};
        use crate::tui::commands::{lan_hosting_line, CommandOutcome};
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let press = |state: &mut State, key: char| {
            let key = KeyEvent::new(KeyCode::Char(key), KeyModifiers::NONE);
            let at = state.now;
            update(state, Msg::Key { key, at })
        };
        let printed = [
            "LAN hosting is off for this and later host starts. Viewers can join over Tailscale only.",
            "The running host stopped listening on this network and ends any session joined over it.",
        ];
        for (width, height) in [(80, 24), (60, 16)] {
            for (running, body) in [
                (Follows(rdx_session::access::LanState::On), "A viewer is connected. If it joined over this network, its session ends now. Saved pairings are kept."),
                (Unknown, "A viewer is connected, and the host could not be checked. If it joined over this network, its session may end now. Saved pairings are kept."),
            ] {
                let mut state = state(width, height);
                followed_host(&mut state, Some(running));
                state.lan_hosting = Some(true);
                press(&mut state, 'L');
                let asked = card_text(&screen(&state));
                for needle in ["Turn LAN hosting off?", body, "Confirm › Cancel"] {
                    assert!(asked.contains(needle), "{needle:?} at {width}x{height}:\n{asked}");
                }
                // The question takes no key until it could be read.
                state.now += crate::tui::state::ANSWER_GUARD;
                assert!(!press(&mut state, 'y').is_empty());
                let done = CommandOutcome {
                    lines: lan_hosting_line(&printed.map(str::to_owned)),
                    error: None,
                    was_redacted: false,
                };
                update(&mut state, Msg::CommandDone(done));
                let shown = screen(&state);
                let words: Vec<&str> = shown.split_whitespace().collect();
                let answer = "LAN hosting is off for this and later host starts. The running host stopped listening on this network and ends any session joined over it.";
                assert!(
                    words.join(" ").contains(answer),
                    "{width}x{height}:\n{shown}"
                );
            }
        }
    }

    /// The notice has three rows, and what the running host did is its end. Each line the
    /// command can say of that host fits them in the smallest window, after either saved
    /// line: none ends in an ellipsis there. So does the answer about a host that began to
    /// listen, with where its pairing code is had: `c` beside a background host, and its
    /// terminal beside a host that runs in one, where a Windows terminal shows its code
    /// itself. A Windows build without a host catalog has no `c`, and says to stop the host
    /// and host from here.
    #[test]
    fn the_answer_of_a_lan_switch_fits_the_notice_of_the_smallest_window_whatever_it_says() {
        use crate::host_lan::{
            LISTENING_CODE_HINT, LISTENING_OWNER_HINT, NOT_CONFIRMED_OFF, NOT_CONFIRMED_ON,
            RUNNING_HOST_KEEPS,
        };
        use crate::tui::app::{update, Msg};
        use crate::tui::commands::{lan_hosting_line, CommandOutcome};
        const ON: &str = "LAN hosting is on for this and later host starts.";
        const OFF: &str = "LAN hosting is off for this and later host starts. Viewers can join over Tailscale only.";
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        const CODE_BESIDE: [&str; 2] = [
            "now. Press c on the Host tab to show a pairing code.",
            "now. Press Enter in its terminal for a pairing code (c in rdx tui).",
        ];
        #[cfg(all(target_os = "windows", feature = "windows-host-catalog"))]
        const CODE_BESIDE: [&str; 2] = [
            "now. Press c on the Host tab to show a pairing code.",
            "now. Its terminal shows the pairing code (c in rdx tui).",
        ];
        #[cfg(all(target_os = "windows", not(feature = "windows-host-catalog")))]
        const CODE_BESIDE: [&str; 2] = [
            "now. For a pairing code, stop it (x), then press h.",
            "now. Its terminal shows the pairing code (c in rdx tui).",
        ];
        let background = HostLifetime::Native {};
        let terminal = HostLifetime::Terminal {
            transfer_ready: false,
        };
        for (saved, host, lifetime, end) in [
            (ON, LISTENING_CODE_HINT, background, CODE_BESIDE[0]),
            (ON, LISTENING_OWNER_HINT, terminal, CODE_BESIDE[1]),
            (ON, NOT_CONFIRMED_ON, background, "checks again."),
            (ON, RUNNING_HOST_KEEPS, background, "start it again."),
            (OFF, NOT_CONFIRMED_OFF, background, "checks again."),
            (OFF, RUNNING_HOST_KEEPS, background, "start it again."),
        ] {
            let mut state = state(60, 16);
            followed_host(&mut state, Some(crate::host_lan::Answer::Keeps));
            hosting(&mut state, lifetime);
            let label = if saved == ON {
                "host lan on"
            } else {
                "host lan off"
            };
            state.running = Some(RunningCommand {
                label: label.into(),
                reload: Reload::Host,
            });
            let done = CommandOutcome {
                lines: lan_hosting_line(&[saved.to_owned(), host.to_owned()]),
                error: None,
                was_redacted: false,
            };
            update(&mut state, Msg::CommandDone(done));
            let answer = state.notice.as_ref().unwrap().text.clone();
            assert!(answer.ends_with(end), "{answer:?}");
            let shown = screen(&state);
            let words: Vec<&str> = shown.split_whitespace().collect();
            assert!(words.join(" ").contains(&answer), "{answer:?}:\n{shown}");
        }
    }

    #[test]
    fn the_pairing_code_card_fits_the_smallest_terminal() {
        let mut small = state(60, 16);
        small.tab = Tab::Host;
        host_code_card(&mut small, 90);
        let shown = screen(&small);
        assert!(
            shown.contains("ABCD-2345") && shown.contains("Expires in 1:30."),
            "{shown}"
        );
    }

    #[cfg(any(
        target_os = "macos",
        target_os = "linux",
        all(target_os = "windows", feature = "windows-host-catalog")
    ))]
    #[test]
    fn the_host_tab_offers_a_code_only_where_the_key_can_work() {
        let mut state = state(80, 24);
        state.tab = Tab::Host;
        state.host = HostStatus::NotHosting;
        let idle = screen(&state);
        assert!(!idle.contains("Press c for a pairing code."));
        assert!(!idle.contains("c code"));
        hosting(&mut state, HostLifetime::Native {});
        let native = screen(&state);
        assert!(native.contains("c code"));
        assert!(native.contains("No pairing code was requested. Press c for a pairing code."));
        host_code_card(&mut state, 90);
        assert!(!screen(&state).contains("No pairing code was requested"));
        state.overlay = None;
        hosting(
            &mut state,
            HostLifetime::Terminal {
                transfer_ready: false,
            },
        );
        let terminal = screen(&state);
        assert!(!terminal.contains("c code"));
        assert!(!terminal.contains("No pairing code was requested"));
        hosting(&mut state, HostLifetime::Native {});
        state.running = Some(RunningCommand {
            label: "host code".into(),
            reload: Reload::Nothing,
        });
        assert!(!screen(&state).contains("c code"));
        state.running = None;
        if cfg!(target_os = "macos") {
            state.overlay = Some(Overlay::Help);
            let help = screen(&state);
            assert!(
                help.contains("code (q QR); startup on/off/reset; LAN; sound"),
                "{help}"
            );
        }
    }

    #[cfg(all(target_os = "windows", not(feature = "windows-host-catalog")))]
    #[test]
    fn a_build_that_cannot_host_offers_no_key_to_host_here_or_show_a_code() {
        let mut state = state(100, 24);
        state.tab = Tab::Host;
        hosting(&mut state, HostLifetime::Native {});
        let shown = screen(&state);
        assert!(!shown.contains("c code") && !shown.contains("h host here"));
        state.overlay = Some(Overlay::Help);
        assert!(!screen(&state).contains("show a pairing code"));
        assert!(!screen(&state).contains("host here"));
    }

    #[cfg(all(target_os = "windows", feature = "windows-host-catalog"))]
    #[test]
    fn the_host_tab_shows_a_host_started_here_with_what_it_reported_and_its_keys() {
        use crate::tui::host_status::HostMode;
        use crate::tui::state::Foreground;
        let mut state = state(100, 30);
        state.tab = Tab::Host;
        let idle = screen(&state);
        assert!(idle.contains("h host here") && !idle.contains("c code"));
        assert!(idle.contains("host from this interface until it closes"));
        // Until a read has said that no host runs, the key would be refused.
        state.host = HostStatus::Checking;
        assert!(!screen(&state).contains("h host here"));
        state.host = HostStatus::NotHosting;
        // So it would be while a command runs.
        state.running = Some(RunningCommand {
            label: "host allow-firewall".into(),
            reload: Reload::Host,
        });
        assert!(!screen(&state).contains("h host here"));
        state.running = None;

        state.foreground = Foreground::Starting { run: 1 };
        let starting = screen(&state);
        assert!(starting.contains("Starting the host from this interface…"));
        assert!(!starting.contains("h host here"));

        state.foreground = Foreground::Hosting { run: 1 };
        let mut info = host_info(HostLifetime::Native {});
        info.mode = HostMode::Interface;
        state.host = HostStatus::Hosting(Box::new(info));
        state.foreground_lines = vec![
            plain("  This network:            rdx join 192.0.2.20".into()),
            plain("Synthetic firewall advice.".into()),
        ];
        let owned = screen(&state);
        for needle in [
            "Hosting from this interface",
            "This network:            rdx join 192.0.2.20",
            "Synthetic firewall advice.",
            "c code",
        ] {
            assert!(owned.contains(needle), "{needle:?} missing:\n{owned}");
        }
        assert!(!owned.contains("No pairing code was requested"));
        // Its code is asked for beside a running command, so the hint stays.
        state.running = Some(RunningCommand {
            label: "host allow-firewall".into(),
            reload: Reload::Host,
        });
        assert!(screen(&state).contains("c code"));
        state.running = None;

        // Beside a background host `c` asks it, and `h` has nothing to start.
        hosting(&mut state, HostLifetime::Native {});
        state.foreground = Foreground::Idle;
        let background = screen(&state);
        assert!(background.contains("c code") && !background.contains("h host here"));
        state.overlay = Some(Overlay::Help);
        let help = screen(&state);
        assert!(
            help.contains("c d D E a L")
                && help.contains("code; startup on/off/admin; firewall; LAN"),
            "{help}"
        );
    }

    #[test]
    fn a_short_host_tab_keeps_the_newest_lines_the_host_reported() {
        use crate::tui::state::Foreground;
        let reported = |number: usize| format!("synthetic report {number}.");
        for height in [24, 40] {
            let mut state = state(80, height);
            state.tab = Tab::Host;
            state.foreground = Foreground::Hosting { run: 1 };
            hosting(
                &mut state,
                HostLifetime::Terminal {
                    transfer_ready: false,
                },
            );
            state.foreground_lines = (0..30).map(reported).map(plain).collect();
            let shown = screen(&state);
            assert!(shown.contains(&reported(29)), "{height}:\n{shown}");
            assert!(!shown.contains(&reported(0)), "{height}:\n{shown}");
            // The keys under them stay in view at both heights, by their words there or by
            // the shorter ones of the key hints.
            assert_keys_in_card(&state);
        }
    }

    #[test]
    fn the_host_quit_card_says_what_stops_and_defaults_to_cancel() {
        use crate::tui::state::{Foreground, HostQuitCard};
        // The smallest terminal must still show both choices.
        let mut state = state(60, 16);
        state.foreground = Foreground::Hosting { run: 1 };
        let selected = HostQuitCard::CANCEL;
        state.overlay = Some(Overlay::QuitHosting(HostQuitCard { selected }));
        let shown = screen(&state);
        for needle in [
            "This interface is hosting this computer.",
            "Stop hosting and quit",
            "› Cancel",
            "Enter select",
        ] {
            assert!(shown.contains(needle), "{needle:?} missing:\n{shown}");
        }
        assert!(!shown.contains("closes too"));
        state.session = Session::Connected {
            label: "Synthetic host".into(),
        };
        assert!(screen(&state).contains("The session open from here closes too."));
        state.overlay = None;
        state.foreground = Foreground::Stopping { run: 1 };
        state.session = Session::Idle;
        state.shutdown = Some(Instant::now());
        assert!(screen(&state).contains("Stopping hosting… please wait"));
    }

    #[test]
    fn the_header_chip_shows_the_hosting_state() {
        let mut state = state(80, 24);
        state.host = HostStatus::NotHosting;
        assert!(line_with(&screen(&state), "rdx v").contains("not hosting"));
        hosting(&mut state, HostLifetime::Native {});
        assert!(line_with(&screen(&state), "rdx v").contains("hosting"));
    }

    #[test]
    fn the_activity_log_lists_newest_first_and_explains_an_empty_one() {
        let mut state = state(80, 24);
        state.overlay = Some(Overlay::Log(LogView { scroll: 0 }));
        assert!(screen(&state).contains("No command has run and nothing was joined yet."));
        state.record(LogEntry {
            label: "host detach".into(),
            has_succeeded: true,
            lines: vec!["Hosting in the background.".into()],
        });
        state.record(LogEntry {
            label: "forget a1b2c3d4e5f6".into(),
            has_succeeded: false,
            lines: vec!["An RDX viewer on this computer is open.".into()],
        });
        let log = screen(&state);
        assert!(log.contains("Activity log"));
        let forget = log.find("✗ forget a1b2c3d4e5f6").expect("failed entry");
        let detach = log.find("✓ host detach").expect("ok entry");
        assert!(forget < detach, "newest first:\n{log}");
        assert!(log.contains("An RDX viewer on this computer is open."));
        assert!(log.contains("Esc close"));
    }

    #[test]
    fn a_scrolled_log_starts_lower_down() {
        let mut state = state(80, 24);
        for index in 0..30 {
            state.record(LogEntry {
                label: format!("entry {index}"),
                has_succeeded: true,
                lines: Vec::new(),
            });
        }
        state.overlay = Some(Overlay::Log(LogView { scroll: 0 }));
        assert!(screen(&state).contains("entry 29"));
        state.overlay = Some(Overlay::Log(LogView { scroll: 10 }));
        let scrolled = screen(&state);
        assert!(!scrolled.contains("entry 29") && scrolled.contains("entry 19"));
        state.overlay = Some(Overlay::Log(LogView { scroll: 1000 }));
        assert!(screen(&state).contains("entry 0"));
    }

    #[test]
    fn the_footer_changes_with_the_tab_and_keeps_quit_visible_at_the_minimum_size() {
        let mut state = state(80, 24);
        state.tab = Tab::Pairings;
        assert!(screen(&state).contains("f forget"));
        state.tab = Tab::Host;
        assert!(screen(&state).contains(START_HINT));
        state.tab = Tab::Devices;
        assert!(!screen(&state).contains("f forget"));
        for tab in Tab::ALL {
            let mut small = self::state(60, 16);
            small.tab = tab;
            let screen = screen(&small);
            assert!(
                screen.contains("Ctrl+C quit") && screen.contains("? help"),
                "{tab:?}"
            );
        }
        state.tab = Tab::Devices;
        state.overlay = Some(Overlay::Palette(PaletteState {
            input: String::new(),
            selected: 0,
        }));
        let palette = screen(&state);
        assert!(palette.contains("Enter run") && palette.contains("Tab complete"));
    }

    #[test]
    fn the_terminal_theme_paints_no_background_and_no_color_paints_nothing() {
        let mut state = state(80, 24);
        state.theme = Theme::resolve(Some("night"), None);
        let night = draw(&state);
        assert!(matches!(night[(0, 0)].bg, Color::Indexed(_)));

        state.theme = Theme::resolve(Some("day"), None);
        let day = draw(&state);
        assert_ne!(day[(0, 0)].bg, night[(0, 0)].bg);

        state.theme = Theme::resolve(Some("terminal"), None);
        let terminal = draw(&state);
        assert!(rows(&terminal).join("").contains("Synthetic host"));
        assert!(terminal
            .content()
            .iter()
            .all(|cell| cell.bg == Color::Reset));

        state.theme = Theme::resolve(Some("night"), Some("1"));
        let plain = draw(&state);
        assert!(plain
            .content()
            .iter()
            .all(|cell| cell.fg == Color::Reset && cell.bg == Color::Reset));
        assert_eq!(
            Theme::resolve(Some("day"), Some("1")).kind,
            ThemeKind::Terminal
        );
    }

    fn entry(keys: &str) -> crate::code_entry::CodeEntry {
        let mut entry = crate::code_entry::CodeEntry::default();
        for key in keys.bytes() {
            entry.press(u16::from(key));
        }
        entry
    }

    fn code_prompt(state: &mut State, keys: &str) {
        state.session = Session::NeedCode {
            label: "Synthetic host".into(),
            entry: entry(keys),
            expires: state.now + std::time::Duration::from_secs(87),
        };
        state.overlay = Some(Overlay::Code);
    }

    #[test]
    fn a_failed_session_keeps_its_reason_on_screen_after_the_notice_expires() {
        let mut state = state(80, 24);
        state.session = Session::Failed {
            message: "Synthetic failure.".into(),
        };
        assert!(screen(&state).contains("Synthetic failure."));
    }

    #[test]
    fn a_long_failure_reason_is_wrapped_so_its_closing_advice_is_not_cut() {
        let mut state = state(80, 24);
        let advice = "Press r to refresh and try again.";
        let reason = "The owner turned the request away because the host is busy.";
        state.session = Session::Failed {
            message: format!("{reason} {reason} {advice}"),
        };
        let screen = screen(&state);
        assert!(screen.contains(advice), "{screen}");
        // The list gave up rows for it rather than being drawn over.
        assert!(screen.contains("Synthetic second"));
    }

    fn nearby(name: &str, trust: NearbyTrust, index: u8) -> NearbyRow {
        NearbyRow {
            selection: rdx_control::client_owner::SelectionId::from_bytes([index; 32]),
            name: name.into(),
            trust,
            saved: None,
        }
    }

    #[test]
    fn computers_discovered_on_this_network_are_listed_under_local_with_what_joining_takes() {
        let mut state = state(80, 24);
        state.nearby = vec![
            nearby("Paired box", NearbyTrust::Paired, 1),
            nearby("Stranger", NearbyTrust::Unverified, 2),
        ];
        let listed = screen(&state);
        assert!(listed.contains("Local (2)"), "{listed}");
        assert!(line_with(&listed, "● Paired box").contains("paired"));
        assert!(line_with(&listed, "● Stranger").contains("needs code"));
        state.devices.selected = 1;
        let detail = screen(&state);
        assert!(line_with(&detail, "╭ Stranger").contains('╮'));
        assert!(line_with(&detail, "Status").contains("unverified"));
        assert!(detail.contains("Needs the code the host shows"));
        state.is_lan_browse = true;
        let browsed = screen(&state);
        assert!(browsed.contains("Hosting on this network now"), "{browsed}");
    }

    /// What the detail pane says, as one line: a sentence there can take several rows.
    fn detail_text(state: &State) -> String {
        let pane = Block::bordered().inner(crate::tui::sections::areas(state).detail);
        let buffer = draw(state);
        let mut text = String::new();
        for y in pane.top()..pane.bottom() {
            (pane.left()..pane.right()).for_each(|x| text.push_str(buffer[(x, y)].symbol()));
            text.push(' ');
        }
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    #[test]
    fn a_discovered_row_says_in_full_at_every_size_what_the_installed_viewer_offers() {
        // An installed viewer from before browse mode lists only hosts that began hosting
        // while the interface was open, and opens each hosting run once.
        let older = [
            "Began hosting while this was open.",
            "Enter opens it, once per hosting run.",
        ];
        for (width, height) in [(80, 24), (60, 16)] {
            let mut state = state(width, height);
            state.nearby = vec![nearby("Stranger", NearbyTrust::Unverified, 2)];
            let said = detail_text(&state);
            for sentence in older {
                assert!(said.contains(sentence), "{sentence:?} at {width}: {said}");
            }
            assert!(said.contains("Needs the code the host shows."), "{said}");
            assert!(!said.contains('…'), "{said}");
            state.is_lan_browse = true;
            let said = detail_text(&state);
            assert!(said.contains("Hosting on this network now."), "{said}");
            assert!(said.contains("Enter opens it."), "{said}");
            assert!(!said.contains("Began hosting"), "{said}");
        }
        // The shortest panes a supported size leaves: three notes under the list, and with
        // them a notice of three rows, which leaves four lines.
        let long = "A long notice that takes three rows. ".repeat(5);
        for (notice_text, lines) in [(None, 6), (Some(long.as_str()), 4)] {
            let mut state = state(60, 16);
            state.nearby = vec![nearby("Stranger", NearbyTrust::Unverified, 2)];
            state.warnings = (0..3).map(|index| format!("Warning {index}.")).collect();
            state.notice = notice_text.map(notice);
            let pane = Block::bordered().inner(crate::tui::sections::areas(&state).detail);
            assert_eq!(pane.height, lines);
            let said = detail_text(&state);
            for sentence in older {
                assert!(said.contains(sentence), "{sentence:?} in {lines}: {said}");
            }
            // Nothing ends in half a sentence: the one about pairing is whole or left out.
            let is_cut = said.contains("Needs the code") && !said.contains("host shows.");
            assert!(!is_cut && !said.contains('…'), "{said}");
        }
    }

    /// What the viewer owner says of this network: no computer answered, `silent` gave no
    /// answer, and `incomplete` is why its list is not whole.
    fn heard(silent: Vec<SilentRow>, incomplete: Option<Incomplete>) -> crate::tui::app::Msg {
        crate::tui::app::Msg::NearbyLan {
            rows: Vec::new(),
            silent,
            is_browse: true,
            incomplete,
        }
    }

    /// The screen as one line of words: a sentence under the list can take several rows.
    fn words(screen: &str) -> String {
        screen.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    /// The Local group and the notes under the list at the two sizes the interface is held
    /// to, once the owner said `incomplete` of its list.
    fn incomplete_screens(incomplete: Incomplete) -> Vec<String> {
        let sizes = [(80, 24), (60, 16)];
        let shown = sizes.map(|(width, height)| {
            let mut state = state(width, height);
            crate::tui::app::update(&mut state, heard(Vec::new(), Some(incomplete)));
            let screen = screen(&state);
            assert!(screen.contains(" Local (0) "), "{screen}");
            // Nothing found and nothing known are not the same, and only one was established.
            assert!(!screen.contains("None found on this network."), "{screen}");
            screen
        });
        shown.to_vec()
    }

    #[test]
    fn an_incomplete_search_of_this_network_says_so_and_what_to_do_about_it() {
        for screen in incomplete_screens(Incomplete::Unexplained) {
            let local = line_with(&screen, "Incomplete");
            assert!(local.contains("Incomplete: wait or press r."), "{screen}");
            let whole = "The search of this network is incomplete, so what it found is not listed. Wait, or press r to search again.";
            assert!(words(&screen).contains(whole), "{screen}");
        }
    }

    #[test]
    fn a_search_that_macos_refuses_names_the_app_and_where_to_allow_it() {
        for screen in incomplete_screens(Incomplete::LocalNetworkDenied) {
            assert!(screen.contains("Not allowed by macOS."), "{screen}");
            let whole = "macOS has not allowed the RDX viewer to use the local network. Allow it in System Settings > Privacy & Security > Local Network.";
            assert!(words(&screen).contains(whole), "{screen}");
        }
    }

    /// macOS reports no refusal while it is still asking, or was never answered: the search
    /// just finds nothing. Until macOS is known to let the viewer search, an empty Local
    /// group says that and where the viewer is allowed, where it says plainly that none was
    /// found afterwards. A Mac that lists no computer says it on every run, also when its
    /// viewer is allowed: the sentence asks for nothing that may be done already, and is
    /// not in the tone of a refusal, which is for the person to act on.
    #[cfg(target_os = "macos")]
    #[test]
    fn nothing_found_by_a_viewer_not_known_to_be_let_through_says_where_it_is_allowed() {
        let whole = "None found. If the RDX viewer is not allowed in System Settings > Privacy & Security > Local Network, macOS has not let it search.";
        for screen in incomplete_screens(Incomplete::NothingFoundYet) {
            assert!(screen.contains("None; macOS may not allow."), "{screen}");
            assert!(words(&screen).contains(whole), "{screen}");
        }
        let note = |incomplete: Incomplete, begins: &str| {
            let mut state = state(60, 16);
            crate::tui::app::update(&mut state, heard(Vec::new(), Some(incomplete)));
            modifier_of(&draw(&state), begins)
        };
        let unproven = note(Incomplete::NothingFoundYet, "None found. If");
        assert!(unproven.contains(Modifier::DIM) && !unproven.contains(Modifier::BOLD));
        let refused = note(Incomplete::LocalNetworkDenied, "macOS has not allowed");
        assert!(refused.contains(Modifier::BOLD));
    }

    /// "None found" is not said beside a computer the Local group lists, whatever the search
    /// of this network found: a saved pairing that answered through the viewer is listed.
    #[cfg(target_os = "macos")]
    #[test]
    fn none_found_is_not_said_beside_a_listed_local_computer() {
        for (width, height) in [(80, 24), (60, 16)] {
            let mut state = state(width, height);
            state.devices.items = vec![saved(1, answered(1, 'a'))];
            let said = heard(Vec::new(), Some(Incomplete::NothingFoundYet));
            crate::tui::app::update(&mut state, said);
            let screen = screen(&state);
            assert!(screen.contains(" Local (1) "), "{screen}");
            let words = words(&screen);
            assert!(!words.contains("None found."), "{screen}");
            assert!(!words.contains("macOS may not"), "{screen}");
        }
    }

    /// The search can report before the first load of the devices ends, while the Local group
    /// still reads "Checking…": no note says that none was found beside it, and the note comes
    /// once the load ends.
    #[cfg(target_os = "macos")]
    #[test]
    fn none_found_is_not_said_beside_a_local_group_that_is_still_checking() {
        for (width, height) in [(80, 24), (60, 16)] {
            let mut state = state(width, height);
            state.devices.load.is_loaded = false;
            let said = heard(Vec::new(), Some(Incomplete::NothingFoundYet));
            crate::tui::app::update(&mut state, said);
            let checking = screen(&state);
            assert!(checking.contains("Checking…"), "{checking}");
            assert!(!words(&checking).contains("None found."), "{checking}");
            assert!(!words(&checking).contains("macOS may not"), "{checking}");
            state.devices.load.is_loaded = true;
            let loaded = words(&screen(&state));
            assert!(loaded.contains("None found. If the RDX viewer"), "{loaded}");
        }
    }

    /// A refusal seldom comes alone: the saved pairings do not answer either then, and a
    /// refresh can have failed. The notes have three rows for all of it, and at 60 columns
    /// the sentence that says where to allow the viewer needs every one of them.
    #[test]
    fn why_the_list_is_incomplete_is_said_whole_beside_other_notes_and_those_are_counted() {
        let unexplained = "The search of this network is incomplete, so what it found is not listed. Wait, or press r to search again.";
        let denied = "macOS has not allowed the RDX viewer to use the local network. Allow it in System Settings > Privacy & Security > Local Network.";
        let shown = |incomplete: Incomplete, (width, height): (u16, u16)| {
            let mut state = state(width, height);
            state.devices.load.error = Some("Synthetic refresh failure.".into());
            state.warnings = vec!["Synthetic warning about saved pairings.".into()];
            crate::tui::app::update(&mut state, heard(Vec::new(), Some(incomplete)));
            screen(&state)
        };
        for size in [(80, 24), (60, 16)] {
            for (incomplete, whole) in [
                (Incomplete::Unexplained, unexplained),
                (Incomplete::LocalNetworkDenied, denied),
            ] {
                let screen = shown(incomplete, size);
                assert!(words(&screen).contains(whole), "{size:?}:\n{screen}");
                assert!(screen.contains("+2 more"), "{size:?}:\n{screen}");
            }
        }
    }

    /// The state of a viewer never seen to find a computer holds on every run of such a Mac,
    /// so beside a failed refresh and a warning it is one row, and both are still shown.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_viewer_never_seen_to_find_anything_leaves_the_other_notes_their_rows() {
        for size in [(80, 24), (60, 16)] {
            let mut state = state(size.0, size.1);
            state.devices.load.error = Some("Synthetic refresh failure.".into());
            state.warnings = vec!["Synthetic warning about saved pairings.".into()];
            let said = heard(Vec::new(), Some(Incomplete::NothingFoundYet));
            crate::tui::app::update(&mut state, said);
            let screen = screen(&state);
            for shown in [
                "macOS may not allow the viewer: Privacy > Local Network.",
                "Synthetic refresh failure.",
                "Synthetic warning about saved pairings.",
            ] {
                assert!(words(&screen).contains(shown), "{size:?}:\n{screen}");
            }
            assert!(!screen.contains("more"), "{size:?}:\n{screen}");
        }
    }

    #[test]
    fn a_computer_that_gave_no_answer_is_listed_as_no_reply_and_its_pane_says_what_is_known() {
        let silent = |name: &str, saved, index| SilentRow {
            selection: rdx_control::client_owner::SelectionId::from_bytes([index; 32]),
            name: name.into(),
            saved,
        };
        for (width, height) in [(80, 24), (60, 16)] {
            let mut state = state(width, height);
            let rows = vec![
                silent("Studio", Some([7; 16]), 1),
                silent("Stranger", None, 2),
            ];
            crate::tui::app::update(&mut state, heard(rows, None));
            let listed = screen(&state);
            assert!(listed.contains(" Local (2) "), "{listed}");
            assert!(!listed.contains("None found on this network."), "{listed}");
            for (name, about) in [
                (
                    "Studio",
                    "Matches a saved pairing, but did not answer as it.",
                ),
                ("Stranger", "Announced here, but it did not answer."),
            ] {
                // The glyph and the word of a device that does not answer, never "paired".
                let row = line_with(&listed, &format!("? {name}"));
                assert!(row.contains("no reply"), "{listed}");
                let position = state.silent.iter().position(|row| row.name == name);
                crate::tui::sections::select(&mut state, position.unwrap());
                let said = detail_text(&state);
                assert!(said.contains("? no reply"), "{said}");
                assert!(said.contains(about), "{name} at {width}: {said}");
                let advice = "Not joinable now. Asked again every few seconds.";
                assert!(said.contains(advice), "{name} at {width}: {said}");
                assert!(!said.contains('…') && !said.contains("Enter"), "{said}");
            }
        }
    }

    #[test]
    fn unavailable_discovery_is_a_quiet_line_under_the_list() {
        let mut state = state(80, 24);
        state.lan_note = Some("LAN discovery unavailable: the viewer is not installed".into());
        let screen = screen(&state);
        assert!(screen.contains("LAN discovery unavailable: the viewer is not installed"));
        assert!(screen.contains("Synthetic host"));
        // Nothing was searched, so the empty Local group does not say that nothing was found.
        assert!(screen.contains("Discovery is not running."), "{screen}");
        assert!(!screen.contains("None found on this network."), "{screen}");
    }

    #[test]
    fn a_narrow_header_keeps_the_session_and_tailscale_chips_before_the_host_chip() {
        let mut state = state(60, 16);
        hosting(&mut state, HostLifetime::Native {});
        state.session = Session::Recovering {
            label: "Synthetic host".into(),
            retries: 2,
        };
        let header = screen(&state);
        let header = line_with(&header, "rdx");
        assert!(header.contains("◐ reconnecting") && header.contains("Tailscale"));
        assert!(!header.contains("Host "), "{header}");
    }

    #[test]
    fn the_code_prompt_shows_the_host_the_field_the_countdown_and_the_keys() {
        let mut state = state(80, 24);
        code_prompt(&mut state, "aaaa22");
        let screen = screen(&state);
        for needle in [
            "Pairing code · Synthetic host",
            "AAAA-22__",
            "Expires in 87 s",
            "Enter submits · Esc cancels",
            "Enter submit",
        ] {
            assert!(screen.contains(needle), "{needle:?} missing:\n{screen}");
        }
    }

    /// What the card draws in the field row: its alphanumeric characters and whether a hyphen
    /// shows. The row is the first text between borders that holds only code characters, so no
    /// column of the screen is assumed.
    fn drawn_code(screen: &str) -> (String, bool) {
        let is_code_row = |inside: &str| {
            let trimmed = inside.trim();
            !trimmed.is_empty()
                && trimmed
                    .chars()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || "_- ".contains(c))
        };
        let inside = screen
            .lines()
            .skip_while(|line| !line.contains("Type the code"))
            .flat_map(|line| line.split('│'))
            .find(|inside| is_code_row(inside))
            .expect("a field row");
        let entered = inside.chars().filter(char::is_ascii_alphanumeric).collect();
        (entered, inside.contains('-'))
    }

    #[test]
    fn the_prompt_draws_exactly_what_the_code_entry_holds() {
        for keys in [
            "",
            "aa",
            "aaaa",
            "aaaa\x7f",
            "aaaa\x7f\x7f",
            "aaaa22",
            "aaaa2222",
            "aaaa22\x15",
        ] {
            let mut state = state(80, 24);
            code_prompt(&mut state, keys);
            let Session::NeedCode { entry, .. } = &state.session else {
                unreachable!()
            };
            let (held, has_separator) = entry.visible();
            let held = String::from_utf8(held.to_vec()).unwrap();
            assert_eq!(
                drawn_code(&screen(&state)),
                (held, has_separator),
                "{keys:?}"
            );
        }
    }

    #[test]
    fn a_hostile_host_label_is_inert_in_the_code_prompt() {
        let mut state = state(80, 24);
        code_prompt(&mut state, "");
        if let Session::NeedCode { label, .. } = &mut state.session {
            *label = "evil\u{1b}[31m\u{202e}name".into();
        }
        for row in rows(&draw(&state)) {
            assert!(!row.chars().any(char::is_control), "{row:?}");
        }
        assert!(screen(&state).contains("evil[31mname"));
    }

    #[test]
    fn the_quit_card_offers_three_choices_and_says_what_keeping_the_window_costs() {
        use crate::tui::state::QuitCard;
        // The smallest terminal must still show every choice.
        let mut state = state(60, 16);
        let selected = QuitCard::CANCEL;
        let can_keep = true;
        state.overlay = Some(Overlay::QuitSession(QuitCard { can_keep, selected }));
        let shown = screen(&state);
        for needle in [
            "A desktop session is open.",
            "Close the session and quit",
            "Keep the window open and quit",
            "closes and reopens",
            "› Cancel",
        ] {
            assert!(shown.contains(needle), "{needle:?} missing:\n{shown}");
        }
        let can_keep = false;
        state.overlay = Some(Overlay::QuitSession(QuitCard { can_keep, selected }));
        let shown = screen(&state);
        assert!(shown.contains("Not available") && !shown.contains("closes and reopens"));
    }

    #[test]
    fn a_window_being_opened_shows_as_that_and_the_footer_offers_it_only_when_idle() {
        let mut state = state(120, 24);
        assert!(line_with(&screen(&state), "Enter join").contains("o own window"));
        state.tab = Tab::Pairings;
        assert!(line_with(&screen(&state), "f forget").contains("o own window"));
        state.tab = Tab::Devices;
        state.session = Session::Connecting {
            label: "Synthetic host".into(),
        };
        state.clock.is_hand_off = true;
        let opening = screen(&state);
        assert!(opening.contains("opening window"));
        assert!(!opening.contains("o own window"));
    }

    /// The card does not scroll, so it has to fit the height it fitted before joining in a
    /// window of its own was added.
    #[test]
    fn the_whole_help_card_shows_on_a_twenty_row_terminal() {
        let mut state = state(80, 20);
        state.overlay = Some(Overlay::Help);
        let screen = screen(&state);
        for needle in ["switch tab", "click a row or tab, wheel scrolls"] {
            assert!(screen.contains(needle), "{needle:?} missing:\n{screen}");
        }
        // On one row, which a wrap would push past the bottom.
        let shares_names = cfg!(any(
            target_os = "macos",
            target_os = "linux",
            all(target_os = "windows", feature = "windows-app-catalog")
        ));
        let row = "forget or name (Pairings tab); /share-name";
        assert_eq!(screen.contains(row), shares_names, "{screen}");
    }

    /// The keys that have no other way in than the palette stand on the rows of their kin,
    /// whole in the smallest window: a longer row is cut at the card's border, not wrapped.
    #[test]
    fn the_help_card_lists_startup_recovery_and_administrator_rights_whole_at_the_smallest_width() {
        let mut state = state(60, 20);
        state.overlay = Some(Overlay::Help);
        let screen = screen(&state);
        let (keys, words) = if cfg!(not(target_os = "windows")) {
            (
                "c d D R L A",
                "code (q QR); startup on/off/reset; LAN; sound",
            )
        } else if cfg!(feature = "windows-host-catalog") {
            ("c d D E a L", "code; startup on/off/admin; firewall; LAN")
        } else {
            ("s x d D E", "Host tab: start, stop; startup on/off/admin")
        };
        let row = line_with(&screen, keys);
        assert!(row.contains(words), "{screen}");
        assert!(row.trim_end().ends_with('│'), "{screen}");
        assert!(
            screen.contains("click a row or tab, wheel scrolls"),
            "{screen}"
        );
    }

    #[test]
    fn the_help_card_lists_the_session_keys() {
        let mut state = state(80, 24);
        state.overlay = Some(Overlay::Help);
        let screen = screen(&state);
        // Linux has no RDX app, so `s` there opens no app's window and the card leaves it out.
        let open_row = if cfg!(target_os = "linux") {
            "join a row or typed target in its own window"
        } else {
            "own window; s: one app's window"
        };
        assert_eq!(screen.contains("/stream"), !cfg!(target_os = "linux"));
        for needle in [
            "join the selected row",
            open_row,
            "move the session to its own window",
            "disconnect the session",
            "disconnects a session",
        ] {
            assert!(screen.contains(needle), "{needle:?} missing:\n{screen}");
        }
        state.is_join_available = false;
        let screen = self::screen(&state);
        assert!(!screen.contains("join the selected row") && !screen.contains("disconnect"));
        assert!(screen.contains("quit (press twice)"));
    }

    #[test]
    fn the_footer_offers_connect_and_turns_ctrl_c_into_disconnect_during_a_session() {
        let mut state = state(120, 24);
        let idle = screen(&state);
        assert!(line_with(&idle, "Enter join").contains("Ctrl+C quit"));
        assert!(!idle.contains("d disconnect"));
        state.session = Session::Connected {
            label: "Synthetic host".into(),
        };
        let active = screen(&state);
        assert!(line_with(&active, "Enter join").contains("d disconnect"));
        assert!(line_with(&active, "Enter join").contains("Ctrl+C disconnect"));
        state.shutdown = Some(Instant::now());
        assert!(screen(&state).contains("Closing session…"));
    }

    #[test]
    fn the_detail_pane_marks_only_the_device_the_session_was_started_from() {
        let mut state = state(80, 24);
        state.session = Session::Connecting {
            label: "Synthetic host".into(),
        };
        state.session_device = Some("device-1".into());
        // The detail pane pads its labels, which tells its line from the header chip.
        assert!(screen(&state).contains("Session        ◐ connecting"));
        state.devices.selected = 1;
        assert!(!screen(&state).contains("Session        "));
    }

    /// The reducer's answer to `event`, so what is drawn is what the interface would hold.
    fn told(state: &mut State, event: crate::tui::session::SessionEvent) {
        crate::tui::app::update(state, crate::tui::app::Msg::Session(event));
    }

    fn stepped(state: &mut State, step: crate::tui::progress::Step) {
        told(state, crate::tui::session::SessionEvent::Step(step));
    }

    fn passed(state: &mut State, seconds: u64) {
        let now = state.now + std::time::Duration::from_secs(seconds);
        crate::tui::app::update(state, crate::tui::app::Msg::Tick(now));
    }

    /// A join of the first device, started with `code` on its row: Enter, or `o` for a
    /// window of its own.
    fn joining(width: u16, height: u16, code: ratatui::crossterm::event::KeyCode) -> State {
        use ratatui::crossterm::event::{KeyEvent, KeyModifiers};
        let mut state = listed(width, height);
        let key = KeyEvent::new(code, KeyModifiers::NONE);
        let at = state.now;
        crate::tui::app::update(&mut state, crate::tui::app::Msg::Key { key, at });
        state
    }

    const SIZES: [(u16, u16); 2] = [(80, 24), (60, 16)];

    /// The first row as a Tailscale machine at an address Tailscale gives out (a host is asked
    /// and joined only at such an address), with the status check that named its host there.
    fn listed(width: u16, height: u16) -> State {
        let mut state = state(width, height);
        let row = &mut state.devices.items[0];
        row.id = "tailscale:synthetic-node".into();
        let address = std::net::Ipv4Addr::new(100, 64, 0, 1);
        row.addresses = vec![address.to_string()];
        row.observation = Some(crate::tui::model::Observation {
            host: rdx_session::HostIdentity {
                node: "synthetic-node".into(),
                instance: hosting_instance('a'),
            },
            address: std::net::SocketAddr::new(address.into(), 49379),
        });
        state
    }

    /// The same row once its host answered that it does not allow this device.
    fn refusing(width: u16, height: u16) -> State {
        let mut state = listed(width, height);
        let row = &mut state.devices.items[0];
        (row.status, row.status_label) = (StatusKind::NotAllowed, "Not authorized");
        (row.host, row.observation) = (None, None);
        state
    }

    /// The detail pane says how this computer reaches the device in the words the list
    /// prints, under the row's last-seen line, and says nothing for a device with no route.
    #[test]
    fn the_detail_pane_says_how_the_device_is_reached_and_says_nothing_when_that_is_unknown() {
        let direct = "Connected directly over Tailscale";
        let relayed = "Relayed through Tailscale (fra): expect higher latency";
        for (width, height) in SIZES {
            for sentence in [direct, relayed] {
                let mut state = listed(width, height);
                state.devices.items[0].route_line = Some(sentence.to_owned());
                let said = detail_text(&state);
                let after_last_seen = said.split("Last seen").nth(1).unwrap_or_default();
                assert!(
                    after_last_seen.contains(sentence),
                    "{width}x{height}: {said}"
                );
            }
            let said = detail_text(&listed(width, height));
            assert!(!said.contains("Tailscale ("), "{width}x{height}: {said}");
            assert!(!said.contains("directly"), "{width}x{height}: {said}");
        }
    }

    /// A machine that answered as an RDX host on an earlier day says so in the detail pane
    /// while its host has not answered the list, and says nothing once it has.
    #[test]
    fn the_detail_pane_says_a_machine_was_an_rdx_host_until_its_host_answers() {
        for (width, height) in SIZES {
            let mut state = listed(width, height);
            state.devices.items[0].was_rdx_host = true;
            state.devices.items[0].is_answered = false;
            let said = detail_text(&state);
            let after_last_seen = said.split("Last seen").nth(1).unwrap_or_default();
            assert!(
                after_last_seen.contains("Was an RDX host"),
                "{width}x{height}: {said}"
            );
            state.devices.items[0].is_answered = true;
            let said = detail_text(&state);
            assert!(
                !said.contains("Was an RDX host"),
                "{width}x{height}: {said}"
            );
        }
    }

    #[test]
    fn a_host_that_does_not_allow_this_device_says_so_on_its_row_and_in_the_detail_pane() {
        let sentence = crate::refusal::NOT_ALLOWED;
        for (width, height) in SIZES {
            let state = refusing(width, height);
            let drawn = screen(&state);
            let row = line_with(&drawn, "! Synthetic host");
            assert!(row.contains("no access"), "{width}x{height}: {row}");
            // The status is read whole, also where it is wider than the pane's value column,
            // and the sentence under it, whole, in the pane's own lines.
            let said = detail_text(&state);
            let whole = format!("Status ! Not authorized {sentence}");
            assert!(said.contains(&whole), "{width}x{height}: {said}");
        }
        // Enter on that row asks the host again, and the key hint says so.
        let hints = screen(&refusing(80, 24));
        assert!(hints.contains("Enter ask again"), "{hints}");
        // The shortest pane a supported size leaves beside the notice of a refused join: what
        // happened is said whole, and what to do about it is left to the notice.
        let mut state = refusing(60, 16);
        state.notice = Some(notice(sentence));
        let said = detail_text(&state);
        let happened = "This device is not authorized to connect to that host. Source";
        assert!(said.contains(happened), "{said}");
        assert!(!said.contains("Its owner"), "{said}");
    }

    #[test]
    fn a_refused_join_says_the_refusal_whole_in_the_notice_and_the_log_at_both_sizes() {
        use crate::tui::app::{update, Msg};
        use crate::tui::session::SessionEvent;
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        use rdx_control::ViewerOutcome;
        let sentence = crate::refusal::NOT_ALLOWED;
        for (width, height) in SIZES {
            let mut state = listed(width, height);
            let key = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
            let at = state.now;
            update(&mut state, Msg::Key { key, at });
            told(&mut state, SessionEvent::Connecting);
            // What a viewer from before the access rule says of an attempt the host refused.
            let words = "The host connection failed.";
            told(&mut state, SessionEvent::ReasonOrRefusal(words.into()));
            told(
                &mut state,
                SessionEvent::Ended(ViewerOutcome::ConnectionLost),
            );
            // The host is asked before anything is said of the end.
            let asking = screen(&state);
            let step = "Checking access to the host… 0 s (up to 5 s)";
            assert!(asking.contains(step), "{width}x{height}:\n{asking}");
            assert!(!asking.contains(words), "{asking}");
            let is_refused = true;
            update(
                &mut state,
                Msg::AccessChecked {
                    check: 1,
                    is_refused,
                    version: None,
                    key_changed: None,
                },
            );
            told(
                &mut state,
                SessionEvent::Stopped(ViewerOutcome::ConnectionLost),
            );
            let drawn = screen(&state);
            for line in layout::notice_lines(sentence, width, layout::MAX_NOTICE_ROWS) {
                assert!(
                    drawn.contains(&line),
                    "{line:?} at {width}x{height}:\n{drawn}"
                );
            }
            assert!(drawn.contains("lines to add."), "{drawn}");
            assert!(line_with(&drawn, "! Synthetic host").contains("no access"));
            assert!(!drawn.contains("Checking access"), "{drawn}");
            // The log has it as the reason the join failed, in lines that fit its card. They
            // are looked for in the card's own rows, since the notice under it says the
            // sentence too. While that notice shows, the card of the smallest size is a row
            // shorter than the entry, and the sentence's last line is one scroll down.
            let mut log = String::new();
            for scroll in [0, state.max_log_scroll()] {
                state.overlay = Some(Overlay::Log(LogView { scroll }));
                log.push_str(&screen(&state));
                log.push('\n');
            }
            for line in layout::log_lines(sentence) {
                let row = format!("│   {line}");
                assert!(log.contains(&row), "{line:?} at {width}x{height}:\n{log}");
            }
        }
    }

    #[test]
    fn a_managed_join_shows_one_line_with_its_step_seconds_and_limit_wherever_one_looks() {
        use crate::tui::progress::Step;
        use crate::tui::session::SessionEvent;
        use ratatui::crossterm::event::KeyCode;
        use rdx_control::client_owner::AttemptPhase;
        for (width, height) in SIZES {
            let mut state = joining(width, height, KeyCode::Enter);
            stepped(&mut state, Step::Sending);
            told(&mut state, SessionEvent::Connecting);
            passed(&mut state, 2);
            stepped(&mut state, Step::Owner(AttemptPhase::Connecting));
            passed(&mut state, 3);
            // The interface closes the join 15 seconds after the request: 13 were left.
            let step = "Connecting to the host… 3 s (up to 13 s) · Synthetic";
            let drawn = screen(&state);
            assert_eq!(drawn.matches(step).count(), 1, "{width}x{height}:\n{drawn}");
            // It is the row above the prompt bar, and begins with the spinner.
            let rows: Vec<&str> = drawn.lines().collect();
            let row = rows.iter().position(|row| row.contains(step)).unwrap();
            assert!(rows[row + 1].contains('›'), "{drawn}");
            assert!(rows[row].starts_with(&format!(" {} ", text::spinner(state.frame))));
            // Whichever row is selected and whichever tab is open.
            state.devices.selected = 1;
            for tab in Tab::ALL {
                state.tab = tab;
                assert!(screen(&state).contains(step), "{tab:?} at {width}x{height}");
            }
            state.tab = Tab::Devices;
            // A running command keeps its line, and the join its own under it.
            state.running = Some(RunningCommand {
                label: "host detach".into(),
                reload: Reload::Host,
            });
            let busy = screen(&state);
            assert!(busy.contains("Running: host detach") && busy.contains(step));
            assert!(busy.contains("Synthetic second"), "{busy}");
            state.running = None;
            // The code prompt opens over it, and the line says what the join waits for. The
            // worker stamps the expiry a moment after the interface's last tick, which must
            // not show as a second the code does not have.
            let expires = state.now + std::time::Duration::from_millis(120_040);
            told(&mut state, SessionEvent::NeedCode { expires });
            let prompt = screen(&state);
            assert!(
                prompt.contains("Type the code shown by the host:"),
                "{prompt}"
            );
            assert!(prompt.contains("Waiting for the pairing code… 0 s (up to 120 s)"));
        }
    }

    #[test]
    fn the_line_goes_when_the_desktop_shows_and_a_long_notice_gives_it_a_row() {
        use crate::tui::session::SessionEvent;
        use ratatui::crossterm::event::KeyCode;
        for (width, height) in SIZES {
            let mut state = joining(width, height, KeyCode::Enter);
            // With the line the strip is as tall as a notice may be alone, and no taller.
            state.notice = Some(notice(&"A long notice that takes three rows. ".repeat(5)));
            assert_eq!(state.notice_rows(), 3);
            let drawn = screen(&state);
            let rows: Vec<&str> = drawn.lines().collect();
            let step = "Preparing the viewer… 0 s · Synthetic host";
            let line = rows.iter().position(|row| row.contains(step)).unwrap();
            // The notice is cut to the two rows above the line, and says that it was.
            assert!(rows[line - 2].contains("A long notice"), "{drawn}");
            assert!(rows[line - 1].trim_end().ends_with('…'), "{drawn}");
            state.notice = None;
            told(&mut state, SessionEvent::Connecting);
            told(&mut state, SessionEvent::Opened);
            assert!(screen(&state).contains("Waiting for the desktop… 0 s (up to 45 s)"));
            told(&mut state, SessionEvent::Connected);
            let shown = screen(&state);
            assert!(shown.contains("Remote desktop displayed."), "{shown}");
            assert!(!shown.contains("Waiting for the desktop…"), "{shown}");
        }
    }

    #[test]
    fn a_window_of_its_own_shows_its_steps_until_the_viewer_has_taken_it() {
        use crate::tui::progress::Step;
        use crate::tui::session::SessionEvent;
        use ratatui::crossterm::event::KeyCode;
        use rdx_control::client_owner::AttemptPhase;
        for (width, height) in SIZES {
            let mut state = joining(width, height, KeyCode::Char('o'));
            stepped(&mut state, Step::Sending);
            told(&mut state, SessionEvent::Connecting);
            told(&mut state, SessionEvent::Opened);
            passed(&mut state, 4);
            let opening = screen(&state);
            // The notice says where the desktop will show, and the line under it what waits.
            assert!(opening.contains("Opening the desktop in its own window…"));
            assert!(opening.contains("Waiting for the desktop… 4 s (up to 45 s) · Synthetic"));
            assert!(opening.contains("opening window"), "{opening}");
            stepped(&mut state, Step::Owner(AttemptPhase::TransferPending));
            assert!(screen(&state).contains("Confirming the viewer is ready… 0 s (up to 15 s)"));
            // Handing over has no limit that is known here, so none is claimed.
            stepped(&mut state, Step::HandingOff);
            passed(&mut state, 1);
            let handing = screen(&state);
            let line = line_with(&handing, "Handing the session to the viewer… 1 s");
            assert!(!line.contains("up to"), "{line}");
            told(&mut state, SessionEvent::HandedOff);
            let handed = screen(&state);
            assert!(
                handed.contains("The viewer now owns this session."),
                "{handed}"
            );
            assert!(!handed.contains("Handing the session"), "{handed}");
        }
    }

    #[test]
    fn a_step_inside_a_phase_shows_its_seconds_and_what_its_phase_has_left_at_both_sizes() {
        use crate::tui::progress::Step;
        use crate::tui::session::SessionEvent;
        use ratatui::crossterm::event::KeyCode;
        use rdx_control::client_owner::wire::AttemptStep;
        for (width, height) in SIZES {
            // A window of its own: the viewer's 45 seconds for the desktop are the only limit.
            let mut state = joining(width, height, KeyCode::Char('o'));
            stepped(&mut state, Step::Sending);
            told(&mut state, SessionEvent::Connecting);
            told(&mut state, SessionEvent::Opened);
            passed(&mut state, 4);
            stepped(&mut state, Step::Inside(AttemptStep::OfferSent));
            passed(&mut state, 2);
            let drawn = screen(&state);
            let step = "Offering video to the host… 2 s (up to 41 s) · Synthetic";
            assert_eq!(drawn.matches(step).count(), 1, "{width}x{height}:\n{drawn}");
            // The longest of the steps still has room for its limit in 60 columns.
            passed(&mut state, 1);
            stepped(&mut state, Step::Inside(AttemptStep::MediaConnected));
            passed(&mut state, 12);
            let drawn = screen(&state);
            let step = "Media connected; awaiting first frame… 12 s (up to 38 s)";
            assert!(drawn.contains(step), "{width}x{height}:\n{drawn}");
            // Each is a line of the join's entry in the log, with the time it took.
            told(&mut state, SessionEvent::HandedOff);
            state.overlay = Some(Overlay::Log(LogView { scroll: 0 }));
            let log = screen(&state);
            for needle in [
                "Waiting for the desktop… 4.0 s",
                "Offering video to the host… 3.0 s",
                "Media connected; awaiting first frame… 12.0 s",
                "Handed to the viewer after 19.0 s.",
            ] {
                assert!(log.contains(needle), "{needle:?} missing:\n{log}");
            }
        }
    }

    #[test]
    fn a_first_join_shows_the_viewer_being_installed_step_by_step() {
        use crate::component::InstallStage;
        use crate::tui::progress::Step;
        use ratatui::crossterm::event::KeyCode;
        for (width, height) in SIZES {
            let mut state = joining(width, height, KeyCode::Enter);
            stepped(&mut state, Step::CheckingViewer);
            passed(&mut state, 1);
            let checking = "Checking the installed viewer… 1 s · Synthetic host";
            assert!(screen(&state).contains(checking), "{width}x{height}");
            stepped(&mut state, Step::Installing(InstallStage::Downloading));
            passed(&mut state, 7);
            let drawn = screen(&state);
            // A download has no limit that is known, so none is claimed.
            let line = line_with(&drawn, "Downloading the viewer… 7 s · Synthetic host");
            assert!(!line.contains("up to"), "{line}");
            assert!(line_with(&drawn, "rdx").contains("◌ preparing"), "{drawn}");
            stepped(&mut state, Step::Installing(InstallStage::Publishing));
            assert!(screen(&state).contains("Installing the viewer… 0 s"));
        }
    }

    #[test]
    fn a_reconnect_shows_its_try_in_the_line_and_the_header_until_it_is_restored() {
        use crate::tui::progress::Step;
        use crate::tui::session::SessionEvent;
        use ratatui::crossterm::event::KeyCode;
        use rdx_control::client_owner::AttemptPhase;
        for (width, height) in SIZES {
            let mut state = joining(width, height, KeyCode::Enter);
            told(&mut state, SessionEvent::Connecting);
            told(&mut state, SessionEvent::Connected);
            let lost = rdx_control::ViewerOutcome::ConnectionLost;
            told(&mut state, SessionEvent::Ended(lost));
            let waiting = screen(&state);
            assert!(
                waiting.contains("Reconnecting (try 1 of 3)… 0 s"),
                "{waiting}"
            );
            assert!(line_with(&waiting, "rdx").contains("◐ reconnecting 1/3"));
            // The retry is sent a second later, and the owner's phases follow the try.
            passed(&mut state, 1);
            stepped(&mut state, Step::Owner(AttemptPhase::Connecting));
            passed(&mut state, 2);
            let trying = screen(&state);
            let step = "Reconnecting (try 1 of 3)… Connecting to the host… 2 s";
            let line = line_with(&trying, step);
            // The limit is said where there is room for it beside the try and the step.
            assert_eq!(line.contains("(up to 15 s)"), width == 80, "{line}");
            told(&mut state, SessionEvent::Connected);
            let restored = screen(&state);
            assert!(restored.contains("Connection restored."), "{restored}");
            assert!(!restored.contains("Reconnecting (try"), "{restored}");
        }
    }

    #[test]
    fn the_log_lists_a_failed_joins_steps_and_shows_its_whole_reason_at_both_sizes() {
        use crate::tui::progress::Step;
        use crate::tui::session::SessionEvent;
        use ratatui::crossterm::event::KeyCode;
        let reason = "The owner turned the request away because the host changed while \
            connecting. Press r to refresh the device list, then join again.";
        for (width, height) in SIZES {
            let mut state = joining(width, height, KeyCode::Enter);
            stepped(&mut state, Step::CheckingTarget);
            passed(&mut state, 2);
            told(&mut state, SessionEvent::Failed(reason.into()));
            state.overlay = Some(Overlay::Log(LogView { scroll: 0 }));
            let log = screen(&state);
            for needle in [
                "✗ join Synthetic host",
                "Preparing the viewer… 0.0 s",
                "Checking the target's status… 2.0 s",
            ] {
                assert!(log.contains(needle), "{needle:?} missing:\n{log}");
            }
            // The reason is wrapped under the line that says the join failed, in the same
            // rows at both sizes: its closing advice shows at the smallest size too.
            let rows: Vec<&str> = log.lines().collect();
            let failed = "Failed after 2.0 s:";
            let at = rows.iter().position(|row| row.contains(failed)).unwrap();
            let is_frame = |c: char| c == '│' || c.is_whitespace();
            let under: Vec<&str> = rows[at + 1..at + 4]
                .iter()
                .map(|row| row.trim_matches(is_frame))
                .collect();
            assert_eq!(under.join(" "), reason, "{width}x{height}:\n{log}");
        }
    }

    #[test]
    fn the_key_hints_offer_to_cancel_a_join_and_to_disconnect_once_the_desktop_showed() {
        use crate::tui::session::SessionEvent;
        use ratatui::crossterm::event::KeyCode;
        let mut state = joining(120, 24, KeyCode::Enter);
        told(&mut state, SessionEvent::Connecting);
        let drawn = screen(&state);
        let hints = line_with(&drawn, "Enter join");
        assert!(hints.contains("d cancel join"), "{hints}");
        assert!(hints.contains("Ctrl+C cancel join"), "{hints}");
        // A lost connection that is asked for again is still a session to disconnect.
        told(&mut state, SessionEvent::Connected);
        let lost = rdx_control::ViewerOutcome::ConnectionLost;
        told(&mut state, SessionEvent::Ended(lost));
        let drawn = screen(&state);
        let hints = line_with(&drawn, "Enter join");
        assert!(hints.contains("d disconnect"), "{hints}");
        assert!(hints.contains("Ctrl+C disconnect"), "{hints}");
        // The way out of a join is named at the smallest size too.
        let small = joining(60, 16, KeyCode::Enter);
        assert!(screen(&small).contains("Ctrl+C cancel join"));
    }

    #[test]
    fn the_detail_pane_says_which_step_the_join_from_its_device_is_in() {
        use crate::tui::progress::Step;
        use ratatui::crossterm::event::KeyCode;
        use rdx_control::client_owner::AttemptPhase;
        let mut state = joining(80, 24, KeyCode::Enter);
        stepped(&mut state, Step::Owner(AttemptPhase::Connecting));
        assert!(screen(&state).contains("Session        ◌ Connecting to the host…"));
        state.devices.selected = 1;
        assert!(!screen(&state).contains("Session        "));
    }

    fn listening(state: &mut State) -> &mut crate::tui::state::Listen {
        use crate::listener::selection::{Listener, State as Selection};
        state.listen.insert(crate::tui::state::Listen {
            run: 1,
            core: Listener::new(Selection::Listening),
            has_baseline_ended: true,
            is_watch_ready: true,
            lan: Vec::new(),
            is_lan_partial: false,
            lan_since: None,
            awaits_lan: false,
            used_rows: Vec::new(),
            skipped: Vec::new(),
            dismissals: Vec::new(),
            left: Vec::new(),
        })
    }

    #[test]
    fn listening_shows_in_the_header_the_local_groups_title_and_the_footer_at_every_width() {
        let mut state = state(120, 24);
        let off = screen(&state);
        assert!(off.contains("w auto-join") && !off.contains("· auto-join on"));
        assert!(!off.contains("Auto-join "), "{off}");
        listening(&mut state);
        let buffer = draw(&state);
        let on = rows_of(&buffer);
        assert!(line_with(&on, "rdx v").contains("Auto-join ● ON"), "{on}");
        // It opens viewer windows by itself, so it stands out from the chips that say all is well.
        assert!(modifier_of(&buffer, "● ON").contains(Modifier::BOLD));
        assert!(!modifier_of(&buffer, "● running").contains(Modifier::BOLD));
        assert!(line_with(&on, "Local (0)").contains("· auto-join on"));
        assert!(on.contains("w stop auto-join"));
        listening(&mut state).is_watch_ready = false;
        assert!(screen(&state).contains("Auto-join ◌ checking"));
        listening(&mut state);
        state.session = Session::Connected {
            label: "Synthetic host".into(),
        };
        assert!(screen(&state).contains("Auto-join ◌ paused"));

        // A header too narrow for every chip drops this one; the first group's title still
        // says it.
        let mut narrow = self::state(60, 16);
        listening(&mut narrow);
        narrow.session = Session::Recovering {
            label: "Synthetic host".into(),
            retries: 2,
        };
        let screen = self::screen(&narrow);
        assert!(!screen.contains("Auto-join ◌") && screen.contains("· auto-join on"));
        assert!(screen.contains("◐ reconnecting") && screen.contains("Tailscale ● running"));

        let mut unable = self::state(120, 24);
        unable.is_join_available = false;
        assert!(!self::screen(&unable).contains("w auto-join"));
    }

    #[test]
    fn the_card_of_new_hosts_lists_them_inert_with_their_trust_and_its_keys() {
        use crate::tui::state::{PickEntry, PickTarget, PickTrust, PickerCard};
        use rdx_control::client_owner::SelectionId;
        // Only the layout is checked here. Labels are cleaned when the card is built, which
        // the reducer's tests cover with a hostile name.
        let entry = |label: &str, trust, index| PickEntry {
            label: label.into(),
            trust,
            target: PickTarget::Lan(SelectionId::from_bytes([index; 32])),
        };
        for (width, height) in [(80, 24), (60, 16)] {
            let mut state = state(width, height);
            listening(&mut state);
            let mut entries = vec![
                entry("Synthetic one", PickTrust::Tailscale, 1),
                entry("Synthetic two", PickTrust::UnverifiedLan, 2),
            ];
            entries
                .extend((3..14).map(|index| entry("Synthetic more", PickTrust::PairedLan, index)));
            state.overlay = Some(Overlay::Picker(PickerCard {
                entries,
                selected: Some(1),
                offset: 0,
                opened_at: state.now,
            }));
            let buffer = draw(&state);
            let screen = rows(&buffer).join("\n");
            assert!(
                screen.contains("Auto-join: new hosts are available"),
                "{screen}"
            );
            assert!(line_with(&screen, "1. Synthetic one").contains("Tailscale"));
            assert!(line_with(&screen, "2. Synthetic two").contains("unverified"));
            // Eight of the thirteen fit; the card says there are more.
            assert!(screen.contains("8. Synthetic more") && !screen.contains("9. Synthetic"));
            assert!(screen.contains("13 hosts"), "{screen}");
            assert!(screen.contains("Enter join") && screen.contains("Esc skip all"));
            assert!(screen.contains("Auto-join ◐ host waiting") || width < 80);
        }
    }

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    #[test]
    fn the_card_of_a_hosts_apps_lists_them_with_the_finder_and_its_keys() {
        use crate::stream_picker::Picker;
        use crate::tui::state::AppsCard;
        use rdx_session::HostApp;
        let app = |number: usize, name: &str| HostApp {
            id: format!("com.example.app{number:02}"),
            name: name.into(),
            is_running: number == 0,
        };
        // A name from the network is cleaned, and a long one is cut inside the card.
        let long = "Synthetic app with a name too long to fit in the card at the smallest size";
        let mut apps = vec![
            app(0, "Synthetic app 00"),
            app(1, "Synthetic\u{1b}[31m app 01"),
        ];
        apps.push(app(2, long));
        apps.extend((3..12).map(|number| app(number, &format!("Synthetic app {number:02}"))));
        let card = |problem: Option<&str>| AppsCard {
            value: "synthetic-host".into(),
            label: "synthetic-host".into(),
            finder: Picker::new(&apps, AppsCard::ROWS),
            has_more: true,
            opened_at: Instant::now(),
            problem: problem.map(str::to_owned),
        };
        for (width, height) in [(80, 24), (60, 16)] {
            let mut state = state(width, height);
            state.overlay = Some(Overlay::Apps(card(None)));
            let screen = screen(&state);
            assert!(screen.contains("Apps on synthetic-host"), "{screen}");
            assert!(line_with(&screen, "Synthetic app 00").contains("> Synthetic app 00"));
            assert!(line_with(&screen, "Synthetic app 00").contains("(running)"));
            assert!(!screen.contains('\u{1b}'), "{screen}");
            assert!(screen.contains("app 01"), "{screen}");
            // Eight of the twelve fit.
            assert!(
                screen.contains("app 07") && !screen.contains("app 08"),
                "{screen}"
            );
            assert!(screen.contains("The host has more apps"), "{screen}");
            assert!(screen.contains("Find an app:"), "{screen}");
            assert!(screen.contains("Enter open") && screen.contains("Esc close"));
            // Every row of the card, the cut one included, ends at the card's own border.
            let top = line_with(&screen, "Apps on");
            let left = top[..top.find("╭ Apps on").unwrap()].chars().count();
            for needle in ["Synthetic app with", "Find an app:", "Enter open"] {
                let row: Vec<char> = line_with(&screen, needle).chars().collect();
                assert_eq!((row[left], row[left + 57]), ('│', '│'), "{needle}");
            }
            state.overlay = Some(Overlay::Apps(card(Some("No listed app fits that."))));
            let refused = self::screen(&state);
            assert!(refused.contains("No listed app fits that."), "{refused}");
            assert!(!refused.contains("Type to filter"), "{refused}");
        }
    }

    /// The Settings card holds the selected row, its note and its keys whole, with the group
    /// headings, in the smallest window too, and marks the selected row by more than its
    /// highlight. Its list is longer than that window, so it scrolls with the selection to
    /// the last row and back.
    #[test]
    fn the_settings_card_scrolls_with_the_selection_and_keeps_the_note_whole_in_the_smallest_window(
    ) {
        use crate::local_settings::Read;
        use crate::tui::settings::{Row, SettingsCard, ViewerRead};
        use rdx_devices::settings::{CodecChoice, ViewerSettings};
        for (width, height) in [(80, 24), (60, 16)] {
            let mut state = state(width, height);
            state.settings.has_agent_server = true;
            state.settings.is_built_to_update = false;
            state.settings.read = Read::Unreadable("synthetic".into());
            state.settings.viewer = ViewerRead::Read {
                settings: ViewerSettings {
                    frame_rate_cap: 144,
                    codec: CodecChoice::Hevc,
                    ..ViewerSettings::default()
                },
                decodable: 0b011,
            };
            let mut open_on = |selected| {
                state.overlay = Some(Overlay::Settings(SettingsCard { selected }));
                self::screen(&state)
            };
            let screen = open_on(Row::AgentControl);
            assert!(line_with(&screen, "Theme").contains("night"), "{screen}");
            let update = line_with(&screen, "Update at launch");
            assert!(update.contains("does not apply here"), "{screen}");
            let agent = line_with(&screen, "Agent control (MCP)");
            assert!(agent.contains("› Agent control"), "{screen}");
            assert!(agent.contains("off: cannot be read"), "{screen}");
            assert!(
                screen.contains("cannot be read, so this counts as"),
                "{screen}"
            );
            assert!(screen.contains("Enter change") && screen.contains("Esc close"));
            assert!(screen.contains("│ Viewer"), "{screen}");
            let top = line_with(&screen, "╭ Settings");
            let left = top[..top.find("╭ Settings").unwrap()].chars().count();
            for needle in ["Theme", "Agent control (MCP)", "saves it again."] {
                let row: Vec<char> = line_with(&screen, needle).chars().collect();
                assert_eq!((row[left], row[left + 59]), ('│', '│'), "{needle}");
            }

            let screen = open_on(Row::Codec);
            let cap = line_with(&screen, "Frame-rate cap");
            assert!(cap.contains("144 fps"), "{screen}");
            assert!(line_with(&screen, "› Codec").contains("HEVC"), "{screen}");
            assert!(!screen.contains("Update at launch"), "{screen}");

            let last = *Row::shown().last().unwrap();
            let screen = open_on(last);
            assert!(screen.contains("│ Privacy"), "{screen}");
            assert!(line_with(&screen, "› Default quality priority").contains("…"));
            assert!(!screen.contains("Update at launch"), "{screen}");
            let screen = open_on(Row::Theme);
            assert!(line_with(&screen, "› Theme").contains("night"), "{screen}");
            assert!(screen.contains("│ Interface"), "{screen}");
        }
    }

    /// Every note the card can show, in every build and environment, fits the rows the card
    /// keeps for it in the smallest window, so none is cut.
    #[test]
    fn every_note_of_the_settings_card_fits_its_rows_in_the_smallest_window() {
        use crate::local_settings::Read;
        use crate::quality_cmd::DefaultRead;
        use crate::share_name::Shared;
        use crate::tui::settings::{note, PrivacyRead, Row, ViewerRead};
        use rdx_devices::quality::Mode;
        use rdx_devices::settings::ViewerSettings;
        let columns = 60 - 2 - 1;
        let fits = |state: &State| {
            for row in Row::ALL {
                let note = note(state, row);
                let rows = text::wrap_whole(&note, columns).len();
                assert!(
                    rows <= modal::SETTINGS_NOTE_ROWS,
                    "{row:?} takes {rows} rows: {note}"
                );
            }
        };
        let mut state = state(60, 16);
        for viewer in [
            ViewerRead::Unread,
            ViewerRead::Refused(crate::viewer_settings_cmd::ISOLATED.into()),
            ViewerRead::Refused(crate::viewer_settings_cmd::NO_APP.into()),
            ViewerRead::Read {
                settings: ViewerSettings::default(),
                decodable: 0b011,
            },
        ] {
            state.settings.viewer = viewer;
            fits(&state);
        }
        let default = |is_unreadable| DefaultRead {
            mode: Mode::Manual,
            priority: 2,
            is_unreadable,
        };
        fn refused<T>() -> Result<T, String> {
            Err(crate::quality_cmd::ISOLATED.to_owned())
        }
        for privacy in [
            PrivacyRead::Unread,
            PrivacyRead::Read {
                name_sharing: refused(),
                default_quality: refused(),
            },
            PrivacyRead::Read {
                name_sharing: Ok(Shared::Unreadable),
                default_quality: Ok(default(true)),
            },
            PrivacyRead::Read {
                name_sharing: Ok(Shared::On),
                default_quality: Ok(default(false)),
            },
        ] {
            state.settings.privacy = privacy;
            fits(&state);
        }
        for is_unreadable in [false, true] {
            for has_environment in [false, true] {
                for is_built in [false, true] {
                    state.settings.read = if is_unreadable {
                        Read::Unreadable("synthetic".into())
                    } else {
                        Read::Saved(Default::default())
                    };
                    state.settings.env_theme = has_environment.then_some(ThemeKind::Terminal);
                    state.settings.is_update_opted_out = has_environment;
                    state.settings.is_built_to_update = is_built;
                    state.settings.has_agent_server = is_built;
                    fits(&state);
                }
            }
        }
        state.theme = Theme::resolve(None, Some("1"));
        fits(&state);
    }

    /// `,` stands on the row of the other keys that open what is not a tab, whole in the
    /// smallest window.
    #[test]
    fn the_help_card_names_the_settings_key() {
        let mut state = state(60, 20);
        state.overlay = Some(Overlay::Help);
        let screen = screen(&state);
        let row = line_with(&screen, "r l ,");
        assert!(
            row.contains("refresh; log of commands and joins; settings"),
            "{row}"
        );
        assert!(row.trim_end().ends_with('│'), "{row}");
    }

    #[test]
    fn the_help_card_names_the_listening_key_only_where_joining_works() {
        let mut state = state(80, 24);
        state.overlay = Some(Overlay::Help);
        let needle = "auto-join new hosts on/off";
        let row = screen(&state);
        let row = line_with(&row, needle);
        assert!(row.contains(" w ") && row.contains("/autojoin"), "{row}");
        state.is_join_available = false;
        assert!(!screen(&state).contains(needle));
    }

    /// `count` machines in the tailnet, the first `tracked` of them tracked, and one tracked
    /// machine more that the tailnet no longer lists.
    fn tracking(state: &mut State, count: usize, tracked: usize) {
        use crate::tracked_devices::Change;
        let mut track = |node: String, name: String| {
            let change = Change::Add { node, name };
            state.tracking.tracked.apply(&change).unwrap();
        };
        for index in 0..tracked {
            track(
                format!("node-{index:02}"),
                format!("Synthetic host {index:02}"),
            );
        }
        if tracked > 0 {
            track("node-gone".into(), "Old studio".into());
        }
        state.tracking.file = crate::tui::state::TrackedFile::Read;
        state.tracking.machines = (0..count)
            .map(|index| crate::discovery::Machine {
                node: format!("node-{index:02}"),
                name: format!("Synthetic host {index:02}"),
                is_online: Some(index % 2 == 0),
            })
            .collect();
        state.tracking.load.is_loaded = true;
    }

    fn track_card() -> Overlay {
        Overlay::Track(crate::tui::state::TrackCard {
            cursor: crate::tui::state::Cursor::default(),
        })
    }

    #[test]
    fn the_track_card_lists_each_machine_with_its_mark_and_scrolls_at_the_smallest_size() {
        for (width, height) in [(80, 24), (60, 16)] {
            let mut state = state(width, height);
            tracking(&mut state, 20, 2);
            state.overlay = Some(track_card());
            state.notify("Tracking Synthetic host 01.", Tone::Good);
            let screen = screen(&state);
            assert!(screen.contains("Track devices"), "{screen}");
            assert!(screen.contains("3 tracked"), "{screen}");
            let gone = line_with(&screen, "Old studio");
            assert!(
                gone.contains("[x]") && gone.contains("not in tailnet"),
                "{gone}"
            );
            let tracked = line_with(&screen, "Synthetic host 00");
            assert!(
                tracked.contains("[x]") && tracked.contains("online"),
                "{tracked}"
            );
            let visible = layout::track_rows(state.size, state.notice_rows(), false);
            let machines = screen.lines().filter(|line| line.contains("] "));
            assert_eq!(machines.count(), visible, "{screen}");
            // Twenty-one machines fit neither size, and the card says how to see the rest.
            assert!(screen.contains("(21, ↑↓ scrolls)"), "{screen}");
            assert!(screen.contains("a add · r remove · Space toggle · Esc close"));
            // The notice that answers a key and the card's own key hints stay in view.
            assert!(screen.contains("Tracking Synthetic host 01."), "{screen}");
            let footer = screen.lines().last().unwrap();
            assert!(
                footer.contains("a add") && footer.contains("Esc close"),
                "{footer}"
            );
        }
        assert_eq!(layout::track_rows(Size::new(60, 16), 1, false), 6);
    }

    #[test]
    fn the_track_card_follows_its_highlight_and_says_what_it_cannot_list() {
        let mut state = state(60, 16);
        tracking(&mut state, 12, 0);
        let mut card = crate::tui::state::TrackCard {
            cursor: crate::tui::state::Cursor::default(),
        };
        card.cursor
            .select(11, 12, layout::track_rows(state.size, 1, false));
        state.overlay = Some(Overlay::Track(card));
        let scrolled = screen(&state);
        assert!(scrolled.contains("Nothing tracked: every machine is scanned"));
        let last = line_with(&scrolled, "Synthetic host 11");
        assert!(last.contains("[ ]") && last.contains("offline"), "{last}");
        assert!(!scrolled.contains("Synthetic host 00"), "{scrolled}");

        state.overlay = Some(track_card());
        state.tracking.machines.clear();
        assert!(screen(&state).contains("No other machine of yours is in Tailscale."));
        state.tracking.load.error = Some(rdx_words::TAILSCALE_NOT_RUNNING.into());
        assert!(screen(&state).contains(tailscale_stopped_reason()));
        state.tracking.load.error = None;
        state.tracking.load.begin();
        assert!(screen(&state).contains("Reading Tailscale"));
        state.tracking.file = crate::tui::state::TrackedFile::Unreadable;
        assert!(screen(&state).contains("Tracking is unavailable"));
    }

    /// The track card has one row for why Tailscale could not be read, and `/track <name>`
    /// answers with a notice. Where RDX asks no Tailscale program both say so whole in the
    /// narrowest window, the fact first: what a command prints of a refused program was cut
    /// there after "RDX found a Tailscale program where it looks for one".
    #[test]
    fn the_track_card_and_a_notice_say_whole_that_no_tailscale_program_is_asked() {
        use crate::tui::app::{update, Msg};
        use crate::tui::state::TrackQuery;
        for (width, height) in [(80, 24), (60, 16)] {
            for (unread, _, row) in unasked_cases() {
                let mut state = state(width, height);
                state.tracking.query = Some(TrackQuery::Track("studio".into()));
                let read = crate::tui::model::Trackable {
                    machines: Err(unread),
                    tracked: Some(crate::tracked_devices::Tracked::default()),
                };
                let seq = state.tracking.load.begin();
                update(&mut state, Msg::Trackable { seq, read });
                let answered = screen(&state);
                let notice = line_with(&answered, row);
                assert!(!notice.contains(['…', '│']), "{width}:\n{answered}");
                state.notice = None;
                state.overlay = Some(track_card());
                let card = screen(&state);
                // The card's own row, between its borders.
                let inside = card.split('│').find(|part| part.contains(row));
                assert!(inside.is_some_and(|part| !part.contains('…')), "{card}");
            }
        }
    }

    #[test]
    fn the_track_card_names_this_computer_and_says_why_it_is_not_listed() {
        let whole = "(not listed: it cannot join itself)";
        for (width, height, reason) in [(100, 30, whole), (80, 24, whole), (60, 16, "(not listed)")]
        {
            let mut state = state(width, height);
            tracking(&mut state, 20, 2);
            state.overlay = Some(track_card());
            assert!(!screen(&state).contains("This computer"));
            state.this_computer = Some("Synthetic studio".into());
            let screen = screen(&state);
            let lines: Vec<&str> = screen.lines().collect();
            let at = |needle: &str| lines.iter().position(|line| line.contains(needle));
            let line = at("This computer: ").expect("the line about this computer");
            let wanted = format!("This computer: Synthetic studio {reason}");
            assert!(lines[line].contains(&wanted), "{screen}");
            assert!(line < at("3 tracked").unwrap(), "{screen}");
            // The line takes a row from the machines, not from the card's own keys.
            assert!(screen.contains("│ a add · r remove"), "{screen}");
            assert!(screen.contains("(21, ↑↓ scrolls)"), "{screen}");
        }
    }

    /// The title row, with this computer named `name` by Tailscale.
    fn header_on(state: &mut State, name: &str) -> String {
        state.this_computer = Some(name.into());
        screen(state).lines().next().unwrap().to_owned()
    }

    #[test]
    fn the_header_names_the_computer_it_runs_on_and_keeps_the_chips() {
        const VERSION: &str = concat!("rdx v", env!("CARGO_PKG_VERSION"));
        for (width, height) in [(100, 30), (80, 24), (60, 16)] {
            let mut state = state(width, height);
            // Tailscale gave no name: nothing is made up, and the version stays.
            let unnamed = screen(&state);
            let unnamed = unnamed.lines().next().unwrap();
            assert!(
                unnamed.contains(VERSION) && !unnamed.contains(" on "),
                "{unnamed}"
            );
            listening(&mut state);
            let header = header_on(&mut state, "Studio");
            let at = format!("{width}x{height}: {header}");
            assert!(header.contains(" on Studio "), "{at}");
            assert!(header.contains("Auto-join ● ON"), "{at}");
            assert!(header.contains("Tailscale ● running"), "{at}");
        }
        // Control characters in a name never reach the terminal.
        let mut wide = state(100, 30);
        let hostile = header_on(&mut wide, "Stu\u{1b}[31mdio");
        assert!(hostile.contains(" on Stu[31mdio "), "{hostile}");
        assert!(
            hostile.contains(VERSION) && hostile.contains("Host "),
            "{hostile}"
        );
        // A long name is cut where the chips begin, and the chips that matter all stay.
        let mut narrow = state(60, 16);
        listening(&mut narrow);
        let cut = header_on(&mut narrow, "Synthetic host with a long name");
        assert!(cut.contains(" on Synth") && cut.contains("… "), "{cut}");
        assert!(!cut.contains("long name"), "{cut}");
        assert!(cut.contains("Auto-join ● ON") && cut.contains("Tailscale ● running"));
    }

    #[test]
    fn the_devices_tab_says_which_machines_are_scanned_and_how_to_change_that() {
        for (width, height) in [(80, 24), (60, 16)] {
            let mut state = state(width, height);
            let unread = screen(&state);
            assert!(!unread.contains("t to ch"), "{unread}");
            tracking(&mut state, 3, 0);
            let off = screen(&state);
            assert!(off.contains("Scanning all · t to choose"), "{off}");
            tracking(&mut state, 3, 2);
            let on = screen(&state);
            // It is the last line of the Tailscale group, under the machines it is about.
            let line = heading_row(&on, "3 tracked · t to change");
            assert!(line > heading_row(&on, "◐ Synthetic sec"), "{on}");
            assert!(line < heading_row(&on, " Offline (0) "), "{on}");
            // The line takes a row of its own and hides no device.
            assert!(on.contains("● Synthetic host") && on.contains("◐ Synthetic sec"));
        }
    }

    #[test]
    fn the_footer_names_the_tracking_keys_where_there_is_room() {
        let mut state = state(120, 24);
        tracking(&mut state, 3, 2);
        let untracked = screen(&state);
        let footer = line_with(&untracked, "Ctrl+C quit");
        assert!(
            footer.contains("t track") && !footer.contains("u untrack"),
            "{footer}"
        );
        state.devices.items[0].id = "tailscale:node-00".into();
        let tracked = screen(&state);
        assert!(line_with(&tracked, "Ctrl+C quit").contains("u untrack"));
        state.overlay = Some(Overlay::Help);
        let help = screen(&state);
        // The row is whole: it is exactly as wide as the card.
        assert!(
            help.contains("t u         Devices tab: track, untrack; Host tab: access│"),
            "{help}"
        );
    }

    mod host_access {
        use super::*;
        use crate::host_access::rule::Standing;
        use crate::host_access::snippet::{Snippet, Source};
        use crate::host_access::view::{Grant, Row, View};
        use crate::tui::host_access::Reading;
        use crate::tui::state::{AccessCard, AccessShows};

        fn read(standing: Standing, tried: usize) -> Option<Reading> {
            let tried = Some(tried);
            Some(Reading::Read {
                standing,
                tried,
                lookup: None,
            })
        }

        /// The Host tab's line, without the border of the card it stands in.
        fn access_line(state: &State) -> String {
            let screen = screen(state);
            let line = line_with(&screen, "Tailscale access");
            line.trim_matches(['│', ' ']).to_owned()
        }

        const OLDER: &str = "older host running: admits every device";
        const UNCHECKED: &str = "running host could not be checked";

        #[test]
        fn the_host_tab_states_the_rule_only_for_a_confirmed_host_and_counts_refused_devices() {
            use Standing::*;
            for (width, height) in [(80, 24), (60, 16)] {
                let mut state = state(width, height);
                state.tab = Tab::Host;
                assert!(access_line(&state).ends_with("checking…"));
                // Each is whole at both sizes.
                for (standing, words) in [
                    (NoHost, "only granted devices"),
                    (Confirmed, "only granted devices"),
                    (Older, OLDER),
                    (Unchecked, UNCHECKED),
                ] {
                    state.host_access = read(standing, 0);
                    let expected = format!("Tailscale access {words}");
                    assert_eq!(access_line(&state), expected, "{width}x{height}");
                    assert!(!screen(&state).contains("tried to reach"));
                }
                // A confirmed host whose report says it found no Tailscale program to ask
                // lets nobody in, whatever the rule: an elevated Windows host refuses a
                // Scoop install that this interface, without elevation, reads Tailscale by.
                state.host_access = Some(Reading::Read {
                    standing: Confirmed,
                    tried: Some(0),
                    lookup: Some(rdx_session::access::HostLookup::NotFound),
                });
                let nobody = "Tailscale access nobody: host has no Tailscale to ask";
                assert_eq!(access_line(&state), nobody, "{width}x{height}");
                state.host_access = Some(Reading::Isolated);
                assert!(access_line(&state).ends_with("not read (RDX_STATE_DIR is set)"));

                state.host_access = read(Confirmed, 1);
                let one = "1 device tried to reach this host · t shows it";
                assert!(screen(&state).contains(one), "{}", screen(&state));
                state.host_access = read(Confirmed, 12);
                let several = "12 devices tried to reach this host · t shows them";
                assert!(screen(&state).contains(several), "{}", screen(&state));
            }
        }

        /// The host's state from its first row to its last, the access line in `words` and
        /// every key that applies are in the Host tab's card.
        fn assert_state_access_and_keys(state: &State, words: &str) {
            let card = assert_keys_in_card(state);
            let access = format!("Tailscale access {words}");
            for needle in ["Status ● Hosting", "Pairing", access.as_str()] {
                assert!(card.contains(needle), "{needle:?} missing:\n{card}");
            }
        }

        /// The smallest window beside a running host with every key offered is where the tab
        /// has the least room: a macOS host reports seven rows of state there, and both a
        /// background host and one started from here have six keys. The state stays, but for
        /// the row that only says the host is listening, and so do who the host lets in and
        /// every key, whatever else gives way: the keys must then fit one row, since a
        /// second one takes the row of the access line.
        #[test]
        fn the_smallest_host_tab_keeps_the_access_line_and_every_key_beside_a_running_host() {
            let fullest: &[fn(&mut State)] = &[
                |state| hosting(state, HostLifetime::Native {}),
                #[cfg(any(
                    target_os = "macos",
                    target_os = "linux",
                    all(target_os = "windows", feature = "windows-host-catalog")
                ))]
                own_host,
            ];
            for arrange in fullest {
                let mut state = state(60, 16);
                state.tab = Tab::Host;
                state.has_read_lan_hosting = true;
                state.lan_hosting = Some(true);
                arrange(&mut state);
                state.host_access = read(Standing::Older, 0);
                assert_state_access_and_keys(&state, OLDER);
                state.host_access = read(Standing::Confirmed, 3);
                assert_state_access_and_keys(&state, "only granted devices");
                // The line about LAN hosting stays: `L` is offered, so the tab says what it
                // would turn around. On macOS and Linux the row that only says the host is
                // listening went, and the count of refused devices gives way as well: the
                // card of `t` lists the devices. A Windows host reports fewer rows of state,
                // and the tab has room for all of them.
                let card = card_words(&state);
                assert!(card.contains("│ LAN hosting checking… │"), "{card}");
                let counts = card.contains("3 devices tried to reach this host");
                let has_room = cfg!(target_os = "windows");
                assert_eq!(counts, has_room, "{card}");
            }
        }

        fn row(name: &str, grant: Grant, tried: Option<u64>) -> Row {
            Row {
                name: name.into(),
                own_name: Some(name.into()),
                node: None,
                grant,
                tried,
            }
        }

        /// The card on what it `shows`, from the line at `offset`, with no device selected
        /// and nothing to answer.
        fn open(state: &mut State, shows: AccessShows, offset: usize) {
            state.overlay = Some(Overlay::Access(AccessCard {
                shows,
                offset,
                selected: None,
                answer: None,
            }));
        }

        /// What a read of the devices left for the card: it lists nothing before one.
        fn viewed(state: &mut State, view: View) {
            let seq = state.access.load.begin();
            crate::tui::host_access::on_view(state, seq, view);
        }

        fn rows_read(state: &mut State, rows: Vec<Row>) {
            let view = View {
                rows,
                ..View::default()
            };
            viewed(state, view);
        }

        /// The lines for every device.
        fn snippet(json: Vec<String>) -> Snippet {
            Snippet {
                json,
                source: Source::Everyone,
                command: Some("rdx host access snippet --all".into()),
            }
        }

        /// The card's row that holds `needle`, each run of spaces as one. The card is drawn
        /// over the tab, whose own borders part it from what shows beside it.
        fn card_row(shown: &str, needle: &str) -> String {
            let mut cells = line_with(shown, needle).split('│');
            let cell = cells.find(|cell| cell.contains(needle)).unwrap_or_default();
            cell.split_whitespace().collect::<Vec<_>>().join(" ")
        }

        #[test]
        fn the_access_card_lists_each_device_with_its_grant_and_when_it_was_refused() {
            for (width, height) in [(80, 24), (60, 16)] {
                let mut state = state(width, height);
                state.tab = Tab::Host;
                state.host_access = read(Standing::Confirmed, 2);
                let devices = View {
                    rows: vec![
                        row("Den\u{1b}[31m", Grant::NotUnderstood, Some(90_000)),
                        row("Loft", Grant::Unknown, None),
                        row("Studio", Grant::Granted, None),
                        row("Synthetic host", Grant::NotGranted, Some(125)),
                    ],
                    ..View::default()
                };
                viewed(&mut state, devices);
                open(&mut state, AccessShows::Devices, 0);
                let shown = screen(&state);
                let at = format!("{width}x{height}:\n{shown}");
                let words = |needle: &str| card_row(&shown, needle);
                assert_eq!(
                    words("Tailscale access:"),
                    "Tailscale access: only granted devices"
                );
                assert_eq!(words("Studio"), "Studio granted", "{at}");
                assert_eq!(
                    words("Synthetic host "),
                    "Synthetic host not granted tried 2 min ago"
                );
                assert_eq!(
                    words("Den"),
                    "Den[31m not understood tried 1 day ago",
                    "{at}"
                );
                assert_eq!(words("Loft"), "Loft unknown", "{at}");
                assert!(!shown.contains('\u{1b}'), "{at}");
                // Under the four devices stands what the command says after the rule. The
                // smallest window has six lines for all of that, and says that they scroll.
                let heading = if height == 16 {
                    "Your devices and the grant each holds (↑↓ scrolls):"
                } else {
                    "Your devices and the grant each holds"
                };
                for needle in ["╭ Tailscale access ", heading, "s snippet"] {
                    assert!(shown.contains(needle), "{needle:?} missing, {at}");
                }
                // The card's keys, all of them: none saves who the host lets in.
                let keys = "↑↓ select · s lines · S all · w wait · r refresh · Esc";
                assert_eq!(words("r refresh"), keys, "{at}");
                // The device that `s` would make the lines for stands out from the others.
                let (shows, selected) = (AccessShows::Devices, Some(2));
                state.overlay = Some(Overlay::Access(AccessCard {
                    shows,
                    offset: 0,
                    selected,
                    answer: None,
                }));
                let drawn = draw(&state);
                let (chosen, other) = (modifier_of(&drawn, "Studio"), modifier_of(&drawn, "Loft"));
                assert_ne!(chosen, other, "{at}");
                state.access.load.begin();
                assert!(screen(&state).contains("Reading Tailscale…"));
            }
        }

        /// Where RDX asks no Tailscale program the card lists no grant, and says why whole,
        /// as the command does: with the host's own line about a program that is found and
        /// not asked, so that nobody goes looking for an install that is there.
        #[test]
        fn the_access_card_says_why_no_tailscale_program_is_asked() {
            use crate::discovery::{NoProgram, Unread};
            let line = "RDX does not use /usr/local/bin/tailscale: the program belongs to another account. Tailscale stays unavailable until that is corrected or Tailscale.app is installed.";
            let mut state = state(80, 24);
            state.tab = Tab::Host;
            state.host_access = read(Standing::Confirmed, 0);
            let refused = View {
                unread: Some(Unread::NoProgram(NoProgram::Refused(line.into()))),
                ..View::default()
            };
            viewed(&mut state, refused);
            open(&mut state, AccessShows::Devices, 0);
            let shown = screen(&state);
            for needle in [
                "RDX found a Tailscale program where it looks for one and",
                "RDX does not use /usr/local/bin/tailscale: the program",
                "belongs to another account.",
            ] {
                assert!(shown.contains(needle), "{needle:?} missing:\n{shown}");
            }
            assert!(!shown.contains("No other device of yours"), "{shown}");
        }

        /// An elevated Windows host refuses a Scoop install that this interface, without
        /// elevation, reads Tailscale through. Where the interface's own read of the host
        /// finds a report that names it and says it has no Tailscale program to ask, the card
        /// says so whole in the host's words, above what it read itself, and the Devices tab
        /// says it in a row of its own, as `rdx list` does in a warning. Without the word
        /// neither says anything of it.
        #[test]
        fn the_card_and_the_devices_tab_say_that_the_running_host_has_no_tailscale_to_ask() {
            use rdx_session::access::HostLookup;
            let line = r"RDX does not use ~\scoop\apps\tailscale\current\tailscale.exe: an elevated RDX does not run a program from the account's own folders. Tailscale stays unavailable to it until Tailscale is installed with its own installer.";
            let host_row = rdx_words::TUI_HOST_NO_PROGRAM_ROW;
            let mut state = state(80, 24);
            state.tab = Tab::Host;
            state.host_access = Some(Reading::Read {
                standing: Standing::Confirmed,
                tried: Some(0),
                lookup: Some(HostLookup::Refused { line: line.into() }),
            });
            let devices = View {
                rows: vec![row("Studio", Grant::Granted, None)],
                ..View::default()
            };
            viewed(&mut state, devices);
            open(&mut state, AccessShows::Devices, 0);
            let shown = screen(&state);
            for needle in [
                "This computer's running host finds a Tailscale program",
                "nobody in over Tailscale:",
                r"~\scoop\apps\tailscale\current\tailscale.exe: an elevated",
            ] {
                assert!(shown.contains(needle), "{needle:?} missing:\n{shown}");
            }
            state.overlay = None;
            state.tab = Tab::Devices;
            assert!(screen(&state).contains(host_row), "{}", screen(&state));
            state.host_access = read(Standing::Confirmed, 0);
            assert!(!screen(&state).contains(host_row), "{}", screen(&state));
        }

        /// The card's first line is the Host tab's wording, and its longest ones are as whole
        /// in the card as they are on the tab.
        #[test]
        fn the_access_card_says_the_rule_whole_in_its_longest_wordings() {
            for (width, height) in [(80, 24), (60, 16)] {
                let mut state = state(width, height);
                state.tab = Tab::Host;
                open(&mut state, AccessShows::Devices, 0);
                for (standing, words) in
                    [(Standing::Older, OLDER), (Standing::Unchecked, UNCHECKED)]
                {
                    state.host_access = read(standing, 0);
                    let shown = screen(&state);
                    assert_eq!(
                        card_row(&shown, "Tailscale access:"),
                        format!("Tailscale access: {words}"),
                        "{width}x{height}:\n{shown}"
                    );
                }
            }
        }

        /// `S` among the devices is in the strip of key hints where there is room, and the
        /// hints that were whole in the smallest window stay whole there.
        #[test]
        fn the_hints_under_the_access_card_offer_the_lines_for_every_member_device() {
            let mut state = state(100, 24);
            state.tab = Tab::Host;
            open(&mut state, AccessShows::Devices, 0);
            let hints = screen(&state).lines().last().unwrap_or_default().to_owned();
            assert!(hints.contains("S all"), "{hints}");
            open(&mut state, AccessShows::Snippet, 0);
            let hints = screen(&state).lines().last().unwrap_or_default().to_owned();
            assert!(!hints.contains("S all"), "{hints}");
        }

        #[test]
        fn the_access_card_scrolls_what_does_not_fit_and_shows_the_snippet_or_why_there_is_none() {
            let mut state = state(60, 16);
            state.tab = Tab::Host;
            let named =
                |index: usize| row(&format!("Synthetic host {index:02}"), Grant::Granted, None);
            rows_read(&mut state, (0..20).map(named).collect());
            open(&mut state, AccessShows::Devices, 5);
            let shown = screen(&state);
            assert!(shown.contains("Your devices and the grant each holds (↑↓ scrolls):"));
            assert!(!shown.contains("Synthetic host 04") && shown.contains("Synthetic host 05"));
            assert!(!shown.contains("Synthetic host 12"), "{shown}");
            // The keys under the card and the hints under the screen are both whole.
            let keys = "↑↓ select · s lines · S all · w wait · r refresh · Esc";
            assert!(shown.contains(keys), "{shown}");
            let hints = shown.lines().last().unwrap_or_default();
            for hint in ["↑↓ select", "s snippet", "r refresh", "Esc close"] {
                assert!(hints.contains(hint), "{hint:?} missing: {hints}");
            }
            // The card ends in what the command says after the rule: where access is given,
            // and how this computer is reached while a device has no grant.
            open(&mut state, AccessShows::Devices, 1_000);
            let shown = screen(&state);
            assert_eq!(card_row(&shown, "itself."), "computer itself.", "{shown}");

            open(&mut state, AccessShows::Snippet, 0);
            let json = ["\"hosts\": {", "  \"synthetic-host\": \"192.0.2.1\"", "},"];
            state.access.snippet = Some(Ok(snippet(json.map(str::to_owned).to_vec())));
            let shown = screen(&state);
            for needle in [
                "Lines for the tailnet policy file (↑↓ scrolls):",
                "\"synthetic-host\": \"192.0.2.1\"",
                "s devices · r refresh · Esc close",
            ] {
                assert!(shown.contains(needle), "{needle:?} missing:\n{shown}");
            }
            state.access.snippet = Some(Err(rdx_words::TAILSCALE_NOT_RUNNING.into()));
            assert!(screen(&state).contains(rdx_words::TAILSCALE_NOT_RUNNING));
        }

        /// While a command runs, the strip above the prompt shows that command and no notice,
        /// and the command's result takes the notice's place when it ends. So the card says
        /// its answer to `s` itself, where its keys stood, until the next key: that a device
        /// has to be selected first, and that no name stands for the selected one. Each is
        /// two rows, also in the smallest window, where the card has no row to spare.
        #[test]
        fn the_access_card_says_its_own_answer_to_s_also_while_a_command_runs() {
            use crate::tui::app::{update, Msg};
            use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
            let press = |state: &mut State, code: KeyCode| {
                let (key, at) = (KeyEvent::new(code, KeyModifiers::NONE), state.now);
                update(state, Msg::Key { key, at });
                screen(state)
            };
            const KEYS: &str = "↑↓ select · s lines · S all · w wait · r refresh · Esc";
            for (width, height) in [(80, 24), (60, 16)] {
                let mut state = state(width, height);
                state.tab = Tab::Host;
                state.running = Some(RunningCommand {
                    label: "host down".into(),
                    reload: Reload::Host,
                });
                press(&mut state, KeyCode::Char('t'));
                let named =
                    |index: usize| row(&format!("Synthetic host {index:02}"), Grant::Granted, None);
                rows_read(&mut state, (0..20).map(named).collect());
                let at = |shown: &str| format!("{width}x{height}:\n{shown}");
                for (keys, answer) in [
                    (
                        vec![KeyCode::Char('s')],
                        [
                            "Select a device with ↑↓ first: s then shows the lines",
                            "that grant it.",
                        ],
                    ),
                    (
                        vec![KeyCode::Down, KeyCode::Char('s')],
                        [
                            "No name in Tailscale stands for that device alone now, so",
                            "no lines can be made for it.",
                        ],
                    ),
                ] {
                    let shown = keys.into_iter().map(|key| press(&mut state, key)).last();
                    let shown = shown.unwrap_or_default();
                    assert!(shown.contains("Running: host down"), "{}", at(&shown));
                    for row in answer {
                        assert_eq!(card_row(&shown, row), row, "{}", at(&shown));
                    }
                    assert!(!shown.contains(KEYS), "{}", at(&shown));
                }
                // The next key ends the answer, and the card's keys stand there again.
                let shown = press(&mut state, KeyCode::Down);
                assert!(shown.contains(KEYS), "{}", at(&shown));
                assert!(!shown.contains("No name in Tailscale"), "{}", at(&shown));
            }
        }

        /// The card has room for more lines when a notice ends or the window grows. It then
        /// shows its lines from the first one again, and does not stay scrolled past them.
        #[test]
        fn the_access_card_shows_all_its_lines_once_they_fit_wherever_it_was_scrolled_to() {
            let mut state = state(60, 30);
            state.tab = Tab::Host;
            let named =
                |index: usize| row(&format!("Synthetic host {index:02}"), Grant::Granted, None);
            rows_read(&mut state, (0..6).map(named).collect());
            // Where the card was scrolled to while a smaller window had no room for all of
            // the six devices and what stands under them.
            open(&mut state, AccessShows::Devices, 2);
            let shown = screen(&state);
            for needle in ["Synthetic host 00", "Synthetic host 05", "computer itself."] {
                assert!(shown.contains(needle), "{needle:?} missing:\n{shown}");
            }
            assert!(shown.contains("Your devices and the grant each holds:"));
        }

        /// The longest an address of the documentation range is written.
        const LONG_ADDRESS: &str = "\"2001:db8:1111:2222:3333:4444:5555:6666\"";

        /// The lines that name this computer `alias` and a device `from`.
        fn snippet_json(alias: &str, from: &str) -> Vec<String> {
            vec![
                "\"hosts\": {".to_owned(),
                format!("  \"{alias}\": \"192.0.2.1\","),
                format!("  \"{alias}-v6\": {LONG_ADDRESS}"),
                "},".to_owned(),
                "\"grants\": [".to_owned(),
                "  {".to_owned(),
                format!("    \"src\": [\"{from}\", \"{from}-v6\"],"),
                format!("    \"dst\": [\"{alias}\", \"{alias}-v6\"],"),
                "    \"app\": {\"getrdx.io/cap/rdx\": []}".to_owned(),
                "  }".to_owned(),
                "]".to_owned(),
            ]
        }

        /// What the card holds in each row it shows on the way down the lines of `json`:
        /// the widest cell between borders, which is the card's wherever the tab shows
        /// beside it.
        fn snippet_card_rows(state: &mut State, lines: Snippet) -> Vec<String> {
            state.tab = Tab::Host;
            state.host_access = read(Standing::Confirmed, 0);
            let offsets = 0..lines.json.len() + 8;
            state.access.snippet = Some(Ok(lines));
            let widest = |line: &str| {
                let cells = line.split('│').map(|cell| cell.trim().to_owned());
                cells.max_by_key(|cell| cell.chars().count())
            };
            let mut rows = Vec::new();
            for offset in offsets {
                open(state, AccessShows::Snippet, offset);
                rows.extend(screen(state).lines().filter_map(widest));
            }
            rows
        }

        /// The lines of the snippet are the ones to paste, so none is cut and no name in
        /// them is parted: a line that is longer than the card goes on in the next row, at
        /// a space, where JSON takes a break. An alias made of a device's own name has at
        /// most 24 characters. One that is the name Tailscale gives a device can be longer
        /// than a row that stands further in has room for, and is then moved out.
        #[test]
        fn the_access_card_parts_a_long_snippet_line_only_between_its_strings() {
            let named = "synthetic-host-name-0123";
            let by_tailscale = "synthetic-host-with-a-tailscale-name-of-46-abc";
            assert_eq!((named.len(), by_tailscale.len()), (24, 46));
            for alias in [named, by_tailscale] {
                for (width, height) in [(80, 24), (60, 16)] {
                    let mut state = state(width, height);
                    let json = snippet_json(alias, "studio");
                    let rows = snippet_card_rows(&mut state, snippet(json));
                    let rows: Vec<&String> = rows.iter().filter(|row| row.contains('"')).collect();
                    let at = format!("{width}x{height}: {rows:#?}");
                    assert!(!rows.iter().any(|row| row.contains('…')), "{at}");
                    let whole = [
                        format!("\"{alias}-v6\":"),
                        LONG_ADDRESS.to_owned(),
                        format!("[\"{alias}\","),
                        format!("\"{alias}-v6\"],"),
                    ];
                    for string in whole {
                        assert!(
                            rows.iter().any(|row| row.contains(&string)),
                            "{string}: {at}"
                        );
                    }
                }
            }
        }

        /// The line above the lines for named devices says whom they grant, and it grows with
        /// every device that was named: with six it is longer than a name or a reason is
        /// kept. The card still names every one of them, to the last.
        #[test]
        fn the_access_card_names_every_device_its_lines_grant_however_many_they_are() {
            let both = |index: usize| {
                let given = format!("synthetic-host-with-a-long-name-{index}");
                [given, format!("(Studio-{index})")]
            };
            let devices: Vec<String> = (1..=6).map(|index| both(index).join(" ")).collect();
            assert!(devices.join(", ").chars().count() > 256);
            for (width, height) in [(80, 24), (60, 16)] {
                let mut state = state(width, height);
                let lines = Snippet {
                    source: Source::Devices(devices.clone()),
                    ..snippet(snippet_json("synthetic-host", "studio"))
                };
                let rows = snippet_card_rows(&mut state, lines);
                let at = format!("{width}x{height}: {rows:#?}");
                for word in (1..=6).flat_map(both) {
                    assert!(rows.iter().any(|row| row.contains(&word)), "{word}: {at}");
                }
                assert!(rows.iter().any(|row| row.ends_with("(Studio-6).")), "{at}");
            }
        }

        /// A name Tailscale gives a device has up to 63 characters, which no row of the card
        /// holds between its quotes. Parted, it would not be the name to paste, so the card
        /// shows none of the lines and says what prints them: the command that names the
        /// device, since with no device it prints no lines, or how that command is formed
        /// where the device's name is the one that has no room.
        #[test]
        fn the_access_card_shows_no_snippet_whose_names_are_longer_than_its_rows() {
            let longest = format!("synthetic-host-{}abcd", "0123456789-".repeat(4));
            assert_eq!(longest.len(), 63);
            for (this, from, said) in [
                (longest.as_str(), "studio", "rdx host access snippet studio"),
                (
                    "studio",
                    longest.as_str(),
                    "rdx host access snippet <device>",
                ),
            ] {
                for (width, height) in [(80, 24), (60, 16)] {
                    let mut state = state(width, height);
                    let lines = Snippet {
                        command: Some(format!("rdx host access snippet {from}")),
                        ..snippet(snippet_json(this, from))
                    };
                    let rows = snippet_card_rows(&mut state, lines);
                    let at = format!("{width}x{height}: {rows:#?}");
                    let shown = rows.join(" ");
                    assert!(
                        !shown.contains('"') && !shown.contains("synthetic-"),
                        "{at}"
                    );
                    let note = format!("A name in these lines is longer than a row of this card, and a name cannot be parted. Run {said} in a terminal for the lines.");
                    assert!(shown.contains(&note), "{at}");
                }
            }
        }
    }

    fn host_qr_card() -> Box<crate::tui::tailscale_qr::Card> {
        let mut key = [0x66; 44];
        key[..12].copy_from_slice(&[0x30, 0x2a, 0x30, 5, 6, 3, 0x2b, 0x65, 0x70, 3, 0x21, 0]);
        key[12] = 0x58;
        let address = std::net::SocketAddr::new(
            std::net::Ipv4Addr::new(100, 64, 0, 7).into(),
            rdx_control::PUBLIC_PORT,
        );
        let route = rdx_control::invitation::qr::TailscaleRoute::new(address, None).unwrap();
        Box::new(crate::tui::tailscale_qr::Card {
            qr: rdx_control::invitation::qr::HostQr::new(&key, route).unwrap(),
            address: address.ip().to_string(),
            name: None,
        })
    }

    /// The code-free QR card says what it is and that it admits nobody. Its sentences are
    /// whole in every terminal at least as wide as the QR code, with the code drawn or with
    /// only the size it needs: a terminal narrower than a sentence never cuts the safety line
    /// that says only a device with a grant gets in. The card is drawn on its own, since the
    /// interface itself draws nothing under 60 columns.
    #[test]
    fn the_code_free_qr_card_never_cuts_its_sentences() {
        let (columns, rows) = host_qr_card().qr.dimensions().unwrap();
        let theme = state(80, 24).theme;
        for width in [columns + 2, 50, 59, 62, 100] {
            for height in [rows + 8, 12] {
                let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
                let card = host_qr_card();
                terminal
                    .draw(|frame| modal::host_qr(frame, frame.area(), &card, theme))
                    .unwrap();
                let shown = rows_of(terminal.backend().buffer());
                let flat = shown
                    .lines()
                    .map(|line| line.trim_matches(|c: char| c == '│' || c.is_whitespace()))
                    .collect::<Vec<_>>()
                    .join(" ");
                let at = format!("{width}x{height}:\n{shown}");
                for sentence in [
                    "Scan this with the RDX app to join over Tailscale.",
                    "No pairing code: only a device with an RDX grant gets in.",
                ] {
                    assert!(flat.contains(sentence), "{sentence:?} in {at}");
                }
            }
        }
    }

    /// Protects the Host tab `"Microphone"` row and Doctor tab `"virtual mic"` row at both
    /// standard (`80x24`) and smallest (`60x16`) terminal sizes: live host report words win over
    /// the saved setting alone (`CLAUDE.md` rule), driver-missing state is explicit, and `60x16`
    /// renders cleanly without losing status or key hints.
    #[test]
    fn the_host_and_doctor_tabs_show_microphone_state_at_both_sizes() {
        use crate::host_mic::Answer;
        use rdx_session::access::mic::MicSetting;
        use rdx_session::access::HostMic;
        use rdx_words::mic::{cli, doctor::DoctorState};

        struct MicCase {
            name: &'static str,
            saved: MicSetting,
            running: Option<Answer>,
            driver: Option<DoctorState>,
            expected: &'static str,
        }
        // Host tab renders the Microphone row accurately from live host reports and driver state.
        let cases = [
            MicCase {
                name: "host allows mic",
                saved: MicSetting::On,
                running: Some(Answer::Follows(HostMic::On)),
                driver: Some(DoctorState::Ready),
                expected: cli::TUI_HOST_ON,
            },
            MicCase {
                name: "host has mic off",
                saved: MicSetting::Off,
                running: Some(Answer::Follows(HostMic::Off)),
                driver: Some(DoctorState::Ready),
                expected: cli::TUI_HOST_OFF,
            },
            MicCase {
                name: "saved on while host still reports off",
                saved: MicSetting::On,
                running: Some(Answer::Follows(HostMic::Off)),
                driver: Some(DoctorState::Ready),
                expected: "saved on, host has not confirmed",
            },
            MicCase {
                name: "saved on but host does not follow",
                saved: MicSetting::On,
                running: Some(Answer::NotFollowed),
                driver: Some(DoctorState::Ready),
                expected: "saved on, host does not follow",
            },
            MicCase {
                name: "driver not installed without host",
                saved: MicSetting::On,
                running: Some(Answer::NoHost),
                driver: Some(DoctorState::NotInstalled),
                expected: cli::TUI_HOST_DRIVER_MISSING,
            },
            MicCase {
                name: "checking while host report pending",
                saved: MicSetting::On,
                running: None,
                driver: Some(DoctorState::Ready),
                expected: cli::TUI_HOST_CHECKING,
            },
        ];
        for case in cases {
            // Running macOS host displays 9 status/permission rows + endpoints, so optional
            // setting rows (Sound, Direct P2P, Microphone) appear when height allows (100x30)
            // and on an idle Host tab at 80x24.
            let is_idle = matches!(case.running, Some(Answer::NoHost));
            let (w, h) = if is_idle { (80, 24) } else { (100, 30) };
            let mut state = state(w, h);
            state.tab = Tab::Host;
            state.host = if is_idle {
                HostStatus::NotHosting
            } else {
                HostStatus::Hosting(Box::new(host_info(HostLifetime::Native {})))
            };
            state.mic.saved = Some(case.saved);
            state.mic.running = case.running;
            state.mic.driver = case.driver;
            let rendered = screen(&state);
            if crate::host_mic::IS_SUPPORTED {
                let row = line_with(&rendered, cli::TUI_HOST_ROW_LABEL);
                assert!(
                    row.contains(case.expected),
                    "{}: row={row:?}\n{rendered}",
                    case.name
                );
                assert!(
                    row.contains("V changes it"),
                    "{}: expected V hint in row={row:?}",
                    case.name
                );
            } else {
                assert!(
                    !rendered.contains(cli::TUI_HOST_ROW_LABEL),
                    "{}: Windows should omit Microphone row:\n{rendered}",
                    case.name
                );
            }
        }

        // 80x24 and 60x16: Host tab renders cleanly in both idle and hosting states without
        // clipping Status or key hints; at 80x24 idle the Microphone row fits, while at 60x16
        // optional setting rows drop gracefully so core status and key hints stay whole.
        for (w, h) in [(80, 24), (60, 16)] {
            let mut idle = state(w, h);
            idle.tab = Tab::Host;
            idle.host = HostStatus::NotHosting;
            idle.mic.saved = Some(MicSetting::On);
            idle.mic.running = Some(Answer::NoHost);
            idle.mic.driver = Some(DoctorState::NotInstalled);
            let rendered_idle = screen(&idle);
            assert!(
                rendered_idle.contains("Status"),
                "{w}x{h}:\n{rendered_idle}"
            );
            assert!(
                rendered_idle.contains("LAN hosting"),
                "{w}x{h}:\n{rendered_idle}"
            );
            if h >= 24 {
                if crate::host_mic::IS_SUPPORTED {
                    assert!(
                        rendered_idle.contains(cli::TUI_HOST_ROW_LABEL),
                        "{w}x{h} idle should fit Microphone row:\n{rendered_idle}"
                    );
                    assert!(
                        rendered_idle.contains(cli::TUI_HOST_DRIVER_MISSING),
                        "{w}x{h} idle should show driver state:\n{rendered_idle}"
                    );
                } else {
                    assert!(
                        !rendered_idle.contains(cli::TUI_HOST_ROW_LABEL),
                        "{w}x{h} idle on Windows should omit Microphone row:\n{rendered_idle}"
                    );
                }
            }

            let mut live = state(w, h);
            live.tab = Tab::Host;
            live.host = HostStatus::Hosting(Box::new(host_info(HostLifetime::Native {})));
            live.mic.saved = Some(MicSetting::On);
            live.mic.running = Some(Answer::Follows(HostMic::On));
            live.mic.driver = Some(DoctorState::Ready);
            let rendered_live = screen(&live);
            assert!(
                rendered_live.contains("Status"),
                "{w}x{h}:\n{rendered_live}"
            );
            assert!(rendered_live.contains("Host"), "{w}x{h}:\n{rendered_live}");
        }

        // Doctor tab: virtual mic row renders at both 80x24 and 60x16.
        for (w, h) in [(80, 24), (60, 16)] {
            let mut state = state(w, h);
            state.tab = Tab::Doctor;
            state.doctor.items = vec![DoctorRow {
                name: "virtual mic".into(),
                glyph: "○",
                state: DoctorState::NotInstalled.as_str(),
                tone: Tone::Warn,
                detail: Some(DoctorState::NotInstalled.summary().into()),
            }];
            let rendered = screen(&state);
            assert!(
                rendered.contains("virtual mic"),
                "{w}x{h} missing virtual mic row:\n{rendered}"
            );
            assert!(
                rendered.contains("not_installed"),
                "{w}x{h} missing DoctorState wire word:\n{rendered}"
            );
        }
    }
}
