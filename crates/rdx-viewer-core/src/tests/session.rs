//! What a session carries beyond its picture, through the facade against the host end in
//! process: what admission settled, the host's cursor, clipboard text, keys by a platform's
//! own codes, and the bound a host is held to.
//!
//! The host's side is real: the session crate's admission, `rdx-input`'s `CursorRelay` and
//! `Controller`, and the session crate's `ClipboardEngine` in the host's role. Two things
//! stand in for an operating system, one at each end: the host's clipboard is a text in
//! memory, and this computer's is the [`Pasteboard`] below.

use super::host::{Command, Host, HostOptions};
use super::{wait_for, Viewer};
use crate::facade::*;
use rdx_input::cursor::CursorImage;
use std::num::NonZeroU64;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};

/// This computer's clipboard, as a shell answers for it: a text, and a record of every
/// call. It can be made to fail its writes, and to hold a read as a program does that is
/// slow to give its text.
#[derive(Default)]
pub(super) struct Pasteboard {
    text: Mutex<Option<String>>,
    reads: AtomicU32,
    writes: Mutex<Vec<String>>,
    write_failure: Mutex<Option<ClipboardFailure>>,
    is_holding_reads: Mutex<bool>,
    is_holding_writes: Mutex<bool>,
    released: Condvar,
    accesses: AtomicU32,
    writes_released: Condvar,
    /// How often the mark was read: a turn of the sync's schedule each.
    marks: AtomicU32,
    is_holding_marks: Mutex<bool>,
    marks_released: Condvar,
}

impl Pasteboard {
    fn holding(text: &str) -> Arc<Self> {
        let pasteboard = Self::default();
        *pasteboard.text.lock().unwrap() = Some(text.to_owned());
        Arc::new(pasteboard)
    }

    fn marks(&self) -> u32 {
        self.marks.load(Ordering::Acquire)
    }

    fn reads(&self) -> u32 {
        self.reads.load(Ordering::Acquire)
    }

    fn writes(&self) -> Vec<String> {
        self.writes.lock().unwrap().clone()
    }

    fn hold_reads(&self, is_holding: bool) {
        *self.is_holding_reads.lock().unwrap() = is_holding;
        self.released.notify_all();
    }

    /// Holds each write, once it is recorded, until let go.
    fn hold_writes(&self, is_holding: bool) {
        *self.is_holding_writes.lock().unwrap() = is_holding;
        self.writes_released.notify_all();
    }

    /// Holds each read of the mark, once it is counted, until let go: a turn of the sync's
    /// schedule kept under way, while which the session starts no other.
    fn hold_marks(&self, is_holding: bool) {
        *self.is_holding_marks.lock().unwrap() = is_holding;
        self.marks_released.notify_all();
    }
}

impl PlatformClipboard for Pasteboard {
    fn read_text(&self, _deadline_ms: u32) -> ClipboardRead {
        self.reads.fetch_add(1, Ordering::AcqRel);
        let mut is_holding = self.is_holding_reads.lock().unwrap();
        while *is_holding {
            is_holding = self.released.wait(is_holding).unwrap();
        }
        match self.text.lock().unwrap().clone() {
            Some(text) => ClipboardRead::Text { text },
            None => ClipboardRead::Failed {
                reason: ClipboardFailure::NoText,
            },
        }
    }

    fn write_text(&self, text: String, _deadline_ms: u32) -> Option<ClipboardFailure> {
        self.writes.lock().unwrap().push(text.clone());
        let mut is_holding = self.is_holding_writes.lock().unwrap();
        while *is_holding {
            is_holding = self.writes_released.wait(is_holding).unwrap();
        }
        drop(is_holding);
        let failure = *self.write_failure.lock().unwrap();
        if failure.is_none() {
            *self.text.lock().unwrap() = Some(text);
        }
        failure
    }

    fn request_access(&self, _deadline_ms: u32) -> Option<ClipboardFailure> {
        self.accesses.fetch_add(1, Ordering::AcqRel);
        None
    }

    /// Text alone: this pasteboard holds no pictures.
    fn read_any(&self, deadline_ms: u32) -> ClipboardRead {
        self.read_text(deadline_ms)
    }

    fn write_picture(&self, _png: Vec<u8>, _deadline_ms: u32) -> Option<ClipboardFailure> {
        Some(ClipboardFailure::Failed)
    }

    fn pictures(&self) -> bool {
        false
    }

    /// Moves whenever the text does, as a pasteboard's change count moves with each copy.
    fn change_mark(&self) -> Option<u64> {
        use std::hash::{Hash, Hasher};
        self.marks.fetch_add(1, Ordering::AcqRel);
        let mut is_holding = self.is_holding_marks.lock().unwrap();
        while *is_holding {
            is_holding = self.marks_released.wait(is_holding).unwrap();
        }
        drop(is_holding);
        let mut hasher = std::hash::DefaultHasher::new();
        self.text.lock().unwrap().hash(&mut hasher);
        Some(hasher.finish())
    }
}

const PRESENTING: SessionState = SessionState::Presenting;

fn ended(direction: ClipboardDirection, status: ClipboardStatus, bytes: u32) -> ClipboardEvent {
    ClipboardEvent::Ended {
        direction,
        status,
        bytes,
        operation: 0,
    }
}

/// Asks for a send until one starts: the host says that it takes part a moment after it
/// let the viewer in, and an action asked for before that ends at once as failed. Gives
/// back where in the shell's clipboard events the action that started begins.
fn send_once_it_starts(viewer: &Viewer) -> usize {
    let started = ClipboardEvent::Started {
        direction: ClipboardDirection::Send,
        operation: 0,
    };
    let mut at = 0;
    wait_for("a send that starts", || {
        at = viewer.seen.clipboard().len();
        viewer.session.clipboard_send();
        wait_for("the send's first event", || {
            viewer.seen.clipboard().len() > at
        });
        viewer.seen.clipboard()[at] == started
    });
    at
}

/// A cursor of the host's: a flat colour of `edge` by `edge` pixels.
fn cursor_of(edge: u16, colour: [u8; 4]) -> (CursorImage, Vec<u8>) {
    let rgba = colour.repeat(usize::from(edge) * usize::from(edge));
    let mut png = Vec::new();
    let mut encoder = png::Encoder::new(&mut png, u32::from(edge), u32::from(edge));
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().unwrap();
    writer.write_image_data(&rgba).unwrap();
    writer.finish().unwrap();
    let image = CursorImage {
        png,
        width: edge,
        height: edge,
        hotspot_x: 1,
        hotspot_y: 2,
        scale: 1,
    };
    (image, rgba)
}

