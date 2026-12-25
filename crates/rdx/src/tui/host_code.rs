//! The Host tab's one-time pairing code: asking the running host for a fresh code, showing it
//! in a card, and closing the card when it is dismissed or expires. Every platform asks its
//! background host, or the host this interface started (`foreground`) under that host's lease.
//! A Windows background host gives a renewal only to a command that runs with its rights
//! (`rdx_control::invitation::granted`).
//!
//! The code travels from the host's private control connection into a zeroizing `SecretCode`
//! and is drawn straight from those bytes. It is never printed, logged, put in a notice or in
//! a `String`; ratatui's frame buffer necessarily copies the drawn glyphs, which is acceptable
//! because they only go to the person's own screen.
#![cfg_attr(
    not(any(
        target_os = "macos",
        target_os = "linux",
        all(target_os = "windows", feature = "windows-host-catalog")
    )),
    allow(dead_code)
)]
use super::app::Effect;
use super::foreground;
use super::host_status::{HostInfo, HostMode, HostStatus};
use super::host_words;
use super::model::Tone;
use super::overlays::is_busy;
use super::session::{SecretCode, SecretQr};
use super::state::{Overlay, Reload, RunningCommand, ShownAnswer, State};
use super::ui::layout;
use crate::discovery::safe_text;
use ratatui::crossterm::event::KeyCode;
use ratatui::layout::Size;
#[cfg(any(
    target_os = "macos",
    target_os = "linux",
    all(target_os = "windows", feature = "windows-host-catalog")
))]
use rdx_control::invitation::qr::TailscaleRoute;
use std::sync::mpsc::Sender;
use std::time::Duration;

/// What the notice strip calls the request while it runs.
const LABEL: &str = "host code";

pub const NOT_HOSTING: &str = "Not hosting. Start hosting first.";
pub(super) const CHECKING: &str = "Still checking the host. Try again in a moment.";
pub(super) const UNREADABLE: &str = "The host could not be read just now. Try again in a moment.";
/// A macOS or Linux host in a terminal gives a code only under its lease, and its terminal
/// asks for a new one at Enter.
#[cfg(any(target_os = "macos", target_os = "linux"))]
const TERMINAL_HOST: &str = "This host runs in a terminal; its pairing code is shown there. Press Enter in that terminal for a new one.";
/// A Windows build without a host catalog has no `c`, and no host of its own to ask.
#[cfg(all(target_os = "windows", not(feature = "windows-host-catalog")))]
const BACKGROUND_HOST: &str = "This host runs in the background, which cannot show a new code on Windows. Stop it (x), press h to host from here, then c.";
#[cfg(target_os = "windows")]
const OTHER_OWNER: &str =
    "Another terminal or interface owns this host; ask for its pairing code there.";
const NO_LAN: &str = "This host has no LAN address to pair on, so it cannot issue a code.";
const MODE_UNKNOWN: &str = "The host's state could not be read. Try again.";
pub const STOPPING: &str = "The host is stopping.";
const UNCHANGED: &str = "The host did not issue a new pairing code.";
const EXPIRED: &str = "The pairing code expired.";
const NOT_SHOWN: &str = "The pairing code was not shown. Request a new one from the Host tab.";
const RENEWAL_FAILED: &str =
    "The pairing code could not be renewed, so its card was closed. Asking the host again.";
const HIDDEN_FOR_PROMPT: &str = "Pairing code hidden because a connection needs your input.";
const HIDDEN_FOR_QUIT: &str = "Pairing code hidden by the quit question. Request a new one from the Host tab to show a code again.";
/// How long the worker waits for the interface to say whether the card was drawn. Well under
/// the 5 s the host waits for its acknowledgement.
#[cfg(any(
    target_os = "macos",
    target_os = "linux",
    all(target_os = "windows", feature = "windows-host-catalog")
))]
const SHOWN_WAIT: Duration = Duration::from_secs(3);
/// Whether this build has a host it can ask for a code.
const CAN_ASK: bool = cfg!(any(
    target_os = "macos",
    target_os = "linux",
    all(target_os = "windows", feature = "windows-host-catalog")
));

/// Why a host kept alive this way cannot be asked for a code from here; None when it can.
pub(super) fn refusal(mode: HostMode) -> Option<&'static str> {
    match mode {
        HostMode::Stopping => Some(STOPPING),
        HostMode::Unknown => Some(MODE_UNKNOWN),
        #[cfg(any(
            target_os = "macos",
            target_os = "linux",
            all(target_os = "windows", feature = "windows-host-catalog")
        ))]
        HostMode::Native => None,
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        HostMode::Terminal => Some(TERMINAL_HOST),
        #[cfg(all(target_os = "windows", not(feature = "windows-host-catalog")))]
        HostMode::Native => Some(BACKGROUND_HOST),
        #[cfg(target_os = "windows")]
        HostMode::Terminal => Some(OTHER_OWNER),
        HostMode::Interface => None,
    }
}

/// The instance to ask, or the reason no code can be asked for now. Each reason is the true
/// state of the host, never a guess.
pub(super) fn target(state: &State) -> Result<String, String> {
    let info: &HostInfo = match &state.host {
        HostStatus::Hosting(info) => info,
        HostStatus::NotHosting => return Err(NOT_HOSTING.into()),
        HostStatus::Checking => return Err(CHECKING.into()),
        HostStatus::Unreachable(_) => return Err(UNREADABLE.into()),
    };
    if let Some(reason) = refusal(info.mode) {
        return Err(reason.into());
    }
    if !info.is_pairing_usable {
        return Err(format!(
            "This host cannot issue a pairing code now (pairing: {}).",
            host_words::pairing(info.pairing).0.to_lowercase()
        ));
    }
    if !info.has_lan_endpoint {
        return Err(NO_LAN.into());
    }
    Ok(info.instance().to_owned())
}

/// Whether the Host tab's note about no code having been requested is true and useful: a
/// background host runs and no card shows a code. That host must also be able to issue one,
/// since the note names the key that asks. A Windows build that cannot host shows it always,
/// as its standing explanation.
pub fn should_note_no_code(state: &State) -> bool {
    if !CAN_ASK {
        return true;
    }
    let is_card_open = matches!(state.overlay, Some(Overlay::HostCode { .. }));
    let is_background = matches!(
        &state.host,
        HostStatus::Hosting(info) if info.mode == HostMode::Native && info.is_pairing_usable
    );
    is_background && !is_card_open
}

/// Whether `c` would start a request, for the Host tab's keys. Free of side effects. A host
/// this interface started is asked beside a running command, so only its own request holds it
/// back; while it starts or stops it is not asked, although it may already answer a read.
pub fn can_request(state: &State) -> bool {
    let is_own = state.foreground.is_hosting();
    let is_settled = is_own || !state.foreground.is_owned();
    let is_worker_free = state.running.is_none() || is_own;
    let is_free = is_settled && is_worker_free && !state.own_code.is_in_flight;
    CAN_ASK && is_free && target(state).is_ok()
}

/// The `c` key and `/host code`: the code-free QR code of a host on Tailscale alone
/// (`tailscale_qr`), and otherwise a pairing code.
pub fn on_code_key(state: &mut State) -> Vec<Effect> {
    match super::tailscale_qr::target(state) {
        Some(instance) => super::tailscale_qr::request(instance),
        None => request(state),
    }
}

