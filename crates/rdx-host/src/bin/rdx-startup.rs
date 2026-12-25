#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

#[cfg(all(target_os = "windows", not(target_arch = "x86_64")))]
compile_error!("the Windows startup owner currently supports x86_64 only");

#[cfg(target_os = "windows")]
mod windows {
    use rdx_control::{
        windows_package::{verified_package, PinnedPackage},
        windows_startup::{
            canonical_task_arguments, canonical_task_name, confirmed_stop_matches,
            stopped_target_matches, AutomaticStartCandidate, ListenerStatus, LogonEpoch,
            ObservedHost, StartupDefinition, StartupError, StartupGuard, StartupReceipt,
            StartupState, StartupStore,
        },
        Bootstrap, HostSnapshot, HostTransport, PairingAvailability, WindowsOwnerLease,
    };
    use rdx_windows_lifetime::{JobChild, LaunchMode};
    use rdx_windows_task::{Privileges, TaskDefinition, TaskName, TaskScheduler};
    use std::{
        env,
        ffi::OsString,
        fs, io,
        path::PathBuf,
        process::ExitCode,
        time::{Duration, Instant},
    };
    use windows_sys::Win32::Foundation::{GetLastError, ERROR_FILE_NOT_FOUND};
    use windows_sys::Win32::System::LibraryLoader::{
        SetDefaultDllDirectories, LOAD_LIBRARY_SEARCH_APPLICATION_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32,
    };
    use windows_sys::Win32::System::{
        Pipes::WaitNamedPipeW,
        RemoteDesktop::{
            ProcessIdToSessionId, WTSActive, WTSEnumerateSessionsW, WTSFreeMemory, WTSListen,
            WTSQuerySessionInformationW, WTSUserName, WTS_SESSION_INFOW,
        },
        Threading::GetCurrentProcessId,
    };

    const BOOTSTRAP_LIMIT: Duration = Duration::from_secs(15);
    const LISTENER_LIMIT: Duration = Duration::from_secs(20);
    const STOP_LIMIT: Duration = Duration::from_secs(10);
    /// How long a host that says it is stopping may take to exit. It answers a stop once its
    /// cleanup is over, or after 45 seconds, and `rdx host down` waits 50 seconds for that.
    const STOPPING_LIMIT: Duration = Duration::from_secs(60);
    const CONFIRM_LOCK_LIMIT: Duration = Duration::from_secs(65);
    const POLL: Duration = Duration::from_secs(1);
    const MAX_SESSIONS: u32 = 1024;
    /// A host that stayed up this long starts a fresh restart budget.
    const HEALTHY_RUN: Duration = Duration::from_secs(300);
    /// Consecutive short-lived hosts before the owner gives up and reports failure.
    const MAX_RESTARTS: u32 = 8;
    const FIRST_RESTART_DELAY: Duration = Duration::from_secs(2);
    const MAX_RESTART_DELAY: Duration = Duration::from_secs(60);

    struct RunArgs {
        host: PathBuf,
        host_digest: [u8; 32],
        media_digest: [u8; 32],
    }

    enum Command {
        ComponentInfo,
        Run(RunArgs),
    }

    enum ListenerStep {
        Waiting,
        Active,
        /// The host runs and says that it has nothing to listen on: LAN hosting is off, or
        /// this PC has no address on a network, and Tailscale is not connected. It listens
        /// by itself once one of them is there, which a new host would not do any sooner.
        Unbound,
        /// The host is cleaning up for a stop: one that `rdx host down` asked for over its
        /// own pipe, or its own. Its exit, clean or not, ends the stop, and its lease is
        /// renewed meanwhile.
        Stopping,
        Stopped,
    }

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    enum RestartDecision {
        Restart,
        Halt,
    }

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    enum ReceiptStart {
        CurrentLogon,
        RearmPriorLogon,
    }

    fn invalid(reason: &'static str) -> io::Error {
        io::Error::new(io::ErrorKind::InvalidInput, reason)
    }