/// What the host answered at admission is the session's, and the shell can ask for it: the
/// features in the host's order, the host's platform, and whether the session has input.
/// The input state is told from the host's answer on, and the path once media has one.
#[test]
fn a_session_says_what_admission_settled_whether_it_has_input_and_its_path() {
    let host = Host::start(HostOptions::default());
    let viewer = Viewer::join_having(&host, Pasteboard::holding("text"));
    viewer.seen.wait_for_state(PRESENTING);
    let settled = ["input", "viewport", "cursor", "clipboard"];
    assert_eq!(viewer.session.features(), settled);
    let platform = if cfg!(target_os = "macos") {
        HostPlatform::Macos
    } else {
        HostPlatform::Linux
    };
    assert_eq!(viewer.session.host_platform(), Some(platform));
    assert!(!viewer.session.is_this_device(), "a pairing let it in");
    assert!(
        !viewer.session.is_modifier_swap_offered(),
        "the same platform"
    );

    wait_for("a lease", || {
        viewer.seen.input().last() == Some(&InputState::Controlling)
    });
    assert_eq!(viewer.seen.input()[0], InputState::Paused, "before a grant");
    let local = PathInfo {
        word: PathWord::Local,
        sentence: "Connected over the local network".to_owned(),
    };
    wait_for("the path", || !viewer.seen.paths().is_empty());
    viewer.session.viewport(1280, 800);
    wait_for("a second look at the path", || {
        !host.seen.viewports().is_empty()
    });
    assert_eq!(viewer.seen.paths(), [local], "said once while it stands");

    let copied = viewer.session.diagnostics();
    for line in [
        "features: input viewport cursor clipboard\n",
        "input: controlling\n",
        "path class: wired\n",
        " s presenting\n",
    ] {
        assert!(copied.contains(line), "{line} in {copied}");
    }
    let root = &viewer.shell.root;
    let has_an_address = copied.contains("127.") || copied.contains("::1");
    assert!(!has_an_address && !copied.contains(root), "{copied}");
}

/// A host from before the cursor and the clipboard rode a `direct` session answers with
/// neither name. The session then sends it no cursor mode and no clipboard message,
/// whatever the shell calls: not offered to the session crate and refused there, but never
/// made. A clipboard call says at once that it came to nothing, and this computer's
/// clipboard is not read.
#[test]
fn a_host_that_settled_neither_cursor_nor_clipboard_is_sent_neither() {
    let host = Host::start(HostOptions {
        features: vec!["input", "viewport"],
        ..HostOptions::default()
    });
    let pasteboard = Pasteboard::holding("text");
    let viewer = Viewer::join_having(&host, pasteboard.clone());
    viewer.seen.wait_for_state(PRESENTING);
    assert_eq!(viewer.session.features(), ["input", "viewport"]);

    viewer.session.cursor_mode(CursorMode::Local);
    viewer.session.clipboard_send();
    viewer.session.clipboard_receive();
    viewer.session.clipboard_request_access();
    let failed = ClipboardStatus::Failed;
    let refused = [
        ended(ClipboardDirection::Send, failed, 0),
        ended(ClipboardDirection::Receive, failed, 0),
        ClipboardEvent::Access { status: failed },
    ];
    wait_for("the calls' ends", || viewer.seen.clipboard().len() == 3);
    assert_eq!(viewer.seen.clipboard(), refused);

    // The view's size is the one `control` signal this session has, and it goes out after
    // the calls above were looked at.
    viewer.session.viewport(1280, 800);
    wait_for("the view's size at the host", || {
        !host.seen.viewports().is_empty()
    });
    assert_eq!(host.seen.controls(), 1, "the size, and no cursor mode");
    assert_eq!(host.seen.clipboard_messages(), 0);
    assert_eq!(pasteboard.reads(), 0);
    assert!(viewer.seen.cursor().is_empty());
    assert_eq!(viewer.session.state(), PRESENTING);
    let lines = viewer.lines().join("\n");
    assert!(!lines.contains("does not carry"), "{lines}");
}

/// The host's cursor on a real session: the shell is given each shape's pixels, told to
/// show one it holds when the host selects it, and told to show its arrow for a cursor
/// without a picture and for a shape outside the bounds, after which the session goes on.
/// The host is told who draws the cursor once it greeted, and again only when the shell's
/// choice changed or the host greeted anew. Until the shell chooses, the host draws: a
/// shell that never calls `cursor_mode` and shows no shape still has a cursor, in the video.
#[test]
fn the_hosts_cursor_reaches_the_shell_and_the_host_hears_the_mode_only_when_it_changes() {
    let host = Host::start(HostOptions::default());
    let viewer = Viewer::join(&host);
    viewer.seen.wait_for_state(PRESENTING);
    let (local, remote) = (CursorMode::Local, CursorMode::Remote);
    wait_for("the first mode", || host.seen.modes() == [remote]);
    viewer.session.cursor_mode(local);
    wait_for("the shell's choice", || {
        host.seen.modes() == [remote, local]
    });

    let (image, rgba) = cursor_of(24, [0x10, 0x80, 0xf0, 0xff]);
    host.send(Command::Cursor(1, Some(image.clone())));
    wait_for("the shape", || !viewer.seen.cursor().is_empty());
    let CursorEvent::Shape { id, shape } = viewer.seen.cursor().remove(0) else {
        panic!("the first cursor event is the shape");
    };
    assert_eq!((shape.width, shape.height, shape.scale), (24, 24, 1));
    assert_eq!((shape.hotspot_x, shape.hotspot_y), (1, 2));
    assert!(shape.rgba == rgba, "the pixels the host's cursor has");

    // One at a time: a host's relay reports the cursor it has now, not each one it had.
    host.send(Command::Cursor(2, None));
    wait_for("the arrow", || {
        viewer.seen.cursor()[1..] == [CursorEvent::Default]
    });
    host.send(Command::Cursor(1, Some(image)));
    let shown = [CursorEvent::Default, CursorEvent::Show { id }];
    wait_for("the shape again, by its id", || {
        viewer.seen.cursor()[1..] == shown
    });

    // A shape that says it is 257 pixels wide: the arrow, and the session goes on.
    let mut outside = b"RDXI\x01\x82\x00\x00\x00\x09\x00\x01\x00\x00\x00\x04".to_vec();
    outside.extend_from_slice(&[1, 1, 0, 24, 0, 0, 0, 0, 1, 9, 9, 9, 9]);
    host.send(Command::Control(outside));
    wait_for("the arrow for it", || {
        viewer.seen.cursor()[3..] == [CursorEvent::Default]
    });
    let (other, _) = cursor_of(16, [1, 2, 3, 4]);
    host.send(Command::Cursor(3, Some(other)));
    wait_for("the next shape", || {
        matches!(viewer.seen.cursor().last(), Some(CursorEvent::Shape { .. }))
    });
    assert_eq!(viewer.session.state(), PRESENTING);

    for _ in 0..40 {
        viewer.session.cursor_mode(local);
    }
    viewer.session.cursor_mode(remote);
    wait_for("the mode changed back", || host.seen.modes().len() >= 3);
    assert_eq!(host.seen.modes(), [remote, local, remote], "changes only");

    // A relay that starts again greets, draws its own cursor and holds none of the shapes:
    // it is told the mode again, and the shell lets every shape go.
    let held = viewer.seen.cursor().len();
    host.send(Command::RestartCursor);
    wait_for("the mode for the new relay", || {
        host.seen.modes().len() >= 4
    });
    assert_eq!(host.seen.modes()[3], remote);
    let let_go = viewer.seen.cursor()[held..].to_vec();
    assert_eq!(let_go.last(), Some(&CursorEvent::Default));
    let is_forgotten = |event: &CursorEvent| matches!(event, CursorEvent::Forget { .. });
    assert_eq!(let_go.iter().filter(|event| is_forgotten(event)).count(), 2);
}

