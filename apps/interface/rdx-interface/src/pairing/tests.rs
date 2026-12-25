//! The pairing sheet's rules at the boundary the home window drives them through: the presses,
//! the core's states as the directory hands them on, and what goes to the core's entry.

use super::hold::Hold;
use super::paired::{PASSES, PairedFocus, Place, Settle};
use super::state::{Dismissed, Ended, Pairings, Told, Typing};
use super::{
    KEY_MOST_BYTES, PASTE_MOST_BYTES, announced_progress, field_name, spoken_code, to_pair,
};
use rdx_app_chrome::connect::ConnectState;
use rdx_app_chrome::home::RowAction;
use rdx_viewer_core::facade::{
    DeviceGlyph, DeviceGroup, DeviceRow, DeviceStatus, PairingState, Target,
};
use rdx_words::{app, interface};
use zeroize::Zeroizing;

const ROW: &str = "nearby:studio";
const NAME: &str = "studio";

fn entering(shown: &str, is_complete: bool) -> PairingState {
    PairingState::Entering {
        shown: shown.to_owned(),
        is_complete,
    }
}

fn key(text: &str) -> Typing {
    Typing::Key(Zeroizing::new(text.to_owned()))
}

fn paste(text: &str) -> Typing {
    Typing::Paste(Zeroizing::new(text.to_owned()))
}

/// A sheet shown for `ROW` whose entry was begun.
fn begun() -> (Pairings, u64) {
    let mut pairings = Pairings::default();
    let generation = pairings.open(ROW, NAME, true).expect("an entry to begin");
    (pairings, generation)
}

/// Nothing goes to the core before its field has reported itself; then a key or a paste up to
/// its bound, Backspace, and Submit only once the core calls the code complete.
#[test]
fn keys_go_only_while_the_field_takes_them_and_only_within_their_bounds() {
    let (mut pairings, _) = begun();
    assert!(pairings.is_open());
    for typing in [key("A"), paste("A"), Typing::Backspace, Typing::Submit] {
        assert!(
            !pairings.allows(&typing),
            "before the field reported itself"
        );
    }
    assert_eq!(pairings.told(entering("", false)), Told::Changed);
    assert!(pairings.allows(&key(&"A".repeat(KEY_MOST_BYTES))));
    assert!(!pairings.allows(&key(&"A".repeat(KEY_MOST_BYTES + 1))));
    assert!(pairings.allows(&paste(&"A".repeat(PASTE_MOST_BYTES))));
    assert!(!pairings.allows(&paste(&"A".repeat(PASTE_MOST_BYTES + 1))));
    assert!(pairings.allows(&Typing::Backspace));
    assert!(!pairings.allows(&Typing::Submit), "an incomplete code");
    pairings.told(entering("ABCD-EFGH", true));
    assert!(pairings.allows(&Typing::Submit));
    let face = pairings.face().expect("shown");
    assert_eq!(
        (face.name, face.shown, face.can_submit, face.is_complete),
        (NAME, "ABCD-EFGH", true, true)
    );
}

/// While the code is with the host nothing is typed or sent again; a code the host did not
/// take leaves the core's sentence and an empty field that takes another.
#[test]
fn a_code_with_the_host_takes_nothing_and_a_refused_one_empties_the_field_for_another() {
    let (mut pairings, _) = begun();
    pairings.told(entering("ABCD-EFGH", true));
    pairings.told(PairingState::Pairing);
    let face = pairings.face().expect("shown");
    assert!(face.is_pairing && !face.accepts_input && !face.can_submit);
    assert_eq!(
        face.shown, "ABCD-EFGH",
        "the field still shows the code it sent"
    );
    for typing in [key("A"), paste("A"), Typing::Backspace, Typing::Submit] {
        assert!(!pairings.allows(&typing), "while the host answers");
    }
    pairings.told(PairingState::Failed {
        sentence: "The code was not right.".to_owned(),
    });
    let face = pairings.face().expect("still shown");
    assert_eq!(face.failure, Some("The code was not right."));
    assert_eq!((face.shown, face.is_pairing), ("", false));
    assert!(pairings.allows(&key("Q")));
    assert!(!pairings.allows(&Typing::Submit), "the sent code is gone");
    pairings.told(entering("Q", false));
    assert_eq!(pairings.face().expect("shown").failure, None);
}

