//! When the Welcome opens by itself, when its heading takes the keyboard, and what a step
//! change tells.

use super::{Arranged, AtLaunch, StepDrawn, StepFocus, arrange, said_failures, step_words};
use crate::live::{KEYBOARD_SETTLE, Moment, Speak};
use rdx_app_chrome::hub::{
    Act, Block, CardState, Control, Field, Hub, Mark, Outcome, Page, Progress, Step, Tone,
};
use rdx_control::app_bridge::{Fault, Request};
use rdx_words::app_shell;
use std::time::Instant;
use zeroize::Zeroizing;

/// It waits for the preferences, opens once where it was never finished, never where it was,
/// and never over another sheet: what is decided at launch stays decided.
#[test]
fn the_welcome_opens_once_at_launch_until_it_was_finished() {
    let mut launch = AtLaunch::default();
    assert!(!launch.decide(None, false), "the preferences are not read");
    assert!(launch.decide(Some(false), false));
    assert!(!launch.decide(Some(false), false), "only once");

    let mut finished = AtLaunch::default();
    assert!(!finished.decide(Some(true), false));
    assert!(
        !finished.decide(Some(false), false),
        "decided as it was read"
    );

    let mut covered = AtLaunch::default();
    assert!(!covered.decide(Some(false), true));
    assert!(!covered.decide(Some(false), false), "not later either");
}

/// The first drawing after it opens and each change of step put the keyboard on the heading; a
/// drawing of the same step does not, so the keyboard stays where the person put it. A step
/// change tells the step's words once the keyboard has settled after its heading took it, so
/// the heading is heard first and its words after it; the words are made as the step changes
/// and stay what was told while it stands. Opening tells nothing: the dialog's own reading says
/// its first step, and once more would say it twice.
#[test]
fn a_step_change_takes_the_heading_now_and_tells_the_step_once_the_keyboard_settles() {
    let account = vec![hero_of(app_shell::STEP_ACCOUNT_BODY)];
    let tailscale = |title: &str| {
        vec![
            hero_of(app_shell::STEP_TAILSCALE_BODY),
            Block::Card {
                title: title.to_owned(),
                spoken_title: None,
                note: None,
                state: None,
                controls: Vec::new(),
            },
        ]
    };
    let told = format!(
        "{} {}",
        app_shell::STEP_TAILSCALE_BODY,
        app_shell::STEP_TAILSCALE_READY
    );
    let moved = Instant::now();
    let moving = Moment::moving(moved);
    let settled = Moment {
        moved: Some(moved),
        now: moved + KEYBOARD_SETTLE,
    };
    let mut focus = StepFocus::default();
    focus.reset();
    assert_eq!(focus.moves_to(Step::Account, &account), StepDrawn::Opened);
    assert_eq!(focus.told(moving), None, "opening tells nothing");
    assert_eq!(focus.moves_to(Step::Account, &account), StepDrawn::Same);
    assert_eq!(focus.told(settled), None);

    let ready = tailscale(app_shell::STEP_TAILSCALE_READY);
    assert_eq!(focus.moves_to(Step::Tailscale, &ready), StepDrawn::Changed);
    assert_eq!(
        focus.told(moving),
        Some((told.clone(), Speak::Later(KEYBOARD_SETTLE))),
        "the heading takes the keyboard first"
    );
    let not_ready = tailscale("Tailscale is not running");
    assert_eq!(focus.moves_to(Step::Tailscale, &not_ready), StepDrawn::Same);
    assert_eq!(
        focus.told(settled),
        Some((told.clone(), Speak::Now)),
        "the words of the change, once the keyboard has settled"
    );
    assert_eq!(
        focus.told(Moment::moving(settled.now)),
        Some((told, Speak::Now)),
        "heard once: a later move does not hold them again"
    );

    assert_eq!(
        focus.moves_to(Step::Account, &account),
        StepDrawn::Changed,
        "Back is a change too"
    );
    assert_eq!(
        focus.told(moving),
        Some((
            app_shell::STEP_ACCOUNT_BODY.to_owned(),
            Speak::Later(KEYBOARD_SETTLE)
        ))
    );
    focus.reset();
    assert_eq!(focus.moves_to(Step::Account, &account), StepDrawn::Opened);
    assert_eq!(focus.told(moving), None, "opened again: nothing told");
}

