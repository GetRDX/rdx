//! Running tmux: argv only, never a shell; `TMUX` and `TMUX_PANE` removed so an inherited
//! pane never chooses the server; stdout and stderr bounded; every command timed out.

use std::io::Read;
use std::path::PathBuf;
use std::process::{Child, ChildStderr, ChildStdout, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::error::HelperError;

/// One command's stdout, beyond which the command fails as `tmux_output_too_large`.
const MAX_STDOUT_BYTES: usize = 8 * 1024 * 1024;
/// One command's stderr that is kept; the rest is read and dropped.
const MAX_STDERR_BYTES: usize = 64 * 1024;
const EXIT_POLL_INTERVAL: Duration = Duration::from_millis(2);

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

/// Runs `command` to its end or its timeout, reading both pipes on their own threads so
/// neither can fill and stall the child.
fn run_bounded(mut command: Command, timeout: Duration) -> Result<CommandOutput, HelperError> {
    let mut child = command.spawn().map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => {
            HelperError::new("tmux_not_found", "tmux is not installed on this host")
        }
        _ => HelperError::new("tmux_spawn_failed", "tmux could not be started"),
    })?;
    let stdout = child
        .stdout
        .take()
        .map(read_on_thread::<ChildStdout>(MAX_STDOUT_BYTES));
    let stderr = child
        .stderr
        .take()
        .map(read_on_thread::<ChildStderr>(MAX_STDERR_BYTES));
    let finished = wait_until(&mut child, Instant::now() + timeout);
    let stdout = stdout.map(join_reader).unwrap_or_default();
    let stderr = stderr.map(join_reader).unwrap_or_default();
    let success = finished?;
    if stdout.1 {
        return Err(HelperError::new(
            "tmux_output_too_large",
            "tmux command output exceeded the size limit",
        ));
    }
    Ok(CommandOutput {
        stdout: stdout.0,
        stderr: stderr.0,
        success,
    })
}

/// The child's success, or `tmux_timeout` after killing it at `deadline`.
fn wait_until(child: &mut Child, deadline: Instant) -> Result<bool, HelperError> {
    let failed_wait = || HelperError::new("tmux_spawn_failed", "tmux could not be waited for");
    loop {
        if let Some(status) = child.try_wait().map_err(|_| failed_wait())? {
            return Ok(status.success());
        }
        if Instant::now() >= deadline {
            // The child may have exited since `try_wait`; either way it is reaped here.
            let _ = child.kill();
            child.wait().map_err(|_| failed_wait())?;
            return Err(HelperError::new("tmux_timeout", "tmux command timed out"));
        }
        thread::sleep(EXIT_POLL_INTERVAL);
    }
}

type Reader = thread::JoinHandle<(Vec<u8>, bool)>;

/// Reads a pipe to its end on a new thread, keeping at most `limit` bytes and saying
/// whether more arrived.
fn read_on_thread<R: Read + Send + 'static>(limit: usize) -> impl FnOnce(R) -> Reader {
    move |mut pipe| {
        thread::spawn(move || {
            let mut kept = Vec::new();
            let mut overflowed = false;
            let mut buffer = [0_u8; 16 * 1024];
            loop {
                match pipe.read(&mut buffer) {
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                    Ok(0) | Err(_) => break,
                    Ok(read) => {
                        let room = limit - kept.len();
                        kept.extend_from_slice(&buffer[..read.min(room)]);
                        overflowed |= read > room;
                    }
                }
            }
            (kept, overflowed)
        })
    }
}

fn join_reader(reader: Reader) -> (Vec<u8>, bool) {
    reader.join().unwrap_or_default()
}
