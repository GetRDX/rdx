use super::*;
use rdx_app_chrome::hub::GuestOptions;
use zeroize::Zeroizing;

const URL: &str = "https://relay.example.com/g/secret-key";

fn options(can_change: bool) -> GuestOptions {
    GuestOptions {
        durations: words::GUEST_DURATIONS
            .iter()
            .map(|seconds| words::guest_duration(*seconds))
            .collect(),
        duration: 1,
        input: true,
        audio: false,
        mic: Some(false),
        is_host_elevated: false,
        can_change,
    }
}

fn row(id: &str, is_live: bool, can_arm_revoke: bool) -> LinkRow {
    LinkRow {
        id: id.to_owned(),
        computer: format!("Computer {id}"),
        detail: "View only · 2026-11-07".to_owned(),
        mark: if is_live { Mark::Ok } else { Mark::Idle },
        status: if is_live { "Active" } else { "Expired" }.to_owned(),
        is_live,
        can_arm_revoke,
    }
}

/// A signed-in page with nothing up, which may create a link, and an empty list.
fn view() -> GuestView {
    GuestView {
        status: GuestStatus::Read { failure: None },
        gate: None,
        options: options(true),
        link: LinkView::Idle { ended: None },
        arm: None,
        can_arm_create: true,
        can_arm_turn_off: false,
        list: Reading::Got(Vec::new()),
        list_lines: Vec::new(),
    }
}

fn live() -> LinkView {
    LinkView::Live {
        url: Zeroizing::new(URL.to_owned()),
        line: Some("The host said it shares this screen.".to_owned()),
    }
}

fn up(link: LinkView) -> GuestView {
    GuestView {
        options: options(false),
        can_arm_create: false,
        can_arm_turn_off: matches!(link, LinkView::Preparing { .. } | LinkView::Live { .. }),
        link,
        ..view()
    }
}

fn armed(target: ArmTarget) -> Option<ArmView> {
    Some(ArmView { target })
}

fn listing(rows: Vec<LinkRow>) -> GuestView {
    GuestView {
        list: Reading::Got(rows),
        ..view()
    }
}

/// What the page's buttons may send at all.
fn is_page_act(act: &Act) -> bool {
    matches!(
        act,
        Act::CreateLink
            | Act::ArmTurnOff
            | Act::ConfirmTurnOff
            | Act::ArmRevoke(_)
            | Act::ConfirmRevoke(_)
            | Act::CancelGuestArm
            | Act::CopyLink
            | Act::GuestDuration(_)
            | Act::GuestControl(_)
            | Act::GuestSound(_)
            | Act::GuestMic(_)
            | Act::Refresh
            | Act::GoToAccount
            | Act::GoToThisPc
            | Act::SeePlans
            | Act::TurnOffLink
    )
}

