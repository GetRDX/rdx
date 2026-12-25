use std::{
    ffi::{OsStr, OsString},
    fmt,
    fs::OpenOptions,
    io,
    mem::{size_of, zeroed},
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, IntoRawHandle, OwnedHandle as StandardHandle, RawHandle},
    },
    path::Path,
    ptr::{null, null_mut},
    time::Duration,
};
use windows_sys::Win32::{
    Foundation::{
        CloseHandle, DuplicateHandle, GetHandleInformation, SetHandleInformation,
        ERROR_ACCESS_DENIED, HANDLE, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
        WAIT_TIMEOUT,
    },
    System::{
        JobObjects::{
            CreateJobObjectW, IsProcessInJob, JobObjectExtendedLimitInformation,
            QueryInformationJobObject, SetInformationJobObject,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        },
        SystemServices::JOB_OBJECT_QUERY,
        Threading::{
            CreateProcessW, DeleteProcThreadAttributeList, GetCurrentProcess, GetExitCodeProcess,
            GetProcessId, InitializeProcThreadAttributeList, UpdateProcThreadAttribute,
            WaitForSingleObject, CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP,
            CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, EXTENDED_STARTUPINFO_PRESENT,
            PROCESS_INFORMATION, PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROC_THREAD_ATTRIBUTE_JOB_LIST,
            STARTF_USESTDHANDLES, STARTUPINFOEXW,
        },
    },
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LaunchMode {
    ConsoleAttached,
    NoWindow,
}

impl LaunchMode {
    fn creation_flags(self) -> u32 {
        let flags = EXTENDED_STARTUPINFO_PRESENT | CREATE_NEW_PROCESS_GROUP;
        match self {
            Self::ConsoleAttached => flags,
            Self::NoWindow => flags | CREATE_NO_WINDOW,
        }
    }
}

struct OwnedHandle(HANDLE);

impl OwnedHandle {
    fn new(handle: HANDLE, stage: &'static str) -> io::Result<Self> {
        if handle.is_null() {
            Err(win_error(stage))
        } else {
            Ok(Self(handle))
        }
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

/// One process attribute that takes handles: the jobs a process starts in, or the only
/// handles it inherits.
struct AttributeList {
    storage: Vec<usize>,
    /// What the attribute points at, which must outlive the list.
    handles: Box<[HANDLE]>,
}

impl AttributeList {
    fn new(attribute: u32, handles: Box<[HANDLE]>) -> io::Result<Self> {
        let mut bytes = 0;
        unsafe { InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut bytes) };
        if bytes == 0 {
            return Err(win_error("size process attributes"));
        }
        let mut storage = vec![0; bytes.div_ceil(size_of::<usize>())];
        if unsafe {
            InitializeProcThreadAttributeList(storage.as_mut_ptr().cast(), 1, 0, &mut bytes)
        } == 0
        {
            return Err(win_error("initialize process attributes"));
        }
        let mut list = Self { storage, handles };
        let updated = unsafe {
            UpdateProcThreadAttribute(
                list.as_mut_ptr(),
                0,
                attribute as usize,
                list.handles.as_ptr().cast(),
                size_of::<HANDLE>() * list.handles.len(),
                null_mut(),
                null(),
            )
        };
        if updated == 0 {
            return Err(win_error("set process attribute"));
        }
        Ok(list)
    }

    fn as_mut_ptr(&mut self) -> *mut core::ffi::c_void {
        self.storage.as_mut_ptr().cast()
    }
}

impl Drop for AttributeList {
    fn drop(&mut self) {
        if !self.storage.is_empty() {
            unsafe { DeleteProcThreadAttributeList(self.as_mut_ptr()) };
        }
    }
}

/// Owns the host process and its descendants until an observed stop or owner exit.
/// The caller must pass a previously verified, absolute executable path.
pub struct JobChild {
    job: Option<OwnedHandle>,
    process: OwnedHandle,
    process_id: u32,
}

impl JobChild {
    pub fn spawn(executable: &Path, args: &[OsString], mode: LaunchMode) -> io::Result<Self> {
        if !executable.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "host path must be absolute",
            ));
        }
        let application = wide_nul(executable.as_os_str())?;
        let directory = executable.parent().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "host path has no parent")
        })?;
        let directory = wide_nul(directory.as_os_str())?;
        let mut command_line = command_line(executable.as_os_str(), args)?;

        let job = OwnedHandle::new(unsafe { CreateJobObjectW(null(), null()) }, "create job")?;
        if unsafe { SetHandleInformation(job.0, HANDLE_FLAG_INHERIT, 0) } == 0 {
            return Err(win_error("make job handle non-inheritable"));
        }
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { zeroed() };
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if unsafe {
            SetInformationJobObject(
                job.0,
                JobObjectExtendedLimitInformation,
                &limits as *const _ as _,
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        } == 0
        {
            return Err(win_error("enable job kill-on-close"));
        }

        let mut attributes = AttributeList::new(PROC_THREAD_ATTRIBUTE_JOB_LIST, Box::new([job.0]))?;
        let mut startup: STARTUPINFOEXW = unsafe { zeroed() };
        startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        startup.lpAttributeList = attributes.as_mut_ptr();
        let mut info: PROCESS_INFORMATION = unsafe { zeroed() };
        let created = unsafe {
            CreateProcessW(
                application.as_ptr(),
                command_line.as_mut_ptr(),
                null(),
                null(),
                0,
                mode.creation_flags(),
                null(),
                directory.as_ptr(),
                &startup.StartupInfo,
                &mut info,
            )
        };
        if created == 0 {
            return Err(win_error("create job-owned child"));
        }
        let thread = OwnedHandle::new(info.hThread, "receive child thread handle")?;
        let process = OwnedHandle::new(info.hProcess, "receive child process handle")?;
        if unsafe { SetHandleInformation(process.0, HANDLE_FLAG_INHERIT, 0) } == 0 {
            return Err(win_error("make child process handle non-inheritable"));
        }
        if unsafe { SetHandleInformation(thread.0, HANDLE_FLAG_INHERIT, 0) } == 0 {
            return Err(win_error("make child thread handle non-inheritable"));
        }
        drop(thread);
        Ok(Self {
            job: Some(job),
            process,
            process_id: info.dwProcessId,
        })
    }

    pub fn process_id(&self) -> u32 {
        self.process_id
    }

    /// A held process handle keeps the observed process identity stable for PID checks.
    pub fn wait_timeout(&self, timeout: Duration) -> io::Result<Option<u32>> {
        let milliseconds = timeout.as_millis().min((u32::MAX - 1) as u128) as u32;
        exit_code_within(self.process.0, milliseconds)
    }

    /// Closing the sole job handle terminates remaining job members.
    /// The result observes only the immediate child, not its joined workers.
    pub fn stop_and_wait(&mut self, timeout: Duration) -> io::Result<Option<u32>> {
        self.job.take();
        self.wait_timeout(timeout)
    }

    /// Gives `process`, opened with the right to receive handles, a handle of its own to this
    /// child's job, and returns its value in that process. The job then ends its processes
    /// only once that handle is closed too: that process owns the child as this one does, and
    /// this one can let go of it without ending it. The handle may only read the job, which is
    /// all [`JobChild::adopt`] asks of it: it cannot add processes to the job, change its
    /// limits or end it, and a job ends its processes on its last close whatever the rights
    /// of the handle closed.
    pub fn share_job(&self, process: &impl AsRawHandle) -> io::Result<u64> {
        let job = self
            .job
            .as_ref()
            .ok_or_else(|| io::Error::other("the job was already closed"))?;
        let mut shared = null_mut();
        let duplicated = unsafe {
            DuplicateHandle(
                GetCurrentProcess(),
                job.0,
                process.as_raw_handle(),
                &mut shared,
                JOB_OBJECT_QUERY,
                0,
                0,
            )
        };
        if duplicated == 0 {
            return Err(win_error("give the job to another process"));
        }
        Ok(shared as usize as u64)
    }

    /// The child `process` (which can be waited for and its exit code read) in the job that
    /// another owner gave this process with [`JobChild::share_job`], `job` being the handle's
    /// value here. The value is believed only once it names a real open job handle that ends its
    /// processes when it closes and holds `process`. A value that does not is left alone, open or
    /// not: it may name another handle of this process, and closing that would close what is not
    /// this call's.
    ///
    /// # Safety
    ///
    /// `job` must be a handle value in this process that the caller owns exclusively (typically
    /// duplicated into this process by [`JobChild::share_job`]) and will not close independently
    /// once adopted; passing an arbitrary handle owned elsewhere violates Rust I/O safety when
    /// the returned [`JobChild`] closes it on drop.
    pub unsafe fn adopt(job: u64, process: StandardHandle) -> io::Result<Self> {
        if job == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "job handle is null",
            ));
        }
        let job = usize::try_from(job)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "job handle out of range"))?
            as HANDLE;
        if job.is_null() || job == INVALID_HANDLE_VALUE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "job handle is invalid",
            ));
        }
        let mut flags = 0u32;
        if unsafe { GetHandleInformation(job, &mut flags) } == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "job handle is not a valid open handle",
            ));
        }
        let mut is_member = 0;
        if unsafe { IsProcessInJob(process.as_raw_handle(), job, &mut is_member) } == 0 {
            return Err(win_error(
                "read whether the host is in the job it was given",
            ));
        }
        if is_member == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the job given does not hold the host",
            ));
        }
        if job_limits(job)? & JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the job given does not end the host when it closes",
            ));
        }
        let process_id = unsafe { GetProcessId(process.as_raw_handle()) };
        if process_id == 0 {
            return Err(win_error("read the host's process id"));
        }
        Ok(Self {
            job: Some(OwnedHandle(job)),
            process: OwnedHandle(process.into_raw_handle()),
            process_id,
        })
    }
}

