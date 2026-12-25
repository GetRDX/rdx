use super::host_banner::JoinLines;
use rdx_control::{connect_host, invalid, write, Message};
use std::{
    io::{self, Write},
    os::fd::RawFd,
    os::unix::net::UnixStream,
    time::Duration,
};

pub struct PendingInvitation {
    stream: UnixStream,
    instance: String,
    nonce: String,
    reply: rdx_control::invitation::Reply,
    renewal: bool,
}

pub(super) fn stdout_interactive() -> bool {
    (unsafe { libc::isatty(libc::STDOUT_FILENO) }) == 1
}

pub fn request(
    instance: &str,
    owner_nonce: Option<String>,
    mode: rdx_control::invitation::Mode,
) -> io::Result<PendingInvitation> {
    let nonce = rdx_control::nonce()?;
    let mut stream = connect_host()?;
    write(
        &mut stream,
        Message::OpenInvitation {
            instance: instance.parse()?,
            nonce: nonce.clone(),
            owner_nonce,
            mode,
        },
    )?;
    let reply = rdx_control::invitation::read_socket(&mut stream, Duration::from_secs(20))?;
    if !reply_matches(&reply, instance, &nonce) {
        return Err(invalid("private invitation owner changed"));
    }
    Ok(PendingInvitation {
        stream,
        instance: instance.into(),
        nonce,
        reply,
        renewal: mode == rdx_control::invitation::Mode::Renew,
    })
}

fn reply_matches(reply: &rdx_control::invitation::Reply, instance: &str, nonce: &str) -> bool {
    match reply {
        rdx_control::invitation::Reply::Invitation { invitation } => {
            invitation.instance.as_str() == instance && invitation.nonce == nonce
        }
        rdx_control::invitation::Reply::Unchanged {
            instance: actual,
            nonce: actual_nonce,
        } => actual.as_str() == instance && actual_nonce == nonce,
    }
}

/// What a code comes to once whoever asked for it is stopping: one that the host gave is
/// not shown, and one that was not asked for yet is not asked for any more.
pub(super) fn cancellation() -> io::Error {
    invalid("private invitation owner changed")
}

/// What `deliver` did with the host's reply.
#[derive(Debug, PartialEq, Eq)]
pub enum Delivery {
    /// The code was shown and the host was told so.
    Delivered,
    /// The code could not be shown, so the host was not told and the connection was dropped,
    /// which makes the host close the pairing window it opened.
    NotShown,
    /// The host kept its earlier code, so there was nothing to show.
    Unchanged,
}

impl PendingInvitation {
    /// Hands a new code to `show` and, only once that reported the code is on screen, tells the
    /// host it was delivered. A code that was not shown (`Ok(false)`) or could not be shown
    /// (an error) is never acknowledged. A host that no longer takes the word has closed
    /// the code, so that failure is the caller's to say under a code that is on screen.
    pub fn deliver(
        mut self,
        show: impl FnOnce(&rdx_control::invitation::Invitation) -> io::Result<bool>,
    ) -> io::Result<Delivery> {
        let invitation = match &self.reply {
            rdx_control::invitation::Reply::Invitation { invitation } => invitation,
            rdx_control::invitation::Reply::Unchanged { .. } => return Ok(Delivery::Unchanged),
        };
        if !show(invitation)? {
            return Ok(Delivery::NotShown);
        }
        write(
            &mut self.stream,
            Message::InvitationDelivered {
                instance: self.instance.parse()?,
                nonce: self.nonce,
            },
        )?;
        Ok(Delivery::Delivered)
    }

    /// Prints the code under the join lines already shown, as `host_qr::write_code` does.
    pub(super) fn present(
        self,
        output: &mut impl Write,
        cancelled: bool,
        lines: &mut JoinLines,
    ) -> io::Result<()> {
        let renewal = self.renewal;
        let delivery = self.deliver(|invitation| {
            if cancelled {
                return Err(cancellation());
            }
            super::host_qr::write_code(output, invitation, renewal, lines)?;
            Ok(true)
        })?;
        match delivery {
            Delivery::Delivered | Delivery::NotShown => Ok(()),
            Delivery::Unchanged => writeln!(output, "No new pairing invitation requested."),
        }
    }
}

/// What a terminal's host says after its first pairing code where Enter is read.
const RENEW_HINT: &str = "Press Enter here for a new code.";
/// What Enter in a terminal's host says before the host listens on this network.
pub(super) const NO_CODE_YET: &str =
    "No pairing code is available yet; LAN hosting has not started.";
