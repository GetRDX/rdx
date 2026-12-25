#[cfg(target_os = "linux")]
use super::RawLinux;
#[cfg(any(target_os = "windows", test))]
use super::RawReceipt;
#[cfg(any(target_os = "linux", test))]
use super::RawUnit;
use super::{
    Account, Elevation, HostChannel, Probe, RawComputer, RawControl, RawHolder, RawOs, RawProcess,
    RawSection,
};
#[cfg(any(target_os = "macos", test))]
use super::{MacService, RawJob};
#[cfg(target_os = "linux")]
use std::collections::HashMap;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
pub(super) fn read() -> RawComputer {
    read_linux()
}

#[cfg(target_os = "windows")]
pub(super) fn read() -> RawComputer {
    read_windows()
}

#[cfg(target_os = "macos")]
pub(super) fn read() -> RawComputer {
    read_macos()
}

#[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
pub(super) fn read() -> RawComputer {
    RawComputer {
        processes: RawSection::Unread,
        holders: RawSection::Unread,
        controls: Vec::new(),
        windows: RawOs::NotThisOs,
        macos: RawOs::NotThisOs,
        linux: RawOs::NotThisOs,
    }
}

#[cfg(target_os = "linux")]
fn read_linux() -> RawComputer {
    let processes = process_rows();
    let holders = port_rows(&processes);
    RawComputer {
        processes,
        holders,
        controls: control_probes(),
        windows: RawOs::NotThisOs,
        macos: RawOs::NotThisOs,
        linux: linux_units(),
    }
}

#[cfg(target_os = "linux")]
fn process_rows() -> RawSection<Vec<RawProcess>> {
    let entries = match std::fs::read_dir("/proc") {
        Ok(entries) => entries,
        Err(_) => return RawSection::Unread,
    };
    let mut rows = Vec::new();
    let mut missed = false;
    for entry in entries {
        let Ok(entry) = entry else {
            return RawSection::Unread;
        };
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        if pid == 0 {
            continue;
        }
        match exe_of(pid) {
            Exe::Failed => return RawSection::Unread,
            Exe::Gone => continue,
            Exe::Path(image) => rows.push(linux_process(pid, image)),
            Exe::Denied => {
                let comm = comm_of(pid);
                match denied_host(comm.as_deref()) {
                    DeniedHost::Other => {}
                    DeniedHost::Unseen => missed = true,
                    DeniedHost::Host(name) => {
                        missed = true;
                        rows.push(linux_process(pid, PathBuf::from(name)));
                    }
                }
            }
        }
    }
    let hides = proc_table_hides(std::fs::read_to_string("/proc/self/mountinfo"));
    if missed || hides {
        RawSection::Incomplete(rows)
    } else {
        RawSection::Read(rows)
    }
}

#[cfg(target_os = "linux")]
fn linux_process(pid: u32, image: PathBuf) -> RawProcess {
    let account = unix_account(pid);
    RawProcess {
        pid,
        image,
        terminal: controlling_terminal(pid),
        detach_mutex: false,
        logon_matches: false,
        elevation: Elevation::NotApplicable,
        own_account: owns_unix(&account),
        account,
    }
}

#[cfg(any(target_os = "linux", test))]
enum Exe {
    Path(PathBuf),
    Gone,
    Denied,
    Failed,
}

#[cfg(any(target_os = "linux", test))]
enum DeniedHost<'a> {
    Host(&'a str),
    Other,
    Unseen,
}

#[cfg(target_os = "linux")]
fn exe_of(pid: u32) -> Exe {
    classify_exe(std::fs::read_link(format!("/proc/{pid}/exe")))
}

#[cfg(any(target_os = "linux", test))]
fn classify_exe(link: io::Result<PathBuf>) -> Exe {
    match link {
        Ok(path) => Exe::Path(strip_deleted(path)),
        Err(error) if is_access(&error) => Exe::Denied,
        Err(error) if is_gone(&error) => Exe::Gone,
        Err(_) => Exe::Failed,
    }
}

/// The kernel appends ` (deleted)` while the process still runs the replaced file.
#[cfg(all(any(target_os = "linux", test), unix))]
fn strip_deleted(path: PathBuf) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    let bytes = path.as_os_str().as_bytes();
    match bytes.strip_suffix(b" (deleted)") {
        Some(kept) => PathBuf::from(std::ffi::OsStr::from_bytes(kept)),
        None => path,
    }
}

#[cfg(all(any(target_os = "linux", test), not(unix)))]
fn strip_deleted(path: PathBuf) -> PathBuf {
    match path
        .to_str()
        .and_then(|text| text.strip_suffix(" (deleted)"))
    {
        Some(kept) => PathBuf::from(kept),
        None => path,
    }
}

#[cfg(any(target_os = "linux", test))]
fn proc_table_hides(read: io::Result<String>) -> bool {
    match read {
        Ok(text) => proc_hides_other_pids(&text),
        Err(_) => true,
    }
}

#[cfg(any(target_os = "linux", test))]
fn proc_hides_other_pids(mountinfo: &str) -> bool {
    mountinfo.lines().any(|line| {
        let Some((before, after)) = line.split_once(" - ") else {
            return false;
        };
        let mut fields = before.split_whitespace();
        if fields.nth(4) != Some("/proc") {
            return false;
        }
        let mount_options = fields.next().unwrap_or("");
        let mut super_fields = after.split_whitespace();
        if super_fields.next() != Some("proc") {
            return false;
        }
        super_fields.next();
        let super_options = super_fields.next().unwrap_or("");
        hidepid_set(mount_options) || hidepid_set(super_options)
    })
}

#[cfg(any(target_os = "linux", test))]
fn hidepid_set(options: &str) -> bool {
    options
        .split(',')
        .any(|option| match option.strip_prefix("hidepid=") {
            Some("0" | "off") => false,
            Some(_) => true,
            None => false,
        })
}

#[cfg(any(target_os = "linux", test))]
fn is_access(error: &io::Error) -> bool {
    error.kind() == ErrorKind::PermissionDenied
}

#[cfg(any(target_os = "linux", test))]
fn is_gone(error: &io::Error) -> bool {
    if error.kind() == ErrorKind::NotFound {
        return true;
    }
    // `ESRCH` stays `ErrorKind::Uncategorized`, so the kind alone misses a vanished pid.
    #[cfg(unix)]
    {
        error.raw_os_error() == Some(libc::ESRCH)
    }
    #[cfg(not(unix))]
    {
        false
    }
}

#[cfg(target_os = "linux")]
fn comm_of(pid: u32) -> Option<String> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
    let name = text.trim_end_matches(['\n', '\0']);
    (!name.is_empty()).then(|| name.to_owned())
}

#[cfg(any(target_os = "linux", test))]
fn denied_host(comm: Option<&str>) -> DeniedHost<'_> {
    match comm {
        Some(name) if super::is_host_image(Path::new(name)) => DeniedHost::Host(name),
        Some(_) => DeniedHost::Other,
        None => DeniedHost::Unseen,
    }
}

#[cfg(target_os = "linux")]
fn controlling_terminal(pid: u32) -> bool {
    let Ok(text) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    terminal_in_stat(&text).unwrap_or(false)
}

/// `comm` sits in parentheses and may itself contain spaces and parentheses.
#[cfg(any(target_os = "linux", test))]
fn terminal_in_stat(stat: &str) -> Option<bool> {
    let rest = stat.rsplit_once(')')?.1;
    let mut fields = rest.split_whitespace();
    fields.next()?;
    fields.next()?;
    fields.next()?;
    fields.next()?;
    let tty: u64 = fields.next()?.parse().ok()?;
    Some(tty != 0)
}

#[cfg(target_os = "linux")]
fn unix_account(pid: u32) -> Account {
    let Ok(text) = std::fs::read_to_string(format!("/proc/{pid}/status")) else {
        return Account::Unread;
    };
    account_uid(&text)
}

#[cfg(any(target_os = "linux", test))]
fn account_uid(status: &str) -> Account {
    for line in status.lines() {
        let Some(rest) = line.strip_prefix("Uid:") else {
            continue;
        };
        let Some(uid) = rest.split_whitespace().nth(1) else {
            return Account::Unread;
        };
        return match uid.parse() {
            Ok(uid) => Account::Unix { uid },
            Err(_) => Account::Unread,
        };
    }
    Account::Unread
}

#[cfg(unix)]
fn owns_unix(account: &Account) -> bool {
    matches!(account, Account::Unix { uid } if *uid == current_euid())
}

#[cfg(target_os = "linux")]
fn port_rows(processes: &RawSection<Vec<RawProcess>>) -> RawSection<Vec<RawHolder>> {
    let tables = [
        ("tcp", super::Protocol::Tcp, false),
        ("tcp6", super::Protocol::Tcp, true),
        ("udp", super::Protocol::Udp, false),
        ("udp6", super::Protocol::Udp, true),
    ];
    let mut parsed = Vec::new();
    for (name, protocol, ipv6) in tables {
        let Ok(text) = std::fs::read_to_string(format!("/proc/net/{name}")) else {
            return RawSection::Unread;
        };
        let Some(rows) = super::proc_net::parse(&text, protocol, ipv6) else {
            return RawSection::Unread;
        };
        parsed.extend(rows);
    }
    let Some(owners) = socket_owners() else {
        return RawSection::Unread;
    };
    let rows = parsed
        .into_iter()
        .map(|row| {
            let pid = owners.get(&row.inode).copied().unwrap_or(0);
            let (image, account) = if pid == 0 {
                (None, Account::Unix { uid: row.uid })
            } else {
                holder_identity(processes, pid)
            };
            RawHolder {
                protocol: row.protocol,
                address: row.address,
                port: row.port,
                pid,
                image,
                account,
                tcp_listen: row.tcp_listen,
                udp_bind: row.udp_bind,
            }
        })
        .collect();
    RawSection::Read(rows)
}

