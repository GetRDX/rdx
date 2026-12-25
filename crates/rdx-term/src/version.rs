//! Which tmux this is.
//!
//! The served helper admits tmux 3.6 and newer, the same floor as the Node helper.
//! Control-mode flow control and the cursor formats are not read here. They move with
//! pane streaming. A tmux older than 3.6 is refused.

use std::fmt;

use crate::protocol::{has_control, is_canonical_decimal};

/// `tmux -V` output longer than this is not a version.
pub const MAX_VERSION_OUTPUT_BYTES: usize = 64;

/// The oldest tmux the helper serves.
pub const MINIMUM_VERSION: TmuxVersion = TmuxVersion::new(3, 6, None);

/// A tmux release: `3.5a` is major 3, minor 5, patch letter `a`. A prerelease (`next-3.6`,
/// `3.6-rc`) counts as the release it leads to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TmuxVersion {
    pub major: u16,
    pub minor: u16,
    pub patch: Option<char>,
}

impl TmuxVersion {
    pub const fn new(major: u16, minor: u16, patch: Option<char>) -> Self {
        Self {
            major,
            minor,
            patch,
        }
    }
}

impl fmt::Display for TmuxVersion {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}.{}", self.major, self.minor)?;
        match self.patch {
            Some(letter) => write!(formatter, "{letter}"),
            None => Ok(()),
        }
    }
}

/// Reads `tmux -V` output (one trailing newline allowed). `None` when it is not a version
/// this module recognises.
pub fn parse_version_output(output: &[u8]) -> Option<TmuxVersion> {
    let text = std::str::from_utf8(output).ok()?;
    let text = text.strip_suffix('\n').unwrap_or(text);
    if text.len() > MAX_VERSION_OUTPUT_BYTES || has_control(text) {
        return None;
    }
    let release = text.strip_prefix("tmux ")?;
    let release = release.strip_prefix("next-").unwrap_or(release);
    let release = match release.find("-rc") {
        Some(at) if release[at + 3..].bytes().all(|byte| byte.is_ascii_digit()) => &release[..at],
        Some(_) => return None,
        None => release,
    };
    let (major, rest) = release.split_once('.')?;
    let (minor, patch) = match rest.as_bytes().last() {
        Some(letter) if letter.is_ascii_lowercase() => {
            (&rest[..rest.len() - 1], Some(char::from(*letter)))
        }
        _ => (rest, None),
    };
    Some(TmuxVersion::new(decimal(major)?, decimal(minor)?, patch))
}

fn decimal(text: &str) -> Option<u16> {
    is_canonical_decimal(text.as_bytes())
        .then(|| text.parse().ok())
        .flatten()
}

/// The refusal of a tmux older than the floor, or one whose version is not recognised.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionError {
    pub code: &'static str,
    pub message: String,
}

impl fmt::Display for VersionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for VersionError {}

/// `tmux -V` output as the ready frame's `tmux_version` names it: trimmed, nonempty, at most
/// `MAX_VERSION_OUTPUT_BYTES` and free of control characters. `None` otherwise.
pub fn version_label(output: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(output);
    let label = text.trim();
    let is_bounded = !label.is_empty() && label.len() <= MAX_VERSION_OUTPUT_BYTES;
    (is_bounded && !has_control(label)).then(|| label.to_owned())
}

/// The code of every version refusal, as the Node helper names it.
pub const VERSION_UNSUPPORTED_CODE: &str = "tmux_version_unsupported";

/// The version in `output` if it is at least `MINIMUM_VERSION`.
pub fn check_version_output(output: &[u8]) -> Result<TmuxVersion, VersionError> {
    let Some(label) = version_label(output) else {
        return Err(VersionError {
            code: VERSION_UNSUPPORTED_CODE,
            message: "tmux returned an unrecognized version".to_owned(),
        });
    };
    match parse_version_output(output) {
        Some(version) if version >= MINIMUM_VERSION => Ok(version),
        _ => Err(VersionError {
            code: VERSION_UNSUPPORTED_CODE,
            message: format!(
                "tmux {}.{} or newer is required; found {label}",
                MINIMUM_VERSION.major, MINIMUM_VERSION.minor
            ),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn version(major: u16, minor: u16, patch: Option<char>) -> TmuxVersion {
        TmuxVersion::new(major, minor, patch)
    }

    #[test]
    fn version_output_reads_releases_patch_letters_and_prereleases() {
        for (output, expected) in [
            (&b"tmux 3.5a\n"[..], Some(version(3, 5, Some('a')))),
            (b"tmux 3.2", Some(version(3, 2, None))),
            (b"tmux 3.6a", Some(version(3, 6, Some('a')))),
            (b"tmux 10.0", Some(version(10, 0, None))),
            (b"tmux next-3.7", Some(version(3, 7, None))),
            (b"tmux 3.6-rc", Some(version(3, 6, None))),
            (b"tmux 3.6-rc2", Some(version(3, 6, None))),
            (b"tmux 3.05", None),
            (b"tmux 03.5", None),
            (b"tmux 3.5ab", None),
            (b"tmux 3.5A", None),
            (b"tmux 3", None),
            (b"tmux master", None),
            (b"tmux openbsd-7.5", None),
            (b"tmux 3.5a extra", None),
            (b"tmux 3.5a\n\n", None),
            (b"tmux\t3.5a", None),
            (b" tmux 3.5a", None),
            (b"", None),
            (b"\xfftmux 3.5a", None),
        ] {
            assert_eq!(parse_version_output(output), expected, "{output:?}");
        }
    }

    #[test]
    fn version_output_longer_than_its_bound_is_not_a_version() {
        let mut output = b"tmux 3.5a".to_vec();
        output.resize(MAX_VERSION_OUTPUT_BYTES + 1, b'a');
        assert_eq!(parse_version_output(&output), None);
    }

    #[test]
    fn the_floor_admits_3_6_and_refuses_older_or_unrecognised_output() {
        assert_eq!(check_version_output(b"tmux 3.6\n"), Ok(version(3, 6, None)));
        assert_eq!(
            check_version_output(b"tmux 3.6a\n"),
            Ok(version(3, 6, Some('a')))
        );
        for (output, message) in [
            (
                &b"tmux 3.5a\n"[..],
                "tmux 3.6 or newer is required; found tmux 3.5a",
            ),
            (
                b"tmux 3.2\n",
                "tmux 3.6 or newer is required; found tmux 3.2",
            ),
            (
                b"tmux 3.1c\n",
                "tmux 3.6 or newer is required; found tmux 3.1c",
            ),
            (
                b"tmux master\n",
                "tmux 3.6 or newer is required; found tmux master",
            ),
            (b"\n", "tmux returned an unrecognized version"),
            (b"tmux\x1b[31m 3.5", "tmux returned an unrecognized version"),
        ] {
            let refusal = check_version_output(output).unwrap_err();
            assert_eq!(refusal.code, VERSION_UNSUPPORTED_CODE, "{output:?}");
            assert_eq!(refusal.message, message, "{output:?}");
        }
    }

    #[test]
    fn the_ready_frame_names_the_version_as_tmux_printed_it() {
        assert_eq!(version_label(b"tmux 3.5a\n").as_deref(), Some("tmux 3.5a"));
        assert_eq!(version_label(b"\x07").as_deref(), None);
    }
}
