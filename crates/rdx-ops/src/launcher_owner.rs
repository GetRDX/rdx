use std::{env, io};

const VARIABLE: &str = "RDX_LAUNCHER_OWNER_FD";
#[cfg(windows)]
const WINDOWS_VARIABLE: &str = "RDX_LAUNCHER_OWNER_PROCESSES";
#[cfg(any(target_os = "macos", target_os = "linux"))]
const GREETING: &[u8] = b"RDX-LAUNCHER-OWNER/1\n";

pub struct LauncherOwner {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    channel: std::fs::File,
    #[cfg(windows)]
    wrapper: std::os::windows::io::OwnedHandle,
    #[cfg(windows)]
    parent: std::os::windows::io::OwnedHandle,
    live: std::cell::Cell<bool>,
}

impl LauncherOwner {
    pub fn capture() -> io::Result<Option<Self>> {
        #[cfg(windows)]
        {
            let processes = env::var_os(WINDOWS_VARIABLE);
            let unix_channel = env::var_os(VARIABLE);
            env::remove_var(WINDOWS_VARIABLE);
            env::remove_var(VARIABLE);
            if unix_channel.is_some() {
                return Err(invalid());
            }
            let Some(processes) = processes else {
                return Ok(None);
            };
            let value = processes.to_str().ok_or_else(invalid)?;
            let pids = parse_windows_processes(value, unsafe {
                windows_sys::Win32::System::Threading::GetCurrentProcessId()
            })?;
            Self::from_processes(pids).map(Some)
        }

        #[cfg(not(windows))]
        {
            let value = env::var_os(VARIABLE);
            env::remove_var(VARIABLE);
            let Some(value) = value else {
                return Ok(None);
            };
            if value != "3" {
                return Err(invalid());
            }
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            {
                use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
                if unsafe { libc::fcntl(3, libc::F_GETFD) } < 0 {
                    return Err(invalid());
                }
                let inherited = unsafe { OwnedFd::from_raw_fd(3) };
                let duplicate =
                    unsafe { libc::fcntl(inherited.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 4) };
                drop(inherited);
                if duplicate < 0 {
                    return Err(invalid());
                }
                let channel = unsafe { std::fs::File::from_raw_fd(duplicate) };
                Self::from_channel(channel, std::time::Duration::from_secs(2)).map(Some)
            }
            #[cfg(not(any(target_os = "macos", target_os = "linux")))]
            Err(invalid())
        }
    }

    #[cfg(windows)]
    fn from_processes(pids: WindowsOwnerPids) -> io::Result<Self> {
        use windows_sys::Win32::System::Threading::GetCurrentProcess;

        let parent = open_process(pids.parent)?;
        let wrapper = open_process(pids.wrapper)?;
        let parent_started = process_created(&parent)?;
        let wrapper_started = process_created(&wrapper)?;
        let native_started = process_created_raw(unsafe { GetCurrentProcess() })?;
        if parent_started >= wrapper_started || wrapper_started >= native_started {
            return Err(invalid());
        }
        let owner = Self {
            wrapper,
            parent,
            live: std::cell::Cell::new(true),
        };
        if !owner.alive() {
            return Err(invalid());
        }
        Ok(owner)
    }

    #[cfg(all(feature = "test-support", windows))]
    pub fn test_from_processes(wrapper: u32, parent: u32) -> io::Result<Self> {
        Ok(Self {
            wrapper: open_process(wrapper)?,
            parent: open_process(parent)?,
            live: std::cell::Cell::new(true),
        })
    }