/// What each step tells as the Welcome changes to it: the Hero's sentence, then what the blocks
/// before its first section heading say of where things stand, each a sentence, with a full
/// stop only where one is missing and a sentence said once. A control's label, a field, a code
/// and a link are never told.
#[test]
fn a_step_tells_its_sentence_and_the_state_before_its_first_heading() {
    let firewall = |in_place: bool| Block::Card {
        title: app_shell::FIREWALL.to_owned(),
        spoken_title: None,
        note: Some(
            if in_place {
                app_shell::FIREWALL_IN_PLACE
            } else {
                "RDX's firewall rules are missing."
            }
            .to_owned(),
        ),
        state: None,
        controls: if in_place {
            Vec::new()
        } else {
            vec![accent(Act::AllowFirewall, "Allow")]
        },
    };
    let step_row = || {
        Block::Buttons(vec![
            button(Act::WelcomeBack, app_shell::BACK),
            accent(Act::WelcomeNext, app_shell::CONTINUE_LABEL),
        ])
    };
    let card = |title: &str, note: Option<&str>, state: Option<CardState>| Block::Card {
        title: title.to_owned(),
        spoken_title: None,
        note: note.map(str::to_owned),
        state,
        controls: Vec::new(),
    };
    let firewall_title = "Let RDX through Windows Defender Firewall.";
    let cases: Vec<(&str, Vec<Block>, String)> = vec![
        (
            "Network on Windows, the firewall's rules in place",
            vec![
                hero_of(app_shell::FIREWALL_NOTE),
                firewall(true),
                step_row(),
            ],
            format!(
                "{} {firewall_title} Firewall rules are in place.",
                app_shell::FIREWALL_NOTE
            ),
        ),
        (
            "Network on Windows, the firewall's rules missing, Allow not told",
            vec![
                hero_of(app_shell::FIREWALL_NOTE),
                firewall(false),
                step_row(),
            ],
            format!(
                "{} {firewall_title} RDX's firewall rules are missing.",
                app_shell::FIREWALL_NOTE
            ),
        ),
        (
            "Network on Windows, the card's line the Hero's sentence, said once",
            vec![
                hero_of(app_shell::FIREWALL_NOTE),
                card(app_shell::FIREWALL, Some(app_shell::FIREWALL_NOTE), None),
                step_row(),
            ],
            format!("{} {firewall_title}", app_shell::FIREWALL_NOTE),
        ),
        (
            "Network on Linux, the firewall's rules in place",
            vec![
                hero_of(app_shell::STEP_NETWORK_LINUX),
                firewall(true),
                step_row(),
            ],
            format!(
                "{} {firewall_title} Firewall rules are in place.",
                app_shell::STEP_NETWORK_LINUX
            ),
        ),
        (
            "Network on Linux, the firewall's rules missing",
            vec![
                hero_of(app_shell::STEP_NETWORK_LINUX),
                firewall(false),
                step_row(),
            ],
            format!(
                "{} {firewall_title} RDX's firewall rules are missing.",
                app_shell::STEP_NETWORK_LINUX
            ),
        ),
        (
            "Network on Linux, the status failed, Check Again not told",
            vec![
                hero_of(app_shell::STEP_NETWORK_LINUX),
                failure(),
                step_row(),
            ],
            format!("{} No rdx was found.", app_shell::STEP_NETWORK_LINUX),
        ),
        (
            "Network on a Mac, the card's word of state",
            vec![
                hero_of(app_shell::STEP_NETWORK_BODY),
                card(
                    "Local Network access",
                    Some(app_shell::STEP_NETWORK_ALLOWED),
                    Some(CardState::marked(app_shell::GRANTED, Mark::Ok)),
                ),
                step_row(),
            ],
            format!(
                "{} Local Network access. {} Allowed.",
                app_shell::STEP_NETWORK_BODY,
                app_shell::STEP_NETWORK_ALLOWED
            ),
        ),
        (
            "Tailscale ready",
            vec![
                hero_of(app_shell::STEP_TAILSCALE_BODY),
                card(app_shell::STEP_TAILSCALE_READY, None, None),
                step_row(),
            ],
            format!(
                "{} {}",
                app_shell::STEP_TAILSCALE_BODY,
                app_shell::STEP_TAILSCALE_READY
            ),
        ),
        (
            "Tailscale not ready, its buttons not told",
            vec![
                hero_of(app_shell::STEP_TAILSCALE_BODY),
                Block::Card {
                    title: "Tailscale is not running".into(),
                    spoken_title: None,
                    note: None,
                    state: None,
                    controls: vec![
                        button(Act::Refresh, app_shell::CHECK_AGAIN),
                        accent(Act::GetTailscale, app_shell::GET_TAILSCALE),
                    ],
                },
                step_row(),
            ],
            format!(
                "{} Tailscale is not running.",
                app_shell::STEP_TAILSCALE_BODY
            ),
        ),
        (
            "Tailscale while the status is read",
            vec![
                hero_of(app_shell::STEP_TAILSCALE_BODY),
                Block::Loading(app_shell::WORKING.into()),
            ],
            format!("{} {}", app_shell::STEP_TAILSCALE_BODY, app_shell::WORKING),
        ),
        (
            "Host, up to its first heading",
            vec![
                hero_of(app_shell::STEP_HOST_BODY_PLAIN),
                Block::Hero {
                    title: "This PC is not hosting".into(),
                    body: app_shell::HOSTING_BLURB.into(),
                },
                Block::Buttons(vec![accent(Act::Refresh, "Start Hosting")]),
                Block::Progress {
                    title: "Starting hosting".into(),
                    note: Some("Windows may ask for permission".into()),
                    state: Progress::Working,
                    details: Vec::new(),
                    expanded: false,
                    controls: Vec::new(),
                },
                Block::Card {
                    title: app_shell::START_AT_SIGN_IN.into(),
                    spoken_title: None,
                    note: Some(app_shell::START_AT_SIGN_IN_NOTE.into()),
                    state: None,
                    controls: vec![Control::Switch {
                        act: Act::SignInStartup(false),
                        on: false,
                        enabled: true,
                    }],
                },
                Block::Heading(app_shell::SECTION_PERMISSIONS.into()),
                card(
                    app_shell::SCREEN_RECORDING,
                    Some(app_shell::SCREEN_RECORDING_NOTE),
                    None,
                ),
                step_row(),
            ],
            format!(
                "{} This PC is not hosting. {} Starting hosting. Windows may ask for permission. \
                 {}. {}",
                app_shell::STEP_HOST_BODY_PLAIN,
                app_shell::HOSTING_BLURB,
                app_shell::START_AT_SIGN_IN,
                app_shell::START_AT_SIGN_IN_NOTE
            ),
        ),
        (
            "Account, its field and buttons not told",
            vec![
                hero_of(app_shell::STEP_ACCOUNT_BODY),
                Block::Field {
                    field: Field::Email,
                    label: "Email".into(),
                },
                Block::Buttons(vec![accent(Act::SendCode, "Send Code")]),
                Block::Heading(app_shell::ACCOUNT_GAINS_TITLE.into()),
                Block::Paragraph {
                    text: app_shell::ACCOUNT_GAINS_FREE.into(),
                    tone: Tone::Secondary,
                },
                Block::Buttons(vec![button(Act::WelcomeNext, app_shell::NEXT)]),
            ],
            app_shell::STEP_ACCOUNT_BODY.to_owned(),
        ),
        (
            "a code and a link are never told",
            vec![
                hero_of(app_shell::STEP_DONE_BODY),
                Block::Code {
                    code: "ABCD-EFGH".into(),
                    note: "Type this code on the other device.".into(),
                    invitation: None,
                },
                Block::Secret(Zeroizing::new("https://example.invalid/g#secret".into())),
            ],
            app_shell::STEP_DONE_BODY.to_owned(),
        ),
        (
            "Done, the Hero's sentence alone",
            vec![
                hero_of(app_shell::STEP_DONE_BODY),
                Block::Buttons(vec![
                    button(Act::WelcomeBack, app_shell::BACK),
                    accent(Act::WelcomeDone, app_shell::DONE),
                ]),
            ],
            app_shell::STEP_DONE_BODY.to_owned(),
        ),
    ];
    for (case, blocks, told) in cases {
        assert_eq!(step_words(&blocks), told, "{case}");
    }
}

