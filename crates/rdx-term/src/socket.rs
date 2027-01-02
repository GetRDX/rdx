//! Finds the user's default tmux server and proves it is theirs: a Unix socket owned by this
//! user, not reachable by every user, in a private directory of theirs, unchanged while it
//! was read. Ported from `resolveDefaultTmuxServer`, `inspectTmuxServerIdentity` and
//! `inspectOwnedTmuxSocket` (`tmuxRpcV2.ts`, `registry.ts`).

use std::fs::{self, File, Metadata};
use std::io::Read;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::Path;
use std::time::UNIX_EPOCH;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;

use crate::error::HelperError;
use crate::protocol::limits::MAX_PATH_BYTES;
use crate::server::{is_identifier, ServerIdentity, LIFETIME_OPTION, NONCE_OPTION};
use crate::tmux::Tmux;

const IDENTITY_ATTEMPTS: usize = 3;
const PRIVATE_DIRECTORY_MODE: u32 = 0o700;
const PERMISSION_BITS: u32 = 0o777;
const OTHER_BITS: u32 = 0o007;
/// What tmux prints when there is no default server to talk to.
const ABSENT_SERVER_DIAGNOSTICS: [&str; 4] = [
    "no server running",
    "error connecting",
    "failed to connect",
    "server exited unexpectedly",
];

/// The socket of a server, as the file system shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SocketFile {
    path: String,
    device: u64,
    inode: u64,
    generation: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedServer {
    pub identity: ServerIdentity,
    pub pid: Option<String>,
}

const SERVER_HEADER_PREFIX: &str = "RDX_TERM_SERVER\t";

pub fn resolve_default_server(tmux: &Tmux) -> Result<Option<ResolvedServer>, HelperError> {
    let output = tmux.on_default_server(&["display-message", "-p", "#{socket_path}"])?;
    if !output.success {
        let diagnostic = String::from_utf8_lossy(&output.stderr).to_lowercase();
        if ABSENT_SERVER_DIAGNOSTICS
            .iter()
            .any(|phrase| diagnostic.contains(phrase))
        {
            return Ok(None);
        }
        return Err(HelperError::new(
            "default_server_query_failed",
            "tmux could not locate its default server",
        ));
    }
    let path = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    inspect_server(tmux, &path).map(Some)
}

pub fn same_server(left: Option<&ServerIdentity>, right: Option<&ServerIdentity>) -> bool {
    left == right
}

pub fn socket_matches(identity: &ServerIdentity) -> bool {
    inspect_socket(&identity.path).is_ok_and(|socket| {
        socket.path == identity.path
            && socket.device == identity.device
            && socket.inode == identity.inode
            && socket.generation == identity.generation
    })
}

pub fn server_header_format() -> String {
    format!(
        "{SERVER_HEADER_PREFIX}#{{socket_path}}\t#{{pid}}\t#{{{LIFETIME_OPTION}}}\t#{{{NONCE_OPTION}}}"
    )
}

pub fn verify_server_header(
    line: &[u8],
    expected: &ServerIdentity,
    expected_pid: Option<&str>,
) -> bool {
    let Ok(text) = std::str::from_utf8(line) else {
        return false;
    };
    let Some(rest) = text.strip_prefix(SERVER_HEADER_PREFIX) else {
        return false;
    };
    let mut parts = rest.split('\t');
    let (Some(path), Some(pid), Some(lifetime), Some(nonce), None) = (
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
    ) else {
        return false;
    };
    let path_matches =
        path == expected.path || canonical(path).is_ok_and(|resolved| resolved == expected.path);
    if !path_matches || lifetime != expected.lifetime || nonce != expected.nonce {
        return false;
    }
    if !is_pid(pid) {
        return false;
    }
    expected_pid.is_none_or(|known| known == pid)
}

pub fn verify_known_server(
    tmux: &Tmux,
    identity: &ServerIdentity,
    expected_pid: Option<&str>,
) -> Result<bool, HelperError> {
    if !socket_matches(identity) {
        return Ok(false);
    }
    let header = server_header_format();
    let output = tmux.on_socket(&identity.path, &["display-message", "-p", &header], true)?;
    if !output.success {
        return Ok(false);
    }
    let mut lines = output
        .stdout
        .split(|&byte| byte == b'\n')
        .filter(|line| !line.is_empty());
    let Some(first) = lines.next() else {
        return Ok(false);
    };
    if lines.next().is_some() {
        return Ok(false);
    }
    if !verify_server_header(first, identity, expected_pid) {
        return Ok(false);
    }
    Ok(socket_matches(identity))
}

