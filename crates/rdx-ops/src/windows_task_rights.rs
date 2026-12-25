//! Changes to sign-in startup that need administrator rights (`rdx host --daemon
//! --elevated`). A task at the highest run level runs its program with administrator rights
//! and no prompt, so it never runs the account's own package, which any program of the
//! account can change: in one elevated step, RDX copies the pinned package into a folder
//! under `Program Files` that only administrators can change, checks the copy against its
//! pins and registers the task to run that copy. Removing the task removes the copy in the
//! same way. An elevated process runs the step in PowerShell directly; a standard process of
//! an administrator runs it after Windows' approval prompt (UAC), as `rdx host
//! allow-firewall` runs its change. Every result is read back here: what the elevated
//! process reports is never taken as what it did.

use rdx_win_desktop::firewall::{self, Elevation, Route};
use rdx_windows_task::{TaskDefinition, TaskScheduler};
use rdx_words::host as words;
use std::{
    io::{self, Write},
    mem::size_of,
    path::Path,
    ptr::null_mut,
    time::Duration,
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, HANDLE},
    Security::{
        GetTokenInformation, TokenElevationType, TokenElevationTypeLimited, TOKEN_ELEVATION_TYPE,
        TOKEN_QUERY,
    },
    System::Threading::{GetCurrentProcess, OpenProcessToken},
};

/// How long the change may run once PowerShell has started; approval has no limit.
const CHANGE_LIMIT: Duration = Duration::from_secs(120);
/// `TASK_CREATE` of `ITaskFolder::RegisterTask`: fails where a task of the name exists.
#[cfg(feature = "windows-host-catalog")]
const CREATE: u32 = 2;
/// The removal script's exit when the task it was to remove is not exactly the owned one.
const TASK_CHANGED: u32 = 5;
/// The removal script's exit when the task is gone and the copy could not be deleted.
const COPY_RETAINED: u32 = 3;
/// The files of a host package, as `rdx_control::windows_package` requires them.
#[cfg(feature = "windows-host-catalog")]
const PACKAGE_FILES: [&str; 4] = [
    "rdx-component.json",
    "rdx-host.exe",
    "rdx-startup.exe",
    "rdx_media.dll",
];
/// The first lines of every elevated script. PowerShell loads a module from `PSModulePath`
/// whenever a script names one of its commands, and the account's own programs can set that
/// variable, so it is reset to the system's modules and autoloading is off; the scripts name
/// no module command, only .NET types and Task Scheduler's COM class. `Text` decodes the
/// literals of [`literal`], as the firewall's change scripts decode theirs.
const PREAMBLE: &str = r#"$env:PSModulePath = [IO.Path]::Combine($PSHOME, 'Modules')
$PSModuleAutoLoadingPreference = 'None'
$ErrorActionPreference = 'Stop'
function Text($value) { [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($value)) }"#;
/// Task Scheduler's COM class (`CLSID_TaskScheduler`), named by its CLSID, not a ProgID.
const SCHEDULER: &str = "[Guid]'0f87369f-a4e5-4cfc-bd3e-73e6154572dd'";
/// Read and execute (`FILE_GENERIC_READ | FILE_GENERIC_EXECUTE`).
#[cfg(feature = "windows-host-catalog")]
const READ_EXECUTE: &str = "0x1200a9";

const REMOVAL_FAILED: &str = "Exact Windows startup task could not be removed.";
const OWNERSHIP_CHANGED: &str =
    "Installed host ownership changed. Startup registration was retained.";

/// How this process makes a change that needs administrator rights.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Rights {
    /// It runs elevated: PowerShell runs the change directly.
    Held,
    /// An administrator's standard process: Windows asks this same account for approval.
    Approval,
}

/// Which way, from the process token's elevation type and the route an elevated change
/// takes. A standard account is refused: its approval would come from another account,
/// whose PowerShell would act as that account, and its own highest run level is its limited
/// one.
fn rights_of(elevation: TOKEN_ELEVATION_TYPE, route: Route) -> Result<Rights, &'static str> {
    let is_limited = elevation == TokenElevationTypeLimited;
    match route {
        Route::Elevated => Ok(Rights::Held),
        Route::Uac if is_limited => Ok(Rights::Approval),
        Route::NoDesktop if is_limited => Err(words::ELEVATED_NO_DESKTOP),
        Route::Uac | Route::NoDesktop => Err(words::ELEVATED_NOT_ADMINISTRATOR),
    }
}