#[cfg(target_os = "linux")]
fn holder_identity(
    processes: &RawSection<Vec<RawProcess>>,
    pid: u32,
) -> (Option<PathBuf>, Account) {
    if let RawSection::Read(rows) | RawSection::Incomplete(rows) = processes {
        if let Some(row) = rows.iter().find(|row| row.pid == pid) {
            return (Some(row.image.clone()), row.account.clone());
        }
    }
    if pid == 0 {
        return (None, Account::Unread);
    }
    let image = crate::linux_processes::image_path(pid).ok().flatten();
    (image, unix_account(pid))
}

#[cfg(target_os = "linux")]
fn socket_owners() -> Option<HashMap<u64, u32>> {
    let entries = std::fs::read_dir("/proc").ok()?;
    let mut owners = HashMap::new();
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
            .filter(|pid| *pid != 0)
        else {
            continue;
        };
        let Ok(fds) = std::fs::read_dir(format!("/proc/{pid}/fd")) else {
            continue;
        };
        for fd in fds.flatten() {
            let Ok(target) = std::fs::read_link(fd.path()) else {
                continue;
            };
            let Some(inode) = socket_inode(&target) else {
                continue;
            };
            owners.entry(inode).or_insert(pid);
        }
    }
    Some(owners)
}

#[cfg(target_os = "linux")]
fn socket_inode(target: &Path) -> Option<u64> {
    let text = target.to_string_lossy();
    let inner = text.strip_prefix("socket:[")?.strip_suffix(']')?;
    inner.parse().ok()
}

#[cfg(target_os = "linux")]
fn control_probes() -> Vec<RawControl> {
    let mut probes = Vec::new();
    for (name, channel) in [
        ("development", HostChannel::Development),
        ("release", HostChannel::Release),
    ] {
        let (current, earlier) = socket_paths(session_is_private(), current_euid(), name);
        probes.push(probe_socket(channel, &current));
        if earlier != current {
            probes.push(probe_socket(channel, &earlier));
        }
    }
    probes
}

#[cfg(unix)]
fn current_euid() -> u32 {
    unsafe { libc::geteuid() }
}

#[cfg(target_os = "linux")]
fn session_is_private() -> bool {
    let euid = current_euid();
    let session = PathBuf::from(format!("/run/user/{euid}"));
    std::fs::symlink_metadata(&session).is_ok_and(|metadata| {
        use std::os::unix::fs::MetadataExt;
        metadata.is_dir() && metadata.uid() == euid && metadata.mode() & 0o777 == 0o700
    })
}

#[cfg(any(target_os = "linux", test))]
fn socket_paths(private_session: bool, euid: u32, channel: &str) -> (PathBuf, PathBuf) {
    let earlier = PathBuf::from(format!("/tmp/rdx-{euid}-{channel}/host.sock"));
    let current = if private_session {
        PathBuf::from(format!("/run/user/{euid}/rdx-{channel}/host.sock"))
    } else {
        earlier.clone()
    };
    (current, earlier)
}

#[cfg(unix)]
fn probe_socket(channel: HostChannel, path: &Path) -> RawControl {
    let probe = match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == ErrorKind::NotFound => Probe::Absent,
        Err(_) => Probe::Unchecked,
        Ok(_) => Probe::Asked(inspect_peer(path)),
    };
    RawControl { channel, probe }
}

#[cfg(unix)]
fn inspect_peer(path: &Path) -> Option<u32> {
    let mut stream = connect_capped(path).ok()?;
    rdx_control::socket_timeout(&stream, Duration::from_secs(2)).ok()?;
    let pid = peer_pid(&stream)?;
    rdx_control::write(&mut stream, rdx_control::Message::Inspect {}).ok()?;
    match rdx_control::read_socket(&mut stream, Duration::from_secs(2)).ok()? {
        rdx_control::Message::HostState { instance, .. } if rdx_control::valid_nonce(&instance) => {
            Some(pid)
        }
        _ => None,
    }
}

#[cfg(target_os = "linux")]
fn peer_pid(stream: &std::os::unix::net::UnixStream) -> Option<u32> {
    linux_peer_pid(stream)
}

#[cfg(target_os = "macos")]
fn peer_pid(stream: &std::os::unix::net::UnixStream) -> Option<u32> {
    macos_peer_pid(stream)
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn peer_pid(stream: &std::os::unix::net::UnixStream) -> Option<u32> {
    let _ = stream;
    None
}

#[cfg(target_os = "linux")]
fn linux_peer_pid(stream: &std::os::unix::net::UnixStream) -> Option<u32> {
    use std::os::fd::AsRawFd;
    let mut credentials = std::mem::MaybeUninit::<libc::ucred>::uninit();
    let mut length = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let failed = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            credentials.as_mut_ptr().cast(),
            &mut length,
        )
    } != 0
        || length as usize != std::mem::size_of::<libc::ucred>();
    if failed {
        return None;
    }
    let credentials = unsafe { credentials.assume_init() };
    if credentials.uid != current_euid() || credentials.pid <= 0 {
        return None;
    }
    u32::try_from(credentials.pid).ok()
}

#[cfg(target_os = "macos")]
fn macos_peer_pid(stream: &std::os::unix::net::UnixStream) -> Option<u32> {
    use std::os::fd::AsRawFd;
    let fd = stream.as_raw_fd();
    let mut uid = 0;
    let mut gid = 0;
    if unsafe { libc::getpeereid(fd, &mut uid, &mut gid) } != 0 || uid != current_euid() {
        return None;
    }
    let mut pid: libc::pid_t = 0;
    let mut length = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
    let failed = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_LOCAL,
            libc::LOCAL_PEERPID,
            (&mut pid as *mut libc::pid_t).cast(),
            &mut length,
        )
    } != 0;
    if failed || pid <= 0 {
        return None;
    }
    u32::try_from(pid).ok()
}

#[cfg(unix)]
fn open_unix_socket() -> io::Result<i32> {
    #[cfg(target_os = "linux")]
    let fd = unsafe {
        libc::socket(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
            0,
        )
    };
    #[cfg(not(target_os = "linux"))]
    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    #[cfg(not(target_os = "linux"))]
    if let Err(error) = set_nonblock_cloexec(fd) {
        unsafe { libc::close(fd) };
        return Err(error);
    }
    Ok(fd)
}

#[cfg(all(unix, not(target_os = "linux")))]
fn set_nonblock_cloexec(fd: i32) -> io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(unix)]
fn connect_capped(path: &Path) -> io::Result<std::os::unix::net::UnixStream> {
    use std::os::fd::FromRawFd;
    use std::os::unix::ffi::OsStrExt;
    let fd = open_unix_socket()?;
    let socket = unsafe { std::os::unix::net::UnixStream::from_raw_fd(fd) };
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let bytes = path.as_os_str().as_bytes();
    if bytes.len() >= address.sun_path.len() {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "socket path too long",
        ));
    }
    for (dst, src) in address.sun_path.iter_mut().zip(bytes) {
        *dst = *src as libc::c_char;
    }
    connect_until(fd, &address, Instant::now() + Duration::from_secs(2))?;
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags & !libc::O_NONBLOCK) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(socket)
}

#[cfg(unix)]
fn connect_until(fd: i32, address: &libc::sockaddr_un, deadline: Instant) -> io::Result<()> {
    loop {
        let result = unsafe {
            libc::connect(
                fd,
                (address as *const libc::sockaddr_un).cast(),
                std::mem::size_of_val(address) as libc::socklen_t,
            )
        };
        if result == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::EINTR) => {}
            Some(libc::EAGAIN) => {
                if Instant::now() >= deadline {
                    return Err(io::Error::new(
                        ErrorKind::TimedOut,
                        "host control connect timed out",
                    ));
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Some(libc::EINPROGRESS) => return wait_connected(fd, deadline),
            _ => return Err(error),
        }
    }
}

#[cfg(unix)]
fn wait_connected(fd: i32, deadline: Instant) -> io::Result<()> {
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                ErrorKind::TimedOut,
                "host control connect timed out",
            ));
        }
        let millis = i32::try_from(remaining.as_millis()).unwrap_or(i32::MAX);
        let mut pollfd = libc::pollfd {
            fd,
            events: libc::POLLOUT,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut pollfd, 1, millis) };
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if ready == 0 {
            return Err(io::Error::new(
                ErrorKind::TimedOut,
                "host control connect timed out",
            ));
        }
        let mut so_error = 0i32;
        let mut size = std::mem::size_of_val(&so_error) as libc::socklen_t;
        if unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_ERROR,
                (&mut so_error as *mut i32).cast(),
                &mut size,
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        if so_error != 0 {
            return Err(io::Error::from_raw_os_error(so_error));
        }
        return Ok(());
    }
}

#[cfg(target_os = "linux")]
const SYSTEMCTL: &str = "/usr/bin/systemctl";

#[cfg(target_os = "linux")]
fn linux_units() -> RawOs<RawLinux> {
    if std::fs::symlink_metadata(SYSTEMCTL).is_err() {
        return RawOs::Unread;
    }
    let mut missing_program = false;
    let mut read = |unit: &str| match show_unit(unit) {
        Ok(state) => state,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            missing_program = true;
            RawUnit::Unreadable
        }
        Err(_) => RawUnit::Unreadable,
    };
    let found = RawLinux {
        development_sign_in: read("rdx-host-development.service"),
        development_background: read("rdx-host-development-background.service"),
        release_sign_in: read("rdx-host.service"),
        release_background: read("rdx-host-background.service"),
    };
    if missing_program {
        RawOs::Unread
    } else {
        RawOs::Read(found)
    }
}

