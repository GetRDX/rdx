//! Which `tailscale` programs a Mac or a Linux computer may ask about a peer.
//!
//! What that program answers decides who is let in, so one that another account can replace
//! is not asked. On macOS, Tailscale.app in `/Applications` is taken as before. Every other
//! place, the same app in the account's own Applications folder included, belongs to whoever
//! installed it, so the path is followed from `/` one name at a time, and refused at the
//! first folder, link or file that somebody else could change. Somebody else is anyone but
//! root and this account, and, on macOS, the `admin` group, which is what macOS itself trusts
//! with `/Applications`. Linux trusts no group: a group's write bit is a reason to refuse
//! there, whatever the group is.
//!
//! Every program that passes is handed on, in the order of the places: which of them is
//! asked is the caller's to say, by which one answers.

use std::{
    ffi::{CStr, OsStr, OsString},
    fmt, fs, io,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Component, Path, PathBuf},
};

/// Tailscale.app in `/Applications`, which is taken as before and which only a Mac has.
#[cfg(target_os = "macos")]
pub(in crate::tailscale) const APP: [&str; 2] = [
    "/Applications/Tailscale.app/Contents/MacOS/tailscale",
    "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
];
/// The same app in the account's own Applications folder, which the rule judges. Each place
/// that begins with `~/` is in the account's home folder.
#[cfg(target_os = "macos")]
const OWN_APP: [&str; 2] = [
    "~/Applications/Tailscale.app/Contents/MacOS/tailscale",
    "~/Applications/Tailscale.app/Contents/MacOS/Tailscale",
];
/// Where a command-line `tailscale` is installed on macOS, in the order the places are looked
/// at after the app: Homebrew on Intel and on Apple silicon, MacPorts, Nix (the default
/// profile and the account's own), and a build from source, which `go install` puts in Go's
/// own default folder. nix-darwin's system profile, `/run/current-system`, is not among them:
/// on macOS `/run` leads to `/private/var/run`, which the `daemon` group may write to, so it
/// could never pass, and its refusal would ask a person to change a folder of macOS's own.
#[cfg(target_os = "macos")]
const PROGRAMS: [&str; 6] = [
    "/usr/local/bin/tailscale",
    "/opt/homebrew/bin/tailscale",
    "/opt/local/bin/tailscale",
    "/nix/var/nix/profiles/default/bin/tailscale",
    "~/.nix-profile/bin/tailscale",
    "~/go/bin/tailscale",
];
/// Where a command-line `tailscale` is installed on Linux, in the order the places are looked
/// at, and whether the place itself is what gets run. Each place that begins with `~/` is in
/// the account's home folder, which the account database names: `HOME`, `GOBIN` and `GOPATH`
/// are the environment and are not read. Linux has no Tailscale.app to take without the rule,
/// so every place here is judged.
#[cfg(target_os = "linux")]
const PLACES: [(&str, bool); 6] = [
    ("/usr/bin/tailscale", false),
    ("/usr/local/bin/tailscale", false),
    // `/snap/bin/tailscale` is normally a root-owned link to `/usr/bin/snap`, snapd's own
    // command-line program. Running that program would run snapd's CLI, not the tailscale
    // snap, so this place is run by its own path: argv[0] is what makes snapd dispatch the
    // app. The walk still judges every folder on the way and the link's target, and nobody
    // outside root and this account can retarget the link.
    ("/snap/bin/tailscale", true),
    ("/nix/var/nix/profiles/default/bin/tailscale", false),
    ("~/.nix-profile/bin/tailscale", false),
    ("~/go/bin/tailscale", false),
];
/// Where Nix keeps what it installs. Its folders are named for software, never for an
/// account, so a refusal may name a place there wherever the path came from.
const NIX_STORE: &str = "/nix/store";

/// More links than an install chains together. The kernel itself gives up at 32.
const MAX_LINKS: usize = 16;
const GROUP_WRITE: u32 = 0o020;
const EVERYONE_WRITE: u32 = 0o002;
/// The execute bits of the owner, the group and everyone else.
const EXECUTE: u32 = 0o111;
/// The `admin` group of macOS, whose write bit is let through. Its members can become root
/// already, and can already change `/Applications`, where the Tailscale.app that is asked
/// first is kept. Homebrew gives the folders of an ordinary install to this group. Linux has
/// no such group: gid 80 is arbitrary there and its members may be no one in particular, so
/// Linux trusts no group at all.
#[cfg(target_os = "macos")]
pub(in crate::tailscale) const ADMIN_GID: u32 = 80;
/// The groups whose write bit the walk to a program lets through: macOS's `admin` alone, and
/// none on Linux.
#[cfg(target_os = "macos")]
const PROGRAM_GROUPS: [u32; 1] = [ADMIN_GID];
#[cfg(target_os = "linux")]
const PROGRAM_GROUPS: [u32; 0] = [];

/// How the line says a group may write to what the walk stopped at. macOS lets `admin`
/// through and so names it; Linux trusts no group and names none, since "admin" would be
/// false there.
#[cfg(target_os = "macos")]
const GROUP_FAULT: &str = "can be changed by a group other than admin";
#[cfg(target_os = "linux")]
const GROUP_FAULT: &str = "can be changed by a group";

/// The end of the line. A Mac may name the app that is never judged as what to install
/// instead; Linux has no such app, and says only what a correction is.
#[cfg(target_os = "macos")]
const CORRECTION: &str =
    ". Tailscale stays unavailable until that is corrected or Tailscale.app is installed.";
#[cfg(target_os = "linux")]
const CORRECTION: &str = ". Tailscale stays unavailable until that is corrected.";

/// A `tailscale` outside Tailscale.app in `/Applications` that is installed and not asked,
/// and why.
#[derive(Debug, PartialEq, Eq)]
pub struct TailscaleRefusal {
    candidate: PathBuf,
    /// The folder, link or file the walk stopped at.
    at: PathBuf,
    reason: Reason,
    /// The account's home folder, which the line says as `~`.
    home: Option<PathBuf>,
}

/// What a walk stopped at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::tailscale) enum Thing {
    Folder,
    Link,
    Program,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::tailscale) enum Reason {
    /// It belongs to an account that is neither root nor this one.
    Owner(Thing),
    /// Its group may write to it, and that group is not one the walk lets through.
    Group(Thing),
    /// Everyone may write to it.
    Everyone(Thing),
    /// An extended or POSIX access list may let another account change it.
    Acl(Thing),
    Dangling,
    TooManyLinks,
    NotAProgram,
    Unreadable,
}

