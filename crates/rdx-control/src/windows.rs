use crate::{
    invalid, lease_move, nonce, read, valid_nonce, write, HostInstance, HostSnapshot, Message,
    CHANNEL,
};
use std::{
    ffi::c_void,
    io::{self, Read, Write},
    mem::size_of,
    os::windows::ffi::OsStringExt,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    path::PathBuf,
    ptr::{null, null_mut},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Condvar, Mutex,
    },
    thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{
        DuplicateHandle, GetLastError, LocalFree, DUPLICATE_SAME_ACCESS, ERROR_BROKEN_PIPE,
        ERROR_FILE_NOT_FOUND, ERROR_INSUFFICIENT_BUFFER, ERROR_IO_PENDING, ERROR_NO_DATA,
        ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, ERROR_PIPE_NOT_CONNECTED, ERROR_SEM_TIMEOUT,
        GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE, WAIT_FAILED, WAIT_OBJECT_0,
        WAIT_TIMEOUT,
    },
    Security::{
        Authorization::{
            ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
            SDDL_REVISION_1,
        },
        EqualSid, GetLengthSid, GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation,
        RevertToSelf, TokenIntegrityLevel, TokenUser, PSID, SECURITY_ATTRIBUTES,
        TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TOKEN_USER,
    },
    Storage::FileSystem::{
        CreateFileW, FlushFileBuffers, ReadFile, WriteFile, FILE_ATTRIBUTE_NORMAL,
        FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, OPEN_EXISTING, PIPE_ACCESS_DUPLEX,
        SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT,
    },
    System::{
        Com::CoTaskMemFree,
        Pipes::{
            ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeClientProcessId,
            GetNamedPipeServerProcessId, ImpersonateNamedPipeClient, PeekNamedPipe, WaitNamedPipeW,
            PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE,
            PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
        },
        RemoteDesktop::ProcessIdToSessionId,
        SystemServices::{SECURITY_MANDATORY_HIGH_RID, SECURITY_MANDATORY_MEDIUM_RID},
        Threading::{
            CreateEventW, GetCurrentProcess, GetCurrentProcessId, GetCurrentThread,
            GetExitCodeProcess, GetProcessId, OpenProcess, OpenProcessToken, OpenThreadToken,
            QueryFullProcessImageNameW, WaitForSingleObject, PROCESS_DUP_HANDLE,
            PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
        },
        IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED},
    },
    UI::Shell::{
        FOLDERID_LocalAppData, FOLDERID_ProgramFiles, FOLDERID_Programs, FOLDERID_System,
        FOLDERID_UserProgramFiles, SHGetKnownFolderPath,
    },
};
use zeroize::Zeroizing;

const IO_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a command that asks for a host's lease waits for the answer: the host asks its
/// lease holder at that holder's next renewal, about a second away, and the holder answers
/// within `IO_TIMEOUT`.
const MOVE_REPLY: Duration = Duration::from_secs(15);
/// How long a request for the lease waits for the lease holder's next renewal before the host
/// drops it. Shorter than `MOVE_REPLY`, so the asker still waits for what follows.
const MOVE_REQUEST_LIFE: Duration = Duration::from_secs(10);
/// How long the host waits for the asker to take the lease it was offered.
const MOVE_TAKE: Duration = Duration::from_secs(5);
/// How long the lease holder that let its lease go waits to hear whether the asker took it:
/// the host's wait for the asker, and the time to say so.
const MOVE_OUTCOME: Duration = Duration::from_secs(10);

/// Trusted LAN identity storage is fixed to this account's OS known folder and build channel.
pub fn installed_lan_root() -> io::Result<PathBuf> {
    supported_channel()?;
    let base = known_folder(&FOLDERID_LocalAppData)
        .map_err(|_| invalid("account local data folder unavailable"))?;
    Ok(base.join("RDX").join(CHANNEL).join("LAN"))
}

/// This account's own programs folder (`%LOCALAPPDATA%\\Programs`, from the known folder, never the
/// environment), where the RDX app's setup program installs it without administrator rights.
pub fn user_programs_folder() -> io::Result<PathBuf> {
    known_folder(&FOLDERID_UserProgramFiles)
}

/// This account's Start menu programs folder, from the known folder.
pub fn start_menu_programs_folder() -> io::Result<PathBuf> {
    known_folder(&FOLDERID_Programs)
}

/// The system folder (`System32`), from the known folder.
pub fn system_folder() -> io::Result<PathBuf> {
    known_folder(&FOLDERID_System)
}

/// Where `rdx host --daemon --elevated` keeps this account's administrator-only copies of the
/// host package: under `Program Files`, which only administrators can change, in a folder of
/// the account's own SID, so removing one account's copy never touches another's. The path
/// is canonical up to `Program Files`; the folders below it may not exist.
pub fn elevated_component_root() -> io::Result<PathBuf> {
    supported_channel()?;
    let base =
        known_folder(&FOLDERID_ProgramFiles).map_err(|_| invalid("Program Files unavailable"))?;
    Ok(std::fs::canonicalize(base)?
        .join("RDX")
        .join(CHANNEL)
        .join("elevated-host")
        .join(current_account_sid()?))
}

fn supported_channel() -> io::Result<()> {
    if matches!(CHANNEL, "development" | "release") {
        Ok(())
    } else {
        Err(invalid("unsupported RDX build channel"))
    }
}

fn known_folder(id: &windows_sys::core::GUID) -> io::Result<PathBuf> {
    struct TaskPath(*mut u16);
    impl Drop for TaskPath {
        fn drop(&mut self) {
            unsafe { CoTaskMemFree(self.0.cast()) };
        }
    }
    let mut raw_path = null_mut();
    let result = unsafe { SHGetKnownFolderPath(id, 0, null_mut(), &mut raw_path) };
    let path = TaskPath(raw_path);
    if result < 0 || path.0.is_null() {
        return Err(invalid("known folder unavailable"));
    }
    let length = unsafe { (0..).take_while(|index| *path.0.add(*index) != 0).count() };
    let base = PathBuf::from(std::ffi::OsString::from_wide(unsafe {
        std::slice::from_raw_parts(path.0, length)
    }));
    if !base.is_absolute() {
        return Err(invalid("known folder is not absolute"));
    }
    Ok(base)
}

fn timeout() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "local pipe deadline elapsed")
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(Some(0)).collect()
}

fn owned(handle: HANDLE) -> io::Result<OwnedHandle> {
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        Err(io::Error::last_os_error())
    } else {
        Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
    }
}

fn raw(handle: &OwnedHandle) -> HANDLE {
    handle.as_raw_handle()
}

fn token_data(token: HANDLE, kind: i32) -> io::Result<Vec<usize>> {
    let mut size = 0;
    unsafe { GetTokenInformation(token, kind, null_mut(), 0, &mut size) };
    if unsafe { GetLastError() } != ERROR_INSUFFICIENT_BUFFER || size == 0 || size > 64 * 1024 {
        return Err(invalid("local token information unavailable"));
    }
    let mut storage = vec![0usize; (size as usize).div_ceil(size_of::<usize>())];
    if unsafe { GetTokenInformation(token, kind, storage.as_mut_ptr().cast(), size, &mut size) }
        == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(storage)
}

fn copy_sid(sid: PSID) -> io::Result<Vec<u8>> {
    if sid.is_null() {
        return Err(invalid("local identity SID unavailable"));
    }
    let length = unsafe { GetLengthSid(sid) } as usize;
    if !(8..=256).contains(&length) {
        return Err(invalid("invalid local identity SID"));
    }
    let mut bytes = vec![0u8; length];
    unsafe { std::ptr::copy_nonoverlapping(sid.cast::<u8>(), bytes.as_mut_ptr(), length) };
    Ok(bytes)
}

fn identity(token: HANDLE) -> io::Result<Vec<u8>> {
    let user = token_data(token, TokenUser)?;
    let user = unsafe { &*user.as_ptr().cast::<TOKEN_USER>() };
    copy_sid(user.User.Sid)
}

fn process_identity(process: HANDLE) -> io::Result<Vec<u8>> {
    let mut token = null_mut();
    if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let token = owned(token)?;
    identity(raw(&token))
}

/// The mandatory integrity level of `token`: the last subauthority of its label SID.
fn integrity_level(token: HANDLE) -> io::Result<u32> {
    let label = token_data(token, TokenIntegrityLevel)?;
    let sid = unsafe { &*label.as_ptr().cast::<TOKEN_MANDATORY_LABEL>() }
        .Label
        .Sid;
    if sid.is_null() {
        return Err(invalid("local integrity level unavailable"));
    }
    let count = unsafe { *GetSidSubAuthorityCount(sid) };
    if count == 0 {
        return Err(invalid("local integrity level unavailable"));
    }
    Ok(unsafe { *GetSidSubAuthority(sid, u32::from(count) - 1) })
}

fn current_identity() -> io::Result<Vec<u8>> {
    process_identity(unsafe { GetCurrentProcess() })
}

fn same_identity(peer: &[u8], current: &[u8]) -> bool {
    unsafe {
        EqualSid(
            peer.as_ptr().cast_mut().cast(),
            current.as_ptr().cast_mut().cast(),
        ) != 0
    }
}

pub fn same_user(stream: &PipeStream) -> io::Result<()> {
    same_user_handle(raw(&stream.handle), stream.server, false)
}

fn peer_pid(stream: &PipeStream) -> io::Result<u32> {
    peer_pid_handle(raw(&stream.handle), stream.server)
}

fn peer_pid_handle(handle: HANDLE, server: bool) -> io::Result<u32> {
    let mut pid = 0;
    let result = unsafe {
        if server {
            GetNamedPipeClientProcessId(handle, &mut pid)
        } else {
            GetNamedPipeServerProcessId(handle, &mut pid)
        }
    };
    if result == 0 || pid == 0 {
        Err(invalid("local pipe peer process unavailable"))
    } else {
        Ok(pid)
    }
}

fn process_session(pid: u32) -> io::Result<u32> {
    let mut session = 0;
    if unsafe { ProcessIdToSessionId(pid, &mut session) } == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(session)
    }
}

fn same_session(pid: u32) -> io::Result<()> {
    if process_session(pid)? == process_session(unsafe { GetCurrentProcessId() })? {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "local pipe peer session mismatch",
        ))
    }
}

fn same_user_handle(handle: HANDLE, server: bool, same_session_required: bool) -> io::Result<()> {
    let pid = peer_pid_handle(handle, server)?;
    let process = owned(unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            0,
            pid,
        )
    })?;
    if unsafe { GetProcessId(raw(&process)) } != pid {
        return Err(invalid("local pipe peer identity changed"));
    }
    if !same_identity(&process_identity(raw(&process))?, &current_identity()?) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "local pipe peer identity mismatch",
        ));
    }
    if same_session_required {
        same_session(pid)?;
    }
    let is_open =
        unsafe { PeekNamedPipe(handle, null_mut(), 0, null_mut(), null_mut(), null_mut()) } != 0;
    if !is_open
        || process_exit(raw(&process), Instant::now())?
        || peer_pid_handle(handle, server)? != pid
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "local pipe peer left",
        ));
    }
    Ok(())
}

struct LocalMemory(*mut c_void);
impl Drop for LocalMemory {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { LocalFree(self.0) };
        }
    }
}

/// Whether this process runs elevated, read from its own token: at high integrity or above.
pub fn current_process_elevated() -> io::Result<bool> {
    process_elevated(unsafe { GetCurrentProcess() })
}

fn process_elevated(process: HANDLE) -> io::Result<bool> {
    Ok(process_integrity(process)? >= SECURITY_MANDATORY_HIGH_RID as u32)
}

fn process_integrity(process: HANDLE) -> io::Result<u32> {
    let mut token = null_mut();
    if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let token = owned(token)?;
    integrity_level(raw(&token))
}

/// Refuses a pipe whose server runs below medium integrity, or below this process where
/// this process runs lower still. A process of this account at a lower level, a sandboxed
/// one, could otherwise serve the name of the host's, the viewer owner's or the app's pipe
/// before they do, and take the commands meant for them or answer for them. A server at
/// medium or above passes, so an elevated host reaches every command and a command from an
/// elevated terminal reaches a host without administrator rights.
fn server_not_below_medium_integrity(stream: &PipeStream) -> io::Result<()> {
    let server =
        owned(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, peer_pid(stream)?) })?;
    let own = process_integrity(unsafe { GetCurrentProcess() })?;
    let required = own.min(SECURITY_MANDATORY_MEDIUM_RID as u32);
    if process_integrity(raw(&server))? < required {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "local pipe server runs below medium integrity",
        ));
    }
    Ok(())
}

/// Whether the client of `stream`, a connection this host accepted, is of this account and
/// runs at no lower integrity than this process: a command without administrator rights
/// against an elevated host, or a sandboxed process of the account, does not. Read from the
/// token the client opened the pipe with, never from the process its ID names now: that
/// process may have handed its end to another and exited, and the ID gone to a process of
/// higher integrity.
fn client_not_below_own_integrity(stream: &PipeStream) -> io::Result<bool> {
    client_meets_integrity(stream, |own| own)
}

/// Whether the client of `stream` presented an identification token (refusing
/// `SECURITY_ANONYMOUS`), belongs to this account, and runs at medium integrity or above
/// (or at least this process's level where this process runs lower). Used for `Message::Stop`,
/// `Message::ForgetPairing`, `Message::ResetPairingStarts`, and `Message::GuestLinkOpen` so a
/// standard command or the RDX app of this account can stop an elevated host, revoke pairings,
/// reset pairing starts, or mint view-only guest links (the host still refuses `--input` when
/// elevated) while anonymous or sandboxed low-integrity clients cannot.
fn client_not_below_medium_integrity(stream: &PipeStream) -> io::Result<bool> {
    client_meets_integrity(stream, |own| own.min(SECURITY_MANDATORY_MEDIUM_RID as u32))
}

fn client_meets_integrity(
    stream: &PipeStream,
    required: impl FnOnce(u32) -> u32,
) -> io::Result<bool> {
    let client = client_token(stream)?;
    if !same_identity(&identity(raw(&client))?, &current_identity()?) {
        return Ok(false);
    }
    let own = process_integrity(unsafe { GetCurrentProcess() })?;
    Ok(integrity_level(raw(&client))? >= required(own))
}

/// The token the client of `stream`, a connection this process accepted, opened its end
/// with, read by impersonating it on this thread for as long as the token takes to open. A
/// client that opened anonymously has none to give, and is refused.
fn client_token(stream: &PipeStream) -> io::Result<OwnedHandle> {
    if !stream.server {
        return Err(invalid("local pipe client token unavailable"));
    }
    if unsafe { ImpersonateNamedPipeClient(raw(&stream.handle)) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut token = null_mut();
    // Opened as this process: a client's token of identification level cannot open itself.
    let opened = if unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut token) } == 0
    {
        Err(io::Error::last_os_error())
    } else {
        owned(token)
    };
    if unsafe { RevertToSelf() } == 0 {
        // This thread would go on acting as the client.
        std::process::abort();
    }
    opened
}

/// Opens the process `process_id` with the right to give it handles, once it is shown to be
/// of this account and this Windows session and to run at no lower integrity than this
/// process: the process that asks a host for its lease, to which the lease holder gives the
/// host's job (`lease_move`). A process below it, a sandboxed one of the account or one
/// without the administrator rights of an elevated holder, is given nothing.
pub fn open_account_process(process_id: u32) -> io::Result<OwnedHandle> {
    let rights = PROCESS_DUP_HANDLE | PROCESS_QUERY_LIMITED_INFORMATION;
    let process = owned(unsafe { OpenProcess(rights, 0, process_id) })?;
    if unsafe { GetProcessId(raw(&process)) } != process_id {
        return Err(invalid("local process identity changed"));
    }
    if !same_identity(&process_identity(raw(&process))?, &current_identity()?) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "local process identity mismatch",
        ));
    }
    if process_integrity(raw(&process))? < process_integrity(unsafe { GetCurrentProcess() })? {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "local process runs below this process's integrity",
        ));
    }
    same_session(process_id)?;
    Ok(process)
}

/// The process of the client of `stream`, a connection this host accepted, held open so that
/// its ID names no other process for as long as the handle is kept. The ID is read from the
/// pipe, and it is believed only where the client's end is still open once the process is
/// held: a process's handles close as it exits, before its ID can go to another, so a client
/// that left before the process was opened is refused, not mistaken for whatever took its ID.
fn hold_client_process(stream: &PipeStream) -> io::Result<OwnedHandle> {
    let process_id = peer_pid(stream)?;
    let process = owned(unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            0,
            process_id,
        )
    })?;
    if unsafe { GetProcessId(raw(&process)) } != process_id {
        return Err(invalid("local process identity changed"));
    }
    let is_open = unsafe {
        PeekNamedPipe(
            raw(&stream.handle),
            null_mut(),
            0,
            null_mut(),
            null_mut(),
            null_mut(),
        )
    } != 0;
    if !is_open || process_exit(raw(&process), Instant::now())? || peer_pid(stream)? != process_id {
        return Err(invalid("local pipe client left"));
    }
    Ok(process)
}

/// This process's account SID in its string form (`S-1-5-21-...`).
pub fn current_account_sid() -> io::Result<String> {
    let identity = current_identity()?;
    let mut sid_text = null_mut();
    if unsafe { ConvertSidToStringSidW(identity.as_ptr().cast_mut().cast(), &mut sid_text) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let sid_text_guard = LocalMemory(sid_text.cast());
    let length = unsafe { (0..).take_while(|index| *sid_text.add(*index) != 0).count() };
    let sid = String::from_utf16(unsafe { std::slice::from_raw_parts(sid_text, length) })
        .map_err(|_| invalid("invalid local account SID"))?;
    drop(sid_text_guard);
    Ok(sid)
}

fn security_descriptor() -> io::Result<LocalMemory> {
    let sid = current_account_sid()?;
    let sddl = wide(&format!("D:P(A;;GA;;;{sid})"));
    let mut descriptor = null_mut();
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(LocalMemory(descriptor))
}

/// The name of this account's pipe of `kind`: `\\.\pipe\rdx-<channel>-<account SID>-<kind>`.
/// The SID keeps the pipes of two accounts on one computer apart, so that one account's host
/// or app never holds the name another account's needs. It is no secret and stops nobody on
/// purpose: every account may make a pipe of any name, so another account can still make this
/// one first and keep RDX from starting, but never be taken for this account's server or
/// client, since each side checks the other's account. The host's pipe is one per account in
/// every session, so that a second host is refused wherever it starts and a command from
/// another session (an SSH session) still sees that a host runs; the pipes whose clients and
/// servers require the same session also name it ([`session_pipe_name`]).
fn pipe_name(kind: &str) -> io::Result<String> {
    supported_channel()?;
    Ok(format!(
        r"\\.\pipe\rdx-{CHANNEL}-{}-{kind}",
        current_account_sid()?
    ))
}

/// The name of this account's pipe of `kind` in this process's session:
/// `\\.\pipe\rdx-<channel>-<account SID>-s<session>-<kind>`. The viewer owner's, the app's
/// and every bootstrap pipe are named so, and the owner's can be found from a bootstrap pipe's
/// name, as the retired Electron viewer found it.
fn session_pipe_name(kind: &str) -> io::Result<String> {
    let session = process_session(unsafe { GetCurrentProcessId() })?;
    pipe_name(&format!("s{session}-{kind}"))
}

/// The name of this account's host pipe, for a check that asks only whether it is served.
pub fn host_pipe_name() -> io::Result<String> {
    host_pipe()
}

/// Set by a command that stops a host of an earlier build (`reach_earlier_build_host`).
static EARLIER_HOST_PIPE: AtomicBool = AtomicBool::new(false);

/// The pipe this process's clients of the host open: this account's, or the one of a host of
/// an earlier build where this process stops such a host.
fn host_pipe() -> io::Result<String> {
    if EARLIER_HOST_PIPE.load(Ordering::SeqCst) {
        supported_channel()?;
        return Ok(format!(r"\\.\pipe\rdx-{CHANNEL}-host"));
    }
    own_host_pipe()
}

/// The name of this account's host pipe, which its host binds and its clients open. A test
/// process that isolated its host pipe (`test_support::isolate_host_pipe`), or was started by
/// one, names a pipe of its own instead, so that it never meets the host the account runs.
fn own_host_pipe() -> io::Result<String> {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(isolation) = test_support::isolation()? {
        return pipe_name(&format!("test-{isolation}-host"));
    }
    pipe_name("host")
}

/// A host pipe of a test's own. A test that starts a host, or asks a running host, would
/// otherwise reach the account's own: the host the account runs on its channel holds that
/// pipe, so a test host could not bind it and a test's question would go to the real host.
///
/// [`isolate_host_pipe`] fails, safely and with an error, if the test process already touched
/// the account's real host pipe, so every test in a binary that uses the host pipe must
/// isolate first.
#[cfg(any(test, feature = "test-support"))]
pub mod test_support {
    use std::{io, sync::OnceLock};

    /// Hands a test process's host pipe to the processes it starts, which use it too.
    pub const HOST_PIPE_VARIABLE: &str = "RDX_TEST_HOST_PIPE";

    const ISOLATION_LENGTH: usize = 16;
    const NOT_RDX_PIPE: &str = "the test host pipe is not one RDX names";

    static ISOLATION: OnceLock<Isolation> = OnceLock::new();

    enum Isolation {
        Account,
        Own(String),
        /// Why no pipe of its own could be named.
        Unusable(&'static str),
    }

    /// Gives this process a host pipe of its own, which no host but one of this test binds,
    /// and returns the word that names it, for [`HOST_PIPE_VARIABLE`] of a process it starts.
    /// A process started with that variable already has its pipe, and this returns its word.
    /// It fails where this process used the account's host pipe before, since what it did
    /// there reached the account's real host.
    pub fn isolate_host_pipe() -> io::Result<&'static str> {
        match ISOLATION.get_or_init(|| inherited().unwrap_or_else(fresh)) {
            Isolation::Own(word) => Ok(word),
            Isolation::Account => Err(crate::invalid(
                "this process used the account's host pipe before it isolated its own",
            )),
            Isolation::Unusable(reason) => Err(crate::invalid(reason)),
        }
    }

    /// The word of this process's own host pipe, None for the account's. Without one named,
    /// the account's pipe is used, except in this crate's own tests, which always use their
    /// own and hand it to the processes they start.
    pub(super) fn isolation() -> io::Result<Option<&'static str>> {
        let unnamed = || {
            if cfg!(test) {
                fresh()
            } else {
                Isolation::Account
            }
        };
        match ISOLATION.get_or_init(|| inherited().unwrap_or_else(unnamed)) {
            Isolation::Own(word) => Ok(Some(word)),
            Isolation::Account => Ok(None),
            Isolation::Unusable(reason) => Err(crate::invalid(reason)),
        }
    }

    fn inherited() -> Option<Isolation> {
        let named = std::env::var_os(HOST_PIPE_VARIABLE)?;
        let is_word = |word: &&str| {
            word.len() == ISOLATION_LENGTH
                && word
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        };
        Some(
            named
                .to_str()
                .filter(is_word)
                .map_or(Isolation::Unusable(NOT_RDX_PIPE), |word| {
                    Isolation::Own(word.to_owned())
                }),
        )
    }

    fn fresh() -> Isolation {
        crate::nonce().map_or(
            Isolation::Unusable("no test host pipe could be named"),
            |nonce| Isolation::Own(nonce[..ISOLATION_LENGTH].to_owned()),
        )
    }
}

