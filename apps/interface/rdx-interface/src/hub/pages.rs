//! The hub's pages as the interface runs them, in plain Rust with the clock given: the hub, the
//! page on screen, the question an act asked, the pairing code's offer, the watch's stop, the
//! guest link's stop and when the runner wants the main thread again. Each call starts the jobs that ask `rdx` on
//! their own threads ([`super::work`]) and answers with the [`Effects`] the window carries out
//! itself: toasts, fields to empty, a page to show, the clipboard, the browser and the
//! Welcome's preference. Nothing here waits: a code's offer is let go of on a thread of its
//! own, since dropping it ends a process and waits for it.
//!
//! The hub asks twice before it creates, turns off or revokes a guest link
//! (`Hub::with_guest_arming`). A link runs on a thread of its own ([`Workers::guest`]); its
//! stop is held here until the hub turns the link off, and used at once where it lands after
//! the link was turned off or ended, and as the pages go.
//!
//! It also asks twice before This PC and Computers stop hosting, forget a pairing, reset or
//! update a paired host, or set or remove the connection password (`Hub::with_host_arming`):
//! a first press arms and asks nothing; only the armed block's second press reaches the
//! request, Set Password's with the two fields again ([`Pages::arm_password`], then
//! [`Pages::set_password`]).

use super::work::{
    Bridge, Finders, GuestStopOf, Heard, Offer, Stop, StopOf, Workers, drop_off_thread, let_go,
};
use rdx_app_chrome::hub::{Act, Block, FOLLOW_EVERY_MS, Field, Hub, Job, Outcome, Page, Toast};
use rdx_control::app_bridge::{Answer, Fault, HostAction, Request};
use rdx_viewer_core::facade::{ListRead, LocalNetworkAccess};
use std::sync::Arc;
use zeroize::Zeroizing;

/// How often a pairing code counts down and a hosting change's card is drawn again.
const TICK_MS: u64 = 1_000;

/// What a call asks the window to do.
#[derive(Default)]
pub(super) struct Effects {
    /// What changes said, oldest first.
    pub(super) told: Vec<Toast>,
    /// Fields whose text the hub has let go of.
    pub(super) cleared: Vec<Field>,
    pub(super) show: Option<Page>,
    /// SECRET: text for the clipboard; the window tells [`Pages::copied`] once it is there.
    pub(super) copies: Vec<Zeroizing<String>>,
    /// An `https` address of `rdx-words` for the browser.
    pub(super) opens: Vec<&'static str>,
    /// The Welcome was finished: its preference is saved.
    pub(super) is_welcome_seen: bool,
    /// The bundle identifier of the RDX Host the window yields activation to, since RDX Host
    /// was asked for its permission window: macOS brings another app's window forward only
    /// once the active app yields.
    pub(super) yields_to: Option<String>,
    /// What the pages draw changed.
    pub(super) changed: bool,
}

impl Effects {
    fn changed() -> Self {
        Self {
            changed: true,
            ..Self::default()
        }
    }

    /// Nothing done but `fields` emptied.
    fn emptied(fields: Vec<Field>) -> Self {
        Self {
            cleared: fields,
            ..Self::default()
        }
    }

    /// `later`'s effects after these.
    pub(super) fn merge(&mut self, later: Effects) {
        self.told.extend(later.told);
        self.cleared.extend(later.cleared);
        self.show = later.show.or(self.show);
        self.copies.extend(later.copies);
        self.opens.extend(later.opens);
        self.is_welcome_seen |= later.is_welcome_seen;
        self.yields_to = later.yields_to.or(self.yields_to.take());
        self.changed |= later.changed;
    }
}

/// What an act came to.
pub(super) enum Acted {
    Done(Effects),
    /// The act is asked first: the window shows `message` with `accept` and Cancel, and tells
    /// [`Pages::answer`] with `ticket`.
    Ask {
        ticket: u64,
        message: String,
        accept: &'static str,
    },
    /// Another act's question is open: nothing is done.
    Refused,
}

/// The question an act asked, which is open until it is answered.
struct Question {
    ticket: u64,
    page: Page,
    act: Act,
    /// SECRET: what the account fields held when the act was asked.
    email: Zeroizing<String>,
    code: Zeroizing<String>,
}

/// When the runner wants the main thread next, each on the pages' clock.
#[derive(Default)]
struct Schedule {
    follow: Option<u64>,
    tick: Option<u64>,
    hold: Option<u64>,
}