impl fmt::Display for Reason {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (thing, fault) = match self {
            Self::Owner(thing) => (thing, "belongs to another account"),
            Self::Group(thing) => (thing, GROUP_FAULT),
            Self::Everyone(thing) => (thing, "can be changed by everyone"),
            Self::Acl(thing) => (thing, "has an access list that lets others change it"),
            Self::Dangling => return out.write_str("it leads to a file that is not there"),
            Self::TooManyLinks => return out.write_str("it leads through too many links"),
            Self::NotAProgram => return out.write_str("it does not lead to a program file"),
            Self::Unreadable => return out.write_str("it could not be checked"),
        };
        let thing = match thing {
            Thing::Folder => "a folder in its path",
            Thing::Link => "a link in its path",
            Thing::Program => "the program",
        };
        write!(out, "{thing} {fault}")
    }
}

impl Reason {
    fn unread(error: &io::Error) -> Self {
        // The name itself was seen before the walk began, so what is missing is what it
        // leads to.
        if error.kind() == io::ErrorKind::NotFound {
            Self::Dangling
        } else {
            Self::Unreadable
        }
    }
}

impl TailscaleRefusal {
    /// Whether the line says where the walk stopped. The line goes to a public log, so it
    /// names a place only above the candidate or inside the folder the candidate is installed
    /// into (`/usr/local`, `/opt/homebrew`, `~/go`), where the names are those of software,
    /// and anywhere in the Nix store, whose folders are named for software. A link that leads
    /// anywhere else leads into this computer's own layout, which can hold an account name,
    /// and so can a folder above the account's home folder.
    fn names_place(&self) -> bool {
        let installed_into = self.candidate.parent().and_then(Path::parent);
        let is_above = self.candidate.starts_with(&self.at);
        let is_inside = installed_into.is_some_and(|folder| self.at.starts_with(folder));
        let is_above_home = self
            .home
            .as_deref()
            .is_some_and(|home| self.candidate.starts_with(home) && !self.at.starts_with(home));
        let is_in_store = self.at.starts_with(NIX_STORE);
        let is_installed_place = (is_above || is_inside) && !is_above_home;
        self.at != self.candidate && (is_installed_place || is_in_store)
    }

    /// A path as the line says it: the account's home folder as `~`, so that the line names
    /// no account.
    fn shown(&self, path: &Path) -> String {
        let inside = self
            .home
            .as_deref()
            .and_then(|home| path.strip_prefix(home).ok());
        match inside {
            Some(inside) if inside.as_os_str().is_empty() => "~".to_owned(),
            Some(inside) => format!("~/{}", inside.display()),
            None => path.display().to_string(),
        }
    }
}

impl fmt::Display for TailscaleRefusal {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        let candidate = self.shown(&self.candidate);
        write!(out, "RDX does not use {candidate}: {}", self.reason)?;
        if self.names_place() {
            write!(out, " ({})", self.shown(&self.at))?;
        }
        out.write_str(CORRECTION)
    }
}

/// The programs that may be asked, in the order of the places, each once. The error holds
/// the first refusal when a `tailscale` is installed and none may be asked, and nothing when
/// none is installed.
pub(super) fn find() -> Result<Vec<PathBuf>, Option<TailscaleRefusal>> {
    find_in(account_home().as_deref(), this_account())
}

/// The effective account: the one whose rights a query runs with.
pub(in crate::tailscale) fn this_account() -> u32 {
    unsafe { libc::geteuid() }
}

/// The effective account's home folder as the system's account database names it, never
/// as `HOME` or anything else in the environment says. None where it names none, and the
/// places in the home folder are then not looked at.
fn account_home() -> Option<PathBuf> {
    let mut entry = std::mem::MaybeUninit::<libc::passwd>::uninit();
    let mut storage = vec![0u8; 16384];
    let mut result = std::ptr::null_mut();
    let status = unsafe {
        libc::getpwuid_r(
            this_account(),
            entry.as_mut_ptr(),
            storage.as_mut_ptr().cast(),
            storage.len(),
            &mut result,
        )
    };
    if status != 0 || result.is_null() {
        return None;
    }
    let entry = unsafe { entry.assume_init() };
    if entry.pw_dir.is_null() {
        return None;
    }
    let home = unsafe { CStr::from_ptr(entry.pw_dir) }.to_bytes();
    let home = PathBuf::from(OsStr::from_bytes(home));
    // A relative home would be read from wherever RDX was started.
    home.is_absolute().then_some(home)
}

/// Where `place` is on this computer: in `home` where it begins with `~/`. None for a place
/// in a home folder where the account has none.
fn placed(place: &str, home: Option<&Path>) -> Option<PathBuf> {
    match place.strip_prefix("~/") {
        Some(inside) => home.map(|home| home.join(inside)),
        None => Some(PathBuf::from(place)),
    }
}

/// Where a place on this computer is, and whether the place itself is the program to run.
struct Placed {
    path: PathBuf,
    /// Whether `path` is what gets run, not the file it leads to. True for Snap's place
    /// alone: `/snap/bin/tailscale` is a link to snapd's own program, and running the link
    /// makes snapd dispatch the tailscale app, where running the target would run snapd's
    /// command-line program. Every other place runs the file the path leads to.
    as_placed: bool,
}

/// An ordinary place: the file the path leads to is what gets run.
impl From<PathBuf> for Placed {
    fn from(path: PathBuf) -> Self {
        Self {
            path,
            as_placed: false,
        }
    }
}

/// [`find`] for the account `uid` whose home folder is `home`.
#[cfg(target_os = "macos")]
fn find_in(home: Option<&Path>, uid: u32) -> Result<Vec<PathBuf>, Option<TailscaleRefusal>> {
    let places = OWN_APP
        .iter()
        .chain(&PROGRAMS)
        .filter_map(|place| placed(place, home))
        .map(Placed::from);
    usable(&APP, places, home, uid)
}

/// The Linux places on this computer, in the order the table writes them, which is what the
/// lookup looks at. Each place that begins with `~/` is in `home`; where it has none, those
/// places are skipped.
#[cfg(target_os = "linux")]
fn places(home: Option<&Path>) -> impl Iterator<Item = Placed> + '_ {
    PLACES.iter().filter_map(move |&(place, as_placed)| {
        Some(Placed {
            path: placed(place, home)?,
            as_placed,
        })
    })
}

/// [`find`] for Linux: every place is judged, and there is no app to take without the rule.
#[cfg(target_os = "linux")]
fn find_in(home: Option<&Path>, uid: u32) -> Result<Vec<PathBuf>, Option<TailscaleRefusal>> {
    let no_app: [PathBuf; 0] = [];
    usable(&no_app, places(home), home, uid)
}

