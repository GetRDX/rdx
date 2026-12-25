//! What the running host says of itself, for the commands on its own computer.
//!
//! A host that keeps to the access rule and one from before it speak the same control
//! protocol, so a command cannot tell them apart by asking. The host therefore writes its
//! hosting instance here as it starts. That instance is made anew by every host process, so a
//! report that names the instance a running host answers with was written by that very host.
#[cfg(feature = "host")]
use super::{asked, key, off_loop, peer, SAVE_WAIT};
use crate::{
    access::{
        GuestDirectP2pState, HostAudio, HostLookup, HostMic, HostReport, LanState, MediaState,
        Report, WebState,
    },
    lan::sibling,
    HostInstance,
};
#[cfg(feature = "host")]
use crate::{
    access::{LanSetting, LookupSaved, MediaSetting},
    lan::sibling::Unreplaced,
};
use serde::{Deserialize, Serialize};
use std::path::Path;
#[cfg(feature = "host")]
use std::{
    io,
    sync::{Mutex, PoisonError},
};
#[cfg(feature = "host")]
use tokio::time::Instant;

const FILE_NAME: &str = "host-access-report.json";
/// Version 1 was written by earlier development builds, whose hosts also let devices in by
/// a setting of their own that no longer exists. Such a report is not read, so that nothing
/// is said of a host that wrote one, and that host's commands say nothing of this build's.
const SCHEMA_VERSION: u8 = 2;
const LIMIT: usize = 4096;
/// The longest line of a host's lookup the report keeps, in bytes, and the most it may
/// take in the file once JSON has escaped it. The line names a path, which can be longer
/// than any a person reads, and the report with it and its other words stays well within
/// [`LIMIT`]: one past it would be read as a report that cannot be read, and take every
/// other word of the host with it.
#[cfg(feature = "host")]
const LOOKUP_LINE_LIMIT: usize = 1024;
#[cfg(feature = "host")]
const LOOKUP_JSON_LIMIT: usize = 2 * LOOKUP_LINE_LIMIT;

/// What one host says in its report, and the order in which its saves reach the file. A
/// host waits only so long for the save it starts with, and that save may reach the disk
/// after the host has said where its LAN hosting stands. Were it to write what the host
/// started with then, it would be the last word: a report that says pending of a host that
/// is on or off, which no later save corrects.
///
/// So every save writes what the host says at the moment it is written, which is held here,
/// and the lock is held while it is written. A host says where LAN hosting stands, which
/// route media takes and whether it shares sound at different moments, and each save writes
/// all of them: a save of one that left out another would take that word back, and a
/// command would read a host that follows a setting as one that does not.
#[cfg(feature = "host")]
struct Turns(Mutex<Said>);

/// What a host says in its report of the settings it goes by while it runs, and of the
/// Tailscale program its lookup gave it.
#[cfg(feature = "host")]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Said {
    lan_hosting: Option<LanState>,
    tailscale_media: Option<MediaState>,
    host_audio: Option<HostAudio>,
    web_hosting: Option<WebState>,
    tailscale_program: Option<HostLookup>,
    guest_direct_p2p: Option<GuestDirectP2pState>,
    host_mic: Option<HostMic>,
}

#[cfg(feature = "host")]
impl Turns {
    const fn new() -> Self {
        Self(Mutex::new(Said {
            lan_hosting: None,
            tailscale_media: None,
            host_audio: None,
            web_hosting: None,
            tailscale_program: None,
            guest_direct_p2p: None,
            host_mic: None,
        }))
    }

    /// Everything here is a plain word that is replaced whole, so a poisoned lock is still
    /// good.
    fn said(&self) -> std::sync::MutexGuard<'_, Said> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Takes down what a host starts out saying of each setting, before the save it starts
    /// with is begun. That save is not waited for without end, so a later one may be the
    /// first to reach the file, and must not leave these words out: a report that named the
    /// host without one of them would have a command take a host that follows a setting
    /// for one that does not. A word is taken down only while the host has said none of that
    /// setting: one that has already said more is not taken back to how it started.
    fn begin(&self, start: Said) {
        let mut said = self.said();
        said.lan_hosting = said.lan_hosting.or(start.lan_hosting);
        said.tailscale_media = said.tailscale_media.or(start.tailscale_media);
    }

    /// Makes a save: `change` is the word the host says now, if it says one, and the save
    /// writes it with what the host last said of the rest. The word is taken down also when
    /// the write fails: it is what the host says, and the next save writes it.
    fn write(
        &self,
        change: impl FnOnce(&mut Said),
        save: impl FnOnce(Said) -> io::Result<()>,
    ) -> io::Result<()> {
        let mut said = self.said();
        change(&mut said);
        save(said.clone())
    }

    /// Makes a save of what the host's lookup gave, as [`write`](Self::write) does, except
    /// that a word whose write failed before the file was replaced is not kept: the host
    /// takes such a save for one that left the file without it, and a later save of another
    /// setting must not write it there. A word whose write failed after the file was
    /// replaced is in the file, and is kept, so that later saves go on saying it until the
    /// host takes it back. None is kept also when its write fails, as every other word is: it
    /// is the one that says less of the host.
    fn write_lookup(
        &self,
        lookup: Option<HostLookup>,
        save: impl FnOnce(Said) -> Result<(), Unreplaced>,
    ) -> Result<(), Unreplaced> {
        let mut said = self.said();
        let before = std::mem::replace(&mut said.tailscale_program, lookup);
        let saved = save(said.clone());
        let is_left_as_it_was = saved.as_ref().is_err_and(|unsaved| !unsaved.is_in_place);
        if is_left_as_it_was && said.tailscale_program.is_some() {
            said.tailscale_program = before;
        }
        saved
    }
}

