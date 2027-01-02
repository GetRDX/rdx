//! The reducer's half for everything typed or decided on top of the tabs: the command palette,
//! confirmation cards, the activity log, tab-specific command keys and command results.
use super::app::{refresh_all, reload_host, Effect};
use super::commands::{is_setting_unconfirmed, kept_in_job, CommandOutcome, PAIRING_CODE_NOTICE};
use super::foreground;
use super::host_access;
use super::host_audio;
use super::host_code;
use super::host_mic;
use super::host_p2p;
use super::join;
use super::lan_hosting;
use super::listen;
use super::media_route;
use super::model::{PairingRow, Tone};
use super::names::{self, Shown};
use super::pairing_choices::{self, Choice, Enter};
use super::pairing_watch;
use super::palette::{self, Confirm, Internal, Resolved, Run};
use super::quit;
use super::remote_update;
use super::session::SessionCommand;
use super::settings;
use super::state::{
    ConfirmCard, Foreground, LogEntry, LogView, NameCard, Naming, Overlay, PaletteState, Reload,
    RunningCommand, State, Tab, TrackQuery, ANSWER_GUARD,
};
#[cfg(any(target_os = "macos", target_os = "windows"))]
use super::stream_pick;
use super::tailnet;
use super::tracking;
use super::ui::layout;
use crate::devices;
use crate::discovery::safe_text;
use crate::host_access::Command as AccessCommand;
use crate::pairing_names;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

pub(super) const BUSY_NOTICE: &str = "Another command is still running.";
pub(super) const DISCONNECT_FIRST: &str =
    "Disconnect the session first; the viewer holds your saved computers.";
pub(super) const LISTENING_STARTS: &str = "Auto-join is still starting. Try again in a moment.";
const FORGOTTEN_HAS_NO_NAME: &str = "That pairing was forgotten, so there is nothing to name.";
const NO_NAME_TO_CLEAR: &str = "That pairing has no name to clear.";
const KEPT_AS_IT_IS: &str = "Kept the automatic name. Press n and change it to save a nickname.";
const KEPT_REPORTED_AS_IT_IS: &str =
    "Kept the name that computer reported. Press n and change it to save a nickname.";
const NOTHING_TYPED: &str =
    "Nothing was typed, so nothing was changed. Press n, then Ctrl+U and Enter, to clear the saved name.";
/// Longest palette input, matching what `safe_text` keeps of one line.
const MAX_PALETTE_INPUT: usize = 256;
const WINDOW_HOLDS_STORE: &str =
    "A desktop window opened from here may still hold your saved computers; close it and try again.";

pub fn open_palette(state: &mut State) {
    state.overlay = Some(Overlay::Palette(PaletteState {
        input: String::new(),
        selected: 0,
    }));
}

pub fn open_log(state: &mut State) {
    state.overlay = Some(Overlay::Log(LogView { scroll: 0 }));
}

/// A key while an overlay is open; the overlay owns every key. The overlay is taken out of the
/// state for the duration, so a handler that leaves it open puts it back.
pub fn on_key(state: &mut State, key: KeyEvent) -> Vec<Effect> {
    match state.overlay.take() {
        Some(Overlay::Help) => {
            if !matches!(key.code, KeyCode::Esc | KeyCode::Char('?')) {
                state.overlay = Some(Overlay::Help);
            }
            Vec::new()
        }
        Some(Overlay::Palette(palette)) => palette_key(state, palette, key),
        Some(Overlay::Confirm(card)) => confirm_key(state, card, key),
        Some(Overlay::Name(card)) => name_key(state, card, key),
        Some(Overlay::Track(card)) => tracking::on_key(state, card, key),
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        Some(Overlay::Apps(card)) => stream_pick::on_key(state, card, key),
        Some(Overlay::Access(card)) => host_access::on_key(state, card, key),
        Some(Overlay::Settings(card)) => settings::on_key(state, card, key),
        Some(Overlay::SignIn(card)) => super::account::on_key(state, card, key),
        Some(Overlay::WebPassword(card)) => super::web_password::on_key(state, card, key),
        Some(Overlay::QuitSession(card)) => quit::on_key(state, card, key),
        Some(Overlay::QuitHosting(card)) => quit::on_host_key(state, card, key),
        Some(Overlay::Log(view)) => {
            log_key(state, view, key.code);
            Vec::new()
        }
        Some(Overlay::Picker(card)) => listen::picker_key(state, card, key),
        Some(Overlay::Code) => join::code_key(state, key),
        Some(card @ Overlay::HostCode { .. }) => {
            host_code::on_key(state, card, key.code);
            Vec::new()
        }
        Some(Overlay::HostQr(card)) => {
            super::tailscale_qr::on_key(state, card, key.code);
            Vec::new()
        }
        Some(Overlay::Guest) => super::guest::on_card_key(state, key),
        Some(Overlay::QuitGuest(card)) => quit::on_guest_key(state, card, key),
        None => Vec::new(),
    }
}

/// Pasted text goes only into an open palette or into the name being typed, and only its
/// first line, so a paste can never answer a card, save a name or trigger a tab key.
pub fn on_paste(state: &mut State, pasted: &str) {
    let now = state.now;
    match &mut state.overlay {
        Some(Overlay::Palette(palette)) => paste_into_palette(palette, pasted),
        Some(Overlay::SignIn(card)) => super::account::on_paste(card, pasted),
        Some(Overlay::WebPassword(card)) => super::web_password::on_paste(card, pasted),
        Some(Overlay::Name(card)) if !card.is_guarded(now) => {
            pairing_watch::card_touched(card, now);
            type_name(&mut card.input, pasted);
            card.is_edited = true;
        }
        _ => {}
    }
}

fn paste_into_palette(palette: &mut PaletteState, pasted: &str) {
    let first_line = pasted.split(['\r', '\n']).next().unwrap_or_default();
    let room = MAX_PALETTE_INPUT.saturating_sub(palette.input.chars().count());
    palette
        .input
        .extend(safe_text(first_line).chars().take(room));
    palette.selected = 0;
}

/// Adds what of `text` a name can hold, up to the longest name.
fn type_name(input: &mut String, text: &str) {
    let room = pairing_names::MAX_NAME_CHARS.saturating_sub(input.chars().count());
    input.extend(pairing_names::typed(text).take(room));
}

fn is_typed(key: &KeyEvent) -> bool {
    !key.modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
}

/// Completes what the list above the prompt highlights: the id of a saved pairing where the
/// palette offers those, which `offered` holds, and a command's name otherwise.
fn complete_highlighted(offered: &[Choice], palette: &mut PaletteState) {
    let chosen = offered.get(palette.selected);
    let place = palette::pairing_place(&palette.input);
    let filled = chosen
        .zip(place)
        .map(|(chosen, place)| place.with(&chosen.id));
    let completed = filled.or_else(|| palette::complete(&palette.input, palette.selected));
    if let Some(text) = completed {
        palette.input = text;
        palette.selected = 0;
    }
}

/// How many rows the list above the prompt has: the pairings where it offers any, and else
/// the commands.
fn listed_rows(offered: &[Choice], input: &str) -> usize {
    match offered.len() {
        0 => palette::matches(input).len(),
        pairings => pairings,
    }
}

/// Enter in the palette. It runs what is typed unless the saved pairings come first: while
/// no id is typed it takes the highlighted pairing as Tab does, and on a command that takes
/// a pairing it goes on to them, and the palette stays open. So nothing runs by a row that
/// only a name, or nothing at all, led to.
fn palette_enter(state: &mut State, offered: &[Choice], mut palette: PaletteState) -> Vec<Effect> {
    match pairing_choices::enter(state, offered, &palette) {
        Enter::Runs => return run_input(state, &palette.input, palette.selected),
        Enter::FillsIn => complete_highlighted(offered, &mut palette),
        Enter::Lists(input) => palette = PaletteState { input, selected: 0 },
    }
    state.overlay = Some(Overlay::Palette(palette));
    Vec::new()
}

fn palette_key(state: &mut State, mut palette: PaletteState, key: KeyEvent) -> Vec<Effect> {
    let offered = pairing_choices::offered(state, &palette.input);
    let last = listed_rows(&offered, &palette.input).saturating_sub(1);
    // The pairings are read again behind an open palette, and fewer may have come back than
    // the row that was highlighted: the key then goes to the last one, as the list shows it.
    palette.selected = palette.selected.min(last);
    match key.code {
        KeyCode::Esc => return Vec::new(),
        KeyCode::Enter => return palette_enter(state, &offered, palette),
        KeyCode::Tab => complete_highlighted(&offered, &mut palette),
        KeyCode::Up => palette.selected = palette.selected.saturating_sub(1),
        KeyCode::Down => palette.selected = (palette.selected + 1).min(last),
        KeyCode::Backspace => {
            if palette.input.pop().is_none() {
                return Vec::new();
            }
            palette.selected = 0;
        }
        KeyCode::Char(c) if is_typed(&key) => {
            palette.input.push(c);
            palette.selected = 0;
        }
        _ => {}
    }
    state.overlay = Some(Overlay::Palette(palette));
    Vec::new()
}

/// A card is confirmed only by Enter on Confirm or by the letter `y`. Digits are not accepted:
/// `1` switches tabs on the main screen, so a habitual `1` must never answer a card. A card
/// that takes no key at first (every question that ends a session or opens a way in) stays
/// as it opened until then, with Cancel selected: a key that came with the one that opened
/// it is no answer.
fn confirm_key(state: &mut State, mut card: ConfirmCard, key: KeyEvent) -> Vec<Effect> {
    if card.is_guarded(state.now) {
        state.overlay = Some(Overlay::Confirm(card));
        return Vec::new();
    }
    match key.code {
        KeyCode::Char('y') if is_typed(&key) => {
            return run_command(state, card.argv, card.label, card.reload)
        }
        KeyCode::Esc | KeyCode::Char('n') => return Vec::new(),
        KeyCode::Enter if card.selected == ConfirmCard::CONFIRM => {
            return run_command(state, card.argv, card.label, card.reload)
        }
        KeyCode::Enter => return Vec::new(),
        KeyCode::Up | KeyCode::Char('k') => card.selected = ConfirmCard::CONFIRM,
        KeyCode::Down | KeyCode::Char('j') => card.selected = ConfirmCard::CANCEL,
        _ => {}
    }
    state.overlay = Some(Overlay::Confirm(card));
    Vec::new()
}

/// A key in the name card: Enter saves, Esc leaves the name as it was, and the rest edits. A
/// card that opened by itself takes no key at first: one pressed before the card could be
/// read was meant for what was on screen until then.
fn name_key(state: &mut State, mut card: NameCard, key: KeyEvent) -> Vec<Effect> {
    if card.is_guarded(state.now) {
        state.overlay = Some(Overlay::Name(card));
        return Vec::new();
    }
    pairing_watch::card_touched(&mut card, state.now);
    match key.code {
        KeyCode::Esc => return leave_unnamed(state, &card),
        KeyCode::Enter => return save_name(state, card),
        _ => edit_name(&mut card, &key),
    }
    state.overlay = Some(Overlay::Name(card));
    Vec::new()
}

/// A key that edits the name. Any of them says that the person is at the field, also one
/// that leaves it as it was: an empty field is from then on one they emptied.
fn edit_name(card: &mut NameCard, key: &KeyEvent) {
    let is_control = key.modifiers.contains(KeyModifiers::CONTROL);
    match key.code {
        KeyCode::Backspace => {
            card.input.pop();
        }
        KeyCode::Char('u') if is_control => card.input.clear(),
        KeyCode::Char(c) if is_typed(key) => type_name(&mut card.input, c.encode_utf8(&mut [0; 4])),
        _ => return,
    }
    card.is_edited = true;
}

/// The card closes without a name. One that opened by itself says what the pairing is called
/// now and where to change that; one the person asked for leaves everything as it was.
fn leave_unnamed(state: &mut State, card: &NameCard) -> Vec<Effect> {
    if let Some(text) = pairing_watch::left_notice(card) {
        state.notify(text, Tone::Muted);
    }
    Vec::new()
}

/// Enter on an empty field. In the card asked for with `n` that clears the saved name, when
/// the person emptied the field; in a card that opened after a pairing it is "no better
/// name", and the automatic one stays. A field that opened empty over a saved name, which is
/// the time a computer paired, and that nobody touched asks for nothing: Enter there would
/// delete a name that cannot be given again, or one the row of a host never showed.
fn submit_empty(state: &mut State, card: &NameCard) -> Vec<Effect> {
    if card.occasion != Naming::Asked {
        return leave_unnamed(state, card);
    }
    let unchanged = match (names::has_name_to_clear(state, &card.id), card.is_edited) {
        (false, _) => Some(NO_NAME_TO_CLEAR),
        (true, false) => Some(NOTHING_TYPED),
        (true, true) => None,
    };
    if let Some(text) = unchanged {
        state.notify(text, Tone::Muted);
        return Vec::new();
    }
    match palette::named(&card.id, None) {
        Resolved::Name { id, name } => run_name(state, &id, name.as_deref()),
        _ => Vec::new(),
    }
}

/// Enter on a field that still holds the automatic name it was given, or the name that
/// computer reported. Nobody typed that name, so it is not saved as a nickname: the pairing
/// keeps the name it has, as it is, and a notice says so, because Enter saves in every other
/// case.
fn keep_suggestion(state: &mut State, card: &NameCard) -> Vec<Effect> {
    let as_it_is = if card.shows_reported {
        KEPT_REPORTED_AS_IT_IS
    } else {
        KEPT_AS_IT_IS
    };
    let text = pairing_watch::left_notice(card).unwrap_or(as_it_is);
    state.notify(text, Tone::Muted);
    Vec::new()
}

/// Enter in the name card. A name the CLI would refuse is said so and the card stays open for
/// another try, and so it does while another command runs: what was typed is not thrown away
/// for a reason that passes.
fn save_name(state: &mut State, card: NameCard) -> Vec<Effect> {
    if card.holds_suggestion() {
        return keep_suggestion(state, &card);
    }
    let typed = card.input.trim();
    if typed.is_empty() {
        return submit_empty(state, &card);
    }
    // Checked here as well as by the parser, which reads a name such as `--clear` as an option.
    let refused = pairing_names::clean(typed).err();
    let is_held = refused.is_some() || state.running.is_some();
    if is_held {
        state.notify(refused.unwrap_or(BUSY_NOTICE), Tone::Warn);
        state.overlay = Some(Overlay::Name(card));
        return Vec::new();
    }
    match palette::named(&card.id, Some(typed)) {
        Resolved::Name { id, name } => run_name(state, &id, name.as_deref()),
        Resolved::Notice(text) => {
            state.notify(text, Tone::Warn);
            Vec::new()
        }
        _ => Vec::new(),
    }
}

/// Saving goes through the command worker, like every command that writes: the file is
/// written off the interface's thread and the result comes back as a notice.
fn run_name(state: &mut State, id: &str, nickname: Option<&str>) -> Vec<Effect> {
    let argv = palette::name_words(id, nickname);
    run_command(state, argv, format!("name {id}"), Reload::Names)
}

fn log_key(state: &mut State, mut view: LogView, code: KeyCode) {
    let page = layout::log_rows(state.size, state.notice_rows()).max(1);
    let max = state.max_log_scroll();
    match code {
        KeyCode::Esc | KeyCode::Char('l') => return,
        KeyCode::Up | KeyCode::Char('k') => view.scroll = view.scroll.saturating_sub(1),
        KeyCode::Down | KeyCode::Char('j') => view.scroll += 1,
        KeyCode::PageUp => view.scroll = view.scroll.saturating_sub(page),
        KeyCode::PageDown => view.scroll += page,
        KeyCode::Home => view.scroll = 0,
        KeyCode::End => view.scroll = max,
        _ => {}
    }
    view.scroll = view.scroll.min(max);
    state.overlay = Some(Overlay::Log(view));
}

/// The command a tab key stands for, written as typed in the palette so both take one path.
fn tab_command(tab: Tab, code: KeyCode) -> Option<&'static str> {
    match (tab, code) {
        (Tab::Host, KeyCode::Char('s')) => Some("host detach"),
        (Tab::Host, KeyCode::Char('x')) => Some("host down"),
        (Tab::Host, KeyCode::Char('d')) => Some("host daemon"),
        (Tab::Host, KeyCode::Char('D')) => Some("host daemon-remove"),
        // Recovers an interrupted removal of the sign-in startup; only macOS has the command.
        #[cfg(target_os = "macos")]
        (Tab::Host, KeyCode::Char('R')) => Some("host reset"),
        // The sign-in start with administrator rights; only Windows has the flag.
        #[cfg(target_os = "windows")]
        (Tab::Host, KeyCode::Char('E')) => Some("host daemon --elevated"),
        // Bound in every build: a Windows one that cannot host answers with the reason.
        (Tab::Host, KeyCode::Char('h')) => Some("host up"),
        #[cfg(all(target_os = "windows", feature = "windows-host-catalog"))]
        (Tab::Host, KeyCode::Char('a')) => Some("host allow-firewall"),
        _ => None,
    }
}

/// Linux has no RDX app, so `s` there only gives `/stream`'s refusal and the hints leave it out.
pub(super) const HAS_STREAM_KEY: bool = cfg!(not(target_os = "linux"));

/// Whether `N` opens System Settings at the Local Network list: only while the Local group
/// says that macOS refused the viewer or has not answered it, where that page is the fix.
#[cfg(target_os = "macos")]
pub(super) fn opens_local_network_settings(state: &State) -> bool {
    use super::model::Incomplete;
    matches!(
        state.lan_incomplete,
        Some(Incomplete::LocalNetworkDenied | Incomplete::LocalNetworkUnanswered)
    )
}

/// Keys that run a command from a tab; None when `code` is not one of them here.
pub fn on_tab_key(state: &mut State, code: KeyCode) -> Option<Vec<Effect>> {
    match (state.tab, code) {
        (Tab::Pairings, KeyCode::Char('f')) => return Some(forget_selected(state)),
        (Tab::Pairings, KeyCode::Char('n')) => return Some(name_selected(state)),
        (Tab::Devices, KeyCode::Enter) => return Some(join::join_selected(state)),
        (Tab::Devices, KeyCode::Char('d')) => return Some(join::disconnect(state)),
        (Tab::Devices, KeyCode::Char('o')) => return Some(join::open_selected(state)),
        (Tab::Devices, KeyCode::Char('t')) => return Some(tracking::open(state)),
        (Tab::Devices, KeyCode::Char('u')) => return Some(tracking::untrack_selected(state)),
        (Tab::Devices, KeyCode::Char('s')) => return Some(stream_selected(state, false)),
        (Tab::Devices, KeyCode::Char('U')) => return Some(update_selected(state)),
        (Tab::Devices, KeyCode::Char('n')) => {
            name_selected_machine(state);
            return Some(Vec::new());
        }
        (Tab::Pairings, KeyCode::Char('s')) => return Some(stream_selected(state, true)),
        #[cfg(target_os = "macos")]
        (Tab::Devices, KeyCode::Char('N')) if opens_local_network_settings(state) => {
            return Some(vec![Effect::OpenLocalNetworkSettings])
        }
        (Tab::Pairings, KeyCode::Char('o')) => return Some(join::open_selected_pairing(state)),
        (Tab::Pairings, KeyCode::Enter) => return Some(join::join_selected_pairing(state)),
        (Tab::Host, KeyCode::Char('t')) => return Some(host_access::open(state)),
        #[cfg(any(
            target_os = "macos",
            target_os = "linux",
            all(target_os = "windows", feature = "windows-host-catalog")
        ))]
        (Tab::Host, KeyCode::Char('c')) => return Some(host_code::on_code_key(state)),
        (Tab::Host, KeyCode::Char('L')) => return Some(toggle_lan_hosting(state)),
        (Tab::Host, KeyCode::Char('M')) => return Some(toggle_media_route(state)),
        (Tab::Host, KeyCode::Char('A')) => return Some(toggle_sound_sharing(state)),
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        (Tab::Host, KeyCode::Char('V')) => return Some(toggle_host_mic(state)),
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        (Tab::Host, KeyCode::Char('P')) => return Some(toggle_host_p2p(state)),
        _ => {}
    }
    let input = tab_command(state.tab, code)?;
    Some(run_input(state, input, 0))
}

/// `s` on the Devices or Pairings tab: `/stream <the selected row>` with no application, so the
/// key and the command take one path. Linux has no RDX app, so `/stream`'s refusal is given
/// before anything is selected or asked.
fn stream_selected(state: &mut State, is_pairing: bool) -> Vec<Effect> {
    if !HAS_STREAM_KEY {
        state.notify(rdx_words::stream::MACOS_OR_WINDOWS_ONLY, Tone::Warn);
        return Vec::new();
    }
    let value = if is_pairing {
        join::stream_value_of_selected_pairing(state)
    } else {
        join::target_of_selected(state)
    };
    match value {
        Ok(value) => run_input(state, &format!("stream {value}"), 0),
        Err(text) => {
            state.notify(text, Tone::Warn);
            Vec::new()
        }
    }
}

/// `U` on the Devices tab: `/update <the selected row>`, so the key and the command take one
/// path, and the card that names the computer and asks first comes with it.
/// What `n` on the Devices tab says of a row that is not a Tailscale machine.
const NAMED_ON_PAIRINGS: &str =
    "Only Tailscale machines are named here. Name a paired computer on the Pairings tab.";

/// `n` on the Devices tab: the palette, filled in with `/name` for the selected Tailscale
/// machine and the name it was given, if any, to type over. Nothing is saved until Enter.
fn name_selected_machine(state: &mut State) {
    let Some(device) = state.selected_device() else {
        return;
    };
    if !rdx_devices::device_names::is_machine_id(&device.id) {
        state.notify(NAMED_ON_PAIRINGS, Tone::Warn);
        return;
    }
    let given = state.machine_names.of(&device.id).unwrap_or_default();
    let input = format!("name {} {given}", device.id);
    state.overlay = Some(Overlay::Palette(PaletteState { input, selected: 0 }));
}

fn update_selected(state: &mut State) -> Vec<Effect> {
    match join::target_of_selected(state) {
        Ok(value) => run_input(state, &format!("update {value}"), 0),
        Err(text) => {
            state.notify(text, Tone::Warn);
            Vec::new()
        }
    }
}

/// `L` on the Host tab: turns LAN hosting off when it is saved as on, and on otherwise, also
/// when the saved setting cannot be read: saving it again is what repairs that. Before the
/// first read there is nothing to turn around, and "on" could be what is already saved. It
/// goes by what is saved, as `/host lan on|off` does, whoever keeps the host alive.
pub(super) fn toggle_lan_hosting(state: &mut State) -> Vec<Effect> {
    if !state.has_read_lan_hosting {
        state.notify(host_code::CHECKING, Tone::Warn);
        return Vec::new();
    }
    let input = if state.lan_hosting == Some(true) {
        "host lan off"
    } else {
        "host lan on"
    };
    run_input(state, input, 0)
}

/// `/host lan on|off` and `L`: runs `rdx host lan on|off`, which saves the setting, like any
/// command, one at a time, and the Host tab is read again. A host that is starting here may
/// be saving the setting itself, so it is left to finish. An isolated interface is answered
/// here with the command's own refusal, before the question the command would never get to
/// act on. Turning LAN hosting off asks first (`off_question`).
pub(super) fn set_lan_hosting(state: &mut State, enabled: bool) -> Vec<Effect> {
    if matches!(state.foreground, Foreground::Starting { .. }) {
        state.notify(foreground::STILL_STARTING, Tone::Warn);
        return Vec::new();
    }
    if let Some(refusal) = isolated(state, Setting::Lan) {
        state.notify(refusal, Tone::Warn);
        return Vec::new();
    }
    let word = if enabled { "on" } else { "off" };
    let run = Run {
        argv: ["host", "lan", word].map(String::from).to_vec(),
        label: lan_label(enabled).into(),
        confirm: None,
        reload: Reload::Host,
    };
    request(state, run)
}