/// Paired and Cancelled end the sheet, naming its row for the keyboard; nothing the core says
/// after the end opens it again.
#[test]
fn the_core_ends_the_sheet_and_nothing_after_its_end_reopens_it() {
    for (end, is_paired) in [
        (PairingState::Paired, true),
        (PairingState::Cancelled, false),
    ] {
        let (mut pairings, generation) = begun();
        pairings.told(entering("ABCD-EFGH", true));
        let told = pairings.told(end);
        assert_eq!(
            told,
            Told::Ended(Ended {
                generation,
                row_id: ROW.to_owned(),
                name: NAME.to_owned(),
                is_paired,
                was_shown: true,
            })
        );
        assert!(!pairings.is_open() && pairings.face().is_none());
        assert_eq!(pairings.told(entering("A", false)), Told::Ignored);
        assert!(!pairings.is_open());
        assert!(!pairings.allows(&key("A")));
    }
}

/// One sheet at a time: a second press while one is shown changes nothing.
#[test]
fn a_press_while_a_sheet_is_shown_begins_nothing() {
    let (mut pairings, _) = begun();
    pairings.told(entering("AB", false));
    assert_eq!(pairings.open("nearby:other", "other", true), None);
    let face = pairings.face().expect("the first sheet");
    assert_eq!((face.name, face.shown), (NAME, "AB"));
}

/// A closed sheet hides at once and names its row and the entry to cancel; until the core has
/// ended it the next Pair cannot begin and says so, and its Retry begins once it has.
#[test]
fn a_closed_sheet_blocks_the_next_until_the_core_has_ended_it() {
    let (mut pairings, first) = begun();
    pairings.told(entering("AB", false));
    assert_eq!(
        pairings.dismiss(),
        Some(Dismissed {
            row_id: ROW.to_owned(),
            cancel: Some(first),
        })
    );
    assert!(!pairings.is_open());
    assert_eq!(pairings.open("nearby:other", "other", true), None);
    let face = pairings.face().expect("the second sheet is shown");
    assert!(face.is_not_started && !face.accepts_input);
    assert_eq!(face.failure, Some(app::PAIRING_NOT_STARTED));
    assert_eq!(pairings.retry(true), None, "the first is not over yet");
    let Told::Ended(ended) = pairings.told(PairingState::Cancelled) else {
        panic!("the closed sheet's end");
    };
    assert_eq!((ended.generation, ended.was_shown), (first, false));
    assert!(pairings.is_open(), "the second sheet stays");
    let second = pairings.retry(true).expect("now it begins");
    assert_ne!(second, first);
    pairings.told(entering("", false));
    let face = pairings.face().expect("shown");
    assert_eq!(face.name, "other");
    assert!(face.accepts_input && !face.is_not_started);
}