/// A process is one host, with one report.
#[cfg(feature = "host")]
static TURNS: Turns = Turns::new();

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    schema_version: u8,
    instance: HostInstance,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lan_hosting: Option<LanState>,
    /// `media::REPORT_FIELD`, with the words of [`MediaState`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tailscale_media: Option<MediaState>,
    /// `audio::REPORT_FIELD`, with the words of [`HostAudio`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    host_audio: Option<HostAudio>,
    /// `web::REPORT_FIELD`, with the words of [`WebState`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    web_hosting: Option<WebState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tailscale_program: Option<HostLookup>,
    /// `guest_p2p::REPORT_FIELD`, with the words of [`GuestDirectP2pState`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    guest_direct_p2p: Option<GuestDirectP2pState>,
    /// `mic::REPORT_FIELD`, with the words of [`HostMic`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    host_mic: Option<HostMic>,
}

/// The installed channel's report.
pub fn report() -> Report {
    match sibling::channel_directory() {
        Ok(directory) => read_in(&directory),
        Err(_) => Report::Unreadable,
    }
}

/// Says that the host with this instance keeps to the access rule. A host calls it once as it
/// starts and waits for it before it listens on Tailscale, so that no device is answered by a
/// host that a command on this computer would take for an older one. The save runs away from
/// the calling thread. The start is also when the list of refused devices forgets the ones
/// that did not try again, which is not waited for.
///
/// Whether the report was saved by the time this returns. A host whose report was not saved
/// hosts all the same, and says so once in its own output with [`REPORT_NOT_SAVED`]. Where
/// the directory takes no save, commands read [`Report::Unreadable`] and say that the running
/// host cannot be checked. Where a save failed in a directory that takes them, they read
/// [`Report::Absent`], which they cannot tell from an older host's.
///
/// The report also says what the host does about the saved LAN hosting setting. One that
/// follows it starts out with [`LanState::Pending`], because it has read no setting yet, and
/// says the rest with [`report_lan_hosting`]. One that does not follow it says nothing of
/// LAN hosting, at the start or later, and that is how a command tells the two apart.
///
/// A save that is still going when the wait for it ends goes on by itself, and writes what
/// the host says by the time it is written, never what it started with.
///
/// This is the start of a host that does not go by the saved "keep media inside Tailscale"
/// setting: its report never says a word of it. A host that does starts with
/// [`announce_with`].
///
/// [`REPORT_NOT_SAVED`]: crate::access::REPORT_NOT_SAVED
#[cfg(feature = "host")]
#[must_use]
pub async fn announce(instance: &HostInstance, lan: LanSetting) -> bool {
    announce_with(instance, lan, MediaSetting::NotFollowed).await
}

/// As [`announce`], for a host that also says what it does about the saved "keep media inside
/// Tailscale" setting. One that goes by it starts out here with the word of the route it
/// gives as it starts ([`MediaSetting::Followed`]), before it has read the setting: it has
/// put nothing wider in effect, so that word is `inside`. Nothing is read here: a word
/// taken from the file at this moment could say `inside` of a host that gives a wider
/// route. The host says the rest with [`report_tailscale_media`], in the order that keeps
/// the report from saying `inside` of a wider route: it saves the report without `inside`
/// before it puts a wider route in effect, and says `inside` only after it has put the
/// narrower one in effect.
///
/// A command takes a report without the word for a host that does not go by the setting.
/// The word is therefore taken down before the save is begun, and reaches the file with
/// whichever save of this host gets there first, also when the one made here is given up on.
#[cfg(feature = "host")]
#[must_use]
pub async fn announce_with(instance: &HostInstance, lan: LanSetting, media: MediaSetting) -> bool {
    let instance = instance.clone();
    let lan_hosting = match lan {
        LanSetting::Followed => Some(LanState::Pending),
        LanSetting::NotFollowed => None,
    };
    let tailscale_media = match media {
        MediaSetting::Followed(route) => Some(route),
        MediaSetting::NotFollowed => None,
    };
    TURNS.begin(Said {
        lan_hosting,
        tailscale_media,
        ..Said::default()
    });
    let saved = off_loop(Instant::now() + SAVE_WAIT, move || {
        let directory = sibling::create_channel_directory()?;
        // Only a channel's host saves these, so a temporary file of any was left by an
        // earlier host that was ended in the middle of a save.
        for name in [FILE_NAME, asked::FILE_NAME, peer::FILE_NAME, key::FILE_NAME] {
            sibling::clear_interrupted(&directory, name);
        }
        TURNS.write(|_| {}, |said| write_in(&directory, &instance, said))
    })
    .await;
    // Not waited for: the host listens whatever becomes of the list.
    asked::forget_old();
    matches!(saved, Some(Ok(())))
}

