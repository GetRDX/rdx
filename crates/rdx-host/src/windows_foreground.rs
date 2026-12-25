use rdx_control::{
    connect_bootstrap, ForgetOutcome, HostSnapshot, ResetOutcome, WindowsHostControl,
};
use std::{
    io,
    time::{Duration, Instant},
};

/// A control-only development host. It does not admit remote desktop sessions, and it owns
/// no pairing store: `rdx devices forget` is told so and forgets in the store itself.
pub(crate) fn run(bootstrap: &str, proof: &str) -> io::Result<()> {
    let lease = connect_bootstrap(bootstrap, proof, Instant::now() + Duration::from_secs(5))?;
    let control = WindowsHostControl::start_foreground(lease, proof, HostSnapshot::default())?;
    loop {
        if let Some(request) = control.take_forget_request_if(|_| true) {
            if request.respond(ForgetOutcome::NotOwned).is_err() {
                eprintln!(
                    "RDX could not answer a command that asked this host to forget a device."
                );
            }
        }
        if let Some(request) = control.take_starts_reset_if(|_| true) {
            if request.respond(ResetOutcome::NotOwned).is_err() {
                eprintln!(
                    "RDX could not answer a command that asked this host to reset pairing attempts."
                );
            }
        }
        if control.wait_for_stop(Duration::from_secs(1)) {
            break;
        }
    }
    control.finish(
        true,
        HostSnapshot {
            listener: "stopped".into(),
            ..HostSnapshot::default()
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdx_control::{
        forget_on_running_host, test_support, Bootstrap, HostForget, StopOutcome, WindowsOwnerLease,
    };

    const CHILD_PATH: &str = "RDX_CONTROL_ONLY_HOST_PATH";
    const CHILD_PROOF: &str = "RDX_CONTROL_ONLY_HOST_PROOF";

    /// `rdx devices forget` while only this host runs: the command learns at once that the
    /// host keeps no pairings and forgets in the store itself, instead of waiting out its
    /// answer and failing. The host runs as a child process, as a real one does: the owner
    /// confirms a stop only once the host process has exited cleanly. Both use a host pipe
    /// of this test's own, so the host this account runs on the channel is neither in the
    /// way of the test's host nor the one asked.
    #[test]
    fn a_control_only_host_says_it_does_not_own_the_pairing_store() {
        let isolation = test_support::isolate_host_pipe().unwrap();
        if let (Ok(path), Ok(proof)) = (std::env::var(CHILD_PATH), std::env::var(CHILD_PROOF)) {
            run(&path, &proof).unwrap();
            return;
        }
        let bootstrap = Bootstrap::new().unwrap();
        let mut host = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "windows_foreground::tests::a_control_only_host_says_it_does_not_own_the_pairing_store"])
            .env(CHILD_PATH, &bootstrap.path)
            .env(CHILD_PROOF, &bootstrap.nonce)
            .env(test_support::HOST_PIPE_VARIABLE, isolation)
            .spawn()
            .unwrap();
        let proof = bootstrap.nonce.clone();
        let stream = bootstrap
            .accept_child(&host, Instant::now() + Duration::from_secs(5))
            .unwrap();
        let mut owner = WindowsOwnerLease::negotiate(stream, &proof).unwrap();
        let started = Instant::now();
        assert_eq!(
            forget_on_running_host(&[0xab; 44], 5),
            HostForget::Answered(ForgetOutcome::NotOwned)
        );
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(matches!(
            owner.stop(Duration::from_secs(15)).unwrap(),
            StopOutcome::Confirmed(_)
        ));
        assert!(host.wait().unwrap().success());
    }
}