#[cfg(target_os = "linux")]
fn show_unit(unit: &str) -> io::Result<RawUnit> {
    let output = std::process::Command::new(SYSTEMCTL)
        .args([
            "--user",
            "--no-pager",
            "show",
            "--property=LoadState",
            "--property=ActiveState",
            "--property=SubState",
            "--property=MainPID",
            unit,
        ])
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other("systemctl show failed"));
    }
    let text = String::from_utf8(output.stdout)
        .map_err(|_| io::Error::new(ErrorKind::InvalidData, "systemctl output"))?;
    parse_show(&text).ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "systemctl properties"))
}

#[cfg(any(target_os = "linux", test))]
fn parse_show(text: &str) -> Option<RawUnit> {
    let mut load = None;
    let mut active = None;
    let mut sub = None;
    let mut main_pid = None;
    for line in text.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        match key {
            "LoadState" => load = Some(value),
            "ActiveState" => active = Some(value),
            "SubState" => sub = Some(value),
            "MainPID" => main_pid = Some(value.parse().ok()?),
            _ => {}
        }
    }
    Some(classify_unit(load?, active?, sub?, main_pid?))
}

#[cfg(any(target_os = "linux", test))]
fn classify_unit(load: &str, active: &str, sub: &str, main_pid: u32) -> RawUnit {
    if load == "not-found" {
        return RawUnit::NotInstalled;
    }
    if sub == "exited" || active == "failed" || (active == "inactive" && main_pid > 0) {
        return RawUnit::Exited;
    }
    if matches!(active, "active" | "activating") && main_pid > 0 {
        return RawUnit::Running { main_pid };
    }
    if matches!(active, "active" | "activating") {
        return RawUnit::Unreadable;
    }
    if active == "inactive" && main_pid == 0 {
        return RawUnit::Inactive;
    }
    RawUnit::Unreadable
}

#[cfg(any(target_os = "windows", test))]
const RECEIPT_LIMIT: usize = 16 * 1024;

#[cfg(any(target_os = "windows", test))]
fn classify_receipt(channel: &str, bytes: &[u8]) -> RawReceipt {
    if bytes.is_empty() || bytes.len() > RECEIPT_LIMIT {
        return RawReceipt::Unreadable;
    }
    let Ok(file) = serde_json::from_slice::<ReceiptFile>(bytes) else {
        return RawReceipt::Unreadable;
    };
    if file.channel != channel {
        return RawReceipt::Unreadable;
    }
    match file.state {
        ReceiptState::Stopped => RawReceipt::Stopped,
        ReceiptState::Started {
            observed: Some(observed),
        } if observed.pid > 0 => RawReceipt::Started { pid: observed.pid },
        ReceiptState::Started { .. } => RawReceipt::Unreadable,
    }
}

#[cfg(any(target_os = "windows", test))]
#[derive(serde::Deserialize)]
struct ReceiptFile {
    channel: String,
    state: ReceiptState,
}

#[cfg(any(target_os = "windows", test))]
#[derive(serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum ReceiptState {
    Started { observed: Option<ObservedPid> },
    Stopped,
}

#[cfg(any(target_os = "windows", test))]
#[derive(serde::Deserialize)]
struct ObservedPid {
    pid: u32,
}

#[cfg(any(target_os = "windows", test))]
fn startup_receipt_path(lan_root: &Path, channel: &str) -> Option<PathBuf> {
    Some(
        lan_root
            .parent()?
            .parent()?
            .join(channel)
            .join("startup")
            .join("receipt.json"),
    )
}

#[cfg(any(target_os = "windows", test))]
fn windows_host_pipes(channel: &str, sid: &str) -> (String, String) {
    (
        format!(r"\\.\pipe\rdx-{channel}-{sid}-host"),
        format!(r"\\.\pipe\rdx-{channel}-host"),
    )
}

/// The table stores the address in network order. On this little-endian read the numeric
/// DWORD's bytes are that order.
#[cfg(any(target_os = "windows", test))]
fn windows_ipv4(dword: u32) -> std::net::Ipv4Addr {
    let bytes = dword.to_le_bytes();
    std::net::Ipv4Addr::new(bytes[0], bytes[1], bytes[2], bytes[3])
}

#[cfg(any(target_os = "windows", test))]
fn windows_port(port: u32) -> u16 {
    u16::from_be(port as u16)
}

/// `SMAppService` answers only on the host bundle's main thread. This process is the CLI,
/// so a job `launchctl print` can see is not `Enabled` or `RequiresApproval`.
#[cfg(any(target_os = "macos", test))]
fn classify_launchctl(stdout: &str, stderr: &str, success: bool) -> (MacService, RawJob) {
    if stdout.contains("Could not find service") || stderr.contains("Could not find service") {
        return (MacService::NotFound, RawJob::None);
    }
    if !success {
        return (MacService::Unreadable, RawJob::Unreadable);
    }
    match launchctl_field(stdout, "state =") {
        Some("running") => {
            match launchctl_field(stdout, "pid =").and_then(|pid| pid.parse().ok()) {
                Some(pid) if pid > 0 => (MacService::Unreadable, RawJob::Running { pid }),
                _ => (MacService::Unreadable, RawJob::Unreadable),
            }
        }
        Some("not running") => (MacService::Unreadable, RawJob::Exited),
        _ => (MacService::Unreadable, RawJob::Unreadable),
    }
}

#[cfg(any(target_os = "macos", test))]
fn launchctl_field<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    text.lines().find_map(|line| {
        line.trim()
            .strip_prefix(prefix)
            .map(str::trim)
            .filter(|value| !value.is_empty())
    })
}

#[cfg(any(target_os = "macos", test))]
fn macos_socket_paths(temp: Option<&Path>, euid: u32, channel: &str) -> (Option<PathBuf>, PathBuf) {
    let earlier = PathBuf::from(format!("/tmp/rdx-{euid}-{channel}/host.sock"));
    let current = temp.map(|dir| dir.join(format!("rdx-{channel}")).join("host.sock"));
    (current, earlier)
}

/// Prefix of `socket_fdinfo` from xnu-11215.81.4. A reply shorter than the field is skipped,
/// so a longer tail does not move these offsets and a short buffer is not an address.
#[cfg(any(target_os = "macos", test))]
const MAC_PFI: usize = 24;
#[cfg(any(target_os = "macos", test))]
const MAC_SOI_PROTOCOL: usize = 156;
#[cfg(any(target_os = "macos", test))]
const MAC_SOI_KIND: usize = 232;
#[cfg(any(target_os = "macos", test))]
const MAC_SOI_PROTO: usize = 240;
#[cfg(any(target_os = "macos", test))]
const MAC_IN_LPORT: usize = 4;
#[cfg(any(target_os = "macos", test))]
const MAC_IN_VFLAG: usize = 24;
#[cfg(any(target_os = "macos", test))]
const MAC_IN_LADDR: usize = 48;
#[cfg(any(target_os = "macos", test))]
const MAC_IN_LEN: usize = 80;
#[cfg(any(target_os = "macos", test))]
const SOCKINFO_IN: u32 = 1;
#[cfg(any(target_os = "macos", test))]
const SOCKINFO_TCP: u32 = 2;
#[cfg(any(target_os = "macos", test))]
const IPPROTO_TCP: u32 = 6;
#[cfg(any(target_os = "macos", test))]
const IPPROTO_UDP: u32 = 17;
#[cfg(any(target_os = "macos", test))]
const INI_IPV4: u8 = 1;
#[cfg(any(target_os = "macos", test))]
const INI_IPV6: u8 = 2;
#[cfg(any(target_os = "macos", test))]
const TSI_S_LISTEN: u32 = 1;

#[cfg(any(target_os = "macos", test))]
fn parse_mac_socket(bytes: &[u8]) -> Option<MacSocket> {
    let kind = read_u32(bytes, MAC_PFI + MAC_SOI_KIND)?;
    let ipproto = read_u32(bytes, MAC_PFI + MAC_SOI_PROTOCOL)?;
    let base = MAC_PFI + MAC_SOI_PROTO;
    let port = u16::from_be(read_u32(bytes, base + MAC_IN_LPORT)? as u16);
    let vflag = *bytes.get(base + MAC_IN_VFLAG)?;
    let address = mac_address(bytes, base + MAC_IN_LADDR, vflag)?;
    match (kind, ipproto) {
        (SOCKINFO_TCP, IPPROTO_TCP) => {
            let state = read_u32(bytes, base + MAC_IN_LEN)?;
            Some(MacSocket {
                protocol: super::Protocol::Tcp,
                address,
                port,
                tcp_listen: state == TSI_S_LISTEN,
                udp_bind: false,
            })
        }
        (SOCKINFO_IN, IPPROTO_UDP) => Some(MacSocket {
            protocol: super::Protocol::Udp,
            address,
            port,
            tcp_listen: false,
            udp_bind: port != 0,
        }),
        _ => None,
    }
}

#[cfg(any(target_os = "macos", test))]
fn read_u32(bytes: &[u8], at: usize) -> Option<u32> {
    let end = at.checked_add(4)?;
    Some(u32::from_le_bytes(bytes.get(at..end)?.try_into().ok()?))
}

#[cfg(any(target_os = "macos", test))]
fn mac_address(bytes: &[u8], at: usize, vflag: u8) -> Option<std::net::IpAddr> {
    if vflag & INI_IPV6 != 0 {
        let end = at.checked_add(16)?;
        let oct = bytes.get(at..end)?;
        let oct = <[u8; 16]>::try_from(oct).ok()?;
        return Some(std::net::IpAddr::V6(std::net::Ipv6Addr::from(oct)));
    }
    if vflag & INI_IPV4 != 0 {
        let start = at.checked_add(12)?;
        let end = start.checked_add(4)?;
        let oct = bytes.get(start..end)?;
        return Some(std::net::IpAddr::V4(std::net::Ipv4Addr::new(
            oct[0], oct[1], oct[2], oct[3],
        )));
    }
    None
}

