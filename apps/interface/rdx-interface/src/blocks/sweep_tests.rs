//! The armed block's rules swept over every arm This PC offers, as a hub that asks twice draws
//! them: the page offers no destructive act in one press; each first press stands as the arm it
//! names, takes the keyboard to its Cancel and leaves its second press out of reach until the
//! settle is over; Enter in a field never presses a second press; and Cancel gives the keyboard
//! back to the first press.

use super::rules::{
    Dispatch, Form, Held, Place, Refocus, arm_shown, controls_of, dispatch, drawing_refocus,
    enter_presses, fields_of, form_refocus, stops,
};
use rdx_app_chrome::hub::{Act, Block, Control, Field, HostArm, Hub, Outcome, Page};
use rdx_control::app_bridge::{
    AccountState, Answer, Grant, HostPermissions, HostStart, HostState, Pairing, Pairings, Request,
    RunningHost, SettingState, SignInStartup, Status, TailscaleState, WebPasswordState,
};

fn setting(saved: bool) -> SettingState {
    SettingState {
        saved: Some(saved),
        lines: Vec::new(),
    }
}

/// A Mac that hosts in the background with Screen Recording not granted (so Restart Hosting is
/// offered), Web Connect on with a password set, and one viewer and one host paired.
fn status() -> Answer {
    Answer::Status(Box::new(Status {
        platform: "macos".to_owned(),
        channel: "development".to_owned(),
        version: "rdx 0.2.0".to_owned(),
        can_host: true,
        can_mint_guest_links: true,
        host: HostState::Running(RunningHost {
            start: HostStart::Background,
            occupancy: "vacant".to_owned(),
            vacant: true,
            permissions: Some(HostPermissions {
                screen_recording: Grant::NotGranted,
                accessibility: Grant::Granted,
            }),
            elevated: None,
            guest_links: None,
            viewer: None,
        }),
        sign_in_startup: SignInStartup::On,
        host_lines: Vec::new(),
        lan: setting(true),
        audio: Some(setting(true)),
        host_mic: Some(setting(true)),
        virtual_mic: None,
        media_inside_tailscale: Some(setting(false)),
        web: Some(setting(true)),
        web_password: Some(WebPasswordState {
            set: true,
            line: "A connection password is set.".to_owned(),
        }),
        guest_direct_p2p: Some(setting(false)),
        elevated: None,
        tailscale: TailscaleState {
            found: true,
            running: true,
            lines: Vec::new(),
        },
        account: AccountState {
            email: Some("pe•••@example.com".to_owned()),
            lines: Vec::new(),
        },
        firewall: None,
    }))
}

fn pairing(id: &str, relationship: &str) -> Pairing {
    Pairing {
        id: id.to_owned(),
        relationship: relationship.to_owned(),
        status: "paired".to_owned(),
        label: format!("Placeholder {id}"),
        name: None,
        is_typed_name: false,
        address: None,
    }
}

/// The interface's hub, with This PC read.
fn read_hub() -> Hub {
    let mut hub = Hub::with_settings_hosting()
        .with_guest_arming()
        .with_host_arming();
    hub.set_clock(0);
    let _asks = hub.opened(Page::ThisPc);
    let round = Some(hub.status_round());
    let _jobs = hub.outcome(
        Page::ThisPc,
        Outcome::from_ask(round, Request::Status, Ok(status())),
    );
    let pairings = Answer::Pairings(Pairings {
        pairings: vec![
            pairing("v1", "controls_this_computer"),
            pairing("h1", "joinable_host"),
        ],
        lines: Vec::new(),
    });
    let _jobs = hub.outcome(
        Page::ThisPc,
        Outcome::from_ask(None, Request::Pairings, Ok(pairings)),
    );
    hub
}

/// Where the enabled control that sends `act` stands.
fn place_of(blocks: &[Block], act: &Act) -> Option<Place> {
    stops(blocks)
        .into_iter()
        .find(|stop| {
            stop.is_tab_stop && {
                let control = &controls_of(&blocks[stop.key.place.block])[stop.key.place.control];
                dispatch(control, 0).is_some_and(|sent| sends(&sent, act))
            }
        })
        .map(|stop| stop.key.place)
}

/// Whether `sent` is what a press of `act` sends.
fn sends(sent: &Dispatch, act: &Act) -> bool {
    match (sent, act) {
        (Dispatch::Act(sent), act) => sent == act,
        _ => false,
    }
}

/// The stop at `place` of `blocks`, held as the keyboard holds it.
fn held_at(blocks: &[Block], place: Place) -> Held {
    let stop = stops(blocks)
        .into_iter()
        .find(|stop| stop.key.place == place)
        .expect("a stop stands there");
    Held::Control(stop.key)
}

fn control_at(blocks: &[Block], place: Place) -> &Control {
    &controls_of(&blocks[place.block])[place.control]
}

/// Every first press This PC offers, with how it is pressed: a press of its act, or Set
/// Password…'s, which hands its two fields to the hub.
fn first_presses() -> Vec<Act> {
    let host = |target| Act::ArmHost(target);
    vec![
        host(HostArm::StopHosting),
        host(HostArm::Forget("v1".to_owned())),
        host(HostArm::Forget("h1".to_owned())),
        host(HostArm::ResetQuality("h1".to_owned())),
        host(HostArm::UpdateHost("h1".to_owned())),
        host(HostArm::RemovePassword),
        Act::ArmRestart,
    ]
}

fn press_first(hub: &mut Hub, first: &Act, at: u64) {
    hub.set_clock(at);
    let _jobs = hub.act(Page::ThisPc, first.clone(), "", "");
}

