//! The single instance between two real processes: this test process runs the app, and a
//! second process, started from this test binary (`launched_app`) or from a copy of it
//! (another build), is the launch. Each test has an instance directory of its own, which
//! also holds the owner's lock, so no test meets the installed app or another test. They
//! run on macOS and Linux only: on Windows the instance and the owner are the channel's
//! one pipe each, which a test must not take from, or hand a launch to, the PC's own app.

use super::*;
use crate::test_support::{Asked, Services, Windows, WAIT};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::Receiver;
use std::sync::Condvar;
use zeroize::Zeroizing;

mod interface;

/// What the launched process prints of how its launch went.
const MARK: &str = "rdx-app-instance-test: ";
/// Where the launched process finds the test's instance.
const PLACE_VARIABLE: &str = "RDX_APP_INSTANCE_TEST_PLACE";
/// The launched process's arguments, one to a line.
const ARGUMENTS_VARIABLE: &str = "RDX_APP_INSTANCE_TEST_ARGUMENTS";

/// A test's own instance directory.
struct Spot {
    root: crate::test_support::Root,
}

impl Spot {
    fn new() -> Self {
        Self {
            root: crate::test_support::Root::short("instance"),
        }
    }

    fn describe(&self) -> String {
        self.root.path()
    }

    fn place(&self) -> Place {
        place_at(self.describe())
    }
}

fn place_at(description: String) -> Place {
    Place {
        directory: PathBuf::from(description),
        slot: Slot::Viewer,
    }
}

/// The shell's lifetime as the app tells it, with what `probe` found when it was told.
struct Lifetime {
    ended: Mutex<Option<bool>>,
    changed: Condvar,
    probe: Box<dyn Fn() -> bool + Send + Sync>,
}

impl Lifetime {
    fn new() -> Arc<Self> {
        Self::probing(Box::new(|| true))
    }

    fn probing(probe: Box<dyn Fn() -> bool + Send + Sync>) -> Arc<Self> {
        Arc::new(Self {
            ended: Mutex::new(None),
            changed: Condvar::new(),
            probe,
        })
    }

    /// What the probe found when the app ended, once it has, within [`WAIT`].
    fn wait_ended(&self) -> Option<bool> {
        let ended = self.ended.lock().unwrap();
        let waited = self
            .changed
            .wait_timeout_while(ended, WAIT, |ended| ended.is_none());
        *waited.unwrap().0
    }

    fn has_ended(&self) -> bool {
        self.ended.lock().unwrap().is_some()
    }
}

impl AppLifetime for Lifetime {
    fn end(&self) {
        let found = (self.probe)();
        let mut ended = self.ended.lock().unwrap();
        assert!(ended.is_none(), "the app was ended twice");
        *ended = Some(found);
        self.changed.notify_all();
    }
}

/// The app this test process runs as the channel's instance.
struct App {
    instance: Instance,
    lifetime: Arc<Lifetime>,
    asked: Receiver<Asked>,
}

/// The guest links the shell was handed, as they came, and whether it says it took them.
struct Guests {
    sent: Mutex<std::sync::mpsc::Sender<String>>,
    is_taken: bool,
}

impl GuestLinks for Guests {
    fn open_guest_link(&self, link: Zeroizing<String>) -> bool {
        let _ = self.sent.lock().unwrap().send(link.as_str().to_owned());
        self.is_taken
    }
}

/// Claims `spot` for this process, which must find it free, and starts the app there with
/// `launch`, as the macOS shell does: with no way to open a guest link handed to it.
fn running(spot: &Spot, launch: Launch, lifetime: Arc<Lifetime>) -> App {
    started_at(spot, launch, lifetime, None)
}

/// [`running`], as the Windows shell starts the app: the guest links later launches hand to
/// it come out of the receiver.
fn running_with_guests(
    spot: &Spot,
    launch: Launch,
    lifetime: Arc<Lifetime>,
) -> (App, Receiver<String>) {
    with_guests(spot, launch, lifetime, true)
}

/// [`running_with_guests`], with a shell that takes the links handed to it or, where
/// `is_taken` is false, one whose UI thread could not be reached.
fn with_guests(
    spot: &Spot,
    launch: Launch,
    lifetime: Arc<Lifetime>,
    is_taken: bool,
) -> (App, Receiver<String>) {
    let (sent, links) = std::sync::mpsc::channel();
    let guests: Arc<dyn GuestLinks> = Arc::new(Guests {
        sent: Mutex::new(sent),
        is_taken,
    });
    (started_at(spot, launch, lifetime, Some(guests)), links)
}

fn started_at(
    spot: &Spot,
    launch: Launch,
    lifetime: Arc<Lifetime>,
    guests: Option<Arc<dyn GuestLinks>>,
) -> App {
    let Ok(Served::Here(claimed)) = claim_at(spot.place(), &launch) else {
        panic!("a free instance place was not claimed");
    };
    let services = Arc::new(Services {
        root: spot.describe(),
        settings: None,
    });
    let (windows, asked) = Windows::new();
    let instance = claimed
        .start(launch, services, windows, lifetime.clone(), guests)
        .unwrap();
    App {
        instance,
        lifetime,
        asked,
    }
}

