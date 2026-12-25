//! Answers `rdx host lan reset-attempts` while this host runs and owns the LAN pairing store:
//! the owner's reset of the pairing starts the host counted in the last 24 hours of its
//! running. It is asked only over the host's control socket or pipe, which admit only a
//! process of the same account.
use rdx_control::{ResetOutcome, StartsResetRequest};
use rdx_session::lan::ExperimentalLanHost;
use std::time::Duration;
use tokio::time::Instant;

/// Bounds the store write so the host loop keeps serving connections.
const RESET_BUDGET: Duration = Duration::from_secs(5);

/// Whether the host loop takes `request` on this pass, by the rule a forget request has
/// (`lan_forget::is_due`): a request that arrives while the host does not know yet if it has a
/// pairing store waits for the store, as long as a reset could still end before its command
/// stops waiting for the answer.
pub(crate) fn is_due(request: &StartsResetRequest, is_store_pending: bool) -> bool {
    let is_late = Instant::now() + RESET_BUDGET > Instant::from_std(request.answer_by());
    !is_store_pending || is_late
}

/// Forgives the starts in this host's store and tells the command so. A host running without
/// LAN pairing storage says that it does not own it, and the command resets the store itself.
pub(crate) async fn answer(owner: Option<&ExperimentalLanHost>, request: StartsResetRequest) {
    let outcome = reset(owner).await;
    if request.respond(outcome).is_err() {
        eprintln!("RDX could not tell the command that asked whether pairing attempts were reset.");
    }
}

async fn reset(owner: Option<&ExperimentalLanHost>) -> ResetOutcome {
    let Some(owner) = owner else {
        return ResetOutcome::NotOwned;
    };
    match owner.reset_starts(Instant::now() + RESET_BUDGET).await {
        Ok(()) => ResetOutcome::Reset,
        Err(_) => ResetOutcome::Failed,
    }
}

// The store test makes a private Unix directory; a Windows host resets through the same calls
// into its own store.
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use rdx_session::lan::ExperimentalStoreChannel;
    use std::{os::unix::fs::DirBuilderExt, path::PathBuf};

    struct Root(PathBuf);
    impl Drop for Root {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).unwrap();
        }
    }

    /// A store right below the system's own temporary directory, or below `RDX_LAN_TEST_ROOT`
    /// where that is not a file system the store takes, as the forget test's is.
    fn root() -> Root {
        let shared = if cfg!(target_os = "macos") {
            "/private/tmp"
        } else {
            "/tmp"
        };
        let base =
            std::env::var_os("RDX_LAN_TEST_ROOT").map_or_else(|| shared.into(), PathBuf::from);
        let path = base.join(format!(
            "rdx-host-starts-{}",
            &rdx_control::nonce().unwrap()[..24]
        ));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .unwrap();
        Root(path)
    }

    /// The command resets the store itself only where the host says it owns none.
    #[test]
    fn a_host_resets_its_own_store_and_says_when_it_owns_none() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let root = root();
                let owner = ExperimentalLanHost::open(
                    root.0.clone(),
                    ExperimentalStoreChannel::Development,
                    Instant::now() + Duration::from_secs(15),
                )
                .await
                .unwrap();
                assert_eq!(reset(None).await, ResetOutcome::NotOwned);
                assert_eq!(reset(Some(&owner)).await, ResetOutcome::Reset);
                drop(owner);
            });
    }
}
