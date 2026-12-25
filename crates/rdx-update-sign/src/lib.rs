//! The publisher's half of `rdx update`'s signatures: the Ed25519 key a channel's manifests are
//! signed with, the detached signature of one manifest, and the check `rdx` makes of it.
//!
//! Formats, which `crates/rdx/src/update/publisher.rs` reads:
//! - a private key file holds the key's PKCS#8 (version 2) document as `ring` makes it, and is a
//!   regular file of its owner's that nobody else may read or write;
//! - a public key file (`crates/rdx-ops/update-keys/<channel>.pub`) holds the 32-byte key as 64
//!   lowercase hexadecimal digits and a newline;
//! - a signature file (`v<…>/manifest.json.sig` beside the manifest it signs) holds the 64-byte
//!   Ed25519 signature over the manifest's exact bytes as 128 lowercase hexadecimal digits and a
//!   newline.
use ring::{
    rand::SystemRandom,
    signature::{Ed25519KeyPair, KeyPair, UnparsedPublicKey, ED25519},
};
use std::{fs, io::Read, path::Path};
use zeroize::Zeroizing;

/// The largest manifest `rdx update` reads (`MAX_MANIFEST_BYTES` of
/// `crates/rdx/src/update/manifest.rs`), so the largest one worth signing.
pub const MAX_MANIFEST_BYTES: u64 = 64 * 1024;
/// A PKCS#8 Ed25519 document is 85 bytes; anything much larger is not one.
const MAX_KEY_FILE_BYTES: u64 = 1024;
const PUBLIC_KEY_BYTES: usize = 32;
const SIGNATURE_BYTES: usize = 64;

/// A channel's signing key. Its bytes are cleared when it is dropped, and nothing prints them.
pub struct PrivateKey(Zeroizing<Vec<u8>>);

impl PrivateKey {
    /// A new key from the system's random source.
    pub fn generate() -> Result<Self, String> {
        let document = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new())
            .map_err(|_| "No key could be made from the system's random source.".to_owned())?;
        Ok(Self(Zeroizing::new(document.as_ref().to_vec())))
    }

    fn pair(&self) -> Result<Ed25519KeyPair, String> {
        Ed25519KeyPair::from_pkcs8(&self.0)
            .map_err(|_| "The key file does not hold an Ed25519 key in PKCS#8.".to_owned())
    }

    /// The public key, as a public key file holds it but without its newline.
    pub fn public_text(&self) -> Result<String, String> {
        Ok(hex(self.pair()?.public_key().as_ref()))
    }

    /// The signature file of `manifest`.
    pub fn sign(&self, manifest: &[u8]) -> Result<String, String> {
        let signature = self.pair()?.sign(manifest);
        Ok(format!("{}\n", hex(signature.as_ref())))
    }

    /// Saves the key at `path`, which must not exist yet: it is made there, readable and
    /// writable by its owner alone, and never written over.
    pub fn save_new(&self, path: &Path) -> Result<(), String> {
        private_file::create(path, &self.0)
    }

    /// The key saved at `path`, which must be a regular file of this account's that nobody else
    /// may read or write.
    pub fn load(path: &Path) -> Result<Self, String> {
        let file = private_file::open(path)?;
        let mut bytes = Zeroizing::new(Vec::new());
        file.take(MAX_KEY_FILE_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| {
                format!("The key file {} cannot be read ({error}).", path.display())
            })?;
        if bytes.len() as u64 > MAX_KEY_FILE_BYTES {
            return Err(format!("{} is too large to be a key file.", path.display()));
        }
        let key = Self(bytes);
        key.pair()?;
        Ok(key)
    }
}

/// Why a signature was not taken.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unverified {
    /// The public key file or the signature file is not one.
    Malformed(String),
    /// Both are well formed, and the signature is not that key's of that manifest.
    NotSigned(String),
}

