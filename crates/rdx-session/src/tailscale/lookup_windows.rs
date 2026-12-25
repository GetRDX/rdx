//! Which `tailscale.exe` programs a Windows computer may ask about a peer.
//!
//! What that program answers decides who is let in, so one that another account can replace
//! is not asked. Tailscale's own installer puts it in `Tailscale` in the Program Files folder,
//! as Windows names that folder (never a drive taken for granted), which only administrators
//! and the system can change. Scoop installs it in the account's profile folder, which
//! belongs to whoever installed it. Each path is followed from the drive's root one name at
//! a time, through every junction and link, and refused at the first folder, link or file
//! that somebody else could change. Somebody else is any account but this one, LocalSystem,
//! the Administrators group and TrustedInstaller, which are the accounts Windows itself
//! trusts with Program Files.
//!
//! An elevated RDX never looks at Scoop's place. It runs what it asks with the
//! administrator's rights, and every process of the account, also one without them, may
//! change what is in the account's own folders.
//!
//! Windows lets every account that signs in make folders at the root of a drive, so the
//! rule is about replacing, not adding. Of a folder on the way, nobody else may delete,
//! rename or replace what is in it, nor change who may. Of the folder that holds the program
//! nobody else may add anything either, since a program loads libraries from its own folder
//! first. Of a link and of the program, nobody else may write to it or replace it.

use std::{
    ffi::{c_void, OsStr},
    fmt,
    fs::{self, File, OpenOptions},
    io,
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    },
    path::{Component, Path, PathBuf, Prefix},
    ptr::null_mut,
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, LocalFree, GENERIC_ALL, GENERIC_WRITE, HANDLE},
    Security::{
        Authorization::{ConvertStringSidToSidW, GetSecurityInfo, SE_FILE_OBJECT},
        CreateWellKnownSid, EqualSid, GetAce, GetLengthSid, GetSidSubAuthority,
        GetSidSubAuthorityCount, GetTokenInformation, IsValidSid, TokenIntegrityLevel, TokenUser,
        WinBuiltinAdministratorsSid, WinLocalSystemSid, ACCESS_ALLOWED_ACE, ACE_HEADER, ACL,
        DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION, PSID, TOKEN_INFORMATION_CLASS,
        TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TOKEN_USER,
    },
    Storage::FileSystem::{
        DELETE, FILE_ADD_FILE, FILE_ADD_SUBDIRECTORY, FILE_APPEND_DATA, FILE_DELETE_CHILD,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_WRITE_ATTRIBUTES,
        FILE_WRITE_DATA, FILE_WRITE_EA, READ_CONTROL, WRITE_DAC, WRITE_OWNER,
    },
    System::{
        Com::CoTaskMemFree,
        SystemServices::SECURITY_MANDATORY_HIGH_RID,
        Threading::{GetCurrentProcess, OpenProcessToken},
    },
    UI::Shell::{FOLDERID_ProgramFiles, GetUserProfileDirectoryW, SHGetKnownFolderPath},
};

/// Where Tailscale's own installer puts the program, in the Program Files folder.
const INSTALLER: &str = r"Tailscale\tailscale.exe";
/// Where Scoop puts it, in the account's profile folder: `current` is a junction to the
/// installed version's folder.
const SCOOP: &str = r"scoop\apps\tailscale\current\tailscale.exe";
/// TrustedInstaller, which owns what Windows installs (`NT SERVICE\TrustedInstaller`).
const TRUSTED_INSTALLER: &str = "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464";

/// More links than an install chains together.
const MAX_LINKS: usize = 16;
/// More entries than the access list of a file on the way holds.
const MAX_ACES: u32 = 1024;
/// The entry kinds of an access list that this rule reads (`ACCESS_ALLOWED_ACE_TYPE` and
/// `ACCESS_DENIED_ACE_TYPE` in `winnt.h`). A denial only takes rights away.
const ALLOWED: u8 = 0;
const DENIED: u8 = 1;
/// An entry that only folders and files made later inherit (`INHERIT_ONLY_ACE`): it gives
/// nothing on the folder that holds it.
const INHERIT_ONLY: u8 = 0x08;

/// The rights with which somebody else could make a folder on the way lead elsewhere:
/// delete, rename or replace what is in it, or change who may.
const REPLACE: u32 =
    DELETE | WRITE_DAC | WRITE_OWNER | FILE_DELETE_CHILD | GENERIC_ALL | GENERIC_WRITE;
/// The rights to add something to a folder.
const ADD: u32 = FILE_ADD_FILE | FILE_ADD_SUBDIRECTORY;
/// The rights with which somebody else could change a link or a program: [`REPLACE`] and
/// every right to write to it.
const CHANGE: u32 =
    REPLACE | FILE_WRITE_DATA | FILE_APPEND_DATA | FILE_WRITE_EA | FILE_WRITE_ATTRIBUTES;

/// A `tailscale.exe` that is installed and not asked, and why.
#[derive(Debug, PartialEq, Eq)]
pub struct TailscaleRefusal {
    candidate: PathBuf,
    /// The folder, link or file the walk stopped at.
    at: PathBuf,
    reason: Reason,
    /// The account's profile folder, which the line says as `~`. None for the installer's
    /// program, which is not in it.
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
    /// It belongs to an account the rule does not trust.
    Owner(Thing),
    /// Its access list lets another account change it.
    Others(Thing),
    Dangling,
    TooManyLinks,
    NotAProgram,
    Unreadable,
    /// This process runs elevated, and the program is in the account's own folders.
    Elevated,
}

impl fmt::Display for Reason {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (thing, fault) = match self {
            Self::Owner(thing) => (thing, "belongs to another account"),
            Self::Others(thing) => (thing, "can be changed by another account"),
            Self::Dangling => return out.write_str("it leads to a file that is not there"),
            Self::TooManyLinks => return out.write_str("it leads through too many links"),
            Self::NotAProgram => return out.write_str("it does not lead to a program file"),
            Self::Unreadable => return out.write_str("it could not be checked"),
            Self::Elevated => {
                return out.write_str(
                    "an elevated RDX does not run a program from the account's own folders",
                )
            }
        };
        let thing = match thing {
            Thing::Folder => "a folder in its path",
            Thing::Link => "a link in its path",
            Thing::Program => "the program",
        };
        write!(out, "{thing} {fault}")
    }
}

