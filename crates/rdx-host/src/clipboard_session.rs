use rdx_clipboard::{ClipboardWorker, Deadline, Operation as NativeOperation, Outcome};
use rdx_session::clipboard::{
    Accepts, ClipboardEngine, ClipboardMessage, Content, Effect, OperationId, Role, Settled, Status,
};
use std::collections::VecDeque;

type Result<T> = std::result::Result<T, &'static str>;

/// How often a `RequestChanged` that waits looks at the clipboard's change mark: the session
/// polls the clipboard far more often than a person copies.
const MARK_EVERY_NS: u64 = 20_000_000;

#[cfg(test)]
pub(crate) trait ClipboardJob: Send {
    fn poll(&mut self) -> Option<Outcome>;
    fn cancel(&self);
    #[cfg(any(
        all(target_os = "macos", feature = "public-session"),
        all(target_os = "windows", feature = "windows-owned-session"),
        all(target_os = "linux", feature = "linux-direct-session")
    ))]
    fn finish(&mut self) -> bool;
}

#[cfg(test)]
impl ClipboardJob for ClipboardWorker {
    fn poll(&mut self) -> Option<Outcome> {
        ClipboardWorker::poll(self)
    }

    fn cancel(&self) {
        ClipboardWorker::cancel(self);
    }

    #[cfg(any(
        all(target_os = "macos", feature = "public-session"),
        all(target_os = "windows", feature = "windows-owned-session"),
        all(target_os = "linux", feature = "linux-direct-session")
    ))]
    fn finish(&mut self) -> bool {
        ClipboardWorker::finish(self)
    }
}

#[cfg(test)]
pub(crate) trait ClipboardAccess: Send {
    fn now_ns(&self) -> u64 {
        Deadline::now_ns()
    }

    fn start(
        &mut self,
        operation: NativeOperation,
        deadline: Deadline,
    ) -> std::io::Result<Box<dyn ClipboardJob>>;

    fn change_mark(&self) -> Option<u64> {
        rdx_clipboard::change_mark()
    }
}

#[cfg(test)]
pub(crate) struct NativeClipboard;

#[cfg(test)]
impl ClipboardAccess for NativeClipboard {
    fn start(
        &mut self,
        operation: NativeOperation,
        deadline: Deadline,
    ) -> std::io::Result<Box<dyn ClipboardJob>> {
        ClipboardWorker::start(operation, deadline)
            .map(|worker| Box::new(worker) as Box<dyn ClipboardJob>)
    }
}

#[cfg(not(test))]
type LocalWorker = ClipboardWorker;
#[cfg(test)]
type LocalWorker = Box<dyn ClipboardJob>;

enum LocalOperation {
    Read {
        id: OperationId,
        worker: LocalWorker,
    },
    Write {
        id: OperationId,
        worker: LocalWorker,
    },
}

pub struct HostClipboard {
    engine: ClipboardEngine,
    pending: VecDeque<ClipboardMessage>,
    local: Option<LocalOperation>,
    /// The clipboard's change mark when this session last read or wrote it, or when it
    /// began: a `RequestChanged` reads only once the mark moved from it.
    mark: Option<u64>,
    /// When a waiting `RequestChanged` next looks at the mark.
    next_mark_ns: u64,
    #[cfg(test)]
    access: Box<dyn ClipboardAccess>,
    #[cfg(any(
        all(target_os = "macos", feature = "public-session"),
        all(target_os = "windows", feature = "windows-owned-session"),
        all(target_os = "linux", feature = "linux-direct-session")
    ))]
    cleanup_confirmed: bool,
}

impl HostClipboard {
    fn now_ns(&self) -> u64 {
        #[cfg(test)]
        {
            self.access.now_ns()
        }
        #[cfg(not(test))]
        {
            Deadline::now_ns()
        }
    }

