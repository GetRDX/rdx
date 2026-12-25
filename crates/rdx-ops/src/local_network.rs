//! What was last seen of macOS and the RDX viewer's use of the local network.
//!
//! macOS decides for each app whether it may use the local network (System Settings > Privacy
//! & Security > Local Network), and offers no way to ask what was decided: a program learns
//! of a refusal only when its search of the network is refused. While macOS is still asking,
//! or was never answered, no error arrives at all and the search just finds nothing. The
//! search that counts is the viewer's. The terminal interface is told by the viewer of a
//! refusal, and sees in two ways that macOS lets the viewer search: its search lists a
//! computer, which only an allowed viewer's does, or a refusal this run was told of ends,
//! since macOS reports a search it refuses as refused. It keeps the last of the two, refused
//! or let through, in a small file, and `rdx doctor` reads that file. Doctor never searches
//! the network itself: the first search is what makes macOS show its question.
//!
//! A viewer of this version also checks for itself (`rdx_session::lan::discovery::
//! LocalNetworkWatch`): it announces a small service of its own for a moment and browses for
//! it, which macOS refuses, lets through or leaves unanswered. The owner tells the interface
//! what that check found, and the interface keeps it as it keeps a search: a check that found
//! the viewer allowed as a search that listed a computer, one that macOS refused as a refusal,
//! and one that macOS left unanswered as that, with the app it is of. A viewer from before the
//! check tells nothing of one, and what is kept then comes from its searches alone.
//!
//! Only what the viewer's own search of the network lists counts as found. A saved pairing's
//! computer that answered the viewer at its address does not: the routing table decides how
//! that answer travelled, and one that came through a VPN or a route of Tailscale's is given
//! to a viewer macOS has not allowed as well.
//!
//! That a viewer was let through is kept with what macOS knows the viewer by (`Viewer`). An
//! update after which macOS sees another app starts its question over without any refusal,
//! and what was seen of the app before it says nothing of the new one. A refusal is kept
//! without its app, as the builds before this one kept it, so one that only the file tells
//! of proves nothing by being gone. An answer that macOS forgets by itself (its privacy
//! settings reset, a home folder moved to another Mac) is not seen here: the record stays
//! until a refusal is reported.
//!
//! macOS decides for each app, and each build channel has a viewer app of its own, while the
//! CLIs of both channels keep their state in one directory. So each channel has a file of its
//! own: what one channel's viewer was refused says nothing of the other's.
#[cfg(target_os = "macos")]
use crate::state_file;
#[cfg(target_os = "macos")]
use serde::{Deserialize, Serialize};
#[cfg(target_os = "macos")]
use std::{
    fs::{self, File},
    io,
    os::unix::fs::FileExt,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

/// What a person is told when macOS refuses the viewer: which app, and where to allow it.
pub const VIEWER_DENIED: &str = "macOS has not allowed the RDX viewer to use the local network. Allow it in System Settings > Privacy & Security > Local Network.";

/// What a person is told when a search found nothing and macOS is not known to let this
/// viewer search: it may still be asking, or never was answered, and says nothing then. An
/// allowed viewer on a Mac that has listed no computer yet is told the same on every run, so
/// the sentence says what to look at and asks for nothing that may already be done.
#[cfg(target_os = "macos")]
pub const VIEWER_UNPROVEN: &str = "None found. If the RDX viewer is not allowed in System Settings > Privacy & Security > Local Network, macOS has not let it search.";

/// `VIEWER_UNPROVEN` in one row of the narrowest list, for where other notes need the rows.
/// It keeps the uncertainty and the setting's place, and gives up "None found", which the
/// Local group says beside it.
#[cfg(target_os = "macos")]
pub const VIEWER_UNPROVEN_SHORT: &str = "macOS may not allow the viewer: Privacy > Local Network.";

/// What a person is told when the viewer's own check found that macOS has not been answered
/// whether the viewer may use the local network: its question may still be up, or may have
/// gone unanswered, and the viewer then finds nothing.
#[cfg(target_os = "macos")]
pub const VIEWER_UNANSWERED: &str = "macOS has not been told whether the RDX viewer may use the local network. Answer its question, or allow the viewer in System Settings > Privacy & Security > Local Network.";

/// The file that holds what was seen of the viewer of the build channel `channel`.
#[cfg(target_os = "macos")]
fn file_name(channel: &str) -> String {
    format!("local-network-{channel}.json")
}
/// The file holds a version, one time and one app; anything larger is not one this program
/// wrote.
#[cfg(target_os = "macos")]
const MAX_BYTES: usize = 1024;
#[cfg(target_os = "macos")]
const SCHEMA_VERSION: u8 = 1;

/// A thin 64-bit Mach-O file begins with `MACHO_64`, little-endian. A universal file begins
/// with `UNIVERSAL` and the number of its slices, big-endian whatever the slices are.
#[cfg(target_os = "macos")]
const MACHO_64: u32 = 0xfeed_facf;
#[cfg(target_os = "macos")]
const UNIVERSAL: u32 = 0xcafe_babe;
#[cfg(target_os = "macos")]
const MACHO_HEADER: usize = 32;
#[cfg(target_os = "macos")]
const UNIVERSAL_HEADER: u64 = 8;
#[cfg(target_os = "macos")]
const UNIVERSAL_ENTRY: usize = 20;
#[cfg(target_os = "macos")]
const LC_UUID: u32 = 0x1b;
/// A viewer's executable has one slice for each architecture and a few kilobytes of load
/// commands; a file that claims more than these is not read as one.
#[cfg(target_os = "macos")]
const MAX_SLICES: u32 = 4;
#[cfg(target_os = "macos")]
const MAX_COMMANDS: usize = 64 * 1024;

/// What macOS knows a viewer app by where it keeps the app's Local Network answer: the UUID
/// in the app's main executable. Packaging derives it from the bundle identifier, the
/// executable's place in the bundle and the architecture (`scripts/app/identity.mjs`),
/// so an update keeps it, and a renamed app or another bundle identifier is another app to
/// macOS, which then asks again.
#[cfg(target_os = "macos")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Viewer(String);

#[cfg(target_os = "macos")]
impl Viewer {
    /// Of the viewer app at `bundle`, whose main executable is named as the app is. None
    /// when that file is no executable this can read: such a viewer is known as none, and
    /// nothing it finds is kept beyond the run.
    pub fn at(bundle: &Path) -> Option<Self> {
        let executable = bundle.join("Contents/MacOS").join(bundle.file_stem()?);
        let uuids = executable_uuids(&File::open(executable).ok()?)?;
        let hex = |byte: &u8| format!("{byte:02x}");
        Some(Self(uuids.iter().flatten().map(hex).collect()))
    }
}

#[cfg(target_os = "macos")]
fn word_at(bytes: &[u8], at: usize) -> Option<[u8; 4]> {
    bytes.get(at..at + 4)?.try_into().ok()
}

/// The UUID of each Mach-O in `file`: one of a thin executable, and one of each slice of a
/// universal one. None for anything else.
#[cfg(target_os = "macos")]
fn executable_uuids(file: &File) -> Option<Vec<[u8; 16]>> {
    let mut head = [0; UNIVERSAL_HEADER as usize];
    file.read_exact_at(&mut head, 0).ok()?;
    if u32::from_be_bytes(word_at(&head, 0)?) != UNIVERSAL {
        return Some(vec![macho_uuid(file, 0)?]);
    }
    let slices = u32::from_be_bytes(word_at(&head, 4)?);
    if !(1..=MAX_SLICES).contains(&slices) {
        return None;
    }
    let uuid = |slice: u32| {
        let mut entry = [0; UNIVERSAL_ENTRY];
        let at = UNIVERSAL_HEADER + UNIVERSAL_ENTRY as u64 * u64::from(slice);
        file.read_exact_at(&mut entry, at).ok()?;
        // An entry is the slice's processor, twice, and then where it begins.
        macho_uuid(file, u32::from_be_bytes(word_at(&entry, 8)?).into())
    };
    (0..slices).map(uuid).collect()
}

/// The UUID of the Mach-O that begins at `start`: what its `LC_UUID` load command holds.
#[cfg(target_os = "macos")]
fn macho_uuid(file: &File, start: u64) -> Option<[u8; 16]> {
    let mut header = [0; MACHO_HEADER];
    file.read_exact_at(&mut header, start).ok()?;
    let size = u32::from_le_bytes(word_at(&header, 20)?) as usize;
    if u32::from_le_bytes(word_at(&header, 0)?) != MACHO_64 || size > MAX_COMMANDS {
        return None;
    }
    let mut commands = vec![0; size];
    file.read_exact_at(&mut commands, start + MACHO_HEADER as u64)
        .ok()?;
    let mut rest = commands.as_slice();
    loop {
        let length = u32::from_le_bytes(word_at(rest, 4)?) as usize;
        if u32::from_le_bytes(word_at(rest, 0)?) == LC_UUID {
            return rest.get(8..24)?.try_into().ok();
        }
        // Each command begins with what it is and how long it is, those two words
        // included: a shorter one is no command, and would be read here for ever.
        rest = rest.get(length..).filter(|_| length >= 8)?;
    }
}

/// Exactly one of the three times is there, and beside the second and the third the app it
/// is of. A file from before the second was kept has only the first. A program from before
/// the second or the third reads a file with it as one it did not write, and claims nothing.
#[cfg(target_os = "macos")]
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Saved {
    schema_version: u8,
    /// When the refusal was seen, in seconds since 1970.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    viewer_denied_at: Option<u64>,
    /// When macOS was first seen to let the viewer search since the last refusal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    viewer_allowed_at: Option<u64>,
    /// What macOS knew the viewer by that it let search (`Viewer`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    viewer_allowed_app: Option<String>,
    /// When the viewer's own check was first seen to find macOS unanswered since anything
    /// else was seen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    viewer_unanswered_at: Option<u64>,
    /// What macOS knew the viewer by that it had not answered (`Viewer`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    viewer_unanswered_app: Option<String>,
}

/// What is known of this build's viewer: the last of a refusal, of macOS letting it search
/// and of its check finding macOS unanswered. Times are in seconds since 1970.
#[cfg(target_os = "macos")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Seen {
    /// Neither, or a file that cannot be read or understood: nothing is claimed.
    Neither,
    Denied(u64),
    /// A search of the viewer listed a computer, its check found it allowed, or a refusal of
    /// it was seen to end.
    Allowed(u64),
    /// The viewer's own check found that macOS has not answered whether it may use the local
    /// network.
    Unanswered(u64),
}

