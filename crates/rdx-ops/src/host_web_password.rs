//! Web Connect's connection password (`docs/web-connect.md`, "The connection password"):
//! `rdx host web password` sets it, `rdx host web password clear` removes it, and
//! `rdx host web password reset-attempts` ends a pause that wrong passwords began.
//!
//! The password is typed with its echo off (twice, to catch a slip), or read as one line from
//! standard input with `--stdin`, which is how the RDX app hands it over. What is saved is made
//! from it here and is not the password: the host checks a browser's password against it with
//! OPAQUE, and nobody else ever sees the password. The running host reads the file as each web
//! session begins, so a change needs no restart; saving or clearing the password also refreshes
//! the computer's registration right away so the account page reflects it promptly.

/// What `rdx host web password` answers to words it does not take.
pub const USAGE: &str = "Run rdx host web password to set the connection password for opening this computer from the web, rdx host web password clear to remove it, or rdx host web password reset-attempts after wrong passwords paused it.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    /// Sets a new password, typed or (`stdin`) read from standard input.
    Set {
        stdin: bool,
    },
    Clear,
    ResetAttempts,
}

pub fn parse(words: &[&str]) -> Result<Command, &'static str> {
    match words {
        [] => Ok(Command::Set { stdin: false }),
        ["--stdin"] => Ok(Command::Set { stdin: true }),
        ["clear"] => Ok(Command::Clear),
        ["reset-attempts"] => Ok(Command::ResetAttempts),
        _ => Err(USAGE),
    }
}

// The sentences every surface uses.
#[cfg(any(target_os = "macos", target_os = "windows"))]
pub const SET: &str = "Saved: a connection password now guards this computer. Opening it from your RDX account's page in a browser asks for it, and five wrong passwords in a row pause it for 15 minutes, then longer each time.";
#[cfg(any(target_os = "macos", target_os = "windows"))]
pub const CLEARED: &str = "Removed the connection password. Anyone signed in to your RDX account can open this computer from the account's page while RDX Hosted is on.";
#[cfg(any(target_os = "macos", target_os = "windows"))]
pub const RESET: &str =
    "Reset the wrong-password count: the connection password takes tries again now.";
pub const MISMATCH: &str = rdx_words::app_shell::PASSWORD_MISMATCH;
pub const LENGTH: &str = "A connection password has 8 to 256 characters. Nothing was saved.";
#[cfg(any(target_os = "macos", target_os = "windows"))]
pub const NO_TERMINAL: &str = "Typing a password needs an interactive terminal. Use rdx host web password --stdin to read it from standard input.";

#[cfg(any(target_os = "macos", target_os = "windows"))]
pub use running::{app_line, run, save, status_line};

#[cfg(any(target_os = "macos", target_os = "windows"))]
mod running {
    use super::*;
    use rdx_session::access::{
        web,
        web_password::{self, PasswordSetting},
    };
    use rdx_session::{lan::name_sharing, peer_name::Sharing};
    use std::io::{self, BufRead, Write};
    use std::sync::mpsc;
    use std::time::{Duration, SystemTime};
    use zeroize::Zeroizing;

    const ISOLATED: &str = "The connection password is a setting of the installed RDX, so it is not changed while RDX_STATE_DIR is set.";
    /// Cap on how long the CLI waits for the best-effort registration refresh after set/clear.
    const REGISTER_REFRESH_WAIT: Duration = Duration::from_secs(3);

    /// What `rdx host web` adds about the password.
    pub fn status_line() -> String {
        let paused = web_password::installed_tries()
            .map(|tries| tries.paused_at(SystemTime::now()))
            .ok();
        line(&web_password::installed(), paused, SystemTime::now())
    }

    /// The same state in the app's words, which name its buttons and never a command.
    pub fn app_line() -> String {
        use rdx_words::app_shell::WebPasswordLine;
        let paused = web_password::installed_tries()
            .map(|tries| tries.paused_at(SystemTime::now()))
            .ok();
        let now = SystemTime::now();
        match (&web_password::installed(), paused) {
            (PasswordSetting::None, _) => WebPasswordLine::NotSet,
            (PasswordSetting::Unreadable, _) => WebPasswordLine::Unreadable,
            (PasswordSetting::Set(_), Some(None)) => WebPasswordLine::Set,
            (PasswordSetting::Set(_), Some(Some(until))) => WebPasswordLine::Paused {
                minutes: until
                    .duration_since(now)
                    .map_or(1, |left| left.as_secs().div_ceil(60).max(1)),
            },
            (PasswordSetting::Set(_), None) => WebPasswordLine::TriesUnreadable,
        }
        .sentence()
    }