fn is_pid(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit())
}

fn inspect_server(tmux: &Tmux, path: &str) -> Result<ResolvedServer, HelperError> {
    for _ in 0..IDENTITY_ATTEMPTS {
        let socket = inspect_socket(path)?;
        let (lifetime, nonce, pid) = install_server_values(tmux, &socket.path)?;
        if inspect_socket(path)? != socket {
            continue;
        }
        return Ok(ResolvedServer {
            identity: ServerIdentity {
                path: socket.path,
                device: socket.device,
                inode: socket.inode,
                generation: socket.generation,
                lifetime,
                nonce,
            },
            pid,
        });
    }
    Err(HelperError::new(
        "server_changed",
        "The default tmux socket changed while validating its server lifetime",
    ))
}

fn install_server_values(
    tmux: &Tmux,
    socket: &str,
) -> Result<(String, String, Option<String>), HelperError> {
    let lifetime_candidate = random_identifier()?;
    let nonce_candidate = random_identifier()?;
    let output = tmux.on_socket(
        socket,
        &[
            "set-option",
            "-gq",
            "-o",
            LIFETIME_OPTION,
            &lifetime_candidate,
            ";",
            "set-option",
            "-gq",
            "-o",
            NONCE_OPTION,
            &nonce_candidate,
            ";",
            "show-options",
            "-gv",
            LIFETIME_OPTION,
            ";",
            "show-options",
            "-gv",
            NONCE_OPTION,
            ";",
            "display-message",
            "-p",
            "#{pid}",
        ],
        false,
    )?;
    let text = String::from_utf8_lossy(&output.stdout);
    let mut values = text.trim().split('\n');
    let lifetime = values.next().unwrap_or_default();
    let nonce = values.next().unwrap_or_default();
    let pid = values.next();
    if values.next().is_some() || !is_identifier(lifetime) {
        return Err(HelperError::fatal(
            "server_lifetime_invalid",
            "The default tmux server lifetime discriminator is invalid",
        ));
    }
    if !is_identifier(nonce) {
        return Err(HelperError::fatal(
            "server_nonce_invalid",
            "The default tmux server nonce is invalid",
        ));
    }
    let pid = match pid {
        Some(value) if is_pid(value) => Some(value.to_owned()),
        Some(_) => {
            return Err(HelperError::fatal(
                "server_lifetime_invalid",
                "The default tmux server lifetime discriminator is invalid",
            ))
        }
        None => None,
    };
    Ok((lifetime.to_owned(), nonce.to_owned(), pid))
}