/// How this process can make a change that needs administrator rights, or the sentence that
/// says why it cannot. A token that cannot be read gives none.
pub(crate) fn rights() -> Result<Rights, &'static str> {
    let elevation = elevation_type().ok_or(words::ELEVATED_NOT_ADMINISTRATOR)?;
    rights_of(elevation, firewall::route())
}

fn elevation_type() -> Option<TOKEN_ELEVATION_TYPE> {
    struct Token(HANDLE);
    impl Drop for Token {
        fn drop(&mut self) {
            unsafe { CloseHandle(self.0) };
        }
    }
    let mut raw = null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw) } == 0 {
        return None;
    }
    let token = Token(raw);
    let mut elevation: TOKEN_ELEVATION_TYPE = 0;
    let mut size = 0;
    let read = unsafe {
        GetTokenInformation(
            token.0,
            TokenElevationType,
            (&mut elevation as *mut TOKEN_ELEVATION_TYPE).cast(),
            size_of::<TOKEN_ELEVATION_TYPE>() as u32,
            &mut size,
        )
    };
    (read != 0 && size as usize == size_of::<TOKEN_ELEVATION_TYPE>()).then_some(elevation)
}

fn failure(message: &'static str) -> io::Error {
    io::Error::other(message)
}

/// The pinned package to copy into the administrator-only folder, and the SHA-256 of each
/// program in it (lowercase hex), which the copy must have.
#[cfg(feature = "windows-host-catalog")]
pub(crate) struct AdminCopy<'a> {
    /// The verified package in the account's component cache.
    pub source: &'a Path,
    /// Its folder under [`rdx_control::elevated_component_root`].
    pub destination: &'a Path,
    pub startup_sha256: String,
    pub host_sha256: String,
    pub media_sha256: String,
}

/// Copies the package into the administrator-only folder and registers `task`, which runs the
/// copy at the highest run level, where no task of its name exists. `confirm` reads back that
/// the copy is verified and administrator-only and the task is exactly `task`; when the step
/// ended without that, the task it registered is removed again, with its copy.
#[cfg(feature = "windows-host-catalog")]
pub(crate) fn install(
    scheduler: &TaskScheduler,
    task: &TaskDefinition,
    copy: &AdminCopy<'_>,
    rights: Rights,
    output: &mut impl Write,
    confirm: impl Fn() -> bool,
) -> io::Result<()> {
    let script = install_script(task, copy)?;
    let route = ask(rights, words::ELEVATED_ASKING, output)?;
    let has_ended = match run(&script, route) {
        Ok(0) if confirm() => return Ok(()),
        Ok(_) => true,
        Err(Elevation::Declined) => return Err(failure(words::ELEVATED_DECLINED)),
        Err(Elevation::Failed) => return Err(failure(words::ELEVATED_FAILED)),
        // Still running, or ended in a way that could not be read: it may yet change more.
        Err(Elevation::TimedOut | Elevation::Unknown | Elevation::Exited(_)) => false,
    };
    let task_read = scheduler.read(task.name());
    let copy_absent = std::fs::symlink_metadata(copy.destination)
        .is_err_and(|error| error.kind() == io::ErrorKind::NotFound);
    if !has_ended {
        return Err(failure(words::ELEVATED_UNCONFIRMED));
    }
    let is_registered = match task_read {
        Ok(None) if copy_absent => return Err(failure(words::ELEVATED_FAILED)),
        Ok(Some(snapshot)) => task.matches(&snapshot),
        _ => false,
    };
    if !is_registered {
        return Err(failure(words::ELEVATED_UNCONFIRMED));
    }
    // The task this step registered is not confirmed, so it is removed, as a failed install
    // rolls back; only a removal read back as complete says nothing changed.
    match remove(scheduler, task, copy.destination, rights, output) {
        Ok(Removed::Fully) => Err(failure(words::ELEVATED_FAILED)),
        Ok(Removed::CopyRetained) | Err(_) => Err(failure(words::ELEVATED_UNCONFIRMED)),
    }
}