/// Points this process's clients of the host at the pipe of a host that a build from before
/// these pipe names started, where such a host runs (`earlier_build_host_runs`) and no host of
/// this build serves this account's pipe, and says whether it did. Only `rdx host down` and
/// `rdx host --daemon-remove` call it, so that this build stops that host itself: the host
/// speaks the same control protocol, and is held to the same checks as every host this
/// process opens (a process of this account not below medium integrity). The sign-in startup
/// it stopped is read from the same protected receipt and task as ever. Nothing that hosts
/// calls it, and it changes no pipe a host binds.
///
/// Transitional, as `earlier_build_host_runs`.
pub fn reach_earlier_build_host() -> bool {
    let Ok(own) = own_host_pipe() else {
        return false;
    };
    if matches!(pipe_served(&own), Ok(false)) && earlier_build_host_runs() {
        EARLIER_HOST_PIPE.store(true, Ordering::SeqCst);
        return true;
    }
    false
}

/// Whether a host that an RDX build from before these pipe names started still runs for this
/// account, in any session. Such a host serves `\\.\pipe\rdx-<channel>-host`, a name this
/// build no longer opens, so it neither reaches nor stops that host, and would start a second
/// one beside it.
///
/// Transitional: it is removed once the owner's machines run builds that name their pipes
/// with the account. Every account may make a pipe of that name, so it counts only when its
/// server is a process of this account that does not run below medium integrity.
pub fn earlier_build_host_runs() -> bool {
    supported_channel().is_ok() && served_by_this_account(&format!(r"\\.\pipe\rdx-{CHANNEL}-host"))
}

/// Whether a process of this account, not below medium integrity, serves the pipe `name`
/// with an instance free now. It is opened once, without waiting.
fn served_by_this_account(name: &str) -> bool {
    if !matches!(pipe_served(name), Ok(true)) {
        return false;
    }
    // `open` refuses a server of another account. A pipe whose every instance is taken is
    // not counted, since its server cannot be checked.
    match open(name, Instant::now()) {
        Ok(Ok(stream)) => server_not_below_medium_integrity(&stream).is_ok(),
        _ => false,
    }
}

/// The start of every bootstrap pipe of this account and session, before its 16 hex digits.
pub fn bootstrap_pipe_prefix() -> io::Result<String> {
    session_pipe_name("launch-")
}

fn new_server(name: &str, first: bool) -> io::Result<OwnedHandle> {
    let descriptor = security_descriptor()?;
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: 0,
    };
    let handle = unsafe {
        CreateNamedPipeW(
            wide(name).as_ptr(),
            PIPE_ACCESS_DUPLEX
                | FILE_FLAG_OVERLAPPED
                | if first {
                    FILE_FLAG_FIRST_PIPE_INSTANCE
                } else {
                    0
                },
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            (crate::MAX_FRAME + 4) as u32,
            (crate::MAX_FRAME + 4) as u32,
            IO_TIMEOUT.as_millis() as u32,
            &attributes,
        )
    };
    owned(handle)
}

fn event() -> io::Result<OwnedHandle> {
    owned(unsafe { CreateEventW(null(), 1, 0, null()) })
}

fn wait_operation(
    handle: HANDLE,
    overlapped: &mut OVERLAPPED,
    event: &OwnedHandle,
    deadline: Instant,
) -> io::Result<u32> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    let millis = remaining.as_millis().min(u32::MAX as u128 - 1) as u32;
    let outcome = unsafe { WaitForSingleObject(raw(event), millis) };
    if outcome == WAIT_OBJECT_0 {
        return operation_result(handle, overlapped, false);
    }
    let wait_error = io::Error::last_os_error();
    unsafe { CancelIoEx(handle, overlapped) };
    // The operation can complete between the end of the wait and the cancel, and the gap is
    // as long as this thread waits for a processor. A read has then taken its bytes out of
    // the pipe, so they are its result: reported as a timeout they would be lost, and the
    // next read would begin in the middle of a frame.
    match operation_result(handle, overlapped, true) {
        Ok(transferred) => Ok(transferred),
        Err(_) if outcome == WAIT_TIMEOUT => Err(timeout()),
        Err(_) => Err(wait_error),
    }
}

/// How an operation ended. With `is_cancelled` it first waits for the cancel to end it, so
/// that the kernel has let go of the buffer and the `OVERLAPPED` before the caller drops them.
fn operation_result(
    handle: HANDLE,
    overlapped: &OVERLAPPED,
    is_cancelled: bool,
) -> io::Result<u32> {
    let mut transferred = 0;
    let wait = i32::from(is_cancelled);
    if unsafe { GetOverlappedResult(handle, overlapped, &mut transferred, wait) } == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(transferred)
    }
}

pub struct PipeStream {
    handle: OwnedHandle,
    server: bool,
    read_deadline: Option<Instant>,
    write_deadline: Option<Instant>,
}

impl std::fmt::Debug for PipeStream {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("PipeStream(<redacted>)")
    }
}

impl PipeStream {
    /// The process at the other end: the server's of a client's stream, the client's of a
    /// server's.
    pub fn peer_process_id(&self) -> io::Result<u32> {
        peer_pid(self)
    }

    pub fn try_clone(&self) -> io::Result<Self> {
        let process = unsafe { GetCurrentProcess() };
        let mut copy = null_mut();
        if unsafe {
            DuplicateHandle(
                process,
                raw(&self.handle),
                process,
                &mut copy,
                0,
                0,
                DUPLICATE_SAME_ACCESS,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            handle: owned(copy)?,
            server: self.server,
            read_deadline: self.read_deadline,
            write_deadline: self.write_deadline,
        })
    }

    pub fn set_read_deadline(&mut self, deadline: Option<Instant>) {
        self.read_deadline = deadline;
    }

    pub fn set_write_deadline(&mut self, deadline: Option<Instant>) {
        self.write_deadline = deadline;
    }

    /// Whether bytes wait to be read, or the other end has gone so that a read ends at once,
    /// within `wait`, without reading any of them. A pipe has no poll, so it is looked at
    /// every few milliseconds.
    pub(crate) fn readable(&self, wait: Duration) -> io::Result<bool> {
        const LOOK_EVERY: Duration = Duration::from_millis(10);
        let deadline = Instant::now() + wait;
        loop {
            let mut available = 0;
            let peeked = unsafe {
                PeekNamedPipe(
                    raw(&self.handle),
                    null_mut(),
                    0,
                    null_mut(),
                    &mut available,
                    null_mut(),
                )
            };
            if peeked == 0 {
                let error = io::Error::last_os_error();
                return match error.raw_os_error().map(|code| code as u32) {
                    Some(ERROR_BROKEN_PIPE | ERROR_NO_DATA | ERROR_PIPE_NOT_CONNECTED) => Ok(true),
                    _ => Err(error),
                };
            }
            if available > 0 {
                return Ok(true);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(false);
            }
            thread::sleep(LOOK_EVERY.min(left));
        }
    }

    /// Ends the connection for every handle of this end, as a Unix socket's shutdown does, once
    /// the client has read everything written to it, or past [`IO_TIMEOUT`]: a disconnect alone
    /// would discard what it has not read. A read waiting on a copy of this end ends too. Only a
    /// server's end is disconnected; a client's ends when its handles close.
    pub(crate) fn hang_up(&self) {
        if !self.server {
            return;
        }
        // The flush waits for as long as the client neither reads nor closes its end, and
        // cannot be given a deadline of its own: it waits on a copy of this end on a thread of
        // its own, which the disconnect ends. A client that has gone fails the flush at once.
        if let Ok(copy) = self.try_clone() {
            let (flushed, wait) = std::sync::mpsc::channel();
            let flushing = thread::Builder::new()
                .name("rdx-pipe-flush".into())
                .spawn(move || {
                    unsafe { FlushFileBuffers(raw(&copy.handle)) };
                    let _ = flushed.send(());
                });
            if flushing.is_ok() {
                let _ = wait.recv_timeout(IO_TIMEOUT);
            }
        }
        unsafe { DisconnectNamedPipe(raw(&self.handle)) };
    }

    fn transfer(
        &self,
        buffer: *mut u8,
        length: usize,
        writing: bool,
        deadline: Instant,
    ) -> io::Result<usize> {
        if Instant::now() >= deadline {
            return Err(timeout());
        }
        let event = event()?;
        let mut overlapped = OVERLAPPED {
            hEvent: raw(&event),
            ..OVERLAPPED::default()
        };
        let length = length.min(u32::MAX as usize) as u32;
        let result = unsafe {
            if writing {
                WriteFile(
                    raw(&self.handle),
                    buffer,
                    length,
                    null_mut(),
                    &mut overlapped,
                )
            } else {
                ReadFile(
                    raw(&self.handle),
                    buffer,
                    length,
                    null_mut(),
                    &mut overlapped,
                )
            }
        };
        if result != 0 {
            let mut transferred = 0;
            if unsafe { GetOverlappedResult(raw(&self.handle), &overlapped, &mut transferred, 0) }
                == 0
            {
                return Err(io::Error::last_os_error());
            }
            return Ok(transferred as usize);
        }
        if unsafe { GetLastError() } != ERROR_IO_PENDING {
            return Err(io::Error::last_os_error());
        }
        wait_operation(raw(&self.handle), &mut overlapped, &event, deadline).map(|n| n as usize)
    }
}

impl Read for PipeStream {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        let deadline = self
            .read_deadline
            .unwrap_or_else(|| Instant::now() + IO_TIMEOUT);
        match self.transfer(buffer.as_mut_ptr(), buffer.len(), false, deadline) {
            Err(error) if matches!(error.raw_os_error(), Some(code) if code as u32 == ERROR_BROKEN_PIPE || code as u32 == ERROR_NO_DATA || code as u32 == ERROR_PIPE_NOT_CONNECTED) => {
                Ok(0)
            }
            result => result,
        }
    }
}

impl Write for PipeStream {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        self.transfer(
            buffer.as_ptr().cast_mut(),
            buffer.len(),
            true,
            self.write_deadline
                .unwrap_or_else(|| Instant::now() + IO_TIMEOUT),
        )
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub fn read_socket(stream: &mut PipeStream, duration: Duration) -> io::Result<Message> {
    stream.read_deadline = Some(Instant::now() + duration);
    let result = read(stream);
    stream.read_deadline = None;
    result
}

pub struct PipeListener {
    name: String,
    handle: Mutex<Option<OwnedHandle>>,
    #[cfg(test)]
    fail_replacement: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    simulate_pending_no_data: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    pending_connect: Mutex<Option<std::sync::mpsc::Sender<()>>>,
}

impl PipeListener {
    pub fn bind_host() -> io::Result<Self> {
        Self::bind(own_host_pipe()?)
    }

    pub fn bind_viewer_owner() -> io::Result<Self> {
        Self::bind(session_pipe_name("viewer-owner")?)
    }

    /// The RDX app's single-instance pipe: the process that makes its first instance is the
    /// channel's one app in this session, and later launches hand themselves to it.
    pub fn bind_app_instance() -> io::Result<Self> {
        Self::bind(session_pipe_name(APP_INSTANCE)?)
    }

    /// The interface's single-instance pipe, beside the app's and by the same rules:
    /// the process that makes its first instance is the channel's one interface in this
    /// session.
    pub fn bind_interface_instance() -> io::Result<Self> {
        Self::bind(session_pipe_name(INTERFACE_INSTANCE)?)
    }

    fn bind(name: String) -> io::Result<Self> {
        let handle = new_server(&name, true)?;
        Ok(Self {
            name,
            handle: Mutex::new(Some(handle)),
            #[cfg(test)]
            fail_replacement: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            simulate_pending_no_data: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            pending_connect: Mutex::new(None),
        })
    }

    fn replacement(&self) -> io::Result<OwnedHandle> {
        #[cfg(test)]
        if self
            .fail_replacement
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            return Err(io::Error::other("injected pipe replacement failure"));
        }
        new_server(&self.name, false)
    }

    pub fn accept(&self, deadline: Instant) -> io::Result<PipeStream> {
        let mut guard = self
            .handle
            .lock()
            .map_err(|_| invalid("local pipe listener poisoned"))?;
        loop {
            let handle = raw(guard.as_ref().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "local pipe listener lost ownership",
                )
            })?);
            if Instant::now() >= deadline {
                return Err(timeout());
            }
            let event = event()?;
            let mut overlapped = OVERLAPPED {
                hEvent: raw(&event),
                ..OVERLAPPED::default()
            };
            let result = unsafe { ConnectNamedPipe(handle, &mut overlapped) };
            let stale = if result == 0 {
                match unsafe { GetLastError() } {
                    ERROR_PIPE_CONNECTED => false,
                    ERROR_IO_PENDING => {
                        #[cfg(test)]
                        if let Some(sender) = self.pending_connect.lock().unwrap().take() {
                            let _ = sender.send(());
                        }
                        let completion = wait_operation(handle, &mut overlapped, &event, deadline);
                        #[cfg(test)]
                        let force_no_data = self
                            .simulate_pending_no_data
                            .swap(false, std::sync::atomic::Ordering::SeqCst);
                        #[cfg(test)]
                        let completion = if completion.is_ok() && force_no_data {
                            Err(io::Error::from_raw_os_error(ERROR_NO_DATA as i32))
                        } else {
                            completion
                        };
                        match completion {
                            Ok(_) => false,
                            Err(error) if error.raw_os_error() == Some(ERROR_NO_DATA as i32) => {
                                true
                            }
                            Err(error) => return Err(error),
                        }
                    }
                    ERROR_NO_DATA => true,
                    _ => return Err(io::Error::last_os_error()),
                }
            } else {
                false
            };
            if stale {
                if unsafe { DisconnectNamedPipe(handle) } == 0 {
                    let error = io::Error::last_os_error();
                    guard.take();
                    return Err(error);
                }
                continue;
            }
            if let Err(error) = same_user_handle(handle, true, true) {
                if unsafe { DisconnectNamedPipe(handle) } == 0 {
                    guard.take();
                    return Err(error);
                }
                continue;
            }
            let replacement = match self.replacement() {
                Ok(replacement) => replacement,
                Err(error) => {
                    if unsafe { DisconnectNamedPipe(handle) } == 0 {
                        guard.take();
                    }
                    return Err(error);
                }
            };
            let connected = guard.replace(replacement).unwrap();
            return Ok(PipeStream {
                handle: connected,
                server: true,
                read_deadline: None,
                write_deadline: None,
            });
        }
    }
}

pub struct Bootstrap {
    listener: PipeListener,
    pub path: String,
    pub nonce: String,
}

impl Bootstrap {
    pub fn new() -> io::Result<Self> {
        let suffix = nonce()?;
        let nonce = nonce()?;
        let path = format!("{}{}", bootstrap_pipe_prefix()?, &suffix[..16]);
        let listener = PipeListener::bind(path.clone())?;
        Ok(Self {
            listener,
            path,
            nonce,
        })
    }

    pub fn accept(&self, deadline: Instant) -> io::Result<PipeStream> {
        let mut stream = self.listener.accept(deadline)?;
        let remaining = deadline
            .saturating_duration_since(Instant::now())
            .min(IO_TIMEOUT);
        match read_socket(&mut stream, remaining)? {
            Message::StartupHello { nonce } if nonce == self.nonce => Ok(stream),
            _ => Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "bootstrap proof mismatch",
            )),
        }
    }

    pub fn accept_child(
        self,
        child: &impl AsRawHandle,
        deadline: Instant,
    ) -> io::Result<PipeStream> {
        let expected_pid = unsafe { GetProcessId(child.as_raw_handle()) };
        if expected_pid == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut stream = self.listener.accept(deadline)?;
        let actual_pid = peer_pid(&stream)?;
        if actual_pid != expected_pid {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "bootstrap child process mismatch",
            ));
        }
        same_session(actual_pid)?;
        let remaining = deadline
            .saturating_duration_since(Instant::now())
            .min(IO_TIMEOUT);
        match read_socket(&mut stream, remaining)? {
            Message::StartupHello { nonce } if nonce == self.nonce => Ok(stream),
            _ => Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "bootstrap proof mismatch",
            )),
        }
    }

    pub fn accept_viewer_child(
        self,
        child: &impl AsRawHandle,
        deadline: Instant,
    ) -> io::Result<(PipeStream, crate::client_owner::OwnerInstance)> {
        let expected_pid = unsafe { GetProcessId(child.as_raw_handle()) };
        if expected_pid == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut stream = self.listener.accept(deadline)?;
        if peer_pid(&stream)? != expected_pid {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "bootstrap child process mismatch",
            ));
        }
        stream.read_deadline = Some(deadline.min(Instant::now() + IO_TIMEOUT));
        let hello = crate::viewer::read(&mut stream);
        stream.read_deadline = None;
        match hello? {
            crate::viewer::Message::ViewerHello { nonce, owner } if nonce == self.nonce => {
                Ok((stream, owner))
            }
            _ => Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "viewer bootstrap proof mismatch",
            )),
        }
    }
}

/// Why a pipe was not opened by its deadline.
enum Unopened {
    /// Nothing serves a pipe of that name.
    Absent,
    /// A server does, and every instance of its pipe was taken by another client.
    Busy,
}

fn connect(name: &str, deadline: Instant) -> io::Result<PipeStream> {
    open(name, deadline)?.map_err(|_| timeout())
}

/// Opens the pipe, trying again until `deadline` while it is missing or busy. Which of the
/// two it was at the last try is told apart, because only one of them means that no server
/// runs: a server keeps a pipe of its name for as long as it lives.
fn open(name: &str, deadline: Instant) -> io::Result<Result<PipeStream, Unopened>> {
    let name = wide(name);
    loop {
        let handle = unsafe {
            CreateFileW(
                name.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                null(),
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL
                    | FILE_FLAG_OVERLAPPED
                    | SECURITY_SQOS_PRESENT
                    | SECURITY_IDENTIFICATION,
                null_mut(),
            )
        };
        if handle != INVALID_HANDLE_VALUE {
            let stream = PipeStream {
                handle: owned(handle)?,
                server: false,
                read_deadline: None,
                write_deadline: None,
            };
            same_user(&stream)?;
            return Ok(Ok(stream));
        }
        let error = io::Error::last_os_error();
        let unopened = match error.raw_os_error().map(|code| code as u32) {
            Some(ERROR_FILE_NOT_FOUND) => Unopened::Absent,
            Some(ERROR_PIPE_BUSY) => Unopened::Busy,
            _ => return Err(error),
        };
        if Instant::now() >= deadline {
            return Ok(Err(unopened));
        }
        thread::sleep(
            Duration::from_millis(20).min(deadline.saturating_duration_since(Instant::now())),
        );
    }
}

/// Opens the host's pipe as `open` does, and refuses a server below medium integrity (or
/// below this process, where it runs lower). Every client of the host opens it here.
fn open_host(deadline: Instant) -> io::Result<Result<PipeStream, Unopened>> {
    let opened = open(&host_pipe()?, deadline)?;
    if let Ok(stream) = &opened {
        server_not_below_medium_integrity(stream)?;
    }
    Ok(opened)
}

pub fn connect_host() -> io::Result<PipeStream> {
    open_host(Instant::now() + IO_TIMEOUT)?.map_err(|_| timeout())
}

pub fn connect_pipe(name: &str, deadline: Instant) -> io::Result<PipeStream> {
    let opened = open(name, deadline)?.map_err(|unopened| match unopened {
        Unopened::Absent => io::Error::new(io::ErrorKind::NotFound, "no local host"),
        Unopened::Busy => timeout(),
    })?;
    server_not_below_medium_integrity(&opened)?;
    Ok(opened)
}

/// Opens the pipe of this session's host for one request, as the Unix control socket is
/// opened. A pipe that nothing serves is `NotFound` at once, where `connect_host` would wait
/// for one: a command that finds no host does its work itself, and the pairing store's own
/// lock keeps it from a host that is only starting. A served pipe that has no free instance
/// is waited for, since its host is busy with another command, and is `TimedOut` when it
/// stays busy. The host must be a process of this account in this session, as it demands of
/// its client, and must not run below medium integrity (or below a command that runs lower).
pub fn connect_running_host() -> io::Result<PipeStream> {
    let name = host_pipe()?;
    let absent = || io::Error::new(io::ErrorKind::NotFound, "no local host");
    if matches!(pipe_served(&name), Ok(false)) {
        return Err(absent());
    }
    let stream = match open_host(Instant::now() + IO_TIMEOUT)? {
        Ok(stream) => stream,
        Err(Unopened::Absent) => return Err(absent()),
        Err(Unopened::Busy) => return Err(timeout()),
    };
    same_session(peer_pid(&stream)?)?;
    Ok(stream)
}

pub fn connect_viewer_owner(deadline: Instant) -> io::Result<PipeStream> {
    let stream = connect(&session_pipe_name("viewer-owner")?, deadline)?;
    if Instant::now() >= deadline {
        return Err(timeout());
    }
    session_server(&stream)?;
    Ok(stream)
}

/// Refuses the server of a pipe whose clients and servers require the same session unless
/// it is a process of this account in this session that does not run below medium integrity
/// (or below this process, where it runs lower).
fn session_server(stream: &PipeStream) -> io::Result<()> {
    same_user_handle(raw(&stream.handle), false, true)?;
    server_not_below_medium_integrity(stream)
}

/// Whether a viewer owner of this channel in this session, the WebRTC viewer's or the RDX
/// app's, holds the owner's place now: its pipe, which one process at a time serves. Asked
/// without opening an instance, so the owner sees no connection, and without waiting.
pub fn viewer_owner_served() -> io::Result<bool> {
    pipe_served(&session_pipe_name("viewer-owner")?)
}

/// Whether a server keeps an instance of the pipe `name`, free or busy. Any other answer is
/// an error, which the caller must take as served.
fn pipe_served(name: &str) -> io::Result<bool> {
    let wide_name = wide(name);
    if unsafe { WaitNamedPipeW(wide_name.as_ptr(), 1) } != 0 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    drop(wide_name);
    match error.raw_os_error().map(|code| code as u32) {
        Some(ERROR_FILE_NOT_FOUND) => Ok(false),
        Some(ERROR_SEM_TIMEOUT) => Ok(true),
        _ => Err(error),
    }
}

