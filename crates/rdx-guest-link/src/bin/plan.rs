//! The development plan issuer. `--generate-key` makes the issuer's key pair: the private key
//! goes to a new file only its owner may read, and the public key is printed as the
//! `RDX_GUEST_PLAN_KEY` value a build compiles in, so that build accepts plans this key signs.
//! Without it, the tool signs one plan with a private key made that way, into a file only its
//! owner may read; with `--bundle`, it writes a plan bundle instead, the plan with a fresh usage
//! key, for links that carry tickets.
//!
//! `fetch` (a build with the `billing` feature) asks billing's `issue-plan` for a plan: it makes
//! the usage key here, sends only its public half with the owner's access token, read from
//! `--token-file` or `RDX_GUEST_TOKEN` and never from the command line, and writes the plan
//! bundle to a new file only its owner may read. The private half never leaves this computer.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, SystemTime};

use ed25519_dalek::SigningKey;
use rdx_guest_link::{bundle, sign};
use rdx_words::guest as words;
use zeroize::Zeroizing;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("fetch") {
        return fetch::run(&args[1..]);
    }
    let Some(key_path) = flag(&args, "--key") else {
        return usage();
    };
    if args.iter().any(|arg| arg == "--generate-key") {
        return generate(&key_path);
    }
    let (Some(end), Some(out)) = (flag(&args, "--end"), flag(&args, "--out")) else {
        return usage();
    };
    let Ok(secs) = end.parse::<u64>() else {
        return usage();
    };
    let Ok(bytes) = std::fs::read(&key_path).map(Zeroizing::new) else {
        eprintln!("{}", words::PLAN_TOOL_KEY_UNREADABLE);
        return ExitCode::FAILURE;
    };
    let Ok(seed) = <[u8; 32]>::try_from(bytes.as_slice()).map(Zeroizing::new) else {
        eprintln!("{}", words::PLAN_TOOL_KEY_SIZE);
        return ExitCode::FAILURE;
    };
    let key = SigningKey::from_bytes(&seed);
    let mut holder = [0u8; 16];
    if getrandom::getrandom(&mut holder).is_err() {
        eprintln!("{}", words::PLAN_TOOL_RANDOM);
        return ExitCode::FAILURE;
    }
    let Some(end) = SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(secs)) else {
        return usage();
    };
    let Ok(file) = sign(end, &holder, &key) else {
        eprintln!("{}", words::NO_PLAN_CHANNEL);
        return ExitCode::FAILURE;
    };
    if args.iter().any(|arg| arg == "--bundle") {
        return write_bundle(&out, &file);
    }
    if write_plan(&out, &file).is_err() {
        eprintln!("{}", words::PLAN_TOOL_PLAN_UNWRITTEN);
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

/// `plan` with a fresh usage key, in a new file only its owner may read.
fn write_bundle(out: &str, plan: &[u8]) -> ExitCode {
    let Some(seed) = new_seed() else {
        eprintln!("{}", words::PLAN_TOOL_RANDOM);
        return ExitCode::FAILURE;
    };
    match write_private(out, &bundle(plan, &seed)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(sentence) => {
            eprintln!("{sentence}");
            ExitCode::FAILURE
        }
    }
}

/// 32 bytes from the system's random source.
fn new_seed() -> Option<Zeroizing<[u8; 32]>> {
    let mut seed = Zeroizing::new([0u8; 32]);
    getrandom::getrandom(seed.as_mut()).ok()?;
    Some(seed)
}

/// Writes `bytes` to a new file at `path`, readable only by its owner, which appears there
/// only once it is whole.
fn write_private(path: &str, bytes: &[u8]) -> Result<(), &'static str> {
    let path = Path::new(path);
    if is_taken(path) {
        return Err(words::PLAN_TOOL_BUNDLE_EXISTS);
    }
    let mut partial = Partial::create(path).map_err(|_| words::PLAN_TOOL_BUNDLE_UNWRITTEN)?;
    partial
        .write(bytes)
        .map_err(|_| words::PLAN_TOOL_BUNDLE_UNWRITTEN)?;
    partial.place(path)
}

/// Whether anything is at `path`, a link that leads nowhere included.
fn is_taken(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

/// A new file beside the one it becomes, readable only by its owner, under a name of its own.
/// It is put in place only once it is whole and only where nothing is yet, and removed when
/// dropped: a run that fails leaves nothing behind, one that is killed at most this file, and
/// nothing another program put at the path is ever removed or written over.
struct Partial {
    path: PathBuf,
    file: std::fs::File,
}

impl Partial {
    fn create(beside: &Path) -> std::io::Result<Self> {
        let name = beside.file_name().ok_or(std::io::ErrorKind::InvalidInput)?;
        let mut nonce = [0u8; 8];
        getrandom::getrandom(&mut nonce).map_err(std::io::Error::other)?;
        let hex: String = nonce.iter().map(|byte| format!("{byte:02x}")).collect();
        let mut partial = std::ffi::OsString::from(".");
        partial.push(name);
        partial.push(format!(".{hex}.partial"));
        let path = beside.with_file_name(partial);
        let file = private_file(&path)?;
        Ok(Self { path, file })
    }

    fn write(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        self.file.write_all(bytes)?;
        self.file.sync_all()
    }

    /// Gives the whole file the name `path`, which a hard link refuses where anything is.
    fn place(self, path: &Path) -> Result<(), &'static str> {
        match std::fs::hard_link(&self.path, path) {
            Ok(()) => {
                #[cfg(windows)]
                eprintln!("{}", words::PLAN_TOOL_BUNDLE_WINDOWS);
                Ok(())
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                Err(words::PLAN_TOOL_BUNDLE_EXISTS)
            }
            Err(_) => Err(words::PLAN_TOOL_BUNDLE_UNWRITTEN),
        }
    }
}