    pub fn new() -> Self {
        Self {
            engine: ClipboardEngine::new(Role::Host, Settled::TEXT),
            pending: VecDeque::new(),
            local: None,
            mark: None,
            next_mark_ns: 0,
            #[cfg(test)]
            access: Box::new(NativeClipboard),
            #[cfg(any(
                all(target_os = "macos", feature = "public-session"),
                all(target_os = "windows", feature = "windows-owned-session"),
                all(target_os = "linux", feature = "linux-direct-session")
            ))]
            cleanup_confirmed: true,
        }
    }

    #[cfg(all(
        test,
        any(
            target_os = "macos",
            all(target_os = "linux", feature = "linux-direct-session")
        ),
        feature = "public-session"
    ))]
    pub(crate) fn with_access(access: Box<dyn ClipboardAccess>) -> Self {
        Self {
            engine: ClipboardEngine::new(Role::Host, Settled::TEXT),
            pending: VecDeque::new(),
            local: None,
            mark: None,
            next_mark_ns: 0,
            access,
            #[cfg(any(
                all(target_os = "macos", feature = "public-session"),
                all(target_os = "windows", feature = "windows-owned-session"),
                all(target_os = "linux", feature = "linux-direct-session")
            ))]
            cleanup_confirmed: true,
        }
    }

    /// The clipboard of a session that settled `settled`: under `clipboard-keys` the viewer
    /// may ask whether the clipboard changed. Before the session is connected only.
    #[cfg(any(
        all(target_os = "macos", feature = "public-session"),
        all(target_os = "windows", feature = "windows-owned-session"),
        all(target_os = "linux", feature = "linux-direct-session")
    ))]
    pub fn settled(mut self, settled: Settled) -> Self {
        self.engine = ClipboardEngine::new(Role::Host, settled);
        self
    }

    fn change_mark(&self) -> Option<u64> {
        #[cfg(test)]
        {
            self.access.change_mark()
        }
        #[cfg(not(test))]
        {
            rdx_clipboard::change_mark()
        }
    }

    pub fn connection_changed(&mut self, connected: bool) {
        if !connected {
            self.pending.clear();
        } else {
            // What the clipboard held before the session is not news to its viewer.
            self.mark = self.change_mark();
        }
        let effects = self.engine.set_connected(connected);
        if self.apply(effects).is_err() {
            self.cancel();
        }
    }

    pub fn receive(&mut self, message: ClipboardMessage) -> Result<()> {
        let was_watching = self.engine.watching();
        let effects = self
            .engine
            .on_message(message, self.now_ns())
            .map_err(|_| "clipboard_protocol")?;
        self.apply(effects)?;
        // A `RequestChanged` looks at the mark as it arrives: one that waits for nothing
        // would otherwise run out at the next tick before the mark was compared.
        if !was_watching && self.engine.watching() {
            self.watch(self.now_ns())?;
        }
        Ok(())
    }

    /// While a `RequestChanged` waits: whether the mark moved since this session last read
    /// or wrote the clipboard. A clipboard with no mark cannot tell, which answers Unchanged
    /// and reads nothing.
    fn watch(&mut self, now_ns: u64) -> Result<()> {
        self.next_mark_ns = now_ns.saturating_add(MARK_EVERY_NS);
        let mark = self.change_mark();
        let changed = mark.map(|mark| Some(mark) != self.mark);
        let effects = self.engine.changed(changed, now_ns);
        self.apply(effects)
    }

    pub fn next_message(&mut self) -> Result<Option<ClipboardMessage>> {
        if let Some(message) = self.pending.pop_front() {
            return Ok(Some(message));
        }
        Ok(self.engine.next_transfer_message())
    }

    pub fn poll(&mut self) -> Result<()> {
        // The mark is compared before the tick, which ends a wait that ran out as Unchanged.
        let now_ns = self.now_ns();
        if self.engine.watching() && now_ns >= self.next_mark_ns {
            self.watch(now_ns)?;
        }
        let effects = self.engine.tick(self.now_ns());
        self.apply(effects)?;
        let outcome = match &mut self.local {
            Some(LocalOperation::Read { worker, .. } | LocalOperation::Write { worker, .. }) => {
                worker.poll()
            }
            None => None,
        };
        if let Some(outcome) = outcome {
            let local = self.local.take().ok_or("clipboard_worker_missing")?;
            #[cfg(any(
                all(target_os = "macos", feature = "public-session"),
                all(target_os = "windows", feature = "windows-owned-session"),
                all(target_os = "linux", feature = "linux-direct-session")
            ))]
            let local = {
                let mut local = local;
                let (LocalOperation::Read { worker, .. } | LocalOperation::Write { worker, .. }) =
                    &mut local;
                self.cleanup_confirmed &= worker.finish();
                local
            };
            let effects = match local {
                LocalOperation::Read { id, .. } => {
                    let now_ns = self.now_ns();
                    match outcome {
                        Outcome::Png { png } => self.engine.read_picture(&id, png, now_ns),
                        Outcome::Text { text } => {
                            self.engine.read_completed(&id, Ok(Some(text)), now_ns)
                        }
                        Outcome::NoText {} => self.engine.read_completed(&id, Ok(None), now_ns),
                        other => self.engine.read_completed(&id, Err(status(other)), now_ns),
                    }
                }
                LocalOperation::Write { id, .. } => {
                    // This session's own write is not a change for its viewer to fetch. A
                    // write that failed changed nothing, and a copy made here meanwhile is
                    // still news.
                    let status = status(outcome);
                    if status == Status::Success {
                        self.mark = self.change_mark();
                    }
                    self.engine.write_completed(&id, status, self.now_ns())
                }
            };
            self.apply(effects)?;
        }
        Ok(())
    }

    fn apply(&mut self, effects: Vec<Effect>) -> Result<()> {
        for effect in effects {
            match effect {
                Effect::Send(message) => {
                    if self.pending.len() >= 8 {
                        return Err("clipboard_queue_limit");
                    }
                    self.pending.push_back(message);
                }
                Effect::Read {
                    id,
                    deadline_ns,
                    accepts,
                } => {
                    // A picture only where pictures were settled and the engine asks for one.
                    let operation = match accepts {
                        Accepts::TextOrPicture => NativeOperation::ReadAny,
                        Accepts::Text => NativeOperation::Read,
                    };
                    self.start(id, operation, deadline_ns)?
                }
                Effect::Write {
                    id,
                    content,
                    deadline_ns,
                } => {
                    let operation = match content {
                        Content::Text(text) => NativeOperation::Write(text),
                        Content::Png(png) => NativeOperation::WritePng(png.into_bytes()),
                    };
                    self.start(id, operation, deadline_ns)?
                }
                Effect::CancelLocal { id } => match &self.local {
                    Some(
                        LocalOperation::Read { id: active, worker }
                        | LocalOperation::Write { id: active, worker },
                    ) if *active == id => worker.cancel(),
                    _ => (),
                },
                Effect::Result { id, .. } => {
                    self.pending.retain(|message| !matches!(message,
                        ClipboardMessage::Begin { id: pending, .. } | ClipboardMessage::Chunk { id: pending, .. }
                        | ClipboardMessage::Complete { id: pending } | ClipboardMessage::Commit { id: pending } if *pending == id));
                }
            }
        }
        Ok(())
    }

    fn start(
        &mut self,
        id: OperationId,
        operation: NativeOperation,
        deadline_ns: u64,
    ) -> Result<()> {
        if self.local.is_some() {
            return Err("clipboard_worker_busy");
        }
        let deadline = Deadline::parse(&deadline_ns.to_string()).ok_or("clipboard_deadline")?;
        let reading = matches!(operation, NativeOperation::Read | NativeOperation::ReadAny);
        if reading {
            // The text read now is what the viewer has; a change during the read is news.
            self.mark = self.change_mark();
        }
        #[cfg(test)]
        let worker = self.access.start(operation, deadline);
        #[cfg(not(test))]
        let worker = ClipboardWorker::start(operation, deadline);
        match worker {
            Ok(worker) => {
                self.local = Some(if reading {
                    LocalOperation::Read { id, worker }
                } else {
                    LocalOperation::Write { id, worker }
                })
            }
            Err(_) => {
                let effects = if reading {
                    self.engine
                        .read_completed(&id, Err(Status::Failed), self.now_ns())
                } else {
                    self.engine
                        .write_completed(&id, Status::Failed, self.now_ns())
                };
                self.apply(effects)?;
            }
        }
        Ok(())
    }

    fn cancel(&mut self) {
        self.pending.clear();
        if let Some(LocalOperation::Read { worker, .. } | LocalOperation::Write { worker, .. }) =
            &self.local
        {
            worker.cancel();
        }
    }

    #[cfg(any(
        all(target_os = "macos", feature = "public-session"),
        all(target_os = "windows", feature = "windows-owned-session"),
        all(target_os = "linux", feature = "linux-direct-session")
    ))]
    fn finish(&mut self) -> bool {
        self.cancel();
        if let Some(
            LocalOperation::Read { mut worker, .. } | LocalOperation::Write { mut worker, .. },
        ) = self.local.take()
        {
            self.cleanup_confirmed &= worker.finish();
        }
        self.cleanup_confirmed
    }
}

