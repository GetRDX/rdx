#[cfg(not(target_os = "windows"))]
fn main() {
    eprintln!("This example requires Windows.");
}

#[cfg(target_os = "windows")]
mod native {
    use std::{
        error::Error,
        fs,
        io::Write,
        path::{Path, PathBuf},
        thread,
        time::{Duration, Instant, SystemTime, UNIX_EPOCH},
    };

    use rdx_windows_task::{
        AccountSid, Registration, TaskDefinition, TaskError, TaskName, TaskScheduler,
    };
    use windows::{
        core::{PCWSTR, PWSTR},
        Win32::{
            Foundation::{CloseHandle, LocalFree, HLOCAL},
            Security::{
                Authorization::ConvertSidToStringSidW, LookupAccountNameW, PSID, SID_NAME_USE,
            },
            System::{
                RemoteDesktop::{
                    ProcessIdToSessionId, WTSActive, WTSDomainName, WTSEnumerateSessionsW,
                    WTSFreeMemory, WTSQuerySessionInformationW, WTSUserName, WTS_SESSION_INFOW,
                },
                Threading::{GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
            },
        },
    };

    pub fn main() -> Result<(), Box<dyn Error>> {
        let args: Vec<_> = std::env::args_os().collect();
        if args.len() == 3 && args[1] == "--child" {
            let mut session = 0;
            unsafe { ProcessIdToSessionId(std::process::id(), &mut session)? };
            fs::write(
                PathBuf::from(&args[2]),
                format!("{} {session}", std::process::id()),
            )?;
            thread::sleep(Duration::from_secs(60));
            return Ok(());
        }
        if args.len() == 4 && args[1] == "--inspect" {
            let scheduler = TaskScheduler::connect()?;
            let name = TaskName::new(&args[2].to_string_lossy())?;
            let scratch = PathBuf::from(&args[3]);
            let definition = smoke_definition(&scheduler, name, &scratch)?;
            let snapshot = scheduler.read(definition.name())?.ok_or("task is absent")?;
            report_mismatch(&definition, &snapshot);
            return Ok(());
        }
        if args.len() == 4 && args[1] == "--recover" {
            let scheduler = TaskScheduler::connect()?;
            let name = TaskName::new(&args[2].to_string_lossy())?;
            let scratch = PathBuf::from(&args[3]);
            let expected_folder = name
                .as_str()
                .strip_prefix("RDX Smoke ")
                .map(|suffix| format!("rdx-task-smoke-{}", suffix.replace(' ', "-")));
            if !scratch.is_dir()
                || !scratch
                    .file_name()
                    .is_some_and(|folder| expected_folder.as_deref() == folder.to_str())
                || scratch.join("marker.txt").exists()
            {
                return Err("scratch is not the expected unrun smoke directory".into());
            }
            for entry in fs::read_dir(&scratch)? {
                if entry?.file_name() != "smoke.exe" {
                    return Err("scratch contains an unexpected entry".into());
                }
            }
            let definition = smoke_definition(&scheduler, name, &scratch)?;
            if !scheduler.remove_owned(&definition)? || scheduler.read(definition.name())?.is_some()
            {
                return Err("exact task removal was not confirmed".into());
            }
            fs::remove_file(scratch.join("smoke.exe"))?;
            fs::remove_dir(&scratch)?;
            println!("Exact smoke task and owned scratch were removed.");
            return Ok(());
        }
        if args.len() != 1 {
            return Err("unexpected arguments".into());
        }

        let scheduler = TaskScheduler::connect()?;
        let session = single_current_user_session(scheduler.account_sid())?;
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis();
        let scratch =
            std::env::temp_dir().join(format!("rdx-task-smoke-{}-{nonce}", std::process::id()));
        fs::create_dir(&scratch)?;
        let executable = scratch.join("smoke.exe");
        fs::copy(std::env::current_exe()?, &executable)?;
        let marker = scratch.join("marker.txt");
        let name = TaskName::new(&format!("RDX Smoke {} {nonce}", std::process::id()))?;
        let definition = smoke_definition(&scheduler, name, &scratch)?;
        let evidence = PathBuf::from(std::env::var_os("RDX_TASK_SMOKE_EVIDENCE_FILE").ok_or(
            "set RDX_TASK_SMOKE_EVIDENCE_FILE to a new path under ignored .codex/evidence",
        )?);
        if !evidence.is_absolute() {
            return Err("evidence file path must be absolute".into());
        }
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(evidence)?;
        writeln!(file, "task_name={}", definition.name().as_str())?;
        writeln!(file, "scratch={}", scratch.display())?;
        file.sync_all()?;

        let registration = scheduler.register_if_absent(&definition);
        if matches!(registration, Err(TaskError::RegistrationMismatch)) {
            if let Some(snapshot) = scheduler.read(definition.name())? {
                report_mismatch(&definition, &snapshot);
            }
        }
        if registration? != Registration::Created {
            return Err("unique smoke task already existed".into());
        }
        let mut running = None;
        let check = (|| -> Result<(), Box<dyn Error>> {
            let handle = scheduler.run_owned(&definition, session)?;
            let _instance = handle.instance_guid()?;
            running = Some(handle);
            let (pid, actual_session) = wait_for_marker(&marker)?;
            if actual_session != session {
                return Err("marked process ran in the wrong session".into());
            }
            let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)? };
            let result = (|| -> Result<(), Box<dyn Error>> {
                let mut observed_session = 0;
                unsafe { ProcessIdToSessionId(pid, &mut observed_session)? };
                if observed_session != session {
                    return Err("marked PID belongs to a different session".into());
                }
                running.as_ref().unwrap().stop()?;
                wait_for_exit(process)?;
                Ok(())
            })();
            let _ = unsafe { CloseHandle(process) };
            result
        })();

