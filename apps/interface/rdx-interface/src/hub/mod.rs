//! The runner of the hub's pages (`rdx_app_chrome::hub::Hub`: This PC, the pairing code,
//! Guest Links, Account, Settings and the Welcome) inside the GPUI interface. It is one entity the home
//! window keeps: a page tells it what is on screen and what was used, and asks it what to draw
//! ([`HubRunner::blocks`]); it carries out the hub's jobs and says what the window does about
//! them as [`HubEvent`]s. It never switches pages itself.
//!
//! Every call returns at once. A job that asks `rdx` runs on a thread of its own
//! ([`work`]), whose outcome comes back on one channel to a task on the main thread; the rules
//! (which question an answer is for, when a code's offer is told or let go of, what is
//! followed) are plain Rust in [`pages`]. No lock or borrow is held across a call that blocks,
//! a thread's start, a process's end or an emitted event.
//!
//! The hub asks twice before it creates, turns off or revokes a guest link
//! (`Hub::with_guest_arming`). A guest link (`Job::Guest`) runs on a thread of its own for as
//! long as it lives, telling its stop first and then its events; the pages hold the stop, use
//! it for `Job::StopGuest`, and turn the link off as the runner goes. A link whose thread could
//! not be made is answered as one that could not start.
//!
//! A development build launched with the `host-standin` fault asks a stand-in host instead of
//! `rdx` (`standin`), which starts no program; a build without the `development` feature has
//! no stand-in at all.

mod pages;
#[cfg(feature = "development")]
mod standin;
mod work;

use crate::appearance::Appearance;
use crate::faults::Faults;
use crate::host_focus;
use crate::prefs_writer::PrefSave;
use gpui::{ClipboardItem, Context, EventEmitter, PromptButton, PromptLevel, Task, Window};
use pages::{Acted, Effects, Pages};
use rdx_app_chrome::hub::{Act, Block, Field, Hub, Page, Toast};
use rdx_viewer_core::facade::{ListRead, LocalNetworkAccess};
use std::time::{Duration, Instant};

/// What the jobs ask: in-process `rdx-ops`, or in a development build the stand-in host.
#[cfg(not(feature = "development"))]
type Live = rdx_ops::ops_client::OpsClient;
#[cfg(feature = "development")]
use standin::Live;

/// How the jobs find what they ask, as the launch's faults say.
#[cfg(not(feature = "development"))]
fn find(
    _faults: Faults,
) -> impl Fn() -> Result<Live, rdx_control::app_bridge::Fault> + Clone + Send + Sync {
    || Ok(rdx_ops::ops_client::OpsClient::new())
}

#[cfg(feature = "development")]
fn find(
    faults: Faults,
) -> impl Fn() -> Result<Live, rdx_control::app_bridge::Fault> + Clone + Send + Sync {
    standin::find(faults.host_standin())
}

/// How long the in-process codec query is given to say which codecs this computer decodes. Until
/// it answers, or when it does not in time, the codec menu offers H.264 alone.
const CODECS_WITHIN: Duration = Duration::from_secs(10);

/// Asks which codecs this computer decodes (`Request::DecodableCodecs`, the list
/// `rdx viewer codec` gives), through what the hub's jobs ask: in-process `rdx-ops`, or in a
/// development build launched with `host-standin` the stand-in, and as they do under the
/// development faults (`hub-failed` and `hub-slow` reach it too). Blocks for at most
/// [`CODECS_WITHIN`], so never call it on the main thread.
pub fn ask_codecs(
    faults: Faults,
) -> Result<rdx_control::app_bridge::Answer, rdx_control::app_bridge::Fault> {
    let request = rdx_control::app_bridge::Request::DecodableCodecs;
    (work::finders(faults, find(faults)).every)()
        .and_then(|bridge| work::Bridge::ask_within(&bridge, &request, CODECS_WITHIN))
}