/// Says where LAN hosting stands right now in the host with this instance, for a host that
/// follows the saved LAN setting while it runs. Whether the report was saved. One that was
/// not may still say what it said before, so the host saves it again.
///
/// This waits for the disk for as long as the save takes, and is not given up on. A host
/// therefore calls it away from the thread that serves connections, and starts no save before
/// the one before it has ended. Saves that take turns reach the file in the order they were
/// made in, and a disk that takes no save holds the one thread that waits for it. The save
/// that [`announce`] made is the one a host does give up on: written after this one, it
/// writes this word again.
#[cfg(feature = "host")]
#[must_use]
pub fn report_lan_hosting(instance: &HostInstance, state: LanState) -> bool {
    say(instance, |said| said.lan_hosting = Some(state))
}

/// Says which route the host with this instance gives the media of a session it let in over
/// Tailscale, for a host that goes by the saved setting while it runs. The word is the
/// host's own and not the file's: `any` is saved before the host puts a wider route in
/// effect, and while a session that the setting does not route is open, and `inside` is
/// saved only once the narrower route is in effect for everything the host offers. Whether
/// the report was saved. One that was not may still say what it said before, so the host
/// saves it again, and stays narrow while a save of `any` fails.
///
/// A command that saved the setting waits for this word, and a host that never says one is
/// taken for a host that does not go by the setting. As [`report_lan_hosting`], this waits
/// for the disk and is called away from the thread that serves connections. It takes
/// turns with the other saves of the report, and each keeps what the others last said.
#[cfg(feature = "host")]
#[must_use]
pub fn report_tailscale_media(instance: &HostInstance, state: MediaState) -> bool {
    say(instance, |said| said.tailscale_media = Some(state))
}

/// Says whether the host with this instance shares sound, for a host that goes by the saved
/// audio setting while it runs (`audio::REPORT_FIELD`). The word is the host's own and not
/// the file's, said once the host went by the setting: `off` only once it answers `audio`
/// to no new session and sends no sound in an open one, and `on` before it answers or sends
/// again. A host that never says one is taken for a host that does not go by the setting, so
/// [`announce_with`] starts with no word of sound. Whether the report was saved. One that was
/// not may still say what it said before, so the host saves it again.
///
/// As [`report_lan_hosting`], this waits for the disk and is called away from the thread
/// that serves connections. The saves take turns, and each keeps what the others last said.
#[cfg(feature = "host")]
#[must_use]
pub fn report_host_audio(instance: &HostInstance, state: HostAudio) -> bool {
    say(instance, |said| said.host_audio = Some(state))
}

/// Says whether the host with this instance allows viewer microphone forwarding
/// (`mic::REPORT_FIELD`), once the host went by the saved setting: `on` or `off`.
#[cfg(feature = "host")]
#[must_use]
pub fn report_host_mic(instance: &HostInstance, state: HostMic) -> bool {
    say(instance, |said| said.host_mic = Some(state))
}

/// Says where Web Connect stands in the host with this instance (`web::REPORT_FIELD`), once the
/// host is so: `off` only once its standby is stopped and any web session it opened has ended,
/// `on` once its standby runs. Whether the report was saved.
///
/// As [`report_lan_hosting`], this waits for the disk and is called away from the thread
/// that serves connections. The saves take turns, and each keeps what the others last said.
#[cfg(feature = "host")]
#[must_use]
pub fn report_web_hosting(instance: &HostInstance, state: WebState) -> bool {
    say(instance, |said| said.web_hosting = Some(state))
}

/// Says whether the host with this instance allows direct peer-to-peer upgrades for guest links
/// (`guest_p2p::REPORT_FIELD`), once the host went by the setting: `on` or `off`. A host that
/// never says one is taken for a host that does not go by the setting, so [`announce_with`]
/// starts with no word of it. Whether the report was saved.
///
/// As [`report_lan_hosting`], this waits for the disk and is called away from the thread
/// that serves connections. The saves take turns, and each keeps what the others last said.
#[cfg(feature = "host")]
#[must_use]
pub fn report_guest_direct_p2p(instance: &HostInstance, state: GuestDirectP2pState) -> bool {
    say(instance, |said| said.guest_direct_p2p = Some(state))
}

/// Says what the lookup of the host with this instance gave, where it gave no Tailscale
/// program to ask, and None once it found one. The host says a word only while it does not
/// listen on Tailscale, and saves None before it listens there again: a command that reads a
/// word says that this host lets nobody in over Tailscale. Gives whether the report was saved,
/// and of one that was not, whether it was replaced all the same. A line longer than the
/// report keeps is cut at a character's end.
///
/// As [`report_lan_hosting`], this waits for the disk and is called away from the thread
/// that serves connections. The saves take turns, and each keeps what the others last said.
#[cfg(feature = "host")]
#[must_use]
pub fn report_tailscale_program(
    instance: &HostInstance,
    lookup: Option<HostLookup>,
) -> LookupSaved {
    let lookup = program_said(lookup);
    let Ok(directory) = sibling::create_channel_directory() else {
        return LookupSaved::Unsaved;
    };
    match TURNS.write_lookup(lookup, |said| write_telling(&directory, instance, said)) {
        Ok(()) => LookupSaved::Saved,
        Err(Unreplaced {
            is_in_place: true, ..
        }) => LookupSaved::InPlace,
        Err(_) => LookupSaved::Unsaved,
    }
}

/// What [`report_tailscale_program`] puts in the report: the word, with a line cut to what
/// the report keeps.
#[cfg(feature = "host")]
fn program_said(lookup: Option<HostLookup>) -> Option<HostLookup> {
    lookup.map(|lookup| match lookup {
        HostLookup::Refused { line } => HostLookup::Refused { line: kept(line) },
        HostLookup::NotFound => HostLookup::NotFound,
    })
}