pub(super) struct Pages<B: Bridge> {
    hub: Hub,
    shown: Option<Page>,
    /// The page last shown, which outcomes are told for while none is.
    last: Page,
    question: Option<Question>,
    tickets: u64,
    /// The pairing code's offer, until its code is drawn or it is let go of.
    offer: Option<B::Offer>,
    /// Whether the pairing code sheet is open over the window: a code is drawable (and its
    /// offer kept) only while both This PC is shown and the sheet is open.
    code_sheet_open: bool,
    watch_stop: Option<StopOf<B>>,
    /// What turns the guest link off, while the hub has one up or coming up.
    guest_stop: Option<GuestStopOf<B>>,
    schedule: Schedule,
    /// The channel the last full status read named, which RDX Host's bundle identifier carries.
    channel: Option<String>,
    workers: Arc<Workers<B>>,
    /// The channel the jobs tell on, kept to be closed and emptied as the pages go.
    heard: async_channel::Receiver<Heard<B>>,
}

/// The channel a full status read named, where `outcome` is the answer to one.
fn status_channel(outcome: &Outcome) -> Option<&str> {
    let (Outcome::Answer(_, answer) | Outcome::StatusRound { answer, .. }) = outcome else {
        return None;
    };
    match answer {
        Ok(Answer::Status(status)) => Some(&status.channel),
        _ => None,
    }
}

impl<B: Bridge> Pages<B> {
    /// The pages, and what their jobs tell, which the caller hands to [`Pages::heard`].
    pub(super) fn new(finders: Finders<B>) -> (Self, async_channel::Receiver<Heard<B>>) {
        let (workers, heard) = Workers::new(finders);
        let pages = Self {
            hub: Hub::with_settings_hosting()
                .with_guest_arming()
                .with_host_arming()
                .with_reset_all_arming(),
            shown: None,
            last: Page::Devices,
            question: None,
            tickets: 0,
            offer: None,
            code_sheet_open: false,
            watch_stop: None,
            guest_stop: None,
            schedule: Schedule::default(),
            channel: None,
            workers,
            heard: heard.clone(),
        };
        (pages, heard)
    }

    pub(super) fn hub(&self) -> &Hub {
        &self.hub
    }

    /// The computer list's word on the local network, as the Welcome's Network step draws it.
    /// True where what the pages draw changed.
    pub(super) fn local_network(
        &mut self,
        read: ListRead,
        access: Option<LocalNetworkAccess>,
    ) -> bool {
        self.hub.set_local_network(read, access)
    }

    /// RDX Host's bundle identifier, of the channel the last status read named, else this
    /// build's own.
    fn host_bundle(&self) -> String {
        let channel = self.channel.as_deref().unwrap_or(rdx_control::CHANNEL);
        format!("dev.panicisreal.rdx.host.{channel}")
    }

    /// What `page` draws at `now`.
    pub(super) fn blocks(&self, now: u64, page: Page) -> Vec<Block> {
        self.hub.set_clock(now);
        self.hub.blocks(page)
    }

    fn page_now(&self) -> Page {
        self.shown.unwrap_or(self.last)
    }

    /// The page on screen now, or none: a page newly shown is read and then followed.
    pub(super) fn show(&mut self, now: u64, page: Option<Page>) -> Effects {
        if page == self.shown {
            return Effects::default();
        }
        self.shown = page;
        if page != Some(Page::ThisPc) {
            self.code_sheet_open = false;
        }
        let mut effects = Effects::changed();
        match page {
            Some(page) => {
                self.last = page;
                self.hub.set_clock(now);
                let jobs = self.hub.opened(page);
                self.absorb(page, jobs, &mut effects);
                self.schedule.follow = Some(now + u64::from(FOLLOW_EVERY_MS));
            }
            None => {
                // Restart Hosting's arm, and a finished restart's result, go with the page; an
                // arm the clock ran out before it went is told.
                self.hub.set_clock(now);
                self.hub.left();
                self.take_told(&mut effects);
                self.schedule.follow = None;
                if let Some(stop) = self.watch_stop.take() {
                    stop.stop();
                }
            }
        }
        self.let_go(&mut effects);
        effects
    }

