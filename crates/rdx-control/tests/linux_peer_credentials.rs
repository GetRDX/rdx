#![cfg(target_os = "linux")]

use rdx_control::same_user;
use std::{
    fs, io,
    os::unix::{fs::PermissionsExt, net::UnixListener, process::CommandExt},
    path::PathBuf,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const CHILD_TEST: &str = "distinct_uid_child_helper";
const SOCKET_ENV: &str = "RDX_TEST_DISTINCT_UID_SOCKET";
const DISTINCT_UID: u32 = 65_534;

struct TestDirectory {
    path: PathBuf,
    cleaned: bool,
}

impl TestDirectory {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "rdx-peer-credentials-{}",
            &rdx_control::nonce().unwrap()[..16]
        ));
        fs::create_dir(&path).unwrap();
        Self {
            path,
            cleaned: false,
        }
    }

    fn cleanup(mut self) {
        fs::remove_file(self.path.join("peer.sock")).unwrap();
        fs::remove_dir(&self.path).unwrap();
        self.cleaned = true;
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        if !self.cleaned {
            let _ = fs::remove_file(self.path.join("peer.sock"));
            let _ = fs::remove_dir(&self.path);
        }
    }
}

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn wait(mut self, deadline: Instant) -> io::Result<std::process::ExitStatus> {
        loop {
            if let Some(status) = self.0.as_mut().unwrap().try_wait()? {
                self.0.take();
                return Ok(status);
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "child timed out"));
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(child) = self.0.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[test]
#[ignore = "requires a root Linux container"]
fn distinct_uid_child_helper() {
    assert_eq!(unsafe { libc::geteuid() }, DISTINCT_UID);
    let path = std::env::var_os(SOCKET_ENV).expect("child socket path");
    let stream = std::os::unix::net::UnixStream::connect(path).unwrap();
    assert!(same_user(&stream).is_err());
}

#[test]
#[ignore = "requires a root Linux container"]
fn distinct_uid_is_rejected_at_sync_boundary_linux_container() {
    assert_eq!(unsafe { libc::geteuid() }, 0, "test requires root");
    let directory = TestDirectory::new();
    let socket_path = directory.path.join("peer.sock");
    let listener = UnixListener::bind(&socket_path).unwrap();
    listener.set_nonblocking(true).unwrap();
    fs::set_permissions(&directory.path, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o666)).unwrap();

    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", CHILD_TEST, "--ignored", "--nocapture"])
        .env(SOCKET_ENV, &socket_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command.gid(DISTINCT_UID).uid(DISTINCT_UID);
    let child = ChildGuard(Some(command.spawn().unwrap()));
    let accept_deadline = Instant::now() + Duration::from_secs(5);
    let peer = loop {
        match listener.accept() {
            Ok((peer, _)) => break Ok(peer),
            Err(error)
                if error.kind() == io::ErrorKind::WouldBlock
                    && Instant::now() < accept_deadline =>
            {
                thread::sleep(Duration::from_millis(10));
            }
            Err(error) => break Err(error),
        }
    };
    let rejected = peer.as_ref().is_ok_and(|peer| same_user(peer).is_err());
    let status = child.wait(Instant::now() + Duration::from_secs(5));
    drop(listener);

    assert!(rejected, "server accepted a distinct effective UID");
    assert!(status.unwrap().success(), "child boundary check failed");
    directory.cleanup();
}