impl TailscaleRefusal {
    /// Whether the line says where the walk stopped. The line goes wherever a host's output
    /// goes, so it names a place only in the profile folder, above the candidate or inside
    /// the folder it is installed into (`~\scoop\apps\tailscale`), where the names are those
    /// of software. Anywhere else is this computer's own layout, which can hold an account
    /// name.
    fn names_place(&self) -> bool {
        let installed_into = self.candidate.parent().and_then(Path::parent);
        let is_above = self.candidate.starts_with(&self.at);
        let is_inside = installed_into.is_some_and(|folder| self.at.starts_with(folder));
        let is_in_home = self
            .home
            .as_deref()
            .is_some_and(|home| self.at.starts_with(home));
        self.at != self.candidate && is_in_home && (is_above || is_inside)
    }

    /// A path as the line says it: the account's profile folder as `~`, so that the line
    /// names no account.
    fn shown(&self, path: &Path) -> String {
        let inside = self
            .home
            .as_deref()
            .and_then(|home| path.strip_prefix(home).ok());
        match inside {
            Some(inside) if inside.as_os_str().is_empty() => "~".to_owned(),
            Some(inside) => format!(r"~\{}", inside.display()),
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
        let until = if self.reason == Reason::Elevated {
            "to it until Tailscale is installed with its own installer"
        } else if self.home.is_none() {
            "until that is corrected"
        } else {
            "until that is corrected or Tailscale is installed with its own installer"
        };
        write!(out, ". Tailscale stays unavailable {until}.")
    }
}

/// The programs that may be asked, in the order of the places. The error holds the refusal
/// when a `tailscale.exe` is installed and none may be asked, and nothing when none is
/// installed.
pub(super) fn find() -> Result<Vec<PathBuf>, Option<TailscaleRefusal>> {
    // Where Windows cannot name the folder, the installer's place is not looked at.
    let installer = program_files().ok().map(|folder| folder.join(INSTALLER));
    let installer = installer.as_deref();
    let is_elevated = is_elevated();
    match Accounts::this() {
        Ok(accounts) => usable(installer, account_home().as_deref(), &accounts, is_elevated),
        // Without this account only those Windows itself trusts are, and Scoop's place in the
        // account's folder is not looked at.
        Err(_) => match Accounts::of_windows() {
            Ok(accounts) => usable(installer, None, &accounts, is_elevated),
            Err(_) => Err(installer.and_then(unchecked)),
        },
    }
}

/// The installer's program where it passes the rule for `accounts`, and then Scoop's where
/// `home` holds one that does. An elevated process trusts nothing of the account's own,
/// since every process of the account may change what the account owns or may write: it
/// judges the installer's program for the accounts Windows trusts alone, and does not look
/// at Scoop's place.
fn usable(
    installer: Option<&Path>,
    home: Option<&Path>,
    accounts: &Accounts,
    is_elevated: bool,
) -> Result<Vec<PathBuf>, Option<TailscaleRefusal>> {
    let windows_only = accounts.without_this();
    let installer_accounts = if is_elevated { &windows_only } else { accounts };
    let installed = installer.map(|installer| judge(installer, installer_accounts));
    let scooped = home.map(|home| scoop(home, accounts, is_elevated));
    let mut found = Vec::new();
    let mut refused = None;
    for judged in [installed, scooped].into_iter().flatten() {
        match judged {
            Ok(program) => found.extend(program),
            // The first refusal is the one a person has to deal with first.
            Err(refusal) => refused = refused.or(Some(refusal)),
        }
    }
    if found.is_empty() {
        Err(refused)
    } else {
        Ok(found)
    }
}

/// Scoop's program in the profile folder `home` where it passes the rule for `accounts`. An
/// elevated process only says that one is there.
fn scoop(
    home: &Path,
    accounts: &Accounts,
    is_elevated: bool,
) -> Result<Option<PathBuf>, TailscaleRefusal> {
    let candidate = home.join(SCOOP);
    let judged = if is_elevated {
        skipped(&candidate)
    } else {
        judge(&candidate, accounts)
    };
    let home = Some(home.to_owned());
    judged.map_err(|refusal| TailscaleRefusal { home, ..refusal })
}

/// The file `candidate` leads to, which is what gets run: a link changed afterwards is not
/// followed again. `Ok(None)` when nothing is installed at `candidate`.
fn judge(candidate: &Path, accounts: &Accounts) -> Result<Option<PathBuf>, TailscaleRefusal> {
    // Looked at before the walk, so that a profile without Scoop's Tailscale is never the
    // subject of a refusal.
    if is_missing(candidate) {
        return Ok(None);
    }
    Walk::run(candidate, accounts)
        .map(Some)
        .map_err(|(at, reason)| refused(candidate, at, reason))
}

/// Scoop's place as an elevated process sees it: what is installed there is never asked
/// and never walked, only said.
fn skipped(candidate: &Path) -> Result<Option<PathBuf>, TailscaleRefusal> {
    if is_missing(candidate) {
        return Ok(None);
    }
    Err(refused(candidate, candidate.to_owned(), Reason::Elevated))
}

/// The installer's program where nothing can be judged.
fn unchecked(candidate: &Path) -> Option<TailscaleRefusal> {
    let is_installed = !is_missing(candidate);
    is_installed.then(|| refused(candidate, candidate.to_owned(), Reason::Unreadable))
}

fn is_missing(candidate: &Path) -> bool {
    fs::symlink_metadata(candidate).is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
}

fn refused(candidate: &Path, at: PathBuf, reason: Reason) -> TailscaleRefusal {
    TailscaleRefusal {
        candidate: candidate.to_owned(),
        at,
        reason,
        home: None,
    }
}

/// The Program Files folder as Windows names it for this process.
fn program_files() -> io::Result<PathBuf> {
    /// Memory Windows handed out with `CoTaskMemAlloc`, freed when this is dropped.
    struct TaskMemory(*mut u16);
    impl Drop for TaskMemory {
        fn drop(&mut self) {
            unsafe { CoTaskMemFree(self.0.cast()) };
        }
    }
    let mut raw = null_mut();
    let result = unsafe { SHGetKnownFolderPath(&FOLDERID_ProgramFiles, 0, null_mut(), &mut raw) };
    // Freed also where the call failed, as the call asks.
    let path = TaskMemory(raw);
    if result < 0 || path.0.is_null() {
        return Err(io::Error::other("the Program Files folder is unknown"));
    }
    let length = unsafe { (0..).take_while(|index| *path.0.add(*index) != 0).count() };
    let wide = unsafe { std::slice::from_raw_parts(path.0, length) };
    let folder = PathBuf::from(std::ffi::OsString::from_wide(wide));
    if folder.is_absolute() {
        Ok(folder)
    } else {
        Err(io::Error::other("the Program Files folder is not absolute"))
    }
}

/// Whether this process runs elevated: its token is labelled high integrity or above, as
/// `rdx_control::windows::current_process_elevated` reads it, which this crate cannot reach.
/// A label that cannot be read counts as elevated, which only leaves Scoop's place out.
fn is_elevated() -> bool {
    integrity().map_or(true, |level| level >= SECURITY_MANDATORY_HIGH_RID as u32)
}

fn integrity() -> io::Result<u32> {
    let label = token_information(TokenIntegrityLevel, size_of::<TOKEN_MANDATORY_LABEL>())?;
    let sid = unsafe {
        (*(label.as_ptr() as *const TOKEN_MANDATORY_LABEL))
            .Label
            .Sid
    };
    if sid.is_null() || unsafe { IsValidSid(sid) } == 0 {
        return Err(io::Error::other("the token's label could not be read"));
    }
    let count = unsafe { *GetSidSubAuthorityCount(sid) };
    if count == 0 {
        return Err(io::Error::other("the token's label could not be read"));
    }
    Ok(unsafe { *GetSidSubAuthority(sid, u32::from(count) - 1) })
}

/// The account's profile folder as Windows keeps it for the account's token, never as
/// `USERPROFILE` or anything else in the environment says. None where it gives none, and
/// Scoop's place is then not looked at.
fn account_home() -> Option<PathBuf> {
    let token = Token::of_this_process().ok()?;
    let mut size = 0u32;
    unsafe { GetUserProfileDirectoryW(token.0, null_mut(), &mut size) };
    if size == 0 || size > 32 * 1024 {
        return None;
    }
    let mut wide = vec![0u16; size as usize];
    if unsafe { GetUserProfileDirectoryW(token.0, wide.as_mut_ptr(), &mut size) } == 0 {
        return None;
    }
    let end = wide.iter().position(|unit| *unit == 0)?;
    let home = PathBuf::from(std::ffi::OsString::from_wide(&wide[..end]));
    home.is_absolute().then_some(home)
}

struct Token(HANDLE);

impl Token {
    fn of_this_process() -> io::Result<Self> {
        let mut raw = null_mut();
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(raw))
    }
}

