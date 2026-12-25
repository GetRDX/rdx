//! The two ends of one guest link's local connection: a Unix socket on macOS and Linux, and
//! the host's control pipe on Windows.

use super::{GuestOpenRefusal, GuestReport};
use crate::{invalid, read, read_socket, write, Message};
use std::{io, time::Duration};
use zeroize::Zeroizing;

#[cfg(unix)]
type Stream = std::os::unix::net::UnixStream;
#[cfg(windows)]
type Stream = crate::PipeStream;

/// The longest a host may hold one frame of an answer it began.
const FRAME_WAIT: Duration = Duration::from_secs(5);

fn hex(bytes: &[u8]) -> Zeroizing<String> {
    let mut text = Zeroizing::new(String::with_capacity(bytes.len() * 2));
    for byte in bytes {
        text.push(char::from(b"0123456789abcdef"[usize::from(byte >> 4)]));
        text.push(char::from(b"0123456789abcdef"[usize::from(byte & 0xf)]));
    }
    text
}

fn unhex(text: &str) -> Zeroizing<Vec<u8>> {
    let digit = |byte: u8| match byte {
        b'0'..=b'9' => byte - b'0',
        _ => byte - b'a' + 10,
    };
    Zeroizing::new(
        text.as_bytes()
            .chunks(2)
            .map(|pair| digit(pair[0]) << 4 | digit(pair[1]))
            .collect(),
    )
}

/// What a request asks for. The plan file's bytes are wiped when it is dropped.
pub struct GuestOpen<'a> {
    pub splice: &'a str,
    pub page: &'a str,
    pub plan: &'a [u8],
    pub seconds: u64,
    pub input: bool,
    /// The link's guest may be offered this computer's sound (`--audio`).
    pub audio: bool,
    /// The link's guest may forward microphone audio (`--input --mic`).
    pub mic: bool,
    /// Billing's `guest-links`, for a link it should know of.
    pub billing: Option<&'a str>,
}

/// A host's word to the asker.
pub enum GuestLine {
    /// The link's address, sent once, after the link reported that it waits at the splice.
    /// It carries the secret: show it once, and never log or save it.
    Ready {
        link: String,
        url: Zeroizing<String>,
    },
    Report {
        link: String,
        report: GuestReport,
    },
    /// No link was minted. The host's last word.
    Refused(GuestOpenRefusal),
    /// The host sent the address of a link asked for billing before it said billing had
    /// registered it. The address is wiped unshown; the asker turns the link off.
    Unregistered,
}

/// The asker's end of one link's connection.
pub struct GuestLinkClient {
    stream: Stream,
    /// A link asked for billing is shown only after the host said billing registered it.
    awaits_registration: bool,
}

impl GuestLinkClient {
    /// Sends the request on `stream`, a connection to a host.
    pub fn open(mut stream: Stream, open: &GuestOpen<'_>) -> io::Result<Self> {
        write(
            &mut stream,
            Message::GuestLinkOpen {
                splice: open.splice.to_owned(),
                page: open.page.to_owned(),
                plan: hex(open.plan),
                seconds: open.seconds,
                input: open.input,
                audio: open.audio,
                mic: open.mic,
                billing: open.billing.map(str::to_owned),
            },
        )?;
        Ok(Self {
            stream,
            awaits_registration: open.billing.is_some(),
        })
    }

    /// The host's next word, or `None` when none began within `wait`. A connection the host
    /// closed is `UnexpectedEof`: a host from before guest links closes it unanswered.
    pub fn next(&mut self, wait: Duration) -> io::Result<Option<GuestLine>> {
        if !readable(&self.stream, wait)? {
            return Ok(None);
        }
        match read_socket(&mut self.stream, FRAME_WAIT).map_err(closed_as_end)? {
            Message::GuestLinkReady { .. } if self.awaits_registration => {
                Ok(Some(GuestLine::Unregistered))
            }
            Message::GuestLinkReady { link, url } => Ok(Some(GuestLine::Ready { link, url })),
            Message::GuestLinkReport { link, report } => {
                if report == GuestReport::Registered {
                    self.awaits_registration = false;
                }
                Ok(Some(GuestLine::Report { link, report }))
            }
            Message::GuestLinkRefused { refusal } => Ok(Some(GuestLine::Refused(refusal))),
            _ => Err(invalid("unexpected guest link answer")),
        }
    }

    /// Asks the host to turn the link off. The host's last report says when it is.
    pub fn turn_off(&mut self) -> io::Result<()> {
        write(&mut self.stream, Message::GuestLinkOff {})
    }
}