/// What the runner tells the home window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HubEvent {
    /// Show this page.
    ShowPage(Page),
    /// HOST-SUPPLIED: its text may quote a host's or `rdx`'s words. Shown as text only, on the
    /// line of the place on screen (`crate::told::route`), in its mark and its live class.
    Toast(Toast),
    /// Empty these fields: the hub has let go of what they held.
    ClearFields(Vec<Field>),
    /// The Welcome was finished: told at once, in the same turn as the press of Done, so the
    /// window closes it before the hub's next drawing (which shows its first step again). Its
    /// preference is saved meanwhile, off the main thread.
    WelcomeSeen,
    /// A control of a page was used (a hub act, a password or a pairing name saved): what the
    /// window told before it goes. Told before the pages act, so a toast the same call tells
    /// comes after it.
    Pressed,
}

pub struct HubRunner {
    pages: Pages<Live>,
    /// The pages' clock starts here.
    started: Instant,
    /// The next wake the pages asked for: when, and the timer that brings it.
    timer: Option<(u64, Task<()>)>,
    /// The answer of the question that is open.
    prompt: Option<Task<()>>,
    _listen: Task<()>,
}

impl EventEmitter<HubEvent> for HubRunner {}

impl HubRunner {
    pub fn new(faults: Faults, cx: &mut Context<Self>) -> Self {
        let (pages, heard) = Pages::new(work::finders(faults, find(faults)));
        let listen = cx.spawn(async move |runner, cx| {
            while let Ok(heard) = heard.recv().await {
                let mut told = Some(heard);
                let applied = runner.update(cx, |runner, cx| {
                    if let Some(heard) = told.take() {
                        let effects = runner.pages.heard(runner.now(), heard);
                        runner.carry(effects, cx);
                    }
                });
                if applied.is_err() {
                    if let Some(heard) = told {
                        work::let_go(heard);
                    }
                    break;
                }
            }
        });
        Self {
            pages,
            started: Instant::now(),
            timer: None,
            prompt: None,
            _listen: listen,
        }
    }

    pub fn hub(&self) -> &Hub {
        self.pages.hub()
    }

    /// The hub with its clock set to now, for what it says by the clock: Restart Hosting's view
    /// and whether it may be armed, and the waits of the reads a page draws.
    pub fn hub_now(&self) -> &Hub {
        let hub = self.pages.hub();
        hub.set_clock(self.now());
        hub
    }

