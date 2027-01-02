use crate::{
    input_time,
    wire::{self, Packet, Receiver},
    BgraFrame, CaptureError, CaptureOptions, Geometry,
};
use std::{
    env, fs,
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, OwnedFd, RawFd},
        unix::{fs::MetadataExt, net::UnixStream, process::CommandExt},
    },
    path::PathBuf,
    process::{Child, Command, ExitCode, Stdio},
    time::{Duration, Instant},
};

const WORKER: &str = "__rdx-x11-capture-worker-v1";
const WORKER_AS_LIMIT: libc::rlim_t = 2 * 1024 * 1024 * 1024;
const WORKER_NOFILE_LIMIT: libc::rlim_t = 64;
const START_TIMEOUT: Duration = Duration::from_secs(2);
const FRAME_TIMEOUT: Duration = Duration::from_secs(1);
const KILL_DELAY: Duration = Duration::from_millis(200);
const REAP_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureOutcome {
    Stopped,
    Failed(CaptureError),
    CleanupUncertain,
}

#[derive(Debug)]
pub enum CaptureEvent {
    Pending,
    Frame(BgraFrame),
    Invalidated,
    CleanupUncertain,
    Finished(CaptureOutcome),
}

#[derive(Debug)]
enum State {
    Starting(Instant),
    Idle(Instant),
    Reading(Instant),
    Stopping {
        since: Instant,
        killed: bool,
        outcome: CaptureOutcome,
    },
    Reaped(CaptureOutcome),
}

/// A verified capture observation with weak liveness and a revocation reader.
/// Dropping a binding does not stop or reap its capture owner.
pub struct CaptureBinding {
    pub(crate) observation: crate::server::Observation,
    pub(crate) generation: u64,
    pub(crate) display: String,
    pub(crate) authority: Option<PathBuf>,
    pub(crate) alive: std::rc::Weak<std::cell::Cell<bool>>,
    pub(crate) revocation: UnixStream,
}
impl CaptureBinding {
    pub fn is_live(&self) -> bool {
        self.alive.upgrade().is_some_and(|alive| alive.get())
    }
    pub fn generation(&self) -> u64 {
        self.generation
    }
}

/// Owns one local X11 worker. Explicit close can retain uncertain cleanup.
/// Drop kills and waits for that child, which can block on an unkillable kernel task.
/// The owner stays on its creating thread so Linux parent-death signaling covers that lifetime.
pub struct X11Capture {
    child: Child,
    display: String,
    authority: Option<PathBuf>,
    alive: std::rc::Rc<std::cell::Cell<bool>>,
    revoke: Option<UnixStream>,
    revocation_reader: UnixStream,
    channel: Option<UnixStream>,
    state: State,
    receiver: Receiver,
    max_fps: u8,
    effective_fps: u8,
    interval: Duration,
    force_next_frame: bool,
    in_flight_forced: bool,
    generation: u64,
    geometry: Option<Geometry>,
    last_timestamp: u64,
    frame_requested_at: Option<Duration>,
    creating_thread: std::marker::PhantomData<std::rc::Rc<()>>,
}

fn local_display(display: &str) -> bool {
    let number = display
        .strip_prefix("unix:")
        .or_else(|| display.strip_prefix(':'));
    let Some(number) = number else {
        return false;
    };
    if number.is_empty() || number.len() > 16 {
        return false;
    }
    let mut parts = number.split('.');
    let valid_number = |value: &str| {
        !value.is_empty()
            && value.bytes().all(|c| c.is_ascii_digit())
            && value.parse::<u16>().is_ok()
    };
    valid_number(parts.next().unwrap())
        && parts.next().is_none_or(valid_number)
        && parts.next().is_none()
}

