//! Answers `rdx devices forget` while this host runs and owns the LAN pairing store.
use rdx_control::{ForgetOutcome, ForgetRequest};
use rdx_session::lan::{ExperimentalLanHost, StoreError};
use std::time::Duration;
use tokio::time::Instant;

/// Bounds the store write so the host loop keeps serving connections.
const REVOKE_BUDGET: Duration = Duration::from_secs(5);

/// Whether the host loop takes `request` on this pass. A request that arrives while the
/// host does not know yet if it has a pairing store waits for the store, since the host does
/// the revoke once it has one. It waits only as long as a revoke could still end before its
/// command stops waiting for the answer. A request taken while the store is still pending
/// has waited that long, and the loop tells it that nothing was forgotten. The macOS,
/// Windows and Linux hosts open their store beside their loop.
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
pub(crate) fn is_due(request: &ForgetRequest, is_store_pending: bool) -> bool {
    let is_late = Instant::now() + REVOKE_BUDGET > Instant::from_std(request.answer_by());
    !is_store_pending || is_late
}

/// Revokes the pairing in this host's store, which also closes sessions from that peer.
/// A host running without LAN pairing storage reports that it does not own it.
///
/// A host that has the store revokes however long the request waited for the loop. The
/// device that is being forgotten can hold the loop up itself, for as long as letting a
/// device in may take. A request refused for its age would leave that device paired for
/// as long as it went on doing so. The command may have stopped waiting by then and said
/// that the device could not be forgotten: its line says to look at the devices, where
/// that one is gone.
pub(crate) async fn answer(owner: Option<&ExperimentalLanHost>, request: ForgetRequest) {
    let outcome = revoke(owner, request.peer_key(), request.generation()).await;
    if request.respond(outcome).is_err() {
        eprintln!("RDX could not report a forgotten device to the command that asked for it.");
    }
}

async fn revoke(
    owner: Option<&ExperimentalLanHost>,
    peer_key: &[u8],
    generation: u64,
) -> ForgetOutcome {
    let Some(owner) = owner else {
        return ForgetOutcome::NotOwned;
    };
    let Ok(peer_key) = <&[u8; 44]>::try_from(peer_key) else {
        return ForgetOutcome::Failed;
    };
    outcome(
        owner
            .revoke(peer_key, generation, Instant::now() + REVOKE_BUDGET)
            .await,
    )
}

fn outcome(result: Result<u64, StoreError>) -> ForgetOutcome {
    match result {
        Ok(generation) => ForgetOutcome::Forgotten(generation),
        Err(StoreError::Rejected) => ForgetOutcome::Changed,
        Err(_) => ForgetOutcome::Failed,
    }
}

// The store test makes a private Unix directory; a Windows host revokes through the same
// calls into its own store.
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use rdx_session::lan::{DeviceIdentity, ExperimentalStoreChannel};
    use std::{os::unix::fs::DirBuilderExt, path::PathBuf};

    struct Root(PathBuf);
    impl Drop for Root {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).unwrap();
        }
    }

    /// A store right below the system's own temporary directory, or below
    /// `RDX_LAN_TEST_ROOT` where that is not a file system the store takes (as a Linux
    /// `/tmp` on tmpfs is not), as the LAN runtime's tests do.
    fn root() -> Root {
        let shared = if cfg!(target_os = "macos") {
            "/private/tmp"
        } else {
            "/tmp"
        };
        let base =
            std::env::var_os("RDX_LAN_TEST_ROOT").map_or_else(|| shared.into(), PathBuf::from);
        let path = base.join(format!(
            "rdx-host-forget-{}",
            &rdx_control::nonce().unwrap()[..24]
        ));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .unwrap();
        Root(path)
    }

    #[test]
    fn store_results_map_to_forget_outcomes() {
        assert_eq!(outcome(Ok(4)), ForgetOutcome::Forgotten(4));
        assert_eq!(outcome(Err(StoreError::Rejected)), ForgetOutcome::Changed);
        for error in [StoreError::Timeout, StoreError::Io, StoreError::Corrupt] {
            assert_eq!(outcome(Err(error)), ForgetOutcome::Failed);
        }
    }

    #[test]
    fn revokes_in_the_owned_store_and_reports_stale_generations() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(revokes_in_the_owned_store());
    }

    async fn revokes_in_the_owned_store() {
        let root = root();
        let owner = ExperimentalLanHost::open(
            root.0.clone(),
            ExperimentalStoreChannel::Development,
            Instant::now() + Duration::from_secs(15),
        )
        .await
        .unwrap();
        let peer = DeviceIdentity::generate_ephemeral().unwrap();
        let key = peer.public_key();
        assert_eq!(revoke(None, key, 0).await, ForgetOutcome::NotOwned);
        assert_eq!(
            revoke(Some(&owner), &key[..43], 0).await,
            ForgetOutcome::Failed
        );
        assert_eq!(
            revoke(Some(&owner), key, 0).await,
            ForgetOutcome::Forgotten(1)
        );
        assert_eq!(revoke(Some(&owner), key, 0).await, ForgetOutcome::Changed);
        drop(owner);
    }
}