/// A sheet the core could not begin (or the fault refuses) says so, takes nothing, blocks
/// nothing, and its Retry begins a new entry; a closed one that could not begin frees the next.
#[test]
fn a_sheet_that_could_not_begin_says_so_and_its_retry_begins_again() {
    let (mut pairings, first) = begun();
    pairings.refused(first);
    let face = pairings.face().expect("shown");
    assert!(face.is_not_started);
    assert_eq!(face.failure, Some(app::PAIRING_NOT_STARTED));
    assert!(!pairings.allows(&key("A")) && !pairings.allows(&Typing::Backspace));
    assert_eq!(pairings.told(entering("", false)), Told::Ignored);
    assert_eq!(pairings.retry(false), None, "the fault refuses again");
    let second = pairings.retry(true).expect("begins again");
    assert_ne!(second, first);
    pairings.refused(first);
    assert!(
        !pairings.face().expect("shown").is_not_started,
        "a stale word"
    );

    assert_eq!(
        pairings.dismiss(),
        Some(Dismissed {
            row_id: ROW.to_owned(),
            cancel: Some(second),
        })
    );
    pairings.refused(second);
    assert!(pairings.open("nearby:other", "other", true).is_some());

    let mut faulted = Pairings::default();
    assert_eq!(faulted.open(ROW, NAME, false), None);
    assert!(faulted.face().expect("shown").is_not_started);
    assert_eq!(
        faulted.dismiss(),
        Some(Dismissed {
            row_id: ROW.to_owned(),
            cancel: None,
        })
    );
    assert!(faulted.open(ROW, NAME, true).is_some(), "nothing blocks it");
}

/// The field's spoken value: its characters spelled out, then how many, the hyphen not
/// counted; an empty field says only that none is entered.
#[test]
fn the_field_is_spelled_then_counted_without_its_hyphen() {
    assert_eq!(
        spoken_code("QZXW-KMV", false),
        "Q Z X W, K M V, 7 characters entered"
    );
    assert_eq!(spoken_code("QZXW-", false), "Q Z X W, 4 characters entered");
    assert_eq!(spoken_code("Q", false), "Q, 1 character entered");
    assert_eq!(spoken_code("", false), "0 characters entered");
    assert_eq!(
        spoken_code("QZXW-KMVR", true),
        "Q Z X W, K M V R, Code complete"
    );
}

/// The field is named with its progress, so a screen reader says it as the field takes focus;
/// the live region says each change from the first key on, but not as the sheet opens (the
/// field's name says it then) nor over the host's refusal, whose sentence is announced instead.
#[test]
fn the_progress_is_named_on_focus_and_announced_from_the_first_key_until_a_refusal() {
    let (mut pairings, _) = begun();
    pairings.told(entering("", false));
    let face = pairings.face().expect("shown");
    assert_eq!(
        field_name(&face),
        "Enter the code shown on studio, 0 characters entered"
    );
    assert_eq!(announced_progress(&face), None, "as the sheet opens");
    pairings.told(entering("Q", false));
    let face = pairings.face().expect("shown");
    assert_eq!(
        field_name(&face),
        "Enter the code shown on studio, Q, 1 character entered"
    );
    assert_eq!(
        announced_progress(&face).as_deref(),
        Some("Q, 1 character entered")
    );
    pairings.told(entering("", false));
    assert_eq!(
        announced_progress(&pairings.face().expect("shown")).as_deref(),
        Some("0 characters entered"),
        "the last character taken back"
    );
    pairings.told(entering("ABCD-EFGH", true));
    pairings.told(PairingState::Pairing);
    pairings.told(PairingState::Failed {
        sentence: "The code was not right.".to_owned(),
    });
    assert_eq!(
        announced_progress(&pairings.face().expect("shown")),
        None,
        "the refusal is heard, not the emptied field"
    );
    pairings.told(entering("Z", false));
    assert_eq!(
        announced_progress(&pairings.face().expect("shown")).as_deref(),
        Some("Z, 1 character entered")
    );
}