/// Every view the hub could give the page, the acts it must not offer among its retries and
/// gates, with every link, arm and list state.
fn every_view() -> Vec<GuestView> {
    let odd = [
        Act::Refresh,
        Act::CreateLink,
        Act::Revoke("a".to_owned()),
        Act::TurnOffLink,
        Act::StopHosting,
    ];
    let mut statuses = vec![
        GuestStatus::Quiet,
        GuestStatus::Waiting,
        GuestStatus::Read { failure: None },
        GuestStatus::Read {
            failure: Some("Not read.".to_owned()),
        },
    ];
    let mut gates = vec![
        None,
        Some(GuestGate::NotOnThisPlatform {
            sentence: "Not here.",
        }),
        Some(GuestGate::NotHosting {
            sentence: words::GUEST_NEEDS_HOSTING,
            act: Act::GoToThisPc,
        }),
        Some(GuestGate::NeedsScreenRecording {
            sentence: words::GUEST_NEEDS_SCREEN_RECORDING,
            act: Act::GoToThisPc,
        }),
    ];
    for act in odd.clone() {
        statuses.push(GuestStatus::Still { retry: act.clone() });
        statuses.push(GuestStatus::Failed {
            sentence: "Not read.".to_owned(),
            retry: act.clone(),
        });
        gates.push(Some(GuestGate::SignIn {
            sentence: words::GUEST_NEEDS_ACCOUNT,
            act: act.clone(),
        }));
        gates.push(Some(GuestGate::Locked {
            hint: words::GUEST_LINKS_LOCKED_HINT,
            act,
        }));
    }
    gates.push(Some(GuestGate::SignIn {
        sentence: words::GUEST_NEEDS_ACCOUNT,
        act: Act::GoToAccount,
    }));
    gates.push(Some(GuestGate::Locked {
        hint: words::GUEST_LINKS_LOCKED_HINT,
        act: Act::SeePlans,
    }));
    let links = [
        LinkView::Idle { ended: None },
        LinkView::Idle {
            ended: Some((true, words::LINK_ENDED.to_owned())),
        },
        LinkView::Idle {
            ended: Some((false, "It failed.".to_owned())),
        },
        LinkView::Preparing {
            lines: vec!["Asking the relay.".to_owned()],
        },
        live(),
        LinkView::Stopping { is_stalled: false },
        LinkView::Stopping { is_stalled: true },
    ];
    let arms = vec![
        None,
        armed(ArmTarget::TurnOff),
        armed(ArmTarget::Revoke("a".to_owned())),
        armed(ArmTarget::Revoke("gone".to_owned())),
    ];
    let rows = vec![
        row("a", true, true),
        row("b", false, false),
        row("c", true, false),
    ];
    let lists = [
        Reading::Quiet,
        Reading::Waiting,
        Reading::Still,
        Reading::Got(Vec::new()),
        Reading::Got(rows.clone()),
        Reading::Failed {
            sentence: "Links not read.".to_owned(),
            stale: None,
        },
        Reading::Failed {
            sentence: "Links not read.".to_owned(),
            stale: Some(rows),
        },
    ];
    let mut views = Vec::new();
    for link in &links {
        for arm in &arms {
            for list in &lists {
                for can in [false, true] {
                    views.push(GuestView {
                        options: options(can),
                        link: link.clone(),
                        arm: arm.clone(),
                        can_arm_create: can,
                        can_arm_turn_off: can,
                        list: list.clone(),
                        list_lines: vec!["Shown under the list.".to_owned()],
                        ..view()
                    });
                }
            }
        }
    }
    for status in &statuses {
        for gate in &gates {
            views.push(GuestView {
                status: status.clone(),
                gate: gate.clone(),
                ..view()
            });
        }
    }
    views.push(GuestView {
        options: GuestOptions {
            mic: None,
            ..options(true)
        },
        arm: None,
        ..view()
    });
    views
}

/// Over every view, destructive Turn Off and Revoke require confirmation, Create Link acts
/// directly, a stalled stop offers Retry, Confirm sends only its own arm's confirm, and the
/// address is nowhere in what the page draws.
#[test]
fn destructive_actions_confirm_and_address_never_leaks() {
    let views = every_view();
    let mut confirms = 0;
    for view in &views {
        let shown = Shown::of(view);
        for button in shown.every_button() {
            let Some(act) = &button.act else { continue };
            assert!(is_page_act(act), "{act:?} in {view:?}");
            if *act == Act::TurnOffLink {
                assert!(
                    matches!(view.link, LinkView::Stopping { is_stalled: true }),
                    "TurnOffLink only offered as stalled retry: {view:?}"
                );
            }
            if button.control == Control::Confirm {
                confirms += 1;
                let arm = view
                    .arm
                    .as_ref()
                    .expect("a confirm stands only while armed");
                let own = match &arm.target {
                    ArmTarget::TurnOff => Act::ConfirmTurnOff,
                    ArmTarget::Revoke(id) => Act::ConfirmRevoke(id.clone()),
                };
                assert_eq!(*act, own, "{view:?}");
            }
        }
        assert!(!format!("{shown:?}").contains("secret-key"), "{view:?}");
    }
    assert!(confirms > 10, "the views reach armed confirms: {confirms}");
}

fn act_of(shown: &Shown, control: &Control) -> Option<Act> {
    shown
        .every_button()
        .into_iter()
        .find(|button| button.control == *control)
        .and_then(|button| button.act.clone())
}

