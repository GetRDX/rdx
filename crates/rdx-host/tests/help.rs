//! What `rdx-host --help` says of the Tailscale peer a host lets in, in the builds whose help
//! names one.
#![cfg(any(
    all(target_os = "linux", feature = "public-session"),
    all(target_os = "windows", feature = "windows-owned-session")
))]

use std::process::Command;

/// Being one of the owner's devices is not enough to reach a host, so help that named the
/// peer only as the owner's would promise a connection that the host refuses.
#[test]
fn help_names_the_grant_as_what_lets_a_tailscale_peer_in() {
    let output = Command::new(env!("CARGO_BIN_EXE_rdx-host"))
        .arg("--help")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let help = String::from_utf8(output.stdout).unwrap();
    assert!(help.contains("granted RDX access"), "{help}");
}