/// Whether `signature` (a signature file's bytes) is the signature of `manifest` by the key that
/// `public` (a public key file's text) holds.
pub fn verify(public: &str, manifest: &[u8], signature: &[u8]) -> Result<(), Unverified> {
    let malformed = |text: &str| Unverified::Malformed(text.to_owned());
    let public = unhex_line::<PUBLIC_KEY_BYTES>(public.as_bytes()).ok_or_else(|| {
        malformed("The public key file does not hold 64 lowercase hexadecimal digits.")
    })?;
    let signature = unhex_line::<SIGNATURE_BYTES>(signature).ok_or_else(|| {
        malformed("The signature file does not hold 128 lowercase hexadecimal digits.")
    })?;
    UnparsedPublicKey::new(&ED25519, public)
        .verify(manifest, &signature)
        .map_err(|_| {
            Unverified::NotSigned(
                "The signature is not this key's signature of this manifest.".to_owned(),
            )
        })
}

/// Reads at most `limit` bytes of the file at `path`, refusing a larger one.
pub fn read_limited(path: &Path, limit: u64) -> Result<Vec<u8>, String> {
    let file = fs::File::open(path)
        .map_err(|error| format!("{} cannot be opened ({error}).", path.display()))?;
    let mut bytes = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("{} cannot be read ({error}).", path.display()))?;
    if bytes.len() as u64 > limit {
        return Err(format!(
            "{} is larger than the {limit} bytes it may be.",
            path.display()
        ));
    }
    Ok(bytes)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The bytes of `text`: exactly N bytes as lowercase hexadecimal digits, followed by at most
/// one newline.
fn unhex_line<const N: usize>(text: &[u8]) -> Option<[u8; N]> {
    let digits = text.strip_suffix(b"\n").unwrap_or(text);
    if digits.len() != 2 * N {
        return None;
    }
    let value = |digit: u8| match digit {
        b'0'..=b'9' => Some(digit - b'0'),
        b'a'..=b'f' => Some(digit - b'a' + 10),
        _ => None,
    };
    let mut bytes = [0; N];
    let (pairs, _) = digits.as_chunks::<2>();
    for (byte, &[high, low]) in bytes.iter_mut().zip(pairs) {
        *byte = value(high)? << 4 | value(low)?;
    }
    Some(bytes)
}

#[cfg(unix)]
mod private_file {
    use std::{
        fs::{File, OpenOptions},
        io::Write,
        os::unix::fs::{MetadataExt, OpenOptionsExt},
        path::Path,
    };

    pub fn create(path: &Path, bytes: &[u8]) -> Result<(), String> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)
            .map_err(|error| format!("No key was saved at {} ({error}).", path.display()))?;
        file.write_all(bytes)
            .and_then(|()| file.sync_all())
            .map_err(|error| format!("The key at {} was not saved ({error}).", path.display()))
    }

    /// Opens without following a link, then judges what was opened, so the file read is the
    /// file checked.
    pub fn open(path: &Path) -> Result<File, String> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .map_err(|error| {
                format!(
                    "The key file {} cannot be opened as a regular file ({error}).",
                    path.display()
                )
            })?;
        let metadata = file.metadata().map_err(|error| {
            format!("The key file {} cannot be read ({error}).", path.display())
        })?;
        if !metadata.file_type().is_file() {
            return Err(format!(
                "The key file {} is not a regular file.",
                path.display()
            ));
        }
        // SAFETY: geteuid has no preconditions and cannot fail.
        if metadata.uid() != unsafe { libc::geteuid() } {
            return Err(format!(
                "The key file {} is not this account's own.",
                path.display()
            ));
        }
        if metadata.mode() & 0o077 != 0 {
            return Err(format!(
                "The key file {} may be read or written by others (mode {:o}, want 600).",
                path.display(),
                metadata.mode() & 0o777
            ));
        }
        Ok(file)
    }
}

/// The signing key is kept and used only on macOS and Linux, where a file can be shown to be
/// its owner's alone; the publish scripts run there.
#[cfg(not(unix))]
mod private_file {
    use std::{fs::File, path::Path};

    const UNIX_ONLY: &str = "A signing key is kept and used on macOS and Linux only.";

    pub fn create(_path: &Path, _bytes: &[u8]) -> Result<(), String> {
        Err(UNIX_ONLY.into())
    }

    pub fn open(_path: &Path) -> Result<File, String> {
        Err(UNIX_ONLY.into())
    }
}
