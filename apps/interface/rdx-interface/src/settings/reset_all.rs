//! What the Settings page's Quality section draws for Reset Quality for Every Device, decided
//! apart from GPUI from what the hub says ([`rdx_app_chrome::hub::Hub::reset_all_view`]; the
//! arming model is the module doc of `rdx_app_chrome::hub::reset_all`). It takes the shapes and
//! the keyboard's rules of every section that asks twice ([`super::armed`]).
//!
//! The reset forgets the quality settings the app keeps for every device at once, so the
//! section sends only the hub's two-press acts: the first press arms ([`Act::ArmResetAll`]),
//! Reset Now confirms ([`Act::ConfirmResetAll`]) and exists only while the hub says the arm
//! stands, and Cancel takes it away ([`Act::CancelResetAll`]). The section never sends the
//! one-press [`Act::ResetAllQuality`].

use super::armed::{Armed, Button, Control, Line, Section};
use rdx_app_chrome::hub::{Act, Mark, ResetAllStage, ResetAllView};
use rdx_words::app_shell as words;

/// The section for `view`: the result of the last reset as a live line, then the arm button, or
/// the armed block in its place; while the reset runs, its stage as a live line above the arm
/// button drawn disabled.
pub fn section(view: &ResetAllView) -> Section {
    let arm = |is_enabled: bool| Button {
        control: Control::Arm,
        label: words::RESET_ALL_QUALITY,
        act: is_enabled.then_some(Act::ArmResetAll),
    };
    let result = view.result.as_ref().map(|result| Line {
        mark: if result.ok { Mark::Ok } else { Mark::Failure },
        words: result.sentence.clone(),
        is_live: true,
    });
    match view.stage {
        ResetAllStage::Idle { can_arm } => Section {
            line: result,
            ..Section::with(vec![arm(can_arm)])
        },
        ResetAllStage::Armed => Section {
            line: result,
            armed: Some(Armed {
                buttons: [
                    Button {
                        control: Control::Cancel,
                        label: rdx_words::app::CANCEL,
                        act: Some(Act::CancelResetAll),
                    },
                    Button {
                        control: Control::Confirm,
                        label: words::RESET_NOW,
                        act: Some(Act::ConfirmResetAll),
                    },
                ],
            }),
            ..Section::default()
        },
        ResetAllStage::Resetting => Section {
            buttons: vec![arm(false)],
            ..Section::said(Mark::Progress, words::RESETTING_ALL_QUALITY, true)
        },
    }
}

/// What the rest of the page sends the hub first while Reset All's arm stands: Cancel, so that
/// a layout that moves never brings Reset Now under a pointer that did not move to it. Nothing
/// is sent while no arm stands.
pub fn disarm(view: &ResetAllView) -> Option<Act> {
    matches!(view.stage, ResetAllStage::Armed).then_some(Act::CancelResetAll)
}

/// What a screen reader is told as the confirmation card appears.
pub fn announcement(view: &ResetAllView) -> Option<String> {
    match view.stage {
        ResetAllStage::Armed => Some(words::armed_announcement(
            words::RESET_ALL_QUALITY_TITLE,
            words::RESET_ALL_QUALITY_BODY,
            words::RESET_NOW,
        )),
        ResetAllStage::Idle { .. } | ResetAllStage::Resetting => None,
    }
}

#[cfg(test)]
mod tests {
    use super::super::armed::{Cause, Target, focus_after};
    use super::*;
    use rdx_app_chrome::hub::ResetAllResult;

    fn view(stage: ResetAllStage, result: Option<ResetAllResult>) -> ResetAllView {
        ResetAllView { stage, result }
    }

    fn arm(act: Option<Act>) -> Button {
        Button {
            control: Control::Arm,
            label: words::RESET_ALL_QUALITY,
            act,
        }
    }

    fn result(ok: bool) -> ResetAllResult {
        ResetAllResult {
            ok,
            sentence: "What rdx said.".to_owned(),
        }
    }

    /// Every view the hub can give: each stage, with and without a result of either kind.
    fn every_view() -> Vec<ResetAllView> {
        let stages = [
            ResetAllStage::Idle { can_arm: false },
            ResetAllStage::Idle { can_arm: true },
            ResetAllStage::Armed,
            ResetAllStage::Resetting,
        ];
        let results = [None, Some(result(true)), Some(result(false))];
        stages
            .iter()
            .flat_map(|stage| {
                results
                    .iter()
                    .map(move |result| view(stage.clone(), result.clone()))
            })
            .collect()
    }