impl Drop for HostClipboard {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// Owns the same clipboard broker as WebRTC on a blocking worker. The peerless loop only
/// moves bounded messages; executable lookup, child supervision and cleanup stay here.
#[cfg(any(
    all(target_os = "macos", feature = "public-session"),
    all(target_os = "windows", feature = "windows-owned-session"),
    all(target_os = "linux", feature = "linux-direct-session")
))]
pub(crate) struct DirectClipboard {
    incoming: std::sync::mpsc::SyncSender<ClipboardMessage>,
    outgoing: std::sync::mpsc::Receiver<Result<ClipboardMessage>>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    task: Option<tokio::task::JoinHandle<(Result<()>, bool)>>,
    cleanup_confirmed: bool,
}

#[cfg(any(
    all(target_os = "macos", feature = "public-session"),
    all(target_os = "windows", feature = "windows-owned-session"),
    all(target_os = "linux", feature = "linux-direct-session")
))]
impl DirectClipboard {
    pub(crate) fn new(
        clipboard: HostClipboard,
        wake: rdx_host::media_primitives::sender_wait::SenderWake,
    ) -> Self {
        use std::sync::{atomic::AtomicBool, mpsc, Arc};
        let (incoming, requests) = mpsc::sync_channel(8);
        let (responses, outgoing) = mpsc::sync_channel(1);
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = Arc::clone(&stop);
        let task = tokio::task::spawn_blocking(move || {
            let (result, cleanup_confirmed) =
                Self::serve(clipboard, requests, &responses, &stopping, &wake);
            if let Err(error) = result {
                // One response slot is owned by this producer. Preserve a pending message
                // before its protocol failure, without blocking session cleanup.
                while !stopping.load(std::sync::atomic::Ordering::Acquire) {
                    match responses.try_send(Err(error)) {
                        Ok(()) | Err(mpsc::TrySendError::Disconnected(_)) => break,
                        Err(mpsc::TrySendError::Full(_)) => {
                            std::thread::sleep(
                                rdx_host::media_primitives::sender_wait::POLL_INTERVAL,
                            );
                        }
                    }
                    wake.wake();
                }
            }
            wake.wake();
            (result, cleanup_confirmed)
        });
        Self {
            incoming,
            outgoing,
            stop,
            task: Some(task),
            cleanup_confirmed: true,
        }
    }

