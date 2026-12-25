//! Which processes a repair of the RDX app passes over when it looks for one that runs from
//! the app (`rdx update --repair --for-app <pid>`, issue #722). The app that asked goes on
//! running from the copy being replaced, and so do the processes it started for the request:
//! it asks the `rdx` its bridge names (`rdx app-bridge`), which starts `rdx update --repair`,
//! which may hand the repair to the standalone `rdx` that installed the app. Where that `rdx`
//! is the one bundled with the app, each of them runs from the app too. Any other process that
//! runs from it still refuses the repair.

/// How many parents are followed from this process before the asking app must have been
/// reached: the bridge's chain is two long, and nothing a person runs is near this.
const MOST_PARENTS: usize = 8;

/// The processes a repair passes over: this one, and where `asking` (the app that asked) is
/// one of its ancestors, every process between them and `asking` itself. Where `asking` is not
/// found among them (it is no ancestor, or a parent could not be read), only this process and
/// `asking` are passed over, never the processes between.
pub fn passed_over(asking: Option<u32>) -> Vec<u32> {
    passed_over_with(std::process::id(), asking, parent_of)
}

fn passed_over_with(
    own: u32,
    asking: Option<u32>,
    parent_of: impl Fn(u32) -> Option<u32>,
) -> Vec<u32> {
    let mut chain = vec![own];
    let Some(asking) = asking else {
        return chain;
    };
    let mut pid = own;
    for _ in 0..MOST_PARENTS {
        match parent_of(pid) {
            Some(parent) if parent == asking => {
                chain.push(asking);
                return chain;
            }
            Some(parent) if parent != 0 && parent != pid && !chain.contains(&parent) => {
                chain.push(parent);
                pid = parent;
            }
            _ => break,
        }
    }
    vec![own, asking]
}

/// The parent of process `pid`, where it can be read.
#[cfg(target_os = "macos")]
fn parent_of(pid: u32) -> Option<u32> {
    let pid = libc::c_int::try_from(pid).ok()?;
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: a buffer of exactly the size the call is told, which it fills.
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if written != size {
        return None;
    }
    // SAFETY: the call wrote the whole struct, which was zeroed before.
    Some(unsafe { info.assume_init() }.pbi_ppid)
}

/// The parent of process `pid`, from the fourth field of `/proc/<pid>/stat`, after the
/// program's name, which may hold spaces and parentheses and so is skipped to its last `)`.
#[cfg(target_os = "linux")]
fn parent_of(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, after_name) = stat.rsplit_once(')')?;
    after_name.split_whitespace().nth(1)?.parse().ok()
}

/// The parent of process `pid`, as the system's process snapshot names it.
#[cfg(target_os = "windows")]
fn parent_of(pid: u32) -> Option<u32> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    // SAFETY: a snapshot of every process, closed below.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return None;
    }
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        // SAFETY: a plain C struct, for which all zeroes is a valid value.
        ..unsafe { std::mem::zeroed() }
    };
    let mut parent = None;
    // SAFETY: the snapshot is open, and `entry` is a struct of the size it names.
    let mut is_read = unsafe { Process32FirstW(snapshot, &mut entry) } != 0;
    while is_read {
        if entry.th32ProcessID == pid {
            parent = Some(entry.th32ParentProcessID);
            break;
        }
        // SAFETY: as above.
        is_read = unsafe { Process32NextW(snapshot, &mut entry) } != 0;
    }
    // SAFETY: the snapshot this function opened, closed once.
    unsafe { CloseHandle(snapshot) };
    parent
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What marks the process the chain test starts, and names the file it reports into.
    const REPORT: &str = "RDX_PROCESS_CHAIN_TEST_REPORT";

    /// A shell that runs `program` as a child of its own, and waits for it.
    #[cfg(unix)]
    fn shell_running(program: &std::path::Path) -> std::process::Command {
        // `; exit` keeps the shell from replacing itself with the program it runs last.
        let mut shell = std::process::Command::new("/bin/sh");
        shell.args(["-c", r#""$0" "$@"; exit $?"#]).arg(program);
        shell
    }

    /// A shell that runs `program` as a child of its own, and waits for it.
    #[cfg(windows)]
    fn shell_running(program: &std::path::Path) -> std::process::Command {
        let mut shell = std::process::Command::new("cmd.exe");
        shell.args(["/d", "/c"]).arg(program);
        shell
    }

    /// A process started for the asking app through a process between them passes over itself,
    /// that process and the app, as the system names its parents. This test program is the
    /// asking app, a shell the process between, and a run of this program under the shell the
    /// process that looks.
    #[test]
    fn a_repair_passes_over_the_processes_between_it_and_the_app_that_asked() {
        let report = std::env::temp_dir().join(format!(
            "rdx-process-chain-{}-{}",
            std::process::id(),
            rdx_control::nonce().unwrap()
        ));
        let name = module_path!()
            .split_once("::")
            .map_or("", |(_, rest)| rest)
            .to_owned()
            + "::the_process_that_looks_from_under_a_shell";
        let between = shell_running(&std::env::current_exe().unwrap())
            .args([name.as_str(), "--exact", "--ignored", "--test-threads=1"])
            .env(REPORT, &report)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let shell = between.id();
        let output = between.wait_with_output().unwrap();
        let said = std::fs::read_to_string(&report).unwrap_or_default();
        let _ = std::fs::remove_file(&report);
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let Some((own, found)) = said.split_once('\n') else {
            panic!("unexpected report: {said:?}");
        };
        assert_eq!(found, format!("{own} {shell} {}", std::process::id()));
    }

    /// The process [`a_repair_passes_over_the_processes_between_it_and_the_app_that_asked`]
    /// starts under a shell: it reports its own id and what it passes over for the program that
    /// started the shell. It does nothing in any other run.
    #[test]
    #[ignore = "the process a test starts under a shell of its own"]
    fn the_process_that_looks_from_under_a_shell() {
        let Some(report) = std::env::var_os(REPORT) else {
            return;
        };
        let shell = parent_of(std::process::id()).expect("this process's parent");
        let asking = parent_of(shell).expect("the shell's parent");
        let passed = passed_over(Some(asking))
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(" ");
        std::fs::write(report, format!("{}\n{passed}", std::process::id())).unwrap();
    }

    /// A chain that never reaches the app named (it ends, loops, or runs past its bound)
    /// passes over that app and this process, and nothing between; one that reaches it passes
    /// over every process on the way.
    #[test]
    fn only_a_chain_that_reaches_the_asking_app_passes_over_the_processes_between() {
        let parents = |pairs: Vec<(u32, u32)>| {
            move |pid| {
                pairs
                    .iter()
                    .find(|(child, _)| *child == pid)
                    .map(|(_, parent)| *parent)
            }
        };
        let far = (20..40).map(|pid| (pid, pid + 1)).collect();
        for (own, asking, line, expected) in [
            (10, None, vec![(10, 9)], vec![10]),
            (
                10,
                Some(7),
                vec![(10, 9), (9, 8), (8, 7)],
                vec![10, 9, 8, 7],
            ),
            (10, Some(7), vec![(10, 9), (9, 1), (1, 0)], vec![10, 7]),
            (10, Some(7), vec![(10, 9), (9, 10)], vec![10, 7]),
            (10, Some(7), vec![], vec![10, 7]),
            (20, Some(39), far, vec![20, 39]),
        ] {
            assert_eq!(
                passed_over_with(own, asking, parents(line)),
                expected,
                "{own} asking {asking:?}"
            );
        }
    }
}