/// A request for a pairing code: one at a time, and only for a host that can answer.
pub fn request(state: &mut State) -> Vec<Effect> {
    if state.foreground.is_owned() {
        return foreground::ask_code(state);
    }
    if is_busy(state) {
        return Vec::new();
    }
    match target(state) {
        // A request made of a host this interface started can outlive its hand-over to the
        // background. The host answers one at a time, and that answer would be taken for
        // this request's.
        Ok(_) if state.own_code.is_in_flight => {
            state.notify(foreground::CODE_ON_ITS_WAY, Tone::Warn);
            Vec::new()
        }
        Ok(instance) => {
            state.running = Some(RunningCommand {
                label: LABEL.into(),
                reload: Reload::Nothing,
            });
            vec![Effect::RequestHostCode { instance }]
        }
        Err(reason) => {
            state.notify(reason, Tone::Warn);
            Vec::new()
        }
    }
}

fn finish_request(state: &mut State) {
    if state.running.as_ref().is_some_and(|run| run.label == LABEL) {
        state.running = None;
    }
}

/// A code the host issued, as the worker hands it to the interface.
#[derive(Debug)]
pub struct Issue {
    pub code: Box<SecretCode>,
    /// The same invitation as a QR code, where the card can draw one.
    pub qr: Option<Box<SecretQr>>,
    pub lan_address: String,
    pub expires_in: Duration,
    pub shown: Sender<bool>,
}

/// Opens the card, unless the person left or an overlay that must be answered is open. A
/// refusal is answered false on `shown` at once. An opened card keeps `shown` and answers true
/// only in `after_draw`, because only a true answer lets the worker acknowledge the code to the
/// host. A dropped code is zeroized, and the host closes its pairing window when it is not
/// acknowledged.
pub fn issued(state: &mut State, issue: Issue) {
    let is_own = foreground::take_code_request(state);
    finish_request(state);
    // A code of this interface's own host is void once that host has stopped, and unwanted
    // once the person closed its card: neither is shown, and the worker says nothing more.
    let is_void = is_own && !foreground::wants_code(state);
    if state.is_shutting_down() || state.should_quit || is_void {
        let _ = issue.shown.send(false);
        return;
    }
    if !can_show(state, is_own) {
        state.notify(NOT_SHOWN, Tone::Warn);
        let _ = issue.shown.send(false);
        return;
    }
    // The single-use window is worth more than a help page, the log or half-typed palette input,
    // so those give way; closing the card does not bring them back.
    state.overlay = Some(Overlay::HostCode {
        code: issue.code,
        lan_address: issue.lan_address,
        expires_at: state.now + issue.expires_in,
        shown: ShownAnswer(Some(issue.shown)),
        is_own,
        qr: issue.qr,
        shows_qr: state.shows_qr,
    });
    foreground::code_opened(state);
}

/// Runs after each frame that reached the terminal, and tells the worker that the card was
/// shown once a frame held it. Storing the card is not enough: a message later in the same
/// batch (a join that needs its code, a quit) can close it before anything is drawn, and the
/// host must not hear that such a code was shown.
pub fn after_draw(state: &mut State, drawn: Size) {
    // A terminal below the minimum size draws only its size notice or a clipped card, so the
    // card is still unseen. The frame is sized by the real terminal and can be smaller than
    // `state.size` until the resize event is handled, so both are checked.
    if state.is_too_small() || layout::is_too_small(drawn) {
        return;
    }
    let Some(Overlay::HostCode { shown, .. }) = &mut state.overlay else {
        return;
    };
    let Some(answer) = shown.0.take() else {
        return;
    };
    // A send that fails means the worker stopped waiting, so the host has already dropped the
    // code: the card must not go on showing it. The worker's own failure message says why.
    if answer.send(true).is_err() {
        state.overlay = None;
    }
}

/// Whether a code card can take the screen: nothing is open, or only an overlay that is
/// harmless to lose. A card that asks a question and the pairing-code prompt are never
/// replaced. The hosts listening found are harmless to lose: nobody asked for that card, a
/// code was asked for, and the hosts are offered again. Another code card is replaced only by
/// its `renewal`, the code that the same host issued in its place: the earlier one is void.
pub(super) fn can_show(state: &State, renewal: bool) -> bool {
    match state.overlay {
        None | Some(Overlay::Help | Overlay::Log(_) | Overlay::Palette(_) | Overlay::Picker(_)) => {
            true
        }
        Some(Overlay::HostCode { .. }) => renewal,
        Some(_) => false,
    }
}

pub fn unchanged(state: &mut State) {
    finish_request(state);
    if foreground::code_failed(state, UNCHANGED, false) {
        return;
    }
    state.notify(UNCHANGED, Tone::Warn);
}

/// A failure after the card opened (the host could not be told it was shown, or no frame showed
/// it in time) also closes the card, so it never counts down a code the host no longer holds.
/// The request is over by then, so the card itself says whose host it was.
pub fn failed(state: &mut State, error: &str) {
    finish_request(state);
    let closed = match state.overlay {
        Some(Overlay::HostCode { is_own, .. }) => Some(is_own),
        _ => None,
    };
    let had_card = closed.is_some();
    if had_card {
        state.overlay = None;
    }
    // The card is opened again by the retry; until then nothing else says why it went.
    if had_card && foreground::wants_code(state) {
        state.notify(RENEWAL_FAILED, Tone::Warn);
    }
    if foreground::code_failed(state, error, closed == Some(true)) {
        return;
    }
    state.notify(
        format!("Could not get a pairing code: {}", safe_text(error)),
        Tone::Bad,
    );
}

/// A connection that needs its pairing code takes the screen: an open card is closed, and the
/// person is told why. A card that no frame showed yet was never acknowledged, so its code is
/// void and the notice says that instead.
pub fn hide_for_prompt(state: &mut State) {
    hide(state, HIDDEN_FOR_PROMPT);
}

/// The quit question takes the screen the same way, and is as open about it: without the
/// notice the person could cancel the quit and find the code gone, or void, unexplained.
pub fn hide_for_quit(state: &mut State) {
    hide(state, HIDDEN_FOR_QUIT);
}

fn hide(state: &mut State, seen_reason: &'static str) {
    let reason = match &state.overlay {
        Some(card @ Overlay::HostCode { .. }) if is_unseen(card) => NOT_SHOWN,
        Some(Overlay::HostCode { .. }) => seen_reason,
        _ => return,
    };
    state.overlay = None;
    foreground::code_dismissed(state);
    state.notify(reason, Tone::Warn);
}

/// The code on the card was used, or one it replaced was: the card gives way to the question
/// of what to call the computer that paired. Nothing was asked of the person about the code,
/// so none is asked for again until `c`; a renewed code that was on the card stays good on
/// the host until it expires.
pub fn close_for_naming(state: &mut State) {
    if matches!(state.overlay, Some(Overlay::HostCode { .. })) {
        state.overlay = None;
        foreground::code_dismissed(state);
    }
}