/// What a removal of a task at the highest run level left.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Removed {
    /// The task and its administrator-only copy are gone.
    Fully,
    /// The task is gone; the copy could not be deleted (a program in it still ran).
    CopyRetained,
}

/// Removes the task that exactly matches `task`, a task at the highest run level, and the
/// administrator-only copy at `destination` it runs. The elevated step reads the task again
/// and removes nothing when it is not exactly `task`; the removal is read back here.
pub(crate) fn remove(
    scheduler: &TaskScheduler,
    task: &TaskDefinition,
    destination: &Path,
    rights: Rights,
    output: &mut impl Write,
) -> io::Result<Removed> {
    let is_owned = scheduler
        .read(task.name())
        .ok()
        .flatten()
        .is_some_and(|snapshot| task.matches(&snapshot));
    if !is_owned {
        return Err(failure(OWNERSHIP_CHANGED));
    }
    let script = remove_script(task, destination)?;
    let route = ask(rights, words::ELEVATED_ASKING_REMOVAL, output)?;
    let exit = run(&script, route).map_err(|outcome| match outcome {
        Elevation::TimedOut | Elevation::Unknown => failure(words::ELEVATED_UNCONFIRMED),
        Elevation::Declined | Elevation::Failed | Elevation::Exited(_) => {
            failure(words::ELEVATED_REMOVAL_NOT_APPROVED)
        }
    })?;
    if exit == TASK_CHANGED {
        return Err(failure(OWNERSHIP_CHANGED));
    }
    match scheduler.read(task.name()) {
        Ok(None) => {}
        Ok(Some(snapshot)) if exit != 0 && task.matches(&snapshot) => {
            return Err(failure(REMOVAL_FAILED));
        }
        _ => return Err(failure(words::ELEVATED_UNCONFIRMED)),
    }
    let copy_absent = std::fs::symlink_metadata(destination)
        .is_err_and(|error| error.kind() == io::ErrorKind::NotFound);
    match (exit, copy_absent) {
        (0, true) => Ok(Removed::Fully),
        (0 | COPY_RETAINED, false) => Ok(Removed::CopyRetained),
        _ => Err(failure(words::ELEVATED_UNCONFIRMED)),
    }
}

/// Removes the task that exactly matches `task`, a limited one, through Task Scheduler:
/// true when it was removed, false when no task of its name exists.
pub(crate) fn remove_limited(scheduler: &TaskScheduler, task: &TaskDefinition) -> io::Result<bool> {
    scheduler
        .remove_owned(task)
        .map_err(|_| failure(REMOVAL_FAILED))
}

/// The route the elevated step takes, saying first that Windows will ask where it does.
fn ask(rights: Rights, asking: &str, output: &mut impl Write) -> io::Result<Route> {
    match rights {
        Rights::Held => Ok(Route::Elevated),
        Rights::Approval => {
            writeln!(output, "{asking}")?;
            output.flush()?;
            Ok(Route::Uac)
        }
    }
}

/// Runs `script` in an elevated PowerShell and waits for it: its exit code, or how it did
/// not run to its end. A waiting thread that ended without saying gives a result unread.
fn run(script: &str, route: Route) -> Result<u32, Elevation> {
    let worker = firewall::start_powershell(&firewall::encode_command(script), CHANGE_LIMIT, route);
    match worker.join().unwrap_or(Elevation::Unknown) {
        Elevation::Exited(code) => Ok(code),
        other => Err(other),
    }
}

/// A PowerShell expression for `value`: its UTF-8 in base64, decoded by the script's `Text`
/// function, so no character of a path can end the literal or be read as code. The whole
/// script is encoded once more for the command line, which Windows caps at 32,767
/// characters; UTF-8 keeps the doubly encoded literals at half the length UTF-16 gave them.
fn literal(value: &str) -> String {
    firewall::text(value)
}