/// The Windows job directly around this process, as it bears on a process this one started
/// with [`JobChild::spawn`]: that process is in this job too, and never leaves it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum JobAround {
    /// This process runs in no job.
    None,
    /// A job that does not end its processes when it closes.
    KeepsProcesses,
    /// A job that ends its processes when it closes.
    EndsProcesses,
}

/// The job directly around this process. No API reads the jobs further out.
pub fn job_around() -> io::Result<JobAround> {
    let mut is_in_job = 0;
    if unsafe { IsProcessInJob(GetCurrentProcess(), null_mut(), &mut is_in_job) } == 0 {
        return Err(win_error("read whether this process runs in a job"));
    }
    if is_in_job == 0 {
        return Ok(JobAround::None);
    }
    Ok(
        if immediate_job_limits()? & JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE != 0 {
            JobAround::EndsProcesses
        } else {
            JobAround::KeepsProcesses
        },
    )
}

impl AsRawHandle for JobChild {
    fn as_raw_handle(&self) -> RawHandle {
        self.process.0
    }
}

/// Where [`spawn_breaking_away`] started a process.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum JobPlacement {
    /// Outside the jobs this process runs in, or in no job at all.
    Outside,
    /// In the job directly around this process, which refused breakaway.
    Inside,
}

impl JobPlacement {
    /// What a person needs to know about where the process runs, if anything. Ending a
    /// scheduled task (`schtasks /End`, or its time limit) leaves the processes its action
    /// started running, a host left in the task's job among them (seen on Windows 11).
    pub fn note(self) -> Option<&'static str> {
        match self {
            Self::Outside => None,
            Self::Inside => Some(
                "The background host stays in the job that started this command (for example a \
                 scheduled task's). Ending the task, or its time limit, does not stop it, but \
                 software that ends every process in that job, or in a job around it, does. rdx \
                 host --daemon starts a host outside that job.",
            ),
        }
    }
}

