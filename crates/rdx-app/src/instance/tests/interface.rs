//! The interface's own slot between two real processes, as the viewer's instance tests run
//! theirs: this test process holds the slot, and a second process, started from this test
//! binary (`launched_interface`) or from a copy of it (another build), is the launch.

use super::*;
use crate::instance::interface::claim_interface_at;
use std::sync::mpsc;
use std::thread::{self, ThreadId};

/// What the interface was told, and on which thread.
type Told = Receiver<(InterfaceEvent, ThreadId)>;

/// The interface's events as they came, with the thread each came on.
fn listening() -> (Arc<dyn Fn(InterfaceEvent) + Send + Sync>, Told) {
    let (sent, told) = mpsc::channel();
    let sent = Mutex::new(sent);
    let on = move |event| {
        let _ = sent.lock().unwrap().send((event, thread::current().id()));
    };
    (Arc::new(on), told)
}

fn interface_place(spot: &Spot) -> Place {
    let mut place = spot.place();
    place.slot = Slot::Interface;
    place
}

/// The interface this test process runs, holding the slot of `spot`.
struct Interface {
    instance: InterfaceInstance,
    told: Told,
}

impl Interface {
    /// The next event within [`WAIT`], wherever it came from.
    fn next(&self) -> Option<InterfaceEvent> {
        self.told.recv_timeout(WAIT).ok().map(|(event, _)| event)
    }
}

impl Drop for Interface {
    /// Quits, so that its thread lets go of the slot with the test.
    fn drop(&mut self) {
        self.instance.quit();
    }
}

/// Claims the interface slot of `spot` for this process, which must find it free.
fn holding_interface(spot: &Spot) -> Interface {
    let (on, told) = listening();
    let Ok(InterfaceServed::Here(instance)) = claim_interface_at(interface_place(spot), on) else {
        panic!("a free interface slot was not claimed");
    };
    Interface { instance, told }
}