/// With nothing up, the page offers the create section with its options and "Create Link…";
/// while the hub says no link can be created, the arm is drawn disabled, never hidden.
#[test]
fn with_no_link_up_the_create_section_offers_its_first_press() {
    let shown = Shown::of(&view());
    assert!(shown.now.is_none());
    let create = shown.create.as_ref().expect("the create section");
    assert_eq!(create.durations.len(), words::GUEST_DURATIONS.len());
    assert!(create.durations[1].is_on);
    assert_eq!(create.pointer.button.act, Some(Act::GuestControl(false)));
    assert_eq!(create.sound.button.act, Some(Act::GuestSound(true)));
    let mic = create.mic.as_ref().expect("guest mic switch");
    assert_eq!(mic.button.act, Some(Act::GuestMic(true)));
    assert!(!mic.is_on);
    assert_eq!(act_of(&shown, &Control::CreateArm), Some(Act::CreateLink));
    let no_pointer = Shown::of(&GuestView {
        options: GuestOptions {
            input: false,
            mic: Some(true),
            ..options(true)
        },
        ..view()
    });
    let no_pointer_create = no_pointer.create.as_ref().expect("the create section");
    assert_eq!(no_pointer_create.pointer_note, None);
    let no_pointer_mic = no_pointer_create.mic.as_ref().expect("guest mic switch");
    assert_eq!(no_pointer_mic.button.act, None);
    assert!(!no_pointer_mic.is_on);
    let no_host_mic = Shown::of(&GuestView {
        options: GuestOptions {
            mic: None,
            ..options(true)
        },
        ..view()
    });
    let no_host_mic_create = no_host_mic.create.as_ref().expect("the create section");
    assert_eq!(no_host_mic_create.mic, None);
    assert!(
        !no_host_mic
            .every_button()
            .iter()
            .any(|button| button.control == Control::Mic),
        "Control::Mic must not be emitted when options.mic is None"
    );
    let elevated = Shown::of(&GuestView {
        options: GuestOptions {
            input: true,
            mic: Some(true),
            is_host_elevated: true,
            ..options(true)
        },
        ..view()
    });
    let elevated_create = elevated.create.as_ref().expect("the create section");
    assert_eq!(elevated_create.pointer.button.act, None);
    assert!(!elevated_create.pointer.is_on);
    assert_eq!(
        elevated_create.pointer_note,
        Some(words::GUEST_CONTROL_ELEVATED_NOTE)
    );
    let elevated_mic = elevated_create.mic.as_ref().expect("guest mic switch");
    assert_eq!(elevated_mic.button.act, None);
    assert!(!elevated_mic.is_on);
    assert_eq!(
        elevated_create.sound.button.act,
        Some(Act::GuestSound(true))
    );
    assert_eq!(
        act_of(&elevated, &Control::CreateArm),
        Some(Act::CreateLink)
    );
    let waiting = Shown::of(&GuestView {
        can_arm_create: false,
        options: options(false),
        ..view()
    });
    let create = waiting.create.as_ref().expect("the create section");
    assert_eq!(create.arm.act, None);
    assert_eq!(create.durations[0].button.act, None);
}

/// Tab reaches one duration, the one chosen, so the group is one stop; where the options
/// cannot be changed none is a stop, and where none is chosen the first is.
#[test]
fn tab_reaches_only_the_chosen_duration() {
    let shown = Shown::of(&view());
    let mut create = shown.create.expect("the create section");
    assert_eq!(create.tab_stop(), Some(1));
    create.durations[1].is_on = false;
    assert_eq!(create.tab_stop(), Some(0));
    let waiting = Shown::of(&GuestView {
        options: options(false),
        ..view()
    });
    assert_eq!(waiting.create.expect("the create section").tab_stop(), None);
}

