//! `rdx host guest` and the asking side of `/host guest`: one guest link, and this computer's
//! screen shared with whoever opens it, until the link ends.
//!
//! The link's plan is the file `--plan` names, or, without it, one the signed-in RDX account is
//! asked for (`account_plan`), which is held in memory only.
//!
//! Either way the link is asked for over a control connection (`rdx_control::guest`) and
//! belongs to it. On a Mac the running RDX Host serves it, over its control socket: the host
//! app holds the Screen Recording and Accessibility grants, so this process never captures the
//! screen itself, and the host refuses a guest while one of the owner's own sessions is open.
//! On Windows the running RDX Host serves it the same way, over its control pipe, with its DXGI
//! capture. On Linux a guest-link host in this process serves it, over a socket pair, with the
//! X11 screen.

pub use rdx_control::guest::{Command, USAGE};
use rdx_words::guest as words;

mod account_plan;

/// `rdx host guest`'s words, which `/host guest` shares. Each feature stays behind the plan
/// the account is asked for as the link is minted (`account_plan`); no channel is refused.
pub fn parse(args: &[&str]) -> Result<Command, &'static str> {
    rdx_control::guest::parse(args)
}

/// `rdx host guest list` and `rdx host guest revoke <id>`: the owner's links in their account,
/// which need no screen and no host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinksCommand {
    List,
    /// The link's id, upper case.
    Revoke {
        id: String,
    },
}

/// `list` and `revoke`'s words, where `args` begin with either; None for any other, which
/// `parse` judges as flags.
pub fn parse_links(args: &[&str]) -> Option<Result<LinksCommand, &'static str>> {
    let parsed = match args {
        ["list"] => Ok(LinksCommand::List),
        ["revoke", text] => link_id(text)
            .map(|id| LinksCommand::Revoke { id })
            .ok_or(words::REVOKE_BAD_ID),
        ["list" | "revoke", ..] => Err(USAGE),
        _ => return None,
    };
    Some(parsed)
}

/// A guest link's id, as typed or as the id of a whole link (`<page>/g/<id>#<secret>`, whose
/// secret is dropped here and never kept): 26 letters and digits 2 to 7, in any case.
fn link_id(text: &str) -> Option<String> {
    let id = match text.split_once("/g/") {
        Some((_, rest)) if text.contains("://") => rest.split(['#', '?', '/']).next()?,
        _ => text,
    };
    let id = id.to_ascii_uppercase();
    let is_id = id.len() == LINK_ID_LENGTH
        && id
            .bytes()
            .all(|byte| matches!(byte, b'A'..=b'Z' | b'2'..=b'7'));
    is_id.then_some(id)
}

/// The base32 characters of a 16-byte link id.
const LINK_ID_LENGTH: usize = 26;

mod links;
pub use links::owned as owned_links;
pub use links::run_links;

pub use asking::run;
pub use asking::{plan_for, Asking};

mod asking {
    use std::io::{self, Write};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use rdx_control::guest::{
        refusal_line, report_line, GuestLine, GuestLinkClient, GuestLinkClose, GuestOpen,
        GuestOpenRefusal, GuestReport, PlanSource,
    };
    use zeroize::Zeroizing;

    use super::{words, Command};

    /// How often the wait for the host's next report looks whether Ctrl+C was pressed.
    const STOP_POLL: Duration = Duration::from_millis(200);

    /// Set by Ctrl+C, SIGTERM and SIGHUP while `rdx host guest` holds a link.
    static STOP: AtomicBool = AtomicBool::new(false);

