//! The processes of this computer that this user can see, as `/proc` names them: which
//! executable each runs. `rdx update` reads them to find the viewers it closes
//! (`update/clients.rs`), and an install reads them so that nothing is replaced under a
//! program that runs from it.

use std::io;
use std::path::{Path, PathBuf};

/// A process and what it runs.
pub struct ProcessImage {
    pub pid: u32,
    pub exe: PathBuf,
    /// The command line, where it could be read.
    pub args: Option<Vec<String>>,
}

/// Every process whose executable this user can read, skipping those that are gone, run a
/// deleted file or are another user's.
pub fn images() -> io::Result<Vec<ProcessImage>> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir("/proc")? {
        let entry = entry?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Ok(pid) = name.parse::<u32>() else {
            continue;
        };
        if pid == 0 {
            continue;
        }
        let Some(exe) = image_path(pid)? else {
            continue;
        };
        found.push(ProcessImage {
            pid,
            exe,
            args: command_line(pid),
        });
    }
    Ok(found)
}

/// Whether any process this user can see runs an executable inside `directory`, but those a
/// repair for the app `spared` passes over (`process_chain::passed_over`: this process, the app
/// that asked and the processes between them). A list that cannot be read is an error, so
/// nothing is replaced while something may run from it.
pub fn runs_from(directory: &Path, spared: Option<u32>) -> io::Result<bool> {
    let directory = std::fs::canonicalize(directory)?;
    let passed_over = crate::process_chain::passed_over(spared);
    Ok(images()?.iter().any(|image| {
        if passed_over.contains(&image.pid) {
            return false;
        }
        let exe = std::fs::canonicalize(&image.exe).unwrap_or_else(|_| image.exe.clone());
        exe.starts_with(&directory)
    }))
}

/// The executable process `pid` runs now, or none for a process that is gone, runs a deleted
/// file or is not this user's to read.
pub fn image_path(pid: u32) -> io::Result<Option<PathBuf>> {
    match std::fs::read_link(format!("/proc/{pid}/exe")) {
        Ok(path) => {
            if path.as_os_str().to_string_lossy().ends_with(" (deleted)") {
                return Ok(None);
            }
            match std::fs::symlink_metadata(&path) {
                Err(error)
                    if error.kind() == io::ErrorKind::NotFound
                        || matches!(error.raw_os_error(), Some(libc::ENOENT | libc::ESRCH)) =>
                {
                    Ok(None)
                }
                Err(error) => Err(error),
                Ok(_) => Ok(Some(path)),
            }
        }
        // A kernel process such as pid 1 denies the link. This user's own viewer does not.
        Err(error)
            if matches!(
                error.raw_os_error(),
                Some(libc::ENOENT | libc::ESRCH | libc::EACCES)
            ) || error.kind() == io::ErrorKind::NotFound =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

fn command_line(pid: u32) -> Option<Vec<String>> {
    let bytes = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let args = bytes
        .split(|byte| *byte == 0)
        .filter(|part| !part.is_empty())
        .map(|part| String::from_utf8_lossy(part).into_owned())
        .collect::<Vec<_>>();
    (!args.is_empty()).then_some(args)
}