/// The first of `app` that is a file, taken as before, and then every one of `places` that
/// passes the rule, in their order. A file that two places lead to, such as the app's two
/// names on a volume that ignores case, is given once, where it came first. A refused place
/// is passed over, and said only where nothing may be asked. Linux has no `app`, and every
/// one of its places is judged.
fn usable<P: AsRef<Path>, Q: Into<Placed>>(
    app: &[P],
    places: impl IntoIterator<Item = Q>,
    home: Option<&Path>,
    uid: u32,
) -> Result<Vec<PathBuf>, Option<TailscaleRefusal>> {
    let app = app.iter().map(AsRef::as_ref).find(|path| path.is_file());
    let mut found: Vec<PathBuf> = app.map(Path::to_owned).into_iter().collect();
    let mut refused = None;
    for placed in places {
        let placed = placed.into();
        match judge(&placed.path, uid, placed.as_placed) {
            Ok(Some(program)) if !found.iter().any(|seen| is_same_file(seen, &program)) => {
                found.push(program);
            }
            Ok(_) => (),
            // The first refusal is the one a person has to deal with first.
            Err(refusal) => {
                let home = home.map(Path::to_owned);
                refused = refused.or(Some(TailscaleRefusal { home, ..refusal }));
            }
        }
    }
    if found.is_empty() {
        Err(refused)
    } else {
        Ok(found)
    }
}

/// Whether two paths lead to one file. Where either cannot be read they are taken for two:
/// the worst that comes of it is that one program is asked twice.
fn is_same_file(first: &Path, second: &Path) -> bool {
    match (fs::metadata(first), fs::metadata(second)) {
        (Ok(first), Ok(second)) => (first.dev(), first.ino()) == (second.dev(), second.ino()),
        _ => false,
    }
}

/// The file `candidate` leads to, which is what gets run: a link changed afterwards is not
/// followed again. `as_placed` names the one exception, Snap's place: the path itself is the
/// program, and every folder and the target are judged exactly as for a place that runs the
/// file it leads to. `Ok(None)` when nothing is installed at `candidate`.
fn judge(candidate: &Path, uid: u32, as_placed: bool) -> Result<Option<PathBuf>, TailscaleRefusal> {
    // Looked at before the walk, so that a folder with no `tailscale` in it is never the
    // subject of a refusal.
    let is_missing =
        fs::symlink_metadata(candidate).is_err_and(|error| error.kind() == io::ErrorKind::NotFound);
    if is_missing {
        return Ok(None);
    }
    match Walk::run(candidate, uid) {
        Ok(program) if !as_placed => Ok(Some(program)),
        Ok(_) => Ok(Some(candidate.to_owned())),
        Err((at, reason)) => Err(TailscaleRefusal {
            candidate: candidate.to_owned(),
            at,
            reason,
            home: None,
        }),
    }
}

/// Where a walk stopped, and why.
pub(in crate::tailscale) type Stop = (PathBuf, Reason);

enum Step {
    /// Start again at `/`.
    Root,
    /// `..`
    Up,
    Name(OsString),
}

impl Step {
    fn of(component: Component<'_>) -> Option<Self> {
        match component {
            Component::RootDir => Some(Self::Root),
            Component::ParentDir => Some(Self::Up),
            Component::Normal(name) => Some(Self::Name(name.to_owned())),
            // `.` is the folder the walk stands in already, and a Unix path has no prefix.
            Component::CurDir | Component::Prefix(_) => None,
        }
    }
}

/// Follows a path the way the kernel would, one name at a time, and judges each folder, link
/// and file on the way. The kernel offers no way on macOS to run a file that was judged
/// through an open handle, so the answer has to hold for the path itself: once every folder
/// from `/` down is one that only root, this account and the groups the walk trusts (on macOS
/// `admin` alone, and none on Linux) can change, nobody else can make the path name something
/// else later.
///
/// The same walk leads to the local Tailscale's own socket (`local/macos.rs`), which names
/// the groups of the system folders on its way and judges what it reaches by its own rule.
pub(in crate::tailscale) struct Walk {
    uid: u32,
    /// The groups whose write bit is let through.
    groups: &'static [u32],
    /// The folder the walk stands in. It holds no link: each one met was replaced by where
    /// it leads.
    here: PathBuf,
    /// The names still to follow, the next one last.
    pending: Vec<Step>,
    links: usize,
}

impl Walk {
    fn new(uid: u32, groups: &'static [u32]) -> Self {
        Self {
            uid,
            groups,
            here: PathBuf::new(),
            pending: Vec::new(),
            links: 0,
        }
    }

    fn run(candidate: &Path, uid: u32) -> Result<PathBuf, Stop> {
        let (walk, file, found) = Self::reach(candidate, uid, &PROGRAM_GROUPS)?;
        walk.program(file, &found)
    }

    /// What `candidate` leads to once every folder and link on the way has passed the rule:
    /// the first thing that is neither, as it was found and not judged yet. Whoever asked
    /// judges it, since a program and a socket are held to different rules. The walk comes
    /// back with it for a caller that judges by the walk's own rule.
    pub(in crate::tailscale) fn reach(
        candidate: &Path,
        uid: u32,
        groups: &'static [u32],
    ) -> Result<(Self, PathBuf, fs::Metadata), Stop> {
        let mut walk = Self::new(uid, groups);
        // Joined to `/`, so that every walk starts at the top whatever it is given.
        walk.queue(&Path::new("/").join(candidate));
        while let Some(step) = walk.pending.pop() {
            if let Some((file, found)) = walk.take(step)? {
                // A name after a file takes the file for a folder.
                if !walk.pending.is_empty() {
                    return Err((file, Reason::NotAProgram));
                }
                return Ok((walk, file, found));
            }
        }
        // The names ended at a folder.
        Err((walk.here, Reason::NotAProgram))
    }

    fn queue(&mut self, path: &Path) {
        self.pending
            .extend(path.components().rev().filter_map(Step::of));
    }

    /// Follows one name. `Some` is what the names led to that is no folder and no link.
    fn take(&mut self, step: Step) -> Result<Option<(PathBuf, fs::Metadata)>, Stop> {
        let entry = match step {
            Step::Root => PathBuf::from("/"),
            Step::Up => {
                // Judged on the way down. `here` holds no link, so the folder above it in
                // the path is the one that holds it.
                self.here.pop();
                return Ok(None);
            }
            Step::Name(name) => self.here.join(name),
        };
        let found = match fs::symlink_metadata(&entry) {
            Ok(found) => found,
            Err(error) => return Err((entry, Reason::unread(&error))),
        };
        let kind = found.file_type();
        if kind.is_symlink() {
            self.follow(entry, &found)?;
        } else if kind.is_dir() {
            self.here = self.only_ours(entry, &found, Thing::Folder)?;
        } else {
            return Ok(Some((entry, found)));
        }
        Ok(None)
    }