/// Whether the card still owes the worker its answer: no frame has shown it, so dropping it
/// leaves the host unacknowledged and the code void.
fn is_unseen(card: &Overlay) -> bool {
    matches!(card, Overlay::HostCode { shown, .. } if shown.0.is_some())
}

/// A key while the card is open. Esc and Enter close it, `q` switches between the join
/// command and the QR code, and every other key leaves it as it is. A key queued before the
/// card's first frame (meant for the overlay the card replaced) can close a card nobody saw,
/// and the worker stays silent about that, so the notice is given here.
pub fn on_key(state: &mut State, mut card: Overlay, code: KeyCode) {
    if !matches!(code, KeyCode::Esc | KeyCode::Enter) {
        if code == KeyCode::Char('q') {
            toggle_qr(state, &mut card);
        }
        state.overlay = Some(card);
        return;
    }
    foreground::code_dismissed(state);
    if is_unseen(&card) {
        state.notify(NOT_SHOWN, Tone::Warn);
    }
}

/// The choice is remembered for the cards that follow, which renew this one.
fn toggle_qr(state: &mut State, card: &mut Overlay) {
    if let Overlay::HostCode {
        qr: Some(_),
        shows_qr,
        ..
    } = card
    {
        *shows_qr = !*shows_qr;
        state.shows_qr = *shows_qr;
    }
}

/// Closes the card once the code has expired, so it never shows a code the host no longer takes.
pub fn on_tick(state: &mut State) {
    let is_expired = matches!(
        &state.overlay,
        Some(Overlay::HostCode { expires_at, .. }) if state.now >= *expires_at
    );
    if is_expired {
        state.overlay = None;
        state.notify(EXPIRED, Tone::Warn);
    }
}

/// The worker's job: asks the host for a renewed code and offers it to the interface as
/// `Msg::HostCode`. Blocks for up to ~20 s while the host answers. Returns the message that
/// reports anything but a code that is now on screen; None when the card was drawn, or when the
/// interface dropped the code and said so in its own notice where there was something to say.
/// A Linux host in a terminal answers only `proof`, the lease of the host this interface
/// started; a Linux background host, like a macOS one, is asked without one.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn issue(
    owned: &std::sync::Mutex<foreground::Owned>,
    instance: &str,
    messages: &Sender<super::app::Msg>,
) -> Option<super::app::Msg> {
    use super::app::Msg;
    // The lock is released before the host is asked: the hosting thread needs it too.
    let proof = owned
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .proof_for(instance);
    fetch(instance, proof, messages)
        .unwrap_or_else(|error| Some(Msg::HostCodeFailed(error.to_string())))
}

/// What the interface did with an offered code.
#[cfg(any(
    target_os = "macos",
    target_os = "linux",
    all(target_os = "windows", feature = "windows-host-catalog")
))]
#[derive(Debug, PartialEq, Eq)]
enum Answer {
    /// A frame that shows the card was drawn.
    Shown,
    /// The interface dropped the code, or left before answering.
    Dropped,
    /// No answer came in time.
    TimedOut,
}

/// Posts the code to the interface and waits for its answer. The code travels in a boxed
/// zeroizing buffer and is never copied into a message or an error.
#[cfg(any(
    target_os = "macos",
    target_os = "linux",
    all(target_os = "windows", feature = "windows-host-catalog")
))]
fn offer(
    invitation: &rdx_control::invitation::Invitation,
    route: Option<TailscaleRoute>,
    messages: &Sender<super::app::Msg>,
    wait: Duration,
) -> std::io::Result<Answer> {
    use super::app::Msg;
    use rdx_control::client_owner::wire::PairingCode;
    use std::sync::mpsc::{self, RecvTimeoutError};
    let code = Box::new(SecretCode(PairingCode::parse(&invitation.code)?));
    let (shown, answer) = mpsc::channel();
    messages
        .send(Msg::HostCode(Issue {
            code,
            qr: qr_of(invitation, route),
            lan_address: invitation.address.ip().to_string(),
            expires_in: Duration::from_secs(u64::from(invitation.expires_after_seconds)),
            shown,
        }))
        .map_err(|_| std::io::Error::other("the interface has already closed"))?;
    Ok(match answer.recv_timeout(wait) {
        Ok(true) => Answer::Shown,
        Ok(false) | Err(RecvTimeoutError::Disconnected) => Answer::Dropped,
        Err(RecvTimeoutError::Timeout) => Answer::TimedOut,
    })
}

/// The invitation as the QR code `rdx host --qr` prints, with the Tailscale route its host
/// reported. An invitation that cannot be drawn as one still has its code.
#[cfg(any(
    target_os = "macos",
    target_os = "linux",
    all(target_os = "windows", feature = "windows-host-catalog")
))]
fn qr_of(
    invitation: &rdx_control::invitation::Invitation,
    route: Option<TailscaleRoute>,
) -> Option<Box<SecretQr>> {
    let qr = crate::host_qr::invitation_qr(invitation, route).ok()?;
    Some(Box::new(SecretQr(qr)))
}

/// How long the worker waits for the host's report of where it listens.
#[cfg(any(
    target_os = "macos",
    target_os = "linux",
    all(target_os = "windows", feature = "windows-host-catalog")
))]
const ROUTE_READ: Duration = Duration::from_secs(2);

/// The Tailscale route a code's QR names, from the report of the host that answers with
/// `instance` (spec §1), read before the host is asked for the code so that the time its
/// acknowledgement waits is not spent on it. None where the host reports none, cannot be
/// read, does not listen, or another host answers; this computer's name is looked up only
/// for a route.
#[cfg(any(
    target_os = "macos",
    target_os = "linux",
    all(target_os = "windows", feature = "windows-host-catalog")
))]
pub(crate) fn reported_route(instance: &str) -> Option<TailscaleRoute> {
    let (reported, snapshot) = read_report()?;
    let endpoints = route_endpoints(instance, &reported, &snapshot);
    crate::host_qr::route(endpoints, || None)?;
    let this = crate::host_banner::this_device();
    crate::host_qr::route(endpoints, || this.as_ref())
}

/// The endpoints of a report that a code's QR takes its route from: those of the host that
/// answers with `instance` while it listens (`host_qr::listening_endpoints`, as in the CLI),
/// and none from another host's report.
#[cfg(any(
    target_os = "macos",
    target_os = "linux",
    all(target_os = "windows", feature = "windows-host-catalog")
))]
fn route_endpoints<'a>(
    instance: &str,
    reported: &str,
    snapshot: &'a rdx_control::HostSnapshot,
) -> &'a [rdx_control::HostEndpoint] {
    if reported == instance {
        crate::host_qr::listening_endpoints(snapshot)
    } else {
        &[]
    }
}

/// The running host's report, and the instance it answered with.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(super) fn read_report() -> Option<(String, rdx_control::HostSnapshot)> {
    use rdx_control::{connect_host, read_socket, socket_timeout, write, Message};
    let mut stream = connect_host().ok()?;
    socket_timeout(&stream, ROUTE_READ).ok()?;
    write(&mut stream, Message::Inspect {}).ok()?;
    match read_socket(&mut stream, ROUTE_READ).ok()? {
        Message::HostState { instance, snapshot } => Some((instance.to_string(), snapshot)),
        _ => None,
    }
}

