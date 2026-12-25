use std::{marker::PhantomData, mem::size_of, rc::Rc, sync::Arc};

use windows::{
    core::{Interface, BSTR, PCWSTR, PWSTR},
    Win32::{
        Foundation::{
            CloseHandle, LocalFree, HANDLE, HLOCAL, VARIANT_BOOL, VARIANT_FALSE, VARIANT_TRUE,
        },
        Security::{
            Authorization::{ConvertSidToStringSidW, ConvertStringSidToSidW},
            GetTokenInformation, LookupAccountNameW, TokenUser, PSID, SID_NAME_USE, TOKEN_QUERY,
            TOKEN_USER,
        },
        System::{
            Com::{
                CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
                COINIT_MULTITHREADED,
            },
            TaskScheduler::{
                IAction, IExecAction, ILogonTrigger, IRegisteredTask, IRunningTask,
                ITaskDefinition, ITaskFolder, ITaskService, ITaskSettings, ITrigger,
                TaskScheduler as TaskSchedulerClass, TASK_ACTION_EXEC, TASK_CREATE,
                TASK_INSTANCES_IGNORE_NEW, TASK_LOGON_INTERACTIVE_TOKEN, TASK_RUNLEVEL_HIGHEST,
                TASK_RUNLEVEL_LUA, TASK_RUN_USE_SESSION_ID, TASK_TRIGGER_LOGON,
            },
            Threading::{GetCurrentProcess, OpenProcessToken},
            Variant::VARIANT,
        },
    },
};

use crate::{
    AccountSid, ActionKind, ActionSnapshot, LogonType, MultipleInstances, PrincipalSnapshot,
    Privileges, Registration, RunLevel, SettingsSnapshot, TaskDefinition, TaskError, TaskName,
    TaskSnapshot, TriggerKind, TriggerSnapshot,
};

const TASK_NOT_FOUND: i32 = 0x8004_130f_u32 as i32;
const FILE_NOT_FOUND: i32 = 0x8007_0002_u32 as i32;
const RPC_E_CHANGED_MODE: i32 = 0x8001_0106_u32 as i32;
/// Task Scheduler 2.0 caps actions at 32 and triggers at 48; reading up to 64 captures every valid
/// task's full collection while bounding memory even on corrupt counts.
const MAX_SNAPSHOT_ITEMS: i32 = 64;

struct ComApartment {
    uninitialize: bool,
}

impl ComApartment {
    fn initialize() -> Result<Self, TaskError> {
        // SAFETY: initializes COM on the calling thread. `RPC_E_CHANGED_MODE` means the thread
        // already joined another COM apartment (such as STA), so COM calls succeed without
        // pairing a `CoUninitialize` on drop.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_ok() {
            Ok(Self { uninitialize: true })
        } else if hr.0 == RPC_E_CHANGED_MODE {
            Ok(Self {
                uninitialize: false,
            })
        } else {
            hr.ok()?;
            unreachable!()
        }
    }
}

impl Drop for ComApartment {
    fn drop(&mut self) {
        if self.uninitialize {
            // SAFETY: balances the successful `CoInitializeEx` above on the same thread.
            unsafe { CoUninitialize() };
        }
    }
}

pub struct TaskScheduler {
    root: ITaskFolder,
    service: ITaskService,
    account_sid: AccountSid,
    apartment: Arc<ComApartment>,
    _thread_bound: PhantomData<Rc<()>>,
}

impl TaskScheduler {
    pub fn connect() -> Result<Self, TaskError> {
        let apartment = Arc::new(ComApartment::initialize()?);
        let account_sid = current_user_sid()?;
        let service: ITaskService =
            unsafe { CoCreateInstance(&TaskSchedulerClass, None, CLSCTX_INPROC_SERVER)? };
        let empty = VARIANT::default();
        unsafe { service.Connect(&empty, &empty, &empty, &empty)? };
        let root = unsafe { service.GetFolder(&BSTR::from("\\"))? };
        Ok(Self {
            root,
            service,
            account_sid,
            apartment,
            _thread_bound: PhantomData,
        })
    }

    pub fn account_sid(&self) -> &AccountSid {
        &self.account_sid
    }

    pub fn read(&self, name: &TaskName) -> Result<Option<TaskSnapshot>, TaskError> {
        match self.registered_task(name)? {
            Some(task) => Ok(Some(read_snapshot(&task)?)),
            None => Ok(None),
        }
    }