/// While the field has the keyboard its name holds the progress it had as focus came, so a
/// screen reader that speaks a focused element's new name does not say each key a second time
/// after the live region; once focus has left, the name takes the progress again, and a new
/// sheet holds nothing of the last one's.
#[test]
fn the_fields_name_holds_still_while_it_has_the_keyboard() {
    const EMPTY: &str = "Enter the code shown on studio, 0 characters entered";
    const ONE: &str = "Enter the code shown on studio, Q, 1 character entered";
    let (mut pairings, _) = begun();
    pairings.told(entering("", false));
    pairings.note_focus(true);
    assert_eq!(field_name(&pairings.face().expect("shown")), EMPTY);
    pairings.told(entering("Q", false));
    pairings.note_focus(true);
    let face = pairings.face().expect("shown");
    assert_eq!(field_name(&face), EMPTY, "a key while it has the keyboard");
    assert_eq!(
        announced_progress(&face).as_deref(),
        Some("Q, 1 character entered"),
        "the live region says it"
    );
    pairings.note_focus(false);
    assert_eq!(field_name(&pairings.face().expect("shown")), ONE);
    pairings.note_focus(true);
    pairings.told(entering("QZ", false));
    pairings.note_focus(true);
    assert_eq!(
        field_name(&pairings.face().expect("shown")),
        ONE,
        "held from the focus that came back"
    );

    pairings.dismiss();
    pairings.told(PairingState::Cancelled);
    pairings.open(ROW, NAME, true).expect("a new entry");
    pairings.told(entering("", false));
    pairings.note_focus(true);
    assert_eq!(field_name(&pairings.face().expect("shown")), EMPTY);
}

/// A press of Pair on a row that changed since it was drawn says why on its line, with no
/// Retry; only a row that still offers Pair opens the sheet.
#[test]
fn a_press_pairs_only_a_row_the_directory_still_offers_to_pair() {
    let refused = |sentence: &str| ConnectState::Failed {
        sentence: sentence.to_owned(),
        can_retry: false,
    };
    let target = Target::Tailscale {
        device: "studio".to_owned(),
    };
    let refusal = "This computer is not allowed.".to_owned();
    let cases = [
        (Some(RowAction::Pair), Ok(())),
        (None, Err(refused(interface::ROW_GONE))),
        (
            Some(RowAction::ShowRefusal(refusal.clone())),
            Err(refused(&refusal)),
        ),
        (
            Some(RowAction::Connect(target)),
            Err(refused(interface::ALREADY_PAIRED)),
        ),
        (
            Some(RowAction::None),
            Err(refused(app::PAIRING_NOT_STARTED)),
        ),
    ];
    for (index, (action, expected)) in cases.into_iter().enumerate() {
        assert!(to_pair(action.as_ref()) == expected, "case {index}");
    }
}

/// `pairing-hold`: Pairing shows for the hold's time; what the core said meanwhile follows in
/// its order once that time has come, and a Pairing among it holds again.
#[test]
fn a_held_pairing_shows_for_its_time_then_what_came_meanwhile_in_order() {
    let failed = || PairingState::Failed {
        sentence: "no".to_owned(),
    };
    let mut hold = Hold::new(Some(1_000));
    assert_eq!(
        hold.arrive(entering("A", false), 0),
        vec![entering("A", false)]
    );
    assert_eq!(
        hold.arrive(PairingState::Pairing, 100),
        vec![PairingState::Pairing]
    );
    assert_eq!(hold.wakes_at(), None, "nothing waits yet");
    assert!(hold.arrive(failed(), 200).is_empty());
    assert!(hold.arrive(entering("", false), 300).is_empty());
    assert!(hold.arrive(PairingState::Pairing, 400).is_empty());
    assert!(hold.arrive(PairingState::Cancelled, 500).is_empty());
    assert_eq!(hold.wakes_at(), Some(1_100));
    assert!(hold.release(1_099).is_empty());
    assert_eq!(
        hold.release(1_100),
        vec![failed(), entering("", false), PairingState::Pairing]
    );
    assert_eq!(hold.wakes_at(), Some(2_100));
    assert_eq!(hold.release(2_100), vec![PairingState::Cancelled]);
    assert_eq!(hold.wakes_at(), None);

    let mut none = Hold::new(None);
    for state in [PairingState::Pairing, failed(), PairingState::Paired] {
        assert_eq!(none.arrive(state.clone(), 0), vec![state]);
    }
}