/// Clipboard text over a real session, both ways: each text is read once where it is and
/// written once where it goes, the shell hears an action's start and its end with the size
/// and never the text, and a write of which nothing is known is said as that and is not
/// made again or read back. The texts are in no log line and not in the diagnostics.
#[test]
fn clipboard_text_moves_both_ways_once_each_and_stays_out_of_logs_and_diagnostics() {
    const SENT: &str = "from the viewer: caf\u{e9} \u{1f511} 0xC0FFEE";
    const FETCHED: &str = "from the host: sm\u{f8}rrebr\u{f8}d 0xBADF00D";
    let (send, receive) = (ClipboardDirection::Send, ClipboardDirection::Receive);
    let host = Host::start(HostOptions::default());
    let pasteboard = Pasteboard::holding(SENT);
    let viewer = Viewer::join_having(&host, pasteboard.clone());
    viewer.seen.wait_for_state(PRESENTING);

    let at = send_once_it_starts(&viewer);
    wait_for("the send's end", || viewer.seen.clipboard().len() == at + 2);
    let success = ClipboardStatus::Success;
    let sent = ended(send, success, SENT.len() as u32);
    assert_eq!(viewer.seen.clipboard()[at + 1], sent);
    assert_eq!(host.seen.clipboard_writes(), [SENT]);
    assert_eq!((pasteboard.reads(), pasteboard.writes().len()), (1, 0));

    *host.seen.clipboard_text.lock().unwrap() = Some(FETCHED.to_owned());
    viewer.session.clipboard_receive();
    wait_for("the receive's end", || {
        viewer.seen.clipboard().len() == at + 4
    });
    let fetched = [
        ClipboardEvent::Started {
            direction: receive,
            operation: 0,
        },
        ended(receive, success, FETCHED.len() as u32),
    ];
    assert_eq!(viewer.seen.clipboard()[at + 2..], fetched);
    assert_eq!(pasteboard.writes(), [FETCHED]);

    // The platform's write runs out of time: not known, said once, and left at that.
    *pasteboard.write_failure.lock().unwrap() = Some(ClipboardFailure::TimedOut);
    viewer.session.clipboard_receive();
    wait_for("the second receive's end", || {
        viewer.seen.clipboard().len() == at + 6
    });
    let unknown = ended(receive, ClipboardStatus::Unknown, 0);
    assert_eq!(viewer.seen.clipboard()[at + 5], unknown);
    assert_eq!(pasteboard.writes().len(), 2, "one call for each receive");
    assert_eq!(pasteboard.reads(), 1, "nothing was read back");
    assert_eq!(host.seen.clipboard_writes().len(), 1);

    let lines = viewer.lines().join("\n");
    let copied = viewer.session.diagnostics();
    let (lowered, copied_lowered) = (lines.to_lowercase(), copied.to_lowercase());
    for text in [SENT, FETCHED, "0xC0FFEE", "0xBADF00D"] {
        let text = text.to_lowercase();
        assert!(!lowered.contains(&text) && !copied_lowered.contains(&text));
    }
    let said = "clipboard: receive unknown, 0 bytes\n";
    assert!(copied.contains(said), "{copied}");
    let logged = format!("status: success, bytes: {}, operation: 0 }}", SENT.len());
    assert!(lines.contains(&logged), "{lines}");
}