impl Drop for App {
    /// Quits the app, so that its owner and its threads are gone with the test.
    fn drop(&mut self) {
        self.instance.quit();
        let _ = self.lifetime.wait_ended();
    }
}

/// A copy of this test binary: another file, so another build, with the same code.
struct OtherBuild(PathBuf);

impl OtherBuild {
    fn new() -> Self {
        let this = std::env::current_exe().unwrap();
        let name = format!(
            "rdx-app-other-build-{}{}",
            &rdx_control::nonce().unwrap()[..16],
            std::env::consts::EXE_SUFFIX
        );
        let copy = this.with_file_name(name);
        {
            // Written while no process is being started here: one forked meanwhile would hold
            // the copy open for writing until it runs, and starting the copy would then fail
            // with "text file busy" (ETXTBSY).
            let _starting = starting();
            std::fs::copy(&this, &copy).unwrap();
        }
        let other = Self(copy);
        other.start_once();
        other
    }

    /// Starts the copy once, to its end, before a test times anything with it. macOS assesses
    /// a new file before its first start runs, which takes seconds, one file after another,
    /// and so would land inside the time the app gives a launch.
    fn start_once(&self) {
        let listing = {
            let _starting = starting();
            Command::new(&self.0)
                .args(["--list", "--exact", "instance::tests::launched_app"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap()
        };
        let (status, _) = finished(listing);
        assert!(status.success(), "{status:?}");
    }
}

impl Drop for OtherBuild {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Taken while this test process starts a process, and while a test looks whether an
/// owner's lock is free. A process being started holds a copy of every descriptor of this
/// one until it runs, those closed on exec included: a lock that an owner here let go of
/// looks held meanwhile, while another test starts its launch.
static STARTING: Mutex<()> = Mutex::new(());

fn starting() -> MutexGuard<'static, ()> {
    STARTING.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Launches `binary` as the app with `arguments`, against `spot`.
fn launched(binary: &Path, spot: &Spot, arguments: &[String]) -> Child {
    let _starting = starting();
    Command::new(binary)
        .args(["--exact", "instance::tests::launched_app", "--ignored"])
        .args(["--nocapture", "--test-threads=1"])
        .env(PLACE_VARIABLE, spot.describe())
        .env(ARGUMENTS_VARIABLE, arguments.join("\n"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap()
}

/// A probe of whether the channel's owner lock in `spot` is free, as a launch that takes
/// over would find it: no owner holds it, here or in another process.
fn owner_lock_is_free(spot: &Spot) -> Box<dyn Fn() -> bool + Send + Sync> {
    let directory = spot.root.0.clone();
    Box::new(move || {
        let _starting = starting();
        rdx_client_owner::acquire_in(&directory).is_ok()
    })
}

/// How a launched process ended, and the lines it printed of its launch.
fn finished(mut child: Child) -> (ExitStatus, Vec<String>) {
    let stdout = child.stdout.take().unwrap();
    let reading = std::thread::spawn(move || {
        let lines = BufReader::new(stdout).lines().map_while(Result::ok);
        // The harness writes the test's name on the line before its output.
        let marked = lines.filter_map(|line| Some(line.split_once(MARK)?.1.to_owned()));
        marked.collect::<Vec<_>>()
    });
    let deadline = Instant::now() + WAIT * 2;
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("the launched process never ended");
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    (status, reading.join().unwrap())
}

/// The launched process of the tests below: claims the test's place with its arguments,
/// and says how its launch went. As the instance it starts the app, shows no window and
/// so ends at once, since it is never launched for a bootstrap of its own.
#[test]
#[ignore = "the launched process of the instance tests, which start it themselves"]
fn launched_app() {
    let place = std::env::var(PLACE_VARIABLE).expect("launched by an instance test");
    let arguments = std::env::var(ARGUMENTS_VARIABLE).unwrap();
    let arguments: Vec<String> = arguments
        .split('\n')
        .filter(|argument| !argument.is_empty())
        .map(str::to_owned)
        .collect();
    // `rdx update` asks an older app to quit as the Windows shell's `--rdx-quit` does.
    if arguments == ["--rdx-quit"] {
        match ask_to_quit_at(place_at(place)) {
            Ok(answer) => println!("{MARK}quit {answer:?}"),
            Err(error) => println!("{MARK}refused {:?}", error.kind()),
        }
        return;
    }
    let launch = launch(&arguments).unwrap();
    match claim_at(place_at(place.clone()), &launch) {
        Ok(Served::HandedOver) => println!("{MARK}handed-over"),
        Ok(Served::Here(claimed)) => {
            println!("{MARK}here");
            let lifetime = Lifetime::new();
            let services = Arc::new(Services {
                root: place,
                settings: None,
            });
            let (windows, _asked) = Windows::new();
            let instance = claimed
                .start(launch, services, windows, lifetime.clone(), None)
                .unwrap();
            instance.windows(0, 0);
            assert_eq!(lifetime.wait_ended(), Some(true), "the app did not end");
        }
        Err(error) => println!("{MARK}refused {:?}", error.kind()),
    }
}

/// A launch without arguments reaches the running app, which raises its home window; the
/// launched process ends with nothing left to do.
#[test]
fn a_launch_without_arguments_raises_the_running_apps_home_window() {
    let spot = Spot::new();
    let app = running(&spot, Launch::Home, Lifetime::new());
    app.instance.windows(1, 0);
    let this = std::env::current_exe().unwrap();
    let (status, said) = finished(launched(&this, &spot, &[]));
    assert!(status.success(), "{status:?}");
    assert_eq!(said, ["handed-over"]);
    assert_eq!(app.asked.recv_timeout(WAIT), Ok(Asked::Home));
    assert!(!app.lifetime.has_ended());
}

/// A launch for a guest link hands its link to the running app, which gives it to its shell
/// as it came and raises no home window: an app of its build kept only by a window, and an
/// app of another build that shows a session. The launched process ends with nothing left to
/// do, and the app goes on.
#[test]
fn a_guest_link_launch_hands_its_link_to_the_running_app() {
    let link = "rdx://guest/relay.example/g/0123456789abcdef#the-secret-of-the-link";
    let arguments = ["--rdx-guest".to_owned(), link.to_owned()];
    let other = OtherBuild::new();
    let this = std::env::current_exe().unwrap();
    for (binary, running_sessions) in [(this.as_path(), 0), (other.0.as_path(), 1)] {
        let spot = Spot::new();
        let (app, links) = running_with_guests(&spot, Launch::Home, Lifetime::new());
        app.instance.windows(1, running_sessions);
        let (status, said) = finished(launched(binary, &spot, &arguments));
        assert!(status.success(), "{status:?}");
        assert_eq!(said, ["handed-over"], "running sessions {running_sessions}");
        assert_eq!(links.recv_timeout(WAIT).as_deref(), Ok(link));
        assert!(
            app.asked.try_recv().is_err(),
            "the app took it for another launch"
        );
        assert!(
            !app.lifetime.has_ended(),
            "running sessions {running_sessions}"
        );
    }
}

/// A guest link handed over keeps the app from when the launch is told it opens until the
/// shell says it has taken it, as a bootstrap being served does: the last window closing
/// meanwhile does not end the app with the link in hand, and another build's launch is not
/// given way to. Once taken, the link keeps the app no more.
#[test]
fn a_guest_link_handed_over_keeps_the_app_until_its_shell_has_taken_it() {
    let link = "rdx://guest/relay.example/g/0123456789abcdef#the-secret-of-the-link";
    let arguments = ["--rdx-guest".to_owned(), link.to_owned()];
    let this = std::env::current_exe().unwrap();
    let spot = Spot::new();
    let (app, links) = running_with_guests(&spot, Launch::Home, Lifetime::new());
    app.instance.windows(1, 0);
    let (status, said) = finished(launched(&this, &spot, &arguments));
    assert!(status.success(), "{status:?}");
    assert_eq!(said, ["handed-over"]);
    assert_eq!(links.recv_timeout(WAIT).as_deref(), Ok(link));
    app.instance.windows(0, 0);
    assert!(
        !app.lifetime.has_ended(),
        "the app ended with a guest link its shell had not taken"
    );
    let other = OtherBuild::new();
    let (status, said) = finished(launched(&other.0, &spot, &[]));
    assert!(status.success(), "{status:?}");
    assert_eq!(
        said,
        ["handed-over"],
        "another build took over the link's app"
    );
    assert_eq!(app.asked.recv_timeout(WAIT), Ok(Asked::Home));
    assert!(!app.lifetime.has_ended());
    app.instance.guest_taken();
    assert_eq!(app.lifetime.wait_ended(), Some(true), "the app did not end");
}

/// A launch that must not become the app (a guest link's, whose link would stay on the app's
/// command line for its whole life) hands its link to the app that runs without starting one;
/// where none runs it starts one, which is given nothing, and hands the link to it as a later
/// launch would, never holding the instance itself. Where none can be started it fails at once
/// and leaves the instance free.
#[test]
fn a_launch_handed_over_only_starts_the_app_where_none_runs_and_never_becomes_it() {
    let link = "rdx://guest/relay.example/g/0123456789abcdef#the-secret-of-the-link";
    let launch = Launch::Guest(Zeroizing::new(link.to_owned()));

    let spot = Spot::new();
    let (app, links) = running_with_guests(&spot, Launch::Home, Lifetime::new());
    app.instance.windows(1, 0);
    let mut is_started = false;
    let handed = hand_over_at(spot.place(), &launch, || {
        is_started = true;
        Ok(())
    });
    assert!(handed.is_ok(), "{handed:?}");
    assert!(!is_started, "an app was started beside the one that runs");
    assert_eq!(links.recv_timeout(WAIT).as_deref(), Ok(link));
    drop(app);

    let spot = Spot::new();
    let mut started = None;
    let handed = hand_over_at(spot.place(), &launch, || {
        // This test process stands for the app the launch starts, which claims the instance
        // with nothing but the home launch.
        let (app, links) = running_with_guests(&spot, Launch::Home, Lifetime::new());
        app.instance.windows(1, 0);
        started = Some((app, links));
        Ok(())
    });
    assert!(handed.is_ok(), "{handed:?}");
    let (app, links) = started.expect("no app was started");
    assert_eq!(links.recv_timeout(WAIT).as_deref(), Ok(link));
    assert!(!app.lifetime.has_ended());
    drop(app);

    let spot = Spot::new();
    let handed = hand_over_at(spot.place(), &launch, || Err(io::Error::other("no start")));
    assert_eq!(
        handed.map_err(|error| error.to_string()),
        Err("no start".to_owned())
    );
    assert!(
        matches!(claim_at(spot.place(), &Launch::Home), Ok(Served::Here(_))),
        "the launch kept the instance"
    );
}

/// The app a guest link's launch starts where none runs (`--rdx-guest-pending`) waits for the
/// link that launch hands over, with no window open meanwhile, and ends once its shell took
/// it and showed nothing more; one that no link reaches ends once the hand-over's bound has
/// passed, as an app with no window does. Where an app runs already, a pending launch hands
/// it nothing and raises nothing.
#[test]
fn a_pending_guest_launch_waits_for_its_link_and_ends_where_none_came() {
    let link = "rdx://guest/relay.example/g/0123456789abcdef#the-secret-of-the-link";
    let arguments = ["--rdx-guest".to_owned(), link.to_owned()];
    let this = std::env::current_exe().unwrap();

    let spot = Spot::new();
    let (app, links) = running_with_guests(&spot, Launch::GuestPending, Lifetime::new());
    app.instance.windows(0, 0);
    assert!(
        !app.lifetime.has_ended(),
        "the app ended before its link came"
    );
    let (status, said) = finished(launched(&this, &spot, &arguments));
    assert!(status.success(), "{status:?}");
    assert_eq!(said, ["handed-over"]);
    assert_eq!(links.recv_timeout(WAIT).as_deref(), Ok(link));
    app.instance.windows(0, 0);
    assert!(!app.lifetime.has_ended(), "the app ended with its link");
    app.instance.guest_taken();
    assert_eq!(app.lifetime.wait_ended(), Some(true), "the app did not end");
    assert!(app.asked.try_recv().is_err(), "the app raised a window");

    let spot = Spot::new();
    let (app, _links) = running_with_guests(&spot, Launch::GuestPending, Lifetime::new());
    app.instance.windows(0, 0);
    assert!(!app.lifetime.has_ended(), "the app did not wait");
    assert_eq!(
        app.lifetime.wait_ended(),
        Some(true),
        "the app to which no link came did not end"
    );

    let spot = Spot::new();
    let app = running(&spot, Launch::Home, Lifetime::new());
    app.instance.windows(1, 0);
    let pending = ["--rdx-guest-pending".to_owned()];
    let (status, said) = finished(launched(&this, &spot, &pending));
    assert!(status.success(), "{status:?}");
    assert_eq!(said, ["handed-over"]);
    assert!(
        app.asked.try_recv().is_err(),
        "the pending launch raised a window"
    );
    assert!(!app.lifetime.has_ended());
}

/// A guest link the shell could not take (its UI thread is gone) is refused, so the launch
/// does not say it opens; and it keeps nothing: the app ends with its last window.
#[test]
fn a_guest_link_its_shell_could_not_take_is_refused_and_keeps_nothing() {
    let link = "rdx://guest/relay.example/g/0123456789abcdef#the-secret-of-the-link";
    let arguments = ["--rdx-guest".to_owned(), link.to_owned()];
    let this = std::env::current_exe().unwrap();
    let spot = Spot::new();
    let (app, links) = with_guests(&spot, Launch::Home, Lifetime::new(), false);
    app.instance.windows(1, 0);
    let (status, said) = finished(launched(&this, &spot, &arguments));
    assert!(status.success(), "{status:?}");
    assert_eq!(said, ["refused Unsupported"]);
    assert_eq!(links.recv_timeout(WAIT).as_deref(), Ok(link));
    app.instance.windows(0, 0);
    assert_eq!(app.lifetime.wait_ended(), Some(true), "the app did not end");
}

/// An app whose shell opens no guest link handed to it (the macOS shell, to which the system
/// hands its links itself) refuses one at once, and the launch says so; the app goes on.
#[test]
fn an_app_that_opens_no_guest_links_refuses_a_guest_launch_at_once() {
    let link = "rdx://guest/relay.example/g/0123456789abcdef#the-secret-of-the-link";
    let spot = Spot::new();
    let app = running(&spot, Launch::Home, Lifetime::new());
    app.instance.windows(1, 1);
    let this = std::env::current_exe().unwrap();
    let arguments = ["--rdx-guest".to_owned(), link.to_owned()];
    let (status, said) = finished(launched(&this, &spot, &arguments));
    assert!(status.success(), "{status:?}");
    assert_eq!(said, ["refused Unsupported"]);
    assert!(
        app.asked.try_recv().is_err(),
        "the app took it for another launch"
    );
    assert!(!app.lifetime.has_ended());
}

/// An app kept only by windows without a running session gives way to another build's
/// launch: it ends, without raising anything, and the launched process takes the instance
/// and serves its launch itself.
#[test]
fn another_builds_launch_takes_over_an_app_kept_only_by_windows() {
    let spot = Spot::new();
    let app = running(&spot, Launch::Home, Lifetime::new());
    app.instance.windows(1, 0);
    let other = OtherBuild::new();
    let (status, said) = finished(launched(&other.0, &spot, &[]));
    assert!(status.success(), "{status:?}");
    assert_eq!(said, ["here"], "the launch did not take over");
    assert_eq!(app.lifetime.wait_ended(), Some(true), "the app did not end");
    assert!(app.asked.try_recv().is_err(), "the app took the launch");
}

/// A launch this build cannot read, as a later build may send: an app kept only by windows
/// gives way to it, answered before the app ends; an app with a running session cannot
/// serve it and says so at once, and goes on.
#[test]
fn a_launch_this_build_cannot_read_takes_over_an_app_kept_only_by_windows() {
    use std::io::{Read, Write};
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;
    for (running_sessions, answer, is_ended) in [(0, "give_way", true), (1, "busy", false)] {
        let spot = Spot::new();
        let client: Arc<Mutex<Option<UnixStream>>> = Arc::default();
        let held = client.clone();
        // When the app ends, its answer must already wait in the launch's socket.
        let is_answered = move || {
            let held = held.lock().unwrap();
            let fd = held.as_ref().unwrap().as_raw_fd();
            let mut byte = 0u8;
            let flags = libc::MSG_PEEK | libc::MSG_DONTWAIT;
            // SAFETY: one byte into a local, from an open socket of the test's own.
            let peeked = unsafe { libc::recv(fd, (&raw mut byte).cast(), 1, flags) };
            peeked == 1
        };
        let lifetime = Lifetime::probing(Box::new(is_answered));
        let app = running(&spot, Launch::Home, lifetime);
        app.instance.windows(1, running_sessions);
        let path = spot.root.0.join("app-instance.sock");
        let mut stream = UnixStream::connect(path).unwrap();
        stream.set_read_timeout(Some(WAIT)).unwrap();
        *client.lock().unwrap() = Some(stream.try_clone().unwrap());
        let later = br#"{"schema_version":2,"kind":"home","build":null,"display":1}"#;
        stream
            .write_all(&(later.len() as u32).to_be_bytes())
            .unwrap();
        stream.write_all(later).unwrap();
        // The answer is read only once the app has ended: the probe looks for it in this
        // same socket, and would find nothing once it was read.
        if is_ended {
            let ended = app.lifetime.wait_ended();
            assert_eq!(ended, Some(true), "the app ended before it answered");
        }
        let mut length = [0; 4];
        stream.read_exact(&mut length).unwrap();
        let mut reply = vec![0; u32::from_be_bytes(length) as usize];
        stream.read_exact(&mut reply).unwrap();
        let expected = format!(r#"{{"kind":"{answer}"}}"#);
        assert_eq!(String::from_utf8(reply).unwrap(), expected);
        if !is_ended {
            assert!(!app.lifetime.has_ended(), "the app with a session ended");
        }
        assert!(app.asked.try_recv().is_err(), "the app took the launch");
    }
}

/// A launch whose running app neither serves it nor gives way fails at once, rather than
/// trying again until its CLI has given up: where the app says it cannot take it, and
/// where its answer is one this build cannot read, as a later build's may be.
#[test]
fn a_launch_the_running_app_cannot_take_fails_at_once() {
    use std::io::Write;
    for (answer, kind) in [
        (r#"{"kind":"busy"}"#, io::ErrorKind::ResourceBusy),
        (r#"{"kind":"moved"}"#, io::ErrorKind::InvalidData),
    ] {
        let spot = Spot::new();
        let holding = spot.place().hold().unwrap().unwrap();
        let answering = std::thread::spawn(move || {
            let mut stream = holding.next(WAIT).unwrap().expect("no launch came");
            let heard = wire::read_request(&mut stream, WAIT);
            assert!(matches!(heard, Heard::Request(_)), "{heard:?}");
            let length = u32::try_from(answer.len()).unwrap().to_be_bytes();
            stream.write_all(&length).unwrap();
            stream.write_all(answer.as_bytes()).unwrap();
            holding
        });
        let claimed = claim_at(spot.place(), &Launch::Home);
        let holding = answering.join().unwrap();
        let Err(error) = claimed else {
            panic!("{answer}: the launch was served");
        };
        assert_eq!(error.kind(), kind, "{answer}: {error}");
        drop(holding);
    }
}

/// A CLI's bootstrap socket in the test's place, as `rdx join` makes one.
struct Cli {
    listener: std::os::unix::net::UnixListener,
    socket: String,
    nonce: String,
}

impl Cli {
    fn new(spot: &Spot) -> Self {
        use std::os::unix::fs::PermissionsExt;
        let nonce = rdx_control::nonce().unwrap();
        let path = spot.root.0.join(format!("launch-{}.sock", &nonce[..16]));
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let only_this_account = std::fs::Permissions::from_mode(0o600);
        std::fs::set_permissions(&path, only_this_account).unwrap();
        listener.set_nonblocking(true).unwrap();
        let socket = path.to_str().unwrap().to_owned();
        Self {
            listener,
            socket,
            nonce,
        }
    }

    fn arguments(&self) -> Vec<String> {
        let flag = "--rdx-public".to_owned();
        vec![flag, self.socket.clone(), self.nonce.clone()]
    }

    /// Waits for the launch's answer as `rdx join` does: the owner it names is reached on
    /// the owner's socket, whose hello must name the same owner, and only then is the
    /// answer confirmed. None where the launch closed the socket unanswered.
    fn attach(&self, spot: &Spot) -> Option<OwnerInstance> {
        let (stream, owner) = self.hello()?;
        self.confirm(spot, stream, owner);
        Some(owner)
    }

    /// Reaches the owner the launch named on `stream`, whose hello must name it, and then
    /// confirms the answer.
    fn confirm(
        &self,
        spot: &Spot,
        mut stream: std::os::unix::net::UnixStream,
        owner: OwnerInstance,
    ) {
        use rdx_control::client_owner::wire::{read_terminal_event, TerminalEvent};
        use rdx_control::viewer::{self, Message};
        let path = spot.root.0.join("client-owner.sock");
        let mut terminal = std::os::unix::net::UnixStream::connect(path).unwrap();
        terminal.set_read_timeout(Some(WAIT)).unwrap();
        let hello = read_terminal_event(&mut terminal).unwrap();
        assert!(
            matches!(hello, TerminalEvent::Hello { owner: reached } if reached == owner),
            "the owner named is not the one that serves"
        );
        let nonce = self.nonce.clone();
        viewer::write(&mut stream, Message::ViewerAttached { nonce }).unwrap();
    }

    /// The launch's answer, not yet confirmed, and the owner it names. None where the
    /// launch closed the socket unanswered.
    fn hello(&self) -> Option<(std::os::unix::net::UnixStream, OwnerInstance)> {
        use rdx_control::viewer::{self, Message};
        let deadline = Instant::now() + WAIT;
        let mut stream = loop {
            match self.listener.accept() {
                Ok((stream, _)) => break stream,
                Err(_) if Instant::now() < deadline => std::thread::sleep(RETRY_PAUSE),
                Err(error) => panic!("no launch answered: {error}"),
            }
        };
        stream.set_nonblocking(false).unwrap();
        stream.set_read_timeout(Some(WAIT)).unwrap();
        match viewer::read(&mut stream) {
            Ok(Message::ViewerHello { nonce, owner }) if nonce == self.nonce => {
                Some((stream, owner))
            }
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => None,
            other => panic!("the launch answered {other:?}"),
        }
    }
}

/// A CLI's bootstrap is served by the running app, which starts an owner for it, where the
/// launch is of the app's own build, or the app shows a running session whatever build the
/// launch is: the launched process names that owner to its CLI and ends, and the app goes
/// on.
#[test]
fn a_bootstrap_gets_an_owner_from_an_app_of_its_build_or_with_a_running_session() {
    let other = OtherBuild::new();
    let this = std::env::current_exe().unwrap();
    for (binary, running_sessions) in [(this.as_path(), 0), (other.0.as_path(), 1)] {
        let spot = Spot::new();
        let app = running(&spot, Launch::Home, Lifetime::new());
        app.instance.windows(1, running_sessions);
        let cli = Cli::new(&spot);
        let child = launched(binary, &spot, &cli.arguments());
        let owner = cli.attach(&spot);
        let (status, said) = finished(child);
        assert!(status.success(), "{status:?}");
        assert!(owner.is_some(), "running sessions {running_sessions}");
        assert_eq!(said, ["handed-over"], "running sessions {running_sessions}");
        assert!(
            !app.lifetime.has_ended(),
            "running sessions {running_sessions}"
        );
    }
}

/// A bootstrap the app cannot get an owner for is failed at once, and the launch says why:
/// where another owner (the WebRTC viewer's) holds the channel's owner lock, that; where no
/// owner can start for another reason, not that. The CLI's socket is closed unanswered well
/// inside the fifteen seconds the CLI waits, and the app neither takes the lock nor ends.
#[test]
fn a_bootstrap_the_app_cannot_get_an_owner_for_fails_at_once_and_says_why() {
    for (is_lock_held, expected) in [(true, "refused AddrInUse"), (false, "refused Other")] {
        let spot = Spot::new();
        let webrtc_owner =
            is_lock_held.then(|| rdx_client_owner::acquire_in(&spot.root.0).unwrap());
        if !is_lock_held {
            // Not a socket where the owner's socket goes: no owner can start here.
            std::fs::write(spot.root.0.join("client-owner.sock"), b"").unwrap();
        }
        let app = running(&spot, Launch::Home, Lifetime::new());
        app.instance.windows(1, 0);
        let cli = Cli::new(&spot);
        let started = Instant::now();
        let this = std::env::current_exe().unwrap();
        let child = launched(&this, &spot, &cli.arguments());
        assert_eq!(cli.attach(&spot), None, "the bootstrap was answered");
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "the CLI waited out"
        );
        let (status, said) = finished(child);
        assert!(status.success(), "{status:?}");
        assert_eq!(said, [expected]);
        assert!(!app.lifetime.has_ended(), "{expected}");
        drop(webrtc_owner);
    }
}

/// An app kept only by windows without a running session, whose owner has nothing left to
/// do, gives way to another build's bootstrap: its owner closes and lets go of the lock
/// before the app ends, and the launched process takes the instance and answers its CLI
/// with an owner of its own build.
#[test]
fn another_builds_bootstrap_takes_over_an_app_whose_owner_has_nothing_to_do() {
    let spot = Spot::new();
    let lifetime = Lifetime::probing(owner_lock_is_free(&spot));
    let app = running(&spot, Launch::Home, lifetime);
    app.instance.windows(1, 0);
    let this = std::env::current_exe().unwrap();
    let first = Cli::new(&spot);
    let child = launched(&this, &spot, &first.arguments());
    let served = first
        .attach(&spot)
        .expect("a launch of its build was not served");
    assert_eq!(finished(child).1, ["handed-over"]);
    let other = OtherBuild::new();
    let second = Cli::new(&spot);
    let child = launched(&other.0, &spot, &second.arguments());
    let taken = second
        .attach(&spot)
        .expect("another build's launch was not answered");
    let (status, said) = finished(child);
    assert!(status.success(), "{status:?}");
    assert_eq!(said, ["here"], "the app served another build's launch");
    assert_ne!(taken, served, "the old build's owner was named");
    let ended = app.lifetime.wait_ended();
    assert_eq!(ended, Some(true), "the app ended before its owner let go");
}

/// An app launched for a CLI's bootstrap answers it, and ends only once its owner has
/// closed and let go of the lock: where it shows no window (as its shell says at once,
/// before the owner has started), after the owner idled out; and where the person quits
/// with a session window open, after the owner drained.
#[test]
fn a_bootstrap_launch_is_answered_and_the_app_ends_once_its_owner_let_go_of_the_lock() {
    for is_quit in [false, true] {
        let spot = Spot::new();
        let lifetime = Lifetime::probing(owner_lock_is_free(&spot));
        let cli = Cli::new(&spot);
        let launch = launch(&cli.arguments()).unwrap();
        let app = running(&spot, launch, lifetime);
        if !is_quit {
            app.instance.windows(0, 0);
        }
        assert!(cli.attach(&spot).is_some(), "quit: {is_quit}");
        if is_quit {
            app.instance.windows(1, 1);
            app.instance.quit();
        }
        let ended = app.lifetime.wait_ended();
        assert_eq!(ended, Some(true), "quit: {is_quit}");
    }
}

/// While the app's own bootstrap waits for its CLI to confirm the answer, the app is live:
/// a later launch, of its build or another, is served at once, the app raises its home
/// window for a launch without arguments, neither ends nor gives up on its CLI, and the
/// launched process ends with nothing left to do.
#[test]
fn a_launch_is_served_while_the_apps_own_bootstrap_waits_for_its_cli() {
    let other = OtherBuild::new();
    let this = std::env::current_exe().unwrap();
    for binary in [this.as_path(), other.0.as_path()] {
        let spot = Spot::new();
        let cli = Cli::new(&spot);
        let launch = launch(&cli.arguments()).unwrap();
        let app = running(&spot, launch, Lifetime::new());
        app.instance.windows(1, 0);
        let (mut unconfirmed, _) = cli.hello().expect("the bootstrap was not answered");
        let (status, said) = finished(launched(binary, &spot, &[]));
        assert!(status.success(), "{status:?}");
        assert_eq!(said, ["handed-over"], "{binary:?}");
        assert_eq!(app.asked.recv_timeout(WAIT), Ok(Asked::Home));
        assert!(!app.lifetime.has_ended(), "{binary:?}");
        // The launch was served while the app still waited for the CLI, not after.
        unconfirmed.set_nonblocking(true).unwrap();
        let waited = std::io::Read::read(&mut unconfirmed, &mut [0; 1]);
        let is_waiting = waited.is_err_and(|error| error.kind() == io::ErrorKind::WouldBlock);
        assert!(is_waiting, "the app gave up on its CLI first: {binary:?}");
    }
}

/// Once the app named its owner to a handed-over bootstrap, that owner counts as having work
/// until the CLI reached it: another build's launch landing meanwhile, while the app keeps
/// only a window, is served rather than given way to, and the CLI then reaches the owner it
/// was named.
#[test]
fn an_owner_named_to_a_cli_is_not_given_away_before_the_cli_reaches_it() {
    let spot = Spot::new();
    let app = running(&spot, Launch::Home, Lifetime::new());
    app.instance.windows(1, 0);
    let other = OtherBuild::new();
    let this = std::env::current_exe().unwrap();
    let cli = Cli::new(&spot);
    let child = launched(&this, &spot, &cli.arguments());
    let (unconfirmed, owner) = cli.hello().expect("the bootstrap was not answered");
    let (status, said) = finished(launched(&other.0, &spot, &[]));
    assert!(status.success(), "{status:?}");
    assert_eq!(said, ["handed-over"], "the app gave its named owner away");
    assert_eq!(app.asked.recv_timeout(WAIT), Ok(Asked::Home));
    cli.confirm(&spot, unconfirmed, owner);
    let (status, said) = finished(child);
    assert!(status.success(), "{status:?}");
    assert_eq!(said, ["handed-over"]);
    assert!(!app.lifetime.has_ended(), "the app ended under its CLI");
}

/// A bootstrap launch that took the instance but whose app never starts (its shell failed
/// first) fails its CLI at once, rather than leaving it to wait out its fifteen seconds.
#[test]
fn a_bootstrap_whose_app_never_starts_fails_its_cli_at_once() {
    let spot = Spot::new();
    let cli = Cli::new(&spot);
    let launch = launch(&cli.arguments()).unwrap();
    let Ok(Served::Here(claimed)) = claim_at(spot.place(), &launch) else {
        panic!("a free instance place was not claimed");
    };
    let started = Instant::now();
    // The CLI waits for its answer meanwhile, as `rdx join` does.
    let dropping = std::thread::spawn(move || drop(claimed));
    assert!(cli.hello().is_none(), "the bootstrap was answered");
    dropping.join().unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(15),
        "the CLI waited out"
    );
}

/// `rdx update` asks an older app to quit by starting that app's own file with `--rdx-quit`,
/// and the quit must never reach an app of another build, such as the current one a join
/// started meanwhile. An app of the asking build quits, ending the session it shows; an app
/// of another build goes on, even one kept only by a window, which another build's launch
/// would take over; and with no app running there is nothing to quit, and the instance is
/// left free.
#[test]
fn a_quit_ends_only_an_app_of_its_own_build() {
    let quit = ["--rdx-quit".to_owned()];
    let this = std::env::current_exe().unwrap();
    let spot = Spot::new();
    let app = running(&spot, Launch::Home, Lifetime::new());
    app.instance.windows(1, 1);
    let (status, said) = finished(launched(&this, &spot, &quit));
    assert!(status.success(), "{status:?}");
    assert_eq!(said, ["quit Quitting"]);
    assert_eq!(
        app.lifetime.wait_ended(),
        Some(true),
        "the app did not quit"
    );

    let spot = Spot::new();
    let app = running(&spot, Launch::Home, Lifetime::new());
    app.instance.windows(1, 0);
    let other = OtherBuild::new();
    let (status, said) = finished(launched(&other.0, &spot, &quit));
    assert!(status.success(), "{status:?}");
    assert_eq!(said, ["quit Kept"]);
    assert!(
        !app.lifetime.has_ended(),
        "another build's quit ended the app"
    );
    assert!(
        app.asked.try_recv().is_err(),
        "the quit was taken for a launch"
    );

    let spot = Spot::new();
    let (status, said) = finished(launched(&this, &spot, &quit));
    assert!(status.success(), "{status:?}");
    assert_eq!(said, ["quit NotRunning"]);
    assert!(
        matches!(claim_at(spot.place(), &Launch::Home), Ok(Served::Here(_))),
        "the quit kept the instance"
    );
}

/// Dropping an `Instance` without calling `quit` stops its background listener thread and
/// releases the instance lock without invoking `AppLifetime::end`.
#[test]
fn dropping_an_instance_without_quit_releases_its_lock() {
    let spot = Spot::new();
    let lifetime = Lifetime::new();
    let Ok(Served::Here(claimed)) = claim_at(spot.place(), &Launch::Home) else {
        panic!("a free instance place was not claimed");
    };
    let services = Arc::new(Services {
        root: spot.describe(),
        settings: None,
    });
    let (windows, _asked) = Windows::new();
    let instance = claimed
        .start(Launch::Home, services, windows, lifetime.clone(), None)
        .unwrap();
    instance.windows(1, 0);
    assert!(spot.place().hold().unwrap().is_none());
    drop(instance);
    // The instance lock is a close-on-exec `flock`: coordinate with `launched` via `starting()`
    // and retry briefly in case another test module in this process is mid-fork/exec.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let held = {
            let _starting = starting();
            spot.place().hold().unwrap()
        };
        if held.is_some() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "dropping Instance leaked the instance lock"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!lifetime.has_ended());
}
