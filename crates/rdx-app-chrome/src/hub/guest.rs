//! Guest Links asked twice, in a hub made [`Hub::with_guest_arming`]: creating a link opens this
//! screen to whoever holds its address, and turning one off or revoking it disconnects whoever
//! uses it, so each is a first press that arms and a second that acts. [`Hub::new`] keeps the
//! one-press acts and draws its Guest Links page as blocks, as before. All times are the hub's
//! clock ([`Hub::set_clock`]).
//!
//! The only state this adds is which control is armed: one arm at a time, its target (create,
//! turn off, or revoke of one listed link by its id) and the clock of its first press. Every
//! state word, mark and "is it live" the page shows comes from the hub's reads and the link's
//! events.
//!
//! Each target is possible only from the last good read; a read that failed never counts, and
//! neither does a value it left standing:
//! - **create:** the status read is good, the host may mint guest links, someone is signed in,
//!   the host runs, the plan does not lock guest links, no link is up or coming up, and nothing
//!   else is under way;
//! - **turn off:** the link is being prepared or is live;
//! - **revoke of `id`:** the list read is good, it holds a live link of that id, and nothing else
//!   is under way.
//!
//! - **What arms:** [`Act::ArmCreate`], [`Act::ArmTurnOff`] or [`Act::ArmRevoke`], while its
//!   target is possible. It asks the bridge nothing. A first press of any target takes the arm
//!   that stood, and arms its own target from then.
//! - **What disarms:** [`Act::CancelGuestArm`]; any other act, Restart Hosting's among them,
//!   and every second press, which fires once at most; a password or a pairing name saved; a
//!   page shown ([`Hub::opened`]) or left ([`Hub::left`]); a second press inside
//!   [`GUEST_ARM_SETTLE_MS`]; the window of [`ARM_WINDOW_MS`] running out, or the clock
//!   going back below the first press; and, at the end of every outcome the hub is told (a
//!   status, quick or watched read, a list read or its failure, a guest link's event or fault,
//!   a copy), an arm whose target is no longer possible. An arm that went never comes back.
//! - **What is told as an arm goes:** only the window running out, once, as the hub first
//!   notices the clock past it, and only while its target is still possible: that the link was
//!   not created, turned off or revoked (a revoke naming the link's computer, as its question
//!   did), an ambient toast with the idle mark ([`LiveClass::Ambient`], issue 710). Every other
//!   way an arm goes, the clock going back included, says nothing.
//! - **What fires:** the matching second press ([`Act::ConfirmCreate`], [`Act::ConfirmTurnOff`],
//!   or [`Act::ConfirmRevoke`] of the same id), from the settle's end to just before the
//!   window's end, with its target still possible as it is pressed. Create then starts the link
//!   with the duration and switches as they are (any change of them took the arm away), turn
//!   off stops it, and revoke asks `rdx` to revoke that link. Its answer, a fault included, is
//!   told in one sentence of the app's own words (`revoke_answered`), and the status and the
//!   list are read again.
//! - **What can never fire:** the first press; a second press with no arm, for another target
//!   or another link, inside the settle, at or after the window's end, or while its target is
//!   not possible; and any read, watch, follow, timer, Retry or Refresh, copy, hover or focus.
//!   [`Act::CreateLink`] and [`Act::Revoke`] do nothing in such a hub, and [`Act::TurnOffLink`]
//!   only sends the stop again while the link is already being turned off: it is the stalled
//!   stop's Retry, of a turn-off already confirmed.
//!
//! Such a hub also reads the list again when a link becomes live on Guest Links, so its row
//! shows.

use super::*;

/// What a guest link's first press armed (destructive actions only; Create Link acts directly).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ArmTarget {
    TurnOff,
    /// The listed link of this id.
    Revoke(String),
}

/// A destructive guest link confirmation waiting for Cancel or Confirm.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct GuestArm {
    target: ArmTarget,
}