pub(crate) fn environment() -> Result<(String, Option<PathBuf>), CaptureError> {
    if env::var_os("WAYLAND_DISPLAY").is_some()
        || env::var("XDG_SESSION_TYPE").is_ok_and(|value| value.eq_ignore_ascii_case("wayland"))
    {
        return Err(CaptureError::Environment);
    }
    let display = env::var("DISPLAY").map_err(|_| CaptureError::Environment)?;
    if !local_display(&display) {
        return Err(CaptureError::Environment);
    }
    let authority = match env::var_os("XAUTHORITY") {
        Some(value) => Some(PathBuf::from(value)),
        None => env::var_os("HOME").map(|home| PathBuf::from(home).join(".Xauthority")),
    };
    let authority = match authority {
        Some(path) => match fs::metadata(&path) {
            Ok(metadata) => {
                if !path.is_absolute()
                    || !metadata.is_file()
                    || metadata.len() > 1024 * 1024
                    || metadata.uid() != unsafe { libc::geteuid() }
                    || metadata.mode() & 0o022 != 0
                {
                    return Err(CaptureError::Environment);
                }
                Some(fs::canonicalize(path).map_err(|_| CaptureError::Environment)?)
            }
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    && env::var_os("XAUTHORITY").is_none() =>
            {
                None
            }
            Err(_) => return Err(CaptureError::Environment),
        },
        None => None,
    };
    Ok((display, authority))
}

fn descriptor_record(bytes: &[u8]) -> io::Result<(usize, Option<i32>)> {
    let invalid = || io::Error::from_raw_os_error(libc::EIO);
    if bytes.len() < 20 {
        return Err(invalid());
    }
    let length = usize::from(u16::from_ne_bytes([bytes[16], bytes[17]]));
    if !(20..=bytes.len()).contains(&length) {
        return Err(invalid());
    }
    let name = &bytes[19..length];
    let end = name
        .iter()
        .position(|byte| *byte == 0)
        .ok_or_else(invalid)?;
    let name = &name[..end];
    if matches!(name, b"." | b"..") {
        return Ok((length, None));
    }
    if name.is_empty() {
        return Err(invalid());
    }
    let mut descriptor = 0_i32;
    for byte in name {
        if !byte.is_ascii_digit() {
            return Err(invalid());
        }
        descriptor = descriptor
            .checked_mul(10)
            .and_then(|value| value.checked_add(i32::from(byte - b'0')))
            .ok_or_else(invalid)?;
    }
    Ok((length, Some(descriptor)))
}

fn close_range_should_fallback(raw_errno: Option<i32>) -> bool {
    matches!(raw_errno, Some(libc::ENOSYS | libc::EINVAL | libc::EPERM))
}

fn clamp_rlimit(desired: libc::rlim_t, current_max: libc::rlim_t) -> libc::rlim_t {
    if current_max == libc::RLIM_INFINITY {
        desired
    } else {
        desired.min(current_max)
    }
}

