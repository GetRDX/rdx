//! The local Tailscale as one list asks it: its status read once for the whole list.
//!
//! A list reads the status to know its machines, and each status check of a host then asks
//! the local Tailscale who this computer is, which its status says. Through the command, as
//! on every Windows computer, each of those is a run of `tailscale status --json`, which
//! prints every device of the tailnet (close to a megabyte for a tailnet of a few hundred
//! devices) and costs a process start. A list that checks a dozen hosts at once would start a
//! dozen such runs to learn what its own read already said.
//!
//! So a list asks through this: the first status question is put to the local Tailscale and
//! its answer is kept for the list, and every later one takes that answer. Nothing else is
//! kept: who is at the other end of each connection is asked of the local Tailscale for
//! every connection, as before. A read that got no answer is not kept, and the next question
//! asks again. It is made for one list and dropped with it, so no answer outlives the list.
use rdx_session::{
    Answer, Asked, Changes, LocalTailscale, NodeId, PeerPath, Peers, Proto, Subject,
};
use std::sync::Arc;
use tokio::sync::OnceCell;

/// `tailscale`, with its status read once for as long as what this gives is kept.
pub fn read_once(tailscale: Arc<dyn LocalTailscale>) -> Arc<dyn LocalTailscale> {
    let status = OnceCell::new();
    Arc::new(ReadOnce { tailscale, status })
}

struct ReadOnce {
    tailscale: Arc<dyn LocalTailscale>,
    /// The status with the other devices in it, once one was read. Questions put while the
    /// first read is under way wait for it.
    status: OnceCell<Answer>,
}

impl LocalTailscale for ReadOnce {
    /// The status with the other devices in it answers a question without them too: the
    /// questions that leave them out read only this computer's own entry.
    fn status(&self, _peers: Peers) -> Asked<'_, Answer> {
        Box::pin(async move {
            let read = || self.tailscale.status(Peers::Included);
            self.status.get_or_try_init(read).await.cloned()
        })
    }

    fn whois(&self, proto: Proto, about: Subject) -> Asked<'_, Answer> {
        self.tailscale.whois(proto, about)
    }

    fn path<'a>(&'a self, node: &'a NodeId) -> Asked<'a, PeerPath> {
        self.tailscale.path(node)
    }

    fn changes(&self) -> Changes {
        self.tailscale.changes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdx_session::NoAnswer;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const RUNNING: &str = r#"{"BackendState":"Running"}"#;

    /// A local Tailscale that counts its status reads and fails the first `failing` of them.
    struct Counting {
        reads: AtomicUsize,
        failing: usize,
    }

    impl LocalTailscale for Counting {
        fn status(&self, _peers: Peers) -> Asked<'_, Answer> {
            let read = self.reads.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                // Every question is still waiting when the next one is put.
                tokio::task::yield_now().await;
                if read < self.failing {
                    return Err(NoAnswer::IdentityTimeout);
                }
                Answer::new(RUNNING.as_bytes().to_vec())
            })
        }
        fn whois(&self, _proto: Proto, _about: Subject) -> Asked<'_, Answer> {
            Box::pin(std::future::ready(Err(NoAnswer::DaemonUnavailable)))
        }
        fn changes(&self) -> Changes {
            Changes::none()
        }
    }

    fn counting(failing: usize) -> Arc<Counting> {
        let reads = AtomicUsize::new(0);
        Arc::new(Counting { reads, failing })
    }

    /// The list's own read and the checks that ask at the same moment after it, with or
    /// without the other devices, are one read of the local Tailscale and one answer.
    #[tokio::test]
    async fn a_list_reads_the_status_once_for_itself_and_every_check() {
        let local = counting(0);
        let asked = read_once(local.clone());
        let listed = asked.status(Peers::Included).await.unwrap();
        let mut checks = tokio::task::JoinSet::new();
        for peers in [Peers::Omitted, Peers::Included].repeat(6) {
            let asked = asked.clone();
            checks.spawn(async move { asked.status(peers).await });
        }
        let answers = checks.join_all().await;
        assert_eq!(answers.len(), 12);
        assert!(answers.iter().all(|answer| answer.as_ref() == Ok(&listed)));
        assert_eq!(listed.as_bytes(), RUNNING.as_bytes());
        assert_eq!(local.reads.load(Ordering::SeqCst), 1);
    }

    /// A read that got no answer is not kept: the next question asks again, and its answer is
    /// the one kept.
    #[tokio::test]
    async fn a_read_without_an_answer_is_asked_again() {
        let local = counting(1);
        let asked = read_once(local.clone());
        let failed = asked.status(Peers::Included).await;
        assert_eq!(failed, Err(NoAnswer::IdentityTimeout));
        assert!(asked.status(Peers::Omitted).await.is_ok());
        assert!(asked.status(Peers::Included).await.is_ok());
        assert_eq!(local.reads.load(Ordering::SeqCst), 2);
    }
}