    fn follow(&mut self, link: PathBuf, found: &fs::Metadata) -> Result<(), Stop> {
        // A link's mode decides nothing. Its owner is whoever chose where it leads.
        if !self.is_ours(found) {
            return Err((link, Reason::Owner(Thing::Link)));
        }
        self.links += 1;
        if self.links > MAX_LINKS {
            return Err((link, Reason::TooManyLinks));
        }
        let target = fs::read_link(&link).map_err(|_| (link, Reason::Unreadable))?;
        self.queue(&target);
        Ok(())
    }

    fn program(&self, file: PathBuf, found: &fs::Metadata) -> Result<PathBuf, Stop> {
        // A socket or a device is no program. Nor is a file that nobody may run: taking it
        // would end the lookup at something that cannot answer, with a usable one after it.
        let is_program = found.is_file() && found.mode() & EXECUTE != 0;
        if !is_program {
            return Err((file, Reason::NotAProgram));
        }
        self.only_ours(file, found, Thing::Program)
    }

    /// The rule for a folder or a file: it belongs to root or this account, everyone else
    /// may not write to it, and its group may only if the walk lets that group through,
    /// which for a program is `admin` on macOS and no group at all on Linux. The owner comes
    /// first, so the group never stands in for it: another account's folder is refused also
    /// when `admin` may write to it. Hands `path` back when the rule holds.
    fn only_ours(
        &self,
        path: PathBuf,
        found: &fs::Metadata,
        thing: Thing,
    ) -> Result<PathBuf, Stop> {
        let mode = found.mode();
        let reason = if !self.is_ours(found) {
            Reason::Owner(thing)
        } else if mode & EVERYONE_WRITE != 0 {
            Reason::Everyone(thing)
        } else if mode & GROUP_WRITE != 0 && !self.groups.contains(&found.gid()) {
            Reason::Group(thing)
        } else if let Err(reason) = no_acl_grants_at(&path, found.is_dir(), thing) {
            reason
        } else {
            return Ok(path);
        };
        Err((path, reason))
    }

    fn is_ours(&self, found: &fs::Metadata) -> bool {
        found.uid() == 0 || found.uid() == self.uid
    }
}

/// Refuses extended ACL allow entries on macOS (`acl_get_link_np`) without following symlinks;
/// deny-only entries (such as macOS's `group:everyone deny delete` on home directories) are
/// permitted. An ACL that cannot be read fails closed as [`Reason::Unreadable`].
#[cfg(target_os = "macos")]
fn no_acl_grants_at(path: &Path, _is_dir: bool, thing: Thing) -> Result<(), Reason> {
    unsafe extern "C" {
        fn acl_get_link_np(path: *const libc::c_char, kind: libc::c_int) -> *mut libc::c_void;
        fn acl_get_entry(
            acl: *mut libc::c_void,
            id: libc::c_int,
            entry: *mut *mut libc::c_void,
        ) -> libc::c_int;
        fn acl_get_tag_type(entry: *mut libc::c_void, tag: *mut libc::c_int) -> libc::c_int;
        fn acl_free(object: *mut libc::c_void) -> libc::c_int;
    }
    const ACL_TYPE_EXTENDED: libc::c_int = 0x100;
    const ACL_EXTENDED_DENY: libc::c_int = 2;

    let c_path =
        std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(|_| Reason::Unreadable)?;
    unsafe { *libc::__error() = 0 };
    let acl = unsafe { acl_get_link_np(c_path.as_ptr(), ACL_TYPE_EXTENDED) };
    if acl.is_null() {
        return match io::Error::last_os_error().raw_os_error() {
            Some(libc::ENOENT) => Ok(()),
            _ => Err(Reason::Unreadable),
        };
    }
    let result = (|| {
        let mut id = 0;
        for _ in 0..=169 {
            let mut entry = std::ptr::null_mut();
            unsafe { *libc::__error() = 0 };
            if unsafe { acl_get_entry(acl, id, &mut entry) } != 0 {
                return match io::Error::last_os_error().raw_os_error() {
                    Some(libc::EINVAL) => Ok(()),
                    _ => Err(Reason::Unreadable),
                };
            }
            let mut tag = 0;
            if unsafe { acl_get_tag_type(entry, &mut tag) } != 0 {
                return Err(Reason::Unreadable);
            }
            if tag != ACL_EXTENDED_DENY {
                return Err(Reason::Acl(thing));
            }
            id = -1;
        }
        Err(Reason::Unreadable)
    })();
    unsafe { acl_free(acl) };
    result
}

/// Refuses Linux POSIX ACL xattrs (`system.posix_acl_access` / `system.posix_acl_default`)
/// without following symlinks (`lgetxattr`). Filesystems without ACL support (`EOPNOTSUPP`)
/// fall back to the already-checked POSIX mode bits; any other error fails closed.
#[cfg(target_os = "linux")]
fn no_acl_grants_at(path: &Path, is_dir: bool, thing: Thing) -> Result<(), Reason> {
    let c_path =
        std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(|_| Reason::Unreadable)?;
    for name in [c"system.posix_acl_access", c"system.posix_acl_default"]
        .into_iter()
        .take(if is_dir { 2 } else { 1 })
    {
        unsafe { *libc::__errno_location() = 0 };
        let size =
            unsafe { libc::lgetxattr(c_path.as_ptr(), name.as_ptr(), std::ptr::null_mut(), 0) };
        if size >= 0 {
            return Err(Reason::Acl(thing));
        }
        match io::Error::last_os_error().raw_os_error() {
            Some(libc::ENODATA | libc::EOPNOTSUPP) => {}
            _ => return Err(Reason::Unreadable),
        }
    }
    Ok(())
}

/// Real folders and files for the tests of the walk, and of the socket rule that walks the
/// same way.
#[cfg(test)]
pub(in crate::tailscale) mod fixture {
    #[cfg(target_os = "macos")]
    use std::process::Command;
    use std::{
        fs,
        os::unix::fs::{chown, symlink, PermissionsExt},
        path::{Path, PathBuf},
    };

    /// The group every account of a Mac is in, which is not `admin`.
    #[cfg(target_os = "macos")]
    pub(in crate::tailscale) const STAFF_GID: u32 = 20;

    /// A group this account is in that the walk does not trust: `staff` on a Mac, and the
    /// account's primary group on Linux, where no group is trusted. Only an account that is
    /// in a group may give a file to it, so a test uses one of its own.
    pub(in crate::tailscale) fn ordinary_gid() -> u32 {
        #[cfg(target_os = "macos")]
        {
            STAFF_GID
        }
        #[cfg(target_os = "linux")]
        {
            unsafe { libc::getegid() }
        }
    }

    /// A folder of one test's own, removed when the test ends.
    pub(in crate::tailscale) struct Fixture(pub(in crate::tailscale) PathBuf);