/// Create Link acts directly as an accent CTA; a link that ended says how, failure marked.
#[test]
fn create_link_is_direct_accent_and_ended_outcome_is_shown() {
    let shown = Shown::of(&view());
    let create = shown.create.as_ref().expect("the create section");
    let btn = &create.arm;
    assert!(btn.is_accent);
    assert_eq!(btn.label, words::CREATE_LINK);
    assert_eq!(btn.act, Some(Act::CreateLink));
    let failed = Shown::of(&GuestView {
        link: LinkView::Idle {
            ended: Some((false, "It failed.".to_owned())),
        },
        ..view()
    });
    let ended = failed.create.and_then(|create| create.ended);
    assert_eq!(
        ended,
        Some(Line {
            mark: Mark::Failure,
            words: "It failed.".to_owned(),
            is_live: true,
        })
    );
}

/// A live link is the page's now block: the address (drawn from the view), Copy Link in the
/// accent, "Turn Off Link…" and the host's line; while it comes up there is nothing to copy,
/// and once a stop stalls, the page says it is still turning off and offers nothing.
#[test]
fn a_link_that_is_up_is_the_now_block() {
    let shown = Shown::of(&up(live()));
    assert!(shown.create.is_none());
    let now = shown.now.as_ref().expect("the now block");
    assert!(now.has_address);
    assert_eq!(now.line.words, words::LINK_LIVE);
    let copy = now.copy.as_ref().expect("Copy Link");
    assert!(copy.is_accent && copy.act == Some(Act::CopyLink));
    assert_eq!(act_of(&shown, &Control::TurnOffArm), Some(Act::ArmTurnOff));
    let preparing = Shown::of(&up(LinkView::Preparing {
        lines: vec!["Asking the relay.".to_owned()],
    }));
    let now = preparing.now.expect("the now block");
    assert!(now.copy.is_none() && !now.has_address);
    assert_eq!(now.host_line.as_deref(), Some("Asking the relay."));
    let stopping = Shown::of(&up(LinkView::Stopping { is_stalled: false }));
    assert_eq!(
        stopping.now.as_ref().expect("the now block").line.words,
        words::LINK_STOPPING
    );
    assert!(
        stopping
            .every_button()
            .iter()
            .all(|button| button.act.is_none()),
        "nothing to press while stopping is fresh"
    );
    let stalled = Shown::of(&up(LinkView::Stopping { is_stalled: true }));
    assert_eq!(
        stalled.now.as_ref().expect("the now block").line.words,
        words::LINK_STILL_STOPPING
    );
    assert_eq!(
        act_of(&stalled, &Control::TurnOffArm),
        Some(Act::TurnOffLink)
    );
}

/// A live listed link offers "Revoke…", drawn disabled while it cannot be armed; an armed one
/// names its computer; a failed read keeps the rows it had with their revokes disabled, then
/// says why with Retry; an empty list says so.
#[test]
fn the_list_offers_revoke_only_where_the_hub_lets_it_be_armed() {
    let shown = Shown::of(&listing(vec![
        row("a", true, true),
        row("b", false, false),
        row("c", true, false),
    ]));
    let revokes: Vec<Option<Option<Act>>> = shown
        .links
        .rows
        .iter()
        .map(|row| row.revoke.as_ref().map(|revoke| revoke.act.clone()))
        .collect();
    assert_eq!(
        revokes,
        [Some(Some(Act::ArmRevoke("a".to_owned()))), None, Some(None)]
    );
    let armed_view = GuestView {
        arm: armed(ArmTarget::Revoke("a".to_owned())),
        ..listing(vec![row("a", true, true)])
    };
    let block = Shown::of(&armed_view).links.rows[0]
        .armed
        .clone()
        .expect("armed");
    assert_eq!(block.question, words::revoke_link_question("Computer a"));
    assert_eq!(block.confirm.act, Some(Act::ConfirmRevoke("a".to_owned())));
    let stale = Shown::of(&GuestView {
        list: Reading::Failed {
            sentence: "Links not read.".to_owned(),
            stale: Some(vec![row("a", true, false)]),
        },
        ..view()
    });
    assert_eq!(
        stale.links.rows[0].revoke.as_ref().map(|b| b.act.clone()),
        Some(None)
    );
    let said = stale.links.said.expect("the failure");
    assert_eq!(said.line.mark, Mark::Failure);
    assert_eq!(said.retry.and_then(|retry| retry.act), Some(Act::Refresh));
    assert!(Shown::of(&view()).links.is_empty);
}

