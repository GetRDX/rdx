//! Executable trust checks shared by the in-app updater and component installers: a program is
//! trusted only when it is an absolute path to a plain file with no symlink on the way, writable
//! only by this user and the system (on Windows, owned by this user and open to nobody but this
//! user, SYSTEM and Administrators). A check that cannot be made refuses.

use super::sibling;
use std::path::Path;

/// Whether `program` is a plain file at an absolute path with no symlink on the way that nobody
/// but this user and the system can change, in a folder nobody but they can change either.
/// A check that cannot be made refuses.
pub fn is_trusted(program: &Path) -> bool {
    program.is_absolute() && sibling::is_kept_program(program)
}

#[cfg(test)]
mod trust_tests {
    use super::*;

    #[test]
    fn a_relative_or_missing_program_is_never_trusted() {
        assert!(!is_trusted(Path::new("rdx")));
        let missing = if cfg!(windows) {
            r"C:\nonexistent-rdx-test\rdx.exe"
        } else {
            "/nonexistent-rdx-test/rdx"
        };
        assert!(!is_trusted(Path::new(missing)));
    }
}