pub(crate) fn apply_worker_rlimits() -> io::Result<()> {
    for (resource, desired) in [
        (libc::RLIMIT_AS, WORKER_AS_LIMIT),
        (libc::RLIMIT_CORE, 0),
        (libc::RLIMIT_NOFILE, WORKER_NOFILE_LIMIT),
    ] {
        let mut current = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        if unsafe { libc::getrlimit(resource, &mut current) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let max = clamp_rlimit(desired, current.rlim_max);
        let limit = libc::rlimit {
            rlim_cur: desired.min(max),
            rlim_max: max,
        };
        if unsafe { libc::setrlimit(resource, &limit) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

pub(crate) fn mark_inherited_descriptors() -> io::Result<()> {
    unsafe {
        if libc::syscall(
            libc::SYS_close_range,
            3_u32,
            u32::MAX,
            libc::CLOSE_RANGE_CLOEXEC,
        ) == 0
        {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if !close_range_should_fallback(error.raw_os_error()) {
            return Err(error);
        }
        let directory = libc::open(
            c"/proc/self/fd".as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        );
        if directory < 0 {
            return Err(io::Error::last_os_error());
        }
        // Raw directory reads avoid allocation after fork and include fds above the lowered limit.
        let result = (|| {
            let mut bytes = [0_u8; 4096];
            loop {
                let count = libc::syscall(
                    libc::SYS_getdents64,
                    directory,
                    bytes.as_mut_ptr(),
                    bytes.len(),
                );
                if count < 0 {
                    return Err(io::Error::last_os_error());
                }
                if count == 0 {
                    return Ok(());
                }
                if count as usize > bytes.len() {
                    return Err(io::Error::from_raw_os_error(libc::EIO));
                }
                let mut remaining = &bytes[..count as usize];
                while !remaining.is_empty() {
                    let (length, descriptor) = descriptor_record(remaining)?;
                    if let Some(descriptor) = descriptor.filter(|descriptor| *descriptor > 2) {
                        let flags = libc::fcntl(descriptor, libc::F_GETFD);
                        if flags < 0
                            || libc::fcntl(descriptor, libc::F_SETFD, flags | libc::FD_CLOEXEC) < 0
                        {
                            return Err(io::Error::last_os_error());
                        }
                    }
                    remaining = &remaining[length..];
                }
            }
        })();
        libc::close(directory);
        result
    }
}

impl X11Capture {
    pub fn start(options: CaptureOptions) -> Result<Self, CaptureError> {
        let (display, authority) = environment()?;
        let executable = env::current_exe().map_err(|_| CaptureError::Io)?;
        let (revoke, revocation_reader) = UnixStream::pair().map_err(|_| CaptureError::Io)?;
        revocation_reader
            .set_nonblocking(true)
            .map_err(|_| CaptureError::Io)?;
        let (channel, worker) = UnixStream::pair().map_err(|_| CaptureError::Io)?;
        channel
            .set_nonblocking(true)
            .map_err(|_| CaptureError::Io)?;
        let output = worker.try_clone().map_err(|_| CaptureError::Io)?;
        let generation = monotonic_ns()?;
        let mut command = Command::new(executable);
        command
            .arg(WORKER)
            .env_clear()
            .env("DISPLAY", &display)
            .stdin(Stdio::from(OwnedFd::from(worker)))
            .stdout(Stdio::from(OwnedFd::from(output)))
            .stderr(Stdio::null());
        if let Some(authority) = &authority {
            command.env("XAUTHORITY", authority);
        }
        let parent_pid = unsafe { libc::getpid() };
        unsafe {
            command.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0
                    || libc::getppid() != parent_pid
                {
                    return Err(io::Error::from_raw_os_error(libc::ECHILD));
                }
                // Mark inherited descriptors CLOEXEC before lowering RLIMIT_NOFILE so the
                // `/proc/self/fd` fallback does not hit EMFILE when the parent holds >= 64 fds.
                mark_inherited_descriptors()?;
                apply_worker_rlimits()
            });
        }
        let child = command.spawn().map_err(|_| CaptureError::Io)?;
        let initial_fps = options
            .frames_per_second
            .min(crate::DEFAULT_FRAMES_PER_SECOND);
        Ok(Self {
            child,
            display,
            authority,
            alive: std::rc::Rc::new(std::cell::Cell::new(true)),
            revoke: Some(revoke),
            revocation_reader,
            channel: Some(channel),
            state: State::Starting(Instant::now()),
            receiver: Receiver::new(),
            max_fps: options.frames_per_second,
            effective_fps: initial_fps,
            interval: Duration::from_secs_f64(1.0 / f64::from(initial_fps)),
            force_next_frame: false,
            in_flight_forced: false,
            generation,
            geometry: None,
            last_timestamp: 0,
            frame_requested_at: None,
            creating_thread: std::marker::PhantomData,
        })
    }

    pub fn input_binding(&self, frame: &BgraFrame) -> Result<CaptureBinding, CaptureError> {
        if !self.alive.get()
            || !matches!(self.state, State::Idle(_) | State::Reading(_))
            || frame.generation != self.generation
            || self.geometry != Some(frame.observation.geometry)
        {
            return Err(CaptureError::Invalidated);
        }
        Ok(CaptureBinding {
            observation: frame.observation,
            generation: self.generation,
            display: self.display.clone(),
            authority: self.authority.clone(),
            alive: std::rc::Rc::downgrade(&self.alive),
            revocation: self
                .revocation_reader
                .try_clone()
                .map_err(|_| CaptureError::Io)?,
        })
    }

    pub fn child_id(&self) -> u32 {
        self.child.id()
    }

    pub fn is_reaped(&self) -> bool {
        matches!(self.state, State::Reaped(_))
    }

    pub(crate) fn frame_requested_at(&self) -> Option<Duration> {
        self.frame_requested_at
    }

    pub(crate) fn channel_fd(&self) -> Option<RawFd> {
        self.channel.as_ref().map(AsRawFd::as_raw_fd)
    }

    pub(crate) fn effective_fps(&self) -> u8 {
        self.effective_fps
    }

    pub(crate) fn request_refresh(&mut self) {
        self.force_next_frame = true;
        if matches!(self.state, State::Idle(_)) {
            self.state = State::Idle(Instant::now());
        }
    }

    pub(crate) fn next_deadline(&self) -> Option<Instant> {
        match self.state {
            State::Starting(start) => Some(start + START_TIMEOUT),
            State::Idle(next) => Some(next),
            State::Reading(start) => Some(start + FRAME_TIMEOUT),
            State::Stopping { since, killed, .. } => {
                if !killed {
                    Some(since + KILL_DELAY)
                } else {
                    Some(since + REAP_TIMEOUT)
                }
            }
            State::Reaped(_) => None,
        }
    }

    fn stop_with(&mut self, outcome: CaptureOutcome) {
        if matches!(self.state, State::Stopping { .. } | State::Reaped(_)) {
            return;
        }
        self.alive.set(false);
        self.revoke.take();
        self.channel.take();
        self.receiver = Receiver::new();
        self.geometry = None;
        self.frame_requested_at = None;
        self.in_flight_forced = false;
        unsafe {
            libc::kill(self.child.id() as libc::pid_t, libc::SIGTERM);
        }
        self.state = State::Stopping {
            since: Instant::now(),
            killed: false,
            outcome,
        };
    }

    pub fn request_stop(&mut self) {
        self.stop_with(CaptureOutcome::Stopped);
    }

    /// Retains ownership when the deadline expires. Continue polling or call close again.
    /// Dropping an unreaped owner synchronously waits and cannot promise this deadline.
    pub fn close(&mut self, timeout: Duration) -> CaptureOutcome {
        self.request_stop();
        let start = Instant::now();
        loop {
            if let CaptureEvent::Finished(outcome) = self.poll() {
                if self.is_reaped() {
                    return outcome;
                }
            }
            if start.elapsed() >= timeout {
                return CaptureOutcome::CleanupUncertain;
            }
            std::thread::sleep(
                Duration::from_millis(1).min(timeout.saturating_sub(start.elapsed())),
            );
        }
    }

    pub fn poll(&mut self) -> CaptureEvent {
        if let State::Reaped(outcome) = self.state {
            return CaptureEvent::Finished(outcome);
        }
        if let State::Stopping {
            since,
            killed,
            outcome,
        } = &mut self.state
        {
            if let Ok(Some(_)) = self.child.try_wait() {
                let outcome = *outcome;
                self.state = State::Reaped(outcome);
                return CaptureEvent::Finished(outcome);
            }
            if !*killed && since.elapsed() >= KILL_DELAY {
                let _ = self.child.kill();
                *killed = true;
            }
            return if since.elapsed() >= REAP_TIMEOUT {
                CaptureEvent::CleanupUncertain
            } else {
                CaptureEvent::Pending
            };
        }
        let expired = match self.state {
            State::Starting(start) => start.elapsed() >= START_TIMEOUT,
            State::Reading(start) => start.elapsed() >= FRAME_TIMEOUT,
            _ => false,
        };
        if expired {
            self.stop_with(CaptureOutcome::Failed(CaptureError::Timeout));
            return CaptureEvent::Invalidated;
        }
        if let State::Idle(next) = self.state {
            if Instant::now() < next {
                return CaptureEvent::Pending;
            }
            let requested_at = match input_time() {
                Ok(value) => value,
                Err(_) => {
                    self.stop_with(CaptureOutcome::Failed(CaptureError::Io));
                    return CaptureEvent::Invalidated;
                }
            };
            let forced = self.force_next_frame;
            let request = if forced { 2 } else { 1 };
            match self.channel.as_mut().unwrap().write(&[request]) {
                Ok(1) => {
                    self.state = State::Reading(Instant::now());
                    self.frame_requested_at = Some(requested_at);
                    self.in_flight_forced = forced;
                    if forced {
                        self.force_next_frame = false;
                    }
                    self.receiver = Receiver::new();
                }
                Err(error)
                    if error.kind() == io::ErrorKind::WouldBlock
                        || error.kind() == io::ErrorKind::Interrupted =>
                {
                    return CaptureEvent::Pending
                }
                _ => {
                    self.stop_with(CaptureOutcome::Failed(CaptureError::Io));
                    return CaptureEvent::Invalidated;
                }
            }
        }
        match self.receiver.poll(self.channel.as_mut().unwrap()) {
            Ok(None) => CaptureEvent::Pending,
            Ok(Some(Packet::Ready(refresh_hz))) if matches!(self.state, State::Starting(_)) => {
                let fps = if refresh_hz > 0 {
                    refresh_hz.clamp(1, self.max_fps)
                } else {
                    self.max_fps.min(crate::DEFAULT_FRAMES_PER_SECOND)
                };
                self.effective_fps = fps;
                self.interval = Duration::from_secs_f64(1.0 / f64::from(fps));
                self.state = State::Idle(Instant::now());
                CaptureEvent::Pending
            }
            Ok(Some(Packet::Unchanged)) if matches!(self.state, State::Reading(_)) => {
                self.in_flight_forced = false;
                let next = if self.force_next_frame {
                    Instant::now()
                } else {
                    Instant::now() + self.interval
                };
                self.state = State::Idle(next);
                CaptureEvent::Pending
            }
            Ok(Some(Packet::Frame(mut frame))) if matches!(self.state, State::Reading(_)) => {
                let was_forced = std::mem::replace(&mut self.in_flight_forced, false);
                if self
                    .geometry
                    .is_some_and(|geometry| geometry != frame.observation.geometry)
                    || (frame.pixels_omitted && (self.geometry.is_none() || was_forced))
                    || frame.timestamp_us <= self.last_timestamp
                    || self.frame_requested_at.is_none()
                {
                    self.stop_with(CaptureOutcome::Failed(CaptureError::Protocol));
                    return CaptureEvent::Invalidated;
                }
                self.geometry = Some(frame.observation.geometry);
                self.last_timestamp = frame.timestamp_us;
                frame.generation = self.generation;
                let next = if self.force_next_frame {
                    Instant::now()
                } else {
                    Instant::now() + self.interval
                };
                self.state = State::Idle(next);
                CaptureEvent::Frame(frame)
            }
            result => {
                let error = match result {
                    Err(error) | Ok(Some(Packet::Failed(error))) => error,
                    _ => CaptureError::Protocol,
                };
                self.stop_with(CaptureOutcome::Failed(error));
                CaptureEvent::Invalidated
            }
        }
    }
}

/// How often [`snapshot`] looks at its worker while it waits for the frame.
const SNAPSHOT_POLL: Duration = Duration::from_millis(5);

/// One frame of the display, for a still picture: a worker of its own is started, its first
/// frame taken, and it is stopped and reaped before this returns, so no child outlives the
/// question. Waits at most `limit` for the frame, then up to the reap bound for the worker to
/// end; a worker that ends later is waited for, as dropping an owner always does. Blocks the
/// calling thread, which must not be a session's.
pub fn snapshot(limit: Duration) -> Result<BgraFrame, CaptureError> {
    let mut capture = X11Capture::start(CaptureOptions::default())?;
    let started = Instant::now();
    let taken = loop {
        match capture.poll() {
            CaptureEvent::Frame(frame) => break Ok(frame),
            CaptureEvent::Pending if started.elapsed() < limit => std::thread::sleep(SNAPSHOT_POLL),
            CaptureEvent::Pending => break Err(CaptureError::Timeout),
            // The owner stopped its worker itself; its outcome below says why.
            CaptureEvent::Invalidated
            | CaptureEvent::CleanupUncertain
            | CaptureEvent::Finished(_) => break Err(CaptureError::Protocol),
        }
    };
    let outcome = capture.close(REAP_TIMEOUT);
    match (taken, outcome) {
        (Ok(frame), CaptureOutcome::Stopped) => Ok(frame),
        (_, CaptureOutcome::Failed(error)) => Err(error),
        (Err(error), _) => Err(error),
        (Ok(_), CaptureOutcome::CleanupUncertain) => Err(CaptureError::Io),
    }
}

impl Drop for X11Capture {
    fn drop(&mut self) {
        self.alive.set(false);
        self.revoke.take();
        if !self.is_reaped() {
            self.channel.take();
            let _ = self.child.kill();
            // Reaping an unkillable kernel task has no user-space deadline.
            let _ = self.child.wait();
        }
    }
}

pub(crate) fn monotonic_ns() -> Result<u64, CaptureError> {
    let mut value = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut value) } != 0
        || value.tv_sec < 0
        || !(0..1_000_000_000).contains(&value.tv_nsec)
    {
        return Err(CaptureError::Io);
    }
    (value.tv_sec as u64)
        .checked_mul(1_000_000_000)
        .and_then(|seconds| seconds.checked_add(value.tv_nsec as u64))
        .ok_or(CaptureError::Io)
}

pub fn dispatch_worker() -> Option<ExitCode> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    if let Some(result) = crate::input::dispatch(&args) {
        return Some(result);
    }
    if args.first().is_none_or(|arg| arg != WORKER) {
        return None;
    }
    if args.len() != 1 {
        return Some(ExitCode::from(2));
    }
    let valid_channel = unsafe {
        let mut input: libc::stat = std::mem::zeroed();
        let mut output: libc::stat = std::mem::zeroed();
        libc::fstat(0, &mut input) == 0
            && libc::fstat(1, &mut output) == 0
            && input.st_mode & libc::S_IFMT == libc::S_IFSOCK
            && input.st_dev == output.st_dev
            && input.st_ino == output.st_ino
    };
    if !valid_channel {
        return Some(ExitCode::from(2));
    }
    let mut output = io::stdout().lock();
    let result = (|| {
        let (display, _) = environment()?;
        let mut capture = crate::x11::Capture::connect(&display)?;
        wire::send(&mut output, &Packet::Ready(capture.refresh_hz()))?;
        let mut input = io::stdin().lock();
        loop {
            let mut request = [0];
            match input.read_exact(&mut request) {
                Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
                Err(_) => return Err(CaptureError::Io),
                Ok(()) if request == [1] || request == [2] => {
                    let packet = match capture.frame(request == [2])? {
                        Some(frame) => Packet::Frame(frame),
                        None => Packet::Unchanged,
                    };
                    wire::send(&mut output, &packet)?;
                }
                Ok(()) => return Err(CaptureError::Protocol),
            }
        }
    })();
    Some(match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let _ = wire::send(&mut output, &Packet::Failed(error));
            ExitCode::FAILURE
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn local_display_admission_rejects_remote_transports_and_ambiguity() {
        for display in [":0", ":12.1", "unix:32", "unix:1.0"] {
            assert!(local_display(display));
        }
        for display in [
            "",
            "localhost:0",
            "example.test:1",
            "tcp/localhost:0",
            "unix/:0",
            ":",
            ":1.",
            ":1.2.3",
            ":-1",
            ":65536",
            ":0\n",
        ] {
            assert!(!local_display(display), "{display}");
        }
    }

    fn sleeping_owner(state: State) -> X11Capture {
        let child = Command::new("/bin/sleep")
            .arg("10")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let (channel, _peer) = UnixStream::pair().unwrap();
        channel.set_nonblocking(true).unwrap();
        let (revoke, revocation_reader) = UnixStream::pair().unwrap();
        X11Capture {
            child,
            display: ":0".to_owned(),
            authority: None,
            alive: std::rc::Rc::new(std::cell::Cell::new(true)),
            revoke: Some(revoke),
            revocation_reader,
            channel: Some(channel),
            state,
            receiver: Receiver::new(),
            max_fps: crate::DEFAULT_FRAMES_PER_SECOND,
            effective_fps: crate::DEFAULT_FRAMES_PER_SECOND,
            interval: Duration::from_millis(16),
            force_next_frame: false,
            in_flight_forced: false,
            generation: 1,
            geometry: None,
            last_timestamp: 0,
            frame_requested_at: None,
            creating_thread: std::marker::PhantomData,
        }
    }

    #[test]
    fn successful_request_records_boot_time_before_frame_response() {
        let mut owner = sleeping_owner(State::Idle(Instant::now()));
        let (channel, mut peer) = UnixStream::pair().unwrap();
        channel.set_nonblocking(true).unwrap();
        owner.channel = Some(channel);
        let before = input_time().unwrap();
        assert!(matches!(owner.poll(), CaptureEvent::Pending));
        let after = input_time().unwrap();
        let requested = owner.frame_requested_at().unwrap();
        assert!(before <= requested && requested <= after);
        let mut request = [0];
        peer.read_exact(&mut request).unwrap();
        assert_eq!(request, [1]);
        owner.close(Duration::from_secs(1));
    }

    #[test]
    fn timeout_stops_publication_and_reaps_exact_child() {
        let mut owner = sleeping_owner(State::Reading(Instant::now() - FRAME_TIMEOUT));
        assert!(matches!(owner.poll(), CaptureEvent::Invalidated));
        assert_eq!(
            owner.close(Duration::from_secs(1)),
            CaptureOutcome::Failed(CaptureError::Timeout)
        );
        assert!(owner.is_reaped());
        assert!(matches!(owner.poll(), CaptureEvent::Finished(_)));
    }

    #[test]
    fn cancellation_and_repeated_close_do_not_lose_child_ownership() {
        let mut owner = sleeping_owner(State::Starting(Instant::now()));
        let result = owner.close(Duration::ZERO);
        assert!(matches!(
            result,
            CaptureOutcome::Stopped | CaptureOutcome::CleanupUncertain
        ));
        assert_eq!(owner.close(Duration::from_secs(1)), CaptureOutcome::Stopped);
        assert_eq!(owner.close(Duration::ZERO), CaptureOutcome::Stopped);
        assert!(owner.is_reaped());
    }

    #[test]
    fn drop_reaps_starting_child() {
        let owner = sleeping_owner(State::Starting(Instant::now()));
        let pid = owner.child_id() as libc::pid_t;
        drop(owner);
        let mut status = 0;
        assert_eq!(
            unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) },
            -1
        );
        assert_eq!(
            io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );
    }

    #[test]
    fn descriptor_records_preserve_high_fds_and_reject_malformed_names() {
        fn record(name: &[u8]) -> Vec<u8> {
            let mut bytes = vec![0; 19 + name.len() + 1];
            let length = bytes.len() as u16;
            bytes[16..18].copy_from_slice(&length.to_ne_bytes());
            bytes[19..19 + name.len()].copy_from_slice(name);
            bytes
        }
        assert_eq!(descriptor_record(&record(b"300")).unwrap().1, Some(300));
        assert_eq!(
            descriptor_record(&record(b"2147483647")).unwrap().1,
            Some(i32::MAX)
        );
        assert_eq!(descriptor_record(&record(b".")).unwrap().1, None);
        assert_eq!(descriptor_record(&record(b"..")).unwrap().1, None);
        for name in [b"".as_slice(), b"-1", b"abc", b"2147483648"] {
            assert!(descriptor_record(&record(name)).is_err());
        }
        let mut truncated = record(b"300");
        truncated.pop();
        assert!(descriptor_record(&truncated).is_err());
        let mut missing_null = record(b"300");
        *missing_null.last_mut().unwrap() = b'1';
        assert!(descriptor_record(&missing_null).is_err());
        let mut invalid_length = record(b"300");
        invalid_length[16..18].copy_from_slice(&0_u16.to_ne_bytes());
        assert!(descriptor_record(&invalid_length).is_err());
    }

    #[test]
    fn worker_rlimit_clamping_and_close_range_fallback_handle_constrained_environments() {
        assert_eq!(clamp_rlimit(64, libc::RLIM_INFINITY), 64);
        assert_eq!(clamp_rlimit(64, 1024), 64);
        assert_eq!(clamp_rlimit(64, 32), 32);
        assert_eq!(
            clamp_rlimit(WORKER_AS_LIMIT, 512 * 1024 * 1024),
            512 * 1024 * 1024
        );

        assert!(close_range_should_fallback(Some(libc::ENOSYS)));
        assert!(close_range_should_fallback(Some(libc::EINVAL)));
        assert!(close_range_should_fallback(Some(libc::EPERM)));
        assert!(!close_range_should_fallback(Some(libc::EBADF)));
        assert!(!close_range_should_fallback(None));

        // Spawn a worker with > 64 open FDs in the parent; running mark_inherited_descriptors
        // before lowering RLIMIT_NOFILE must succeed without EMFILE or EPERM.
        let mut kept_fds = Vec::new();
        for _ in 0..72 {
            let (a, _b) = UnixStream::pair().unwrap();
            kept_fds.push(a);
        }
        let mut command = Command::new("/bin/sleep");
        command
            .arg("0")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        unsafe {
            command.pre_exec(|| {
                mark_inherited_descriptors()?;
                apply_worker_rlimits()
            });
        }
        let status = command.status().unwrap();
        assert!(status.success());
        drop(kept_fds);
    }
}