/// Each listed link is named by its computer, its status and what it grants and when, and its
/// Revoke… by the link it revokes, so neither is one of several the same; every other button is
/// named by its label.
#[test]
fn a_row_and_its_revoke_name_their_link() {
    let mut bare = row("b", false, false);
    bare.detail = String::new();
    let shown = Shown::of(&listing(vec![row("a", true, true), bare]));
    assert_eq!(
        shown.links.rows[0].spoken,
        "Computer a, Active, View only · 2026-11-07"
    );
    assert_eq!(shown.links.rows[1].spoken, "Computer b, Expired");
    let revoke = shown.links.rows[0].revoke.as_ref().expect("Revoke…");
    assert_eq!(revoke.label, words::REVOKE_ARM);
    assert_eq!(revoke.name(), words::revoke_link_for("Computer a"));
    let create = Shown::of(&view());
    let arm = create.create.expect("create").arm;
    assert_eq!(arm.name(), words::CREATE_LINK);
}

fn control(control: Control) -> Target {
    Target::Control(control)
}

fn after(cause: Cause, at: Target, before: &GuestView, now: &GuestView) -> Option<Target> {
    focus_after(&cause, Some(&at), &Shown::of(before), &Shown::of(now))
}

/// A destructive first press puts the keyboard on Cancel; Cancel puts it back on the button
/// that opened the confirmation.
#[test]
fn the_keyboard_goes_into_an_arm_and_back_to_what_armed_it() {
    let live_view = up(live());
    let turn_off_armed = GuestView {
        arm: armed(ArmTarget::TurnOff),
        ..up(live())
    };
    assert_eq!(
        after(
            Cause::Pressed(Control::TurnOffArm),
            control(Control::TurnOffArm),
            &live_view,
            &turn_off_armed
        ),
        Some(control(Control::Cancel))
    );
    for cause in [Cause::Pressed(Control::Cancel), Cause::Redrawn] {
        assert_eq!(
            after(cause, control(Control::Cancel), &turn_off_armed, &live_view),
            Some(control(Control::TurnOffArm))
        );
    }
    let rows = || vec![row("a", true, true), row("b", true, true)];
    let row_armed = GuestView {
        arm: armed(ArmTarget::Revoke("a".to_owned())),
        ..listing(rows())
    };
    assert_eq!(
        after(
            Cause::Redrawn,
            control(Control::Confirm),
            &row_armed,
            &listing(rows())
        ),
        Some(control(Control::Revoke("a".to_owned())))
    );
    // An arm that stands keeps the keyboard where it is.
    assert_eq!(
        after(
            Cause::Redrawn,
            control(Control::Cancel),
            &turn_off_armed,
            &turn_off_armed
        ),
        None
    );
}

/// Create Link puts the keyboard on the now block's "Turn Off Link…"; a link that ended puts
/// it back on "Create Link".
#[test]
fn the_keyboard_follows_the_link_up_and_back() {
    let preparing = up(LinkView::Preparing { lines: Vec::new() });
    assert_eq!(
        after(
            Cause::Pressed(Control::CreateArm),
            control(Control::CreateArm),
            &view(),
            &preparing
        ),
        Some(control(Control::TurnOffArm))
    );
    for at in [
        control(Control::TurnOffArm),
        control(Control::CopyLink),
        Target::Heading(Heading::Page),
    ] {
        let ended = GuestView {
            link: LinkView::Idle {
                ended: Some((true, words::LINK_ENDED.to_owned())),
            },
            ..view()
        };
        assert_eq!(
            after(Cause::Redrawn, at.clone(), &up(live()), &ended),
            Some(control(Control::CreateArm)),
            "{at:?}"
        );
    }
}

fn at_row(id: &str) -> Target {
    Target::Row(id.to_owned())
}