#[test]
fn every_arm_this_pc_offers_keeps_the_keyboard_and_its_second_press_by_the_rules() {
    let destructive = [
        Act::StopHosting,
        Act::ClearPassword,
        Act::RestartHosting,
        Act::Forget("v1".to_owned()),
        Act::Forget("h1".to_owned()),
        Act::ResetQuality("h1".to_owned()),
        Act::UpdateHost("h1".to_owned()),
    ];
    for first in first_presses() {
        let mut hub = read_hub();
        let before = hub.blocks(Page::ThisPc);
        for stop in stops(&before) {
            let control = control_at(&before, stop.key.place);
            let sent = dispatch(control, stop.key.place.option);
            let is_one_press = destructive
                .iter()
                .any(|act| sent.as_ref().is_some_and(|sent| sends(sent, act)));
            assert!(!is_one_press, "{first:?}: one press of {control:?}");
        }
        let pressed = place_of(&before, &first).unwrap_or_else(|| panic!("{first:?} is offered"));
        let held = held_at(&before, pressed);

        press_first(&mut hub, &first, 1_000);
        let armed = hub.blocks(Page::ThisPc);
        let arm = arm_shown(&armed).unwrap_or_else(|| panic!("{first:?} arms"));
        assert_eq!(arm.first.as_ref(), Some(&first));
        let cancel = Place {
            block: arm.block,
            control: 0,
            option: 0,
        };
        assert_eq!(
            drawing_refocus(Some(&held), None, Some(&arm), &stops(&armed), None),
            Some(Refocus::To(cancel)),
            "{first:?}: the keyboard goes to Cancel"
        );
        assert_eq!(
            drawing_refocus(Some(&Held::Field), None, Some(&arm), &stops(&armed), None),
            Some(Refocus::To(cancel)),
            "{first:?}: from a field too"
        );
        assert_eq!(
            place_of(&armed, &arm.cancel),
            Some(cancel),
            "{first:?}: Cancel is reached"
        );
        let second = Place {
            control: 1,
            ..cancel
        };
        assert_eq!(
            place_of(&armed, &arm.second),
            Some(second),
            "{first:?}: confirm is immediately reachable"
        );
        for block in &armed {
            let Block::Field { field, .. } = block else {
                continue;
            };
            let entered = enter_presses(&armed, *field).and_then(|control| dispatch(control, 0));
            assert!(
                !entered.is_some_and(|sent| sends(&sent, &arm.second)),
                "{first:?}: Enter in {field:?} presses the second press"
            );
        }

        let on_cancel = held_at(&armed, cancel);
        let _jobs = hub.act(Page::ThisPc, arm.cancel.clone(), "", "");
        let cancelled = hub.blocks(Page::ThisPc);
        assert_eq!(arm_shown(&cancelled), None, "{first:?}: Cancel disarms");
        let back = place_of(&cancelled, &first);
        assert!(back.is_some(), "{first:?}: its first press is back");
        assert_eq!(
            drawing_refocus(Some(&on_cancel), Some(&arm), None, &stops(&cancelled), None),
            back.map(Refocus::To),
            "{first:?}: the keyboard goes back to its first press"
        );
    }
}

/// A press that This PC answers with a form (Change Password, a pairing's Rename) puts the
/// keyboard in the form's first field, so the person types at once; the form's Cancel gives it
/// back to the press that opened it. Fields that appear with no press move nothing, and a form
/// that closes while the keyboard is on a control still drawn leaves it there.
#[test]
fn a_form_a_press_opens_takes_the_keyboard_and_gives_it_back() {
    let forms = [
        (Act::EditPassword, Field::Password, Act::CancelPassword),
        (
            Act::RenamePairing("v1".to_owned()),
            Field::PairingName,
            Act::CancelRename,
        ),
    ];
    for (opener, first, cancel) in forms {
        let mut hub = read_hub();
        let before = hub.blocks(Page::ThisPc);
        let at = place_of(&before, &opener).unwrap_or_else(|| panic!("{opener:?} offered"));
        let on_opener = held_at(&before, at);
        let _jobs = hub.act(Page::ThisPc, opener.clone(), "", "");
        let open = hub.blocks(Page::ThisPc);
        let opened = |pressed| {
            form_refocus(
                None,
                Some(&on_opener),
                pressed,
                &fields_of(&before),
                &fields_of(&open),
                &stops(&open),
            )
        };
        let form = Form {
            opener: opener.clone(),
            first,
        };
        assert_eq!(
            opened(Some(&opener)),
            (Some(form.clone()), Some(Refocus::Field(first))),
            "{opener:?} opens it"
        );
        assert_eq!(opened(None), (None, None), "{opener:?}: no press, no move");

        let at_cancel = place_of(&open, &cancel).unwrap_or_else(|| panic!("{cancel:?} offered"));
        let _jobs = hub.act(Page::ThisPc, cancel.clone(), "", "");
        let closed = hub.blocks(Page::ThisPc);
        let closing = |held: &Held, pressed| {
            form_refocus(
                Some(&form),
                Some(held),
                pressed,
                &fields_of(&open),
                &fields_of(&closed),
                &stops(&closed),
            )
        };
        let back = place_of(&closed, &opener).map(Refocus::To);
        assert!(back.is_some(), "{opener:?} is back");
        assert_eq!(
            closing(&held_at(&open, at_cancel), Some(&cancel)),
            (None, back),
            "{cancel:?} gives the keyboard back to {opener:?}"
        );
        let still_drawn = held_at(
            &closed,
            place_of(&closed, &Act::ArmHost(HostArm::StopHosting)).expect("Stop Hosting…"),
        );
        assert_eq!(
            closing(&still_drawn, None),
            (None, None),
            "{opener:?}: the keyboard elsewhere stays"
        );
    }
}