/// The status read the page needs first ([`GuestView::status`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GuestStatus {
    /// The wait has not lasted long enough to draw a placeholder.
    Quiet,
    Waiting,
    /// The read has run for [`STILL_MS`]: "Still loading…" and Retry, which is `retry`.
    Still {
        retry: Act,
    },
    /// The read failed with nothing read before: why, and Check Again, which is `retry`.
    Failed {
        sentence: String,
        retry: Act,
    },
    /// The status was read. Where a later read failed, why: the page still shows what the last
    /// good read said, and creating waits for a good one.
    Read {
        failure: Option<String>,
    },
}

/// Why creating a link waits, in the order the page says it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GuestGate {
    NotOnThisPlatform {
        sentence: &'static str,
    },
    /// Nobody is signed in: `act` shows the Account page.
    SignIn {
        sentence: &'static str,
        act: Act,
    },
    /// The plan does not include guest links: `act` opens the pricing page.
    Locked {
        hint: &'static str,
        act: Act,
    },
    NotHosting {
        sentence: &'static str,
        act: Act,
    },
    /// macOS host explicitly reports Screen Recording is not granted.
    NeedsScreenRecording {
        sentence: &'static str,
        act: Act,
    },
}

/// The link's duration and switches as they are set now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GuestOptions {
    /// Each duration's words, in [`words::GUEST_DURATIONS`]' order; choosing one is
    /// [`Act::GuestDuration`] of its place.
    pub durations: Vec<String>,
    pub duration: usize,
    /// [`Act::GuestControl`] and [`Act::GuestSound`]; [`Act::GuestMic`] when the host supports
    /// host microphone forwarding (`None` hides the switch).
    pub input: bool,
    pub audio: bool,
    pub mic: Option<bool>,
    /// True while the running host runs with administrator rights (Windows), which refuses
    /// pointer and keyboard control on guest links.
    pub is_host_elevated: bool,
    /// They are fixed while a link is up or coming up.
    pub can_change: bool,
}

/// Where the link stands, from its own events.
#[derive(Clone, PartialEq, Eq)]
pub enum LinkView {
    /// No link is up. `ended` says how the last one ended: whether it went well, and the host's
    /// line or [`words::LINK_ENDED`].
    Idle { ended: Option<(bool, String)> },
    /// HOST-SUPPLIED: `lines` are what the host said so far.
    Preparing { lines: Vec<String> },
    /// SECRET: `url` is the link's bearer address, shown and copied, never logged or named.
    /// HOST-SUPPLIED: `line` is the host's last line.
    Live {
        url: Zeroizing<String>,
        line: Option<String>,
    },
    /// The link was turned off and its bridge has not said so yet; `is_stalled` once that has
    /// lasted [`STILL_MS`], when the stop may be sent again ([`Act::TurnOffLink`]).
    Stopping { is_stalled: bool },
}

impl std::fmt::Debug for LinkView {
    /// The address is left out: it is the link's secret.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Idle { ended } => f.debug_struct("Idle").field("ended", ended).finish(),
            Self::Preparing { lines } => f.debug_struct("Preparing").field("lines", lines).finish(),
            Self::Live { line, .. } => f
                .debug_struct("Live")
                .field("url", &"<secret>")
                .field("line", line)
                .finish(),
            Self::Stopping { is_stalled } => f
                .debug_struct("Stopping")
                .field("is_stalled", is_stalled)
                .finish(),
        }
    }
}

/// The destructive guest link confirmation that stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArmView {
    pub target: ArmTarget,
}

/// One link of the account's list, as billing reported it through `rdx`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkRow {
    pub id: String,
    /// HOST-SUPPLIED: the computer the link shares.
    pub computer: String,
    /// "access · made · expires", leaving out what is empty or "-".
    pub detail: String,
    /// Ok for a live link, Idle for any other.
    pub mark: Mark,
    /// Billing's word, as given.
    pub status: String,
    pub is_live: bool,
    /// Whether its Revoke may be armed now: never on a list whose last read failed.
    pub can_arm_revoke: bool,
}

