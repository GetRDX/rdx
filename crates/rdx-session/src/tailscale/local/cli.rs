//! The command-line backend: the local Tailscale asked through its `tailscale` program (the
//! Tailscale integration design, §4.1).
//!
//! Each question is one run of the program the lookup gave, started only as
//! [`TailscaleProgram::command`] starts it. What the program prints is the answer, unread:
//! nothing here knows what a status or a whois says.

use super::{
    Answer, Asked, Changes, LocalTailscale, NoAnswer, Peers, Proto, Subject, DEADLINE, MAX_ANSWER,
};
use crate::TailscaleProgram;
use std::{process::Stdio, time::Duration};
use tokio::{
    io::AsyncReadExt,
    process::{Child, Command},
    time::{timeout, timeout_at, Instant},
};

/// How long to wait for a killed `tailscale` child process to be reaped before returning.
const REAP_WAIT: Duration = Duration::from_millis(250);

pub(in crate::tailscale) struct CliTailscale {
    program: TailscaleProgram,
    /// How long one question may take, from before its process is started.
    deadline: Duration,
}

impl CliTailscale {
    /// The backend as admission and every command ask it: each question within [`DEADLINE`].
    pub(in crate::tailscale) fn new(program: TailscaleProgram) -> Self {
        Self::within(program, DEADLINE)
    }

    /// A backend whose every question is given up at `deadline`, as the lookup's one question
    /// is at the lookup's wait.
    pub(in crate::tailscale) fn within(program: TailscaleProgram, deadline: Duration) -> Self {
        Self { program, deadline }
    }

    /// What the program prints for `args`. Its process is ended where it has not answered by
    /// the deadline.
    pub(in crate::tailscale) async fn query(&self, args: &[&str]) -> Result<Vec<u8>, NoAnswer> {
        let until = Instant::now() + self.deadline;
        let mut command = Command::from(self.program.command());
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let mut child = started(command, until).await?;
        let stdout = child.stdout.take().ok_or(NoAnswer::DaemonUnavailable)?;
        let result = timeout_at(until, async {
            let mut bytes = Vec::new();
            stdout
                .take(MAX_ANSWER as u64 + 1)
                .read_to_end(&mut bytes)
                .await
                .map_err(|_| NoAnswer::DaemonUnavailable)?;
            if bytes.len() > MAX_ANSWER {
                return Err(NoAnswer::LimitExceeded);
            }
            let status = child
                .wait()
                .await
                .map_err(|_| NoAnswer::DaemonUnavailable)?;
            if !status.success() {
                return Err(NoAnswer::DaemonUnavailable);
            }
            Ok(bytes)
        })
        .await
        .unwrap_or(Err(NoAnswer::IdentityTimeout));
        if result.is_err() {
            let _ = child.start_kill();
            let _ = timeout(REAP_WAIT, child.wait()).await;
        }
        result
    }

    async fn answer(&self, args: &[&str]) -> Result<Answer, NoAnswer> {
        Answer::new(self.query(args).await?)
    }
}

impl LocalTailscale for CliTailscale {
    /// Without the other devices the program leaves them out, as the local API does with
    /// `peers=false`, and still prints this computer's own entry and its daemon's state
    /// (seen on a Mac's and a Windows Tailscale). Every bind, admission and re-check reads
    /// the status without them, and on a large tailnet the whole list is larger than an
    /// answer may be.
    fn status(&self, peers: Peers) -> Asked<'_, Answer> {
        let args: &[&str] = match peers {
            Peers::Included => &["status", "--json"],
            Peers::Omitted => &["status", "--json", "--peers=false"],
        };
        Box::pin(self.answer(args))
    }

    fn whois(&self, proto: Proto, about: Subject) -> Asked<'_, Answer> {
        Box::pin(async move {
            let proto = match proto {
                Proto::Tcp => "--proto=tcp",
            };
            self.answer(&["whois", "--json", proto, &about.text()])
                .await
        })
    }

    /// The command gives no ticks, and no process is started to learn of changes: every
    /// clock above the seam is the only one a host has that asks through the command. A
    /// watching run of the program was tried and is not part of this backend: it has not
    /// been seen against a real Tailscale.
    fn changes(&self) -> Changes {
        Changes::none()
    }
}

/// Starts `command` away from the thread that asks. Starting a process waits for the
/// operating system, which may hold it for as long as it likes: something that checks every
/// program before it runs, or a disk that does not answer. The thread that asks serves
/// connections and runs the watch over open sessions, and must not wait with it. A start
/// that is still going at `until` is given up, and its process is killed once it has started.
async fn started(mut command: Command, until: Instant) -> Result<Child, NoAnswer> {
    let start = tokio::task::spawn_blocking(move || command.spawn());
    match timeout_at(until, start).await {
        Ok(Ok(Ok(child))) => Ok(child),
        Ok(_) => Err(NoAnswer::DaemonUnavailable),
        Err(_) => Err(NoAnswer::IdentityTimeout),
    }
}