/// Revoke Now leaves the keyboard on its row, and the row keeps it for as long as the list
/// holds the link, live or not and whether or not its revoke went through: a row is a Tab stop,
/// and a read landing must not pull a person off one they tabbed to.
#[test]
fn a_revoked_row_keeps_the_keyboard_while_the_list_holds_it() {
    let row_armed = GuestView {
        arm: armed(ArmTarget::Revoke("a".to_owned())),
        ..listing(vec![row("a", true, true), row("b", true, true)])
    };
    let busy = listing(vec![row("a", true, false), row("b", true, false)]);
    assert_eq!(
        after(
            Cause::Pressed(Control::Confirm),
            control(Control::Confirm),
            &row_armed,
            &busy
        ),
        Some(at_row("a"))
    );
    let revoked = listing(vec![row("a", false, false), row("b", true, true)]);
    let again = listing(vec![row("a", true, true), row("b", true, true)]);
    for now in [&busy, &revoked, &again] {
        assert_eq!(after(Cause::Redrawn, at_row("a"), &busy, now), None);
    }
}

/// A row the list no longer holds hands the keyboard to the next row it still holds, in the
/// order drawn before, else to the list's heading.
#[test]
fn a_row_that_left_the_list_hands_the_keyboard_to_the_next_row() {
    let rows = |ids: &[&str]| listing(ids.iter().map(|id| row(id, false, false)).collect());
    let before = rows(&["a", "b", "c"]);
    for (at, now, goes_to) in [
        ("a", rows(&["b", "c"]), at_row("b")),
        ("b", rows(&["a", "c"]), at_row("c")),
        ("b", rows(&["c"]), at_row("c")),
        ("b", rows(&["a"]), Target::Heading(Heading::Links)),
        ("c", rows(&["a", "b"]), Target::Heading(Heading::Links)),
        ("b", rows(&[]), Target::Heading(Heading::Links)),
    ] {
        assert_eq!(
            after(Cause::Redrawn, at_row(at), &before, &now),
            Some(goes_to.clone()),
            "{at} {goes_to:?}"
        );
    }
}

/// A Revoke… that is no longer offered hands the keyboard to its own row where the list still
/// holds the link (revoked, or not to be armed now), and as a vanished row does where it does
/// not. Cancel on an armed row goes back to its Revoke….
#[test]
fn a_revoke_that_went_disabled_or_away_hands_the_keyboard_to_its_row() {
    let live = listing(vec![row("a", true, true), row("b", true, true)]);
    let revoke_a = || control(Control::Revoke("a".to_owned()));
    for (now, goes_to) in [
        (
            listing(vec![row("a", false, false), row("b", true, true)]),
            at_row("a"),
        ),
        (
            listing(vec![row("a", true, false), row("b", true, true)]),
            at_row("a"),
        ),
        (listing(vec![row("b", true, true)]), at_row("b")),
        (listing(Vec::new()), Target::Heading(Heading::Links)),
    ] {
        assert_eq!(
            after(Cause::Redrawn, revoke_a(), &live, &now),
            Some(goes_to.clone()),
            "{goes_to:?}"
        );
    }
    assert_eq!(after(Cause::Redrawn, revoke_a(), &live, &live), None);
    let row_armed = GuestView {
        arm: armed(ArmTarget::Revoke("a".to_owned())),
        ..live.clone()
    };
    assert_eq!(
        after(
            Cause::Pressed(Control::Cancel),
            control(Control::Cancel),
            &row_armed,
            &live
        ),
        Some(revoke_a())
    );
}

/// A control that went disabled or away never keeps the keyboard: a gate's button the page
/// no longer offers hands it to "Create Link…", and a list retry to the list's heading.
#[test]
fn a_control_that_went_disabled_hands_the_keyboard_on() {
    let gated = GuestView {
        gate: Some(GuestGate::SignIn {
            sentence: words::GUEST_NEEDS_ACCOUNT,
            act: Act::GoToAccount,
        }),
        can_arm_create: false,
        ..view()
    };
    assert_eq!(
        after(Cause::Redrawn, control(Control::Gate), &gated, &view()),
        Some(control(Control::CreateArm))
    );
    let failed = GuestView {
        list: Reading::Failed {
            sentence: "Links not read.".to_owned(),
            stale: None,
        },
        ..view()
    };
    assert_eq!(
        after(
            Cause::Redrawn,
            control(Control::ListRetry),
            &failed,
            &view()
        ),
        Some(Target::Heading(Heading::Links))
    );
    assert_eq!(
        after(
            Cause::Redrawn,
            control(Control::CreateArm),
            &view(),
            &view()
        ),
        None
    );
}