        if check.is_err() {
            if let Some(handle) = &running {
                let _ = handle.stop();
            }
        }
        let removed = scheduler.remove_owned(&definition)?;
        if !removed || scheduler.read(definition.name())?.is_some() {
            return Err("smoke task removal was not confirmed".into());
        }
        check?;
        fs::remove_file(&marker)?;
        fs::remove_file(&executable)?;
        fs::remove_dir(&scratch)?;
        println!("Task Scheduler smoke passed: exact task and process were removed.");
        Ok(())
    }

    fn smoke_definition(
        scheduler: &TaskScheduler,
        name: TaskName,
        scratch: &Path,
    ) -> Result<TaskDefinition, Box<dyn Error>> {
        let executable = fs::canonicalize(scratch.join("smoke.exe"))?;
        let marker = scratch.join("marker.txt");
        Ok(TaskDefinition::new(
            name,
            executable.to_str().ok_or("non-Unicode executable path")?,
            &format!("--child \"{}\"", marker.display()),
            scheduler.account_sid().clone(),
        )?)
    }

    fn report_mismatch(definition: &TaskDefinition, snapshot: &rdx_windows_task::TaskSnapshot) {
        let differences = definition.mismatch_fields(snapshot);
        eprintln!("snapshot mismatch fields: {differences:?}");
        if differences.contains(&"action.path") {
            let observed = snapshot
                .actions
                .first()
                .map(|action| action.path.as_str())
                .unwrap_or("");
            let style = |path: &str| {
                if path.starts_with(r"\\?\") {
                    "verbatim local path"
                } else if path.as_bytes().get(1) == Some(&b':') {
                    "local drive path"
                } else {
                    "other path form"
                }
            };
            eprintln!(
                "action.path forms: requested={}, observed={}",
                style(definition.executable()),
                style(observed)
            );
        }
    }

    fn wait_for_marker(path: &Path) -> Result<(u32, u32), Box<dyn Error>> {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Ok(text) = fs::read_to_string(path) {
                let mut parts = text.split_ascii_whitespace();
                let pid = parts.next().ok_or("marker has no PID")?.parse()?;
                let session = parts.next().ok_or("marker has no session")?.parse()?;
                if parts.next().is_some() {
                    return Err("marker has extra fields".into());
                }
                return Ok((pid, session));
            }
            if Instant::now() >= deadline {
                return Err("timed out waiting for the marked process".into());
            }
            thread::sleep(Duration::from_millis(100));
        }
    }

    fn wait_for_exit(process: windows::Win32::Foundation::HANDLE) -> Result<(), Box<dyn Error>> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let mut code = 259;
            unsafe { GetExitCodeProcess(process, &mut code)? };
            if code != 259 {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err("marked process remained active after stopping its task".into());
            }
            thread::sleep(Duration::from_millis(100));
        }
    }

    fn single_current_user_session(current: &AccountSid) -> Result<u32, Box<dyn Error>> {
        let mut raw = std::ptr::null_mut::<WTS_SESSION_INFOW>();
        let mut count = 0;
        unsafe { WTSEnumerateSessionsW(None, 0, 1, &mut raw, &mut count)? };
        if raw.is_null() {
            return Err("no interactive sessions were enumerated".into());
        }
        if count == 0 || count > 1024 {
            unsafe { WTSFreeMemory(raw.cast()) };
            return Err("unexpected interactive session count".into());
        }
        let sessions = unsafe { std::slice::from_raw_parts(raw, count as usize) };
        let candidates: Vec<_> = sessions
            .iter()
            .filter(|session| session.SessionId != 0 && session.State == WTSActive)
            .map(|session| session.SessionId)
            .collect();
        unsafe { WTSFreeMemory(raw.cast()) };
        let [session] = candidates.as_slice() else {
            return Err("expected exactly one nonzero active interactive session".into());
        };
        let user = session_text(*session, WTSUserName)?;
        let domain = session_text(*session, WTSDomainName)?;
        if user.is_empty() || domain.is_empty() {
            return Err("interactive session has no account identity".into());
        }
        let observed = account_sid(&format!("{domain}\\{user}"))?;
        if &observed != current {
            return Err("interactive session belongs to a different account".into());
        }
        Ok(*session)
    }

    fn session_text(
        session: u32,
        kind: windows::Win32::System::RemoteDesktop::WTS_INFO_CLASS,
    ) -> Result<String, Box<dyn Error>> {
        let mut raw = PWSTR::null();
        let mut bytes = 0;
        unsafe { WTSQuerySessionInformationW(None, session, kind, &mut raw, &mut bytes)? };
        if raw.is_null() || bytes < 2 {
            if !raw.is_null() {
                unsafe { WTSFreeMemory(raw.0.cast()) };
            }
            return Err("session identity field is absent".into());
        }
        let text = unsafe { raw.to_string() };
        unsafe { WTSFreeMemory(raw.0.cast()) };
        Ok(text?)
    }

    fn account_sid(name: &str) -> Result<AccountSid, Box<dyn Error>> {
        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        let mut sid_bytes = 0;
        let mut domain_chars = 0;
        let mut use_kind = SID_NAME_USE::default();
        let _ = unsafe {
            LookupAccountNameW(
                PCWSTR::null(),
                PCWSTR(wide.as_ptr()),
                None,
                &mut sid_bytes,
                None,
                &mut domain_chars,
                &mut use_kind,
            )
        };
        if sid_bytes == 0 || domain_chars == 0 {
            return Err("could not resolve interactive account SID".into());
        }
        let mut sid = vec![0usize; (sid_bytes as usize).div_ceil(std::mem::size_of::<usize>())];
        let mut domain = vec![0u16; domain_chars as usize];
        let psid = PSID(sid.as_mut_ptr().cast());
        unsafe {
            LookupAccountNameW(
                PCWSTR::null(),
                PCWSTR(wide.as_ptr()),
                Some(psid),
                &mut sid_bytes,
                Some(PWSTR(domain.as_mut_ptr())),
                &mut domain_chars,
                &mut use_kind,
            )?
        };
        let mut raw_text = PWSTR::null();
        unsafe { ConvertSidToStringSidW(psid, &mut raw_text)? };
        let text = unsafe { raw_text.to_string() };
        let _ = unsafe { LocalFree(Some(HLOCAL(raw_text.0.cast()))) };
        Ok(AccountSid::new(&text?)?)
    }
}

#[cfg(target_os = "windows")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    native::main()
}