    impl Fixture {
        pub(in crate::tailscale) fn new() -> Self {
            let mut random = [0; 8];
            getrandom::getrandom(&mut random).unwrap();
            // The folder the account keeps for itself alone, asked for by name: `TMPDIR` may
            // point below `/tmp`, which everyone can write to, and every walk would end there.
            #[cfg(target_os = "macos")]
            let own = {
                let own = Command::new("/usr/bin/getconf")
                    .arg("DARWIN_USER_TEMP_DIR")
                    .output()
                    .unwrap();
                let own = String::from_utf8(own.stdout).unwrap();
                fs::canonicalize(own.trim_end()).unwrap()
            };
            #[cfg(target_os = "linux")]
            let own = linux_root();
            // Without the links it is reached through, so that a refusal names the paths a
            // test wrote.
            let root = own.join(format!("rdx-lookup-{:x}", u64::from_ne_bytes(random)));
            fs::create_dir(&root).unwrap();
            chmod(&root, 0o755);
            Self(root)
        }

        pub(in crate::tailscale) fn folder(&self, name: &str, mode: u32) -> PathBuf {
            let path = self.0.join(name);
            fs::create_dir(&path).unwrap();
            chmod(&path, mode);
            path
        }

        pub(in crate::tailscale) fn program(&self, name: &str, mode: u32) -> PathBuf {
            let path = self.0.join(name);
            fs::write(&path, "#!/bin/sh\n").unwrap();
            chmod(&path, mode);
            path
        }