/// Why [`spawn_breaking_away`] started nothing.
#[derive(Debug)]
pub enum BreakawayError {
    /// The job directly around this process refused breakaway and ends its processes when it
    /// closes.
    JobEndsProcesses,
    /// The job directly around this process refused breakaway and its limits could not be read.
    JobUnreadable(io::Error),
    /// Any other failure to start the process.
    Spawn(io::Error),
}

impl fmt::Display for BreakawayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const FIX: &str = "Run rdx host --daemon, or rdx host --detach from a terminal.";
        match self {
            Self::JobEndsProcesses => write!(
                f,
                "This command runs inside a job that does not allow leaving it and would end the \
                 background host with it (for example a scheduled task). {FIX}"
            ),
            Self::JobUnreadable(error) => write!(
                f,
                "This command runs inside a job that does not allow leaving it (for example a \
                 scheduled task), and whether that job would end the background host with it \
                 could not be read ({error}). {FIX}"
            ),
            Self::Spawn(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for BreakawayError {}

/// A program for [`spawn_breaking_away`] to start, with this process's environment and `env`.
pub struct Launch<'a> {
    pub program: &'a Path,
    pub args: &'a [OsString],
    pub env: &'a [(&'a str, &'a str)],
}

/// A process that [`spawn_breaking_away`] started. Dropping it neither waits for nor ends it.
pub struct Started {
    process: OwnedHandle,
}

impl Started {
    /// Its exit code once it exits within `timeout`, or `None` while it runs.
    pub fn wait_timeout(&self, timeout: Duration) -> io::Result<Option<u32>> {
        let milliseconds = timeout.as_millis().min((u32::MAX - 1) as u128) as u32;
        exit_code_within(self.process.0, milliseconds)
    }
}

/// Starts `launch` with `flags` outside the jobs this process runs in, as
/// [`spawn_breaking_away`] tries first, and never inside one: where a job refuses breakaway
/// nothing is started, and the system's error is returned. For a process that must outlive
/// whatever ends the jobs around this one.
pub fn spawn_outside(launch: &Launch<'_>, flags: u32) -> io::Result<(Started, io::PipeReader)> {
    start(launch, flags | CREATE_BREAKAWAY_FROM_JOB)
}

/// Starts `launch` with `flags` outside the jobs this process runs in, so that it outlives
/// them, and returns it with the read end of a pipe that is its standard output. Its standard
/// input and error are the null device. Breakaway works only when every job around this
/// process allows it. When one refuses, the process starts inside the job directly around this
/// one, unless that job ends its processes when it closes or its limits cannot be read. The
/// jobs further out cannot be read.
///
/// The process inherits its standard handles and nothing else: a launcher whose own output is
/// captured through a pipe must see that pipe end when the launcher exits, not when the process
/// it started (a background host) does, and the process must hold nothing of the console or
/// terminal it was started from. Its handles are inheritable only around `CreateProcessW`, but
/// a process that another thread starts in that moment with every inheritable handle (as
/// `std::process::Command` does) also gets a copy of the output pipe: the end of the pipe alone
/// does not say that the process exited.
pub fn spawn_breaking_away(
    launch: &Launch<'_>,
    flags: u32,
) -> Result<(Started, io::PipeReader, JobPlacement), BreakawayError> {
    match start(launch, flags | CREATE_BREAKAWAY_FROM_JOB) {
        Ok((started, output)) => return Ok((started, output, JobPlacement::Outside)),
        Err(error) if error.raw_os_error() != Some(ERROR_ACCESS_DENIED as i32) => {
            return Err(BreakawayError::Spawn(error))
        }
        Err(_) => {}
    }
    let limits = immediate_job_limits().map_err(BreakawayError::JobUnreadable)?;
    if limits & JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE != 0 {
        return Err(BreakawayError::JobEndsProcesses);
    }
    start(launch, flags & !CREATE_BREAKAWAY_FROM_JOB)
        .map(|(started, output)| (started, output, JobPlacement::Inside))
        .map_err(BreakawayError::Spawn)
}

/// Starts `launch` with `flags`, inheriting only its standard handles. A failure to create the
/// process is the system's own error, so that a refused breakaway can be told apart.
fn start(launch: &Launch<'_>, flags: u32) -> io::Result<(Started, io::PipeReader)> {
    let application = wide_nul(launch.program.as_os_str())?;
    let mut line = command_line(launch.program.as_os_str(), launch.args)?;
    let mut environment = environment_block(launch.env)?;
    let (output, standard) = standard_handles()?;
    let raw = standard.each_ref().map(AsRawHandle::as_raw_handle);
    let mut attributes = AttributeList::new(PROC_THREAD_ATTRIBUTE_HANDLE_LIST, Box::new(raw))?;
    let startup = startup_with(&mut attributes, raw);
    let info = create_inheriting(
        &application,
        &mut line,
        flags,
        environment.as_mut(),
        &startup,
        standard,
    )?;
    let _thread = OwnedHandle::new(info.hThread, "receive child thread handle")?;
    let process = OwnedHandle::new(info.hProcess, "receive child process handle")?;
    Ok((Started { process }, output))
}

/// `CreateProcessW` for a process that inherits only `standard`, which `startup` lists. They
/// are made inheritable just before and closed just after, so that a process another thread
/// starts meanwhile with every inheritable handle is least likely to get them. The error is the
/// system's own.
fn create_inheriting(
    application: &[u16],
    line: &mut [u16],
    flags: u32,
    environment: Option<&mut Vec<u16>>,
    startup: &STARTUPINFOEXW,
    standard: [StandardHandle; 3],
) -> io::Result<PROCESS_INFORMATION> {
    make_inheritable(&standard)?;
    let environment = environment.map_or(null_mut(), |block| block.as_mut_ptr().cast());
    let mut info: PROCESS_INFORMATION = unsafe { zeroed() };
    let created = unsafe {
        CreateProcessW(
            application.as_ptr(),
            line.as_mut_ptr(),
            null(),
            null(),
            1,
            flags | EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT,
            environment,
            null(),
            &startup.StartupInfo,
            &mut info,
        )
    };
    if created == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(info)
}

/// Startup information that gives a new process `input`, `output` and `error` as its standard
/// handles, with `attributes`, which must list them as the only handles it inherits.
fn startup_with(
    attributes: &mut AttributeList,
    [input, output, error]: [HANDLE; 3],
) -> STARTUPINFOEXW {
    let mut startup: STARTUPINFOEXW = unsafe { zeroed() };
    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup.StartupInfo.hStdInput = input;
    startup.StartupInfo.hStdOutput = output;
    startup.StartupInfo.hStdError = error;
    startup.lpAttributeList = attributes.as_mut_ptr();
    startup
}

/// The read end of a pipe, and the standard input, output and error of a process to start: the
/// null device, the pipe's write end, and the null device. None of them is inheritable yet.
fn standard_handles() -> io::Result<(io::PipeReader, [StandardHandle; 3])> {
    let null = |is_write: bool| -> io::Result<StandardHandle> {
        let file = OpenOptions::new()
            .read(!is_write)
            .write(is_write)
            .open("NUL")?;
        Ok(file.into())
    };
    let (reader, writer) = io::pipe()?;
    Ok((reader, [null(false)?, writer.into(), null(true)?]))
}

fn make_inheritable(handles: &[StandardHandle]) -> io::Result<()> {
    for handle in handles {
        let raw = handle.as_raw_handle();
        if unsafe { SetHandleInformation(raw, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) } == 0 {
            return Err(win_error("make a standard handle inheritable"));
        }
    }
    Ok(())
}

/// This process's environment with `added` set, in the form `CreateProcessW` takes, or `None`
/// when nothing is added and the process inherits the environment as it is. The names are
/// sorted without regard to case, as Windows documents for environment blocks.
fn environment_block(added: &[(&str, &str)]) -> io::Result<Option<Vec<u16>>> {
    if added.is_empty() {
        return Ok(None);
    }
    let is_added = |name: &OsStr| {
        added
            .iter()
            .any(|(added, _)| name.eq_ignore_ascii_case(added))
    };
    let mut variables: Vec<(OsString, OsString)> = std::env::vars_os()
        .filter(|(name, _)| !is_added(name))
        .chain(
            added
                .iter()
                .map(|(name, value)| ((*name).into(), (*value).into())),
        )
        .collect();
    variables.sort_by_cached_key(|(name, _)| name.to_string_lossy().to_uppercase());
    let mut block = Vec::new();
    for (name, value) in variables {
        let mut entry = name;
        entry.push("=");
        entry.push(value);
        block.extend(wide_nul(&entry)?);
    }
    block.push(0);
    Ok(Some(block))
}

/// The exit code of `process` once it exits within `milliseconds`, or `None`.
fn exit_code_within(process: HANDLE, milliseconds: u32) -> io::Result<Option<u32>> {
    match unsafe { WaitForSingleObject(process, milliseconds) } {
        WAIT_OBJECT_0 => {
            let mut code = 0;
            if unsafe { GetExitCodeProcess(process, &mut code) } == 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(Some(code))
            }
        }
        WAIT_TIMEOUT => Ok(None),
        _ => Err(io::Error::last_os_error()),
    }
}