#[cfg(any(target_os = "macos", test))]
struct MacSocket {
    protocol: super::Protocol,
    address: std::net::IpAddr,
    port: u16,
    tcp_listen: bool,
    udp_bind: bool,
}

#[cfg(target_os = "windows")]
fn read_windows() -> RawComputer {
    let processes = process_rows();
    let holders = port_rows(&processes);
    RawComputer {
        processes,
        holders,
        controls: control_probes(),
        windows: windows_registrations(),
        macos: RawOs::NotThisOs,
        linux: RawOs::NotThisOs,
    }
}

#[cfg(target_os = "windows")]
fn process_rows() -> RawSection<Vec<RawProcess>> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snap == INVALID_HANDLE_VALUE {
        return RawSection::Unread;
    }
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..unsafe { std::mem::zeroed() }
    };
    let logon = this_logon();
    let mut rows = Vec::new();
    let mut missed = false;
    if unsafe { Process32FirstW(snap, &mut entry) } == 0 {
        let error = unsafe { windows_sys::Win32::Foundation::GetLastError() };
        unsafe { CloseHandle(snap) };
        return if error == windows_sys::Win32::Foundation::ERROR_NO_MORE_FILES {
            RawSection::Read(rows)
        } else {
            RawSection::Unread
        };
    }
    loop {
        if entry.th32ProcessID != 0 {
            let name = snapshot_exe(&entry);
            match inspect_process(entry.th32ProcessID, &name, &logon) {
                Inspected::Skip => {}
                Inspected::Full(row) => rows.push(row),
                Inspected::Partial(row) => {
                    missed = true;
                    rows.push(row);
                }
                Inspected::Missed => missed = true,
            }
        }
        if unsafe { Process32NextW(snap, &mut entry) } == 0 {
            let error = unsafe { windows_sys::Win32::Foundation::GetLastError() };
            unsafe { CloseHandle(snap) };
            return if error == windows_sys::Win32::Foundation::ERROR_NO_MORE_FILES {
                if missed {
                    RawSection::Incomplete(rows)
                } else {
                    RawSection::Read(rows)
                }
            } else {
                RawSection::Unread
            };
        }
    }
}

#[cfg(target_os = "windows")]
enum Inspected {
    Skip,
    Full(RawProcess),
    Partial(RawProcess),
    Missed,
}

#[cfg(target_os = "windows")]
fn snapshot_exe(
    entry: &windows_sys::Win32::System::Diagnostics::ToolHelp::PROCESSENTRY32W,
) -> PathBuf {
    use std::os::windows::ffi::OsStringExt;
    let wide = &entry.szExeFile;
    let end = wide
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(wide.len());
    PathBuf::from(std::ffi::OsString::from_wide(&wide[..end]))
}

#[cfg(target_os = "windows")]
fn inspect_process(pid: u32, fallback: &Path, logon: &ThisLogon) -> Inspected {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return named_fallback(pid, fallback);
    }
    let mut buffer = vec![0u16; 32_768];
    let mut len = buffer.len() as u32;
    let ok = unsafe { QueryFullProcessImageNameW(handle, 0, buffer.as_mut_ptr(), &mut len) };
    let image =
        (ok != 0).then(|| PathBuf::from(std::ffi::OsString::from_wide(&buffer[..len as usize])));
    let (elevation, account) = elevation_and_account(handle);
    unsafe { CloseHandle(handle) };
    let Some(image) = image else {
        return match named_fallback(pid, fallback) {
            Inspected::Partial(mut row) => {
                row.logon_matches = same_logon(pid, &account, logon);
                row.elevation = elevation;
                row.own_account = owns_windows(&account, logon);
                row.account = account;
                Inspected::Partial(row)
            }
            other => other,
        };
    };
    let detach_mutex = detach_held(pid, &image);
    let logon_matches = if super::is_host_image(&image) {
        same_logon(pid, &account, logon)
    } else {
        false
    };
    Inspected::Full(RawProcess {
        pid,
        image,
        terminal: false,
        detach_mutex,
        logon_matches,
        elevation,
        own_account: owns_windows(&account, logon),
        account,
    })
}

#[cfg(target_os = "windows")]
fn named_fallback(pid: u32, name: &Path) -> Inspected {
    if name.as_os_str().is_empty() {
        return Inspected::Missed;
    }
    if !super::is_host_image(name) {
        return Inspected::Skip;
    }
    Inspected::Partial(RawProcess {
        pid,
        image: name.to_path_buf(),
        terminal: false,
        detach_mutex: detach_held(pid, name),
        logon_matches: false,
        elevation: Elevation::Unread,
        account: Account::Unread,
        own_account: false,
    })
}

#[cfg(target_os = "windows")]
struct ThisLogon {
    session: Option<u32>,
    sid: Option<rdx_windows_task::AccountSid>,
}

#[cfg(target_os = "windows")]
fn this_logon() -> ThisLogon {
    use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
    use windows_sys::Win32::System::Threading::GetCurrentProcessId;
    let mut session = 0u32;
    let session = (unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session) } != 0)
        .then_some(session);
    ThisLogon {
        session,
        sid: rdx_windows_task::current_user_sid().ok(),
    }
}

#[cfg(target_os = "windows")]
fn owns_windows(account: &Account, logon: &ThisLogon) -> bool {
    match (account, logon.sid.as_ref()) {
        (Account::Windows { sid }, Some(ours)) => ours.as_str() == sid.as_str(),
        _ => false,
    }
}

#[cfg(target_os = "windows")]
fn same_logon(pid: u32, account: &Account, logon: &ThisLogon) -> bool {
    use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
    let Account::Windows { sid } = account else {
        return false;
    };
    let Some(our_session) = logon.session else {
        return false;
    };
    let Some(our_sid) = logon.sid.as_ref() else {
        return false;
    };
    let mut host_session = 0u32;
    let host_ok = unsafe { ProcessIdToSessionId(pid, &mut host_session) };
    host_ok != 0 && host_session == our_session && our_sid.as_str() == sid.as_str()
}

#[cfg(target_os = "windows")]
fn detach_held(pid: u32, image: &Path) -> bool {
    if !super::is_host_image(image) {
        return false;
    }
    match super::channel_of(image) {
        HostChannel::Development => mutex_held(pid, "development"),
        HostChannel::Release => mutex_held(pid, "release"),
        HostChannel::Unmarked => mutex_held(pid, "development") || mutex_held(pid, "release"),
    }
}

#[cfg(target_os = "windows")]
fn mutex_held(pid: u32, channel: &str) -> bool {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenMutexW, SYNCHRONIZATION_SYNCHRONIZE};
    let name = format!("Local\\RDX-{channel}-background-host-{pid}");
    let wide: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
    let handle = unsafe { OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, 0, wide.as_ptr()) };
    if handle.is_null() {
        return false;
    }
    unsafe { CloseHandle(handle) };
    true
}

#[cfg(target_os = "windows")]
fn elevation_and_account(process: windows_sys::Win32::Foundation::HANDLE) -> (Elevation, Account) {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::Security::{TokenIntegrityLevel, TokenUser, TOKEN_QUERY, TOKEN_USER};
    use windows_sys::Win32::System::Threading::OpenProcessToken;
    let mut token = std::ptr::null_mut();
    if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) } == 0 {
        return (Elevation::Unread, Account::Unread);
    }
    let elevation = match token_bytes(token, TokenIntegrityLevel) {
        Some(storage) => integrity_of(&storage),
        None => Elevation::Unread,
    };
    let account = match token_bytes(token, TokenUser) {
        Some(storage) => {
            let sid = unsafe { &*storage.as_ptr().cast::<TOKEN_USER>() }.User.Sid;
            string_sid(sid)
        }
        None => Account::Unread,
    };
    unsafe { CloseHandle(token) };
    (elevation, account)
}

#[cfg(target_os = "windows")]
fn integrity_of(storage: &[usize]) -> Elevation {
    use windows_sys::Win32::Security::{
        GetSidSubAuthority, GetSidSubAuthorityCount, TOKEN_MANDATORY_LABEL,
    };
    use windows_sys::Win32::System::SystemServices::SECURITY_MANDATORY_HIGH_RID;
    let sid = unsafe { &*storage.as_ptr().cast::<TOKEN_MANDATORY_LABEL>() }
        .Label
        .Sid;
    if sid.is_null() {
        return Elevation::Unread;
    }
    let count = unsafe { *GetSidSubAuthorityCount(sid) };
    if count == 0 {
        return Elevation::Unread;
    }
    let level = unsafe { *GetSidSubAuthority(sid, u32::from(count) - 1) };
    if level >= SECURITY_MANDATORY_HIGH_RID as u32 {
        Elevation::Elevated
    } else {
        Elevation::Ordinary
    }
}

#[cfg(target_os = "windows")]
fn string_sid(sid: windows_sys::Win32::Security::PSID) -> Account {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    if sid.is_null() {
        return Account::Unread;
    }
    let mut text = std::ptr::null_mut();
    if unsafe { ConvertSidToStringSidW(sid, &mut text) } == 0 || text.is_null() {
        return Account::Unread;
    }
    let length = unsafe { (0..).take_while(|index| *text.add(*index) != 0).count() };
    let sid = String::from_utf16(unsafe { std::slice::from_raw_parts(text, length) }).ok();
    unsafe { LocalFree(text.cast()) };
    match sid {
        Some(sid) => Account::Windows { sid },
        None => Account::Unread,
    }
}

#[cfg(target_os = "windows")]
fn token_bytes(token: windows_sys::Win32::Foundation::HANDLE, kind: i32) -> Option<Vec<usize>> {
    use windows_sys::Win32::Foundation::{GetLastError, ERROR_INSUFFICIENT_BUFFER};
    use windows_sys::Win32::Security::GetTokenInformation;
    let mut size = 0u32;
    unsafe { GetTokenInformation(token, kind, std::ptr::null_mut(), 0, &mut size) };
    if unsafe { GetLastError() } != ERROR_INSUFFICIENT_BUFFER || size == 0 || size > 64 * 1024 {
        return None;
    }
    let mut storage = vec![0usize; (size as usize).div_ceil(std::mem::size_of::<usize>())];
    if unsafe { GetTokenInformation(token, kind, storage.as_mut_ptr().cast(), size, &mut size) }
        == 0
    {
        return None;
    }
    Some(storage)
}

