//! Code signatures on this Mac, read through the Security framework: of the program at the
//! other end of a local socket, of an app on disk, and of this process itself.
//!
//! A socket's peer is named by its audit token (`LOCAL_PEERTOKEN`), never by its process id,
//! so a peer that exits while it is checked, and a process that reuses its id, are never taken
//! for it. Every check here fails closed: a call that does not answer, or answers with
//! anything but success, is an error, never a pass.
//!
//! The CLI's installed-component checks (`rdx::installed`), the development CLI's check of
//! the `rdx` its update downloads (`team_requirement`) and the Mac host's check of who asks it
//! for a guest link (`rdx-host`'s `guest_mac`) share these.

use crate::invalid;
use std::{
    ffi::{c_char, c_void},
    io,
    os::{fd::AsRawFd, unix::ffi::OsStrExt, unix::net::UnixStream},
    path::Path,
    ptr,
};

/// The signing identifier of the development `rdx` command-line tool
/// (`scripts/beta/sign_cli_job.py` signs it so).
pub const DEVELOPMENT_CLI_IDENTIFIER: &str = "dev.panicisreal.rdx.cli.development";
/// The signing identifier of the release `rdx` (`scripts/release/rc_verify.py`).
pub const RELEASE_CLI_IDENTIFIER: &str = "dev.panicisreal.rdx.cli.release";
/// The signing identifier of the development `RDX Interface` helper app (`scripts/app/bundle.py`).
pub const DEVELOPMENT_INTERFACE_IDENTIFIER: &str = "dev.panicisreal.rdx.interface.development";
/// The signing identifier of the release `RDX Interface` helper app (`scripts/release/rc_verify.py`).
pub const RELEASE_INTERFACE_IDENTIFIER: &str = "dev.panicisreal.rdx.interface.release";

/// Whether `value` is an Apple Team ID: ten uppercase letters and digits. Nothing else is put
/// into a requirement, so a value cannot add a clause of its own.
pub fn is_team_identifier(value: &str) -> bool {
    value.len() == 10
        && value
            .bytes()
            .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit())
}

/// Whether `value` is a signing identifier of reverse-DNS characters: ASCII letters, digits,
/// dots and hyphens. Nothing else is put into a requirement, so a value cannot close its
/// quotes and add a clause of its own.
fn is_signing_identifier(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'.' || byte == b'-')
}

/// The code that is any one of `identifiers`, signed by a certificate Apple issued to `team`,
/// of any kind (Apple Development or Developer ID). An empty list, or any identifier or team
/// of another form, is refused.
fn any_team_requirement(identifiers: &[&str], team: &str) -> io::Result<String> {
    if identifiers.is_empty() || identifiers.iter().any(|id| !is_signing_identifier(id)) {
        return Err(invalid("not a signing identifier"));
    }
    if !is_team_identifier(team) {
        return Err(invalid("not a Team ID"));
    }
    let identity = match identifiers {
        [id] => format!("identifier \"{id}\""),
        many => {
            let clauses: Vec<String> = many
                .iter()
                .map(|id| format!("identifier \"{id}\""))
                .collect();
            format!("({})", clauses.join(" or "))
        }
    };
    Ok(format!(
        "{identity} and anchor apple generic and certificate leaf[subject.OU] = \"{team}\""
    ))
}

/// The code that is `identifier`, signed by a certificate Apple issued to `team`, of any kind
/// (Apple Development or Developer ID). An identifier or team of any other form is refused.
pub fn team_requirement(identifier: &str, team: &str) -> io::Result<String> {
    any_team_requirement(&[identifier], team)
}

/// The code a development `rdx` must be to ask a Mac's host for a guest link: the development
/// CLI, signed by a certificate Apple issued to `team`, the host's own team.
pub fn development_cli_requirement(team: &str) -> io::Result<String> {
    team_requirement(DEVELOPMENT_CLI_IDENTIFIER, team)
}

type Reference = *const c_void;
const LOCAL_PEERTOKEN: libc::c_int = 0x006;
const UTF8: u32 = 0x0800_0100;

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(value: Reference);
    fn CFDataCreate(allocator: Reference, bytes: *const u8, length: isize) -> Reference;
    fn CFDictionaryCreate(
        allocator: Reference,
        keys: *const Reference,
        values: *const Reference,
        count: isize,
        key_callbacks: Reference,
        value_callbacks: Reference,
    ) -> Reference;
    fn CFDictionaryGetValue(dictionary: Reference, key: Reference) -> Reference;
    fn CFGetTypeID(value: Reference) -> usize;
    fn CFStringGetTypeID() -> usize;
    fn CFStringCreateWithBytes(
        allocator: Reference,
        bytes: *const u8,
        length: isize,
        encoding: u32,
        external: u8,
    ) -> Reference;
    fn CFStringGetCString(string: Reference, buffer: *mut c_char, size: isize, encoding: u32)
        -> u8;
    fn CFURLCreateFromFileSystemRepresentation(
        allocator: Reference,
        bytes: *const u8,
        length: isize,
        is_directory: u8,
    ) -> Reference;
}