/// The limit flags of the job directly around this process. Fails when this process is in no
/// job or the limits cannot be read; no API reads the jobs further out.
fn immediate_job_limits() -> io::Result<u32> {
    job_limits(null_mut())
}

/// The limit flags of `job`, or of the job directly around this process for a null handle.
fn job_limits(job: HANDLE) -> io::Result<u32> {
    let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { zeroed() };
    let read = unsafe {
        QueryInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &mut limits as *mut _ as _,
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            null_mut(),
        )
    };
    if read == 0 {
        return Err(win_error("read the job limits"));
    }
    Ok(limits.BasicLimitInformation.LimitFlags)
}

fn wide_nul(value: &OsStr) -> io::Result<Vec<u16>> {
    let mut wide: Vec<_> = value.encode_wide().collect();
    if wide.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "host path contains NUL",
        ));
    }
    wide.push(0);
    Ok(wide)
}

fn win_error(stage: &'static str) -> io::Error {
    let source = io::Error::last_os_error();
    io::Error::new(source.kind(), format!("{stage}: {source}"))
}

fn command_line(executable: &OsStr, args: &[OsString]) -> io::Result<Vec<u16>> {
    let mut line = Vec::new();
    append_argument(&mut line, executable)?;
    for arg in args {
        line.push(b' ' as u16);
        append_argument(&mut line, arg)?;
    }
    line.push(0);
    Ok(line)
}