fn button(act: Act, label: &str) -> Control {
    Control::Button {
        act,
        label: label.to_owned(),
        is_accent: false,
        enabled: true,
        hint: None,
        spoken: None,
    }
}

fn accent(act: Act, label: &str) -> Control {
    Control::Button {
        act,
        label: label.to_owned(),
        is_accent: true,
        enabled: true,
        hint: None,
        spoken: None,
    }
}

fn hero() -> Block {
    Block::Hero {
        title: "Title".into(),
        body: "Body".into(),
    }
}

/// A step's Hero with its sentence.
fn hero_of(body: &str) -> Block {
    Block::Hero {
        title: "Title".into(),
        body: body.into(),
    }
}

fn failure() -> Block {
    Block::Paragraph {
        text: "No rdx was found.".into(),
        tone: Tone::Failure,
    }
}

/// A step change tells the failure paragraphs before the step's first section heading in its
/// step words, so those, and only those, are the ones the renderer is told were said, each by
/// its place and words, and must not tell a second time (issue #731). One after the heading is
/// told by its own region.
#[test]
fn the_failure_paragraphs_a_step_change_tells_are_the_ones_said() {
    let after_heading = "Screen Recording could not be checked.";
    let blocks = vec![
        hero_of(app_shell::STEP_HOST_BODY_PLAIN),
        failure(),
        Block::Paragraph {
            text: app_shell::HOSTING_BLURB.into(),
            tone: Tone::Body,
        },
        Block::Heading(app_shell::SECTION_PERMISSIONS.into()),
        Block::Paragraph {
            text: after_heading.into(),
            tone: Tone::Failure,
        },
    ];
    assert_eq!(
        said_failures(&blocks),
        vec![(1, "No rdx was found.".to_owned())]
    );
    let told = step_words(&blocks);
    assert!(told.contains("No rdx was found."), "{told}");
    assert!(!told.contains(after_heading), "{told}");
    assert_eq!(said_failures(&[hero_of("Hello."), failure()]).len(), 1);
    assert!(said_failures(&[Block::Heading("Later".into()), failure()]).is_empty());
}