impl Drop for Token {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

/// The accounts whose folders, links and files the rule trusts: this one, and those Windows
/// itself trusts with Program Files.
pub(in crate::tailscale) struct Accounts {
    /// This account, where it is trusted.
    this: Option<Vec<u8>>,
    /// The accounts Windows itself trusts with Program Files.
    windows: Vec<Vec<u8>>,
}

impl Accounts {
    fn this() -> io::Result<Self> {
        Self::with(this_account()?)
    }

    /// The trusted accounts with `user` for this one.
    fn with(user: Vec<u8>) -> io::Result<Self> {
        let accounts = Self::of_windows()?;
        Ok(Self {
            this: Some(user),
            ..accounts
        })
    }

    /// Only the accounts Windows itself trusts with Program Files.
    fn of_windows() -> io::Result<Self> {
        let system = well_known(WinLocalSystemSid)?;
        let administrators = well_known(WinBuiltinAdministratorsSid)?;
        let installer = sid_of(TRUSTED_INSTALLER)?;
        Ok(Self {
            this: None,
            windows: vec![system, administrators, installer],
        })
    }

    /// The same accounts without this one.
    fn without_this(&self) -> Self {
        Self {
            this: None,
            windows: self.windows.clone(),
        }
    }

    fn trusts(&self, sid: PSID) -> bool {
        let is = |trusted: &Vec<u8>| unsafe { EqualSid(sid, trusted.as_ptr() as PSID) } != 0;
        !sid.is_null() && self.this.iter().chain(&self.windows).any(is)
    }

    /// The rights that accounts other than the trusted ones hold on the open `file`, after
    /// its owner was found to be trusted.
    fn rights_of_others(&self, file: &File) -> Result<u32, Fault> {
        let mut owner: PSID = null_mut();
        let mut acl: *mut ACL = null_mut();
        let mut descriptor = null_mut();
        let status = unsafe {
            GetSecurityInfo(
                file.as_raw_handle() as HANDLE,
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                &mut owner,
                null_mut(),
                &mut acl,
                null_mut(),
                &mut descriptor,
            )
        };
        if status != 0 {
            return Err(Fault::Unreadable);
        }
        let _descriptor = Local(descriptor);
        if owner.is_null() {
            return Err(Fault::Unreadable);
        }
        if !self.trusts(owner) {
            return Err(Fault::Owner);
        }
        // No access list gives everyone every right.
        if acl.is_null() {
            return Ok(u32::MAX);
        }
        self.granted_to_others(acl)
    }

