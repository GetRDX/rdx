//! Running tmux: argv only, never a shell; `TMUX` and `TMUX_PANE` removed so an inherited
//! pane never chooses the server; stdout and stderr bounded; every command timed out.

use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::error::HelperError;

/// One command's stdout, beyond which the command fails as `tmux_output_too_large`.
const MAX_STDOUT_BYTES: usize = 8 * 1024 * 1024;
/// One command's stderr that is kept; the rest is read and dropped.
const MAX_STDERR_BYTES: usize = 64 * 1024;

/// What a finished tmux command printed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub success: bool,
}

/// The tmux program and how long one command may take.
#[derive(Debug, Clone)]
pub struct Tmux {
    program: PathBuf,
    timeout: Duration,
}

impl Tmux {
    pub fn new(program: PathBuf, timeout: Duration) -> Self {
        Self { program, timeout }
    }

    /// `tmux -V`.
    pub fn version_output(&self) -> Result<Vec<u8>, HelperError> {
        Ok(self.run(&["-V"], true)?.stdout)
    }

    /// A command that tmux sends to the default server, without reading any configuration.
    pub fn on_default_server(&self, args: &[&str]) -> Result<CommandOutput, HelperError> {
        let mut full = vec!["-f", "/dev/null"];
        full.extend_from_slice(args);
        self.run(&full, true)
    }

    /// A command on the server at `socket`, without reading any configuration. A command
    /// tmux refuses fails as `tmux_command_failed` unless `allow_failure`.
    pub fn on_socket(
        &self,
        socket: &str,
        args: &[&str],
        allow_failure: bool,
    ) -> Result<CommandOutput, HelperError> {
        let mut full = vec!["-S", socket, "-f", "/dev/null"];
        full.extend_from_slice(args);
        self.run(&full, allow_failure)
    }

    fn run(&self, args: &[&str], allow_failure: bool) -> Result<CommandOutput, HelperError> {
        let mut command = Command::new(&self.program);
        command
            .args(args)
            .env_remove("TMUX")
            .env_remove("TMUX_PANE")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let output = run_bounded(command, self.timeout)?;
        if !output.success && !allow_failure {
            return Err(HelperError::new(
                "tmux_command_failed",
                "tmux rejected the command",
            ));
        }
        Ok(output)
    }
}

fn set_nonblocking(fd: libc::c_int) -> Result<(), HelperError> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(HelperError::new(
            "tmux_spawn_failed",
            "tmux could not be started",
        ));
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } != 0 {
        return Err(HelperError::new(
            "tmux_spawn_failed",
            "tmux could not be started",
        ));
    }
    Ok(())
}

struct PipeCollector<R> {
    pipe: Option<R>,
    kept: Vec<u8>,
    limit: usize,
    overflowed: bool,
}

impl<R: Read + AsRawFd> PipeCollector<R> {
    fn new(pipe: Option<R>, limit: usize) -> Result<Self, HelperError> {
        if let Some(pipe) = &pipe {
            set_nonblocking(pipe.as_raw_fd())?;
        }
        Ok(Self {
            pipe,
            kept: Vec::new(),
            limit,
            overflowed: false,
        })
    }

    fn fd(&self) -> Option<libc::c_int> {
        self.pipe.as_ref().map(AsRawFd::as_raw_fd)
    }

    fn drain(&mut self, buffer: &mut [u8]) {
        let Some(pipe) = self.pipe.as_mut() else {
            return;
        };
        loop {
            match pipe.read(buffer) {
                Ok(0) => {
                    self.pipe = None;
                    return;
                }
                Ok(read) => {
                    let room = self.limit - self.kept.len();
                    self.kept.extend_from_slice(&buffer[..read.min(room)]);
                    self.overflowed |= read > room;
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return,
                Err(_) => {
                    self.pipe = None;
                    return;
                }
            }
        }
    }
}

fn kill_and_reap(child: &mut Child) -> Result<(), HelperError> {
    let failed_wait = || HelperError::new("tmux_spawn_failed", "tmux could not be waited for");
    let _ = child.kill();
    child.wait().map_err(|_| failed_wait())?;
    Ok(())
}

fn run_bounded(mut command: Command, timeout: Duration) -> Result<CommandOutput, HelperError> {
    let mut child = command.spawn().map_err(|error| match error.kind() {
        io::ErrorKind::NotFound => {
            HelperError::new("tmux_not_found", "tmux is not installed on this host")
        }
        _ => HelperError::new("tmux_spawn_failed", "tmux could not be started"),
    })?;
    let mut stdout = match PipeCollector::new(child.stdout.take(), MAX_STDOUT_BYTES) {
        Ok(collector) => collector,
        Err(error) => {
            let _ = kill_and_reap(&mut child);
            return Err(error);
        }
    };
    let mut stderr = match PipeCollector::new(child.stderr.take(), MAX_STDERR_BYTES) {
        Ok(collector) => collector,
        Err(error) => {
            let _ = kill_and_reap(&mut child);
            return Err(error);
        }
    };
    let deadline = Instant::now() + timeout;
    let mut buffer = [0_u8; 16 * 1024];
    while stdout.fd().is_some() || stderr.fd().is_some() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            kill_and_reap(&mut child)?;
            return Err(HelperError::new("tmux_timeout", "tmux command timed out"));
        }
        let mut fds = [
            libc::pollfd {
                fd: -1,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: -1,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let mut count = 0;
        let mut stdout_idx = None;
        let mut stderr_idx = None;
        if let Some(fd) = stdout.fd() {
            fds[count].fd = fd;
            stdout_idx = Some(count);
            count += 1;
        }
        if let Some(fd) = stderr.fd() {
            fds[count].fd = fd;
            stderr_idx = Some(count);
            count += 1;
        }
        let millis = remaining.as_millis().min(i32::MAX as u128) as i32;
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), count as libc::nfds_t, millis.max(1)) };
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            let _ = kill_and_reap(&mut child);
            return Err(HelperError::new(
                "tmux_spawn_failed",
                "tmux could not be waited for",
            ));
        }
        if ready == 0 {
            kill_and_reap(&mut child)?;
            return Err(HelperError::new("tmux_timeout", "tmux command timed out"));
        }
        if let Some(idx) = stdout_idx {
            if fds[idx].revents != 0 {
                stdout.drain(&mut buffer);
            }
        }
        if let Some(idx) = stderr_idx {
            if fds[idx].revents != 0 {
                stderr.drain(&mut buffer);
            }
        }
    }
    let success = wait_until(&mut child, deadline)?;
    if stdout.overflowed {
        return Err(HelperError::new(
            "tmux_output_too_large",
            "tmux command output exceeded the size limit",
        ));
    }
    Ok(CommandOutput {
        stdout: stdout.kept,
        stderr: stderr.kept,
        success,
    })
}

fn wait_until(child: &mut Child, deadline: Instant) -> Result<bool, HelperError> {
    let failed_wait = || HelperError::new("tmux_spawn_failed", "tmux could not be waited for");
    let mut backoff = Duration::from_micros(250);
    loop {
        if let Some(status) = child.try_wait().map_err(|_| failed_wait())? {
            return Ok(status.success());
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            kill_and_reap(child)?;
            return Err(HelperError::new("tmux_timeout", "tmux command timed out"));
        }
        thread::sleep(backoff.min(remaining));
        backoff = (backoff * 2).min(Duration::from_millis(5));
    }
}