    /// A control of `page` was used, with what the account fields hold. An act the hub asks
    /// first waits for [`Pages::answer`]; while its question is open every act is refused.
    pub(super) fn act(&mut self, now: u64, page: Page, act: Act, email: &str, code: &str) -> Acted {
        if self.question.is_some() {
            return Acted::Refused;
        }
        // The chrome's one-press prompts would be dead ends here: this hub arms and asks again
        // instead (`ArmResetAll`, then `ConfirmResetAll`; `ArmHost`, then `ConfirmHost`).
        if matches!(act, Act::ResetAllQuality | Act::UpdateHost(_)) {
            return Acted::Refused;
        }
        let Some((message, accept)) = Hub::question(&act) else {
            return Acted::Done(self.perform(now, page, act, email, code));
        };
        self.tickets = self.tickets.wrapping_add(1);
        let ticket = self.tickets;
        self.question = Some(Question {
            ticket,
            page,
            act,
            email: Zeroizing::new(email.to_owned()),
            code: Zeroizing::new(code.to_owned()),
        });
        Acted::Ask {
            ticket,
            message,
            accept,
        }
    }

    /// The question `ticket` was answered: its act is done on the accept, once. An answer to
    /// anything but the question open leaves that question as it was.
    pub(super) fn answer(&mut self, now: u64, ticket: u64, is_accepted: bool) -> Effects {
        let Some(question) = self.question.take_if(|question| question.ticket == ticket) else {
            return Effects::default();
        };
        if !is_accepted {
            return Effects::default();
        }
        let Question {
            page,
            act,
            email,
            code,
            ..
        } = question;
        self.perform(now, page, act, &email, &code)
    }

    fn perform(&mut self, now: u64, page: Page, act: Act, email: &str, code: &str) -> Effects {
        let mut effects = Effects::changed();
        self.hub.set_clock(now);
        let clears: &[Field] = match &act {
            Act::CancelPassword => &[Field::Password, Field::PasswordAgain],
            Act::CancelRename | Act::RenamePairing(_) => &[Field::PairingName],
            _ => &[],
        };
        effects.cleared.extend_from_slice(clears);
        // The sign-in code is sent once and not kept; the email stays for the next code.
        let is_sign_in = matches!(act, Act::SendCode | Act::SignIn);
        let jobs = self.hub.act(page, act, email, code);
        if is_sign_in && !jobs.is_empty() {
            effects.cleared.push(Field::Code);
        }
        self.absorb(page, jobs, &mut effects);
        self.let_go(&mut effects);
        effects
    }

    /// The connection password was typed twice; both fields are emptied whatever comes of it,
    /// also when it is refused because a question is open.
    pub(super) fn set_password(
        &mut self,
        now: u64,
        page: Page,
        first: &str,
        again: &str,
    ) -> Effects {
        let cleared = vec![Field::Password, Field::PasswordAgain];
        if self.question.is_some() {
            return Effects::emptied(cleared);
        }
        self.hub.set_clock(now);
        let mut effects = Effects::changed();
        effects.cleared = cleared;
        let jobs = self.hub.set_password(page, first, again);
        self.absorb(page, jobs, &mut effects);
        self.let_go(&mut effects);
        effects
    }

    /// The name typed for the pairing being renamed; its field is emptied, also when it is
    /// refused because a question is open.
    pub(super) fn set_pairing_name(&mut self, now: u64, name: &str) -> Effects {
        let cleared = vec![Field::PairingName];
        if self.question.is_some() {
            return Effects::emptied(cleared);
        }
        self.hub.set_clock(now);
        let mut effects = Effects::changed();
        effects.cleared = cleared;
        let jobs = self.hub.set_pairing_name(name);
        self.absorb(self.page_now(), jobs, &mut effects);
        self.let_go(&mut effects);
        effects
    }

    pub(super) fn refresh_tailscale_health(&self) {
        let _ = self.workers.refresh_tailscale_health();
    }