#[cfg(all(target_os = "windows", feature = "windows-host-catalog"))]
pub(super) fn read_report() -> Option<(String, rdx_control::HostSnapshot)> {
    let mut client = rdx_control::WindowsHostClient::connect().ok()?;
    let observed = client.inspect(ROUTE_READ).ok()?;
    Some((observed.instance.to_string(), observed.snapshot))
}

/// The host is told the code was delivered only after the interface answered that it drew its
/// card, so a code nobody can see is never acknowledged: the host then closes its pairing
/// window. A background host is asked without proof of a lease; the host this interface
/// started takes `proof`, and a renewal is what it issues at any time, also as its first code.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn fetch(
    instance: &str,
    proof: Option<String>,
    messages: &Sender<super::app::Msg>,
) -> std::io::Result<Option<super::app::Msg>> {
    use super::app::Msg;
    use crate::host_invitation::{self, Delivery};
    use rdx_control::invitation::Mode;
    let route = reported_route(instance);
    let pending = host_invitation::request(instance, proof, Mode::Renew)?;
    let mut answer = Answer::Dropped;
    let delivery = pending.deliver(|invitation| {
        answer = offer(invitation, route, messages, SHOWN_WAIT)?;
        Ok(answer == Answer::Shown)
    })?;
    Ok(match delivery {
        Delivery::Delivered => None,
        Delivery::Unchanged => Some(Msg::HostCodeUnchanged),
        Delivery::NotShown => not_shown(answer),
    })
}

/// What to report for a code the host issued and the interface did not show.
#[cfg(any(
    target_os = "macos",
    target_os = "linux",
    all(target_os = "windows", feature = "windows-host-catalog")
))]
fn not_shown(answer: Answer) -> Option<super::app::Msg> {
    match answer {
        Answer::TimedOut => Some(super::app::Msg::HostCodeFailed(
            "the interface did not show the code in time".into(),
        )),
        // The interface has already said why, or has left.
        Answer::Shown | Answer::Dropped => None,
    }
}

/// The Windows worker's job: the host this interface started is asked under its lease, and a
/// background host without one, which gives a renewal to a command with its rights. Returns
/// what `issue` returns.
#[cfg(all(target_os = "windows", feature = "windows-host-catalog"))]
pub fn issue_owned(
    owned: &std::sync::Mutex<crate::windows_host::Owned>,
    instance: &str,
    messages: &Sender<super::app::Msg>,
) -> Option<super::app::Msg> {
    use super::app::Msg;
    fetch_owned(owned, instance, messages)
        .unwrap_or_else(|error| Some(Msg::HostCodeFailed(error.to_string())))
}

/// What the host would not tell a renewal of whether its last code was used up.
#[cfg(any(
    target_os = "macos",
    target_os = "linux",
    all(target_os = "windows", feature = "windows-host-catalog")
))]
const LIMIT_UNKNOWN: &str = "the host did not say whether its last pairing code was used up";

/// The worker's job for a renewal the interface makes by itself: the host `instance` is first
/// asked whether its last code took no more starts, and `issue` asks for the new code only if
/// it did not. A host that gives no answer, also one that closes the question unanswered, is
/// asked for no code, and the request is retried as a failed one is.
#[cfg(any(
    target_os = "macos",
    target_os = "linux",
    all(target_os = "windows", feature = "windows-host-catalog")
))]
pub fn renew(
    instance: &str,
    issue: impl FnOnce() -> Option<super::app::Msg>,
) -> Option<super::app::Msg> {
    use super::app::Msg;
    use rdx_control::LimitAnswer;
    let Ok(asked) = instance.parse::<rdx_control::HostInstance>() else {
        return Some(Msg::HostCodeFailed(LIMIT_UNKNOWN.into()));
    };
    match rdx_control::pairing_limit_on_running_host(&asked) {
        LimitAnswer::Limited(limit) => Some(Msg::HostCodeLimited(limit)),
        LimitAnswer::Unlimited => issue(),
        LimitAnswer::Failed => Some(Msg::HostCodeFailed(LIMIT_UNKNOWN.into())),
    }
}

/// As on macOS, the host hears that the code was delivered only after the card was drawn. The
/// host this interface started is asked only under its lease, once it has one; any other is
/// asked as a background host, and refuses where it is not one.
#[cfg(all(target_os = "windows", feature = "windows-host-catalog"))]
fn fetch_owned(
    owned: &std::sync::Mutex<crate::windows_host::Owned>,
    instance: &str,
    messages: &Sender<super::app::Msg>,
) -> std::io::Result<Option<super::app::Msg>> {
    use super::app::Msg;
    use crate::windows_host::{background_code, owned_code, CodeDelivery};
    // The lock is released before the host is asked: the hosting thread needs it too.
    let (is_owned, lease) = {
        let owned = owned
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let lease = owned.lease.clone();
        (owned.process_id.is_some(), lease)
    };
    let lease = lease.filter(|lease| lease.instance().as_str() == instance);
    if is_owned && lease.is_none() {
        return Err(std::io::Error::other(
            "the host is not ready for a code yet",
        ));
    }
    let route = reported_route(instance);
    let mut answer = Answer::Dropped;
    let show = |invitation: &rdx_control::invitation::Invitation| {
        answer = offer(invitation, route, messages, SHOWN_WAIT)?;
        Ok(answer == Answer::Shown)
    };
    let delivery = match &lease {
        Some(lease) => owned_code(lease, show)?,
        None => background_code(&instance.parse()?, show)?,
    };
    Ok(match delivery {
        CodeDelivery::Delivered => None,
        CodeDelivery::Unchanged => Some(Msg::HostCodeUnchanged),
        CodeDelivery::NotShown => not_shown(answer),
    })
}

#[cfg(test)]
mod tests {
    use crate::tui::app::{init, update, Effect, Msg};
    use crate::tui::host_status::{HostInfo, HostMode, HostStatus};
    use crate::tui::state::{State, Tab};
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::layout::Size;
    use rdx_control::{HostEndpoint, HostSnapshot, HostTransport, PairingAvailability};
    use std::time::Instant;

    const INSTANCE: &str = "a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1";

    fn start() -> State {
        let (mut state, _) = init(Instant::now(), Size::new(80, 24));
        state.tab = Tab::Host;
        state
    }

    /// A host on this network, kept alive as `mode` says.
    fn host_in(mode: HostMode, pairing: PairingAvailability) -> HostStatus {
        HostStatus::Hosting(Box::new(HostInfo::with_mode(
            INSTANCE,
            &HostSnapshot {
                pairing,
                endpoints: vec![HostEndpoint {
                    transport: HostTransport::Lan,
                    address: "192.0.2.20:49379".parse().unwrap(),
                }],
                ..HostSnapshot::default()
            },
            mode,
        )))
    }

    /// Makes `state` one whose host gives this interface a code: the background host on
    /// macOS, and on Windows and Linux the host this interface started, the only one that
    /// answers it.
    #[cfg(target_os = "macos")]
    fn ready(state: &mut State) {
        state.host = host_in(HostMode::Native, PairingAvailability::Open);
    }