    pub fn register_if_absent(&self, expected: &TaskDefinition) -> Result<Registration, TaskError> {
        self.check_account(expected)?;
        if let Some(snapshot) = self.read(&expected.name)? {
            return if expected.matches(&snapshot) {
                Ok(Registration::AlreadyOwned)
            } else {
                Err(TaskError::ForeignTask)
            };
        }

        let definition = unsafe { self.service.NewTask(0)? };
        configure_definition(&definition, expected)?;
        let empty = VARIANT::default();
        unsafe {
            self.root.RegisterTaskDefinition(
                &BSTR::from(expected.name.as_str()),
                &definition,
                TASK_CREATE.0,
                &empty,
                &empty,
                TASK_LOGON_INTERACTIVE_TOKEN,
                &empty,
            )?
        };
        match self.read(&expected.name)? {
            Some(snapshot) if expected.matches(&snapshot) => Ok(Registration::Created),
            _ => Err(TaskError::RegistrationMismatch),
        }
    }

    pub fn run_owned(
        &self,
        expected: &TaskDefinition,
        session_id: u32,
    ) -> Result<RunningTaskHandle, TaskError> {
        if session_id == 0 || session_id > i32::MAX as u32 {
            return Err(TaskError::InvalidSession);
        }
        self.check_account(expected)?;
        let task = self.owned_task(expected)?;
        let running = unsafe {
            task.RunEx(
                &VARIANT::default(),
                TASK_RUN_USE_SESSION_ID.0,
                session_id as i32,
                &BSTR::new(),
            )?
        };
        Ok(RunningTaskHandle {
            running,
            _apartment: Arc::clone(&self.apartment),
            _thread_bound: PhantomData,
        })
    }

    pub fn remove_owned(&self, expected: &TaskDefinition) -> Result<bool, TaskError> {
        self.check_account(expected)?;
        let Some(task) = self.registered_task(&expected.name)? else {
            return Ok(false);
        };
        if !expected.matches(&read_snapshot(&task)?) {
            return Err(TaskError::ForeignTask);
        }
        unsafe {
            self.root
                .DeleteTask(&BSTR::from(expected.name.as_str()), 0)?
        };
        Ok(true)
    }

    fn owned_task(&self, expected: &TaskDefinition) -> Result<IRegisteredTask, TaskError> {
        let task = self
            .registered_task(&expected.name)?
            .ok_or(TaskError::MissingTask)?;
        if !expected.matches(&read_snapshot(&task)?) {
            return Err(TaskError::ForeignTask);
        }
        Ok(task)
    }

    fn registered_task(&self, name: &TaskName) -> Result<Option<IRegisteredTask>, TaskError> {
        match unsafe { self.root.GetTask(&BSTR::from(name.as_str())) } {
            Ok(task) => Ok(Some(task)),
            Err(error) if matches!(error.code().0, TASK_NOT_FOUND | FILE_NOT_FOUND) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    fn check_account(&self, expected: &TaskDefinition) -> Result<(), TaskError> {
        if expected.owner_sid == self.account_sid {
            Ok(())
        } else {
            Err(TaskError::AccountMismatch)
        }
    }
}

pub struct RunningTaskHandle {
    running: IRunningTask,
    _apartment: Arc<ComApartment>,
    _thread_bound: PhantomData<Rc<()>>,
}

impl RunningTaskHandle {
    pub fn instance_guid(&self) -> Result<String, TaskError> {
        Ok(unsafe { self.running.InstanceGuid()? }.to_string())
    }

    pub fn stop(&self) -> Result<(), TaskError> {
        unsafe { self.running.Stop()? };
        Ok(())
    }
}

struct Token(HANDLE);

impl Drop for Token {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

pub fn current_user_sid() -> Result<AccountSid, TaskError> {
    let mut raw = HANDLE::default();
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw)? };
    let token = Token(raw);
    let mut needed = 0;
    let _ = unsafe { GetTokenInformation(token.0, TokenUser, None, 0, &mut needed) };
    if needed < size_of::<TOKEN_USER>() as u32 {
        return Err(TaskError::InvalidAccountSid);
    }
    let words = (needed as usize).div_ceil(size_of::<usize>());
    let mut buffer = vec![0usize; words];
    unsafe {
        GetTokenInformation(
            token.0,
            TokenUser,
            Some(buffer.as_mut_ptr().cast()),
            needed,
            &mut needed,
        )?
    };
    let token_user = unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() };
    AccountSid::new(&sid_to_string(token_user.User.Sid)?)
}