    /// Asks for the link and follows it until it closes. An end by its deadline, by Ctrl+C or
    /// by a revoke in the owner's account is a success; a screen that can no longer be
    /// captured, a host that stopped first, or a link billing would not register is a failure,
    /// said on its own line.
    pub fn run(command: &Command, output: &mut impl Write) -> Result<(), String> {
        if command.mic && !crate::host_mic::IS_SUPPORTED {
            return Err(rdx_words::mic::cli::NO_SETTING.to_owned());
        }
        if let Some(email) = asks_account_of(command) {
            eprintln!("{}", words::getting_plan(&email));
        }
        let plan = plan_for(command, crate::auth_cmd::LOGIN)?;
        if plan.is_readable_by_others {
            eprintln!("{}", words::PLAN_READABLE_BY_OTHERS);
        }
        catch_stop_signals()?;
        let asking = Asking::start()?;
        let ended = asking
            .ask(command, &plan.bytes)
            .and_then(|client| follow(client, &STOP, output));
        asking.finish();
        ended
    }

    /// The email of the account a plan is asked of for `command`, where one is signed in.
    fn asks_account_of(command: &Command) -> Option<String> {
        let PlanSource::Account { .. } = command.plan else {
            return None;
        };
        let dir = crate::local_settings::folder().ok()?;
        rdx_account::signed_in_as(&dir).ok().flatten()
    }

    /// The plan for the link `command` asks for: its plan file as read, or a plan bundle the
    /// signed-in account is asked for now, which is never written anywhere. `sign_in` is the
    /// command that signs in where a refusal is read. May ask billing, so it blocks.
    pub fn plan_for(command: &Command, sign_in: &str) -> Result<Plan, String> {
        if command.mic && !crate::host_mic::IS_SUPPORTED {
            return Err(rdx_words::mic::cli::NO_SETTING.to_owned());
        }
        let issuer = match &command.plan {
            PlanSource::File(path) => return read_plan(path),
            PlanSource::Account { issuer } => issuer,
        };
        let locked = |lock: rdx_account::Lock| {
            lock.owner_sentence(rdx_account::Feature::GuestLinks, sign_in)
        };
        let account = crate::auth_cmd::account().map_err(locked)?;
        let bytes = super::account_plan::fetch(&account, issuer, command.seconds, sign_in)?;
        Ok(Plan {
            bytes,
            is_readable_by_others: false,
        })
    }

    /// The mode bits that let a file's group or other accounts read it.
    #[cfg(unix)]
    const READ_BY_OTHERS: u32 = 0o044;

    /// Whether the file's mode lets its group or other accounts read it.
    #[cfg(unix)]
    fn is_readable_by_others(metadata: &std::fs::Metadata) -> bool {
        std::os::unix::fs::PermissionsExt::mode(&metadata.permissions()) & READ_BY_OTHERS != 0
    }

    /// A Windows file has no mode to read: it takes its folder's permissions, which
    /// `rdx-guest-plan` says as it writes a plan there (`PLAN_TOOL_BUNDLE_WINDOWS`). Nothing is
    /// said of it here.
    #[cfg(windows)]
    fn is_readable_by_others(_metadata: &std::fs::Metadata) -> bool {
        false
    }

    /// A plan as read or fetched: its bytes, and whether others could read its file too.
    pub struct Plan {
        pub bytes: Zeroizing<Vec<u8>>,
        /// The file's mode lets its group or other accounts read it. Any program that can
        /// read a plan can ask the host for a link with it, so this is warned of.
        pub is_readable_by_others: bool,
    }

    /// The plan file's bytes. A file longer than a request carries is no plan this build
    /// accepts, as a host that read it would say, and is refused before it is sent. The buffer
    /// is sized once, so no copy of the plan is left behind in a freed one.
    fn read_plan(path: &std::path::Path) -> Result<Plan, String> {
        use rdx_control::guest::MAX_PLAN;
        use std::io::Read;
        let unreadable = |_| words::PLAN_UNREADABLE.to_string();
        let file = std::fs::File::open(path).map_err(unreadable)?;
        let metadata = file.metadata().map_err(unreadable)?;
        let is_readable_by_others = is_readable_by_others(&metadata);
        let mut plan = Zeroizing::new(Vec::with_capacity(MAX_PLAN + 1));
        file.take(MAX_PLAN as u64 + 1)
            .read_to_end(&mut plan)
            .map_err(unreadable)?;
        if plan.len() > MAX_PLAN {
            return Err(words::PLAN_REJECTED.to_string());
        }
        Ok(Plan {
            bytes: plan,
            is_readable_by_others,
        })
    }