/// One word per block, with the labels of a block's buttons, so a split reads off as a list.
fn shape(blocks: &[Block]) -> Vec<String> {
    let labels = |controls: &[Control]| {
        controls
            .iter()
            .filter_map(|control| match control {
                Control::Button { label, .. } => Some(label.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("+")
    };
    blocks
        .iter()
        .map(|block| match block {
            Block::Hero { .. } => "hero".to_owned(),
            Block::Heading(_) => "heading".to_owned(),
            Block::Paragraph { .. } => "paragraph".to_owned(),
            Block::Field { .. } => "field".to_owned(),
            Block::Feature { .. } => "feature".to_owned(),
            Block::Buttons(controls) => format!("buttons[{}]", labels(controls)),
            Block::Card { controls, .. } => format!("card[{}]", labels(controls)),
            Block::Progress { controls, .. } => format!("progress[{}]", labels(controls)),
            _ => "other".to_owned(),
        })
        .collect()
}

/// The body and the footer of `blocks`, each as [`shape`] lists them.
fn split(blocks: Vec<Block>) -> (Vec<String>, Vec<String>) {
    let Arranged { blocks, footer_at } = arrange(blocks);
    (shape(&blocks[..footer_at]), shape(&blocks[footer_at..]))
}

fn strings(words: &[&str]) -> Vec<String> {
    words.iter().map(|word| (*word).to_owned()).collect()
}

/// A step's own row (Back, Next, Continue, Done) and Check Again, wherever the hub puts them,
/// end up in the footer in that order and nothing else moves: the Account step's Send Code row
/// stays in the body, a second Check Again is dropped, and a step with nothing to pin has an
/// empty footer.
#[test]
fn the_steps_actions_and_check_again_are_pinned_and_the_rest_keeps_its_order() {
    let account = vec![
        hero(),
        Block::Field {
            field: Field::Email,
            label: "Email".into(),
        },
        Block::Buttons(vec![accent(Act::SendCode, "Send Code")]),
        Block::Heading("What an account adds".into()),
        Block::Feature {
            title: "Sync".into(),
            unlocked: false,
            hint: "Premium only".into(),
        },
        Block::Buttons(vec![button(Act::WelcomeNext, app_shell::NEXT)]),
    ];
    assert_eq!(
        split(account),
        (
            strings(&["hero", "field", "buttons[Send Code]", "heading", "feature"]),
            strings(&["buttons[Next]"])
        )
    );

    let tailscale = vec![
        hero(),
        Block::Card {
            title: "Tailscale is not running".into(),
            spoken_title: None,
            note: None,
            state: None,
            controls: vec![
                button(Act::Refresh, app_shell::CHECK_AGAIN),
                accent(Act::GetTailscale, app_shell::GET_TAILSCALE),
            ],
        },
        failure(),
        Block::Buttons(vec![button(Act::Refresh, app_shell::CHECK_AGAIN)]),
        Block::Progress {
            title: "Starting".into(),
            note: None,
            state: Progress::Failed,
            details: Vec::new(),
            expanded: false,
            controls: vec![button(Act::DismissChange, app_shell::DISMISS)],
        },
        Block::Buttons(vec![
            button(Act::WelcomeBack, app_shell::BACK),
            accent(Act::WelcomeNext, app_shell::CONTINUE_LABEL),
        ]),
    ];
    assert_eq!(
        split(tailscale),
        (
            strings(&[
                "hero",
                "card[Get Tailscale]",
                "paragraph",
                "progress[Dismiss]"
            ]),
            strings(&["buttons[Check Again]", "buttons[Back+Continue]"])
        )
    );

    let done = vec![
        hero(),
        Block::Buttons(vec![
            button(Act::WelcomeBack, app_shell::BACK),
            accent(Act::WelcomeDone, app_shell::DONE),
        ]),
    ];
    assert_eq!(
        split(done),
        (strings(&["hero"]), strings(&["buttons[Back+Done]"]))
    );

    assert_eq!(
        split(vec![hero(), failure()]),
        (strings(&["hero", "paragraph"]), Vec::new())
    );
}

/// The shot Design saw: the hub's own Welcome with its `rdx` missing, the failure and its Check
/// Again above Next, which sat below the fold. Check Again leaves the body and stands beside
/// the step's row, as the hub made it.
#[test]
fn a_welcome_whose_rdx_is_missing_pins_check_again_above_its_step_row() {
    let mut hub = Hub::new();
    hub.opened(Page::Welcome);
    hub.set_clock(300);
    hub.outcome(
        Page::Welcome,
        Outcome::Answer(Request::Status, Err(Fault::Failed)),
    );
    hub.set_clock(600);
    let raw = hub.blocks(Page::Welcome);
    let again = raw
        .iter()
        .find(|block| shape(std::slice::from_ref(block)) == ["buttons[Check Again]"])
        .cloned()
        .expect("the hub offers Check Again on its own row");

    let Arranged { blocks, footer_at } = arrange(raw);
    assert_eq!(shape(&blocks[..footer_at]), strings(&["hero", "paragraph"]));
    assert_eq!(
        shape(&blocks[footer_at..]),
        strings(&["buttons[Check Again]", "buttons[Next]"])
    );
    assert_eq!(blocks[footer_at], again);
}