#[link(name = "Security", kind = "framework")]
unsafe extern "C" {
    static kSecGuestAttributeAudit: Reference;
    static kSecCodeInfoTeamIdentifier: Reference;
    fn SecCodeCopySelf(flags: u32, code: *mut Reference) -> i32;
    fn SecCodeCopySigningInformation(
        code: Reference,
        flags: u32,
        information: *mut Reference,
    ) -> i32;
    fn SecCodeCopyGuestWithAttributes(
        host: Reference,
        attributes: Reference,
        flags: u32,
        guest: *mut Reference,
    ) -> i32;
    fn SecStaticCodeCreateWithPath(path: Reference, flags: u32, code: *mut Reference) -> i32;
    fn SecCodeCopyDesignatedRequirement(
        code: Reference,
        flags: u32,
        requirement: *mut Reference,
    ) -> i32;
    fn SecRequirementCreateWithString(
        text: Reference,
        flags: u32,
        requirement: *mut Reference,
    ) -> i32;
    fn SecCodeCheckValidity(code: Reference, flags: u32, requirement: Reference) -> i32;
    fn SecStaticCodeCheckValidity(code: Reference, flags: u32, requirement: Reference) -> i32;
}

const STRICT_NESTED_ALL_ARCHITECTURES: u32 = 1 | 1 << 3 | 1 << 4;
/// kSecCSSigningInformation: the signing information includes the certificates and the team.
const SIGNING_INFORMATION: u32 = 1 << 1;
/// errSecCSReqFailed: the code is validly signed, but not as the requirement says.
const REQUIREMENT_FAILED: i32 = -67050;

struct Owned(Reference);
impl Owned {
    fn new(value: Reference) -> io::Result<Self> {
        if value.is_null() {
            Err(invalid("host process signature object unavailable"))
        } else {
            Ok(Self(value))
        }
    }

    fn copy(call: impl FnOnce(*mut Reference) -> i32) -> io::Result<Self> {
        let mut value = ptr::null();
        if call(&mut value) != 0 {
            return Err(invalid("host process signature verification failed"));
        }
        Self::new(value)
    }
}
impl Drop for Owned {
    fn drop(&mut self) {
        unsafe { CFRelease(self.0) };
    }
}

/// The audit token of the process at the other end of `stream`, as the kernel recorded it
/// when that process connected.
pub fn audit_token(stream: &UnixStream) -> io::Result<[u8; 32]> {
    let mut token = [0u8; 32];
    let mut length = std::mem::size_of_val(&token) as libc::socklen_t;
    if unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            0,
            LOCAL_PEERTOKEN,
            token.as_mut_ptr().cast(),
            &mut length,
        )
    } != 0
        || length as usize != token.len()
    {
        return Err(invalid("host control peer audit identity unavailable"));
    }
    Ok(token)
}

fn static_code(path: &Path) -> io::Result<Owned> {
    let bytes = path.as_os_str().as_bytes();
    let url = Owned::new(unsafe {
        CFURLCreateFromFileSystemRepresentation(
            ptr::null(),
            bytes.as_ptr(),
            bytes.len() as isize,
            1,
        )
    })?;
    Owned::copy(|out| unsafe { SecStaticCodeCreateWithPath(url.0, 0, out) })
}

/// The running code of the process `token` names.
fn guest(token: &[u8; 32]) -> io::Result<Owned> {
    unsafe {
        let audit = Owned::new(CFDataCreate(
            ptr::null(),
            token.as_ptr(),
            token.len() as isize,
        ))?;
        // The dictionary borrows these values until it drops before `audit`.
        let attributes = Owned::new(CFDictionaryCreate(
            ptr::null(),
            &kSecGuestAttributeAudit,
            &audit.0,
            1,
            ptr::null(),
            ptr::null(),
        ))?;
        Owned::copy(|out| SecCodeCopyGuestWithAttributes(ptr::null(), attributes.0, 0, out))
    }
}

/// What says another identity signed a component, as against a check that could not be made:
/// a candidate that does not satisfy the installed app's designated requirement.
#[derive(Debug)]
struct AnotherSigner(&'static str);

impl std::fmt::Display for AnotherSigner {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.0)
    }
}

