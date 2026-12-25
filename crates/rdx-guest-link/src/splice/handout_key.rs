//! The protected relay's handout key on disk (§4 of
//! `docs/superpowers/specs/2026-11-23-guest-route-handout-design.md`): a seed of 64 lowercase
//! hex digits and at most one newline, in a file only its owner may open, read once at start
//! and never shown. Only the public half leaves the machine.
//!
//! A system that cannot say who may open a file (anything but Unix) neither makes nor reads one:
//! the relay runs on Linux, and a rig on a Mac.

use std::{fmt, path::Path};

use crate::route::HandoutKey;

/// Why a handout key file is not made or not read. The key is never part of what is said.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandoutKeyError {
    /// Missing, unreadable, or not a regular file.
    Unreadable,
    /// Its mode gives its group or others any access.
    Shared,
    /// Not exactly 64 lowercase hex digits with at most one newline after them.
    Form,
    /// `--handout-key-new` found something at the path.
    Exists,
    /// `--handout-key-new` could not write the whole file.
    Unwritten,
    /// The system's random source failed.
    Random,
    /// This system cannot say who may open the file.
    Unchecked,
}

impl fmt::Display for HandoutKeyError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        use rdx_words::guest as words;
        out.write_str(match self {
            Self::Unreadable => words::SPLICE_TOOL_HANDOUT_KEY_UNREADABLE,
            Self::Shared => words::SPLICE_TOOL_HANDOUT_KEY_MODE,
            Self::Form => words::SPLICE_TOOL_HANDOUT_KEY_FORM,
            Self::Exists => words::SPLICE_TOOL_HANDOUT_KEY_EXISTS,
            Self::Unwritten => words::SPLICE_TOOL_HANDOUT_KEY_UNWRITTEN,
            Self::Random => words::SPLICE_TOOL_HANDOUT_KEY_RANDOM,
            Self::Unchecked => words::SPLICE_TOOL_HANDOUT_KEY_UNCHECKED,
        })
    }
}

impl std::error::Error for HandoutKeyError {}

/// The key in the seed file at `path`, judged by the opened file itself: a regular file whose
/// mode gives nobody but its owner any access, of at most 4096 bytes in the one form.
pub fn read_handout_key(path: &Path) -> Result<HandoutKey, HandoutKeyError> {
    private::read(path)
}

/// A new key, written to a new file at `path` of mode 600 and synced; nothing at `path` is ever
/// written over.
pub fn new_handout_key(path: &Path) -> Result<HandoutKey, HandoutKeyError> {
    private::create(path)
}

#[cfg(unix)]
mod private {
    use std::{
        fs::{File, OpenOptions},
        io::{ErrorKind, Read, Write},
        os::unix::fs::{OpenOptionsExt, PermissionsExt},
        path::Path,
    };

    use zeroize::Zeroizing;

    use super::HandoutKeyError;
    use crate::route::HandoutKey;

    /// The most of a seed file the relay takes.
    const MOST_BYTES: usize = 4096;
    const SEED_LEN: usize = 32;
    const DIGITS: usize = 2 * SEED_LEN;
    /// Read and write for the owner, nothing for anyone else.
    const OWNER_ONLY: u32 = 0o600;
    const GROUP_AND_OTHERS: u32 = 0o077;
    const HEX: &[u8; 16] = b"0123456789abcdef";

    pub(super) fn read(path: &Path) -> Result<HandoutKey, HandoutKeyError> {
        let mut file = File::open(path).map_err(|_| HandoutKeyError::Unreadable)?;
        // The handle's own status, so the file judged is the file read.
        let status = file.metadata().map_err(|_| HandoutKeyError::Unreadable)?;
        if !status.is_file() {
            return Err(HandoutKeyError::Unreadable);
        }
        if status.permissions().mode() & GROUP_AND_OTHERS != 0 {
            return Err(HandoutKeyError::Shared);
        }
        let mut text = Zeroizing::new([0u8; MOST_BYTES + 1]);
        let length = fill(&mut file, text.as_mut())?;
        if length > MOST_BYTES {
            return Err(HandoutKeyError::Form);
        }
        let seed = seed_of(&text[..length]).ok_or(HandoutKeyError::Form)?;
        Ok(HandoutKey::from_seed(*seed))
    }

    /// Reads into `buffer` until the file ends or the buffer is full: how much was read.
    fn fill(file: &mut File, buffer: &mut [u8]) -> Result<usize, HandoutKeyError> {
        let mut length = 0;
        while length < buffer.len() {
            match file.read(&mut buffer[length..]) {
                Ok(0) => break,
                Ok(read) => length += read,
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(_) => return Err(HandoutKeyError::Unreadable),
            }
        }
        Ok(length)
    }

    fn seed_of(text: &[u8]) -> Option<Zeroizing<[u8; SEED_LEN]>> {
        let digits = text.strip_suffix(b"\n").unwrap_or(text);
        if digits.len() != DIGITS {
            return None;
        }
        let mut seed = Zeroizing::new([0u8; SEED_LEN]);
        for (byte, [high, low]) in seed.iter_mut().zip(digits.as_chunks::<2>().0) {
            *byte = digit(*high)? << 4 | digit(*low)?;
        }
        Some(seed)
    }

    fn digit(byte: u8) -> Option<u8> {
        match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            _ => None,
        }
    }

    pub(super) fn create(path: &Path) -> Result<HandoutKey, HandoutKeyError> {
        let mut seed = Zeroizing::new([0u8; SEED_LEN]);
        getrandom::getrandom(seed.as_mut()).map_err(|_| HandoutKeyError::Random)?;
        let mut text = Zeroizing::new([b'\n'; DIGITS + 1]);
        for ([high, low], byte) in text.as_chunks_mut::<2>().0.iter_mut().zip(seed.iter()) {
            *high = HEX[usize::from(byte >> 4)];
            *low = HEX[usize::from(byte & 0x0f)];
        }
        // A new file, never one already there (a link that leads nowhere included), private
        // from the moment it exists.
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(OWNER_ONLY)
            .open(path)
            .map_err(|error| match error.kind() {
                ErrorKind::AlreadyExists => HandoutKeyError::Exists,
                _ => HandoutKeyError::Unwritten,
            })?;
        if file
            .write_all(text.as_ref())
            .and_then(|()| file.sync_all())
            .is_err()
        {
            // Only the file made here, so that a second run is not refused by a broken one.
            let _ = std::fs::remove_file(path);
            return Err(HandoutKeyError::Unwritten);
        }
        Ok(HandoutKey::from_seed(*seed))
    }
}

/// Without Unix's modes nobody could say who else may read the seed, so there is none.
#[cfg(not(unix))]
mod private {
    use std::path::Path;

    use super::HandoutKeyError;
    use crate::route::HandoutKey;

    pub(super) fn read(_: &Path) -> Result<HandoutKey, HandoutKeyError> {
        Err(HandoutKeyError::Unchecked)
    }

    pub(super) fn create(_: &Path) -> Result<HandoutKey, HandoutKeyError> {
        Err(HandoutKeyError::Unchecked)
    }
}