#[cfg(target_os = "windows")]
fn port_rows(processes: &RawSection<Vec<RawProcess>>) -> RawSection<Vec<RawHolder>> {
    let Some(rows) = windows_ports() else {
        return RawSection::Unread;
    };
    RawSection::Read(
        rows.into_iter()
            .map(|mut row| {
                if let RawSection::Read(found) | RawSection::Incomplete(found) = processes {
                    if let Some(process) = found.iter().find(|process| process.pid == row.pid) {
                        row.image = Some(process.image.clone());
                        row.account = process.account.clone();
                    }
                }
                row
            })
            .collect(),
    )
}

#[cfg(target_os = "windows")]
fn windows_ports() -> Option<Vec<RawHolder>> {
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetExtendedTcpTable, GetExtendedUdpTable, MIB_TCP6ROW_OWNER_PID, MIB_TCPROW_OWNER_PID,
        MIB_TCP_STATE_LISTEN, MIB_UDP6ROW_OWNER_PID, MIB_UDPROW_OWNER_PID, TCP_TABLE_OWNER_PID_ALL,
        UDP_TABLE_OWNER_PID,
    };
    const AF_INET: u32 = 2;
    const AF_INET6: u32 = 23;
    let mut rows = Vec::new();
    let tcp4 = extended_table(|buffer, size| unsafe {
        GetExtendedTcpTable(buffer, size, 0, AF_INET, TCP_TABLE_OWNER_PID_ALL, 0)
    })?;
    for row in owner_rows::<MIB_TCPROW_OWNER_PID>(&tcp4)? {
        rows.push(holder(
            super::Protocol::Tcp,
            std::net::IpAddr::V4(windows_ipv4(row.dwLocalAddr)),
            windows_port(row.dwLocalPort),
            row.dwOwningPid,
            row.dwState == MIB_TCP_STATE_LISTEN as u32,
            false,
        ));
    }
    let tcp6 = extended_table(|buffer, size| unsafe {
        GetExtendedTcpTable(buffer, size, 0, AF_INET6, TCP_TABLE_OWNER_PID_ALL, 0)
    })?;
    for row in owner_rows::<MIB_TCP6ROW_OWNER_PID>(&tcp6)? {
        rows.push(holder(
            super::Protocol::Tcp,
            std::net::IpAddr::V6(std::net::Ipv6Addr::from(row.ucLocalAddr)),
            windows_port(row.dwLocalPort),
            row.dwOwningPid,
            row.dwState == MIB_TCP_STATE_LISTEN as u32,
            false,
        ));
    }
    let udp4 = extended_table(|buffer, size| unsafe {
        GetExtendedUdpTable(buffer, size, 0, AF_INET, UDP_TABLE_OWNER_PID, 0)
    })?;
    for row in owner_rows::<MIB_UDPROW_OWNER_PID>(&udp4)? {
        rows.push(holder(
            super::Protocol::Udp,
            std::net::IpAddr::V4(windows_ipv4(row.dwLocalAddr)),
            windows_port(row.dwLocalPort),
            row.dwOwningPid,
            false,
            true,
        ));
    }
    let udp6 = extended_table(|buffer, size| unsafe {
        GetExtendedUdpTable(buffer, size, 0, AF_INET6, UDP_TABLE_OWNER_PID, 0)
    })?;
    for row in owner_rows::<MIB_UDP6ROW_OWNER_PID>(&udp6)? {
        rows.push(holder(
            super::Protocol::Udp,
            std::net::IpAddr::V6(std::net::Ipv6Addr::from(row.ucLocalAddr)),
            windows_port(row.dwLocalPort),
            row.dwOwningPid,
            false,
            true,
        ));
    }
    Some(rows)
}

#[cfg(target_os = "windows")]
fn holder(
    protocol: super::Protocol,
    address: std::net::IpAddr,
    port: u16,
    pid: u32,
    tcp_listen: bool,
    udp_bind: bool,
) -> RawHolder {
    RawHolder {
        protocol,
        address,
        port,
        pid,
        image: None,
        account: Account::Unread,
        tcp_listen,
        udp_bind,
    }
}

#[cfg(target_os = "windows")]
fn extended_table(mut ask: impl FnMut(*mut std::ffi::c_void, *mut u32) -> u32) -> Option<Vec<u8>> {
    use windows_sys::Win32::Foundation::ERROR_INSUFFICIENT_BUFFER;
    let mut size = 0u32;
    let mut code = ask(std::ptr::null_mut(), &mut size);
    if code != 0 && code != ERROR_INSUFFICIENT_BUFFER {
        return None;
    }
    for _ in 0..6 {
        if size == 0 {
            return Some(Vec::new());
        }
        let mut buffer = vec![0u8; size as usize];
        code = ask(buffer.as_mut_ptr().cast(), &mut size);
        if code == 0 {
            let used = size as usize;
            if used <= buffer.len() {
                buffer.truncate(used);
            }
            return Some(buffer);
        }
        if code != ERROR_INSUFFICIENT_BUFFER {
            return None;
        }
    }
    None
}

#[cfg(target_os = "windows")]
fn owner_rows<T: Copy>(buffer: &[u8]) -> Option<Vec<T>> {
    if buffer.len() < 4 {
        return None;
    }
    let count = u32::from_le_bytes(buffer[..4].try_into().ok()?) as usize;
    let row = std::mem::size_of::<T>();
    let need = count.checked_mul(row)?.checked_add(4)?;
    if buffer.len() < need {
        return None;
    }
    let mut rows = Vec::with_capacity(count);
    for index in 0..count {
        let start = 4 + index * row;
        rows.push(unsafe { std::ptr::read_unaligned(buffer[start..].as_ptr().cast::<T>()) });
    }
    Some(rows)
}

#[cfg(target_os = "windows")]
fn control_probes() -> Vec<RawControl> {
    let sid = rdx_windows_task::current_user_sid().ok();
    let mut probes = Vec::new();
    for (name, channel) in [
        ("development", HostChannel::Development),
        ("release", HostChannel::Release),
    ] {
        match sid.as_ref() {
            Some(sid) => {
                let (current, earlier) = windows_host_pipes(name, sid.as_str());
                probes.push(probe_pipe(channel, &current));
                probes.push(probe_pipe(channel, &earlier));
            }
            None => {
                probes.push(RawControl {
                    channel,
                    probe: Probe::Unchecked,
                });
                probes.push(probe_pipe(channel, &format!(r"\\.\pipe\rdx-{name}-host")));
            }
        }
    }
    probes
}

#[cfg(target_os = "windows")]
fn probe_pipe(channel: HostChannel, name: &str) -> RawControl {
    let probe = match pipe_served(name) {
        Ok(false) => Probe::Absent,
        Ok(true) => Probe::Asked(inspect_pipe(name)),
        Err(_) => Probe::Unchecked,
    };
    RawControl { channel, probe }
}

#[cfg(target_os = "windows")]
fn pipe_served(name: &str) -> io::Result<bool> {
    use windows_sys::Win32::Foundation::{GetLastError, ERROR_FILE_NOT_FOUND, ERROR_SEM_TIMEOUT};
    use windows_sys::Win32::System::Pipes::WaitNamedPipeW;
    let wide: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
    if unsafe { WaitNamedPipeW(wide.as_ptr(), 1) } != 0 {
        return Ok(true);
    }
    match unsafe { GetLastError() } {
        ERROR_FILE_NOT_FOUND => Ok(false),
        ERROR_SEM_TIMEOUT => Ok(true),
        _ => Err(io::Error::last_os_error()),
    }
}

#[cfg(target_os = "windows")]
fn inspect_pipe(name: &str) -> Option<u32> {
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut stream = rdx_control::connect_pipe(name, deadline).ok()?;
    stream.set_write_deadline(Some(deadline));
    stream.set_read_deadline(Some(deadline));
    let pid = stream.peer_process_id().ok()?;
    if pid == 0 {
        return None;
    }
    rdx_control::write(&mut stream, rdx_control::Message::Inspect {}).ok()?;
    match rdx_control::read_socket(&mut stream, Duration::from_secs(2)).ok()? {
        rdx_control::Message::HostState { instance, .. } if rdx_control::valid_nonce(&instance) => {
            Some(pid)
        }
        _ => None,
    }
}

#[cfg(target_os = "windows")]
fn windows_registrations() -> RawOs<super::RawWindows> {
    use super::{RawTask, RawWindows, RawWindowsChannel};
    use rdx_windows_task::TaskScheduler;
    let tasks = match TaskScheduler::connect() {
        Ok(scheduler) => (
            read_task(&scheduler, "RDX Host Development"),
            read_task(&scheduler, "RDX Host"),
        ),
        Err(_) => (RawTask::Unreadable, RawTask::Unreadable),
    };
    RawOs::Read(RawWindows {
        development: RawWindowsChannel {
            task: tasks.0,
            receipt: read_receipt("development"),
        },
        release: RawWindowsChannel {
            task: tasks.1,
            receipt: read_receipt("release"),
        },
    })
}

#[cfg(target_os = "windows")]
fn read_task(scheduler: &rdx_windows_task::TaskScheduler, name: &str) -> super::RawTask {
    use super::{RawTask, TaskPrivileges};
    use rdx_windows_task::{Privileges, TaskName};
    let Ok(name) = TaskName::new(name) else {
        return RawTask::Unreadable;
    };
    match scheduler.read(&name) {
        Ok(None) => RawTask::Absent,
        Ok(Some(snapshot)) => RawTask::Registered {
            privileges: match snapshot.principal.run_level.privileges() {
                Some(Privileges::Highest) => TaskPrivileges::Highest,
                Some(Privileges::Limited) => TaskPrivileges::Limited,
                None => TaskPrivileges::Unreadable,
            },
        },
        Err(_) => RawTask::Unreadable,
    }
}