    #[cfg(windows)]
    pub fn alive(&self) -> bool {
        if !self.live.get() {
            return false;
        }
        let live = process_is_live(&self.wrapper) && process_is_live(&self.parent);
        self.live.set(live);
        live
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub fn from_channel(
        mut channel: std::fs::File,
        timeout: std::time::Duration,
    ) -> io::Result<Self> {
        use std::{io::Read, os::fd::AsRawFd, os::unix::fs::FileTypeExt, time::Instant};
        let fd = channel.as_raw_fd();
        let kind = channel.metadata()?.file_type();
        if kind.is_socket() {
            let mut kind = 0;
            let mut size = std::mem::size_of_val(&kind) as libc::socklen_t;
            let mut address: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
            let mut address_size = std::mem::size_of_val(&address) as libc::socklen_t;
            if unsafe {
                libc::getsockopt(
                    fd,
                    libc::SOL_SOCKET,
                    libc::SO_TYPE,
                    (&mut kind as *mut libc::c_int).cast(),
                    &mut size,
                )
            } != 0
                || kind != libc::SOCK_STREAM
                || unsafe {
                    libc::getpeername(
                        fd,
                        (&mut address as *mut libc::sockaddr_storage).cast(),
                        &mut address_size,
                    )
                } != 0
                || address.ss_family as libc::c_int != libc::AF_UNIX
            {
                return Err(invalid());
            }
        } else if !kind.is_fifo() {
            return Err(invalid());
        }
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0
            || flags & libc::O_ACCMODE == libc::O_WRONLY
            || unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0
            || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0
        {
            return Err(invalid());
        }
        let deadline = Instant::now() + timeout;
        let mut received = [0u8; GREETING.len()];
        let mut offset = 0;
        while offset < received.len() {
            if Instant::now() >= deadline {
                return Err(invalid());
            }
            match channel.read(&mut received[offset..]) {
                Ok(0) => return Err(invalid()),
                Ok(count) => offset += count,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(_) => return Err(invalid()),
            }
        }
        if received != GREETING {
            return Err(invalid());
        }
        let owner = Self {
            channel,
            live: std::cell::Cell::new(true),
        };
        if !owner.alive() {
            return Err(invalid());
        }
        Ok(owner)
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub fn alive(&self) -> bool {
        use std::os::fd::AsRawFd;
        if !self.live.get() {
            return false;
        }
        let mut descriptor = libc::pollfd {
            fd: self.channel.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let result = unsafe { libc::poll(&mut descriptor, 1, 0) };
        let alive = if result < 0 {
            io::Error::last_os_error().kind() == io::ErrorKind::Interrupted
        } else {
            descriptor.revents == 0
        };
        self.live.set(alive);
        alive
    }
}

#[cfg(windows)]
struct WindowsOwnerPids {
    wrapper: u32,
    parent: u32,
}

#[cfg(windows)]
fn parse_windows_processes(value: &str, current_pid: u32) -> io::Result<WindowsOwnerPids> {
    let mut parts = value.split(':');
    let (Some("1"), Some(wrapper), Some(parent), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(invalid());
    };
    fn pid(value: &str) -> Option<u32> {
        if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        value.parse::<u32>().ok().filter(|pid| *pid != 0)
    }
    let wrapper = pid(wrapper).ok_or_else(invalid)?;
    let parent = pid(parent).ok_or_else(invalid)?;
    if wrapper == parent || wrapper == current_pid || parent == current_pid {
        return Err(invalid());
    }
    Ok(WindowsOwnerPids { wrapper, parent })
}

#[cfg(windows)]
fn open_process(pid: u32) -> io::Result<std::os::windows::io::OwnedHandle> {
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use windows_sys::Win32::{
        Storage::FileSystem::SYNCHRONIZE,
        System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
    };

    let handle = unsafe { OpenProcess(SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return Err(invalid());
    }
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

#[cfg(windows)]
fn process_created(handle: &std::os::windows::io::OwnedHandle) -> io::Result<u64> {
    use std::os::windows::io::AsRawHandle;
    process_created_raw(handle.as_raw_handle())
}

#[cfg(windows)]
fn process_created_raw(handle: windows_sys::Win32::Foundation::HANDLE) -> io::Result<u64> {
    use windows_sys::Win32::{Foundation::FILETIME, System::Threading::GetProcessTimes};

    let mut created = FILETIME::default();
    let mut exited = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    if unsafe { GetProcessTimes(handle, &mut created, &mut exited, &mut kernel, &mut user) } == 0 {
        return Err(invalid());
    }
    Ok((u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
}

#[cfg(windows)]
fn process_is_live(handle: &std::os::windows::io::OwnedHandle) -> bool {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::{Foundation::WAIT_TIMEOUT, System::Threading::WaitForSingleObject};

    unsafe { WaitForSingleObject(handle.as_raw_handle(), 0) == WAIT_TIMEOUT }
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, "The npm launcher owner channel is invalid or closed. Run RDX again from its matching launcher.")
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use std::{
        io::Read,
        os::windows::io::AsRawHandle,
        process::{Child, Command, Stdio},
    };
    use windows_sys::Win32::Foundation::{GetHandleInformation, HANDLE_FLAG_INHERIT};

    #[test]
    fn parses_only_distinct_nonzero_process_ids() {
        let pids = parse_windows_processes("1:42:17", 8).unwrap();
        assert_eq!((pids.wrapper, pids.parent), (42, 17));
        for value in [
            "",
            "1",
            "0:42:17",
            "1:42",
            "1:42:17:9",
            "1:0:17",
            "1:42:0",
            "1:42:42",
            "1:8:17",
            "1:42:8",
            "1:-1:17",
            "1:+42:17",
            "1: 42:17",
            "1:4294967296:17",
            "1:42:seventeen",
        ] {
            assert!(parse_windows_processes(value, 8).is_err(), "{value}");
        }
    }

    #[test]
    fn owner_process_helper() {
        if env::var_os("RDX_OWNER_TEST_WAIT").is_some() {
            let _ = io::stdin().read_to_end(&mut Vec::new());
        }
    }

    fn child() -> Child {
        Command::new(env::current_exe().unwrap())
            .args([
                "--exact",
                "launcher_owner::windows_tests::owner_process_helper",
            ])
            .env("RDX_OWNER_TEST_WAIT", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    }

    #[test]
    fn pinned_handles_are_noninheritable_and_loss_is_monotonic() {
        let mut parent = child();
        let mut wrapper = child();
        let parent_handle = open_process(parent.id()).unwrap();
        let wrapper_handle = open_process(wrapper.id()).unwrap();
        for handle in [&parent_handle, &wrapper_handle] {
            let mut flags = 0;
            assert_ne!(
                unsafe { GetHandleInformation(handle.as_raw_handle(), &mut flags) },
                0
            );
            assert_eq!(flags & HANDLE_FLAG_INHERIT, 0);
            assert!(process_is_live(handle));
        }
        let owner = LauncherOwner {
            wrapper: wrapper_handle,
            parent: parent_handle,
            live: std::cell::Cell::new(true),
        };
        assert!(owner.alive());
        drop(parent.stdin.take());
        assert!(parent.wait().unwrap().success());
        assert!(!owner.alive());
        assert!(!owner.alive());
        drop(wrapper.stdin.take());
        assert!(wrapper.wait().unwrap().success());
    }

    #[test]
    fn later_processes_cannot_claim_the_current_process_as_a_child() {
        let mut parent = child();
        let mut wrapper = child();
        let pids = WindowsOwnerPids {
            wrapper: wrapper.id(),
            parent: parent.id(),
        };
        assert!(LauncherOwner::from_processes(pids).is_err());
        drop(parent.stdin.take());
        drop(wrapper.stdin.take());
        assert!(parent.wait().unwrap().success());
        assert!(wrapper.wait().unwrap().success());
    }
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests {
    use super::*;
    use std::{
        fs::File,
        io::Write,
        os::fd::{AsRawFd, OwnedFd},
        os::unix::net::UnixStream,
        time::Duration,
    };

    fn channel() -> (File, UnixStream) {
        let (reader, writer) = UnixStream::pair().unwrap();
        (File::from(OwnedFd::from(reader)), writer)
    }

    #[test]
    fn owner_is_live_until_eof_and_has_close_on_exec() {
        let (reader, mut writer) = channel();
        writer.write_all(GREETING).unwrap();
        let owner = LauncherOwner::from_channel(reader, Duration::from_millis(50)).unwrap();
        assert!(owner.alive());
        assert_ne!(
            unsafe { libc::fcntl(owner.channel.as_raw_fd(), libc::F_GETFD) } & libc::FD_CLOEXEC,
            0
        );
        drop(writer);
        assert!(!owner.alive());
        assert!(!owner.alive());
    }

    #[test]
    fn unexpected_data_permanently_ends_ownership() {
        let (reader, mut writer) = channel();
        writer.write_all(GREETING).unwrap();
        let owner = LauncherOwner::from_channel(reader, Duration::from_millis(50)).unwrap();
        writer.write_all(b"unexpected").unwrap();
        assert!(!owner.alive());
        assert!(!owner.alive());
    }

    #[test]
    fn greeting_is_exact_bounded_and_requires_live_peer() {
        for bytes in [
            b"wrong\n".as_slice(),
            GREETING,
            b"RDX-LAUNCHER-OWNER/1\nextra",
        ] {
            let (reader, mut writer) = channel();
            writer.write_all(bytes).unwrap();
            drop(writer);
            assert!(LauncherOwner::from_channel(reader, Duration::from_millis(20)).is_err());
        }
        let (reader, _writer) = channel();
        assert!(LauncherOwner::from_channel(reader, Duration::from_millis(10)).is_err());
        let (reader, mut writer) = channel();
        writer.write_all(b"RDX-LAUNCHER-OWNER/1\nextra").unwrap();
        assert!(LauncherOwner::from_channel(reader, Duration::from_millis(20)).is_err());
        assert!(LauncherOwner::from_channel(
            File::open(std::env::current_exe().unwrap()).unwrap(),
            Duration::from_millis(10)
        )
        .is_err());
        assert!(LauncherOwner::from_channel(
            File::open("/dev/null").unwrap(),
            Duration::from_millis(10)
        )
        .is_err());
    }
}