fn listed(id: &str, target: Option<Target>) -> DeviceRow {
    DeviceRow {
        id: id.to_owned(),
        group: DeviceGroup::Local,
        name: NAME.to_owned(),
        glyph: DeviceGlyph::Mac,
        status: DeviceStatus::Available,
        status_label: "Available".to_owned(),
        route: None,
        note: None,
        addresses: Vec::new(),
        target,
        can_pair: false,
        refusal: None,
    }
}

/// The clipboard answers a Paste later: by then the sheet it was pressed in may have been
/// cancelled and another opened, and the paste goes to none but the entry it was pressed for.
#[test]
fn a_paste_goes_only_to_the_entry_it_was_pressed_in() {
    let (mut pairings, first) = begun();
    pairings.told(entering("", false));
    assert_eq!(pairings.shown_generation(), Some(first));
    let pressed = pairings.shown_generation().expect("a begun sheet");
    assert!(pairings.allows_paste_from(pressed, &paste("ABCD")));

    pairings.dismiss();
    pairings.told(PairingState::Cancelled);
    let second = pairings.open(ROW, NAME, true).expect("a second entry");
    pairings.told(entering("", false));
    assert_ne!(second, first);
    assert!(
        !pairings.allows_paste_from(pressed, &paste("ABCD")),
        "the first sheet's paste lands on the second"
    );
    assert!(pairings.allows_paste_from(second, &paste("ABCD")));
}

/// A sheet's face names the computer but never prints the code typed so far.
#[test]
fn a_face_never_prints_the_code_it_shows() {
    let (mut pairings, _) = begun();
    pairings.told(entering("ABCD-EF", false));
    let face = pairings.face().expect("shown");
    assert_eq!(face.shown, "ABCD-EF");
    let printed = format!("{face:?}");
    assert!(!printed.contains("ABCD"), "{printed}");
    assert!(printed.contains(NAME));
}

/// A nearby host as the core lists it (`rdx-viewer-core`, `directory.rs`, `nearby_row`): no
/// target, its announced addresses, and a Pair button.
fn nearby_row(addresses: &[&str]) -> DeviceRow {
    DeviceRow {
        addresses: addresses.iter().map(|at| (*at).to_owned()).collect(),
        can_pair: true,
        status: DeviceStatus::Unknown,
        ..listed(ROW, None)
    }
}

/// A saved pairing's row as the core lists it (`directory.rs`, `device_row`): `lan:<handle>`,
/// the one IP address it is listed by (`rdx-devices`, `merge_owner_devices`), the pairing at
/// that address and RDX's port as its target where its check answered (`target_of`,
/// `Target::lan_by_pairing(route.to_string(), ..)`), none in the Offline group, and the note
/// that names its Tailscale twin.
fn saved_row(handle: &str, address: &str, group: DeviceGroup, twin: Option<&str>) -> DeviceRow {
    let target = (group != DeviceGroup::Offline).then(|| Target::Lan {
        address: format!("{address}:{}", rdx_control::PUBLIC_PORT),
        pairing: Some(handle.to_owned()),
    });
    DeviceRow {
        group,
        addresses: vec![address.to_owned()],
        note: twin.map(rdx_words::also_tailscale),
        ..listed(&format!("lan:{handle}"), target)
    }
}

fn tailscale_row(name: &str) -> DeviceRow {
    let device = Some(Target::Tailscale {
        device: name.to_owned(),
    });
    DeviceRow {
        group: DeviceGroup::Tailscale,
        ..listed(&format!("tailscale:{name}"), device)
    }
}

/// The saved row found as `after` is listed, from a press of Pair on a nearby row at
/// 192.0.2.10 while `others` were listed beside it.
fn found_after(others: Vec<DeviceRow>, after: &[DeviceRow]) -> Option<String> {
    let mut at_press = others;
    at_press.push(nearby_row(&["192.0.2.10"]));
    let waiting = PairedFocus::at_press(ROW, &at_press).expect("a wait made from the nearby row");
    waiting.find(after)
}