    pub(super) fn line(
        setting: &PasswordSetting,
        paused: Option<Option<SystemTime>>,
        now: SystemTime,
    ) -> String {
        match (setting, paused) {
            (PasswordSetting::None, _) => "No connection password is set: anyone signed in to your RDX account can open this computer from the web. Set one with rdx host web password.".into(),
            (PasswordSetting::Unreadable, _) => "The connection password's file cannot be read, so no web session is let in. Set the password again with rdx host web password, or remove it with rdx host web password clear.".into(),
            (PasswordSetting::Set(_), Some(None)) => "A connection password is set.".into(),
            (PasswordSetting::Set(_), Some(Some(until))) => {
                let minutes = until
                    .duration_since(now)
                    .map_or(1, |left| left.as_secs().div_ceil(60).max(1));
                format!("A connection password is set. Wrong passwords paused it for about {minutes} more minute{}. Run rdx host web password reset-attempts to end the pause.", if minutes == 1 { "" } else { "s" })
            }
            (PasswordSetting::Set(_), None) => "A connection password is set. Its count of wrong passwords cannot be read, so no web session is let in until you run rdx host web password reset-attempts.".into(),
        }
    }

    fn saved(result: io::Result<()>, said: &str, output: &mut impl Write) -> Result<(), String> {
        result.map_err(|error| format!("Could not save the connection password: {error}."))?;
        writeln!(output, "{said}").map_err(|_| crate::OUTPUT_ERROR.to_string())
    }

    /// Best-effort immediate `web-hosts` re-registration so the account page sees a set or cleared
    /// password immediately instead of waiting for the running host's next tick. Bounded so offline
    /// environments do not stall password changes.
    fn refresh_web_registration() {
        // Only refresh an already-registered computer; never mint a brand-new host identity here.
        if web::saved_host_id().is_none() {
            return;
        }
        let enabled = web::installed().stands_by();
        let Ok(identity) = web::installed_identity() else {
            return;
        };
        let Ok(folder) = crate::local_settings::folder() else {
            return;
        };
        let Ok(account) = rdx_account::Account::built_in(folder) else {
            return;
        };
        if account.holder().is_err() {
            return;
        }
        let host = web::uuid_text(&identity.host_id);
        let key = rdx_guest_link::web_public_key(&identity.key);
        let name = match name_sharing::sharing(name_sharing::setting(), name_sharing::local) {
            Sharing::Share(name) => Some(name),
            Sharing::Withhold | Sharing::Unavailable => None,
        };
        let password = web_password::is_set();
        let platform = if cfg!(target_os = "macos") {
            "macos"
        } else if cfg!(target_os = "windows") {
            "windows"
        } else {
            "linux"
        };
        let (done_tx, done_rx) = mpsc::channel();
        if std::thread::Builder::new()
            .name("rdx-web-pw-reg".into())
            .spawn(move || {
                let registration = rdx_account::WebHostRegistration {
                    host: &host,
                    key: &key,
                    name: name.as_deref(),
                    platform,
                    password,
                    enabled,
                };
                let _ = account.register_web_host(&registration, SystemTime::now());
                let _ = done_tx.send(());
            })
            .is_ok()
        {
            let _ = done_rx.recv_timeout(REGISTER_REFRESH_WAIT);
        }
    }

    pub fn run(command: Command, output: &mut impl Write) -> Result<(), String> {
        if crate::discovery::state_dir_override().is_some() {
            return Err(ISOLATED.into());
        }
        match command {
            Command::Clear => {
                web_password::clear_installed()
                    .map_err(|error| format!("Could not save the connection password: {error}."))?;
                refresh_web_registration();
                writeln!(output, "{CLEARED}").map_err(|_| crate::OUTPUT_ERROR.to_string())
            }
            Command::ResetAttempts => saved(web_password::reset_installed_tries(), RESET, output),
            Command::Set { stdin } => {
                let password = if stdin {
                    read_stdin()?
                } else {
                    let first = super::secret::read("New connection password: ")
                        .map_err(|_| NO_TERMINAL.to_string())?;
                    check_length(&first)?;
                    let again = super::secret::read("Type it again: ")
                        .map_err(|_| NO_TERMINAL.to_string())?;
                    if *first != *again {
                        return Err(MISMATCH.into());
                    }
                    first
                };
                let said = save(&password)?;
                writeln!(output, "{said}").map_err(|_| crate::OUTPUT_ERROR.to_string())
            }
        }
    }