/// A check for updates asked for on this page tells its progress here; a paste told after it
/// replaces it. The check's end, which tells no sentence, must not take the paste's progress
/// away while the hand-off still runs, and it takes its own away where nothing replaced it.
#[test]
fn a_check_that_ends_clears_only_its_own_progress() {
    let opening = rdx_words::interface::GUEST_LINK_OPENING;
    let mut told = ToldLine::default();
    told.tell(words::CHECKING_FOR_UPDATES, Mark::Progress);
    told.tell(opening, Mark::Progress);
    assert!(!told.end_progress_if(words::CHECKING_FOR_UPDATES));
    assert_eq!(told.line(), Some(line(Mark::Progress, opening, true)));

    told.tell(words::CHECKING_FOR_UPDATES, Mark::Progress);
    assert!(told.end_progress_if(words::CHECKING_FOR_UPDATES));
    assert_eq!(told.line(), None);
}

/// Issue 710: the page's told line keeps whose doing each sentence is, by the cause rule of
/// #665: an arm whose window ran out is the clock's, so its line is ambient, while a press's
/// toast and a line of Paste Guest Link are told. Its words and mark are what was told.
#[test]
fn the_told_line_keeps_whether_a_press_or_the_clock_told_it() {
    let run_out = rdx_app_chrome::hub::Toast {
        text: words::LINK_NOT_CREATED.to_owned(),
        mark: Mark::Idle,
        class: rdx_app_chrome::hub::LiveClass::Ambient,
    };
    let mut told = ToldLine::default();
    told.tell_toast(&run_out);
    assert_eq!(
        told.line(),
        Some(line(Mark::Idle, words::LINK_NOT_CREATED, true))
    );
    assert_eq!(told.class(), Voice::Ambient);
    let revoked = words::link_not_revoked(None);
    told.tell_toast(&rdx_app_chrome::hub::Toast::told(revoked.clone(), false));
    assert_eq!(told.line(), Some(line(Mark::Failure, &revoked, true)));
    assert_eq!(told.class(), Voice::Told);
    told.tell_toast(&run_out);
    told.tell(rdx_words::interface::GUEST_LINK_OPENING, Mark::Progress);
    assert_eq!(told.class(), Voice::Told);
}

fn ended(is_ok: bool) -> LinkView {
    LinkView::Idle {
        ended: Some((is_ok, words::LINK_ENDED.to_owned())),
    }
}

/// Whether a link that goes `Idle` after `drawn`, the views the page drew in turn, was being
/// turned off in this window: the state the page keeps to class how the link ended.
fn was_stopping_after(drawn: &[LinkView]) -> bool {
    drawn.iter().fold(false, was_stopping)
}

/// A link that ended out of the Turn Off Now press is the outcome of that press, so its ended
/// line is told. One that ended by itself (it expired while live, or failed while coming up)
/// is the world's, so it is ambient (#666). The class holds over redraws of the ended page, and
/// the next link starts clean.
#[test]
fn only_a_link_that_ended_after_a_turn_off_is_told_how() {
    let stopping = LinkView::Stopping { is_stalled: false };
    let preparing = || LinkView::Preparing { lines: Vec::new() };
    assert!(was_stopping_after(&[
        preparing(),
        live(),
        stopping.clone(),
        ended(true)
    ]));
    assert!(was_stopping_after(&[
        live(),
        stopping.clone(),
        ended(true),
        ended(true)
    ]));
    assert!(!was_stopping_after(&[preparing(), live(), ended(true)]));
    assert!(!was_stopping_after(&[preparing(), ended(false)]));
    assert!(!was_stopping_after(&[live(), ended(true), ended(true)]));
    assert!(!was_stopping_after(&[
        live(),
        stopping,
        ended(true),
        preparing(),
        ended(false),
    ]));
}