    /// Idle, the arm button is drawn and enabled only where the hub says a reset may be had; the
    /// last reset's result is a live line above it, in the state of the world's mark.
    #[test]
    fn idle_the_arm_button_is_enabled_only_where_a_reset_may_be_had() {
        for (can_arm, act) in [(true, Some(Act::ArmResetAll)), (false, None)] {
            assert_eq!(
                section(&view(ResetAllStage::Idle { can_arm }, None)),
                Section {
                    buttons: vec![arm(act.clone())],
                    ..Section::default()
                }
            );
        }
        for (ok, mark) in [(true, Mark::Ok), (false, Mark::Failure)] {
            assert_eq!(
                section(&view(
                    ResetAllStage::Idle { can_arm: true },
                    Some(result(ok))
                ))
                .line,
                Some(Line {
                    mark,
                    words: "What rdx said.".to_owned(),
                    is_live: true,
                })
            );
        }
    }

    /// Armed, the inline card stands in the arm button's place with Cancel and Reset Now enabled.
    #[test]
    fn armed_the_block_offers_cancel_and_reset_now() {
        assert_eq!(
            section(&view(ResetAllStage::Armed, None)),
            Section {
                armed: Some(Armed {
                    buttons: [
                        Button {
                            control: Control::Cancel,
                            label: rdx_words::app::CANCEL,
                            act: Some(Act::CancelResetAll),
                        },
                        Button {
                            control: Control::Confirm,
                            label: words::RESET_NOW,
                            act: Some(Act::ConfirmResetAll),
                        },
                    ],
                }),
                ..Section::default()
            },
        );
    }

    /// While the reset runs its stage is said live and the arm button is drawn disabled, so after
    /// Reset Now the keyboard goes to the Quality heading, never onto a dead button.
    #[test]
    fn a_reset_under_way_says_so_and_sends_the_keyboard_to_the_heading() {
        let running = section(&view(ResetAllStage::Resetting, None));
        assert_eq!(
            running,
            Section {
                line: Some(Line {
                    mark: Mark::Progress,
                    words: words::RESETTING_ALL_QUALITY.to_owned(),
                    is_live: true,
                }),
                buttons: vec![arm(None)],
                ..Section::default()
            }
        );
        assert_eq!(
            focus_after(Cause::Fired, Some(Control::Confirm), &running),
            Some(Target::Heading)
        );
    }

    /// The trust rule, over every view the hub can give: the section never sends the one-press
    /// reset, sends only the two presses and Cancel, and offers Reset Now only while armed.
    #[test]
    fn no_view_lets_the_section_reset_without_its_two_presses() {
        for shown in every_view() {
            let drawn = section(&shown);
            let is_armed = matches!(shown.stage, ResetAllStage::Armed);
            for act in drawn.acts() {
                assert!(
                    matches!(
                        act,
                        Act::ArmResetAll | Act::ConfirmResetAll | Act::CancelResetAll
                    ),
                    "{act:?} in {shown:?}"
                );
                assert!(is_armed || *act != Act::ConfirmResetAll, "{shown:?}");
            }
            assert_eq!(
                drawn.every_button().any(|b| b.control == Control::Confirm),
                is_armed,
                "{shown:?}"
            );
            assert!(!drawn.acts().any(|act| *act == Act::ResetAllQuality));
        }
    }

    /// Only an arm that stands is taken away, by Cancel, and only it is announced, once per
    /// arm (its words name the seconds it began with); every other view sends and says nothing.
    #[test]
    fn the_rest_of_the_page_cancels_an_arm_and_only_an_arm_is_announced() {
        for shown in every_view() {
            let is_armed = matches!(shown.stage, ResetAllStage::Armed);
            assert_eq!(
                disarm(&shown),
                is_armed.then_some(Act::CancelResetAll),
                "{shown:?}"
            );
            assert_eq!(announcement(&shown).is_some(), is_armed, "{shown:?}");
        }
        let armed = view(ResetAllStage::Armed, None);
        assert_eq!(
            announcement(&armed),
            Some(words::armed_announcement(
                words::RESET_ALL_QUALITY_TITLE,
                words::RESET_ALL_QUALITY_BODY,
                words::RESET_NOW,
            ))
        );
    }
}