/// What the viewer's search just came to, as far as macOS is concerned.
#[cfg(target_os = "macos")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Search {
    /// macOS reported that it refuses the viewer.
    Refused,
    /// The search listed a computer, which a viewer macOS refuses or has not answered
    /// cannot.
    Found,
    /// A whole list with no computer on it. By itself that says nothing of what macOS
    /// decided: a viewer it has not answered is given an empty list too.
    FoundNothing,
    /// The viewer's own check found that macOS lets it use the local network.
    Allowed,
    /// The viewer's own check found that macOS has not answered whether it may.
    Unanswered,
}

/// What was seen of this build's viewer, as `dir` keeps it, for the viewer app macOS knows
/// as `viewer`. That macOS let a viewer search counts only for that app: what was seen of
/// another app, or of one that could not be read, says nothing of this one. A refusal is
/// kept without its app, as it always was.
#[cfg(target_os = "macos")]
pub fn seen(dir: &Path, viewer: Option<&Viewer>) -> Seen {
    let file = dir.join(file_name(rdx_control::CHANNEL));
    let Some(bytes) = state_file::read(&file, MAX_BYTES).ok().flatten() else {
        return Seen::Neither;
    };
    let Ok(saved) = serde_json::from_slice::<Saved>(&bytes) else {
        return Seen::Neither;
    };
    let is_ours = |app: &Option<String>| {
        let app = app.clone().map(Viewer);
        app.is_some() && app.as_ref() == viewer
    };
    let (allowed, unanswered) = (&saved.viewer_allowed_app, &saved.viewer_unanswered_app);
    let times = (
        saved.viewer_denied_at,
        saved.viewer_allowed_at,
        saved.viewer_unanswered_at,
    );
    match (saved.schema_version, times) {
        (SCHEMA_VERSION, (Some(at), None, None)) if allowed.is_none() && unanswered.is_none() => {
            Seen::Denied(at)
        }
        (SCHEMA_VERSION, (None, Some(at), None)) if is_ours(allowed) && unanswered.is_none() => {
            Seen::Allowed(at)
        }
        (SCHEMA_VERSION, (None, None, Some(at))) if is_ours(unanswered) && allowed.is_none() => {
            Seen::Unanswered(at)
        }
        _ => Seen::Neither,
    }
}

