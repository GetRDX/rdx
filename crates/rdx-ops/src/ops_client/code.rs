//! In-process pairing code issuance replacing `Request::PairingCode` / `Request::CodeShown`
//! stdin/stdout round-trips with an in-process channel.

use rdx_control::app_bridge::Answer;
#[cfg(any(
    target_os = "macos",
    target_os = "linux",
    all(target_os = "windows", feature = "windows-host-catalog")
))]
use rdx_control::app_bridge::{PairingCode, CODE_SHOWN_WAIT_SECS};
#[cfg(any(
    target_os = "macos",
    target_os = "linux",
    all(target_os = "windows", feature = "windows-host-catalog")
))]
use rdx_control::invitation::qr::TailscaleRoute;
use rdx_words::app_bridge as words;
#[cfg(any(
    target_os = "macos",
    target_os = "linux",
    all(target_os = "windows", feature = "windows-host-catalog")
))]
use std::io;
use std::sync::mpsc;
#[cfg(any(
    target_os = "macos",
    target_os = "linux",
    all(target_os = "windows", feature = "windows-host-catalog")
))]
use std::time::Duration;

/// A pairing code offered by the running background host.
///
/// The host only counts the code as delivered once [`CodeOffer::shown`] is called after the code
/// is rendered on screen. Dropping [`CodeOffer`] without calling [`CodeOffer::shown`] immediately
/// signals the host to withdraw the code.
pub struct CodeOffer {
    /// [`Answer::PairingCode`] when a code was issued, or [`Answer::Refused`] explaining why not.
    pub answer: Answer,
    shown_tx: Option<mpsc::SyncSender<bool>>,
    delivered_rx: Option<mpsc::Receiver<bool>>,
}

impl CodeOffer {
    fn refused(sentence: &str) -> Self {
        Self {
            answer: Answer::Refused {
                sentence: sentence.to_owned(),
            },
            shown_tx: None,
            delivered_rx: None,
        }
    }

    /// Tells the host that the UI rendered the code on screen, returning whether the host counted
    /// the code as delivered. If `false`, the code is no longer valid and must be removed from the
    /// screen.
    pub fn shown(mut self) -> bool {
        let Some(tx) = self.shown_tx.take() else {
            return false;
        };
        if tx.send(true).is_err() {
            return false;
        }
        self.delivered_rx
            .take()
            .and_then(|rx| rx.recv().ok())
            .unwrap_or(false)
    }
}

impl Drop for CodeOffer {
    fn drop(&mut self) {
        if let Some(tx) = self.shown_tx.take() {
            let _ = tx.send(false);
        }
    }
}

/// Asks this computer's background host for a fresh pairing code in-process.
#[cfg(not(any(
    target_os = "macos",
    target_os = "linux",
    all(target_os = "windows", feature = "windows-host-catalog")
)))]
pub fn issue() -> CodeOffer {
    CodeOffer::refused(words::NOT_ON_THIS_PLATFORM)
}

#[cfg(any(
    target_os = "macos",
    target_os = "linux",
    all(target_os = "windows", feature = "windows-host-catalog")
))]
pub fn issue() -> CodeOffer {
    use crate::own_host::{self, Start};

    if crate::discovery::state_dir_override().is_some() {
        return CodeOffer::refused(own_host::ISOLATED);
    }
    let Some((instance, detail)) = own_host::running() else {
        return CodeOffer::refused(words::NOT_HOSTING);
    };
    match detail.start {
        Start::Background => {}
        Start::Foreground => return CodeOffer::refused(words::TERMINAL_HOST),
        Start::Stopping => return CodeOffer::refused(words::STOPPING),
        Start::Unknown => return CodeOffer::refused(words::CODE_FAILED),
    }
    if lacks_host_rights(detail.elevation, this_process_elevated()) {
        return CodeOffer::refused(words::CODE_NEEDS_ADMIN);
    }
    let route = reported_route(&instance);

    let (answer_tx, answer_rx) = mpsc::sync_channel::<Answer>(1);
    let (shown_tx, shown_rx) = mpsc::sync_channel::<bool>(1);
    let (delivered_tx, delivered_rx) = mpsc::sync_channel::<bool>(1);

    let spawn = std::thread::Builder::new()
        .name("rdx-ops-code".into())
        .spawn(move || {
            let mut answered = false;
            let delivery = deliver(&instance, |invitation| {
                let code = std::str::from_utf8(&invitation.code)
                    .ok()
                    .filter(|code| code.len() == 8 && code.is_ascii())
                    .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidData))?;
                let shown = PairingCode {
                    code: format!("{}-{}", &code[..4], &code[4..]),
                    expires_in_secs: u64::from(invitation.expires_after_seconds),
                    invitation: crate::host_qr::invitation_qr(invitation, route)
                        .ok()
                        .map(|qr| qr.text().to_string()),
                    lines: Vec::new(),
                };
                answer_tx
                    .send(Answer::PairingCode(shown))
                    .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))?;
                answered = true;
                let was_shown = matches!(
                    shown_rx.recv_timeout(Duration::from_secs(CODE_SHOWN_WAIT_SECS)),
                    Ok(true)
                );
                Ok(was_shown)
            });
            match delivery {
                Ok(Delivered::Yes) => {
                    let _ = delivered_tx.send(true);
                }
                Ok(Delivered::NotShown) => {
                    let _ = delivered_tx.send(false);
                }
                Ok(Delivered::Unchanged) => {
                    if !answered {
                        let _ = answer_tx.send(Answer::Refused {
                            sentence: words::CODE_UNCHANGED.to_owned(),
                        });
                    }
                    let _ = delivered_tx.send(false);
                }
                Err(_) => {
                    if !answered {
                        let _ = answer_tx.send(Answer::Refused {
                            sentence: words::CODE_FAILED.to_owned(),
                        });
                    }
                    let _ = delivered_tx.send(false);
                }
            }
        });

    if spawn.is_err() {
        return CodeOffer::refused(words::CODE_FAILED);
    }

    match answer_rx.recv() {
        Ok(answer @ Answer::PairingCode(_)) => CodeOffer {
            answer,
            shown_tx: Some(shown_tx),
            delivered_rx: Some(delivered_rx),
        },
        Ok(other) => CodeOffer {
            answer: other,
            shown_tx: None,
            delivered_rx: None,
        },
        Err(_) => CodeOffer::refused(words::CODE_FAILED),
    }
}