fn lan_label(enabled: bool) -> &'static str {
    if enabled {
        "host lan on"
    } else {
        "host lan off"
    }
}

/// What the command `label` saves of LAN hosting, when it is the switch.
fn lan_switch(label: &str) -> Option<bool> {
    [true, false]
        .into_iter()
        .find(|enabled| lan_label(*enabled) == label)
}

/// The command `label` succeeded. If it saved the LAN hosting setting, what was saved is known
/// now: the read that follows takes a moment, and `L` pressed before it lands must turn this
/// setting around, not the one before it.
fn remember_saved_lan_hosting(state: &mut State, label: &str) {
    let saved = lan_switch(label);
    if saved.is_some() {
        state.lan_hosting = saved;
    }
}

/// `M` on the Host tab: turns around the saved choice to keep the media of Tailscale
/// sessions inside Tailscale (`media_route::toggled`). Before the first read there is
/// nothing to turn around.
pub(super) fn toggle_media_route(state: &mut State) -> Vec<Effect> {
    // Before the first read nothing is known of what is saved: the switch answers that.
    let enabled = state.media_route.is_none_or(media_route::toggled);
    set_media_route(state, enabled)
}

/// `/host media inside-tailscale on|off` and `M`: runs `rdx host media inside-tailscale
/// on|off`, which saves the setting, like any command, one at a time, and the Host tab is
/// read again. A host that is starting here may be saving the route itself, so it is left to
/// finish. An isolated interface is answered here with the command's own refusal, which
/// the first read of the host tells: until that has landed nothing is run.
/// Nothing is asked first: the setting routes media, and no session ends by it.
pub(super) fn set_media_route(state: &mut State, enabled: bool) -> Vec<Effect> {
    if matches!(state.foreground, Foreground::Starting { .. }) {
        state.notify(foreground::STILL_STARTING, Tone::Warn);
        return Vec::new();
    }
    if state.media_route.is_none() {
        state.notify(host_code::CHECKING, Tone::Warn);
        return Vec::new();
    }
    if let Some(refusal) = isolated(state, Setting::Media) {
        state.notify(refusal, Tone::Warn);
        return Vec::new();
    }
    let word = if enabled { "on" } else { "off" };
    let run = Run {
        argv: ["host", "media", "inside-tailscale", word]
            .map(String::from)
            .to_vec(),
        label: media_label(enabled).into(),
        confirm: None,
        reload: Reload::Host,
    };
    request(state, run)
}

fn media_label(enabled: bool) -> &'static str {
    if enabled {
        "host media inside-tailscale on"
    } else {
        "host media inside-tailscale off"
    }
}

/// The command `label` succeeded. If it saved the choice to keep media inside Tailscale,
/// what was saved is known now: the read that follows takes a moment, and `M` pressed
/// before it lands must turn this setting around, not the one before it.
fn remember_saved_media_route(state: &mut State, label: &str) {
    use rdx_session::access::media::MediaRoute;
    let saved = [
        (true, MediaRoute::InsideTailscale),
        (false, MediaRoute::Any),
    ];
    let saved = saved.into_iter().find(|(on, _)| media_label(*on) == label);
    if let Some((_, route)) = saved {
        state.media_route = Some(route);
    }
}

/// `A` on the Host tab: turns around the saved choice to share this computer's sound. A
/// setting that cannot be read is saved as on, as `L` does for LAN hosting: the tab shows
/// it as off, and saving it again is what repairs it. Before the first read there is
/// nothing to turn around (`set_sound_sharing` says so).
pub(super) fn toggle_sound_sharing(state: &mut State) -> Vec<Effect> {
    let enabled = state.sound.saved.is_none_or(|saved| !saved.shares());
    set_sound_sharing(state, enabled)
}

/// `/host audio on|off` and `A`: runs `rdx host audio on|off`, which saves the setting,
/// like any command, one at a time, and the Host tab is read again. A host that is
/// starting here may be saving the setting itself, so it is left to finish. An isolated
/// interface is answered here with the command's own refusal, which the first read of the
/// host tells: until that has landed nothing is run. Turning sound off asks first
/// (`off_question`).
pub(super) fn set_sound_sharing(state: &mut State, enabled: bool) -> Vec<Effect> {
    if matches!(state.foreground, Foreground::Starting { .. }) {
        state.notify(foreground::STILL_STARTING, Tone::Warn);
        return Vec::new();
    }
    if state.sound.saved.is_none() {
        state.notify(host_code::CHECKING, Tone::Warn);
        return Vec::new();
    }
    if let Some(refusal) = isolated(state, Setting::Sound) {
        state.notify(refusal, Tone::Warn);
        return Vec::new();
    }
    let word = if enabled { "on" } else { "off" };
    let run = Run {
        argv: ["host", "audio", word].map(String::from).to_vec(),
        label: host_audio::label(enabled).into(),
        confirm: None,
        reload: Reload::Host,
    };
    request(state, run)
}

/// `/host audio`: the Host tab has the line, and a window too short for it has none, so
/// the notice says what `rdx host audio` prints as well.
fn show_sound_sharing(state: &mut State) {
    state.tab = Tab::Host;
    let said = host_audio::shown(state.sound.saved, state.sound.running);
    state.notify(said, Tone::Muted);
}

/// `V` on the Host tab (and Settings): flips the saved microphone forwarding choice (`host-mic.json`).
pub(super) fn toggle_host_mic(state: &mut State) -> Vec<Effect> {
    let enabled = state.mic.saved.is_none_or(|saved| !saved.allows());
    set_host_mic(state, enabled)
}

/// `/host mic on|off` and `V`: runs `rdx host mic on|off`, showing a confirmation card when
/// turning microphone forwarding off while a viewer is connected (or may be).
pub(super) fn set_host_mic(state: &mut State, enabled: bool) -> Vec<Effect> {
    if !host_mic::IS_SUPPORTED {
        state.notify(rdx_words::mic::cli::NO_SETTING, Tone::Warn);
        return Vec::new();
    }
    if matches!(state.foreground, Foreground::Starting { .. }) {
        state.notify(foreground::STILL_STARTING, Tone::Warn);
        return Vec::new();
    }
    if state.mic.saved.is_none() {
        state.notify(host_code::CHECKING, Tone::Warn);
        return Vec::new();
    }
    if let Some(refusal) = isolated(state, Setting::Mic) {
        state.notify(refusal, Tone::Warn);
        return Vec::new();
    }
    let word = if enabled { "on" } else { "off" };
    let run = Run {
        argv: ["host", "mic", word].map(String::from).to_vec(),
        label: host_mic::label(enabled).into(),
        confirm: None,
        reload: Reload::Host,
    };
    request(state, run)
}

/// `/host mic` / `/host mic status`: shows the Host tab and prints the saved + live + driver summary.
fn show_host_mic(state: &mut State) {
    if !host_mic::IS_SUPPORTED {
        state.notify(rdx_words::mic::cli::NO_SETTING, Tone::Warn);
        return;
    }
    state.tab = Tab::Host;
    if state.host_access == Some(host_access::Reading::Isolated) {
        state.notify(crate::host_mic::ISOLATED, Tone::Muted);
        return;
    }
    let said = host_mic::shown(state.mic.saved, state.mic.running, state.mic.driver);
    state.notify(said, Tone::Muted);
}

/// `/host media`: the Host tab has the line, and a window too short for it has none, so
/// the notice says it as well.
fn show_media_route(state: &mut State) {
    state.tab = Tab::Host;
    let words = media_route::words(state.media_route, state.media_running);
    state.notify(format!("Tailscale media: {words}"), Tone::Muted);
}

/// `P` on the Host tab (and Settings): turns around the saved choice to allow direct
/// peer-to-peer upgrades for Web Connect and guest links. A setting that cannot be read fails
/// closed as off, so toggling turns it on.
pub(super) fn toggle_host_p2p(state: &mut State) -> Vec<Effect> {
    let enabled = state.p2p.saved.is_none_or(|saved| !saved.is_allowed());
    set_host_p2p(state, enabled)
}

/// `/host p2p on|off` and `P`: runs `rdx host p2p on|off`, which saves the setting, like any
/// command, one at a time, and the Host tab is read again. Nothing is asked first: turning it
/// off does not end sessions.
pub(super) fn set_host_p2p(state: &mut State, enabled: bool) -> Vec<Effect> {
    if !host_p2p::IS_SUPPORTED {
        state.notify(rdx_words::guest::host_p2p::NO_SETTING, Tone::Warn);
        return Vec::new();
    }
    if matches!(state.foreground, Foreground::Starting { .. }) {
        state.notify(foreground::STILL_STARTING, Tone::Warn);
        return Vec::new();
    }
    if state.p2p.saved.is_none() {
        state.notify(host_code::CHECKING, Tone::Warn);
        return Vec::new();
    }
    if let Some(refusal) = isolated(state, Setting::P2p) {
        state.notify(refusal, Tone::Warn);
        return Vec::new();
    }
    let word = if enabled { "on" } else { "off" };
    let run = Run {
        argv: ["host", "p2p", word].map(String::from).to_vec(),
        label: host_p2p::label(enabled).into(),
        confirm: None,
        reload: Reload::Host,
    };
    request(state, run)
}

/// `/host p2p`: the Host tab has the line, and a window too short for it has none, so the
/// notice says what `rdx host p2p` prints as well.
fn show_host_p2p(state: &mut State) {
    state.tab = Tab::Host;
    if state.host_access == Some(host_access::Reading::Isolated) {
        state.notify(rdx_words::guest::host_p2p::ISOLATED_VIEW, Tone::Muted);
        return;
    }
    let said = host_p2p::shown(state.p2p.saved, state.p2p.running);
    state.notify(said, Tone::Muted);
}

/// A setting of the host that `L`, `M`, `A`, `V` and `P`, and their commands, switch.
#[derive(Debug, Clone, Copy)]
pub(super) enum Setting {
    Lan,
    Media,
    Sound,
    Mic,
    P2p,
}

/// The command's own refusal of a switch in an interface that `RDX_STATE_DIR` isolates: the
/// setting is the installed RDX's. Known from the first read of the host on.
pub(super) fn isolated(state: &State, setting: Setting) -> Option<&'static str> {
    let is_isolated = state.host_access == Some(host_access::Reading::Isolated);
    is_isolated.then_some(match setting {
        Setting::Lan => crate::host_lan::ISOLATED,
        Setting::Media => crate::host_media::ISOLATED,
        Setting::Sound => crate::host_audio::ISOLATED,
        Setting::Mic => crate::host_mic::ISOLATED,
        Setting::P2p => rdx_words::guest::host_p2p::ISOLATED,
    })
}

/// What a command left, with where a pairing code is had after an answer that ends by
/// saying that the running host began to listen on this network, which only the switch
/// that turned LAN hosting on ends with. The CLI's own hint names commands typed in a
/// terminal and is left out (`commands`); the interface knows who keeps the host alive,
/// and its keys.
fn with_code_hint(state: &State, outcome: CommandOutcome) -> CommandOutcome {
    match lan_hosting::code_hint(state) {
        Some(hint) => super::commands::with_code_hint(outcome, hint),
        None => outcome,
    }
}

/// Why the saved pairings cannot be searched yet, if they cannot.
fn pairings_unavailable(state: &State) -> Option<String> {
    let load = &state.pairings.load;
    match &load.error {
        Some(error) => Some(format!("Saved pairings could not be loaded: {error}")),
        None if !load.is_loaded => Some("Saved pairings are still loading.".into()),
        None => None,
    }
}

fn forget_selected(state: &mut State) -> Vec<Effect> {
    if let Some(reason) = pairings_unavailable(state) {
        state.notify(reason, Tone::Warn);
        return Vec::new();
    }
    let Some(id) = state.selected_pairing().map(|row| row.id.clone()) else {
        state.notify("No pairing selected.", Tone::Warn);
        return Vec::new();
    };
    run_input(state, &format!("forget {id}"), 0)
}

/// What the field of the card `n` opens starts from, and which automatic name that is, if it
/// is one: the name the row shows, because a field that held another name would save that
/// one on Enter. A name worked out on the spot is what a computer announced, which may be
/// longer than a name or hold characters a name cannot: the field starts from as much of it
/// as could be saved, so that it is never refused for what the card itself put there. The
/// time a computer paired is shown in the row and left out of the field: it is not a name to
/// go on typing from.
fn field_start(shown: &Shown) -> (String, Option<String>) {
    match shown {
        Shown::Nickname(name) => (name.clone(), None),
        Shown::Automatic(name) if !pairing_names::is_time_of_pairing(name) => {
            let name = pairing_names::automatic(name);
            (name.clone().unwrap_or_default(), name)
        }
        Shown::Automatic(_) | Shown::Unnamed(_) => (String::new(), None),
    }
}

/// `n` on the Pairings tab: opens the name card for the selected pairing, starting from the
/// name its row shows. A forgotten pairing keeps no name.
fn name_selected(state: &mut State) -> Vec<Effect> {
    if is_busy(state) {
        return Vec::new();
    }
    if let Some(reason) = pairings_unavailable(state) {
        state.notify(reason, Tone::Warn);
        return Vec::new();
    }
    let Some(row) = state.selected_pairing() else {
        state.notify("No pairing selected.", Tone::Warn);
        return Vec::new();
    };
    if row.saved.status == devices::Status::Forgotten {
        state.notify(FORGOTTEN_HAS_NO_NAME, Tone::Warn);
        return Vec::new();
    }
    let card = asked_card(state, row);
    state.overlay = Some(Overlay::Name(card));
    Vec::new()
}

/// The card `n` opens for the pairing in `row`.
fn asked_card(state: &State, row: &PairingRow) -> NameCard {
    let shown = names::of_pairing(state, row);
    let (input, suggested) = field_start(&shown);
    let reported = row.saved.reported_name.as_ref();
    let shows_reported = matches!(&shown, Shown::Automatic(name) if reported == Some(name));
    NameCard {
        id: row.id.clone(),
        relationship: roles(&saved_pairings(state), &row.id).join(" and "),
        input,
        is_edited: false,
        suggested,
        has_saved_name: names::has_name_to_clear(state, &row.id),
        shows_reported,
        occasion: Naming::Asked,
        closes_at: None,
        guard_until: None,
    }
}

/// `/name <id>` with nothing behind it: the card that `n` opens, for the pairing the id
/// names, which is resolved like the one `/forget` takes. Nothing is changed by it. The
/// palette fills in an id, and the Enter after that must not take a name away, least of all
/// the time a computer paired, which cannot be given again.
fn ask_name(state: &mut State, prefix: &str) -> Vec<Effect> {
    let Some(id) = resolve_pairing(state, prefix) else {
        return Vec::new();
    };
    // The id was found among these rows. A computer saved in both roles has two: the card
    // starts from the one the Pairings tab lists first, and names both roles.
    let is_live = |row: &&PairingRow| row.saved.status != devices::Status::Forgotten;
    let mut rows = state.pairings.items.iter().filter(is_live);
    if let Some(row) = rows.find(|row| row.id == id) {
        let card = asked_card(state, row);
        state.overlay = Some(Overlay::Name(card));
    }
    Vec::new()
}

/// `/name <id> <nickname>` and `/name <id> --clear`: the id is resolved like the one
/// `/forget` takes. Clearing answers as the card of `n` does where the lists show no saved
/// name: the command would say the same, or remove the time a computer paired, which is
/// saved under the id of a host this computer joins and never shown for it, or behind the
/// name a computer reported. While the names could not be read the lists do not know what
/// is saved, and the command says why nothing can be changed.
fn name_pairing(state: &mut State, prefix: &str, nickname: Option<&str>) -> Vec<Effect> {
    let Some(id) = resolve_pairing(state, prefix) else {
        return Vec::new();
    };
    let has_read_names = state.pairings_note.is_none();
    if nickname.is_none() && has_read_names && !names::has_name_to_clear(state, &id) {
        state.notify(NO_NAME_TO_CLEAR, Tone::Muted);
        return Vec::new();
    }
    run_name(state, &id, nickname)
}

/// Runs what was typed, or the highlighted command when it is only part of a name.
fn run_input(state: &mut State, input: &str, selected: usize) -> Vec<Effect> {
    state.overlay = None;
    match palette::resolve(input, selected) {
        Resolved::Notice(text) => {
            state.notify(text, Tone::Warn);
            Vec::new()
        }
        Resolved::Internal(internal) => run_internal(state, internal),
        Resolved::Forget { id } => forget_card(state, &id),
        Resolved::Name { id, name } => name_pairing(state, &id, name.as_deref()),
        Resolved::AskName { id } => ask_name(state, &id),
        Resolved::Join { value } => join::join_typed(state, value),
        Resolved::Open { value } => join::open_typed(state, value),
        Resolved::OpenOn {
            value,
            display,
            app,
        } => join::open_typed_on(state, value, display, app),
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        Resolved::StreamApps { value, app } => stream_pick::request(state, value, app),
        Resolved::Run(run) => request(state, run),
    }
}

fn run_internal(state: &mut State, internal: Internal) -> Vec<Effect> {
    match internal {
        Internal::Refresh => return refresh_all(state),
        Internal::ShowPairings => state.tab = Tab::Pairings,
        Internal::ShowDoctor => state.tab = Tab::Doctor,
        Internal::Help => state.overlay = Some(Overlay::Help),
        Internal::Log => open_log(state),
        #[cfg(any(
            target_os = "macos",
            target_os = "linux",
            all(target_os = "windows", feature = "windows-host-catalog")
        ))]
        Internal::HostCode => return host_code::on_code_key(state),
        #[cfg(any(
            target_os = "macos",
            target_os = "linux",
            all(target_os = "windows", feature = "windows-host-catalog")
        ))]
        Internal::HostUp { flags, qr } => return foreground::start(state, flags, qr),
        Internal::LanHosting(enabled) => return set_lan_hosting(state, enabled),
        Internal::HostGuest(command) => return super::guest::start(state, command),
        Internal::GuestOff => return super::guest::turn_off(state),
        Internal::ShowHost => state.tab = Tab::Host,
        Internal::MediaInsideTailscale(enabled) => return set_media_route(state, enabled),
        Internal::ShowHostMedia => show_media_route(state),
        Internal::SoundSharing(enabled) => return set_sound_sharing(state, enabled),
        Internal::ShowHostAudio => show_sound_sharing(state),
        Internal::HostMic(enabled) => return set_host_mic(state, enabled),
        Internal::ShowHostMic => show_host_mic(state),
        Internal::HostP2p(enabled) => return set_host_p2p(state, enabled),
        Internal::ShowHostP2p => show_host_p2p(state),
        Internal::WebPassword => super::web_password::open(state),
        Internal::HostAccess(AccessCommand::Show) => return host_access::open(state),
        Internal::HostAccess(AccessCommand::SnippetDevices) => {
            return host_access::open_to_select(state)
        }
        Internal::HostAccess(AccessCommand::Snippet(source)) => {
            return host_access::open_snippet(state, source)
        }
        // The palette builds no such command: a device is waited for from the card, where it
        // is selected and no name has to be looked up again.
        Internal::HostAccess(AccessCommand::Wait(_)) => {
            state.notify(host_access::WAIT_IN_CARD, Tone::Warn);
            return Vec::new();
        }
        Internal::HostAccess(AccessCommand::Delegated(cmd)) => {
            let mut out = Vec::new();
            match crate::host_access::run(AccessCommand::Delegated(cmd), &mut out) {
                Ok(()) => {
                    let line = String::from_utf8_lossy(&out)
                        .lines()
                        .next()
                        .unwrap_or(rdx_words::DELEGATED_SCOPE)
                        .to_owned();
                    state.notify(line, Tone::Good);
                }
                Err(error) => state.notify(error, Tone::Warn),
            }
            return Vec::new();
        }
        Internal::Quit => return quit::request(state),
        Internal::Disconnect => return join::disconnect(state),
        Internal::Detach => return join::detach(state),
        Internal::Listen(want) => return listen::toggle(state, want),
        Internal::Track(None) => return tracking::open(state),
        Internal::Track(Some(name)) => return tracking::by_name(state, TrackQuery::Track(name)),
        Internal::Untrack(name) => return tracking::by_name(state, TrackQuery::Untrack(name)),
        Internal::Theme(kind) => return settings::set_theme(state, kind),
        Internal::Settings => return settings::open(state),
        Internal::SignIn(email) => return super::account::open(state, email),
    }
    Vec::new()
}

/// Only one command runs at a time, so a second request is turned away with a notice.
pub(super) fn is_busy(state: &mut State) -> bool {
    let busy = state.running.is_some();
    if busy {
        state.notify(BUSY_NOTICE, Tone::Warn);
    }
    busy
}

fn request(state: &mut State, run: Run) -> Vec<Effect> {
    // Another computer's update is asked beside the command that runs, so it is not turned
    // away for one; its own card still asks first.
    if let Some((machine, is_check)) = remote_update::asked_of(&run.argv) {
        return match run.confirm {
            Some(confirm) => {
                state.overlay = Some(Overlay::Confirm(card(state, confirm, &run)));
                Vec::new()
            }
            None => remote_update::start(state, machine, is_check),
        };
    }
    if foreground::is_refused(state, &run.argv) {
        return foreground::take_over(state, &run.argv).unwrap_or_default();
    }
    if !foreground::takes_over(state, &run.argv) && is_busy(state) {
        return Vec::new();
    }
    match run.confirm.or_else(|| off_question(state, &run.argv)) {
        Some(confirm) => {
            state.overlay = Some(Overlay::Confirm(card(state, confirm, &run)));
            Vec::new()
        }
        None => run_command(state, run.argv, run.label, run.reload),
    }
}

/// What the one card asks when a command turns off both LAN hosting and sound sharing,
/// each of which would have asked: what the person confirms is what is saved.
const BOTH_OFF: Confirm = Confirm {
    title: "Turn LAN hosting and sound sharing off?",
    body: "A viewer is connected. If it joined over this network, its session ends now. If it asked for sound, that stops within about two seconds. Saved pairings are kept.",
};

/// The same where either question was asked of a host that could not be checked or was not
/// read: nothing is said to end or stop that is not known to.
const BOTH_OFF_MAYBE: Confirm = Confirm {
    title: "Turn LAN hosting and sound sharing off?",
    body: "A viewer may be connected. If it joined over this network, its session may end now. If it asked for sound, that may stop within about two seconds. Saved pairings are kept.",
};

/// Whether a parsed command turns LAN hosting, sound sharing, or microphone forwarding off.
fn turns_off(action: &crate::Action) -> (bool, bool, bool) {
    use crate::host_audio::Command::Set as AudioSet;
    use crate::host_lan::Command::Hosting;
    use crate::host_mic::Command::Set as MicSet;
    use crate::Action::{HostAudio, HostLan, HostMic};
    match action {
        HostLan(Hosting { enabled: false }) => (true, false, false),
        HostAudio(AudioSet { enabled: false }) => (false, true, false),
        HostMic(MicSet { enabled: false }) => (false, false, true),
        start => {
            let (flags, _) = palette::peel(start);
            (
                flags.lan == Some(false),
                flags.audio == Some(false),
                flags.mic == Some(false),
            )
        }
    }
}

const MULTI_OFF_WITH_MIC: Confirm = Confirm {
    title: "Turn these host settings off?",
    body: "A viewer is connected. Affected local sessions, sound, or microphone forwarding will stop immediately.",
};