    fn parse(args: &[OsString]) -> io::Result<Command> {
        match args {
            [arg] if arg == "--component-info" => Ok(Command::ComponentInfo),
            [run, host_flag, host, host_digest_flag, host_digest, media_digest_flag, media_digest]
                if run == "run"
                    && host_flag == "--host"
                    && host_digest_flag == "--sha256"
                    && media_digest_flag == "--media-sha256" =>
            {
                let host = PathBuf::from(host);
                if !host.is_absolute()
                    || !host
                        .file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.eq_ignore_ascii_case("rdx-host.exe"))
                {
                    return Err(invalid("expected an absolute rdx-host.exe path"));
                }
                Ok(Command::Run(RunArgs {
                    host,
                    host_digest: parse_digest(host_digest)?,
                    media_digest: parse_digest(media_digest)?,
                }))
            }
            _ => Err(invalid(
                "expected --component-info or run --host <absolute rdx-host.exe> --sha256 <digest> --media-sha256 <digest>",
            )),
        }
    }

    fn parse_digest(value: &OsString) -> io::Result<[u8; 32]> {
        let hex = value.to_str().ok_or_else(|| invalid("invalid SHA-256"))?;
        if hex.len() != 64 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(invalid("expected a 64-character SHA-256"));
        }
        let mut expected = [0; 32];
        for (index, byte) in expected.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&hex[index * 2..index * 2 + 2], 16)
                .map_err(|_| invalid("invalid SHA-256"))?;
        }
        Ok(expected)
    }

    fn interactive_session() -> io::Result<u32> {
        let mut session = 0;
        if unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session) } == 0 {
            return Err(io::Error::last_os_error());
        }
        if session == 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "startup owner requires an interactive user session",
            ));
        }
        Ok(session)
    }

    struct WtsBuffer<T>(*mut T);

    impl<T> Drop for WtsBuffer<T> {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { WTSFreeMemory(self.0.cast()) };
            }
        }
    }

    fn session_user(session: u32) -> io::Result<bool> {
        let mut raw = std::ptr::null_mut();
        let mut bytes = 0;
        if unsafe {
            WTSQuerySessionInformationW(
                std::ptr::null_mut(),
                session,
                WTSUserName,
                &mut raw,
                &mut bytes,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let buffer = WtsBuffer(raw);
        if buffer.0.is_null() || !(2..=1024).contains(&bytes) || bytes % 2 != 0 {
            return Err(invalid("interactive session identity is ambiguous"));
        }
        let units = unsafe { std::slice::from_raw_parts(buffer.0, bytes as usize / 2) };
        if units.last() != Some(&0) || units[..units.len() - 1].contains(&0) {
            return Err(invalid("interactive session identity is malformed"));
        }
        Ok(units.len() > 1)
    }

    fn single_interactive_logon(current: u32) -> io::Result<()> {
        let mut raw = std::ptr::null_mut::<WTS_SESSION_INFOW>();
        let mut count = 0;
        if unsafe { WTSEnumerateSessionsW(std::ptr::null_mut(), 0, 1, &mut raw, &mut count) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let buffer = WtsBuffer(raw);
        if buffer.0.is_null() || count == 0 || count > MAX_SESSIONS {
            return Err(invalid("interactive session inventory is ambiguous"));
        }
        let mut found_current = false;
        for session in unsafe { std::slice::from_raw_parts(buffer.0, count as usize) } {
            if session.SessionId == 0 {
                continue;
            }
            let has_user = session_user(session.SessionId)?;
            if session.SessionId == current {
                if found_current || session.State != WTSActive || !has_user {
                    return Err(invalid("startup owner is not in a unique active logon"));
                }
                found_current = true;
            } else if has_user || session.State != WTSListen {
                return Err(invalid("another interactive logon may own startup state"));
            }
        }
        if !found_current {
            return Err(invalid("current interactive logon was not enumerated"));
        }
        Ok(())
    }

    fn listener_step(
        snapshot: &HostSnapshot,
        listened: bool,
        before_deadline: bool,
    ) -> io::Result<ListenerStep> {
        let endpoint = snapshot.endpoints.iter().any(|endpoint| {
            matches!(
                endpoint.transport,
                HostTransport::Tailscale | HostTransport::Lan
            ) && !endpoint.address.ip().is_unspecified()
                && endpoint.address.port() != 0
        });
        // A host says that pairing is unavailable where it offers no LAN hosting and none
        // is on its way: the saved setting keeps it off, or no address is there for it. Its
        // first report says so too, for the two seconds or so before it serves, which is
        // long over when the wait is.
        let has_nothing_to_bind = snapshot.pairing == PairingAvailability::Unavailable;
        match snapshot.listener.as_str() {
            "starting" | "listening" if before_deadline && !endpoint => Ok(ListenerStep::Waiting),
            "starting" if !endpoint && has_nothing_to_bind => Ok(ListenerStep::Unbound),
            "listening" if endpoint => Ok(ListenerStep::Active),
            "stopping" if listened => Ok(ListenerStep::Stopping),
            "stopped" if listened => Ok(ListenerStep::Stopped),
            _ => Err(io::Error::other("host listener failed to start or stopped")),
        }
    }

    /// A running host that lost every endpoint is rebinding (for example while
    /// Tailscale reconnects); only an explicit failure or stop ends supervision. A host in its
    /// stop is kept until it exits, which the owner then confirms, but not past
    /// `STOPPING_LIMIT` from `stopping_since`, when it was first seen stopping.
    fn supervisor_step(
        snapshot: &HostSnapshot,
        stopping_since: &mut Option<Instant>,
        now: Instant,
    ) -> io::Result<ListenerStep> {
        let step = listener_step(snapshot, true, true)?;
        if matches!(step, ListenerStep::Stopping) {
            stopping_since.get_or_insert(now);
        }
        if stopping_since
            .is_some_and(|since| now.saturating_duration_since(since) >= STOPPING_LIMIT)
        {
            return Err(io::Error::other("stopping host did not exit in time"));
        }
        Ok(step)
    }

    fn restart_delay(failures: u32) -> Duration {
        FIRST_RESTART_DELAY
            .saturating_mul(1 << failures.saturating_sub(1).min(5))
            .min(MAX_RESTART_DELAY)
    }

    /// Only the owner that observed this exact host may replace it, and only while
    /// the same-logon receipt still records that host as running.
    fn restart_gate(
        receipt: &StartupReceipt,
        expected: &StartupDefinition,
        current_epoch: &LogonEpoch,
        previous: &ObservedHost,
    ) -> io::Result<RestartDecision> {
        if receipt.definition() != expected || receipt.logon_epoch() != current_epoch {
            return Err(invalid(
                "startup receipt changed while the host was running",
            ));
        }
        match receipt.state() {
            StartupState::Stopped => Ok(RestartDecision::Halt),
            StartupState::Started {
                observed: Some(observed),
            } if observed.pid() == previous.pid() && observed.instance() == previous.instance() => {
                Ok(RestartDecision::Restart)
            }
            StartupState::Started { .. } => {
                Err(invalid("startup receipt records a different host"))
            }
        }
    }

    /// Waits for the host to listen, and gives its lease with what it was seen to do. A
    /// host that has nothing to listen on when the wait is over is kept as it is: with LAN
    /// hosting turned off it listens only once Tailscale is connected, which can be long
    /// after sign-in, and hosts started in its place would use up the restarts meanwhile.
    fn start_until_ready(
        child: &JobChild,
        bootstrap: Bootstrap,
    ) -> io::Result<(WindowsOwnerLease, ListenerStatus)> {
        let proof = bootstrap.nonce.clone();
        let stream = bootstrap.accept_child(child, Instant::now() + BOOTSTRAP_LIMIT)?;
        // This owner has no screen: the host gives a renewed code to a command of the account
        // that asks for one (`rdx host up`, `c` in `rdx tui`) and runs with its rights.
        let mut lease = WindowsOwnerLease::negotiate_background(stream, &proof)?;
        let deadline = Instant::now() + LISTENER_LIMIT;
        loop {
            if child.wait_timeout(Duration::ZERO)?.is_some() {
                return Err(io::Error::other("host exited before listener readiness"));
            }
            match listener_step(lease.snapshot(), false, Instant::now() < deadline)? {
                ListenerStep::Active => return Ok((lease, ListenerStatus::Listening)),
                ListenerStep::Unbound => return Ok((lease, ListenerStatus::Starting)),
                ListenerStep::Waiting => {
                    std::thread::sleep(POLL);
                    lease.renew(Duration::from_secs(5))?;
                }
                ListenerStep::Stopping | ListenerStep::Stopped => unreachable!(),
            }
        }
    }

    fn supervise(child: &JobChild, mut lease: WindowsOwnerLease) -> io::Result<()> {
        let mut stopping_since = None;
        loop {
            if let Some(code) = child.wait_timeout(POLL)? {
                return if code == 0 {
                    Ok(())
                } else {
                    Err(io::Error::other(
                        "host exited without a confirmed clean stop",
                    ))
                };
            }
            let snapshot = match lease.renew(Duration::from_secs(5)) {
                Ok(snapshot) => snapshot,
                // A host that finished its stop ends its lease first and its process after,
                // once its runtime has shut down.
                Err(error) => {
                    return match child.wait_timeout(STOP_LIMIT)? {
                        Some(0) => Ok(()),
                        _ => Err(error),
                    };
                }
            };
            match supervisor_step(&snapshot, &mut stopping_since, Instant::now())? {
                ListenerStep::Active
                | ListenerStep::Waiting
                | ListenerStep::Unbound
                | ListenerStep::Stopping => (),
                ListenerStep::Stopped => {
                    return match child.wait_timeout(STOP_LIMIT)? {
                        Some(0) => Ok(()),
                        _ => Err(io::Error::other("stopped host did not exit cleanly")),
                    };
                }
            }
        }
    }

    fn host_pipe_absent() -> io::Result<()> {
        let unconfirmed = || io::Error::other("host pipe departure is unconfirmed");
        let name: Vec<u16> = rdx_control::host_pipe_name()
            .map_err(|_| unconfirmed())?
            .encode_utf16()
            .chain(Some(0))
            .collect();
        if unsafe { WaitNamedPipeW(name.as_ptr(), 0) } != 0
            || unsafe { GetLastError() } != ERROR_FILE_NOT_FOUND
        {
            return Err(unconfirmed());
        }
        Ok(())
    }

    fn confirm_stopped_child(
        definition: &StartupDefinition,
        package: &PinnedPackage,
        observed: &ObservedHost,
    ) -> io::Result<()> {
        let Some(store) = StartupStore::open_existing()
            .map_err(|_| invalid("protected startup state is unavailable"))?
        else {
            return Ok(());
        };
        let guard = store
            .lock(Instant::now() + CONFIRM_LOCK_LIMIT)
            .map_err(|_| invalid("protected startup state cannot be locked"))?;
        let Some(receipt) = guard
            .read()
            .map_err(|_| invalid("protected startup receipt is invalid"))?
        else {
            return Ok(());
        };
        if !receipt.supports_durable_stop_confirmation()
            || receipt.definition() != definition
            || receipt.logon_epoch() != guard.logon_epoch()
            || confirmed_stop_matches(&receipt, guard.logon_epoch())
            || !stopped_target_matches(
                &receipt,
                observed.pid(),
                observed.instance(),
                guard.logon_epoch(),
            )
        {
            return Ok(());
        }
        single_interactive_logon(guard.logon_epoch().session())?;
        let arguments = canonical_task_arguments(
            definition.host_path(),
            definition.host_pin(),
            definition.media_pin(),
        )
        .map_err(|_| invalid("invalid stopped startup arguments"))?;
        scheduler_matches(definition, &arguments)?;
        package.recheck()?;
        host_pipe_absent()?;
        guard
            .confirm_stop(definition, &receipt)
            .map_err(|_| io::Error::other("stopped host completion could not be recorded"))?;
        Ok(())
    }

    fn receipt_gate(
        receipt: &StartupReceipt,
        expected: &StartupDefinition,
        current_epoch: &LogonEpoch,
    ) -> io::Result<ReceiptStart> {
        if receipt.definition() != expected {
            return Err(invalid(
                "startup receipt does not match the scheduled action",
            ));
        }
        if receipt.logon_epoch() != current_epoch {
            return Ok(ReceiptStart::RearmPriorLogon);
        }
        match receipt.state() {
            StartupState::Started { observed: None } => Ok(ReceiptStart::CurrentLogon),
            StartupState::Started { observed: Some(_) } => {
                Err(invalid("a host was already observed for this logon"))
            }
            StartupState::Stopped => Err(invalid("hosting was stopped for this logon")),
        }
    }

    fn expected_definition(
        args: &RunArgs,
        receipt: &StartupReceipt,
        startup: PathBuf,
    ) -> io::Result<(StartupDefinition, String)> {
        let stored = receipt.definition();
        if args.host != stored.host_path()
            || args.host_digest != stored.host_pin().bytes()
            || args.media_digest != stored.media_pin().bytes()
        {
            return Err(invalid("scheduled arguments do not match receipt pins"));
        }
        let name =
            canonical_task_name().map_err(|_| invalid("unsupported startup task channel"))?;
        let arguments = canonical_task_arguments(&args.host, stored.host_pin(), stored.media_pin())
            .map_err(|_| invalid("invalid scheduled startup arguments"))?;
        let expected = StartupDefinition::new(
            name,
            &arguments,
            startup,
            stored.startup_pin(),
            args.host.clone(),
            stored.host_pin(),
            stored.media_pin(),
        )
        .map_err(|_| invalid("invalid startup receipt definition"))?;
        Ok((expected, arguments))
    }

    /// The run level of the scheduled task, when it is exactly the installed definition.
    fn scheduler_matches(
        definition: &StartupDefinition,
        arguments: &str,
    ) -> io::Result<Privileges> {
        let scheduler =
            TaskScheduler::connect().map_err(|_| invalid("Task Scheduler is unavailable"))?;
        let name = TaskName::new(definition.task_name())
            .map_err(|_| invalid("invalid scheduled task name"))?;
        let path = definition
            .startup_path()
            .to_str()
            .ok_or_else(|| invalid("startup path is not Unicode"))?;
        let expected = TaskDefinition::new(
            name.clone(),
            path,
            arguments,
            scheduler.account_sid().clone(),
        )
        .map_err(|_| invalid("invalid scheduled task definition"))?;
        let Some(snapshot) = scheduler
            .read(&name)
            .map_err(|_| invalid("scheduled task cannot be inspected"))?
        else {
            return Err(invalid("scheduled task is missing"));
        };
        // `rdx host --daemon --elevated` registers the same task at the highest run level.
        expected
            .matching_privileges(&snapshot)
            .ok_or_else(|| invalid("scheduled task differs from the installed definition"))
    }

    /// A task at the highest run level runs its programs with administrator rights and no
    /// prompt, so it may run only a copy nothing but an administrator can change; a limited
    /// task runs the account's own package.
    fn run_level_fits(privileges: Privileges, package: &PinnedPackage) -> io::Result<()> {
        if (privileges == Privileges::Highest) != package.is_admin_only() {
            return Err(invalid(
                "a sign-in task with administrator rights must run an administrator-only copy",
            ));
        }
        Ok(())
    }

    fn startup_gate(
        guard: &StartupGuard,
        args: &RunArgs,
    ) -> io::Result<(StartupDefinition, PinnedPackage)> {
        let receipt = guard
            .read()
            .map_err(|_| invalid("protected startup receipt is invalid"))?;
        let receipt_ref = receipt
            .as_ref()
            .ok_or_else(|| invalid("startup receipt is missing"))?;
        let startup = fs::canonicalize(env::current_exe()?)?;
        let (expected, arguments) = expected_definition(args, receipt_ref, startup)?;
        let receipt_start = receipt_gate(receipt_ref, &expected, guard.logon_epoch())?;
        guard
            .with_startup_decision(&expected, |_, candidate| match candidate {
                AutomaticStartCandidate::NeedsExternalVerification => Ok(()),
                AutomaticStartCandidate::BlockedBySameLogonStop => Err(StartupError::StoppedFence),
            })
            .map_err(|_| invalid("protected startup decision rejected launch"))?;
        let privileges = scheduler_matches(&expected, &arguments)?;
        let package = verified_package(&expected)?;
        run_level_fits(privileges, &package)?;
        if receipt_start == ReceiptStart::RearmPriorLogon {
            package.recheck()?;
            guard
                .rearm_prior_logon(&expected)
                .map_err(|_| invalid("prior logon startup cannot be rearmed"))?;
        }
        Ok((expected, package))
    }

    struct Running {
        child: JobChild,
        lease: WindowsOwnerLease,
        observed: ObservedHost,
        definition: StartupDefinition,
        package: PinnedPackage,
    }

    enum LaunchError {
        /// Startup state or verification forbids launching; never retried.
        Refused(io::Error),
        /// The host did not reach a listening state; a later attempt may succeed.
        Failed(io::Error),
    }

    fn refused(error: io::Error) -> LaunchError {
        LaunchError::Refused(error)
    }

    /// Re-verifies the receipt under a freshly acquired lock after waiting for child readiness
    /// (with the lock released). Returns `Halt` if hosting was stopped meanwhile, `Restart` when
    /// this owner may still publish the observed child, or `Err` if another host or definition
    /// superseded it.
    fn publish_gate(
        receipt: &StartupReceipt,
        expected: &StartupDefinition,
        current_epoch: &LogonEpoch,
        previous: Option<&ObservedHost>,
    ) -> io::Result<RestartDecision> {
        if receipt.definition() != expected || receipt.logon_epoch() != current_epoch {
            return Err(invalid(
                "startup receipt changed while the host was starting",
            ));
        }
        match (previous, receipt.state()) {
            (_, StartupState::Stopped) => Ok(RestartDecision::Halt),
            (None, StartupState::Started { observed: None }) => Ok(RestartDecision::Restart),
            (
                Some(previous),
                StartupState::Started {
                    observed: Some(observed),
                },
            ) if observed.pid() == previous.pid() && observed.instance() == previous.instance() => {
                Ok(RestartDecision::Restart)
            }
            _ => Err(invalid("startup receipt records a different host")),
        }
    }

    /// Best-effort, non-fatal restoration of any orphaned Windows default-microphone switch
    /// persisted in `%LOCALAPPDATA%\RDX\<channel>\virtmic-default.json` after a crashed or
    /// job-terminated `rdx-host.exe`.
    fn reconcile_orphaned_virtual_mic() {
        if let Some(channel_dir) =
            rdx_win_desktop::virtual_mic::default_channel_dir(rdx_control::CHANNEL)
        {
            let _ = rdx_win_desktop::virtual_mic::reconcile_orphaned_default_mic(&channel_dir);
        }
    }

    fn stop_child_and_reconcile(child: &mut JobChild) -> bool {
        let stopped = matches!(child.stop_and_wait(STOP_LIMIT), Ok(Some(_)));
        if stopped {
            reconcile_orphaned_virtual_mic();
        }
        stopped
    }

    /// Verifies the receipt, task, and package under the startup lock, releases the lock while
    /// awaiting child startup and readiness (so `rdx host status`/`down`/`--daemon-remove` never
    /// time out behind `BOOTSTRAP_LIMIT + LISTENER_LIMIT`), then re-acquires the lock briefly to
    /// re-verify and publish the observed host. `Ok(None)` means hosting was stopped.
    fn launch(
        args: &RunArgs,
        session: u32,
        previous: Option<&ObservedHost>,
    ) -> Result<Option<Running>, LaunchError> {
        let store = StartupStore::open_existing()
            .map_err(|_| refused(invalid("protected startup state is unavailable")))?
            .ok_or_else(|| refused(invalid("protected startup state is absent")))?;
        let (definition, package, logon_epoch, bootstrap, mut child) = {
            let guard = store
                .lock(Instant::now() + STOP_LIMIT)
                .map_err(|_| refused(invalid("protected startup state cannot be locked")))?;
            if guard.logon_epoch().session() != session {
                return Err(refused(invalid(
                    "startup owner token and process sessions differ",
                )));
            }
            single_interactive_logon(session).map_err(refused)?;
            let (definition, package) = match previous {
                None => startup_gate(&guard, args).map_err(refused)?,
                Some(previous) => {
                    let receipt = guard
                        .read()
                        .map_err(|_| refused(invalid("protected startup receipt is invalid")))?
                        .ok_or_else(|| refused(invalid("startup receipt is missing")))?;
                    let startup =
                        fs::canonicalize(env::current_exe().map_err(refused)?).map_err(refused)?;
                    let (expected, arguments) =
                        expected_definition(args, &receipt, startup).map_err(refused)?;
                    if restart_gate(&receipt, &expected, guard.logon_epoch(), previous)
                        .map_err(refused)?
                        == RestartDecision::Halt
                    {
                        return Ok(None);
                    }
                    let privileges = scheduler_matches(&expected, &arguments).map_err(refused)?;
                    let package = verified_package(&expected).map_err(refused)?;
                    run_level_fits(privileges, &package).map_err(refused)?;
                    (expected, package)
                }
            };
            let logon_epoch = guard.logon_epoch().clone();
            let bootstrap = Bootstrap::new().map_err(LaunchError::Failed)?;
            let child_args = [
                OsString::from("experimental-windows-owned"),
                OsString::from(&bootstrap.path),
                OsString::from(&bootstrap.nonce),
            ];
            single_interactive_logon(session).map_err(refused)?;
            package.recheck().map_err(refused)?;
            let child = JobChild::spawn(&args.host, &child_args, LaunchMode::NoWindow)
                .map_err(LaunchError::Failed)?;
            (definition, package, logon_epoch, bootstrap, child)
        };
        // StartupStore lock is released across readiness wait and any failure teardown so CLI
        // inspection/stop/uninstall commands are never stalled.
        let ready = start_until_ready(&child, bootstrap);
        let (lease, listener) = match ready {
            Ok(ready) => ready,
            Err(error) => {
                if !stop_child_and_reconcile(&mut child) {
                    return Err(refused(io::Error::other(
                        "host child cleanup could not be confirmed",
                    )));
                }
                return Err(LaunchError::Failed(error));
            }
        };
        enum PublishOutcome {
            Published(ObservedHost),
            Halted,
            Refused(io::Error),
            Failed(io::Error),
        }
        let published = {
            let guard = match store.lock(Instant::now() + STOP_LIMIT) {
                Ok(guard) => guard,
                Err(_) => {
                    if !stop_child_and_reconcile(&mut child) {
                        return Err(refused(io::Error::other(
                            "host child cleanup could not be confirmed",
                        )));
                    }
                    return Err(refused(invalid("protected startup state cannot be locked")));
                }
            };
            if guard.logon_epoch().session() != session || guard.logon_epoch() != &logon_epoch {
                PublishOutcome::Refused(invalid("startup owner token changed while starting"))
            } else {
                match guard.read() {
                    Ok(Some(receipt)) => {
                        match publish_gate(&receipt, &definition, guard.logon_epoch(), previous) {
                            Ok(RestartDecision::Halt) => PublishOutcome::Halted,
                            Err(error) => PublishOutcome::Refused(error),
                            Ok(RestartDecision::Restart) => {
                                match ObservedHost::new(
                                    child.process_id(),
                                    lease.instance().clone(),
                                    listener,
                                ) {
                                    Err(_) => PublishOutcome::Failed(invalid(
                                        "invalid observed host identity",
                                    )),
                                    Ok(observed) => match guard.new_receipt(
                                        definition.clone(),
                                        StartupState::Started {
                                            observed: Some(observed.clone()),
                                        },
                                    ) {
                                        Err(_) => PublishOutcome::Failed(invalid(
                                            "cannot prepare observed startup receipt",
                                        )),
                                        Ok(new_receipt) => match child.wait_timeout(Duration::ZERO)
                                        {
                                            Ok(Some(_)) => {
                                                PublishOutcome::Failed(io::Error::other(
                                                    "host exited before receipt publication",
                                                ))
                                            }
                                            Err(error) => PublishOutcome::Failed(error),
                                            Ok(None) => match guard.write(&new_receipt) {
                                                Ok(()) => PublishOutcome::Published(observed),
                                                Err(_) => PublishOutcome::Failed(invalid(
                                                    "cannot publish observed startup receipt",
                                                )),
                                            },
                                        },
                                    },
                                }
                            }
                        }
                    }
                    Ok(None) => PublishOutcome::Halted,
                    Err(_) => {
                        PublishOutcome::Refused(invalid("protected startup receipt is invalid"))
                    }
                }
            }
        };
        match published {
            PublishOutcome::Published(observed) => Ok(Some(Running {
                child,
                lease,
                observed,
                definition,
                package,
            })),
            PublishOutcome::Halted => {
                drop(lease);
                if !stop_child_and_reconcile(&mut child) {
                    return Err(refused(io::Error::other(
                        "host child cleanup could not be confirmed",
                    )));
                }
                Ok(None)
            }
            PublishOutcome::Refused(error) => {
                drop(lease);
                if !stop_child_and_reconcile(&mut child) {
                    return Err(refused(io::Error::other(
                        "host child cleanup could not be confirmed",
                    )));
                }
                Err(refused(error))
            }
            PublishOutcome::Failed(error) => {
                drop(lease);
                if !stop_child_and_reconcile(&mut child) {
                    return Err(refused(io::Error::other(
                        "host child cleanup could not be confirmed",
                    )));
                }
                Err(LaunchError::Failed(error))
            }
        }
    }

    /// Keeps one host running for this sign-in. A host that crashes, or that never
    /// listens where it has something to listen on, is replaced with bounded backoff;
    /// `host down` ends the loop.
    fn run(args: RunArgs) -> io::Result<()> {
        let session = interactive_session()?;
        reconcile_orphaned_virtual_mic();
        let mut previous: Option<ObservedHost> = None;
        let mut failures = 0u32;
        loop {
            let error = match launch(&args, session, previous.as_ref()) {
                Ok(None) => return Ok(()),
                Err(LaunchError::Refused(error)) => return Err(error),
                Err(LaunchError::Failed(error)) => error,
                Ok(Some(mut running)) => {
                    let started = Instant::now();
                    match supervise(&running.child, running.lease) {
                        Ok(()) => {
                            reconcile_orphaned_virtual_mic();
                            return confirm_stopped_child(
                                &running.definition,
                                &running.package,
                                &running.observed,
                            );
                        }
                        Err(error) => {
                            if !stop_child_and_reconcile(&mut running.child) {
                                return Err(io::Error::other(
                                    "host child cleanup could not be confirmed",
                                ));
                            }
                            if started.elapsed() >= HEALTHY_RUN {
                                failures = 0;
                            }
                            previous = Some(running.observed);
                            error
                        }
                    }
                }
            };
            failures = failures.saturating_add(1);
            if failures > MAX_RESTARTS {
                return Err(error);
            }
            eprintln!("rdx-startup: host stopped unexpectedly ({error}); restarting");
            std::thread::sleep(restart_delay(failures));
        }
    }

    pub fn main() -> ExitCode {
        // A task at the highest run level starts this program with administrator rights; a
        // library it loads by name later comes only from its own folder or System32, never
        // from the working directory or `PATH`, which the account's programs can change.
        if unsafe {
            SetDefaultDllDirectories(
                LOAD_LIBRARY_SEARCH_APPLICATION_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
        } == 0
        {
            eprintln!("rdx-startup: the library search path could not be restricted");
            return ExitCode::FAILURE;
        }
        let args: Vec<_> = env::args_os().skip(1).collect();
        let result = match parse(&args) {
            Ok(Command::ComponentInfo) => {
                println!(
                    "{}",
                    serde_json::json!({
                        "component": "startup-owner",
                        "version": env!("CARGO_PKG_VERSION"),
                        "channel": rdx_control::CHANNEL,
                        "architecture": "x86_64",
                        "control_protocol": rdx_control::CONTROL_PROTOCOL,
                        "session_protocol": rdx_control::SESSION_PROTOCOL,
                        "media_abi": rdx_control::MEDIA_ABI,
                    })
                );
                Ok(())
            }
            Ok(Command::Run(args)) => run(args),
            Err(error) => Err(error),
        };
        match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("rdx-startup: {error}");
                ExitCode::FAILURE
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use rdx_control::windows_startup::Sha256Pin;
        use rdx_control::HostEndpoint;
        use rdx_windows_task::{
            AccountSid, LogonType, MultipleInstances, PrincipalSnapshot, RunLevel,
            SettingsSnapshot, TaskSnapshot,
        };

        fn definition() -> StartupDefinition {
            let host = PathBuf::from(r"C:\RDX\rdx-host.exe");
            let host_pin = Sha256Pin::from_digest([0xab; 32]);
            let media_pin = Sha256Pin::from_digest([0xcd; 32]);
            StartupDefinition::new(
                canonical_task_name().unwrap(),
                &canonical_task_arguments(&host, host_pin, media_pin).unwrap(),
                PathBuf::from(r"C:\RDX\rdx-startup.exe"),
                Sha256Pin::from_digest([0xef; 32]),
                host,
                host_pin,
                media_pin,
            )
            .unwrap()
        }

        fn receipt(
            definition: &StartupDefinition,
            luid: u64,
            logon_time: i64,
            state: StartupState,
        ) -> StartupReceipt {
            serde_json::from_value(serde_json::json!({
                "version": 2,
                "channel": rdx_control::CHANNEL,
                "generation": "a".repeat(64),
                "logon_epoch": {
                    "luid": luid,
                    "logon_time": logon_time,
                    "sid": [1, 1, 0, 0, 0, 0, 0, 5, 21, 0, 0, 0],
                    "session": 1,
                },
                "definition": definition,
                "state": state,
            }))
            .unwrap()
        }

        #[test]
        fn accepts_only_exact_internal_arguments() {
            let host = env::current_exe().unwrap().with_file_name("rdx-host.exe");
            let digest = "ab".repeat(32);
            let args = [
                "run".into(),
                "--host".into(),
                host.into_os_string(),
                "--sha256".into(),
                digest.into(),
                "--media-sha256".into(),
                "cd".repeat(32).into(),
            ];
            let Command::Run(run) = parse(&args).unwrap() else {
                panic!("expected run command")
            };
            assert_eq!(run.host_digest, [0xab; 32]);
            assert_eq!(run.media_digest, [0xcd; 32]);
            assert!(matches!(
                parse(&["--component-info".into()]),
                Ok(Command::ComponentInfo)
            ));
            assert!(parse(&["--component-info".into(), "extra".into()]).is_err());
            assert!(parse(&["run".into(), "--host".into()]).is_err());
        }

        #[test]
        fn rejects_relative_paths_and_malformed_digests() {
            let args = |host: &str, digest: &str| {
                [
                    "run".into(),
                    "--host".into(),
                    host.into(),
                    "--sha256".into(),
                    digest.into(),
                    "--media-sha256".into(),
                    "0".repeat(64).into(),
                ]
            };
            assert!(parse(&args("rdx-host.exe", &"0".repeat(64))).is_err());
            let host = env::current_exe().unwrap().with_file_name("rdx-host.exe");
            let host = host.to_str().unwrap();
            assert!(parse(&args(host, "0")).is_err());
            assert!(parse(&args(host, &"z".repeat(64))).is_err());
            let mut missing_media = args(host, &"0".repeat(64)).to_vec();
            missing_media.pop();
            assert!(parse(&missing_media).is_err());
        }

        #[test]
        fn a_lan_endpoint_is_ready_and_a_lost_endpoint_keeps_supervising() {
            let mut snapshot = HostSnapshot {
                listener: "listening".into(),
                ..HostSnapshot::default()
            };
            snapshot.endpoints.push(HostEndpoint {
                transport: HostTransport::Lan,
                address: "192.0.2.20:49379".parse().unwrap(),
            });
            assert!(matches!(
                listener_step(&snapshot, false, true),
                Ok(ListenerStep::Active)
            ));
            // Tailscale or Wi-Fi going away leaves the host rebinding, not failed.
            snapshot.endpoints.clear();
            snapshot.listener = "starting".into();
            let now = Instant::now();
            assert!(matches!(
                supervisor_step(&snapshot, &mut None, now),
                Ok(ListenerStep::Waiting)
            ));
            snapshot.listener = "failed".into();
            assert!(supervisor_step(&snapshot, &mut None, now).is_err());
        }

        /// `rdx host down` stops the host over its own pipe, and the host says that it is
        /// stopping while its cleanup runs. The owner keeps that host and its lease: one it
        /// ended there would leave the stop unconfirmed, with no host running. A stop that
        /// outlasts the time the host and the command give it is not waited on further.
        #[test]
        fn a_host_in_its_stop_is_kept_until_it_exits() {
            let mut snapshot = HostSnapshot {
                listener: "stopping".into(),
                ..HostSnapshot::default()
            };
            let start = Instant::now();
            let mut since = None;
            assert!(matches!(
                supervisor_step(&snapshot, &mut since, start),
                Ok(ListenerStep::Stopping)
            ));
            // The stop is timed from when it was first seen, whatever the host says next.
            let late = start + Duration::from_secs(59);
            assert!(supervisor_step(&snapshot, &mut since, late).is_ok());
            snapshot.listener = "starting".into();
            assert!(supervisor_step(&snapshot, &mut since, late).is_ok());
            let over = start + Duration::from_secs(60);
            assert!(supervisor_step(&snapshot, &mut since, over).is_err());
            snapshot.listener = "stopping".into();
            assert!(supervisor_step(&snapshot, &mut since, over).is_err());
            snapshot.listener = "failed".into();
            assert!(supervisor_step(&snapshot, &mut None, start).is_err());
        }

        #[test]
        fn restart_delay_grows_and_is_bounded() {
            assert_eq!(restart_delay(1), Duration::from_secs(2));
            assert_eq!(restart_delay(2), Duration::from_secs(4));
            assert!((1..64).all(|n| restart_delay(n) <= Duration::from_secs(60)));
            assert_eq!(restart_delay(u32::MAX), Duration::from_secs(60));
        }

        #[test]
        fn restart_requires_the_exact_host_this_owner_observed() {
            let expected = definition();
            let host = ObservedHost::new(
                42,
                "a".repeat(64).parse().unwrap(),
                ListenerStatus::Listening,
            )
            .unwrap();
            let current = receipt(
                &expected,
                7,
                100,
                StartupState::Started {
                    observed: Some(host.clone()),
                },
            );
            let epoch = current.logon_epoch();
            assert_eq!(
                restart_gate(&current, &expected, epoch, &host).unwrap(),
                RestartDecision::Restart
            );
            let stopped = receipt(&expected, 7, 100, StartupState::Stopped);
            assert_eq!(
                restart_gate(&stopped, &expected, epoch, &host).unwrap(),
                RestartDecision::Halt
            );
            let other = ObservedHost::new(
                43,
                "a".repeat(64).parse().unwrap(),
                ListenerStatus::Listening,
            )
            .unwrap();
            assert!(restart_gate(&current, &expected, epoch, &other).is_err());
            let unobserved = receipt(&expected, 7, 100, StartupState::Started { observed: None });
            assert!(restart_gate(&unobserved, &expected, epoch, &host).is_err());
            let later_logon = receipt(&expected, 7, 101, StartupState::Stopped);
            assert!(restart_gate(&current, &expected, later_logon.logon_epoch(), &host).is_err());
        }

        /// With LAN hosting turned off a host listens only once Tailscale is connected,
        /// which can be long after sign-in. Such a host says that it has nothing to listen
        /// on, and is kept when the wait is over: a host started in its place would listen
        /// no sooner, and after nine of them nothing would host for this sign-in.
        #[test]
        fn a_host_with_nothing_to_listen_on_is_kept_when_the_wait_for_it_is_over() {
            use PairingAvailability::{Closed, Open, StorageFailed, Unavailable, WorkerFailed};
            let mut snapshot = HostSnapshot {
                pairing: Unavailable,
                ..HostSnapshot::default()
            };
            // Tailscale may connect in time, and then the host is seen to listen.
            assert!(matches!(
                listener_step(&snapshot, false, true),
                Ok(ListenerStep::Waiting)
            ));
            assert!(matches!(
                listener_step(&snapshot, false, false),
                Ok(ListenerStep::Unbound)
            ));
            // A host whose LAN hosting is still to come, or failed, is replaced as before.
            for pairing in [Closed, Open, StorageFailed, WorkerFailed] {
                snapshot.pairing = pairing;
                let step = listener_step(&snapshot, false, false);
                assert!(step.is_err(), "{pairing:?}");
            }
            snapshot.pairing = Unavailable;
            snapshot.listener = "failed".into();
            assert!(listener_step(&snapshot, false, false).is_err());
        }

        #[test]
        fn listener_state_requires_readiness_before_clean_stop() {
            // LAN hosting is on its way in this host: it is not one with nothing to listen on.
            let mut snapshot = HostSnapshot {
                pairing: PairingAvailability::Closed,
                ..HostSnapshot::default()
            };
            assert!(matches!(
                listener_step(&snapshot, false, true),
                Ok(ListenerStep::Waiting)
            ));
            assert!(listener_step(&snapshot, false, false).is_err());
            snapshot.listener = "stopped".into();
            assert!(listener_step(&snapshot, false, true).is_err());
            snapshot.listener = "failed".into();
            assert!(listener_step(&snapshot, true, true).is_err());
            snapshot.listener = "listening".into();
            assert!(matches!(
                listener_step(&snapshot, false, true),
                Ok(ListenerStep::Waiting)
            ));
            snapshot.endpoints.push(HostEndpoint {
                transport: HostTransport::Tailscale,
                address: "192.0.2.1:49379".parse().unwrap(),
            });
            assert!(matches!(
                listener_step(&snapshot, false, true),
                Ok(ListenerStep::Active)
            ));
            snapshot.listener = "stopped".into();
            assert!(matches!(
                listener_step(&snapshot, true, true),
                Ok(ListenerStep::Stopped)
            ));
        }

        #[test]
        fn receipt_rearms_prior_logon_and_refuses_same_logon_stop_or_duplicate() {
            let expected = definition();
            let started = receipt(&expected, 7, 100, StartupState::Started { observed: None });
            assert_eq!(
                receipt_gate(&started, &expected, started.logon_epoch()).unwrap(),
                ReceiptStart::CurrentLogon
            );
            let changed = StartupDefinition::new(
                expected.task_name(),
                "changed scheduled action",
                expected.startup_path().to_path_buf(),
                expected.startup_pin(),
                expected.host_path().to_path_buf(),
                expected.host_pin(),
                expected.media_pin(),
            )
            .unwrap();
            assert!(receipt_gate(&started, &changed, started.logon_epoch()).is_err());
            let changed_time = receipt(&expected, 7, 101, StartupState::Started { observed: None });
            assert_eq!(
                receipt_gate(&started, &expected, changed_time.logon_epoch()).unwrap(),
                ReceiptStart::RearmPriorLogon
            );
            let changed_luid = receipt(&expected, 8, 100, StartupState::Started { observed: None });
            assert_eq!(
                receipt_gate(&started, &expected, changed_luid.logon_epoch()).unwrap(),
                ReceiptStart::RearmPriorLogon
            );
            let mut changed_session = serde_json::to_value(&started).unwrap();
            changed_session["logon_epoch"]["session"] = 2.into();
            let changed_session: StartupReceipt = serde_json::from_value(changed_session).unwrap();
            assert_eq!(
                receipt_gate(&started, &expected, changed_session.logon_epoch()).unwrap(),
                ReceiptStart::RearmPriorLogon
            );
            let stopped = receipt(&expected, 7, 100, StartupState::Stopped);
            assert!(receipt_gate(&stopped, &expected, started.logon_epoch()).is_err());
            assert_eq!(
                receipt_gate(&stopped, &expected, changed_time.logon_epoch()).unwrap(),
                ReceiptStart::RearmPriorLogon
            );
            let observed = ObservedHost::new(
                42,
                "a".repeat(64).parse().unwrap(),
                ListenerStatus::Listening,
            )
            .unwrap();
            let already_started = receipt(
                &expected,
                7,
                100,
                StartupState::Started {
                    observed: Some(observed),
                },
            );
            assert!(receipt_gate(&already_started, &expected, started.logon_epoch()).is_err());
            assert_eq!(
                receipt_gate(&already_started, &expected, changed_time.logon_epoch()).unwrap(),
                ReceiptStart::RearmPriorLogon
            );
        }

        #[test]
        fn publish_gate_halts_on_concurrent_stop_and_rejects_superseded_receipt() {
            let expected = definition();
            let initial = receipt(&expected, 7, 100, StartupState::Started { observed: None });
            assert_eq!(
                publish_gate(&initial, &expected, initial.logon_epoch(), None).unwrap(),
                RestartDecision::Restart
            );
            let stopped = receipt(&expected, 7, 100, StartupState::Stopped);
            assert_eq!(
                publish_gate(&stopped, &expected, initial.logon_epoch(), None).unwrap(),
                RestartDecision::Halt
            );
            let observed = ObservedHost::new(
                42,
                "a".repeat(64).parse().unwrap(),
                ListenerStatus::Listening,
            )
            .unwrap();
            let replaced = receipt(
                &expected,
                7,
                100,
                StartupState::Started {
                    observed: Some(observed.clone()),
                },
            );
            assert!(publish_gate(&replaced, &expected, initial.logon_epoch(), None).is_err());
            assert_eq!(
                publish_gate(&replaced, &expected, initial.logon_epoch(), Some(&observed)).unwrap(),
                RestartDecision::Restart
            );
        }

        #[test]
        fn argument_pins_must_equal_committed_receipt() {
            let definition = definition();
            let receipt = receipt(
                &definition,
                7,
                100,
                StartupState::Started { observed: None },
            );
            let mut args = RunArgs {
                host: definition.host_path().to_path_buf(),
                host_digest: definition.host_pin().bytes(),
                media_digest: definition.media_pin().bytes(),
            };
            assert!(
                expected_definition(&args, &receipt, definition.startup_path().to_path_buf())
                    .is_ok()
            );
            args.media_digest[0] ^= 1;
            assert!(
                expected_definition(&args, &receipt, definition.startup_path().to_path_buf())
                    .is_err()
            );
        }

        #[test]
        fn foreign_task_snapshot_is_not_an_owned_registration() {
            let task = TaskDefinition::new(
                TaskName::new("RDX Host").unwrap(),
                r"C:\RDX\rdx-startup.exe",
                "run",
                AccountSid::new("S-1-5-21-123").unwrap(),
            )
            .unwrap();
            let foreign = TaskSnapshot {
                actions: Vec::new(),
                triggers: Vec::new(),
                principal: PrincipalSnapshot {
                    user_sid: "S-1-5-21-123".into(),
                    group_id: String::new(),
                    logon_type: LogonType::InteractiveToken,
                    run_level: RunLevel::LeastPrivilege,
                },
                settings: SettingsSnapshot {
                    enabled: true,
                    hidden: false,
                    allow_demand_start: true,
                    multiple_instances: MultipleInstances::IgnoreNew,
                    restart_count: 0,
                    restart_interval: String::new(),
                    run_only_if_idle: false,
                    stop_if_going_on_batteries: false,
                    disallow_start_if_on_batteries: false,
                    run_only_if_network_available: false,
                    execution_time_limit: "PT0S".into(),
                    start_when_available: false,
                    wake_to_run: false,
                    allow_hard_terminate: true,
                    priority: 7,
                    delete_expired_task_after: String::new(),
                },
                registered_enabled: true,
            };
            assert!(!task.matches(&foreign));
        }

        #[test]
        fn canonical_current_executable_path_is_accepted_by_scheduler_definition() {
            let path = fs::canonicalize(env::current_exe().unwrap()).unwrap();
            let path = path.to_str().unwrap();
            TaskDefinition::new(
                TaskName::new("RDX Host").unwrap(),
                path,
                "run",
                AccountSid::new("S-1-5-21-123").unwrap(),
            )
            .unwrap();
        }
    }
}

#[cfg(target_os = "windows")]
fn main() -> std::process::ExitCode {
    windows::main()
}

#[cfg(not(target_os = "windows"))]
fn main() {
    eprintln!("rdx-startup is available only on Windows");
    std::process::exit(1);
}