/// What the Guest Links page draws now ([`Hub::guest_view`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GuestView {
    pub status: GuestStatus,
    pub gate: Option<GuestGate>,
    pub options: GuestOptions,
    pub link: LinkView,
    pub arm: Option<ArmView>,
    pub can_arm_create: bool,
    pub can_arm_turn_off: bool,
    /// The account's links; a failed read keeps the rows it last had, with no revoke.
    pub list: Reading<Vec<LinkRow>>,
    /// HOST-SUPPLIED: what `rdx` said under the list.
    pub list_lines: Vec<String>,
}

impl Hub {
    /// This hub asks twice before it creates, turns off or revokes a guest link: the interface
    /// makes `Hub::with_settings_hosting().with_guest_arming()`.
    pub fn with_guest_arming(self) -> Hub {
        Hub {
            guest_arming: true,
            ..self
        }
    }

    /// What the Guest Links page draws now.
    pub fn guest_view(&self) -> GuestView {
        // A stop's wait starts afresh with the next turn-off, as the blocks' page has it.
        if !matches!(self.link, LinkState::Stopping) {
            let _ = self.cue(Slot::Stopping, false);
        }
        let is_host_elevated = self.is_host_elevated();
        let input = self.guest_input && !is_host_elevated;
        GuestView {
            status: self.guest_status(),
            gate: self.guest_gate(),
            options: GuestOptions {
                durations: words::GUEST_DURATIONS
                    .iter()
                    .map(|seconds| words::guest_duration(*seconds))
                    .collect(),
                duration: self.duration,
                input,
                audio: self.guest_audio,
                mic: self.supports_host_mic().then_some(input && self.guest_mic),
                is_host_elevated,
                can_change: !self.has_link(),
            },
            link: self.link_view(),
            arm: self.guest_arm_target().map(|target| ArmView { target }),
            can_arm_create: self.can_create_link(),
            can_arm_turn_off: self.is_guest_possible(&ArmTarget::TurnOff),
            list: map_reading(self.links_view(), |links| {
                links.links.iter().map(|row| self.link_row(row)).collect()
            }),
            list_lines: self
                .links
                .shown()
                .map(|links| links.lines.clone())
                .unwrap_or_default(),
        }
    }

    fn guest_status(&self) -> GuestStatus {
        match self.status_view() {
            Reading::Quiet => GuestStatus::Quiet,
            Reading::Waiting => GuestStatus::Waiting,
            Reading::Still => GuestStatus::Still {
                retry: Act::Refresh,
            },
            Reading::Failed {
                sentence,
                stale: None,
            } => GuestStatus::Failed {
                sentence,
                retry: Act::Refresh,
            },
            Reading::Failed {
                sentence,
                stale: Some(_),
            } => GuestStatus::Read {
                failure: Some(sentence),
            },
            Reading::Got(_) => GuestStatus::Read { failure: None },
        }
    }

    /// Why creating waits, from the status the page shows, in the order the blocks' page says
    /// it.
    fn guest_gate(&self) -> Option<GuestGate> {
        let status = self.status.shown()?;
        Some(if !status.can_mint_guest_links {
            GuestGate::NotOnThisPlatform {
                sentence: rdx_words::app_bridge::NOT_ON_THIS_PLATFORM,
            }
        } else if !self.is_signed_in() {
            GuestGate::SignIn {
                sentence: words::GUEST_NEEDS_ACCOUNT,
                act: Act::GoToAccount,
            }
        } else if self.unlocks(PremiumFeature::GuestLinks) == Some(false) {
            GuestGate::Locked {
                hint: words::GUEST_LINKS_LOCKED_HINT,
                act: Act::SeePlans,
            }
        } else if !self.is_hosting() {
            GuestGate::NotHosting {
                sentence: words::GUEST_NEEDS_HOSTING,
                act: Act::GoToThisPc,
            }
        } else if self.lacks_screen_recording() {
            GuestGate::NeedsScreenRecording {
                sentence: words::GUEST_NEEDS_SCREEN_RECORDING,
                act: Act::GoToThisPc,
            }
        } else {
            return None;
        })
    }