    /// What a job's thread told.
    pub(super) fn heard(&mut self, now: u64, heard: Heard<B>) -> Effects {
        match heard {
            Heard::Outcome(outcome) => self.outcome(now, outcome),
            Heard::TailscaleHealth(health) => Effects {
                changed: self.hub.set_tailscale_health(health),
                ..Effects::default()
            },
            Heard::Offer(offer) => {
                let answer = offer.answer().clone();
                if matches!(answer, Answer::PairingCode(_)) {
                    // An older code that was never drawn is withdrawn.
                    if let Some(older) = self.offer.replace(offer) {
                        drop_off_thread(older);
                    }
                } else {
                    // No code to draw: its process is not held, whatever stays on the page.
                    drop_off_thread(offer);
                }
                self.outcome(now, Outcome::Code(Ok(answer)))
            }
            Heard::WatchStop(stop) => {
                // Kept while a page is followed; a watch that began once none was ends at once.
                match self.shown {
                    Some(_) => {
                        if let Some(older) = self.watch_stop.replace(stop) {
                            older.stop();
                        }
                    }
                    None => stop.stop(),
                }
                Effects::default()
            }
            Heard::GuestStop(stop) => {
                // Held while the link is up or coming up; one turned off or ended meanwhile is
                // turned off now.
                if self.hub.has_link() && !self.hub.is_stopping_link() {
                    if let Some(older) = self.guest_stop.replace(stop) {
                        older.stop();
                    }
                } else {
                    stop.stop();
                }
                Effects::default()
            }
        }
    }

    /// The window put a copy on the clipboard.
    pub(super) fn copied(&mut self, now: u64) -> Effects {
        self.outcome(now, Outcome::Copied(true))
    }

    fn outcome(&mut self, now: u64, outcome: Outcome) -> Effects {
        if let Some(channel) = status_channel(&outcome) {
            self.channel = Some(channel.to_owned());
        }
        let page = self.page_now();
        self.hub.set_clock(now);
        let (jobs, changed) = self.hub.outcome_changed(page, outcome);
        let mut effects = Effects {
            changed,
            ..Effects::default()
        };
        self.absorb(page, jobs, &mut effects);
        self.let_go(&mut effects);
        effects
    }

    /// Whether the pairing code sheet is currently open over the window. Closing it withdraws
    /// any pending pairing code and lets go of its offer off the main thread, even if This PC
    /// remains the active page.
    pub(super) fn set_code_sheet_open(&mut self, open: bool) -> Effects {
        if self.code_sheet_open == open {
            return Effects::default();
        }
        self.code_sheet_open = open;
        let mut effects = Effects::default();
        self.let_go(&mut effects);
        effects
    }

    /// This PC painted `code`: the host is told it was delivered, off this thread, where it is
    /// the code on the page and the one offered. Only once: the offer goes with it, and nothing
    /// asks for, extends or renews a code.
    pub(super) fn code_drawn(&mut self, code: &str) {
        let is_on_page = self.code_sheet_open
            && self.shown == Some(Page::ThisPc)
            && self.hub.code().is_some_and(|shown| shown.code == code);
        let is_offered = matches!(
            self.offer.as_ref().map(Offer::answer),
            Some(Answer::PairingCode(offered)) if offered.code == code
        );
        if is_on_page
            && is_offered
            && let Some(offer) = self.offer.take()
        {
            self.workers.shown(offer);
        }
    }

    /// Lets go of a code's offer that nothing will draw: the hub draws no code (hidden, ended,
    /// refused), the code sheet is closed, or This PC is not on screen to draw it. When the
    /// sheet or page is gone, the code goes from the hub too, since the host closes it with
    /// its offer and the sheet must not draw it later as if it were still open.
    fn let_go(&mut self, effects: &mut Effects) {
        let is_drawable =
            self.code_sheet_open && self.hub.code().is_some() && self.shown == Some(Page::ThisPc);
        if is_drawable {
            return;
        }
        if let Some(offer) = self.offer.take() {
            drop_off_thread(offer);
        }
        if self.hub.code().is_some() {
            self.hub.withdraw_code();
            effects.changed = true;
        }
    }

