//! This PC and Computers asked twice, in a hub made [`Hub::with_host_arming`]: stopping hosting
//! disconnects whoever is connected, forgetting a pairing keeps a device out until it pairs
//! again with a new code, resetting a paired host's or a Computers row's quality or updating its
//! RDX cannot be taken back from here, and setting or removing the connection password changes
//! who may open this computer from a browser. So each is a first press that arms and a second that acts, as
//! Restart Hosting is (`hub::restart`) and guest links are (`hub::guest`). [`Hub::new`] keeps
//! the one-press acts. All times are the hub's clock ([`Hub::set_clock`]).
//!
//! The only state this adds is which act is armed: one at a time, its target ([`HostArm`]) and
//! the clock of its first press. The hub keeps nothing of a password: Set Password's second
//! press brings the two fields again.
//!
//! Each target is possible only from the last good read; a read that failed never counts, and
//! neither does a value it left standing. Every target also needs a good status read, the
//! status read not failed, nothing under way (`busy`), no hosting change working and no restart
//! run in flight (a Computers row's two acts excepted, below):
//! - **stop hosting:** the status shows a host that runs and is not stopping;
//! - **forget `id`:** the pairings read is good and lists `id`, not forgotten;
//! - **reset the quality of `id`, update the RDX of `id`:** the pairings read is good and lists
//!   `id` as a host this computer joins (`joinable_host`) whose pairing finished (`paired`);
//! - **remove the password:** the status reports Web Connect and a password that is set, and
//!   the password's fields are not shown;
//! - **set the password:** the status reports Web Connect and the password's state, and the
//!   password's fields are shown.
//!
//! A Computers row's Update Its RDX… and Reset Quality Settings… ([`HostArm::UpdateDevice`],
//! [`HostArm::ResetDeviceQuality`], drawn in the row's device sheet by [`Hub::device_blocks`])
//! are the exception to the status read: they update and reset another machine, by the names
//! its row has, and nothing this computer's status says bears on them, so a status not read yet
//! (or no host running here) leaves them possible, and so does a status read that failed, as it
//! does Check Its RDX Version. They still need nothing under way, no hosting change working and
//! no restart run in flight. Which machine is the row's: the window builds them from the row as
//! the directory has it, so the hub keeps no list of its own to check them against.
//!
//! - **What arms:** [`Act::ArmHost`] of a target while it is possible, except set the password,
//!   which only [`Hub::arm_password`] arms, from two fields that are not empty and agree (two
//!   that differ are said so, as [`Hub::set_password`] says it, and arm nothing). Arming asks
//!   the bridge nothing. A first press of any target takes the arm that stood and arms its own
//!   target from then.
//! - **What disarms:** [`Act::CancelHostArm`]; any other act, a guest link's, Restart
//!   Hosting's and Reset All's (`hub::reset_all`) presses among them, and every second press,
//!   which fires once at most; a pairing name saved and a password handed to
//!   [`Hub::set_password`], whatever comes of either; a page shown ([`Hub::opened`]) or left
//!   ([`Hub::left`]); a second press inside [`HOST_ARM_SETTLE_MS`]; the window of
//!   [`ARM_WINDOW_MS`] running out, or the clock going back below the first press; and,
//!   at the end of every outcome the hub is told, an arm whose target is no longer possible.
//!   An arm that went never comes back. A host press, Set Password…'s first press included,
//!   takes the guest arm, Restart Hosting's arm and Reset All's arm away in turn.
//! - **What is told as an arm goes:** only the window running out, once, as the hub first
//!   notices the clock past it ([`Hub::set_clock`], a view, a second press too late), and only
//!   while its target is still possible: that its act was not done, by the name its question
//!   showed ("Hosting was not stopped.", "{name} was not forgotten."), an ambient toast with the
//!   idle mark ([`LiveClass::Ambient`], issue 710). A Computers row's act says the name its
//!   sheet last drew, and nothing where its block was never drawn. Every other way an arm goes,
//!   the clock going back included, says nothing.
//! - **What fires:** the matching second press, from the settle's end to just before the
//!   window's end, with its target still possible as it is pressed: [`Act::ConfirmHost`] of the
//!   same target sends what the one-press act sent (the stop with its change card,
//!   `PairingForget`, `QualityReset`, `RemoteUpdate` with `check: false` and no native question,
//!   `WebPasswordClear`); setting the password fires only through [`Hub::set_password`] with the
//!   two fields, which then sends them as before.
//! - **What can never fire:** the first press; a second press with no arm, for another target
//!   or another pairing, inside the settle, at or after the window's end, or while its target is
//!   not possible; [`Act::ConfirmHost`] of setting the password, which sends nothing; and any
//!   read, watch, follow, timer, Retry or Refresh. [`Act::StopHosting`], [`Act::Forget`],
//!   [`Act::ResetQuality`], [`Act::UpdateHost`], [`Act::ClearPassword`] and
//!   [`Act::RestartHosting`] do nothing in such a hub, from any page, and [`Hub::set_password`]
//!   sends nothing without its arm. Only the second presses reach their requests.
//!
//! What such a hub draws: This PC's controls carry the first presses, with "…" labels, the
//! Computers block's action is Stop Hosting's first press while a host runs
//! ([`Hub::host_block`], [`Hub::host_blocks`]), and a Tailscale row's device sheet has its two
//! ([`Hub::device_blocks`]). The Welcome's Host step shows This PC's lead,
//! so it takes the same first press and armed block. This PC's Restart Hosting (a Mac's
//! permission rows) is Restart Hosting's own arm, as on Settings: [`Act::ArmRestart`], then
//! [`Act::ConfirmRestart`]. While an arm stands its [`Block::Armed`] takes the place of a row of
//! buttons that held only its first press (the lead's, and Restart Hosting's), or otherwise
//! comes right after the card or row that holds it; nothing else on the page changes. The
//! block's countdown and announcement follow the hub's clock as the page is made.
//!
//! A hosting change started on Computers ends in its card under the host block, as on This PC
//! and the Welcome, and is not told in a toast.