/// A path as PowerShell's file APIs take it: a local drive path, without the `\\?\` prefix.
fn local_path(path: &Path) -> io::Result<String> {
    let text = path
        .to_str()
        .ok_or_else(|| failure(words::ELEVATED_FAILED))?;
    let local = text.strip_prefix(r"\\?\").unwrap_or(text);
    let bytes = local.as_bytes();
    if bytes.len() < 3 || !bytes[0].is_ascii_alphabetic() || &bytes[1..3] != b":\\" {
        return Err(failure(words::ELEVATED_FAILED));
    }
    Ok(local.to_owned())
}

#[cfg(feature = "windows-host-catalog")]
/// Security of the shared folders (`RDX`, the channel, `elevated-host`): administrators and
/// SYSTEM change them, everyone may read and enter them.
fn shared_folder_sddl() -> String {
    format!("O:BAG:BAD:PAI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;;{READ_EXECUTE};;;BU)")
}

#[cfg(feature = "windows-host-catalog")]
/// Security of the account's own folders and the copy: administrators and SYSTEM change
/// them, the account reads and runs what they hold.
fn own_sddl(sid: &str, inherit: bool) -> String {
    let flags = if inherit { "OICI" } else { "" };
    format!("O:BAG:BAD:PAI(A;{flags};FA;;;SY)(A;{flags};FA;;;BA)(A;{flags};{READ_EXECUTE};;;{sid})")
}

#[cfg(feature = "windows-host-catalog")]
fn install_script(task: &TaskDefinition, copy: &AdminCopy<'_>) -> io::Result<String> {
    let root =
        rdx_control::elevated_component_root().map_err(|_| failure(words::ELEVATED_FAILED))?;
    if copy.destination.parent() != Some(root.as_path()) {
        return Err(failure(words::ELEVATED_FAILED));
    }
    let sid = rdx_control::current_account_sid().map_err(|_| failure(words::ELEVATED_FAILED))?;
    // From `Program Files\RDX` down to the copy: three shared folders, then the account's.
    let mut levels = Vec::new();
    for (depth, sddl) in [
        (3, shared_folder_sddl()),
        (2, shared_folder_sddl()),
        (1, shared_folder_sddl()),
        (0, own_sddl(&sid, true)),
    ] {
        let folder = root
            .ancestors()
            .nth(depth)
            .ok_or_else(|| failure(words::ELEVATED_FAILED))?;
        levels.push(format!(
            "@(({}), ({}))",
            literal(&local_path(folder)?),
            literal(&sddl)
        ));
    }
    let names = PACKAGE_FILES
        .map(|name| format!("({})", literal(name)))
        .join(", ");
    let pins = [
        ("rdx-startup.exe", &copy.startup_sha256),
        ("rdx-host.exe", &copy.host_sha256),
        ("rdx_media.dll", &copy.media_sha256),
    ]
    .map(|(name, pin)| format!("@(({}), ({}))", literal(name), literal(pin)))
    .join(", ");
    Ok(format!(
        r#"{PREAMBLE}
$levels = @({levels})
$source = {source}
$destination = {destination}
$own = {own}
$file = {file}
$copied = $false
try {{
    foreach ($level in $levels) {{
        $security = [System.Security.AccessControl.DirectorySecurity]::new()
        $security.SetSecurityDescriptorSddlForm($level[1])
        if ([IO.Directory]::Exists($level[0])) {{
            $attributes = [IO.File]::GetAttributes($level[0])
            if (($attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {{ throw 'A folder is a link.' }}
            [IO.Directory]::SetAccessControl($level[0], $security)
        }} else {{
            [void][IO.Directory]::CreateDirectory($level[0], $security)
        }}
    }}
    if ([IO.Directory]::Exists($destination)) {{ [IO.Directory]::Delete($destination, $true) }}
    $security = [System.Security.AccessControl.DirectorySecurity]::new()
    $security.SetSecurityDescriptorSddlForm($own)
    $copied = $true
    [void][IO.Directory]::CreateDirectory($destination, $security)
    foreach ($name in @({names})) {{
        $target = [IO.Path]::Combine($destination, $name)
        [IO.File]::Copy([IO.Path]::Combine($source, $name), $target, $false)
        $security = [System.Security.AccessControl.FileSecurity]::new()
        $security.SetSecurityDescriptorSddlForm($file)
        [IO.File]::SetAccessControl($target, $security)
    }}
    $sha256 = [System.Security.Cryptography.SHA256]::Create()
    foreach ($pin in @({pins})) {{
        $stream = [IO.File]::OpenRead([IO.Path]::Combine($destination, $pin[0]))
        try {{ $digest = $sha256.ComputeHash($stream) }} finally {{ $stream.Dispose() }}
        $hash = [BitConverter]::ToString($digest).Replace('-', '').ToLowerInvariant()
        if ($hash -cne $pin[1]) {{ throw 'The copy differs from its pin.' }}
    }}
    $service = [Activator]::CreateInstance([Type]::GetTypeFromCLSID({SCHEDULER}))
    $service.Connect()
    $folder = $service.GetFolder('\')
    [void]$folder.RegisterTask({name}, {xml}, {CREATE}, $null, $null, 3)
}} catch {{
    if ($copied -and [IO.Directory]::Exists($destination)) {{
        try {{ [IO.Directory]::Delete($destination, $true) }} catch {{ }}
    }}
    exit 2
}}
exit 0
"#,
        levels = levels.join(", "),
        source = literal(&local_path(copy.source)?),
        destination = literal(&local_path(copy.destination)?),
        own = literal(&own_sddl(&sid, true)),
        file = literal(&own_sddl(&sid, false)),
        name = literal(task.name().as_str()),
        xml = literal(&task.xml()),
    ))
}

/// Deletes the task only when it is still exactly `task` (one program action with its path
/// and arguments, the highest run level, an interactive logon of this account), then the
/// copy, then the account's folder when it is empty.
fn remove_script(task: &TaskDefinition, destination: &Path) -> io::Result<String> {
    let root = rdx_control::elevated_component_root().map_err(|_| failure(REMOVAL_FAILED))?;
    if destination.parent() != Some(root.as_path()) {
        return Err(failure(REMOVAL_FAILED));
    }
    let sid = rdx_control::current_account_sid().map_err(|_| failure(REMOVAL_FAILED))?;
    Ok(format!(
        r#"{PREAMBLE}
$name = {name}
$path = {path}
$arguments = {arguments}
$sid = {sid}
$destination = {destination}
$parent = {parent}
try {{
    $service = [Activator]::CreateInstance([Type]::GetTypeFromCLSID({SCHEDULER}))
    $service.Connect()
    $folder = $service.GetFolder('\')
    $task = [Collections.ArrayList]::new()
    foreach ($each in $folder.GetTasks(1)) {{ if ($each.Name -eq $name) {{ [void]$task.Add($each) }} }}
    if ($task.Count -gt 1) {{ exit {changed} }}
    if ($task.Count -eq 1) {{
        $definition = $task[0].Definition
        $actions = @($definition.Actions)
        $principal = $definition.Principal
        $user = $principal.UserId
        if ($user -notmatch '^S-1-') {{
            $user = [System.Security.Principal.NTAccount]::new($user).Translate([System.Security.Principal.SecurityIdentifier]).Value
        }}
        if ($actions.Count -ne 1 -or $actions[0].Type -ne 0 -or $actions[0].Path -cne $path -or
            $actions[0].Arguments -cne $arguments -or $principal.RunLevel -ne 1 -or
            $principal.LogonType -ne 3 -or $user -cne $sid) {{ exit {changed} }}
        $folder.DeleteTask($task[0].Name, 0)
    }}
}} catch {{
    exit 2
}}
try {{
    if ([IO.Directory]::Exists($destination)) {{ [IO.Directory]::Delete($destination, $true) }}
}} catch {{
    exit {retained}
}}
try {{ [IO.Directory]::Delete($parent, $false) }} catch {{ }}
exit 0
"#,
        name = literal(task.name().as_str()),
        path = literal(task.executable()),
        arguments = literal(task.arguments()),
        sid = literal(&sid),
        destination = literal(&local_path(destination)?),
        parent = literal(&local_path(&root)?),
        changed = TASK_CHANGED,
        retained = COPY_RETAINED,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdx_control::windows_startup::{canonical_task_arguments, canonical_task_name, Sha256Pin};
    use rdx_windows_task::{AccountSid, Privileges, TaskName};
    use windows_sys::Win32::Security::{TokenElevationTypeDefault, TokenElevationTypeFull};

    /// Only an administrator's own approval, or rights this process already holds, may
    /// change the task to run with administrator rights. A standard account, whose approval
    /// would come from someone else's account, and a session with no desktop to ask on are
    /// turned away with their own sentences; so is an elevation type Windows does not define.
    #[test]
    fn only_an_administrator_of_this_account_may_change_the_run_level() {
        for elevation in [
            TokenElevationTypeDefault,
            TokenElevationTypeFull,
            TokenElevationTypeLimited,
        ] {
            assert_eq!(rights_of(elevation, Route::Elevated), Ok(Rights::Held));
        }
        assert_eq!(
            rights_of(TokenElevationTypeLimited, Route::Uac),
            Ok(Rights::Approval)
        );
        assert_eq!(
            rights_of(TokenElevationTypeLimited, Route::NoDesktop),
            Err(words::ELEVATED_NO_DESKTOP)
        );
        for (elevation, route) in [
            (TokenElevationTypeDefault, Route::Uac),
            (TokenElevationTypeDefault, Route::NoDesktop),
            (TokenElevationTypeFull, Route::Uac),
            (7, Route::Uac),
        ] {
            assert_eq!(
                rights_of(elevation, route),
                Err(words::ELEVATED_NOT_ADMINISTRATOR),
                "{elevation} {route:?}"
            );
        }
    }

    /// A path reaches the script as a local drive path, never as a UNC or relative one.
    #[test]
    fn only_local_drive_paths_reach_the_elevated_script() {
        assert_eq!(
            local_path(Path::new(r"\\?\C:\Program Files\RDX")).unwrap(),
            r"C:\Program Files\RDX"
        );
        for refused in [r"\\?\UNC\server\share", r"\\server\share", r"RDX\copy", ""] {
            assert!(local_path(Path::new(refused)).is_err(), "{refused}");
        }
    }

    /// Whether the system PowerShell parses `script` without an error.
    fn parses(script: &str) -> bool {
        let file = std::env::temp_dir().join(format!("rdx-elevated-{}.ps1", std::process::id()));
        std::fs::write(&file, script).unwrap();
        let check = format!(
            "{PREAMBLE}\n$errors = $null\n[void][System.Management.Automation.Language.Parser]::ParseFile({}, [ref]$null, [ref]$errors)\nexit $errors.Count",
            literal(&local_path(&file).unwrap())
        );
        let worker = firewall::start_powershell(
            &firewall::encode_command(&check),
            Duration::from_secs(60),
            Route::Elevated,
        );
        let ended = worker.join().unwrap();
        std::fs::remove_file(&file).unwrap();
        ended == Elevation::Exited(0)
    }

    /// No test runs the elevated steps, which change Task Scheduler and `Program Files`; each
    /// must at least parse as the system PowerShell reads it, every literal in place.
    #[test]
    fn the_elevated_scripts_parse_as_powershell() {
        let package = format!("rdx-host-development-win32-x64-{}", "a".repeat(64));
        let destination = rdx_control::elevated_component_root()
            .unwrap()
            .join(&package);
        let pin = Sha256Pin::from_digest([2; 32]);
        let arguments =
            canonical_task_arguments(&destination.join("rdx-host.exe"), pin, pin).unwrap();
        let task = TaskDefinition::new(
            TaskName::new(canonical_task_name().unwrap()).unwrap(),
            destination.join("rdx-startup.exe").to_str().unwrap(),
            &arguments,
            AccountSid::new(&rdx_control::current_account_sid().unwrap()).unwrap(),
        )
        .unwrap()
        .with_privileges(Privileges::Highest);
        let removal = remove_script(&task, &destination).unwrap();
        assert!(parses(&removal), "{removal}");
        #[cfg(feature = "windows-host-catalog")]
        {
            let source = Path::new(r"D:\Local\RDX\development\components").join(&package);
            let copy = AdminCopy {
                source: &source,
                destination: &destination,
                startup_sha256: "a".repeat(64),
                host_sha256: "b".repeat(64),
                media_sha256: "c".repeat(64),
            };
            let install = install_script(&task, &copy).unwrap();
            assert!(parses(&install), "{install}");
            // Windows starts no command line of 32,767 characters or more.
            let encoded = firewall::encode_command(&install).len();
            assert!(encoded < 30_000, "{encoded} characters");
        }
    }
}
