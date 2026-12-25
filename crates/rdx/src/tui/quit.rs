//! Quitting while a desktop is connected. The session is the interface's own, so leaving closes
//! it; the card asks first and offers to keep the desktop in a window of its own instead. A
//! signal or a lost terminal cannot ask, and always closes the session (`join::begin_shutdown`).
//!
//! Quitting while this interface hosts the computer asks too: the host stops with it, and with
//! the host any session a viewer has here. So does quitting with a guest link live, which
//! leaving turns off.
use super::app::Effect;
use super::foreground;
use super::host_code;
use super::join;
use super::model::Tone;
use super::pairing_watch;
use super::state::{
    GuestQuitCard, HostQuitCard, HostQuitChoice, Overlay, QuitCard, Session, State,
};
use ratatui::crossterm::event::{KeyCode, KeyEvent};

const NAMING_CANCELLED: &str = "Cancelled naming the pairing: the quit question came first.";

/// Ctrl+D, Ctrl+Q or `/quit`. While this interface hosts, its card asks first, whatever the
/// session is doing. Otherwise only a connected managed session gets a card: anything still
/// opening or closing is closed, and so is the session when the key is pressed again over the
/// card.
pub fn request(state: &mut State) -> Vec<Effect> {
    if state.foreground.is_owned() {
        return ask_about_host(state);
    }
    if state.guest.is_live() {
        return ask_about_guest(state);
    }
    let is_connected = matches!(state.session, Session::Connected { .. });
    let is_card_open = matches!(state.overlay, Some(Overlay::QuitSession(_)));
    if !is_connected || is_card_open {
        return join::begin_shutdown(state);
    }
    make_way(state);
    state.overlay = Some(Overlay::QuitSession(QuitCard {
        can_keep: join::can_keep(state),
        selected: QuitCard::CANCEL,
    }));
    Vec::new()
}

/// A quit key over the host card leaves it open: a second press must not stop a host that
/// another computer may be using. Stopping takes a deliberate choice on the card. While the
/// host is being handed to the background there is nothing to choose: a stop asked for then
/// would race the hand-over and could leave a host running after "Stop hosting and quit".
fn ask_about_host(state: &mut State) -> Vec<Effect> {
    if matches!(state.overlay, Some(Overlay::QuitHosting(_))) {
        return Vec::new();
    }
    if foreground::is_handing_over(state) {
        state.notify(foreground::MOVING_TO_BACKGROUND, Tone::Muted);
        return Vec::new();
    }
    make_way(state);
    state.overlay = Some(Overlay::QuitHosting(HostQuitCard {
        selected: HostQuitCard::CANCEL,
    }));
    Vec::new()
}

/// A quit key over the guest card leaves it open, as over the host card: turning a link off
/// that someone may be using takes a deliberate choice.
fn ask_about_guest(state: &mut State) -> Vec<Effect> {
    if matches!(state.overlay, Some(Overlay::QuitGuest(_))) {
        return Vec::new();
    }
    make_way(state);
    state.overlay = Some(Overlay::QuitGuest(GuestQuitCard {
        selected: GuestQuitCard::CANCEL,
    }));
    Vec::new()
}

/// A key while the guest card is open. Only Enter on the choice that quits leaves.
pub fn on_guest_key(state: &mut State, mut card: GuestQuitCard, key: KeyEvent) -> Vec<Effect> {
    match key.code {
        KeyCode::Enter if card.selected == GuestQuitCard::TURN_OFF => {
            return join::begin_shutdown(state)
        }
        KeyCode::Enter | KeyCode::Esc | KeyCode::Char('n') => {
            close_host_card(state);
            return Vec::new();
        }
        KeyCode::Up | KeyCode::Char('k') => card.selected = GuestQuitCard::TURN_OFF,
        KeyCode::Down | KeyCode::Char('j') => card.selected = GuestQuitCard::CANCEL,
        _ => {}
    }
    state.overlay = Some(Overlay::QuitGuest(card));
    Vec::new()
}