/// What a start says in place of a code where its output is no terminal.
pub(super) const WITHHELD: &str = rdx_words::host::CODE_WITHHELD;

/// Why a start that asked for a pairing code has none that is good.
#[derive(Debug)]
pub(super) enum NoCode {
    /// The host gave none, and this side was not stopping it: it declined, did not answer,
    /// or is another host by now.
    Declined(io::Error),
    /// A code came to nothing on this side. The host gave one and the terminal did not
    /// take it, its QR form could not be made, or the host no longer took the word that
    /// it is on the screen: the host closes a code it is not told of, so one that was
    /// printed opens nothing. Or this side was stopping its host, which then is not
    /// asked, gives none, or gives one that is withheld. Also a line that was to be said
    /// in place of a code, and that the terminal did not take.
    Lost(io::Error),
}

impl From<NoCode> for io::Error {
    fn from(none: NoCode) -> Self {
        match none {
            NoCode::Declined(error) | NoCode::Lost(error) => error,
        }
    }
}

/// What a code that the host did not give counts as. A host that this terminal is stopping
/// gives none for that alone, and the terminal's next line is that hosting stopped: such a
/// code is lost on this side, so that nothing says above that line that hosting continues.
pub(super) fn not_given(error: io::Error, is_stopping: bool) -> NoCode {
    if is_stopping {
        NoCode::Lost(error)
    } else {
        NoCode::Declined(error)
    }
}

/// What a terminal's host does once it has asked for a pairing code. A code that the host
/// did not give leaves hosting as it was, the first one like any later one: a host gives
/// none in the moment that LAN hosting is turned off in it or that its network goes away,
/// and stopping it for that would end the session of whoever is connected over Tailscale.
/// Where the terminal is read, Enter asks again, which the first answer says.
///
/// After Enter a code that came to nothing on this side is said the same way and hosting
/// goes on, as it always did: a host waits only five seconds to be told that its code is
/// on the screen, and a terminal whose output was held for longer loses that code and
/// nothing else. A first code lost on this side ends hosting, as it always did, and with
/// nothing said of it: that is also the first code of a terminal that is stopping its
/// host, whose next line is that hosting stopped. So does a terminal that takes no more
/// output: it does not take the line said here either.
pub(super) fn after_invitation(
    output: &mut impl Write,
    presented: Result<(), NoCode>,
    mode: rdx_control::invitation::Mode,
    offers_renewal: bool,
) -> io::Result<()> {
    let is_first = mode == rdx_control::invitation::Mode::Initial;
    match presented {
        Ok(()) => {}
        Err(NoCode::Lost(error)) if is_first => return Err(error),
        Err(NoCode::Declined(error) | NoCode::Lost(error)) => {
            let which = if is_first { "a" } else { "a new" };
            writeln!(
                output,
                "Could not get {which} pairing code ({error}). Hosting continues."
            )?;
        }
    }
    if is_first && offers_renewal {
        writeln!(output, "{RENEW_HINT}")?;
    }
    output.flush()
}

/// How long after the code it showed closed a terminal asks the host why: a code's fifth start
/// is counted as it begins, and every exchange ends within 15 seconds of its connection, so by
/// then a code that paired a device on its fifth start says so and nothing is printed.
const USED_UP_SETTLE: Duration = Duration::from_secs(16);

/// After the code the host `instance` had open closed (`host_banner::OpenCode`), asks the host
/// on a thread of its own, once the code's last exchange has ended, whether it took no more
/// starts, and hands `report` the reason if it did. A code that ran out, paired a device or
/// was replaced meanwhile, and a host that gives no answer report nothing. The thread ends with that one question.
pub(super) fn ask_used_up(
    instance: &str,
    report: impl FnOnce(rdx_control::PairingLimit) + Send + 'static,
) {
    let Ok(asked) = instance.parse::<rdx_control::HostInstance>() else {
        return;
    };
    std::thread::spawn(move || {
        std::thread::sleep(USED_UP_SETTLE);
        if let rdx_control::LimitAnswer::Limited(limit) =
            rdx_control::pairing_limit_on_running_host(&asked)
        {
            report(limit);
        }
    });
}

/// What a terminal says of a code that took no more starts: no code comes by itself then, and
/// none does on a macOS or Linux terminal anyway.
pub(super) fn say_used_up(
    output: &mut impl Write,
    limit: rdx_control::PairingLimit,
    offers_renewal: bool,
) -> io::Result<()> {
    let new_code = if offers_renewal {
        "Press Enter here"
    } else {
        "Run rdx host down, then rdx host,"
    };
    let line = super::pairing_limit::line(limit, new_code, super::pairing_limit::RESET_COMMAND);
    writeln!(output, "{line}")?;
    output.flush()
}