/// Opens the RDX app's single-instance pipe, whose server must be a process of this account
/// in this session that does not run below medium integrity, as the owner's must. None where
/// nothing serves it at `deadline`; `TimedOut` where it is served and had no free instance
/// for this client by then.
pub fn connect_app_instance(deadline: Instant) -> io::Result<Option<PipeStream>> {
    connect_instance(APP_INSTANCE, deadline)
}

/// Opens the interface's single-instance pipe, as [`connect_app_instance`] opens the
/// app's: its server must be of this account in this session, not below medium integrity.
pub fn connect_interface_instance(deadline: Instant) -> io::Result<Option<PipeStream>> {
    connect_instance(INTERFACE_INSTANCE, deadline)
}

/// The kinds of the single-instance pipes of the app and the interface.
const APP_INSTANCE: &str = "app-instance";
const INTERFACE_INSTANCE: &str = "interface-instance";

fn connect_instance(kind: &str, deadline: Instant) -> io::Result<Option<PipeStream>> {
    let stream = match open(&session_pipe_name(kind)?, deadline)? {
        Ok(stream) => stream,
        Err(Unopened::Absent) => return Ok(None),
        Err(Unopened::Busy) => return Err(timeout()),
    };
    session_server(&stream)?;
    Ok(Some(stream))
}

/// Opens the bootstrap pipe of the CLI that launched this viewer, for its `viewer_hello`.
/// The pipe must be a CLI's bootstrap pipe of this channel, account and session, served by
/// this account in this session.
pub fn connect_viewer_bootstrap(path: &str, deadline: Instant) -> io::Result<PipeStream> {
    let prefix = bootstrap_pipe_prefix()?;
    let suffix = path.strip_prefix(&prefix).unwrap_or_default();
    if suffix.len() != 16
        || !suffix
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(invalid("invalid bootstrap endpoint"));
    }
    let stream = connect(path, deadline)?;
    same_session(peer_pid(&stream)?)?;
    server_not_below_medium_integrity(&stream)?;
    Ok(stream)
}

pub fn connect_bootstrap(path: &str, proof: &str, deadline: Instant) -> io::Result<PipeStream> {
    let prefix = bootstrap_pipe_prefix()?;
    let suffix = path.strip_prefix(&prefix).unwrap_or_default();
    if !valid_nonce(proof)
        || suffix.len() != 16
        || !suffix
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(invalid("invalid bootstrap endpoint"));
    }
    let mut stream = connect(path, deadline)?;
    same_session(peer_pid(&stream)?)?;
    server_not_below_medium_integrity(&stream)?;
    write(
        &mut stream,
        Message::StartupHello {
            nonce: proof.to_owned(),
        },
    )?;
    Ok(stream)
}

#[derive(Debug, Clone)]
pub struct HostObservation {
    pub instance: HostInstance,
    pub snapshot: HostSnapshot,
    pub process_id: u32,
}

// Made once per stop and moved straight to its caller: boxing the snapshot saves nothing.
#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub enum StopOutcome {
    Confirmed(HostSnapshot),
    CleanupPending,
}

fn process_exit(process: HANDLE, deadline: Instant) -> io::Result<bool> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    let millis = remaining.as_millis().min(u32::MAX as u128 - 1) as u32;
    match unsafe { WaitForSingleObject(process, millis) } {
        WAIT_OBJECT_0 => Ok(true),
        WAIT_TIMEOUT => Ok(false),
        WAIT_FAILED => Err(io::Error::last_os_error()),
        _ => Err(invalid("unexpected host process wait result")),
    }
}

fn confirmed_departure(
    process: HANDLE,
    stream: &mut PipeStream,
    deadline: Instant,
) -> io::Result<bool> {
    if !process_exit(process, deadline)? {
        return Ok(false);
    }
    let mut exit_code = u32::MAX;
    if unsafe { GetExitCodeProcess(process, &mut exit_code) } == 0 {
        return Err(io::Error::last_os_error());
    }
    if exit_code != 0 {
        return Ok(false);
    }
    Ok(matches!(
        read_socket(stream, deadline.saturating_duration_since(Instant::now())),
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof
    ))
}

pub struct WindowsHostClient {
    stream: PipeStream,
    process: OwnedHandle,
    process_id: u32,
    observed: Option<HostInstance>,
}

impl WindowsHostClient {
    /// Connects to the host of this Windows session. No host and a host that is busy with
    /// other clients both end in `TimedOut`; `find` tells them apart.
    pub fn connect() -> io::Result<Self> {
        Self::find()?.ok_or_else(timeout)
    }

    /// Connects as `connect` does and says when there is no host: None when nothing serves
    /// the host's pipe in this session. `TimedOut` then means only that a host is there and
    /// had no free instance of its pipe for this client in time.
    pub fn find() -> io::Result<Option<Self>> {
        let deadline = Instant::now() + Duration::from_millis(300);
        match open_host(deadline)? {
            Ok(stream) => Self::over(stream).map(Some),
            Err(Unopened::Absent) => Ok(None),
            Err(Unopened::Busy) => Err(timeout()),
        }
    }

    fn over(stream: PipeStream) -> io::Result<Self> {
        let process_id = peer_pid(&stream)?;
        let process = owned(unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                0,
                process_id,
            )
        })?;
        if unsafe { GetProcessId(raw(&process)) } != process_id {
            return Err(invalid("local host process identity changed"));
        }
        same_session(process_id)?;
        Ok(Self {
            stream,
            process,
            process_id,
            observed: None,
        })
    }

    /// Whether the host runs elevated, read from its own process token: at high integrity or
    /// above, where Windows lets its input reach windows that run as administrator.
    pub fn runs_elevated(&self) -> io::Result<bool> {
        process_elevated(raw(&self.process))
    }

    fn is_live_peer(&self) -> bool {
        let is_open = unsafe {
            PeekNamedPipe(
                raw(&self.stream.handle),
                null_mut(),
                0,
                null_mut(),
                null_mut(),
                null_mut(),
            )
        } != 0;
        is_open
            && process_exit(raw(&self.process), Instant::now()).is_ok_and(|exited| !exited)
            && peer_pid(&self.stream).is_ok_and(|current| current == self.process_id)
    }

    pub fn executable_path(&self) -> io::Result<PathBuf> {
        if !self.is_live_peer() {
            return Err(invalid("local host pipe peer is no longer active"));
        }
        crate::windows_authenticode::admit(crate::windows_authenticode::own_signer(), || {
            let probe = crate::windows_authenticode::probe_process_image(raw(&self.process));
            if !self.is_live_peer() {
                return crate::windows_authenticode::SignerProbe::Error;
            }
            probe
        })
        .map_err(|_| invalid("local host executable failed publisher verification"))?;
        let mut buffer = vec![0u16; 512];
        let path = loop {
            let mut length = u32::try_from(buffer.len()).unwrap_or(u32::MAX);
            let ok = unsafe {
                QueryFullProcessImageNameW(raw(&self.process), 0, buffer.as_mut_ptr(), &mut length)
            };
            if ok != 0 {
                let path = PathBuf::from(std::ffi::OsString::from_wide(&buffer[..length as usize]));
                if path.is_absolute() {
                    break path;
                }
                return Err(invalid("host executable path is not absolute"));
            }
            let error = unsafe { GetLastError() };
            if error == ERROR_INSUFFICIENT_BUFFER && buffer.len() < 32_768 {
                buffer.resize(buffer.len() * 2, 0);
                continue;
            }
            return Err(io::Error::from_raw_os_error(error as i32));
        };
        if !path
            .file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case("rdx-host.exe"))
        {
            return Err(invalid("host executable name is not rdx-host.exe"));
        }
        crate::windows_package::reject_reparse_points(&path)?;
        if !self.is_live_peer() {
            return Err(invalid("local host pipe peer changed during verification"));
        }
        Ok(path)
    }

    pub fn inspect(&mut self, duration: Duration) -> io::Result<HostObservation> {
        write(&mut self.stream, Message::Inspect {})?;
        let (instance, snapshot) = match read_socket(&mut self.stream, duration)? {
            Message::HostState { instance, snapshot } => {
                (HostInstance::try_from(instance)?, snapshot)
            }
            _ => return Err(invalid("invalid local host inspection")),
        };
        self.observed = Some(instance.clone());
        Ok(HostObservation {
            instance,
            snapshot,
            process_id: self.process_id,
        })
    }

    /// Asks the host for a pairing code. The holder of its lease proves it with
    /// `owner_nonce`; another command names none and is given a renewal only by a host in
    /// the background, and only while it runs with the host's rights (`invitation::granted`).
    pub fn request_invitation(
        &mut self,
        instance: &HostInstance,
        owner_nonce: Option<&str>,
        mode: crate::invitation::Mode,
    ) -> io::Result<(String, crate::invitation::Reply)> {
        if self.observed.as_ref() != Some(instance) || owner_nonce.is_some_and(|n| !valid_nonce(n))
        {
            return Err(invalid(
                "host instance was not inspected on this connection",
            ));
        }
        if process_exit(raw(&self.process), Instant::now())? {
            return Err(invalid("local host exited"));
        }
        let request_nonce = nonce()?;
        write(
            &mut self.stream,
            Message::OpenInvitation {
                instance: instance.clone(),
                nonce: request_nonce.clone(),
                owner_nonce: owner_nonce.map(str::to_owned),
                mode,
            },
        )?;
        let reply = crate::invitation::read_socket(&mut self.stream, Duration::from_secs(20))?;
        let matches = match &reply {
            crate::invitation::Reply::Invitation { invitation } => {
                invitation.instance == *instance && invitation.nonce == request_nonce
            }
            crate::invitation::Reply::Unchanged {
                instance: actual,
                nonce,
            } => actual == instance && nonce == &request_nonce,
        };
        if !matches || process_exit(raw(&self.process), Instant::now())? {
            return Err(invalid("private invitation owner changed"));
        }
        Ok((request_nonce, reply))
    }

    pub fn acknowledge_invitation(
        &mut self,
        instance: &HostInstance,
        nonce: String,
    ) -> io::Result<()> {
        if self.observed.as_ref() != Some(instance) || !valid_nonce(&nonce) {
            return Err(invalid("private invitation owner changed"));
        }
        write(
            &mut self.stream,
            Message::InvitationDelivered {
                instance: instance.clone(),
                nonce,
            },
        )
    }

    /// Whether the host `instance`, inspected on this connection, would move to a background
    /// owner as it runs (`lease_move`): a terminal or an interface holds its lease. A host that
    /// does not answer the question, as one from before it, does not; the connection is then of
    /// no further use.
    pub fn moves_lease(&mut self, instance: &HostInstance) -> bool {
        if self.observed.as_ref() != Some(instance)
            || write(&mut self.stream, Message::InspectCapabilities {}).is_err()
        {
            return false;
        }
        matches!(
            read_socket(&mut self.stream, IO_TIMEOUT),
            Ok(Message::HostCapabilities {
                instance: actual,
                lease_transfer: true,
                ..
            }) if actual == *instance
        )
    }

    /// Takes the lease of the host `instance`, inspected on this connection, for a background
    /// owner: `rdx host --detach` beside a host that a terminal or an interface keeps alive.
    /// The host asks its lease holder, which lets the lease go and gives this process the
    /// host's job. `take` is given that job and the host's process to hold before the host is
    /// told that the lease is taken, so a failure there leaves the lease where it was.
    pub fn adopt_lease<T>(
        mut self,
        instance: &HostInstance,
        take: impl FnOnce(Offered) -> io::Result<T>,
    ) -> io::Result<Adoption<T>> {
        if self.observed.as_ref() != Some(instance) {
            return Err(invalid(
                "host instance was not inspected on this connection",
            ));
        }
        if process_exit(raw(&self.process), Instant::now())? {
            return Err(invalid("local host exited"));
        }
        let command_nonce = nonce()?;
        write(
            &mut self.stream,
            Message::AdoptLease {
                instance: instance.clone(),
                command_nonce: command_nonce.clone(),
            },
        )?;
        let (job, in_job) = match read_socket(&mut self.stream, MOVE_REPLY)? {
            Message::LeaseMoveRefused {
                instance: actual,
                refusal,
            } if actual == *instance => return Ok(Adoption::Refused(refusal)),
            Message::LeaseOffered {
                instance: actual,
                job,
                in_job,
            } if actual == *instance => (job, in_job),
            _ => return Err(invalid("invalid host lease offer")),
        };
        let process = self.process.try_clone()?;
        let taken = take(Offered {
            job,
            in_job,
            process,
        })?;
        Ok(self.confirm_taken(instance, command_nonce, taken))
    }

    /// Tells the host the lease is taken and renews it once: the host's answer is the first
    /// word it gives its new lease holder.
    fn confirm_taken<T>(
        mut self,
        instance: &HostInstance,
        command_nonce: String,
        taken: T,
    ) -> Adoption<T> {
        let renewed = write(
            &mut self.stream,
            Message::LeaseTaken {
                instance: instance.clone(),
            },
        )
        .and_then(|()| {
            write(
                &mut self.stream,
                Message::Renew {
                    instance: instance.to_string(),
                },
            )
        })
        .and_then(|()| read_socket(&mut self.stream, IO_TIMEOUT));
        let snapshot = match renewed {
            Ok(Message::HostState {
                instance: actual,
                snapshot,
            }) if actual == instance.as_str() => snapshot,
            Ok(_) => return Adoption::Unconfirmed(invalid("invalid host lease response"), taken),
            Err(error) => return Adoption::Unconfirmed(error, taken),
        };
        let lease = WindowsOwnerLease {
            stream: self.stream,
            instance: instance.clone(),
            snapshot,
            process: self.process,
            command_nonce,
        };
        Adoption::Leased(Box::new(lease), taken)
    }

    pub fn stop(&mut self, instance: &HostInstance, duration: Duration) -> io::Result<StopOutcome> {
        if self.observed.as_ref() != Some(instance) {
            return Err(invalid(
                "host instance was not inspected on this connection",
            ));
        }
        if process_exit(raw(&self.process), Instant::now())? {
            return Ok(StopOutcome::CleanupPending);
        }
        let deadline = Instant::now() + duration;
        write(
            &mut self.stream,
            Message::Stop {
                instance: instance.to_string(),
            },
        )?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        match read_socket(&mut self.stream, remaining)? {
            Message::Stopped {
                instance: actual,
                cleanup_confirmed: true,
                snapshot,
            } if actual == instance.as_str() => {
                if confirmed_departure(raw(&self.process), &mut self.stream, deadline)? {
                    Ok(StopOutcome::Confirmed(snapshot))
                } else {
                    Ok(StopOutcome::CleanupPending)
                }
            }
            Message::CleanupPending { instance: actual }
            | Message::Stopped {
                instance: actual,
                cleanup_confirmed: false,
                ..
            } if actual == instance.as_str() => Ok(StopOutcome::CleanupPending),
            _ => Err(invalid("invalid local host stop response")),
        }
    }
}

/// What a host's lease holder gives the command that asked for the lease (`adopt_lease`).
pub struct Offered {
    /// The handle of the host's job in this process, as the earlier holder put it there.
    pub job: u64,
    /// The host also stays in the job around the earlier holder, which does not end it.
    pub in_job: bool,
    /// The host's process.
    pub process: OwnedHandle,
}

/// How a request for a host's lease ended.
pub enum Adoption<T> {
    /// This process holds the lease, and what `take` made of the offer.
    Leased(Box<WindowsOwnerLease>, T),
    /// The host, or its lease holder, kept the lease, for this reason.
    Refused(lease_move::Refusal),
    /// The offer was taken and the host's next word did not come as it should: the host may
    /// hold this process's lease, which then ended with this connection, so that the host
    /// stops although its earlier holder was told that it moved, or still its earlier
    /// holder's. What `take` made of the offer is handed back, so that a host that lost its
    /// lease can stop as it does then before this process lets go of it.
    Unconfirmed(io::Error, T),
}

/// What a lease holder that lets its lease go gives the host for the command that asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HandOver {
    /// The handle of the host's job, put in the asking process.
    pub job: u64,
    /// The host also stays in the job around this holder, which does not end it.
    pub in_job: bool,
}

/// What a renewal of a lease that a command asked for meanwhile came to.
// Made once per renewal and moved straight to its caller: boxing the snapshot saves nothing.
#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub enum Renewal {
    /// The lease is this holder's still, with the host's state.
    State(HostSnapshot),
    /// The host holds the asker's lease now, and this holder's lease has ended.
    Moved,
}

pub struct WindowsOwnerLease {
    stream: PipeStream,
    instance: HostInstance,
    snapshot: HostSnapshot,
    process: OwnedHandle,
    command_nonce: String,
}

impl WindowsOwnerLease {
    /// Takes the lease of the host that answered `proof`, for a terminal's `rdx host` or an
    /// interface, which shows the host's pairing codes: the host gives them to it alone.
    pub fn negotiate(stream: PipeStream, proof: &str) -> io::Result<Self> {
        Self::negotiate_kept(stream, proof, false)
    }

    /// Takes the lease for an owner that keeps the host in the background with no screen of
    /// its own (sign-in startup's, the `--detach` one): the host then also gives a renewed code
    /// to another command of its account that runs with its rights.
    pub fn negotiate_background(stream: PipeStream, proof: &str) -> io::Result<Self> {
        Self::negotiate_kept(stream, proof, true)
    }