    fn open<'a>(command: &'a Command, plan: &'a [u8]) -> GuestOpen<'a> {
        GuestOpen {
            splice: &command.splice,
            page: &command.page,
            plan,
            seconds: command.seconds,
            input: command.input,
            audio: command.audio,
            mic: command.mic,
            billing: command.billing.as_deref(),
        }
    }

    /// Where this computer's guest links are asked for.
    pub struct Asking {
        /// The guest-link host of this process, which starts its screen at the first link.
        #[cfg(target_os = "linux")]
        host: rdx_guest_link::control::GuestHost,
    }

    /// What billing lists this computer as, for the links minted for it: its own name only
    /// while the installed channel's name sharing is on. Off, a setting that cannot be read, a
    /// run isolated by `RDX_STATE_DIR` (which never reads it) and a name that cannot be read
    /// all send nothing, which billing lists as the fixed "Unnamed computer", never the
    /// system's name. Read once, as the guest-link host starts.
    #[cfg(target_os = "linux")]
    fn listed_name() -> String {
        use rdx_session::{
            lan::name_sharing::{self, Setting},
            peer_name::Sharing,
        };
        let setting = if crate::discovery::state_dir_override().is_some() {
            Setting::Unreadable
        } else {
            name_sharing::setting()
        };
        match name_sharing::sharing(setting, name_sharing::local) {
            Sharing::Share(name) => name,
            Sharing::Withhold | Sharing::Unavailable => String::new(),
        }
    }

    impl Asking {
        /// On a Mac and on Windows nothing starts here: the running RDX Host is asked for each
        /// link.
        #[cfg(any(target_os = "macos", windows))]
        pub fn start() -> Result<Self, String> {
            Ok(Self {})
        }

        /// The guest-link host of this process, with this build's plan key and the X11 screen.
        /// This process is no `rdx host`, and cannot tell whether one runs a session of the
        /// owner's beside it, so it lets a guest in regardless (`docs/parity.md`, "Guest links").
        #[cfg(target_os = "linux")]
        pub fn start() -> Result<Self, String> {
            use rdx_control::guest::GuestOpenRefusal;
            use rdx_guest_link::{control::GuestHost, ServiceConfig, SharedDesktop};
            let start: rdx_guest_link::control::Start = Box::new(|| {
                let plan_key = rdx_guest_link::built_in_key().map_err(GuestOpenRefusal::from)?;
                let desktop = rdx_guest_link::desktop::X11Desktop::start()
                    .map_err(|_| GuestOpenRefusal::ScreenUnavailable)?;
                let config = ServiceConfig {
                    plan_key,
                    clock: rdx_guest_link::system_clock(),
                    owner_session: std::sync::Arc::new(|| false),
                    // Only a link minted for billing sends it, to billing's list of links.
                    host_name: listed_name(),
                };
                Ok((config, Box::new(desktop) as Box<dyn SharedDesktop>))
            });
            let host = GuestHost::start(start, Box::new(|_| {}))
                .map_err(|_| words::HOST_START_FAILED.to_string())?;
            Ok(Self { host })
        }

        /// Asks for one link, which belongs to the connection the returned client holds.
        #[cfg(any(target_os = "macos", windows))]
        pub fn ask(&self, command: &Command, plan: &[u8]) -> Result<GuestLinkClient, String> {
            if command.mic && !crate::host_mic::IS_SUPPORTED {
                return Err(rdx_words::mic::cli::NO_SETTING.to_owned());
            }
            if crate::discovery::state_dir_override().is_some() {
                return Err(words::ISOLATED.into());
            }
            #[cfg(target_os = "macos")]
            let stream = rdx_control::connect_host();
            // The host of this account in this session: one in another session (over SSH)
            // shares a screen this session does not see, and its pipe refuses this one.
            #[cfg(windows)]
            let stream = rdx_control::connect_running_host();
            let stream = stream.map_err(|_| words::NO_HOST.to_string())?;
            GuestLinkClient::open(stream, &open(command, plan))
                .map_err(|_| words::HOST_LOST.to_string())
        }

