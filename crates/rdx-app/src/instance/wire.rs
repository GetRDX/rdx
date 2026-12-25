//! What a launched process and the running instance say to each other: one request and one
//! reply, each a frame of a four-byte big-endian length and that many bytes of JSON. A
//! running app may be another build than the launched one, so both sides read strictly: a
//! request that cannot be read is answered by the rule for another build's launch, and a
//! reply that cannot be read fails the launch at once.
//!
//! The request names what the launch is for and the build it runs, never a nonce or a host.
//! A launch for a guest link carries that link, its secret included, and only that launch
//! does: it is the one request with a secret in it. A request is never logged (its `Debug`
//! leaves the link out), and the bytes of a frame and every copy of the link are wiped on both
//! sides once sent or read.

use super::place::{set_deadline, Stream};
use crate::args::MAX_GUEST_LINK;
use rdx_control::client_owner::OwnerInstance;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::io::{self, Read, Write};
use std::time::Duration;
use zeroize::{Zeroize, Zeroizing};

/// The version of these frames. A request of another version is one this build cannot read.
const SCHEMA_VERSION: u8 = 1;
/// The largest frame either side sends or reads: a guest launch's, with the longest link and
/// the longest build, every byte of each written as JSON's six-byte escape at worst, and room
/// for the rest. So a request this build sends never outgrows the wiped buffer it is written
/// into ([`send`]).
const MAX_FRAME: usize = 6 * (crate::args::MAX_GUEST_LINK + MAX_BUILD) + FRAME_REST;
/// What a guest launch's frame holds besides its link and build, with room to spare.
const FRAME_REST: usize = 256;
/// The longest build identity a request carries (`build::current`'s are far shorter).
const MAX_BUILD: usize = 128;

/// What a launch is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Kind {
    Home,
    Bootstrap,
    /// `rdx update` asks the app to quit: honoured only by an app of the asking build.
    Quit,
    /// Open the guest link the request carries.
    Guest,
}

/// A launched process's request: what it was launched for, and the build it runs.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Request {
    schema_version: u8,
    pub kind: Kind,
    /// The identity of the file the launched process runs from; none where it could not be
    /// read.
    pub build: Option<String>,
    /// The guest link of a [`Kind::Guest`] launch, and of no other.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    link: Option<String>,
}

impl Request {
    fn is_readable(&self) -> bool {
        let build = self.build.as_ref();
        let is_link_right = match (&self.link, self.kind) {
            (Some(link), Kind::Guest) => link.len() <= MAX_GUEST_LINK,
            (None, Kind::Home | Kind::Bootstrap | Kind::Quit) => true,
            _ => false,
        };
        self.schema_version == SCHEMA_VERSION
            && build.is_none_or(|build| build.len() <= MAX_BUILD)
            && is_link_right
    }

    /// A launch for `kind`, which is not [`Kind::Guest`].
    pub fn new(kind: Kind, build: Option<&str>) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            kind,
            build: build.map(str::to_owned),
            link: None,
        }
    }

    /// A launch for the guest link `link`.
    pub fn guest(link: &str, build: Option<&str>) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            kind: Kind::Guest,
            build: build.map(str::to_owned),
            link: Some(link.to_owned()),
        }
    }

    /// The guest link, moved out: nothing of it stays in the request.
    pub fn take_link(&mut self) -> Option<Zeroizing<String>> {
        self.link.take().map(Zeroizing::new)
    }
}

/// A link left in a request is wiped with it.
impl Drop for Request {
    fn drop(&mut self) {
        if let Some(link) = self.link.as_mut() {
            link.zeroize();
        }
    }
}