    /// Starts the jobs the hub asked for; what the window does itself goes into `effects`.
    fn absorb(&mut self, page: Page, jobs: Vec<Job>, effects: &mut Effects) {
        for job in jobs {
            match job {
                Job::Ask(request) => {
                    if matches!(
                        request,
                        Request::Host {
                            action: HostAction::PermissionSetup
                        }
                    ) {
                        effects.yields_to = Some(self.host_bundle());
                    }
                    // Tag status asks with status_round (drops superseded follows) and
                    // account-scoped reads with account_gen (drops prior-account answers).
                    let round = match request {
                        Request::Status | Request::QuickStatus { .. } => {
                            Some(self.hub.status_round())
                        }
                        Request::AccountDeviceList | Request::GuestLinks | Request::AccountPlan => {
                            Some(self.hub.account_gen())
                        }
                        _ => None,
                    };
                    if !self.workers.ask(request.clone(), round) {
                        self.apply(
                            page,
                            Outcome::from_ask(round, request, Err(Fault::Failed)),
                            effects,
                        );
                    }
                }
                Job::Code => {
                    if !self.workers.code() {
                        self.apply(page, Outcome::Code(Err(Fault::Failed)), effects);
                    }
                }
                Job::Watch { sign_in_startup } => {
                    if !self.workers.watch(sign_in_startup) {
                        self.apply(page, Outcome::WatchEnded { sign_in_startup }, effects);
                    }
                }
                Job::Guest {
                    seconds,
                    input,
                    audio,
                    mic,
                } => {
                    if !self.workers.guest(seconds, input, audio, mic) {
                        self.apply(page, Outcome::GuestFault(Fault::Failed), effects);
                    }
                }
                Job::StopGuest => {
                    if let Some(stop) = self.guest_stop.take() {
                        stop.stop();
                    }
                }
                Job::Copy(text) => effects.copies.push(text),
                Job::Open(address) => effects.opens.push(address),
                Job::ShowPage(page) => effects.show = Some(page),
                Job::WelcomeSeen => effects.is_welcome_seen = true,
            }
        }
        self.take_told(effects);
    }

    /// Tells the hub `outcome` at once, and starts what follows.
    fn apply(&mut self, page: Page, outcome: Outcome, effects: &mut Effects) {
        let (jobs, changed) = self.hub.outcome_changed(page, outcome);
        effects.changed |= changed;
        self.absorb(page, jobs, effects);
    }

    /// How long from `now` until the runner wants the main thread; None while nothing waits.
    pub(super) fn due(&mut self, now: u64) -> Option<u64> {
        // What the hub times on its own clock is read against `now`.
        self.hub.set_clock(now);
        let is_ticking = self.hub.code().is_some() || self.hub.is_changing();
        if is_ticking && self.schedule.tick.is_none() {
            self.schedule.tick = Some(now + TICK_MS);
        } else if !is_ticking {
            self.schedule.tick = None;
        }
        self.schedule.hold = self.hub.wake_in(now).map(|wait| now + wait);
        let schedule = &self.schedule;
        [schedule.follow, schedule.tick, schedule.hold]
            .into_iter()
            .flatten()
            .min()
            .map(|at| at.saturating_sub(now))
    }

    /// The runner woke at `now`: the page on screen is followed, a code counts down, and a
    /// wait that changes what a page draws is told.
    pub(super) fn woke(&mut self, now: u64) -> Effects {
        let mut effects = Effects::default();
        self.hub.set_clock(now);
        let is_due = |at: Option<u64>| at.is_some_and(|at| at <= now);
        if is_due(self.schedule.follow) {
            self.schedule.follow = Some(now + u64::from(FOLLOW_EVERY_MS));
            if let Some(page) = self.shown {
                let jobs = self.hub.follow(page);
                self.absorb(page, jobs, &mut effects);
            }
        }
        if is_due(self.schedule.tick) {
            self.schedule.tick = Some(now + TICK_MS);
            effects.changed |= self.hub.tick() || self.hub.is_changing();
        }
        if is_due(self.schedule.hold) {
            self.schedule.hold = None;
            effects.changed = true;
        }
        // An arm the clock ran out is told as the hub noticed it, at this wake's clock or in a
        // drawing before it, which asked for this wake (`Hub::wake_in`).
        self.take_told(&mut effects);
        self.let_go(&mut effects);
        effects
    }

    /// What the hub told since the last call goes with `effects`.
    fn take_told(&mut self, effects: &mut Effects) {
        let told = self.hub.take_told();
        effects.changed |= !told.is_empty();
        effects.told.extend(told);
    }
}

impl<B: Bridge> Drop for Pages<B> {
    /// Nothing of the pages outlives them: a held offer is withdrawn off this thread, the watch
    /// stops, the guest link is turned off, and what the jobs told and nobody took is let go
    /// of; a job still running finds the channel closed and lets go of its own.
    fn drop(&mut self) {
        if let Some(offer) = self.offer.take() {
            drop_off_thread(offer);
        }
        if let Some(stop) = self.watch_stop.take() {
            stop.stop();
        }
        if let Some(stop) = self.guest_stop.take() {
            stop.stop();
        }
        self.heard.close();
        while let Ok(heard) = self.heard.try_recv() {
            let_go(heard);
        }
    }
}