    fn negotiate_kept(mut stream: PipeStream, proof: &str, background: bool) -> io::Result<Self> {
        if !valid_nonce(proof) {
            return Err(invalid("invalid foreground proof"));
        }
        let process_id = peer_pid(&stream)?;
        let process = owned(unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                0,
                process_id,
            )
        })?;
        if unsafe { GetProcessId(raw(&process)) } != process_id {
            return Err(invalid("foreground host process identity changed"));
        }
        same_session(process_id)?;
        let instance = match read_socket(&mut stream, IO_TIMEOUT)? {
            Message::HostHello { nonce, instance } if nonce == proof => {
                HostInstance::try_from(instance)?
            }
            _ => return Err(invalid("host launch identity mismatch")),
        };
        let command_nonce = nonce()?;
        write(
            &mut stream,
            Message::Lease {
                nonce: proof.to_owned(),
                instance: instance.to_string(),
                command_nonce: command_nonce.clone(),
                background,
            },
        )?;
        let snapshot = match read_socket(&mut stream, IO_TIMEOUT)? {
            Message::HostState {
                instance: actual,
                snapshot,
            } if actual == instance.as_str() => snapshot,
            _ => return Err(invalid("invalid initial host lease state")),
        };
        Ok(Self {
            stream,
            instance,
            snapshot,
            process,
            command_nonce,
        })
    }

    pub fn instance(&self) -> &HostInstance {
        &self.instance
    }

    pub fn command_nonce(&self) -> &str {
        &self.command_nonce
    }

    pub fn snapshot(&self) -> &HostSnapshot {
        &self.snapshot
    }

    pub fn renew(&mut self, duration: Duration) -> io::Result<HostSnapshot> {
        write(
            &mut self.stream,
            Message::Renew {
                instance: self.instance.to_string(),
            },
        )?;
        match read_socket(&mut self.stream, duration)? {
            Message::HostState { instance, snapshot } if instance == self.instance.as_str() => {
                self.snapshot = snapshot.clone();
                Ok(snapshot)
            }
            _ => Err(invalid("invalid host lease response")),
        }
    }

    /// Renews the lease as `renew` does, for a terminal or an interface, whose host moves to a
    /// background owner when one asks (`lease_move`): the host asks in place of the renewal's
    /// answer, and `consent` says, for the asking process `process_id`, whether this holder lets
    /// the lease go. It proves that it holds the lease with its command nonce, which is no
    /// longer the lease's once the host holds the asker's.
    pub fn renew_or_move(
        &mut self,
        duration: Duration,
        consent: impl FnOnce(u32) -> Result<HandOver, lease_move::Refusal>,
    ) -> io::Result<Renewal> {
        write(
            &mut self.stream,
            Message::Renew {
                instance: self.instance.to_string(),
            },
        )?;
        let process_id = match read_socket(&mut self.stream, duration)? {
            Message::HostState { instance, snapshot } if instance == self.instance.as_str() => {
                self.snapshot = snapshot.clone();
                return Ok(Renewal::State(snapshot));
            }
            Message::LeaseMoveAsked {
                instance,
                process_id,
            } if instance == self.instance => process_id,
            _ => return Err(invalid("invalid host lease response")),
        };
        let instance = self.instance.clone();
        let answer = match consent(process_id) {
            Ok(HandOver { job, in_job }) => Message::LeaseMoveConsented {
                instance,
                command_nonce: self.command_nonce.clone(),
                job,
                in_job,
            },
            Err(refusal) => Message::LeaseMoveDeclined { instance, refusal },
        };
        write(&mut self.stream, answer)?;
        match read_socket(&mut self.stream, MOVE_OUTCOME)? {
            Message::HostTransferred { instance } if instance == self.instance => {
                Ok(Renewal::Moved)
            }
            Message::HostState { instance, snapshot } if instance == self.instance.as_str() => {
                self.snapshot = snapshot.clone();
                Ok(Renewal::State(snapshot))
            }
            _ => Err(invalid("invalid host lease move outcome")),
        }
    }

    pub fn stop(&mut self, duration: Duration) -> io::Result<StopOutcome> {
        let deadline = Instant::now() + duration;
        write(
            &mut self.stream,
            Message::Stop {
                instance: self.instance.to_string(),
            },
        )?;
        match read_socket(
            &mut self.stream,
            deadline.saturating_duration_since(Instant::now()),
        )? {
            Message::Stopped {
                instance,
                cleanup_confirmed: true,
                snapshot,
            } if instance == self.instance.as_str() => {
                if confirmed_departure(raw(&self.process), &mut self.stream, deadline)? {
                    Ok(StopOutcome::Confirmed(snapshot))
                } else {
                    Ok(StopOutcome::CleanupPending)
                }
            }
            Message::CleanupPending { instance }
            | Message::Stopped {
                instance,
                cleanup_confirmed: false,
                ..
            } if instance == self.instance.as_str() => Ok(StopOutcome::CleanupPending),
            _ => Err(invalid("invalid host lease stop response")),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StopOwner {
    Lease,
    HostClient,
    LeaseLost,
    ControlFailed,
    Internal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowsStopCause {
    Local,
    LeaseLost,
    ControlFailed,
}

struct ForegroundState {
    snapshot: HostSnapshot,
    stop_owner: Option<StopOwner>,
    lease_lost: bool,
    shutdown_requested: bool,
    finished: Option<bool>,
    control_failed: bool,
    /// The nonce that the lease holder's commands prove. It changes only when the lease
    /// moves to a background owner (`lease_move`), and the earlier holder's then proves
    /// nothing.
    command_nonce: Zeroizing<String>,
    /// The lease holder's word that it keeps the host in the background (`Message::Lease`),
    /// which a lease that moved to a background owner says too.
    is_background: bool,
}

impl ForegroundState {
    fn is_stopping(&self) -> bool {
        self.stop_owner.is_some() || self.shutdown_requested
    }
}

/// A command's request for the host's lease (`Message::AdoptLease`), for the lease worker to
/// put to the lease holder at its next renewal. While one is pending or under way the host
/// takes no other: `_busy` says so until it is dropped.
struct MoveRequest {
    stream: PipeStream,
    command_nonce: Zeroizing<String>,
    process_id: u32,
    /// The asking process, held from the request to the end of the move, so that the ID the
    /// lease holder is given names that process and no other (`hold_client_process`).
    _process: OwnedHandle,
    asked_at: Instant,
    _busy: MoveBusy,
}

struct MoveBusy(Arc<AtomicBool>);

impl Drop for MoveBusy {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

struct ForegroundShared {
    instance: HostInstance,
    state: Mutex<ForegroundState>,
    pending_move: Mutex<Option<MoveRequest>>,
    move_busy: Arc<AtomicBool>,
    invitation: Mutex<Option<WindowsInvitationRequest>>,
    invitation_busy: Arc<AtomicBool>,
    /// A pending `rdx devices forget` request for the host loop to answer.
    forget: Mutex<Option<crate::ForgetRequest>>,
    /// A pending reset of the daily pairing starts, for the host loop to answer.
    starts_reset: Mutex<Option<crate::StartsResetRequest>>,
    /// Why the pairing code the host opened last takes no more starts, as its loop last said.
    pairing_limit: Mutex<Option<crate::PairingLimit>>,
    /// Where guest-link requests go, once the host serves them.
    guest_links: Mutex<Option<GuestLinkSink>>,
    changed: Condvar,
    #[cfg(test)]
    panic_on_renew: std::sync::atomic::AtomicBool,
}

type GuestLinkSink = Arc<dyn Fn(crate::guest::GuestLinkRequest) + Send + Sync>;

pub struct WindowsInvitationRequest {
    pub mode: crate::invitation::Mode,
    /// Whether the command may have the host's first code: only the lease holder may.
    pub initial_allowed: bool,
    pub nonce: String,
    pub instance: HostInstance,
    stream: PipeStream,
    busy: Arc<AtomicBool>,
}

impl Drop for WindowsInvitationRequest {
    fn drop(&mut self) {
        self.busy.store(false, Ordering::Release);
    }
}

impl WindowsInvitationRequest {
    pub fn unchanged(mut self) -> io::Result<()> {
        crate::invitation::unchanged(&mut self.stream, self.instance.clone(), self.nonce.clone())
    }

    pub fn deliver(mut self, invitation: crate::invitation::Invitation) -> io::Result<()> {
        crate::invitation::write(&mut self.stream, invitation)?;
        match read_socket(&mut self.stream, IO_TIMEOUT)? {
            Message::InvitationDelivered { instance, nonce }
                if instance == self.instance && nonce == self.nonce =>
            {
                Ok(())
            }
            _ => Err(invalid("private invitation acknowledgement mismatch")),
        }
    }
}

impl ForegroundShared {
    fn snapshot(&self) -> HostSnapshot {
        self.state.lock().unwrap().snapshot.clone()
    }

    fn request_stop(&self, owner: StopOwner) -> bool {
        let mut state = self.state.lock().unwrap();
        if owner == StopOwner::LeaseLost {
            state.lease_lost = true;
        }
        let first = state.stop_owner.is_none();
        if first {
            state.stop_owner = Some(owner);
        }
        if state.snapshot.listener != "failed" && state.snapshot.listener != "stopped" {
            state.snapshot.listener = "stopping".into();
        }
        self.changed.notify_all();
        first
    }

    fn fail(&self) {
        self.state.lock().unwrap().control_failed = true;
        self.request_stop(StopOwner::ControlFailed);
    }

    fn shutting_down(&self) -> bool {
        self.state.lock().unwrap().shutdown_requested
    }

    /// Whether `proof` is the nonce of the host's lease holder now.
    fn is_holder(&self, proof: &str) -> bool {
        self.state.lock().unwrap().command_nonce.as_str() == proof
    }

    /// Makes the asker whose nonce is `command_nonce` the host's lease holder, as a background
    /// one, unless the host is stopping. From here the earlier holder's nonce proves nothing.
    fn commit_move(&self, command_nonce: Zeroizing<String>) -> bool {
        let mut state = self.state.lock().unwrap();
        if state.is_stopping() {
            return false;
        }
        state.command_nonce = command_nonce;
        state.is_background = true;
        true
    }

    fn holder_state(&self, stream: &mut PipeStream) -> io::Result<()> {
        write(
            stream,
            Message::HostState {
                instance: self.instance.to_string(),
                snapshot: self.snapshot(),
            },
        )
    }

    fn stop_reply(&self, stream: &mut PipeStream) -> io::Result<()> {
        let mut state = self.state.lock().unwrap();
        let deadline = Instant::now() + Duration::from_secs(45);
        while state.finished.is_none() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let (next, _) = self.changed.wait_timeout(state, remaining).unwrap();
            state = next;
        }
        let reply = if state.finished == Some(true) {
            Message::Stopped {
                instance: self.instance.to_string(),
                cleanup_confirmed: true,
                snapshot: state.snapshot.clone(),
            }
        } else {
            Message::CleanupPending {
                instance: self.instance.to_string(),
            }
        };
        drop(state);
        write(stream, reply)
    }
}

fn host_client_loop(shared: &ForegroundShared, stream: &mut PipeStream) -> io::Result<()> {
    loop {
        if shared.shutting_down() {
            return Ok(());
        }
        match read_socket(stream, IO_TIMEOUT) {
            Ok(Message::OpenInvitation {
                instance,
                nonce,
                owner_nonce,
                mode,
            }) => {
                let state = shared.state.lock().unwrap();
                let is_open = instance == shared.instance
                    && valid_nonce(&nonce)
                    && state.stop_owner.is_none()
                    && !state.shutdown_requested
                    && state.snapshot.listener == "listening"
                    && state
                        .snapshot
                        .endpoints
                        .iter()
                        .any(|endpoint| endpoint.transport == crate::HostTransport::Lan);
                let (holder, is_background) = (state.command_nonce.clone(), state.is_background);
                drop(state);
                // The rights are read only for a command that is not the lease holder, and
                // only of a host that could give it a code; rights that cannot be read give
                // none.
                let granted = is_open
                    .then(|| {
                        crate::invitation::granted(
                            owner_nonce.as_deref(),
                            &holder,
                            is_background,
                            || client_not_below_own_integrity(stream).unwrap_or(false),
                        )
                    })
                    .flatten();
                let Some(granted) = granted else {
                    return Err(invalid("private invitation unavailable"));
                };
                if shared.invitation_busy.swap(true, Ordering::AcqRel) {
                    return Err(invalid("private invitation unavailable"));
                }
                let clone = match stream.try_clone() {
                    Ok(stream) => stream,
                    Err(error) => {
                        shared.invitation_busy.store(false, Ordering::Release);
                        return Err(error);
                    }
                };
                *shared.invitation.lock().unwrap() = Some(WindowsInvitationRequest {
                    mode,
                    initial_allowed: granted == crate::invitation::Granted::Any,
                    nonce,
                    instance,
                    stream: clone,
                    busy: Arc::clone(&shared.invitation_busy),
                });
                return Ok(());
            }
            Ok(Message::Inspect {}) => write(
                stream,
                Message::HostState {
                    instance: shared.instance.to_string(),
                    snapshot: shared.snapshot(),
                },
            )?,
            Ok(Message::InspectCapabilities {}) => {
                let state = shared.state.lock().unwrap();
                let lease_transfer = !state.is_background && !state.is_stopping();
                drop(state);
                write(
                    stream,
                    Message::HostCapabilities {
                        instance: shared.instance.clone(),
                        native_lifetime_transfer: false,
                        permission_restart: false,
                        lease_transfer,
                    },
                )?
            }
            Ok(Message::AdoptLease {
                instance,
                command_nonce,
            }) if instance == shared.instance => {
                return take_move(shared, stream, command_nonce);
            }
            Ok(Message::Stop { instance }) if instance == shared.instance.as_str() => {
                if !client_not_below_medium_integrity(stream).unwrap_or(false) {
                    return write(
                        stream,
                        Message::Error {
                            code: "unauthorized".into(),
                        },
                    );
                }
                if shared.request_stop(StopOwner::HostClient) {
                    return shared.stop_reply(stream);
                }
                return write(
                    stream,
                    Message::CleanupPending {
                        instance: shared.instance.to_string(),
                    },
                );
            }
            Ok(Message::Stop { .. }) => {
                write(
                    stream,
                    Message::Error {
                        code: "instance_mismatch".into(),
                    },
                )?;
            }
            Ok(Message::ForgetPairing {
                peer_key,
                generation,
            }) => return take_forget(shared, stream, &peer_key, generation),
            Ok(Message::InspectPairing { instance }) if instance == shared.instance => {
                let limit = *shared.pairing_limit.lock().unwrap();
                write(stream, Message::PairingWindow { instance, limit })?
            }
            // Answered with an error, as on macOS and Linux (`local.rs`).
            Ok(Message::InspectPairing { .. }) => crate::pairing_starts::mismatch(stream)?,
            Ok(Message::ResetPairingStarts {}) => return take_starts_reset(shared, stream),
            Ok(message @ Message::GuestLinkOpen { .. }) => {
                return guest_link(shared, message, stream)
            }
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::TimedOut => return Ok(()),
            Err(error) => return Err(error),
            Ok(_) => return Err(invalid("unsupported local host command")),
        }
    }
}

/// Leaves a request to forget a pairing for the host loop, as the Unix control socket does.
/// The request keeps its own end of the pipe, which the loop answers on. One request is
/// pending at a time, and a host that is stopping takes none: either is told that nothing
/// was forgotten, after the lock is let go.
fn take_forget(
    shared: &ForegroundShared,
    stream: &mut PipeStream,
    peer_key: &str,
    generation: u64,
) -> io::Result<()> {
    if !client_not_below_medium_integrity(stream).unwrap_or(false) {
        return crate::forget::reject(stream, crate::ForgetOutcome::Failed);
    }
    let mut pending = shared.forget.lock().unwrap();
    let is_stopping = {
        let state = shared.state.lock().unwrap();
        state.stop_owner.is_some() || state.shutdown_requested
    };
    if pending.is_some() || is_stopping {
        drop(pending);
        return crate::forget::reject(stream, crate::ForgetOutcome::Failed);
    }
    *pending = Some(crate::ForgetRequest::new(
        peer_key,
        generation,
        stream.try_clone()?,
    )?);
    Ok(())
}

/// Leaves a command's request for the lease for the lease worker, which puts it to the lease
/// holder (`lease_move`). The request keeps its own end of the pipe, which the answer goes to.
/// One goes at a time, and a host that is stopping or in the background already takes none:
/// the command is told why at once. The rights of the command are read last, from the token
/// it opened the pipe with, and none are read as none. The command's process is held from
/// here until the move ends, so the process ID put to the lease holder cannot pass to another.
fn take_move(
    shared: &ForegroundShared,
    stream: &mut PipeStream,
    command_nonce: String,
) -> io::Result<()> {
    let asked = {
        let state = shared.state.lock().unwrap();
        lease_move::Asked {
            is_stopping: state.is_stopping(),
            is_background: state.is_background,
            is_busy: shared.move_busy.load(Ordering::Acquire),
        }
    };
    let has_rights = || client_not_below_own_integrity(stream).unwrap_or(false);
    let admitted = lease_move::admit(asked, has_rights).and_then(|()| {
        if shared.move_busy.swap(true, Ordering::AcqRel) {
            Err(lease_move::Refusal::Busy)
        } else {
            Ok(())
        }
    });
    if let Err(refusal) = admitted {
        let instance = shared.instance.clone();
        return write(stream, Message::LeaseMoveRefused { instance, refusal });
    }
    let busy = MoveBusy(Arc::clone(&shared.move_busy));
    let process = hold_client_process(stream)?;
    let request = MoveRequest {
        process_id: unsafe { GetProcessId(raw(&process)) },
        _process: process,
        stream: stream.try_clone()?,
        command_nonce: Zeroizing::new(command_nonce),
        asked_at: Instant::now(),
        _busy: busy,
    };
    *shared.pending_move.lock().unwrap() = Some(request);
    Ok(())
}

/// Leaves a reset of the daily pairing starts for the host loop, as a forget request is left
/// (`take_forget`), with the same one-at-a-time rule.
fn take_starts_reset(shared: &ForegroundShared, stream: &mut PipeStream) -> io::Result<()> {
    if !client_not_below_medium_integrity(stream).unwrap_or(false) {
        return crate::pairing_starts::reject(stream);
    }
    let mut pending = shared.starts_reset.lock().unwrap();
    let is_stopping = {
        let state = shared.state.lock().unwrap();
        state.stop_owner.is_some() || state.shutdown_requested
    };
    if pending.is_some() || is_stopping {
        drop(pending);
        return crate::pairing_starts::reject(stream);
    }
    *pending = Some(crate::StartsResetRequest::new(stream.try_clone()?));
    Ok(())
}

/// Inspects the Authenticode signer of the process connected to `stream`, holding its process
/// handle across verification and confirming the pipe peer remained bound to that exact live
/// process before returning the result.
fn inspect_guest_link_caller_signer(
    stream: &PipeStream,
) -> crate::windows_authenticode::SignerProbe {
    use crate::windows_authenticode::{probe_process_image, SignerProbe};
    let Ok(process) = hold_client_process(stream) else {
        return SignerProbe::Error;
    };
    let process_id = unsafe { GetProcessId(raw(&process)) };
    let probe = probe_process_image(raw(&process));
    let is_open = unsafe {
        PeekNamedPipe(
            raw(&stream.handle),
            null_mut(),
            0,
            null_mut(),
            null_mut(),
            null_mut(),
        )
    } != 0;
    let still_same_live_peer = is_open
        && process_exit(raw(&process), Instant::now()).is_ok_and(|exited| !exited)
        && peer_pid(stream).is_ok_and(|current| current == process_id);
    if !still_same_live_peer {
        return SignerProbe::Error;
    }
    probe
}

/// A guest-link request goes to the part of the host that serves them, which answers it on
/// its own end of the pipe, as the Unix control socket hands one on (`local.rs`). The client
/// passed this pipe's checks: this account, in this session, at medium integrity or above (an
/// elevated host still refuses `--input` links with `ElevatedInput`), and—when this host is
/// Authenticode-signed—a matching publisher signature (`windows_authenticode`). Nothing is
/// called under a lock.
fn guest_link(
    shared: &ForegroundShared,
    message: Message,
    stream: &mut PipeStream,
) -> io::Result<()> {
    use crate::guest::{GuestLinkRequest, GuestOpenRefusal};
    let request = GuestLinkRequest::of(message, stream.try_clone()?)?;
    if !client_not_below_medium_integrity(stream).unwrap_or(false) {
        return request.refuse(GuestOpenRefusal::Unavailable);
    }
    let is_stopping = {
        let state = shared.state.lock().unwrap();
        state.stop_owner.is_some() || state.shutdown_requested
    };
    if is_stopping {
        return request.refuse(GuestOpenRefusal::Stopping);
    }
    let Some(deliver) = shared.guest_links.lock().unwrap().clone() else {
        return request.refuse(GuestOpenRefusal::NotServed);
    };
    if let Err(refusal) =
        crate::windows_authenticode::admit(crate::windows_authenticode::own_signer(), || {
            inspect_guest_link_caller_signer(stream)
        })
    {
        return request.refuse(refusal);
    }
    deliver(request);
    Ok(())
}

/// Serves the lease on `stream`, the lease holder's, until the holder stops the host or its
/// lease ends. A command's request for the lease that waits is put to the holder in place of
/// the answer to its renewal; once the asker took the lease, its stream is the lease's.
fn lease_loop(shared: &ForegroundShared, mut stream: PipeStream) -> io::Result<()> {
    shared.holder_state(&mut stream)?;
    loop {
        if shared.shutting_down() {
            return Ok(());
        }
        match read_socket(&mut stream, IO_TIMEOUT) {
            Ok(Message::Renew { instance }) if instance == shared.instance.as_str() => {
                #[cfg(test)]
                if shared
                    .panic_on_renew
                    .swap(false, std::sync::atomic::Ordering::SeqCst)
                {
                    panic!("injected lease worker failure");
                }
                if shared.shutting_down() {
                    return Ok(());
                }
                let request = shared.pending_move.lock().unwrap().take();
                match request {
                    Some(request) => {
                        if let Some(asker) = move_lease(shared, &mut stream, request)? {
                            stream = asker;
                        }
                    }
                    None => shared.holder_state(&mut stream)?,
                }
            }
            Ok(Message::Stop { instance }) if instance == shared.instance.as_str() => {
                if shared.request_stop(StopOwner::Lease) {
                    return shared.stop_reply(&mut stream);
                }
                return write(
                    &mut stream,
                    Message::CleanupPending {
                        instance: shared.instance.to_string(),
                    },
                );
            }
            Ok(_) => return Err(invalid("foreground lease identity mismatch")),
            Err(error) => return Err(error),
        }
    }
}

/// Puts `request` to the lease holder on `holder`, in place of the answer to its renewal, and
/// gives the lease to the asker once the holder let it go and the asker took the host's job.
/// Until then the holder's lease is the host's: after any step that fails the holder is
/// answered as a renewal is, and goes on holding it. `Some` is the asker's stream, which holds
/// the lease from here on; the earlier holder is told that the host was moved. A holder that
/// answers out of turn has broken its lease, as with any other word out of turn.
fn move_lease(
    shared: &ForegroundShared,
    holder: &mut PipeStream,
    request: MoveRequest,
) -> io::Result<Option<PipeStream>> {
    let MoveRequest {
        stream: mut asker,
        command_nonce,
        process_id,
        _process,
        asked_at,
        _busy,
    } = request;
    let instance = shared.instance.clone();
    // The asker has stopped waiting, or is about to.
    if asked_at.elapsed() >= MOVE_REQUEST_LIFE {
        shared.holder_state(holder)?;
        return Ok(None);
    }
    let asked = Message::LeaseMoveAsked {
        instance: instance.clone(),
        process_id,
    };
    write(holder, asked)?;
    let (job, in_job) = match read_socket(holder, IO_TIMEOUT)? {
        Message::LeaseMoveDeclined {
            instance: actual,
            refusal,
        } if actual == instance => {
            let _ = write(&mut asker, Message::LeaseMoveRefused { instance, refusal });
            shared.holder_state(holder)?;
            return Ok(None);
        }
        Message::LeaseMoveConsented {
            instance: actual,
            command_nonce: proof,
            job,
            in_job,
        } if actual == instance && shared.is_holder(&proof) => (job, in_job),
        _ => return Err(invalid("foreground lease move answer mismatch")),
    };
    let offer = Message::LeaseOffered {
        instance: instance.clone(),
        job,
        in_job,
    };
    let taken = write(&mut asker, offer).and_then(|()| read_socket(&mut asker, MOVE_TAKE));
    let is_taken =
        matches!(taken, Ok(Message::LeaseTaken { instance: actual }) if actual == instance);
    if !(is_taken && shared.commit_move(command_nonce)) {
        shared.holder_state(holder)?;
        return Ok(None);
    }
    // The asker holds the lease now: the earlier holder only hears of it, and a holder that
    // no longer listens changes nothing.
    let _ = write(holder, Message::HostTransferred { instance });
    Ok(Some(asker))
}

pub struct WindowsHostControl {
    shared: Arc<ForegroundShared>,
    lease_worker: Option<thread::JoinHandle<()>>,
    listener_worker: Option<thread::JoinHandle<()>>,
}

impl WindowsHostControl {
    pub fn start_foreground(
        mut lease: PipeStream,
        proof: &str,
        snapshot: HostSnapshot,
    ) -> io::Result<Self> {
        if !valid_nonce(proof) {
            return Err(invalid("invalid foreground proof"));
        }
        snapshot.validate()?;
        let _ = crate::windows_authenticode::own_signer();
        let listener = PipeListener::bind_host()?;
        let instance = HostInstance::try_from(nonce()?)?;
        write(
            &mut lease,
            Message::HostHello {
                nonce: proof.to_owned(),
                instance: instance.to_string(),
            },
        )?;
        let (command_nonce, is_background) = match read_socket(&mut lease, IO_TIMEOUT)? {
            Message::Lease {
                nonce,
                instance: selected,
                command_nonce,
                background,
            } if nonce == proof && selected == instance.as_str() && valid_nonce(&command_nonce) => {
                (command_nonce, background)
            }
            _ => return Err(invalid("foreground lease rejected")),
        };
        let shared = Arc::new(ForegroundShared {
            instance,
            state: Mutex::new(ForegroundState {
                snapshot,
                stop_owner: None,
                lease_lost: false,
                shutdown_requested: false,
                finished: None,
                control_failed: false,
                command_nonce: Zeroizing::new(command_nonce),
                is_background,
            }),
            pending_move: Mutex::new(None),
            move_busy: Arc::new(AtomicBool::new(false)),
            invitation: Mutex::new(None),
            invitation_busy: Arc::new(AtomicBool::new(false)),
            forget: Mutex::new(None),
            starts_reset: Mutex::new(None),
            pairing_limit: Mutex::new(None),
            guest_links: Mutex::new(None),
            changed: Condvar::new(),
            #[cfg(test)]
            panic_on_renew: std::sync::atomic::AtomicBool::new(false),
        });
        let lease_shared = Arc::clone(&shared);
        let lease_worker = thread::spawn(move || {
            if let Err(error) = lease_loop(&lease_shared, lease) {
                if error.kind() != io::ErrorKind::TimedOut || !lease_shared.shutting_down() {
                    lease_shared.request_stop(StopOwner::LeaseLost);
                }
            }
        });
        struct ClientSlot(Arc<AtomicUsize>);
        impl Drop for ClientSlot {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::AcqRel);
            }
        }
        let listener_shared = Arc::clone(&shared);
        let listener_worker = thread::spawn(move || {
            const MAX_CLIENTS: usize = 4;
            let mut workers: Vec<thread::JoinHandle<()>> = Vec::new();
            let clients = Arc::new(AtomicUsize::new(0));
            let reap = |workers: &mut Vec<thread::JoinHandle<()>>| {
                let mut index = 0;
                while index < workers.len() {
                    if workers[index].is_finished() {
                        let _ = workers.swap_remove(index).join();
                    } else {
                        index += 1;
                    }
                }
            };
            while !listener_shared.shutting_down() {
                reap(&mut workers);
                match listener.accept(Instant::now() + Duration::from_secs(1)) {
                    Ok(mut stream) => {
                        if clients.load(Ordering::Acquire) >= MAX_CLIENTS {
                            continue;
                        }
                        clients.fetch_add(1, Ordering::AcqRel);
                        let slot = ClientSlot(Arc::clone(&clients));
                        let owned = Arc::clone(&listener_shared);
                        if let Ok(worker) = thread::Builder::new()
                            .name("rdx-host-client".into())
                            .spawn(move || {
                                let _slot = slot;
                                let _ = host_client_loop(&owned, &mut stream);
                            })
                        {
                            workers.push(worker);
                        }
                        reap(&mut workers);
                    }
                    Err(error) if error.kind() == io::ErrorKind::TimedOut => {}
                    Err(_) => {
                        listener_shared.fail();
                        break;
                    }
                }
            }
            drop(listener);
            for worker in workers {
                let _ = worker.join();
            }
        });
        Ok(Self {
            shared,
            lease_worker: Some(lease_worker),
            listener_worker: Some(listener_worker),
        })
    }

    pub fn instance(&self) -> &HostInstance {
        &self.shared.instance
    }

    pub fn take_invitation_request(&self) -> Option<WindowsInvitationRequest> {
        self.shared.invitation.lock().unwrap().take()
    }

    /// A pending `rdx devices forget` request, as `HostControl::take_forget_request_if` gives
    /// it on macOS: one that `is_due` says is not to be answered yet stays pending, and
    /// another command's request is refused meanwhile.
    pub fn take_forget_request_if(
        &self,
        is_due: impl FnOnce(&crate::ForgetRequest) -> bool,
    ) -> Option<crate::ForgetRequest> {
        let mut pending = self.shared.forget.lock().unwrap();
        pending.take_if(|request| is_due(request))
    }

    /// A pending reset of the daily pairing starts, taken as a forget request is.
    pub fn take_starts_reset_if(
        &self,
        is_due: impl FnOnce(&crate::StartsResetRequest) -> bool,
    ) -> Option<crate::StartsResetRequest> {
        let mut pending = self.shared.starts_reset.lock().unwrap();
        pending.take_if(|request| is_due(request))
    }

    /// Why the pairing code the host opened last takes no more starts, for the commands that
    /// ask before they would open the next one by themselves. The host loop says it each pass.
    pub fn set_pairing_limit(&self, limit: Option<crate::PairingLimit>) {
        *self.shared.pairing_limit.lock().unwrap() = limit;
    }

    /// Hands every guest-link request this host's pipe reads to `deliver`, which must not
    /// block: the request carries its own end of the pipe, and the part of the host that serves
    /// guest links answers it. A host that never calls this refuses each one as not served.
    pub fn serve_guest_links(
        &self,
        deliver: impl Fn(crate::guest::GuestLinkRequest) + Send + Sync + 'static,
    ) {
        *self.shared.guest_links.lock().unwrap() = Some(Arc::new(deliver));
    }

    pub fn publish(&self, snapshot: HostSnapshot) -> io::Result<()> {
        snapshot.validate()?;
        let mut state = self.shared.state.lock().unwrap();
        if state.shutdown_requested {
            return Err(invalid("host control already finished"));
        }
        if state.stop_owner.is_some() && snapshot.listener == "listening" {
            return Ok(());
        }
        state.snapshot = snapshot;
        Ok(())
    }

    pub fn wait_for_stop(&self, duration: Duration) -> bool {
        let state = self.shared.state.lock().unwrap();
        if state.stop_owner.is_some() {
            return true;
        }
        self.shared
            .changed
            .wait_timeout(state, duration)
            .unwrap()
            .0
            .stop_owner
            .is_some()
    }

    pub fn stop_cause(&self) -> Option<WindowsStopCause> {
        let state = self.shared.state.lock().unwrap();
        if state.lease_lost {
            return Some(WindowsStopCause::LeaseLost);
        }
        if state.control_failed {
            return Some(WindowsStopCause::ControlFailed);
        }
        state.stop_owner.map(|owner| match owner {
            StopOwner::LeaseLost => WindowsStopCause::LeaseLost,
            StopOwner::ControlFailed => WindowsStopCause::ControlFailed,
            StopOwner::Lease | StopOwner::HostClient | StopOwner::Internal => {
                WindowsStopCause::Local
            }
        })
    }

    pub fn finish(self, cleanup_confirmed: bool, snapshot: HostSnapshot) -> io::Result<()> {
        self.finish_with_outcome(cleanup_confirmed, snapshot)
            .map(|_| ())
    }

    pub fn finish_with_outcome(
        mut self,
        cleanup_confirmed: bool,
        snapshot: HostSnapshot,
    ) -> io::Result<bool> {
        snapshot.validate()?;
        let owner = {
            let mut state = self.shared.state.lock().unwrap();
            state.snapshot = snapshot;
            state.shutdown_requested = true;
            if state.stop_owner.is_none() {
                state.stop_owner = Some(StopOwner::Internal);
            }
            self.shared.changed.notify_all();
            state.stop_owner.unwrap()
        };
        let lease_join = if owner != StopOwner::Lease {
            self.join_lease()
        } else {
            Ok(())
        };
        let listener_join = if owner != StopOwner::HostClient {
            self.join_listener()
        } else {
            Ok(())
        };
        let joined = lease_join.and(listener_join);
        {
            let mut state = self.shared.state.lock().unwrap();
            state.finished = Some(
                cleanup_confirmed && joined.is_ok() && !state.control_failed && !state.lease_lost,
            );
            self.shared.changed.notify_all();
        }
        let final_join = match owner {
            StopOwner::Lease => self.join_lease(),
            StopOwner::HostClient => self.join_listener(),
            _ => Ok(()),
        };
        let joined = joined.and(final_join);
        let confirmed = {
            let mut state = self.shared.state.lock().unwrap();
            let confirmed = state.finished == Some(true)
                && joined.is_ok()
                && !state.control_failed
                && !state.lease_lost;
            state.finished = Some(confirmed);
            confirmed
        };
        joined.map(|()| confirmed)
    }

    fn join_lease(&mut self) -> io::Result<()> {
        if self
            .lease_worker
            .take()
            .is_some_and(|worker| worker.join().is_err())
        {
            Err(invalid("local host lease worker panicked"))
        } else {
            Ok(())
        }
    }

    fn join_listener(&mut self) -> io::Result<()> {
        if self
            .listener_worker
            .take()
            .is_some_and(|worker| worker.join().is_err())
        {
            Err(invalid("local host command worker panicked"))
        } else {
            Ok(())
        }
    }
}

impl Drop for WindowsHostControl {
    fn drop(&mut self) {
        {
            let mut state = self.shared.state.lock().unwrap();
            if state.finished.is_none() {
                state.finished = Some(false);
            }
            state.shutdown_requested = true;
            if state.stop_owner.is_none() {
                state.stop_owner = Some(StopOwner::Internal);
            }
            self.shared.changed.notify_all();
        }
        let _ = self.join_lease();
        let _ = self.join_listener();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};

    static HOST_TEST_LOCK: Mutex<()> = Mutex::new(());

    /// The probe the CLI asks before it launches the WebRTC viewer in the RDX app's place: a
    /// pipe counts as served for as long as its server keeps an instance of it, also while a
    /// client holds that instance, as an owner's is while it serves a terminal.
    #[test]
    fn a_pipe_is_served_while_its_server_keeps_an_instance_busy_or_not() {
        let name = format!(r"\\.\pipe\rdx-test-served-{}", crate::nonce().unwrap());
        assert!(!pipe_served(&name).unwrap());
        let listener = PipeListener::bind(name.clone()).unwrap();
        assert!(pipe_served(&name).unwrap());
        let client = connect(&name, Instant::now() + IO_TIMEOUT).unwrap();
        assert!(pipe_served(&name).unwrap());
        drop(client);
        assert!(pipe_served(&name).unwrap());
        drop(listener);
        assert!(!pipe_served(&name).unwrap());
    }

    #[test]
    fn installed_lan_root_uses_account_folder_and_build_channel() {
        let root = installed_lan_root().unwrap();
        assert!(root.is_absolute());
        assert_eq!(root.file_name(), Some(std::ffi::OsStr::new("LAN")));
        assert_eq!(
            root.parent().and_then(|parent| parent.file_name()),
            Some(std::ffi::OsStr::new(CHANNEL))
        );
    }

    /// The state of a host whose lease the holder with the nonce `"b" * 64` holds, as a
    /// terminal's, with no workers.
    fn foreground_shared() -> ForegroundShared {
        ForegroundShared {
            instance: "a".repeat(64).parse().unwrap(),
            state: Mutex::new(ForegroundState {
                snapshot: HostSnapshot::default(),
                stop_owner: None,
                lease_lost: false,
                shutdown_requested: false,
                finished: None,
                control_failed: false,
                command_nonce: Zeroizing::new("b".repeat(64)),
                is_background: false,
            }),
            pending_move: Mutex::new(None),
            move_busy: Arc::new(AtomicBool::new(false)),
            invitation: Mutex::new(None),
            invitation_busy: Arc::new(AtomicBool::new(false)),
            forget: Mutex::new(None),
            starts_reset: Mutex::new(None),
            pairing_limit: Mutex::new(None),
            guest_links: Mutex::new(None),
            changed: Condvar::new(),
            panic_on_renew: std::sync::atomic::AtomicBool::new(false),
        }
    }

    #[test]
    fn stopping_snapshot_cannot_be_replaced_by_listening() {
        let control = WindowsHostControl {
            shared: Arc::new(foreground_shared()),
            lease_worker: None,
            listener_worker: None,
        };
        control.shared.request_stop(StopOwner::HostClient);
        control
            .publish(HostSnapshot {
                listener: "listening".into(),
                ..HostSnapshot::default()
            })
            .unwrap();
        assert_eq!(control.shared.snapshot().listener, "stopping");
    }

    /// A host that is stopping does not take the lease of a command that took its job: the
    /// earlier holder's nonce still proves the lease, the asker's proves nothing, and the host
    /// is not made a background one. A host that runs on does take it.
    #[test]
    fn a_stopping_host_keeps_its_lease_holder_when_a_move_is_taken() {
        let (earlier, asker) = ("b".repeat(64), "c".repeat(64));
        let background = |shared: &ForegroundShared| shared.state.lock().unwrap().is_background;
        let stopping = foreground_shared();
        stopping.request_stop(StopOwner::HostClient);
        assert!(!stopping.commit_move(Zeroizing::new(asker.clone())));
        assert!(stopping.is_holder(&earlier) && !stopping.is_holder(&asker));
        assert!(!background(&stopping));
        let running = foreground_shared();
        assert!(running.commit_move(Zeroizing::new(asker.clone())));
        assert!(running.is_holder(&asker) && !running.is_holder(&earlier));
        assert!(background(&running));
    }

    /// A guest link asked over the host's pipe goes to the part of the host that serves them:
    /// a host that serves none says so, and a stopping host takes none. A served link's words
    /// reach the asker, the asker's turn-off reaches the host's watch, and the host's end of the
    /// link ends the asker's connection after its last word, and a watch still reading, as a
    /// Unix socket's shutdown does; an asker that does not read its last word does not hold it.
    #[test]
    fn a_guest_link_over_the_pipe_reaches_only_a_serving_host_and_its_end_reaches_both_sides() {
        use crate::guest::{
            GuestLeave, GuestLine, GuestLinkClient, GuestLinkClose, GuestOpen, GuestOpenRefusal,
            GuestReport,
        };
        let shared = foreground_shared();
        let plan = [0, 0xff];
        let open = GuestOpen {
            splice: "wss://splice.example.test",
            page: "https://guest.example.test",
            plan: &plan,
            seconds: 60,
            input: false,
            audio: true,
            mic: false,
            billing: None,
        };
        let ask = || {
            let name = format!(r"\\.\pipe\rdx-test-guest-{}", crate::nonce().unwrap());
            let listener = PipeListener::bind(name.clone()).unwrap();
            let asker = connect(&name, Instant::now() + IO_TIMEOUT).unwrap();
            let mut served = listener.accept(Instant::now() + IO_TIMEOUT).unwrap();
            let client = GuestLinkClient::open(asker, &open).unwrap();
            host_client_loop(&shared, &mut served).unwrap();
            client
        };
        let next = |client: &mut GuestLinkClient| client.next(IO_TIMEOUT).unwrap().expect("a word");
        let refusal = |client: &mut GuestLinkClient| match next(client) {
            GuestLine::Refused(refusal) => refusal,
            _ => panic!("a refusal"),
        };
        assert_eq!(refusal(&mut ask()), GuestOpenRefusal::NotServed);

        let (sent, received) = std::sync::mpsc::channel();
        *shared.guest_links.lock().unwrap() = Some(Arc::new(move |request| {
            let _ = sent.send(request);
        }));
        let mut turned_off = ask();
        let request = received.recv_timeout(IO_TIMEOUT).unwrap();
        assert_eq!(
            (request.plan.as_slice(), request.seconds, request.audio),
            (&plan[..], 60, true)
        );
        let (mut reports, leave) = request.accept().unwrap();
        let watch = thread::spawn(move || leave.wait());
        reports.report("ABCD", GuestReport::Waiting).unwrap();
        assert!(matches!(
            next(&mut turned_off),
            GuestLine::Report {
                report: GuestReport::Waiting,
                ..
            }
        ));
        turned_off.turn_off().unwrap();
        assert_eq!(watch.join().unwrap(), GuestLeave::TurnedOff);
        let close = GuestLinkClose::TurnedOff;
        reports
            .report("ABCD", GuestReport::Closed { close })
            .unwrap();
        // The end waits for the asker to read the last word, so it is let go elsewhere.
        let ended = thread::spawn(move || drop(reports));
        assert!(matches!(
            next(&mut turned_off),
            GuestLine::Report {
                report: GuestReport::Closed { .. },
                ..
            }
        ));
        assert_eq!(
            turned_off.next(IO_TIMEOUT).err().map(|error| error.kind()),
            Some(io::ErrorKind::UnexpectedEof)
        );
        ended.join().unwrap();

        let mut left = ask();
        let (reports, leave) = received.recv_timeout(IO_TIMEOUT).unwrap().accept().unwrap();
        let watch = thread::spawn(move || leave.wait());
        drop(reports);
        assert_eq!(watch.join().unwrap(), GuestLeave::Gone);
        assert_eq!(
            left.next(IO_TIMEOUT).err().map(|error| error.kind()),
            Some(io::ErrorKind::UnexpectedEof)
        );

        // An asker that never reads its last word holds the host's end no longer than a write.
        let mut unread = ask();
        let (mut reports, _leave) = received.recv_timeout(IO_TIMEOUT).unwrap().accept().unwrap();
        reports.report("ABCD", GuestReport::Waiting).unwrap();
        let (ended, end) = std::sync::mpsc::channel();
        thread::spawn(move || {
            drop(reports);
            let _ = ended.send(());
        });
        end.recv_timeout(IO_TIMEOUT * 2)
            .expect("the end is not held");
        assert!(unread.next(IO_TIMEOUT).is_err());

        shared.request_stop(StopOwner::HostClient);
        assert_eq!(refusal(&mut ask()), GuestOpenRefusal::Stopping);
        assert!(received.try_recv().is_err());
    }

    #[test]
    #[ignore = "requires RDX_OTHER_SESSION_PID from an observed other Windows session"]
    fn other_session_process_is_rejected() {
        let pid: u32 = std::env::var("RDX_OTHER_SESSION_PID")
            .expect("set the PID of an existing process in another Windows session")
            .parse()
            .unwrap();
        assert_ne!(
            process_session(pid).unwrap(),
            process_session(unsafe { GetCurrentProcessId() }).unwrap()
        );
        assert_eq!(
            same_session(pid).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
    }

    #[test]
    fn pipe_child() {
        let Ok(mode) = std::env::var("RDX_PIPE_CHILD_MODE") else {
            return;
        };
        let path = std::env::var("RDX_PIPE_CHILD_PATH").unwrap();
        let proof = std::env::var("RDX_PIPE_CHILD_PROOF").unwrap();
        match mode.as_str() {
            "duplicate_viewer_owner" => assert!(PipeListener::bind_viewer_owner().is_err()),
            "viewer_owner_hello" => {
                use crate::client_owner::{wire, OwnerInstance};
                let mut stream = connect_viewer_owner(Instant::now() + IO_TIMEOUT).unwrap();
                assert!(matches!(
                    wire::read_terminal_event(&mut stream).unwrap(),
                    wire::TerminalEvent::Hello { owner }
                        if owner == OwnerInstance::from_bytes([7; 32])
                ));
            }
            "viewer_codec_hello" | "viewer_codec_wrong_nonce" | "viewer_codec_expect_close" => {
                use crate::{client_owner::OwnerInstance, viewer};
                let mut stream = connect(&path, Instant::now() + IO_TIMEOUT).unwrap();
                let hello_nonce = if mode == "viewer_codec_wrong_nonce" {
                    if proof == "f".repeat(64) {
                        "e".repeat(64)
                    } else {
                        "f".repeat(64)
                    }
                } else {
                    proof.clone()
                };
                viewer::write(
                    &mut stream,
                    viewer::Message::ViewerHello {
                        nonce: hello_nonce,
                        owner: OwnerInstance::from_bytes([7; 32]),
                    },
                )
                .unwrap();
                if mode == "viewer_codec_expect_close" {
                    signal_pipe_ready();
                }
                if mode == "viewer_codec_hello" {
                    assert_eq!(
                        viewer::read(&mut stream).unwrap(),
                        viewer::Message::ViewerAttached { nonce: proof }
                    );
                } else {
                    assert_eq!(
                        viewer::read(&mut stream).unwrap_err().kind(),
                        io::ErrorKind::UnexpectedEof
                    );
                }
            }
            "rejected_unread" => {
                let mut stream =
                    connect_bootstrap(&path, &proof, Instant::now() + IO_TIMEOUT).unwrap();
                signal_pipe_ready();
                assert_eq!(
                    read_socket(&mut stream, IO_TIMEOUT).unwrap_err().kind(),
                    io::ErrorKind::UnexpectedEof
                );
            }
            "correct" | "wrong" => {
                let proof = if mode == "correct" {
                    proof
                } else {
                    "f".repeat(64)
                };
                let mut stream =
                    connect_bootstrap(&path, &proof, Instant::now() + IO_TIMEOUT).unwrap();
                assert_eq!(
                    read_socket(&mut stream, IO_TIMEOUT).unwrap_err().kind(),
                    io::ErrorKind::UnexpectedEof
                );
            }
            "partial_header" | "partial_body" => {
                let mut stream = connect(&path, Instant::now() + IO_TIMEOUT).unwrap();
                let bytes: &[u8] = if mode == "partial_header" {
                    &[0, 0]
                } else {
                    &[0, 0, 0, 8, b'{']
                };
                stream.write_all(bytes).unwrap();
                signal_pipe_ready();
                assert_eq!(
                    read_socket(&mut stream, IO_TIMEOUT).unwrap_err().kind(),
                    io::ErrorKind::UnexpectedEof
                );
            }
            "close_then_correct" => {
                drop(connect(&path, Instant::now() + IO_TIMEOUT).unwrap());
                signal_pipe_ready();
                let mut stream =
                    connect_bootstrap(&path, &proof, Instant::now() + IO_TIMEOUT).unwrap();
                assert_eq!(
                    read_socket(&mut stream, IO_TIMEOUT).unwrap_err().kind(),
                    io::ErrorKind::UnexpectedEof
                );
            }
            "connect_until_close" => {
                let mut stream = open_unchecked(&path);
                assert_eq!(
                    read_socket(&mut stream, IO_TIMEOUT).unwrap_err().kind(),
                    io::ErrorKind::UnexpectedEof
                );
            }
            "anonymous" => {
                use windows_sys::Win32::{
                    Foundation::ERROR_ACCESS_DENIED, Security::ImpersonateAnonymousToken,
                };
                assert_ne!(unsafe { ImpersonateAnonymousToken(GetCurrentThread()) }, 0);
                let handle = unsafe {
                    CreateFileW(
                        wide(&path).as_ptr(),
                        GENERIC_READ | GENERIC_WRITE,
                        0,
                        null(),
                        OPEN_EXISTING,
                        FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OVERLAPPED,
                        null_mut(),
                    )
                };
                let error = unsafe { GetLastError() };
                assert_ne!(unsafe { RevertToSelf() }, 0);
                assert_eq!(handle, INVALID_HANDLE_VALUE);
                assert_eq!(error, ERROR_ACCESS_DENIED);
            }
            "duplicate_host" => assert!(PipeListener::bind_host().is_err()),
            "host_released" => {
                PipeListener::bind_host().unwrap();
            }
            "idle" => {
                io::stdin().read_line(&mut String::new()).unwrap();
            }
            "foreground_host"
            | "foreground_lease_lost"
            | "foreground_late_lease_lost"
            | "foreground_uncertain"
            | "foreground_nonzero"
            | "foreground_worker_panic" => {
                let lease = connect_bootstrap(&path, &proof, Instant::now() + IO_TIMEOUT).unwrap();
                let control =
                    WindowsHostControl::start_foreground(lease, &proof, HostSnapshot::default())
                        .unwrap();
                if mode == "foreground_worker_panic" {
                    control
                        .shared
                        .panic_on_renew
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                    println!("RDX_CONTROL_READY");
                    io::stdout().flush().unwrap();
                }
                assert!(control.wait_for_stop(Duration::from_secs(15)));
                assert_eq!(
                    control.stop_cause(),
                    Some(if mode == "foreground_lease_lost" {
                        WindowsStopCause::LeaseLost
                    } else {
                        WindowsStopCause::Local
                    })
                );
                if mode == "foreground_late_lease_lost" {
                    control.shared.request_stop(StopOwner::LeaseLost);
                    assert_eq!(control.stop_cause(), Some(WindowsStopCause::LeaseLost));
                }
                let result = control.finish_with_outcome(
                    mode != "foreground_uncertain",
                    HostSnapshot {
                        listener: "stopped".into(),
                        ..HostSnapshot::default()
                    },
                );
                if mode == "foreground_worker_panic" {
                    assert!(result.is_err());
                } else {
                    assert_eq!(
                        result.unwrap(),
                        !matches!(
                            mode.as_str(),
                            "foreground_uncertain"
                                | "foreground_lease_lost"
                                | "foreground_late_lease_lost"
                        )
                    );
                }
                if mode == "foreground_nonzero" {
                    std::process::exit(17);
                }
            }
            "foreground_invitation" | "foreground_invitation_lost_ack" => {
                let lease = connect_bootstrap(&path, &proof, Instant::now() + IO_TIMEOUT).unwrap();
                let control =
                    WindowsHostControl::start_foreground(lease, &proof, HostSnapshot::default())
                        .unwrap();
                let address = std::net::SocketAddr::new(
                    std::net::IpAddr::V4(std::net::Ipv4Addr::new(10, 0, 0, 2)),
                    crate::PUBLIC_PORT,
                );
                control
                    .publish(HostSnapshot {
                        listener: "listening".into(),
                        address: Some(address.to_string()),
                        endpoints: vec![crate::HostEndpoint {
                            transport: crate::HostTransport::Lan,
                            address,
                        }],
                        ..HostSnapshot::default()
                    })
                    .unwrap();
                let deadline = Instant::now() + Duration::from_secs(15);
                let mut handled = 0;
                while !control.wait_for_stop(Duration::from_millis(20)) {
                    if let Some(request) = control.take_invitation_request() {
                        let mut host_key = vec![
                            0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
                        ];
                        host_key.extend([7; 32]);
                        let invitation = crate::invitation::Invitation {
                            instance: request.instance.clone(),
                            nonce: request.nonce.clone(),
                            pairing_instance: [3; 16],
                            address,
                            host_key,
                            code: *b"ABCD2345",
                            expires_after_seconds: 120,
                        };
                        let result = request.deliver(invitation);
                        assert_eq!(
                            result.is_ok(),
                            mode == "foreground_invitation" || handled > 0
                        );
                        handled += 1;
                    }
                    assert!(Instant::now() < deadline, "invitation test deadline");
                }
                assert_eq!(
                    handled,
                    if mode == "foreground_invitation" {
                        1
                    } else {
                        2
                    }
                );
                assert!(control
                    .finish_with_outcome(
                        true,
                        HostSnapshot {
                            listener: "stopped".into(),
                            ..HostSnapshot::default()
                        }
                    )
                    .unwrap());
            }
            // A host that delivers every code it is asked for, and says by how long it lasts
            // whether its request let the command have the first code. The movable one is
            // asked for one code, after its lease moved.
            "background_invitation" | "movable_invitation" => {
                let lease = connect_bootstrap(&path, &proof, Instant::now() + IO_TIMEOUT).unwrap();
                let control =
                    WindowsHostControl::start_foreground(lease, &proof, HostSnapshot::default())
                        .unwrap();
                let address = std::net::SocketAddr::new(
                    std::net::IpAddr::V4(std::net::Ipv4Addr::new(10, 0, 0, 2)),
                    crate::PUBLIC_PORT,
                );
                control
                    .publish(HostSnapshot {
                        listener: "listening".into(),
                        address: Some(address.to_string()),
                        endpoints: vec![crate::HostEndpoint {
                            transport: crate::HostTransport::Lan,
                            address,
                        }],
                        ..HostSnapshot::default()
                    })
                    .unwrap();
                let deadline = Instant::now() + Duration::from_secs(15);
                let mut handled = 0;
                while !control.wait_for_stop(Duration::from_millis(20)) {
                    if let Some(request) = control.take_invitation_request() {
                        let mut host_key = vec![
                            0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
                        ];
                        host_key.extend([7; 32]);
                        let expires_after_seconds = if request.initial_allowed {
                            ANY_CODE_EXPIRES
                        } else {
                            RENEWAL_EXPIRES
                        };
                        let invitation = crate::invitation::Invitation {
                            instance: request.instance.clone(),
                            nonce: request.nonce.clone(),
                            pairing_instance: [3; 16],
                            address,
                            host_key,
                            code: *b"ABCD2345",
                            expires_after_seconds,
                        };
                        request.deliver(invitation).unwrap();
                        handled += 1;
                    }
                    assert!(Instant::now() < deadline, "invitation test deadline");
                }
                assert_eq!(handled, if mode == "movable_invitation" { 1 } else { 2 });
                assert!(control
                    .finish_with_outcome(
                        true,
                        HostSnapshot {
                            listener: "stopped".into(),
                            ..HostSnapshot::default()
                        }
                    )
                    .unwrap());
            }
            "foreground_forget" => {
                let lease = connect_bootstrap(&path, &proof, Instant::now() + IO_TIMEOUT).unwrap();
                let control =
                    WindowsHostControl::start_foreground(lease, &proof, HostSnapshot::default())
                        .unwrap();
                let deadline = Instant::now() + Duration::from_secs(15);
                while control.shared.forget.lock().unwrap().is_none() {
                    assert!(Instant::now() < deadline, "forget test deadline");
                    thread::sleep(Duration::from_millis(20));
                }
                // A request the host loop does not answer yet stays pending.
                assert!(control.take_forget_request_if(|_| false).is_none());
                println!("RDX_FORGET_PENDING");
                io::stdout().flush().unwrap();
                // The parent says when the second command has been refused.
                io::stdin().read_line(&mut String::new()).unwrap();
                let request = control.take_forget_request_if(|_| true).unwrap();
                assert_eq!(request.peer_key(), [0xab; 44]);
                assert_eq!(request.generation(), 5);
                request.respond(crate::ForgetOutcome::Forgotten(6)).unwrap();
                assert!(control.wait_for_stop(Duration::from_secs(15)));
                assert!(control
                    .finish_with_outcome(
                        true,
                        HostSnapshot {
                            listener: "stopped".into(),
                            ..HostSnapshot::default()
                        }
                    )
                    .unwrap());
            }
            "foreground_starts" => {
                let lease = connect_bootstrap(&path, &proof, Instant::now() + IO_TIMEOUT).unwrap();
                let control =
                    WindowsHostControl::start_foreground(lease, &proof, HostSnapshot::default())
                        .unwrap();
                control.set_pairing_limit(Some(crate::PairingLimit::Daily));
                println!("RDX_LIMIT_SET");
                io::stdout().flush().unwrap();
                let deadline = Instant::now() + Duration::from_secs(15);
                while control.shared.starts_reset.lock().unwrap().is_none() {
                    assert!(Instant::now() < deadline, "reset test deadline");
                    thread::sleep(Duration::from_millis(20));
                }
                assert!(control.take_starts_reset_if(|_| false).is_none());
                println!("RDX_RESET_PENDING");
                io::stdout().flush().unwrap();
                // The parent says when the second command has been refused.
                io::stdin().read_line(&mut String::new()).unwrap();
                let request = control.take_starts_reset_if(|_| true).unwrap();
                request.respond(crate::ResetOutcome::Reset).unwrap();
                assert!(control.wait_for_stop(Duration::from_secs(15)));
                assert!(control
                    .finish_with_outcome(
                        true,
                        HostSnapshot {
                            listener: "stopped".into(),
                            ..HostSnapshot::default()
                        }
                    )
                    .unwrap());
            }
            "foreground_forget_stopping" => {
                let lease = connect_bootstrap(&path, &proof, Instant::now() + IO_TIMEOUT).unwrap();
                let control =
                    WindowsHostControl::start_foreground(lease, &proof, HostSnapshot::default())
                        .unwrap();
                control.shared.request_stop(StopOwner::Internal);
                println!("RDX_HOST_STOPPING");
                io::stdout().flush().unwrap();
                // The parent says when its command has been answered.
                io::stdin().read_line(&mut String::new()).unwrap();
                assert!(control.take_forget_request_if(|_| true).is_none());
                control
                    .finish(
                        true,
                        HostSnapshot {
                            listener: "stopped".into(),
                            ..HostSnapshot::default()
                        },
                    )
                    .unwrap();
            }
            "connected_then_lowered" => {
                let mut stream = connect(&path, Instant::now() + IO_TIMEOUT).unwrap();
                stream.write_all(b"x").unwrap();
                lower_own_integrity();
                println!("RDX_CLIENT_LOWERED");
                io::stdout().flush().unwrap();
                io::stdin().read_line(&mut String::new()).unwrap();
            }
            "medium_integrity_client" => {
                lower_own_integrity_to("S-1-16-8192");
                let mut stream = connect(&path, Instant::now() + IO_TIMEOUT).unwrap();
                stream.write_all(b"x").unwrap();
                io::stdin().read_line(&mut String::new()).unwrap();
            }
            "low_integrity_client" => {
                lower_own_integrity();
                let handle = unsafe {
                    CreateFileW(
                        wide(&path).as_ptr(),
                        GENERIC_READ | GENERIC_WRITE,
                        0,
                        null(),
                        OPEN_EXISTING,
                        FILE_ATTRIBUTE_NORMAL
                            | FILE_FLAG_OVERLAPPED
                            | SECURITY_SQOS_PRESENT
                            | SECURITY_IDENTIFICATION,
                        null_mut(),
                    )
                };
                let mut stream = PipeStream {
                    handle: owned(handle).unwrap(),
                    server: false,
                    read_deadline: None,
                    write_deadline: None,
                };
                stream.write_all(b"x").unwrap();
                io::stdin().read_line(&mut String::new()).unwrap();
            }
            "low_integrity_host"
            | "low_integrity_viewer_owner"
            | "low_integrity_app_instance"
            | "low_integrity_interface_instance" => {
                lower_own_integrity();
                let _server = match mode.as_str() {
                    "low_integrity_host" => PipeListener::bind_host(),
                    "low_integrity_viewer_owner" => PipeListener::bind_viewer_owner(),
                    "low_integrity_interface_instance" => PipeListener::bind_interface_instance(),
                    _ => PipeListener::bind_app_instance(),
                }
                .unwrap();
                println!("RDX_LOW_SERVER_READY");
                io::stdout().flush().unwrap();
                io::stdin().read_line(&mut String::new()).unwrap();
            }
            _ => panic!("invalid pipe test mode"),
        }
    }

    /// Lowers this process to low integrity, as a sandboxed process of the same account runs.
    fn lower_own_integrity() {
        lower_own_integrity_to("S-1-16-4096");
    }

    fn lower_own_integrity_to(sid_string: &str) {
        use windows_sys::Win32::{
            Security::{
                Authorization::ConvertStringSidToSidW, SetTokenInformation, SID_AND_ATTRIBUTES,
                TOKEN_ADJUST_DEFAULT,
            },
            System::SystemServices::SE_GROUP_INTEGRITY,
        };
        let mut sid = null_mut();
        assert_ne!(
            unsafe { ConvertStringSidToSidW(wide(sid_string).as_ptr(), &mut sid) },
            0
        );
        let _sid = LocalMemory(sid);
        let mut token = null_mut();
        assert_ne!(
            unsafe {
                OpenProcessToken(
                    GetCurrentProcess(),
                    TOKEN_ADJUST_DEFAULT | TOKEN_QUERY,
                    &mut token,
                )
            },
            0
        );
        let token = owned(token).unwrap();
        let label = TOKEN_MANDATORY_LABEL {
            Label: SID_AND_ATTRIBUTES {
                Sid: sid,
                Attributes: SE_GROUP_INTEGRITY as u32,
            },
        };
        let size = size_of::<TOKEN_MANDATORY_LABEL>() as u32 + unsafe { GetLengthSid(sid) };
        assert_ne!(
            unsafe {
                SetTokenInformation(
                    raw(&token),
                    TokenIntegrityLevel,
                    (&label as *const TOKEN_MANDATORY_LABEL).cast(),
                    size,
                )
            },
            0
        );
    }

    fn signal_pipe_ready() {
        println!("RDX_PIPE_READY");
        io::stdout().flush().unwrap();
    }

    /// The client end of the pipe at `path`, without the check of the server's identity that
    /// `connect` makes once it is open. That check needs the server's end still connected,
    /// and a listener that turns a client away disconnects it the moment its connect
    /// completes: a client that is slow to make the check met the close there, and not at
    /// the read where it expects it.
    fn open_unchecked(path: &str) -> PipeStream {
        let handle = unsafe {
            CreateFileW(
                wide(path).as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                null(),
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OVERLAPPED,
                null_mut(),
            )
        };
        PipeStream {
            handle: owned(handle).unwrap(),
            server: false,
            read_deadline: None,
            write_deadline: None,
        }
    }

    fn child(bootstrap: &Bootstrap, mode: &str) -> std::process::Child {
        child_with_input(bootstrap, mode, Stdio::null())
    }

    fn child_with_input(bootstrap: &Bootstrap, mode: &str, stdin: Stdio) -> std::process::Child {
        Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg("windows::tests::pipe_child")
            .arg("--nocapture")
            .env("RDX_PIPE_CHILD_MODE", mode)
            .env("RDX_PIPE_CHILD_PATH", &bootstrap.path)
            .env("RDX_PIPE_CHILD_PROOF", &bootstrap.nonce)
            .env(
                test_support::HOST_PIPE_VARIABLE,
                test_support::isolate_host_pipe().unwrap(),
            )
            .stdin(stdin)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    }

    fn ready_child(bootstrap: &Bootstrap, mode: &str) -> std::process::Child {
        use std::io::BufRead;
        let mut process = child(bootstrap, mode);
        {
            let mut output = io::BufReader::new(process.stdout.as_mut().unwrap());
            loop {
                let mut line = String::new();
                assert_ne!(output.read_line(&mut line).unwrap(), 0);
                if line.contains("RDX_PIPE_READY") {
                    break;
                }
            }
        }
        process
    }

    #[test]
    fn child_proof_and_close() {
        let bootstrap = Bootstrap::new().unwrap();
        let mut wrong = child(&bootstrap, "wrong");
        assert_eq!(
            bootstrap
                .accept(Instant::now() + IO_TIMEOUT)
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        assert!(wrong.wait().unwrap().success());
        let mut correct = child(&bootstrap, "correct");
        let stream = bootstrap.accept(Instant::now() + IO_TIMEOUT).unwrap();
        drop(stream);
        assert!(correct.wait().unwrap().success());
        let mut anonymous = child(&bootstrap, "anonymous");
        assert!(anonymous.wait().unwrap().success());
    }

    #[test]
    fn partial_child_frames_reach_deadline() {
        for mode in ["partial_header", "partial_body"] {
            let bootstrap = Bootstrap::new().unwrap();
            let mut stalled = ready_child(&bootstrap, mode);
            let started = Instant::now();
            let error = bootstrap
                .accept(Instant::now() + Duration::from_secs(2))
                .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::TimedOut);
            assert!(started.elapsed() < Duration::from_secs(3));
            assert!(stalled.wait().unwrap().success());
            let mut correct = child(&bootstrap, "correct");
            drop(bootstrap.accept(Instant::now() + IO_TIMEOUT).unwrap());
            assert!(correct.wait().unwrap().success());
        }
    }

    #[test]
    fn closed_client_before_accept_does_not_stall_listener() {
        let bootstrap = Bootstrap::new().unwrap();
        let mut child = ready_child(&bootstrap, "close_then_correct");
        drop(bootstrap.accept(Instant::now() + IO_TIMEOUT).unwrap());
        assert!(child.wait().unwrap().success());
    }

    #[test]
    fn failed_pending_connect_completion_rearms_owned_instance() {
        use std::sync::atomic::Ordering;
        let bootstrap = Bootstrap::new().unwrap();
        let (sender, pending) = std::sync::mpsc::channel();
        *bootstrap.listener.pending_connect.lock().unwrap() = Some(sender);
        bootstrap
            .listener
            .simulate_pending_no_data
            .store(true, Ordering::SeqCst);
        std::thread::scope(|scope| {
            let accept = scope.spawn(|| bootstrap.accept(Instant::now() + Duration::from_secs(10)));
            pending.recv_timeout(IO_TIMEOUT).unwrap();
            let mut stale = child(&bootstrap, "connect_until_close");
            assert!(stale.wait().unwrap().success());
            let mut correct = child(&bootstrap, "correct");
            drop(accept.join().unwrap().unwrap());
            assert!(correct.wait().unwrap().success());
        });
        assert!(!bootstrap
            .listener
            .simulate_pending_no_data
            .load(Ordering::SeqCst));
    }

    #[test]
    fn replacement_failure_keeps_listener_reusable_with_active_client() {
        use std::sync::atomic::Ordering;
        let bootstrap = Bootstrap::new().unwrap();
        let mut first = child(&bootstrap, "correct");
        let first_stream = bootstrap.accept(Instant::now() + IO_TIMEOUT).unwrap();
        bootstrap
            .listener
            .fail_replacement
            .store(true, Ordering::SeqCst);
        let mut failed = child(&bootstrap, "connect_until_close");
        assert_eq!(
            bootstrap
                .accept(Instant::now() + IO_TIMEOUT)
                .unwrap_err()
                .kind(),
            io::ErrorKind::Other
        );
        assert!(failed.wait().unwrap().success());
        let mut next = child(&bootstrap, "correct");
        drop(bootstrap.accept(Instant::now() + IO_TIMEOUT).unwrap());
        assert!(next.wait().unwrap().success());
        drop(first_stream);
        assert!(first.wait().unwrap().success());
    }

    #[test]
    fn duplicate_host_is_excluded_until_close() {
        let _guard = HOST_TEST_LOCK.lock().unwrap();
        let bootstrap = Bootstrap::new().unwrap();
        let host = PipeListener::bind_host().unwrap();
        let mut duplicate = child(&bootstrap, "duplicate_host");
        assert!(duplicate.wait().unwrap().success());
        drop(host);
        let mut released = child(&bootstrap, "host_released");
        assert!(released.wait().unwrap().success());
    }

    #[test]
    fn viewer_owner_is_exclusive_and_released_on_drop() {
        let _guard = HOST_TEST_LOCK.lock().unwrap();
        let bootstrap = Bootstrap::new().unwrap();
        let owner = PipeListener::bind_viewer_owner().unwrap();
        let mut duplicate = child(&bootstrap, "duplicate_viewer_owner");
        assert!(duplicate.wait().unwrap().success());
        drop(owner);
        let next = PipeListener::bind_viewer_owner().unwrap();
        drop(next);
    }

    #[test]
    fn viewer_owner_accepts_exact_same_owner_hello() {
        use crate::client_owner::{wire, OwnerInstance};

        let _guard = HOST_TEST_LOCK.lock().unwrap();
        let bootstrap = Bootstrap::new().unwrap();
        let owner = PipeListener::bind_viewer_owner().unwrap();
        let mut client = child(&bootstrap, "viewer_owner_hello");
        let mut stream = owner.accept(Instant::now() + IO_TIMEOUT).unwrap();
        wire::write_terminal_event(
            &mut stream,
            &wire::TerminalEvent::Hello {
                owner: OwnerInstance::from_bytes([7; 32]),
            },
        )
        .unwrap();
        assert!(client.wait().unwrap().success());
        drop(stream);
        drop(owner);
        assert!(PipeListener::bind_viewer_owner().is_ok());
    }

    #[test]
    fn terminal_client_checks_owner_and_exchanges_framed_commands() {
        use crate::client_owner::{wire, OwnerInstance, WindowsTerminalClient};

        let _guard = HOST_TEST_LOCK.lock().unwrap();
        let owner = OwnerInstance::from_bytes([7; 32]);
        let listener = PipeListener::bind_viewer_owner().unwrap();
        let server = thread::spawn(move || {
            let mut stream = listener.accept(Instant::now() + IO_TIMEOUT).unwrap();
            wire::write_terminal_event(&mut stream, &wire::TerminalEvent::Hello { owner }).unwrap();
            assert!(matches!(
                wire::read_terminal_command(&mut stream).unwrap(),
                wire::TerminalCommand::List { after: None }
            ));
            wire::write_terminal_event(
                &mut stream,
                &wire::TerminalEvent::Devices {
                    devices: Vec::new(),
                    next: None,
                    partial: false,
                },
            )
            .unwrap();
        });
        let deadline = Instant::now() + IO_TIMEOUT;
        let mut client = WindowsTerminalClient::connect(owner, deadline, &mut || Ok(())).unwrap();
        assert_eq!(client.owner(), owner);
        client
            .send(&wire::TerminalCommand::List { after: None }, &mut || Ok(()))
            .unwrap();
        assert!(matches!(
            client.wait(deadline, &mut || Ok(())).unwrap(),
            wire::TerminalEvent::Devices {
                devices,
                next: None,
                partial: false
            } if devices.is_empty()
        ));
        drop(client);
        server.join().unwrap();
    }

    /// The some 340 chunks of a screenshot of a 2560 by 1440 screen are read as fast as the
    /// owner writes them: a wait that rested 10 ms or more after each frame took seconds for
    /// them, and the bound is below what those rests alone add up to.
    #[cfg(feature = "agent-mcp")]
    #[test]
    fn terminal_client_reads_a_full_size_screenshot_promptly() {
        use crate::client_owner::{wire, OwnerInstance, WindowsTerminalClient};

        let _guard = HOST_TEST_LOCK.lock().unwrap();
        let owner = OwnerInstance::from_bytes([7; 32]);
        let chunks = (2560 * 1440 * 3 / 2_usize).div_ceil(wire::MAX_AGENT_CHUNK);
        let listener = PipeListener::bind_viewer_owner().unwrap();
        let server = thread::spawn(move || {
            let mut stream = listener.accept(Instant::now() + IO_TIMEOUT).unwrap();
            wire::write_terminal_event(&mut stream, &wire::TerminalEvent::Hello { owner }).unwrap();
            for index in 0..chunks {
                let bytes = vec![index as u8; wire::MAX_AGENT_CHUNK];
                let index = index as u32;
                let chunk = wire::TerminalEvent::AgentChunk { index, bytes };
                wire::write_terminal_event(&mut stream, &chunk).unwrap();
            }
        });
        let deadline = Instant::now() + IO_TIMEOUT;
        let mut client = WindowsTerminalClient::connect(owner, deadline, &mut || Ok(())).unwrap();
        let started = Instant::now();
        for expected in 0..chunks {
            let event = client.wait(deadline, &mut || Ok(())).unwrap();
            let wire::TerminalEvent::AgentChunk { index, bytes } = event else {
                panic!("the owner sent something other than a chunk");
            };
            assert_eq!(
                (index, bytes.len()),
                (expected as u32, wire::MAX_AGENT_CHUNK)
            );
        }
        let took = started.elapsed();
        assert!(
            took < Duration::from_secs(2),
            "{chunks} chunks took {took:?}"
        );
        drop(client);
        server.join().unwrap();
    }

    /// A wait rests on the pipe, and an owner that says nothing, or stops in the middle of a
    /// frame, holds it no longer than its deadline or the frame's own time.
    #[test]
    fn terminal_client_wait_ends_by_its_deadline_or_the_frames_own_time() {
        use crate::client_owner::{wire, OwnerInstance, WindowsTerminalClient};
        use std::sync::mpsc;

        let _guard = HOST_TEST_LOCK.lock().unwrap();
        let owner = OwnerInstance::from_bytes([7; 32]);
        let listener = PipeListener::bind_viewer_owner().unwrap();
        let (step, next) = mpsc::channel::<()>();
        let server = thread::spawn(move || {
            let mut stream = listener.accept(Instant::now() + IO_TIMEOUT).unwrap();
            wire::write_terminal_event(&mut stream, &wire::TerminalEvent::Hello { owner }).unwrap();
            next.recv().unwrap();
            stream.write_all(&4096_u32.to_be_bytes()).unwrap();
            stream.write_all(&[1; 8]).unwrap();
            next.recv().unwrap();
        });
        let mut client =
            WindowsTerminalClient::connect(owner, Instant::now() + IO_TIMEOUT, &mut || Ok(()))
                .unwrap();
        let started = Instant::now();
        let deadline = started + Duration::from_millis(100);
        let silent = client.wait(deadline, &mut || Ok(())).err().unwrap();
        assert_eq!(silent.to_string(), "Viewer owner response timed out.");
        let waited = started.elapsed();
        assert!(
            Instant::now() >= deadline && waited < Duration::from_secs(2),
            "{waited:?}"
        );
        step.send(()).unwrap();
        let started = Instant::now();
        let stalled = client
            .wait(started + Duration::from_secs(20), &mut || Ok(()))
            .err()
            .unwrap();
        assert_eq!(stalled.to_string(), "Viewer owner frame timed out.");
        let waited = started.elapsed();
        let frame_time = Duration::from_secs(2)..Duration::from_secs(4);
        assert!(frame_time.contains(&waited), "{waited:?}");
        step.send(()).unwrap();
        server.join().unwrap();
    }

    #[test]
    fn terminal_client_rejects_a_different_owner_instance() {
        use crate::client_owner::{wire, OwnerInstance, WindowsTerminalClient};

        let _guard = HOST_TEST_LOCK.lock().unwrap();
        let listener = PipeListener::bind_viewer_owner().unwrap();
        let server = thread::spawn(move || {
            let mut stream = listener.accept(Instant::now() + IO_TIMEOUT).unwrap();
            wire::write_terminal_event(
                &mut stream,
                &wire::TerminalEvent::Hello {
                    owner: OwnerInstance::from_bytes([8; 32]),
                },
            )
            .unwrap();
        });
        let result = WindowsTerminalClient::connect(
            OwnerInstance::from_bytes([7; 32]),
            Instant::now() + IO_TIMEOUT,
            &mut || Ok(()),
        );
        assert_eq!(result.err().unwrap().kind(), io::ErrorKind::InvalidData);
        server.join().unwrap();
    }

    #[test]
    fn cloned_viewer_pipe_keeps_one_frame_deadline_after_original_drops() {
        let _guard = HOST_TEST_LOCK.lock().unwrap();
        let listener = PipeListener::bind_viewer_owner().unwrap();
        let client = thread::spawn(|| {
            let mut stream = connect_viewer_owner(Instant::now() + IO_TIMEOUT).unwrap();
            stream.write_all(&[0]).unwrap();
            thread::sleep(Duration::from_millis(150));
        });
        let stream = listener.accept(Instant::now() + IO_TIMEOUT).unwrap();
        let mut reader = stream.try_clone().unwrap();
        drop(stream);
        reader.set_read_deadline(Some(Instant::now() + Duration::from_millis(30)));
        let mut header = [0; 4];
        assert_eq!(
            reader.read_exact(&mut header).unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        client.join().unwrap();
    }

    /// A read can complete after its deadline has passed and before its cancel takes hold.
    /// Its bytes have then left the pipe, so the read has to return them: reported as a
    /// timeout they were lost, and a reader of frames went on in the middle of one, which
    /// the terminal client turned away as an invalid frame size. Every read here ends at
    /// once, so the writer's next bytes often arrive in that gap.
    #[test]
    fn a_read_returns_the_bytes_that_arrive_as_its_deadline_passes() {
        const NUMBERS: u32 = 20_000;
        let bootstrap = Bootstrap::new().unwrap();
        let path = bootstrap.path.clone();
        let writer = thread::spawn(move || {
            let mut stream = connect(&path, Instant::now() + IO_TIMEOUT).unwrap();
            // Ends at the first number the reader is no longer there for.
            (0..NUMBERS).all(|number| stream.write_all(&number.to_be_bytes()).is_ok())
        });
        let mut reader = bootstrap
            .listener
            .accept(Instant::now() + IO_TIMEOUT)
            .unwrap();
        let sent: Vec<u8> = (0..NUMBERS).flat_map(u32::to_be_bytes).collect();
        let mut received = 0;
        while received < sent.len() {
            reader.set_read_deadline(Some(Instant::now() + Duration::from_micros(50)));
            let mut chunk = [0; 64];
            match reader.read(&mut chunk) {
                Ok(count) => {
                    assert_ne!(count, 0, "the writer left after {received} bytes");
                    let expected = sent.get(received..received + count);
                    assert_eq!(Some(&chunk[..count]), expected, "after {received} bytes");
                    received += count;
                }
                Err(error) => assert_eq!(error.kind(), io::ErrorKind::TimedOut),
            }
        }
        assert!(writer.join().unwrap());
    }

    #[test]
    fn viewer_bootstrap_codec_round_trip_on_pipe_stream() {
        use crate::{client_owner::OwnerInstance, viewer};

        let bootstrap = Bootstrap::new().unwrap();
        let nonce = bootstrap.nonce.clone();
        let mut client = child(&bootstrap, "viewer_codec_hello");
        let (mut stream, owner) = bootstrap
            .accept_viewer_child(&client, Instant::now() + IO_TIMEOUT)
            .unwrap();
        assert_eq!(owner, OwnerInstance::from_bytes([7; 32]));
        viewer::write(&mut stream, viewer::Message::ViewerAttached { nonce }).unwrap();
        assert!(client.wait().unwrap().success());
    }

    #[test]
    fn viewer_bootstrap_rejects_wrong_nonce_and_child() {
        let bootstrap = Bootstrap::new().unwrap();
        let mut wrong_nonce = child(&bootstrap, "viewer_codec_wrong_nonce");
        assert_eq!(
            bootstrap
                .accept_viewer_child(&wrong_nonce, Instant::now() + IO_TIMEOUT)
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        assert!(wrong_nonce.wait().unwrap().success());

        let bootstrap = Bootstrap::new().unwrap();
        let mut wrong_child = child_with_input(&bootstrap, "idle", Stdio::piped());
        let mut actual = ready_child(&bootstrap, "viewer_codec_expect_close");
        assert_eq!(
            bootstrap
                .accept_viewer_child(&wrong_child, Instant::now() + IO_TIMEOUT)
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        assert!(actual.wait().unwrap().success());
        assert!(wrong_child.wait().unwrap().success());
    }

    #[test]
    fn bootstrap_requires_exact_child_process() {
        let bootstrap = Bootstrap::new().unwrap();
        let mut wrong_process = child_with_input(&bootstrap, "idle", Stdio::piped());
        let mut actual = ready_child(&bootstrap, "rejected_unread");
        assert_eq!(
            bootstrap
                .accept_child(&wrong_process, Instant::now() + IO_TIMEOUT)
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        assert!(actual.wait().unwrap().success());
        assert!(wrong_process.wait().unwrap().success());
    }

    #[test]
    fn foreground_inspection_exact_stop_and_process_exit() {
        let _guard = HOST_TEST_LOCK.lock().unwrap();
        let bootstrap = Bootstrap::new().unwrap();
        let proof = bootstrap.nonce.clone();
        let mut child = child(&bootstrap, "foreground_host");
        let stream = bootstrap
            .accept_child(&child, Instant::now() + IO_TIMEOUT)
            .unwrap();
        let mut owner = WindowsOwnerLease::negotiate(stream, &proof).unwrap();
        assert_eq!(owner.snapshot().listener, "starting");
        assert_eq!(owner.renew(IO_TIMEOUT).unwrap().listener, "starting");
        let mut client = WindowsHostClient::connect().unwrap();
        let observed = client.inspect(IO_TIMEOUT).unwrap();
        assert_eq!(observed.instance, *owner.instance());
        assert_eq!(observed.process_id, child.id());
        let wrong: HostInstance = "a".repeat(64).parse().unwrap();
        assert_eq!(
            client.stop(&wrong, IO_TIMEOUT).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert!(matches!(
            client.stop(&observed.instance, Duration::from_secs(15))
                .unwrap(),
            StopOutcome::Confirmed(snapshot) if snapshot.listener == "stopped"
        ));
        assert!(child.wait().unwrap().success());
        assert!(WindowsHostClient::connect().is_err());
    }

    #[test]
    fn invitation_requires_owner_nonce_and_serializes_delivery() {
        let _guard = HOST_TEST_LOCK.lock().unwrap();
        let bootstrap = Bootstrap::new().unwrap();
        let proof = bootstrap.nonce.clone();
        let mut child = child(&bootstrap, "foreground_invitation");
        let stream = bootstrap
            .accept_child(&child, Instant::now() + IO_TIMEOUT)
            .unwrap();
        let mut owner = WindowsOwnerLease::negotiate(stream, &proof).unwrap();
        // A wrong nonce, and none at all: a host that its owner shows the codes of gives
        // them to that owner alone.
        for owner_nonce in [Some("c".repeat(64)), None] {
            let mut wrong = WindowsHostClient::connect().unwrap();
            wrong.inspect(IO_TIMEOUT).unwrap();
            assert!(wrong
                .request_invitation(
                    owner.instance(),
                    owner_nonce.as_deref(),
                    crate::invitation::Mode::Renew
                )
                .is_err());
        }
        let mut first = WindowsHostClient::connect().unwrap();
        first.inspect(IO_TIMEOUT).unwrap();
        let (nonce, reply) = first
            .request_invitation(
                owner.instance(),
                Some(owner.command_nonce()),
                crate::invitation::Mode::Initial,
            )
            .unwrap();
        assert!(matches!(reply, crate::invitation::Reply::Invitation { .. }));
        let mut second = WindowsHostClient::connect().unwrap();
        second.inspect(IO_TIMEOUT).unwrap();
        assert!(second
            .request_invitation(
                owner.instance(),
                Some(owner.command_nonce()),
                crate::invitation::Mode::Initial
            )
            .is_err());
        first
            .acknowledge_invitation(owner.instance(), nonce)
            .unwrap();
        assert!(matches!(
            owner.stop(Duration::from_secs(15)).unwrap(),
            StopOutcome::Confirmed(_)
        ));
        assert!(child.wait().unwrap().success());
    }

    /// What the `background_invitation` host's codes last: by it the test reads whether the
    /// host let the command that asked have its first code.
    const ANY_CODE_EXPIRES: u32 = 120;
    const RENEWAL_EXPIRES: u32 = 60;

    /// Asks the host for a code until it takes the request: the request before it holds the
    /// host's one delivery for a moment after its acknowledgement.
    fn requested(
        instance: &HostInstance,
        owner_nonce: Option<&str>,
    ) -> (WindowsHostClient, String, crate::invitation::Reply) {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let mut client = WindowsHostClient::connect().unwrap();
            client.inspect(IO_TIMEOUT).unwrap();
            let mode = crate::invitation::Mode::Renew;
            if let Ok((nonce, reply)) = client.request_invitation(instance, owner_nonce, mode) {
                return (client, nonce, reply);
            }
            assert!(Instant::now() < deadline, "invitation retry deadline");
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn expires(reply: &crate::invitation::Reply) -> Option<u32> {
        match reply {
            crate::invitation::Reply::Invitation { invitation } => {
                Some(invitation.expires_after_seconds)
            }
            crate::invitation::Reply::Unchanged { .. } => None,
        }
    }

    /// A host whose lease holder keeps it in the background gives another command of the
    /// account, which names no nonce, a renewed code and never the first one; a wrong nonce
    /// gets nothing; and the codes still go one at a time, the lease holder's included.
    #[test]
    fn a_background_host_gives_another_command_a_renewal_and_its_lease_holder_any_code() {
        let _guard = HOST_TEST_LOCK.lock().unwrap();
        let bootstrap = Bootstrap::new().unwrap();
        let proof = bootstrap.nonce.clone();
        let mut child = child(&bootstrap, "background_invitation");
        let stream = bootstrap
            .accept_child(&child, Instant::now() + IO_TIMEOUT)
            .unwrap();
        let mut owner = WindowsOwnerLease::negotiate_background(stream, &proof).unwrap();
        let instance = owner.instance().clone();
        let mut wrong = WindowsHostClient::connect().unwrap();
        wrong.inspect(IO_TIMEOUT).unwrap();
        let mode = crate::invitation::Mode::Renew;
        let wrong_nonce = "c".repeat(64);
        assert!(wrong
            .request_invitation(&instance, Some(&wrong_nonce), mode)
            .is_err());
        let (mut other, nonce, reply) = requested(&instance, None);
        assert_eq!(expires(&reply), Some(RENEWAL_EXPIRES));
        let mut busy = WindowsHostClient::connect().unwrap();
        busy.inspect(IO_TIMEOUT).unwrap();
        assert!(busy
            .request_invitation(&instance, Some(owner.command_nonce()), mode)
            .is_err());
        other.acknowledge_invitation(&instance, nonce).unwrap();
        let (mut leased, nonce, reply) = requested(&instance, Some(owner.command_nonce()));
        assert_eq!(expires(&reply), Some(ANY_CODE_EXPIRES));
        leased.acknowledge_invitation(&instance, nonce).unwrap();
        assert!(matches!(
            owner.stop(Duration::from_secs(15)).unwrap(),
            StopOutcome::Confirmed(_)
        ));
        assert!(child.wait().unwrap().success());
    }

    /// A host whose lease a terminal holds moves to a command that asks for the lease only as
    /// that holder lets it go and once the command took the host's job: a holder that declines
    /// and an asker that cannot take the job both leave the lease where it was. The holder is
    /// asked for the process that opened the asker's connection, and while one request is
    /// under way a second is turned away. After the move the host is a background one, and the
    /// earlier holder's nonce no longer proves the lease.
    #[test]
    fn a_lease_moves_only_as_its_holder_lets_it_go_and_the_asker_takes_it() {
        use lease_move::Refusal;
        let _guard = HOST_TEST_LOCK.lock().unwrap();
        let bootstrap = Bootstrap::new().unwrap();
        let proof = bootstrap.nonce.clone();
        let mut child = child(&bootstrap, "movable_invitation");
        let stream = bootstrap
            .accept_child(&child, Instant::now() + IO_TIMEOUT)
            .unwrap();
        let owner = WindowsOwnerLease::negotiate(stream, &proof).unwrap();
        let instance = owner.instance().clone();
        let earlier = owner.command_nonce().to_owned();
        let given = HandOver {
            job: 0x1a4,
            in_job: true,
        };
        fn asker() -> WindowsHostClient {
            let mut client = WindowsHostClient::connect().unwrap();
            client.inspect(IO_TIMEOUT).unwrap();
            client
        }
        // The holder renews as a terminal does: it declines the first request, after a second
        // asker was turned away while that one was under way, lets the next two go, and says
        // when its lease has moved. Every asker is this process.
        let moving = instance.clone();
        let holder = thread::spawn(move || {
            let mut owner = owner;
            let mut answers = vec![Ok(given), Ok(given), Err(Refusal::KeptInJob)];
            let mut moves = 0;
            loop {
                let consent = |asker_id| {
                    assert_eq!(asker_id, std::process::id(), "another process was named");
                    let answer = answers.pop().unwrap_or(Err(Refusal::HandOver));
                    if answer == Err(Refusal::KeptInJob) {
                        let second = asker().adopt_lease(&moving, |_| -> io::Result<()> {
                            panic!("a second request is offered nothing")
                        });
                        assert!(matches!(second, Ok(Adoption::Refused(Refusal::Busy))));
                    }
                    answer
                };
                match owner.renew_or_move(IO_TIMEOUT, consent).unwrap() {
                    Renewal::Moved => return moves,
                    Renewal::State(_) => moves += 1,
                }
                thread::sleep(Duration::from_millis(100));
            }
        });
        assert!(asker().moves_lease(&instance));
        let declined = asker().adopt_lease(&instance, |_| -> io::Result<()> {
            panic!("a declined move offers nothing")
        });
        assert!(matches!(
            declined.unwrap(),
            Adoption::Refused(Refusal::KeptInJob)
        ));
        let untaken = asker().adopt_lease(&instance, |_| -> io::Result<()> {
            Err(io::Error::other("synthetic"))
        });
        assert!(untaken.is_err());
        assert!(asker().moves_lease(&instance), "the lease did not move");
        let taken = asker()
            .adopt_lease(&instance, |offered| Ok((offered.job, offered.in_job)))
            .unwrap();
        let Adoption::Leased(mut lease, offered) = taken else {
            panic!("the lease was not moved");
        };
        assert_eq!(offered, (given.job, given.in_job));
        assert!(
            holder.join().unwrap() > 0,
            "the holder renewed between the requests"
        );
        assert!(
            !asker().moves_lease(&instance),
            "a background host does not move"
        );
        let mode = crate::invitation::Mode::Renew;
        assert!(asker()
            .request_invitation(&instance, Some(&earlier), mode)
            .is_err());
        let (mut leased, nonce, reply) = requested(&instance, Some(lease.command_nonce()));
        assert_eq!(expires(&reply), Some(ANY_CODE_EXPIRES));
        leased.acknowledge_invitation(&instance, nonce).unwrap();
        assert!(matches!(
            lease.stop(Duration::from_secs(15)).unwrap(),
            StopOutcome::Confirmed(_)
        ));
        assert!(child.wait().unwrap().success());
    }

    #[test]
    fn lost_invitation_acknowledgement_allows_fresh_request() {
        let _guard = HOST_TEST_LOCK.lock().unwrap();
        let bootstrap = Bootstrap::new().unwrap();
        let proof = bootstrap.nonce.clone();
        let mut child = child(&bootstrap, "foreground_invitation_lost_ack");
        let stream = bootstrap
            .accept_child(&child, Instant::now() + IO_TIMEOUT)
            .unwrap();
        let mut owner = WindowsOwnerLease::negotiate(stream, &proof).unwrap();
        let mut client = WindowsHostClient::connect().unwrap();
        client.inspect(IO_TIMEOUT).unwrap();
        let (_, reply) = client
            .request_invitation(
                owner.instance(),
                Some(owner.command_nonce()),
                crate::invitation::Mode::Initial,
            )
            .unwrap();
        assert!(matches!(reply, crate::invitation::Reply::Invitation { .. }));
        drop(client);
        let deadline = Instant::now() + Duration::from_secs(2);
        let (mut retry, nonce) = loop {
            let mut retry = WindowsHostClient::connect().unwrap();
            retry.inspect(IO_TIMEOUT).unwrap();
            if let Ok((nonce, reply)) = retry.request_invitation(
                owner.instance(),
                Some(owner.command_nonce()),
                crate::invitation::Mode::Initial,
            ) {
                assert!(matches!(reply, crate::invitation::Reply::Invitation { .. }));
                break (retry, nonce);
            }
            assert!(Instant::now() < deadline, "invitation retry deadline");
            thread::sleep(Duration::from_millis(20));
        };
        retry
            .acknowledge_invitation(owner.instance(), nonce)
            .unwrap();
        assert!(matches!(
            owner.stop(Duration::from_secs(15)).unwrap(),
            StopOutcome::Confirmed(_)
        ));
        assert!(child.wait().unwrap().success());
    }

    #[test]
    fn losing_foreground_lease_stops_exact_host() {
        let _guard = HOST_TEST_LOCK.lock().unwrap();
        let bootstrap = Bootstrap::new().unwrap();
        let proof = bootstrap.nonce.clone();
        let mut child = child(&bootstrap, "foreground_lease_lost");
        let stream = bootstrap
            .accept_child(&child, Instant::now() + IO_TIMEOUT)
            .unwrap();
        let owner = WindowsOwnerLease::negotiate(stream, &proof).unwrap();
        let mut client = WindowsHostClient::connect().unwrap();
        assert_eq!(
            client.inspect(IO_TIMEOUT).unwrap().instance,
            *owner.instance()
        );
        drop(owner);
        assert!(child.wait().unwrap().success());
        assert!(WindowsHostClient::connect().is_err());
    }

    #[test]
    fn secondary_lease_loss_prevents_local_stop_confirmation() {
        let _guard = HOST_TEST_LOCK.lock().unwrap();
        let bootstrap = Bootstrap::new().unwrap();
        let proof = bootstrap.nonce.clone();
        let mut child = child(&bootstrap, "foreground_late_lease_lost");
        let stream = bootstrap
            .accept_child(&child, Instant::now() + IO_TIMEOUT)
            .unwrap();
        let _owner = WindowsOwnerLease::negotiate(stream, &proof).unwrap();
        let mut client = WindowsHostClient::connect().unwrap();
        let observed = client.inspect(IO_TIMEOUT).unwrap();
        assert!(matches!(
            client
                .stop(&observed.instance, Duration::from_secs(15))
                .unwrap(),
            StopOutcome::CleanupPending
        ));
        assert!(child.wait().unwrap().success());
    }

    #[test]
    fn foreground_owner_stop_waits_for_exact_process_exit() {
        let _guard = HOST_TEST_LOCK.lock().unwrap();
        let bootstrap = Bootstrap::new().unwrap();
        let proof = bootstrap.nonce.clone();
        let mut child = child(&bootstrap, "foreground_host");
        let stream = bootstrap
            .accept_child(&child, Instant::now() + IO_TIMEOUT)
            .unwrap();
        let mut owner = WindowsOwnerLease::negotiate(stream, &proof).unwrap();
        assert!(matches!(
            owner.stop(Duration::from_secs(15)).unwrap(),
            StopOutcome::Confirmed(snapshot) if snapshot.listener == "stopped"
        ));
        assert!(child.wait().unwrap().success());
    }

    #[test]
    fn host_reports_uncertain_cleanup_without_success() {
        let _guard = HOST_TEST_LOCK.lock().unwrap();
        let bootstrap = Bootstrap::new().unwrap();
        let proof = bootstrap.nonce.clone();
        let mut child = child(&bootstrap, "foreground_uncertain");
        let stream = bootstrap
            .accept_child(&child, Instant::now() + IO_TIMEOUT)
            .unwrap();
        let _owner = WindowsOwnerLease::negotiate(stream, &proof).unwrap();
        let mut client = WindowsHostClient::connect().unwrap();
        let observed = client.inspect(IO_TIMEOUT).unwrap();
        assert!(matches!(
            client
                .stop(&observed.instance, Duration::from_secs(15))
                .unwrap(),
            StopOutcome::CleanupPending
        ));
        assert!(child.wait().unwrap().success());
    }

    #[test]
    fn successful_ack_does_not_override_failed_process_exit() {
        let _guard = HOST_TEST_LOCK.lock().unwrap();
        let bootstrap = Bootstrap::new().unwrap();
        let proof = bootstrap.nonce.clone();
        let mut child = child(&bootstrap, "foreground_nonzero");
        let stream = bootstrap
            .accept_child(&child, Instant::now() + IO_TIMEOUT)
            .unwrap();
        let _owner = WindowsOwnerLease::negotiate(stream, &proof).unwrap();
        let mut client = WindowsHostClient::connect().unwrap();
        let observed = client.inspect(IO_TIMEOUT).unwrap();
        assert!(matches!(
            client
                .stop(&observed.instance, Duration::from_secs(15))
                .unwrap(),
            StopOutcome::CleanupPending
        ));
        assert_eq!(child.wait().unwrap().code(), Some(17));
    }

    #[test]
    fn worker_join_failure_cannot_confirm_cleanup() {
        use std::io::BufRead;

        let _guard = HOST_TEST_LOCK.lock().unwrap();
        let bootstrap = Bootstrap::new().unwrap();
        let proof = bootstrap.nonce.clone();
        let mut child = child(&bootstrap, "foreground_worker_panic");
        let stream = bootstrap
            .accept_child(&child, Instant::now() + IO_TIMEOUT)
            .unwrap();
        let mut owner = WindowsOwnerLease::negotiate(stream, &proof).unwrap();
        let mut output = io::BufReader::new(child.stdout.take().unwrap());
        loop {
            let mut line = String::new();
            assert_ne!(output.read_line(&mut line).unwrap(), 0);
            if line.contains("RDX_CONTROL_READY") {
                break;
            }
        }
        assert!(owner.renew(IO_TIMEOUT).is_err());
        let mut client = WindowsHostClient::connect().unwrap();
        let observed = client.inspect(IO_TIMEOUT).unwrap();
        assert!(matches!(
            client
                .stop(&observed.instance, Duration::from_secs(15))
                .unwrap(),
            StopOutcome::CleanupPending
        ));
        assert!(child.wait().unwrap().success());
    }

    /// `rdx devices forget` while the host runs: the request reaches the host loop through the
    /// pipe and is answered there, one command at a time, as over the Unix control socket.
    /// With no host, the command is told at once that the forget is its own to do.
    #[test]
    fn forget_requests_reach_the_host_loop_one_at_a_time() {
        use crate::{forget_on_running_host, ForgetOutcome, HostForget};
        use std::io::BufRead;
        let _guard = HOST_TEST_LOCK.lock().unwrap();
        let key = [0xab; 44];
        let bootstrap = Bootstrap::new().unwrap();
        let proof = bootstrap.nonce.clone();
        let mut child = child_with_input(&bootstrap, "foreground_forget", Stdio::piped());
        let stream = bootstrap
            .accept_child(&child, Instant::now() + IO_TIMEOUT)
            .unwrap();
        let mut owner = WindowsOwnerLease::negotiate(stream, &proof).unwrap();
        let first = thread::spawn(move || forget_on_running_host(&key, 5));
        let mut output = io::BufReader::new(child.stdout.take().unwrap());
        loop {
            let mut line = String::new();
            assert_ne!(output.read_line(&mut line).unwrap(), 0);
            if line.contains("RDX_FORGET_PENDING") {
                break;
            }
        }
        assert_eq!(
            forget_on_running_host(&key, 5),
            HostForget::Answered(ForgetOutcome::Failed)
        );
        child.stdin.take().unwrap().write_all(b"answer\n").unwrap();
        assert_eq!(
            first.join().unwrap(),
            HostForget::Answered(ForgetOutcome::Forgotten(6))
        );
        assert!(matches!(
            owner.stop(Duration::from_secs(15)).unwrap(),
            StopOutcome::Confirmed(_)
        ));
        assert!(child.wait().unwrap().success());
        let started = Instant::now();
        assert_eq!(forget_on_running_host(&key, 5), HostForget::NotRunning);
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    /// Over the host's pipe, a command learns why the host's last code takes no more starts
    /// from what the host loop last said, and a reset of the daily starts reaches the loop and
    /// is answered there, one command at a time, as over the Unix control socket. With no host,
    /// the reset is told at once that it is the command's own to do.
    #[test]
    fn the_pairing_limit_and_starts_resets_reach_the_host_loop_over_the_pipe() {
        use crate::{
            pairing_limit_on_running_host, reset_starts_on_running_host, HostReset, LimitAnswer,
            PairingLimit, ResetOutcome,
        };
        use std::io::BufRead;
        let _guard = HOST_TEST_LOCK.lock().unwrap();
        let bootstrap = Bootstrap::new().unwrap();
        let proof = bootstrap.nonce.clone();
        let mut child = child_with_input(&bootstrap, "foreground_starts", Stdio::piped());
        let stream = bootstrap
            .accept_child(&child, Instant::now() + IO_TIMEOUT)
            .unwrap();
        let mut owner = WindowsOwnerLease::negotiate(stream, &proof).unwrap();
        let mut output = io::BufReader::new(child.stdout.take().unwrap());
        let mut wait_for = |word: &str| loop {
            let mut line = String::new();
            assert_ne!(output.read_line(&mut line).unwrap(), 0);
            if line.contains(word) {
                break;
            }
        };
        wait_for("RDX_LIMIT_SET");
        assert_eq!(
            pairing_limit_on_running_host(owner.instance()),
            LimitAnswer::Limited(PairingLimit::Daily)
        );
        let first = thread::spawn(reset_starts_on_running_host);
        wait_for("RDX_RESET_PENDING");
        assert_eq!(
            reset_starts_on_running_host(),
            HostReset::Answered(ResetOutcome::Failed)
        );
        child.stdin.take().unwrap().write_all(b"answer\n").unwrap();
        assert_eq!(
            first.join().unwrap(),
            HostReset::Answered(ResetOutcome::Reset)
        );
        assert!(matches!(
            owner.stop(Duration::from_secs(15)).unwrap(),
            StopOutcome::Confirmed(_)
        ));
        assert!(child.wait().unwrap().success());
        assert_eq!(reset_starts_on_running_host(), HostReset::NotRunning);
    }

    /// A host that has begun to stop takes no request to forget: the command is told at once
    /// that nothing was forgotten, and nothing is left for the host loop.
    #[test]
    fn a_stopping_host_refuses_a_forget_request() {
        use crate::{forget_on_running_host, ForgetOutcome, HostForget};
        use std::io::BufRead;
        let _guard = HOST_TEST_LOCK.lock().unwrap();
        let bootstrap = Bootstrap::new().unwrap();
        let proof = bootstrap.nonce.clone();
        let mut child = child_with_input(&bootstrap, "foreground_forget_stopping", Stdio::piped());
        let stream = bootstrap
            .accept_child(&child, Instant::now() + IO_TIMEOUT)
            .unwrap();
        let _owner = WindowsOwnerLease::negotiate(stream, &proof).unwrap();
        let mut output = io::BufReader::new(child.stdout.take().unwrap());
        loop {
            let mut line = String::new();
            assert_ne!(output.read_line(&mut line).unwrap(), 0);
            if line.contains("RDX_HOST_STOPPING") {
                break;
            }
        }
        assert_eq!(
            forget_on_running_host(&[0xab; 44], 5),
            HostForget::Answered(ForgetOutcome::Failed)
        );
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"answered\n")
            .unwrap();
        assert!(child.wait().unwrap().success());
    }

    /// A process of this account that runs below medium integrity, as a sandboxed one does,
    /// and serves the name of the host's, the viewer owner's, the app's or the interface's
    /// pipe before they do is not taken for them by a client at medium or above, as this test
    /// runs: it would take the commands meant for them, or name an owner of its own choosing.
    #[test]
    fn a_pipe_served_below_this_integrity_level_is_refused() {
        use std::io::BufRead;
        type Client = fn() -> io::Result<()>;
        let clients: [(&str, Client); 4] = [
            ("low_integrity_app_instance", || {
                connect_app_instance(Instant::now() + IO_TIMEOUT).map(drop)
            }),
            ("low_integrity_interface_instance", || {
                connect_interface_instance(Instant::now() + IO_TIMEOUT).map(drop)
            }),
            ("low_integrity_viewer_owner", || {
                connect_viewer_owner(Instant::now() + IO_TIMEOUT).map(drop)
            }),
            ("low_integrity_host", || WindowsHostClient::find().map(drop)),
        ];
        let _guard = HOST_TEST_LOCK.lock().unwrap();
        for (mode, client) in clients {
            let mut child = child_with_input(&Bootstrap::new().unwrap(), mode, Stdio::piped());
            let mut output = io::BufReader::new(child.stdout.take().unwrap());
            loop {
                let mut line = String::new();
                assert_ne!(output.read_line(&mut line).unwrap(), 0, "{mode}");
                if line.contains("RDX_LOW_SERVER_READY") {
                    break;
                }
            }
            // The one instance of a server that accepts nobody goes to the first client.
            let refused = client().err().map(|error| error.kind());
            assert_eq!(refused, Some(io::ErrorKind::PermissionDenied), "{mode}");
            child.stdin.take().unwrap().write_all(b"done\n").unwrap();
            assert!(child.wait().unwrap().success(), "{mode}");
        }
    }

    /// A host judges a client by the token it opened the pipe with, not by the process its ID
    /// names when it asks: here that process has since dropped to low integrity, as the ID of
    /// a client that handed its end on and exited can come to name a process of higher.
    #[test]
    fn a_client_keeps_the_integrity_it_connected_with() {
        use std::io::BufRead;
        let bootstrap = Bootstrap::new().unwrap();
        let mut child = child_with_input(&bootstrap, "connected_then_lowered", Stdio::piped());
        let mut server = bootstrap
            .listener
            .accept(Instant::now() + IO_TIMEOUT)
            .unwrap();
        server.read_exact(&mut [0u8; 1]).unwrap();
        let mut output = io::BufReader::new(child.stdout.take().unwrap());
        loop {
            let mut line = String::new();
            assert_ne!(output.read_line(&mut line).unwrap(), 0);
            if line.contains("RDX_CLIENT_LOWERED") {
                break;
            }
        }
        assert!(client_not_below_own_integrity(&server).unwrap());
        // A lease holder that is asked to give the host's job to that process by its ID
        // gives it nothing: it runs below the holder now. This process is given a handle.
        let refused = open_account_process(child.id())
            .err()
            .map(|error| error.kind());
        assert_eq!(refused, Some(io::ErrorKind::PermissionDenied));
        assert!(open_account_process(std::process::id()).is_ok());
        child.stdin.take().unwrap().write_all(b"done\n").unwrap();
        assert!(child.wait().unwrap().success());
    }

    /// A client that opens the host's pipe anonymously gives the host no token to read, and
    /// so no rights; the same client at identification level, as every RDX client opens it,
    /// has them.
    #[test]
    fn an_anonymous_client_has_no_rights() {
        use windows_sys::Win32::Storage::FileSystem::SECURITY_ANONYMOUS;
        for (level, has_rights) in [(SECURITY_IDENTIFICATION, true), (SECURITY_ANONYMOUS, false)] {
            let name = format!(r"\\.\pipe\rdx-test-rights-{}", crate::nonce().unwrap());
            let listener = PipeListener::bind(name.clone()).unwrap();
            let handle = unsafe {
                CreateFileW(
                    wide(&name).as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    0,
                    null(),
                    OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | level,
                    null_mut(),
                )
            };
            let mut client = PipeStream {
                handle: owned(handle).unwrap(),
                server: false,
                read_deadline: None,
                write_deadline: None,
            };
            let mut server = listener.accept(Instant::now() + IO_TIMEOUT).unwrap();
            client.write_all(b"x").unwrap();
            server.read_exact(&mut [0u8; 1]).unwrap();
            assert_eq!(
                client_not_below_own_integrity(&server).unwrap_or(false),
                has_rights,
                "{level}"
            );
        }
    }

    /// A client without a verified medium-or-higher integrity token (e.g., an anonymous or
    /// sandboxed low-integrity client) is refused on `ForgetPairing`, `ResetPairingStarts`,
    /// `GuestLinkOpen`, and `Stop` without queueing any request or reaching the guest-link sink.
    #[test]
    fn anonymous_client_is_refused_for_forget_starts_reset_and_guest_link() {
        use crate::guest::GuestOpenRefusal;
        use windows_sys::Win32::Storage::FileSystem::SECURITY_ANONYMOUS;

        let sink_called = Arc::new(AtomicBool::new(false));
        let sink_flag = Arc::clone(&sink_called);
        let shared = foreground_shared();
        *shared.guest_links.lock().unwrap() = Some(Arc::new(move |_req| {
            sink_flag.store(true, Ordering::SeqCst);
        }));

        let open_anonymous_pair = || {
            let name = format!(r"\\.\pipe\rdx-test-m6-{}", crate::nonce().unwrap());
            let listener = PipeListener::bind(name.clone()).unwrap();
            let handle = unsafe {
                CreateFileW(
                    wide(&name).as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    0,
                    null(),
                    OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL
                        | FILE_FLAG_OVERLAPPED
                        | SECURITY_SQOS_PRESENT
                        | SECURITY_ANONYMOUS,
                    null_mut(),
                )
            };
            let mut client = PipeStream {
                handle: owned(handle).unwrap(),
                server: false,
                read_deadline: None,
                write_deadline: None,
            };
            let mut server = listener.accept(Instant::now() + IO_TIMEOUT).unwrap();
            client.write_all(b"x").unwrap();
            server.read_exact(&mut [0u8; 1]).unwrap();
            (client, server)
        };

        // 1. ForgetPairing
        {
            let (mut client, mut server) = open_anonymous_pair();
            take_forget(&shared, &mut server, &"a".repeat(64), 1).unwrap();
            assert!(shared.forget.lock().unwrap().is_none());
            assert!(matches!(
                read_socket(&mut client, IO_TIMEOUT).unwrap(),
                Message::Error { .. }
            ));
        }

        // 2. ResetPairingStarts
        {
            let (mut client, mut server) = open_anonymous_pair();
            take_starts_reset(&shared, &mut server).unwrap();
            assert!(shared.starts_reset.lock().unwrap().is_none());
            assert!(matches!(
                read_socket(&mut client, IO_TIMEOUT).unwrap(),
                Message::Error { .. }
            ));
        }

        // 3. GuestLinkOpen
        {
            let (mut client, mut server) = open_anonymous_pair();
            let msg = Message::GuestLinkOpen {
                splice: "wss://splice.example.test".into(),
                page: "https://guest.example.test".into(),
                plan: Zeroizing::new("00ff".into()),
                seconds: 60,
                input: false,
                audio: false,
                mic: false,
                billing: None,
            };
            guest_link(&shared, msg, &mut server).unwrap();
            assert!(!sink_called.load(Ordering::SeqCst));
            assert!(matches!(
                read_socket(&mut client, IO_TIMEOUT).unwrap(),
                Message::GuestLinkRefused {
                    refusal: GuestOpenRefusal::Unavailable
                }
            ));
        }

        // 4. Stop
        {
            let (mut client, mut server) = open_anonymous_pair();
            write(
                &mut client,
                Message::Stop {
                    instance: shared.instance.to_string(),
                },
            )
            .unwrap();
            host_client_loop(&shared, &mut server).unwrap();
            assert!(!shared.shutting_down());
            assert!(matches!(
                read_socket(&mut client, IO_TIMEOUT).unwrap(),
                Message::Error { code } if code == "unauthorized"
            ));
        }
    }

    /// A standard medium-integrity client of this account is accepted for `ForgetPairing`,
    /// `ResetPairingStarts`, and `GuestLinkOpen` even when this host runs elevated (high
    /// integrity), while a sandboxed low-integrity client is refused on all three.
    #[test]
    fn medium_client_is_accepted_and_low_client_is_refused_for_forget_starts_reset_and_guest_link()
    {
        let open_child = |mode: &str, allow_low_connect: bool| {
            let suffix = crate::nonce().unwrap();
            let path = format!("{}{}", bootstrap_pipe_prefix().unwrap(), &suffix[..16]);
            let listener = if allow_low_connect {
                // Allow a low-integrity child through Windows MIC so the server-side
                // `client_not_below_medium_integrity` check itself is exercised.
                let sid = current_account_sid().unwrap();
                let sddl = wide(&format!("D:P(A;;GA;;;{sid})S:(ML;;NW;;;LW)"));
                let mut raw_sd = null_mut();
                assert_ne!(
                    unsafe {
                        ConvertStringSecurityDescriptorToSecurityDescriptorW(
                            sddl.as_ptr(),
                            SDDL_REVISION_1,
                            &mut raw_sd,
                            null_mut(),
                        )
                    },
                    0
                );
                let descriptor = LocalMemory(raw_sd);
                let attributes = SECURITY_ATTRIBUTES {
                    nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                    lpSecurityDescriptor: descriptor.0,
                    bInheritHandle: 0,
                };
                let handle = unsafe {
                    CreateNamedPipeW(
                        wide(&path).as_ptr(),
                        PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE,
                        PIPE_TYPE_BYTE
                            | PIPE_READMODE_BYTE
                            | PIPE_WAIT
                            | PIPE_REJECT_REMOTE_CLIENTS,
                        PIPE_UNLIMITED_INSTANCES,
                        (crate::MAX_FRAME + 4) as u32,
                        (crate::MAX_FRAME + 4) as u32,
                        IO_TIMEOUT.as_millis() as u32,
                        &attributes,
                    )
                };
                PipeListener {
                    name: path.clone(),
                    handle: Mutex::new(Some(owned(handle).unwrap())),
                    fail_replacement: std::sync::atomic::AtomicBool::new(false),
                    simulate_pending_no_data: std::sync::atomic::AtomicBool::new(false),
                    pending_connect: Mutex::new(None),
                }
            } else {
                PipeListener::bind(path.clone()).unwrap()
            };
            let bootstrap = Bootstrap {
                listener,
                path,
                nonce: crate::nonce().unwrap(),
            };
            let child = child_with_input(&bootstrap, mode, Stdio::piped());
            let mut server = bootstrap
                .listener
                .accept(Instant::now() + IO_TIMEOUT)
                .unwrap();
            server.read_exact(&mut [0u8; 1]).unwrap();
            (child, server)
        };
        let guest_msg = || Message::GuestLinkOpen {
            splice: "wss://splice.example.test".into(),
            page: "https://guest.example.test".into(),
            plan: Zeroizing::new("00ff".into()),
            seconds: 60,
            input: false,
            audio: false,
            mic: false,
            billing: None,
        };
        let peer_key = "a".repeat(88);

        for (mode, accepted, allow_low_connect) in [
            ("medium_integrity_client", true, false),
            ("low_integrity_client", false, true),
        ] {
            let sink_called = Arc::new(AtomicBool::new(false));
            let sink_flag = Arc::clone(&sink_called);
            let shared = foreground_shared();
            *shared.guest_links.lock().unwrap() = Some(Arc::new(move |request| {
                sink_flag.store(true, Ordering::SeqCst);
                let _ = request.refuse(crate::guest::GuestOpenRefusal::NotServed);
            }));

            let (mut child, mut server) = open_child(mode, allow_low_connect);
            if accepted && current_process_elevated().unwrap_or(false) {
                assert!(
                    !client_not_below_own_integrity(&server).unwrap(),
                    "elevated host must see medium client below own integrity"
                );
            }
            take_forget(&shared, &mut server, &peer_key, 1).unwrap();
            assert_eq!(
                shared.forget.lock().unwrap().take().is_some(),
                accepted,
                "{mode}"
            );
            child.stdin.take().unwrap().write_all(b"done\n").unwrap();
            assert!(child.wait().unwrap().success(), "{mode}");

            let (mut child, mut server) = open_child(mode, allow_low_connect);
            take_starts_reset(&shared, &mut server).unwrap();
            assert_eq!(
                shared.starts_reset.lock().unwrap().take().is_some(),
                accepted,
                "{mode}"
            );
            child.stdin.take().unwrap().write_all(b"done\n").unwrap();
            assert!(child.wait().unwrap().success(), "{mode}");

            let (mut child, mut server) = open_child(mode, allow_low_connect);
            guest_link(&shared, guest_msg(), &mut server).unwrap();
            assert_eq!(sink_called.load(Ordering::SeqCst), accepted, "{mode}");
            child.stdin.take().unwrap().write_all(b"done\n").unwrap();
            assert!(child.wait().unwrap().success(), "{mode}");
        }
    }

    /// Any account may make a pipe of a name it can tell in advance. Pipes of the channel's
    /// machine-wide names, which earlier builds used, keep none of this account's host,
    /// viewer owner and app from making theirs.
    #[test]
    fn pipes_of_the_machine_wide_names_keep_this_accounts_pipes_free() {
        let _guard = HOST_TEST_LOCK.lock().unwrap();
        let mut taken = Vec::new();
        for kind in ["host", "viewer-owner", "app-instance"] {
            let name = format!(r"\\.\pipe\rdx-{CHANNEL}-{kind}");
            // A name that something else serves already is as taken as one served here.
            if let Ok(listener) = PipeListener::bind(name.clone()) {
                taken.push(listener);
            }
            assert!(pipe_served(&name).unwrap(), "{name} is not taken");
        }
        PipeListener::bind_host().unwrap();
        PipeListener::bind_viewer_owner().unwrap();
        PipeListener::bind_app_instance().unwrap();
    }

    /// A host of an earlier build is seen by its pipe while this account serves it, and not
    /// once the pipe is gone.
    #[test]
    fn a_pipe_is_taken_for_an_earlier_host_only_while_this_account_serves_it() {
        let name = format!(
            r"\\.\pipe\rdx-{CHANNEL}-earlier-{}",
            &nonce().unwrap()[..16]
        );
        assert!(!served_by_this_account(&name));
        let listener = PipeListener::bind(name.clone()).unwrap();
        assert!(served_by_this_account(&name));
        drop(listener);
        assert!(!served_by_this_account(&name));
    }

    /// A viewer handed only its launch's bootstrap pipe finds the viewer owner of its session
    /// from that pipe's name, as the retired Electron viewer did: the owner's pipe is the
    /// bootstrap pipe's with `viewer-owner` in place of `launch-<16 hex>`.
    #[test]
    fn the_owner_pipe_is_named_after_a_bootstrap_pipe_of_its_session() {
        let _guard = HOST_TEST_LOCK.lock().unwrap();
        let bootstrap = Bootstrap::new().unwrap();
        let (session, suffix) = bootstrap.path.rsplit_once("launch-").unwrap();
        assert!(suffix.len() == 16 && suffix.bytes().all(|byte| byte.is_ascii_hexdigit()));
        let named = format!("{session}viewer-owner");
        assert!(!pipe_served(&named).unwrap());
        let owner = PipeListener::bind_viewer_owner().unwrap();
        assert!(pipe_served(&named).unwrap());
        drop(owner);
    }

    #[test]
    fn no_host_check_is_bounded() {
        let _guard = HOST_TEST_LOCK.lock().unwrap();
        let start = Instant::now();
        assert!(WindowsHostClient::connect().is_err());
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    /// A caller that says something of this computer only when no host runs has to tell no
    /// host from a host that is busy with other clients. Waiting ends the same for both.
    #[test]
    fn a_host_that_is_busy_with_other_clients_is_not_taken_for_no_host() {
        let _guard = HOST_TEST_LOCK.lock().unwrap();
        assert!(WindowsHostClient::find().unwrap().is_none());
        let host = PipeListener::bind_host().unwrap();
        // The one instance of a host that accepts nobody goes to the first client.
        let first = WindowsHostClient::find().unwrap();
        assert!(first.is_some());
        let busy = WindowsHostClient::find().err().map(|error| error.kind());
        assert_eq!(busy, Some(io::ErrorKind::TimedOut));
        // A forget is not done in the store behind a host that is there, only busy.
        assert_eq!(
            crate::forget_on_running_host(&[0xab; 44], 5),
            crate::HostForget::Answered(crate::ForgetOutcome::Failed)
        );
        drop(first);
        drop(host);
        assert!(WindowsHostClient::find().unwrap().is_none());
    }
}