/// An action asked for with a clipboard of its own, as the app's agent asks for one, calls
/// that clipboard alone, and this computer's serves only the actions asked for without one,
/// whichever of two asked together begins first. The shell's own asked while the agent's is
/// under way comes to nothing, as before; the agent's asked while the shell's is under way
/// ends at once as failed with its number. A cancel for another action leaves the one under
/// way alone, and each event names the action it is of.
#[test]
fn an_action_with_a_clipboard_of_its_own_and_the_shells_own_each_call_only_their_own() {
    const LOCAL: &str = "this computer's";
    const AGENTS: &str = "the agent's";
    const HOSTS: &str = "the host's";
    let (send, receive) = (ClipboardDirection::Send, ClipboardDirection::Receive);
    let (success, failed) = (ClipboardStatus::Success, ClipboardStatus::Failed);
    let started = |direction, operation| ClipboardEvent::Started {
        direction,
        operation,
    };
    let finished = |direction, status, text: &str, operation| ClipboardEvent::Ended {
        direction,
        status,
        bytes: text.len() as u32,
        operation,
    };
    let number = |operation| NonZeroU64::new(operation).unwrap();
    let host = Host::start(HostOptions::default());
    let pasteboard = Pasteboard::holding(LOCAL);
    let viewer = Viewer::join_having(&host, pasteboard.clone());
    viewer.seen.wait_for_state(PRESENTING);
    let mut at = send_once_it_starts(&viewer) + 2;
    wait_for("the first send's end", || {
        viewer.seen.clipboard().len() == at
    });
    // A request for access made while a clipboard call is out is refused at once, after
    // every call made before it was taken: what was asked meanwhile has been looked at.
    let access_failed = ClipboardEvent::Access { status: failed };
    let asks_taken = |at: usize| {
        wait_for("the asks taken", || {
            viewer.seen.clipboard().get(at) == Some(&access_failed)
        });
    };

    // The agent's send begins first; the shell's own asks come while its read is out.
    let own = Pasteboard::holding(AGENTS);
    own.hold_reads(true);
    viewer.session.clipboard_for(send, number(7), own.clone());
    wait_for("the agent's read", || own.reads() == 1);
    viewer.session.clipboard_send();
    viewer.session.clipboard_receive();
    viewer.session.clipboard_cancel_for(number(8));
    viewer.session.clipboard_request_access();
    asks_taken(at + 1);
    own.hold_reads(false);
    wait_for("the agent's end", || {
        viewer.seen.clipboard().len() == at + 3
    });
    let agents = [
        started(send, 7),
        access_failed,
        finished(send, success, AGENTS, 7),
    ];
    assert_eq!(viewer.seen.clipboard()[at..], agents);
    assert_eq!(host.seen.clipboard_writes(), [LOCAL, AGENTS]);
    assert_eq!((pasteboard.reads(), pasteboard.writes().len()), (1, 0));
    at += 3;

    // The shell's own receive begins first; the agent's, asked while its write is out, ends
    // at once as failed with its number and touches no clipboard. The host's text reaches
    // this computer's clipboard for the shell's, once.
    *host.seen.clipboard_text.lock().unwrap() = Some(HOSTS.to_owned());
    let late = Arc::new(Pasteboard::default());
    pasteboard.hold_writes(true);
    viewer.session.clipboard_receive();
    wait_for("this computer's write", || pasteboard.writes().len() == 1);
    viewer
        .session
        .clipboard_for(receive, number(9), late.clone());
    wait_for("the agent's refusal", || {
        viewer.seen.clipboard().len() == at + 2
    });
    pasteboard.hold_writes(false);
    wait_for("the shell's end", || {
        viewer.seen.clipboard().len() == at + 3
    });
    let both = [
        started(receive, 0),
        finished(receive, failed, "", 9),
        finished(receive, success, HOSTS, 0),
    ];
    assert_eq!(viewer.seen.clipboard()[at..], both);
    assert_eq!(pasteboard.writes(), [HOSTS]);
    assert_eq!((late.reads(), late.writes().len()), (0, 0));
    at += 3;

    // A cancel for the agent's action under way cancels it.
    own.hold_reads(true);
    viewer.session.clipboard_for(send, number(11), own.clone());
    wait_for("the agent's second read", || own.reads() == 2);
    viewer.session.clipboard_cancel_for(number(11));
    wait_for("the cancel's end", || {
        viewer.seen.clipboard().len() == at + 2
    });
    own.hold_reads(false);
    let cancelled = finished(send, ClipboardStatus::Cancelled, "", 11);
    assert_eq!(
        viewer.seen.clipboard()[at..],
        [started(send, 11), cancelled]
    );
    assert_eq!(host.seen.clipboard_writes(), [LOCAL, AGENTS]);
}

/// A session the host answers without `input` is one for looking: no key or click is
/// sent, no clipboard action starts and this computer's clipboard is not read, the host
/// keeps drawing its own cursor whatever the shell chooses, and its shapes are not shown.
#[test]
fn a_session_without_input_sends_nothing_and_leaves_the_cursor_to_the_host() {
    let host = Host::start(HostOptions {
        features: vec!["viewport", "cursor", "clipboard"],
        ..HostOptions::default()
    });
    let pasteboard = Pasteboard::holding("text");
    let viewer = Viewer::join_having(&host, pasteboard.clone());
    viewer.seen.wait_for_state(PRESENTING);
    assert_eq!(viewer.seen.input(), [InputState::ViewOnly]);
    let remote = CursorMode::Remote;
    wait_for("the mode", || host.seen.modes() == [remote]);

    viewer.session.cursor_mode(CursorMode::Local);
    viewer.session.key(0x04, KeyTransition::Down);
    viewer.session.button(Button::Primary, true, 10, 10);
    viewer.session.clipboard_send();
    let failed = ended(ClipboardDirection::Send, ClipboardStatus::Failed, 0);
    wait_for("the send's refusal", || viewer.seen.clipboard() == [failed]);
    let (image, _) = cursor_of(24, [9, 9, 9, 255]);
    let before = host.seen.sent_controls();
    host.send(Command::Cursor(1, Some(image)));
    wait_for("the shape on its way", || {
        host.seen.sent_controls() > before
    });
    // The relay's second greeting follows the shape on the same lane, and the mode that
    // answers it shows that the viewer has read both.
    host.send(Command::RestartCursor);
    wait_for("the mode again", || host.seen.modes() == [remote, remote]);

    assert!(viewer.seen.cursor().is_empty(), "the host draws its cursor");
    assert_eq!(viewer.seen.input(), [InputState::ViewOnly]);
    assert_eq!(host.seen.clipboard_messages(), 0);
    assert_eq!(pasteboard.reads(), 0);
    assert!(host.seen.actions().is_empty(), "{:?}", host.seen.actions());
}

/// A clipboard action that the session ends under is settled before the end is said: the
/// shell is told that the send was cancelled while this computer's clipboard still had not
/// answered, and then that the host stopped.
#[test]
fn a_clipboard_action_the_session_ends_under_is_settled_before_the_end_is_said() {
    let host = Host::start(HostOptions::default());
    let pasteboard = Pasteboard::holding("text");
    let viewer = Viewer::join_having(&host, pasteboard.clone());
    viewer.seen.wait_for_state(PRESENTING);
    pasteboard.hold_reads(true);
    let at = send_once_it_starts(&viewer);
    wait_for("the read to be out", || pasteboard.reads() == 1);

    host.send(Command::Stop);
    let stopped = SessionState::Ended {
        reason: EndedReason::HostStopped,
    };
    viewer.seen.wait_for_state(stopped);
    let cancelled = ended(ClipboardDirection::Send, ClipboardStatus::Cancelled, 0);
    assert_eq!(viewer.seen.clipboard()[at + 1..], [cancelled]);
    // The read comes back to a session that is over, and to nothing.
    pasteboard.hold_reads(false);
    viewer.session.clipboard_send();
    let failed = ended(ClipboardDirection::Send, ClipboardStatus::Failed, 0);
    wait_for("the refusal of a send after the end", || {
        viewer.seen.clipboard().last() == Some(&failed)
    });
}

/// A host that sends cursor messages faster than the bound keeps its session: what is
/// beyond the bound is passed over, and a cursor sent once the host is within it again is
/// shown. How many are passed over depends on how fast this machine carries them, so
/// nothing here counts them; the bound and what passing over does are tested on a clock of
/// their own, in `cursor`.
#[test]
fn a_host_that_sends_cursor_messages_too_fast_keeps_its_session_and_its_cursor() {
    let host = Host::start(HostOptions::default());
    let viewer = Viewer::join(&host);
    viewer.seen.wait_for_state(PRESENTING);
    let before = host.seen.sent_controls();
    host.send(Command::Burst(1000));
    wait_for("the burst to be written", || {
        host.seen.sent_controls() >= before + 1000
    });
    let is_shape = |event: &CursorEvent| matches!(event, CursorEvent::Shape { .. });
    let mut number = 0u8;
    wait_for("a cursor after the burst", || {
        number = number.wrapping_add(1);
        let (image, _) = cursor_of(16, [number, 2, 3, 255]);
        host.send(Command::Cursor(u64::from(number), Some(image)));
        viewer.seen.cursor().iter().any(is_shape)
    });
    assert_eq!(viewer.seen.states(), [PRESENTING]);
}