fn configure_definition(
    definition: &ITaskDefinition,
    expected: &TaskDefinition,
) -> Result<(), TaskError> {
    let principal = unsafe { definition.Principal()? };
    unsafe {
        principal.SetUserId(&BSTR::from(expected.owner_sid.as_str()))?;
        principal.SetLogonType(TASK_LOGON_INTERACTIVE_TOKEN)?;
        principal.SetRunLevel(match expected.privileges {
            Privileges::Limited => TASK_RUNLEVEL_LUA,
            Privileges::Highest => TASK_RUNLEVEL_HIGHEST,
        })?;
    }

    let settings = unsafe { definition.Settings()? };
    unsafe {
        settings.SetEnabled(VARIANT_TRUE)?;
        settings.SetHidden(VARIANT_FALSE)?;
        settings.SetAllowDemandStart(VARIANT_TRUE)?;
        settings.SetMultipleInstances(TASK_INSTANCES_IGNORE_NEW)?;
        settings.SetRestartCount(0)?;
        settings.SetRunOnlyIfIdle(VARIANT_FALSE)?;
        settings.SetStopIfGoingOnBatteries(VARIANT_FALSE)?;
        settings.SetDisallowStartIfOnBatteries(VARIANT_FALSE)?;
        settings.SetRunOnlyIfNetworkAvailable(VARIANT_FALSE)?;
        settings.SetExecutionTimeLimit(&BSTR::from("PT0S"))?;
        settings.SetStartWhenAvailable(VARIANT_FALSE)?;
        settings.SetWakeToRun(VARIANT_FALSE)?;
        settings.SetAllowHardTerminate(VARIANT_TRUE)?;
        settings.SetPriority(7)?;
    }

    if expected.at_sign_in {
        let trigger = unsafe { definition.Triggers()?.Create(TASK_TRIGGER_LOGON)? };
        let logon: ILogonTrigger = trigger.cast()?;
        unsafe { logon.SetUserId(&BSTR::from(expected.owner_sid.as_str()))? };
    }

    let action = unsafe { definition.Actions()?.Create(TASK_ACTION_EXEC)? };
    let exec: IExecAction = action.cast()?;
    unsafe {
        exec.SetPath(&BSTR::from(expected.executable.as_str()))?;
        exec.SetArguments(&BSTR::from(expected.arguments.as_str()))?;
    }
    Ok(())
}

fn read_snapshot(task: &IRegisteredTask) -> Result<TaskSnapshot, TaskError> {
    let definition = unsafe { task.Definition()? };
    let actions = unsafe { definition.Actions()? };
    let mut action_count = 0;
    unsafe { actions.Count(&mut action_count)? };
    if action_count < 0 {
        return Err(TaskError::ForeignTask);
    }
    let read_actions = action_count.min(MAX_SNAPSHOT_ITEMS);
    let mut action_snapshots = Vec::with_capacity(read_actions as usize);
    for index in 1..=read_actions {
        action_snapshots.push(read_action(&unsafe { actions.get_Item(index)? })?);
    }

    let triggers = unsafe { definition.Triggers()? };
    let mut trigger_count = 0;
    unsafe { triggers.Count(&mut trigger_count)? };
    if trigger_count < 0 {
        return Err(TaskError::ForeignTask);
    }
    let read_triggers = trigger_count.min(MAX_SNAPSHOT_ITEMS);
    let mut trigger_snapshots = Vec::with_capacity(read_triggers as usize);
    for index in 1..=read_triggers {
        trigger_snapshots.push(read_trigger(&unsafe { triggers.get_Item(index)? })?);
    }

    let principal = unsafe { definition.Principal()? };
    let mut logon = TASK_LOGON_INTERACTIVE_TOKEN;
    let mut run_level = TASK_RUNLEVEL_LUA;
    unsafe {
        principal.LogonType(&mut logon)?;
        principal.RunLevel(&mut run_level)?;
    }
    let principal = PrincipalSnapshot {
        user_sid: normalize_identity(&read_string(|p| unsafe { principal.UserId(p) })?)?,
        group_id: read_string(|p| unsafe { principal.GroupId(p) })?,
        logon_type: if logon == TASK_LOGON_INTERACTIVE_TOKEN {
            LogonType::InteractiveToken
        } else {
            LogonType::Other(logon.0)
        },
        run_level: if run_level == TASK_RUNLEVEL_LUA {
            RunLevel::LeastPrivilege
        } else if run_level == TASK_RUNLEVEL_HIGHEST {
            RunLevel::Highest
        } else {
            RunLevel::Other(run_level.0)
        },
    };
    let settings = read_settings(&unsafe { definition.Settings()? })?;
    Ok(TaskSnapshot {
        actions: action_snapshots,
        triggers: trigger_snapshots,
        principal,
        settings,
        registered_enabled: unsafe { task.Enabled()? }.0 != 0,
    })
}