/// A pairing made again with a host that is also one of the owner's Tailscale devices: its
/// pairing's id was listed at the press of Pair (offline, or saved at an address it no longer
/// answers at), and the saved row that comes is that id, at the nearby address, beside the
/// Tailscale row. It is found, from the nearby row exactly as the core lists it, and so is a
/// new pairing that answers at another of its host's addresses; a saved pairing that merely
/// answered again elsewhere meanwhile is not it, nor one that stands as it did at the press.
#[test]
fn a_pairing_made_again_with_a_host_also_on_tailscale_finds_its_saved_row() {
    let other_offline = saved_row("0b", "198.51.100.9", DeviceGroup::Offline, None);
    let other_back = saved_row("0b", "198.51.100.9", DeviceGroup::Local, None);
    let repaired = saved_row("0a", "192.0.2.10", DeviceGroup::Local, Some("studio"));
    let tailscale = tailscale_row("studio");
    for listed_at_press in [
        saved_row("0a", "192.0.2.10", DeviceGroup::Offline, None),
        saved_row("0a", "198.51.100.7", DeviceGroup::Local, None),
    ] {
        let others = vec![listed_at_press, other_offline.clone(), tailscale.clone()];
        let after = [other_back.clone(), repaired.clone(), tailscale.clone()];
        assert_eq!(found_after(others, &after), Some("lan:0a".to_owned()));
    }

    let elsewhere = saved_row("0c", "198.51.100.7", DeviceGroup::Local, Some("studio"));
    let others = vec![other_offline.clone(), tailscale.clone()];
    let after = [other_back.clone(), elsewhere, tailscale.clone()];
    assert_eq!(found_after(others, &after), Some("lan:0c".to_owned()));

    let others = vec![other_offline, repaired.clone(), tailscale.clone()];
    let after = [other_back, repaired, tailscale];
    assert_eq!(found_after(others, &after), None);
}

/// As the pairing ends, the keyboard goes to the search field at once, unless the saved row is
/// listed already; the pass that brings the row gives it the keyboard from there.
#[test]
fn the_search_field_takes_the_keyboard_at_once_and_the_saved_row_as_it_comes() {
    let at_press = [nearby_row(&["192.0.2.10"]), tailscale_row("studio")];
    let after = [
        saved_row("0a", "192.0.2.10", DeviceGroup::Local, Some("studio")),
        tailscale_row("studio"),
    ];
    let mut waiting = PairedFocus::at_press(ROW, &at_press).expect("a wait");
    assert_eq!(waiting.landing(&at_press), Place::Search);
    assert_eq!(waiting.landing(&after), Place::Row("lan:0a".to_owned()));
    assert_eq!(waiting.pass(&at_press), Settle::Wait);
    let settled = waiting.pass(&after);
    assert_eq!(settled.row_taking(true), Some("lan:0a".to_owned()));
}

/// A person who moved the keyboard off the search field while the saved row was awaited keeps
/// it where they put it; and a row that never comes leaves it on the search field, moving it
/// nowhere, once the passes run out.
#[test]
fn a_keyboard_moved_while_the_saved_row_is_awaited_stays_where_it_was_put() {
    let at_press = [nearby_row(&["192.0.2.10"])];
    let after = [saved_row("0a", "192.0.2.10", DeviceGroup::Local, None)];
    let mut waiting = PairedFocus::at_press(ROW, &at_press).expect("a wait");
    assert_eq!(waiting.pass(&after).row_taking(false), None);

    let mut waiting = PairedFocus::at_press(ROW, &at_press).expect("a wait");
    for _ in 1..PASSES {
        assert_eq!(waiting.pass(&at_press), Settle::Wait);
    }
    let settled = waiting.pass(&at_press);
    assert_eq!(settled, Settle::Done);
    assert_eq!(settled.row_taking(true), None);
}