/// Everything but the link.
impl fmt::Debug for Request {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Request")
            .field("schema_version", &self.schema_version)
            .field("kind", &self.kind)
            .field("build", &self.build)
            .field("link", &self.link.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

/// The instance's reply.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Reply {
    /// The home window was raised.
    Raised,
    /// The guest link was handed to the shell, which opens it.
    Opening,
    /// Answer your CLI's bootstrap with this owner, which is ready for it.
    Answer { owner: OwnerInstance },
    /// No owner could serve the bootstrap: another holds the channel's owner lock.
    Refused,
    /// No owner could serve the bootstrap for another reason: none could be started, or it
    /// was not ready in time.
    Unavailable,
    /// This app ends: take the instance once it is gone, and serve your launch yourself.
    GiveWay,
    /// This app cannot read the launch, and shows a session, so it neither serves it nor
    /// gives way.
    Busy,
    /// This app is of the build that asked it to quit, and quits.
    Quitting,
    /// This app is of another build than the one that asked it to quit, and goes on.
    Kept,
}

/// Sends `request` and reads the reply, within `within` each.
pub(super) fn ask(stream: &mut Stream, request: &Request, within: Duration) -> io::Result<Reply> {
    set_deadline(stream, within)?;
    send(stream, request)?;
    let bytes = receive(stream)?;
    serde_json::from_slice(&bytes).map_err(|_| invalid())
}

/// What the instance heard from a launched process.
#[derive(Debug)]
pub(super) enum Heard {
    Request(Request),
    /// A frame this build cannot read: of another version or shape, as another build may
    /// send.
    Unreadable,
    /// No whole frame within the time: no launch at all.
    Nothing,
}

/// Reads a launched process's request, within `within`.
pub(super) fn read_request(stream: &mut Stream, within: Duration) -> Heard {
    if set_deadline(stream, within).is_err() {
        return Heard::Nothing;
    }
    let mut length = [0; 4];
    if stream.read_exact(&mut length).is_err() {
        return Heard::Nothing;
    }
    let length = u32::from_be_bytes(length) as usize;
    if length == 0 || length > MAX_FRAME {
        return Heard::Unreadable;
    }
    let mut bytes = Zeroizing::new(vec![0; length]);
    if stream.read_exact(&mut bytes).is_err() {
        return Heard::Nothing;
    }
    match serde_json::from_slice::<Request>(&bytes) {
        Ok(request) if request.is_readable() => Heard::Request(request),
        _ => Heard::Unreadable,
    }
}

/// Sends the instance's reply, within `within`.
pub(super) fn reply(stream: &mut Stream, reply: &Reply, within: Duration) -> io::Result<()> {
    set_deadline(stream, within)?;
    send(stream, reply)
}

/// The frame is written into room for the largest one, so that no part of it is left behind
/// in memory a growing buffer let go of, and wiped once sent.
fn send(stream: &mut impl Write, message: &impl Serialize) -> io::Result<()> {
    let mut bytes = Zeroizing::new(Vec::with_capacity(MAX_FRAME + 1));
    serde_json::to_writer(&mut *bytes, message).map_err(|_| invalid())?;
    if bytes.is_empty() || bytes.len() > MAX_FRAME {
        return Err(invalid());
    }
    let length = u32::try_from(bytes.len()).map_err(|_| invalid())?;
    stream.write_all(&length.to_be_bytes())?;
    stream.write_all(&bytes)?;
    stream.flush()
}

fn receive(stream: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut length = [0; 4];
    stream.read_exact(&mut length)?;
    let length = u32::from_be_bytes(length) as usize;
    if length == 0 || length > MAX_FRAME {
        return Err(invalid());
    }
    let mut bytes = vec![0; length];
    stream.read_exact(&mut bytes)?;
    Ok(bytes)
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid app instance frame")
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;

    const WITHIN: Duration = Duration::from_secs(5);
    const SECRET: &str = "the-secret-of-the-link";

    /// A link of `length` bytes that ends in [`SECRET`].
    fn link_of(length: usize) -> String {
        let start = "rdx://guest/relay.example/g/0123456789abcdef#";
        let padding = "s".repeat(length - start.len() - SECRET.len());
        format!("{start}{padding}{SECRET}")
    }

    fn heard_from(frame: &[u8]) -> Heard {
        let (mut launched, mut instance) = UnixStream::pair().unwrap();
        let length = u32::try_from(frame.len()).unwrap().to_be_bytes();
        launched.write_all(&length).unwrap();
        launched.write_all(frame).unwrap();
        read_request(&mut instance, WITHIN)
    }

    /// The longest request there is, a guest launch with the longest link and the longest
    /// build, crosses in one frame and is read whole, and what is heard never shows the link.
    #[test]
    fn a_guest_request_at_its_bounds_crosses_whole_and_never_shows_its_link() {
        // Also with every byte of the link and the build one that JSON writes as six: a frame
        // that fits is written into the buffer it was given, never into a larger copy.
        let escaped = "\u{1}".repeat(crate::args::MAX_GUEST_LINK);
        let bounds = [
            (link_of(crate::args::MAX_GUEST_LINK), "b".repeat(MAX_BUILD)),
            (escaped, "\u{1}".repeat(MAX_BUILD)),
        ];
        for (link, build) in bounds {
            let (mut launched, mut instance) = UnixStream::pair().unwrap();
            send(&mut launched, &Request::guest(&link, Some(&build))).unwrap();
            let heard = read_request(&mut instance, WITHIN);
            assert!(!format!("{heard:?}").contains(SECRET), "{heard:?}");
            let Heard::Request(mut request) = heard else {
                panic!("the request was not read: {heard:?}");
            };
            assert_eq!(request.kind, Kind::Guest);
            assert_eq!(request.build.as_deref(), Some(build.as_str()));
            assert_eq!(request.take_link().as_deref(), Some(&link));
        }
    }

    /// A link rides only with a guest launch, and a guest launch only with a link no longer
    /// than any guest link: every other request is one this build cannot read, which the
    /// instance answers by the rule for another build's launch, never as a launch it serves.
    #[test]
    fn a_link_rides_only_with_a_guest_launch_and_never_longer_than_a_guest_link() {
        let link = link_of(96);
        let long = link_of(crate::args::MAX_GUEST_LINK + 1);
        let readable =
            format!(r#"{{"schema_version":1,"kind":"guest","build":null,"link":"{link}"}}"#);
        assert!(
            matches!(heard_from(readable.as_bytes()), Heard::Request(_)),
            "a guest launch was not read"
        );
        for frame in [
            format!(r#"{{"schema_version":1,"kind":"home","build":null,"link":"{link}"}}"#),
            format!(r#"{{"schema_version":1,"kind":"bootstrap","build":null,"link":"{link}"}}"#),
            format!(r#"{{"schema_version":1,"kind":"quit","build":null,"link":"{link}"}}"#),
            r#"{"schema_version":1,"kind":"guest","build":null}"#.to_owned(),
            r#"{"schema_version":1,"kind":"guest","build":null,"link":null}"#.to_owned(),
            format!(r#"{{"schema_version":1,"kind":"guest","build":null,"link":"{long}"}}"#),
        ] {
            let heard = heard_from(frame.as_bytes());
            assert!(matches!(heard, Heard::Unreadable), "{}", frame.len());
        }
    }
}