/// The host's close as `UnexpectedEof`, however the system reports it. Linux reports a Unix
/// socket whose peer closed with bytes of ours still unread (a host that closed the request
/// without reading it, or before reading a turn-off) as reset, where macOS reports its end; it
/// is the same close, and the asker tells an unanswered close by it.
fn closed_as_end(error: io::Error) -> io::Error {
    if error.kind() == io::ErrorKind::ConnectionReset {
        io::Error::new(io::ErrorKind::UnexpectedEof, error)
    } else {
        error
    }
}

/// Whether a frame begins within `wait`, without reading any of it.
#[cfg(unix)]
fn readable(stream: &Stream, wait: Duration) -> io::Result<bool> {
    use std::os::fd::AsRawFd;
    let mut descriptor = libc::pollfd {
        fd: stream.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let milliseconds = wait.as_millis().min(i32::MAX as u128) as i32;
    match unsafe { libc::poll(&mut descriptor, 1, milliseconds) } {
        ready if ready < 0 => {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                Ok(false)
            } else {
                Err(error)
            }
        }
        0 => Ok(false),
        _ => Ok(true),
    }
}

/// Whether a frame begins within `wait`, without reading any of it.
#[cfg(windows)]
fn readable(stream: &Stream, wait: Duration) -> io::Result<bool> {
    stream.readable(wait)
}

/// A request a host has read and not answered yet. Dropped unanswered, it tells the asker the
/// host could not take it.
pub struct GuestLinkRequest {
    pub splice: String,
    pub page: String,
    pub plan: Zeroizing<Vec<u8>>,
    pub seconds: u64,
    pub input: bool,
    pub audio: bool,
    pub mic: bool,
    pub billing: Option<String>,
    stream: Option<Stream>,
}

impl GuestLinkRequest {
    /// Reads the request a connection opens with, within the frame wait.
    pub fn read(mut stream: Stream) -> io::Result<Self> {
        match read_socket(&mut stream, FRAME_WAIT)? {
            message @ Message::GuestLinkOpen { .. } => Self::of(message, stream),
            _ => Err(invalid("a guest link connection opens with its request")),
        }
    }

    /// The request `message` carries, answered on `stream`.
    pub(crate) fn of(message: Message, stream: Stream) -> io::Result<Self> {
        let Message::GuestLinkOpen {
            splice,
            page,
            plan,
            seconds,
            input,
            audio,
            mic,
            billing,
        } = message
        else {
            return Err(invalid("not a guest link request"));
        };
        Ok(Self {
            splice,
            page,
            plan: unhex(&plan),
            seconds,
            input,
            audio,
            mic,
            billing,
            stream: Some(stream),
        })
    }

    /// The audit token of the program that asked, which names its code
    /// (`code_signing::peer_meets`).
    #[cfg(target_os = "macos")]
    pub fn asker_token(&self) -> io::Result<[u8; 32]> {
        let stream = self
            .stream
            .as_ref()
            .ok_or_else(|| invalid("guest link request already answered"))?;
        crate::code_signing::audit_token(stream)
    }

    pub fn refuse(mut self, refusal: GuestOpenRefusal) -> io::Result<()> {
        match self.stream.take() {
            Some(mut stream) => write(&mut stream, Message::GuestLinkRefused { refusal }),
            None => Err(invalid("guest link request already answered")),
        }
    }

    /// The connection's two ends for the link's life: the host's reports go out through the
    /// first, and the second waits for the asker to turn the link off or leave.
    pub fn accept(mut self) -> io::Result<(GuestLinkReports, GuestLinkLeave)> {
        let stream = self
            .stream
            .take()
            .ok_or_else(|| invalid("guest link request already answered"))?;
        let mut watch = stream.try_clone()?;
        wait_unbounded(&mut watch)?;
        Ok((
            GuestLinkReports { stream },
            GuestLinkLeave { stream: watch },
        ))
    }
}

impl Drop for GuestLinkRequest {
    fn drop(&mut self) {
        if let Some(mut stream) = self.stream.take() {
            let refusal = GuestOpenRefusal::Unavailable;
            let _ = write(&mut stream, Message::GuestLinkRefused { refusal });
        }
    }
}

/// The host's reports of one link. Dropping it closes the connection, which ends the
/// asker's wait and the host's own [`GuestLinkLeave::wait`].
pub struct GuestLinkReports {
    stream: Stream,
}

impl GuestLinkReports {
    pub fn report(&mut self, link: &str, report: GuestReport) -> io::Result<()> {
        let link = link.to_owned();
        write(&mut self.stream, Message::GuestLinkReport { link, report })
    }