    /// Makes and saves the file for `password`, and says so: the CLI's and the interface's
    /// one way to set it. The password's hash runs here, a fraction of a second.
    pub fn save(password: &str) -> Result<&'static str, String> {
        if crate::discovery::state_dir_override().is_some() {
            return Err(ISOLATED.into());
        }
        check_length(password)?;
        let file = rdx_guest_link::register_web_password(password.as_bytes())
            .map_err(|_| LENGTH.to_string())?;
        let (setup, record) = file.to_bytes();
        web_password::set_installed(&setup, &record)
            .map_err(|error| format!("Could not save the connection password: {error}."))?;
        refresh_web_registration();
        Ok(SET)
    }

    fn check_length(password: &str) -> Result<(), String> {
        let length = password.len();
        if (rdx_guest_link::MIN_WEB_PASSWORD..=rdx_guest_link::MAX_WEB_PASSWORD).contains(&length) {
            Ok(())
        } else {
            Err(LENGTH.into())
        }
    }

    fn read_stdin() -> Result<Zeroizing<String>, String> {
        let mut line = Zeroizing::new(String::new());
        io::stdin()
            .lock()
            .read_line(&mut line)
            .map_err(|error| format!("Could not read the password: {error}."))?;
        Ok(super::secret::trim_line(line))
    }
}

/// A line typed with its echo off.
#[cfg(any(target_os = "macos", target_os = "windows"))]
mod secret {
    use std::io::{self, BufRead, Write};
    use zeroize::Zeroizing;

    /// The line without its end.
    pub(super) fn trim_line(mut line: Zeroizing<String>) -> Zeroizing<String> {
        while line.ends_with('\n') || line.ends_with('\r') {
            line.pop();
        }
        line
    }

    #[cfg(unix)]
    pub(super) fn read(prompt: &str) -> io::Result<Zeroizing<String>> {
        let fd = libc::STDIN_FILENO;
        if unsafe { libc::isatty(fd) } != 1 {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut original = std::mem::MaybeUninit::<libc::termios>::uninit();
        if unsafe { libc::tcgetattr(fd, original.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let original = unsafe { original.assume_init() };
        let mut quiet = original;
        quiet.c_lflag &= !libc::ECHO;
        quiet.c_lflag |= libc::ECHONL;
        eprint!("{prompt}");
        io::stderr().flush()?;
        if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &quiet) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let mut line = Zeroizing::new(String::new());
        let read = io::stdin().lock().read_line(&mut line);
        unsafe { libc::tcsetattr(fd, libc::TCSANOW, &original) };
        read?;
        Ok(trim_line(line))
    }

    #[cfg(windows)]
    pub(super) fn read(prompt: &str) -> io::Result<Zeroizing<String>> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::Console::{
            GetConsoleMode, SetConsoleMode, ENABLE_ECHO_INPUT,
        };
        let console = std::fs::File::options()
            .read(true)
            .write(true)
            .open("CONIN$")?;
        let handle = console.as_raw_handle();
        let mut original = 0;
        if unsafe { GetConsoleMode(handle, &mut original) } == 0 {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        eprint!("{prompt}");
        io::stderr().flush()?;
        if unsafe { SetConsoleMode(handle, original & !ENABLE_ECHO_INPUT) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut line = Zeroizing::new(String::new());
        let read = io::BufReader::new(&console).read_line(&mut line);
        unsafe { SetConsoleMode(handle, original) };
        eprintln!();
        read?;
        Ok(trim_line(line))
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub fn save(_password: &str) -> Result<&'static str, String> {
    Err(crate::host_web::NO_SETTING.into())
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub fn run(_command: Command, _output: &mut impl std::io::Write) -> Result<(), String> {
    Err(crate::host_web::NO_SETTING.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_command_takes_its_three_forms() {
        assert_eq!(parse(&[]), Ok(Command::Set { stdin: false }));
        assert_eq!(parse(&["--stdin"]), Ok(Command::Set { stdin: true }));
        assert_eq!(parse(&["clear"]), Ok(Command::Clear));
        assert_eq!(parse(&["reset-attempts"]), Ok(Command::ResetAttempts));
        for words in [&["set"][..], &["clear", "now"], &["--stdin", "x"]] {
            assert_eq!(parse(words), Err(USAGE));
        }
    }

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    #[test]
    fn the_status_says_whether_a_password_guards_the_computer_and_any_pause() {
        use rdx_session::access::web_password::{PasswordSetting, SavedPassword};
        use std::time::{Duration, UNIX_EPOCH};
        let now = UNIX_EPOCH + Duration::from_secs(1000);
        let set = PasswordSetting::Set(SavedPassword {
            setup: vec![1].into(),
            record: vec![2],
        });
        assert!(running::line(&PasswordSetting::None, Some(None), now)
            .starts_with("No connection password"));
        assert_eq!(
            running::line(&set, Some(None), now),
            "A connection password is set."
        );
        let paused = running::line(&set, Some(Some(now + Duration::from_secs(61))), now);
        assert!(paused.contains("about 2 more minutes"), "{paused}");
        assert!(running::line(&set, None, now).contains("reset-attempts"));
        assert!(
            running::line(&PasswordSetting::Unreadable, Some(None), now).contains("cannot be read")
        );
    }
}