        #[cfg(target_os = "linux")]
        pub fn ask(&self, command: &Command, plan: &[u8]) -> Result<GuestLinkClient, String> {
            use rdx_control::guest::GuestLinkRequest;
            let failed = |_| words::HOST_START_FAILED.to_string();
            let (asker, host) = std::os::unix::net::UnixStream::pair().map_err(failed)?;
            for end in [&asker, &host] {
                rdx_control::socket_timeout(end, Duration::from_secs(5)).map_err(failed)?;
            }
            let client = GuestLinkClient::open(asker, &open(command, plan)).map_err(failed)?;
            let request = GuestLinkRequest::read(host).map_err(failed)?;
            (self.host.deliverer())(request);
            Ok(client)
        }

        /// Whether this process holds a screen for its links, which leaving waits for.
        pub fn holds_screen(&self) -> bool {
            cfg!(target_os = "linux")
        }

        /// Lets go of what this process holds: on Linux its host and screen, once they stop.
        pub fn finish(self) {
            #[cfg(target_os = "linux")]
            self.host.join();
        }
    }

    /// The link goes out once, when the host sends it, after its report that it waits at the
    /// splice and, for a link asked for billing, that billing registered it, so nothing is
    /// printed that the host has not done. `stop` turns the link off; the
    /// host then says it is off, and that end is a success.
    pub(crate) fn follow(
        mut client: GuestLinkClient,
        stop: &AtomicBool,
        output: &mut impl Write,
    ) -> Result<(), String> {
        let mut is_turned_off = false;
        let mut has_answered = false;
        loop {
            if !is_turned_off && stop.load(Ordering::Acquire) {
                is_turned_off = true;
                let _ = client.turn_off();
            }
            let line = match client.next(STOP_POLL) {
                Ok(None) => continue,
                Ok(Some(line)) => line,
                Err(error) => return Err(lost(&error, has_answered).into()),
            };
            has_answered = true;
            match line {
                GuestLine::Report { link, report } => {
                    let said = report_line(&link, report);
                    match report {
                        GuestReport::Closed {
                            close:
                                GuestLinkClose::ScreenFailed
                                | GuestLinkClose::HostStopped
                                | GuestLinkClose::BillingRefused(_),
                        } => return Err(said),
                        GuestReport::Closed { .. } => return say(output, &said),
                        _ => say(output, &said)?,
                    }
                }
                GuestLine::Ready { url, .. } => say(output, url.as_str())?,
                GuestLine::Refused(GuestOpenRefusal::MicRequiresInput) => {
                    return Err(rdx_words::mic::cli::GUEST_MIC_NEEDS_INPUT.to_owned());
                }
                GuestLine::Refused(refusal) => return Err(refusal_line(refusal)),
                // Never printed: billing has not said it knows the link. The connection's end
                // turns the link off.
                GuestLine::Unregistered => {
                    let _ = client.turn_off();
                    return Err(words::LINK_UNREGISTERED.into());
                }
            }
        }
    }

