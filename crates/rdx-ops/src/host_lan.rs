//! The owner's saved choice to offer LAN hosting: `rdx host lan on|off`, and `--lan` or
//! `--no-lan` before a host start. The flags themselves are parsed in `host_args`. `rdx host
//! lan` alone shows where the setting stands, saved and in the running host.
//!
//! A host of this build reads the saved setting each second while it runs
//! and goes by it, and its report says where LAN hosting stands in it. A command that saved
//! the setting therefore waits a few seconds for the word of that report that confirms the
//! change, and says in one line what the running host did. A host that does not follow the
//! setting keeps the one it started with, and with no host there is nothing to add. A host
//! that could not be read, or whose report cannot, may follow the setting: it is never said
//! to keep it.
use rdx_session::access::LanState;

// Said by a host start, which a Windows build without a host catalog does not have.
#[cfg_attr(
    all(target_os = "windows", not(feature = "windows-host-catalog")),
    allow(dead_code)
)]
pub const OFF_NOTICE: &str =
    "LAN hosting is off. Viewers can join over Tailscale only. Run rdx host up --lan to turn it on.";

/// What `rdx host lan` answers to any words but the ones it takes.
pub const USAGE: &str = "Run rdx host lan to see LAN hosting, rdx host lan on or rdx host lan off, or rdx host lan reset-attempts.";

/// What `rdx host lan on|off` answers in a run that `RDX_STATE_DIR` isolates: the setting is
/// the installed RDX's, and the host that runs there goes by it about a second later.
pub const ISOLATED: &str = "LAN hosting is a setting of the installed RDX, so it is not changed while RDX_STATE_DIR is set.";

/// The words after `rdx host lan`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    /// None: where LAN hosting stands. Nothing is saved.
    Show,
    /// `on` or `off`: saves the LAN hosting choice. A running host that follows the setting
    /// applies it at once.
    Hosting { enabled: bool },
    /// `reset-attempts`: forgives the pairing attempts this computer's host counted in the
    /// last 24 hours of its running ([`attempts`]).
    ResetAttempts,
}

/// What the words after `rdx host lan` ask for, or the usage line where they are none of
/// the forms it takes.
pub fn parse(words: &[&str]) -> Result<Command, &'static str> {
    match words {
        [] => Ok(Command::Show),
        ["on"] => Ok(Command::Hosting { enabled: true }),
        ["off"] => Ok(Command::Hosting { enabled: false }),
        ["reset-attempts"] => Ok(Command::ResetAttempts),
        _ => Err(USAGE),
    }
}

/// What the host on this computer does about the saved setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    /// None runs. The next one reads the setting as it starts.
    NoHost,
    /// The host's report names it and says where LAN hosting stands in it: it follows
    /// the setting while it runs.
    Follows(LanState),
    /// The host keeps the setting it started with. Its report says nothing of LAN hosting,
    /// names another host or is missing: it is a host from before the setting was followed.
    Keeps,
    /// Nothing says which of the two the host is: it did not say which one it is, or its
    /// report cannot be read. It may follow the setting.
    Unknown,
}

/// What saves the setting. It decides what is said of a host that began to listen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Occasion {
    /// `rdx host lan on|off`. Nothing follows it, so its line says how to get a pairing
    /// code, by who keeps the running host alive.
    Switch,
    /// `--lan` or `--no-lan` before a host start. The start prints a code next, or says
    /// what to do for one.
    Start,
}

/// What `command` is answered with in a run that `RDX_STATE_DIR` isolates, where it is
/// turned away there: both forms that save. The setting is the installed RDX's, and the
/// host that runs there goes by it about a second later: `off` ends the sessions that
/// joined over its network, and `on` undoes a saved `off`. None for the view, which says
/// for itself that it reads nothing there.
fn isolated_refusal(command: Command) -> Option<&'static str> {
    match command {
        // The reset goes to the store of the isolated directory, as `rdx devices forget` does.
        Command::Show | Command::ResetAttempts => None,
        Command::Hosting { .. } => Some(ISOLATED),
    }
}

/// `rdx host lan`: shows where the setting stands. `rdx host lan on|off`: saves it and says
/// what became of it. An isolated run is turned away first, before anything that reads or
/// saves the setting (`isolated_refusal`).
pub fn run(command: Command, output: &mut impl std::io::Write) -> Result<(), String> {
    let is_isolated = crate::discovery::state_dir_override().is_some();
    if let Some(refusal) = isolated_refusal(command).filter(|_| is_isolated) {
        return Err(refusal.into());
    }
    match command {
        Command::Show => running::show(is_isolated, output),
        Command::Hosting { enabled } => apply(enabled, Occasion::Switch, output),
        Command::ResetAttempts => attempts::reset(output),
    }
}

