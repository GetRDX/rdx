//! `rdx devices share-name [on|off]`: whether this computer tells the hosts it joins over the
//! LAN what it is called. It is one setting of the installed channel, kept beside its LAN
//! store, and the viewer reads it before every LAN join, so a change holds from the next one.
//! A host that was told the name keeps it until this computer joins it again with sharing off,
//! or until its pairing is forgotten: a name that was sent cannot be called back.
use std::io::Write;

/// The setting belongs to the installed RDX, which an isolated run must never read or change:
/// what it would print is this computer's real name.
const ISOLATED: &str = "Name sharing is a setting of the installed RDX, so it is not read or changed while RDX_STATE_DIR is set.";

pub fn run(share: Option<bool>, output: &mut impl Write) -> Result<(), String> {
    if crate::discovery::state_dir_override().is_some() {
        return Err(ISOLATED.into());
    }
    let line = system::answer(share)?;
    writeln!(output, "{line}").map_err(|_| crate::OUTPUT_ERROR.to_string())
}

/// What the saved setting says, without the name a join would send: the interface's Settings
/// card shows this, and reading it waits for nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shared {
    On,
    Off,
    /// The setting could not be read, so the name is withheld as if sharing were off.
    Unreadable,
}

/// The saved setting, or why `run` turns it away: an isolated run.
pub fn read() -> Result<Shared, String> {
    if crate::discovery::state_dir_override().is_some() {
        return Err(ISOLATED.into());
    }
    system::shared()
}

mod system {
    use super::Shared;
    use crate::discovery::safe_text;
    use rdx_session::lan::name_sharing::{self, Setting};
    use rdx_session::peer_name::Sharing;
    use std::sync::mpsc;
    use std::time::Duration;

    /// How long the answer waits for this computer's name, as long as a join does.
    const NAME_READ: Duration = Duration::from_secs(2);

    pub fn shared() -> Result<Shared, String> {
        Ok(match name_sharing::setting() {
            Setting::On => Shared::On,
            Setting::Off => Shared::Off,
            Setting::Unreadable => Shared::Unreadable,
        })
    }

    pub fn answer(share: Option<bool>) -> Result<String, String> {
        let Some(share) = share else {
            let setting = name_sharing::setting();
            let local = || read_until(NAME_READ, name_sharing::local).flatten();
            let sharing = name_sharing::sharing(setting, local);
            return Ok(state(setting, &sharing));
        };
        match name_sharing::set_installed(share) {
            Ok(()) => Ok(saved(share).to_owned()),
            Err(error) => Err(format!(
                "The name sharing setting could not be saved: {error}."
            )),
        }
    }

    /// What the setting is, and with it the name a join would report: the one this computer
    /// would send, which is what a host would show.
    pub(super) fn state(setting: Setting, sharing: &Sharing) -> String {
        match (setting, sharing) {
            (Setting::On, Sharing::Share(name)) => format!(
                "Name sharing is on: this computer tells the hosts it joins over the LAN that it is called {}. Run rdx devices share-name off to stop.",
                safe_text(name)
            ),
            (Setting::On, _) => "Name sharing is on, but this computer's name could not be read, so the hosts it joins are told nothing of it.".into(),
            (Setting::Off, _) => "Name sharing is off: this computer does not tell the hosts it joins what it is called. Run rdx devices share-name on to tell them.".into(),
            (Setting::Unreadable, _) => "The name sharing setting could not be read, so this computer's name is withheld from the hosts it joins. Run rdx devices share-name on or off to save it again.".into(),
        }
    }

    /// What `read` returns, read on a thread of its own: None when it is still going after
    /// `limit`, and it is then left to finish alone. The system's answer for this computer's
    /// name has no time limit of its own, and the terminal interface runs this command on its
    /// one command worker, which no other command may use until it ends.
    pub(super) fn read_until<T: Send + 'static>(
        limit: Duration,
        read: impl FnOnce() -> T + Send + 'static,
    ) -> Option<T> {
        let (sender, answer) = mpsc::channel();
        let reading = std::thread::Builder::new().name("rdx-local-name".into());
        reading
            .spawn(move || {
                // Nobody listens for an answer that came too late.
                let _ = sender.send(read());
            })
            .ok()?;
        answer.recv_timeout(limit).ok()
    }

    /// What saving the setting changes. A name already sent stays with its host until this
    /// computer joins it again.
    pub(super) fn saved(share: bool) -> &'static str {
        if share {
            "Name sharing is on: from its next LAN join, this computer tells each host what it is called."
        } else {
            "Name sharing is off: from its next LAN join, this computer withholds its name, and a host that kept it drops it then."
        }
    }
}

#[cfg(test)]
mod tests {
    use super::system::{read_until, saved, state};
    use rdx_session::lan::name_sharing::Setting;
    use rdx_session::peer_name::Sharing;
    use std::time::{Duration, Instant};

    #[test]
    fn a_name_that_does_not_come_in_time_is_not_waited_for() {
        let (release, stalled) = std::sync::mpsc::channel::<()>();
        let started = Instant::now();
        let read = read_until(Duration::from_millis(50), move || stalled.recv().is_ok());
        assert_eq!(read, None);
        assert!(started.elapsed() < Duration::from_secs(5));
        // The stalled read ends with the test.
        drop(release);
        let quick = read_until(Duration::from_secs(5), || Some("synthetic-viewer"));
        assert_eq!(quick, Some(Some("synthetic-viewer")));
    }

    #[test]
    fn the_state_says_what_a_join_would_do_with_the_name() {
        let name = Sharing::Share("synthetic-viewer".into());
        let on = state(Setting::On, &name);
        assert!(
            on.contains("is on") && on.contains("called synthetic-viewer."),
            "{on}"
        );
        // A name that cannot be read is not sent, and a host keeps what it has.
        let unread = state(Setting::On, &Sharing::Unavailable);
        assert!(unread.contains("could not be read") && unread.contains("told nothing"));
        let off = state(Setting::Off, &Sharing::Withhold);
        assert!(off.starts_with("Name sharing is off"), "{off}");
        // A damaged setting withholds the name: it may be a choice to keep it private.
        let damaged = state(Setting::Unreadable, &Sharing::Withhold);
        assert!(damaged.contains("withheld"), "{damaged}");
        assert!(saved(false).contains("drops it") && saved(true).contains("is on"));
    }
}
