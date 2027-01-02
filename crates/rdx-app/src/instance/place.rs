//! Where the channel's instance is found, by system: its lock and the endpoint launches are
//! handed over on, the owner it starts, and the CLI's bootstrap endpoint it answers on. Every
//! endpoint is this account's alone: a peer of another account is refused before it is
//! read. Each slot ([`Slot`]) has a lock and an endpoint of its own, kept by the same rules.

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(all(unix, feature = "media"))]
pub(super) use unix::is_held_elsewhere;
#[cfg(unix)]
pub(super) use unix::{set_deadline, Holding, Place, Stream};
#[cfg(all(windows, feature = "media"))]
pub(super) use windows::is_held_elsewhere;
#[cfg(windows)]
pub(super) use windows::{set_deadline, Holding, Place, Stream};

use rdx_control::client_owner::OwnerInstance;
use rdx_control::viewer;
use std::io::{self, Read, Write};
use std::time::Duration;

/// Which of the channel's two single-instance slots a place is. They never contend: each
/// has its own lock and endpoint, and a launch reaches only the holder of its own slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Slot {
    /// The native viewer's (the RDX app's) slot.
    Viewer,
    /// The GPUI interface's slot ([`super::interface`]).
    Interface,
}

/// How long a failed bootstrap's connection stays open before it is closed unanswered. The
/// CLI takes a connection before it reads from it, every few tens of milliseconds: one
/// closed before that is an error of the socket to it, where it should read a launch that
/// closed.
const FAIL_GRACE: Duration = Duration::from_secs(1);

/// Closes a CLI's bootstrap on `stream` unanswered, once the CLI has had time to take the
/// connection. The CLI never writes first, so the read waits out the grace or the CLI.
fn fail_on(stream: &mut Stream) {
    if set_deadline(stream, FAIL_GRACE).is_ok() {
        let _ = stream.read(&mut [0; 1]);
    }
}

/// Answers a CLI's bootstrap on `stream`: names `owner` with the CLI's nonce, and waits for
/// the CLI to confirm, which it does once it reached that owner.
fn answer_on(
    stream: &mut (impl Read + Write),
    bootstrap: &super::Bootstrap,
    owner: OwnerInstance,
) -> io::Result<()> {
    let nonce = bootstrap.nonce.as_str();
    let hello = viewer::Message::ViewerHello {
        nonce: nonce.to_owned(),
        owner,
    };
    viewer::write(stream, hello)?;
    match viewer::read(stream)? {
        viewer::Message::ViewerAttached { nonce: confirmed } if confirmed == nonce => Ok(()),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the CLI confirmed another launch",
        )),
    }
}