/// What the file holds for `seen` of the viewer app macOS knows as `viewer`. None where no
/// file says it: neither was seen, or the app that was let through is known by nothing, and
/// a file that names no app could be read for none.
#[cfg(target_os = "macos")]
fn saved(seen: Seen, viewer: Option<&Viewer>) -> Option<Saved> {
    let mut saved = Saved {
        schema_version: SCHEMA_VERSION,
        viewer_denied_at: None,
        viewer_allowed_at: None,
        viewer_allowed_app: None,
        viewer_unanswered_at: None,
        viewer_unanswered_app: None,
    };
    match seen {
        Seen::Neither => return None,
        Seen::Denied(at) => saved.viewer_denied_at = Some(at),
        Seen::Allowed(at) => {
            saved.viewer_allowed_at = Some(at);
            saved.viewer_allowed_app = Some(viewer?.0.clone());
        }
        Seen::Unanswered(at) => {
            saved.viewer_unanswered_at = Some(at);
            saved.viewer_unanswered_app = Some(viewer?.0.clone());
        }
    }
    Some(saved)
}

/// Keeps in `dir` what was just seen of this build's viewer.
#[cfg(target_os = "macos")]
fn save(dir: &Path, seen: Seen, viewer: Option<&Viewer>) -> io::Result<()> {
    let file_name = file_name(rdx_control::CHANNEL);
    let Some(saved) = saved(seen, viewer) else {
        return match fs::remove_file(dir.join(&file_name)) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        };
    };
    let bytes = serde_json::to_vec(&saved).map_err(io::Error::other)?;
    state_file::replace(dir, &file_name, &bytes)
}