#[cfg(any(
    target_os = "macos",
    target_os = "linux",
    all(target_os = "windows", feature = "windows-host-catalog")
))]
fn lacks_host_rights(host: Option<crate::own_host::Elevation>, this: Option<bool>) -> bool {
    host == Some(crate::own_host::Elevation::Elevated) && this == Some(false)
}

#[cfg(all(target_os = "windows", feature = "windows-host-catalog"))]
fn this_process_elevated() -> Option<bool> {
    rdx_control::current_process_elevated().ok()
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn this_process_elevated() -> Option<bool> {
    None
}

#[cfg(any(
    target_os = "macos",
    target_os = "linux",
    all(target_os = "windows", feature = "windows-host-catalog")
))]
enum Delivered {
    Yes,
    NotShown,
    Unchanged,
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn deliver(
    instance: &str,
    show: impl FnOnce(&rdx_control::invitation::Invitation) -> io::Result<bool>,
) -> io::Result<Delivered> {
    use crate::host_invitation::{self, Delivery};
    let pending = host_invitation::request(instance, None, rdx_control::invitation::Mode::Renew)?;
    Ok(match pending.deliver(show)? {
        Delivery::Delivered => Delivered::Yes,
        Delivery::NotShown => Delivered::NotShown,
        Delivery::Unchanged => Delivered::Unchanged,
    })
}

#[cfg(all(target_os = "windows", feature = "windows-host-catalog"))]
fn deliver(
    instance: &str,
    show: impl FnOnce(&rdx_control::invitation::Invitation) -> io::Result<bool>,
) -> io::Result<Delivered> {
    use crate::windows_host::{background_code, CodeDelivery};
    let instance = instance.parse().map_err(io::Error::other)?;
    Ok(match background_code(&instance, show)? {
        CodeDelivery::Delivered => Delivered::Yes,
        CodeDelivery::NotShown => Delivered::NotShown,
        CodeDelivery::Unchanged => Delivered::Unchanged,
    })
}

#[cfg(any(
    target_os = "macos",
    target_os = "linux",
    all(target_os = "windows", feature = "windows-host-catalog")
))]
const ROUTE_READ: Duration = Duration::from_secs(2);

/// The Tailscale route a code's QR names, read from the host answering with `instance`.
#[cfg(any(
    target_os = "macos",
    target_os = "linux",
    all(target_os = "windows", feature = "windows-host-catalog")
))]
fn reported_route(instance: &str) -> Option<TailscaleRoute> {
    let (reported, snapshot) = read_report()?;
    let endpoints = if reported == instance {
        crate::host_qr::listening_endpoints(&snapshot)
    } else {
        &[]
    };
    crate::host_qr::route(endpoints, || None)?;
    let this = crate::host_banner::this_device();
    crate::host_qr::route(endpoints, || this.as_ref())
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn read_report() -> Option<(String, rdx_control::HostSnapshot)> {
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
fn read_report() -> Option<(String, rdx_control::HostSnapshot)> {
    let mut client = rdx_control::WindowsHostClient::connect().ok()?;
    let observed = client.inspect(ROUTE_READ).ok()?;
    Some((observed.instance.to_string(), observed.snapshot))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dropping_offer_without_showing_signals_withdrawal() {
        let (shown_tx, shown_rx) = mpsc::sync_channel(1);
        let (_del_tx, del_rx) = mpsc::sync_channel(1);
        let offer = CodeOffer {
            answer: Answer::Refused {
                sentence: "test".to_owned(),
            },
            shown_tx: Some(shown_tx),
            delivered_rx: Some(del_rx),
        };
        drop(offer);
        assert_eq!(shown_rx.recv(), Ok(false));
    }

    #[test]
    fn calling_shown_acknowledges_and_returns_host_delivery_result() {
        let (shown_tx, shown_rx) = mpsc::sync_channel(1);
        let (del_tx, del_rx) = mpsc::sync_channel(1);
        let handle = std::thread::spawn(move || {
            assert_eq!(shown_rx.recv(), Ok(true));
            del_tx.send(true).unwrap();
        });
        let offer = CodeOffer {
            answer: Answer::Refused {
                sentence: "test".to_owned(),
            },
            shown_tx: Some(shown_tx),
            delivered_rx: Some(del_rx),
        };
        assert!(offer.shown());
        handle.join().unwrap();
    }
}
