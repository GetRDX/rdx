//! The Host tab's code-free QR code (`RDX://HOST/1/`), the counterpart of `rdx host --qr` for a
//! host that listens on Tailscale and on no LAN address, and so gives no pairing code: `c`
//! opens a card with the QR code of the key the host says it signs with and the Tailscale route
//! it reports. It holds no code and pairs nothing: a phone that scans it joins over Tailscale,
//! pinned to the key, and the host lets it in by its RDX grant alone. Nothing is acknowledged
//! to the host, which issues nothing.
#![cfg_attr(
    not(any(
        target_os = "macos",
        target_os = "linux",
        all(target_os = "windows", feature = "windows-host-catalog")
    )),
    allow(dead_code)
)]
use super::app::Effect;
use super::host_status::{HostMode, HostStatus};
use super::model::Tone;
use super::state::{Overlay, State};
use ratatui::crossterm::event::KeyCode;
use rdx_control::invitation::qr::HostQr;
use rdx_control::{HostSnapshot, HostTransport};
use rdx_session::{access::HostKey, SelfDevice};
use std::io;

/// Whether this build can read the running host, as `host_code` asks it for a code.
const CAN_READ: bool = cfg!(any(
    target_os = "macos",
    target_os = "linux",
    all(target_os = "windows", feature = "windows-host-catalog")
));

pub(super) const CHANGED: &str = "Another host answers now. Press c again.";
pub(super) const ON_LAN: &str =
    "This host is on this network now. Press c again for its pairing code.";
pub(super) const NO_ROUTE: &str =
    "This host reports no Tailscale address a QR code can name, so there is none to show.";
pub(super) const NO_RECORD: &str =
    "This host has not said which key it sends over Tailscale yet. Try again in a moment.";
pub(super) const UNREADABLE_RECORD: &str = "This host's record of the key it sends over Tailscale is there but cannot be read: it is damaged or is not this user's alone. There is no QR code to show.";
const NOT_SHOWN: &str = "The QR code was not shown. Press c on the Host tab for it.";

/// The card: the QR code and the route it names, as the person reads it.
pub struct Card {
    pub qr: HostQr,
    pub address: String,
    pub name: Option<String>,
}

/// A QR code cannot be compared without drawing it, so a card equals only itself.
impl PartialEq for Card {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
    }
}

impl Eq for Card {}

impl std::fmt::Debug for Card {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Card(..)")
    }
}

/// What the worker found: the card to open, or why there is none.
#[derive(Debug)]
pub enum Answer {
    Card(Box<Card>),
    Said(&'static str),
}

/// The host to read for a code-free QR code: one that runs, listens on Tailscale and on no
/// LAN address. None for any other, which `c` asks for a pairing code as before. A host this
/// interface starts or stops is not read until it hosts.
pub(super) fn target(state: &State) -> Option<String> {
    if !CAN_READ || (state.foreground.is_owned() && !state.foreground.is_hosting()) {
        return None;
    }
    let HostStatus::Hosting(info) = &state.host else {
        return None;
    };
    let is_settled = !matches!(info.mode, HostMode::Stopping | HostMode::Unknown);
    let is_tailscale_only =
        info.listener == "listening" && info.has_tailscale_endpoint && !info.has_lan_endpoint;
    (is_settled && is_tailscale_only).then(|| info.instance().to_owned())
}

/// Whether `c` would ask for the code-free QR code, for the Host tab's keys.
pub fn can_request(state: &State) -> bool {
    target(state).is_some()
}

/// `c` and `/host code` for a host on no LAN address: the worker reads the host and its record.
pub fn request(instance: String) -> Vec<Effect> {
    vec![Effect::ShowHostQr { instance }]
}

/// Opens the card the worker made, unless the person left or an overlay that must be answered
/// is open; says why there is none otherwise.
pub fn answered(state: &mut State, answer: Answer) {
    if state.is_shutting_down() || state.should_quit {
        return;
    }
    let card = match answer {
        Answer::Said(reason) => return state.notify(reason, Tone::Warn),
        Answer::Card(card) => card,
    };
    let can_open = matches!(
        state.overlay,
        None | Some(
            Overlay::Help
                | Overlay::Log(_)
                | Overlay::Palette(_)
                | Overlay::Picker(_)
                | Overlay::HostQr(_)
        )
    );
    if !can_open {
        return state.notify(NOT_SHOWN, Tone::Warn);
    }
    state.overlay = Some(Overlay::HostQr(card));
}

/// A key while the card is open: Esc and Enter close it, and every other key leaves it.
pub fn on_key(state: &mut State, card: Box<Card>, code: KeyCode) {
    if !matches!(code, KeyCode::Esc | KeyCode::Enter) {
        state.overlay = Some(Overlay::HostQr(card));
    }
}

/// The worker's job: reads the host's report, this computer's name on Tailscale and the
/// host's record of its key, and makes the card of the host that answers with `instance`.
#[cfg(any(
    target_os = "macos",
    target_os = "linux",
    all(target_os = "windows", feature = "windows-host-catalog")
))]
pub fn read(instance: &str) -> Answer {
    answer(
        instance,
        super::host_code::read_report(),
        crate::host_banner::this_device,
        crate::host_qr::installed_record,
    )
}