    /// Sends the link's address, which carries its secret, to the asker only.
    pub fn ready(&mut self, link: &str, url: &str) -> io::Result<()> {
        let link = link.to_owned();
        let url = Zeroizing::new(url.to_owned());
        write(&mut self.stream, Message::GuestLinkReady { link, url })
    }
}

impl Drop for GuestLinkReports {
    #[cfg(unix)]
    fn drop(&mut self) {
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
    }

    /// A pipe has no shutdown, and the asker's watch holds a handle of its own: the connection
    /// is ended for both once the asker has read every word, which a disconnect would discard,
    /// or once an asker that does not read has been waited for as long as a write would be.
    #[cfg(windows)]
    fn drop(&mut self) {
        self.stream.hang_up();
    }
}

/// How the asker let go of its link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuestLeave {
    /// It asked for the link to be turned off.
    TurnedOff,
    /// Its connection ended, or sent something that is not a turn-off.
    Gone,
}

/// The asker's side of the connection, read for the link's life.
pub struct GuestLinkLeave {
    stream: Stream,
}

impl GuestLinkLeave {
    /// Blocks until the asker turns the link off or its connection ends; run it on a thread
    /// of its own. The connection's close by [`GuestLinkReports`] ends it too.
    pub fn wait(mut self) -> GuestLeave {
        match read(&mut self.stream) {
            Ok(Message::GuestLinkOff {}) => GuestLeave::TurnedOff,
            _ => GuestLeave::Gone,
        }
    }
}

/// The watch on the asker reads for the link's life, however long it waits for a word.
#[cfg(unix)]
fn wait_unbounded(stream: &mut Stream) -> io::Result<()> {
    stream.set_read_timeout(None)
}