use super::*;
use rdx_viewer_core::facade::DeviceRow;

/// What a destructive host act's first press armed. An id is a saved pairing's, as `rdx devices` lists it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum HostArm {
    StopHosting,
    Forget(String),
    ResetQuality(String),
    UpdateHost(String),
    RemovePassword,
    /// A Computers row's Update Its RDX…: `rdx update <device>`, by the Tailscale device a
    /// click on the row joins.
    UpdateDevice(String),
    /// A Computers row's Reset Quality Settings…: `rdx quality reset <name>`, by the machine's
    /// own name as `rdx quality` knows it, never one given on this computer.
    ResetDeviceQuality(String),
}

impl HostArm {
    /// The act the second press sends once it fires.
    fn act(&self) -> Act {
        match self {
            HostArm::StopHosting => Act::StopHosting,
            HostArm::Forget(id) => Act::Forget(id.clone()),
            HostArm::ResetQuality(id) => Act::ResetQuality(id.clone()),
            HostArm::UpdateHost(id) => Act::UpdateHost(id.clone()),
            HostArm::RemovePassword => Act::ClearPassword,
            HostArm::UpdateDevice(device) => Act::UpdateHost(device.clone()),
            HostArm::ResetDeviceQuality(name) => Act::ResetQuality(name.clone()),
        }
    }
}

/// A destructive host confirmation waiting for Cancel or Confirm.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct HostArmAt {
    target: HostArm,
}

/// What a host act's inline confirmation card says.
struct ArmWords {
    question: String,
    effect: String,
    second: &'static str,
}

impl Act {
    /// A host act's first or second press, or its Cancel, which handle the arm themselves.
    pub(super) fn is_host_press(&self) -> bool {
        matches!(
            self,
            Act::ArmHost(_) | Act::ConfirmHost(_) | Act::CancelHostArm
        )
    }
}

impl Hub {
    /// This hub asks twice before This PC and Computers stop hosting, forget a pairing, reset
    /// or update a paired host or a Computers row's machine, or set or remove the connection
    /// password: the interface makes
    /// `Hub::with_settings_hosting()`, then `.with_guest_arming()`, `.with_host_arming()` and
    /// `.with_reset_all_arming()`.
    pub fn with_host_arming(self) -> Hub {
        Hub {
            host_arming: true,
            ..self
        }
    }