    /// What the entries of `acl` that apply to its folder or file allow accounts that are not
    /// trusted. An entry of a kind this rule does not read could allow anything, so it
    /// leaves the file unchecked.
    fn granted_to_others(&self, acl: *mut ACL) -> Result<u32, Fault> {
        let count = u32::from(unsafe { (*acl).AceCount });
        if count > MAX_ACES {
            return Err(Fault::Unreadable);
        }
        let mut granted = 0;
        for index in 0..count {
            let mut ace: *mut c_void = null_mut();
            if unsafe { GetAce(acl, index, &mut ace) } == 0 || ace.is_null() {
                return Err(Fault::Unreadable);
            }
            let header = unsafe { &*(ace as *const ACE_HEADER) };
            if header.AceFlags & INHERIT_ONLY != 0 || header.AceType == DENIED {
                continue;
            }
            if header.AceType != ALLOWED {
                return Err(Fault::Unreadable);
            }
            let (mask, sid) = allowed(ace, header)?;
            if !self.trusts(sid) {
                granted |= mask;
            }
        }
        Ok(granted)
    }
}

/// The rights and the account of an entry that allows, once its account was found to be one
/// that fits inside it.
fn allowed(ace: *mut c_void, header: &ACE_HEADER) -> Result<(u32, PSID), Fault> {
    /// The fixed part of a SID, which has to fit before its length is read from it.
    const SID_HEAD: usize = 8;
    let sid_at = std::mem::offset_of!(ACCESS_ALLOWED_ACE, SidStart);
    let room = usize::from(header.AceSize).saturating_sub(sid_at);
    if room < SID_HEAD {
        return Err(Fault::Unreadable);
    }
    let mask = unsafe { (*(ace as *const ACCESS_ALLOWED_ACE)).Mask };
    let sid = unsafe { (ace as *mut u8).add(sid_at) } as PSID;
    let is_sound = unsafe { IsValidSid(sid) } != 0 && unsafe { GetLengthSid(sid) } as usize <= room;
    if !is_sound {
        return Err(Fault::Unreadable);
    }
    Ok((mask, sid))
}

/// What is wrong with a folder, link or file, before it is known which it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fault {
    Owner,
    Unreadable,
}

impl Fault {
    fn of(self, thing: Thing) -> Reason {
        match self {
            Self::Owner => Reason::Owner(thing),
            Self::Unreadable => Reason::Unreadable,
        }
    }
}

/// Memory Windows handed out with `LocalAlloc`, freed when this is dropped.
struct Local(*mut c_void);

impl Drop for Local {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { LocalFree(self.0) };
        }
    }
}

/// This process's account, as the bytes of its SID.
fn this_account() -> io::Result<Vec<u8>> {
    let user = token_information(TokenUser, size_of::<TOKEN_USER>())?;
    let sid = unsafe { (*(user.as_ptr() as *const TOKEN_USER)).User.Sid };
    copied(sid)
}