    fn link_view(&self) -> LinkView {
        match &self.link {
            LinkState::None => LinkView::Idle { ended: None },
            LinkState::Ended { ok, line } => LinkView::Idle {
                ended: Some((
                    *ok,
                    line.clone().unwrap_or_else(|| words::LINK_ENDED.to_owned()),
                )),
            },
            LinkState::Preparing(lines) => LinkView::Preparing {
                lines: lines.clone(),
            },
            LinkState::Live { url, lines } => LinkView::Live {
                url: url.clone(),
                line: lines.last().cloned(),
            },
            LinkState::Stopping => LinkView::Stopping {
                is_stalled: self.stalled(Slot::Stopping, true),
            },
        }
    }

    fn link_row(&self, row: &GuestLinkRow) -> LinkRow {
        let detail = [&row.access, &row.made, &row.expires]
            .into_iter()
            .map(|part| part.trim())
            .filter(|part| !part.is_empty() && *part != "-")
            .collect::<Vec<_>>()
            .join(" \u{b7} ");
        LinkRow {
            id: row.id.clone(),
            computer: row.computer.clone(),
            detail,
            mark: if row.is_live { Mark::Ok } else { Mark::Idle },
            status: row.status.clone(),
            is_live: row.is_live,
            can_arm_revoke: self.is_guest_possible(&ArmTarget::Revoke(row.id.clone())),
        }
    }

    /// Whether `target` may be armed or fired now, from the last good reads. Only a hub that
    /// asks twice has any.
    fn is_guest_possible(&self, target: &ArmTarget) -> bool {
        if !self.guest_arming {
            return false;
        }
        match target {
            ArmTarget::TurnOff => {
                matches!(self.link, LinkState::Preparing(_) | LinkState::Live { .. })
            }
            ArmTarget::Revoke(id) => {
                self.busy.is_none()
                    && self.links.got().is_some_and(|links| {
                        links.links.iter().any(|row| row.id == *id && row.is_live)
                    })
            }
        }
    }

    fn can_create_link(&self) -> bool {
        let Some(status) = self.status.got() else {
            return false;
        };
        status.can_mint_guest_links
            && status.account.email.is_some()
            && matches!(status.host, HostState::Running(_))
            && !self.lacks_screen_recording()
            && self.unlocks(PremiumFeature::GuestLinks) != Some(false)
            && !self.has_link()
            && self.busy.is_none()
    }

    fn guest_arm_target(&self) -> Option<ArmTarget> {
        let arm = self.guest_arm.take()?;
        let target = arm.target.clone();
        self.guest_arm.set(Some(arm));
        Some(target)
    }

    /// An outcome landed: an arm whose target it left impossible goes, so it never comes back
    /// with a later read.
    pub(super) fn guest_arm_follows(&mut self) {
        let Some(arm) = self.guest_arm.take() else {
            return;
        };
        if self.is_guest_possible(&arm.target) {
            self.guest_arm.set(Some(arm));
        }
    }

    /// In a hub that asks twice, Revoke requires confirmation, Turn Off Link requires
    /// confirmation unless a turn-off is already under way (stalled retry), and Create Link acts
    /// directly on one click.
    pub(super) fn is_one_press_refused(&self, act: &Act) -> bool {
        self.guest_arming
            && match act {
                Act::Revoke(_) => true,
                Act::TurnOffLink => !self.is_stopping_link(),
                _ => false,
            }
    }