/// Launches `binary` as the interface with `arguments`, against `spot`.
fn interface_launch(binary: &Path, spot: &Spot, arguments: &[&str]) -> Child {
    let _starting = starting();
    Command::new(binary)
        .args(["--exact", "instance::tests::interface::launched_interface"])
        .args(["--ignored", "--nocapture", "--test-threads=1"])
        .env(PLACE_VARIABLE, spot.describe())
        .env(ARGUMENTS_VARIABLE, arguments.join("\n"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap()
}

/// Hands the interface slot of `spot` a home launch that names no build, which it cannot
/// read as any build's, and returns its answer as it came on the wire.
fn unreadable_launch(spot: &Spot) -> String {
    use std::io::{Read, Write};
    let path = spot.root.0.join("interface-instance.sock");
    let mut stream = std::os::unix::net::UnixStream::connect(path).unwrap();
    stream.set_read_timeout(Some(WAIT)).unwrap();
    let later = br#"{"schema_version":2,"kind":"home","build":null,"display":1}"#;
    stream
        .write_all(&(later.len() as u32).to_be_bytes())
        .unwrap();
    stream.write_all(later).unwrap();
    let mut length = [0; 4];
    stream.read_exact(&mut length).unwrap();
    let mut reply = vec![0; u32::from_be_bytes(length) as usize];
    stream.read_exact(&mut reply).unwrap();
    String::from_utf8(reply).unwrap()
}

/// Claims the interface slot of `spot` for this process and quits it at once, and says
/// whether the slot was free to take.
fn is_free(spot: &Spot) -> bool {
    let (on, _told) = listening();
    match claim_interface_at(interface_place(spot), on) {
        Ok(InterfaceServed::Here(instance)) => {
            instance.quit();
            true
        }
        _ => false,
    }
}

/// The launched process of the tests below: claims the test's interface slot, or asks it to
/// quit (`--rdx-quit`), and says how that went. Where it holds the slot it reports nothing
/// open, and so ends at once.
#[test]
#[ignore = "the launched process of the interface tests, which start it themselves"]
fn launched_interface() {
    let place = std::env::var(PLACE_VARIABLE).expect("launched by an interface test");
    let mut place = place_at(place);
    place.slot = Slot::Interface;
    if std::env::var(ARGUMENTS_VARIABLE).unwrap() == "--rdx-quit" {
        match ask_to_quit_at(place) {
            Ok(answer) => println!("{MARK}quit {answer:?}"),
            Err(error) => println!("{MARK}refused {:?}", error.kind()),
        }
        return;
    }
    let (on, told) = listening();
    match claim_interface_at(place, on) {
        Ok(InterfaceServed::HandedOver) => println!("{MARK}handed-over"),
        Ok(InterfaceServed::Here(instance)) => {
            println!("{MARK}here");
            instance.keep(0, 0);
            let ended = told.recv_timeout(WAIT).map(|(event, _)| event);
            assert_eq!(ended, Ok(InterfaceEvent::Quit), "the interface did not end");
        }
        Err(error) => println!("{MARK}refused {:?}", error.kind()),
    }
}

/// The viewer and the interface each hold a slot of their own in one account and channel,
/// and a launch of either reaches only its own: a second interface hands its launch over and
/// ends without a window, and the first raises its home, on the instance's own thread; a
/// viewer launch raises the viewer's home and tells the interface nothing.
#[test]
fn the_viewer_and_the_interface_each_hold_a_slot_and_take_only_their_own_launches() {
    let spot = Spot::new();
    let app = running(&spot, Launch::Home, Lifetime::new());
    app.instance.windows(1, 0);
    let interface = holding_interface(&spot);
    interface.instance.keep(1, 0);
    let this = std::env::current_exe().unwrap();

    let (status, said) = finished(interface_launch(&this, &spot, &[]));
    assert!(status.success(), "{status:?}");
    assert_eq!(said, ["handed-over"]);
    let raised = interface.told.recv_timeout(WAIT).unwrap();
    assert_eq!(raised.0, InterfaceEvent::RaiseHome);
    assert_ne!(
        raised.1,
        thread::current().id(),
        "raised on the caller's thread"
    );
    assert!(app.asked.try_recv().is_err(), "the viewer took the launch");

    let (status, said) = finished(launched(&this, &spot, &[]));
    assert!(status.success(), "{status:?}");
    assert_eq!(said, ["handed-over"]);
    assert_eq!(app.asked.recv_timeout(WAIT), Ok(Asked::Home));
    assert!(interface.told.try_recv().is_err(), "the interface took it");
    assert!(!app.lifetime.has_ended());
}

/// An interface gives way to another build's launch, and to one it cannot read: it answers,
/// is told to quit, and lets go of the slot, which the launch then holds.
#[test]
fn another_builds_launch_or_one_it_cannot_read_takes_over_the_interface() {
    let spot = Spot::new();
    let interface = holding_interface(&spot);
    interface.instance.keep(1, 0);
    let other = OtherBuild::new();
    let (status, said) = finished(interface_launch(&other.0, &spot, &[]));
    assert!(status.success(), "{status:?}");
    assert_eq!(said, ["here"], "the launch did not take over");
    assert_eq!(interface.next(), Some(InterfaceEvent::Quit));

    let spot = Spot::new();
    let interface = holding_interface(&spot);
    interface.instance.keep(1, 0);
    assert_eq!(unreadable_launch(&spot), r#"{"kind":"give_way"}"#);
    assert_eq!(interface.next(), Some(InterfaceEvent::Quit));
    assert!(is_free(&spot), "the interface kept the slot");
}

/// A pending join keeps the interface from giving way, with its home window closed: another
/// build's launch is served as its own build's (the home window is raised and the launch
/// ends), and one it cannot read is answered busy, so that `rdx join` keeps its stdin.
#[test]
fn a_pending_join_keeps_the_interface_from_giving_way() {
    let spot = Spot::new();
    let interface = holding_interface(&spot);
    interface.instance.keep(0, 1);
    let other = OtherBuild::new();
    let (status, said) = finished(interface_launch(&other.0, &spot, &[]));
    assert!(status.success(), "{status:?}");
    assert_eq!(said, ["handed-over"], "the interface gave way");
    assert_eq!(interface.next(), Some(InterfaceEvent::RaiseHome));

    assert_eq!(unreadable_launch(&spot), r#"{"kind":"busy"}"#);
    assert!(
        interface.told.try_recv().is_err(),
        "the interface was told more than one raise"
    );
    assert!(!is_free(&spot), "the interface let go of the slot");
}

/// What keeps the interface is its open windows plus its pending joins: with the home window
/// closed and a join pending it goes on; at nothing it ends, told so once, inside the call
/// on the caller's own thread, and lets go of the slot.
#[test]
fn a_pending_join_keeps_the_interface_and_it_ends_once_when_nothing_does() {
    let spot = Spot::new();
    let interface = holding_interface(&spot);
    interface.instance.keep(1, 1);
    interface.instance.keep(0, 1);
    assert!(
        interface.told.try_recv().is_err(),
        "the interface ended with a join pending"
    );
    interface.instance.keep(0, 0);
    let ended = interface.told.try_recv();
    assert_eq!(ended, Ok((InterfaceEvent::Quit, thread::current().id())));
    interface.instance.quit();
    interface.instance.keep(0, 0);
    assert!(
        interface.told.try_recv().is_err(),
        "the interface ended twice"
    );
    assert!(is_free(&spot), "the interface kept the slot");
}

/// `rdx update`'s quit request reaches the interface's slot and ends only an interface of the
/// asking build, never the viewer beside it; an interface of another build goes on and still
/// takes its own build's launches; where none runs there is nothing to quit, and the slot is
/// left free.
#[test]
fn a_quit_ends_only_an_interface_of_its_own_build_and_never_the_viewer() {
    let quit = ["--rdx-quit"];
    let this = std::env::current_exe().unwrap();
    let spot = Spot::new();
    let app = running(&spot, Launch::Home, Lifetime::new());
    app.instance.windows(1, 0);
    let interface = holding_interface(&spot);
    interface.instance.keep(1, 0);
    let (status, said) = finished(interface_launch(&this, &spot, &quit));
    assert!(status.success(), "{status:?}");
    assert_eq!(said, ["quit Quitting"]);
    assert_eq!(interface.next(), Some(InterfaceEvent::Quit));
    assert!(
        !app.lifetime.has_ended(),
        "the interface's quit ended the viewer"
    );

    let spot = Spot::new();
    let interface = holding_interface(&spot);
    interface.instance.keep(1, 0);
    let other = OtherBuild::new();
    let (status, said) = finished(interface_launch(&other.0, &spot, &quit));
    assert!(status.success(), "{status:?}");
    assert_eq!(said, ["quit Kept"]);
    // The instance takes one launch after another: had the quit ended it, that would come
    // before this launch's raise, and this launch would hold the slot.
    let (status, said) = finished(interface_launch(&this, &spot, &[]));
    assert!(status.success(), "{status:?}");
    assert_eq!(said, ["handed-over"], "another build's quit ended it");
    assert_eq!(interface.next(), Some(InterfaceEvent::RaiseHome));

    let spot = Spot::new();
    let (status, said) = finished(interface_launch(&this, &spot, &quit));
    assert!(status.success(), "{status:?}");
    assert_eq!(said, ["quit NotRunning"]);
    assert!(is_free(&spot), "the quit kept the slot");
}

/// A pending join keeps the interface from a quit of its own build too, as it does from
/// another build's launch: the quit is answered Kept and the interface is not told to quit,
/// since its end would cancel the join. Once no join is pending the same quit ends it.
#[test]
fn a_pending_join_keeps_the_interface_from_a_quit_of_its_own_build() {
    let quit = ["--rdx-quit"];
    let this = std::env::current_exe().unwrap();
    let spot = Spot::new();
    let interface = holding_interface(&spot);
    interface.instance.keep(1, 1);
    let (status, said) = finished(interface_launch(&this, &spot, &quit));
    assert!(status.success(), "{status:?}");
    assert_eq!(said, ["quit Kept"], "the quit ended a pending join");
    assert!(
        interface.told.try_recv().is_err(),
        "the interface was told to quit with a join pending"
    );

    // Still the slot's holder, which a quit then reaches.
    interface.instance.keep(1, 0);
    let (status, said) = finished(interface_launch(&this, &spot, &quit));
    assert!(status.success(), "{status:?}");
    assert_eq!(said, ["quit Quitting"]);
    assert_eq!(interface.next(), Some(InterfaceEvent::Quit));
}

/// The interface's lock and socket are this account's alone, as the viewer's are: made with
/// mode 0600 in the runtime directory, and a lock file that others may read is no slot.
#[test]
fn the_interface_slot_is_this_accounts_alone() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let spot = Spot::new();
    let _interface = holding_interface(&spot);
    // SAFETY: geteuid has no preconditions and cannot fail.
    let uid = unsafe { libc::geteuid() };
    for name in ["interface-instance.lock", "interface-instance.sock"] {
        let file = std::fs::symlink_metadata(spot.root.0.join(name)).unwrap();
        assert_eq!(file.mode() & 0o777, 0o600, "{name}");
        assert_eq!(file.uid(), uid, "{name}");
    }

    let spot = Spot::new();
    let lock = spot.root.0.join("interface-instance.lock");
    std::fs::write(&lock, b"").unwrap();
    std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o644)).unwrap();
    let (on, told) = listening();
    let refused = claim_interface_at(interface_place(&spot), on).err();
    assert_eq!(
        refused.map(|error| error.kind()),
        Some(io::ErrorKind::InvalidData)
    );
    assert!(told.try_recv().is_err());
}

/// Dropping an `InterfaceInstance` without calling `quit` stops its background listener thread
/// and releases the slot without firing `InterfaceEvent::Quit`.
#[test]
fn dropping_an_interface_instance_without_quit_releases_its_slot() {
    let spot = Spot::new();
    let (on, told) = listening();
    let Ok(InterfaceServed::Here(instance)) = claim_interface_at(interface_place(&spot), on) else {
        panic!("a free interface slot was not claimed");
    };
    instance.keep(1, 0);
    assert!(interface_place(&spot).hold().unwrap().is_none());
    drop(instance);
    assert!(
        interface_place(&spot).hold().unwrap().is_some(),
        "dropping InterfaceInstance leaked the interface slot"
    );
    assert!(told.try_recv().is_err());
}