/// What this process's token holds of `class`, at least `least` bytes, in storage aligned
/// for the structure it starts with.
fn token_information(class: TOKEN_INFORMATION_CLASS, least: usize) -> io::Result<Vec<usize>> {
    let token = Token::of_this_process()?;
    let mut size = 0u32;
    unsafe { GetTokenInformation(token.0, class, null_mut(), 0, &mut size) };
    if (size as usize) < least || size > 4096 {
        return Err(io::Error::other("the token could not be read"));
    }
    let mut storage = vec![0usize; (size as usize).div_ceil(size_of::<usize>())];
    let buffer = storage.as_mut_ptr().cast();
    if unsafe { GetTokenInformation(token.0, class, buffer, size, &mut size) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(storage)
}

fn well_known(kind: i32) -> io::Result<Vec<u8>> {
    let mut bytes = vec![0u8; 68];
    let mut size = bytes.len() as u32;
    let sid = bytes.as_mut_ptr() as PSID;
    if unsafe { CreateWellKnownSid(kind, null_mut(), sid, &mut size) } == 0 {
        return Err(io::Error::last_os_error());
    }
    bytes.truncate(size as usize);
    Ok(bytes)
}

/// The SID that `text` (`S-1-…`) names.
pub(in crate::tailscale) fn sid_of(text: &str) -> io::Result<Vec<u8>> {
    let wide: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
    let mut sid: PSID = null_mut();
    if unsafe { ConvertStringSidToSidW(wide.as_ptr(), &mut sid) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let _sid = Local(sid);
    copied(sid)
}

fn copied(sid: PSID) -> io::Result<Vec<u8>> {
    if sid.is_null() || unsafe { IsValidSid(sid) } == 0 {
        return Err(io::Error::other("not a SID"));
    }
    let size = unsafe { GetLengthSid(sid) } as usize;
    Ok(unsafe { std::slice::from_raw_parts(sid as *const u8, size) }.to_vec())
}

/// Where a walk stopped, and why.
type Stop = (PathBuf, Reason);

enum Step {
    /// Start again at the root of a drive, given as `C:\`.
    Root(PathBuf),
    /// `..`
    Up,
    Name(std::ffi::OsString),
}

/// Follows a path the way Windows would, one name at a time, and judges each folder, link
/// and file on the way, as the walk on a Mac does: once every folder from the drive's root
/// down is one that only the trusted accounts can change, nobody else can make the path
/// name something else later.
struct Walk<'a> {
    accounts: &'a Accounts,
    /// The folder the walk stands in. It holds no link: each one met was replaced by where
    /// it leads.
    here: PathBuf,
    /// Whether somebody else may add to each folder on the path to `here` (one entry per
    /// component starting with the drive root), synchronized with `self.here` across `Step::Up`.
    open_stack: Vec<bool>,
    /// The names still to follow, the next one last.
    pending: Vec<Step>,
    links: usize,
}

impl<'a> Walk<'a> {
    fn run(candidate: &Path, accounts: &'a Accounts) -> Result<PathBuf, Stop> {
        let mut walk = Self {
            accounts,
            here: PathBuf::new(),
            open_stack: Vec::new(),
            pending: Vec::new(),
            links: 0,
        };
        walk.queue(candidate)
            .map_err(|()| (candidate.to_owned(), Reason::Unreadable))?;
        while let Some(step) = walk.pending.pop() {
            if let Some((file, opened)) = walk.take(step)? {
                // A name after a file takes the file for a folder.
                if !walk.pending.is_empty() {
                    return Err((file, Reason::NotAProgram));
                }
                return walk.program(file, &opened);
            }
        }
        Err((walk.here, Reason::NotAProgram))
    }

    /// Puts the names of `path` before those still to follow. A path on a drive starts at
    /// its root; a relative one goes on from the folder the walk stands in. Any other form,
    /// a share or a volume by its name, cannot be judged.
    fn queue(&mut self, path: &Path) -> Result<(), ()> {
        let mut steps = Vec::new();
        let mut components = path.components().peekable();
        if let Some(Component::Prefix(prefix)) = components.peek() {
            let (Prefix::Disk(drive) | Prefix::VerbatimDisk(drive)) = prefix.kind() else {
                return Err(());
            };
            steps.push(Step::Root(PathBuf::from(format!(
                "{}:\\",
                char::from(drive)
            ))));
            components.next();
            if components.next() != Some(Component::RootDir) {
                return Err(());
            }
        }
        for component in components {
            match component {
                Component::Normal(name) if is_plain(name) => {
                    steps.push(Step::Name(name.to_owned()))
                }
                Component::ParentDir => steps.push(Step::Up),
                Component::CurDir => (),
                // A root without a drive is the root of whichever drive is current.
                _ => return Err(()),
            }
        }
        self.pending.extend(steps.into_iter().rev());
        Ok(())
    }

    /// Follows one name. `Some` is what the names led to that is no folder and no link, open.
    fn take(&mut self, step: Step) -> Result<Option<(PathBuf, File)>, Stop> {
        let is_root = matches!(step, Step::Root(_));
        let entry = match step {
            Step::Root(root) => root,
            Step::Up => {
                // Judged on the way down, and the root has no folder above it.
                if self.here.pop() && self.open_stack.len() > 1 {
                    self.open_stack.pop();
                }
                return Ok(None);
            }
            Step::Name(name) => self.here.join(name),
        };
        let opened = open(&entry).map_err(|error| (entry.clone(), unread(&error)))?;
        let found = opened
            .metadata()
            .map_err(|_| (entry.clone(), Reason::Unreadable))?;
        let kind = found.file_type();
        if kind.is_symlink() {
            self.follow(entry, &opened)?;
        } else if is_reparse_point(&found) {
            // Something that stands in for a file of another kind, such as a placeholder of
            // a file kept online, is no folder and no program this rule can follow.
            return Err((entry, Reason::Unreadable));
        } else if kind.is_dir() {
            let others = self.others(&entry, &opened, Thing::Folder)?;
            if others & REPLACE != 0 {
                return Err((entry, Reason::Others(Thing::Folder)));
            }
            self.here = entry;
            if is_root {
                self.open_stack.clear();
            }
            self.open_stack.push(others & ADD != 0);
        } else {
            return Ok(Some((entry, opened)));
        }
        Ok(None)
    }

    fn follow(&mut self, link: PathBuf, opened: &File) -> Result<(), Stop> {
        // Whoever may change a link chooses where it leads.
        if self.others(&link, opened, Thing::Link)? & CHANGE != 0 {
            return Err((link, Reason::Others(Thing::Link)));
        }
        self.links += 1;
        if self.links > MAX_LINKS {
            return Err((link, Reason::TooManyLinks));
        }
        let target = fs::read_link(&link).map_err(|_| (link.clone(), Reason::Unreadable))?;
        self.queue(&target).map_err(|()| (link, Reason::Unreadable))
    }

    fn program(&self, file: PathBuf, opened: &File) -> Result<PathBuf, Stop> {
        let is_program = file
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"));
        if !is_program {
            return Err((file, Reason::NotAProgram));
        }
        if self.open_stack.last().copied().unwrap_or(true) {
            return Err((self.here.clone(), Reason::Others(Thing::Folder)));
        }
        if self.others(&file, opened, Thing::Program)? & CHANGE != 0 {
            return Err((file, Reason::Others(Thing::Program)));
        }
        Ok(file)
    }

    /// The rights others hold on `path`, once its owner passed.
    fn others(&self, path: &Path, opened: &File, thing: Thing) -> Result<u32, Stop> {
        let rights = self.accounts.rights_of_others(opened);
        rights.map_err(|fault| (path.to_owned(), fault.of(thing)))
    }
}

/// A name that means the same to the walk as to Windows: not empty, no stream after a colon,
/// no `.` or `..` that a verbatim path would keep as a name.
fn is_plain(name: &OsStr) -> bool {
    let wide: Vec<u16> = name.encode_wide().collect();
    let is_dots = name == "." || name == "..";
    !wide.is_empty() && !is_dots && !wide.contains(&u16::from(b':'))
}

/// `path` itself, also where it is a link, opened only to read who may change it.
fn open(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(READ_CONTROL | FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

fn is_reparse_point(found: &fs::Metadata) -> bool {
    /// `FILE_ATTRIBUTE_REPARSE_POINT`
    const REPARSE_POINT: u32 = 0x400;
    found.file_attributes() & REPARSE_POINT != 0
}

fn unread(error: &io::Error) -> Reason {
    // The name itself was seen before the walk began, so what is missing is what it leads
    // to.
    if error.kind() == io::ErrorKind::NotFound {
        Reason::Dangling
    } else {
        Reason::Unreadable
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    /// A folder of one test's own in this account's local application data folder, removed
    /// when the test ends. Its access list is the profile folder's own. The temporary folder
    /// is not used: where another account was given rights to it, as on one computer these
    /// tests ran on, every walk stops there.
    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let mut random = [0; 8];
            getrandom::getrandom(&mut random).unwrap();
            let name = format!("rdx-lookup-{:x}", u64::from_ne_bytes(random));
            let local = std::env::var_os("LOCALAPPDATA").expect("no local application data");
            let root = fs::canonicalize(local).unwrap().join(name);
            fs::create_dir(&root).unwrap();
            // Without the `\\?\` that canonicalizing adds, as a path is installed.
            let root = PathBuf::from(root.to_str().unwrap().trim_start_matches(r"\\?\"));
            Self(root)
        }

        fn folder(&self, name: &str) -> PathBuf {
            let path = self.0.join(name);
            fs::create_dir(&path).unwrap();
            path
        }

        fn file(&self, name: &str) -> PathBuf {
            let path = self.0.join(name);
            fs::write(&path, "MZ").unwrap();
            path
        }

        /// A junction, as Scoop makes `current`.
        fn junction(&self, name: &str, target: &Path) -> PathBuf {
            let path = self.0.join(name);
            let made = Command::new(r"C:\Windows\System32\cmd.exe")
                .args(["/d", "/c", "mklink", "/J"])
                .arg(&path)
                .arg(target)
                .output()
                .unwrap();
            assert!(made.status.success(), "{made:?}");
            path
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Gives everyone `rights` (in `icacls` letters) on `path` itself, also where it is a
    /// junction, whose target `icacls` would otherwise change.
    fn grant(path: &Path, rights: &str) {
        let granted = Command::new(r"C:\Windows\System32\icacls.exe")
            .arg(path)
            .args(["/grant", &format!("*S-1-1-0:({rights})"), "/L", "/Q"])
            .output()
            .unwrap();
        assert!(granted.status.success(), "{granted:?}");
    }

    /// Puts the access list that `sddl` describes on `path` in place of its own, inheriting
    /// nothing.
    fn restrict(path: &Path, sddl: &str) {
        use windows_sys::Win32::Security::{
            Authorization::{
                ConvertStringSecurityDescriptorToSecurityDescriptorW, SetNamedSecurityInfoW,
            },
            GetSecurityDescriptorDacl, PROTECTED_DACL_SECURITY_INFORMATION,
        };
        let text: Vec<u16> = OsStr::new(sddl).encode_wide().chain([0]).collect();
        let mut descriptor = null_mut();
        let made = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                text.as_ptr(),
                1,
                &mut descriptor,
                null_mut(),
            )
        };
        assert_ne!(made, 0, "{sddl}: {}", io::Error::last_os_error());
        let _descriptor = Local(descriptor);
        let (mut present, mut defaulted, mut acl) = (0, 0, null_mut());
        let read = unsafe {
            GetSecurityDescriptorDacl(descriptor, &mut present, &mut acl, &mut defaulted)
        };
        assert!(read != 0 && present != 0, "{sddl}");
        let name: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let info = DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION;
        let set = unsafe {
            SetNamedSecurityInfoW(
                name.as_ptr(),
                SE_FILE_OBJECT,
                info,
                null_mut(),
                null_mut(),
                acl,
                null_mut(),
            )
        };
        assert_eq!(set, 0, "{sddl} on {path:?}");
    }

    fn me() -> Accounts {
        Accounts::this().unwrap()
    }

    fn judged(candidate: &Path, accounts: &Accounts) -> Result<PathBuf, Stop> {
        match judge(candidate, accounts) {
            Ok(program) => Ok(program.expect("nothing is installed at the candidate")),
            Err(refusal) => {
                assert_eq!(refusal.candidate, candidate);
                Err((refusal.at, refusal.reason))
            }
        }
    }

    /// Scoop as it installs itself: the version's folder in the profile, and `current` a
    /// junction to it. The file the junction leads to is what is run.
    #[test]
    fn scoop_as_it_installs_itself_is_asked_at_the_version_it_leads_to() {
        let fixture = Fixture::new();
        fixture.folder("tailscale");
        let version = fixture.folder(r"tailscale\1.0.0");
        let program = fixture.file(r"tailscale\1.0.0\tailscale.exe");
        fixture.junction(r"tailscale\current", &version);
        let candidate = fixture.0.join(r"tailscale\current\tailscale.exe");
        assert_eq!(judged(&candidate, &me()), Ok(program));
    }

    /// Windows lets everyone add to the root of a drive, so a folder on the way may be open
    /// to adding and is still followed. The folder that holds the program may not: a
    /// program loads libraries from its own folder first. What lets somebody else delete,
    /// rename or replace is refused wherever it is.
    #[test]
    fn besides_adding_to_a_folder_above_the_program_nobody_else_may_change_the_way() {
        // Where everyone is given which rights, and what is then refused there.
        let rows: [(&str, &str, Option<Thing>); 6] = [
            ("upper", "AD", None),
            ("upper", "WD", None),
            ("upper", "DE", Some(Thing::Folder)),
            ("upper", "DC", Some(Thing::Folder)),
            ("upper/bin", "WD", Some(Thing::Folder)),
            ("upper/bin/tailscale.exe", "W", Some(Thing::Program)),
        ];
        for (granted, rights, refused) in rows {
            let fixture = Fixture::new();
            fixture.folder("upper");
            fixture.folder(r"upper\bin");
            let program = fixture.file(r"upper\bin\tailscale.exe");
            let place = |name: &str| fixture.0.join(name.replace('/', r"\"));
            grant(&place(granted), rights);
            let expected = match refused {
                None => Ok(program.clone()),
                Some(thing) => Err((place(granted), Reason::Others(thing))),
            };
            assert_eq!(judged(&program, &me()), expected, "{granted} {rights}");
        }
    }

    /// An access list the rule cannot read whole leaves nothing proven. No access list at
    /// all lets everyone do everything, and is refused as one that lets another account
    /// change the folder or the program. An entry of a kind the rule does not read, here one
    /// that allows on a condition, could allow anything, so the path could not be checked.
    #[test]
    fn a_missing_access_list_or_an_entry_of_unknown_kind_is_refused() {
        const NONE: &str = "D:NO_ACCESS_CONTROL";
        const CONDITIONAL: &str =
            "D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FA;;;OW)(XA;;FA;;;WD;(Member_of {SID(BA)}))";
        let rows: [(&str, &str, Reason); 4] = [
            ("bin", NONE, Reason::Others(Thing::Folder)),
            ("bin/tailscale.exe", NONE, Reason::Others(Thing::Program)),
            ("bin", CONDITIONAL, Reason::Unreadable),
            ("bin/tailscale.exe", CONDITIONAL, Reason::Unreadable),
        ];
        for (restricted, sddl, refused) in rows {
            let fixture = Fixture::new();
            fixture.folder("bin");
            let program = fixture.file(r"bin\tailscale.exe");
            let place = fixture.0.join(restricted.replace('/', r"\"));
            restrict(&place, sddl);
            let expected = Err((place.clone(), refused));
            assert_eq!(judged(&program, &me()), expected, "{restricted} {sddl}");
        }
    }

    /// Whoever may change a junction chooses where it leads, so one that somebody else may
    /// write to is refused, and so is one that leads nowhere. A file that is not a program,
    /// or a folder, cannot answer.
    #[test]
    fn a_junction_others_may_change_or_that_leads_nowhere_and_what_is_no_program_are_refused() {
        let fixture = Fixture::new();
        let version = fixture.folder("1.0.0");
        fixture.file(r"1.0.0\tailscale.exe");
        let open = fixture.junction("open", &version);
        grant(&open, "W");
        let gone = fixture.folder("gone");
        let dangling = fixture.junction("dangling", &gone);
        fs::remove_dir(&gone).unwrap();
        let text = fixture.file(r"1.0.0\tailscale.txt");
        let candidate = |name: &str| fixture.0.join(name);
        assert_eq!(
            judged(&candidate(r"open\tailscale.exe"), &me()),
            Err((open, Reason::Others(Thing::Link)))
        );
        let dangled = judge(&candidate(r"dangling\tailscale.exe"), &me());
        assert_eq!(dangled, Ok(None), "a junction to nothing is no install");
        let _ = dangling;
        assert_eq!(
            judged(&text, &me()),
            Err((text.clone(), Reason::NotAProgram))
        );
        assert_eq!(
            judged(&version, &me()),
            Err((version.clone(), Reason::NotAProgram))
        );
    }

    /// Another account cannot be made in a test. This account's folders are judged for an
    /// account that does not own them instead, which is how another account's install looks
    /// to this one: the walk stops at the profile folder or above it.
    #[test]
    fn what_another_account_owns_or_may_change_is_refused() {
        let fixture = Fixture::new();
        fixture.folder("bin");
        let program = fixture.file(r"bin\tailscale.exe");
        let other = Accounts::with(sid_of("S-1-5-21-1-2-3-1001").unwrap()).unwrap();
        let (at, reason) = judged(&program, &other).unwrap_err();
        assert!(program.starts_with(&at), "{at:?}");
        let refused = [Reason::Owner(Thing::Folder), Reason::Others(Thing::Folder)];
        assert!(refused.contains(&reason), "{reason:?}");
    }

    /// The line goes wherever a host's output goes, so the profile folder is said as `~`,
    /// and a place is named only inside it.
    #[test]
    fn the_line_says_the_profile_folder_as_a_tilde_and_names_no_place_above_it() {
        let home = PathBuf::from(r"C:\Profiles\account");
        let candidate = home.join(SCOOP);
        let said = |at: PathBuf| {
            let reason = Reason::Others(Thing::Folder);
            let home = Some(home.clone());
            let candidate = candidate.clone();
            TailscaleRefusal {
                candidate,
                at,
                reason,
                home,
            }
            .to_string()
        };
        let line = |place: &str| {
            format!(
                r"RDX does not use ~\scoop\apps\tailscale\current\tailscale.exe: a folder in its path can be changed by another account{place}. Tailscale stays unavailable until that is corrected or Tailscale is installed with its own installer."
            )
        };
        assert_eq!(said(home.join(r"scoop\apps")), line(r" (~\scoop\apps)"));
        assert_eq!(said(home.clone()), line(" (~)"));
        assert_eq!(said(PathBuf::from(r"C:\Profiles")), line(""));
    }

    /// A profile folder with Scoop's Tailscale installed as Scoop installs it, and the
    /// program its `current` junction leads to.
    fn scoop_in(fixture: &Fixture) -> PathBuf {
        for folder in ["scoop", r"scoop\apps", r"scoop\apps\tailscale"] {
            fixture.folder(folder);
        }
        let version = fixture.folder(r"scoop\apps\tailscale\1.0.0");
        let program = fixture.file(r"scoop\apps\tailscale\1.0.0\tailscale.exe");
        fixture.junction(r"scoop\apps\tailscale\current", &version);
        program
    }

    /// The installer's program comes first. Scoop's is looked for in the profile folder the
    /// lookup is given, and one that fails the rule is said only where nothing else may be
    /// asked.
    #[test]
    fn the_installers_program_comes_first_and_scoops_is_looked_for_in_the_profile() {
        let fixture = Fixture::new();
        let program = scoop_in(&fixture);
        let version = program.parent().unwrap().to_owned();
        let installer = fixture.file("installer.exe");
        let missing = fixture.0.join("missing.exe");
        let home = Some(fixture.0.as_path());
        let accounts = me();
        let found = usable(Some(&installer), home, &accounts, false);
        assert_eq!(found, Ok(vec![installer.clone(), program.clone()]));
        let found = usable(Some(&missing), home, &accounts, false);
        assert_eq!(found, Ok(vec![program.clone()]));
        assert_eq!(usable(None, home, &accounts, false), Ok(vec![program]));
        grant(&version, "WD");
        let refusal = usable(Some(&missing), home, &accounts, false)
            .unwrap_err()
            .unwrap();
        assert_eq!(refusal.reason, Reason::Others(Thing::Folder));
        let found = usable(Some(&installer), home, &accounts, false);
        assert_eq!(found, Ok(vec![installer]));
        assert_eq!(usable(Some(&missing), None, &accounts, false), Err(None));
    }

    /// The installer's program is judged by the same rule as Scoop's: one that another
    /// account may change is not asked, and is said where nothing else may be.
    #[test]
    fn the_installers_program_is_not_asked_where_another_account_may_change_it() {
        let fixture = Fixture::new();
        let installer = fixture.file("installer.exe");
        grant(&installer, "W");
        let accounts = me();
        let refusal = usable(Some(&installer), None, &accounts, false)
            .unwrap_err()
            .expect("the installer's program was not refused");
        assert_eq!(refusal.candidate, installer);
        assert_eq!(refusal.reason, Reason::Others(Thing::Program));
        let line = refusal.to_string();
        assert!(line.starts_with("RDX does not use "), "{line}");
        assert!(!line.contains("its own installer"), "{line}");
        let home = Fixture::new();
        let program = scoop_in(&home);
        let found = usable(Some(&installer), Some(&home.0), &accounts, false);
        assert_eq!(found, Ok(vec![program]));
    }

    /// An elevated RDX runs what it asks with the administrator's rights, and every process
    /// of the account may change what is in the account's own folders. So it never looks at
    /// Scoop's place, not even to judge it: an install there is said, as one RDX does not
    /// use, where nothing else may be asked, and no install there says nothing.
    #[test]
    fn an_elevated_lookup_never_asks_scoops_program() {
        let fixture = Fixture::new();
        let program = scoop_in(&fixture);
        let missing = fixture.0.join("missing.exe");
        let home = Some(fixture.0.as_path());
        let accounts = me();
        let refusal = usable(Some(&missing), home, &accounts, true)
            .unwrap_err()
            .expect("the skipped install was not said");
        assert_eq!(refusal.candidate, fixture.0.join(SCOOP));
        assert_eq!(refusal.reason, Reason::Elevated);
        assert_eq!(
            refusal.to_string(),
            r"RDX does not use ~\scoop\apps\tailscale\current\tailscale.exe: an elevated RDX does not run a program from the account's own folders. Tailscale stays unavailable to it until Tailscale is installed with its own installer."
        );
        // A Scoop install the rule would refuse for another reason is not walked either.
        grant(program.parent().unwrap(), "WD");
        let refusal = usable(Some(&missing), home, &accounts, true).unwrap_err();
        assert_eq!(
            refusal.map(|refusal| refusal.reason),
            Some(Reason::Elevated)
        );
        let empty = Fixture::new();
        let found = usable(Some(&missing), Some(&empty.0), &accounts, true);
        assert_eq!(found, Err(None));
    }

    /// For the same reason an elevated lookup judges the installer's program for the
    /// accounts Windows trusts alone: one in a place this account owns or may change, which
    /// passes for a lookup that is not elevated, is refused.
    #[test]
    fn an_elevated_lookup_trusts_nothing_of_the_accounts_own_for_the_installers_program() {
        let fixture = Fixture::new();
        let installer = fixture.file("installer.exe");
        let accounts = me();
        let found = usable(Some(&installer), None, &accounts, false);
        assert_eq!(found, Ok(vec![installer.clone()]));
        let refusal = usable(Some(&installer), None, &accounts, true)
            .unwrap_err()
            .expect("the installer's program was not refused");
        assert_eq!(refusal.candidate, installer);
        assert!(installer.starts_with(&refusal.at), "{:?}", refusal.at);
        let refused = [Reason::Owner(Thing::Folder), Reason::Others(Thing::Folder)];
        assert!(refused.contains(&refusal.reason), "{:?}", refusal.reason);
    }

    /// Elevation is what the label on this process's token says, high or above, as
    /// `whoami` reads the same token. These tests run elevated over SSH and not elevated
    /// in a signed-in terminal, and either way the two agree.
    #[test]
    fn this_process_is_elevated_where_its_token_is_labelled_high_or_above() {
        let groups = Command::new(r"C:\Windows\System32\whoami.exe")
            .arg("/groups")
            .output()
            .unwrap();
        assert!(groups.status.success(), "{groups:?}");
        let said = String::from_utf8_lossy(&groups.stdout);
        // Read, not taken for elevated as an unreadable label would be.
        let level = integrity().expect("the token's label could not be read");
        let label = format!("S-1-16-{level}");
        let is_labelled = said.split_whitespace().any(|word| word == label);
        assert!(is_labelled, "whoami does not give {label}");
        let is_high = level >= SECURITY_MANDATORY_HIGH_RID as u32;
        assert_eq!(is_elevated(), is_high);
    }

    /// The lookup looks in the Program Files folder Windows names, the one this test's
    /// environment names too, and takes Tailscale's own install there first. An elevated
    /// lookup gives nothing from the account's profile folder: the installer's program
    /// alone where it is installed. These tests run elevated over SSH.
    #[test]
    fn the_lookup_takes_the_installers_program_in_the_program_files_folder_windows_names() {
        let folder = program_files().unwrap();
        let named = std::env::var_os("ProgramFiles").expect("no ProgramFiles in the environment");
        assert_eq!(folder, PathBuf::from(named));
        let installer = folder.join(INSTALLER);
        let found = find();
        let profile = account_home().expect("no profile folder");
        let in_profile = |path: &Path| path.starts_with(&profile);
        if is_elevated() {
            let asked = found.as_deref().unwrap_or_default();
            assert!(!asked.iter().any(|path| in_profile(path)), "{asked:?}");
        }
        if !installer.is_file() {
            return;
        }
        let found = found.expect("the installed Tailscale was refused");
        assert_eq!(found.first(), Some(&installer));
        if is_elevated() {
            assert_eq!(found, vec![installer]);
        }
    }

    /// Stepping into a closed child folder and back up (`..`) into an open parent folder must
    /// still recognize the parent folder as open and refuse a program stored directly in it.
    #[test]
    fn parent_traversal_restores_open_folder_state() {
        let fixture = Fixture::new();
        let open_dir = fixture.folder("open");
        fixture.folder(r"open\closed");
        fixture.file(r"open\tailscale.exe");
        grant(&open_dir, "WD");
        let candidate = fixture.0.join(r"open\closed\..\tailscale.exe");
        assert_eq!(
            judged(&candidate, &me()),
            Err((open_dir, Reason::Others(Thing::Folder)))
        );
    }
}