    /// Milliseconds since the runner started.
    pub fn now(&self) -> u64 {
        u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    /// What `page` draws now, with the hub's clock set first.
    pub fn blocks(&self, page: Page) -> Vec<Block> {
        self.pages.blocks(self.now(), page)
    }

    /// What the surface of `page` draws now: Computers' host block for the Computers page,
    /// else the page's blocks.
    pub fn surface_blocks(&self, page: Page) -> Vec<Block> {
        match page {
            Page::Devices => self.hub_now().host_blocks(),
            _ => self.blocks(page),
        }
    }

    /// The page on screen changed (None: none is). A page newly shown is read and followed
    /// while it stays; with none, the watch of the host stops.
    pub fn show(&mut self, page: Option<Page>, cx: &mut Context<Self>) {
        let effects = self.pages.show(self.now(), page);
        self.carry(effects, cx);
    }

    /// A control of `page` was used, with what the account's email and code fields hold. An
    /// act the hub asks first is asked in a native prompt and done only on its accept; while
    /// that question is open, every other act is refused.
    pub fn act(
        &mut self,
        page: Page,
        act: Act,
        email: &str,
        code: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.emit(HubEvent::Pressed);
        match self.pages.act(self.now(), page, act, email, code) {
            Acted::Done(effects) => self.carry(effects, cx),
            Acted::Refused => {}
            Acted::Ask {
                ticket,
                message,
                accept,
            } => self.ask(ticket, &message, accept, window, cx),
        }
    }

    fn ask(
        &mut self,
        ticket: u64,
        message: &str,
        accept: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The hub's question is its title and body, a blank line apart.
        let (title, detail) = match message.split_once("\n\n") {
            Some((title, body)) => (title, Some(body)),
            None => (message, None),
        };
        let answers = [
            PromptButton::Ok(accept.into()),
            PromptButton::Cancel(rdx_words::app::CANCEL.into()),
        ];
        let reply = window.prompt(PromptLevel::Warning, title, detail, &answers, cx);
        self.prompt = Some(cx.spawn(async move |runner, cx| {
            // A prompt that went without an answer (its window closed) is not accepted.
            let is_accepted = matches!(reply.await, Ok(0));
            let _gone = runner.update(cx, |runner, cx| {
                let effects = runner.pages.answer(runner.now(), ticket, is_accepted);
                runner.carry(effects, cx);
            });
        }));
    }

    /// The connection password typed twice; both fields are emptied.
    pub fn set_password(&mut self, page: Page, first: &str, again: &str, cx: &mut Context<Self>) {
        cx.emit(HubEvent::Pressed);
        let effects = self.pages.set_password(self.now(), page, first, again);
        self.carry(effects, cx);
    }

    /// The name typed for the pairing being renamed; its field is emptied.
    pub fn set_pairing_name(&mut self, name: &str, cx: &mut Context<Self>) {
        cx.emit(HubEvent::Pressed);
        let effects = self.pages.set_pairing_name(self.now(), name);
        self.carry(effects, cx);
    }

    /// What the computer list says of the local network: whether a pass has read it, and what
    /// macOS answered where the person has something to do. The Welcome's Network step draws
    /// it, so a window is told only where that changed.
    pub fn local_network(
        &mut self,
        read: ListRead,
        access: Option<LocalNetworkAccess>,
        cx: &mut Context<Self>,
    ) {
        if self.pages.local_network(read, access) {
            cx.notify();
        }
    }

    pub fn refresh_tailscale_health(&self) {
        self.pages.refresh_tailscale_health();
    }

    /// Whether the pairing code sheet is open over the window: closing it withdraws any
    /// in-flight or shown pairing code even when This PC remains the active page.
    pub fn set_code_sheet_open(&mut self, open: bool, cx: &mut Context<Self>) {
        let effects = self.pages.set_code_sheet_open(open);
        self.carry(effects, cx);
    }

    /// The pairing code `code` on screen was painted: the host is told it was delivered, once,
    /// off the main thread.
    pub fn code_drawn(&mut self, code: &str, cx: &mut Context<Self>) {
        self.pages.code_drawn(code);
        self.schedule(cx);
    }

    /// Carries out what a call of the pages asked for, then sets the next wake.
    fn carry(&mut self, mut effects: Effects, cx: &mut Context<Self>) {
        // First: the ask is on its thread already, but asking `rdx` and the host showing its
        // window take far longer than this turn, and the window comes forward only if the yield
        // came before it.
        if let Some(bundle) = effects.yields_to.take() {
            host_focus::yield_to(&bundle);
        }
        for text in std::mem::take(&mut effects.copies) {
            cx.write_to_clipboard(ClipboardItem::new_string(String::from(text.as_str())));
            effects.merge(self.pages.copied(self.now()));
        }
        for address in effects.opens {
            cx.open_url(address);
        }
        if !effects.cleared.is_empty() {
            cx.emit(HubEvent::ClearFields(effects.cleared));
        }
        for toast in effects.told {
            cx.emit(HubEvent::Toast(toast));
        }
        if effects.is_welcome_seen {
            cx.emit(HubEvent::WelcomeSeen);
            // Saved by the interface's one preferences writer, off the main thread; a save
            // that failed is said on standard error, and the Welcome is finished either way.
            cx.global::<Appearance>()
                .writer()
                .save(PrefSave::WelcomeShown);
        }
        if let Some(page) = effects.show {
            cx.emit(HubEvent::ShowPage(page));
        }
        if effects.changed {
            cx.notify();
        }
        self.schedule(cx);
    }

    /// Sets a timer for the pages' next wake; an earlier one pending is kept.
    fn schedule(&mut self, cx: &mut Context<Self>) {
        let now = self.now();
        let Some(wait) = self.pages.due(now) else {
            self.timer = None;
            return;
        };
        let at = now.saturating_add(wait);
        if matches!(&self.timer, Some((pending, _)) if *pending > now && *pending <= at) {
            return;
        }
        let task = cx.spawn(async move |runner, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(wait))
                .await;
            let _gone = runner.update(cx, |runner, cx| {
                runner.timer = None;
                let effects = runner.pages.woke(runner.now());
                runner.carry(effects, cx);
            });
        });
        self.timer = Some((at, task));
    }
}

#[cfg(test)]
mod tests;
