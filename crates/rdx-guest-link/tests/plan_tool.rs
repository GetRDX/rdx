//! The development plan issuer, `rdx-guest-plan`, run as its user runs it.

#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

/// A folder of this test's own, removed with what the tool wrote into it.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        for name in ["key", "new.plan", "old.plan"] {
            let _ = std::fs::remove_file(self.0.join(name));
        }
        let _ = std::fs::remove_dir(&self.0);
    }
}

fn plan_tool(args: &[&Path]) -> bool {
    Command::new(env!("CARGO_BIN_EXE_rdx-guest-plan"))
        .args(args)
        .output()
        .expect("the plan tool runs")
        .status
        .success()
}

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

/// Anything that can read a plan file can ask a host for a link with it, so the tool writes
/// one only its owner may read: a new file, and one it writes over that others could read.
#[test]
fn a_plan_file_is_written_readable_only_by_its_owner() {
    let folder = std::env::temp_dir().join(format!("rdx-plan-tool-{}", std::process::id()));
    std::fs::create_dir(&folder).unwrap();
    let scratch = Scratch(folder);
    let key = scratch.0.join("key");
    assert!(plan_tool(&[
        Path::new("--generate-key"),
        Path::new("--key"),
        &key
    ]));
    let end = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 3600;
    let end = end.to_string();
    let old = scratch.0.join("old.plan");
    std::fs::write(&old, b"an older plan").unwrap();
    std::fs::set_permissions(&old, std::fs::Permissions::from_mode(0o644)).unwrap();
    for out in [scratch.0.join("new.plan"), old] {
        assert!(plan_tool(&[
            Path::new("--key"),
            &key,
            Path::new("--end"),
            Path::new(&end),
            Path::new("--out"),
            &out,
        ]));
        assert_eq!(mode(&out), 0o600, "{}", out.display());
        assert_eq!(std::fs::read(&out).unwrap().len(), 106);
    }
}