fn append_argument(line: &mut Vec<u16>, value: &OsStr) -> io::Result<()> {
    let wide: Vec<_> = value.encode_wide().collect();
    if wide.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "host argument contains NUL",
        ));
    }
    line.push(b'"' as u16);
    let mut slashes = 0;
    for unit in wide {
        match unit {
            92 => slashes += 1,
            34 => {
                line.extend(std::iter::repeat_n(b'\\' as u16, slashes * 2 + 1));
                line.push(unit);
                slashes = 0;
            }
            _ => {
                line.extend(std::iter::repeat_n(b'\\' as u16, slashes));
                line.push(unit);
                slashes = 0;
            }
        }
    }
    line.extend(std::iter::repeat_n(b'\\' as u16, slashes * 2));
    line.push(b'"' as u16);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader},
        sync::{mpsc, Mutex},
    };
    use windows_sys::Win32::{
        Foundation::DUPLICATE_SAME_ACCESS,
        System::{
            Console::GetConsoleWindow,
            JobObjects::{
                IsProcessInJob, JOB_OBJECT_LIMIT_BREAKAWAY_OK, JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK,
            },
            Threading::{
                GetCurrentProcess, GetProcessId, OpenProcess, TerminateProcess,
                PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
            },
        },
    };

    #[test]
    fn keeps_a_process_in_the_owned_job_until_stop() {
        let exe = std::env::current_exe().unwrap();
        let mut child = JobChild::spawn(
            &exe,
            &[
                "--exact".into(),
                "windows_job::tests::sleep_child".into(),
                "--ignored".into(),
            ],
            LaunchMode::ConsoleAttached,
        )
        .unwrap();
        assert_ne!(child.process_id(), 0);
        assert_eq!(
            unsafe { GetProcessId(child.as_raw_handle()) },
            child.process_id()
        );
        let mut member = 0;
        assert_ne!(
            unsafe { IsProcessInJob(child.process.0, child.job.as_ref().unwrap().0, &mut member) },
            0
        );
        assert_ne!(member, 0);
        let mut flags = 0;
        assert_ne!(
            unsafe { GetHandleInformation(child.job.as_ref().unwrap().0, &mut flags) },
            0
        );
        assert_eq!(flags & HANDLE_FLAG_INHERIT, 0);
        assert_ne!(
            unsafe { GetHandleInformation(child.process.0, &mut flags) },
            0
        );
        assert_eq!(flags & HANDLE_FLAG_INHERIT, 0);
        assert_eq!(child.wait_timeout(Duration::ZERO).unwrap(), None);
        assert!(child
            .stop_and_wait(Duration::from_secs(5))
            .unwrap()
            .is_some());
    }

    #[test]
    fn observes_normal_exit_and_rejects_unpinned_paths() {
        assert_eq!(
            JobChild::spawn(Path::new("rdx-host.exe"), &[], LaunchMode::ConsoleAttached)
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        let exe = std::env::current_exe().unwrap();
        let child = JobChild::spawn(
            &exe,
            &[
                "--exact".into(),
                "windows_job::tests::exit_child".into(),
                "--ignored".into(),
            ],
            LaunchMode::ConsoleAttached,
        )
        .unwrap();
        assert_eq!(child.wait_timeout(Duration::from_secs(5)).unwrap(), Some(0));
    }

    #[test]
    fn dropping_owner_terminates_child() {
        let exe = std::env::current_exe().unwrap();
        let child = JobChild::spawn(
            &exe,
            &[
                "--exact".into(),
                "windows_job::tests::sleep_child".into(),
                "--ignored".into(),
            ],
            LaunchMode::ConsoleAttached,
        )
        .unwrap();
        let mut observed = null_mut();
        let current = unsafe { GetCurrentProcess() };
        assert_ne!(
            unsafe {
                DuplicateHandle(
                    current,
                    child.process.0,
                    current,
                    &mut observed,
                    0,
                    0,
                    DUPLICATE_SAME_ACCESS,
                )
            },
            0
        );
        let observed = OwnedHandle::new(observed, "duplicate process handle").unwrap();
        drop(child);
        assert_eq!(
            unsafe { WaitForSingleObject(observed.0, 5000) },
            WAIT_OBJECT_0
        );
    }

    fn sleeping_child() -> JobChild {
        let exe = std::env::current_exe().unwrap();
        let args = [
            "--exact".into(),
            "windows_job::tests::sleep_child".into(),
            "--ignored".into(),
        ];
        JobChild::spawn(&exe, &args, LaunchMode::ConsoleAttached).unwrap()
    }

    /// A handle of this process to `child`'s process, as a host's own connection gives it.
    fn process_of(child: &JobChild) -> StandardHandle {
        use std::os::windows::io::FromRawHandle;
        let mut process = null_mut();
        let current = unsafe { GetCurrentProcess() };
        let duplicated = unsafe {
            DuplicateHandle(
                current,
                child.process.0,
                current,
                &mut process,
                0,
                0,
                DUPLICATE_SAME_ACCESS,
            )
        };
        assert_ne!(duplicated, 0);
        unsafe { StandardHandle::from_raw_handle(process) }
    }

    /// The move of a host to the background: the owner that started it gives another process
    /// a handle to its job, and once that process holds the host, the first owner lets go of
    /// it without ending it. The host ends when its last owner closes the job, and a job
    /// that does not hold the host is not taken for it, nor closed.
    #[test]
    fn a_shared_job_keeps_its_child_until_its_last_owner_lets_it_go() {
        use std::os::windows::io::FromRawHandle;
        use windows_sys::Win32::System::Threading::{GetCurrentProcessId, PROCESS_DUP_HANDLE};
        let opened = unsafe { OpenProcess(PROCESS_DUP_HANDLE, 0, GetCurrentProcessId()) };
        assert!(!opened.is_null());
        let this_process = unsafe { StandardHandle::from_raw_handle(opened) };

        let first = sleeping_child();
        let other = sleeping_child();
        let others_job = other.share_job(&this_process).unwrap();
        // SAFETY: `others_job` was duplicated exclusively into this process by `share_job`.
        let refused = unsafe { JobChild::adopt(others_job, process_of(&first)) }
            .err()
            .unwrap();
        assert_eq!(refused.kind(), io::ErrorKind::InvalidData);
        // Left open by the refusal, and this test's to close.
        let others_job = OwnedHandle::new(others_job as usize as HANDLE, "the other job").unwrap();
        drop(others_job);
        drop(other);

        let job = first.share_job(&this_process).unwrap();
        // SAFETY: `job` was duplicated exclusively into this process by `share_job`.
        let adopted = unsafe { JobChild::adopt(job, process_of(&first)) }.unwrap();
        assert_eq!(adopted.process_id(), first.process_id());
        let observed = process_of(&first);
        drop(first);
        assert_eq!(
            adopted.wait_timeout(Duration::from_millis(500)).unwrap(),
            None
        );
        drop(adopted);
        assert_eq!(
            unsafe { WaitForSingleObject(observed.as_raw_handle(), 5000) },
            WAIT_OBJECT_0
        );
    }

    #[test]
    fn adopt_rejects_null_and_invalid_job_handles() {
        let child = sleeping_child();
        // NULL (0) must never reach IsProcessInJob(p, NULL) / QueryInformationJobObject(NULL).
        // SAFETY: 0 and INVALID_HANDLE_VALUE are rejected before adoption and never closed.
        let null_err = unsafe { JobChild::adopt(0, process_of(&child)) }
            .err()
            .expect("null job handle must be refused");
        assert_eq!(null_err.kind(), io::ErrorKind::InvalidData);

        let invalid = INVALID_HANDLE_VALUE as usize as u64;
        let invalid_err = unsafe { JobChild::adopt(invalid, process_of(&child)) }
            .err()
            .expect("INVALID_HANDLE_VALUE must be refused");
        assert_eq!(invalid_err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn quotes_path_and_arguments_for_create_process() {
        let line = command_line(
            OsStr::new(r"C:\RDX Host\rdx-host.exe"),
            &[
                "".into(),
                "two words".into(),
                "quote\"here".into(),
                "trail\\".into(),
            ],
        )
        .unwrap();
        assert_eq!(
            String::from_utf16(&line[..line.len() - 1]).unwrap(),
            r#""C:\RDX Host\rdx-host.exe" "" "two words" "quote\"here" "trail\\""#
        );
    }

    #[test]
    fn no_window_child_runs_without_a_console() {
        let exe = std::env::current_exe().unwrap();
        let child = JobChild::spawn(
            &exe,
            &[
                "--exact".into(),
                "windows_job::tests::child_without_console".into(),
                "--ignored".into(),
            ],
            LaunchMode::NoWindow,
        )
        .unwrap();
        assert_eq!(child.wait_timeout(Duration::from_secs(5)).unwrap(), Some(0));
    }

    #[test]
    #[ignore]
    fn child_without_console() {
        assert!(unsafe { GetConsoleWindow() }.is_null());
    }

    #[test]
    #[ignore]
    fn sleep_child() {
        std::thread::sleep(Duration::from_secs(30));
    }

    #[test]
    #[ignore]
    fn exit_child() {}

    const PROBE: &str = "windows_job::tests::detach_job_probe";
    const PROBE_CHILD: &str = "windows_job::tests::detach_job_probe_child";
    /// How long the probe's sleeper sleeps. The probe hands it over as `rdx host --detach` hands
    /// its owner a setting, so the sleeper's answer shows that the setting arrived.
    const CHILD_SECONDS: &str = "RDX_DETACH_JOB_PROBE_CHILD_S";
    const CHILD_SAYS: &str = "detach-job-probe-child seconds=";
    /// What `rdx host --detach` passes besides breakaway.
    const DETACH_FLAGS: u32 = CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP;

    fn in_job(process: HANDLE, job: HANDLE) -> bool {
        let mut member = 0;
        assert_ne!(unsafe { IsProcessInJob(process, job, &mut member) }, 0);
        member != 0
    }

    /// Starts the probe's sleeper the way `rdx host --detach` starts its owner: its output on a
    /// pipe to this process, and a variable added to its environment.
    fn start_sleeper() -> Result<(Started, io::PipeReader, JobPlacement), BreakawayError> {
        let exe = std::env::current_exe().unwrap();
        let args = ["--exact", PROBE_CHILD, "--ignored", "--nocapture"].map(OsString::from);
        let launch = Launch {
            program: &exe,
            args: &args,
            env: &[(CHILD_SECONDS, "120")],
        };
        spawn_breaking_away(&launch, DETACH_FLAGS)
    }

    /// Where the sleeper runs and how long it says it sleeps, read from its output.
    fn sleeper_fields(sleeper: Option<(Started, io::PipeReader)>) -> String {
        let Some((sleeper, output)) = sleeper else {
            return "child_pid=none child_in_job=na child_seconds=na".into();
        };
        let is_in_job = in_job(sleeper.process.0, null_mut());
        let seconds = BufReader::new(output)
            .lines()
            .map_while(Result::ok)
            .find_map(|line| line.strip_prefix(CHILD_SAYS).map(str::to_owned))
            .unwrap_or_else(|| "none".into());
        format!(
            "child_pid={} child_in_job={} child_seconds={seconds}",
            unsafe { GetProcessId(sleeper.process.0) },
            u8::from(is_in_job)
        )
    }

    /// The job probe, run inside a job (by the tests below, or by the Measure stage inside a
    /// scheduled task): starts a sleeper the way `rdx host --detach` starts its owner and
    /// prints one line saying where it went. It reads the sleeper's first line, but never waits
    /// for it to end.
    #[test]
    #[ignore]
    fn detach_job_probe() {
        if std::env::var_os("RDX_DETACH_JOB_PROBE").as_deref() != Some(OsStr::new("1")) {
            return;
        }
        let current = unsafe { GetCurrentProcess() };
        let is_in_job = in_job(current, null_mut());
        let limits = if is_in_job {
            immediate_job_limits().ok()
        } else {
            None
        };
        let limit = |bit: u32| match limits {
            Some(flags) if flags & bit != 0 => "1",
            Some(_) => "0",
            None => "na",
        };
        let (branch, child) = match start_sleeper() {
            Ok((child, output, JobPlacement::Outside)) => ("outside", Some((child, output))),
            Ok((child, output, JobPlacement::Inside)) => ("inside", Some((child, output))),
            Err(BreakawayError::Spawn(_)) => ("error", None),
            Err(_) => ("refused", None),
        };
        println!(
            "detach-job-probe in_job={} breakaway_ok={} silent_breakaway_ok={} kill_on_close={} \
             branch={branch} {}",
            u8::from(is_in_job),
            limit(JOB_OBJECT_LIMIT_BREAKAWAY_OK),
            limit(JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK),
            limit(JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE),
            sleeper_fields(child),
        );
    }

    /// The probe's sleeper: says how long it sleeps, RDX_DETACH_JOB_PROBE_CHILD_S seconds
    /// (1-300, default 5), then sleeps.
    #[test]
    #[ignore]
    fn detach_job_probe_child() {
        let seconds = std::env::var(CHILD_SECONDS)
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .filter(|seconds| (1..=300).contains(seconds))
            .unwrap_or(5);
        println!("{CHILD_SAYS}{seconds}");
        std::thread::sleep(Duration::from_secs(seconds));
    }

    fn job_with(limits: u32) -> OwnedHandle {
        let job =
            OwnedHandle::new(unsafe { CreateJobObjectW(null(), null()) }, "create job").unwrap();
        assert_ne!(
            unsafe { SetHandleInformation(job.0, HANDLE_FLAG_INHERIT, 0) },
            0
        );
        let mut information: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { zeroed() };
        information.BasicLimitInformation.LimitFlags = limits;
        assert_ne!(
            unsafe {
                SetInformationJobObject(
                    job.0,
                    JobObjectExtendedLimitInformation,
                    &information as *const _ as _,
                    size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
            },
            0
        );
        job
    }

    /// This environment with the probe switched on. The sleeper's duration is not in it: only
    /// the probe's launch can give the sleeper that.
    fn probe_environment() -> Vec<u16> {
        let mut block = Vec::new();
        for (name, value) in std::env::vars_os() {
            if !name.to_string_lossy().starts_with("RDX_DETACH_JOB_PROBE") {
                block.extend(name.encode_wide().chain("=".encode_utf16()));
                block.extend(value.encode_wide().chain(Some(0)));
            }
        }
        block.extend("RDX_DETACH_JOB_PROBE=1".encode_utf16().chain(Some(0)));
        block.push(0);
        block
    }

    /// One probe at a time: each starts with every inheritable handle of this process, which
    /// would include another probe's output pipe and hold it open.
    static PROBES: Mutex<()> = Mutex::new(());

    /// Starts the probe in `job` (nested under any job this test runs in) with its output on a
    /// pipe, as a caller that captures `rdx host --detach` gives it.
    fn start_probe(job: &OwnedHandle, output: &io::PipeWriter) -> OwnedHandle {
        let exe = std::env::current_exe().unwrap();
        let application = wide_nul(exe.as_os_str()).unwrap();
        let args: Vec<OsString> = ["--exact", PROBE, "--ignored", "--nocapture"]
            .map(OsString::from)
            .to_vec();
        let mut line = command_line(exe.as_os_str(), &args).unwrap();
        let mut environment = probe_environment();
        let handle = output.as_raw_handle();
        assert_ne!(
            unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) },
            0
        );
        let mut attributes =
            AttributeList::new(PROC_THREAD_ATTRIBUTE_JOB_LIST, Box::new([job.0])).unwrap();
        let mut startup: STARTUPINFOEXW = unsafe { zeroed() };
        startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        startup.StartupInfo.hStdOutput = handle;
        startup.StartupInfo.hStdError = handle;
        startup.lpAttributeList = attributes.as_mut_ptr();
        let mut info: PROCESS_INFORMATION = unsafe { zeroed() };
        let created = unsafe {
            CreateProcessW(
                application.as_ptr(),
                line.as_mut_ptr(),
                null(),
                null(),
                1,
                EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT | CREATE_NO_WINDOW,
                environment.as_mut_ptr().cast(),
                null(),
                &startup.StartupInfo,
                &mut info,
            )
        };
        assert_ne!(created, 0, "{}", io::Error::last_os_error());
        let _thread = OwnedHandle::new(info.hThread, "probe thread").unwrap();
        OwnedHandle::new(info.hProcess, "probe process").unwrap()
    }

    /// Runs the probe in `job` and returns its line. The probe's output must end when the probe
    /// does: the sleeper it started may hold no copy of it, or a caller capturing
    /// `rdx host --detach` would wait for the background host to stop.
    fn probe_in(job: &OwnedHandle) -> String {
        let _one = PROBES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (reader, writer) = io::pipe().unwrap();
        let probe = start_probe(job, &writer);
        drop(writer);
        let lines = mpsc::channel();
        let sender = lines.0;
        std::thread::spawn(move || {
            for line in BufReader::new(reader).lines().map_while(Result::ok) {
                let _ = sender.send(line);
            }
        });
        assert_eq!(
            unsafe { WaitForSingleObject(probe.0, 60_000) },
            WAIT_OBJECT_0
        );
        let mut text = Vec::new();
        loop {
            match lines.1.recv_timeout(Duration::from_secs(5)) {
                Ok(line) => text.push(line),
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    let _sleeper = text
                        .iter()
                        .find_map(|line| probe_line(line).map(ReportedChild::of));
                    panic!("the probe's output stayed open after it exited: {text:?}");
                }
            }
        }
        let found = text.iter().find_map(|line| probe_line(line));
        found
            .unwrap_or_else(|| panic!("no probe line in: {text:?}"))
            .to_owned()
    }

    fn probe_line(line: &str) -> Option<&str> {
        line.starts_with("detach-job-probe ").then_some(line)
    }

    fn field<'a>(line: &'a str, name: &str) -> &'a str {
        line.split(' ')
            .find_map(|part| part.strip_prefix(name)?.strip_prefix('='))
            .unwrap_or_else(|| panic!("{name} missing from {line}"))
    }

    /// The sleeper the probe reported, which the test ends; `None` when there was none.
    struct ReportedChild(Option<OwnedHandle>);

    impl ReportedChild {
        fn of(line: &str) -> Self {
            let pid = field(line, "child_pid");
            Self((pid != "none").then(|| {
                let access =
                    PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE | PROCESS_SYNCHRONIZE;
                let handle = unsafe { OpenProcess(access, 0, pid.parse().unwrap()) };
                OwnedHandle::new(handle, "open the probe's child").unwrap()
            }))
        }
    }

    impl Drop for ReportedChild {
        fn drop(&mut self) {
            if let Some(child) = &self.0 {
                unsafe { TerminateProcess(child.0, 1) };
                unsafe { WaitForSingleObject(child.0, 5000) };
            }
        }
    }

    #[test]
    fn detach_is_refused_inside_a_job_that_ends_its_processes() {
        let job = job_with(JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE);
        let line = probe_in(&job);
        let child = ReportedChild::of(&line);
        assert_eq!(field(&line, "in_job"), "1");
        assert_eq!(field(&line, "kill_on_close"), "1");
        assert_eq!(field(&line, "branch"), "refused", "{line}");
        assert!(child.0.is_none(), "{line}");
        let message = BreakawayError::JobEndsProcesses.to_string();
        for fact in [
            "job",
            "scheduled task",
            "rdx host --daemon",
            "--detach from a terminal",
        ] {
            assert!(message.contains(fact), "{fact}: {message}");
        }
    }

    #[test]
    fn detach_stays_in_a_job_that_refuses_breakaway_but_keeps_its_processes() {
        let job = job_with(0);
        let line = probe_in(&job);
        let child = ReportedChild::of(&line);
        assert_eq!(field(&line, "kill_on_close"), "0");
        assert_eq!(field(&line, "branch"), "inside", "{line}");
        let handle = child.0.as_ref().expect("a child");
        assert!(in_job(handle.0, job.0), "{line}");
        assert_eq!(field(&line, "child_in_job"), "1");
        assert_eq!(field(&line, "child_seconds"), "120", "{line}");
        let note = JobPlacement::Inside.note().expect("a note");
        for fact in ["job", "scheduled task", "rdx host --daemon"] {
            assert!(note.contains(fact), "{fact}: {note}");
        }
        // Ending a scheduled task, by schtasks /End or its time limit, leaves the processes its
        // action started running (seen on Windows 11).
        assert!(
            note.contains("Ending the task, or its time limit, does not stop it"),
            "{note}"
        );
        assert_eq!(JobPlacement::Outside.note(), None);
    }

    /// Breakaway works only when every job around the process allows it, and only the
    /// immediate job can be read, so this test first checks the jobs it runs in itself.
    #[test]
    fn detach_leaves_a_job_that_allows_breakaway() {
        let exe = std::env::current_exe().unwrap();
        let args = ["--exact", PROBE_CHILD, "--ignored"].map(OsString::from);
        let launch = Launch {
            program: &exe,
            args: &args,
            env: &[],
        };
        match start(&launch, CREATE_BREAKAWAY_FROM_JOB | CREATE_NO_WINDOW) {
            Ok((sleeper, _output)) => {
                unsafe { TerminateProcess(sleeper.process.0, 1) };
                let ended = sleeper.wait_timeout(Duration::from_secs(5)).unwrap();
                assert!(ended.is_some(), "the sleeper outlived its termination");
            }
            Err(error) if error.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) => {
                println!(
                    "skipped: a job this test runs in forbids breakaway (under cargo, its \
                     kill-on-close job; run the test executable directly to check this case)"
                );
                return;
            }
            Err(error) => panic!("starting a sleeper with breakaway: {error}"),
        }
        let job = job_with(JOB_OBJECT_LIMIT_BREAKAWAY_OK | JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE);
        let line = probe_in(&job);
        let child = ReportedChild::of(&line);
        assert_eq!(field(&line, "breakaway_ok"), "1");
        assert_eq!(field(&line, "branch"), "outside", "{line}");
        let handle = child.0.as_ref().expect("a child");
        assert!(!in_job(handle.0, job.0), "{line}");
        assert_eq!(field(&line, "child_seconds"), "120", "{line}");
    }
}