    /// A guest link's first press, second press or Cancel; None for any other act. A hub that
    /// does not ask twice takes them and does nothing.
    pub(super) fn guest_act(&mut self, act: &Act) -> Option<Vec<Job>> {
        let (is_first, target) = match act {
            Act::ArmTurnOff => (true, ArmTarget::TurnOff),
            Act::ConfirmTurnOff => (false, ArmTarget::TurnOff),
            Act::ArmRevoke(id) => (true, ArmTarget::Revoke(id.clone())),
            Act::ConfirmRevoke(id) => (false, ArmTarget::Revoke(id.clone())),
            Act::CancelGuestArm => {
                self.guest_arm.set(None);
                return Some(Vec::new());
            }
            _ => return None,
        };
        if !self.guest_arming {
            return Some(Vec::new());
        }
        Some(if is_first {
            self.arm_guest(target)
        } else {
            self.confirm_guest(target)
        })
    }

    /// A first press: replaces any prior guest confirmation when `target` is possible.
    fn arm_guest(&mut self, target: ArmTarget) -> Vec<Job> {
        self.guest_arm.set(None);
        if self.is_guest_possible(&target) {
            self.guest_arm.set(Some(GuestArm { target }));
        }
        Vec::new()
    }

    /// The answer to a revoke, whichever hub sent it, is one told line of the app's own words:
    /// that the link (to its computer, where the last list read holds the id) is revoked, with
    /// none of the lines `rdx` printed, or that it was not, with why on the next line. The next
    /// change may go, and the host and the list are read again whatever came of it.
    pub(super) fn revoke_answered(
        &mut self,
        page: Page,
        id: &str,
        answer: Result<Answer, Fault>,
    ) -> Vec<Job> {
        self.busy = None;
        let computer = self
            .links
            .shown()
            .and_then(|links| links.links.iter().find(|row| row.id == id))
            .map(|row| row.computer.clone());
        let (ok, told) = match answer {
            Ok(Answer::Done(done)) if done.ok => (true, words::link_revoked(computer.as_deref())),
            Ok(Answer::Done(done)) => {
                let reason = if done
                    .lines
                    .iter()
                    .any(|line| line == rdx_words::guest::LINKS_UNREACHABLE)
                {
                    rdx_words::guest::LINKS_UNREACHABLE
                } else {
                    words::LINK_REVOKE_FAILED_DETAIL
                };
                (
                    false,
                    format!("{}\n{reason}", words::link_not_revoked(computer.as_deref())),
                )
            }
            Ok(Answer::Refused { sentence }) => (
                false,
                format!(
                    "{}\n{sentence}",
                    words::link_not_revoked(computer.as_deref())
                ),
            ),
            Ok(_) => (
                false,
                format!(
                    "{}\n{}",
                    words::link_not_revoked(computer.as_deref()),
                    Fault::Failed.sentence()
                ),
            ),
            Err(fault) => (
                false,
                format!(
                    "{}\n{}",
                    words::link_not_revoked(computer.as_deref()),
                    fault.sentence()
                ),
            ),
        };
        self.say(page, vec![told], ok);
        [Request::Status, Request::GuestLinks]
            .into_iter()
            .filter_map(|request| self.read(request, true))
            .collect()
    }

    /// A second press: consumes the arm and runs the destructive action while still possible.
    fn confirm_guest(&mut self, target: ArmTarget) -> Vec<Job> {
        let armed = self.guest_arm.take().map(|arm| arm.target);
        if armed.as_ref() != Some(&target) || !self.is_guest_possible(&target) {
            return Vec::new();
        }
        match target {
            ArmTarget::TurnOff => self.stop_link(),
            // As the list's one-press Revoke asks it: the list is read again after its answer.
            ArmTarget::Revoke(id) => {
                self.busy = Some(Act::Revoke(id.clone()));
                self.said = None;
                vec![Job::Ask(Request::GuestRevoke { id })]
            }
        }
    }
}