#[cfg(target_os = "windows")]
fn read_receipt(channel: &str) -> RawReceipt {
    let Ok(root) = rdx_control::installed_lan_root() else {
        return RawReceipt::Unreadable;
    };
    let Some(path) = startup_receipt_path(&root, channel) else {
        return RawReceipt::Unreadable;
    };
    let metadata = match std::fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return RawReceipt::Absent,
        Err(_) => return RawReceipt::Unreadable,
    };
    if metadata.file_type().is_symlink()
        || !metadata.is_file()
        || metadata.len() > RECEIPT_LIMIT as u64
    {
        return RawReceipt::Unreadable;
    }
    match std::fs::read(&path) {
        Ok(bytes) => classify_receipt(channel, &bytes),
        Err(error) if error.kind() == ErrorKind::NotFound => RawReceipt::Absent,
        Err(_) => RawReceipt::Unreadable,
    }
}

#[cfg(target_os = "macos")]
fn read_macos() -> RawComputer {
    let processes = process_rows();
    let holders = port_rows(&processes);
    RawComputer {
        processes,
        holders,
        controls: control_probes(),
        windows: RawOs::NotThisOs,
        macos: macos_registrations(),
        linux: RawOs::NotThisOs,
    }
}

#[cfg(target_os = "macos")]
fn process_rows() -> RawSection<Vec<RawProcess>> {
    let Some(pids) = all_pids() else {
        return RawSection::Unread;
    };
    let mut rows = Vec::new();
    let mut missed = false;
    for pid in pids {
        match image_path(pid) {
            PidMiss::Failed => return RawSection::Unread,
            PidMiss::Gone => continue,
            PidMiss::Denied | PidMiss::Missed => note_missed(pid, &mut rows, &mut missed),
            PidMiss::Unconfirmed => {
                if process_still_runs(pid) {
                    note_missed(pid, &mut rows, &mut missed);
                }
            }
            PidMiss::Path(image) => {
                let found = bsd_identity(pid);
                rows.push(RawProcess {
                    pid,
                    image,
                    terminal: found.terminal,
                    detach_mutex: false,
                    logon_matches: false,
                    elevation: Elevation::NotApplicable,
                    own_account: owns_unix(&found.account),
                    account: found.account,
                });
            }
        }
    }
    if missed {
        RawSection::Incomplete(rows)
    } else {
        RawSection::Read(rows)
    }
}

#[cfg(target_os = "macos")]
fn all_pids() -> Option<Vec<u32>> {
    let mut pids = vec![0i32; 1024];
    let count = loop {
        let bytes = unsafe {
            libc::proc_listpids(
                PROC_ALL_PIDS,
                0,
                pids.as_mut_ptr().cast(),
                (pids.len() * std::mem::size_of::<libc::pid_t>()) as i32,
            )
        };
        if bytes <= 0 {
            return None;
        }
        let count = bytes as usize / std::mem::size_of::<libc::pid_t>();
        if count < pids.len() {
            break count;
        }
        pids.resize(pids.len() * 2, 0);
    };
    Some(
        pids[..count]
            .iter()
            .filter_map(|pid| u32::try_from(*pid).ok())
            .filter(|pid| *pid != 0)
            .collect(),
    )
}

#[cfg(any(target_os = "macos", test))]
enum PidMiss {
    #[cfg(target_os = "macos")]
    Path(PathBuf),
    #[cfg(target_os = "macos")]
    Gone,
    Denied,
    Missed,
    #[cfg(unix)]
    Unconfirmed,
    Failed,
}

/// xnu returns `ENOENT` for a live process whose path is gone, and `ESRCH` when that path cannot be built or the pid is gone.
#[cfg(any(target_os = "macos", test))]
fn classify_pidpath_error(error: &io::Error) -> PidMiss {
    if error.kind() == ErrorKind::PermissionDenied {
        return PidMiss::Denied;
    }
    #[cfg(unix)]
    if error.raw_os_error() == Some(libc::ESRCH) {
        return PidMiss::Unconfirmed;
    }
    if error.kind() == ErrorKind::NotFound {
        return PidMiss::Missed;
    }
    PidMiss::Failed
}

#[cfg(all(any(target_os = "macos", test), unix))]
fn still_running(errno: Option<i32>) -> bool {
    !matches!(errno, Some(err) if err == libc::ESRCH)
}

#[cfg(target_os = "macos")]
fn process_still_runs(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    if unsafe { libc::kill(pid, 0) } == 0 {
        return true;
    }
    still_running(io::Error::last_os_error().raw_os_error())
}

#[cfg(any(target_os = "macos", test))]
fn comm_name(bytes: &[u8]) -> Option<String> {
    let end = bytes
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(bytes.len());
    let name = std::str::from_utf8(&bytes[..end]).ok()?;
    (!name.is_empty()).then(|| name.to_owned())
}

#[cfg(any(target_os = "macos", test))]
fn listed_host_name(name: Option<&str>) -> Option<&str> {
    name.filter(|name| super::is_host_image(Path::new(name)))
}

#[cfg(target_os = "macos")]
fn image_path(pid: u32) -> PidMiss {
    use std::os::unix::ffi::OsStrExt;
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return PidMiss::Gone;
    };
    let mut buffer = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    let length =
        unsafe { libc::proc_pidpath(pid, buffer.as_mut_ptr().cast(), buffer.len() as u32) };
    if length <= 0 {
        return classify_pidpath_error(&io::Error::last_os_error());
    }
    PidMiss::Path(PathBuf::from(std::ffi::OsStr::from_bytes(
        &buffer[..length as usize],
    )))
}

#[cfg(target_os = "macos")]
struct BsdRead {
    account: Account,
    terminal: bool,
    comm: Option<String>,
}

#[cfg(target_os = "macos")]
fn bsd_identity(pid: u32) -> BsdRead {
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let wrote = unsafe {
        libc::proc_pidinfo(
            pid as libc::pid_t,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast(),
            std::mem::size_of::<libc::proc_bsdinfo>() as i32,
        )
    };
    let uid_end = std::mem::offset_of!(libc::proc_bsdinfo, pbi_gid);
    if wrote < uid_end as i32 {
        return BsdRead {
            account: Account::Unread,
            terminal: false,
            comm: None,
        };
    }
    let comm_end = std::mem::offset_of!(libc::proc_bsdinfo, pbi_name);
    let comm = if wrote >= comm_end as i32 {
        let bytes: Vec<u8> = info.pbi_comm.iter().map(|byte| *byte as u8).collect();
        comm_name(&bytes)
    } else {
        None
    };
    BsdRead {
        account: Account::Unix { uid: info.pbi_uid },
        terminal: info.pbi_flags & PROC_FLAG_CONTROLT != 0,
        comm,
    }
}

#[cfg(target_os = "macos")]
fn note_missed(pid: u32, rows: &mut Vec<RawProcess>, missed: &mut bool) {
    *missed = true;
    let found = bsd_identity(pid);
    let Some(name) = listed_host_name(found.comm.as_deref()) else {
        return;
    };
    rows.push(RawProcess {
        pid,
        image: PathBuf::from(name),
        terminal: found.terminal,
        detach_mutex: false,
        logon_matches: false,
        elevation: Elevation::NotApplicable,
        own_account: owns_unix(&found.account),
        account: found.account,
    });
}

// xnu bsd/sys/proc_info.h: PROC_ALL_PIDS is 1 and PROC_PIDFDSOCKETINFO is 3.
#[cfg(target_os = "macos")]
const PROC_ALL_PIDS: u32 = 1;
#[cfg(target_os = "macos")]
const PROC_PIDFDSOCKETINFO: i32 = 3;
#[cfg(target_os = "macos")]
const PROC_FLAG_CONTROLT: u32 = 0x80;
#[cfg(target_os = "macos")]
const PROX_FDTYPE_SOCKET: u32 = 2;

#[cfg(target_os = "macos")]
fn port_rows(processes: &RawSection<Vec<RawProcess>>) -> RawSection<Vec<RawHolder>> {
    let Some(pids) = all_pids() else {
        return RawSection::Unread;
    };
    let mut rows = Vec::new();
    let mut missed = false;
    for pid in pids {
        let Some(fds) = socket_fds(pid) else {
            missed = true;
            continue;
        };
        for fd in fds {
            let Some(socket) = socket_of(pid, fd) else {
                continue;
            };
            if socket.port != rdx_control::PUBLIC_PORT {
                continue;
            }
            let (image, account) = match processes {
                RawSection::Read(found) | RawSection::Incomplete(found) => found
                    .iter()
                    .find(|row| row.pid == pid)
                    .map(|row| (Some(row.image.clone()), row.account.clone()))
                    .unwrap_or((None, Account::Unread)),
                RawSection::Unread => (None, Account::Unread),
            };
            rows.push(RawHolder {
                protocol: socket.protocol,
                address: socket.address,
                port: socket.port,
                pid,
                image,
                account,
                tcp_listen: socket.tcp_listen,
                udp_bind: socket.udp_bind,
            });
        }
    }
    if missed {
        RawSection::Incomplete(rows)
    } else {
        RawSection::Read(rows)
    }
}