    /// Computers' host block as blocks, for a hub that asks twice: nothing before the wait has
    /// lasted, then this computer's placeholder, "Still loading…" with Retry, or the failure
    /// with Check Again; once read, the lead and its one action (or its armed block), the
    /// hosting change's card where one stands, and under a failed read what the last good one
    /// said with the failure.
    pub fn host_blocks(&self) -> Vec<Block> {
        let status = match self.status_view() {
            Reading::Quiet => return Vec::new(),
            Reading::Waiting => {
                return vec![Block::Loading(words::checking_host(crate::words::PLATFORM))]
            }
            Reading::Still => {
                return vec![
                    Block::Paragraph {
                        text: words::STILL_LOADING.to_owned(),
                        tone: Tone::Secondary,
                    },
                    Block::Buttons(vec![Control::button(Act::Refresh, words::RETRY, true)]),
                ]
            }
            Reading::Failed {
                sentence,
                stale: None,
            } => return failure_blocks(&sentence, false, None),
            Reading::Got(status)
            | Reading::Failed {
                stale: Some(status),
                ..
            } => status,
        };
        let mut blocks = self.lead_blocks(status);
        self.place_armed(&mut blocks);
        blocks.extend(self.change_block());
        self.note_stale_status(&mut blocks);
        blocks
    }

    /// Whether `target` may be armed or fired now, from the last good reads. Only a hub that
    /// asks twice has any.
    pub(super) fn is_host_possible(&self, target: &HostArm) -> bool {
        let is_under_way = self.busy.is_some() || self.is_changing() || self.run_in_flight();
        if !self.host_arming || is_under_way {
            return false;
        }
        // A row's acts rest on no read of this computer's host, a failed one included (the
        // module's doc): they act on another machine, so only what is under way holds them.
        if matches!(
            target,
            HostArm::UpdateDevice(_) | HostArm::ResetDeviceQuality(_)
        ) {
            return true;
        }
        if !self.controls_idle() {
            return false;
        }
        let Some(status) = self.status.got() else {
            return false;
        };
        let password = status
            .web_password
            .as_ref()
            .filter(|_| status.web.is_some());
        match target {
            HostArm::StopHosting => matches!(
                &status.host,
                HostState::Running(host) if host.start != HostStart::Stopping
            ),
            HostArm::Forget(id) => self
                .listed_pairing(id)
                .is_some_and(|pairing| pairing.status != "forgotten"),
            HostArm::ResetQuality(id) | HostArm::UpdateHost(id) => {
                self.listed_pairing(id).is_some_and(|pairing| {
                    pairing.relationship == "joinable_host" && pairing.status == "paired"
                })
            }
            HostArm::RemovePassword => {
                password.is_some_and(|password| password.set) && !self.editing_password
            }
            HostArm::UpdateDevice(_) | HostArm::ResetDeviceQuality(_) => true,
        }
    }

    /// Whether a Computers row's Update Its RDX… or Reset Quality Settings… stands armed:
    /// what the row's device sheet cancels as it closes or leaves its actions.
    pub fn is_device_arm_standing(&self) -> bool {
        self.host_arm_target().is_some_and(|target| {
            matches!(
                target,
                HostArm::UpdateDevice(_) | HostArm::ResetDeviceQuality(_)
            )
        })
    }

    /// The pairing of `id` the last good pairings read listed.
    fn listed_pairing(&self, id: &str) -> Option<&rdx_control::app_bridge::Pairing> {
        self.pairings
            .got()?
            .pairings
            .iter()
            .find(|pairing| pairing.id == id)
    }

    fn host_arm_target(&self) -> Option<HostArm> {
        let arm = self.host_arm.take()?;
        let target = arm.target.clone();
        self.host_arm.set(Some(arm));
        Some(target)
    }

    /// An outcome landed: an arm whose target it left impossible goes, so it never comes back
    /// with a later read.
    pub(super) fn host_arm_follows(&mut self) {
        let Some(arm) = self.host_arm.take() else {
            return;
        };
        if self.is_host_possible(&arm.target) {
            self.host_arm.set(Some(arm));
        }
    }

    /// In a hub that asks twice, destructive host acts require confirmation; only a confirm
    /// press reaches their requests.
    pub(super) fn is_host_one_press_refused(&self, act: &Act) -> bool {
        self.host_arming
            && matches!(
                act,
                Act::StopHosting
                    | Act::Forget(_)
                    | Act::ResetQuality(_)
                    | Act::UpdateHost(_)
                    | Act::ClearPassword
                    | Act::RestartHosting
            )
    }