fn read_action(action: &IAction) -> Result<ActionSnapshot, TaskError> {
    let mut kind = TASK_ACTION_EXEC;
    unsafe { action.Type(&mut kind)? };
    if kind != TASK_ACTION_EXEC {
        return Ok(ActionSnapshot {
            kind: ActionKind::Other(kind.0),
            path: String::new(),
            arguments: String::new(),
            working_directory: String::new(),
        });
    }
    let exec: IExecAction = action.cast()?;
    Ok(ActionSnapshot {
        kind: ActionKind::Exec,
        path: read_string(|p| unsafe { exec.Path(p) })?,
        arguments: read_string(|p| unsafe { exec.Arguments(p) })?,
        working_directory: read_string(|p| unsafe { exec.WorkingDirectory(p) })?,
    })
}

fn read_trigger(trigger: &ITrigger) -> Result<TriggerSnapshot, TaskError> {
    let mut kind = TASK_TRIGGER_LOGON;
    unsafe { trigger.Type(&mut kind)? };
    if kind != TASK_TRIGGER_LOGON {
        return Ok(TriggerSnapshot {
            kind: TriggerKind::Other(kind.0),
            user_sid: String::new(),
            enabled: false,
            delay: String::new(),
            start_boundary: String::new(),
            end_boundary: String::new(),
            repetition_interval: String::new(),
            repetition_duration: String::new(),
            repetition_stop_at_duration_end: false,
            execution_time_limit: String::new(),
        });
    }
    let logon: ILogonTrigger = trigger.cast()?;
    let repetition = unsafe { trigger.Repetition()? };
    Ok(TriggerSnapshot {
        kind: TriggerKind::Logon,
        user_sid: normalize_identity(&read_string(|p| unsafe { logon.UserId(p) })?)?,
        enabled: read_bool(|p| unsafe { trigger.Enabled(p) })?,
        delay: read_string(|p| unsafe { logon.Delay(p) })?,
        start_boundary: read_string(|p| unsafe { trigger.StartBoundary(p) })?,
        end_boundary: read_string(|p| unsafe { trigger.EndBoundary(p) })?,
        repetition_interval: read_string(|p| unsafe { repetition.Interval(p) })?,
        repetition_duration: read_string(|p| unsafe { repetition.Duration(p) })?,
        repetition_stop_at_duration_end: read_bool(|p| unsafe { repetition.StopAtDurationEnd(p) })?,
        execution_time_limit: read_string(|p| unsafe { trigger.ExecutionTimeLimit(p) })?,
    })
}

fn read_settings(settings: &ITaskSettings) -> Result<SettingsSnapshot, TaskError> {
    let mut instances = TASK_INSTANCES_IGNORE_NEW;
    let mut restart_count = 0;
    unsafe {
        settings.MultipleInstances(&mut instances)?;
        settings.RestartCount(&mut restart_count)?;
    }
    Ok(SettingsSnapshot {
        enabled: read_bool(|p| unsafe { settings.Enabled(p) })?,
        hidden: read_bool(|p| unsafe { settings.Hidden(p) })?,
        allow_demand_start: read_bool(|p| unsafe { settings.AllowDemandStart(p) })?,
        multiple_instances: if instances == TASK_INSTANCES_IGNORE_NEW {
            MultipleInstances::IgnoreNew
        } else {
            MultipleInstances::Other(instances.0)
        },
        restart_count,
        restart_interval: read_string(|p| unsafe { settings.RestartInterval(p) })?,
        run_only_if_idle: read_bool(|p| unsafe { settings.RunOnlyIfIdle(p) })?,
        stop_if_going_on_batteries: read_bool(|p| unsafe { settings.StopIfGoingOnBatteries(p) })?,
        disallow_start_if_on_batteries: read_bool(|p| unsafe {
            settings.DisallowStartIfOnBatteries(p)
        })?,
        run_only_if_network_available: read_bool(|p| unsafe {
            settings.RunOnlyIfNetworkAvailable(p)
        })?,
        execution_time_limit: read_string(|p| unsafe { settings.ExecutionTimeLimit(p) })?,
        start_when_available: read_bool(|p| unsafe { settings.StartWhenAvailable(p) })?,
        wake_to_run: read_bool(|p| unsafe { settings.WakeToRun(p) })?,
        allow_hard_terminate: read_bool(|p| unsafe { settings.AllowHardTerminate(p) })?,
        priority: {
            let mut priority = 0;
            unsafe { settings.Priority(&mut priority)? };
            priority
        },
        delete_expired_task_after: read_string(|p| unsafe { settings.DeleteExpiredTaskAfter(p) })?,
    })
}