/// `rdx host lan reset-attempts`: the owner's reset of the pairing attempts this computer's host
/// counted in the last 24 hours of its running, which it allows 100 of. Each pairing attempt
/// counts, whether it came with the right code or none, so a device on the network can use
/// them up; the reset gives them back. A code's own 5 attempts stay as they are.
///
/// The running host owns the store and is asked over its control socket, or its control pipe
/// on Windows, which admit only a process of this account. With no host, a host that runs
/// without LAN pairing storage, or one from before the request, the store is reset here,
/// under its role lock, as `rdx devices forget` does it. A run that `RDX_STATE_DIR` isolates
/// resets the store of that directory and asks no host.
mod attempts {
    pub const RESET: &str = "Pairing attempts are reset: this computer's host takes 100 again in its next 24 hours of hosting. Ask for a new pairing code to pair.";
    pub const HOST_FAILED: &str =
        "The running RDX host could not reset pairing attempts. Try again.";
    pub const IN_USE: &str = "A running RDX host holds the pairing store and did not take the reset. Run rdx host down, then rdx host lan reset-attempts again.";

    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    pub fn reset(output: &mut impl std::io::Write) -> Result<(), String> {
        use rdx_control::{HostReset, ResetOutcome};
        let isolated = crate::discovery::state_dir_override().map(|dir| dir.join("LAN"));
        if isolated.is_none() {
            match rdx_control::reset_starts_on_running_host() {
                HostReset::Answered(ResetOutcome::Reset) => return said(output),
                HostReset::Answered(ResetOutcome::Failed) => return Err(HOST_FAILED.into()),
                HostReset::Answered(ResetOutcome::NotOwned)
                | HostReset::NotRunning
                | HostReset::Unsupported => {}
            }
        }
        direct(isolated)?;
        said(output)
    }

    /// Resets the store itself, waiting for its role lock no longer than a forget does.
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    fn direct(isolated: Option<std::path::PathBuf>) -> Result<(), String> {
        use rdx_session::lan::pairings::{reset_installed_starts, reset_starts_under, ForgetError};
        const OWNER_WAIT: std::time::Duration = std::time::Duration::from_secs(2);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| format!("Pairing attempts could not be reset: {error}."))?;
        let until = tokio::time::Instant::now() + OWNER_WAIT;
        let result = runtime.block_on(async {
            match isolated {
                Some(root) => reset_starts_under(root, until).await,
                None => reset_installed_starts(until).await,
            }
        });
        match result {
            Ok(()) => Ok(()),
            Err(ForgetError::InUse) => Err(IN_USE.into()),
            Err(error) => Err(format!("Pairing attempts could not be reset: {error}.")),
        }
    }

    fn said(output: &mut impl std::io::Write) -> Result<(), String> {
        writeln!(output, "{RESET}").map_err(|error| error.to_string())
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    pub fn reset(_output: &mut impl std::io::Write) -> Result<(), String> {
        Err("LAN pairing is not available on this platform yet.".into())
    }
}

pub use running::{
    apply, change, current_line_with, LISTENING, LISTENING_CODE_HINT, LISTENING_OWNER_HINT,
    NOT_CONFIRMED_OFF, NOT_CONFIRMED_ON, RUNNING_HOST_KEEPS,
};

mod running {
    use super::{Answer, Occasion};
    use crate::host_access::rule::{Running, Standing, UNCHECKED_HOST};
    use crate::host_confirm::{self, Heard, POLL};
    use rdx_control::HostLifetime;
    use rdx_session::access::{self, LanState, Report};
    use rdx_session::lan::hosting::{self, LanHosting};
    use std::io::Write;
    use std::time::{Duration, Instant};