/// `line` cut at a character's end to [`LOOKUP_LINE_LIMIT`] bytes, and further until JSON
/// writes it in [`LOOKUP_JSON_LIMIT`].
#[cfg(feature = "host")]
fn kept(mut line: String) -> String {
    let mut end = line.len().min(LOOKUP_LINE_LIMIT);
    while !line.is_char_boundary(end) {
        end -= 1;
    }
    line.truncate(end);
    let written = |line: &String| serde_json::to_string(line).map_or(usize::MAX, |json| json.len());
    while written(&line) > LOOKUP_JSON_LIMIT {
        line.pop();
    }
    line
}

/// Saves the report with the word `change` puts in it. Where there is a directory to save
/// in, the word is taken down also when the write fails: it is what the host says now, and
/// the next save of any word writes it.
#[cfg(feature = "host")]
fn say(instance: &HostInstance, change: impl FnOnce(&mut Said)) -> bool {
    let saved = sibling::create_channel_directory()
        .and_then(|directory| TURNS.write(change, |said| write_in(&directory, instance, said)));
    saved.is_ok()
}

fn read_in(directory: &Path) -> Report {
    // A host makes the directory before it saves its report, so one that could not make it
    // runs without a report, and so does one whose directory a save refuses. In neither
    // place does a missing report tell an older host from this build's.
    if !directory.exists() {
        return Report::Unreadable;
    }
    // Read under the rule a save holds the directory to. Commands state the access rule on
    // the word of this file, so it is believed only where no other user could have put it.
    let bytes = match sibling::read_private(directory, FILE_NAME, LIMIT) {
        Ok(None) => return Report::Absent,
        Ok(Some(bytes)) => bytes,
        Err(_) => return Report::Unreadable,
    };
    match serde_json::from_slice::<Document>(&bytes) {
        Ok(Document {
            schema_version: SCHEMA_VERSION,
            instance,
            lan_hosting,
            tailscale_media,
            host_audio,
            web_hosting,
            tailscale_program,
            guest_direct_p2p,
            host_mic,
        }) => Report::Present(HostReport {
            instance,
            lan_hosting,
            tailscale_media,
            host_audio,
            web_hosting,
            tailscale_program,
            guest_direct_p2p,
            host_mic,
        }),
        _ => Report::Unreadable,
    }
}

#[cfg(feature = "host")]
fn write_in(directory: &Path, instance: &HostInstance, said: Said) -> io::Result<()> {
    write_telling(directory, instance, said).map_err(|unsaved| unsaved.error)
}