/// Keeps what doctor and the interface go by at what the viewer's searches came to, and saves
/// only a change, so that a list which is reported several times a second writes nothing.
#[cfg(target_os = "macos")]
pub struct Recorder {
    /// The RDX state directory; None where this computer has none, and then nothing is kept.
    dir: Option<PathBuf>,
    /// What macOS knows the viewer by whose searches are noted. None before a viewer was
    /// started, and for one that cannot be read.
    viewer: Option<Viewer>,
    /// What is kept: what the directory held when this run began, and what this run saw since.
    seen: Seen,
    /// This run was told that macOS refuses this viewer, so the end of that refusal is macOS
    /// letting it search. A refusal that only the file tells of names no app: an update may
    /// have put another app in the viewer's place, which macOS has not answered yet and
    /// reports no refusal of.
    was_refused_here: bool,
}

#[cfg(target_os = "macos")]
impl Recorder {
    pub fn at(dir: Option<PathBuf>, viewer: Option<Viewer>) -> Self {
        let kept = |dir: &Path| seen(dir, viewer.as_ref());
        let seen = dir.as_deref().map_or(Seen::Neither, kept);
        Self {
            dir,
            viewer,
            seen,
            was_refused_here: false,
        }
    }

    /// The searches noted from here on are those of the viewer app macOS knows as `viewer`.
    /// For another app than before, what the directory keeps is read for that one, and what
    /// this run saw of the app before counts no longer.
    pub fn watch(&mut self, viewer: Option<Viewer>) {
        if viewer != self.viewer {
            *self = Self::at(self.dir.take(), viewer);
        }
    }

    /// Whether macOS is known to let this viewer search: a search of it listed a computer, or
    /// a refusal of it was seen to end, and no refusal came after. Until then a search that
    /// finds nothing may be one that macOS has not let through.
    pub fn was_let_through(&self) -> bool {
        matches!(self.seen, Seen::Allowed(_))
    }

    /// The viewer's search just came to `search`.
    pub fn note(&mut self, search: Search) {
        let now = SystemTime::now().duration_since(UNIX_EPOCH);
        self.note_at(search, now.map_or(0, |since| since.as_secs()));
    }