    fn serve(
        mut clipboard: HostClipboard,
        incoming: std::sync::mpsc::Receiver<ClipboardMessage>,
        outgoing: &std::sync::mpsc::SyncSender<Result<ClipboardMessage>>,
        stop: &std::sync::atomic::AtomicBool,
        wake: &rdx_host::media_primitives::sender_wait::SenderWake,
    ) -> (Result<()>, bool) {
        use std::sync::{atomic::Ordering, mpsc};
        clipboard.connection_changed(true);
        let result = (|| {
            let mut pending = None;
            while !stop.load(Ordering::Acquire) {
                clipboard.poll()?;
                if pending.is_none() {
                    pending = clipboard.next_message()?;
                }
                if let Some(message) = pending.take() {
                    match outgoing.try_send(Ok(message)) {
                        Ok(()) => wake.wake(),
                        Err(mpsc::TrySendError::Full(Ok(message))) => pending = Some(message),
                        Err(mpsc::TrySendError::Disconnected(_)) => break,
                        Err(mpsc::TrySendError::Full(Err(_))) => unreachable!(),
                    }
                }
                match incoming.recv_timeout(rdx_host::media_primitives::sender_wait::POLL_INTERVAL)
                {
                    Ok(message) => {
                        wake.wake();
                        if stop.load(Ordering::Acquire) {
                            break;
                        }
                        clipboard.receive(message)?;
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
            Ok(())
        })();
        clipboard.connection_changed(false);
        let cleanup_confirmed = clipboard.finish();
        let cleanup = if cleanup_confirmed {
            Ok(())
        } else {
            Err("clipboard_cleanup_unconfirmed")
        };
        (result.and(cleanup), cleanup_confirmed)
    }

    pub(crate) fn receive(&self, message: ClipboardMessage) -> Result<Option<ClipboardMessage>> {
        match self.incoming.try_send(message) {
            Ok(()) => Ok(None),
            Err(std::sync::mpsc::TrySendError::Full(message)) => Ok(Some(message)),
            Err(std::sync::mpsc::TrySendError::Disconnected(_)) => Err("clipboard_worker_ended"),
        }
    }

    pub(crate) fn next_message(&self) -> Result<Option<ClipboardMessage>> {
        match self.outgoing.try_recv() {
            Ok(message) => message.map(Some),
            Err(std::sync::mpsc::TryRecvError::Empty) => Ok(None),
            Err(std::sync::mpsc::TryRecvError::Disconnected) => Err("clipboard_worker_ended"),
        }
    }

    pub(crate) fn stop(&self) {
        self.stop.store(true, std::sync::atomic::Ordering::Release);
    }

    pub(crate) async fn finish(&mut self) -> (Result<()>, bool) {
        self.stop();
        if let Some(task) = self.task.take() {
            let (result, cleanup_confirmed) =
                task.await.unwrap_or((Err("clipboard_worker_ended"), false));
            self.cleanup_confirmed &= cleanup_confirmed;
            return (result, self.cleanup_confirmed);
        }
        (Ok(()), self.cleanup_confirmed)
    }
}

#[cfg(any(
    all(target_os = "macos", feature = "public-session"),
    all(target_os = "windows", feature = "windows-owned-session"),
    all(target_os = "linux", feature = "linux-direct-session")
))]
impl Drop for DirectClipboard {
    fn drop(&mut self) {
        self.stop();
    }
}