/// [`write_in`], which also says of a save that failed whether it replaced the file.
#[cfg(feature = "host")]
fn write_telling(directory: &Path, instance: &HostInstance, said: Said) -> Result<(), Unreplaced> {
    let unwritten = |error: serde_json::Error| Unreplaced {
        error: error.into(),
        is_in_place: false,
    };
    let bytes = serde_json::to_vec(&Document {
        schema_version: SCHEMA_VERSION,
        instance: instance.clone(),
        lan_hosting: said.lan_hosting,
        tailscale_media: said.tailscale_media,
        host_audio: said.host_audio,
        web_hosting: said.web_hosting,
        tailscale_program: said.tailscale_program,
        guest_direct_p2p: said.guest_direct_p2p,
        host_mic: said.host_mic,
    })
    .map_err(unwritten)?;
    sibling::replace_telling(directory, FILE_NAME, &bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lan::sibling::PrivateTestDirectory;

    fn instance() -> HostInstance {
        "a".repeat(64).parse().unwrap()
    }

    /// What a host says that says nothing of the media route.
    fn of_lan(lan_hosting: Option<LanState>) -> Said {
        Said {
            lan_hosting,
            ..Said::default()
        }
    }

    fn saying(said: Said) -> Report {
        Report::Present(HostReport {
            instance: instance(),
            lan_hosting: said.lan_hosting,
            tailscale_media: said.tailscale_media,
            host_audio: said.host_audio,
            web_hosting: said.web_hosting,
            tailscale_program: said.tailscale_program,
            guest_direct_p2p: said.guest_direct_p2p,
            host_mic: said.host_mic,
        })
    }

    fn present(lan_hosting: Option<LanState>) -> Report {
        saying(of_lan(lan_hosting))
    }

    #[test]
    fn a_report_is_absent_until_a_host_writes_one_and_then_names_that_host() {
        let directory = PrivateTestDirectory::new();
        let path = directory.path().join(FILE_NAME);
        assert_eq!(read_in(directory.path()), Report::Absent);
        write_in(directory.path(), &instance(), of_lan(None)).unwrap();
        assert_eq!(read_in(directory.path()), present(None));
        let saved = format!(r#"{{"schema_version":2,"instance":"{}"}}"#, instance());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), saved);
        // The words are what a command of another build reads, so each is spelled out here.
        for (state, word) in [
            (LanState::On, "on"),
            (LanState::Off, "off"),
            (LanState::Pending, "pending"),
        ] {
            write_in(directory.path(), &instance(), of_lan(Some(state))).unwrap();
            assert_eq!(read_in(directory.path()), present(Some(state)));
            let saved = std::fs::read_to_string(&path).unwrap();
            assert!(saved.ends_with(&format!(r#","lan_hosting":"{word}"}}"#)));
        }
    }

    /// A host that goes by the saved "keep media inside Tailscale" setting says which route
    /// it gives. A report without the word is read as before, and is how a command tells a
    /// host that does not go by the setting. The field and its words are the ones the
    /// setting's own contract names, which a command of another build reads.
    #[test]
    fn a_report_says_which_route_media_takes_only_for_a_host_that_goes_by_the_setting() {
        use crate::access::media::{REPORT_ANY, REPORT_FIELD, REPORT_INSIDE};
        let directory = PrivateTestDirectory::new();
        let path = directory.path().join(FILE_NAME);
        for (state, word) in [
            (MediaState::Inside, REPORT_INSIDE),
            (MediaState::Any, REPORT_ANY),
        ] {
            let said = Said {
                lan_hosting: Some(LanState::On),
                tailscale_media: Some(state),
                ..Said::default()
            };
            write_in(directory.path(), &instance(), said.clone()).unwrap();
            assert_eq!(read_in(directory.path()), saying(said));
            let saved = std::fs::read_to_string(&path).unwrap();
            let ending = format!(r#","lan_hosting":"on","{REPORT_FIELD}":"{word}"}}"#);
            assert!(saved.ends_with(&ending), "{saved}");
        }
        assert_eq!(
            (REPORT_FIELD, REPORT_INSIDE, REPORT_ANY),
            ("tailscale_media", "inside", "any")
        );
    }

    /// A host that goes by the saved audio setting says whether it shares sound. A report
    /// without the word is read as before, and is how a command tells a host that does not
    /// go by the setting. The field and its words are the ones the setting's own contract
    /// names, which a command of another build reads.
    #[test]
    fn a_report_says_whether_sound_is_shared_only_for_a_host_that_goes_by_the_setting() {
        use crate::access::audio::{REPORT_FIELD, REPORT_OFF, REPORT_ON};
        let directory = PrivateTestDirectory::new();
        let path = directory.path().join(FILE_NAME);
        for (state, word) in [(HostAudio::On, REPORT_ON), (HostAudio::Off, REPORT_OFF)] {
            let said = Said {
                lan_hosting: Some(LanState::On),
                tailscale_media: Some(MediaState::Inside),
                host_audio: Some(state),
                ..Said::default()
            };
            write_in(directory.path(), &instance(), said.clone()).unwrap();
            assert_eq!(read_in(directory.path()), saying(said));
            let saved = std::fs::read_to_string(&path).unwrap();
            let ending = format!(r#","tailscale_media":"inside","{REPORT_FIELD}":"{word}"}}"#);
            assert!(saved.ends_with(&ending), "{saved}");
        }
        write_in(directory.path(), &instance(), of_lan(Some(LanState::On))).unwrap();
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(!saved.contains(REPORT_FIELD), "{saved}");
        assert_eq!(
            (REPORT_FIELD, REPORT_ON, REPORT_OFF),
            ("host_audio", "on", "off")
        );
    }

    /// A host that goes by "RDX Hosted" says where Web Connect stands in it, with words a
    /// command of another build reads; a report without the word reads as before.
    #[test]
    fn a_report_says_where_web_connect_stands_only_for_a_host_that_goes_by_the_setting() {
        let directory = PrivateTestDirectory::new();
        let path = directory.path().join(FILE_NAME);
        for (state, word) in [
            (WebState::On, "on"),
            (WebState::Off, "off"),
            (WebState::SignedOut, "signed_out"),
            (WebState::Unavailable, "unavailable"),
        ] {
            let said = Said {
                host_audio: Some(HostAudio::On),
                web_hosting: Some(state),
                ..Said::default()
            };
            write_in(directory.path(), &instance(), said.clone()).unwrap();
            assert_eq!(read_in(directory.path()), saying(said));
            let saved = std::fs::read_to_string(&path).unwrap();
            let ending = format!(r#","host_audio":"on","web_hosting":"{word}"}}"#);
            assert!(saved.ends_with(&ending), "{saved}");
        }
        write_in(directory.path(), &instance(), of_lan(None)).unwrap();
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(!saved.contains("web_hosting"), "{saved}");
        assert_eq!(super::super::web::REPORT_FIELD, "web_hosting");
    }

    /// A host that goes by the saved guest direct P2P setting says whether it allows direct
    /// upgrades (`on` or `off`); a report without the word reads as before.
    #[test]
    fn a_report_says_whether_guest_direct_p2p_is_allowed_only_for_a_host_that_goes_by_the_setting()
    {
        use crate::access::guest_p2p::{REPORT_FIELD, REPORT_OFF, REPORT_ON};
        let directory = PrivateTestDirectory::new();
        let path = directory.path().join(FILE_NAME);
        for (state, word) in [
            (GuestDirectP2pState::On, REPORT_ON),
            (GuestDirectP2pState::Off, REPORT_OFF),
        ] {
            let said = Said {
                host_audio: Some(HostAudio::On),
                guest_direct_p2p: Some(state),
                ..Said::default()
            };
            write_in(directory.path(), &instance(), said.clone()).unwrap();
            assert_eq!(read_in(directory.path()), saying(said));
            let saved = std::fs::read_to_string(&path).unwrap();
            let ending = format!(r#","host_audio":"on","{REPORT_FIELD}":"{word}"}}"#);
            assert!(saved.ends_with(&ending), "{saved}");
        }
        write_in(directory.path(), &instance(), of_lan(None)).unwrap();
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(!saved.contains(REPORT_FIELD), "{saved}");
        assert_eq!(
            (REPORT_FIELD, REPORT_ON, REPORT_OFF),
            ("guest_direct_p2p", "on", "off")
        );
    }

    #[test]
    fn a_report_says_whether_host_mic_is_allowed_only_for_a_host_that_goes_by_the_setting() {
        use crate::access::mic::{REPORT_FIELD, REPORT_OFF, REPORT_ON};
        let directory = PrivateTestDirectory::new();
        let path = directory.path().join(FILE_NAME);
        for (state, word) in [(HostMic::On, REPORT_ON), (HostMic::Off, REPORT_OFF)] {
            let said = Said {
                host_audio: Some(HostAudio::On),
                host_mic: Some(state),
                ..Said::default()
            };
            write_in(directory.path(), &instance(), said.clone()).unwrap();
            assert_eq!(read_in(directory.path()), saying(said));
            let saved = std::fs::read_to_string(&path).unwrap();
            let ending = format!(r#","host_audio":"on","{REPORT_FIELD}":"{word}"}}"#);
            assert!(saved.ends_with(&ending), "{saved}");
        }
        write_in(directory.path(), &instance(), of_lan(None)).unwrap();
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(!saved.contains(REPORT_FIELD), "{saved}");
        assert_eq!(
            (REPORT_FIELD, REPORT_ON, REPORT_OFF),
            ("host_mic", "on", "off")
        );
    }

    /// A host whose lookup gave it no Tailscale program to ask says so, with the line it
    /// says in its own output, and takes the word back once it found one. A save of the word
    /// keeps the host's other words, and they keep it. The field and its words are what a
    /// command of another build reads, so each is spelled out here.
    #[test]
    fn a_report_says_that_the_host_found_no_tailscale_to_ask_until_it_takes_that_back() {
        let directory = PrivateTestDirectory::new();
        let path = directory.path().join(FILE_NAME);
        let save = |said| write_in(directory.path(), &instance(), said);
        let save_lookup = |said| write_telling(directory.path(), &instance(), said);
        let line = r"RDX does not use ~\scoop\apps\tailscale\current\tailscale.exe: an elevated RDX does not run a program from the account's own folders. Tailscale stays unavailable to it until Tailscale is installed with its own installer.";
        let refused = HostLookup::Refused { line: line.into() };
        let turns = Turns::new();
        turns.begin(of_lan(Some(LanState::Pending)));
        for (lookup, word) in [
            (HostLookup::NotFound, r#"{"kind":"not_found"}"#.to_owned()),
            (
                refused.clone(),
                format!(r#"{{"kind":"refused","line":{}}}"#, serde_json::json!(line)),
            ),
        ] {
            turns
                .write_lookup(program_said(Some(lookup.clone())), save_lookup)
                .unwrap();
            let said = Said {
                tailscale_program: Some(lookup),
                ..of_lan(Some(LanState::Pending))
            };
            assert_eq!(read_in(directory.path()), saying(said));
            let saved = std::fs::read_to_string(&path).unwrap();
            let ending = format!(r#","lan_hosting":"pending","tailscale_program":{word}}}"#);
            assert!(saved.ends_with(&ending), "{saved}");
        }
        let on = |said: &mut Said| said.lan_hosting = Some(LanState::On);
        turns.write(on, save).unwrap();
        let kept = Said {
            tailscale_program: Some(refused),
            ..of_lan(Some(LanState::On))
        };
        assert_eq!(read_in(directory.path()), saying(kept));
        turns.write_lookup(program_said(None), save_lookup).unwrap();
        assert_eq!(read_in(directory.path()), present(Some(LanState::On)));
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(!saved.contains("tailscale_program"), "{saved}");
    }

    /// The host takes a save of its lookup word that failed before the file was replaced for
    /// one that left the file without it, and listens on Tailscale again without taking the
    /// word back. So the next save of another setting does not write it there, and the word
    /// the file held before stays the one later saves write. A save that failed after the
    /// file was replaced left the word in it, and later saves go on saying it, as the host
    /// takes it for a word to take back. A None whose write failed is kept, as every other
    /// word is: it says less of the host.
    #[test]
    fn a_lookup_word_whose_save_failed_is_not_written_by_the_next_save() {
        let directory = PrivateTestDirectory::new();
        let save = |said| write_in(directory.path(), &instance(), said);
        let saved = |said| write_telling(directory.path(), &instance(), said);
        let failed = |_| {
            Err(Unreplaced {
                error: io::Error::other("the disk took no save"),
                is_in_place: false,
            })
        };
        let on = |said: &mut Said| said.lan_hosting = Some(LanState::On);
        let turns = Turns::new();
        assert!(turns
            .write_lookup(Some(HostLookup::NotFound), failed)
            .is_err());
        turns.write(on, save).unwrap();
        assert_eq!(read_in(directory.path()), present(Some(LanState::On)));
        // A word that reached the file is kept where a later word failed.
        turns
            .write_lookup(Some(HostLookup::NotFound), saved)
            .unwrap();
        let refused = HostLookup::Refused {
            line: "RDX does not use it.".into(),
        };
        assert!(turns.write_lookup(Some(refused), failed).is_err());
        turns.write(on, save).unwrap();
        let kept = Said {
            tailscale_program: Some(HostLookup::NotFound),
            ..of_lan(Some(LanState::On))
        };
        assert_eq!(read_in(directory.path()), saying(kept));
        assert!(turns.write_lookup(None, failed).is_err());
        turns.write(on, save).unwrap();
        assert_eq!(read_in(directory.path()), present(Some(LanState::On)));
        // The new file took the name and was not flushed to the disk after that.
        let unflushed = |said| {
            write_in(directory.path(), &instance(), said).unwrap();
            Err(Unreplaced {
                error: io::Error::other("the disk did not flush the rename"),
                is_in_place: true,
            })
        };
        let in_place = turns.write_lookup(Some(HostLookup::NotFound), unflushed);
        assert!(in_place.is_err_and(|unsaved| unsaved.is_in_place));
        turns.write(on, save).unwrap();
        let kept = Said {
            tailscale_program: Some(HostLookup::NotFound),
            ..of_lan(Some(LanState::On))
        };
        assert_eq!(read_in(directory.path()), saying(kept));
    }

    /// A refusal line names a path, and the report that holds it is read only up to its
    /// limit: a line that took it past would make the report unreadable, and every other word
    /// of the host with it. The line is cut where it would, at a character's end.
    #[test]
    fn a_long_refusal_line_is_cut_and_the_report_stays_readable() {
        let directory = PrivateTestDirectory::new();
        let save = |said| write_telling(directory.path(), &instance(), said);
        // Each backslash is two bytes in JSON, and the limit falls inside the `é`.
        let prefix = r"RDX does not use ~\";
        let fill = r"\".repeat(LOOKUP_LINE_LIMIT - 1 - prefix.len());
        let long = format!("{prefix}{fill}é and more");
        let turns = Turns::new();
        let lookup = HostLookup::Refused { line: long.clone() };
        turns
            .write_lookup(program_said(Some(lookup)), save)
            .unwrap();
        let Report::Present(read) = read_in(directory.path()) else {
            panic!("the report was not read");
        };
        let Some(HostLookup::Refused { line }) = read.tailscale_program else {
            panic!("{:?}", read.tailscale_program);
        };
        assert_eq!(line, long[..LOOKUP_LINE_LIMIT - 1]);
        // JSON writes a control character in six bytes, so a line of them is cut by what it
        // takes in the file, and the report with it stays readable.
        let controls = "\u{1}".repeat(LOOKUP_LINE_LIMIT);
        let lookup = HostLookup::Refused { line: controls };
        turns
            .write_lookup(program_said(Some(lookup)), save)
            .unwrap();
        let Report::Present(read) = read_in(directory.path()) else {
            panic!("a report of escaped characters was not read");
        };
        let Some(HostLookup::Refused { line }) = read.tailscale_program else {
            panic!("{:?}", read.tailscale_program);
        };
        assert!(
            !line.is_empty() && line.chars().all(|c| c == '\u{1}'),
            "{line:?}"
        );
    }

    /// A host that goes by the media setting starts out with the word of the route it gives.
    /// The save it starts with is given up on when it takes too long, and the first save to
    /// reach the file is then the one that says where LAN hosting stands. That save must
    /// carry the word the host started with: without it the report names a host that goes
    /// by the setting as one that does not. The save the host started with may reach the
    /// disk after that, and then writes what the host says by then, not what it started
    /// with: a report that said pending of a host that is on would never be corrected.
    #[test]
    fn the_words_a_host_starts_with_reach_the_file_and_never_take_a_later_word_back() {
        let directory = PrivateTestDirectory::new();
        let save = |said| write_in(directory.path(), &instance(), said);
        let starting = |_: &mut Said| {};
        let start = Said {
            lan_hosting: Some(LanState::Pending),
            tailscale_media: Some(MediaState::Inside),
            ..Said::default()
        };
        let in_time = Turns::new();
        in_time.begin(start.clone());
        in_time.write(starting, save).unwrap();
        assert_eq!(read_in(directory.path()), saying(start.clone()));
        std::fs::remove_file(directory.path().join(FILE_NAME)).unwrap();
        let overtaken = Turns::new();
        overtaken.begin(start.clone());
        let on = |said: &mut Said| said.lan_hosting = Some(LanState::On);
        overtaken.write(on, save).unwrap();
        let both = Said {
            lan_hosting: Some(LanState::On),
            ..start.clone()
        };
        assert_eq!(read_in(directory.path()), saying(both.clone()));
        overtaken.write(starting, save).unwrap();
        assert_eq!(read_in(directory.path()), saying(both.clone()));
        // A host that said a word before its start words were taken down keeps that word,
        // and the save it starts with adds the one it had not said.
        let late = Turns::new();
        late.write(on, save).unwrap();
        assert_eq!(read_in(directory.path()), present(Some(LanState::On)));
        late.begin(start);
        late.write(starting, save).unwrap();
        assert_eq!(read_in(directory.path()), saying(both));
    }

    /// Every save writes the whole report, and a host says where LAN hosting stands, which
    /// route media takes and whether it shares sound at different moments. A save of one
    /// word that left out another would have a command read a host that follows a setting
    /// as one that does not.
    /// That holds also for the word a host starts out with, when the save it started with
    /// never reached the file.
    #[test]
    fn a_save_of_one_word_keeps_what_the_host_last_said_of_the_others() {
        let directory = PrivateTestDirectory::new();
        let save = |said| write_in(directory.path(), &instance(), said);
        let read = || read_in(directory.path());
        let said = |lan_hosting, tailscale_media, host_audio| {
            saying(Said {
                lan_hosting: Some(lan_hosting),
                tailscale_media,
                host_audio,
                ..Said::default()
            })
        };
        let turns = Turns::new();
        turns.begin(of_lan(Some(LanState::Pending)));
        let inside = |said: &mut Said| said.tailscale_media = Some(MediaState::Inside);
        turns.write(inside, save).unwrap();
        let inside_said = Some(MediaState::Inside);
        assert_eq!(read(), said(LanState::Pending, inside_said, None));
        let sound_off = |said: &mut Said| said.host_audio = Some(HostAudio::Off);
        turns.write(sound_off, save).unwrap();
        let off_said = Some(HostAudio::Off);
        assert_eq!(read(), said(LanState::Pending, inside_said, off_said));
        let on = |said: &mut Said| said.lan_hosting = Some(LanState::On);
        turns.write(on, save).unwrap();
        assert_eq!(read(), said(LanState::On, inside_said, off_said));
        let any = |said: &mut Said| said.tailscale_media = Some(MediaState::Any);
        turns.write(any, save).unwrap();
        let any_said = Some(MediaState::Any);
        assert_eq!(read(), said(LanState::On, any_said, off_said));
        // A word whose write failed is what the host says all the same, and the next save
        // of another word writes it.
        let failed = |_| Err(io::Error::other("the disk took no save"));
        let off = |said: &mut Said| said.lan_hosting = Some(LanState::Off);
        assert!(turns.write(off, failed).is_err());
        let sound_on = |said: &mut Said| said.host_audio = Some(HostAudio::On);
        assert!(turns.write(sound_on, failed).is_err());
        turns.write(inside, save).unwrap();
        let on_said = Some(HostAudio::On);
        assert_eq!(read(), said(LanState::Off, inside_said, on_said));
    }

    /// Each is saved the way a report is, so that only what it holds is wrong with it. The
    /// second is the report of an earlier development build, whose host kept another rule.
    /// The last three are what a later development build said of the devices it let in
    /// without a pairing code. No host does that now, and this build reads those fields as
    /// it reads any field it does not know: the host that wrote them cannot be checked.
    #[test]
    fn a_report_that_cannot_be_read_is_not_taken_for_none() {
        let directory = PrivateTestDirectory::new();
        let saved = |bytes: &str| sibling::replace(directory.path(), FILE_NAME, bytes.as_bytes());
        let good = format!(r#"{{"schema_version":2,"instance":"{}"}}"#, instance());
        let with = |more: &str| good.replace('}', &format!(",{more}}}"));
        let access = |words: &str| with(&format!(r#""lan_hosting":"on","lan_access":{words}"#));
        for damaged in [
            "not json".to_owned(),
            good.replace(":2,", ":1,"),
            good.replace(&instance().to_string(), "not an instance"),
            with(r#""lan_hosting":"maybe""#),
            // A word this build does not know is never taken for `any`, the wider route.
            with(r#""tailscale_media":"maybe""#),
            with(r#""lan_hosting":"on","tailscale_media":"lan""#),
            // Nor is a sound word it does not know taken for `on`, which shares sound.
            with(r#""host_audio":"maybe""#),
            with(r#""host_audio":true"#),
            // Nor is an unknown guest direct P2P word taken for `on`.
            with(r#""guest_direct_p2p":"maybe""#),
            with(r#""guest_direct_p2p":true"#),
            // Nor is a lookup's word it does not know taken for a program that was found.
            with(r#""tailscale_program":{"kind":"maybe"}"#),
            with(r#""tailscale_program":{"kind":"refused"}"#),
            with(r#""tailscale_program":{"kind":"not_found","line":"x"}"#),
            with(r#""tailscale_program":"not_found""#),
            with(r#""extra":1"#),
            // A report that a host writes, with spaces after it, which the format allows.
            // Its size alone is wrong with it.
            format!("{good:<size$}", size = LIMIT + 1),
            access(r#""code""#),
            access(r#""pending","lan_access_reason":"another_network""#),
            access(r#""code","lan_open_sessions":2,"lan_open_last_began":1790000000"#),
        ] {
            saved(&damaged).unwrap();
            assert_eq!(read_in(directory.path()), Report::Unreadable, "{damaged}");
        }
        // One byte less of the same spaces, and the report is read.
        saved(&format!("{good:<LIMIT$}")).unwrap();
        assert_eq!(read_in(directory.path()), present(None));
    }

    /// A host that could not save its report runs without one. Where that is so, a missing
    /// report must not be taken for the mark of an older host.
    #[test]
    fn a_report_says_nothing_where_no_host_could_have_saved_one() {
        let directory = PrivateTestDirectory::new();
        let missing = directory.path().join("missing");
        assert_eq!(read_in(&missing), Report::Unreadable);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |mode| {
                let permissions = std::fs::Permissions::from_mode(mode);
                std::fs::set_permissions(directory.path(), permissions).unwrap();
            };
            mode(0o720);
            assert_eq!(read_in(directory.path()), Report::Unreadable);
            mode(0o700);
            assert_eq!(read_in(directory.path()), Report::Absent);
            // Nor is a report believed where another user could have put it.
            write_in(directory.path(), &instance(), of_lan(None)).unwrap();
            for shared in [0o720, 0o702] {
                mode(shared);
                assert_eq!(read_in(directory.path()), Report::Unreadable, "{shared:o}");
            }
            mode(0o700);
            assert_eq!(read_in(directory.path()), present(None));
        }
    }
}