/// Consumes what was typed on the terminal `fd` and says whether it ended a line: whether
/// Enter was pressed, which asks a terminal's host for a new pairing code. A process in the
/// background of its controlling terminal (`rdx host &`) reads nothing: the read would stop
/// it with SIGTTIN. A terminal that is not this process's controlling terminal sends no
/// such signal, so `tcgetpgrp` failing for it does not keep it from being read.
pub(super) fn take_line(fd: RawFd) -> io::Result<bool> {
    let foreground = unsafe { libc::tcgetpgrp(fd) };
    if foreground >= 0 && foreground != unsafe { libc::getpgrp() } {
        return Ok(false);
    }
    let mut descriptor = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    if unsafe { libc::poll(&mut descriptor, 1, 0) } <= 0 || descriptor.revents & libc::POLLIN == 0 {
        return Ok(false);
    }
    let mut buffer = [0u8; 256];
    let size = unsafe { libc::read(fd, buffer.as_mut_ptr().cast(), buffer.len()) };
    if size < 0 {
        let error = io::Error::last_os_error();
        return match error.kind() {
            io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock => Ok(false),
            _ => Err(error),
        };
    }
    Ok(buffer[..size as usize]
        .iter()
        .any(|byte| matches!(byte, b'\n' | b'\r')))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdx_control::invitation::{Invitation, Reply};
    use std::io::Read;

    fn invitation() -> Invitation {
        let mut host_key = vec![
            0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
        ];
        host_key.extend([7; 32]);
        Invitation {
            instance: "a".repeat(64).parse().unwrap(),
            nonce: "b".repeat(64),
            pairing_instance: [3; 16],
            address: "192.0.2.1:49379".parse().unwrap(),
            host_key,
            code: *b"ABCD2345",
            expires_after_seconds: 120,
        }
    }

    #[test]
    fn private_reply_requires_the_requested_instance_and_nonce() {
        let invitation = invitation();
        let instance = invitation.instance.to_string();
        let nonce = invitation.nonce.clone();
        let reply = Reply::Invitation { invitation };
        assert!(reply_matches(&reply, &instance, &nonce));
        assert!(!reply_matches(&reply, &"c".repeat(64), &nonce));
        assert!(!reply_matches(&reply, &instance, &"d".repeat(64)));
        let unchanged = Reply::Unchanged {
            instance: instance.parse().unwrap(),
            nonce: nonce.clone(),
        };
        assert!(reply_matches(&unchanged, &instance, &nonce));
        assert!(!reply_matches(&unchanged, &instance, &"d".repeat(64)));
    }

    #[test]
    fn delivered_code_follows_the_join_lines_and_acknowledges() {
        for (renewal, already_shown) in [(false, false), (true, true)] {
            let (stream, mut peer) = UnixStream::pair().unwrap();
            let invitation = invitation();
            let instance = invitation.instance.to_string();
            let nonce = invitation.nonce.clone();
            let mut lines = JoinLines::default();
            if already_shown {
                lines.mark("  This network:            rdx join 192.0.2.1");
            }
            let mut output = Vec::new();
            PendingInvitation {
                stream,
                instance: instance.clone(),
                nonce: nonce.clone(),
                reply: Reply::Invitation { invitation },
                renewal,
            }
            .present(&mut output, false, &mut lines)
            .unwrap();
            let text = String::from_utf8(output).unwrap();
            assert_eq!(text.contains("rdx join 192.0.2.1"), !already_shown);
            assert!(!text.contains("49379"));
            assert!(text.contains("ABCD-2345"));
            assert_eq!(text.contains("New pairing code"), renewal);
            assert!(!text.contains("RDX://"));
            assert!(matches!(
                rdx_control::read_socket(&mut peer, Duration::from_secs(2)).unwrap(),
                Message::InvitationDelivered { instance: actual, nonce: actual_nonce }
                    if actual.as_str() == instance && actual_nonce == nonce
            ));
        }
    }

    fn pending(stream: UnixStream, reply: Reply) -> PendingInvitation {
        PendingInvitation {
            stream,
            instance: "a".repeat(64),
            nonce: "b".repeat(64),
            reply,
            renewal: true,
        }
    }

    #[test]
    fn deliver_acknowledges_only_after_the_callback_has_shown_the_code() {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        let mut seen = None;
        let delivery = pending(
            stream,
            Reply::Invitation {
                invitation: invitation(),
            },
        )
        .deliver(|shown| {
            seen = Some((shown.code, shown.address, shown.expires_after_seconds));
            // Nothing may be acknowledged while the code is still being shown.
            peer.set_nonblocking(true).unwrap();
            assert_eq!(
                peer.read(&mut [0u8; 1]).unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
            peer.set_nonblocking(false).unwrap();
            Ok(true)
        })
        .unwrap();
        assert_eq!(delivery, Delivery::Delivered);
        assert_eq!(
            seen,
            Some((*b"ABCD2345", "192.0.2.1:49379".parse().unwrap(), 120))
        );
        assert!(matches!(
            rdx_control::read_socket(&mut peer, Duration::from_secs(2)).unwrap(),
            Message::InvitationDelivered { instance, nonce }
                if instance.as_str() == "a".repeat(64) && nonce == "b".repeat(64)
        ));
    }

    #[test]
    fn deliver_does_not_acknowledge_a_code_that_could_not_be_shown() {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        let error = pending(
            stream,
            Reply::Invitation {
                invitation: invitation(),
            },
        )
        .deliver(|_| Err(io::Error::other("synthetic show failure")))
        .unwrap_err();
        assert_eq!(error.to_string(), "synthetic show failure");
        assert!(matches!(peer.read(&mut [0u8; 1]), Ok(0)));
    }

    #[test]
    fn deliver_does_not_acknowledge_a_code_the_callback_did_not_show() {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        let delivery = pending(
            stream,
            Reply::Invitation {
                invitation: invitation(),
            },
        )
        .deliver(|_| Ok(false))
        .unwrap();
        assert_eq!(delivery, Delivery::NotShown);
        // The stream was dropped without a message, which is what closes the host's window.
        assert!(matches!(peer.read(&mut [0u8; 1]), Ok(0)));
    }

    /// A host waits five seconds to be told that its code is on the screen, and closes the
    /// code when it is not told. The command whose word the host no longer takes has a
    /// code on its screen that opens nothing, and has to hear so: a delivery reported here
    /// would leave that code standing with nothing said under it.
    #[test]
    fn a_code_the_host_no_longer_takes_word_of_is_shown_and_reported_as_a_failure() {
        let (stream, host) = UnixStream::pair().unwrap();
        drop(host);
        let reply = Reply::Invitation {
            invitation: invitation(),
        };
        let mut output = Vec::new();
        let shown = pending(stream, reply).present(&mut output, false, &mut JoinLines::default());
        assert!(shown.is_err());
        assert!(String::from_utf8(output).unwrap().contains("ABCD-2345"));
    }

    #[test]
    fn deliver_reports_an_unchanged_reply_without_showing_or_acknowledging() {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        let reply = Reply::Unchanged {
            instance: "a".repeat(64).parse().unwrap(),
            nonce: "b".repeat(64),
        };
        let delivery = pending(stream, reply)
            .deliver(|_| panic!("an unchanged reply has no code to show"))
            .unwrap();
        assert_eq!(delivery, Delivery::Unchanged);
        assert!(matches!(peer.read(&mut [0u8; 1]), Ok(0)));
    }

    #[test]
    fn cancelled_invitation_is_neither_displayed_nor_acknowledged() {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        let invitation = invitation();
        let mut output = Vec::new();
        let error = PendingInvitation {
            stream,
            instance: invitation.instance.to_string(),
            nonce: invitation.nonce.clone(),
            reply: Reply::Invitation { invitation },
            renewal: false,
        }
        .present(&mut output, true, &mut JoinLines::default())
        .unwrap_err();
        assert_eq!(error.to_string(), "private invitation owner changed");
        assert!(output.is_empty());
        assert!(matches!(peer.read(&mut [0u8; 1]), Ok(0)));
    }

    /// A terminal that takes no output, as one that was closed.
    struct Closed;

    impl Write for Closed {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::ErrorKind::BrokenPipe.into())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// The host gave no code, and its terminal was not stopping it.
    fn declined() -> NoCode {
        not_given(io::Error::other("synthetic refusal"), false)
    }

    /// The host gave a code and no longer took the word that it is on the screen.
    fn lost() -> NoCode {
        NoCode::Lost(io::Error::other("synthetic loss"))
    }

    /// What a terminal's host prints, and whether it goes on, once it asked for a pairing
    /// code and has none.
    fn without_a_code(
        none: NoCode,
        mode: rdx_control::invitation::Mode,
        offers_renewal: bool,
    ) -> (io::Result<()>, String) {
        let mut output = Vec::new();
        let went_on = after_invitation(&mut output, Err(none), mode, offers_renewal);
        (went_on, String::from_utf8(output).unwrap())
    }

    /// A host gives no pairing code in the moment that LAN hosting is turned off in it,
    /// or that its network goes away, and the first code of a terminal's start can be
    /// the one that was asked for just then. The host stays up for that as it does for a
    /// later code: stopping it would end the session of a viewer that is connected over
    /// Tailscale, for a code nobody was waiting for. The terminal says that no code came
    /// and goes on, with Enter asking again where the terminal is read.
    #[test]
    fn a_pairing_code_that_the_host_does_not_give_never_stops_a_terminal_host() {
        use rdx_control::invitation::Mode::{Initial, Renew};
        const AGAIN: &str = "Press Enter here for a new code.";
        const NO_FIRST: &str =
            "Could not get a pairing code (synthetic refusal). Hosting continues.";
        const NO_NEW: &str =
            "Could not get a new pairing code (synthetic refusal). Hosting continues.";
        for (mode, offers_renewal, expected) in [
            (Initial, true, vec![NO_FIRST, AGAIN]),
            (Initial, false, vec![NO_FIRST]),
            (Renew, true, vec![NO_NEW]),
            (Renew, false, vec![NO_NEW]),
        ] {
            let (went_on, printed) = without_a_code(declined(), mode, offers_renewal);
            let at = format!("{mode:?} {offers_renewal}");
            assert!(went_on.is_ok(), "{at}: {went_on:?}");
            assert_eq!(printed.lines().collect::<Vec<_>>(), expected, "{at}");
        }
    }

    /// Ctrl+C can come while a terminal still owes its first pairing code: the host, told
    /// to stop, gives none, and the terminal's next line is "Hosting stopped." Nothing is
    /// said of that code then, least of all that hosting continues and that Enter asks
    /// for a new one.
    #[test]
    fn a_first_pairing_code_not_given_to_a_terminal_that_is_stopping_its_host_says_nothing() {
        use rdx_control::invitation::Mode::Initial;
        for offers_renewal in [true, false] {
            let none = not_given(io::Error::other("synthetic refusal"), true);
            let (went_on, printed) = without_a_code(none, Initial, offers_renewal);
            assert!(went_on.is_err(), "{offers_renewal}");
            assert_eq!(printed, "", "{offers_renewal}");
        }
    }

    /// After Enter, nothing that became of a code stops hosting. A host waits five seconds
    /// to be told that its code is on the screen and then closes it, and one that restarts
    /// for a permission closes it too: the terminal's word then fails, and stopping the
    /// host for it would end the session of whoever is connected, over a code that Enter
    /// asks for again. The terminal says that no new code came, as it always did. A first
    /// code that came to nothing on the terminal's side ends hosting, as it always did.
    #[test]
    fn a_new_pairing_code_that_came_to_nothing_never_stops_a_terminal_host() {
        use rdx_control::invitation::Mode::{Initial, Renew};
        const NO_NEW: &str =
            "Could not get a new pairing code (synthetic loss). Hosting continues.";
        for offers_renewal in [true, false] {
            let (went_on, printed) = without_a_code(lost(), Renew, offers_renewal);
            assert!(went_on.is_ok(), "{offers_renewal}: {went_on:?}");
            assert_eq!(printed.lines().collect::<Vec<_>>(), [NO_NEW]);
            let (went_on, printed) = without_a_code(lost(), Initial, offers_renewal);
            assert!(went_on.is_err(), "{offers_renewal}");
            assert_eq!(printed, "");
        }
    }

    /// A terminal that takes no more output ends hosting over a pairing code, whatever
    /// became of the code: nobody is left to read one, and the line about it is not taken
    /// either.
    #[test]
    fn a_terminal_that_takes_no_output_stops_its_host_over_a_pairing_code() {
        use rdx_control::invitation::Mode::{Initial, Renew};
        for mode in [Initial, Renew] {
            for none in [declined(), lost()] {
                let at = format!("{mode:?} {none:?}");
                let went_on = after_invitation(&mut Closed, Err(none), mode, true);
                assert!(went_on.is_err(), "{at}");
            }
        }
    }

    #[test]
    fn enter_is_detected_only_when_a_line_ends() {
        use std::os::fd::AsRawFd;
        let (reader, mut writer) = std::os::unix::net::UnixStream::pair().unwrap();
        assert!(!take_line(reader.as_raw_fd()).unwrap());
        writer.write_all(b"typed").unwrap();
        assert!(!take_line(reader.as_raw_fd()).unwrap());
        writer.write_all(b"\n").unwrap();
        assert!(take_line(reader.as_raw_fd()).unwrap());
        assert!(!take_line(reader.as_raw_fd()).unwrap());
    }
}