    const SAVED_ON: &str = "LAN hosting is on for this and later host starts.";
    const SAVED_OFF: &str =
        "LAN hosting is off for this and later host starts. Viewers can join over Tailscale only.";
    /// Said alone where nothing is said of a pairing code (`CodeHint::None`).
    pub const LISTENING: &str = "The running host is listening on this network now.";
    /// The same after `rdx host lan on` beside a background host. The switch itself prints
    /// no pairing code: a code is shown where it is asked for, and a background host gives
    /// `rdx host up` and `c` one.
    #[cfg(any(
        target_os = "macos",
        all(target_os = "windows", feature = "windows-host-catalog")
    ))]
    pub const LISTENING_CODE_HINT: &str = "The running host is listening on this network now. For a pairing code, press c in rdx tui or run rdx host up.";
    /// A Windows build that cannot host gives no code beside a background host.
    #[cfg(all(target_os = "windows", not(feature = "windows-host-catalog")))]
    pub const LISTENING_CODE_HINT: &str = "The running host is listening on this network now. A background host shows no pairing code: for one, run rdx host down, then rdx host.";
    /// A Linux background host gives a code to `c` in `rdx tui`; `rdx host up` beside it
    /// is turned away as a second host.
    #[cfg(target_os = "linux")]
    pub const LISTENING_CODE_HINT: &str = "The running host is listening on this network now. For a pairing code, press c on the Host tab of rdx tui.";
    /// The same beside a host that a terminal's `rdx host` or an `rdx tui` keeps alive.
    /// Such a host shows its codes only there: `rdx host up` elsewhere is turned away, and
    /// so is `c` in another interface. A macOS or Linux terminal shows a new one at Enter.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub const LISTENING_OWNER_HINT: &str = "The running host is listening on this network now. For a pairing code, press Enter in the terminal that runs the host, or c on the Host tab if rdx tui runs it.";
    /// A Windows terminal that runs a host keeps a pairing code on screen by itself: it
    /// asks for the next one when the host is back on this network and when the one it
    /// shows is about to run out. The line promises no new code, because it is also said
    /// after a switch that changed nothing, which brings none.
    #[cfg(target_os = "windows")]
    pub const LISTENING_OWNER_HINT: &str = "The running host is listening on this network now. The terminal that runs the host shows its pairing code; if rdx tui runs it, press c on the Host tab.";
    const STOPPED: &str =
        "The running host stopped listening on this network and ends any session joined over it.";
    /// Said when the wait ends without the word that confirms the change. The host may still
    /// be at it. Or LAN hosting failed in it, which lasts until the setting is turned around
    /// again. Or nothing could be read of what it does. So neither line says that the host
    /// will get there, nor that it will not.
    pub const NOT_CONFIRMED_ON: &str = "The running host has not confirmed that it is listening on this network. Run rdx host lan on again to check.";
    pub const NOT_CONFIRMED_OFF: &str = "The running host has not confirmed that it stopped listening on this network. Run rdx host lan off again to check, or rdx host down to stop hosting.";
    /// Printed after the saved setting when a host runs that started with the other one and
    /// does not follow the setting while it runs.
    pub const RUNNING_HOST_KEEPS: &str = "The running host keeps its current LAN setting until it restarts. Run rdx host down, then rdx host up.";

    impl Answer {
        /// What `report` says of the host that `running` found. Only a report that can be
        /// read and judged proves that a host keeps the setting it started with: a host of
        /// this build whose report cannot be read follows the setting all the same.
        pub fn of(running: &Running, report: &Report) -> Self {
            let instance = match running {
                Running::No => return Self::NoHost,
                // No report can be matched to a host that did not say which one it is.
                Running::Unreadable => return Self::Unknown,
                Running::Instance(instance) => instance,
            };
            match report {
                Report::Present(saved) if saved.instance.as_str() == instance => {
                    saved.lan_hosting.map_or(Self::Keeps, Self::Follows)
                }
                Report::Present(_) | Report::Absent => Self::Keeps,
                Report::Unreadable => Self::Unknown,
            }
        }

        /// What this says to a command that saved `enabled` and waits for the host's word
        /// on it (`host_confirm`). The host closes its listener at once. Opening the
        /// pairing store can take longer than the wait, and then the command says that
        /// nothing was confirmed.
        fn heard(self, enabled: bool) -> Heard {
            match self {
                Self::NoHost => Heard::NoHost,
                Self::Follows(state) if state == confirming(enabled) => Heard::Confirms,
                Self::Follows(_) => Heard::Another,
                Self::Unknown => Heard::Unknown,
                Self::Keeps => Heard::Silent,
            }
        }
    }

    /// The word of a host's report that says `enabled` is in effect in it.
    fn confirming(enabled: bool) -> LanState {
        if enabled {
            LanState::On
        } else {
            LanState::Off
        }
    }

    /// The wait of a command for the running host's word on the setting it saved, by the
    /// rule every such command waits by ([`host_confirm::Wait`]). A report that still
    /// says off from before a switch-on that the host is only now going by, taken at the
    /// first read after off was saved again, would have the command say that the host
    /// stopped listening a moment before the host begins to.
    struct Wait {
        enabled: bool,
        wait: host_confirm::Wait,
    }

    impl Wait {
        /// The wait after `enabled` was saved, where `has_changed` is whether that
        /// changed the setting and `before` is what the report said of the host that
        /// answers now when it was read just before the save.
        fn new(enabled: bool, has_changed: bool, before: Answer) -> Self {
            let wait = host_confirm::Wait::new(has_changed, before.heard(enabled));
            Self { enabled, wait }
        }

        /// Takes one read of the host's report, `waited` after the first. Whether it is
        /// what the command says.
        fn is_over(&mut self, answer: Answer, waited: Duration) -> bool {
            self.wait.is_over(answer.heard(self.enabled), waited)
        }
    }

    /// What the line about a host that began to listen says of a pairing code. A host
    /// gives its codes to who keeps it alive, so the way to one depends on who that is.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum CodeHint {
        /// Nothing: a start says it next, the host is stopping, or who keeps it alive
        /// could not be read.
        None,
        /// A background host: `rdx host up` prints a code, and `c` in `rdx tui` shows one.
        Command,
        /// A host that a terminal or an interface keeps alive shows its codes there.
        Owner,
    }

    impl CodeHint {
        /// What `occasion` says of a pairing code, where `lifetime` asks the host that
        /// began to listen who keeps it alive. A start asks nothing.
        fn of(occasion: Occasion, lifetime: impl FnOnce() -> Option<HostLifetime>) -> Self {
            if occasion == Occasion::Start {
                return Self::None;
            }
            match lifetime() {
                Some(HostLifetime::Native {}) => Self::Command,
                Some(HostLifetime::Terminal { .. }) => Self::Owner,
                Some(HostLifetime::Stopping {}) | None => Self::None,
            }
        }
    }

    /// What is said of a host that confirmed `enabled`.
    fn confirmed(enabled: bool, hint: CodeHint) -> &'static str {
        match (enabled, hint) {
            (true, CodeHint::None) => LISTENING,
            (true, CodeHint::Command) => LISTENING_CODE_HINT,
            (true, CodeHint::Owner) => LISTENING_OWNER_HINT,
            (false, _) => STOPPED,
        }
    }

    /// The one line about the running host once `enabled` is in place over `previous`, and
    /// none with no host. A host that keeps its setting is named only when the setting
    /// changed, as it was before any host followed the setting. Of a host that may follow
    /// it and did not confirm it, nothing is said to be so.
    fn host_line(
        previous: LanHosting,
        enabled: bool,
        answer: Answer,
        hint: CodeHint,
    ) -> Option<&'static str> {
        match answer {
            Answer::NoHost => None,
            Answer::Follows(state) if state == confirming(enabled) => {
                Some(confirmed(enabled, hint))
            }
            Answer::Follows(_) | Answer::Unknown if enabled => Some(NOT_CONFIRMED_ON),
            Answer::Follows(_) | Answer::Unknown => Some(NOT_CONFIRMED_OFF),
            Answer::Keeps => (previous.allows_lan() != enabled).then_some(RUNNING_HOST_KEEPS),
        }
    }

    /// What the command prints once `enabled` is saved over `previous`: the saved line and,
    /// where a host runs, one line about that host. With no host it is the saved line alone.
    fn lines(
        previous: LanHosting,
        enabled: bool,
        answer: Answer,
        hint: CodeHint,
    ) -> Vec<&'static str> {
        let saved = if enabled { SAVED_ON } else { SAVED_OFF };
        let host = host_line(previous, enabled, answer, hint);
        std::iter::once(saved).chain(host).collect()
    }

    /// What the command answers when the save failed for `reason`. The last step of a save
    /// is the flush that makes the new setting outlast a power cut, so a save can fail with
    /// the new setting in place, and a running host goes by what is there. Nothing is
    /// therefore said of what the failure left: `now` is the setting as it was read after
    /// it. Where that is what the command was to save, the running host is waited for and
    /// its line (`host`) follows, as it does after a save. A host is not waited for over a
    /// setting that is not in place: it has nothing to confirm.
    fn unsaved(
        reason: &str,
        enabled: bool,
        now: LanHosting,
        host: impl FnOnce() -> Option<&'static str>,
    ) -> String {
        let saved = match now {
            LanHosting::Enabled => "on",
            LanHosting::Disabled => "off",
            LanHosting::Unreadable(_) | LanHosting::Invalid(_) => {
                "not readable, which a host takes for off"
            }
        };
        let failed =
            format!("Could not save the LAN hosting setting: {reason}. Saved now: {saved}.");
        let is_in_place = now.allows_lan() == enabled;
        let host = is_in_place.then(host).flatten();
        let said: Vec<&str> = std::iter::once(failed.as_str()).chain(host).collect();
        said.join(" ")
    }

    /// Reads the report of the host that answered as `running` until `wait` is over: it
    /// confirms the setting that was saved, or the time for that has passed.
    fn answer(running: &Running, mut wait: Wait) -> Answer {
        // A host that did not say which one it is has no report to wait for.
        if *running == Running::Unreadable {
            return Answer::Unknown;
        }
        let began = Instant::now();
        loop {
            let answer = Answer::of(running, &access::report());
            if wait.is_over(answer, began.elapsed()) {
                return answer;
            }
            std::thread::sleep(POLL);
        }
    }

    /// Asks the host that answered as `running` who keeps it alive. None when it did not
    /// say: the line then says nothing of a pairing code.
    #[cfg(target_os = "macos")]
    fn lifetime(running: &Running) -> Option<HostLifetime> {
        let Running::Instance(instance) = running else {
            return None;
        };
        let stream = rdx_control::connect_host().ok()?;
        crate::installed_host::inspect_lifetime(stream, instance)
    }

    /// A Windows host does not say who keeps it alive. It outlives terminals when a
    /// background owner holds its mark or sign-in startup is installed, and a terminal or
    /// an interface keeps it otherwise. None when the host that answers now is another
    /// one, or when neither could be read.
    #[cfg(all(target_os = "windows", feature = "windows-host-catalog"))]
    fn lifetime(running: &Running) -> Option<HostLifetime> {
        use crate::windows_host::{has_background_owner, starts_at_sign_in};
        let Running::Instance(instance) = running else {
            return None;
        };
        // The connection is closed before anything else is asked: the host serves one
        // local client at a time.
        let observed = {
            let mut client = rdx_control::WindowsHostClient::find().ok()??;
            client.inspect(Duration::from_secs(2)).ok()?
        };
        if observed.instance.as_str() != instance {
            return None;
        }
        let is_background = has_background_owner(observed.process_id) || starts_at_sign_in()?;
        Some(if is_background {
            HostLifetime::Native {}
        } else {
            HostLifetime::Terminal {
                transfer_ready: false,
            }
        })
    }

    /// A Linux host says who keeps it alive, as a macOS host does.
    #[cfg(target_os = "linux")]
    fn lifetime(running: &Running) -> Option<HostLifetime> {
        let Running::Instance(instance) = running else {
            return None;
        };
        crate::linux_host::inspect_lifetime(instance)
    }

    /// A Windows build that cannot host has nothing that tells who keeps a host alive.
    #[cfg(all(target_os = "windows", not(feature = "windows-host-catalog")))]
    fn lifetime(_running: &Running) -> Option<HostLifetime> {
        None
    }

    /// Asks the running host which one it is, waits for its report, and gives what the
    /// wait ended on with what `occasion` says of a pairing code beside it. A host is asked
    /// who keeps it alive only once it began to listen: no other line goes by that, and a
    /// host from before the setting was followed is asked nothing but which one it is.
    /// `has_changed` is whether the save changed the setting, and `before` is the report
    /// as it was read just before the save.
    fn found(
        enabled: bool,
        has_changed: bool,
        before: &Report,
        occasion: Occasion,
    ) -> (Answer, CodeHint) {
        let running = crate::host_access::running_host();
        let before = Answer::of(&running, before);
        let answer = answer(&running, Wait::new(enabled, has_changed, before));
        let hint = if enabled && answer == Answer::Follows(LanState::On) {
            CodeHint::of(occasion, || lifetime(&running))
        } else {
            CodeHint::None
        };
        (answer, hint)
    }

    /// Saves the setting and gives what the running host did about it, saying nothing: the
    /// app's switch (`ops::setting`). Err with the save's failure where nothing was saved.
    pub fn change(enabled: bool) -> Result<Heard, String> {
        let previous = hosting::installed();
        let has_changed = previous.allows_lan() != enabled;
        let before = access::report();
        // A save that failed after the new file took its place (its folder's flush) leaves
        // the setting in effect: what is installed now decides, as the CLI's readback does.
        if let Err(error) = hosting::set_installed(enabled) {
            if hosting::installed().allows_lan() != enabled {
                return Err(error.to_string());
            }
        }
        let running = crate::host_access::running_host();
        let before = Answer::of(&running, &before);
        Ok(answer(&running, Wait::new(enabled, has_changed, before)).heard(enabled))
    }

    /// Saves the setting and says what became of it. The saved line is printed before the
    /// wait for the running host, so that a host that takes long does not hold it back.
    /// The host's report is read once before the save, for the wait to tell the host's
    /// answer from a word that was there already ([`Wait`]).
    pub fn apply(enabled: bool, occasion: Occasion, output: &mut impl Write) -> Result<(), String> {
        let previous = hosting::installed();
        let has_changed = previous.allows_lan() != enabled;
        let before = access::report();
        if let Err(error) = hosting::set_installed(enabled) {
            let host = || {
                let (answer, hint) = found(enabled, has_changed, &before, occasion);
                host_line(previous, enabled, answer, hint)
            };
            let now = hosting::installed();
            return Err(unsaved(&error.to_string(), enabled, now, host));
        }
        let mut print = |lines: &[&str]| {
            let written = lines.iter().try_for_each(|line| writeln!(output, "{line}"));
            written.map_err(|_| crate::OUTPUT_ERROR.to_string())
        };
        let saved = lines(previous, enabled, Answer::NoHost, CodeHint::None);
        print(&saved)?;
        let (answer, hint) = found(enabled, has_changed, &before, occasion);
        let said = lines(previous, enabled, answer, hint);
        print(&said[saved.len()..])
    }

    /// What `rdx host lan` answers in a run that `RDX_STATE_DIR` isolates: it would show the
    /// installed RDX's setting and host.
    const ISOLATED_VIEW: &str = "LAN hosting is a setting of the installed RDX, so it is not read while RDX_STATE_DIR is set.";

    /// What `rdx host lan` says: the saved setting, then what the running host does about
    /// it, and nothing of a host where none runs.
    fn shown_line(saved: LanHosting, answer: Answer) -> String {
        let saved = match saved {
            LanHosting::Enabled => "LAN hosting is saved as on.",
            LanHosting::Disabled => "LAN hosting is saved as off.",
            LanHosting::Unreadable(_) | LanHosting::Invalid(_) => {
                "The saved LAN hosting setting cannot be read, which a host takes for off."
            }
        };
        let host = match answer {
            Answer::NoHost => return saved.to_owned(),
            Answer::Follows(LanState::On) => "The running host listens on this network.",
            Answer::Follows(LanState::Off) => "The running host listens on no local network.",
            Answer::Follows(LanState::Pending) => "The running host has confirmed neither that it listens on this network nor that it stopped.",
            Answer::Keeps => "The running host keeps the LAN hosting setting it started with until it restarts.",
            Answer::Unknown => UNCHECKED_HOST,
        };
        format!("{saved} {host}")
    }

    /// Where LAN hosting stands from an already-read setting, running host, and settled report.
    pub fn current_line_with(saved: LanHosting, running: &Running, report: &Report) -> String {
        shown_line(saved, Answer::of(running, report))
    }

    /// Where LAN hosting stands, saved and in the running host, as one sentence. An isolated
    /// run reads neither the installed setting nor the host.
    pub fn current_line(is_isolated: bool) -> String {
        if is_isolated {
            return ISOLATED_VIEW.to_owned();
        }
        let running = crate::host_access::running_host();
        let (_, report) = Standing::read_with_report(&running);
        current_line_with(hosting::installed(), &running, &report)
    }

    /// `rdx host lan`: where LAN hosting stands, saved and in the running host. It saves
    /// nothing.
    pub(super) fn show(is_isolated: bool, output: &mut impl Write) -> Result<(), String> {
        let line = current_line(is_isolated);
        writeln!(output, "{line}").map_err(|_| crate::OUTPUT_ERROR.to_string())
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::host_access::rule::REPORT_WAIT;
        use crate::host_confirm::{CONFIRM_WAIT, PREDATING_WAIT};
        use rdx_session::access::HostReport;
        use rdx_session::lan::hosting::{Invalidity, ReadFailure};
        use LanHosting::{Disabled, Enabled};

        /// A setting that the system failed to read, and one that was read and is wrong. A
        /// host keeps LAN hosting on over a few reads of the first and not of the second,
        /// and the command says the same of both.
        const UNREADABLE: LanHosting = LanHosting::Unreadable(ReadFailure::Busy);
        const INVALID: LanHosting = LanHosting::Invalid(Invalidity::Damaged);

        fn report(seed: char, lan_hosting: Option<LanState>) -> Report {
            Report::Present(HostReport {
                instance: seed.to_string().repeat(64).parse().unwrap(),
                lan_hosting,
                tailscale_media: None,
                host_audio: None,
                web_hosting: None,
                guest_direct_p2p: None,
                tailscale_program: None,
                host_mic: None,
            })
        }

        /// The host that answered as instance `a`.
        fn host() -> Running {
            Running::Instance("a".repeat(64))
        }

        /// What `rdx host lan on|off` prints beside a background host that answered as
        /// instance `a`, when `report` is what its wait ended on.
        fn printed(previous: LanHosting, enabled: bool, report: &Report) -> Vec<&'static str> {
            let answer = Answer::of(&host(), report);
            lines(previous, enabled, answer, CodeHint::Command)
        }

        #[test]
        fn with_no_host_only_the_saved_line_is_printed() {
            for previous in [Enabled, Disabled, UNREADABLE, INVALID] {
                for report in [Report::Absent, Report::Unreadable, report('a', None)] {
                    let none = Answer::of(&Running::No, &report);
                    let on = lines(previous, true, none, CodeHint::Command);
                    assert_eq!(on, [SAVED_ON], "{previous:?} {report:?}");
                    let off = lines(previous, false, none, CodeHint::Command);
                    assert_eq!(off, [SAVED_OFF], "{previous:?} {report:?}");
                }
            }
        }

        /// Only the word that confirms the change is said as done, whatever was saved before.
        #[test]
        fn a_host_that_follows_the_setting_gets_one_line_by_the_word_of_its_report() {
            use LanState::{Off, On, Pending};
            for (enabled, word, expected) in [
                (true, On, LISTENING_CODE_HINT),
                (true, Pending, NOT_CONFIRMED_ON),
                (true, Off, NOT_CONFIRMED_ON),
                (false, Off, STOPPED),
                (false, Pending, NOT_CONFIRMED_OFF),
                (false, On, NOT_CONFIRMED_OFF),
            ] {
                let saved = if enabled { SAVED_ON } else { SAVED_OFF };
                for previous in [Enabled, Disabled] {
                    let said = printed(previous, enabled, &report('a', Some(word)));
                    assert_eq!(said, [saved, expected], "{enabled} {word:?} {previous:?}");
                }
            }
        }

        /// The switch prints no pairing code, and a host gives its codes to who keeps it
        /// alive. The line about a host that began to listen names the way that works
        /// there. On macOS and Windows that is `rdx host up` or `c` beside a background
        /// host, and the place a host runs in beside one that a terminal or an interface
        /// keeps alive, where both of those are turned away. A Windows terminal that runs a
        /// host shows its code by itself. That line promises no new code: the command says
        /// it also when the host listened already, and a terminal asks for a new code only
        /// once its host is back on this network or the code on screen runs out. The line
        /// names no way where that is not known. Every other line is the same whoever keeps the host
        /// alive.
        #[test]
        fn a_host_that_began_to_listen_is_said_with_the_way_to_a_code_that_works_for_it() {
            use LanState::{Off, On, Pending};
            const LISTENS: &str = "The running host is listening on this network now.";
            #[cfg(any(
                target_os = "macos",
                all(target_os = "windows", feature = "windows-host-catalog")
            ))]
            const BY_COMMAND: &str = "For a pairing code, press c in rdx tui or run rdx host up.";
            #[cfg(all(target_os = "windows", not(feature = "windows-host-catalog")))]
            const BY_COMMAND: &str =
                "A background host shows no pairing code: for one, run rdx host down, then rdx host.";
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            const AT_OWNER: &str = "For a pairing code, press Enter in the terminal that runs the host, or c on the Host tab if rdx tui runs it.";
            #[cfg(target_os = "windows")]
            const AT_OWNER: &str = "The terminal that runs the host shows its pairing code; if rdx tui runs it, press c on the Host tab.";
            #[cfg(target_os = "linux")]
            const BY_COMMAND: &str = "For a pairing code, press c on the Host tab of rdx tui.";
            for (hint, expected) in [
                (CodeHint::None, LISTENS.to_owned()),
                (CodeHint::Command, format!("{LISTENS} {BY_COMMAND}")),
                (CodeHint::Owner, format!("{LISTENS} {AT_OWNER}")),
            ] {
                let said = lines(Disabled, true, Answer::Follows(On), hint);
                assert_eq!(said, [SAVED_ON, expected.as_str()], "{hint:?}");
                for (enabled, answer) in [
                    (true, Answer::Follows(Pending)),
                    (false, Answer::Follows(Off)),
                    (false, Answer::Follows(On)),
                    (true, Answer::Keeps),
                    (false, Answer::Unknown),
                    (true, Answer::NoHost),
                    (false, Answer::NoHost),
                ] {
                    let unhinted = lines(Disabled, enabled, answer, CodeHint::None);
                    let said = lines(Disabled, enabled, answer, hint);
                    assert_eq!(said, unhinted, "{hint:?} {enabled} {answer:?}");
                }
            }
        }

        /// `rdx host up --lan`, with any start mode, prints a pairing code next or says what
        /// to do for one: it asks the host nothing and names no way to a code. The switch
        /// goes by who keeps the host alive, and names none for a host that did not say or
        /// that is stopping.
        #[test]
        fn the_switch_goes_by_who_keeps_the_host_alive_and_a_start_asks_nothing() {
            let unasked = || -> Option<HostLifetime> { panic!("a start asks nothing") };
            assert_eq!(CodeHint::of(Occasion::Start, unasked), CodeHint::None);
            for (lifetime, expected) in [
                (Some(HostLifetime::Native {}), CodeHint::Command),
                (
                    Some(HostLifetime::Terminal {
                        transfer_ready: false,
                    }),
                    CodeHint::Owner,
                ),
                (
                    Some(HostLifetime::Terminal {
                        transfer_ready: true,
                    }),
                    CodeHint::Owner,
                ),
                (Some(HostLifetime::Stopping {}), CodeHint::None),
                (None, CodeHint::None),
            ] {
                let hint = CodeHint::of(Occasion::Switch, || lifetime);
                assert_eq!(hint, expected, "{lifetime:?}");
            }
        }

        /// A host whose report says nothing of LAN hosting, names another host or is
        /// missing is one that keeps its setting. It is named when the setting changed, as
        /// before.
        #[test]
        fn a_host_without_a_word_on_lan_hosting_keeps_its_setting_until_it_restarts() {
            for report in [
                report('a', None),
                report('b', Some(LanState::Off)),
                Report::Absent,
            ] {
                let changed = printed(Enabled, false, &report);
                assert_eq!(changed, [SAVED_OFF, RUNNING_HOST_KEEPS], "{report:?}");
                let repaired = printed(UNREADABLE, true, &report);
                assert_eq!(repaired, [SAVED_ON, RUNNING_HOST_KEEPS], "{report:?}");
                let unchanged = printed(Disabled, false, &report);
                assert_eq!(unchanged, [SAVED_OFF], "{report:?}");
            }
        }

        /// A host of this build follows the setting also when its report cannot be read,
        /// and a host that did not say which one it is may be one. Neither is said to keep
        /// its setting, which would be false of a host that ends a session a second later,
        /// and neither is said to have done anything.
        #[test]
        fn a_host_that_could_not_be_read_is_not_said_to_keep_its_setting() {
            let unread = [
                Answer::of(&host(), &Report::Unreadable),
                Answer::of(&Running::Unreadable, &report('a', Some(LanState::Off))),
                Answer::of(&Running::Unreadable, &Report::Absent),
            ];
            for answer in unread {
                assert_eq!(answer, Answer::Unknown);
                for previous in [Enabled, Disabled, UNREADABLE, INVALID] {
                    let off = lines(previous, false, answer, CodeHint::Command);
                    assert_eq!(off, [SAVED_OFF, NOT_CONFIRMED_OFF], "{previous:?}");
                    let on = lines(previous, true, answer, CodeHint::Command);
                    assert_eq!(on, [SAVED_ON, NOT_CONFIRMED_ON], "{previous:?}");
                }
            }
        }

        #[test]
        fn the_command_waits_only_for_what_a_running_host_may_still_say() {
            use LanState::{Off, On, Pending};
            let almost = |limit: Duration| limit - Duration::from_millis(1);
            for (answer, enabled, limit) in [
                (Answer::Follows(On), true, Duration::ZERO),
                (Answer::Follows(Off), false, Duration::ZERO),
                (Answer::Follows(Pending), true, CONFIRM_WAIT),
                (Answer::Follows(Off), true, CONFIRM_WAIT),
                (Answer::Follows(On), false, CONFIRM_WAIT),
                (Answer::Follows(Pending), false, CONFIRM_WAIT),
                (Answer::Keeps, true, REPORT_WAIT),
                (Answer::Unknown, false, CONFIRM_WAIT),
            ] {
                // Saved over the same setting, so no word can be older than the save.
                let mut wait = Wait::new(enabled, false, answer);
                assert!(wait.is_over(answer, limit), "{answer:?} {enabled}");
                if limit > Duration::ZERO {
                    let is_early = wait.is_over(answer, almost(limit));
                    assert!(!is_early, "{answer:?} {enabled}");
                }
            }
        }

        /// A second switch that overlaps the first finds the report still saying what
        /// the host said before it went by the first: off, while the host is about to
        /// listen. That word is the one the second switch waits for. It was in the
        /// report before the save, which is how it is told from the host's answer: a
        /// report that said another word then has the confirming word from after it.
        #[test]
        fn a_confirming_word_that_may_be_older_than_the_save_is_not_taken_at_once() {
            use LanState::{Off, On, Pending};
            let at = Duration::from_millis;
            for enabled in [true, false] {
                let (confirms, other) = if enabled { (On, Off) } else { (Off, On) };
                let confirms = Answer::Follows(confirms);
                // The host says another word in between: it is at work on the change,
                // and the confirming word after that is its answer.
                for other in [Pending, other] {
                    let mut wait = Wait::new(enabled, true, confirms);
                    assert!(!wait.is_over(confirms, at(0)), "{enabled}");
                    assert!(!wait.is_over(Answer::Follows(other), at(100)));
                    assert!(wait.is_over(confirms, at(200)), "{enabled} {other:?}");
                }
                // The word stays: the host had gone by the setting before the save
                // changed it back, and no read from before the save is believed by now.
                // A report that named no word of this host before the save tells as
                // little of where the confirming word is from.
                let unread = [Answer::Keeps, Answer::Unknown, Answer::NoHost];
                for before in std::iter::once(confirms).chain(unread) {
                    let mut wait = Wait::new(enabled, true, before);
                    let almost = PREDATING_WAIT - at(1);
                    assert!(!wait.is_over(confirms, almost), "{enabled} {before:?}");
                    assert!(!wait.is_over(Answer::Unknown, almost), "{enabled}");
                    assert!(wait.is_over(confirms, PREDATING_WAIT), "{enabled}");
                }
                // The host said another word just before the save, so the confirming
                // word was written after it: the command that finds it at its first
                // read does not sit out the wait.
                for other in [Pending, other] {
                    let mut wait = Wait::new(enabled, true, Answer::Follows(other));
                    assert!(wait.is_over(confirms, at(0)), "{enabled} {other:?}");
                }
            }
        }

        /// A save can fail with the new setting in place, and a running host then goes by
        /// it. A failed save therefore says what is saved now and never that nothing
        /// changed, and where the setting it was to save is in place, what the host did.
        /// A host is not waited for over a setting that is not in place.
        #[test]
        fn a_failed_save_says_what_is_saved_now_and_what_the_host_did_about_it() {
            const FAILED: &str = "Could not save the LAN hosting setting: Synthetic reason.";
            const UNREAD: &str = "Saved now: not readable, which a host takes for off.";
            const OFF: &str = "Saved now: off.";
            // `host` is the line the wait for the host ends on (none with no host), and
            // None where there must be no wait.
            for (enabled, now, host, expected) in [
                (
                    false,
                    Disabled,
                    Some(Some(STOPPED)),
                    format!("{OFF} {STOPPED}"),
                ),
                (
                    false,
                    UNREADABLE,
                    Some(Some(STOPPED)),
                    format!("{UNREAD} {STOPPED}"),
                ),
                (
                    false,
                    INVALID,
                    Some(Some(STOPPED)),
                    format!("{UNREAD} {STOPPED}"),
                ),
                (false, Disabled, Some(None), OFF.to_owned()),
                (
                    true,
                    Enabled,
                    Some(Some(LISTENING_CODE_HINT)),
                    format!("Saved now: on. {LISTENING_CODE_HINT}"),
                ),
                (false, Enabled, None, "Saved now: on.".to_owned()),
                (true, Disabled, None, OFF.to_owned()),
                (true, UNREADABLE, None, UNREAD.to_owned()),
                (true, INVALID, None, UNREAD.to_owned()),
            ] {
                let waited = || host.expect("the host was waited for");
                let said = unsaved("Synthetic reason", enabled, now, waited);
                assert_eq!(said, format!("{FAILED} {expected}"), "{enabled} {now:?}");
            }
        }

        /// `rdx host lan` says what is saved, then what the running host does about it by
        /// the word of its report. With no host only the saved setting is said, and of a
        /// host that could not be read nothing is said to be so.
        #[test]
        fn the_view_says_what_is_saved_and_what_the_running_host_does_about_it() {
            use LanState::{Off, On, Pending};
            const ON: &str = "LAN hosting is saved as on.";
            const OFF: &str = "LAN hosting is saved as off.";
            const UNREAD: &str =
                "The saved LAN hosting setting cannot be read, which a host takes for off.";
            for (saved, answer, host) in [
                (Enabled, Answer::NoHost, None),
                (Disabled, Answer::NoHost, None),
                (UNREADABLE, Answer::NoHost, None),
                (INVALID, Answer::NoHost, None),
                (Enabled, Answer::Follows(On), Some("The running host listens on this network.")),
                (Disabled, Answer::Follows(Off), Some("The running host listens on no local network.")),
                (Enabled, Answer::Follows(Pending), Some("The running host has confirmed neither that it listens on this network nor that it stopped.")),
                (Disabled, Answer::Keeps, Some("The running host keeps the LAN hosting setting it started with until it restarts.")),
                (UNREADABLE, Answer::Unknown, Some("This computer's running host could not be checked.")),
                (INVALID, Answer::Unknown, Some("This computer's running host could not be checked.")),
            ] {
                let saved_line = match saved {
                    Enabled => ON,
                    Disabled => OFF,
                    LanHosting::Unreadable(_) | LanHosting::Invalid(_) => UNREAD,
                };
                let expected = std::iter::once(saved_line).chain(host).collect::<Vec<_>>();
                assert_eq!(shown_line(saved, answer), expected.join(" "), "{answer:?}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Both forms that save are turned away in an isolated run, and the view is not. This
    /// is where `off` is held. Run in a process, it would save the installed RDX's setting
    /// on the computer the tests run on were the refusal ever lost, and the host that runs
    /// there would end the sessions that joined over its network a second later: the
    /// process test runs only `on`.
    #[test]
    fn every_form_that_can_save_is_turned_away_in_an_isolated_run() {
        const HOSTING: &str = "LAN hosting is a setting of the installed RDX, so it is not changed while RDX_STATE_DIR is set.";
        for (words, expected) in [
            (&[][..], None),
            (&["on"][..], Some(HOSTING)),
            (&["off"][..], Some(HOSTING)),
        ] {
            let command = parse(words).unwrap();
            assert_eq!(isolated_refusal(command), expected, "{words:?}");
        }
    }
}