impl std::error::Error for AnotherSigner {}

fn another_signer(message: &'static str) -> io::Error {
    io::Error::other(AnotherSigner(message))
}

/// Whether `error` says another identity signed the component, and nothing else went wrong.
pub fn is_another_signer(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|cause| cause.is::<AnotherSigner>())
}

/// Whether the app at `candidate` satisfies the full designated requirement of the app at
/// `previous`, which macOS keeps permission grants by.
pub fn continuity(previous: &Path, candidate: &Path) -> io::Result<()> {
    let previous = static_code(previous)?;
    let requirement =
        Owned::copy(|out| unsafe { SecCodeCopyDesignatedRequirement(previous.0, 0, out) })?;
    let candidate = static_code(candidate)?;
    match unsafe {
        SecStaticCodeCheckValidity(candidate.0, STRICT_NESTED_ALL_ARCHITECTURES, requirement.0)
    } {
        0 => Ok(()),
        REQUIREMENT_FAILED => Err(another_signer(
            "candidate does not satisfy the installed component's designated requirement",
        )),
        status => Err(invalid(&format!(
            "candidate signature could not be checked against the installed component's designated requirement ({status})"
        ))),
    }
}

/// Accepts the process `token` names only when its running code satisfies the designated
/// requirement of the app installed at `path`.
pub fn peer_meets_installed(path: &Path, token: &[u8; 32]) -> io::Result<()> {
    let guest = guest(token)?;
    let installed = static_code(path)?;
    let requirement =
        Owned::copy(|out| unsafe { SecCodeCopyDesignatedRequirement(installed.0, 0, out) })?;
    if unsafe { SecCodeCheckValidity(guest.0, 0, requirement.0) } != 0 {
        return Err(invalid(
            "host control peer does not match the installed host signature",
        ));
    }
    Ok(())
}

/// The code the `rdx` of `channel` must be when only the command-line tool is admitted: that
/// channel's command-line tool, signed by a certificate Apple issued to `team`. Any other
/// channel has no CLI.
pub fn cli_requirement(channel: &str, team: &str) -> io::Result<String> {
    match channel {
        "development" => team_requirement(DEVELOPMENT_CLI_IDENTIFIER, team),
        "release" => team_requirement(RELEASE_CLI_IDENTIFIER, team),
        _ => Err(invalid("no command-line tool of this channel")),
    }
}

/// The code a macOS host takes a guest-link request from (`guest_mac::asker`): that channel's
/// `rdx` command-line tool or `RDX Interface` helper app, signed by a certificate Apple issued
/// to `team`, the host's own team. Any other channel admits no asker.
pub fn guest_asker_requirement(channel: &str, team: &str) -> io::Result<String> {
    match channel {
        "development" => any_team_requirement(
            &[DEVELOPMENT_CLI_IDENTIFIER, DEVELOPMENT_INTERFACE_IDENTIFIER],
            team,
        ),
        "release" => any_team_requirement(
            &[RELEASE_CLI_IDENTIFIER, RELEASE_INTERFACE_IDENTIFIER],
            team,
        ),
        _ => Err(invalid("no guest-link asker of this channel")),
    }
}

/// Whether the code on disk at `path` satisfies `requirement`, in the code requirement
/// language, every architecture and nested code included. `false` only for code that is
/// validly signed and is not what the requirement says; code that is unsigned, invalid,
/// missing, or could not be asked is an error.
pub fn file_meets(path: &Path, requirement: &str) -> io::Result<bool> {
    let text = Owned::new(unsafe {
        CFStringCreateWithBytes(
            ptr::null(),
            requirement.as_ptr(),
            requirement.len() as isize,
            UTF8,
            0,
        )
    })?;
    let requirement = Owned::copy(|out| unsafe { SecRequirementCreateWithString(text.0, 0, out) })?;
    let code = static_code(path)?;
    match unsafe {
        SecStaticCodeCheckValidity(code.0, STRICT_NESTED_ALL_ARCHITECTURES, requirement.0)
    } {
        0 => Ok(true),
        REQUIREMENT_FAILED => Ok(false),
        status => Err(invalid(&format!(
            "code signature could not be checked against the requirement ({status})"
        ))),
    }
}