/// A key while the host card is open. Only Enter on a choice that quits leaves.
pub fn on_host_key(state: &mut State, mut card: HostQuitCard, key: KeyEvent) -> Vec<Effect> {
    match key.code {
        KeyCode::Enter => return choose_for_host(state, card),
        KeyCode::Esc | KeyCode::Char('n') => {
            close_host_card(state);
            return Vec::new();
        }
        KeyCode::Up | KeyCode::Char('k') => card.selected = card.selected.saturating_sub(1),
        KeyCode::Down | KeyCode::Char('j') => {
            card.selected = (card.selected + 1).min(HostQuitCard::CANCEL)
        }
        _ => {}
    }
    state.overlay = Some(Overlay::QuitHosting(card));
    Vec::new()
}

/// Keeping the host needs it to be running and no other command in the way; when it cannot
/// be asked for, the reason is said and the card stays for another choice.
fn choose_for_host(state: &mut State, card: HostQuitCard) -> Vec<Effect> {
    match card.choice() {
        HostQuitChoice::Stop => join::begin_shutdown(state),
        HostQuitChoice::Cancel => {
            close_host_card(state);
            Vec::new()
        }
        HostQuitChoice::Keep => match foreground::keep_and_quit(state) {
            Some(effects) => {
                close_host_card(state);
                effects
            }
            None => {
                state.overlay = Some(Overlay::QuitHosting(card));
                Vec::new()
            }
        },
    }
}

/// A quit card goes without a quit: cancelled, or the host or link ended by itself. It may have
/// taken the place of the prompt for a connection's pairing code, which nothing else opens
/// again, so a connection that still waits for its code gets the prompt back; what was typed
/// is kept with the session.
pub fn close_host_card(state: &mut State) {
    let is_code_awaited = matches!(state.session, Session::NeedCode { .. });
    state.overlay = is_code_awaited.then_some(Overlay::Code);
}

/// The card takes the screen, and Cancel, its default, returns to the interface, so a card it
/// takes over is never lost silently. A pairing code is closed with its notice. A question
/// that was open is cancelled, which is that card's own default, and named, because a quit key
/// must not answer it and must still lead out. A name being typed is dropped the same way:
/// nothing was saved, and the notice says so. Under a card that opened by itself after a
/// pairing the automatic name stays, which is what the notice says then.
fn make_way(state: &mut State) {
    host_code::hide_for_quit(state);
    if let Some(Overlay::Confirm(card)) = &state.overlay {
        let text = format!(
            "Cancelled \"{}\": the quit question came first.",
            card.label
        );
        state.notify(text, Tone::Warn);
    }
    pairing_watch::card_gives_way(state, NAMING_CANCELLED);
}

/// A key while the card is open. Digits answer nothing, as on every card: `1` switches tabs on
/// the main screen.
pub fn on_key(state: &mut State, mut card: QuitCard, key: KeyEvent) -> Vec<Effect> {
    match key.code {
        KeyCode::Esc | KeyCode::Char('n') => return Vec::new(),
        KeyCode::Enter => return choose(state, card),
        KeyCode::Up | KeyCode::Char('k') => card.selected = card.selected.saturating_sub(1),
        KeyCode::Down | KeyCode::Char('j') => {
            card.selected = (card.selected + 1).min(QuitCard::CANCEL)
        }
        _ => {}
    }
    state.overlay = Some(Overlay::QuitSession(card));
    Vec::new()
}

/// The session may have ended since the card opened; then there is nothing to choose about.
fn choose(state: &mut State, card: QuitCard) -> Vec<Effect> {
    if !matches!(state.session, Session::Connected { .. }) {
        return Vec::new();
    }
    match card.selected {
        QuitCard::CLOSE => join::begin_shutdown(state),
        QuitCard::KEEP if card.can_keep => join::close_to_reopen(state, true),
        QuitCard::KEEP => {
            state.overlay = Some(Overlay::QuitSession(card));
            Vec::new()
        }
        _ => Vec::new(),
    }
}
