//! The small files about access over Tailscale, kept beside the LAN store in the installed
//! channel directory. Each is this user's alone, strict about what it holds and replaced in
//! one step. Reading one never opens pairing storage, and saving one does not need LAN
//! storage to be usable. Only a channel directory that is still missing on Windows is made
//! by the store, which alone can give it the access list it needs there.
//!
//! None of them decides who is let in over Tailscale: a host admits by the capability alone,
//! and reads no file for it at admission or during a session. Web Connect is the exception:
//! its connection password and the count of wrong tries are read as a browser's grant arrives
//! (see [`web_password`]), and a file that cannot be read admits no browser.
//!
//! | File | Saved by | Read by |
//! | --- | --- | --- |
//! | `tailscale-asked.json` | the host | a command on the host |
//! | `host-access-report.json` | the host | a command on the host |
//! | `host-peer.json` | the host | a command on the host |
//! | `host-key.json` | the host | a command on the host |
//! | `tailscale-media.json` | a command on the host | that command, and a host that goes by the setting (see [`media`]) |
//! | `host-audio.json` | a command on the host | that command, and a host that goes by the setting (see [`audio`]) |
//! | `host-mic.json` | a command on the host | that command, and a host that goes by the setting (see [`mic`]) |
//! | `host-elevation.json` | `--elevated`, `--no-elevated`, or the Windows app's switch | the app's Start Hosting (see [`elevation`]) |
//! | `web-hosting.json` | a command on the host | that command, and a host that goes by the setting (see [`web`]) |
//! | `web-host.json` | the host | the host (see [`web`]) |
//! | `web-password.json` | a command on the host | the host, as a browser's grant arrives (see [`web_password`]) |
//! | `web-password-tries.json` | the host, as it answers a password try; a command that resets it | the host, and a command on the host |
//! | `guest-direct-p2p.json` | a command or surface on the host | that command, and a host that goes by the setting (see [`guest_p2p`]) |
mod asked;
pub mod audio;
pub mod delegated;
pub mod elevation;
pub mod guest_p2p;
mod key;
pub mod media;
pub mod mic;
mod peer;
mod report;
pub mod web;
pub mod web_password;

pub use asked::asked;
#[cfg(feature = "host")]
pub use asked::flush;
#[cfg(feature = "host")]
pub(crate) use asked::{note_admitted, note_refused};
#[cfg(feature = "host")]
pub use key::{announce_host_key, note_host_key};
pub use key::{host_key, HostKey};
pub use peer::host_peer;
#[cfg(feature = "host")]
pub use peer::{note_joined, note_left, JoinedPeer};
pub use report::report;
#[cfg(feature = "host")]
pub use report::{
    announce, announce_with, report_guest_direct_p2p, report_host_audio, report_host_mic,
    report_lan_hosting, report_tailscale_media, report_tailscale_program, report_web_hosting,
};

#[cfg(feature = "host")]
use std::time::Duration;
#[cfg(feature = "host")]
use tokio::time::Instant;

/// How long a host waits for one of its own saves to reach the disk before it goes on
/// without it.
#[cfg(feature = "host")]
const SAVE_WAIT: Duration = Duration::from_secs(5);

/// Runs `work`, which waits for the disk, away from the thread that serves connections, and
/// waits for it no later than `until`. None when it was still going then, or ended without
/// an answer.
#[cfg(feature = "host")]
async fn off_loop<T: Send + 'static>(
    until: Instant,
    work: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let work = tokio::task::spawn_blocking(work);
    tokio::time::timeout_at(until, work).await.ok()?.ok()
}

#[cfg(all(test, feature = "host"))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn work_that_fails_or_overruns_gives_no_answer() {
        let soon = || Instant::now() + Duration::from_secs(5);
        assert_eq!(off_loop(soon(), || 7).await, Some(7));
        let failed = off_loop(soon(), || -> u8 { panic!("the read failed") }).await;
        assert_eq!(failed, None);
        let (release, held) = std::sync::mpsc::channel::<()>();
        let until = Instant::now() + Duration::from_millis(20);
        let overrun = off_loop(until, move || held.recv().is_ok()).await;
        assert_eq!(overrun, None);
        drop(release);
    }
}