    fn note_at(&mut self, search: Search, now: u64) {
        self.was_refused_here |= search == Search::Refused;
        let next = match (search, self.seen) {
            // A refusal that goes on is reported on every poll: the time it was first seen
            // stays, so that it is saved once and not again each second.
            (Search::Refused, Seen::Denied(at)) => Seen::Denied(at),
            (Search::Refused, _) => Seen::Denied(now),
            // The check's answer is macOS's own word now, and takes back what was seen
            // before it.
            (Search::Unanswered, Seen::Unanswered(at)) => Seen::Unanswered(at),
            (Search::Unanswered, _) => Seen::Unanswered(now),
            // Finding nothing takes back nothing that showed macOS let the viewer search:
            // the computer may have left.
            (Search::Found | Search::Allowed | Search::FoundNothing, Seen::Allowed(at)) => {
                Seen::Allowed(at)
            }
            (Search::Found | Search::Allowed, _) => Seen::Allowed(now),
            // Nor what its check found unanswered: that is what such a viewer finds.
            (Search::FoundNothing, Seen::Unanswered(at)) => Seen::Unanswered(at),
            // macOS reports a search it refuses as refused, so a whole list after a refusal
            // of this viewer is a search it let through: the person allowed the viewer.
            (Search::FoundNothing, Seen::Denied(_)) if self.was_refused_here => Seen::Allowed(now),
            // The end of a refusal that only another run saw takes the refusal back.
            (Search::FoundNothing, _) => Seen::Neither,
        };
        if next == self.seen {
            return;
        }
        self.seen = next;
        if let Some(dir) = &self.dir {
            // Doctor and the next run read this, and doctor says where its line comes from:
            // a save that failed leaves it at what was seen before, which the next change
            // corrects.
            let _ = save(dir, next, self.viewer.as_ref());
        }
    }
}

#[cfg(all(any(test, feature = "test-support"), target_os = "macos"))]
pub mod test_support {
    use super::*;

    /// A thin 64-bit executable whose UUID is `uuid` sixteen times, after a load command of
    /// another kind.
    pub fn thin(uuid: u8) -> Vec<u8> {
        let words = |values: &[u32]| -> Vec<u8> {
            values.iter().flat_map(|word| word.to_le_bytes()).collect()
        };
        // The header says two commands of forty bytes: one of sixteen, and the UUID's.
        let mut bytes = words(&[MACHO_64, 0x0100_000c, 0, 2, 2, 40, 0, 0]);
        bytes.extend(words(&[0x32, 16, 0, 0]));
        bytes.extend(words(&[LC_UUID, 24]));
        bytes.extend([uuid; 16]);
        bytes
    }

    /// A viewer app in `dir` that macOS would know by `uuid`, with `executable` as the
    /// bytes of its main executable.
    pub fn viewer_app_of(dir: &Path, uuid: u8, executable: &[u8]) -> PathBuf {
        let name = format!("Synthetic Viewer {uuid}");
        let app = dir.join(format!("{name}.app"));
        fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
        fs::write(app.join("Contents/MacOS").join(name), executable).unwrap();
        app
    }