        pub(in crate::tailscale) fn link(&self, name: &str, target: impl AsRef<Path>) -> PathBuf {
            let path = self.0.join(name);
            symlink(target, &path).unwrap();
            path
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// A folder only this account may write to, where a Linux test keeps its fixture: the
    /// account's runtime folder when the system gives it one that is the account's alone,
    /// else the home folder the account database names. `/tmp` is 1777, so every walk would
    /// refuse a fixture under it at `/tmp`. A base that is not private would make every walk
    /// refuse for the environment's reason rather than the test's, so that fails the test by
    /// name instead.
    #[cfg(target_os = "linux")]
    fn linux_root() -> PathBuf {
        use std::os::unix::fs::MetadataExt;
        let uid = super::this_account();
        let private = |path: &Path| {
            fs::metadata(path).is_ok_and(|found| {
                found.is_dir() && found.uid() == uid && found.mode() & 0o022 == 0
            })
        };
        let runtime = PathBuf::from(format!("/run/user/{uid}"));
        let root = if private(&runtime) {
            runtime
        } else {
            super::account_home().expect("the account database names no home folder")
        };
        let root = fs::canonicalize(&root).unwrap_or(root);
        assert!(
            private(&root),
            "the Linux lookup tests need a private base folder: {} is not a directory owned \
             by this account with no group or everyone write",
            root.display()
        );
        root
    }

    pub(in crate::tailscale) fn chmod(path: &Path, mode: u32) {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    /// Gives `path` to a group. Only an account that is in the group may, so a test uses the
    /// account's own primary group; the macOS cases with the `admin` group need an
    /// administrator account.
    pub(in crate::tailscale) fn group(path: &Path, gid: u32) {
        chown(path, None, Some(gid)).expect("this account is not in that group");
    }

    pub(in crate::tailscale) fn me() -> u32 {
        super::this_account()
    }
}

#[cfg(test)]
mod tests {
    use super::fixture::{chmod, group, me, ordinary_gid, Fixture};
    use super::*;

    /// What the check makes of a candidate that is there: the program to run, or where the
    /// walk stopped and why.
    fn judged(candidate: &Path, uid: u32) -> Result<PathBuf, Stop> {
        match judge(candidate, uid, false) {
            Ok(program) => Ok(program.expect("nothing is installed at the candidate")),
            Err(refusal) => {
                assert_eq!(refusal.candidate, candidate);
                Err((refusal.at, refusal.reason))
            }
        }
    }

    /// How a line names a group's write bit: macOS lets `admin` through and names it; Linux
    /// trusts no group and so names none.
    #[cfg(target_os = "macos")]
    const GROUP_FAULT: &str = "a group other than admin";
    #[cfg(target_os = "linux")]
    const GROUP_FAULT: &str = "a group";

    /// The end of a refusal line: a Mac may say to install the app, which Linux does not have.
    #[cfg(target_os = "macos")]
    const CORRECTION: &str =
        "Tailscale stays unavailable until that is corrected or Tailscale.app is installed.";
    #[cfg(target_os = "linux")]
    const CORRECTION: &str = "Tailscale stays unavailable until that is corrected.";

    /// The line a refusal of `candidate` says when the walk stopped over `fault`.
    fn refusal_line(candidate: &Path, fault: &str) -> String {
        format!(
            "RDX does not use {}: a folder in its path can be changed by {fault}. {CORRECTION}",
            candidate.display()
        )
    }

    #[test]
    fn a_program_only_this_account_can_change_is_asked() {
        let fixture = Fixture::new();
        fixture.folder("bin", 0o755);
        let program = fixture.program("bin/tailscale", 0o755);
        assert_eq!(judged(&program, me()), Ok(program));
    }

    /// Homebrew on Apple silicon, read from a real install: everything belongs to the
    /// installing account, and `bin` and `Cellar` are open to the `admin` group.
    #[cfg(target_os = "macos")]
    #[test]
    fn homebrew_as_it_installs_itself_is_asked() {
        let fixture = Fixture::new();
        for name in ["bin", "Cellar"] {
            group(&fixture.folder(name, 0o775), ADMIN_GID);
        }
        fixture.folder("Cellar/tailscale", 0o755);
        fixture.folder("Cellar/tailscale/1.0.0", 0o755);
        fixture.folder("Cellar/tailscale/1.0.0/bin", 0o755);
        let program = fixture.program("Cellar/tailscale/1.0.0/bin/tailscale", 0o555);
        let link = fixture.link("bin/tailscale", "../Cellar/tailscale/1.0.0/bin/tailscale");
        // The file the link leads to is what is run, so a link changed later is not followed.
        assert_eq!(judged(&link, me()), Ok(program));
    }

    /// Each row once as the folder the program is in, and once as the program itself. macOS
    /// lets the `admin` group write and refuses `staff`; Linux trusts no group, so any
    /// group's write bit is refused.
    #[test]
    fn besides_the_owner_only_a_trusted_group_may_write() {
        /// The fault a row is refused for, which names what has it.
        type Fault = fn(Thing) -> Reason;
        let fixture = Fixture::new();
        #[cfg(target_os = "macos")]
        let rows: Vec<(u32, u32, Option<Fault>)> = vec![
            (ADMIN_GID, 0o775, None),
            (ordinary_gid(), 0o775, Some(Reason::Group)),
            (ADMIN_GID, 0o777, Some(Reason::Everyone)),
            (ordinary_gid(), 0o757, Some(Reason::Everyone)),
        ];
        #[cfg(target_os = "linux")]
        let rows: Vec<(u32, u32, Option<Fault>)> = vec![
            (ordinary_gid(), 0o775, Some(Reason::Group)),
            (ordinary_gid(), 0o777, Some(Reason::Everyone)),
        ];
        for (row, (gid, mode, fault)) in rows.into_iter().enumerate() {
            let folder = fixture.folder(&format!("folder-{row}"), mode);
            group(&folder, gid);
            let inside = fixture.program(&format!("folder-{row}/tailscale"), 0o755);
            let expected = fault.map_or(Ok(inside.clone()), |fault| {
                Err((folder, fault(Thing::Folder)))
            });
            assert_eq!(judged(&inside, me()), expected, "folder {gid} {mode:o}");
            let program = fixture.program(&format!("program-{row}"), mode);
            group(&program, gid);
            let expected = fault.map_or(Ok(program.clone()), |fault| {
                Err((program.clone(), fault(Thing::Program)))
            });
            assert_eq!(judged(&program, me()), expected, "program {gid} {mode:o}");
        }
    }

    #[test]
    fn what_a_link_leads_to_is_judged_and_what_cannot_answer_is_refused() {
        let fixture = Fixture::new();
        fixture.folder("safe", 0o755);
        fixture.folder("open", 0o757);
        fixture.program("open/tailscale", 0o755);
        fixture.program("safe/loose", 0o757);
        fixture.program("safe/plain", 0o644);
        fixture.link("safe/dangling", "missing");
        // A link's own folder is safe here, and what it leads to is not.
        fixture.link("safe/to-open", fixture.0.join("open/tailscale"));
        fixture.link("safe/to-loose", "loose");
        fixture.folder("safe/folder", 0o755);
        for (candidate, at, reason) in [
            ("safe/to-open", "open", Reason::Everyone(Thing::Folder)),
            (
                "safe/to-loose",
                "safe/loose",
                Reason::Everyone(Thing::Program),
            ),
            ("safe/dangling", "safe/missing", Reason::Dangling),
            ("safe/folder", "safe/folder", Reason::NotAProgram),
            // Nobody may run it, so it could not answer.
            ("safe/plain", "safe/plain", Reason::NotAProgram),
        ] {
            assert_eq!(
                judged(&fixture.0.join(candidate), me()),
                Err((fixture.0.join(at), reason)),
                "{candidate}"
            );
        }
    }

    #[test]
    fn links_that_lead_to_each_other_are_refused() {
        let fixture = Fixture::new();
        fixture.folder("safe", 0o755);
        let first = fixture.link("safe/first", "second");
        fixture.link("safe/second", "first");
        // Which of the two links the walk gives up at is not the point.
        let (_, reason) = judged(&first, me()).unwrap_err();
        assert_eq!(reason, Reason::TooManyLinks);
    }

    /// A second account cannot be made without root. This account's folders are judged for an
    /// account that does not own them instead, which is how another account's install looks
    /// to this one. Run as root it would show nothing: root's folders are trusted by all.
    #[test]
    fn what_another_account_owns_is_refused_whatever_its_group() {
        if me() == 0 {
            // Root's folders are trusted by every account, so judging this account's folder
            // as another's shows nothing; a second account cannot be made without root.
            eprintln!(
                "skipped what_another_account_owns_is_refused_whatever_its_group: it shows \
                 nothing as root"
            );
            return;
        }
        let fixture = Fixture::new();
        let bin = fixture.folder("bin", 0o775);
        // A group the rule lets through on a Mac, and any group at all on Linux, which lets
        // none through.
        group(&bin, trusted_group());
        let program = fixture.program("bin/tailscale", 0o755);
        let other = me() + 1;
        let (at, reason) = judged(&program, other).unwrap_err();
        assert_eq!(reason, Reason::Owner(Thing::Folder));
        assert!(program.starts_with(&at));
        // That walk ends at the first folder of this account, above the one a trusted group
        // may write to. The rule is put to that folder itself as well, so that the group can
        // never stand in for the owner.
        let found = fs::symlink_metadata(&bin).unwrap();
        assert_eq!(
            Walk::new(other, &PROGRAM_GROUPS).only_ours(bin.clone(), &found, Thing::Folder),
            Err((bin, Reason::Owner(Thing::Folder)))
        );
    }

    /// A group whose write bit the rule would let through, where the platform has one.
    fn trusted_group() -> u32 {
        #[cfg(target_os = "macos")]
        {
            ADMIN_GID
        }
        #[cfg(target_os = "linux")]
        {
            ordinary_gid()
        }
    }

    /// No Tailscale.app in `/Applications`.
    fn no_app() -> [PathBuf; 0] {
        []
    }

    /// Tailscale.app in `/Applications` is taken without the rule, and first. Every other
    /// place is judged, and each one that passes follows it in the order of the places, a
    /// file that two places lead to once: which of them is asked is for whoever asks to say.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_app_comes_first_and_every_place_that_passes_follows_in_order_each_program_once() {
        let fixture = Fixture::new();
        fixture.folder("Tailscale.app", 0o777);
        let app = fixture.program("Tailscale.app/Tailscale", 0o755);
        let absent = fixture.0.join("Tailscale.app/missing");
        fixture.folder("open", 0o757);
        let refused = fixture.program("open/tailscale", 0o755);
        fixture.folder("safe", 0o755);
        let first = fixture.program("safe/tailscale", 0o755);
        let same = fixture.0.join("safe/same");
        fs::hard_link(&first, &same).unwrap();
        let second = fixture.program("safe/other", 0o755);
        let places = || [&refused, &first, &same, &second].map(PathBuf::clone);
        let apps = [absent.clone(), app.clone()];
        let every = vec![app, first.clone(), second.clone()];
        assert_eq!(usable(&apps, places(), None, me()), Ok(every));
        // A refused place is passed over for those that may be asked.
        let passed = vec![first.clone(), second.clone()];
        assert_eq!(usable(&[absent], places(), None, me()), Ok(passed));
    }

    #[test]
    fn the_first_refusal_is_kept_and_a_missing_tailscale_is_none() {
        let fixture = Fixture::new();
        let open = fixture.folder("open", 0o757);
        let first = fixture.program("open/tailscale", 0o755);
        let second = fixture.link("open/other", "missing");
        let refusal = usable(&no_app(), [first.clone(), second], None, me())
            .unwrap_err()
            .expect("no refusal was kept");
        assert_eq!(
            (refusal.candidate, refusal.at, refusal.reason),
            (first.clone(), open, Reason::Everyone(Thing::Folder))
        );
        // Nothing is installed there: the folder alone is no reason to say anything.
        fs::remove_file(&first).unwrap();
        assert_eq!(usable(&no_app(), [first], None, me()), Err(None));
    }

    /// The rule hands every caller the same answer, a host and a command alike. A program
    /// that is installed and refused is not handed on as a missing one: a person told that
    /// none was found would go looking for an install. It comes with the line the host says
    /// of it.
    #[test]
    fn every_caller_is_told_a_refused_program_from_a_missing_one_with_the_hosts_line() {
        use crate::tailscale::NoTailscale;
        let fixture = Fixture::new();
        let open = fixture.folder("open", 0o757);
        let candidate = fixture.program("open/tailscale", 0o755);
        let told = || {
            let places = [candidate.clone()];
            NoTailscale::from(usable(&no_app(), places, None, me()).unwrap_err())
        };
        let line = refusal_line(&candidate, &format!("everyone ({})", open.display()));
        assert_eq!(told().refusal(), Some(line));
        fs::remove_file(&candidate).unwrap();
        assert_eq!(told(), NoTailscale::NotFound);
        assert_eq!(NoTailscale::NotFound.refusal(), None);
    }

    #[test]
    fn the_line_names_a_place_only_inside_the_lookup_folders() {
        let fixture = Fixture::new();
        fixture.folder("brew", 0o755);
        let bin = fixture.folder("brew/bin", 0o755);
        let cellar = fixture.folder("brew/Cellar", 0o775);
        group(&cellar, ordinary_gid());
        fixture.program("brew/Cellar/tailscale", 0o755);
        let inside = fixture.link("brew/bin/tailscale", "../Cellar/tailscale");
        let home = fixture.folder("home", 0o757);
        fixture.program("home/tailscale", 0o755);
        let outside = fixture.link("brew/bin/other", home.join("tailscale"));
        let said = |candidate: &Path| judge(candidate, me(), false).unwrap_err().to_string();
        let group_at = |place: &Path| format!("{GROUP_FAULT} ({})", place.display());
        assert_eq!(said(&inside), refusal_line(&inside, &group_at(&cellar)));
        // Where a link leads outside them is this computer's own layout.
        assert_eq!(said(&outside), refusal_line(&outside, "everyone"));
        chmod(&bin, 0o775);
        group(&bin, ordinary_gid());
        assert_eq!(said(&inside), refusal_line(&inside, &group_at(&bin)));
    }

    /// The line goes to a public log, so the account's home folder is said as `~`, and a
    /// place for a program in it is named only inside the home folder: above it can be this
    /// computer's own layout. The Nix store holds folders named for software, so a place
    /// there is named wherever the path came from, and Nix's folder for each account's
    /// profiles is not.
    #[test]
    fn the_line_says_the_home_folder_as_a_tilde_and_names_a_place_in_the_nix_store() {
        let home = PathBuf::from("/home/account");
        let said = |candidate: &str, at: &str, reason| {
            let refusal = TailscaleRefusal {
                candidate: candidate.into(),
                at: at.into(),
                reason,
                home: Some(home.clone()),
            };
            refusal.to_string()
        };
        let line = |shown: &str, fault: &str| {
            format!("RDX does not use {shown}: a folder in its path can be changed by {fault}. {CORRECTION}")
        };
        let go = "/home/account/go/bin/tailscale";
        let everyone = Reason::Everyone(Thing::Folder);
        let group = Reason::Group(Thing::Folder);
        let shown = "~/go/bin/tailscale";
        assert_eq!(
            said(go, "/home/account/go", everyone),
            line(shown, "everyone (~/go)")
        );
        assert_eq!(
            said(go, "/home/account", everyone),
            line(shown, "everyone (~)")
        );
        assert_eq!(said(go, "/home", everyone), line(shown, "everyone"));
        let profile = "/home/account/.nix-profile/bin/tailscale";
        let shown = "~/.nix-profile/bin/tailscale";
        let store = line(shown, &format!("{GROUP_FAULT} (/nix/store)"));
        assert_eq!(said(profile, "/nix/store", group), store);
        let per_user = "/nix/var/nix/profiles/per-user/account";
        assert_eq!(said(profile, per_user, everyone), line(shown, "everyone"));
        let default = "/nix/var/nix/profiles/default/bin/tailscale";
        let store = line(default, &format!("{GROUP_FAULT} (/nix/store/1-env)"));
        assert_eq!(said(default, "/nix/store/1-env", group), store);
    }

    /// Nix reaches what it installed through a chain of links: from a profile to its
    /// generation, to an environment in the store, to the package there. A store only its
    /// own account may change, as a single-user install keeps it, is followed through all of
    /// them. A multi-user install gives the store to its build group with the sticky bit
    /// (mode 1775): the rule lets no group through on Linux, and only `admin` on a Mac, also
    /// where the sticky bit keeps the group from replacing what it did not make, so such a
    /// store is refused.
    #[test]
    fn a_nix_profile_is_followed_into_the_store_and_a_store_a_build_group_may_write_to_is_refused()
    {
        let fixture = Fixture::new();
        let store = fixture.folder("store", 0o755);
        for folder in ["1-tailscale", "1-tailscale/bin", "2-env", "2-env/bin"] {
            fixture.folder(&format!("store/{folder}"), 0o755);
        }
        let program = fixture.program("store/1-tailscale/bin/tailscale", 0o555);
        let package = fixture.0.join("store/1-tailscale/bin/tailscale");
        fixture.link("store/2-env/bin/tailscale", package);
        fixture.folder("profiles", 0o755);
        fixture.link("profiles/profile-3-link", fixture.0.join("store/2-env"));
        fixture.link("profiles/profile", "profile-3-link");
        let candidate = fixture.0.join("profiles/profile/bin/tailscale");
        assert_eq!(judged(&candidate, me()), Ok(program));
        chmod(&store, 0o1775);
        group(&store, ordinary_gid());
        let refused = Err((store, Reason::Group(Thing::Folder)));
        assert_eq!(judged(&candidate, me()), refused);
    }

    /// The places in the home folder are looked for in the home folder the lookup is given,
    /// in the table's order: the account's own Tailscale.app, its Nix profile, then a build
    /// from source. One that fails the rule is passed over. The lookup also looks at this
    /// computer's own places, which are left out of what is compared.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_places_in_the_home_folder_are_looked_for_there_in_order() {
        let fixture = Fixture::new();
        let home = fixture.0.clone();
        let bundle = "Applications/Tailscale.app/Contents/MacOS";
        let mut folders = vec!["Applications", ".nix-profile", ".nix-profile/bin"];
        folders.extend(["go", "go/bin"]);
        folders.extend([
            "Applications/Tailscale.app",
            "Applications/Tailscale.app/Contents",
        ]);
        folders.push(bundle);
        for folder in folders {
            fixture.folder(folder, 0o755);
        }
        let app = fixture.program(&format!("{bundle}/tailscale"), 0o755);
        let nix = fixture.program(".nix-profile/bin/tailscale", 0o755);
        let go = fixture.program("go/bin/tailscale", 0o755);
        let in_home = || {
            let found = find_in(Some(&home), me()).expect("nothing may be asked");
            let found = found
                .into_iter()
                .filter(|program| program.starts_with(&home));
            found.collect::<Vec<_>>()
        };
        assert_eq!(in_home(), vec![app.clone(), nix, go.clone()]);
        chmod(&home.join(".nix-profile/bin"), 0o757);
        assert_eq!(in_home(), vec![app, go]);
    }