fn status(outcome: Outcome) -> Status {
    match outcome {
        Outcome::Written {} => Status::Success,
        Outcome::NoText {} => Status::NoText,
        Outcome::Denied {} => Status::Denied,
        Outcome::SetupRequired {} => Status::SetupRequired,
        Outcome::TooLarge {} => Status::TooLarge,
        Outcome::Expired {} => Status::Expired,
        Outcome::Cancelled {} => Status::Cancelled,
        Outcome::Unknown {} => Status::Unknown,
        Outcome::Failed {}
        | Outcome::AccessAllowed {}
        | Outcome::Text { .. }
        | Outcome::Png { .. }
        | Outcome::Verified { .. } => Status::Failed,
    }
}

#[cfg(all(
    test,
    any(
        target_os = "macos",
        all(target_os = "linux", feature = "linux-direct-session")
    ),
    feature = "public-session"
))]
mod tests {
    use super::*;
    use std::sync::{atomic::AtomicBool, mpsc, Arc, Mutex};

    #[test]
    fn a_full_direct_clipboard_queue_returns_the_message_for_ordered_retry() {
        let (incoming, requests) = mpsc::sync_channel(8);
        let (_responses, outgoing) = mpsc::sync_channel(1);
        let clipboard = DirectClipboard {
            incoming,
            outgoing,
            stop: Arc::new(AtomicBool::new(false)),
            task: None,
            cleanup_confirmed: true,
        };
        let id = OperationId::try_from("01".repeat(16)).unwrap();
        for offset in 0..8 {
            assert!(clipboard
                .receive(ClipboardMessage::Chunk {
                    id: id.clone(),
                    offset,
                    bytes: vec![offset as u8],
                })
                .unwrap()
                .is_none());
        }
        let retry = clipboard
            .receive(ClipboardMessage::Chunk {
                id: id.clone(),
                offset: 8,
                bytes: vec![8],
            })
            .unwrap()
            .expect("the full queue returns ownership");
        let ClipboardMessage::Chunk {
            id: returned,
            offset,
            bytes,
        } = &retry
        else {
            panic!("the queued message changed kind");
        };
        assert!(returned == &id);
        assert_eq!((*offset, bytes.as_slice()), (8, &[8][..]));
        for offset in 0..8 {
            let ClipboardMessage::Chunk {
                id: received,
                offset: received_offset,
                bytes,
            } = requests.try_recv().unwrap()
            else {
                panic!("the queued message changed kind");
            };
            assert!(received == id);
            assert_eq!((received_offset, bytes), (offset, vec![offset as u8]));
        }
        assert!(clipboard.receive(retry).unwrap().is_none());
        let ClipboardMessage::Chunk { offset, bytes, .. } = requests.try_recv().unwrap() else {
            panic!("the retried message changed kind");
        };
        assert_eq!((offset, bytes), (8, vec![8]));
        assert!(matches!(
            requests.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
    }

    /// A clipboard whose mark the test moves and whose reads give `text` at once.
    struct Marked {
        mark: Arc<std::sync::atomic::AtomicU64>,
        reads: Arc<std::sync::atomic::AtomicUsize>,
    }

    struct ReadNow(Option<Outcome>);

    impl ClipboardJob for ReadNow {
        fn poll(&mut self) -> Option<Outcome> {
            self.0.take()
        }

        fn cancel(&self) {}

        fn finish(&mut self) -> bool {
            true
        }
    }

    impl ClipboardAccess for Marked {
        fn start(
            &mut self,
            operation: NativeOperation,
            _deadline: Deadline,
        ) -> std::io::Result<Box<dyn ClipboardJob>> {
            let outcome = match operation {
                NativeOperation::Read => {
                    self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Outcome::Text {
                        text: "copied on the host".into(),
                    }
                }
                _ => Outcome::Written {},
            };
            Ok(Box::new(ReadNow(Some(outcome))))
        }

        fn change_mark(&self) -> Option<u64> {
            Some(self.mark.load(std::sync::atomic::Ordering::SeqCst))
        }
    }

    /// A viewer that keeps its clipboard in step asks whether the host's changed and waits
    /// for nothing. The host compares its mark as the question arrives: a copy made here is
    /// read and sent, and a mark that did not move is Unchanged with nothing read.
    #[test]
    fn a_question_that_waits_for_nothing_reads_a_copy_made_on_the_host() {
        use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::SeqCst};
        let features = rdx_session::Features::new(vec![
            rdx_session::FEATURE_CLIPBOARD.into(),
            rdx_session::FEATURE_CLIPBOARD_KEYS.into(),
        ])
        .unwrap();
        let settled = Settled::of(&features);
        let mark = Arc::new(AtomicU64::new(1));
        let reads = Arc::new(AtomicUsize::new(0));
        let access = Marked {
            mark: Arc::clone(&mark),
            reads: Arc::clone(&reads),
        };
        let mut host = HostClipboard::with_access(Box::new(access)).settled(settled);
        let mut viewer = ClipboardEngine::new(Role::Viewer, settled);
        host.connection_changed(true);
        let mut to_host: VecDeque<ClipboardMessage> = VecDeque::new();
        let mut results = Vec::new();
        let deliver = |viewer: &mut ClipboardEngine,
                       host: &mut HostClipboard,
                       to_host: &mut VecDeque<ClipboardMessage>,
                       results: &mut Vec<Status>| {
            for _ in 0..64 {
                if let Some(message) = to_host.pop_front() {
                    host.receive(message).unwrap();
                }
                host.poll().unwrap();
                while let Some(message) = host.next_message().unwrap() {
                    for effect in viewer.on_message(message, 0).unwrap() {
                        match effect {
                            Effect::Send(message) => to_host.push_back(message),
                            Effect::Write { id, .. } => {
                                for effect in viewer.write_completed(&id, Status::Success, 0) {
                                    match effect {
                                        Effect::Send(message) => to_host.push_back(message),
                                        // The viewer's end comes with its own write.
                                        Effect::Result { status, .. } => results.push(status),
                                        _ => {}
                                    }
                                }
                            }
                            Effect::Result { status, .. } => results.push(status),
                            _ => {}
                        }
                    }
                }
            }
        };
        for effect in viewer.set_connected(true) {
            if let Effect::Send(message) = effect {
                to_host.push_back(message);
            }
        }
        deliver(&mut viewer, &mut host, &mut to_host, &mut results);
        assert!(viewer.available(), "both ends said they take part");

        let ask = |viewer: &mut ClipboardEngine, to_host: &mut VecDeque<ClipboardMessage>| {
            let (_, effects) = viewer.start_changed(0, 0).unwrap();
            for effect in effects {
                if let Effect::Send(message) = effect {
                    to_host.push_back(message);
                }
            }
        };
        ask(&mut viewer, &mut to_host);
        deliver(&mut viewer, &mut host, &mut to_host, &mut results);
        assert_eq!(results, [Status::Unchanged]);
        assert_eq!(
            reads.load(SeqCst),
            0,
            "a mark that did not move reads nothing"
        );

        mark.store(2, SeqCst);
        ask(&mut viewer, &mut to_host);
        deliver(&mut viewer, &mut host, &mut to_host, &mut results);
        assert_eq!(results, [Status::Unchanged, Status::Success]);
        assert_eq!(
            reads.load(SeqCst),
            1,
            "the copy made on the host was read once"
        );
    }

    struct PendingJob {
        started: Option<tokio::sync::oneshot::Sender<()>>,
        events: Arc<Mutex<Vec<(&'static str, std::thread::ThreadId)>>>,
        cleanup_confirmed: bool,
        completed: bool,
    }

    impl ClipboardJob for PendingJob {
        fn poll(&mut self) -> Option<Outcome> {
            if let Some(started) = self.started.take() {
                let _ = started.send(());
            }
            self.completed.then_some(Outcome::NoText {})
        }

        fn cancel(&self) {
            self.events
                .lock()
                .unwrap()
                .push(("cancel", std::thread::current().id()));
        }

        fn finish(&mut self) -> bool {
            self.cancel();
            self.events
                .lock()
                .unwrap()
                .push(("finish", std::thread::current().id()));
            self.cleanup_confirmed
        }
    }

    impl Drop for PendingJob {
        fn drop(&mut self) {
            self.events
                .lock()
                .unwrap()
                .push(("reap", std::thread::current().id()));
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn direct_clipboard_finish_cancels_and_reaps_before_returning_off_the_session_thread() {
        for cleanup_confirmed in [true, false] {
            for completed in [true, false] {
                let session_thread = std::thread::current().id();
                let events = Arc::new(Mutex::new(Vec::new()));
                let (started, running) = tokio::sync::oneshot::channel();
                let mut broker = HostClipboard::new();
                broker.local = Some(LocalOperation::Read {
                    id: OperationId::try_from("02".repeat(16)).unwrap(),
                    worker: Box::new(PendingJob {
                        started: Some(started),
                        events: Arc::clone(&events),
                        cleanup_confirmed,
                        completed,
                    }),
                });
                let mut clipboard = DirectClipboard::new(
                    broker,
                    rdx_host::media_primitives::sender_wait::SenderWake::default(),
                );
                running.await.unwrap();
                let expected = if cleanup_confirmed {
                    Ok(())
                } else {
                    Err("clipboard_cleanup_unconfirmed")
                };
                assert_eq!(clipboard.finish().await, (expected, cleanup_confirmed));
                assert_eq!(clipboard.finish().await, (Ok(()), cleanup_confirmed));
                let events = events.lock().unwrap().clone();
                assert!(events.iter().any(|(event, _)| *event == "cancel"));
                assert!(events.iter().any(|(event, _)| *event == "finish"));
                assert_eq!(events.last().unwrap().0, "reap");
                assert!(events.iter().all(|(_, thread)| *thread != session_thread));
            }
        }
    }

    /// A clipboard that holds a picture and keeps what is written to it.
    struct Pictured {
        png: Vec<u8>,
        asked: Arc<Mutex<Vec<String>>>,
        written: Arc<Mutex<Option<Vec<u8>>>>,
    }

    impl ClipboardAccess for Pictured {
        fn start(
            &mut self,
            operation: NativeOperation,
            _deadline: Deadline,
        ) -> std::io::Result<Box<dyn ClipboardJob>> {
            let (asked, outcome) = match operation {
                NativeOperation::ReadAny => (
                    "read any",
                    Outcome::Png {
                        png: self.png.clone(),
                    },
                ),
                NativeOperation::Read => ("read text", Outcome::NoText {}),
                NativeOperation::WritePng(png) => {
                    *self.written.lock().unwrap() = Some(png);
                    ("write png", Outcome::Written {})
                }
                NativeOperation::Write(_) => ("write text", Outcome::Written {}),
                NativeOperation::RequestSetup => ("setup", Outcome::AccessAllowed {}),
            };
            self.asked.lock().unwrap().push(asked.into());
            Ok(Box::new(ReadNow(Some(outcome))))
        }

        fn change_mark(&self) -> Option<u64> {
            Some(1)
        }
    }

    /// The smallest PNG the session takes: a one-pixel header and the end.
    fn minimal_png() -> Vec<u8> {
        let mut bytes = vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
        bytes.extend_from_slice(&13u32.to_be_bytes());
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&1u32.to_be_bytes());
        bytes.extend_from_slice(&1u32.to_be_bytes());
        bytes.extend_from_slice(&[8, 0, 0, 0, 0]);
        bytes.extend_from_slice(&0u32.to_be_bytes());
        bytes.extend_from_slice(&0u32.to_be_bytes());
        bytes.extend_from_slice(b"IEND");
        bytes.extend_from_slice(&0u32.to_be_bytes());
        bytes
    }

    /// Where `clipboard-images` was settled, a receive reads the host's clipboard for text or
    /// a picture and the viewer is handed the PNG; a picture sent from the viewer is written
    /// here as PNG.
    #[test]
    fn a_picture_moves_both_ways_where_pictures_were_settled() {
        let features = rdx_session::Features::new(vec![
            rdx_session::FEATURE_CLIPBOARD.into(),
            rdx_session::FEATURE_CLIPBOARD_IMAGES.into(),
        ])
        .unwrap();
        let settled = Settled::of(&features);
        let png = minimal_png();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let written = Arc::new(Mutex::new(None));
        let access = Pictured {
            png: png.clone(),
            asked: Arc::clone(&asked),
            written: Arc::clone(&written),
        };
        let mut host = HostClipboard::with_access(Box::new(access)).settled(settled);
        let mut viewer = ClipboardEngine::new(Role::Viewer, settled);
        host.connection_changed(true);
        let mut to_host: VecDeque<ClipboardMessage> = VecDeque::new();
        let mut received = None;
        let mut results = Vec::new();
        let mut deliver = |viewer: &mut ClipboardEngine,
                           host: &mut HostClipboard,
                           to_host: &mut VecDeque<ClipboardMessage>,
                           effects: Vec<Effect>| {
            let mut effects = effects;
            for _ in 0..256 {
                let mut next = Vec::new();
                for effect in effects.drain(..) {
                    match effect {
                        Effect::Send(message) => to_host.push_back(message),
                        Effect::Write { id, content, .. } => {
                            if let Content::Png(png) = content {
                                received = Some(png.into_bytes());
                            }
                            next.extend(viewer.write_completed(&id, Status::Success, 0));
                        }
                        Effect::Read { id, .. } => {
                            next.extend(viewer.read_picture(&id, minimal_png(), 0));
                        }
                        Effect::Result { status, .. } => results.push(status),
                        Effect::CancelLocal { .. } => {}
                    }
                }
                effects.extend(next);
                while let Some(message) = viewer.next_transfer_message() {
                    to_host.push_back(message);
                }
                if let Some(message) = to_host.pop_front() {
                    host.receive(message).unwrap();
                }
                host.poll().unwrap();
                while let Some(message) = host.next_message().unwrap() {
                    effects.extend(viewer.on_message(message, 0).unwrap());
                }
            }
        };
        let connected = viewer.set_connected(true);
        deliver(&mut viewer, &mut host, &mut to_host, connected);
        assert!(viewer.available(), "both ends said they take part");

        let (_, started) = viewer
            .start(rdx_session::clipboard::Direction::Receive, 0)
            .unwrap();
        deliver(&mut viewer, &mut host, &mut to_host, started);
        assert_eq!(asked.lock().unwrap().as_slice(), ["read any"]);

        let (_, started) = viewer
            .start(rdx_session::clipboard::Direction::Send, 0)
            .unwrap();
        deliver(&mut viewer, &mut host, &mut to_host, started);
        assert_eq!(
            received.as_deref(),
            Some(png.as_slice()),
            "the viewer got the picture"
        );
        assert_eq!(results, [Status::Success, Status::Success]);
        assert_eq!(asked.lock().unwrap().as_slice(), ["read any", "write png"]);
        assert_eq!(written.lock().unwrap().as_deref(), Some(png.as_slice()));
    }
}