    /// The viewer macOS knows by `uuid`, read from an app made for it in `dir`.
    pub fn viewer(dir: &Path, uuid: u8) -> Option<Viewer> {
        Viewer::at(&viewer_app_of(dir, uuid, &thin(uuid)))
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::test_support::{thin, viewer, viewer_app_of};
    use super::*;
    use crate::state_file::test_support::TempDir;

    /// A recorder of the searches of the viewer macOS knows by `uuid`, and that viewer.
    fn at(dir: &Path, uuid: u8) -> (Recorder, Option<Viewer>) {
        let viewer = viewer(dir, uuid);
        assert!(viewer.is_some());
        let recorder = Recorder::at(Some(dir.to_path_buf()), viewer.clone());
        (recorder, viewer)
    }

    fn file(dir: &Path) -> PathBuf {
        dir.join(file_name(rdx_control::CHANNEL))
    }

    #[test]
    fn what_a_search_came_to_is_kept_and_a_search_that_found_nothing_takes_back_only_a_refusal() {
        let state = TempDir::new();
        let dir = &state.0;
        let (mut recorder, viewer) = at(dir, 1);
        let kept = || seen(dir, viewer.as_ref());
        // Nothing was seen: nothing is created to say so, and nothing was found.
        recorder.note(Search::FoundNothing);
        assert_eq!(
            (kept(), file(dir).exists(), recorder.was_let_through()),
            (Seen::Neither, false, false)
        );
        recorder.note(Search::Refused);
        assert!(matches!(kept(), Seen::Denied(at) if at > 0));
        // A refusal that only another run saw is taken back by a search this run sees
        // through, and proves nothing by being gone: the file names no app for it.
        let (mut later, _) = at(dir, 1);
        assert!(!later.was_let_through());
        later.note(Search::FoundNothing);
        assert_eq!(
            (kept(), file(dir).exists(), later.was_let_through()),
            (Seen::Neither, false, false)
        );

        // A computer found proves the viewer was let through, and it stays proven through
        // the searches that find nothing: the computer may have left.
        later.note(Search::Found);
        assert!(matches!(kept(), Seen::Allowed(at) if at > 0) && later.was_let_through());
        let found = kept();
        later.note(Search::FoundNothing);
        later.note(Search::Found);
        assert_eq!((kept(), later.was_let_through()), (found, true));
        // A run that starts later knows it from the file.
        assert!(at(dir, 1).0.was_let_through());
        // A refusal seen after that puts the refusal back, and a computer found after it
        // takes it away again.
        later.note(Search::Refused);
        assert!(matches!(kept(), Seen::Denied(_)) && !later.was_let_through());
        later.note(Search::Found);
        assert!(matches!(kept(), Seen::Allowed(_)) && later.was_let_through());
    }

    /// The viewer's own check is macOS's word on the app: what it found is kept as a search
    /// would be, and unanswered is kept for that app until something else is seen of it. An
    /// empty list says nothing more, and a computer found or a refusal comes after it.
    #[test]
    fn what_the_viewers_own_check_found_is_kept_for_its_app_until_something_else_is_seen() {
        let state = TempDir::new();
        let dir = &state.0;
        let (mut recorder, viewer) = at(dir, 1);
        let kept = || seen(dir, viewer.as_ref());
        recorder.note_at(Search::Unanswered, 100);
        assert_eq!(kept(), Seen::Unanswered(100));
        assert!(!recorder.was_let_through());
        recorder.note_at(Search::Unanswered, 101);
        recorder.note_at(Search::FoundNothing, 102);
        assert_eq!(kept(), Seen::Unanswered(100));
        // Another app in the viewer's place is one macOS has not been seen to leave
        // unanswered, and a later run of the same app knows it from the file.
        let other = super::test_support::viewer(dir, 2);
        assert_eq!(seen(dir, other.as_ref()), Seen::Neither);
        assert_eq!(at(dir, 1).0.seen, Seen::Unanswered(100));
        recorder.note_at(Search::Allowed, 103);
        assert_eq!(kept(), Seen::Allowed(103));
        assert!(recorder.was_let_through());
        recorder.note_at(Search::FoundNothing, 104);
        assert_eq!(kept(), Seen::Allowed(103));
        // A check that finds macOS unanswered after it allowed the viewer is a reset of
        // the answer, which macOS does not report otherwise.
        recorder.note_at(Search::Unanswered, 105);
        assert_eq!(kept(), Seen::Unanswered(105));
        recorder.note_at(Search::Found, 106);
        assert_eq!(kept(), Seen::Allowed(106));
        recorder.note_at(Search::Unanswered, 107);
        recorder.note_at(Search::Refused, 108);
        assert_eq!(kept(), Seen::Denied(108));
        // A viewer that cannot be read keeps nothing of what its check found.
        let mut unread = Recorder::at(Some(dir.clone()), None);
        unread.note_at(Search::Unanswered, 109);
        assert!(!file(dir).exists());
    }

    /// A refusal is reported on every poll for as long as macOS refuses the viewer, and
    /// saving it each time would write the file once a second.
    #[test]
    fn a_refusal_that_goes_on_is_saved_once() {
        let state = TempDir::new();
        let file = file(&state.0);
        let (mut recorder, viewer) = at(&state.0, 1);
        recorder.note_at(Search::Refused, 100);
        let first = fs::read(&file).unwrap();
        recorder.note_at(Search::Refused, 101);
        assert_eq!(fs::read(&file).unwrap(), first);
        assert_eq!(seen(&state.0, viewer.as_ref()), Seen::Denied(100));
        // A refusal seen again after a computer was found is a new one.
        recorder.note_at(Search::Found, 102);
        recorder.note_at(Search::Refused, 103);
        assert_eq!(seen(&state.0, viewer.as_ref()), Seen::Denied(103));
    }

    /// The record is the proof that macOS let one app search. After an update that makes
    /// macOS see another app, macOS asks again and reports no refusal meanwhile: the record
    /// of the app before must not say that this one was let through. What the interface
    /// then says is the worker's test (`tui::session`); this is what the file is read as,
    /// for doctor too, and what a run that goes on with another app keeps.
    #[test]
    fn what_was_seen_of_one_viewer_says_nothing_of_another_or_of_one_that_cannot_be_read() {
        let state = TempDir::new();
        let dir = &state.0;
        let (mut recorder, first) = at(dir, 1);
        recorder.note_at(Search::Found, 100);
        assert_eq!(seen(dir, first.as_ref()), Seen::Allowed(100));
        let second = viewer(dir, 2);
        assert_eq!(seen(dir, second.as_ref()), Seen::Neither);
        assert_eq!(seen(dir, None), Seen::Neither);
        // The run goes on with another app in the viewer's place.
        recorder.watch(second.clone());
        assert!(!recorder.was_let_through());
        recorder.watch(first.clone());
        assert!(recorder.was_let_through());
        // The same app started again keeps the refusal this run saw of it, and the end of
        // that refusal is kept as macOS letting that app search.
        recorder.note(Search::Refused);
        recorder.watch(first.clone());
        recorder.note(Search::FoundNothing);
        assert!(matches!(seen(dir, first.as_ref()), Seen::Allowed(at) if at != 100));
        assert_eq!(seen(dir, second.as_ref()), Seen::Neither);
        // A refusal seen of one app proves nothing of another by being gone: macOS reports
        // no refusal of an app it has not answered yet.
        recorder.note(Search::Refused);
        recorder.watch(second.clone());
        recorder.note(Search::FoundNothing);
        assert!(!recorder.was_let_through());
        let kept = (seen(dir, second.as_ref()), file(dir).exists());
        assert_eq!(kept, (Seen::Neither, false));

        // A viewer that cannot be read finds for this run, and no file says that it did.
        let mut unread = Recorder::at(Some(dir.clone()), None);
        unread.note(Search::Found);
        assert!(unread.was_let_through());
        assert!(!file(dir).exists());
        assert!(!Recorder::at(Some(dir.clone()), None).was_let_through());
    }

    #[test]
    fn a_file_is_read_as_what_it_says_and_one_this_program_did_not_write_claims_nothing() {
        let state = TempDir::new();
        let file = file(&state.0);
        let viewer = viewer(&state.0, 1);
        let app = "01".repeat(16);
        let allowed = |app: &str| {
            format!(r#"{{"schema_version":1,"viewer_allowed_at":6,"viewer_allowed_app":"{app}"}}"#)
        };
        for bytes in [
            "{".to_owned(),
            r#"{"schema_version":2,"viewer_denied_at":5}"#.to_owned(),
            r#"{"schema_version":1,"viewer_denied_at":5,"host":true}"#.to_owned(),
            r#"{"schema_version":1}"#.to_owned(),
            r#"{"schema_version":1,"viewer_denied_at":5,"viewer_allowed_at":6}"#.to_owned(),
            // Let through, and no app or another is named: that is not this viewer.
            r#"{"schema_version":1,"viewer_allowed_at":6}"#.to_owned(),
            allowed(&"02".repeat(16)),
            allowed(""),
            format!(r#"{{"schema_version":1,"viewer_denied_at":5,"viewer_allowed_app":"{app}"}}"#),
            r#"{"schema_version":1,"viewer_unanswered_at":7}"#.to_owned(),
            format!(
                r#"{{"schema_version":1,"viewer_unanswered_at":7,"viewer_unanswered_app":"{}"}}"#,
                "02".repeat(16)
            ),
            format!(
                r#"{{"schema_version":1,"viewer_unanswered_at":7,"viewer_allowed_app":"{app}"}}"#
            ),
            format!(
                r#"{{"schema_version":1,"viewer_denied_at":5,"viewer_unanswered_app":"{app}"}}"#
            ),
            format!(
                r#"{{"schema_version":1,"viewer_allowed_at":6,"viewer_allowed_app":"{app}","viewer_unanswered_app":"{app}"}}"#
            ),
            format!(
                r#"{{"schema_version":1,"viewer_allowed_at":6,"viewer_unanswered_at":7,"viewer_allowed_app":"{app}","viewer_unanswered_app":"{app}"}}"#
            ),
        ] {
            fs::write(&file, &bytes).unwrap();
            assert_eq!(seen(&state.0, viewer.as_ref()), Seen::Neither, "{bytes}");
        }
        // The file as an earlier build wrote it holds only the refusal, which is read for
        // whatever viewer is there.
        fs::write(&file, r#"{"schema_version":1,"viewer_denied_at":5}"#).unwrap();
        assert_eq!(seen(&state.0, viewer.as_ref()), Seen::Denied(5));
        assert_eq!(seen(&state.0, None), Seen::Denied(5));
        fs::write(&file, allowed(&app)).unwrap();
        assert_eq!(seen(&state.0, viewer.as_ref()), Seen::Allowed(6));
        let unanswered = format!(
            r#"{{"schema_version":1,"viewer_unanswered_at":7,"viewer_unanswered_app":"{app}"}}"#
        );
        fs::write(&file, unanswered).unwrap();
        assert_eq!(seen(&state.0, viewer.as_ref()), Seen::Unanswered(7));
        assert_eq!(seen(&state.0, None), Seen::Neither);
    }

    /// macOS goes by the UUID in the app's main executable, which is in one load command of
    /// a thin file and of each slice of a universal one. Anything else is no viewer this
    /// can name, and is read without being trusted for its lengths.
    #[test]
    fn a_viewer_is_known_by_the_uuid_of_its_main_executable() {
        let state = TempDir::new();
        let dir = &state.0;
        let one = viewer(dir, 1).unwrap();
        assert_eq!(one, Viewer("01".repeat(16)));
        assert_ne!(Some(one), viewer(dir, 2));

        let be = |words: &[u32]| -> Vec<u8> {
            words.iter().flat_map(|word| word.to_be_bytes()).collect()
        };
        // Two slices, at 48 and at 120: each entry is five words, the third where it begins.
        let mut universal = be(&[UNIVERSAL, 2, 7, 3, 48, 72, 0, 12, 0, 120, 72, 0]);
        universal.extend(thin(3));
        universal.extend(thin(4));
        let both = Viewer::at(&viewer_app_of(dir, 3, &universal));
        assert_eq!(both, Some(Viewer("03".repeat(16) + &"04".repeat(16))));

        // A first command that says it is no bytes long, and a file whose second command is
        // no UUID's.
        let mut endless = thin(5);
        endless[36..40].fill(0);
        let mut no_uuid = thin(6);
        no_uuid[48] = 0x32;
        for (uuid, unreadable) in [
            (5, endless),
            (6, no_uuid),
            (7, b"#!/bin/sh\n".to_vec()),
            (8, thin(8)[..40].to_vec()),
            (9, be(&[UNIVERSAL, 9, 0, 0, 0, 0, 0])),
            (10, be(&[UNIVERSAL, 1, 7, 3, 4096, 72, 0])),
        ] {
            let app = viewer_app_of(dir, uuid, &unreadable);
            assert_eq!(Viewer::at(&app), None, "{uuid}");
        }
        assert_eq!(Viewer::at(&dir.join("No Viewer.app")), None);

        // The files above are made here, as this reads them. The program this test runs in
        // is one the linker made, and it has its one UUID.
        let this = File::open(std::env::current_exe().unwrap()).unwrap();
        let linked = executable_uuids(&this).unwrap();
        assert!(linked.len() == 1 && linked[0] != [0; 16]);
    }

    /// A Mac can have the development and the release viewer installed, each with an answer
    /// of its own in System Settings, and their CLIs share the state directory.
    #[test]
    fn what_the_other_channels_viewer_was_refused_is_neither_reported_nor_taken_away() {
        let state = TempDir::new();
        let dir = &state.0;
        let other = match rdx_control::CHANNEL {
            "release" => "development",
            _ => "release",
        };
        let theirs = dir.join(file_name(other));
        let kept = br#"{"schema_version":1,"viewer_denied_at":5}"#;
        fs::write(&theirs, kept).unwrap();
        let (mut recorder, viewer) = at(dir, 1);
        let ours = || seen(dir, viewer.as_ref());
        assert_eq!(
            ours(),
            Seen::Neither,
            "the other viewer's refusal was reported"
        );

        recorder.note(Search::Refused);
        assert!(matches!(ours(), Seen::Denied(at) if at != 5));
        // This build's viewer is let through: only its own record changes.
        recorder.note(Search::FoundNothing);
        assert!(matches!(ours(), Seen::Allowed(_)));
        assert_eq!(fs::read(&theirs).unwrap(), kept);
    }
}
