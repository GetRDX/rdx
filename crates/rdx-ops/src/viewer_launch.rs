use crate::component::InstalledComponent;
use rdx_control::Bootstrap;
use std::io;

pub(super) struct LaunchedViewer {
    #[cfg(target_os = "linux")]
    child: Option<std::process::Child>,
    /// `/usr/bin/open -W` for the RDX app, which ends when the app's process ends. The app
    /// answers its bootstrap (or fails it) before it ends, so an end before an answer is a
    /// failed launch.
    #[cfg(target_os = "macos")]
    watch: Option<std::process::Child>,
}

pub(super) fn start(
    installed: &InstalledComponent,
    bootstrap: &Bootstrap,
) -> io::Result<LaunchedViewer> {
    let path = installed.viewer_path()?;
    #[cfg(target_os = "macos")]
    {
        watched(&mut super::installed::watched_app_command(path, bootstrap))
    }
    #[cfg(target_os = "linux")]
    {
        let entry = crate::component::LINUX_APP_EXECUTABLE;
        let mut command = std::process::Command::new(path.join(entry));
        command
            .arg("--rdx-public")
            .arg(&bootstrap.path)
            .arg(&bootstrap.nonce);
        spawn(&mut command)
    }
}

#[cfg(target_os = "linux")]
fn spawn(command: &mut std::process::Command) -> io::Result<LaunchedViewer> {
    use std::{os::unix::process::CommandExt, process::Stdio};
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok(LaunchedViewer {
        child: Some(command.spawn()?),
    })
}

/// Starts `command`, which launches the app and waits for it, in a process group of its own:
/// the terminal's Ctrl-C and Ctrl-\ reach the CLI's group, and `open -W` ends the app it
/// waits on when it gets either.
#[cfg(target_os = "macos")]
pub(super) fn watched(command: &mut std::process::Command) -> io::Result<LaunchedViewer> {
    use std::{os::unix::process::CommandExt, process::Stdio};
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    Ok(LaunchedViewer {
        watch: Some(command.spawn()?),
    })
}

impl LaunchedViewer {
    pub(super) fn check_early_exit(&mut self) -> io::Result<()> {
        #[cfg(target_os = "linux")]
        if let Some(child) = &mut self.child {
            if let Some(status) = child.try_wait()? {
                self.child = None;
                if !status.success() {
                    return Err(io::Error::other(format!(
                        "Viewer exited before acknowledging launch ({status}). Check this machine's graphical session and viewer installation."
                    )));
                }
            }
        }
        #[cfg(target_os = "macos")]
        if let Some(watch) = &mut self.watch {
            if let Some(status) = watch.try_wait()? {
                self.watch = None;
                return Err(if status.success() {
                    io::Error::other(rdx_words::APP_ENDED_BEFORE_ANSWERING)
                } else {
                    rdx_control::invalid("installed app launch failed")
                });
            }
        }
        Ok(())
    }
}

/// The watch is over once the launch is answered or failed. SIGKILL ends `open` and leaves
/// the app it launched running.
#[cfg(target_os = "macos")]
impl Drop for LaunchedViewer {
    fn drop(&mut self) {
        if let Some(mut watch) = self.watch.take() {
            // Fails only where `open` has ended already; the wait reaps it either way.
            let _ = watch.kill();
            let _ = watch.wait();
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for LaunchedViewer {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::{
        process::Command,
        time::{Duration, Instant},
    };

    fn exited(code: &str) -> (LaunchedViewer, u32, io::Result<()>) {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", code]);
        let mut launched = spawn(&mut command).unwrap();
        let pid = launched.child.as_ref().unwrap().id();
        let deadline = Instant::now() + Duration::from_secs(5);
        let outcome = loop {
            let result = launched.check_early_exit();
            if launched.child.is_none() {
                break result;
            }
            assert!(result.is_ok());
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        };
        (launched, pid, outcome)
    }

    #[test]
    fn early_exit_distinguishes_forwarding_from_failure_and_reaps() {
        let (failed, pid, outcome) = exited("exit 7");
        assert!(outcome.is_err());
        assert!(failed.child.is_none());
        assert_eq!(
            unsafe { libc::waitpid(pid as i32, std::ptr::null_mut(), libc::WNOHANG) },
            -1
        );
        assert_eq!(
            io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );
        let (mut forwarded, pid, outcome) = exited("exit 0");
        assert!(outcome.is_ok());
        assert!(forwarded.child.is_none());
        assert_eq!(
            unsafe { libc::waitpid(pid as i32, std::ptr::null_mut(), libc::WNOHANG) },
            -1
        );
        assert_eq!(
            io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );
        assert!(forwarded.check_early_exit().is_ok());
    }

    #[test]
    fn detached_child_survives_handle_drop_and_is_reaped() {
        let mut command = Command::new("/bin/sleep");
        command.arg("1");
        let launched = spawn(&mut command).unwrap();
        let pid = launched.child.as_ref().unwrap().id() as i32;
        assert_eq!(unsafe { libc::getsid(pid) }, pid);
        assert_eq!(unsafe { libc::getpgid(pid) }, pid);
        drop(launched);
        assert_eq!(unsafe { libc::kill(pid, 0) }, 0);
        let deadline = Instant::now() + Duration::from_secs(5);
        while unsafe { libc::kill(pid, 0) } == 0 {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) },
            -1
        );
        assert_eq!(
            io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    use std::{
        process::Command,
        time::{Duration, Instant},
    };

    /// The watch is out of the terminal's reach, where Ctrl-C would make `open -W` end the
    /// app, and is gone with the launch, so no `open` outlives it.
    #[test]
    fn the_watch_has_a_group_of_its_own_and_ends_with_the_launch() {
        let mut waiting = Command::new("/bin/sleep");
        waiting.arg("30");
        let launched = watched(&mut waiting).unwrap();
        let pid = launched.watch.as_ref().unwrap().id() as i32;
        assert_eq!(unsafe { libc::getpgid(pid) }, pid);
        let started = Instant::now();
        drop(launched);
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
        assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));
    }
}