#[cfg(target_os = "macos")]
fn socket_fds(pid: u32) -> Option<Vec<i32>> {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return None;
    };
    let mut buffer = vec![0u8; 8 * 64];
    let wrote = loop {
        let bytes = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDLISTFDS,
                0,
                buffer.as_mut_ptr().cast(),
                buffer.len() as i32,
            )
        };
        if bytes <= 0 {
            return None;
        }
        let bytes = bytes as usize;
        if bytes < buffer.len() {
            break bytes;
        }
        buffer.resize(buffer.len() * 2, 0);
    };
    let mut fds = Vec::new();
    let mut offset = 0;
    while offset + 8 <= wrote {
        let fd = i32::from_le_bytes(buffer[offset..offset + 4].try_into().ok()?);
        let kind = u32::from_le_bytes(buffer[offset + 4..offset + 8].try_into().ok()?);
        if kind == PROX_FDTYPE_SOCKET {
            fds.push(fd);
        }
        offset += 8;
    }
    Some(fds)
}

#[cfg(target_os = "macos")]
fn socket_of(pid: u32, fd: i32) -> Option<MacSocket> {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return None;
    };
    let mut buffer = vec![0u8; 8192];
    let wrote = unsafe {
        libc::proc_pidfdinfo(
            pid,
            fd,
            PROC_PIDFDSOCKETINFO,
            buffer.as_mut_ptr().cast(),
            buffer.len() as i32,
        )
    };
    if wrote <= 0 || wrote as usize > buffer.len() {
        return None;
    }
    parse_mac_socket(&buffer[..wrote as usize])
}

#[cfg(target_os = "macos")]
enum AccountTemp {
    Private(PathBuf),
    Unsafe,
    Unknown,
}

#[cfg(target_os = "macos")]
fn account_temp() -> AccountTemp {
    use std::os::unix::ffi::OsStringExt;
    use std::os::unix::fs::MetadataExt;
    let mut buffer = vec![0u8; 4096];
    let length = unsafe {
        libc::confstr(
            libc::_CS_DARWIN_USER_TEMP_DIR,
            buffer.as_mut_ptr().cast(),
            buffer.len(),
        )
    };
    if length < 2 || length > buffer.len() {
        return AccountTemp::Unknown;
    }
    buffer.truncate(length - 1);
    let folder = PathBuf::from(std::ffi::OsString::from_vec(buffer));
    if !folder.is_absolute() {
        return AccountTemp::Unknown;
    }
    let Ok(metadata) = std::fs::symlink_metadata(&folder) else {
        return AccountTemp::Unknown;
    };
    if !metadata.is_dir() || metadata.uid() != current_euid() || metadata.mode() & 0o022 != 0 {
        return AccountTemp::Unsafe;
    }
    AccountTemp::Private(folder)
}

#[cfg(target_os = "macos")]
fn control_probes() -> Vec<RawControl> {
    let temp = account_temp();
    let euid = current_euid();
    let mut probes = Vec::new();
    for (name, channel) in [
        ("development", HostChannel::Development),
        ("release", HostChannel::Release),
    ] {
        let dir = match &temp {
            AccountTemp::Private(dir) => Some(dir.as_path()),
            AccountTemp::Unsafe | AccountTemp::Unknown => None,
        };
        let (current, earlier) = macos_socket_paths(dir, euid, name);
        match &temp {
            AccountTemp::Unknown | AccountTemp::Unsafe => probes.push(RawControl {
                channel,
                probe: Probe::Unchecked,
            }),
            AccountTemp::Private(_) => {
                if let Some(path) = &current {
                    probes.push(probe_socket(channel, path));
                }
            }
        }
        if Some(earlier.as_path()) != current.as_deref() {
            probes.push(probe_socket(channel, &earlier));
        }
    }
    probes
}

#[cfg(target_os = "macos")]
fn macos_registrations() -> RawOs<super::RawMac> {
    use super::{RawMac, RawMacChannel};
    const LAUNCHCTL: &str = "/bin/launchctl";
    if std::fs::symlink_metadata(LAUNCHCTL).is_err() {
        return RawOs::Unread;
    }
    let uid = current_euid();
    let mut missing = false;
    let mut one = |channel: &str| {
        if missing {
            return (MacService::Unreadable, RawJob::Unreadable);
        }
        match launchctl_print(uid, channel) {
            Err(error) if error.kind() == ErrorKind::NotFound => {
                missing = true;
                (MacService::Unreadable, RawJob::Unreadable)
            }
            Err(_) => (MacService::Unreadable, RawJob::Unreadable),
            Ok(found) => found,
        }
    };
    let (development_service, development_job) = one("development");
    let (release_service, release_job) = one("release");
    if missing {
        return RawOs::Unread;
    }
    RawOs::Read(RawMac {
        development: RawMacChannel {
            service: development_service,
            job: development_job,
        },
        release: RawMacChannel {
            service: release_service,
            job: release_job,
        },
    })
}

