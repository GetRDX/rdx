//! The path of a session's peer, kept for whoever shows it (the Tailscale integration design,
//! §4.6).
//!
//! A caller may ask for it as often as it likes, also every few milliseconds, and on any
//! thread: the call takes a lock, copies out the last answer and, when the answer is due,
//! spawns one task, and waits for nothing. The question itself runs as that task on the
//! runtime the session was made on, so on a current-thread runtime it takes its turns on the
//! session's own thread, between that thread's other work; it is cut off at [`DEADLINE`]. The
//! reading of the answer runs on the blocking pool (`LocalTailscale::path`). At most one
//! question is in flight. The next one is [`REFRESH`] after the last ended, except that a
//! path that is not direct is asked for after [`RETRY`] while it may be settling: for
//! [`SETTLE`] from the reader's first question, and again from an answer that is not direct
//! after one that was. A Tailscale that is slow or silent costs that one question.
//!
//! Cost, where the command is asked (most machines): one run of `tailscale status` per
//! question. A session that is direct costs one in thirty seconds. One that stays relayed
//! costs one every three seconds for its first thirty, and one in thirty seconds after that;
//! each fall back from direct costs ten more. Nothing is asked while nobody asks for the path.
//!
//! Nothing ticks for a session: the design reads the path "on a tick" too, and this is not
//! done. A path that goes from relayed to direct is found within [`RETRY`] while it settles
//! and within [`REFRESH`] otherwise.

use super::{PeerPath, Route, DEADLINE};
use crate::{tailscale::Authority, NodeId};
use std::{
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};
use tokio::{
    runtime::Handle,
    time::{timeout, Instant},
};

/// The least time between two questions about one session's peer.
pub(crate) const REFRESH: Duration = Duration::from_secs(30);

/// The least time before a path that is not direct, and may still be settling, is asked for
/// again. A path usually goes from relayed to direct in the first seconds of a session, and
/// nothing ticks to say so.
pub(crate) const RETRY: Duration = Duration::from_secs(3);

/// How long a path may be settling: from the reader's first question, and from an answer
/// that is not direct after one that was, a path that is not direct is asked for again after
/// [`RETRY`]. Outside it every path waits [`REFRESH`], so a session that stays relayed costs
/// a question in thirty seconds like any other.
pub(crate) const SETTLE: Duration = Duration::from_secs(30);

/// How old a path may be and still be said to be how the peer is reached. A path is read
/// again only when somebody asks for it, so one that nobody asked for in a while is not
/// current.
const FRESH: Duration = Duration::from_secs(2 * 30);

#[derive(Default)]
struct Read {
    /// When the last question ended, and what it found: None where it got no answer.
    last: Option<(Instant, Option<PeerPath>)>,
    /// Whether a question is in flight.
    is_asking: bool,
    /// Since when the path may be settling: the reader's first question, or the last answer
    /// that was not direct after one that was. None before the first question.
    settling_since: Option<Instant>,
    dirty: bool,
    last_polled: Option<Instant>,
}

pub(crate) struct PathReader {
    authority: Authority,
    node: NodeId,
    runtime: Handle,
    read: Arc<Mutex<Read>>,
    watch_task: tokio::task::AbortHandle,
}

impl Drop for PathReader {
    fn drop(&mut self) {
        self.watch_task.abort();
    }
}

impl PathReader {
    /// A reader of `node`'s path, asking on the runtime the caller is on. None where the
    /// caller is on none, since nothing could ask.
    pub(crate) fn new(authority: Authority, node: NodeId) -> Option<Self> {
        let runtime = Handle::try_current().ok()?;
        let read: Arc<Mutex<Read>> = Arc::default();
        let mut changes = authority.changes();
        let watch_authority = authority.clone();
        let watch_node = node.clone();
        let watch_read = Arc::clone(&read);
        let watch_runtime = runtime.clone();
        let watch_task = runtime
            .spawn(async move {
                loop {
                    changes.changed().await;
                    let now = Instant::now();
                    let should_ask = {
                        let mut state = watch_read.lock().unwrap_or_else(PoisonError::into_inner);
                        let is_active = state
                            .last_polled
                            .is_some_and(|polled| now.duration_since(polled) < FRESH);
                        if is_active && !state.is_asking {
                            state.is_asking = true;
                            state.dirty = false;
                            state.settling_since.get_or_insert(now);
                            true
                        } else {
                            state.dirty = true;
                            false
                        }
                    };
                    if should_ask {
                        spawn_ask(
                            &watch_runtime,
                            watch_authority.clone(),
                            watch_node.clone(),
                            Arc::clone(&watch_read),
                        );
                    }
                }
            })
            .abort_handle();
        Some(Self {
            authority,
            node,
            runtime,
            read,
            watch_task,
        })
    }