    #[cfg(any(
        target_os = "linux",
        all(target_os = "windows", feature = "windows-host-catalog")
    ))]
    fn ready(state: &mut State) {
        state.host = host_in(HostMode::Interface, PairingAvailability::Open);
        state.foreground = crate::tui::state::Foreground::Hosting { run: 1 };
    }

    fn chord(state: &mut State, code: KeyCode, modifiers: KeyModifiers) -> Vec<Effect> {
        let at = state.now;
        update(
            state,
            Msg::Key {
                key: KeyEvent::new(code, modifiers),
                at,
            },
        )
    }

    fn key(state: &mut State, code: KeyCode) -> Vec<Effect> {
        chord(state, code, KeyModifiers::NONE)
    }

    fn command(state: &mut State, input: &str) -> Vec<Effect> {
        key(state, KeyCode::Char('/'));
        for c in input.chars() {
            key(state, KeyCode::Char(c));
        }
        key(state, KeyCode::Enter)
    }

    fn notice(state: &State) -> &str {
        &state.notice.as_ref().expect("a notice").text
    }

    #[cfg(any(
        target_os = "macos",
        target_os = "linux",
        all(target_os = "windows", feature = "windows-host-catalog")
    ))]
    mod card {
        use super::*;
        use crate::tui::host_code::after_draw;
        use crate::tui::session::SecretCode;
        use crate::tui::state::{ConfirmCard, Overlay, Reload, ShownAnswer};
        use ratatui::crossterm::event::{MouseEvent, MouseEventKind};
        use rdx_control::client_owner::wire::PairingCode;
        use std::sync::mpsc::{self, Receiver};
        use std::time::Duration;

        const FAKE: &[u8; 8] = b"ABCD2345";
        const LIFETIME: Duration = Duration::from_secs(120);

        /// The code message and the end the worker listens on.
        fn issued() -> (Msg, Receiver<bool>) {
            let (shown, answer) = mpsc::channel();
            let message = Msg::HostCode(crate::tui::host_code::Issue {
                code: Box::new(SecretCode(PairingCode::parse(FAKE).unwrap())),
                lan_address: "192.0.2.20".into(),
                expires_in: LIFETIME,
                qr: None,
                shown,
            });
            (message, answer)
        }

        /// What the interface told the worker: exactly one answer, then the channel is closed.
        fn answer(answer: &Receiver<bool>) -> bool {
            let said = answer.try_recv().expect("the interface answered");
            assert_eq!(answer.try_recv(), Err(mpsc::TryRecvError::Disconnected));
            said
        }

        /// The card was dropped without an answer, which the worker reads as "not shown".
        fn is_unanswered_and_closed(answer: &Receiver<bool>) -> bool {
            answer.try_recv() == Err(mpsc::TryRecvError::Disconnected)
        }

        /// A frame as large as the interface believes the terminal to be reached the screen.
        fn drew(state: &mut State) {
            let size = state.size;
            after_draw(state, size);
        }

        /// Opens the card and draws its first frame, as the event loop does.
        fn open_modal(state: &mut State) {
            ready(state);
            assert_eq!(key(state, KeyCode::Char('c')).len(), 1);
            let (message, reply) = issued();
            update(state, message);
            assert_eq!(reply.try_recv(), Err(mpsc::TryRecvError::Empty));
            drew(state);
            assert!(answer(&reply));
            assert!(matches!(state.overlay, Some(Overlay::HostCode { .. })));
        }

        /// Both ways to ask: the Host tab key and the palette command.
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        fn ask(state: &mut State, via_palette: bool) -> Vec<Effect> {
            if via_palette {
                command(state, "host code")
            } else {
                key(state, KeyCode::Char('c'))
            }
        }

        #[cfg(any(target_os = "macos", target_os = "linux"))]
        use rdx_control::HostLifetime;

        #[cfg(any(target_os = "macos", target_os = "linux"))]
        const TERMINAL_HOST_SAYS: &str = "This host runs in a terminal; its pairing code is shown there. Press Enter in that terminal for a new one.";

        #[cfg(any(target_os = "macos", target_os = "linux"))]
        fn host(lifetime: HostLifetime, pairing: PairingAvailability) -> HostStatus {
            let mode = HostInfo::new(INSTANCE, &HostSnapshot::default(), Some(lifetime)).mode;
            host_in(mode, pairing)
        }

        /// A background host gives a code to whoever asks on this account, as `rdx host
        /// --detach` and sign-in startup leave no owner to show one; on Linux too, since a
        /// background host there runs as one of its own (`linux_host::detach`).
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        #[test]
        fn a_code_is_requested_only_from_a_background_host_that_can_pair() {
            let cases = [
                (HostStatus::NotHosting, "Not hosting. Start hosting first."),
                (HostStatus::Checking, "Still checking the host"),
                (
                    HostStatus::Unreachable("timed out".into()),
                    "could not be read",
                ),
                (
                    host(
                        HostLifetime::Terminal {
                            transfer_ready: true,
                        },
                        PairingAvailability::Open,
                    ),
                    TERMINAL_HOST_SAYS,
                ),
                (
                    host(HostLifetime::Stopping {}, PairingAvailability::Open),
                    "The host is stopping.",
                ),
                (
                    HostStatus::Hosting(Box::new(HostInfo::new(
                        INSTANCE,
                        &HostSnapshot {
                            pairing: PairingAvailability::Open,
                            ..HostSnapshot::default()
                        },
                        None,
                    ))),
                    "The host's state could not be read. Try again.",
                ),
                (
                    host(HostLifetime::Native {}, PairingAvailability::StorageFailed),
                    "pairing: storage failed",
                ),
                (
                    host(HostLifetime::Native {}, PairingAvailability::Unavailable),
                    "pairing: not available yet",
                ),
                (
                    HostStatus::Hosting(Box::new(HostInfo::new(
                        INSTANCE,
                        &HostSnapshot {
                            pairing: PairingAvailability::Open,
                            ..HostSnapshot::default()
                        },
                        Some(HostLifetime::Native {}),
                    ))),
                    "no LAN address",
                ),
            ];
            for via_palette in [false, true] {
                for (status, expected) in &cases {
                    let mut state = start();
                    state.host = status.clone();
                    assert!(ask(&mut state, via_palette).is_empty(), "{expected}");
                    assert!(notice(&state).contains(expected), "{}", notice(&state));
                    assert!(state.running.is_none() && state.overlay.is_none());
                }
                // Closed only means no code window is open now, which is where a renewal starts.
                for pairing in [PairingAvailability::Open, PairingAvailability::Closed] {
                    let mut state = start();
                    state.host = host(HostLifetime::Native {}, pairing);
                    assert_eq!(
                        ask(&mut state, via_palette),
                        [Effect::RequestHostCode {
                            instance: INSTANCE.into()
                        }]
                    );
                    assert_eq!(state.running.as_ref().unwrap().label, "host code");
                }
            }
        }

        #[test]
        fn only_one_request_runs_at_a_time() {
            let mut state = start();
            ready(&mut state);
            assert_eq!(key(&mut state, KeyCode::Char('c')).len(), 1);
            assert!(key(&mut state, KeyCode::Char('c')).is_empty());
            assert!(notice(&state).contains("running"));
            assert!(command(&mut state, "host code").is_empty());
        }

        #[test]
        fn the_key_belongs_to_the_host_tab() {
            let mut state = start();
            ready(&mut state);
            state.tab = Tab::Devices;
            assert!(key(&mut state, KeyCode::Char('c')).is_empty());
            assert!(state.running.is_none() && state.notice.is_none());
        }

        #[test]
        fn an_issued_code_opens_the_card_and_escape_or_enter_closes_it() {
            for closer in [KeyCode::Esc, KeyCode::Enter] {
                let mut state = start();
                open_modal(&mut state);
                assert!(state.running.is_none());
                let Some(Overlay::HostCode {
                    code,
                    lan_address,
                    expires_at,
                    ..
                }) = &state.overlay
                else {
                    unreachable!()
                };
                assert_eq!(code.0.as_bytes(), FAKE);
                assert_eq!(lan_address, "192.0.2.20");
                assert_eq!(*expires_at, state.now + LIFETIME);
                assert!(key(&mut state, KeyCode::Char('x')).is_empty());
                assert!(state.overlay.is_some(), "other keys leave it open");
                assert!(key(&mut state, closer).is_empty());
                assert!(state.overlay.is_none());
                assert!(state.notice.is_none());
            }
        }

        #[test]
        fn q_switches_a_card_that_has_a_qr_code_and_the_next_card_opens_the_same_way() {
            use rdx_control::invitation::qr::QrInvitation;
            let shows_qr = |state: &State| match &state.overlay {
                Some(Overlay::HostCode { shows_qr, .. }) => *shows_qr,
                other => panic!("no code card: {other:?}"),
            };
            let mut state = start();
            open_modal(&mut state);
            // A card without a QR code has nothing to switch to.
            key(&mut state, KeyCode::Char('q'));
            assert!(!shows_qr(&state) && !state.shows_qr);

            // Only a private address can be invited to, so the fixture builds one from numbers.
            let mut host_key = vec![0x66; 44];
            host_key[..12]
                .copy_from_slice(&[0x30, 0x2a, 0x30, 5, 6, 3, 0x2b, 0x65, 0x70, 3, 0x21, 0]);
            host_key[12] = 0x58;
            let address = std::net::Ipv4Addr::new(10, 0, 0, 10);
            let mut invitation = invitation();
            invitation.address =
                std::net::SocketAddr::new(address.into(), rdx_control::PUBLIC_PORT);
            invitation.host_key = host_key;
            let with_qr = || {
                let qr = QrInvitation::from_private(&invitation).unwrap();
                Some(Box::new(crate::tui::session::SecretQr(qr)))
            };
            if let Some(Overlay::HostCode { qr, .. }) = &mut state.overlay {
                *qr = with_qr();
            }
            key(&mut state, KeyCode::Char('q'));
            assert!(shows_qr(&state) && state.shows_qr);
            assert!(!format!("{state:?}").contains("ABCD"));
            key(&mut state, KeyCode::Esc);

            // The code that follows opens on its QR code, as `/host up --qr` makes the first.
            key(&mut state, KeyCode::Char('c'));
            let (shown, _answer) = mpsc::channel();
            update(
                &mut state,
                Msg::HostCode(crate::tui::host_code::Issue {
                    code: Box::new(SecretCode(PairingCode::parse(FAKE).unwrap())),
                    qr: with_qr(),
                    lan_address: "192.0.2.20".into(),
                    expires_in: LIFETIME,
                    shown,
                }),
            );
            assert!(shows_qr(&state));
            key(&mut state, KeyCode::Char('q'));
            assert!(!shows_qr(&state) && !state.shows_qr);
        }

        #[test]
        fn paste_mouse_and_resize_neither_close_nor_change_the_card() {
            let mut state = start();
            open_modal(&mut state);
            update(&mut state, Msg::Paste("ZZZZ9999\n".into()));
            update(&mut state, Msg::Resize(100, 30));
            update(
                &mut state,
                Msg::Mouse(MouseEvent {
                    kind: MouseEventKind::ScrollDown,
                    column: 3,
                    row: 3,
                    modifiers: KeyModifiers::NONE,
                }),
            );
            let Some(Overlay::HostCode { code, .. }) = &state.overlay else {
                panic!("closed");
            };
            assert_eq!(code.0.as_bytes(), FAKE);
            assert!(state.notice.is_none());
        }

        #[test]
        fn the_card_closes_itself_when_the_code_expires() {
            let mut state = start();
            open_modal(&mut state);
            let issued_at = state.now;
            update(
                &mut state,
                Msg::Tick(issued_at + LIFETIME - Duration::from_secs(1)),
            );
            assert!(state.overlay.is_some());
            update(&mut state, Msg::Tick(issued_at + LIFETIME));
            assert!(state.overlay.is_none());
            assert_eq!(notice(&state), "The pairing code expired.");
        }

        #[test]
        fn a_quit_question_over_the_card_closes_it_with_a_notice_never_silently() {
            use crate::tui::state::Session;
            for is_seen in [true, false] {
                let mut state = start();
                let label = "Synthetic host".into();
                state.session = Session::Connected { label };
                ready(&mut state);
                key(&mut state, KeyCode::Char('c'));
                let (message, reply) = issued();
                update(&mut state, message);
                let expected = if is_seen {
                    drew(&mut state);
                    assert!(answer(&reply));
                    super::super::HIDDEN_FOR_QUIT
                } else {
                    super::super::NOT_SHOWN
                };
                chord(&mut state, KeyCode::Char('d'), KeyModifiers::CONTROL);
                // Which question is asked depends on whether this interface hosts.
                assert!(matches!(
                    state.overlay,
                    Some(Overlay::QuitSession(_) | Overlay::QuitHosting(_))
                ));
                assert_eq!(notice(&state), expected);
                assert!(is_seen || is_unanswered_and_closed(&reply));
                // Cancel, the default, returns to the interface with the reason still said.
                key(&mut state, KeyCode::Enter);
                assert!(state.overlay.is_none() && !state.should_quit);
                assert_eq!(notice(&state), expected);
            }
        }

        // A host started from the interface is asked about before leaving; `foreground` tests
        // what happens to its card then.
        #[cfg(target_os = "macos")]
        #[test]
        fn quitting_with_the_card_open_drops_it() {
            for quit in ['c', 'd', 'q'] {
                let mut state = start();
                open_modal(&mut state);
                chord(&mut state, KeyCode::Char(quit), KeyModifiers::CONTROL);
                assert!(state.overlay.is_some(), "the first press only arms");
                chord(&mut state, KeyCode::Char(quit), KeyModifiers::CONTROL);
                assert!(state.should_quit && state.overlay.is_none(), "{quit}");
            }
            let mut state = start();
            open_modal(&mut state);
            update(&mut state, Msg::Terminate);
            assert!(state.should_quit && state.overlay.is_none());
        }

        // A host started from the interface is asked again by itself; `foreground` tests that.
        #[cfg(target_os = "macos")]
        #[test]
        fn a_host_that_kept_its_code_or_a_failed_request_says_so() {
            let mut state = start();
            ready(&mut state);
            key(&mut state, KeyCode::Char('c'));
            update(&mut state, Msg::HostCodeUnchanged);
            assert_eq!(notice(&state), "The host did not issue a new pairing code.");
            assert!(state.running.is_none() && state.overlay.is_none());

            key(&mut state, KeyCode::Char('c'));
            update(
                &mut state,
                Msg::HostCodeFailed("host \u{1b}[31mbusy\u{202e}".into()),
            );
            assert!(notice(&state).contains("host [31mbusy"));
            assert!(!notice(&state)
                .chars()
                .any(|c| c.is_control() || c == '\u{202e}'));
            assert!(state.running.is_none() && state.overlay.is_none());
        }

        #[test]
        fn a_code_replaces_a_help_page_the_log_or_the_palette() {
            let openers: [fn(&mut State); 3] = [
                |state| {
                    key(state, KeyCode::Char('?'));
                },
                |state| {
                    key(state, KeyCode::Char('l'));
                },
                |state| {
                    key(state, KeyCode::Char('/'));
                    for c in "forget secret".chars() {
                        key(state, KeyCode::Char(c));
                    }
                },
            ];
            for open in openers {
                let mut state = start();
                ready(&mut state);
                key(&mut state, KeyCode::Char('c'));
                open(&mut state);
                assert!(state.overlay.is_some());
                let (message, reply) = issued();
                update(&mut state, message);
                drew(&mut state);
                assert!(answer(&reply));
                assert!(matches!(state.overlay, Some(Overlay::HostCode { .. })));
                assert!(state.running.is_none());
                key(&mut state, KeyCode::Esc);
                assert!(
                    state.overlay.is_none(),
                    "the replaced overlay does not return"
                );
                assert!(!format!("{state:?}").contains("secret"));
            }
        }

        #[test]
        fn a_code_is_dropped_and_not_acknowledged_while_a_question_or_prompt_is_open() {
            let mut openers: Vec<fn(&mut State)> = vec![
                |state| {
                    state.overlay = Some(Overlay::Confirm(ConfirmCard {
                        title: "Synthetic question".into(),
                        detail: None,
                        lines: Vec::new(),
                        argv: Vec::new(),
                        label: "synthetic".into(),
                        reload: Reload::Nothing,
                        selected: ConfirmCard::CANCEL,
                        guard_until: None,
                    }));
                },
                |state| state.overlay = Some(Overlay::Code),
            ];
            // A background host's card is never replaced. The card of a host started from the
            // interface is, by the code that host issued in its place (a `foreground` test).
            if cfg!(target_os = "macos") {
                openers.push(|state| {
                    state.overlay = Some(Overlay::HostCode {
                        code: Box::new(SecretCode(PairingCode::parse(b"WXYZ6789").unwrap())),
                        lan_address: "192.0.2.21".into(),
                        expires_at: state.now + LIFETIME,
                        shown: ShownAnswer(None),
                        is_own: false,
                        qr: None,
                        shows_qr: false,
                    });
                });
            }
            for open in openers {
                let mut state = start();
                ready(&mut state);
                key(&mut state, KeyCode::Char('c'));
                open(&mut state);
                let before = format!("{:?}", state.overlay);
                assert!(state.overlay.is_some());
                let (message, reply) = issued();
                update(&mut state, message);
                drew(&mut state);
                assert!(!answer(&reply));
                assert_eq!(format!("{:?}", state.overlay), before);
                assert_eq!(
                    notice(&state),
                    "The pairing code was not shown. Request a new one from the Host tab."
                );
                assert!(state.running.is_none());
            }
        }

        #[test]
        fn a_code_that_arrives_while_the_interface_is_leaving_is_dropped_and_not_acknowledged() {
            for is_forced in [false, true] {
                let mut state = start();
                ready(&mut state);
                key(&mut state, KeyCode::Char('c'));
                if is_forced {
                    state.should_quit = true;
                } else {
                    update(&mut state, Msg::Terminate);
                }
                let (message, reply) = issued();
                update(&mut state, message);
                assert!(!answer(&reply));
                assert!(state.overlay.is_none());
            }
        }

        #[test]
        fn a_card_whose_worker_stopped_waiting_is_closed_at_its_first_frame() {
            let mut state = start();
            ready(&mut state);
            key(&mut state, KeyCode::Char('c'));
            let (message, reply) = issued();
            drop(reply);
            update(&mut state, message);
            drew(&mut state);
            assert!(state.overlay.is_none() && state.running.is_none());
        }

        #[test]
        fn a_card_closed_by_a_key_before_its_first_frame_says_the_code_was_not_shown() {
            for closer in [KeyCode::Esc, KeyCode::Enter] {
                let mut state = start();
                ready(&mut state);
                key(&mut state, KeyCode::Char('c'));
                let (message, reply) = issued();
                update(&mut state, message);
                key(&mut state, closer);
                assert!(state.overlay.is_none());
                assert!(is_unanswered_and_closed(&reply));
                assert_eq!(
                    notice(&state),
                    "The pairing code was not shown. Request a new one from the Host tab."
                );
            }
        }

        #[test]
        fn a_card_closed_before_its_first_frame_is_never_acknowledged() {
            let closers: [fn(&mut State); 4] = [
                |state| {
                    key(state, KeyCode::Esc);
                },
                |state| {
                    let expiry = state.now + LIFETIME;
                    update(state, Msg::Tick(expiry));
                },
                |state| {
                    update(state, Msg::HostCodeFailed("the host went away".into()));
                },
                |state| {
                    update(state, Msg::Terminate);
                },
            ];
            for close in closers {
                let mut state = start();
                ready(&mut state);
                key(&mut state, KeyCode::Char('c'));
                let (message, reply) = issued();
                update(&mut state, message);
                close(&mut state);
                assert!(state.overlay.is_none());
                drew(&mut state);
                assert!(is_unanswered_and_closed(&reply));
            }
        }

        #[test]
        fn a_terminal_too_small_to_draw_the_card_does_not_acknowledge_it_until_it_grows() {
            let mut state = start();
            ready(&mut state);
            key(&mut state, KeyCode::Char('c'));
            update(&mut state, Msg::Resize(20, 5));
            let (message, reply) = issued();
            update(&mut state, message);
            drew(&mut state);
            assert_eq!(reply.try_recv(), Err(mpsc::TryRecvError::Empty));
            update(&mut state, Msg::Resize(80, 24));
            // The terminal shrank again and its resize event has not been handled yet: the
            // frame is the real, smaller size, so the card in it is clipped.
            after_draw(&mut state, Size::new(80, 4));
            assert_eq!(reply.try_recv(), Err(mpsc::TryRecvError::Empty));
            drew(&mut state);
            assert!(answer(&reply));
            assert!(matches!(state.overlay, Some(Overlay::HostCode { .. })));
        }

        #[test]
        fn a_failure_after_the_card_opened_closes_it() {
            let mut state = start();
            open_modal(&mut state);
            update(&mut state, Msg::HostCodeFailed("the host went away".into()));
            assert!(state.overlay.is_none());
            // A host started from the interface is asked again by itself, and says that.
            let expected = if cfg!(target_os = "macos") {
                "Could not get a pairing code: the host went away"
            } else {
                super::super::RENEWAL_FAILED
            };
            assert_eq!(notice(&state), expected);
            assert!(!format!("{state:?}").contains("ABCD"));
        }

        fn invitation() -> rdx_control::invitation::Invitation {
            let mut host_key = vec![
                0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
            ];
            host_key.extend([7; 32]);
            rdx_control::invitation::Invitation {
                instance: "a".repeat(64).parse().unwrap(),
                nonce: "b".repeat(64),
                pairing_instance: [3; 16],
                address: "192.0.2.20:49379".parse().unwrap(),
                host_key,
                code: *FAKE,
                expires_after_seconds: 120,
            }
        }

        /// Runs `offer` on a worker thread against an interface that handles one message and
        /// draws one frame.
        fn offered_to(state: &mut State) -> super::super::Answer {
            let (messages, inbox) = mpsc::channel();
            let worker = std::thread::spawn(move || {
                let invitation = invitation();
                super::super::offer(&invitation, None, &messages, Duration::from_secs(5)).unwrap()
            });
            let message = inbox.recv().unwrap();
            update(state, message);
            drew(state);
            worker.join().unwrap()
        }

        #[test]
        fn the_worker_learns_whether_the_card_was_drawn() {
            let mut state = start();
            assert_eq!(offered_to(&mut state), super::super::Answer::Shown);
            let Some(Overlay::HostCode { lan_address, .. }) = &state.overlay else {
                panic!("no card");
            };
            assert_eq!(lan_address, "192.0.2.20");
            // Anything already open means the next offer is dropped.
            assert_eq!(offered_to(&mut state), super::super::Answer::Dropped);
        }

        #[test]
        fn the_worker_does_not_wait_forever_and_notices_a_gone_interface() {
            let (messages, inbox) = mpsc::channel();
            let wait = Duration::from_millis(20);
            let late = super::super::offer(&invitation(), None, &messages, wait);
            assert_eq!(late.unwrap(), super::super::Answer::TimedOut);
            drop(inbox);
            let gone = super::super::offer(&invitation(), None, &messages, wait);
            assert_eq!(
                gone.unwrap_err().to_string(),
                "the interface has already closed"
            );
        }

        /// The card's QR code is the one `rdx host --qr` prints, with the Tailscale route the
        /// host reported (spec §1).
        #[test]
        fn the_cards_qr_names_the_route_its_host_reported() {
            use rdx_control::invitation::qr::QrInvitation;
            use std::net::{Ipv4Addr, SocketAddr};
            let port = rdx_control::PUBLIC_PORT;
            let mut invitation = invitation();
            // A host invites only to a private IPv4 address of its own.
            invitation.address = SocketAddr::new(Ipv4Addr::new(10, 0, 0, 20).into(), port);
            let tailnet = SocketAddr::new(Ipv4Addr::new(100, 64, 0, 7).into(), port);
            let route =
                || rdx_control::invitation::qr::TailscaleRoute::new(tailnet, Some("studio")).ok();
            let (messages, inbox) = mpsc::channel();
            let wait = Duration::from_millis(20);
            super::super::offer(&invitation, route(), &messages, wait).unwrap();
            let Ok(Msg::HostCode(issue)) = inbox.try_recv() else {
                panic!("no code was offered");
            };
            let rows = |qr: &QrInvitation| {
                let mut rows = Vec::new();
                qr.for_each_row(|row| {
                    rows.push(zeroize::Zeroizing::new(row.to_owned()));
                    Ok(())
                })
                .unwrap();
                rows
            };
            let expected = crate::host_qr::invitation_qr(&invitation, route()).unwrap();
            assert!(rows(&issue.qr.expect("a QR code").0) == rows(&expected));
        }

        /// The card's route comes from the report of the host that gives the code, and only
        /// while that host listens, as in the CLI: another host's report, or one of a host
        /// that is starting, stopping or failed, names none.
        #[test]
        fn the_route_comes_only_from_the_listening_report_of_the_codes_host() {
            let tailnet = HostEndpoint {
                transport: HostTransport::Tailscale,
                address: std::net::SocketAddr::new(
                    std::net::Ipv4Addr::new(100, 64, 0, 7).into(),
                    rdx_control::PUBLIC_PORT,
                ),
            };
            let report = |listener: &str| HostSnapshot {
                listener: listener.into(),
                endpoints: vec![tailnet.clone()],
                ..HostSnapshot::default()
            };
            let listening = report("listening");
            let endpoints = |reported: &str, snapshot: &HostSnapshot| {
                super::super::route_endpoints(INSTANCE, reported, snapshot).to_vec()
            };
            assert_eq!(endpoints(INSTANCE, &listening), listening.endpoints);
            assert_eq!(endpoints(&"c".repeat(64), &listening), []);
            for listener in ["starting", "stopping", "stopped", "failed"] {
                assert_eq!(endpoints(INSTANCE, &report(listener)), [], "{listener}");
            }
        }

        #[test]
        fn the_code_never_reaches_a_notice_the_log_or_debug_output() {
            let mut state = start();
            ready(&mut state);
            let everything = |state: &State| format!("{state:?}");
            let effects = key(&mut state, KeyCode::Char('c'));
            assert!(!format!("{effects:?}").contains("ABCD"));
            let (message, reply) = issued();
            assert!(!format!("{message:?}").contains("ABCD"));
            update(&mut state, message);
            drew(&mut state);
            assert!(answer(&reply));
            assert!(!everything(&state).contains("ABCD"));
            key(&mut state, KeyCode::Esc);
            assert!(!everything(&state).contains("ABCD"));

            open_modal(&mut state);
            let issued_at = state.now;
            update(&mut state, Msg::Tick(issued_at + LIFETIME));
            assert!(!everything(&state).contains("ABCD"));
            assert!(state.log.is_empty());
        }
    }

    #[cfg(all(target_os = "windows", feature = "windows-host-catalog"))]
    #[test]
    fn a_windows_host_gives_a_code_only_to_the_interface_that_started_it() {
        let cases = [
            (HostMode::Native, "runs in the background"),
            (
                HostMode::Terminal,
                "Another terminal or interface owns this host",
            ),
            (HostMode::Unknown, "could not be read"),
            (HostMode::Stopping, "The host is stopping."),
        ];
        for via_palette in [false, true] {
            for (mode, expected) in cases {
                let mut state = start();
                state.host = host_in(mode, PairingAvailability::Open);
                let effects = if via_palette {
                    command(&mut state, "host code")
                } else {
                    key(&mut state, KeyCode::Char('c'))
                };
                assert!(effects.is_empty(), "{mode:?}");
                assert!(notice(&state).contains(expected), "{}", notice(&state));
                assert!(state.running.is_none() && !state.own_code.is_in_flight);
            }
        }
    }

    #[cfg(all(target_os = "windows", not(feature = "windows-host-catalog")))]
    #[test]
    fn the_key_and_the_command_do_not_exist_in_a_build_that_cannot_host() {
        let mut state = start();
        state.host = host_in(HostMode::Native, PairingAvailability::Open);
        assert!(key(&mut state, KeyCode::Char('c')).is_empty());
        assert!(state.notice.is_none() && state.running.is_none());
        assert!(command(&mut state, "host code").is_empty());
        assert_eq!(
            notice(&state),
            "Unknown command. Type / to see the commands."
        );
    }
}