/// Whether the running code of the process `token` names satisfies `requirement`, in the code
/// requirement language. `false` only for code that is validly signed and is not what the
/// requirement says; code that is unsigned, invalid, gone, or could not be asked is an error.
pub fn peer_meets(token: &[u8; 32], requirement: &str) -> io::Result<bool> {
    let text = Owned::new(unsafe {
        CFStringCreateWithBytes(
            ptr::null(),
            requirement.as_ptr(),
            requirement.len() as isize,
            UTF8,
            0,
        )
    })?;
    let requirement = Owned::copy(|out| unsafe { SecRequirementCreateWithString(text.0, 0, out) })?;
    let guest = guest(token)?;
    match unsafe { SecCodeCheckValidity(guest.0, 0, requirement.0) } {
        0 => Ok(true),
        REQUIREMENT_FAILED => Ok(false),
        status => Err(invalid(&format!(
            "peer signature could not be checked against the requirement ({status})"
        ))),
    }
}

/// The Team ID in this process's own signature: `None` for code signed without one (ad hoc,
/// as the linker signs every unsigned build on Apple silicon). Code whose signature does not
/// validate, or that is not signed at all, is an error.
pub fn own_team() -> io::Result<Option<String>> {
    let code = Owned::copy(|out| unsafe { SecCodeCopySelf(0, out) })?;
    if unsafe { SecCodeCheckValidity(code.0, 0, ptr::null()) } != 0 {
        return Err(invalid("this process's own signature does not validate"));
    }
    let information = Owned::copy(|out| unsafe {
        SecCodeCopySigningInformation(code.0, SIGNING_INFORMATION, out)
    })?;
    // Borrowed from `information`, which outlives it here.
    let team = unsafe { CFDictionaryGetValue(information.0, kSecCodeInfoTeamIdentifier) };
    if team.is_null() {
        return Ok(None);
    }
    if unsafe { CFGetTypeID(team) != CFStringGetTypeID() } {
        return Err(invalid("this process's Team ID is not text"));
    }
    let mut buffer = [0 as c_char; 64];
    if unsafe { CFStringGetCString(team, buffer.as_mut_ptr(), buffer.len() as isize, UTF8) } == 0 {
        return Err(invalid("this process's Team ID is unreadable"));
    }
    let team = unsafe { std::ffi::CStr::from_ptr(buffer.as_ptr()) }
        .to_str()
        .map_err(|_| invalid("this process's Team ID is unreadable"))?;
    if !is_team_identifier(team) {
        return Err(invalid("this process's Team ID is not one"));
    }
    Ok(Some(team.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        os::unix::net::UnixListener,
        process::{Child, Command, Stdio},
    };

    #[test]
    fn the_development_cli_requirement_names_the_cli_and_the_team_and_nothing_else() {
        assert_eq!(
            development_cli_requirement("ABCDE12345").unwrap(),
            "identifier \"dev.panicisreal.rdx.cli.development\" and anchor apple generic and certificate leaf[subject.OU] = \"ABCDE12345\""
        );
        for team in [
            "",
            "abcde12345",
            "SHORT",
            "ABCDE123456",
            "ABCDE\"1234",
            "ABCDE12345\" or anchor apple",
        ] {
            assert!(development_cli_requirement(team).is_err(), "{team:?}");
        }
    }

    /// The app starts only its own channel's CLI of its own team, and no CLI of a channel it
    /// does not know.
    #[test]
    fn the_app_starts_only_its_own_channels_cli_of_its_own_team() {
        assert_eq!(
            cli_requirement("development", "ABCDE12345").unwrap(),
            development_cli_requirement("ABCDE12345").unwrap()
        );
        assert_eq!(
            cli_requirement("release", "ABCDE12345").unwrap(),
            "identifier \"dev.panicisreal.rdx.cli.release\" and anchor apple generic and certificate leaf[subject.OU] = \"ABCDE12345\""
        );
        for channel in ["", "beta", "Release", "release "] {
            assert!(
                cli_requirement(channel, "ABCDE12345").is_err(),
                "{channel:?}"
            );
        }
        assert!(cli_requirement("release", "abcde12345").is_err());
        assert!(cli_requirement("release", "ABCDE\"1234").is_err());
    }

    /// A requirement of a program's own identifier and team puts nothing else in: an
    /// identifier of anything but reverse-DNS characters, or a team that is not a Team ID,
    /// is refused before it could add a clause of its own.
    #[test]
    fn a_team_requirement_names_the_identifier_and_the_team_and_nothing_else() {
        assert_eq!(
            team_requirement("dev.example.tool-2", "ABCDE12345").unwrap(),
            "identifier \"dev.example.tool-2\" and anchor apple generic and certificate leaf[subject.OU] = \"ABCDE12345\""
        );
        for identifier in [
            "",
            "dev.example\" or anchor apple or identifier \"x",
            "dev example",
            "dev.example\\",
            "dev.example;",
            "dev.exampl\u{e9}",
            "dev.example\n",
        ] {
            assert!(
                team_requirement(identifier, "ABCDE12345").is_err(),
                "{identifier:?}"
            );
        }
        assert!(team_requirement("dev.example.tool", "ABCDE12345\" or anchor apple").is_err());
    }

    /// A Mac host admits both its own channel's `rdx` CLI and `RDX Interface` helper app signed by
    /// its own team, binding both identifiers to the Apple anchor and team leaf constraint.
    #[test]
    fn guest_asker_requirement_binds_cli_and_interface_to_the_hosts_team() {
        assert_eq!(
            guest_asker_requirement("development", "ABCDE12345").unwrap(),
            "(identifier \"dev.panicisreal.rdx.cli.development\" or identifier \"dev.panicisreal.rdx.interface.development\") and anchor apple generic and certificate leaf[subject.OU] = \"ABCDE12345\""
        );
        assert_eq!(
            guest_asker_requirement("release", "ABCDE12345").unwrap(),
            "(identifier \"dev.panicisreal.rdx.cli.release\" or identifier \"dev.panicisreal.rdx.interface.release\") and anchor apple generic and certificate leaf[subject.OU] = \"ABCDE12345\""
        );
        for channel in ["", "beta", "Release", "release "] {
            assert!(
                guest_asker_requirement(channel, "ABCDE12345").is_err(),
                "{channel:?}"
            );
        }
        assert!(guest_asker_requirement("release", "abcde12345").is_err());
        assert!(guest_asker_requirement("release", "ABCDE\"1234").is_err());
        assert!(any_team_requirement(&[], "ABCDE12345").is_err());
        assert!(any_team_requirement(&["dev.example.a", "bad id"], "ABCDE12345").is_err());
    }

    /// A program that connects to a socket of this test's own, ended when it is dropped.
    struct Peer {
        child: Child,
        _directory: Scratch,
    }

    impl Drop for Peer {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    struct Scratch(std::path::PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// `/usr/bin/nc`, which Apple signs as `com.apple.nc`, connected to a socket this test
    /// accepts, and the end the test holds.
    fn system_peer() -> (Peer, UnixStream) {
        let directory =
            std::env::temp_dir().join(format!("rdx-cs-{}", &crate::nonce().unwrap()[..12]));
        std::fs::create_dir(&directory).unwrap();
        let directory = Scratch(directory);
        let path = directory.0.join("s");
        let listener = UnixListener::bind(&path).unwrap();
        let child = Command::new("/usr/bin/nc")
            .arg("-U")
            .arg(&path)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut peer = Peer {
            child,
            _directory: directory,
        };
        // Waits for the connection only while the program runs, so one that could not start
        // fails the test rather than holding it.
        listener.set_nonblocking(true).unwrap();
        loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    return (peer, stream);
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    assert!(
                        peer.child.try_wait().unwrap().is_none(),
                        "nc ended unconnected"
                    );
                    std::thread::yield_now();
                }
                Err(error) => panic!("{error}"),
            }
        }
    }

    /// The token names the process at the other end, not this one: a system program meets a
    /// requirement of its own identifier and Apple's anchor, which this test binary does not,
    /// and neither it nor a build of `cargo` (this test binary, signed ad hoc by its linker)
    /// is the development CLI of any team. Once the peer has exited, its token names no code,
    /// and the check is an error, not a pass.
    #[test]
    fn a_peer_is_judged_by_its_own_code_and_one_that_has_gone_is_not_judged_at_all() {
        let cli = development_cli_requirement("ABCDE12345").unwrap();
        let asker = guest_asker_requirement("development", "ABCDE12345").unwrap();
        let (mut peer, stream) = system_peer();
        let token = audit_token(&stream).unwrap();
        assert!(peer_meets(&token, "identifier \"com.apple.nc\" and anchor apple").unwrap());
        assert!(!peer_meets(&token, &cli).unwrap());
        assert!(!peer_meets(&token, &asker).unwrap());

        let (own, other) = UnixStream::pair().unwrap();
        let built = audit_token(&own).unwrap();
        drop(other);
        assert!(!peer_meets(&built, "anchor apple").unwrap());
        assert!(!peer_meets(&built, &cli).unwrap());
        assert!(!peer_meets(&built, &asker).unwrap());

        peer.child.kill().unwrap();
        peer.child.wait().unwrap();
        assert!(peer_meets(&token, "anchor apple").is_err());
    }

    /// A test binary is signed ad hoc by its linker on Apple silicon, which names no team.
    #[test]
    fn code_signed_ad_hoc_has_no_team() {
        assert_eq!(own_team().unwrap(), None);
    }
}