    /// A host act's first press, second press or Cancel; None for any other act. A hub that
    /// does not ask twice takes them and does nothing.
    pub(super) fn host_act(&mut self, page: Page, act: &Act) -> Option<Vec<Job>> {
        let (is_first, target) = match act {
            Act::ArmHost(target) => (true, target.clone()),
            Act::ConfirmHost(target) => (false, target.clone()),
            Act::CancelHostArm => {
                self.host_arm.set(None);
                return Some(Vec::new());
            }
            _ => return None,
        };
        if !self.host_arming {
            return Some(Vec::new());
        }
        Some(if is_first {
            self.arm_host(target)
        } else {
            self.confirm_host(page, target)
        })
    }

    fn arm_host(&mut self, target: HostArm) -> Vec<Job> {
        self.host_arm.set(None);
        if self.is_host_possible(&target) {
            self.host_arm.set(Some(HostArmAt { target }));
        }
        Vec::new()
    }

    /// Consumes the standing host confirmation and runs the action while still possible.
    fn confirm_host(&mut self, page: Page, target: HostArm) -> Vec<Job> {
        let armed = self.host_arm.take().map(|arm| arm.target);
        if armed.as_ref() != Some(&target) || !self.is_host_possible(&target) {
            return Vec::new();
        }
        self.perform(page, target.act(), "", "")
    }

    /// What the inline confirmation card says, and the first press it came from.
    fn armed_view(&self, shown: Option<&str>) -> Option<(Act, Armed)> {
        if let Some(target) = self.host_arm_target() {
            if !self.is_host_possible(&target) {
                return None;
            }
            let ArmWords {
                question,
                effect,
                second,
            } = self.host_arm_words(&target, shown, false)?;
            // The announcement is only spoken: it names a pairing without its hint mark.
            let ArmWords {
                question: said_question,
                effect: said_effect,
                ..
            } = self.host_arm_words(&target, shown, true)?;
            let armed = Armed {
                announcement: words::armed_announcement(&said_question, &said_effect, second),
                question,
                effect,
                controls: [
                    Control::button(Act::CancelHostArm, rdx_words::app::CANCEL, true),
                    Control::accent(Act::ConfirmHost(target.clone()), second, true),
                ],
            };
            return Some((Act::ArmHost(target), armed));
        }
        if !self.is_restart_armed() || !self.host_arming || self.restartable().is_none() {
            return None;
        }
        let armed = Armed {
            question: words::RESTART_CONFIRM_TITLE.to_owned(),
            effect: words::RESTART_CONFIRM_BODY.to_owned(),
            announcement: words::armed_announcement(
                words::RESTART_CONFIRM_TITLE,
                words::RESTART_CONFIRM_BODY,
                words::RESTART_NOW,
            ),
            controls: [
                Control::button(Act::CancelRestart, rdx_words::app::CANCEL, true),
                Control::accent(Act::ConfirmRestart, words::RESTART_NOW, true),
            ],
        };
        Some((Act::ArmRestart, armed))
    }