/// 256 random bits in unpadded base64url.
pub fn random_identifier() -> Result<String, HelperError> {
    let mut bytes = [0_u8; 32];
    File::open("/dev/urandom")
        .and_then(|mut source| source.read_exact(&mut bytes))
        .map_err(|_| HelperError::fatal("random_unavailable", "No random source is available"))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

fn unsafe_socket(message: &str) -> HelperError {
    HelperError::new("unsafe_tmux_socket", message)
}

fn changed() -> HelperError {
    unsafe_socket("The tmux socket identity changed during inspection")
}

fn inspect_socket(path: &str) -> Result<SocketFile, HelperError> {
    check_safe_path(path)?;
    let configured = owned_socket(path, "The tmux socket is not a direct Unix socket")?;
    let resolved_path = canonical(path)?;
    let resolved = owned_socket(
        &resolved_path,
        "The tmux socket identity changed during inspection",
    )?;
    if resolved.device != configured.device || resolved.inode != configured.inode {
        return Err(changed());
    }
    check_private_parent(&resolved_path)?;
    let last = owned_socket(
        &resolved_path,
        "The tmux socket identity changed during inspection",
    )?;
    if last != resolved || resolved.generation != configured.generation {
        return Err(changed());
    }
    Ok(last)
}

/// An absolute path of at most `MAX_PATH_BYTES` without C0 controls or DEL.
fn check_safe_path(path: &str) -> Result<(), HelperError> {
    let has_control = path
        .chars()
        .any(|character| character <= '\u{1f}' || character == '\u{7f}');
    if !path.starts_with('/') || path.len() > MAX_PATH_BYTES || has_control {
        return Err(unsafe_socket("The tmux socket path is invalid"));
    }
    Ok(())
}

fn canonical(path: &str) -> Result<String, HelperError> {
    let resolved = fs::canonicalize(path).map_err(|_| changed())?;
    let resolved = resolved
        .to_str()
        .ok_or_else(|| unsafe_socket("The tmux socket path is invalid"))?;
    check_safe_path(resolved)?;
    Ok(resolved.to_owned())
}

/// The socket at `path` itself (no symlink), owned by this user and not open to everyone.
fn owned_socket(path: &str, not_socket: &str) -> Result<SocketFile, HelperError> {
    let metadata = fs::symlink_metadata(path).map_err(|_| unsafe_socket(not_socket))?;
    let file_type = metadata.file_type();
    if file_type.is_symlink() || !file_type.is_socket() {
        return Err(unsafe_socket(not_socket));
    }
    check_owner(
        &metadata,
        "The tmux socket is not owned by the current user",
    )?;
    if metadata.mode() & OTHER_BITS != 0 {
        return Err(unsafe_socket("The tmux socket is accessible to every user"));
    }
    Ok(SocketFile {
        path: path.to_owned(),
        device: metadata.dev(),
        inode: metadata.ino(),
        generation: generation(&metadata)?,
    })
}

fn check_private_parent(socket_path: &str) -> Result<(), HelperError> {
    let not_private = || unsafe_socket("The tmux socket parent is not private");
    let parent = Path::new(socket_path).parent().ok_or_else(not_private)?;
    let parent = canonical(parent.to_str().ok_or_else(not_private)?)?;
    let metadata = fs::symlink_metadata(&parent).map_err(|_| not_private())?;
    let is_private = metadata.file_type().is_dir()
        && metadata.mode() & PERMISSION_BITS == PRIVATE_DIRECTORY_MODE;
    if !is_private {
        return Err(not_private());
    }
    check_owner(
        &metadata,
        "The tmux socket parent is not owned by the current user",
    )
}

fn check_owner(metadata: &Metadata, message: &str) -> Result<(), HelperError> {
    // SAFETY: getuid has no preconditions and cannot fail.
    let user = unsafe { libc::getuid() };
    if metadata.uid() != user {
        return Err(HelperError::new("wrong_owner", message));
    }
    Ok(())
}

/// The socket's creation time in nanoseconds, or its change time where the file system
/// keeps no birth time, in decimal.
fn generation(metadata: &Metadata) -> Result<String, HelperError> {
    let birth = metadata
        .created()
        .ok()
        .and_then(|created| created.duration_since(UNIX_EPOCH).ok())
        .map(|since| since.as_nanos())
        .filter(|&nanos| nanos > 0);
    let change = || {
        let seconds = u128::try_from(metadata.ctime()).ok()?;
        let nanos = u128::try_from(metadata.ctime_nsec()).ok()?;
        Some(seconds * 1_000_000_000 + nanos).filter(|&total| total > 0)
    };
    birth
        .or_else(change)
        .map(|nanos| nanos.to_string())
        .ok_or_else(|| unsafe_socket("The tmux socket creation generation is invalid"))
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;
    use std::os::unix::net::UnixListener;

    use super::*;

    #[test]
    fn verify_server_header_accepts_symlinked_parent_alias_and_rejects_other_paths() {
        let base = std::env::temp_dir().join(format!(
            "rdx-term-sock-test-{}-{}",
            std::process::id(),
            random_identifier().unwrap()
        ));
        let real_dir = base.join("real");
        let alias_dir = base.join("alias");
        fs::create_dir_all(&real_dir).unwrap();
        symlink(&real_dir, &alias_dir).unwrap();
        let real_socket = real_dir.join("default");
        let _listener = UnixListener::bind(&real_socket).unwrap();
        let canonical_socket = fs::canonicalize(&real_socket).unwrap();
        let alias_socket = alias_dir.join("default");

        let identity = ServerIdentity {
            path: canonical_socket.to_str().unwrap().to_owned(),
            device: 1,
            inode: 2,
            generation: "3".to_owned(),
            lifetime: "A".repeat(43),
            nonce: "B".repeat(43),
        };

        let alias_line = format!(
            "{SERVER_HEADER_PREFIX}{}\t4242\t{}\t{}",
            alias_socket.display(),
            identity.lifetime,
            identity.nonce
        );
        assert!(verify_server_header(
            alias_line.as_bytes(),
            &identity,
            Some("4242")
        ));

        let wrong_line = format!(
            "{SERVER_HEADER_PREFIX}{}/other\t4242\t{}\t{}",
            real_dir.display(),
            identity.lifetime,
            identity.nonce
        );
        assert!(!verify_server_header(
            wrong_line.as_bytes(),
            &identity,
            Some("4242")
        ));

        let _ = fs::remove_dir_all(&base);
    }
}