    /// Linux's places in the home folder are looked for in their order: the account's own
    /// Nix profile, then a build from source. One that fails the rule is passed over and the
    /// next is still found. The lookup also looks at the computer's own places, which are
    /// left out of what is compared.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_places_in_the_home_folder_are_looked_for_there_in_order() {
        let fixture = Fixture::new();
        let home = fixture.0.clone();
        for folder in [".nix-profile", ".nix-profile/bin", "go", "go/bin"] {
            fixture.folder(folder, 0o755);
        }
        let nix = fixture.program(".nix-profile/bin/tailscale", 0o755);
        let go = fixture.program("go/bin/tailscale", 0o755);
        let in_home = || {
            let found = find_in(Some(&home), me()).expect("nothing may be asked");
            found
                .into_iter()
                .filter(|program| program.starts_with(&home))
                .collect::<Vec<_>>()
        };
        assert_eq!(in_home(), vec![nix, go.clone()]);
        chmod(&home.join(".nix-profile/bin"), 0o757);
        assert_eq!(in_home(), vec![go]);
    }

    /// The Linux table itself: the six places in the order written down, with only Snap's run
    /// by its own path and every other place run by the file it leads to. This catches a table
    /// entry changed to the wrong place, or the Snap entry changed to run the target.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_linux_places_are_looked_at_in_the_written_order_and_only_snap_runs_its_own_path() {
        let home = Path::new("/home/account");
        let found: Vec<(PathBuf, bool)> = places(Some(home))
            .map(|placed| (placed.path, placed.as_placed))
            .collect();
        let expected: Vec<(PathBuf, bool)> = [
            PathBuf::from("/usr/bin/tailscale"),
            PathBuf::from("/usr/local/bin/tailscale"),
            PathBuf::from("/snap/bin/tailscale"),
            PathBuf::from("/nix/var/nix/profiles/default/bin/tailscale"),
            home.join(".nix-profile/bin/tailscale"),
            home.join("go/bin/tailscale"),
        ]
        .into_iter()
        .map(|path| {
            let as_placed = path == Path::new("/snap/bin/tailscale");
            (path, as_placed)
        })
        .collect();
        assert_eq!(found, expected);
    }

    /// Snap's place, `/snap/bin/tailscale`, is normally a root-owned link to `/usr/bin/snap`,
    /// snapd's own program. Running that program would run snapd's CLI and not the tailscale
    /// snap, so the place hands back its own path, which argv[0] dispatches to the app, while
    /// a place that is not Snap's hands back the file its path leads to. Every folder and the
    /// target are still judged: a world-writable target or a writable folder on the way is
    /// refused. This catches a lookup that silently runs the link's target.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_snap_place_is_judged_like_any_other_and_run_by_its_own_path() {
        let fixture = Fixture::new();
        let bin = fixture.folder("bin", 0o755);
        let snap = fixture.program("snap", 0o755);
        let link = fixture.link("bin/tailscale", &snap);
        let as_snap = || {
            let link = link.clone();
            [Placed {
                path: link,
                as_placed: true,
            }]
        };
        let as_judged = || {
            let link = link.clone();
            [Placed {
                path: link,
                as_placed: false,
            }]
        };
        // Snap's place is the path itself; an ordinary place is the file it leads to.
        assert_eq!(
            usable(&no_app(), as_snap(), None, me()),
            Ok(vec![link.clone()])
        );
        assert_eq!(
            usable(&no_app(), as_judged(), None, me()),
            Ok(vec![snap.clone()])
        );
        // The target is judged, and a world-writable one is refused, so Snap is never run
        // without the file it would dispatch to having passed the rule.
        chmod(&snap, 0o757);
        let refused = |found: Result<Vec<PathBuf>, Option<TailscaleRefusal>>| {
            let refusal = found.unwrap_err().expect("no refusal was kept");
            (refusal.at, refusal.reason)
        };
        let expected = (snap.clone(), Reason::Everyone(Thing::Program));
        assert_eq!(refused(usable(&no_app(), as_snap(), None, me())), expected);
        chmod(&snap, 0o755);
        // A folder on the way is judged too.
        chmod(&bin, 0o757);
        let expected = (bin, Reason::Everyone(Thing::Folder));
        assert_eq!(refused(usable(&no_app(), as_snap(), None, me())), expected);
    }

    /// An extended ACL allow entry on a 0755 `tailscale` binary or its parent directory is
    /// refused, while a deny-only ACL (such as macOS's `deny delete`) still passes.
    #[cfg(target_os = "macos")]
    #[test]
    fn extended_acl_allow_grants_are_refused_on_program_and_folder() {
        let fixture = Fixture::new();
        let bin = fixture.folder("bin", 0o755);
        let program = fixture.program("bin/tailscale", 0o755);
        assert_eq!(Walk::run(&program, me()), Ok(program.clone()));
        // Deny-only ACL passes.
        let status = std::process::Command::new("/bin/chmod")
            .args(["+a", "everyone deny delete"])
            .arg(&program)
            .status()
            .unwrap();
        assert!(status.success());
        assert_eq!(Walk::run(&program, me()), Ok(program.clone()));
        // Allow ACL on program is refused.
        let status = std::process::Command::new("/bin/chmod")
            .args(["+a", "everyone allow write"])
            .arg(&program)
            .status()
            .unwrap();
        assert!(status.success());
        assert_eq!(
            Walk::run(&program, me()),
            Err((program.clone(), Reason::Acl(Thing::Program)))
        );
        let _ = std::process::Command::new("/bin/chmod")
            .arg("-N")
            .arg(&program)
            .status();
        assert_eq!(Walk::run(&program, me()), Ok(program.clone()));
        // Allow ACL on parent folder is refused.
        let status = std::process::Command::new("/bin/chmod")
            .args(["+a", "everyone allow add_file"])
            .arg(&bin)
            .status()
            .unwrap();
        assert!(status.success());
        assert_eq!(
            Walk::run(&program, me()),
            Err((bin.clone(), Reason::Acl(Thing::Folder)))
        );
        let _ = std::process::Command::new("/bin/chmod")
            .arg("-N")
            .arg(&bin)
            .status();
    }
}