    /// The question, the effect, and the confirm button label for `target`.
    fn host_arm_words(
        &self,
        target: &HostArm,
        shown: Option<&str>,
        is_spoken: bool,
    ) -> Option<ArmWords> {
        let label_of = |pairing: &rdx_control::app_bridge::Pairing| -> String {
            match super::unhinted_label(pairing) {
                Some(said) if is_spoken => said.to_owned(),
                _ => pairing.label.clone(),
            }
        };
        let arm_words = |question, effect, second| ArmWords {
            question,
            effect,
            second,
        };
        Some(match target {
            HostArm::StopHosting => arm_words(
                words::STOP_HOSTING_QUESTION.to_owned(),
                words::stop_hosting_effect(crate::words::PLATFORM).to_owned(),
                words::STOP_NOW,
            ),
            HostArm::Forget(id) => {
                let pairing = self.listed_pairing(id)?;
                let label = label_of(pairing);
                let effect = if pairing.relationship == "joinable_host" {
                    words::forget_host_effect(&label)
                } else {
                    words::forget_viewer_effect(&label)
                };
                arm_words(words::forget_question(&label), effect, words::FORGET_NOW)
            }
            HostArm::ResetQuality(id) => {
                let label = label_of(self.listed_pairing(id)?);
                arm_words(
                    words::reset_quality_question(&label),
                    words::RESET_QUALITY_EFFECT.to_owned(),
                    words::RESET_NOW,
                )
            }
            HostArm::UpdateHost(id) => {
                let label = label_of(self.listed_pairing(id)?);
                arm_words(
                    words::update_host_question(&label),
                    words::UPDATE_HOST_EFFECT.to_owned(),
                    words::UPDATE_NOW,
                )
            }
            HostArm::RemovePassword => arm_words(
                words::REMOVE_PASSWORD_QUESTION.to_owned(),
                words::REMOVE_PASSWORD_EFFECT.to_owned(),
                words::REMOVE_NOW,
            ),
            HostArm::UpdateDevice(_) => arm_words(
                words::update_host_question(shown?),
                words::UPDATE_HOST_EFFECT.to_owned(),
                words::UPDATE_NOW,
            ),
            HostArm::ResetDeviceQuality(_) => arm_words(
                words::reset_quality_question(shown?),
                words::RESET_QUALITY_EFFECT.to_owned(),
                words::RESET_NOW,
            ),
        })
    }

    /// The armed block of the arm that stands, in place of the row that held only its first
    /// press, or right after the card or row that holds it. Nothing else changes.
    pub(super) fn place_armed(&self, blocks: &mut Vec<Block>) {
        self.place_armed_for(blocks, None);
    }

    /// [`Self::place_armed`], with the name a Computers row shows for its own acts' questions.
    fn place_armed_for(&self, blocks: &mut Vec<Block>, shown: Option<&str>) {
        let Some((first, armed)) = self.armed_view(shown) else {
            return;
        };
        let holds = |block: &Block| block_controls(block).iter().any(|c| c.act() == &first);
        let Some(at) = blocks.iter().position(holds) else {
            return;
        };
        if matches!(&blocks[at], Block::Buttons(row) if row.len() == 1) {
            blocks[at] = Block::Armed(Box::new(armed));
        } else {
            blocks.insert(at + 1, Block::Armed(Box::new(armed)));
        }
    }

    /// A Computers row's Update Its RDX… and Reset Quality Settings…, for its device sheet in
    /// a hub that asks twice: each its own row of one first press, enabled while it may be
    /// armed, by the names [`crate::device_sheet::row_acts`] gives the row; while one stands,
    /// its armed block in that row's place, whose question names the machine as the row shows
    /// it (`shown`, a name given on this computer if it has one). A row with no Tailscale
    /// machine to join, and every row of a hub that does not ask twice, gets none.
    pub fn device_blocks(&self, row: &DeviceRow, shown: &str) -> Vec<Block> {
        if !self.host_arming {
            return Vec::new();
        }
        let mut blocks: Vec<Block> = crate::device_sheet::row_acts(row)
            .into_iter()
            .filter_map(|(_, act)| {
                let (target, label) = match act {
                    Act::UpdateHost(device) => {
                        (HostArm::UpdateDevice(device), words::UPDATE_THAT_COMPUTER)
                    }
                    Act::ResetQuality(name) => {
                        (HostArm::ResetDeviceQuality(name), words::RESET_QUALITY_ARM)
                    }
                    _ => return None,
                };
                Some(Block::Buttons(vec![
                    self.host_arm_button(target, label, false)
                ]))
            })
            .collect();
        self.place_armed_for(&mut blocks, Some(shown));
        blocks
    }

    /// A first press of `target` as This PC draws it, enabled while it may be armed.
    pub(super) fn host_arm_button(&self, target: HostArm, label: &str, is_accent: bool) -> Control {
        let enabled = self.is_host_possible(&target);
        let act = Act::ArmHost(target);
        if is_accent {
            Control::accent(act, label, enabled)
        } else {
            Control::button(act, label, enabled)
        }
    }
}

/// The controls a block holds.
fn block_controls(block: &Block) -> &[Control] {
    match block {
        Block::Card { controls, .. }
        | Block::Buttons(controls)
        | Block::Progress { controls, .. } => controls,
        Block::Armed(armed) => &armed.controls,
        _ => &[],
    }
}
