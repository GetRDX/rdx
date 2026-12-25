//! Which installed component a pin may replace, by the versions and protocols both name:
//! the rule `ensure` applies on macOS and Linux, and `rdx update` applies to the Windows
//! viewers' older directories.

/// The launch-relevant profile of an installed component, or of the pin it is judged by.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComponentProfile {
    pub version: String,
    pub control_protocol: u8,
    pub session_protocol: u8,
    pub media_abi: Option<u8>,
    pub owner_wire: Option<u8>,
    pub direct_version: Option<u8>,
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
enum PrereleaseId {
    Numeric(u64),
    Alphanumeric(String),
}

/// Semantic-version precedence: a prerelease sorts before its release, and build
/// metadata is not accepted.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct ReleaseVersion {
    core: (u64, u64, u64),
    is_release: bool,
    prerelease: Vec<PrereleaseId>,
}

fn numeric_identifier(part: &str) -> Option<u64> {
    let is_canonical = !part.is_empty()
        && part.bytes().all(|byte| byte.is_ascii_digit())
        && (part == "0" || !part.starts_with('0'));
    is_canonical.then(|| part.parse().ok()).flatten()
}

fn prerelease_identifier(part: &str) -> Option<PrereleaseId> {
    if part.bytes().all(|byte| byte.is_ascii_digit()) {
        return numeric_identifier(part).map(PrereleaseId::Numeric);
    }
    part.bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        .then(|| PrereleaseId::Alphanumeric(part.to_owned()))
}

pub(crate) fn release_version(version: &str) -> Option<ReleaseVersion> {
    let (core, prerelease) = match version.split_once('-') {
        Some((core, prerelease)) => (core, Some(prerelease)),
        None => (version, None),
    };
    let mut parts = core.split('.').map(numeric_identifier);
    let core = (parts.next()??, parts.next()??, parts.next()??);
    if parts.next().is_some() {
        return None;
    }
    let prerelease = match prerelease {
        Some(text) => text
            .split('.')
            .map(prerelease_identifier)
            .collect::<Option<Vec<_>>>()?,
        None => Vec::new(),
    };
    Some(ReleaseVersion {
        core,
        is_release: prerelease.is_empty(),
        prerelease,
    })
}

/// An upgrade may replace only a strictly older component: nothing about it may be
/// newer than the pin, and at least one version or protocol must be older.
pub fn replaceable(installed: &ComponentProfile, pin: &ComponentProfile) -> bool {
    let Some((current, pinned)) = versions(installed, pin) else {
        return false;
    };
    let older_or_equal = current <= pinned
        && installed.control_protocol <= pin.control_protocol
        && installed.session_protocol <= pin.session_protocol
        && installed.media_abi <= pin.media_abi
        && installed.owner_wire <= pin.owner_wire
        && installed.direct_version <= pin.direct_version;
    older_or_equal && !is_same_build_line(installed, pin)
}

/// Whether `installed` has exactly the pin's version and protocols.
pub fn is_same_build_line(installed: &ComponentProfile, pin: &ComponentProfile) -> bool {
    versions(installed, pin).is_some_and(|(current, pinned)| current == pinned)
        && installed.control_protocol == pin.control_protocol
        && installed.session_protocol == pin.session_protocol
        && installed.media_abi == pin.media_abi
        && installed.owner_wire == pin.owner_wire
        && installed.direct_version == pin.direct_version
}

/// Both release versions, where both are well formed and the installed component is the
/// pin's kind: it has exactly the versions the pin has (a media ABI, or an owner wire and a
/// direct version).
fn versions(
    installed: &ComponentProfile,
    pin: &ComponentProfile,
) -> Option<(ReleaseVersion, ReleaseVersion)> {
    let is_same_kind = installed.media_abi.is_some() == pin.media_abi.is_some()
        && installed.owner_wire.is_some() == pin.owner_wire.is_some()
        && installed.direct_version.is_some() == pin.direct_version.is_some();
    if !is_same_kind {
        return None;
    }
    Some((
        release_version(&installed.version)?,
        release_version(&pin.version)?,
    ))
}
