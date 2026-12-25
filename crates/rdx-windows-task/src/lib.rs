//! Native Task Scheduler registration for a single, current-user Windows host task.
//! A successful Scheduler call does not prove that the RDX host or listener started.

use std::fmt;

#[cfg(target_os = "windows")]
mod windows_task;
#[cfg(target_os = "windows")]
pub use windows_task::{current_user_sid, RunningTaskHandle, TaskScheduler};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TaskName(String);

impl TaskName {
    pub fn new(value: &str) -> Result<Self, TaskError> {
        if value.is_empty()
            || value.len() > 128
            || value.trim() != value
            || matches!(value, "." | "..")
            || !value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b' ' | b'_' | b'-' | b'.'))
        {
            return Err(TaskError::InvalidTaskName);
        }
        Ok(Self(value.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AccountSid(String);

impl AccountSid {
    pub fn new(value: &str) -> Result<Self, TaskError> {
        let mut parts = value.split('-');
        if parts.next() != Some("S")
            || parts.next() != Some("1")
            || parts.clone().count() < 2
            || !parts.all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
        {
            return Err(TaskError::InvalidAccountSid);
        }
        Ok(Self(value.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TaskDefinition {
    name: TaskName,
    executable: String,
    arguments: String,
    owner_sid: AccountSid,
    privileges: Privileges,
    /// Whether the task starts at the account's sign-in. A task without its sign-in trigger
    /// starts only when it is run, as `rdx update` runs one in the signed-in desktop session.
    at_sign_in: bool,
}

/// The run level of the sign-in task: limited (the user's standard token) or the highest the account holds.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Privileges {
    Limited,
    Highest,
}

impl TaskDefinition {
    pub fn new(
        name: TaskName,
        executable: &str,
        arguments: &str,
        owner_sid: AccountSid,
    ) -> Result<Self, TaskError> {
        let local = executable.strip_prefix(r"\\?\").unwrap_or(executable);
        let bytes = local.as_bytes();
        if bytes.len() < 7
            || !bytes[0].is_ascii_alphabetic()
            || bytes[1] != b':'
            || bytes[2] != b'\\'
            || !local.to_ascii_lowercase().ends_with(".exe")
            || executable.contains(['\0', '/', '"'])
            || arguments.contains('\0')
            || local[3..]
                .bytes()
                .any(|b| b < 32 || matches!(b, b':' | b'<' | b'>' | b'|' | b'?' | b'*'))
            || local[3..].split('\\').any(|segment| {
                segment.is_empty() || matches!(segment, "." | "..") || segment.ends_with([' ', '.'])
            })
        {
            return Err(TaskError::InvalidExecutable);
        }
        Ok(Self {
            name,
            executable: executable.to_owned(),
            arguments: arguments.to_owned(),
            owner_sid,
            privileges: Privileges::Limited,
            at_sign_in: true,
        })
    }

    /// This definition without its sign-in trigger: a task that starts only when it is run.
    pub fn run_only_on_demand(self) -> Self {
        Self {
            at_sign_in: false,
            ..self
        }
    }

    pub fn starts_at_sign_in(&self) -> bool {
        self.at_sign_in
    }

    pub fn with_privileges(self, privileges: Privileges) -> Self {
        Self { privileges, ..self }
    }

    pub fn privileges(&self) -> Privileges {
        self.privileges
    }

    /// The privileges with which this definition, at either run level, matches `snapshot`; None when it
    /// matches at neither. Only the account itself, elevated, can register its task at the highest level,
    /// so a task at that level is owned like one at the limited level. Whether its program may run with
    /// administrator rights is the caller's to check: only from a copy nothing but an administrator can
    /// change.
    pub fn matching_privileges(&self, snapshot: &TaskSnapshot) -> Option<Privileges> {
        let privileges = snapshot.principal.run_level.privileges()?;
        self.clone()
            .with_privileges(privileges)
            .matches(snapshot)
            .then_some(privileges)
    }

    /// The Task Scheduler XML of this definition, for a registration that has to run in another (elevated)
    /// process. Its settings are the ones `matches` requires, so the readback of a registered copy is checked
    /// the same way as one registered through the COM definition. The text is ASCII and holds no apostrophe
    /// (anything else is a character reference), so it can stand inside a quoted string of any script.
    pub fn xml(&self) -> String {
        let run_level = match self.privileges {
            Privileges::Limited => "LeastPrivilege",
            Privileges::Highest => "HighestAvailable",
        };
        let sid = escape_xml(self.owner_sid.as_str());
        let command = escape_xml(&self.executable);
        let arguments = escape_xml(&self.arguments);
        let triggers = if self.at_sign_in {
            format!(
                "<Triggers><LogonTrigger><Enabled>true</Enabled><UserId>{sid}</UserId></LogonTrigger></Triggers>"
            )
        } else {
            String::new()
        };
        format!(
            concat!(
                r#"<?xml version="1.0" encoding="UTF-16"?>"#,
                r#"<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">"#,
                "{triggers}",
                r#"<Principals><Principal id="Author"><UserId>{sid}</UserId>"#,
                "<LogonType>InteractiveToken</LogonType><RunLevel>{run_level}</RunLevel></Principal></Principals>",
                "<Settings><MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>",
                "<DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>",
                "<StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>",
                "<AllowHardTerminate>true</AllowHardTerminate><StartWhenAvailable>false</StartWhenAvailable>",
                "<RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>",
                "<AllowStartOnDemand>true</AllowStartOnDemand><Enabled>true</Enabled><Hidden>false</Hidden>",
                "<RunOnlyIfIdle>false</RunOnlyIfIdle><WakeToRun>false</WakeToRun>",
                "<ExecutionTimeLimit>PT0S</ExecutionTimeLimit><Priority>7</Priority></Settings>",
                r#"<Actions Context="Author"><Exec><Command>{command}</Command>"#,
                "<Arguments>{arguments}</Arguments></Exec></Actions></Task>",
            ),
            triggers = triggers,
            sid = sid,
            run_level = run_level,
            command = command,
            arguments = arguments,
        )
    }

    pub fn name(&self) -> &TaskName {
        &self.name
    }

    pub fn executable(&self) -> &str {
        &self.executable
    }

    pub fn arguments(&self) -> &str {
        &self.arguments
    }

    pub fn matches(&self, snapshot: &TaskSnapshot) -> bool {
        self.mismatch_fields(snapshot).is_empty()
    }

    pub fn mismatch_fields(&self, snapshot: &TaskSnapshot) -> Vec<&'static str> {
        let mut fields = Vec::new();
        macro_rules! check {
            ($field:literal, $condition:expr) => {
                if !($condition) {
                    fields.push($field);
                }
            };
        }

        check!("actions.count", snapshot.actions.len() == 1);
        if let Some(action) = snapshot.actions.first() {
            check!("action.kind", action.kind == ActionKind::Exec);
            check!("action.path", action.path == self.executable);
            check!("action.arguments", action.arguments == self.arguments);
            check!(
                "action.working_directory",
                action.working_directory.is_empty()
            );
        }
        check!(
            "triggers.count",
            snapshot.triggers.len() == usize::from(self.at_sign_in)
        );
        if let Some(trigger) = snapshot.triggers.first().filter(|_| self.at_sign_in) {
            check!("trigger.kind", trigger.kind == TriggerKind::Logon);
            check!(
                "trigger.user_sid",
                trigger.user_sid == self.owner_sid.as_str()
            );
            check!("trigger.enabled", trigger.enabled);
            check!("trigger.delay", trigger.delay.is_empty());
            check!("trigger.start_boundary", trigger.start_boundary.is_empty());
            check!("trigger.end_boundary", trigger.end_boundary.is_empty());
            check!(
                "trigger.repetition_interval",
                trigger.repetition_interval.is_empty()
            );
            check!(
                "trigger.repetition_duration",
                trigger.repetition_duration.is_empty()
            );
            check!(
                "trigger.repetition_stop_at_duration_end",
                !trigger.repetition_stop_at_duration_end
            );
            check!(
                "trigger.execution_time_limit",
                trigger.execution_time_limit.is_empty()
            );
        }
        let principal = &snapshot.principal;
        check!(
            "principal.user_sid",
            principal.user_sid == self.owner_sid.as_str()
        );
        check!("principal.group_id", principal.group_id.is_empty());
        check!(
            "principal.logon_type",
            principal.logon_type == LogonType::InteractiveToken
        );
        check!(
            "principal.run_level",
            principal.run_level == RunLevel::of(self.privileges)
        );
        let settings = &snapshot.settings;
        let owned = SettingsSnapshot::owned();
        check!("settings.enabled", settings.enabled == owned.enabled);
        check!("settings.hidden", settings.hidden == owned.hidden);
        check!(
            "settings.allow_demand_start",
            settings.allow_demand_start == owned.allow_demand_start
        );
        check!(
            "settings.multiple_instances",
            settings.multiple_instances == owned.multiple_instances
        );
        check!(
            "settings.restart_count",
            settings.restart_count == owned.restart_count
        );
        check!(
            "settings.restart_interval",
            settings.restart_interval == owned.restart_interval
        );
        check!(
            "settings.run_only_if_idle",
            settings.run_only_if_idle == owned.run_only_if_idle
        );
        check!(
            "settings.stop_if_going_on_batteries",
            settings.stop_if_going_on_batteries == owned.stop_if_going_on_batteries
        );
        check!(
            "settings.disallow_start_if_on_batteries",
            settings.disallow_start_if_on_batteries == owned.disallow_start_if_on_batteries
        );
        check!(
            "settings.run_only_if_network_available",
            settings.run_only_if_network_available == owned.run_only_if_network_available
        );
        check!(
            "settings.execution_time_limit",
            settings.execution_time_limit == owned.execution_time_limit
        );
        check!(
            "settings.start_when_available",
            settings.start_when_available == owned.start_when_available
        );
        check!(
            "settings.wake_to_run",
            settings.wake_to_run == owned.wake_to_run
        );
        check!(
            "settings.allow_hard_terminate",
            settings.allow_hard_terminate == owned.allow_hard_terminate
        );
        check!("settings.priority", settings.priority == owned.priority);
        check!(
            "settings.delete_expired_task_after",
            settings.delete_expired_task_after == owned.delete_expired_task_after
        );
        check!("registered.enabled", snapshot.registered_enabled);
        fields
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TaskSnapshot {
    pub actions: Vec<ActionSnapshot>,
    pub triggers: Vec<TriggerSnapshot>,
    pub principal: PrincipalSnapshot,
    pub settings: SettingsSnapshot,
    pub registered_enabled: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ActionSnapshot {
    pub kind: ActionKind,
    pub path: String,
    pub arguments: String,
    pub working_directory: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ActionKind {
    Exec,
    Other(i32),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TriggerSnapshot {
    pub kind: TriggerKind,
    pub user_sid: String,
    pub enabled: bool,
    pub delay: String,
    pub start_boundary: String,
    pub end_boundary: String,
    pub repetition_interval: String,
    pub repetition_duration: String,
    pub repetition_stop_at_duration_end: bool,
    pub execution_time_limit: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TriggerKind {
    Logon,
    Other(i32),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PrincipalSnapshot {
    pub user_sid: String,
    pub group_id: String,
    pub logon_type: LogonType,
    pub run_level: RunLevel,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LogonType {
    InteractiveToken,
    Other(i32),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RunLevel {
    LeastPrivilege,
    Highest,
    Other(i32),
}

impl RunLevel {
    fn of(privileges: Privileges) -> Self {
        match privileges {
            Privileges::Limited => Self::LeastPrivilege,
            Privileges::Highest => Self::Highest,
        }
    }

    /// The privileges an owned task may carry; any other run level is foreign.
    pub fn privileges(self) -> Option<Privileges> {
        match self {
            Self::LeastPrivilege => Some(Privileges::Limited),
            Self::Highest => Some(Privileges::Highest),
            Self::Other(_) => None,
        }
    }
}

fn escape_xml(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            ' '..='~' => escaped.push(character),
            other => escaped.push_str(&format!("&#x{:X};", u32::from(other))),
        }
    }
    escaped
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SettingsSnapshot {
    pub enabled: bool,
    pub hidden: bool,
    pub allow_demand_start: bool,
    pub multiple_instances: MultipleInstances,
    pub restart_count: i32,
    pub restart_interval: String,
    pub run_only_if_idle: bool,
    pub stop_if_going_on_batteries: bool,
    pub disallow_start_if_on_batteries: bool,
    pub run_only_if_network_available: bool,
    pub execution_time_limit: String,
    pub start_when_available: bool,
    pub wake_to_run: bool,
    pub allow_hard_terminate: bool,
    pub priority: i32,
    pub delete_expired_task_after: String,
}

impl SettingsSnapshot {
    fn owned() -> Self {
        Self {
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
            execution_time_limit: "PT0S".to_owned(),
            start_when_available: false,
            wake_to_run: false,
            allow_hard_terminate: true,
            priority: 7,
            delete_expired_task_after: String::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MultipleInstances {
    IgnoreNew,
    Other(i32),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Registration {
    Created,
    AlreadyOwned,
}

#[derive(Debug)]
pub enum TaskError {
    InvalidTaskName,
    InvalidAccountSid,
    InvalidExecutable,
    InvalidSession,
    AccountMismatch,
    ForeignTask,
    MissingTask,
    RegistrationMismatch,
    #[cfg(target_os = "windows")]
    Windows(windows::core::Error),
}

impl fmt::Display for TaskError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidTaskName => write!(f, "invalid Task Scheduler task name"),
            Self::InvalidAccountSid => write!(f, "invalid account SID"),
            Self::InvalidExecutable => {
                write!(f, "task executable must be an absolute Windows .exe path")
            }
            Self::InvalidSession => write!(f, "target session must be nonzero"),
            Self::AccountMismatch => write!(f, "task owner differs from the current account"),
            Self::ForeignTask => {
                write!(f, "task exists but does not match the expected definition")
            }
            Self::MissingTask => write!(f, "task is absent"),
            Self::RegistrationMismatch => write!(
                f,
                "registered task readback differs from the requested definition"
            ),
            #[cfg(target_os = "windows")]
            Self::Windows(error) => write!(f, "Task Scheduler: {error}"),
        }
    }
}

impl std::error::Error for TaskError {}

#[cfg(target_os = "windows")]
impl From<windows::core::Error> for TaskError {
    fn from(error: windows::core::Error) -> Self {
        Self::Windows(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn expected() -> TaskDefinition {
        TaskDefinition::new(
            TaskName::new("RDX Host").unwrap(),
            r"C:\RDX\rdx-host.exe",
            "host up --managed",
            AccountSid::new("S-1-5-21-1000").unwrap(),
        )
        .unwrap()
    }

    fn owned_snapshot(definition: &TaskDefinition) -> TaskSnapshot {
        TaskSnapshot {
            actions: vec![ActionSnapshot {
                kind: ActionKind::Exec,
                path: definition.executable.clone(),
                arguments: definition.arguments.clone(),
                working_directory: String::new(),
            }],
            triggers: vec![TriggerSnapshot {
                kind: TriggerKind::Logon,
                user_sid: definition.owner_sid.as_str().to_owned(),
                enabled: true,
                delay: String::new(),
                start_boundary: String::new(),
                end_boundary: String::new(),
                repetition_interval: String::new(),
                repetition_duration: String::new(),
                repetition_stop_at_duration_end: false,
                execution_time_limit: String::new(),
            }],
            principal: PrincipalSnapshot {
                user_sid: definition.owner_sid.as_str().to_owned(),
                group_id: String::new(),
                logon_type: LogonType::InteractiveToken,
                run_level: RunLevel::LeastPrivilege,
            },
            settings: SettingsSnapshot::owned(),
            registered_enabled: true,
        }
    }

    #[test]
    fn rejects_task_paths_and_relative_actions() {
        for name in ["", ".", "..", "RDX\\Host", "RDX/Host", " RDX", "RDX:"] {
            assert!(TaskName::new(name).is_err(), "{name:?}");
        }
        assert!(TaskDefinition::new(
            TaskName::new("RDX Host").unwrap(),
            r"rdx-host.exe",
            "",
            AccountSid::new("S-1-5-21-1000").unwrap(),
        )
        .is_err());
        assert!(TaskDefinition::new(
            TaskName::new("RDX Host").unwrap(),
            r"\\?\C:\RDX\rdx-host.exe",
            "",
            AccountSid::new("S-1-5-21-1000").unwrap(),
        )
        .is_ok());
        for path in [
            r"\\server\share\rdx-host.exe",
            r"\\.\C:\RDX\rdx-host.exe",
            r"C:\RDX\..\rdx-host.exe",
            r"\\?\C:\RDX\.\rdx-host.exe",
            r"C:\RDX\rdx:alt.exe",
        ] {
            assert!(TaskDefinition::new(
                TaskName::new("RDX Host").unwrap(),
                path,
                "",
                AccountSid::new("S-1-5-21-1000").unwrap(),
            )
            .is_err());
        }
    }

    #[test]
    fn exact_match_rejects_foreign_changes_and_extra_entries() {
        let definition = expected();
        let snapshot = owned_snapshot(&definition);
        assert!(definition.matches(&snapshot));

        let mut foreign = snapshot.clone();
        foreign.actions.push(foreign.actions[0].clone());
        assert!(!definition.matches(&foreign));
        let mut foreign = snapshot.clone();
        foreign.triggers.push(foreign.triggers[0].clone());
        assert!(!definition.matches(&foreign));
        let mut foreign = snapshot.clone();
        foreign.principal.user_sid = "S-1-5-21-2000".to_owned();
        assert!(!definition.matches(&foreign));
        let mut foreign = snapshot.clone();
        foreign.settings.restart_count = 1;
        assert!(!definition.matches(&foreign));
        let mut foreign = snapshot.clone();
        foreign.settings.hidden = true;
        assert!(!definition.matches(&foreign));
        let mut foreign = snapshot.clone();
        foreign.settings.allow_demand_start = false;
        assert!(!definition.matches(&foreign));
        let mut foreign = snapshot.clone();
        foreign.triggers[0].user_sid = "S-1-5-21-2000".to_owned();
        assert!(!definition.matches(&foreign));
        let mut unnormalized = snapshot.clone();
        unnormalized.principal.user_sid = r"MACHINE\account".to_owned();
        unnormalized.triggers[0].user_sid = r"MACHINE\account".to_owned();
        assert!(!definition.matches(&unnormalized));
        unnormalized.principal.user_sid = definition.owner_sid.as_str().to_owned();
        unnormalized.triggers[0].user_sid = definition.owner_sid.as_str().to_owned();
        assert!(definition.matches(&unnormalized));
        let mut group_principal = snapshot.clone();
        group_principal.principal.user_sid.clear();
        group_principal.principal.group_id = r"BUILTIN\Administrators".to_owned();
        let group_mismatches = definition.mismatch_fields(&group_principal);
        assert!(group_mismatches.contains(&"principal.user_sid"));
        assert!(group_mismatches.contains(&"principal.group_id"));

        let mut all_users_trigger = snapshot.clone();
        all_users_trigger.triggers[0].user_sid.clear();
        assert_eq!(
            definition.mismatch_fields(&all_users_trigger),
            ["trigger.user_sid"]
        );

        let mut many_entries = snapshot.clone();
        many_entries.actions = vec![snapshot.actions[0].clone(); 10];
        many_entries.triggers = vec![snapshot.triggers[0].clone(); 10];
        let many_mismatches = definition.mismatch_fields(&many_entries);
        assert!(many_mismatches.contains(&"actions.count"));
        assert!(many_mismatches.contains(&"triggers.count"));

        let mut foreign = snapshot;
        foreign.actions[0].arguments = "foreign".to_owned();
        assert!(!definition.matches(&foreign));
    }

    /// A task run only on demand is owned only without a trigger, and a sign-in task only
    /// with its one sign-in trigger: neither is taken for the other.
    #[test]
    fn a_task_run_only_on_demand_has_no_trigger_and_is_not_the_sign_in_task() {
        let sign_in = expected();
        let on_demand = expected().run_only_on_demand();
        let mut snapshot = owned_snapshot(&sign_in);
        assert!(sign_in.matches(&snapshot));
        assert_eq!(on_demand.mismatch_fields(&snapshot), ["triggers.count"]);
        snapshot.triggers.clear();
        assert!(on_demand.matches(&snapshot));
        assert_eq!(sign_in.mismatch_fields(&snapshot), ["triggers.count"]);
        assert!(!on_demand.xml().contains("Trigger"));
        assert!(sign_in.xml().contains("<LogonTrigger>"));
    }

    #[test]
    fn run_level_must_match_the_chosen_privileges() {
        let limited = expected();
        let highest = expected().with_privileges(Privileges::Highest);
        let mut elevated = owned_snapshot(&limited);
        elevated.principal.run_level = RunLevel::Highest;

        assert!(limited.matches(&owned_snapshot(&limited)));
        assert!(!limited.matches(&elevated));
        assert!(highest.matches(&elevated));
        assert_eq!(
            highest.mismatch_fields(&owned_snapshot(&limited)),
            ["principal.run_level"]
        );
        assert_eq!(
            limited.matching_privileges(&elevated),
            Some(Privileges::Highest)
        );
        assert_eq!(
            highest.matching_privileges(&owned_snapshot(&limited)),
            Some(Privileges::Limited)
        );
        elevated.principal.run_level = RunLevel::Other(9);
        assert!(!highest.matches(&elevated));
        assert_eq!(limited.matching_privileges(&elevated), None);
        elevated.principal.run_level = RunLevel::Highest;
        elevated.actions[0].arguments = "foreign".to_owned();
        assert_eq!(limited.matching_privileges(&elevated), None);
    }

    #[test]
    fn task_xml_names_the_run_level_and_escapes_every_value() {
        let definition = TaskDefinition::new(
            TaskName::new("RDX Host").unwrap(),
            r"C:\RDX & Zoë\rdx-startup.exe",
            r#"--host "C:\a<b>\rdx.exe" --name 'x'"#,
            AccountSid::new("S-1-5-21-1000").unwrap(),
        )
        .unwrap();
        let limited = definition.xml();
        let highest = definition.with_privileges(Privileges::Highest).xml();

        assert!(limited.contains("<RunLevel>LeastPrivilege</RunLevel>"));
        assert!(!limited.contains("HighestAvailable"));
        assert!(highest.contains("<RunLevel>HighestAvailable</RunLevel>"));
        assert!(highest.contains(r"<Command>C:\RDX &amp; Zo&#xEB;\rdx-startup.exe</Command>"));
        assert!(highest.contains(
            r"<Arguments>--host &quot;C:\a&lt;b&gt;\rdx.exe&quot; --name &apos;x&apos;</Arguments>"
        ));
        assert_eq!(highest.matches("<UserId>S-1-5-21-1000</UserId>").count(), 2);
        assert!(highest.is_ascii() && !highest.contains('\''));
        assert!(highest.contains("<LogonType>InteractiveToken</LogonType>"));
        assert!(highest.contains("<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>"));
        assert!(highest.contains("<DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>"));
        assert!(highest.contains("<StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>"));
    }
}