const MULTI_OFF_WITH_MIC_MAYBE: Confirm = Confirm {
    title: "Turn these host settings off?",
    body: "A viewer may be connected. Affected local sessions, sound, or microphone forwarding may stop immediately.",
};

/// The question before a command that turns LAN hosting, sound sharing, or microphone
/// forwarding off (`rdx host lan|audio|mic off` or `--no-lan|--no-audio|--no-mic`).
fn off_question(state: &State, argv: &[String]) -> Option<Confirm> {
    let (is_lan, is_sound, is_mic) = turns_off(&crate::parse(argv).ok()?);
    let lan = is_lan.then(|| lan_hosting::confirm_off(state)).flatten();
    let sound = is_sound.then(|| host_audio::confirm_off(state)).flatten();
    let mic = is_mic.then(|| host_mic::confirm_off(state)).flatten();
    match (lan, sound, mic) {
        (Some(lan), Some(sound), None) => {
            let is_sure = lan_hosting::is_definite(&lan) && host_audio::is_definite(&sound);
            Some(if is_sure { BOTH_OFF } else { BOTH_OFF_MAYBE })
        }
        (Some(lan), None, Some(mic)) => {
            let is_sure = lan_hosting::is_definite(&lan) && host_mic::is_definite(&mic);
            Some(if is_sure {
                MULTI_OFF_WITH_MIC
            } else {
                MULTI_OFF_WITH_MIC_MAYBE
            })
        }
        (None, Some(sound), Some(mic)) => {
            let is_sure = host_audio::is_definite(&sound) && host_mic::is_definite(&mic);
            Some(if is_sure {
                MULTI_OFF_WITH_MIC
            } else {
                MULTI_OFF_WITH_MIC_MAYBE
            })
        }
        (Some(lan), Some(sound), Some(mic)) => {
            let is_sure = lan_hosting::is_definite(&lan)
                && host_audio::is_definite(&sound)
                && host_mic::is_definite(&mic);
            Some(if is_sure {
                MULTI_OFF_WITH_MIC
            } else {
                MULTI_OFF_WITH_MIC_MAYBE
            })
        }
        (card @ Some(_), None, None)
        | (None, card @ Some(_), None)
        | (None, None, card @ Some(_)) => card,
        (None, None, None) => None,
    }
}

/// The computer a command asks to update, which the card says under its title: the title
/// says "that computer", and the host the answer is about is the one named here.
fn other_computer(argv: &[String]) -> Option<String> {
    match crate::parse(argv) {
        Ok(crate::Action::Update(crate::update::Command::Remote {
            machine,
            is_check: false,
        })) => Some(machine),
        _ => None,
    }
}

/// The card of a question that a command's catalog entry asks, or that is asked before LAN
/// hosting or sound sharing is turned off. Each of them ends a session, stops a viewer's
/// sound or opens a way in: stopping the host, removing sign-in startup, the firewall rules,
/// and LAN hosting or sound off. So each takes no key at first (`ANSWER_GUARD`).
fn card(state: &State, confirm: Confirm, run: &Run) -> ConfirmCard {
    ConfirmCard {
        title: confirm.title.into(),
        detail: other_computer(&run.argv),
        lines: vec![confirm.body.into()],
        argv: run.argv.clone(),
        label: run.label.clone(),
        reload: run.reload,
        selected: ConfirmCard::CANCEL,
        guard_until: Some(state.now + ANSWER_GUARD),
    }
}

/// A command about the host this interface started is answered by the interface itself,
/// whatever else runs: it never reaches the command worker. For the others, "busy" is also
/// checked here because a card can be confirmed after another command has started.
fn run_command(state: &mut State, argv: Vec<String>, label: String, reload: Reload) -> Vec<Effect> {
    if let Some((machine, is_check)) = remote_update::asked_of(&argv) {
        return remote_update::start(state, machine, is_check);
    }
    if let Some(effects) = foreground::take_over(state, &argv) {
        return effects;
    }
    if is_busy(state) {
        return Vec::new();
    }
    if reload == Reload::PairingsReleasingStore {
        return run_releasing_store(state, argv, label, reload);
    }
    state.running = Some(RunningCommand { label, reload });
    vec![Effect::RunCommand { argv }]
}

/// A session may have opened since the card did, and it would hold the store for as long as it
/// lasts, so this is checked again when the command starts. So is a listening watch the worker
/// is still starting.
fn run_releasing_store(
    state: &mut State,
    argv: Vec<String>,
    label: String,
    reload: Reload,
) -> Vec<Effect> {
    if state.session.is_active() {
        state.notify(DISCONNECT_FIRST, Tone::Warn);
        return Vec::new();
    }
    // The worker lets go of the store only after the watch it is starting, which may take
    // longer than the command waits for the store.
    if state.listen_request.is_some() {
        state.notify(LISTENING_STARTS, Tone::Warn);
        return Vec::new();
    }
    state.running = Some(RunningCommand { label, reload });
    vec![Effect::RunReleasingStore { argv }]
}

fn saved_pairings(state: &State) -> Vec<devices::Pairing> {
    let rows = state.pairings.items.iter();
    rows.map(|row| row.saved.clone()).collect()
}

/// The one saved pairing `prefix` names, by the CLI's own matching. None after a notice that
/// says why there is none to act on now.
fn resolve_pairing(state: &mut State, prefix: &str) -> Option<String> {
    if is_busy(state) {
        return None;
    }
    if let Some(reason) = pairings_unavailable(state) {
        state.notify(reason, Tone::Warn);
        return None;
    }
    let text = match devices::matching_ids(&saved_pairings(state), prefix).as_slice() {
        [] => format!("No saved pairing matches {prefix}."),
        [id] => return Some(id.clone()),
        ids => {
            let listed: Vec<String> = ids.iter().map(|id| with_whole_id(state, id)).collect();
            let listed = listed.join(", ");
            format!("{prefix} matches more than one pairing: {listed}. Use a longer id.")
        }
    };
    state.notify(text, Tone::Warn);
    None
}

/// A pairing among several that share the beginning of their ids: what the interface calls
/// it, and the whole id, which is what has to be typed further to choose it.
fn with_whole_id(state: &State, id: &str) -> String {
    match names::called(state, id) {
        Some(name) => format!("{name} ({id})"),
        None => id.to_owned(),
    }
}

/// Resolves `prefix` with the CLI's own matching, so the card names exactly one pairing.
fn forget_card(state: &mut State, prefix: &str) -> Vec<Effect> {
    if let Some(id) = resolve_pairing(state, prefix) {
        let name = names::called(state, &id);
        let card = forget_confirm(state, &id, name.as_deref());
        open_forget_card(state, card);
    }
    Vec::new()
}

/// A forget that needs the viewer's pairing store cannot have one open: its own session holds
/// the store for as long as it lasts, unlike its discovery, which can be paused.
fn open_forget_card(state: &mut State, card: ConfirmCard) {
    if card.reload == Reload::PairingsReleasingStore && state.session.is_active() {
        state.notify(DISCONNECT_FIRST, Tone::Warn);
    } else {
        state.overlay = Some(Overlay::Confirm(card));
    }
}

/// The pairings saved under `id` that are not forgotten. One device can be saved in both
/// roles when each computer paired with the other.
fn live_roles<'a>(saved: &'a [devices::Pairing], id: &str) -> Vec<&'a devices::Pairing> {
    let is_live = |pairing: &&devices::Pairing| {
        pairing.id == id && pairing.status != devices::Status::Forgotten
    };
    saved.iter().filter(is_live).collect()
}

/// What the pairing `id` is to this computer, in the CLI's words.
fn roles(saved: &[devices::Pairing], id: &str) -> Vec<&'static str> {
    let live = live_roles(saved, id);
    live.iter()
        .map(|pairing| pairing.relationship.label())
        .collect()
}

/// `name` is what the interface calls the pairing: its name, or the label of one without a
/// name. The title then says which computer is forgotten, and the id is the dim line under
/// it. Forgetting cannot be undone and ends the session of a device a host forgets, and one
/// key on the Pairings tab asks for it, so the card takes no key at first
/// (`ANSWER_GUARD`), like the other questions that end a session.
fn forget_confirm(state: &State, id: &str, name: Option<&str>) -> ConfirmCard {
    let saved = &saved_pairings(state);
    // Only a computer this one joins is stored by the viewer; the host's own are revoked by the host.
    let is_viewer_store = live_roles(saved, id)
        .iter()
        .any(|pairing| pairing.relationship == devices::Relationship::JoinableHost);
    let title = match name {
        Some(name) => format!("Forget {}?", names::with_short_id(name, id)),
        None => "Forget this pairing?".into(),
    };
    ConfirmCard {
        title,
        detail: Some(format!("{id} ({})", roles(saved, id).join(" and "))),
        lines: vec!["Pairing it again needs a new code.".into()],
        argv: ["devices", "forget", id].map(String::from).to_vec(),
        label: format!("forget {id}"),
        reload: if is_viewer_store {
            Reload::PairingsReleasingStore
        } else {
            Reload::Pairings
        },
        selected: ConfirmCard::CANCEL,
        guard_until: Some(state.now + ANSWER_GUARD),
    }
}

/// The viewer that owns a handed-off window holds the pairing store for as long as the window
/// is open, and nothing here can see when it closes. Only the failure that says the store is in
/// use points at that window; any other has a cause of its own.
fn is_window_holding_store(state: &State, run: &RunningCommand, outcome: &CommandOutcome) -> bool {
    let held = devices::in_use_message(devices::Relationship::JoinableHost);
    run.reload == Reload::PairingsReleasingStore
        && outcome.error.as_deref() == Some(held)
        && state.has_handed_off
}

pub fn command_done(state: &mut State, outcome: CommandOutcome) -> Vec<Effect> {
    let Some(running) = state.running.take() else {
        return Vec::new();
    };
    let outcome = with_code_hint(state, outcome);
    notify_result(state, &running, &outcome);
    let has_succeeded = outcome.error.is_none();
    if has_succeeded {
        remember_saved_lan_hosting(state, &running.label);
        remember_saved_media_route(state, &running.label);
        state.sound.remember_saved(&running.label);
        state.mic.remember_saved(&running.label);
        state.p2p.remember_saved(&running.label);
    }
    let what = running.reload;
    let label = running.label;
    let mut lines = outcome.lines;
    lines.extend(outcome.error);
    if outcome.was_redacted {
        lines.push(PAIRING_CODE_NOTICE.into());
    }
    state.record(LogEntry {
        label: label.clone(),
        has_succeeded,
        lines,
    });
    // A quit that waited for this command to hand the host over stays when it failed.
    if !has_succeeded {
        state.quit_after_transfer = false;
    }
    // A failure can still have changed something (forgetting both roles stops at the first
    // error), so the screen is always read again.
    foreground::lan_saved(state, has_succeeded);
    let mut effects = reload(state, what);
    effects.extend(foreground::after_command(state, &label, has_succeeded));
    effects
}

/// The notice of a finished command: its last line, or why it failed. The answer of a LAN
/// switch, also of one whose save failed, is marked as such: what the host started here
/// reports of LAN hosting a moment later leaves it in place (`foreground::on_event`).
fn notify_result(state: &mut State, running: &RunningCommand, outcome: &CommandOutcome) {
    let (text, tone) = result_notice(&running.label, outcome);
    let mut text = name_first(state, &running.label, text);
    if is_window_holding_store(state, running, outcome) {
        text = format!("{text} {WINDOW_HOLDS_STORE}");
    }
    state.notify(text, tone);
    if let Some(notice) = &mut state.notice {
        notice.is_lan_answer = lan_switch(&running.label).is_some();
    }
}

/// The CLI's lines about a pairing lead with its id, and so does a failure, whose label holds
/// the id. The notice says what the interface calls that pairing, with the id only as a
/// detail, so the id never stands alone there. The lists still hold the pairing as it was
/// before the command: they are read again after this. The activity log keeps the CLI's own
/// lines.
fn name_first(state: &State, label: &str, text: String) -> String {
    let command = label.split_once(' ').and_then(|(verb, id)| {
        let doing = PAIRING_COMMANDS.iter().find(|(known, _)| *known == verb)?;
        Some((doing.1, id, lead_name(state, id, &text)?))
    });
    let Some((doing, id, called)) = command else {
        return text;
    };
    let named = names::with_short_id(&called, id);
    let mut leads = vec![
        (
            format!("{label} failed:"),
            format!("{doing} {named} failed:"),
        ),
        (
            format!("The name of {id} "),
            format!("The name of {named} "),
        ),
        (format!("{id} "), format!("{named} ")),
    ];
    leads.extend(forgot_leads(state, id, &named));
    for (bare, with_name) in leads {
        if let Some(rest) = text.strip_prefix(&bare) {
            return format!("{with_name}{rest}");
        }
    }
    text
}

/// What the notice about the pairing `id` calls it: what the lists call it, except where the
/// CLI's line says that its saved name was cleared. That line is led by the name that went:
/// the lists may show the pairing under another one, such as the name that computer
/// reported, which clearing leaves as it is.
fn lead_name(state: &State, id: &str, text: &str) -> Option<String> {
    let is_cleared = text.starts_with(&format!("{id} {}", devices::NO_LONGER_NAMED));
    let cleared = names::saved_name(state, id).filter(|_| is_cleared);
    let cleared = cleared.map(str::to_owned);
    cleared.or_else(|| names::called(state, id))
}

/// How the CLI leads the line about a forgotten pairing, by its id or by the name it prints for
/// that pairing with the id, and what the notice says in its place. The CLI knows only the
/// name that is saved and the one a computer reported, and that is not always what the
/// interface calls the pairing: the lists and the card that asked show the name worked out now
/// for a host before an automatic one that is saved. The
/// line about the host is led by what the host's own row is called: a computer saved in both
/// roles whose pairing as a host was only begun may be called by the time it paired with
/// this one, which reads "Viewer paired" and is no name for the host that is forgotten.
fn forgot_leads(state: &State, id: &str, named: &str) -> Vec<(String, String)> {
    let host = names::called_as_host(state, id);
    let host = host.map_or_else(|| named.to_owned(), |name| names::with_short_id(&name, id));
    let said = [("viewer", named), ("host", host.as_str())];
    let by_id = |(role, called): (&str, &str)| {
        let lead = format!("Forgot {role} {id}.");
        (lead, format!("Forgot {called}."))
    };
    let mut leads: Vec<(String, String)> = said.into_iter().map(by_id).collect();
    // The CLI calls each role by the name its own row is shown under there: a computer that
    // controls this one by the name it reported, when it has no nickname.
    let rows = state.pairings.items.iter().filter(|row| row.id == id);
    let mut by_cli: Vec<&str> = rows.filter_map(names::printed).collect();
    by_cli.dedup();
    for shown in by_cli {
        let by_name = |(role, called): (&str, &str)| {
            let lead = format!("Forgot {role} {shown} ({id}).");
            (lead, format!("Forgot {called}."))
        };
        leads.extend(said.into_iter().map(by_name));
    }
    leads
}

/// The commands whose label ends in a pairing's id, and what a failed one was doing.
const PAIRING_COMMANDS: [(&str, &str); 2] = [("forget", "Forgetting"), ("name", "Naming")];

fn result_notice(label: &str, outcome: &CommandOutcome) -> (String, Tone) {
    if let Some(error) = &outcome.error {
        return (format!("{label} failed: {error}"), Tone::Bad);
    }
    if outcome.was_redacted {
        return (PAIRING_CODE_NOTICE.into(), Tone::Warn);
    }
    if let Some(caveat) = kept_in_job(&outcome.lines) {
        return (caveat.into(), Tone::Warn);
    }
    // A status answers in its first line (whether a host runs, for this computer's own); the
    // other lines are in the activity log. Every other command ends with its result.
    let answer = if label == "host status" {
        outcome.lines.first()
    } else {
        outcome.lines.last()
    };
    let text = answer.cloned().unwrap_or_else(|| format!("{label}: done"));
    // A saved setting that the running host was not seen to take is no success of what
    // the person asked for.
    let is_unconfirmed = is_setting_unconfirmed(&outcome.lines);
    let tone = if is_unconfirmed {
        Tone::Warn
    } else {
        Tone::Good
    };
    (text, tone)
}

