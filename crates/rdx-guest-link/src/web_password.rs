//! The host's check of Web Connect's connection password (`docs/web-connect.md`, "The
//! connection password"), between the grant and the handshake: the page's first OPAQUE message,
//! the host's answer, and the page's last, whose session key becomes the handshake's pre-shared
//! key. Each exchange is counted as a try before it is answered, since the answer lets the page
//! test its guess.

use std::{sync::Arc, time::SystemTime};

use rdx_guest::{HostPasswordLogin, WebPasswordError, WebPasswordFile, NO_PASSWORD};
use zeroize::Zeroizing;

use crate::{
    dial::{recv_seat, send_bin, Read, SeatTexts, Write},
    web_host::WebRefusal,
};

/// Sent in reply to a non-empty OPAQUE password request when this computer no longer has a
/// connection password set, so a browser tab opened before the password was cleared can drop
/// its stale password flag and reconnect cleanly without waiting for re-registration.
pub const PASSWORD_NOT_NEEDED_FRAME: &[u8] = &[3];

/// Whether this computer has a connection password, as its saved file says now.
pub enum WebPasswordState {
    None,
    Set(Box<WebPasswordFile>),
    /// The file cannot be read: no web session is admitted.
    Unreadable,
}

/// Whether a try may be answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebTry {
    /// It may, and it was counted.
    Counted,
    /// The password takes no tries for now.
    Paused,
    /// The count could not be read or saved: the try is not answered.
    Uncounted,
}

/// The host's password and its count of wrong tries. Every call is a small file's read or save,
/// made on the standby's thread as a grant arrives.
pub trait WebPasswords: Send + Sync {
    fn current(&self) -> WebPasswordState;
    fn begin(&self, now: SystemTime) -> WebTry;
    /// The page's last message was wrong.
    fn failed(&self, now: SystemTime);
    /// The right password.
    fn succeeded(&self);
}

/// A computer without a connection password.
pub struct NoPassword;

impl WebPasswords for NoPassword {
    fn current(&self) -> WebPasswordState {
        WebPasswordState::None
    }
    fn begin(&self, _: SystemTime) -> WebTry {
        WebTry::Counted
    }
    fn failed(&self, _: SystemTime) {}
    fn succeeded(&self) {}
}

pub fn no_password() -> Arc<dyn WebPasswords> {
    Arc::new(NoPassword)
}

/// Runs the password's exchange where the computer has one, and gives the handshake's
/// pre-shared key: [`NO_PASSWORD`] where it has none. `request` is the page's first message,
/// which came inside message 1 of the handshake, so only a page that holds the grant's
/// browser key gets this far: a party holding only the grant (the relay) makes no try. The
/// saved files are read and written off the session's thread.
pub(crate) async fn check(
    passwords: &Arc<dyn WebPasswords>,
    grant: &[u8],
    request: &[u8],
    write: &mut Write,
    read: &mut Read,
    texts: &mut SeatTexts,
) -> Result<Zeroizing<[u8; 32]>, WebRefusal> {
    let file = match blocking(passwords, |p| p.current()).await {
        Some(WebPasswordState::None) if request.is_empty() => {
            return Ok(Zeroizing::new(NO_PASSWORD))
        }
        // A page that still believes this computer has a password (opened before clear or before
        // re-registration propagated) is told no password is needed so it can reconnect cleanly.
        Some(WebPasswordState::None) => {
            let _ = send_bin(write, PASSWORD_NOT_NEEDED_FRAME.to_vec()).await;
            return Err(WebRefusal::Handshake);
        }
        Some(WebPasswordState::Set(file)) => file,
        Some(WebPasswordState::Unreadable) | None => return Err(WebRefusal::PasswordUnreadable),
    };
    // A page that does not know of the password yet is told to ask for it, and spends no try.
    if request.is_empty() {
        return Err(WebRefusal::PasswordNeeded);
    }
    // Anything that is no first message spends no try either.
    let (login, answer) =
        HostPasswordLogin::start(&file, request, grant).map_err(|_| WebRefusal::Handshake)?;
    drop(file);
    match blocking(passwords, |p| p.begin(SystemTime::now())).await {
        Some(WebTry::Counted) => {}
        Some(WebTry::Paused) => return Err(WebRefusal::PasswordPaused),
        Some(WebTry::Uncounted) | None => return Err(WebRefusal::PasswordUnreadable),
    }
    send_bin(write, answer)
        .await
        .map_err(|()| WebRefusal::Handshake)?;
    let last = recv_seat(read, texts)
        .await
        .map_err(|()| WebRefusal::Password)?;
    match login.finish(&last) {
        Ok(psk) => {
            blocking(passwords, |p| p.succeeded()).await;
            Ok(psk)
        }
        Err(WebPasswordError::Wrong | WebPasswordError::Message) => {
            blocking(passwords, |p| p.failed(SystemTime::now())).await;
            Err(WebRefusal::Password)
        }
        Err(_) => Err(WebRefusal::Handshake),
    }
}

/// One call of the saved password's files on the blocking pool, since each is a read or an
/// fsynced save. None where it could not run, which reads as the narrower answer.
async fn blocking<T: Send + 'static>(
    passwords: &Arc<dyn WebPasswords>,
    call: impl FnOnce(&dyn WebPasswords) -> T + Send + 'static,
) -> Option<T> {
    let passwords = Arc::clone(passwords);
    tokio::task::spawn_blocking(move || call(passwords.as_ref()))
        .await
        .ok()
}