/// A pipe's read always has a deadline: this one is later than any link lives, since a link
/// lasts a day at most (`check`).
#[cfg(windows)]
fn wait_unbounded(stream: &mut Stream) -> io::Result<()> {
    const PAST_ANY_LINK: Duration = Duration::from_secs(2 * 24 * 60 * 60);
    stream.set_read_deadline(Some(std::time::Instant::now() + PAST_ANY_LINK));
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::socket_timeout;
    use std::os::unix::net::UnixStream;
    use std::thread;

    const WAIT: Duration = Duration::from_secs(5);

    fn pair() -> (UnixStream, UnixStream) {
        let (asker, host) = UnixStream::pair().unwrap();
        socket_timeout(&asker, WAIT).unwrap();
        socket_timeout(&host, WAIT).unwrap();
        (asker, host)
    }

    fn plan() -> Vec<u8> {
        (0..106).collect()
    }

    fn open(stream: UnixStream) -> GuestLinkClient {
        open_billed(stream, None)
    }

    fn open_billed(stream: UnixStream, billing: Option<&str>) -> GuestLinkClient {
        let plan = plan();
        let open = GuestOpen {
            splice: "wss://splice.example.test",
            page: "https://guest.example.test",
            plan: &plan,
            seconds: 60,
            input: true,
            audio: true,
            mic: false,
            billing,
        };
        GuestLinkClient::open(stream, &open).unwrap()
    }

    fn next(client: &mut GuestLinkClient) -> GuestLine {
        client.next(WAIT).unwrap().expect("a word in time")
    }

    /// A request reaches the host as it was asked, plan bytes and all, and is answered once:
    /// a refusal, an unanswered drop, or the link's reports and its address.
    #[test]
    fn a_request_is_answered_by_a_refusal_a_drop_or_its_links_reports() {
        let (asker, host) = pair();
        let mut client = open(asker);
        let request = GuestLinkRequest::read(host).unwrap();
        assert_eq!(
            (request.splice.as_str(), request.page.as_str()),
            ("wss://splice.example.test", "https://guest.example.test")
        );
        assert_eq!(
            (
                request.plan.as_slice(),
                request.seconds,
                request.input,
                request.audio,
                request.mic,
            ),
            (plan().as_slice(), 60, true, true, false)
        );
        assert_eq!(request.billing, None);
        request.refuse(GuestOpenRefusal::PlanRejected).unwrap();
        assert!(matches!(
            next(&mut client),
            GuestLine::Refused(GuestOpenRefusal::PlanRejected)
        ));

        let (asker, host) = pair();
        let mut client = open(asker);
        drop(GuestLinkRequest::read(host).unwrap());
        assert!(matches!(
            next(&mut client),
            GuestLine::Refused(GuestOpenRefusal::Unavailable)
        ));

        let (asker, host) = pair();
        let mut client = open(asker);
        let (mut reports, _leave) = GuestLinkRequest::read(host).unwrap().accept().unwrap();
        reports.report("ABCD", GuestReport::Waiting).unwrap();
        reports
            .ready("ABCD", "https://guest.example.test/g/X#secret")
            .unwrap();
        assert!(matches!(
            next(&mut client),
            GuestLine::Report { link, report: GuestReport::Waiting } if link == "ABCD"
        ));
        assert!(matches!(
            next(&mut client),
            GuestLine::Ready { link, url } if link == "ABCD" && url.ends_with("#secret")
        ));
        assert!(client.next(Duration::from_millis(1)).unwrap().is_none());
        drop(reports);
        assert_eq!(
            client.next(WAIT).err().map(|error| error.kind()),
            Some(io::ErrorKind::UnexpectedEof)
        );
    }

    /// A link asked for billing is shown only once the host says billing registered it: its
    /// address after that report reaches the asker, and one before it is held back unshown.
    #[test]
    fn a_billed_links_address_is_taken_only_after_billing_registered_it() {
        const BILLING: &str = "https://billing.example.test/fn";
        let ready = |reports: &mut GuestLinkReports| {
            reports
                .ready("ABCD", "https://guest.example.test/g/X#secret")
                .unwrap();
        };
        let (asker, host) = pair();
        let mut client = open_billed(asker, Some(BILLING));
        let request = GuestLinkRequest::read(host).unwrap();
        assert_eq!(request.billing.as_deref(), Some(BILLING));
        let (mut reports, _leave) = request.accept().unwrap();
        reports.report("ABCD", GuestReport::Waiting).unwrap();
        ready(&mut reports);
        assert!(matches!(next(&mut client), GuestLine::Report { .. }));
        assert!(matches!(next(&mut client), GuestLine::Unregistered));

        let (asker, host) = pair();
        let mut client = open_billed(asker, Some(BILLING));
        let (mut reports, _leave) = GuestLinkRequest::read(host).unwrap().accept().unwrap();
        reports.report("ABCD", GuestReport::Registered).unwrap();
        ready(&mut reports);
        assert!(matches!(
            next(&mut client),
            GuestLine::Report {
                report: GuestReport::Registered,
                ..
            }
        ));
        assert!(matches!(next(&mut client), GuestLine::Ready { .. }));
    }

    /// The link belongs to the connection that asked: a turn-off, the asker's end and the
    /// host's own close each end the host's wait, and only the first reads as a turn-off.
    #[test]
    fn the_hosts_wait_ends_with_a_turn_off_the_askers_end_or_its_own_close() {
        let accepted = || {
            let (asker, host) = pair();
            let client = open(asker);
            let (reports, leave) = GuestLinkRequest::read(host).unwrap().accept().unwrap();
            (client, reports, thread::spawn(move || leave.wait()))
        };
        let (mut client, _reports, waiting) = accepted();
        client.turn_off().unwrap();
        assert_eq!(waiting.join().unwrap(), GuestLeave::TurnedOff);

        let (client, _reports, waiting) = accepted();
        drop(client);
        assert_eq!(waiting.join().unwrap(), GuestLeave::Gone);

        let (_client, reports, waiting) = accepted();
        drop(reports);
        assert_eq!(waiting.join().unwrap(), GuestLeave::Gone);
    }

    /// `GuestOpen::mic` travels over the control connection when set and defaults to `false`
    /// when a caller omits the field on the wire.
    #[test]
    fn guest_open_mic_round_trips_and_defaults_false_when_omitted() {
        let (asker, host) = pair();
        let plan = plan();
        let open = GuestOpen {
            splice: "wss://splice.example.test",
            page: "https://guest.example.test",
            plan: &plan,
            seconds: 60,
            input: true,
            audio: false,
            mic: true,
            billing: None,
        };
        let _client = GuestLinkClient::open(asker, &open).unwrap();
        let request = GuestLinkRequest::read(host).unwrap();
        assert!(request.input);
        assert!(!request.audio);
        assert!(request.mic);

        let legacy_json = format!(
            r#"{{"schema_version":{},"kind":"guest_link_open","splice":"wss://splice.example.test","page":"https://guest.example.test","plan":"00ff","seconds":60,"input":true,"audio":false}}"#,
            crate::CONTROL_PROTOCOL
        );
        let mut frame = Vec::with_capacity(4 + legacy_json.len());
        frame.extend_from_slice(&(legacy_json.len() as u32).to_be_bytes());
        frame.extend_from_slice(legacy_json.as_bytes());
        let message = crate::read(&mut std::io::Cursor::new(frame)).unwrap();
        let (_a, b) = pair();
        let request = GuestLinkRequest::of(message, b).unwrap();
        assert!(!request.mic);
    }
}