fn reload(state: &mut State, what: Reload) -> Vec<Effect> {
    let mut effects = match what {
        Reload::Nothing => return Vec::new(),
        Reload::DeviceGroups => return vec![Effect::LoadDeviceGroups],
        Reload::Names => {
            return vec![Effect::LoadPairings {
                seq: state.pairings.load.begin(),
            }]
        }
        Reload::Pairings => vec![Effect::LoadPairings {
            seq: state.pairings.load.begin(),
        }],
        // Discovery starts first so the viewer has the store again before the lists read it,
        // unless a question to another computer's host still reads the store: its end starts
        // discovery again.
        Reload::PairingsReleasingStore => {
            let mut effects = Vec::new();
            if !state.is_store_released() {
                effects.push(Effect::Session(SessionCommand::RestartDiscovery));
            }
            effects.push(Effect::LoadPairings {
                seq: state.pairings.load.begin(),
            });
            effects
        }
        Reload::Host => reload_host(state),
    };
    effects.extend(tailnet::begin_pass(state));
    effects
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::{Pairing, Relationship, Status};
    use crate::tui::app::{
        init, update, Msg, HOST_POLL_INTERVAL, LAN_RETRY_INTERVAL, REFRESH_INTERVAL,
    };
    use crate::tui::host_status::{HostInfo, HostMode, HostStatus};
    use crate::tui::model::{DeviceRow, PairingRow, SourceKind, StatusKind};
    use crate::tui::session::SessionEvent;
    use crate::tui::state::Session;
    use crate::tui::state::{LOG_LIMIT, NOTICE_TTL};
    use crate::tui::ui::theme::{Theme, ThemeKind};
    use ratatui::crossterm::event::{MouseEvent, MouseEventKind};
    use ratatui::layout::Size;
    use std::time::Instant;

    fn start() -> State {
        let (mut state, _) = init(Instant::now(), Size::new(80, 24));
        state.pairings.items = vec![
            pairing("a1b2c3d4e5f6", Relationship::JoinableHost, Status::Paired),
            pairing("a1b2ffff0000", Relationship::JoinableHost, Status::Pending),
            pairing(
                "9f8e7d6c5b4a",
                Relationship::JoinableHost,
                Status::Forgotten,
            ),
            pairing(
                "77aa88bb99cc",
                Relationship::ControlsThisComputer,
                Status::Paired,
            ),
        ];
        let seq = state.pairings.load.begin();
        state.pairings.load.accept(seq);
        state
    }

    fn pairing(id: &str, relationship: Relationship, status: Status) -> PairingRow {
        PairingRow::from_pairing(&Pairing {
            id: id.into(),
            relationship,
            status,
            address: Some("192.0.2.4:49379".into()),
            name: None,
            name_kind: None,
            reported_name: None,
            handle: None,
        })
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

    /// The time passes in which a question that ends a session or opens a way in takes no
    /// key: the person has had it in front of them.
    fn read_the_card(state: &mut State) {
        state.now += ANSWER_GUARD;
    }

    fn type_text(state: &mut State, text: &str) {
        for c in text.chars() {
            key(state, KeyCode::Char(c));
        }
    }

    /// Opens the palette, types `input` and presses Enter.
    fn command(state: &mut State, input: &str) -> Vec<Effect> {
        key(state, KeyCode::Char('/'));
        type_text(state, input);
        key(state, KeyCode::Enter)
    }

    fn notice(state: &State) -> &str {
        &state.notice.as_ref().expect("a notice").text
    }

    fn argv(words: &[&str]) -> Effect {
        Effect::RunCommand {
            argv: words.iter().map(ToString::to_string).collect(),
        }
    }

    fn card(state: &State) -> &ConfirmCard {
        match &state.overlay {
            Some(Overlay::Confirm(card)) => card,
            other => panic!("expected a confirmation card, found {other:?}"),
        }
    }

    fn done(lines: &[&str], error: Option<&str>, was_redacted: bool) -> Msg {
        Msg::CommandDone(CommandOutcome {
            lines: lines.iter().map(ToString::to_string).collect(),
            error: error.map(ToString::to_string),
            was_redacted,
        })
    }

    #[test]
    fn the_palette_opens_filters_completes_and_closes() {
        let mut state = start();
        key(&mut state, KeyCode::Char('/'));
        let Some(Overlay::Palette(palette)) = &state.overlay else {
            panic!("palette not open");
        };
        assert_eq!(palette.input, "");
        type_text(&mut state, "ho");
        key(&mut state, KeyCode::Down);
        key(&mut state, KeyCode::Down);
        let Some(Overlay::Palette(palette)) = &state.overlay else {
            panic!("palette closed");
        };
        assert_eq!((palette.input.as_str(), palette.selected), ("ho", 2));
        key(&mut state, KeyCode::Up);
        key(&mut state, KeyCode::Tab);
        let Some(Overlay::Palette(palette)) = &state.overlay else {
            panic!("palette closed");
        };
        assert!(palette.input.starts_with("host "), "{}", palette.input);
        assert_eq!(palette.selected, 0);
        key(&mut state, KeyCode::Backspace);
        key(&mut state, KeyCode::Esc);
        assert_eq!(state.overlay, None);
        assert!(state.notice.is_none());
    }

    #[test]
    fn backspace_on_an_empty_prompt_closes_it_and_the_selection_stays_in_range() {
        let mut state = start();
        key(&mut state, KeyCode::Char('/'));
        for _ in 0..palette::matches("").len() {
            key(&mut state, KeyCode::Down);
        }
        let Some(Overlay::Palette(palette)) = &state.overlay else {
            panic!("palette closed");
        };
        assert_eq!(palette.selected, palette::matches("").len() - 1);
        key(&mut state, KeyCode::Backspace);
        assert_eq!(state.overlay, None);
    }

    #[test]
    fn typed_letters_go_to_the_palette_and_control_chords_do_not() {
        let mut state = start();
        key(&mut state, KeyCode::Char('/'));
        type_text(&mut state, "rql4?1");
        chord(&mut state, KeyCode::Char('u'), KeyModifiers::CONTROL);
        let Some(Overlay::Palette(palette)) = &state.overlay else {
            panic!("palette closed");
        };
        assert_eq!(palette.input, "rql4?1");
        assert_eq!(state.tab, Tab::Devices);
        assert!(!state.should_quit);
        for _ in 0..2 {
            chord(&mut state, KeyCode::Char('c'), KeyModifiers::CONTROL);
        }
        assert!(state.should_quit);
    }

    #[test]
    fn a_partial_name_runs_the_highlighted_command() {
        let mut state = start();
        let effects = command(&mut state, "ref");
        assert_eq!(state.overlay, None);
        assert!(effects
            .iter()
            .any(|e| matches!(e, Effect::LoadDevices { .. })));
        assert!(effects
            .iter()
            .any(|e| matches!(e, Effect::LoadPairings { .. })));
        assert!(state.running.is_none());
    }

    #[test]
    fn commands_without_a_card_run_the_cli_words_the_parser_accepts() {
        let cases: [(&str, &[&str]); 3] = [
            ("host detach", &["host", "--detach"]),
            ("host daemon", &["host", "--daemon"]),
            ("version", &["--version"]),
        ];
        for (input, words) in cases {
            let mut state = start();
            let effects = command(&mut state, input);
            assert_eq!(effects, vec![argv(words)], "{input}");
            assert_eq!(state.running.as_ref().unwrap().label, input);
            assert_eq!(state.overlay, None);
        }
    }

    #[test]
    fn stateful_commands_wait_behind_a_card_that_defaults_to_cancel() {
        let cases: [(&str, &[&str]); 2] = [
            ("host down", &["host", "down"]),
            ("host daemon-remove", &["host", "--daemon-remove"]),
        ];
        for (input, words) in cases {
            let mut state = start();
            assert!(command(&mut state, input).is_empty(), "{input}");
            let shown = card(&state);
            assert_eq!(shown.selected, ConfirmCard::CANCEL);
            assert_eq!(shown.argv, words);
            assert!(state.running.is_none());
        }
    }

    /// A Windows console delivers pasted text as keys, so text with `x` or `D` in it and a
    /// `y` after it, or a `k` and the end of a line, would stop a host or take its sign-in
    /// startup away unread, and text with an `f` in it would forget the selected pairing
    /// for good. A question that ends a session or opens a way in therefore takes no key
    /// at first, and stays as it opened, with Cancel selected.
    #[test]
    fn a_question_that_ends_a_session_takes_no_key_that_came_with_the_one_that_opened_it() {
        let pasted = [
            KeyCode::Char('y'),
            KeyCode::Char('k'),
            KeyCode::Enter,
            KeyCode::Esc,
        ];
        let forgets = Effect::RunReleasingStore {
            argv: ["devices", "forget", "a1b2c3d4e5f6"]
                .map(String::from)
                .to_vec(),
        };
        for (tab, opens, answered) in [
            (Tab::Host, 'x', argv(&["host", "down"])),
            (Tab::Host, 'D', argv(&["host", "--daemon-remove"])),
            (Tab::Pairings, 'f', forgets),
        ] {
            let mut state = start();
            state.tab = tab;
            key(&mut state, KeyCode::Char(opens));
            for with_it in pasted {
                assert!(key(&mut state, with_it).is_empty(), "{opens} {with_it:?}");
                assert_eq!(card(&state).selected, ConfirmCard::CANCEL, "{opens}");
            }
            assert!(state.running.is_none(), "{opens}");
            read_the_card(&mut state);
            assert_eq!(key(&mut state, KeyCode::Char('y')), [answered], "{opens}");
        }
    }

    #[test]
    fn a_card_runs_only_on_an_explicit_confirm() {
        let open = || {
            let mut state = start();
            command(&mut state, "host down");
            read_the_card(&mut state);
            state
        };
        let mut state = open();
        assert!(key(&mut state, KeyCode::Enter).is_empty());
        assert!(state.overlay.is_none() && state.running.is_none());

        for cancel in [KeyCode::Esc, KeyCode::Char('n')] {
            let mut state = open();
            assert!(key(&mut state, cancel).is_empty(), "{cancel:?}");
            assert_eq!(state.overlay, None);
            assert!(state.running.is_none());
        }
        let mut state = open();
        assert_eq!(
            key(&mut state, KeyCode::Char('y')),
            vec![argv(&["host", "down"])]
        );
        assert_eq!(state.overlay, None);
        assert_eq!(state.running.as_ref().unwrap().reload, Reload::Host);

        let mut state = open();
        key(&mut state, KeyCode::Up);
        assert_eq!(card(&state).selected, ConfirmCard::CONFIRM);
        assert_eq!(
            key(&mut state, KeyCode::Enter),
            vec![argv(&["host", "down"])]
        );

        let mut state = open();
        key(&mut state, KeyCode::Up);
        key(&mut state, KeyCode::Down);
        assert_eq!(card(&state).selected, ConfirmCard::CANCEL);
        assert!(key(&mut state, KeyCode::Enter).is_empty());
        assert_eq!(state.overlay, None);
    }

    #[test]
    fn a_card_swallows_other_keys() {
        let mut state = start();
        command(&mut state, "host down");
        for code in [KeyCode::Char('r'), KeyCode::Char('x'), KeyCode::Tab] {
            assert!(key(&mut state, code).is_empty());
            assert!(
                matches!(state.overlay, Some(Overlay::Confirm(_))),
                "{code:?}"
            );
        }
    }

    #[test]
    fn digits_never_answer_a_card_because_one_switches_tabs() {
        let mut state = start();
        state.tab = Tab::Pairings;
        key(&mut state, KeyCode::Char('f'));
        assert!(matches!(state.overlay, Some(Overlay::Confirm(_))));
        // Past the moment in which the card takes no key at all.
        read_the_card(&mut state);
        for digit in ['1', '2'] {
            assert!(key(&mut state, KeyCode::Char(digit)).is_empty());
            assert!(state.running.is_none(), "{digit}");
            assert!(
                matches!(state.overlay, Some(Overlay::Confirm(_))),
                "{digit}"
            );
        }

        let mut state = start();
        state.tab = Tab::Host;
        key(&mut state, KeyCode::Char('x'));
        read_the_card(&mut state);
        let typed_after = key(&mut state, KeyCode::Char('1'));
        assert!(typed_after.is_empty() && state.running.is_none());
    }

    #[test]
    fn pasted_text_never_answers_a_card_and_only_the_palette_takes_it() {
        let paste = |state: &mut State, text: &str| update(state, Msg::Paste(text.into()));
        let mut state = start();
        state.tab = Tab::Host;
        key(&mut state, KeyCode::Char('x'));
        assert!(paste(&mut state, "x1y\n").is_empty());
        assert!(matches!(state.overlay, Some(Overlay::Confirm(_))));
        assert!(state.running.is_none());

        let mut state = start();
        assert!(paste(&mut state, "host detach\n").is_empty());
        assert_eq!((&state.overlay, &state.running), (&None, &None));
        assert_eq!(state.tab, Tab::Devices);

        let mut state = start();
        key(&mut state, KeyCode::Char('/'));
        type_text(&mut state, "he");
        paste(&mut state, "lp\u{1b}[31m\nsecond line");
        let Some(Overlay::Palette(palette)) = &state.overlay else {
            panic!("palette closed");
        };
        assert_eq!(palette.input, "help[31m");
        paste(&mut state, &"z".repeat(1000));
        let Some(Overlay::Palette(palette)) = &state.overlay else {
            panic!("palette closed");
        };
        assert_eq!(palette.input.chars().count(), MAX_PALETTE_INPUT);
    }

    #[test]
    fn unknown_and_rejected_input_becomes_a_notice_and_nothing_runs() {
        let cases = [
            ("bogus", "Unknown command"),
            ("refresh now", "takes no arguments"),
            ("forget zz", "Invalid device id"),
            ("theme neon", "Unknown theme"),
            ("", "Type a command"),
        ];
        for (input, expected) in cases {
            let mut state = start();
            assert!(command(&mut state, input).is_empty(), "{input}");
            assert!(
                notice(&state).contains(expected),
                "{input}: {}",
                notice(&state)
            );
            assert_eq!(state.notice.as_ref().unwrap().tone, Tone::Warn);
            assert_eq!((&state.overlay, &state.running), (&None, &None));
        }
    }

    #[test]
    fn only_one_command_runs_at_a_time() {
        let mut state = start();
        assert_eq!(command(&mut state, "host detach").len(), 1);
        for input in ["host daemon", "host down", "forget a1b2c3"] {
            assert!(command(&mut state, input).is_empty(), "{input}");
            assert_eq!(notice(&state), "Another command is still running.");
            assert_eq!(state.overlay, None, "{input} must not open a card");
        }
        assert_eq!(state.running.as_ref().unwrap().label, "host detach");
    }

    #[test]
    fn a_running_command_is_not_replaced_when_a_card_is_confirmed_late() {
        let mut state = start();
        command(&mut state, "host down");
        read_the_card(&mut state);
        state.running = Some(RunningCommand {
            label: "host detach".into(),
            reload: Reload::Host,
        });
        assert!(key(&mut state, KeyCode::Char('y')).is_empty());
        assert_eq!(notice(&state), "Another command is still running.");
    }

    #[test]
    fn forget_resolves_ids_with_the_cli_rules_and_shows_the_relationship() {
        let mut state = start();
        assert!(command(&mut state, "forget a1b2c3").is_empty());
        let shown = card(&state);
        assert_eq!(shown.argv, ["devices", "forget", "a1b2c3d4e5f6"]);
        let detail = shown.detail.as_deref();
        assert_eq!(detail, Some("a1b2c3d4e5f6 (host this computer joins)"));
        assert_eq!(shown.selected, ConfirmCard::CANCEL);
        assert_eq!(shown.reload, Reload::PairingsReleasingStore);
        read_the_card(&mut state);
        assert_eq!(
            key(&mut state, KeyCode::Char('y')),
            vec![Effect::RunReleasingStore {
                argv: ["devices", "forget", "a1b2c3d4e5f6"]
                    .map(String::from)
                    .to_vec()
            }]
        );
    }

    fn connected() -> Session {
        Session::Connected {
            label: "Synthetic".into(),
        }
    }

    #[test]
    fn forgetting_a_joinable_host_pauses_discovery_until_the_command_ends() {
        let mut state = start();
        command(&mut state, "forget a1b2c3");
        read_the_card(&mut state);
        key(&mut state, KeyCode::Char('y'));
        assert!(state.is_store_released());
        // Nothing may start discovery or open the store while the forget waits for it.
        state.lan_note = Some("paused".into());
        let late = state.now + LAN_RETRY_INTERVAL + REFRESH_INTERVAL;
        let mut effects = update(&mut state, Msg::Tick(late));
        effects.extend(update(&mut state, Msg::Tick(late + LAN_RETRY_INTERVAL)));
        effects.extend(key(&mut state, KeyCode::Char('r')));
        assert!(!effects.iter().any(|effect| matches!(
            effect,
            Effect::LoadDevices { .. } | Effect::Session(SessionCommand::RestartDiscovery)
        )));
        state.is_join_available = true;
        let refused = join::join_typed(&mut state, "synthetic".into());
        assert!(refused.is_empty());
        assert_eq!(
            notice(&state),
            "A saved pairing is being forgotten. Try again in a moment."
        );
    }

    #[test]
    fn discovery_restarts_when_the_forget_ends_whether_it_worked_or_not() {
        for error in [None, Some("The saved pairing could not be forgotten.")] {
            let mut state = start();
            command(&mut state, "forget a1b2c3");
            read_the_card(&mut state);
            key(&mut state, KeyCode::Char('y'));
            let effects = update(&mut state, done(&["Forgot host."], error, false));
            assert_eq!(
                effects[0],
                Effect::Session(SessionCommand::RestartDiscovery)
            );
            assert!(matches!(effects[1], Effect::LoadPairings { .. }));
            assert!(!state.is_store_released() && state.running.is_none());
        }
    }

    #[test]
    fn only_a_forget_refused_for_a_store_in_use_after_a_hand_off_points_at_the_window() {
        let held = devices::in_use_message(devices::Relationship::JoinableHost);
        let other = "The saved pairing could not be forgotten: synthetic failure.";
        for (has_handed_off, error, is_hinted) in [
            (false, held, false),
            (true, held, true),
            (true, other, false),
        ] {
            let mut state = start();
            state.has_handed_off = has_handed_off;
            command(&mut state, "forget a1b2c3");
            read_the_card(&mut state);
            key(&mut state, KeyCode::Char('y'));
            update(&mut state, done(&[], Some(error), false));
            let is_shown = notice(&state).contains(WINDOW_HOLDS_STORE);
            assert_eq!(is_shown, is_hinted, "{error}");
            assert!(notice(&state).contains(error));
        }
    }

    #[test]
    fn forgetting_a_computer_that_controls_this_one_leaves_discovery_alone() {
        let mut state = start();
        command(&mut state, "forget 77aa88");
        assert_eq!(card(&state).reload, Reload::Pairings);
        read_the_card(&mut state);
        assert_eq!(
            key(&mut state, KeyCode::Char('y')),
            vec![argv(&["devices", "forget", "77aa88bb99cc"])]
        );
        assert!(!state.is_store_released());
    }

    #[test]
    fn a_forget_that_needs_the_viewers_store_is_refused_while_a_session_is_open() {
        let mut state = start();
        state.session = connected();
        assert!(command(&mut state, "forget a1b2c3").is_empty());
        assert_eq!(state.overlay, None);
        assert_eq!(
            notice(&state),
            "Disconnect the session first; the viewer holds your saved computers."
        );

        // A session that opened after the card did is caught when the card is confirmed.
        let mut state = start();
        command(&mut state, "forget a1b2c3");
        state.session = connected();
        read_the_card(&mut state);
        assert!(key(&mut state, KeyCode::Char('y')).is_empty());
        assert!(state.running.is_none());
        assert!(notice(&state).starts_with("Disconnect the session first"));

        let mut state = start();
        state.session = connected();
        command(&mut state, "forget 77aa88");
        assert!(state.overlay.is_some(), "the host revokes its own viewers");
    }

    #[test]
    fn a_forget_that_needs_the_viewers_store_waits_for_a_listening_watch_being_started() {
        let mut state = start();
        state.is_join_available = true;
        key(&mut state, KeyCode::Char('w'));
        assert!(state.listen_request.is_some());
        // The worker could only let go of the store after the watch it is starting, which
        // can outlast the command's wait for the store.
        command(&mut state, "forget a1b2c3");
        read_the_card(&mut state);
        assert!(key(&mut state, KeyCode::Char('y')).is_empty());
        assert!(state.running.is_none());
        assert_eq!(
            notice(&state),
            "Auto-join is still starting. Try again in a moment."
        );
    }

    #[test]
    fn forget_reports_ambiguous_forgotten_unknown_and_short_ids_instead_of_a_card() {
        let cases = [
            ("a1b2", "matches more than one pairing"),
            ("9f8e", "No saved pairing matches 9f8e"),
            ("0000", "No saved pairing matches 0000"),
            // Too short for an id, and the beginning of no pairing that could be taken.
            ("9f8", "Invalid device id"),
            ("nothex", "Invalid device id"),
        ];
        for (id, expected) in cases {
            let mut state = start();
            assert!(command(&mut state, &format!("forget {id}")).is_empty());
            assert!(
                notice(&state).contains(expected),
                "{id}: {}",
                notice(&state)
            );
            assert_eq!(state.overlay, None, "{id}");
        }
        // Each pairing is listed by what the interface calls it, with the whole id to type.
        let mut state = start();
        state.pairings.items[0].nickname = Some("Studio".into());
        command(&mut state, "forget a1b2");
        assert_eq!(
            notice(&state),
            "a1b2 matches more than one pairing: Studio (a1b2c3d4e5f6), \
             Unnamed host (a1b2ffff0000). Use a longer id."
        );
    }

    fn typed(state: &State) -> &str {
        match &state.overlay {
            Some(Overlay::Palette(palette)) => &palette.input,
            other => panic!("expected the palette, found {other:?}"),
        }
    }

    /// The palette lists the pairings that are not forgotten after `/forget ` and `/name `.
    /// Taking one puts its id in the prompt and runs nothing. After `/forget` Enter takes
    /// one while no id is typed, so the command itself always runs by an id that stands in
    /// the prompt.
    #[test]
    fn a_pairing_taken_in_the_palette_fills_in_its_id_and_the_command_then_runs_by_it() {
        let named = || {
            let mut state = start();
            state.pairings.items[0].nickname = Some("Studio".into());
            key(&mut state, KeyCode::Char('/'));
            state
        };
        // Tab takes the highlighted pairing: the second of the three that are offered.
        let mut state = named();
        type_text(&mut state, "forget ");
        for _ in 0..5 {
            key(&mut state, KeyCode::Down);
        }
        key(&mut state, KeyCode::Up);
        assert!(key(&mut state, KeyCode::Tab).is_empty());
        assert_eq!(typed(&state), "forget a1b2ffff0000");
        assert!(key(&mut state, KeyCode::Enter).is_empty());
        assert_eq!(card(&state).argv, ["devices", "forget", "a1b2ffff0000"]);

        // Enter takes the pairing a name led to, and only the next Enter asks to forget it.
        let mut state = named();
        type_text(&mut state, "forget stu");
        assert!(key(&mut state, KeyCode::Enter).is_empty());
        assert_eq!(typed(&state), "forget a1b2c3d4e5f6");
        assert!(state.notice.is_none());
        key(&mut state, KeyCode::Enter);
        assert_eq!(card(&state).title, "Forget Studio (a1b2…)?");

        // The beginning of an id that is too short to run is completed the same way.
        let mut state = named();
        type_text(&mut state, "forget a1b");
        key(&mut state, KeyCode::Enter);
        assert_eq!(typed(&state), "forget a1b2c3d4e5f6");

        // A name is typed with its spaces: `/forget` takes nothing after the pairing.
        let mut state = named();
        state.pairings.items[3].nickname = Some("Synthetic den".into());
        type_text(&mut state, "forget synthetic den");
        key(&mut state, KeyCode::Enter);
        assert_eq!(typed(&state), "forget 77aa88bb99cc");

        // `/name` goes on to the nickname behind the id it was given.
        let mut state = named();
        type_text(&mut state, "name 77");
        key(&mut state, KeyCode::Tab);
        assert_eq!(typed(&state), "name 77aa88bb99cc ");
        type_text(&mut state, "Loft");
        let saved = key(&mut state, KeyCode::Enter);
        assert_eq!(saved, vec![name_argv("77aa88bb99cc", "Loft")]);
    }

    /// A pairing the palette filled in after `/name` is named in the card that `n` opens.
    /// No key that only took a row clears a name: with nothing behind the id, Enter asks
    /// for the name, and the card asks for nothing while its field is as it opened.
    #[test]
    fn a_pairing_filled_in_after_name_opens_the_name_card_and_clears_no_name() {
        for fill in [KeyCode::Tab, KeyCode::Enter] {
            let mut state = start();
            state.pairings.items[0].nickname = Some("Studio".into());
            key(&mut state, KeyCode::Char('/'));
            type_text(&mut state, "name ");
            assert!(key(&mut state, fill).is_empty());
            assert_eq!(typed(&state), "name a1b2c3d4e5f6 ");
            assert!(key(&mut state, KeyCode::Enter).is_empty());
            let card = name_card(&state);
            assert_eq!(
                (card.id.as_str(), card.input.as_str()),
                ("a1b2c3d4e5f6", "Studio")
            );
            assert_eq!((&state.running, &state.notice), (&None, &None), "{fill:?}");
        }
        // The time a computer paired cannot be given again, and Enter pressed on and on
        // leaves it: the row is taken, its card opens on an empty field, and Enter there
        // asks for nothing.
        let mut state = start();
        // A tab where Enter is no key of its own.
        state.tab = Tab::Doctor;
        state.pairings.items[VIEWER_ROW].automatic = Some("Viewer paired 1 Oct 14:02".into());
        key(&mut state, KeyCode::Char('/'));
        type_text(&mut state, "name 77");
        for _ in 0..4 {
            assert!(key(&mut state, KeyCode::Enter).is_empty());
        }
        assert_eq!((&state.overlay, &state.running), (&None, &None));
        assert_eq!(notice(&state), NOTHING_TYPED);
    }

    /// `/forget` and `/name` take a pairing, and Enter on either alone goes on to the
    /// saved pairings in place of answering with the usage, also on part of the name while
    /// its row is highlighted. With no pairing to list, the usage is the answer as before.
    #[test]
    fn enter_on_a_command_that_takes_a_pairing_goes_on_to_the_saved_pairings() {
        for (input, listed) in [
            ("forget", "forget "),
            ("forg", "forget "),
            ("name", "name "),
        ] {
            let mut state = start();
            key(&mut state, KeyCode::Char('/'));
            type_text(&mut state, input);
            assert!(key(&mut state, KeyCode::Enter).is_empty());
            assert_eq!(typed(&state), listed, "{input}");
            assert!(state.notice.is_none(), "{input}");
        }
        for (input, usage) in [
            ("forget", "Usage: /forget <id>"),
            ("name", "Usage: /name <id> [nickname|--clear]"),
        ] {
            let mut state = start();
            state.pairings.items.clear();
            assert!(command(&mut state, input).is_empty());
            assert_eq!((notice(&state), &state.overlay), (usage, &None));
        }
    }

    /// The saved pairings are read again behind an open palette. When fewer come back than
    /// the row that was highlighted, the last one that is left is the one a key takes.
    #[test]
    fn a_highlight_past_the_pairings_that_are_left_takes_the_last_of_them() {
        let mut state = start();
        key(&mut state, KeyCode::Char('/'));
        type_text(&mut state, "forget ");
        key(&mut state, KeyCode::Down);
        key(&mut state, KeyCode::Down);
        state.pairings.items.truncate(1);
        key(&mut state, KeyCode::Enter);
        assert_eq!(typed(&state), "forget a1b2c3d4e5f6");
    }

    #[test]
    fn forget_says_when_pairings_are_loading_or_failed_to_load() {
        for (input, tab) in [("forget a1b2c3", Tab::Devices), ("", Tab::Pairings)] {
            let mut state = start();
            state.tab = tab;
            state.pairings.load = Default::default();
            state.pairings.load.begin();
            let run = |state: &mut State| {
                if input.is_empty() {
                    key(state, KeyCode::Char('f'))
                } else {
                    command(state, input)
                }
            };
            assert!(run(&mut state).is_empty());
            assert_eq!(notice(&state), "Saved pairings are still loading.");

            let seq = state.pairings.load.begin();
            state.pairings.load.accept(seq);
            state.pairings.load.error = Some("store is locked".into());
            assert!(run(&mut state).is_empty());
            assert!(
                notice(&state).contains("store is locked"),
                "{}",
                notice(&state)
            );
            assert_eq!(state.overlay, None);
        }
    }

    #[test]
    fn the_f_key_forgets_the_selected_pairing_through_the_same_card() {
        let mut state = start();
        state.tab = Tab::Pairings;
        state.pairings.cursor.selected = 3;
        assert!(key(&mut state, KeyCode::Char('f')).is_empty());
        assert_eq!(card(&state).argv, ["devices", "forget", "77aa88bb99cc"]);
        let detail = card(&state).detail.as_deref();
        assert_eq!(detail, Some("77aa88bb99cc (can control this computer)"));

        let mut state = start();
        state.tab = Tab::Pairings;
        state.pairings.cursor.selected = 2;
        key(&mut state, KeyCode::Char('f'));
        assert!(notice(&state).contains("No saved pairing"));

        let mut state = start();
        state.tab = Tab::Pairings;
        state.pairings.items.clear();
        key(&mut state, KeyCode::Char('f'));
        assert!(notice(&state).contains("No pairing selected"));

        let mut state = start();
        assert!(key(&mut state, KeyCode::Char('f')).is_empty());
        assert_eq!(state.overlay, None);
    }

    const VIEWER_ROW: usize = 3;
    const VIEWER_ID: &str = "77aa88bb99cc";

    /// The Pairings tab with the viewer's row selected, under `nickname` when one is given.
    fn on_viewer_row(nickname: Option<&str>) -> State {
        let mut state = start();
        state.tab = Tab::Pairings;
        state.pairings.cursor.selected = VIEWER_ROW;
        state.pairings.items[VIEWER_ROW].nickname = nickname.map(str::to_owned);
        state
    }

    fn name_card(state: &State) -> &NameCard {
        match &state.overlay {
            Some(Overlay::Name(card)) => card,
            other => panic!("expected the name card, found {other:?}"),
        }
    }

    fn name_argv(id: &str, nickname: &str) -> Effect {
        argv(&["devices", "name", id, nickname])
    }

    #[test]
    fn the_n_key_opens_a_card_with_the_pairing_and_its_current_name() {
        let mut state = on_viewer_row(None);
        assert!(key(&mut state, KeyCode::Char('n')).is_empty());
        let card = name_card(&state);
        assert_eq!(
            (
                card.id.as_str(),
                card.relationship.as_str(),
                card.input.as_str()
            ),
            (VIEWER_ID, "can control this computer", "")
        );
        let mut state = on_viewer_row(Some("Laptop"));
        key(&mut state, KeyCode::Char('n'));
        assert_eq!(name_card(&state).input, "Laptop");
        assert!(state.running.is_none());
        // The time a computer paired is shown in its row and is not where the card starts
        // from: it is not a name to go on typing from.
        let mut state = on_viewer_row(None);
        state.pairings.items[VIEWER_ROW].automatic = Some("Viewer paired 1 Oct 14:02".into());
        key(&mut state, KeyCode::Char('n'));
        let card = name_card(&state);
        assert_eq!(card.input, "");
        assert_eq!(card.occasion, Naming::Asked);
        // Nobody emptied that field. Enter on it as it opened is not "clear the name": the
        // time cannot be given again, and for a host it is a name the row never showed.
        assert!(key(&mut state, KeyCode::Enter).is_empty());
        assert_eq!((&state.overlay, &state.running), (&None, &None));
        assert_eq!(notice(&state), NOTHING_TYPED);
    }

    #[test]
    fn enter_on_an_automatic_name_the_card_started_from_saves_no_nickname() {
        // The row shows a name nobody typed, and the card starts from it, to keep or to
        // change. Enter on it as it is would make it a nickname, which what the computer
        // announces never replaces afterwards.
        let on_automatic = || {
            let mut state = on_viewer_row(None);
            state.pairings.items[VIEWER_ROW].automatic = Some("Synthetic den".into());
            key(&mut state, KeyCode::Char('n'));
            state
        };
        let mut state = on_automatic();
        assert_eq!(name_card(&state).input, "Synthetic den");
        assert!(key(&mut state, KeyCode::Enter).is_empty());
        assert_eq!((&state.overlay, &state.running), (&None, &None));
        assert!(notice(&state).starts_with("Kept the automatic name."));

        // Changed, it is a name a person typed.
        let mut state = on_automatic();
        type_text(&mut state, " 2");
        assert_eq!(
            key(&mut state, KeyCode::Enter),
            vec![name_argv(VIEWER_ID, "Synthetic den 2")]
        );
    }

    /// What the device history remembers for the address of the first saved host.
    fn remembered(name: &str) -> DeviceRow {
        DeviceRow {
            id: "paired:fixture".into(),
            name: name.into(),
            status: StatusKind::Unknown,
            status_label: "Unknown",
            is_answered: false,
            source: SourceKind::PairedLan,
            observation: None,
            lan: None,
            join_target: None,
            addresses: vec!["192.0.2.4".into()],
            last_seen: None,
            host: None,
            route_line: None,
            handshake_line: None,
            was_rdx_host: false,
        }
    }

    /// The Pairings tab on the first saved host, the only one at its address, which the
    /// device history remembers as `name`.
    fn on_remembered_host(name: &str) -> State {
        let mut state = start();
        state.tab = Tab::Pairings;
        state.pairings.items[1].address = Some("192.0.2.5:49379".into());
        state.devices.items = vec![remembered(name)];
        state
    }

    #[test]
    fn the_n_key_starts_from_the_name_the_row_shows_when_another_one_is_saved() {
        // The host is saved a name it announced when it was paired, and its row shows the
        // name worked out for it now: Enter on the saved one would make a nickname of a name
        // the row does not show.
        let mut state = on_remembered_host("Synthetic desk");
        state.pairings.items[0].automatic = Some("Synthetic den".into());
        key(&mut state, KeyCode::Char('n'));
        assert_eq!(name_card(&state).input, "Synthetic desk");
        // That name is not saved at all, and Enter does not save it either.
        assert!(key(&mut state, KeyCode::Enter).is_empty());
        assert!(state.running.is_none());
    }

    #[test]
    fn the_n_key_starts_from_no_more_of_a_worked_out_name_than_a_name_can_hold() {
        // What a host announces may be longer than a name, and hold characters a name
        // cannot: the field starts from what could be saved, so that one more key leaves a
        // name Enter saves.
        let half = "é".repeat(pairing_names::MAX_NAME_CHARS / 2);
        let long = format!("{half}\u{200d}{half}{half}");
        let mut state = on_remembered_host(&long);
        key(&mut state, KeyCode::Char('n'));
        let kept = "é".repeat(pairing_names::MAX_NAME_CHARS);
        assert_eq!(name_card(&state).input, kept);
        // Nobody typed it: Enter keeps it automatic, as it does a shorter one.
        assert!(key(&mut state, KeyCode::Enter).is_empty());
        assert!(notice(&state).starts_with("Kept the automatic name."));

        key(&mut state, KeyCode::Char('n'));
        key(&mut state, KeyCode::Backspace);
        let shorter = "é".repeat(pairing_names::MAX_NAME_CHARS - 1);
        assert_eq!(
            key(&mut state, KeyCode::Enter),
            vec![name_argv("a1b2c3d4e5f6", &shorter)]
        );
    }

    #[test]
    fn the_name_card_takes_every_typed_character_and_enter_saves_through_the_cli() {
        let mut state = on_viewer_row(Some("Laptop"));
        key(&mut state, KeyCode::Char('n'));
        chord(&mut state, KeyCode::Char('u'), KeyModifiers::CONTROL);
        // Letters and digits that are keys elsewhere are only text here.
        type_text(&mut state, " Den 1/y?nx");
        key(&mut state, KeyCode::Backspace);
        assert_eq!(name_card(&state).input, " Den 1/y?n");
        assert_eq!((state.tab, state.running.as_ref()), (Tab::Pairings, None));
        assert_eq!(
            key(&mut state, KeyCode::Enter),
            vec![name_argv(VIEWER_ID, "Den 1/y?n")]
        );
        assert_eq!(state.overlay, None);
        let running = state.running.as_ref().unwrap();
        assert_eq!(
            (running.label.as_str(), running.reload),
            ("name 77aa88bb99cc", Reload::Names)
        );
    }

    #[test]
    fn an_empty_name_clears_the_one_the_pairing_has_and_esc_changes_nothing() {
        let mut state = on_viewer_row(Some("Laptop"));
        key(&mut state, KeyCode::Char('n'));
        chord(&mut state, KeyCode::Char('u'), KeyModifiers::CONTROL);
        type_text(&mut state, "  ");
        assert_eq!(
            key(&mut state, KeyCode::Enter),
            vec![name_argv(VIEWER_ID, "--clear")]
        );

        // An automatic name is a saved name: it can be cleared like one a person typed,
        // also the time a computer paired, which the field does not start from.
        for automatic in ["Synthetic den", "Viewer paired 1 Oct 14:02"] {
            let mut state = on_viewer_row(None);
            state.pairings.items[VIEWER_ROW].automatic = Some(automatic.into());
            key(&mut state, KeyCode::Char('n'));
            chord(&mut state, KeyCode::Char('u'), KeyModifiers::CONTROL);
            assert_eq!(
                key(&mut state, KeyCode::Enter),
                vec![name_argv(VIEWER_ID, "--clear")],
                "{automatic}"
            );
        }

        let mut state = on_viewer_row(None);
        key(&mut state, KeyCode::Char('n'));
        assert!(key(&mut state, KeyCode::Enter).is_empty());
        assert_eq!(notice(&state), NO_NAME_TO_CLEAR);
        assert_eq!((&state.overlay, &state.running), (&None, &None));

        let mut state = on_viewer_row(Some("Laptop"));
        key(&mut state, KeyCode::Char('n'));
        type_text(&mut state, " changed");
        assert!(key(&mut state, KeyCode::Esc).is_empty());
        assert_eq!((&state.overlay, &state.running), (&None, &None));
        assert!(state.notice.is_none());
    }

    #[test]
    fn a_paste_into_the_name_card_keeps_its_first_line_clean_and_never_saves() {
        let paste = |state: &mut State, text: &str| update(state, Msg::Paste(text.into()));
        let mut state = on_viewer_row(None);
        key(&mut state, KeyCode::Char('n'));
        assert!(paste(&mut state, "Stu\u{1b}dio\u{202e}\r\nsecond line\n").is_empty());
        assert_eq!(name_card(&state).input, "Studio");
        assert!(state.running.is_none());
        paste(&mut state, &"é".repeat(100));
        let typed = name_card(&state).input.chars().count();
        assert_eq!(typed, pairing_names::MAX_NAME_CHARS);
        type_text(&mut state, "x");
        assert_eq!(name_card(&state).input.chars().count(), typed);
    }

    #[test]
    fn a_name_the_cli_would_refuse_keeps_the_card_open_and_says_why() {
        let mut state = on_viewer_row(None);
        key(&mut state, KeyCode::Char('n'));
        type_text(&mut state, "--clear");
        assert!(key(&mut state, KeyCode::Enter).is_empty());
        assert_eq!(notice(&state), pairing_names::INVALID_NAME);
        assert_eq!(name_card(&state).input, "--clear");
        assert!(state.running.is_none());

        // A command that runs meanwhile holds the save back; what was typed is not lost.
        let mut state = on_viewer_row(None);
        key(&mut state, KeyCode::Char('n'));
        type_text(&mut state, "Laptop");
        state.running = Some(RunningCommand {
            label: "host code".into(),
            reload: Reload::Nothing,
        });
        assert!(key(&mut state, KeyCode::Enter).is_empty());
        assert_eq!(notice(&state), BUSY_NOTICE);
        assert_eq!(name_card(&state).input, "Laptop");
        state.running = None;
        assert_eq!(
            key(&mut state, KeyCode::Enter),
            vec![name_argv(VIEWER_ID, "Laptop")]
        );
    }

    #[test]
    fn the_name_card_does_not_open_without_a_pairing_that_can_be_named() {
        let mut forgotten = start();
        forgotten.tab = Tab::Pairings;
        forgotten.pairings.cursor.selected = 2;
        let mut empty = start();
        empty.tab = Tab::Pairings;
        empty.pairings.items.clear();
        let mut loading = on_viewer_row(None);
        loading.pairings.load = Default::default();
        loading.pairings.load.begin();
        let mut busy = on_viewer_row(None);
        busy.running = Some(RunningCommand {
            label: "host detach".into(),
            reload: Reload::Host,
        });
        let cases = [
            (forgotten, FORGOTTEN_HAS_NO_NAME),
            (empty, "No pairing selected."),
            (loading, "Saved pairings are still loading."),
            (busy, BUSY_NOTICE),
        ];
        for (mut state, expected) in cases {
            assert!(key(&mut state, KeyCode::Char('n')).is_empty());
            assert_eq!(notice(&state), expected);
            assert_eq!(state.overlay, None, "{expected}");
        }
        // The key belongs to the Pairings tab only.
        let mut state = start();
        assert!(key(&mut state, KeyCode::Char('n')).is_empty());
        assert_eq!((&state.overlay, &state.notice), (&None, &None));
    }

    #[test]
    fn the_name_command_resolves_ids_like_forget_and_clears_only_when_told_to() {
        let mut state = start();
        assert_eq!(
            command(&mut state, "name A1B2c3 Büro   Mac"),
            vec![name_argv("a1b2c3d4e5f6", "Büro Mac")]
        );
        assert_eq!(state.running.as_ref().unwrap().reload, Reload::Names);
        let mut state = on_viewer_row(Some("Laptop"));
        assert_eq!(
            command(&mut state, "name 77aa --clear"),
            vec![name_argv(VIEWER_ID, "--clear")]
        );
        // With no word behind the id nothing is cleared: the card asks for the name.
        let mut state = on_viewer_row(Some("Laptop"));
        assert!(command(&mut state, "name 77aa").is_empty());
        assert_eq!(name_card(&state).input, "Laptop");
        assert!(state.running.is_none());
        let cases = [
            ("name a1b2 Studio", "matches more than one pairing"),
            ("name a1b2", "matches more than one pairing"),
            ("name 9f8e Studio", "No saved pairing matches 9f8e"),
            ("name 9f8e", "No saved pairing matches 9f8e"),
            ("name a1b Studio", "Invalid device id or name"),
        ];
        for (input, expected) in cases {
            let mut state = start();
            assert!(command(&mut state, input).is_empty(), "{input}");
            assert!(notice(&state).contains(expected), "{}", notice(&state));
            assert_eq!((&state.overlay, &state.running), (&None, &None), "{input}");
        }
    }

    #[test]
    fn a_pairing_without_a_name_to_show_has_none_to_clear_by_the_card_or_by_the_command() {
        // Each computer paired with the other, and the only name saved under their one id is
        // the time it paired with this one. A read leaves that time off a host this computer
        // joins, so neither row carries a name: there is none to clear, whichever way it is
        // asked for, and nothing is run that would remove a name the lists never showed.
        const BOTH: &str = "a1b2c3d4e5f6";
        let both_ways = || {
            let mut state = start();
            state.tab = Tab::Pairings;
            let viewer = pairing(BOTH, Relationship::ControlsThisComputer, Status::Paired);
            state.pairings.items.insert(0, viewer);
            state
        };
        for row in 0..2 {
            let mut state = both_ways();
            state.pairings.cursor.selected = row;
            key(&mut state, KeyCode::Char('n'));
            assert_eq!(name_card(&state).id, BOTH);
            chord(&mut state, KeyCode::Char('u'), KeyModifiers::CONTROL);
            assert!(key(&mut state, KeyCode::Enter).is_empty());
            assert_eq!(notice(&state), NO_NAME_TO_CLEAR);
            assert!(state.running.is_none());
        }
        let mut state = both_ways();
        assert!(command(&mut state, "name a1b2c3 --clear").is_empty());
        assert_eq!(notice(&state), NO_NAME_TO_CLEAR);
        assert!(state.running.is_none());

        // While the names could not be read, the lists do not know what is saved: the
        // command is run, and answers why nothing can be changed.
        let mut state = both_ways();
        state.pairings_note = Some(pairing_names::UNREADABLE.into());
        assert_eq!(
            command(&mut state, "name a1b2c3 --clear"),
            vec![name_argv(BOTH, "--clear")]
        );
    }

    #[test]
    fn a_row_shown_under_the_name_its_computer_reported_has_no_hidden_name_to_clear() {
        // The time it paired is saved behind the name it reported, which is what its row
        // shows. Clearing would delete only that time, which cannot be given again, and the
        // row would look the same: neither the card nor the command offers it.
        let reported = || {
            let mut state = on_viewer_row(None);
            let row = &mut state.pairings.items[VIEWER_ROW];
            row.automatic = Some("Viewer paired 1 Oct 14:02".into());
            row.saved.reported_name = Some("studio-mac".into());
            state
        };
        let mut state = reported();
        key(&mut state, KeyCode::Char('n'));
        assert_eq!(name_card(&state).input, "studio-mac");
        assert!(!name_card(&state).has_saved_name);
        // Nobody typed it either, and it is that computer's name, not an automatic one.
        assert!(key(&mut state, KeyCode::Enter).is_empty());
        assert_eq!(notice(&state), KEPT_REPORTED_AS_IT_IS);
        let mut state = reported();
        key(&mut state, KeyCode::Char('n'));
        chord(&mut state, KeyCode::Char('u'), KeyModifiers::CONTROL);
        assert!(key(&mut state, KeyCode::Enter).is_empty());
        assert_eq!(notice(&state), NO_NAME_TO_CLEAR);
        let mut state = reported();
        assert!(command(&mut state, "name 77aa --clear").is_empty());
        assert_eq!((notice(&state), &state.running), (NO_NAME_TO_CLEAR, &None));
    }

    #[test]
    fn clearing_a_name_shown_beside_a_reported_one_says_which_name_went() {
        // Each computer paired with the other. The host's row shows the name it announced
        // when it paired, which is saved under their one id; the other row shows the name
        // the computer reported. Clearing removes the saved one, and the notice leads with
        // it: the reported name it was listed under first stays.
        const BOTH: &str = "a1b2c3d4e5f6";
        let mut state = start();
        state.tab = Tab::Pairings;
        let mut viewer = pairing(BOTH, Relationship::ControlsThisComputer, Status::Paired);
        viewer.saved.reported_name = Some("studio-mac".into());
        state.pairings.items.insert(0, viewer);
        for row in state.pairings.items.iter_mut().filter(|row| row.id == BOTH) {
            row.automatic = Some("Synthetic den".into());
        }
        key(&mut state, KeyCode::Char('n'));
        assert_eq!(name_card(&state).input, "studio-mac");
        chord(&mut state, KeyCode::Char('u'), KeyModifiers::CONTROL);
        assert_eq!(
            key(&mut state, KeyCode::Enter),
            vec![name_argv(BOTH, "--clear")]
        );
        let still_shown = "As a computer that controls this one, it is shown as studio-mac, the name that computer reported.";
        let said = format!("a1b2c3d4e5f6 no longer has a name. {still_shown}");
        update(&mut state, done(&[said.as_str()], None, false));
        assert_eq!(
            notice(&state),
            format!("Synthetic den (a1b2…) no longer has a name. {still_shown}")
        );
    }

    #[test]
    fn a_saved_name_is_announced_and_only_the_pairings_are_read_again() {
        let mut state = start();
        command(&mut state, "name 77aa Laptop");
        let said = "77aa88bb99cc is now named Laptop.";
        let effects = update(&mut state, done(&[said], None, false));
        assert!(matches!(effects.as_slice(), [Effect::LoadPairings { .. }]));
        // The notice calls the pairing what the list called it until now; the log keeps the
        // CLI's own line.
        assert_eq!(
            notice(&state),
            "Unnamed viewer (77aa…) is now named Laptop."
        );
        assert_eq!(state.log[0].label, "name 77aa88bb99cc");
        assert_eq!(state.log[0].lines, [said]);
    }

    #[test]
    fn the_forget_card_asks_by_name_when_the_pairing_has_one() {
        let mut state = on_viewer_row(Some("Laptop"));
        key(&mut state, KeyCode::Char('f'));
        let shown = card(&state);
        assert_eq!(shown.title, "Forget Laptop (77aa…)?");
        let detail = shown.detail.as_deref();
        assert_eq!(detail, Some("77aa88bb99cc (can control this computer)"));
        assert_eq!(shown.argv, ["devices", "forget", VIEWER_ID]);

        // Without a name the title still says what is forgotten, never the id alone.
        let mut state = on_viewer_row(None);
        key(&mut state, KeyCode::Char('f'));
        assert_eq!(card(&state).title, "Forget Unnamed viewer (77aa…)?");
    }

    /// The line `rdx devices forget` prints for the pairing of `row` when it is saved `name`.
    fn forgot_line(row: &PairingRow, name: Option<&str>) -> String {
        let mut pairing = row.saved.clone();
        pairing.name = name.map(str::to_owned);
        devices::forgotten_message(&pairing)
    }

    #[test]
    fn the_forget_notice_calls_the_pairing_what_the_lists_called_it() {
        // The CLI knows only saved names: without one its line has the id alone.
        let mut state = on_viewer_row(None);
        let line = forgot_line(&state.pairings.items[VIEWER_ROW], None);
        key(&mut state, KeyCode::Char('f'));
        read_the_card(&mut state);
        key(&mut state, KeyCode::Char('y'));
        update(&mut state, done(&[&line], None, false));
        let said = "Forgot Unnamed viewer (77aa…). It can no longer connect to this computer.";
        assert!(notice(&state).starts_with(said), "{}", notice(&state));
        assert_eq!(state.log[0].lines, [line]);

        // A name the computer reported is the one the card asks by, and the CLI's line has it
        // with the whole id.
        let mut state = on_viewer_row(None);
        state.pairings.items[VIEWER_ROW].saved.reported_name = Some("studio-mac".into());
        let line = forgot_line(&state.pairings.items[VIEWER_ROW], None);
        assert!(
            line.starts_with("Forgot viewer studio-mac (77aa88bb99cc). "),
            "{line}"
        );
        key(&mut state, KeyCode::Char('f'));
        assert_eq!(card(&state).title, "Forget studio-mac (77aa…)?");
        read_the_card(&mut state);
        key(&mut state, KeyCode::Char('y'));
        update(&mut state, done(&[&line], None, false));
        let said = "Forgot studio-mac (77aa…). It can no longer connect to this computer.";
        assert!(notice(&state).starts_with(said), "{}", notice(&state));

        // The CLI's line has a saved name with the whole id behind it; the notice says it as
        // the card's title did. A failure, and the line about a name that stayed behind, have
        // only the id, and get the name put in front of it.
        let named = forgot_line(&state.pairings.items[VIEWER_ROW], Some("Laptop"));
        let (_, after_the_name) = named.split_once("). ").expect("a name and an id");
        let failed = "The saved pairing changed while it was being forgotten.";
        let stayed = "The name of 77aa88bb99cc could not be removed: synthetic";
        for (lines, error, expected) in [
            (
                vec![named.as_str()],
                None,
                format!("Forgot Laptop (77aa…). {after_the_name}"),
            ),
            (
                vec![],
                Some(failed),
                format!("Forgetting Laptop (77aa…) failed: {failed}"),
            ),
            (
                vec![named.as_str(), stayed],
                None,
                "The name of Laptop (77aa…) could not be removed: synthetic".to_owned(),
            ),
        ] {
            let mut state = on_viewer_row(Some("Laptop"));
            key(&mut state, KeyCode::Char('f'));
            read_the_card(&mut state);
            key(&mut state, KeyCode::Char('y'));
            update(&mut state, done(&lines, error, false));
            assert_eq!(notice(&state), expected);
        }

        // The same for a name that could not be saved, or cleared.
        let unreadable = "Pairing names could not be read, so nothing was changed.";
        for (lines, error, expected) in [
            (
                vec![],
                Some(unreadable),
                format!("Naming Laptop (77aa…) failed: {unreadable}"),
            ),
            (
                vec!["77aa88bb99cc no longer has a name."],
                None,
                "Laptop (77aa…) no longer has a name.".to_owned(),
            ),
        ] {
            let mut state = on_viewer_row(Some("Laptop"));
            command(&mut state, "name 77aa --clear");
            update(&mut state, done(&lines, error, false));
            assert_eq!(notice(&state), expected);
        }
    }

    #[test]
    fn the_forget_notice_says_what_the_lists_call_a_pairing_in_both_roles() {
        // Each computer paired with the other. The saved pairings list the row of a computer
        // that controls this one first, and the CLI forgets in that order: its last line,
        // which the notice starts from, is the host's.
        const BOTH: &str = "a1b2c3d4e5f6";
        let both_ways = || {
            let mut state = start();
            let viewer = pairing(BOTH, Relationship::ControlsThisComputer, Status::Paired);
            state.pairings.items.insert(0, viewer);
            state
        };
        // Forgets it, with the line the CLI prints for each of its two rows when a read
        // gives that row the name in `names`, and returns the title of the card that asked.
        let forget = |state: &mut State, names: [Option<&str>; 2]| {
            let rows = state.pairings.items.iter().filter(|row| row.id == BOTH);
            let lines = rows.zip(names).map(|(row, name)| forgot_line(row, name));
            let lines: Vec<String> = lines.collect();
            command(state, "forget a1b2c3");
            let title = card(state).title.clone();
            read_the_card(state);
            key(state, KeyCode::Char('y'));
            let said: Vec<&str> = lines.iter().map(String::as_str).collect();
            update(state, done(&said, None, false));
            // The activity log keeps what the CLI printed.
            assert_eq!(state.log[0].lines, lines);
            title
        };

        // Nothing says what it is called: it is spoken of as the host this computer joins.
        let mut state = both_ways();
        let title = forget(&mut state, [None, None]);
        assert_eq!(title, "Forget Unnamed host (a1b2…)?");
        let said = "Forgot Unnamed host (a1b2…). This computer will no longer join it.";
        assert!(notice(&state).starts_with(said), "{}", notice(&state));

        // It is saved one automatic name while the lists show the one worked out now. The
        // CLI knows only the saved one; the notice says what the card's title said.
        let mut state = both_ways();
        state.pairings.items[2].address = Some("192.0.2.5:49379".into());
        let both = state.pairings.items.iter_mut();
        for row in both.filter(|row| row.id == BOTH) {
            row.automatic = Some("Synthetic den".into());
        }
        state.devices.items = vec![remembered("Synthetic desk")];
        let title = forget(&mut state, [Some("Synthetic den"); 2]);
        assert_eq!(title, "Forget Synthetic desk (a1b2…)?");
        let said = "Forgot Synthetic desk (a1b2…). This computer will no longer join it.";
        assert!(notice(&state).starts_with(said), "{}", notice(&state));

        // Its pairing as a host was only begun, and the time it paired with this one is all
        // that is saved for it: the row of the computer that controls this one shows that
        // time, and the card asks by it. The CLI's last line is about the host, whose row
        // does not show it: the notice does not call a host "Viewer paired".
        const TIMED: &str = "Viewer paired 1 Oct 14:02";
        let mut state = both_ways();
        state.pairings.items[0].automatic = Some(TIMED.into());
        state.pairings.items[1] = pairing(BOTH, Relationship::JoinableHost, Status::Pending);
        let title = forget(&mut state, [Some(TIMED), None]);
        assert_eq!(title, "Forget Viewer paired 1 Oct 14:02 (a1b2…)?");
        let said = "Forgot Unnamed host (a1b2…). This computer will no longer join it.";
        assert!(notice(&state).starts_with(said), "{}", notice(&state));

        // Only its row as a computer that controls this one shows the name that computer
        // reported, and the card asks by it. The host's row shows none, and so the notice,
        // whose sentence is about the host, calls it what that row does.
        let mut state = both_ways();
        state.pairings.items[0].saved.reported_name = Some("studio-mac".into());
        let title = forget(&mut state, [None, None]);
        assert_eq!(title, "Forget studio-mac (a1b2…)?");
        assert!(state.log[0].lines[0].starts_with("Forgot viewer studio-mac (a1b2c3d4e5f6). "));
        assert!(notice(&state).starts_with(said), "{}", notice(&state));
    }

    #[test]
    fn a_card_that_takes_the_screen_says_that_a_name_being_typed_was_dropped() {
        let mut state = on_viewer_row(None);
        state.session = connected();
        key(&mut state, KeyCode::Char('n'));
        type_text(&mut state, "Lap");
        chord(&mut state, KeyCode::Char('d'), KeyModifiers::CONTROL);
        assert!(matches!(state.overlay, Some(Overlay::QuitSession(_))));
        assert!(notice(&state).starts_with("Cancelled naming the pairing"));
        assert!(state.running.is_none());

        // A connection that asks for its pairing code takes the screen the same way.
        let mut state = on_viewer_row(None);
        state.session = Session::Connecting {
            label: "Synthetic host".into(),
        };
        key(&mut state, KeyCode::Char('n'));
        type_text(&mut state, "Lap");
        let expires = state.now + NOTICE_TTL;
        update(&mut state, Msg::Session(SessionEvent::NeedCode { expires }));
        assert_eq!(state.overlay, Some(Overlay::Code));
        assert_eq!(
            notice(&state),
            "Cancelled naming the pairing: a connection asked for its pairing code."
        );
    }

    #[test]
    fn internal_commands_change_the_screen_without_running_anything() {
        let mut state = start();
        assert!(command(&mut state, "devices").is_empty());
        assert_eq!(state.tab, Tab::Pairings);
        command(&mut state, "doctor");
        assert_eq!(state.tab, Tab::Doctor);
        command(&mut state, "help");
        assert_eq!(state.overlay, Some(Overlay::Help));
        key(&mut state, KeyCode::Esc);
        command(&mut state, "log");
        assert!(matches!(state.overlay, Some(Overlay::Log(_))));
        key(&mut state, KeyCode::Esc);
        command(&mut state, "quit");
        assert!(state.should_quit);
    }

    #[test]
    fn theme_switches_live_and_respects_no_color() {
        let mut state = start();
        command(&mut state, "theme day");
        assert_eq!(state.theme.kind, ThemeKind::Day);
        command(&mut state, "theme terminal");
        assert_eq!(state.theme.kind, ThemeKind::Terminal);

        let mut state = start();
        state.theme = Theme::resolve(None, Some("1"));
        command(&mut state, "theme day");
        assert_eq!(
            (state.theme.kind, state.theme.is_colored),
            (ThemeKind::Terminal, false)
        );
        assert!(notice(&state).contains("NO_COLOR"));
    }

    fn begin(state: &mut State, input: &str) {
        assert_eq!(command(state, input).len(), 1, "{input}");
    }

    /// The notice of a `/host status` command is the first line it printed, where every other
    /// command's is the last: a status answers first, and for this computer's own host the
    /// last line is the LAN sentence. The lines here stand for what the command prints.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_status_command_shows_its_first_line_and_the_log_keeps_the_rest() {
        let mut state = start();
        begin(&mut state, "host status studio");
        assert_eq!(state.running.as_ref().unwrap().label, "host status");
        let lines = [
            "A host is running on this computer.",
            "LAN hosting is saved as on.",
        ];
        update(&mut state, done(&lines, None, false));
        assert_eq!(notice(&state), lines[0]);
        assert_eq!(state.log[0].lines, lines);
    }

    #[test]
    fn a_successful_command_is_logged_shown_and_reloads_what_it_changed() {
        let mut state = start();
        begin(&mut state, "host detach");
        let effects = update(
            &mut state,
            done(&["Starting.", "Hosting in the background."], None, false),
        );
        assert_eq!(notice(&state), "Hosting in the background.");
        assert_eq!(state.notice.as_ref().unwrap().tone, Tone::Good);
        assert!(state.running.is_none());
        assert!(effects
            .iter()
            .any(|e| matches!(e, Effect::LoadDevices { .. })));
        assert!(effects.iter().any(|e| matches!(e, Effect::LoadHost { .. })));
        let entry = &state.log[0];
        assert_eq!(
            (entry.label.as_str(), entry.has_succeeded),
            ("host detach", true)
        );
        assert_eq!(entry.lines, ["Starting.", "Hosting in the background."]);

        let mut state = start();
        command(&mut state, "forget a1b2c3");
        read_the_card(&mut state);
        key(&mut state, KeyCode::Char('y'));
        let effects = update(
            &mut state,
            done(&["Forgot host a1b2c3d4e5f6."], None, false),
        );
        assert!(effects
            .iter()
            .any(|e| matches!(e, Effect::LoadPairings { .. })));
        assert!(effects
            .iter()
            .any(|e| matches!(e, Effect::LoadDevices { .. })));
        assert!(!effects.iter().any(|e| matches!(e, Effect::LoadHost { .. })));
    }

    #[test]
    fn a_failed_command_shows_its_own_error_and_still_reloads() {
        let mut state = start();
        begin(&mut state, "host detach");
        let effects = update(&mut state, done(&[], Some("Host could not start."), false));
        assert!(effects
            .iter()
            .any(|e| matches!(e, Effect::LoadDevices { .. })));
        assert_eq!(notice(&state), "host detach failed: Host could not start.");
        assert_eq!(state.notice.as_ref().unwrap().tone, Tone::Bad);
        assert!(!state.log[0].has_succeeded);
        assert_eq!(state.log[0].lines, ["Host could not start."]);
        assert!(state.running.is_none());
        assert_eq!(
            command(&mut state, "host detach").len(),
            1,
            "a new command may start"
        );
    }

    #[test]
    fn a_redacted_pairing_code_is_replaced_by_the_standard_notice_everywhere() {
        let mut state = start();
        begin(&mut state, "host detach");
        update(
            &mut state,
            done(&["Hosting in the background."], None, true),
        );
        assert_eq!(notice(&state), PAIRING_CODE_NOTICE);
        assert_eq!(state.notice.as_ref().unwrap().tone, Tone::Warn);
        assert_eq!(
            state.log[0].lines,
            ["Hosting in the background.", PAIRING_CODE_NOTICE]
        );
        assert!(state.log[0].has_succeeded);
    }

    /// A Windows background start whose host could not leave the job this interface runs in
    /// (such as a scheduled task's) says so on the line before its last, and the notice must
    /// carry that, whole, on a standard terminal, rather than the last line's "continues". The
    /// end of the task leaves such a host running (seen on Windows 11), and the notice must not
    /// say otherwise. Its keys name their tab: `/host detach` runs from any tab, and `d` on the
    /// Devices tab ends a session at once. The lines go through the capture a real command's
    /// output takes.
    #[cfg(target_os = "windows")]
    #[test]
    fn a_background_host_left_in_this_interfaces_job_is_a_warning_that_names_the_job() {
        use std::io::Write;
        let note = rdx_windows_lifetime::JobPlacement::Inside.note().unwrap();
        let last = "Hosting continues in the background. Stop with rdx host down.";
        let mut output = crate::tui::commands::OutputBuffer::new();
        write!(output, "{note}\n{last}\n").unwrap();
        let mut state = start();
        begin(&mut state, "host detach");
        let outcome = CommandOutcome::capture(output, Ok(()));
        update(&mut state, Msg::CommandDone(outcome));
        let shown = notice(&state).to_owned();
        assert!(shown.contains("scheduled task"), "{shown}");
        assert!(
            shown.contains("ending the task leaves it running"),
            "{shown}"
        );
        assert!(
            shown.contains("on the Host tab stop hosting (x)"),
            "{shown}"
        );
        assert_eq!(state.notice.as_ref().unwrap().tone, Tone::Warn);
        let rows = layout::notice_lines(&shown, 80, state.notice_room());
        assert_eq!(rows.join(" "), shown);
        assert_eq!(state.log[0].lines, [note, last]);
        assert!(state.log[0].has_succeeded);
    }

    #[test]
    fn a_stray_result_without_a_running_command_changes_nothing() {
        let mut state = start();
        assert!(update(&mut state, done(&["x"], None, false)).is_empty());
        assert!(state.log.is_empty() && state.notice.is_none());
    }

    #[test]
    fn the_log_keeps_the_newest_entries_only() {
        let mut state = start();
        for index in 0..LOG_LIMIT + 5 {
            state.record(LogEntry {
                label: format!("entry {index}"),
                has_succeeded: true,
                lines: Vec::new(),
            });
        }
        assert_eq!(state.log.len(), LOG_LIMIT);
        assert_eq!(state.log[0].label, format!("entry {}", LOG_LIMIT + 4));
        assert_eq!(state.log[LOG_LIMIT - 1].label, "entry 5");
    }

    #[test]
    fn the_log_overlay_opens_with_l_scrolls_within_bounds_and_closes() {
        let mut state = start();
        for index in 0..30 {
            state.record(LogEntry {
                label: format!("entry {index}"),
                has_succeeded: index % 2 == 0,
                lines: vec!["a line".into(), "another line".into()],
            });
        }
        key(&mut state, KeyCode::Char('l'));
        let scroll = |state: &State| match &state.overlay {
            Some(Overlay::Log(view)) => view.scroll,
            other => panic!("log not open: {other:?}"),
        };
        assert_eq!(scroll(&state), 0);
        key(&mut state, KeyCode::Up);
        assert_eq!(scroll(&state), 0);
        key(&mut state, KeyCode::Down);
        key(&mut state, KeyCode::Char('j'));
        assert_eq!(scroll(&state), 2);
        key(&mut state, KeyCode::End);
        assert_eq!(scroll(&state), state.max_log_scroll());
        key(&mut state, KeyCode::Down);
        assert_eq!(scroll(&state), state.max_log_scroll());
        key(&mut state, KeyCode::PageUp);
        assert!(scroll(&state) < state.max_log_scroll());
        key(&mut state, KeyCode::Home);
        assert_eq!(scroll(&state), 0);
        key(&mut state, KeyCode::Char('l'));
        assert_eq!(state.overlay, None);
    }

    #[test]
    fn host_tab_keys_run_the_same_commands_as_the_palette() {
        let mut state = start();
        state.tab = Tab::Host;
        assert_eq!(
            key(&mut state, KeyCode::Char('s')),
            vec![argv(&["host", "--detach"])]
        );
        state.running = None;
        assert_eq!(
            key(&mut state, KeyCode::Char('d')),
            vec![argv(&["host", "--daemon"])]
        );
        state.running = None;
        assert!(key(&mut state, KeyCode::Char('x')).is_empty());
        assert_eq!(card(&state).argv, ["host", "down"]);
        read_the_card(&mut state);
        key(&mut state, KeyCode::Esc);
        key(&mut state, KeyCode::Char('D'));
        assert_eq!(card(&state).argv, ["host", "--daemon-remove"]);
        read_the_card(&mut state);
        key(&mut state, KeyCode::Esc);
        let refreshed = key(&mut state, KeyCode::Char('r'));
        assert!(refreshed
            .iter()
            .any(|e| matches!(e, Effect::LoadDevices { .. })));
    }

    /// `R` is `/host reset`: the same question first, with Cancel selected, and the same
    /// command after a yes. Only macOS has the command.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_reset_key_asks_the_question_of_the_palette_command_before_it_runs() {
        let mut by_command = start();
        command(&mut by_command, "host reset");
        let mut state = start();
        state.tab = Tab::Host;
        assert!(key(&mut state, KeyCode::Char('R')).is_empty());
        assert_eq!(card(&state).argv, ["host", "reset"]);
        assert_eq!(card(&state).title, card(&by_command).title);
        assert_eq!(card(&state).lines, card(&by_command).lines);
        assert_eq!(card(&state).selected, ConfirmCard::CANCEL);
        assert!(state.running.is_none());
        read_the_card(&mut state);
        assert_eq!(
            key(&mut state, KeyCode::Char('y')),
            vec![argv(&["host", "reset"])]
        );
        assert_eq!(state.running.as_ref().unwrap().reload, Reload::Host);
    }

    /// `E` is `/host daemon --elevated`: the same command, and the same running note, as
    /// the palette gives. Only Windows has the flag.
    #[cfg(target_os = "windows")]
    #[test]
    fn the_elevated_key_runs_the_palette_command_for_a_sign_in_start_with_administrator_rights() {
        let mut state = start();
        state.tab = Tab::Host;
        assert_eq!(
            key(&mut state, KeyCode::Char('E')),
            vec![argv(&["host", "--daemon", "--elevated"])]
        );
        assert_eq!(state.running.as_ref().unwrap().label, "host daemon");
        assert_eq!(state.running.as_ref().unwrap().reload, Reload::Host);
    }

    #[test]
    fn host_keys_do_nothing_on_other_tabs() {
        for tab in [Tab::Devices, Tab::Pairings, Tab::Doctor] {
            let mut state = start();
            state.tab = tab;
            for code in ['s', 'x', 'd', 'D', 'R', 'E'] {
                assert!(
                    key(&mut state, KeyCode::Char(code)).is_empty(),
                    "{tab:?} {code}"
                );
                assert!(
                    state.running.is_none() && state.overlay.is_none(),
                    "{tab:?} {code}"
                );
            }
        }
    }

    /// `M` and `/host media [inside-tailscale on|off]`.
    mod media_switch {
        use super::*;
        use crate::host_media::Answer;
        use rdx_session::access::media::MediaRoute;

        fn media(word: &str) -> Effect {
            argv(&["host", "media", "inside-tailscale", word])
        }

        /// The Host tab with `saved` read as the setting and no host running.
        fn read(saved: MediaRoute) -> State {
            let mut state = start();
            state.tab = Tab::Host;
            state.host = HostStatus::NotHosting;
            state.media_route = Some(saved);
            state.media_running = Some(Answer::NoHost);
            state
        }

        /// The key saves the other setting through the command, one at a time, and the
        /// host is read again. A setting that cannot be read is saved as on, never off.
        /// No card asks first: no session ends by the setting. A second press before the
        /// read lands turns around what was just saved.
        #[test]
        fn the_media_key_runs_the_command_for_the_other_setting_and_reads_the_host_again() {
            for (saved, word) in [
                (MediaRoute::Any, "on"),
                (MediaRoute::InsideTailscale, "off"),
                (MediaRoute::Unreadable, "on"),
            ] {
                let mut state = read(saved);
                assert_eq!(key(&mut state, KeyCode::Char('M')), [media(word)]);
                assert!(state.overlay.is_none(), "{saved:?}");
                let label = format!("host media inside-tailscale {word}");
                assert_eq!(state.running.as_ref().unwrap().label, label);
                assert!(key(&mut state, KeyCode::Char('M')).is_empty());
                let reloads = update(&mut state, done(&["Synthetic saved line."], None, false));
                assert!(reloads.iter().any(|e| matches!(e, Effect::LoadHost { .. })));
                let back = if word == "on" { "off" } else { "on" };
                assert_eq!(key(&mut state, KeyCode::Char('M')), [media(back)]);
            }
            let typed = "host media inside-tailscale off";
            assert_eq!(command(&mut read(MediaRoute::Any), typed), [media("off")]);
            // Before the first read nothing is known of what is saved, nor whether this
            // interface is isolated: neither the key nor the command runs anything.
            for ask in [
                |state: &mut State| key(state, KeyCode::Char('M')),
                |state: &mut State| command(state, "host media inside-tailscale off"),
            ] {
                let mut unread = start();
                unread.tab = Tab::Host;
                assert!(ask(&mut unread).is_empty());
                assert!(notice(&unread).contains("Still checking the host"));
                assert!(unread.running.is_none());
            }
            // The key is the Host tab's alone.
            let mut elsewhere = read(MediaRoute::Any);
            elsewhere.tab = Tab::Devices;
            assert!(key(&mut elsewhere, KeyCode::Char('M')).is_empty());
            assert!(elsewhere.running.is_none());
        }

        /// The setting is the installed RDX's: an isolated interface runs nothing, and
        /// answers with the command's own refusal.
        #[test]
        fn an_isolated_interface_saves_nothing() {
            let mut state = read(MediaRoute::Any);
            state.host_access = Some(host_access::Reading::Isolated);
            assert!(key(&mut state, KeyCode::Char('M')).is_empty());
            assert_eq!(notice(&state), crate::host_media::ISOLATED);
            assert!(state.running.is_none());
        }

        /// A host that is still starting here may be saving the route itself, so neither
        /// the key nor the command saves it meanwhile.
        #[test]
        fn a_host_still_starting_saves_nothing() {
            for ask in [
                |state: &mut State| key(state, KeyCode::Char('M')),
                |state: &mut State| command(state, "host media inside-tailscale on"),
            ] {
                let mut state = read(MediaRoute::Any);
                state.foreground = Foreground::Starting { run: 1 };
                assert!(ask(&mut state).is_empty());
                assert_eq!(notice(&state), foreground::STILL_STARTING);
                assert!(state.running.is_none());
            }
        }

        /// `/host media` alone runs nothing: it shows the Host tab and says the tab's line
        /// in the notice, for a window too short to hold the line.
        #[test]
        fn host_media_alone_shows_the_tab_and_says_its_line() {
            let mut state = read(MediaRoute::InsideTailscale);
            state.tab = Tab::Devices;
            state.media_running = Some(Answer::NotFollowed);
            assert!(command(&mut state, "host media").is_empty());
            assert_eq!(state.tab, Tab::Host);
            let said = notice(&state);
            let words = media_route::words(state.media_route, state.media_running);
            assert_eq!(said, format!("Tailscale media: {words}"));
            assert!(state.running.is_none());
        }
    }

    /// `P` and `/host p2p [on|off]`.
    mod p2p_switch {
        use super::*;
        use rdx_words::guest::host_p2p as words;

        #[cfg(any(target_os = "macos", target_os = "windows"))]
        use crate::tui::host_p2p::Answer;
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        use rdx_session::access::guest_p2p::GuestDirectP2pSetting;
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        use rdx_session::access::GuestDirectP2pState;

        #[cfg(any(target_os = "macos", target_os = "windows"))]
        fn p2p(word: &str) -> Effect {
            argv(&["host", "p2p", word])
        }

        #[cfg(any(target_os = "macos", target_os = "windows"))]
        fn read(saved: GuestDirectP2pSetting) -> State {
            let mut state = start();
            state.tab = Tab::Host;
            state.host = HostStatus::NotHosting;
            state.p2p.saved = Some(saved);
            state.p2p.running = Some(Answer::NoHost);
            state
        }

        #[cfg(any(target_os = "macos", target_os = "windows"))]
        #[test]
        fn the_p2p_key_runs_the_command_for_the_other_setting_and_reads_the_host_again() {
            for (saved, word) in [
                (GuestDirectP2pSetting::Off, "on"),
                (GuestDirectP2pSetting::On, "off"),
                (GuestDirectP2pSetting::Unreadable, "on"),
            ] {
                let mut state = read(saved);
                assert_eq!(key(&mut state, KeyCode::Char('P')), [p2p(word)]);
                assert!(state.overlay.is_none(), "{saved:?}");
                let label = format!("host p2p {word}");
                assert_eq!(state.running.as_ref().unwrap().label, label);
                assert!(key(&mut state, KeyCode::Char('P')).is_empty());
                let reloads = update(&mut state, done(&["Synthetic saved line."], None, false));
                assert!(reloads.iter().any(|e| matches!(e, Effect::LoadHost { .. })));
                let back = if word == "on" { "off" } else { "on" };
                assert_eq!(key(&mut state, KeyCode::Char('P')), [p2p(back)]);
            }
            assert_eq!(
                command(&mut read(GuestDirectP2pSetting::Off), "host p2p on"),
                [p2p("on")]
            );
            for ask in [
                |state: &mut State| key(state, KeyCode::Char('P')),
                |state: &mut State| command(state, "host p2p on"),
            ] {
                let mut unread = start();
                unread.tab = Tab::Host;
                assert!(ask(&mut unread).is_empty());
                assert!(notice(&unread).contains("Still checking the host"));
                assert!(unread.running.is_none());
            }
            // Isolated interface and a starting host save nothing.
            let mut isolated = read(GuestDirectP2pSetting::Off);
            isolated.host_access = Some(host_access::Reading::Isolated);
            assert!(key(&mut isolated, KeyCode::Char('P')).is_empty());
            assert_eq!(notice(&isolated), words::ISOLATED);
            assert!(isolated.running.is_none());

            let mut starting = read(GuestDirectP2pSetting::Off);
            starting.foreground = Foreground::Starting { run: 1 };
            assert!(key(&mut starting, KeyCode::Char('P')).is_empty());
            assert_eq!(notice(&starting), foreground::STILL_STARTING);
            assert!(starting.running.is_none());

            // The key is the Host tab's alone.
            let mut elsewhere = read(GuestDirectP2pSetting::Off);
            elsewhere.tab = Tab::Devices;
            assert!(key(&mut elsewhere, KeyCode::Char('P')).is_empty());
            assert!(elsewhere.running.is_none());
        }

        #[cfg(any(target_os = "macos", target_os = "windows"))]
        #[test]
        fn host_p2p_alone_shows_the_tab_and_says_what_the_cli_says() {
            let mut state = read(GuestDirectP2pSetting::On);
            state.tab = Tab::Devices;
            state.p2p.running = Some(Answer::NotFollowed);
            assert!(command(&mut state, "host p2p").is_empty());
            assert_eq!(state.tab, Tab::Host);
            assert_eq!(
                notice(&state),
                format!("{} {}", words::SAVED_STATUS_ON, words::NOT_FOLLOWED)
            );
            assert!(state.running.is_none());

            state.p2p.running = Some(Answer::Follows(GuestDirectP2pState::On));
            command(&mut state, "host p2p");
            assert!(notice(&state).ends_with(words::HOST_STATUS_ON));

            state.p2p.running = None;
            command(&mut state, "host p2p");
            assert_eq!(notice(&state), "Direct peer-to-peer: checking…");

            state.host_access = Some(host_access::Reading::Isolated);
            command(&mut state, "host p2p");
            assert_eq!(notice(&state), words::ISOLATED_VIEW);
        }

        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        #[test]
        fn linux_turns_away_every_form_of_host_p2p() {
            for typed in ["host p2p", "host p2p on", "host p2p off"] {
                let mut state = start();
                assert!(command(&mut state, typed).is_empty(), "{typed}");
                assert_eq!(notice(&state), words::NO_SETTING, "{typed}");
                assert!(state.running.is_none());
            }
        }
    }

    /// `A` and `/host audio [on|off]`.
    mod sound_switch {
        use super::lan_switch::host;
        use super::*;
        use crate::host_audio::Answer;
        use rdx_session::access::audio::AudioSetting;
        use rdx_session::access::{HostAudio, LanState};

        const CONNECTED: &str = "A viewer is connected. If it asked for sound, it stops hearing this computer within about two seconds. Its session goes on.";
        const UNCHECKED: &str = "A viewer is connected, and the host could not be checked. If it asked for sound, that may stop within about two seconds. Its session goes on.";
        const UNREAD: &str = "The host was not read, so a viewer may be connected. If it asked for sound, that may stop within about two seconds. Its session goes on.";
        const LAN_CONNECTED: &str = "A viewer is connected. If it joined over this network, its session ends now. Saved pairings are kept.";
        const BOTH: &str = "A viewer is connected. If it joined over this network, its session ends now. If it asked for sound, that stops within about two seconds. Saved pairings are kept.";
        const BOTH_MAYBE: &str = "A viewer may be connected. If it joined over this network, its session may end now. If it asked for sound, that may stop within about two seconds. Saved pairings are kept.";

        fn sound(word: &str) -> Effect {
            argv(&["host", "audio", word])
        }

        /// The Host tab with `saved` read as the setting and no host running.
        fn read(saved: AudioSetting) -> State {
            let mut state = start();
            state.tab = Tab::Host;
            state.host = HostStatus::NotHosting;
            state.sound.saved = Some(saved);
            state.sound.running = Some(Answer::NoHost);
            state
        }

        /// The Host tab beside a background host that reports `occupancy`, where `running`
        /// is what that host is taken to do about the setting. The setting is saved as on.
        fn beside_host(occupancy: &str, running: Option<Answer>) -> State {
            let mut state = read(AudioSetting::On);
            state.host = host(occupancy);
            state.sound.running = running;
            state
        }

        const SHARES: Option<Answer> = Some(Answer::Follows(HostAudio::On));

        /// The key saves the other setting through the command, one at a time, and the
        /// host is read again. A setting that cannot be read is saved as on, which is what
        /// the tab shows it as turning around. A second press before the read lands turns
        /// around what was just saved. Before the first read nothing is known, nor whether
        /// this interface is isolated, so neither the key nor the command runs anything.
        #[test]
        fn the_sound_key_runs_the_command_for_the_other_setting_and_reads_the_host_again() {
            for (saved, word) in [
                (AudioSetting::On, "off"),
                (AudioSetting::Off, "on"),
                (AudioSetting::Unreadable, "on"),
            ] {
                let mut state = read(saved);
                assert_eq!(key(&mut state, KeyCode::Char('A')), [sound(word)]);
                assert!(state.overlay.is_none(), "{saved:?}");
                let label = format!("host audio {word}");
                assert_eq!(state.running.as_ref().unwrap().label, label);
                assert!(
                    key(&mut state, KeyCode::Char('A')).is_empty(),
                    "one at a time"
                );
                let reloads = update(&mut state, done(&["Synthetic saved line."], None, false));
                assert!(reloads.iter().any(|e| matches!(e, Effect::LoadHost { .. })));
                let back = if word == "on" { "off" } else { "on" };
                assert_eq!(key(&mut state, KeyCode::Char('A')), [sound(back)]);
            }
            assert_eq!(
                command(&mut read(AudioSetting::Off), "host audio off"),
                [sound("off")]
            );
            for ask in [
                |state: &mut State| key(state, KeyCode::Char('A')),
                |state: &mut State| command(state, "host audio off"),
            ] {
                let mut unread = start();
                unread.tab = Tab::Host;
                assert!(ask(&mut unread).is_empty());
                assert!(notice(&unread).contains("Still checking the host"));
                assert!(unread.running.is_none());
            }
            // The key is the Host tab's alone.
            let mut elsewhere = read(AudioSetting::On);
            elsewhere.tab = Tab::Devices;
            assert!(key(&mut elsewhere, KeyCode::Char('A')).is_empty());
            assert!(elsewhere.running.is_none());
        }

        /// The command is the installed RDX's: an isolated interface runs nothing, and
        /// answers with the command's own refusal. So does a host that is still starting
        /// here, which may be saving the setting itself.
        #[test]
        fn an_isolated_interface_and_a_host_still_starting_save_nothing() {
            let mut state = read(AudioSetting::On);
            state.host_access = Some(host_access::Reading::Isolated);
            assert!(key(&mut state, KeyCode::Char('A')).is_empty());
            assert_eq!(notice(&state), crate::host_audio::ISOLATED);
            assert!(state.running.is_none());

            let mut state = read(AudioSetting::On);
            state.foreground = Foreground::Starting { run: 1 };
            assert!(key(&mut state, KeyCode::Char('A')).is_empty());
            assert_eq!(notice(&state), foreground::STILL_STARTING);
            assert!(state.running.is_none());
        }

        /// `/host audio` alone runs nothing: it shows the Host tab and says in the notice
        /// what `rdx host audio` prints, for a window too short to hold the tab's line. The
        /// host is described by its own report and by nothing else.
        #[test]
        fn host_audio_alone_shows_the_tab_and_says_what_the_cli_says() {
            let mut state = read(AudioSetting::On);
            state.tab = Tab::Devices;
            state.sound.running = Some(Answer::NotFollowed);
            assert!(command(&mut state, "host audio").is_empty());
            assert_eq!(state.tab, Tab::Host);
            let said =
                "Sound sharing is saved as on. The running host does not follow this setting.";
            assert_eq!(notice(&state), said);
            assert!(state.running.is_none());
            state.sound.running = SHARES;
            command(&mut state, "host audio");
            assert!(notice(&state).ends_with(
                "The running host shares this computer's sound with the viewers that ask for it."
            ));
            // A host that was only just seen is not described yet.
            state.sound.running = None;
            command(&mut state, "host audio");
            assert_eq!(notice(&state), "Sound sharing: checking…");
        }

        /// A way to turn sound sharing off: what the person does, and the command it runs
        /// under its label.
        type TurnOff = (
            fn(&mut State) -> Vec<Effect>,
            &'static [&'static str],
            &'static str,
        );

        /// The ways the interface turns sound sharing off beside a background host on every
        /// system. A background start with `--no-audio` saves the setting before it starts.
        const TURN_OFFS: [TurnOff; 4] = [
            (
                |state| key(state, KeyCode::Char('A')),
                &["host", "audio", "off"],
                "host audio off",
            ),
            (
                |state| command(state, "host audio off"),
                &["host", "audio", "off"],
                "host audio off",
            ),
            (
                |state| command(state, "host detach --no-audio"),
                &["host", "--detach", "--no-audio"],
                "host detach",
            ),
            (
                |state| command(state, "host daemon --no-audio"),
                &["host", "--daemon", "--no-audio"],
                "host daemon",
            ),
        ];

        /// Every way on this system. On macOS `/host up --no-audio` beside a background host
        /// runs the switch itself, as `rdx host up --no-audio` saves there and then gives a
        /// code. On Windows that start is turned away beside any host, and saves nothing.
        fn turn_offs() -> Vec<TurnOff> {
            let mut ways = TURN_OFFS.to_vec();
            if cfg!(target_os = "macos") {
                ways.push((
                    |state| command(state, "host up --no-audio"),
                    &["host", "audio", "off"],
                    "host audio off",
                ));
            }
            ways
        }

        /// A host that follows the setting stops the sound of an open session as soon as it
        /// has read it. Nothing is saved before the person has said yes, whichever command
        /// would save it.
        #[test]
        fn turning_sound_off_under_a_viewer_asks_first_and_cancel_is_the_choice() {
            for occupancy in ["in_use", "admitting"] {
                for (ask, words, label) in turn_offs() {
                    let at = format!("{occupancy} {label}");
                    let mut state = beside_host(occupancy, SHARES);
                    assert!(ask(&mut state).is_empty(), "{at}");
                    assert_eq!(card(&state).title, "Turn sound sharing off?");
                    assert_eq!(card(&state).lines, [CONNECTED]);
                    read_the_card(&mut state);
                    assert!(key(&mut state, KeyCode::Enter).is_empty(), "{at}");
                    assert!(state.overlay.is_none() && state.running.is_none());
                    ask(&mut state);
                    // A key that came with the one that asked is no answer.
                    assert!(key(&mut state, KeyCode::Char('y')).is_empty(), "{at}");
                    assert_eq!(card(&state).selected, ConfirmCard::CANCEL, "{at}");
                    read_the_card(&mut state);
                    assert_eq!(key(&mut state, KeyCode::Char('y')), [argv(words)], "{at}");
                    assert_eq!(state.running.as_ref().unwrap().label, label);
                }
            }
        }

        /// No question where no sound can stop: no viewer, no host, a host that does not
        /// follow the setting or already shares none; and none before turning it on.
        #[test]
        fn nothing_is_asked_where_no_sound_can_stop() {
            let silent = [
                Answer::NotFollowed,
                Answer::Older,
                Answer::Follows(HostAudio::Off),
            ];
            for (ask, words, _) in turn_offs() {
                let mut vacant = beside_host("vacant", SHARES);
                assert_eq!(ask(&mut vacant), [argv(words)]);
                for running in silent {
                    let mut state = beside_host("in_use", Some(running));
                    assert_eq!(ask(&mut state), [argv(words)], "{running:?}");
                }
            }
            // With no host the keys and commands that only save run at once. A start from
            // here is a host of its own, whose worker saves the setting.
            for (ask, words, _) in TURN_OFFS {
                let mut state = read(AudioSetting::On);
                assert_eq!(ask(&mut state), [argv(words)], "no host");
            }
            let mut state = beside_host("in_use", SHARES);
            state.sound.saved = Some(AudioSetting::Off);
            assert_eq!(command(&mut state, "host audio on"), [sound("on")]);
            assert!(state.overlay.is_none());
        }

        /// A host of which nothing is known may follow the setting and have a viewer: the
        /// question is asked, and says only that the sound may stop.
        #[test]
        fn a_host_that_could_not_be_checked_or_read_is_asked_about_as_if_it_followed() {
            for running in [Some(Answer::Unknown), Some(Answer::NoHost), None] {
                let mut state = beside_host("in_use", running);
                assert!(command(&mut state, "host audio off").is_empty());
                assert_eq!(card(&state).lines, [UNCHECKED], "{running:?}");
            }
            let mut unread = read(AudioSetting::On);
            unread.host = HostStatus::Unreachable("timed out".into());
            assert!(command(&mut unread, "host audio off").is_empty());
            assert_eq!(card(&unread).lines, [UNREAD]);
        }

        /// A background start's LAN question is asked whichever flag wraps it. The parser
        /// puts the sound flag outside the LAN one, and a question that read only the
        /// outermost wrapper never asked for `--no-lan` beside `--audio`.
        #[test]
        fn the_lan_question_is_asked_whichever_flag_wraps_the_start() {
            for input in [
                "host daemon --audio --no-lan",
                "host detach --no-lan --audio",
                "host detach --no-lan --no-audio",
            ] {
                // Sound is not at stake here, so only the LAN question can be what is asked.
                let mut state = beside_host("in_use", Some(Answer::NotFollowed));
                state.lan_running = Some(crate::host_lan::Answer::Follows(LanState::On));
                assert!(command(&mut state, input).is_empty(), "{input}");
                assert_eq!(card(&state).title, "Turn LAN hosting off?", "{input}");
                assert_eq!(card(&state).lines, [LAN_CONNECTED], "{input}");
            }
            // Turning either on asks nothing.
            let mut state = beside_host("in_use", SHARES);
            state.lan_running = Some(crate::host_lan::Answer::Follows(LanState::On));
            assert!(!command(&mut state, "host daemon --audio --lan").is_empty());
            assert!(state.overlay.is_none());
        }

        /// Sound off with LAN hosting kept asks only about the sound; both off asks once,
        /// and the card names both, so that what the person confirms is what is saved.
        #[test]
        fn one_card_asks_about_both_settings_when_a_start_turns_both_off() {
            let words = &["host", "--detach", "--no-lan", "--no-audio"];
            let mut state = beside_host("in_use", SHARES);
            state.lan_running = Some(crate::host_lan::Answer::Keeps);
            assert!(command(&mut state, "host detach --no-lan --no-audio").is_empty());
            assert_eq!(card(&state).title, "Turn sound sharing off?");
            assert_eq!(card(&state).lines, [CONNECTED]);

            let mut state = beside_host("in_use", SHARES);
            state.lan_running = Some(crate::host_lan::Answer::Follows(LanState::On));
            assert!(command(&mut state, "host detach --no-lan --no-audio").is_empty());
            assert_eq!(
                card(&state).title,
                "Turn LAN hosting and sound sharing off?"
            );
            assert_eq!(card(&state).lines, [BOTH]);
            read_the_card(&mut state);
            assert_eq!(key(&mut state, KeyCode::Char('y')), [argv(words)]);

            // Where either half would have been the hedged question, so is the one card:
            // it says no more than the halves know.
            let on = Some(crate::host_lan::Answer::Follows(LanState::On));
            for (sound_running, lan_running) in [
                (Some(Answer::Unknown), on),
                (SHARES, None),
                (SHARES, Some(crate::host_lan::Answer::Unknown)),
            ] {
                let mut state = beside_host("in_use", sound_running);
                state.lan_running = lan_running;
                assert!(command(&mut state, "host detach --no-lan --no-audio").is_empty());
                assert_eq!(
                    card(&state).title,
                    "Turn LAN hosting and sound sharing off?"
                );
                assert_eq!(card(&state).lines, [BOTH_MAYBE], "{sound_running:?}");
            }
            let mut unread = beside_host("in_use", SHARES);
            unread.host = HostStatus::Unreachable("timed out".into());
            unread.lan_running = on;
            assert!(command(&mut unread, "host detach --no-lan --no-audio").is_empty());
            assert_eq!(card(&unread).lines, [BOTH_MAYBE]);
        }

        /// `/host up --audio` beside a background host saves the setting and then owes a
        /// pairing code, as `rdx host up --audio` gives one there. Only one setting is
        /// saved before the code: the interface runs one command at a time, and says so
        /// rather than saving one of two flags. On Windows that start is turned away beside any
        /// host, as it is with `--lan`.
        #[cfg(target_os = "macos")]
        #[test]
        fn a_start_beside_a_background_host_saves_the_sound_setting_and_then_gives_its_code() {
            let asks_code = |effects: &[Effect]| {
                let is_request = |effect: &Effect| matches!(effect, Effect::RequestHostCode { .. });
                effects.iter().any(is_request)
            };
            let land = |state: &mut State| {
                let confirmed = host_access::Reading::Read {
                    standing: crate::host_access::rule::Standing::Confirmed,
                    tried: Some(0),
                    lookup: None,
                };
                let read = Msg::Host {
                    seq: state.host_load.begin(),
                    status: host("vacant"),
                    lan_hosting: Some(true),
                    lan_running: crate::host_lan::Answer::Follows(LanState::On),
                    media: crate::tui::media_route::Read::off_without_host(),
                    audio: crate::tui::host_audio::Read::off_without_host(),
                    mic: crate::tui::host_mic::Read::off_without_host(),
                    p2p: crate::tui::host_p2p::Read::off_without_host(),
                    access: confirmed,
                };
                update(state, read)
            };
            let mut state = beside_host("vacant", SHARES);
            assert_eq!(command(&mut state, "host up --no-audio"), [sound("off")]);
            update(&mut state, done(&[], None, false));
            let effects = land(&mut state);
            assert!(asks_code(&effects), "{effects:?}");

            // A save that failed owes no code.
            let mut state = beside_host("vacant", SHARES);
            command(&mut state, "host up --audio");
            update(&mut state, done(&[], Some("synthetic failure"), false));
            let effects = land(&mut state);
            assert!(!asks_code(&effects), "{effects:?}");

            let mut state = beside_host("vacant", SHARES);
            assert!(command(&mut state, "host up --no-lan --audio").is_empty());
            assert_eq!(
                notice(&state),
                "A host runs in the background. Save one setting at a time: /host lan, /host media inside-tailscale, /host audio and /host mic, or L, M, A and V on the Host tab."
            );
            assert!(state.running.is_none() && state.overlay.is_none());
        }

        /// The notice is a success where the running host took the setting, or none runs,
        /// and a warning where the answer ends in a line that confirms nothing.
        #[test]
        fn a_saved_setting_the_host_was_not_seen_to_take_is_a_warning() {
            use crate::host_audio::{NOT_FOLLOWED, OLDER_HOST};
            for (last, tone) in [
                (
                    "Saved: a host that goes by this setting shares no sound.",
                    Tone::Good,
                ),
                (NOT_FOLLOWED, Tone::Warn),
                (OLDER_HOST, Tone::Warn),
                (
                    "The running host has not confirmed the change. Run /host audio to check.",
                    Tone::Warn,
                ),
            ] {
                let mut state = read(AudioSetting::On);
                key(&mut state, KeyCode::Char('A'));
                update(&mut state, done(&["Saved line.", last], None, false));
                assert_eq!(notice(&state), last);
                assert_eq!(state.notice.as_ref().unwrap().tone, tone, "{last}");
            }
        }
    }

    /// `V` and `/host mic [status|on|off|install|uninstall]`.
    mod mic_switch {
        use super::*;
        use rdx_words::mic::cli;

        #[cfg(any(target_os = "macos", target_os = "linux"))]
        use super::lan_switch::host;
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        use crate::host_mic::Answer;
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        use rdx_session::access::mic::MicSetting;
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        use rdx_session::access::HostMic;
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        use rdx_words::mic::doctor::DoctorState;

        #[cfg(any(target_os = "macos", target_os = "linux"))]
        fn mic(word: &str) -> Effect {
            argv(&["host", "mic", word])
        }

        #[cfg(any(target_os = "macos", target_os = "linux"))]
        fn read(saved: MicSetting) -> State {
            let mut state = start();
            state.tab = Tab::Host;
            state.host = HostStatus::NotHosting;
            state.mic.saved = Some(saved);
            state.mic.running = Some(Answer::NoHost);
            state.mic.driver = Some(DoctorState::Ready);
            state
        }

        #[cfg(any(target_os = "macos", target_os = "linux"))]
        fn beside_host(occupancy: &str, running: Option<Answer>) -> State {
            let mut state = read(MicSetting::On);
            state.host = host(occupancy);
            state.mic.running = running;
            state
        }

        /// Protects the Host tab `V` shortcut, `/host mic` palette commands, `RDX_STATE_DIR`
        /// isolation refusal, and the active-session confirmation card when turning microphone
        /// forwarding off while a viewer is connected.
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        #[test]
        fn host_mic_key_and_palette_switch_and_confirm_off_under_a_viewer() {
            // Turning on or toggling off without a viewer runs immediately without a card.
            let mut state = read(MicSetting::Off);
            assert_eq!(key(&mut state, KeyCode::Char('V')), [mic("on")]);
            assert!(state.overlay.is_none());
            assert_eq!(state.running.as_ref().unwrap().label, "host mic on");
            assert_eq!(state.running.as_ref().unwrap().reload, Reload::Host);

            // Turning off while a viewer is connected to a host that follows mic (or could not be
            // checked) opens the confirmation card with Cancel selected and runs only after yes.
            for (running, expected_body) in [
                (
                    Some(Answer::Follows(HostMic::On)),
                    Some(cli::TUI_CONFIRM_OFF_BODY),
                ),
                (
                    Some(Answer::Unknown),
                    Some("A viewer is connected, and the host could not be checked. A connected viewer's microphone may stop immediately."),
                ),
                (
                    None,
                    Some("A viewer is connected, and the host could not be checked. A connected viewer's microphone may stop immediately."),
                ),
                (Some(Answer::Follows(HostMic::Off)), None),
                (Some(Answer::NotFollowed), None),
            ] {
                let mut state = beside_host("in_use", running);
                let effects = key(&mut state, KeyCode::Char('V'));
                if let Some(body) = expected_body {
                    assert!(effects.is_empty(), "{running:?}");
                    assert_eq!(card(&state).title, cli::TUI_CONFIRM_OFF_TITLE);
                    assert_eq!(card(&state).lines, [body]);
                    assert_eq!(card(&state).selected, ConfirmCard::CANCEL);
                    read_the_card(&mut state);
                    assert_eq!(key(&mut state, KeyCode::Char('y')), [mic("off")]);
                    assert!(state.overlay.is_none());
                } else {
                    assert_eq!(effects, [mic("off")], "{running:?}");
                    assert!(state.overlay.is_none(), "{running:?}");
                }
            }

            // No viewer connected -> turning off runs immediately without a card.
            let mut vacant = beside_host("vacant", Some(Answer::Follows(HostMic::On)));
            assert_eq!(command(&mut vacant, "host mic off"), [mic("off")]);
            assert!(vacant.overlay.is_none());

            // `/host mic` and `/host mic status` switch to Host tab and report live state.
            let mut shown = beside_host("vacant", Some(Answer::Follows(HostMic::On)));
            shown.tab = Tab::Devices;
            assert!(command(&mut shown, "host mic status").is_empty());
            assert_eq!(shown.tab, Tab::Host);
            assert!(notice(&shown).contains(cli::HOST_FOLLOWS_ON));

            // `/host mic install` and `uninstall` run the CLI command with Host reload.
            let mut state = read(MicSetting::Off);
            assert_eq!(command(&mut state, "host mic install"), [mic("install")]);
            assert_eq!(state.running.as_ref().unwrap().reload, Reload::Host);
            let mut state = read(MicSetting::Off);
            assert_eq!(
                command(&mut state, "host mic uninstall"),
                [mic("uninstall")]
            );
            assert_eq!(state.running.as_ref().unwrap().reload, Reload::Host);

            // Isolated run (`RDX_STATE_DIR`) refuses to switch and reports `ISOLATED` on status.
            let mut isolated = read(MicSetting::Off);
            isolated.host_access = Some(host_access::Reading::Isolated);
            assert!(key(&mut isolated, KeyCode::Char('V')).is_empty());
            assert_eq!(notice(&isolated), crate::host_mic::ISOLATED);
            assert!(command(&mut isolated, "host mic status").is_empty());
            assert_eq!(notice(&isolated), crate::host_mic::ISOLATED);
        }

        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        #[test]
        fn unsupported_platform_turns_away_every_form_of_host_mic() {
            for typed in [
                "host mic",
                "host mic status",
                "host mic on",
                "host mic off",
                "host mic install",
                "host mic uninstall",
            ] {
                let mut state = start();
                assert!(command(&mut state, typed).is_empty(), "{typed}");
                assert_eq!(notice(&state), cli::NO_SETTING, "{typed}");
                assert!(state.running.is_none());
            }
            let mut state = start();
            assert!(set_host_mic(&mut state, true).is_empty());
            assert_eq!(notice(&state), cli::NO_SETTING);
            assert_eq!(state.notice.as_ref().unwrap().tone, Tone::Warn);
            let mut state = start();
            show_host_mic(&mut state);
            assert_eq!(notice(&state), cli::NO_SETTING);
            assert_eq!(state.notice.as_ref().unwrap().tone, Tone::Warn);
        }
    }

    /// `L` and `/host lan on|off`.
    mod lan_switch {
        use super::*;
        use crate::host_access::rule::{Standing, REPORT_WAIT};
        use crate::host_lan::Answer;
        use rdx_session::access::LanState;

        const INSTANCE: &str = "a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1";
        const CONNECTED: &str = "A viewer is connected. If it joined over this network, its session ends now. Saved pairings are kept.";
        const UNCHECKED: &str = "A viewer is connected, and the host could not be checked. If it joined over this network, its session may end now. Saved pairings are kept.";

        fn lan(word: &str) -> Effect {
            argv(&["host", "lan", word])
        }

        /// The Host tab with `saved` read as the setting and no host running.
        fn read(saved: Option<bool>) -> State {
            let mut state = start();
            state.tab = Tab::Host;
            state.host = HostStatus::NotHosting;
            state.lan_hosting = saved;
            state.has_read_lan_hosting = true;
            state.lan_running = Some(Answer::NoHost);
            state
        }

        /// A background host that listens on this network, can give a pairing code and
        /// reports `occupancy`.
        pub(super) fn host(occupancy: &str) -> HostStatus {
            let lan = rdx_control::HostEndpoint {
                transport: rdx_control::HostTransport::Lan,
                address: "192.0.2.20:49379".parse().unwrap(),
            };
            let snapshot = rdx_control::HostSnapshot {
                endpoints: vec![lan],
                pairing: rdx_control::PairingAvailability::Closed,
                occupancy: occupancy.into(),
                ..rdx_control::HostSnapshot::default()
            };
            let lifetime = Some(rdx_control::HostLifetime::Native {});
            HostStatus::Hosting(Box::new(HostInfo::new(INSTANCE, &snapshot, lifetime)))
        }

        /// A read of the host lands: it reports a viewer, the setting is saved as on, and
        /// `running` is what the host does about it.
        fn land(state: &mut State, running: Answer) -> Vec<Effect> {
            let confirmed = host_access::Reading::Read {
                standing: Standing::Confirmed,
                tried: Some(0),
                lookup: None,
            };
            let read = Msg::Host {
                seq: state.host_load.begin(),
                status: host("in_use"),
                lan_hosting: Some(true),
                lan_running: running,
                media: crate::tui::media_route::Read::off_without_host(),
                audio: crate::tui::host_audio::Read::off_without_host(),
                mic: crate::tui::host_mic::Read::off_without_host(),
                p2p: crate::tui::host_p2p::Read::off_without_host(),
                access: confirmed,
            };
            update(state, read)
        }

        /// The Host tab beside a background host that reports `occupancy`, where `running`
        /// is what that host is taken to do about the setting. The setting is saved as on.
        fn beside_host(occupancy: &str, running: Option<Answer>) -> State {
            let mut state = read(Some(true));
            state.host = host(occupancy);
            state.lan_running = running;
            state
        }

        #[test]
        fn the_lan_key_runs_the_command_for_the_other_setting_and_reads_the_host_again() {
            for (saved, word, label) in [
                (Some(true), "off", "host lan off"),
                (Some(false), "on", "host lan on"),
                // Saving it again is what repairs a setting that cannot be read.
                (None, "on", "host lan on"),
            ] {
                let mut state = read(saved);
                assert_eq!(key(&mut state, KeyCode::Char('L')), [lan(word)]);
                assert_eq!(state.running.as_ref().unwrap().label, label);
                assert!(
                    key(&mut state, KeyCode::Char('L')).is_empty(),
                    "one at a time"
                );
                let saved_line = "LAN hosting is on for this and later host starts.";
                let reloads = update(&mut state, done(&[saved_line], None, false));
                assert!(reloads.iter().any(|e| matches!(e, Effect::LoadHost { .. })));
                assert_eq!(notice(&state), saved_line);
            }
            assert_eq!(command(&mut read(Some(true)), "host lan off"), [lan("off")]);
            // A second press before the host was read again turns around what was just saved.
            let mut state = read(Some(false));
            key(&mut state, KeyCode::Char('L'));
            update(&mut state, done(&[], None, false));
            assert_eq!(key(&mut state, KeyCode::Char('L')), [lan("off")]);
            // After a save that failed the key goes by the setting as it was last known,
            // until the read that follows says what is saved.
            update(&mut state, done(&[], Some("synthetic failure"), false));
            assert_eq!(key(&mut state, KeyCode::Char('L')), [lan("off")]);
            // Before the first read nothing is known: "on" could be what is already saved.
            let mut unread = start();
            unread.tab = Tab::Host;
            assert!(key(&mut unread, KeyCode::Char('L')).is_empty());
            assert!(notice(&unread).contains("Still checking the host"));
            assert!(unread.running.is_none());
        }

        /// A way to turn LAN hosting off: what the person does, and the command it runs
        /// under its label.
        type TurnOff = (
            fn(&mut State) -> Vec<Effect>,
            &'static [&'static str],
            &'static str,
        );

        /// The ways the interface turns LAN hosting off beside a background host on every
        /// system. A background start with `--no-lan` saves the setting before it starts,
        /// and so turns LAN hosting off in the host that already runs just as
        /// `rdx host lan off` does.
        const TURN_OFFS: [TurnOff; 4] = [
            (
                |state| key(state, KeyCode::Char('L')),
                &["host", "lan", "off"],
                "host lan off",
            ),
            (
                |state| command(state, "host lan off"),
                &["host", "lan", "off"],
                "host lan off",
            ),
            (
                |state| command(state, "host detach --no-lan"),
                &["host", "--detach", "--no-lan"],
                "host detach",
            ),
            (
                |state| command(state, "host daemon --no-lan"),
                &["host", "--daemon", "--no-lan"],
                "host daemon",
            ),
        ];

        /// Every way on this system. On macOS `/host up --no-lan` beside a background host
        /// runs the switch itself, as `rdx host up --no-lan` saves there and then gives a
        /// code. On Windows and Linux that start is turned away beside any host, and saves
        /// nothing.
        fn turn_offs() -> Vec<TurnOff> {
            let mut ways = TURN_OFFS.to_vec();
            if cfg!(target_os = "macos") {
                ways.push((
                    |state| command(state, "host up --no-lan"),
                    &["host", "lan", "off"],
                    "host lan off",
                ));
            }
            ways
        }

        /// A host that follows the setting ends a session that joined over this network as
        /// soon as LAN hosting is off. Nothing is saved before the person has said yes,
        /// whichever command would save it.
        #[test]
        fn turning_lan_hosting_off_under_a_viewer_asks_first_and_cancel_is_the_choice() {
            // A host in which LAN hosting failed may still have a session that joined over it.
            let listening = [LanState::On, LanState::Pending];
            let viewers = ["in_use", "admitting"].into_iter();
            let hosts = viewers.flat_map(|occupancy| listening.map(|word| (occupancy, word)));
            for (occupancy, word) in hosts {
                for (ask, words, label) in turn_offs() {
                    let at = format!("{occupancy} {word:?} {label}");
                    let mut state = beside_host(occupancy, Some(Answer::Follows(word)));
                    assert!(ask(&mut state).is_empty(), "{at}");
                    assert_eq!(card(&state).title, "Turn LAN hosting off?");
                    assert_eq!(card(&state).lines, [CONNECTED]);
                    read_the_card(&mut state);
                    assert!(key(&mut state, KeyCode::Enter).is_empty(), "{at}");
                    assert!(state.overlay.is_none() && state.running.is_none());
                    ask(&mut state);
                    // A key that came with the one that asked is no answer.
                    assert!(key(&mut state, KeyCode::Char('y')).is_empty(), "{at}");
                    assert_eq!(card(&state).selected, ConfirmCard::CANCEL, "{at}");
                    read_the_card(&mut state);
                    assert_eq!(key(&mut state, KeyCode::Char('y')), [argv(words)], "{at}");
                    assert_eq!(state.running.as_ref().unwrap().label, label);
                }
            }
            // A host that was not read may follow the setting and have a viewer.
            let mut unread = read(Some(true));
            unread.host = HostStatus::Unreachable("timed out".into());
            assert!(command(&mut unread, "host lan off").is_empty());
            let body = card(&unread).lines.join(" ");
            assert!(body.starts_with("The host was not read, so a viewer may be"));
            assert!(body.ends_with("its session ends now. Saved pairings are kept."));
        }

        /// `/host up --no-lan` beside a background host saves the setting and then owes a
        /// pairing code, as `rdx host up --no-lan` gives one there. Under a viewer it asks
        /// first, and what the person confirmed is that LAN hosting goes off, not a code:
        /// a host that still listens when it is read again is asked for none.
        #[cfg(target_os = "macos")]
        #[test]
        fn a_start_that_asked_before_it_turned_lan_hosting_off_owes_no_code() {
            let listens = Answer::Follows(LanState::On);
            let asks_code = |effects: &[Effect]| {
                let is_request = |effect: &Effect| matches!(effect, Effect::RequestHostCode { .. });
                effects.iter().any(is_request)
            };
            let mut state = beside_host("in_use", Some(listens));
            assert!(command(&mut state, "host up --no-lan").is_empty());
            read_the_card(&mut state);
            assert_eq!(key(&mut state, KeyCode::Char('y')), [lan("off")]);
            update(&mut state, done(&[], None, false));
            let effects = land(&mut state, listens);
            assert!(!asks_code(&effects), "{effects:?}");

            // Without a viewer nothing is asked, and the start gives its code as before.
            let mut state = beside_host("vacant", Some(listens));
            assert_eq!(command(&mut state, "host up --no-lan"), [lan("off")]);
            update(&mut state, done(&[], None, false));
            let effects = land(&mut state, listens);
            assert!(asks_code(&effects), "{effects:?}");
        }

        /// The command succeeded once the setting is saved. Only an answer that says the
        /// running host took it is drawn as a success: one that confirms nothing, or says
        /// that the host keeps the setting it started with, is a warning. In the smallest
        /// window the notice covers the tab's own LAN hosting line, so its tone is the
        /// only other cue.
        #[test]
        fn an_answer_of_the_switch_that_the_host_did_not_confirm_is_a_warning() {
            use crate::host_lan::{
                LISTENING_CODE_HINT, NOT_CONFIRMED_OFF, NOT_CONFIRMED_ON, RUNNING_HOST_KEEPS,
            };
            use crate::tui::commands::lan_hosting_line;
            const ON: &str = "LAN hosting is on for this and later host starts.";
            const OFF: &str = "LAN hosting is off for this and later host starts. Viewers can join over Tailscale only.";
            const STOPPED: &str = "The running host stopped listening on this network and ends any session joined over it.";
            for (printed, tone) in [
                (vec![ON], Tone::Good),
                (vec![ON, LISTENING_CODE_HINT], Tone::Good),
                (vec![OFF, STOPPED], Tone::Good),
                (vec![ON, NOT_CONFIRMED_ON], Tone::Warn),
                (vec![OFF, NOT_CONFIRMED_OFF], Tone::Warn),
                (vec![OFF, RUNNING_HOST_KEEPS], Tone::Warn),
            ] {
                let mut state = read(Some(true));
                key(&mut state, KeyCode::Char('L'));
                let printed: Vec<String> = printed.iter().map(ToString::to_string).collect();
                let answer = CommandOutcome {
                    lines: lan_hosting_line(&printed),
                    error: None,
                    was_redacted: false,
                };
                update(&mut state, Msg::CommandDone(answer));
                assert_eq!(state.notice.as_ref().unwrap().tone, tone, "{printed:?}");
            }
        }

        /// The switch gives no pairing code, and a host gives its codes to who keeps it
        /// alive. Once the running host began to listen, the answer ends with the way to a
        /// code that works for that host: `c` where it is not turned away, which is beside
        /// the host this interface started and a background host; the host's terminal
        /// beside one that runs in a terminal; nothing while who keeps it alive is not
        /// known. The command printed its own hint by what the host told it, and for the
        /// host this interface started that is a terminal: the interface goes by its own
        /// read.
        #[test]
        fn the_answer_of_a_switch_on_ends_with_the_way_to_a_code_that_works_for_the_host() {
            use crate::host_lan::{LISTENING_CODE_HINT, LISTENING_OWNER_HINT, NOT_CONFIRMED_ON};
            use crate::tui::commands::lan_hosting_line;
            const ON: &str = "LAN hosting is on for this and later host starts.";
            const LISTENS: &str = "The running host is listening on this network now.";
            const PRESS_C: &str = "Press c on the Host tab to show a pairing code.";
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            const ITS_TERMINAL: &str =
                "Press Enter in its terminal for a pairing code (c in rdx tui).";
            #[cfg(target_os = "windows")]
            const ITS_TERMINAL: &str = "Its terminal shows the pairing code (c in rdx tui).";
            #[cfg(not(all(target_os = "windows", not(feature = "windows-host-catalog"))))]
            const BACKGROUND: &str = PRESS_C;
            // A Windows build without a host catalog has no `c` to ask a background host with.
            #[cfg(all(target_os = "windows", not(feature = "windows-host-catalog")))]
            const BACKGROUND: &str = "For a pairing code, stop it (x), then press h.";
            // The switch ends with `answer` beside a host that `mode` keeps alive.
            let answered = |mode: HostMode, answer: Msg| {
                let mut state = read(Some(false));
                let snapshot = rdx_control::HostSnapshot::default();
                let info = HostInfo::with_mode(INSTANCE, &snapshot, mode);
                state.host = HostStatus::Hosting(Box::new(info));
                assert_eq!(command(&mut state, "host lan on"), [lan("on")]);
                update(&mut state, answer);
                state
            };
            let printed = |host_line: &str| {
                let lines = lan_hosting_line(&[ON.to_owned(), host_line.to_owned()]);
                let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
                done(&lines, None, false)
            };
            for (mode, hint) in [
                (HostMode::Native, Some(BACKGROUND)),
                (HostMode::Interface, Some(PRESS_C)),
                (HostMode::Terminal, Some(ITS_TERMINAL)),
                (HostMode::Unknown, None),
                (HostMode::Stopping, None),
            ] {
                let expected = match hint {
                    Some(hint) => format!("{ON} {LISTENS} {hint}"),
                    None => format!("{ON} {LISTENS}"),
                };
                for host_line in [LISTENING_CODE_HINT, LISTENING_OWNER_HINT] {
                    let state = answered(mode, printed(host_line));
                    assert_eq!(notice(&state), expected, "{mode:?}");
                    // The activity log keeps the answer after the notice has gone.
                    assert_eq!(state.log[0].lines, [expected.as_str()], "{mode:?}");
                }
            }
            // A host that did not confirm that it listens has no code to ask for yet.
            let unconfirmed = answered(HostMode::Native, printed(NOT_CONFIRMED_ON));
            assert!(!notice(&unconfirmed).contains("pairing code"));
            // A save that failed with the setting in place says what the host did as well.
            let failure = format!("Synthetic failure. Saved now: on. {LISTENS}");
            let failed = answered(HostMode::Native, done(&[], Some(&failure), false));
            let expected = format!("host lan on failed: {failure} {BACKGROUND}");
            assert_eq!(notice(&failed), expected);
        }

        /// A host of this build follows the setting also when its report cannot be read, so
        /// such a host is never taken for one that keeps its setting: the question is asked
        /// under its viewer, and says only that the session may end.
        #[test]
        fn a_host_that_could_not_be_checked_is_asked_about_before_lan_hosting_is_turned_off() {
            for (ask, words, label) in turn_offs() {
                let mut state = beside_host("in_use", Some(Answer::Unknown));
                assert!(ask(&mut state).is_empty(), "{label}");
                assert_eq!(card(&state).lines, [UNCHECKED]);
                read_the_card(&mut state);
                assert!(key(&mut state, KeyCode::Enter).is_empty(), "{label}");
                assert!(state.overlay.is_none() && state.running.is_none());
                ask(&mut state);
                read_the_card(&mut state);
                assert_eq!(key(&mut state, KeyCode::Char('y')), [argv(words)]);
            }
        }

        /// A host answers a moment before it has saved its report. A read from before it
        /// had the time to save one does not prove that it keeps its setting, so until
        /// then the question is asked under its viewer.
        #[test]
        fn a_host_that_only_just_answered_is_not_yet_taken_for_one_that_keeps_its_setting() {
            let mut state = read(Some(true));
            land(&mut state, Answer::Keeps);
            assert!(key(&mut state, KeyCode::Char('L')).is_empty());
            assert_eq!(card(&state).lines, [UNCHECKED]);
            read_the_card(&mut state);
            key(&mut state, KeyCode::Esc);
            let later = state.now + REPORT_WAIT;
            update(&mut state, Msg::Tick(later));
            land(&mut state, Answer::Keeps);
            assert_eq!(key(&mut state, KeyCode::Char('L')), [lan("off")]);
        }

        /// The question is asked only where a session can end. A host that keeps the setting
        /// it started with ends none, one that already keeps LAN hosting off has none that
        /// joined over it, and turning LAN hosting on ends nothing.
        #[test]
        fn lan_hosting_is_switched_without_a_question_where_no_session_can_end() {
            for (occupancy, running) in [
                ("vacant", Answer::Follows(LanState::On)),
                ("vacant", Answer::Unknown),
                ("in_use", Answer::Keeps),
                ("in_use", Answer::Follows(LanState::Off)),
            ] {
                for (ask, words, label) in turn_offs() {
                    let mut state = beside_host(occupancy, Some(running));
                    assert_eq!(ask(&mut state), [argv(words)], "{label} {running:?}");
                }
            }
            let mut state = beside_host("in_use", Some(Answer::Follows(LanState::Off)));
            state.lan_hosting = Some(false);
            assert_eq!(key(&mut state, KeyCode::Char('L')), [lan("on")]);
        }

        /// The setting is the installed RDX's, and the host that runs there follows it at
        /// once. An interface that `RDX_STATE_DIR` isolates answers as the command would,
        /// before it asks a question it could not act on.
        #[test]
        fn an_isolated_interface_does_not_switch_lan_hosting() {
            let asks: [fn(&mut State) -> Vec<Effect>; 3] = [
                |state| key(state, KeyCode::Char('L')),
                |state| command(state, "host lan off"),
                |state| command(state, "host lan on"),
            ];
            for ask in asks {
                let mut state = beside_host("in_use", Some(Answer::Follows(LanState::On)));
                state.host_access = Some(host_access::Reading::Isolated);
                assert!(ask(&mut state).is_empty());
                assert!(state.overlay.is_none() && state.running.is_none());
                assert_eq!(notice(&state), crate::host_lan::ISOLATED);
            }
        }
    }

    /// `/host lan` shows where LAN hosting stands, which is the Host tab.
    #[test]
    fn host_lan_alone_shows_the_host_tab() {
        let mut state = start();
        assert!(command(&mut state, "host lan").is_empty());
        assert_eq!(state.tab, Tab::Host);
        assert!(state.overlay.is_none() && state.running.is_none());
    }

    #[cfg(not(all(target_os = "windows", feature = "windows-host-catalog")))]
    #[test]
    fn the_firewall_key_exists_only_where_the_command_does() {
        let mut state = start();
        state.tab = Tab::Host;
        assert!(key(&mut state, KeyCode::Char('a')).is_empty());
        assert_eq!(state.overlay, None);
    }

    #[cfg(all(target_os = "windows", feature = "windows-host-catalog"))]
    #[test]
    fn the_firewall_key_asks_first_and_names_the_administrator_prompt() {
        let mut state = start();
        state.tab = Tab::Host;
        assert!(key(&mut state, KeyCode::Char('a')).is_empty());
        assert_eq!(card(&state).argv, ["host", "allow-firewall"]);
        assert!(card(&state).lines.join(" ").contains("administrator"));
        // Pasted text with the key and a `y` in it must not add the rules unread.
        assert!(key(&mut state, KeyCode::Char('y')).is_empty());
        assert_eq!(card(&state).selected, ConfirmCard::CANCEL);
        read_the_card(&mut state);
        let adds = argv(&["host", "allow-firewall"]);
        assert_eq!(key(&mut state, KeyCode::Char('y')), [adds]);
    }

    #[test]
    fn the_host_is_read_again_on_a_schedule_and_a_stale_answer_is_dropped() {
        let mut state = start();
        let info = |mode| {
            HostStatus::Hosting(Box::new(HostInfo::new(
                "a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1",
                &rdx_control::HostSnapshot::default(),
                Some(match mode {
                    HostMode::Native => rdx_control::HostLifetime::Native {},
                    _ => rdx_control::HostLifetime::Stopping {},
                }),
            )))
        };
        let seq = state.host_load.begin();
        update(
            &mut state,
            Msg::Host {
                seq: seq + 7,
                status: info(HostMode::Native),
                lan_hosting: None,
                lan_running: crate::host_lan::Answer::Keeps,
                media: crate::tui::media_route::Read::off_without_host(),
                audio: crate::tui::host_audio::Read::off_without_host(),
                mic: crate::tui::host_mic::Read::off_without_host(),
                p2p: crate::tui::host_p2p::Read::off_without_host(),
                access: crate::tui::host_access::Reading::Isolated,
            },
        );
        assert_eq!(state.host, HostStatus::Checking);
        update(
            &mut state,
            Msg::Host {
                seq,
                status: info(HostMode::Native),
                lan_hosting: None,
                lan_running: crate::host_lan::Answer::Keeps,
                media: crate::tui::media_route::Read::off_without_host(),
                audio: crate::tui::host_audio::Read::off_without_host(),
                mic: crate::tui::host_mic::Read::off_without_host(),
                p2p: crate::tui::host_p2p::Read::off_without_host(),
                access: crate::tui::host_access::Reading::Isolated,
            },
        );
        assert_eq!(state.host, info(HostMode::Native));
        let polled = |state: &mut State, after| update(state, Msg::Tick(state.now + after));
        assert!(polled(&mut state, HOST_POLL_INTERVAL / 2).is_empty());
        let effects = polled(&mut state, HOST_POLL_INTERVAL);
        assert!(matches!(effects.as_slice(), [Effect::LoadHost { .. }]));
        assert!(
            polled(&mut state, HOST_POLL_INTERVAL * 2).is_empty(),
            "one read at a time"
        );
    }

    #[test]
    fn a_result_notice_expires_but_the_log_keeps_it() {
        let mut state = start();
        begin(&mut state, "version");
        update(&mut state, done(&["rdx 0.0.0"], None, false));
        let now = state.now;
        update(&mut state, Msg::Tick(now + NOTICE_TTL / 2));
        assert!(state.notice.is_some());
        update(&mut state, Msg::Tick(now + NOTICE_TTL));
        assert!(state.notice.is_none());
        assert_eq!(state.log.len(), 1);
    }

    #[test]
    fn the_mouse_does_nothing_under_a_card_or_the_palette() {
        let events = [
            MouseEventKind::ScrollDown,
            MouseEventKind::Down(ratatui::crossterm::event::MouseButton::Left),
        ];
        for open in ["host down", ""] {
            let mut state = start();
            key(&mut state, KeyCode::Char('/'));
            type_text(&mut state, open);
            if !open.is_empty() {
                key(&mut state, KeyCode::Enter);
            }
            let before = (
                format!("{:?}", state.overlay),
                state.tab,
                state.devices.selected,
            );
            for kind in events {
                let mouse = MouseEvent {
                    kind,
                    column: 5,
                    row: 1,
                    modifiers: KeyModifiers::NONE,
                };
                assert!(update(&mut state, Msg::Mouse(mouse)).is_empty());
            }
            assert_eq!(
                (
                    format!("{:?}", state.overlay),
                    state.tab,
                    state.devices.selected
                ),
                before,
                "{open:?}"
            );
            assert!(state.overlay.is_some());
        }
    }
}