/// A panic on the session's own thread fails the session, and a clipboard action that was
/// under way is settled before the failure is said: the shell is told that nothing is
/// known of it, and is not left with an action that never ends.
#[test]
fn a_panic_on_the_sessions_thread_settles_the_clipboard_action_under_way() {
    let host = Host::start(HostOptions::default());
    let pasteboard = Pasteboard::holding("text");
    let viewer = Viewer::join_having(&host, pasteboard.clone());
    viewer.seen.wait_for_state(PRESENTING);
    pasteboard.hold_reads(true);
    let at = send_once_it_starts(&viewer);
    wait_for("the read to be out", || pasteboard.reads() == 1);

    viewer.seen.panics_on_stats.store(true, Ordering::Release);
    viewer.seen.wait_for_state(SessionState::Failed {
        reason: FailReason::Internal,
    });
    let told = viewer.seen.clipboard();
    pasteboard.hold_reads(false);
    let unknown = ended(ClipboardDirection::Send, ClipboardStatus::Unknown, 0);
    assert_eq!(told[at + 1..], [unknown]);
}

/// A shell that panics again while a failed session is wound up, here when it is told that
/// input stopped, is still told of the failure.
#[test]
fn a_shell_that_panics_while_a_failed_session_winds_up_is_still_told_that_it_failed() {
    let host = Host::start(HostOptions::default());
    let viewer = Viewer::join(&host);
    viewer.seen.wait_for_state(PRESENTING);
    wait_for("a lease", || {
        viewer.seen.input().last() == Some(&InputState::Controlling)
    });
    viewer.seen.panics_on_input.store(true, Ordering::Release);
    viewer.seen.panics_on_stats.store(true, Ordering::Release);
    let failed = SessionState::Failed {
        reason: FailReason::Internal,
    };
    let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !viewer.seen.states().contains(&failed) && std::time::Instant::now() < until {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    if !viewer.seen.states().contains(&failed) {
        // A session whose thread died without its end may hold this one in the viewer's drop.
        std::mem::forget(viewer);
        panic!("the failure was not told");
    }
}

/// Keys by the Mac's own key codes through a real session: the host's desktop sees the key
/// the code means, a burst of moves, wheel steps and a repeating key leaves the session
/// presenting, and the release chord gives input up until the view takes it again.
#[cfg(target_os = "macos")]
#[test]
fn keys_by_their_codes_reach_the_hosts_desktop_until_the_chord_gives_input_up() {
    let (down, up) = (KeyTransition::Down, KeyTransition::Up);
    let host = Host::start(HostOptions::default());
    let viewer = Viewer::join(&host);
    viewer.seen.wait_for_state(PRESENTING);
    let controlling = Some(InputState::Controlling);
    wait_for("a lease", || {
        viewer.seen.input().last().copied() == controlling
    });
    let at_host = |usage: u16, transition: KeyTransition| {
        let key = rdx_input::PhysicalKey::new(usage).unwrap();
        let wanted = rdx_input::Action::Key { key, transition };
        host.seen.actions().contains(&wanted)
    };

    // kVK_ANSI_A, then a burst under kVK_ANSI_S held down.
    viewer.session.platform_key(0x00, down, false);
    viewer.session.platform_key(0x00, up, false);
    wait_for("A at the host", || at_host(0x04, down) && at_host(0x04, up));
    for step in 0..300u16 {
        viewer.session.pointer(step * 100, step * 50);
        viewer.session.wheel(100, 100, 0, 1);
        if step % 15 == 0 {
            viewer.session.platform_key(0x01, down, false);
        }
    }
    viewer.session.platform_key(0x01, up, false);
    wait_for("S released at the host", || at_host(0x16, up));
    assert_eq!(
        viewer.seen.states(),
        [PRESENTING],
        "the lane took the burst"
    );

    // Control, Option, Shift and Escape.
    for code in [0x3b, 0x3a, 0x38, 0x35] {
        viewer.session.platform_key(code, down, false);
    }
    let released = Some(InputState::Released);
    wait_for("input given up", || {
        viewer.seen.input().last().copied() == released
    });
    wait_for("the host letting go of Control", || at_host(0xe0, up));
    assert!(!at_host(0x29, down), "Escape of the chord is not typed");
    // kVK_ANSI_B while input is given up, and kVK_ANSI_C once the view took it again.
    viewer.session.platform_key(0x0b, down, false);
    viewer.session.platform_key(0x0b, up, false);
    viewer.session.focus(true);
    wait_for("a lease again", || {
        viewer.seen.input().last().copied() == controlling
    });
    viewer.session.platform_key(0x08, down, false);
    wait_for("C at the host", || at_host(0x06, down));
    assert!(
        !at_host(0x05, down),
        "nothing typed while input was given up"
    );
}

/// A session told to keep input, as a phone's is, sends Escape under the release chord
/// to the host as Escape and stays in control: the phone has no desktop of its own to
/// give the keyboard back to, and never takes focus again once input is given up.
#[test]
fn a_session_that_keeps_input_sends_escape_under_the_release_chord() {
    let (down, up) = (KeyTransition::Down, KeyTransition::Up);
    let host = Host::start(HostOptions::default());
    let viewer = Viewer::join(&host);
    // As a phone's session does, at once after its start.
    viewer.session.keep_input();
    viewer.seen.wait_for_state(PRESENTING);
    let controlling = Some(InputState::Controlling);
    wait_for("a lease", || {
        viewer.seen.input().last().copied() == controlling
    });
    let at_host = |usage: u16, transition: KeyTransition| {
        let key = rdx_input::PhysicalKey::new(usage).unwrap();
        let wanted = rdx_input::Action::Key { key, transition };
        host.seen.actions().contains(&wanted)
    };

    // Control, Option and Shift, then Escape, by the usages a phone sends.
    for usage in [0xe0, 0xe2, 0xe1, 0x29] {
        viewer.session.unswapped_key(usage, down);
    }
    viewer.session.unswapped_key(0x29, up);
    wait_for("Escape at the host", || {
        at_host(0x29, down) && at_host(0x29, up)
    });
    assert_eq!(viewer.seen.input().last().copied(), controlling);
}

/// A host that serves an application's window and clipboard text.
fn app_host() -> Host {
    let mut options = HostOptions::default();
    options.features.push(rdx_session::FEATURE_APP_WINDOW);
    Host::start(options)
}

/// Joins `host` for `app`'s window, or for its desktop, from a shell that offers
/// `pasteboard` as this computer's clipboard where it has one.
/// Joins `host` for `app`, from a shell that offers `pasteboard`. One that `syncs` keeps
/// settings that say so; one that does not keeps none, and so does not sync.
fn join_for(
    host: &Host,
    app: Option<&str>,
    pasteboard: Option<Arc<Pasteboard>>,
    syncs: bool,
) -> (Viewer, Option<super::Root>) {
    let root = super::Root::new("viewer");
    super::pair(&root, host.route);
    let settings = syncs.then(|| {
        let settings = super::Root::new("settings");
        let saved = rdx_devices::settings::ViewerSettings {
            clipboard_sync: true,
            ..Default::default()
        };
        rdx_devices::settings::save(&settings.0, &saved).unwrap();
        settings
    });
    let shell = super::Shell {
        root: root.0.to_str().unwrap().to_owned(),
        lines: Arc::default(),
        has_interface: std::sync::atomic::AtomicBool::new(true),
        observation: None,
        clipboard: pasteboard,
        settings: settings
            .as_ref()
            .map(|settings| settings.0.to_str().unwrap().to_owned()),
        is_metered: AtomicBool::new(false),
    };
    let options = StartOptions {
        app: app.map(str::to_owned),
        ..StartOptions::default()
    };
    let viewer = Viewer::start_with(root, host, shell, options, |_| {});
    (viewer, settings)
}

/// How many log lines hold all of `parts`.
fn logged(viewer: &Viewer, parts: &[&str]) -> usize {
    let holds = |line: &&String| parts.iter().all(|part| line.contains(part));
    viewer.lines().iter().filter(holds).count()
}

/// An application's window of a session that syncs sends this computer's text to the host
/// as it begins and as it gains focus, once: the same text is not sent again, a changed one
/// is. The shell is told nothing of it, and the texts are in no log line.
#[test]
fn an_app_window_gaining_focus_sends_this_computers_text_once_while_it_is_unchanged() {
    const FIRST: &str = "copied here: caf\u{e9} 0xC0FFEE";
    const SECOND: &str = "copied here later 0xBADF00D";
    let host = app_host();
    let pasteboard = Pasteboard::holding(FIRST);
    let (viewer, _settings) = join_for(
        &host,
        Some("com.apple.TextEdit"),
        Some(pasteboard.clone()),
        true,
    );
    viewer.seen.wait_for_state(PRESENTING);

    // The host takes part a moment after it let the viewer in: the change waits for it.
    viewer.session.app_window_focus_changed(true);
    wait_for("the first text", || {
        logged(
            &viewer,
            &["clipboard automatic", "direction: send", "status: success"],
        ) == 1
    });
    assert_eq!(host.seen.clipboard_writes(), [FIRST]);

    viewer.session.app_window_focus_changed(true);
    wait_for("the same text left alone", || {
        logged(&viewer, &["clipboard automatic send unchanged"]) == 1
    });
    assert_eq!(host.seen.clipboard_writes(), [FIRST], "not sent again");

    *pasteboard.text.lock().unwrap() = Some(SECOND.to_owned());
    viewer.session.app_window_focus_changed(true);
    wait_for("the changed text", || {
        logged(
            &viewer,
            &["clipboard automatic", "direction: send", "status: success"],
        ) == 2
    });
    assert_eq!(host.seen.clipboard_writes(), [FIRST, SECOND]);
    assert_eq!(pasteboard.writes().len(), 0);
    assert!(
        viewer.seen.clipboard().is_empty(),
        "the shell hears nothing"
    );
    let lines = viewer.lines().join("\n");
    assert!(
        !lines.contains("0xC0FFEE") && !lines.contains("0xBADF00D"),
        "{lines}"
    );
}

/// An application's window of a session that syncs, losing focus, brings the host's text
/// to this computer's clipboard: written once, not again while the host's text is the same,
/// and not at all where the host has none. The shell is told nothing of it.
#[test]
fn an_app_window_losing_focus_brings_the_hosts_text_here_when_it_has_a_new_one() {
    let host = app_host();
    let pasteboard = Pasteboard::holding("what was here");
    let (viewer, _settings) = join_for(
        &host,
        Some("com.apple.TextEdit"),
        Some(pasteboard.clone()),
        true,
    );
    viewer.seen.wait_for_state(PRESENTING);
    // The session sent this computer's text as it began.
    wait_for("this computer's text at the host", || {
        host.seen.clipboard_writes() == ["what was here"]
    });
    let set_host_text = |text: Option<&str>| {
        *host.seen.clipboard_text.lock().unwrap() = text.map(str::to_owned);
    };

    set_host_text(Some("copied there"));
    viewer.session.app_window_focus_changed(false);
    wait_for("the host's text", || {
        logged(
            &viewer,
            &[
                "clipboard automatic",
                "direction: receive",
                "status: success",
            ],
        ) == 1
    });
    assert_eq!(pasteboard.writes(), ["copied there"]);
    // The viewer's own write moves this computer's clipboard mark. The next mark read takes
    // that for a copy made here and sends it, which finds it is what was synced and ends
    // unchanged. A receive asked while that send waits would be dropped, so wait it out.
    wait_for("the viewer's own write found unchanged", || {
        logged(&viewer, &["clipboard automatic send unchanged"]) == 1
    });

    viewer.session.app_window_focus_changed(false);
    wait_for("the same text left alone", || {
        logged(&viewer, &["clipboard automatic receive unchanged"]) == 1
    });
    set_host_text(None);
    viewer.session.app_window_focus_changed(false);
    wait_for("a host with no text", || {
        logged(&viewer, &["direction: receive", "status: notext"]) == 1
    });
    assert_eq!(pasteboard.writes(), ["copied there"], "nothing was written");

    set_host_text(Some("copied there later"));
    viewer.session.app_window_focus_changed(false);
    wait_for("the new text", || {
        logged(
            &viewer,
            &[
                "clipboard automatic",
                "direction: receive",
                "status: success",
            ],
        ) == 2
    });
    assert_eq!(pasteboard.writes(), ["copied there", "copied there later"]);
    assert_eq!(
        host.seen.clipboard_writes(),
        ["what was here"],
        "what was written here did not go back"
    );
    assert!(
        viewer.seen.clipboard().is_empty(),
        "the shell hears nothing"
    );
}

/// A session for the desktop is not touched by the focus of a window: only the caller's
/// own send reads this computer's clipboard and sends its text.
#[test]
fn focus_moves_no_text_on_a_session_for_the_desktop() {
    let host = app_host();
    let pasteboard = Pasteboard::holding("text");
    let (desktop, _settings) = join_for(&host, None, Some(pasteboard.clone()), false);
    desktop.seen.wait_for_state(PRESENTING);
    desktop.session.app_window_focus_changed(true);
    desktop.session.app_window_focus_changed(false);
    send_once_it_starts(&desktop);
    wait_for("the send's end", || desktop.seen.clipboard().len() == 2);
    assert_eq!((pasteboard.reads(), pasteboard.writes().len()), (1, 0));
    assert_eq!(host.seen.clipboard_writes(), ["text"]);
}

/// An application's window whose shell has no clipboard to offer is not told that anything
/// failed when its focus changes.
#[test]
fn focus_tells_a_window_without_a_clipboard_nothing() {
    let host = app_host();
    let (bare, _settings) = join_for(&host, Some("com.apple.TextEdit"), None, true);
    bare.seen.wait_for_state(PRESENTING);
    bare.session.app_window_focus_changed(true);
    bare.session.app_window_focus_changed(false);
    // Asks are answered in order, so the person's own, refused, comes after the others.
    bare.session.clipboard_send();
    let failed = ended(ClipboardDirection::Send, ClipboardStatus::Failed, 0);
    wait_for("the send's refusal", || bare.seen.clipboard() == [failed]);
    assert_eq!(bare.session.state(), PRESENTING);
}

// ---- copy, cut and paste --------------------------------------------------------------

/// The host's primary modifier: the test host is this computer's platform, so its paste is
/// Command-V on a Mac and Control-V elsewhere. The viewer is the same platform, so no swap.
const PRIMARY: u16 = if cfg!(target_os = "macos") {
    0xe3
} else {
    0xe0
};
const V: u16 = 0x19;
const A: u16 = 0x04;

/// Joins `host` from a shell that offers `pasteboard` and keeps `saved` as its settings.
fn join_saving(
    host: &Host,
    pasteboard: Arc<Pasteboard>,
    saved: rdx_devices::settings::ViewerSettings,
) -> (Viewer, super::Root) {
    let root = super::Root::new("viewer");
    super::pair(&root, host.route);
    let settings = super::Root::new("settings");
    rdx_devices::settings::save(&settings.0, &saved).unwrap();
    let shell = super::Shell {
        root: root.0.to_str().unwrap().to_owned(),
        lines: Arc::default(),
        has_interface: std::sync::atomic::AtomicBool::new(true),
        observation: None,
        clipboard: Some(pasteboard),
        settings: Some(settings.0.to_str().unwrap().to_owned()),
        is_metered: AtomicBool::new(false),
    };
    let viewer = Viewer::start_with(root, host, shell, StartOptions::default(), |_| {});
    (viewer, settings)
}

fn controlling(viewer: &Viewer) {
    viewer.seen.wait_for_state(PRESENTING);
    let controlling = Some(InputState::Controlling);
    wait_for("a lease", || {
        viewer.seen.input().last().copied() == controlling
    });
}

fn at_host(host: &Host, usage: u16, transition: KeyTransition) -> bool {
    let key = rdx_input::PhysicalKey::new(usage).unwrap();
    let wanted = rdx_input::Action::Key { key, transition };
    host.seen.actions().contains(&wanted)
}

fn press(viewer: &Viewer, usage: u16) {
    viewer.session.key(usage, KeyTransition::Down);
    viewer.session.key(usage, KeyTransition::Up);
}

fn paste(viewer: &Viewer) {
    viewer.session.key(PRIMARY, KeyTransition::Down);
    press(viewer, V);
    viewer.session.key(PRIMARY, KeyTransition::Up);
}

fn dropped_notices(viewer: &Viewer) -> usize {
    let dropped = ClipboardEvent::KeysNotice {
        notice: ClipboardNotice::PasteDropped,
    };
    viewer
        .seen
        .clipboard()
        .iter()
        .filter(|event| **event == dropped)
        .count()
}

/// Sync turned on in a session whose host settled no clipboard: there is nothing to move
/// the text and nothing to answer a held paste, so the paste key goes to the host at once
/// instead of being dropped a second later.
#[test]
fn sync_turned_on_on_a_session_without_a_clipboard_holds_no_paste() {
    let mut options = HostOptions::default();
    options
        .features
        .retain(|name| *name != rdx_session::FEATURE_CLIPBOARD);
    let host = Host::start(options);
    let viewer = Viewer::join_having(&host, Pasteboard::holding("text"));
    controlling(&viewer);
    viewer.session.set_clipboard_sync(true);
    paste(&viewer);
    wait_for("V at the host", || at_host(&host, V, KeyTransition::Down));
}

/// A shell that keeps no settings, as the phone, does not sync: a paste reaches the host
/// without this computer's clipboard being read for it, and only the caller's sends read it.
#[test]
fn a_shell_without_settings_does_not_sync_and_sends_a_paste_as_keys() {
    let host = Host::start(HostOptions::default());
    let pasteboard = Pasteboard::holding("text");
    let viewer = Viewer::join_having(&host, pasteboard.clone());
    controlling(&viewer);
    assert!(!viewer.session.clipboard_sync());
    // The host says that it takes part a moment after it let the viewer in.
    let at = send_once_it_starts(&viewer);
    wait_for("the send's end", || viewer.seen.clipboard().len() == at + 2);

    paste(&viewer);
    wait_for("V at the host", || at_host(&host, V, KeyTransition::Down));
    let at = viewer.seen.clipboard().len();
    viewer.session.clipboard_send();
    wait_for("the second send's end", || {
        viewer.seen.clipboard().len() >= at + 2
    });
    assert_eq!(pasteboard.reads(), 2, "the paste read the clipboard");
}

/// A session whose saved setting syncs sends this computer's text as it begins, without a
/// word to the shell and without asking the platform for access, and a paste waits until
/// what was copied here since is written on the host: a copy here that is still being read
/// holds the paste behind it.
#[test]
fn a_session_that_syncs_holds_a_paste_until_the_text_copied_here_is_on_the_host() {
    let host = Host::start(HostOptions::default());
    let pasteboard = Pasteboard::holding("pasted fixture");
    let saved = rdx_devices::settings::ViewerSettings {
        clipboard_sync: true,
        ..Default::default()
    };
    let (viewer, _settings) = join_saving(&host, pasteboard.clone(), saved);
    controlling(&viewer);
    assert!(viewer.session.clipboard_sync());
    wait_for("the text at the host", || {
        host.seen.clipboard_writes() == ["pasted fixture"]
    });
    assert_eq!(viewer.seen.clipboard(), [], "the shell is told nothing");

    pasteboard.hold_reads(true);
    *pasteboard.text.lock().unwrap() = Some("copied here".to_owned());
    wait_for("the copy's read", || pasteboard.reads() == 2);
    paste(&viewer);
    // Two turns of the sync's schedule after the paste: a paste let go would be on its way.
    let marks = pasteboard.marks();
    wait_for("two more turns", || pasteboard.marks() >= marks + 2);
    assert!(
        !at_host(&host, V, KeyTransition::Down),
        "the paste went ahead of its text"
    );
    pasteboard.hold_reads(false);
    wait_for("V at the host", || at_host(&host, V, KeyTransition::Down));
    assert_eq!(
        host.seen.clipboard_writes(),
        ["pasted fixture", "copied here"]
    );
    assert_eq!(pasteboard.accesses.load(Ordering::Acquire), 0);
    assert_eq!(dropped_notices(&viewer), 0);
}

/// A host that can say whether its clipboard changed is asked so on a schedule, and what was
/// copied there is written here once, without a word to the shell; it does not go back to
/// the host as a change of this computer's clipboard.
#[test]
fn a_session_that_syncs_brings_what_was_copied_on_the_host_here_once() {
    let mut options = HostOptions::default();
    options.features.push(rdx_session::FEATURE_CLIPBOARD_KEYS);
    let host = Host::start(options);
    let pasteboard = Pasteboard::holding("here first");
    let saved = rdx_devices::settings::ViewerSettings {
        clipboard_sync: true,
        ..Default::default()
    };
    let (viewer, _settings) = join_saving(&host, pasteboard.clone(), saved);
    viewer.seen.wait_for_state(PRESENTING);
    wait_for("this computer's text at the host", || {
        host.seen.clipboard_writes() == ["here first"]
    });

    *host.seen.clipboard_text.lock().unwrap() = Some("copied on the host".to_owned());
    wait_for("the host's text here", || {
        pasteboard.writes() == ["copied on the host"]
    });
    // Three more turns of the schedule, each of which asks the host again.
    let marks = pasteboard.marks();
    wait_for("three more turns", || pasteboard.marks() >= marks + 3);
    assert_eq!(pasteboard.writes(), ["copied on the host"], "written once");
    assert_eq!(
        host.seen.clipboard_writes(),
        ["here first"],
        "nothing went back"
    );
    assert_eq!(viewer.seen.clipboard(), [], "the shell is told nothing");
}

/// Turning sync off stops it at once: what is copied here afterwards stays here, and a
/// paste goes to the host without waiting for anything. A turn of the schedule that was
/// under way as sync went off is the last.
#[test]
fn sync_turned_off_in_a_session_moves_nothing_more() {
    let host = Host::start(HostOptions::default());
    let pasteboard = Pasteboard::holding("before");
    let saved = rdx_devices::settings::ViewerSettings {
        clipboard_sync: true,
        ..Default::default()
    };
    let (viewer, _settings) = join_saving(&host, pasteboard.clone(), saved);
    controlling(&viewer);
    wait_for("the text at the host", || {
        host.seen.clipboard_writes() == ["before"]
    });
    // Sync goes off while a turn of the schedule is held under way, so that turn is counted
    // before the switch. No turn starts while one is out, and the switch is asked before the
    // held one is let go, so the session thread takes the switch before any later turn. Let
    // go before the copy, the held turn finds the mark it saw before and moves nothing.
    pasteboard.hold_marks(true);
    let marks = pasteboard.marks();
    wait_for("a turn held under way", || pasteboard.marks() > marks);
    viewer.session.set_clipboard_sync(false);
    let marks_when_off = pasteboard.marks();
    pasteboard.hold_marks(false);
    assert!(!viewer.session.clipboard_sync());
    *pasteboard.text.lock().unwrap() = Some("after".to_owned());
    paste(&viewer);
    wait_for("V at the host", || at_host(&host, V, KeyTransition::Down));
    // An action asked afterwards ends after anything the paste or the copy could have set
    // going, and a receive reads nothing here.
    let at = viewer.seen.clipboard().len();
    viewer.session.clipboard_receive();
    wait_for("the receive's end", || {
        viewer.seen.clipboard().len() >= at + 2
    });
    assert_eq!(
        pasteboard.reads(),
        1,
        "nothing read this computer's clipboard again"
    );
    assert_eq!(
        pasteboard.marks(),
        marks_when_off,
        "no turn of the schedule"
    );
    assert_eq!(host.seen.clipboard_writes(), ["before"]);
}

/// A paste whose text cannot move is not sent, and the shell is told so once for each
/// such paste: neither said twice for one paste, nor left unsaid for the next.
#[test]
fn a_paste_whose_text_cannot_move_is_dropped_and_said_once_for_each() {
    let host = Host::start(HostOptions::default());
    let too_large = "x".repeat(rdx_session::clipboard::MAX_TEXT_BYTES + 1);
    let viewer = Viewer::join_having(&host, Pasteboard::holding(&too_large));
    controlling(&viewer);
    let at = send_once_it_starts(&viewer);
    wait_for("the send's end", || viewer.seen.clipboard().len() == at + 2);
    viewer.session.set_clipboard_sync(true);

    paste(&viewer);
    wait_for("the first drop said", || dropped_notices(&viewer) == 1);
    press(&viewer, A);
    wait_for("A at the host", || at_host(&host, A, KeyTransition::Down));
    assert!(
        !at_host(&host, V, KeyTransition::Down),
        "the paste was sent"
    );
    assert_eq!(dropped_notices(&viewer), 1, "one drop said once");

    paste(&viewer);
    wait_for("the second drop said", || dropped_notices(&viewer) == 2);
    assert!(!at_host(&host, V, KeyTransition::Down));
}

/// No shell's clipboard writes a picture yet, so no session asks the host for pictures.
#[test]
fn a_session_does_not_ask_for_pictures() {
    let mut options = HostOptions::default();
    options.features.push(rdx_session::FEATURE_CLIPBOARD_IMAGES);
    let host = Host::start(options);
    let saved = rdx_devices::settings::ViewerSettings::default();
    let (viewer, _settings) = join_saving(&host, Pasteboard::holding("text"), saved);
    viewer.seen.wait_for_state(PRESENTING);
    let settled = viewer.session.features();
    let asked = settled
        .iter()
        .any(|name| name == rdx_session::FEATURE_CLIPBOARD_IMAGES);
    assert!(!asked, "{settled:?}");
}