#[cfg(target_os = "macos")]
fn launchctl_print(uid: u32, channel: &str) -> io::Result<(MacService, RawJob)> {
    let label = format!("dev.panicisreal.rdx.host.{channel}.startup");
    let target = format!("gui/{uid}/{label}");
    let output = std::process::Command::new("/bin/launchctl")
        .args(["print", &target])
        .output()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    Ok(classify_launchctl(
        &stdout,
        &stderr,
        output.status.success(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host_inventory::Protocol;
    use std::net::{IpAddr, Ipv4Addr};

    #[test]
    fn stat_terminal_follows_the_fields_after_the_command() {
        assert_eq!(terminal_in_stat("12 (rdx-host) S 1 12 12 0 0"), Some(false));
        assert_eq!(
            terminal_in_stat("12 (my ) host) S 1 12 12 34816 0"),
            Some(true)
        );
        assert_eq!(terminal_in_stat("12 (rdx-host) S 1"), None);
    }

    #[test]
    fn a_denied_exe_link_keeps_a_host_named_by_comm() {
        let denied = classify_exe(Err(io::Error::new(ErrorKind::PermissionDenied, "denied")));
        assert!(matches!(denied, Exe::Denied));
        assert!(matches!(
            denied_host(Some("rdx-host")),
            DeniedHost::Host("rdx-host")
        ));
        assert!(matches!(
            denied_host(Some("rdx-host.exe")),
            DeniedHost::Host("rdx-host.exe")
        ));
        assert!(matches!(denied_host(Some("pod-daemon")), DeniedHost::Other));
        assert!(matches!(denied_host(None), DeniedHost::Unseen));
        let gone = classify_exe(Err(io::Error::new(ErrorKind::NotFound, "gone")));
        assert!(matches!(gone, Exe::Gone));
        #[cfg(unix)]
        {
            let esrch = classify_exe(Err(io::Error::from_raw_os_error(libc::ESRCH)));
            assert!(matches!(esrch, Exe::Gone));
        }
        let deleted = classify_exe(Ok(PathBuf::from("/var/rdx-test/rdx-host (deleted)")));
        assert!(matches!(
            deleted,
            Exe::Path(path) if path.as_path() == Path::new("/var/rdx-test/rdx-host")
        ));
        let kept = classify_exe(Ok(PathBuf::from("/var/rdx-test/rdx-host")));
        assert!(matches!(
            kept,
            Exe::Path(path) if path.as_path() == Path::new("/var/rdx-test/rdx-host")
        ));
    }

    #[test]
    fn hidepid_makes_other_accounts_unseen() {
        let plain = "194 193 0:46 / /proc rw,relatime - proc proc rw\n";
        assert!(!proc_hides_other_pids(plain));
        let hidden = "194 193 0:46 / /proc rw,relatime - proc proc rw,hidepid=2\n";
        assert!(proc_hides_other_pids(hidden));
        let off = "194 193 0:46 / /proc rw,relatime - proc proc rw,hidepid=off\n";
        assert!(!proc_hides_other_pids(off));
        let invisible = "194 193 0:46 / /proc rw,hidepid=invisible - proc proc rw\n";
        assert!(proc_hides_other_pids(invisible));
        let elsewhere = "1 0 0:1 / / rw - ext4 /dev/root rw,hidepid=2\n";
        assert!(!proc_hides_other_pids(elsewhere));
        assert!(proc_table_hides(Err(io::Error::other("unread"))));
    }

    #[test]
    fn linux_account_uses_the_effective_uid() {
        let status = "Name:\trdx-host\nUid:\t0\t1000\t1000\t1000\n";
        assert_eq!(account_uid(status), Account::Unix { uid: 1000 });
        assert_eq!(account_uid("Name:\trdx-host\n"), Account::Unread);
        assert_eq!(account_uid("Uid:\t1000\n"), Account::Unread);
    }

    #[test]
    fn a_mac_path_denial_is_not_a_missing_process() {
        let denied = classify_pidpath_error(&io::Error::new(ErrorKind::PermissionDenied, "denied"));
        assert!(matches!(denied, PidMiss::Denied));
        let unresolved = classify_pidpath_error(&io::Error::new(ErrorKind::NotFound, "gone"));
        assert!(matches!(unresolved, PidMiss::Missed));
        let other = classify_pidpath_error(&io::Error::other("other"));
        assert!(matches!(other, PidMiss::Failed));
        #[cfg(unix)]
        {
            let esrch = classify_pidpath_error(&io::Error::from_raw_os_error(libc::ESRCH));
            assert!(matches!(esrch, PidMiss::Unconfirmed));
            assert!(!still_running(Some(libc::ESRCH)));
            assert!(still_running(Some(libc::EPERM)));
            assert!(still_running(None));
            assert!(still_running(Some(libc::EIO)));
        }
        assert_eq!(
            listed_host_name(comm_name(b"rdx-host\0").as_deref()),
            Some("rdx-host")
        );
        assert_eq!(listed_host_name(comm_name(b"sleep\0").as_deref()), None);
        assert_eq!(comm_name(b"\0"), None);
    }

    #[test]
    fn socket_paths_use_the_session_directory_only_when_it_is_private() {
        let (current, earlier) = socket_paths(true, 1000, "development");
        assert_eq!(
            current,
            PathBuf::from("/run/user/1000/rdx-development/host.sock")
        );
        assert_eq!(
            earlier,
            PathBuf::from("/tmp/rdx-1000-development/host.sock")
        );
        let (current, earlier) = socket_paths(false, 1000, "release");
        assert_eq!(current, earlier);
        assert_eq!(current, PathBuf::from("/tmp/rdx-1000-release/host.sock"));
    }

    #[test]
    fn systemctl_show_text_keeps_the_unit_state_it_names() {
        let cases = [
            (
                "LoadState=not-found\nActiveState=inactive\nSubState=dead\nMainPID=80\n",
                Unit::NotInstalled,
            ),
            (
                "LoadState=loaded\nActiveState=inactive\nSubState=dead\nMainPID=0\n",
                Unit::Inactive,
            ),
            (
                "LoadState=loaded\nActiveState=failed\nSubState=failed\nMainPID=0\n",
                Unit::Exited,
            ),
            (
                "LoadState=loaded\nActiveState=inactive\nSubState=dead\nMainPID=80\n",
                Unit::Exited,
            ),
            (
                "LoadState=loaded\nActiveState=active\nSubState=exited\nMainPID=80\n",
                Unit::Exited,
            ),
            (
                "LoadState=loaded\nActiveState=active\nSubState=running\nMainPID=80\n",
                Unit::Running(80),
            ),
            (
                "LoadState=loaded\nActiveState=activating\nSubState=start\nMainPID=70\n",
                Unit::Running(70),
            ),
            (
                "LoadState=loaded\nActiveState=active\nSubState=running\nMainPID=0\n",
                Unit::Unreadable,
            ),
            (
                "LoadState=loaded\nActiveState=deactivating\nSubState=stop-sigterm\nMainPID=80\n",
                Unit::Unreadable,
            ),
        ];
        for (text, expected) in cases {
            assert_eq!(shown(text), Some(expected), "{text}");
        }
        assert!(parse_show("LoadState=loaded\n").is_none());
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Unit {
        NotInstalled,
        Unreadable,
        Inactive,
        Exited,
        Running(u32),
    }

    fn shown(text: &str) -> Option<Unit> {
        Some(match parse_show(text)? {
            RawUnit::NotInstalled => Unit::NotInstalled,
            RawUnit::Unreadable => Unit::Unreadable,
            RawUnit::Inactive => Unit::Inactive,
            RawUnit::Exited => Unit::Exited,
            RawUnit::Running { main_pid } => Unit::Running(main_pid),
        })
    }

    #[test]
    fn a_startup_receipt_keeps_stopped_and_a_started_pid_and_rejects_a_bad_file() {
        assert!(matches!(
            classify_receipt(
                "development",
                br#"{"channel":"development","state":{"kind":"stopped"}}"#
            ),
            RawReceipt::Stopped
        ));
        assert!(matches!(
            classify_receipt(
                "development",
                br#"{"channel":"development","state":{"kind":"started","observed":{"pid":4001}}}"#
            ),
            RawReceipt::Started { pid: 4001 }
        ));
        assert!(matches!(
            classify_receipt(
                "development",
                br#"{"channel":"development","state":{"kind":"started","observed":{"pid":0}}}"#
            ),
            RawReceipt::Unreadable
        ));
        assert!(matches!(
            classify_receipt(
                "development",
                br#"{"channel":"development","state":{"kind":"started","observed":null}}"#
            ),
            RawReceipt::Unreadable
        ));
        assert!(matches!(
            classify_receipt(
                "development",
                br#"{"channel":"release","state":{"kind":"stopped"}}"#
            ),
            RawReceipt::Unreadable
        ));
        assert!(matches!(
            classify_receipt("development", b"not json"),
            RawReceipt::Unreadable
        ));
        assert!(matches!(
            classify_receipt("development", &vec![b' '; RECEIPT_LIMIT + 1]),
            RawReceipt::Unreadable
        ));
    }

    #[test]
    fn a_startup_receipt_path_is_the_channel_folder_above_the_lan_root() {
        let root = PathBuf::from("/var/rdx-test/RDX/development/LAN");
        assert_eq!(
            startup_receipt_path(&root, "release"),
            Some(PathBuf::from(
                "/var/rdx-test/RDX/release/startup/receipt.json"
            ))
        );
    }

    #[test]
    fn windows_pipes_name_this_account_and_the_earlier_pipe() {
        assert_eq!(
            windows_host_pipes("development", "S-1-5-21-1-2-3-1000"),
            (
                r"\\.\pipe\rdx-development-S-1-5-21-1-2-3-1000-host".to_owned(),
                r"\\.\pipe\rdx-development-host".to_owned(),
            )
        );
    }

    #[test]
    fn windows_owner_pid_tables_store_ipv4_and_the_port_in_network_order() {
        assert_eq!(
            windows_ipv4(0x0A02_00C0),
            std::net::Ipv4Addr::new(192, 0, 2, 10)
        );
        assert_eq!(windows_port(0xE3C0), 49379);
        assert_eq!(49379, rdx_control::PUBLIC_PORT);
    }

    #[test]
    fn launchctl_print_keeps_a_running_job_and_does_not_invent_approval() {
        let (service, job) = classify_launchctl("\tstate = running\n\tpid = 80\n", "", true);
        assert_eq!(service, MacService::Unreadable);
        assert!(matches!(job, RawJob::Running { pid: 80 }));
        let (service, job) = classify_launchctl("\tstate = running\n\tpid = 0\n", "", true);
        assert_eq!(service, MacService::Unreadable);
        assert!(matches!(job, RawJob::Unreadable));
        let (service, job) = classify_launchctl("\tstate = not running\n", "", true);
        assert_eq!(service, MacService::Unreadable);
        assert!(matches!(job, RawJob::Exited));
        let (service, job) = classify_launchctl(
            "",
            "Could not find service \"dev.panicisreal.rdx.host.development.startup\" in domain\n",
            false,
        );
        assert_eq!(service, MacService::NotFound);
        assert!(matches!(job, RawJob::None));
        let (service, job) = classify_launchctl("state = waiting\n", "", false);
        assert_eq!(service, MacService::Unreadable);
        assert!(matches!(job, RawJob::Unreadable));
        assert_ne!(service, MacService::Enabled);
        assert_ne!(service, MacService::RequiresApproval);
    }

    #[test]
    fn macos_socket_paths_use_the_account_temp_folder_and_the_earlier_tmp_path() {
        let (current, earlier) =
            macos_socket_paths(Some(Path::new("/tmp/account-temp")), 1000, "development");
        assert_eq!(
            current,
            Some(PathBuf::from("/tmp/account-temp/rdx-development/host.sock"))
        );
        assert_eq!(
            earlier,
            PathBuf::from("/tmp/rdx-1000-development/host.sock")
        );
        let (current, earlier) = macos_socket_paths(None, 1000, "release");
        assert_eq!(current, None);
        assert_eq!(earlier, PathBuf::from("/tmp/rdx-1000-release/host.sock"));
    }

    #[test]
    fn a_mac_socket_buffer_keeps_a_listen_and_a_udp_bind_at_the_xnu_offsets() {
        let listen = mac_socket_buffer(2, 6, 1, 49379, 1, &[192, 0, 2, 10]);
        let found = parse_mac_socket(&listen).expect("listen row");
        assert_eq!(found.protocol, Protocol::Tcp);
        assert_eq!(found.address, IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10)));
        assert_eq!(found.port, 49379);
        assert!(found.tcp_listen);
        assert!(!found.udp_bind);

        let established = mac_socket_buffer(2, 6, 1, 49379, 4, &[192, 0, 2, 11]);
        let found = parse_mac_socket(&established).expect("established row");
        assert!(!found.tcp_listen, "established labeled as listen");

        let udp = mac_socket_buffer(1, 17, 1, 49379, 0, &[192, 0, 2, 10]);
        let found = parse_mac_socket(&udp).expect("udp row");
        assert_eq!(found.protocol, Protocol::Udp);
        assert!(found.udp_bind);
        assert!(!found.tcp_listen);

        let mut v6 = [0u8; 16];
        v6[0] = 0x20;
        v6[1] = 0x01;
        v6[2] = 0x0d;
        v6[3] = 0xb8;
        v6[15] = 0x10;
        let udp6 = mac_socket_buffer(1, 17, 2, 49379, 0, &v6);
        let found = parse_mac_socket(&udp6).expect("udp6 row");
        assert_eq!(found.address, "2001:db8::10".parse::<IpAddr>().unwrap());

        let both = mac_socket_buffer(2, 6, 3, 49379, 1, &v6);
        let found = parse_mac_socket(&both).expect("dual-stack listen");
        assert_eq!(found.address, "2001:db8::10".parse::<IpAddr>().unwrap());
        assert_eq!(found.port, 49379);
        assert!(found.tcp_listen);

        assert!(
            parse_mac_socket(&[0u8; 16]).is_none(),
            "short buffer parsed"
        );
    }

    fn mac_socket_buffer(
        kind: u32,
        protocol: u32,
        vflag: u8,
        port: i32,
        tcp_state: u32,
        address: &[u8],
    ) -> Vec<u8> {
        let mut bytes = vec![0u8; 400];
        bytes[24 + 232..24 + 236].copy_from_slice(&kind.to_le_bytes());
        bytes[24 + 156..24 + 160].copy_from_slice(&protocol.to_le_bytes());
        let proto = 24 + 240;
        let stored = i32::from(u16::to_be(port as u16));
        bytes[proto + 4..proto + 8].copy_from_slice(&stored.to_le_bytes());
        bytes[proto + 24] = vflag;
        let laddr = proto + 48;
        if vflag == 1 {
            bytes[laddr + 12..laddr + 16].copy_from_slice(address);
        } else {
            bytes[laddr..laddr + 16].copy_from_slice(address);
        }
        bytes[proto + 80..proto + 84].copy_from_slice(&tcp_state.to_le_bytes());
        bytes
    }
}