    /// A host that closed the request before any answer is said to have done just that: one
    /// from before guest links does so, and so does one at its limit of control connections.
    fn lost(error: &io::Error, has_answered: bool) -> &'static str {
        if error.kind() == io::ErrorKind::UnexpectedEof && !has_answered {
            words::HOST_UNANSWERED
        } else {
            words::HOST_LOST
        }
    }

    fn say(output: &mut impl Write, line: &str) -> Result<(), String> {
        writeln!(output, "{line}")
            .and_then(|()| output.flush())
            .map_err(|error| error.to_string())
    }

    #[cfg(unix)]
    extern "C" fn on_stop(_signal: libc::c_int) {
        STOP.store(true, Ordering::Release);
    }

    /// Ctrl+C, SIGTERM and a closed terminal turn the link off instead of ending the process
    /// with the link live. Each handler is reset as it runs, so a second one ends the process
    /// as it would without this.
    #[cfg(unix)]
    fn catch_stop_signals() -> Result<(), String> {
        STOP.store(false, Ordering::Release);
        // SAFETY: a zeroed sigaction is valid; its mask is emptied before use.
        let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
        action.sa_sigaction = on_stop as extern "C" fn(libc::c_int) as libc::sighandler_t;
        action.sa_flags = libc::SA_RESTART | libc::SA_RESETHAND;
        // SAFETY: the action's own mask.
        unsafe { libc::sigemptyset(&mut action.sa_mask) };
        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            // SAFETY: a filled action whose handler only stores to an atomic.
            if unsafe { libc::sigaction(signal, &action, std::ptr::null_mut()) } != 0 {
                return Err(words::SIGNALS_FAILED.into());
            }
        }
        Ok(())
    }

    /// The first Ctrl+C or Ctrl+Break turns the link off instead of ending the process with the
    /// link live; a second goes on to the default handler, which ends the process, as on macOS
    /// and Linux. A closed console ends the process once this returns, and the link goes with
    /// its connection.
    #[cfg(windows)]
    unsafe extern "system" fn on_stop(_event: u32) -> windows_sys::core::BOOL {
        windows_sys::core::BOOL::from(!STOP.swap(true, Ordering::AcqRel))
    }

    #[cfg(windows)]
    fn catch_stop_signals() -> Result<(), String> {
        use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
        STOP.store(false, Ordering::Release);
        // SAFETY: a handler that lives for the process and only swaps an atomic.
        if unsafe { SetConsoleCtrlHandler(Some(on_stop), 1) } == 0 {
            return Err(words::SIGNALS_FAILED.into());
        }
        Ok(())
    }

    // The host's side of the connection is played over a Unix socket pair.
    #[cfg(all(test, unix))]
    mod tests {
        use std::net::SocketAddr;
        use std::os::unix::net::UnixStream;
        use std::sync::mpsc;
        use std::sync::Arc;
        use std::thread::JoinHandle;
        use std::time::SystemTime;

        use ed25519_dalek::SigningKey;
        use rdx_control::guest::{parse, GuestBillingRefusal, GuestLinkRequest, GuestOpenRefusal};
        use rdx_guest::{Picture, Pointer};
        use rdx_guest_link::{
            control::GuestHost, DesktopFault, ServiceConfig, SharedDesktop, Splice,
        };

        use super::*;

        const PAGE: &str = "http://127.0.0.1:9";

        /// A screen that never has a picture: no guest comes in these tests.
        struct Blank;

        impl SharedDesktop for Blank {
            fn begin(&mut self) -> Result<(), DesktopFault> {
                Ok(())
            }
            fn picture(&mut self) -> Result<Option<Picture>, DesktopFault> {
                Ok(None)
            }
            fn point(&mut self, _: Pointer, _: (u16, u16)) -> Result<(), DesktopFault> {
                Ok(())
            }
            fn end(&mut self) {}
        }

        /// The splice on this computer, on a runtime of its own until it is dropped.
        struct LocalSplice {
            address: SocketAddr,
            stop: Option<tokio::sync::oneshot::Sender<()>>,
            thread: Option<JoinHandle<()>>,
        }

        impl LocalSplice {
            fn start() -> Self {
                let (ready, bound) = mpsc::channel();
                let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
                let thread = std::thread::spawn(move || {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .expect("runtime");
                    runtime.block_on(async move {
                        let loopback = SocketAddr::from(([127, 0, 0, 1], 0));
                        let splice = Splice::bind(loopback, None).await.expect("bind");
                        ready.send(splice.local_addr()).expect("the test waits");
                        let _ = stopped.await;
                    });
                });
                Self {
                    address: bound.recv().expect("the splice is bound"),
                    stop: Some(stop),
                    thread: Some(thread),
                }
            }
        }

        impl Drop for LocalSplice {
            fn drop(&mut self) {
                let _ = self.stop.take().map(|stop| stop.send(()));
                let _ = self.thread.take().map(JoinHandle::join);
            }
        }

        /// Each line written, as it is finished.
        struct Lines(mpsc::Sender<String>, Vec<u8>);

        impl Write for Lines {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.1.extend_from_slice(bytes);
                while let Some(end) = self.1.iter().position(|byte| *byte == b'\n') {
                    let line: Vec<u8> = self.1.drain(..=end).collect();
                    let line = String::from_utf8_lossy(&line[..end]).into_owned();
                    let _ = self.0.send(line);
                }
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        fn key() -> SigningKey {
            SigningKey::from_bytes(&[0x22; 32])
        }

        /// A guest-link host as a host serves its control connections, with the tests' plan
        /// key and a blank screen.
        fn host() -> GuestHost {
            let start: rdx_guest_link::control::Start = Box::new(|| {
                let config = ServiceConfig {
                    plan_key: key().verifying_key(),
                    clock: rdx_guest_link::system_clock(),
                    owner_session: Arc::new(|| false),
                    host_name: "studio".into(),
                };
                Ok((config, Box::new(Blank) as Box<dyn SharedDesktop>))
            });
            GuestHost::start(start, Box::new(|_| {})).expect("start")
        }

        fn plan() -> Vec<u8> {
            let end = SystemTime::now() + Duration::from_secs(7200);
            rdx_guest_link::sign(end, &[7; 16], &key()).expect("sign")
        }

        /// Asks `host` for one link through `splice`, follows it and stops it once its link
        /// is printed, if ever. Returns the end and every line printed.
        fn follow_until_printed(
            host: &GuestHost,
            splice: &str,
        ) -> (Result<(), String>, Vec<String>) {
            let command =
                parse(&["--splice", splice, "--page", PAGE, "--plan", "plan.bin"]).expect("flags");
            let plan = plan();
            let (asker, served) = UnixStream::pair().expect("pair");
            let client = GuestLinkClient::open(asker, &open(&command, &plan)).expect("ask");
            (host.deliverer())(GuestLinkRequest::read(served).expect("a request"));
            let stop = AtomicBool::new(false);
            let (sent, read) = mpsc::channel();
            std::thread::scope(|scope| {
                let stop = &stop;
                let following =
                    scope.spawn(move || follow(client, stop, &mut Lines(sent, Vec::new())));
                let mut lines = Vec::new();
                for line in read {
                    if line.starts_with(PAGE) {
                        stop.store(true, Ordering::Release);
                    }
                    lines.push(line);
                }
                (following.join().expect("following"), lines)
            })
        }

        fn short_of(url: &str) -> String {
            let id = url.trim_start_matches(PAGE).trim_start_matches("/g/");
            id.chars().take(4).collect()
        }

        /// The link is the host's to give: it goes out once, right after the host says it
        /// waits at the splice, and a stop turns the link off and ends as a success.
        #[test]
        fn the_link_is_printed_once_the_host_waits_at_the_splice() {
            let splice = LocalSplice::start();
            let host = host();
            let address = format!("ws://{}", splice.address);
            let (ended, lines) = follow_until_printed(&host, &address);
            host.join();
            assert_eq!(ended, Ok(()));
            let printed: Vec<usize> = (0..lines.len())
                .filter(|index| lines[*index].starts_with(PAGE))
                .collect();
            let [at] = printed[..] else {
                panic!("the link once: {} lines", lines.len());
            };
            let short = short_of(&lines[at]);
            let before = at.checked_sub(1).map(|before| lines[before].as_str());
            assert_eq!(before, Some(words::waiting(&short).as_str()));
            assert_eq!(lines.last(), Some(&words::closed_off(&short)));
        }

        /// A plan is 106 bytes, and a host reads no request whose plan is longer than it takes:
        /// a file that long is refused here as a plan this build does not accept, as a host
        /// that read it would, before it is sent.
        #[test]
        fn a_plan_file_longer_than_a_request_carries_is_refused_as_no_plan() {
            let folder = std::env::temp_dir()
                .join(format!("rdx-guest-plan-{}", rdx_control::nonce().unwrap()));
            std::fs::create_dir(&folder).unwrap();
            let read = |length: usize| {
                let path = folder.join(format!("plan-{length}.bin"));
                std::fs::write(&path, vec![7; length]).unwrap();
                let read = read_plan(&path).map(|plan| plan.bytes.len());
                std::fs::remove_file(&path).unwrap();
                read
            };
            let (longest, past) = (read(1024), read(1025));
            std::fs::remove_dir(&folder).unwrap();
            assert_eq!(longest, Ok(1024));
            assert_eq!(past, Err(words::PLAN_REJECTED.to_owned()));
        }

        /// Any program that can read a plan file can ask with it, so a plan file whose mode
        /// lets its group or others read it is read with that said; one only its owner reads
        /// is not. The mode is the file's as opened, not a name looked up again.
        #[test]
        fn a_plan_file_others_may_read_is_said_to_be_so() {
            use std::os::unix::fs::PermissionsExt;
            let folder = std::env::temp_dir()
                .join(format!("rdx-guest-mode-{}", rdx_control::nonce().unwrap()));
            std::fs::create_dir(&folder).unwrap();
            let path = folder.join("plan.bin");
            std::fs::write(&path, [7; 106]).unwrap();
            let exposed = |mode: u32| {
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
                read_plan(&path).map(|plan| plan.is_readable_by_others)
            };
            let read: Vec<_> = [0o600, 0o400, 0o640, 0o604, 0o644]
                .into_iter()
                .map(exposed)
                .collect();
            std::fs::remove_file(&path).unwrap();
            std::fs::remove_dir(&folder).unwrap();
            assert_eq!(read, [Ok(false), Ok(false), Ok(true), Ok(true), Ok(true)]);
        }

        fn any_open() -> GuestOpen<'static> {
            GuestOpen {
                splice: "ws://127.0.0.1:9",
                page: PAGE,
                plan: &[0; 106],
                seconds: 60,
                input: false,
                audio: false,
                mic: false,
                billing: None,
            }
        }

        /// A link asked for billing is printed only after the host says billing registered it:
        /// an address before that is never printed and the run fails, and so does a link billing
        /// would not register, which the host turned off.
        #[test]
        fn a_billed_link_is_printed_only_once_registered_and_one_billing_refused_fails() {
            let followed = |answer: fn(&mut rdx_control::guest::GuestLinkReports)| {
                let open = GuestOpen {
                    billing: Some("http://127.0.0.1:9/fn"),
                    ..any_open()
                };
                let (asker, served) = UnixStream::pair().expect("pair");
                let client = GuestLinkClient::open(asker, &open).expect("ask");
                let request = GuestLinkRequest::read(served).expect("a request");
                let (mut reports, _leave) = request.accept().unwrap();
                answer(&mut reports);
                let mut printed = Vec::new();
                let ended = follow(client, &AtomicBool::new(false), &mut printed);
                (ended, String::from_utf8(printed).unwrap())
            };
            let (ended, printed) = followed(|reports| {
                reports.report("ABCD", GuestReport::Waiting).unwrap();
                reports
                    .ready("ABCD", "http://127.0.0.1:9/g/X#secret")
                    .unwrap();
            });
            assert_eq!(ended, Err(words::LINK_UNREGISTERED.to_owned()));
            assert!(!printed.contains("secret"), "{printed}");
            let (ended, printed) = followed(|reports| {
                reports.report("ABCD", GuestReport::Registered).unwrap();
                reports
                    .ready("ABCD", "http://127.0.0.1:9/g/X#secret")
                    .unwrap();
                let close = GuestLinkClose::TurnedOff;
                reports
                    .report("ABCD", GuestReport::Closed { close })
                    .unwrap();
            });
            assert_eq!(ended, Ok(()));
            assert!(printed.contains("#secret"), "{printed}");
            let (ended, _) = followed(|reports| {
                let close = GuestLinkClose::BillingRefused(GuestBillingRefusal::Forbidden);
                reports
                    .report("ABCD", GuestReport::Closed { close })
                    .unwrap();
            });
            assert_eq!(
                ended,
                Err(words::closed_unbilled("ABCD", words::BILLING_FORBIDDEN))
            );
        }

        /// A host that minted nothing says why in its own sentence; one that closed the request
        /// before any answer is said to have closed it; one that goes after answering
        /// stopped before the link closed; and a link the host closed because it stopped is
        /// an error, not the owner's turn-off.
        #[test]
        fn a_refusal_an_unanswered_close_and_a_host_gone_mid_link_are_said_apart() {
            let followed = |answer: fn(GuestLinkRequest)| {
                let (asker, served) = UnixStream::pair().expect("pair");
                let client = GuestLinkClient::open(asker, &any_open()).expect("ask");
                answer(GuestLinkRequest::read(served).expect("a request"));
                follow(client, &AtomicBool::new(false), &mut Vec::new())
            };
            assert_eq!(
                followed(|request| request.refuse(GuestOpenRefusal::NotServed).unwrap()),
                Err(words::HOST_NOT_SERVED.to_owned())
            );
            assert_eq!(
                followed(|request| request.refuse(GuestOpenRefusal::MicRequiresInput).unwrap()),
                Err(rdx_words::mic::cli::GUEST_MIC_NEEDS_INPUT.to_owned())
            );
            assert_eq!(
                followed(|request| {
                    let (mut reports, _) = request.accept().unwrap();
                    reports.report("ABCD", GuestReport::Dialing).unwrap();
                }),
                Err(words::HOST_LOST.to_owned())
            );
            assert_eq!(
                followed(|request| {
                    let (mut reports, _) = request.accept().unwrap();
                    let close = GuestLinkClose::HostStopped;
                    reports
                        .report("ABCD", GuestReport::Closed { close })
                        .unwrap();
                }),
                Err(words::closed_host_stopped("ABCD"))
            );
            let (asker, older) = UnixStream::pair().expect("pair");
            let client = GuestLinkClient::open(asker, &any_open()).expect("ask");
            drop(older);
            assert_eq!(
                follow(client, &AtomicBool::new(false), &mut Vec::new()),
                Err(words::HOST_UNANSWERED.to_owned())
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZ";

    /// `list` and `revoke <id>` are words of their own; the id is taken in any case, or as
    /// the whole link it belongs to, and nothing else is, in the words that say what an id is.
    #[test]
    fn list_and_revoke_take_one_guest_link_id_in_any_case_or_as_the_whole_link() {
        let parsed = parse_links;
        assert_eq!(parsed(&["list"]), Some(Ok(LinksCommand::List)));
        let revoke = Some(Ok(LinksCommand::Revoke { id: ID.into() }));
        for typed in [
            ID.to_owned(),
            ID.to_lowercase(),
            format!("https://relay.getrdx.io/g/{ID}#secretsecret"),
            format!("http://127.0.0.1:9/g/{}?x=1", ID.to_lowercase()),
        ] {
            assert_eq!(parsed(&["revoke", &typed]), revoke, "{typed}");
        }
        for typed in [
            "",
            "abc",
            "ABCDEFGHIJKLMNOPQRSTUVWXY1",
            "ABCDEFGHIJKLMNOPQRSTUVWXYZ2",
            "https://relay.getrdx.io/g/short#secret",
            "https://relay.getrdx.io/",
        ] {
            assert_eq!(
                parsed(&["revoke", typed]),
                Some(Err(words::REVOKE_BAD_ID)),
                "{typed:?}"
            );
        }
        for args in [&["list", "now"][..], &["revoke"], &["revoke", ID, "now"]] {
            assert_eq!(parsed(args), Some(Err(USAGE)), "{args:?}");
        }
        // Everything else is the flags of a link to mint, judged by `parse`.
        for args in [&[][..], &["--input"], &["lists"], &["off"]] {
            assert_eq!(parsed(args), None, "{args:?}");
        }
    }
}