/// The card for the host that answers with `instance`, from what was read of it: its report,
/// the instance it answered with, and its record of its key, which must name the same host.
/// This computer's name is looked up only for a route.
fn answer(
    instance: &str,
    report: Option<(String, HostSnapshot)>,
    this: impl FnOnce() -> Option<SelfDevice>,
    record: impl FnOnce() -> io::Result<Option<HostKey>>,
) -> Answer {
    let Some((reported, snapshot)) = report else {
        return Answer::Said(super::host_code::UNREADABLE);
    };
    if reported != instance {
        return Answer::Said(CHANGED);
    }
    let endpoints = crate::host_qr::listening_endpoints(&snapshot);
    if endpoints
        .iter()
        .any(|endpoint| endpoint.transport == HostTransport::Lan)
    {
        return Answer::Said(ON_LAN);
    }
    if crate::host_qr::route(endpoints, || None).is_none() {
        return Answer::Said(NO_ROUTE);
    }
    let this = this();
    let Some(route) = crate::host_qr::route(endpoints, || this.as_ref()) else {
        return Answer::Said(NO_ROUTE);
    };
    let record = match record() {
        Ok(record) => record.filter(|record| record.instance.as_str() == instance),
        Err(_) => return Answer::Said(UNREADABLE_RECORD),
    };
    let Some(record) = record else {
        return Answer::Said(NO_RECORD);
    };
    let Some(key) = record.key else {
        return Answer::Said(crate::host_qr::NO_HOST_KEY.trim_start());
    };
    match HostQr::new(&key, route) {
        Ok(qr) => Answer::Card(Box::new(Card {
            qr,
            address: route.address().ip().to_string(),
            name: route.label().map(str::to_owned),
        })),
        Err(_) => Answer::Said(NO_ROUTE),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::app::{init, update, Msg};
    use crate::tui::host_status::HostInfo;
    use crate::tui::state::Tab;
    use ratatui::crossterm::event::{KeyEvent, KeyModifiers};
    use ratatui::layout::Size;
    use rdx_control::{HostEndpoint, PairingAvailability};
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
    use std::time::Instant;

    const INSTANCE: &str = "a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1";

    fn tailnet() -> SocketAddr {
        SocketAddr::new(
            Ipv4Addr::new(100, 64, 0, 7).into(),
            rdx_control::PUBLIC_PORT,
        )
    }

    fn lan() -> SocketAddr {
        SocketAddr::new(Ipv4Addr::new(10, 0, 0, 10).into(), rdx_control::PUBLIC_PORT)
    }

    fn snapshot(listener: &str, endpoints: &[(HostTransport, SocketAddr)]) -> HostSnapshot {
        HostSnapshot {
            listener: listener.into(),
            pairing: PairingAvailability::Closed,
            endpoints: endpoints
                .iter()
                .map(|(transport, address)| HostEndpoint {
                    transport: *transport,
                    address: *address,
                })
                .collect(),
            ..HostSnapshot::default()
        }
    }

    fn hosting(state: &mut State, mode: HostMode, snapshot: &HostSnapshot) {
        let info = HostInfo::with_mode(INSTANCE, snapshot, mode);
        state.host = HostStatus::Hosting(Box::new(info));
    }

    fn start() -> State {
        let (mut state, _) = init(Instant::now(), Size::new(100, 40));
        state.tab = Tab::Host;
        state
    }

    fn key(state: &mut State, code: KeyCode) -> Vec<Effect> {
        let at = state.now;
        let key = KeyEvent::new(code, KeyModifiers::NONE);
        update(state, Msg::Key { key, at })
    }

    fn host_key() -> [u8; 44] {
        let mut key = [0x66; 44];
        key[..12].copy_from_slice(&[0x30, 0x2a, 0x30, 5, 6, 3, 0x2b, 0x65, 0x70, 3, 0x21, 0]);
        key[12] = 0x58;
        key
    }

    fn record(instance: &str, key: Option<[u8; 44]>) -> io::Result<Option<HostKey>> {
        Ok(Some(HostKey {
            instance: instance.parse().unwrap(),
            key,
        }))
    }

    fn studio() -> Option<SelfDevice> {
        Some(SelfDevice {
            name: "studio".into(),
            addresses: vec![tailnet().ip()],
        })
    }

    fn said(answer: Answer) -> &'static str {
        match answer {
            Answer::Said(reason) => reason,
            Answer::Card(_) => panic!("a card where none was owed"),
        }
    }

    fn card() -> Box<Card> {
        let route = rdx_control::invitation::qr::TailscaleRoute::new(tailnet(), None).unwrap();
        Box::new(Card {
            qr: HostQr::new(&host_key(), route).unwrap(),
            address: tailnet().ip().to_string(),
            name: None,
        })
    }

    /// `c`, on the Host tab and as `/host code`, asks for the code-free QR code of a host that
    /// listens on Tailscale and on no LAN address, and the keys offer it in place of a code.
    /// A host also on this network is asked for its pairing code as before, and one that does
    /// not listen, has no Tailscale address or is stopping gets the old refusal. A build with
    /// no host to read (Windows without the host catalog) has no worker for the card, so
    /// there `c` asks the worker for nothing and the keys offer neither a QR code nor a code.
    #[test]
    fn c_asks_for_the_code_free_qr_of_a_host_on_tailscale_alone() {
        const HAS_HOST_TO_READ: bool = cfg!(any(
            target_os = "macos",
            target_os = "linux",
            all(target_os = "windows", feature = "windows-host-catalog")
        ));
        let tailscale_only = snapshot("listening", &[(HostTransport::Tailscale, tailnet())]);
        let mut state = start();
        hosting(&mut state, HostMode::Native, &tailscale_only);
        let asked = Effect::ShowHostQr {
            instance: INSTANCE.into(),
        };
        let effects = key(&mut state, KeyCode::Char('c'));
        let hint = crate::tui::host_actions::host_actions(&state);
        let offers = |words: &str| hint.keys.iter().any(|action| action.hint == words);
        if HAS_HOST_TO_READ {
            assert_eq!(effects, vec![asked]);
            assert!(offers("QR"));
            assert!(!offers("code"));
        } else {
            assert!(effects.is_empty(), "{effects:?}");
            assert!(!offers("QR") && !offers("code"));
        }

        let both = snapshot(
            "listening",
            &[
                (HostTransport::Tailscale, tailnet()),
                (HostTransport::Lan, lan()),
            ],
        );
        hosting(&mut state, HostMode::Native, &both);
        assert!(target(&state).is_none());

        let not_yet = snapshot("starting", &[(HostTransport::Tailscale, tailnet())]);
        let tailscale_less = snapshot("listening", &[]);
        for (mode, snapshot) in [
            (HostMode::Native, &not_yet),
            (HostMode::Native, &tailscale_less),
            (HostMode::Stopping, &tailscale_only),
            (HostMode::Unknown, &tailscale_only),
        ] {
            hosting(&mut state, mode, snapshot);
            assert!(target(&state).is_none(), "{mode:?}");
            let refused = key(&mut state, KeyCode::Char('c'));
            assert!(!refused.contains(&Effect::ShowHostQr {
                instance: INSTANCE.into()
            }));
        }
    }

    /// The worker's card opens; Esc and Enter close it and other keys leave it. A word in
    /// place of a card is a notice, and a card the quit question would hide is not opened.
    #[test]
    fn the_card_opens_closes_on_esc_and_a_refusal_is_a_notice() {
        let mut state = start();
        update(&mut state, Msg::HostQr(Answer::Card(card())));
        assert!(matches!(state.overlay, Some(Overlay::HostQr(_))));
        key(&mut state, KeyCode::Char('x'));
        assert!(matches!(state.overlay, Some(Overlay::HostQr(_))));
        key(&mut state, KeyCode::Esc);
        assert!(state.overlay.is_none());

        update(&mut state, Msg::HostQr(Answer::Card(card())));
        key(&mut state, KeyCode::Enter);
        assert!(state.overlay.is_none());

        update(&mut state, Msg::HostQr(Answer::Said(NO_RECORD)));
        assert!(state.overlay.is_none());
        assert_eq!(state.notice.as_ref().unwrap().text, NO_RECORD);

        state.overlay = Some(Overlay::Code);
        update(&mut state, Msg::HostQr(Answer::Card(card())));
        assert_eq!(state.overlay, Some(Overlay::Code));
        assert_eq!(state.notice.as_ref().unwrap().text, NOT_SHOWN);
    }

    /// The card names the key of the host's own record and the route its own report gives,
    /// and nothing of another host. A host that says it signs with no key is said to; a host
    /// back on this network has a pairing code; no record yet, no route or no answer is said.
    #[test]
    fn the_card_is_made_only_from_the_answering_hosts_own_report_and_record() {
        let tailscale_only = snapshot("listening", &[(HostTransport::Tailscale, tailnet())]);
        let report = || Some((INSTANCE.to_owned(), tailscale_only.clone()));
        let ours = || record(INSTANCE, Some(host_key()));
        let Answer::Card(card) = answer(INSTANCE, report(), studio, ours) else {
            panic!("no card for a host that says its key");
        };
        assert_eq!(card.address, tailnet().ip().to_string());
        assert_eq!(card.name.as_deref(), Some("studio"));
        let route = rdx_control::invitation::qr::TailscaleRoute::new(tailnet(), Some("studio"));
        let expected = HostQr::new(&host_key(), route.unwrap()).unwrap();
        let (mut drawn, mut wanted) = (Vec::new(), Vec::new());
        card.qr.write(&mut drawn).unwrap();
        expected.write(&mut wanted).unwrap();
        assert!(drawn == wanted);

        let other = "c".repeat(64);
        let theirs = || record(&other, Some(host_key()));
        assert_eq!(said(answer(INSTANCE, report(), studio, theirs)), NO_RECORD);
        assert_eq!(
            said(answer(INSTANCE, report(), studio, || Ok(None))),
            NO_RECORD
        );
        // A record that is there and cannot be read is said to be unreadable, not missing.
        let unreadable = || Err(io::Error::from(io::ErrorKind::InvalidData));
        assert_eq!(
            said(answer(INSTANCE, report(), studio, unreadable)),
            UNREADABLE_RECORD
        );
        let keyless = || record(INSTANCE, None);
        assert_eq!(
            said(answer(INSTANCE, report(), studio, keyless)),
            crate::host_qr::NO_HOST_KEY.trim_start()
        );
        let another = Some((other.clone(), tailscale_only.clone()));
        assert_eq!(said(answer(INSTANCE, another, studio, ours)), CHANGED);
        let unread = super::super::host_code::UNREADABLE;
        assert_eq!(said(answer(INSTANCE, None, studio, ours)), unread);

        let on_lan = snapshot(
            "listening",
            &[
                (HostTransport::Tailscale, tailnet()),
                (HostTransport::Lan, lan()),
            ],
        );
        let lan_report = Some((INSTANCE.to_owned(), on_lan));
        assert_eq!(said(answer(INSTANCE, lan_report, studio, ours)), ON_LAN);
        let tailnet_v6 = Ipv6Addr::new(0xfd7a, 0x115c, 0xa1e0, 0, 0, 0, 0, 7);
        let v6 = SocketAddr::new(tailnet_v6.into(), rdx_control::PUBLIC_PORT);
        for unrouted in [
            snapshot("listening", &[(HostTransport::Tailscale, v6)]),
            snapshot("starting", &[(HostTransport::Tailscale, tailnet())]),
        ] {
            let unrouted = Some((INSTANCE.to_owned(), unrouted));
            let unasked = || -> Option<SelfDevice> { panic!("a name looked up for no route") };
            assert_eq!(said(answer(INSTANCE, unrouted, unasked, ours)), NO_ROUTE);
        }
    }
}