impl Drop for Partial {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn generate(key_path: &str) -> ExitCode {
    let Some(seed) = new_seed() else {
        eprintln!("{}", words::PLAN_TOOL_RANDOM);
        return ExitCode::FAILURE;
    };
    let Ok(mut file) = private_file(Path::new(key_path)) else {
        eprintln!("{}", words::PLAN_TOOL_KEY_EXISTS);
        return ExitCode::FAILURE;
    };
    if file.write_all(seed.as_slice()).is_err() || file.sync_all().is_err() {
        eprintln!("{}", words::PLAN_TOOL_KEY_UNWRITTEN);
        return ExitCode::FAILURE;
    }
    let public = SigningKey::from_bytes(&seed).verifying_key().to_bytes();
    let hex: String = public.iter().map(|byte| format!("{byte:02x}")).collect();
    println!("RDX_GUEST_PLAN_KEY={hex}");
    ExitCode::SUCCESS
}

/// A new file, never an existing one, readable and writable only by its owner from the start.
/// Windows has no such mode here: the file takes its folder's permissions.
fn private_file(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

/// Writes the plan into a new file readable and writable only by its owner, in place of any
/// file already there: anything that can read a plan can ask a host for a link with it, and a
/// file written over would keep its mode and anything already holding it open.
fn write_plan(path: &str, plan: &[u8]) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
        _ => (),
    }
    let mut file = private_file(Path::new(path))?;
    file.write_all(plan)?;
    file.sync_all()
}

fn flag(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|arg| arg == name)
        .and_then(|index| args.get(index + 1))
        .cloned()
}

fn usage() -> ExitCode {
    eprintln!("{}", words::PLAN_TOOL_USAGE);
    ExitCode::from(2)
}

#[cfg(feature = "billing")]
mod fetch {
    use std::io::Read;
    use std::process::ExitCode;

    use rdx_guest_link::{bundle, issue_plan, IssueError, UsageKey};
    use rdx_words::guest as words;
    use zeroize::Zeroizing;

    use super::{flag, is_taken, new_seed, usage, Partial};

    /// The most of a token file that is read.
    const TOKEN_LIMIT: u64 = 16 * 1024;

    pub(super) fn run(args: &[String]) -> ExitCode {
        let (Some(issuer), Some(out)) = (flag(args, "--issuer"), flag(args, "--out")) else {
            return usage();
        };
        let Some(token) = token(flag(args, "--token-file")) else {
            eprintln!("{}", words::PLAN_TOOL_TOKEN);
            return ExitCode::FAILURE;
        };
        let Some(seed) = new_seed() else {
            eprintln!("{}", words::PLAN_TOOL_RANDOM);
            return ExitCode::FAILURE;
        };
        let out = std::path::Path::new(&out);
        // Nothing is asked for a path that already holds something, and the bundle is written
        // beside it first, so a plan is never issued to a file that cannot be made.
        if is_taken(out) {
            eprintln!("{}", words::PLAN_TOOL_BUNDLE_EXISTS);
            return ExitCode::FAILURE;
        }
        let Ok(mut partial) = Partial::create(out) else {
            eprintln!("{}", words::PLAN_TOOL_BUNDLE_UNWRITTEN);
            return ExitCode::FAILURE;
        };
        let issued = issue_plan(&issuer, &token, &UsageKey::from_seed(&seed), None);
        let written = issued.map_err(|error| said(&error)).and_then(|issued| {
            partial
                .write(&bundle(&issued.plan, &seed))
                .map_err(|_| words::PLAN_TOOL_BUNDLE_UNWRITTEN.to_owned())?;
            partial.place(out).map_err(str::to_owned)?;
            Ok(issued.kind.unwrap_or("guest"))
        });
        match written {
            Ok(kind) => {
                println!("{}", words::plan_tool_fetched(kind));
                ExitCode::SUCCESS
            }
            Err(sentence) => {
                eprintln!("{sentence}");
                ExitCode::FAILURE
            }
        }
    }

    fn said(error: &IssueError) -> String {
        match error {
            IssueError::Address => words::PLAN_TOOL_ISSUER_ADDRESS.to_owned(),
            IssueError::Failed => words::PLAN_TOOL_ISSUE_FAILED.to_owned(),
            IssueError::Refused(code) => words::plan_tool_refused(code),
        }
    }

    /// The token from its file, its first line, or from `RDX_GUEST_TOKEN`.
    fn token(file: Option<String>) -> Option<Zeroizing<String>> {
        let token = match file {
            None => Zeroizing::new(
                Zeroizing::new(std::env::var("RDX_GUEST_TOKEN").ok()?)
                    .trim()
                    .to_owned(),
            ),
            Some(path) => {
                let mut text = Zeroizing::new(String::new());
                std::fs::File::open(path)
                    .ok()?
                    .take(TOKEN_LIMIT)
                    .read_to_string(&mut text)
                    .ok()?;
                Zeroizing::new(text.lines().next().unwrap_or_default().trim().to_owned())
            }
        };
        (!token.is_empty()).then_some(token)
    }
}

#[cfg(not(feature = "billing"))]
mod fetch {
    use std::process::ExitCode;

    pub(super) fn run(_: &[String]) -> ExitCode {
        eprintln!("{}", rdx_words::guest::PLAN_TOOL_NO_FETCH);
        ExitCode::FAILURE
    }
}