fn read_string(
    getter: impl FnOnce(*mut BSTR) -> windows::core::Result<()>,
) -> Result<String, TaskError> {
    let mut value = BSTR::new();
    getter(&mut value)?;
    Ok(value.to_string())
}

fn read_bool(
    getter: impl FnOnce(*mut VARIANT_BOOL) -> windows::core::Result<()>,
) -> Result<bool, TaskError> {
    let mut value = VARIANT_FALSE;
    getter(&mut value)?;
    Ok(value.0 != 0)
}

fn normalize_identity(raw: &str) -> Result<String, TaskError> {
    if raw.is_empty() {
        return Ok(String::new());
    }
    let wide: Vec<u16> = raw.encode_utf16().chain(std::iter::once(0)).collect();
    let value = PCWSTR(wide.as_ptr());
    if value_is_sid(wide.as_slice()) {
        let mut sid = PSID::default();
        if unsafe { ConvertStringSidToSidW(value, &mut sid) }.is_ok() {
            let text = sid_to_string(sid);
            let _ = unsafe { LocalFree(Some(HLOCAL(sid.0))) };
            return text;
        }
    }

    let mut sid_bytes = 0;
    let mut domain_chars = 0;
    let mut use_kind = SID_NAME_USE::default();
    let _ = unsafe {
        LookupAccountNameW(
            PCWSTR::null(),
            value,
            None,
            &mut sid_bytes,
            None,
            &mut domain_chars,
            &mut use_kind,
        )
    };
    if sid_bytes > 0 && sid_bytes <= 1024 && domain_chars > 0 && domain_chars <= 1024 {
        let mut sid = vec![0usize; (sid_bytes as usize).div_ceil(size_of::<usize>())];
        let mut domain = vec![0u16; domain_chars as usize];
        let sid_ptr = PSID(sid.as_mut_ptr().cast());
        if unsafe {
            LookupAccountNameW(
                PCWSTR::null(),
                value,
                Some(sid_ptr),
                &mut sid_bytes,
                Some(PWSTR(domain.as_mut_ptr())),
                &mut domain_chars,
                &mut use_kind,
            )
        }
        .is_ok()
        {
            return sid_to_string(sid_ptr);
        }
    }

    // Unresolvable non-SID account names (e.g. a foreign task naming a deleted account) stay
    // unnormalized so `TaskDefinition::matches` rejects the task as foreign instead of
    // misclassifying it as `SchedulerUnavailable` / `Unreadable`.
    if AccountSid::new(raw).is_err() {
        Ok(raw.to_owned())
    } else {
        Err(TaskError::InvalidAccountSid)
    }
}

fn value_is_sid(value: &[u16]) -> bool {
    value.starts_with(&[b'S' as u16, b'-' as u16])
}

fn sid_to_string(sid: PSID) -> Result<String, TaskError> {
    let mut text = PWSTR::null();
    unsafe { ConvertSidToStringSidW(sid, &mut text)? };
    let result = unsafe { text.to_string() }.map_err(|_| TaskError::InvalidAccountSid);
    let _ = unsafe { LocalFree(Some(HLOCAL(text.0.cast()))) };
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Com::COINIT_APARTMENTTHREADED;

    #[test]
    fn com_apartment_accepts_existing_sta_without_uninitializing_it() {
        let handle = std::thread::spawn(|| {
            // SAFETY: thread-local STA initialization paired with CoUninitialize below.
            let sta = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
            assert!(sta.is_ok(), "STA init failed: {sta:?}");
            let apartment = ComApartment::initialize().expect("STA caller must be accepted");
            assert!(
                !apartment.uninitialize,
                "RPC_E_CHANGED_MODE must not call CoUninitialize on drop"
            );
            drop(apartment);
            unsafe { CoUninitialize() };
        });
        handle.join().unwrap();
    }

    #[test]
    fn normalize_identity_handles_empty_and_s_prefixed_non_sid_names() {
        assert_eq!(normalize_identity("").unwrap(), "");
        let name = r"S-NONEXISTENT-HOST\ghost";
        assert_eq!(normalize_identity(name).unwrap(), name);
    }
}