    /// The path as it was last read, when that was recently, and None otherwise: before the
    /// first answer, where the last question got none, and when nobody asked for a while.
    /// A path that is due is asked for in the background, and the one before it is shown
    /// until the question ends. So the first call finds nothing and starts the question:
    /// whoever wants the path keeps asking, as a display does, and a caller that asks once,
    /// or less than once a minute, never sees it.
    pub(crate) fn latest(&self) -> Option<PeerPath> {
        let now = Instant::now();
        let (shown, is_due) = {
            let mut read = self.read.lock().unwrap_or_else(PoisonError::into_inner);
            read.last_polled = Some(now);
            let is_due = !read.is_asking && (read.dirty || read.is_due(now));
            read.is_asking |= is_due;
            if is_due {
                read.dirty = false;
                read.settling_since.get_or_insert(now);
            }
            let shown = read
                .last
                .as_ref()
                .filter(|(at, _)| now.duration_since(*at) < FRESH)
                .and_then(|(_, path)| path.clone());
            (shown, is_due)
        };
        // Not under the lock: a runtime that has ended drops the task inside `spawn`, on this
        // thread, and that takes the lock to say the question is over.
        if is_due {
            self.ask();
        }
        shown
    }

    fn ask(&self) {
        spawn_ask(
            &self.runtime,
            self.authority.clone(),
            self.node.clone(),
            Arc::clone(&self.read),
        );
    }
}

fn spawn_ask(runtime: &Handle, authority: Authority, node: NodeId, read: Arc<Mutex<Read>>) {
    let asking = Asking { read, found: None };
    runtime.spawn(async move {
        let found = timeout(DEADLINE, authority.path(&node)).await;
        asking.end(found.ok().and_then(Result::ok));
    });
}

impl Read {
    /// Whether the last question is old enough for the next. A path that is not direct is
    /// asked for again after [`RETRY`] while it may be settling ([`SETTLE`]), as it often is
    /// in a session's first seconds and when it has just fallen back. Every other wait is
    /// [`REFRESH`], so that a session that stays relayed costs one question in thirty seconds.
    fn is_due(&self, now: Instant) -> bool {
        let Some((at, path)) = &self.last else {
            return true;
        };
        let is_settling = self
            .settling_since
            .is_some_and(|since| now.duration_since(since) < SETTLE);
        let wait = if is_direct(path) || !is_settling {
            REFRESH
        } else {
            RETRY
        };
        now.duration_since(*at) >= wait
    }
}

fn is_direct(path: &Option<PeerPath>) -> bool {
    path.as_ref()
        .is_some_and(|path| path.route == Route::Direct)
}

/// A question in flight. However it ends, also when its task is dropped unrun because the
/// runtime is gone or panics on the way, the reader is no longer waiting for it and the next
/// question is a whole [`RETRY`] away at the soonest.
struct Asking {
    read: Arc<Mutex<Read>>,
    found: Option<PeerPath>,
}

impl Asking {
    /// The question ended with `found`. The reader hears of it as it does of any end.
    fn end(mut self, found: Option<PeerPath>) {
        self.found = found;
    }
}

impl Drop for Asking {
    fn drop(&mut self) {
        let mut read = self.read.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        let has_fallen_back =
            read.last.as_ref().is_some_and(|(_, was)| is_direct(was)) && !is_direct(&self.found);
        if has_fallen_back {
            read.settling_since = Some(now);
        }
        read.last = Some((now, self.found.take()));
        read.is_asking = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        tailscale::local::Subject,
        tailscale::local::{Answer, Asked, Changes, LocalTailscale, NoAnswer, Peers, Proto},
    };
    use std::{
        collections::VecDeque,
        sync::atomic::{AtomicUsize, Ordering},
    };
    use tokio::time::sleep;

    /// A local Tailscale that answers only the question about a path, with the answers it
    /// was given in turn, and counts how often it was asked. One that was given none hangs.
    struct Counting {
        asked: AtomicUsize,
        answers: Mutex<VecDeque<Result<PeerPath, NoAnswer>>>,
    }

    impl LocalTailscale for Counting {
        fn status(&self, _: Peers) -> Asked<'_, Answer> {
            Box::pin(async { Err(NoAnswer::DaemonUnavailable) })
        }
        fn whois(&self, _: Proto, _: Subject) -> Asked<'_, Answer> {
            Box::pin(async { Err(NoAnswer::DaemonUnavailable) })
        }
        fn path<'a>(&'a self, _: &'a NodeId) -> Asked<'a, PeerPath> {
            self.asked.fetch_add(1, Ordering::SeqCst);
            let next = self.answers.lock().unwrap().pop_front();
            Box::pin(async move {
                match next {
                    Some(answer) => answer,
                    None => std::future::pending().await,
                }
            })
        }
        fn changes(&self) -> Changes {
            Changes::none()
        }
    }

    fn direct() -> PeerPath {
        PeerPath {
            route: Route::Direct,
            last_handshake: None,
            online: true,
        }
    }

    fn reader(answers: Vec<Result<PeerPath, NoAnswer>>) -> (PathReader, Arc<Counting>) {
        let stand_in = Arc::new(Counting {
            asked: AtomicUsize::new(0),
            answers: Mutex::new(answers.into()),
        });
        let node = NodeId::try_from("peer-fixture".to_owned()).unwrap();
        let reader = PathReader::new(Authority::asking(stand_in.clone()), node).unwrap();
        (reader, stand_in)
    }

    /// Lets the question that was started run to its end.
    async fn settle() {
        sleep(Duration::from_millis(10)).await;
    }

    fn asked(stand_in: &Counting) -> usize {
        stand_in.asked.load(Ordering::SeqCst)
    }

    /// Whoever shows the path reads it every 250 ms. The local Tailscale is asked once in
    /// thirty seconds however often that is, and a path that is due is asked for while the
    /// one before it is still shown.
    #[tokio::test(start_paused = true)]
    async fn the_local_tailscale_is_asked_once_in_thirty_seconds_however_often_the_path_is_read() {
        let (reader, stand_in) = reader(vec![Ok(direct()), Ok(direct())]);
        assert_eq!(reader.latest(), None, "nothing was read yet");
        settle().await;
        for _ in 0..100 {
            assert_eq!(reader.latest(), Some(direct()));
            sleep(Duration::from_millis(250)).await;
        }
        assert_eq!(asked(&stand_in), 1);
        sleep(REFRESH).await;
        assert_eq!(reader.latest(), Some(direct()), "the one before is shown");
        settle().await;
        assert_eq!(asked(&stand_in), 2);
    }

    /// What is shown is true of the last question: where it got no answer, the path
    /// before it is not shown, and one that nobody asked for in a while is not current.
    #[tokio::test(start_paused = true)]
    async fn a_path_is_shown_only_while_the_last_question_found_it_recently() {
        let (reader, stand_in) = reader(vec![
            Ok(direct()),
            Err(NoAnswer::DaemonUnavailable),
            Ok(direct()),
            Ok(direct()),
        ]);
        reader.latest();
        settle().await;
        assert_eq!(reader.latest(), Some(direct()));
        sleep(REFRESH).await;
        reader.latest();
        settle().await;
        assert_eq!(reader.latest(), None, "the question got no answer");
        sleep(RETRY).await;
        reader.latest();
        settle().await;
        assert_eq!(reader.latest(), Some(direct()));
        sleep(FRESH + Duration::from_secs(1)).await;
        assert_eq!(reader.latest(), None, "nobody asked for a long while");
        settle().await;
        assert_eq!(reader.latest(), Some(direct()));
        assert_eq!(asked(&stand_in), 4);
    }

    /// A Tailscale that never answers costs one question in flight, which is given up at
    /// the deadline, and is asked again after the retry time.
    #[tokio::test(start_paused = true)]
    async fn a_question_that_is_never_answered_is_given_up_and_asked_again_later() {
        let (reader, stand_in) = reader(Vec::new());
        assert_eq!(reader.latest(), None);
        sleep(DEADLINE / 2).await;
        assert_eq!(reader.latest(), None);
        assert_eq!(asked(&stand_in), 1, "one question in flight at a time");
        sleep(DEADLINE).await;
        assert_eq!(reader.latest(), None);
        assert_eq!(asked(&stand_in), 1, "not before the retry time");
        sleep(RETRY).await;
        assert_eq!(reader.latest(), None);
        settle().await;
        assert_eq!(asked(&stand_in), 2);
    }

    fn relayed() -> PeerPath {
        PeerPath {
            route: Route::Relayed { region: None },
            last_handshake: None,
            online: true,
        }
    }

    /// A session usually starts relayed and goes direct within seconds, and nothing ticks to
    /// say so. A path that is not direct is asked for again after three seconds; once it is
    /// direct, after thirty.
    #[tokio::test(start_paused = true)]
    async fn a_path_that_is_not_direct_is_read_again_after_three_seconds_and_a_direct_one_after_thirty(
    ) {
        let (reader, stand_in) = reader(vec![Ok(relayed()), Ok(direct()), Ok(direct())]);
        reader.latest();
        settle().await;
        assert_eq!(reader.latest(), Some(relayed()));
        sleep(RETRY - Duration::from_secs(1)).await;
        assert_eq!(reader.latest(), Some(relayed()));
        assert_eq!(asked(&stand_in), 1, "not before three seconds");
        sleep(Duration::from_secs(1)).await;
        assert_eq!(reader.latest(), Some(relayed()), "the one before is shown");
        settle().await;
        assert_eq!(reader.latest(), Some(direct()));
        assert_eq!(asked(&stand_in), 2);
        sleep(REFRESH - Duration::from_secs(1)).await;
        assert_eq!(reader.latest(), Some(direct()));
        assert_eq!(asked(&stand_in), 2, "a direct path waits thirty seconds");
        sleep(Duration::from_secs(2)).await;
        reader.latest();
        settle().await;
        assert_eq!(asked(&stand_in), 3);
    }

    /// Polls the reader every 250 ms, as a display does, until `seconds` have passed since
    /// `began`.
    async fn show_until(reader: &PathReader, began: Instant, seconds: u64) {
        while began.elapsed() < Duration::from_secs(seconds) {
            reader.latest();
            sleep(Duration::from_millis(250)).await;
        }
    }

    /// The quick retry is for a path that may still be settling, and costs a process a
    /// question where the command is asked. A session that stays relayed is asked every three
    /// seconds for its first thirty, and every thirty seconds after that.
    #[tokio::test(start_paused = true)]
    async fn a_path_that_stays_relayed_is_asked_every_three_seconds_for_thirty_and_then_every_thirty(
    ) {
        let (reader, stand_in) = reader(vec![Ok(relayed()); 40]);
        let began = Instant::now();
        show_until(&reader, began, 30).await;
        let in_window = asked(&stand_in);
        assert!((9..=11).contains(&in_window), "{in_window}");
        show_until(&reader, began, 55).await;
        assert_eq!(
            asked(&stand_in),
            in_window,
            "none until thirty after the last"
        );
        show_until(&reader, began, 60).await;
        assert_eq!(asked(&stand_in), in_window + 1);
    }

    /// A path that was direct and falls back may recover, so it gets the quick retry for
    /// thirty seconds from the answer that shows it, and not longer.
    #[tokio::test(start_paused = true)]
    async fn a_path_that_falls_back_from_direct_is_asked_quickly_for_thirty_seconds_again() {
        let mut answers = vec![Ok(direct()), Ok(direct())];
        answers.extend(vec![Ok(relayed()); 40]);
        let (reader, stand_in) = reader(answers);
        let began = Instant::now();
        show_until(&reader, began, 29).await;
        assert_eq!(asked(&stand_in), 1, "direct waits thirty seconds");
        show_until(&reader, began, 40).await;
        assert_eq!(asked(&stand_in), 2, "the second answer is direct too");
        show_until(&reader, began, 61).await;
        // The third answer, at about sixty seconds, is the first not direct.
        assert_eq!(asked(&stand_in), 3);
        show_until(&reader, began, 64).await;
        assert_eq!(asked(&stand_in), 4, "quick again after a fall back");
        show_until(&reader, began, 91).await;
        let in_window = asked(&stand_in);
        assert!((11..=13).contains(&in_window), "{in_window}");
        show_until(&reader, began, 115).await;
        assert_eq!(asked(&stand_in), in_window, "the window is over");
    }

    /// A session outlives the runtime it was made on, and whoever shows the path may be a
    /// thread that is none of the runtime's. Asking for the path then ends at once: the
    /// question cannot run and is not waited for.
    #[test]
    fn asking_for_the_path_of_a_session_whose_runtime_has_ended_returns() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let (reader, stand_in) = runtime.block_on(async { reader(Vec::new()) });
        drop(runtime);
        let (done, hears) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let shown = (reader.latest(), reader.latest());
            let _ = done.send(shown);
        });
        let shown = hears.recv_timeout(Duration::from_secs(5));
        assert_eq!(shown, Ok((None, None)), "latest() did not return");
        assert_eq!(asked(&stand_in), 0);
    }

    struct Ticking {
        asked: AtomicUsize,
        answers: Mutex<VecDeque<Result<PeerPath, NoAnswer>>>,
        ticks: Mutex<Option<tokio::sync::mpsc::Receiver<()>>>,
    }

    impl LocalTailscale for Ticking {
        fn status(&self, _: Peers) -> Asked<'_, Answer> {
            Box::pin(async { Err(NoAnswer::DaemonUnavailable) })
        }
        fn whois(&self, _: Proto, _: Subject) -> Asked<'_, Answer> {
            Box::pin(async { Err(NoAnswer::DaemonUnavailable) })
        }
        fn path<'a>(&'a self, _: &'a NodeId) -> Asked<'a, PeerPath> {
            self.asked.fetch_add(1, Ordering::SeqCst);
            let next = self.answers.lock().unwrap().pop_front();
            Box::pin(async move {
                match next {
                    Some(answer) => answer,
                    None => std::future::pending().await,
                }
            })
        }
        fn changes(&self) -> Changes {
            match self.ticks.lock().unwrap().take() {
                Some(rx) => Changes::new(rx),
                None => Changes::none(),
            }
        }
    }

    fn peer_relay() -> PeerPath {
        PeerPath {
            route: Route::PeerRelay,
            last_handshake: None,
            online: true,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn bus_ticks_trigger_instant_direct_peer_relay_derp_updates_before_backstop() {
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        let stand_in = Arc::new(Ticking {
            asked: AtomicUsize::new(0),
            answers: Mutex::new(
                vec![Ok(direct()), Ok(peer_relay()), Ok(relayed()), Ok(direct())].into(),
            ),
            ticks: Mutex::new(Some(rx)),
        });
        let node = NodeId::try_from("peer-bus".to_owned()).unwrap();
        let reader = PathReader::new(Authority::asking(stand_in.clone()), node).unwrap();

        assert_eq!(reader.latest(), None);
        settle().await;
        assert_eq!(reader.latest(), Some(direct()));
        assert_eq!(stand_in.asked.load(Ordering::SeqCst), 1);

        sleep(Duration::from_secs(2)).await;
        tx.try_send(()).unwrap();
        settle().await;
        assert_eq!(reader.latest(), Some(peer_relay()));
        assert_eq!(stand_in.asked.load(Ordering::SeqCst), 2);

        sleep(Duration::from_secs(2)).await;
        tx.try_send(()).unwrap();
        settle().await;
        assert_eq!(reader.latest(), Some(relayed()));
        assert_eq!(stand_in.asked.load(Ordering::SeqCst), 3);

        sleep(Duration::from_secs(2)).await;
        tx.try_send(()).unwrap();
        settle().await;
        assert_eq!(reader.latest(), Some(direct()));
        assert_eq!(stand_in.asked.load(Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn path_reader_with_api_tailscale_prefers_peer_by_id_on_bus_tick() {
        use crate::tailscale::api::{
            stand_in::{ok, StandIn, Step},
            ApiTailscale,
        };

        let is_direct_now = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = Arc::clone(&is_direct_now);
        let server = StandIn::start(move |question| {
            if question.target.starts_with("/localapi/v0/watch-ipn-bus") {
                let head = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n";
                let body = b"{\"PeerState\":{}}\n";
                let chunk = [format!("{:x}\r\n", body.len()).as_bytes(), body, b"\r\n"].concat();
                return vec![
                    Step::Send(head.to_vec()),
                    Step::Hold,
                    Step::Send(chunk),
                    Step::Hold,
                ];
            }
            if question.target == "/localapi/v0/peer-by-id?id=peer-o1" {
                let json = if flag.load(Ordering::SeqCst) {
                    r#"{"ID":"peer-o1","Online":true,"Active":true,"CurAddr":"192.0.2.8:41641"}"#
                } else {
                    r#"{"ID":"peer-o1","Online":true,"Active":true,"PeerRelay":"192.0.2.9:40000:1"}"#
                };
                return vec![Step::Send(ok(json.as_bytes()))];
            }
            panic!("unexpected request: {}", question.target);
        });

        let api = Arc::new(ApiTailscale::new(server.connector(None)));
        let node = NodeId::try_from("peer-o1".to_owned()).unwrap();
        let reader = PathReader::new(Authority::asking(api), node).unwrap();

        server.asked(1).await;
        assert_eq!(reader.latest(), None);
        server.served(1).await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while reader.latest() != Some(peer_relay()) {
            assert!(tokio::time::Instant::now() < deadline);
            sleep(Duration::from_millis(10)).await;
        }

        is_direct_now.store(true, Ordering::SeqCst);
        server.release(1);
        server.served(2).await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while reader.latest() != Some(direct()) {
            assert!(tokio::time::Instant::now() < deadline);
            sleep(Duration::from_millis(10)).await;
        }
        assert!(server
            .questions()
            .iter()
            .all(|q| !q.target.starts_with("/localapi/v0/status")));
    }
}
