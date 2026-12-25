//! Verification boundary for a pinned Windows component archive: the RDX app's.

use crate::component_version::ComponentProfile;
use flate2::bufread::GzDecoder;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    io::{self, Cursor, Read},
};

const BLOCK: usize = 512;
const MAX_COMPRESSED_BYTES: u64 = 512 * 1024 * 1024;
const MAX_EXPANDED_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const MAX_ENTRIES: u32 = 100_000;
const MAX_FILE_BYTES: u64 = 1024 * 1024 * 1024;
const MAX_PATH_BYTES: u32 = 255;
const MAX_DEPTH: u16 = 32;
const MAX_MANIFEST_BYTES: u64 = 4096;
const PE_PREFIX_BYTES: usize = 1024 * 1024 + 26;
const REPARSE_POINT: u32 = 0x400;

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

/// Which Windows component a pin is for, with the versions only its manifest names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ComponentKind {
    /// The RDX app: one executable that speaks the owner's wire and Direct media.
    App { owner_wire: u8, direct_version: u8 },
}

/// Every field comes from the trusted CLI build or a verified release catalog.
pub(crate) struct ComponentPin<'a> {
    pub channel: &'a str,
    pub version: &'a str,
    pub control_protocol: u8,
    pub session_protocol: u8,
    pub kind: ComponentKind,
    pub compressed_bytes: u64,
    pub archive_sha256: &'a str,
    pub tree_sha256: &'a str,
    pub max_expanded_bytes: u64,
    pub max_entries: u32,
    pub max_file_bytes: u64,
    pub max_path_bytes: u32,
    pub max_depth: u16,
}

pub(crate) struct VerifiedArchive {
    pub root_name: &'static str,
}

/// The RDX app's manifest (`scripts/package_windows_app.mjs`): no media library, so no
/// `media_abi`, and the owner's wire and the Direct version in its place.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AppManifest {
    component: String,
    version: String,
    channel: String,
    architecture: String,
    control_protocol: u8,
    owner_wire: u8,
    session_protocol: u8,
    direct_version: u8,
}

#[derive(Serialize)]
#[serde(untagged)]
enum TreeRow {
    Directory((String, &'static str)),
    File((String, &'static str, u64, String)),
}

impl TreeRow {
    fn path(&self) -> &str {
        match self {
            Self::Directory((path, _)) | Self::File((path, _, _, _)) => path,
        }
    }
}

fn exact_digest(actual: &[u8], expected: &str) -> io::Result<()> {
    if expected.len() != 64
        || !expected.bytes().all(|byte| byte.is_ascii_hexdigit())
        || hex_digest(actual) != expected.to_ascii_lowercase()
    {
        return Err(invalid("Windows component archive digest mismatch"));
    }
    Ok(())
}

fn hex_digest(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The archive's root and the executable under it that is launched, for the pin's component
/// and channel: the names `scripts/package_windows_app.mjs` stages.
pub(crate) fn names(pin: &ComponentPin<'_>) -> io::Result<(&'static str, &'static str)> {
    match (pin.kind, pin.channel) {
        (ComponentKind::App { .. }, "development") => {
            Ok(("rdx-app-development-win32-x64", "rdx-app-windows.exe"))
        }
        (ComponentKind::App { .. }, "release") => Ok(("rdx-app-win32-x64", "rdx-app-windows.exe")),
        _ => Err(invalid("unsupported Windows component channel")),
    }
}

/// The manifest's place within an installed component's directory: beside the app's one
/// executable.
fn manifest_in(kind: ComponentKind) -> &'static str {
    match kind {
        ComponentKind::App { .. } => "rdx-component.json",
    }
}

/// The versions a pin names, as an installed component's manifest names them.
pub(crate) fn pin_profile(pin: &ComponentPin<'_>) -> ComponentProfile {
    let ComponentKind::App {
        owner_wire,
        direct_version,
    } = pin.kind;
    ComponentProfile {
        version: pin.version.to_owned(),
        control_protocol: pin.control_protocol,
        session_protocol: pin.session_protocol,
        media_abi: None,
        owner_wire: Some(owner_wire),
        direct_version: Some(direct_version),
    }
}

/// The versions the manifest in the installed directory `dir` names, where it is a manifest
/// of a component of `kind`, of `channel` and for x86_64.
pub(crate) fn installed_profile(
    dir: &std::path::Path,
    kind: ComponentKind,
    channel: &str,
) -> io::Result<ComponentProfile> {
    let mut bytes = Vec::new();
    std::fs::File::open(dir.join(manifest_in(kind)))?
        .take(MAX_MANIFEST_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(invalid("Windows component manifest is too large"));
    }
    let malformed = |_| invalid("invalid Windows component manifest");
    let (header, profile) = match kind {
        ComponentKind::App { .. } => {
            let manifest: AppManifest = serde_json::from_slice(&bytes).map_err(malformed)?;
            let header = (
                manifest.component == "app",
                manifest.channel,
                manifest.architecture,
            );
            let profile = ComponentProfile {
                version: manifest.version,
                control_protocol: manifest.control_protocol,
                session_protocol: manifest.session_protocol,
                media_abi: None,
                owner_wire: Some(manifest.owner_wire),
                direct_version: Some(manifest.direct_version),
            };
            (header, profile)
        }
    };
    let (is_kind, manifest_channel, architecture) = header;
    if !is_kind || manifest_channel != channel || architecture != "x86_64" {
        return Err(invalid("Windows component manifest is another component's"));
    }
    Ok(profile)
}

/// Whether the versions only one kind of component names are the ones this CLI speaks.
fn speaks_this_build(kind: ComponentKind) -> bool {
    match kind {
        ComponentKind::App {
            owner_wire,
            direct_version,
        } => {
            owner_wire == rdx_control::client_owner::wire::PROTOCOL
                && direct_version == crate::component::APP_DIRECT_VERSION
        }
    }
}

pub(crate) fn pin_bounds(pin: &ComponentPin<'_>) -> io::Result<()> {
    if pin.version.is_empty()
        || pin.version.len() > 128
        || pin.control_protocol != rdx_control::viewer::CONTROL_PROTOCOL
        || pin.session_protocol != rdx_control::SESSION_PROTOCOL
        || !speaks_this_build(pin.kind)
        || pin.compressed_bytes == 0
        || pin.compressed_bytes > MAX_COMPRESSED_BYTES
        || pin.max_expanded_bytes == 0
        || pin.max_expanded_bytes > MAX_EXPANDED_BYTES
        || pin.max_entries == 0
        || pin.max_entries > MAX_ENTRIES
        || pin.max_file_bytes == 0
        || pin.max_file_bytes > MAX_FILE_BYTES
        || pin.max_path_bytes == 0
        || pin.max_path_bytes > MAX_PATH_BYTES
        || pin.max_depth == 0
        || pin.max_depth > MAX_DEPTH
        || ![pin.archive_sha256, pin.tree_sha256]
            .into_iter()
            .all(|digest| digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit()))
    {
        return Err(invalid("invalid Windows component archive pin"));
    }
    Ok(())
}

fn octal(field: &[u8]) -> io::Result<u64> {
    let end = field
        .iter()
        .position(|byte| *byte == 0 || *byte == b' ')
        .unwrap_or(field.len());
    if end == 0
        || !field[..end].iter().all(|byte| (b'0'..=b'7').contains(byte))
        || !field[end..].iter().all(|byte| *byte == 0 || *byte == b' ')
    {
        return Err(invalid("invalid Windows component tar number"));
    }
    field[..end].iter().try_fold(0u64, |value, byte| {
        value
            .checked_mul(8)
            .and_then(|value| value.checked_add(u64::from(byte - b'0')))
            .ok_or_else(|| invalid("Windows component tar number overflows"))
    })
}

fn tar_text(field: &[u8]) -> io::Result<&str> {
    let end = field
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(field.len());
    if !field[..end].iter().all(|byte| (0x20..=0x7e).contains(byte))
        || !field[end..].iter().all(|byte| *byte == 0)
    {
        return Err(invalid("invalid Windows component tar path"));
    }
    std::str::from_utf8(&field[..end]).map_err(|_| invalid("invalid Windows component tar path"))
}

fn normalized_path(
    header: &[u8; BLOCK],
    directory: bool,
    pin: &ComponentPin<'_>,
) -> io::Result<String> {
    let name = tar_text(&header[..100])?;
    let prefix = tar_text(&header[345..500])?;
    if name.is_empty()
        || (directory != name.ends_with('/'))
        || name.starts_with('/')
        || prefix.starts_with('/')
        || prefix.ends_with('/')
    {
        return Err(invalid("invalid Windows component archive path"));
    }
    let raw = if prefix.is_empty() {
        name.to_owned()
    } else {
        format!("{prefix}/{name}")
    };
    let path = raw.strip_suffix('/').unwrap_or(&raw);
    if path.len() > pin.max_path_bytes as usize
        || path.bytes().any(|byte| {
            !(byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'.' | b'_' | b'-'))
        })
    {
        return Err(invalid("unsafe Windows component archive path"));
    }
    let parts: Vec<_> = path.split('/').collect();
    if parts.len() > pin.max_depth as usize
        || parts.iter().any(|part| {
            part.is_empty()
                || *part == "."
                || *part == ".."
                || part.ends_with('.')
                || windows_device_name(part)
        })
    {
        return Err(invalid("unsafe Windows component archive path"));
    }
    Ok(path.to_owned())
}

fn windows_device_name(segment: &str) -> bool {
    let stem = segment.split('.').next().unwrap_or("");
    let upper = stem.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON" | "CONIN$" | "CONOUT$" | "PRN" | "AUX" | "NUL" | "CLOCK$"
    ) || (upper.len() == 4
        && (upper.starts_with("COM") || upper.starts_with("LPT"))
        && upper.as_bytes()[3].is_ascii_digit())
}

fn checked_header(header: &[u8; BLOCK], pin: &ComponentPin<'_>) -> io::Result<(String, bool, u64)> {
    if &header[257..263] != b"ustar\0" || &header[263..265] != b"00" {
        return Err(invalid("unsupported Windows component tar format"));
    }
    let expected = octal(&header[148..156])?;
    let checksum = header
        .iter()
        .enumerate()
        .map(|(index, byte)| {
            if (148..156).contains(&index) {
                u64::from(b' ')
            } else {
                u64::from(*byte)
            }
        })
        .sum::<u64>();
    if expected != checksum {
        return Err(invalid("Windows component tar header checksum mismatch"));
    }
    let directory = match header[156] {
        b'5' => true,
        b'0' => false,
        _ => {
            return Err(invalid(
                "Windows component archive contains a link or extension",
            ))
        }
    };
    let size = octal(&header[124..136])?;
    let mode = octal(&header[100..108])?;
    let path = normalized_path(header, directory, pin)?;
    let expected_mode = if directory || path.to_ascii_lowercase().ends_with(".exe") {
        0o755
    } else {
        0o644
    };
    if directory && size != 0
        || mode != expected_mode
        || octal(&header[108..116])? != 0
        || octal(&header[116..124])? != 0
        || octal(&header[136..148])? != 0
        || header[157..257].iter().any(|byte| *byte != 0)
        || header[265..345].iter().any(|byte| *byte != 0)
        || header[500..].iter().any(|byte| *byte != 0)
    {
        return Err(invalid("noncanonical Windows component tar header"));
    }
    Ok((path, directory, size))
}

fn take_bytes<R: Read>(
    reader: &mut R,
    count: usize,
    expanded: &mut u64,
    limit: u64,
) -> io::Result<Vec<u8>> {
    *expanded = expanded
        .checked_add(count as u64)
        .filter(|value| *value <= limit)
        .ok_or_else(|| invalid("Windows component archive exceeds expanded bound"))?;
    let mut bytes = vec![0; count];
    reader.read_exact(&mut bytes)?;
    Ok(bytes)
}

fn pe_x64(prefix: &[u8], file_size: u64) -> io::Result<()> {
    if file_size < 0x100 || prefix.len() < 64 || &prefix[..2] != b"MZ" {
        return Err(invalid("Windows component executable is not x64 PE"));
    }
    let offset = u32::from_le_bytes(prefix[0x3c..0x40].try_into().unwrap()) as usize;
    if !(64..=1024 * 1024).contains(&offset) || offset + 26 > prefix.len() {
        return Err(invalid("invalid Windows component PE header offset"));
    }
    let pe = &prefix[offset..offset + 26];
    if &pe[..4] != b"PE\0\0"
        || u16::from_le_bytes(pe[4..6].try_into().unwrap()) != 0x8664
        || u16::from_le_bytes(pe[24..26].try_into().unwrap()) != 0x20b
        || u16::from_le_bytes(pe[22..24].try_into().unwrap()) & 0x2000 != 0
    {
        return Err(invalid("Windows component executable is not x64 PE"));
    }
    Ok(())
}

fn verify_manifest(bytes: &[u8], pin: &ComponentPin<'_>) -> io::Result<()> {
    let malformed = |_| invalid("invalid Windows component manifest");
    let compatible = match pin.kind {
        ComponentKind::App {
            owner_wire,
            direct_version,
        } => {
            let manifest: AppManifest = serde_json::from_slice(bytes).map_err(malformed)?;
            manifest.component == "app"
                && manifest.version == pin.version
                && manifest.channel == pin.channel
                && manifest.architecture == "x86_64"
                && manifest.control_protocol == pin.control_protocol
                && manifest.session_protocol == pin.session_protocol
                && manifest.owner_wire == owner_wire
                && manifest.direct_version == direct_version
        }
    };
    if !compatible {
        return Err(invalid("incompatible Windows component manifest"));
    }
    Ok(())
}

fn installer_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let name = lower.rsplit('/').next().unwrap_or("");
    matches!(name, "setup.exe" | "update.exe" | "uninstall.exe")
        || [".msi", ".msix", ".appx", ".msixbundle", ".appxbundle"]
            .iter()
            .any(|extension| name.ends_with(extension))
}

/// Checks an archive against an external pin. It does not extract or install files.
pub(crate) fn verify_archive(
    archive: &[u8],
    pin: &ComponentPin<'_>,
) -> io::Result<VerifiedArchive> {
    pin_bounds(pin)?;
    let (root, executable) = names(pin)?;
    let manifest_path = format!("{root}/{}", manifest_in(pin.kind));
    let executable_path = format!("{root}/{executable}");
    if archive.len() as u64 != pin.compressed_bytes {
        return Err(invalid("Windows component compressed size mismatch"));
    }
    exact_digest(&Sha256::digest(archive), pin.archive_sha256)?;

    let mut reader = GzDecoder::new(Cursor::new(archive));
    let mut expanded = 0u64;
    let mut entries = Vec::new();
    let mut seen = HashMap::new();
    let mut required = [false, false];
    loop {
        let block = take_bytes(&mut reader, BLOCK, &mut expanded, pin.max_expanded_bytes)?;
        let header: [u8; BLOCK] = block.try_into().unwrap();
        if header.iter().all(|byte| *byte == 0) {
            let second = take_bytes(&mut reader, BLOCK, &mut expanded, pin.max_expanded_bytes)?;
            if second.iter().any(|byte| *byte != 0) {
                return Err(invalid("invalid Windows component tar terminator"));
            }
            let mut trailing = [0u8; 1];
            if reader.read(&mut trailing)? != 0
                || reader.into_inner().position() != archive.len() as u64
            {
                return Err(invalid("Windows component archive contains trailing data"));
            }
            break;
        }
        if entries.len() >= pin.max_entries as usize {
            return Err(invalid("Windows component archive has too many entries"));
        }
        let (path, directory, size) = checked_header(&header, pin)?;
        if entries.is_empty() && (path != root || !directory)
            || !path.starts_with(root)
            || (path.len() > root.len() && !path[root.len()..].starts_with('/'))
            || installer_path(&path)
            || !directory && (size == 0 || size > pin.max_file_bytes)
        {
            return Err(invalid("invalid Windows component archive member"));
        }
        let folded = path.to_ascii_lowercase();
        if seen.contains_key(&folded) {
            return Err(invalid("duplicate Windows component archive path"));
        }
        if let Some((parent, _)) = path.rsplit_once('/') {
            if seen.get(&parent.to_ascii_lowercase()) != Some(&true) {
                return Err(invalid("Windows component archive directory is missing"));
            }
        }
        seen.insert(folded, directory);

        let mut hash = Sha256::new();
        let mut special = Vec::new();
        let is_manifest = path == manifest_path;
        let is_executable = path == executable_path;
        if !directory {
            if is_manifest && size > MAX_MANIFEST_BYTES {
                return Err(invalid("Windows component manifest exceeds its limit"));
            }
            expanded = expanded
                .checked_add(size)
                .filter(|value| *value <= pin.max_expanded_bytes)
                .ok_or_else(|| invalid("Windows component archive exceeds expanded bound"))?;
            let mut remaining = size;
            let mut buffer = [0u8; 64 * 1024];
            while remaining != 0 {
                let count = remaining.min(buffer.len() as u64) as usize;
                reader.read_exact(&mut buffer[..count])?;
                hash.update(&buffer[..count]);
                if is_manifest || is_executable {
                    let keep = (PE_PREFIX_BYTES.saturating_sub(special.len())).min(count);
                    special.extend_from_slice(&buffer[..keep]);
                }
                remaining -= count as u64;
            }
            let padding = (BLOCK as u64 - size % BLOCK as u64) % BLOCK as u64;
            if take_bytes(
                &mut reader,
                padding as usize,
                &mut expanded,
                pin.max_expanded_bytes,
            )?
            .iter()
            .any(|byte| *byte != 0)
            {
                return Err(invalid("Windows component tar padding is not zero"));
            }
        }
        if is_manifest || is_executable {
            if directory {
                return Err(invalid("Windows component required file is a directory"));
            }
            if is_manifest {
                verify_manifest(&special, pin)?;
                required[0] = true;
            }
            if is_executable {
                pe_x64(&special, size)?;
                required[1] = true;
            }
        }
        entries.push(if directory {
            TreeRow::Directory((path, "directory"))
        } else {
            TreeRow::File((path, "file", size, hex_digest(&hash.finalize())))
        });
    }
    if !required.into_iter().all(|present| present) {
        return Err(invalid(
            "Windows component archive is missing a required file",
        ));
    }
    entries.sort_by(|left, right| left.path().as_bytes().cmp(right.path().as_bytes()));
    let tree_hash = Sha256::digest(serde_json::to_vec(&entries)?);
    exact_digest(&tree_hash, pin.tree_sha256)?;
    Ok(VerifiedArchive { root_name: root })
}

pub(crate) fn fixture_tree(stage_parent: &std::path::Path, root_name: &str) -> io::Result<String> {
    fixture_tree_at(stage_parent, root_name, root_name)
}

/// Hashes the tree under `dir` with rows named after the archive's `root_name`.
pub(crate) fn fixture_tree_at(
    stage_parent: &std::path::Path,
    dir: &str,
    root_name: &str,
) -> io::Result<String> {
    use std::{fs, os::windows::fs::MetadataExt};

    let mut pending = vec![root_name.to_owned()];
    let mut rows = Vec::new();
    while let Some(path) = pending.pop() {
        let on_disk = format!("{dir}{}", &path[root_name.len()..]);
        let location = stage_parent.join(on_disk.replace('/', "\\"));
        let metadata = fs::symlink_metadata(&location)?;
        if metadata.file_attributes() & REPARSE_POINT != 0 {
            return Err(invalid(
                "Windows component fixture contains a reparse point",
            ));
        }
        if metadata.is_dir() {
            for child in fs::read_dir(&location)? {
                let child = child?;
                let name = child
                    .file_name()
                    .into_string()
                    .map_err(|_| invalid("Windows component fixture has an invalid name"))?;
                pending.push(format!("{path}/{name}"));
            }
            rows.push(TreeRow::Directory((path, "directory")));
        } else if metadata.is_file() {
            let mut file = fs::File::open(&location)?;
            let mut hash = Sha256::new();
            let mut buffer = [0u8; 64 * 1024];
            loop {
                let count = file.read(&mut buffer)?;
                if count == 0 {
                    break;
                }
                hash.update(&buffer[..count]);
            }
            rows.push(TreeRow::File((
                path,
                "file",
                metadata.len(),
                hex_digest(&hash.finalize()),
            )));
        } else {
            return Err(invalid("Windows component fixture has an invalid member"));
        }
    }
    rows.sort_by(|left, right| left.path().as_bytes().cmp(right.path().as_bytes()));
    Ok(hex_digest(&Sha256::digest(serde_json::to_vec(&rows)?)))
}

#[cfg(test)]
pub(crate) fn extract_fixture(
    archive: &[u8],
    pin: &ComponentPin<'_>,
    stage_parent: &std::path::Path,
) -> io::Result<std::path::PathBuf> {
    use std::fs::OpenOptions;
    extract_fixture_with(
        archive,
        pin,
        stage_parent,
        |path| std::fs::create_dir(path),
        |path| OpenOptions::new().write(true).create_new(true).open(path),
    )
}

pub(crate) fn extract_fixture_with(
    archive: &[u8],
    pin: &ComponentPin<'_>,
    stage_parent: &std::path::Path,
    mut create_directory: impl FnMut(&std::path::Path) -> io::Result<()>,
    mut create_file: impl FnMut(&std::path::Path) -> io::Result<std::fs::File>,
) -> io::Result<std::path::PathBuf> {
    use std::{fs, io::Write, os::windows::fs::MetadataExt};

    let verified = verify_archive(archive, pin)?;
    let parent = fs::symlink_metadata(stage_parent)?;
    if !parent.is_dir() || parent.file_attributes() & REPARSE_POINT != 0 {
        return Err(invalid(
            "Windows component fixture parent is not a directory",
        ));
    }
    let root = stage_parent.join(verified.root_name);
    let mut reader = GzDecoder::new(Cursor::new(archive));
    loop {
        let mut header = [0u8; BLOCK];
        reader.read_exact(&mut header)?;
        if header.iter().all(|byte| *byte == 0) {
            break;
        }
        let (path, directory, size) = checked_header(&header, pin)?;
        let destination = stage_parent.join(path.replace('/', "\\"));
        if directory {
            create_directory(&destination)?;
            continue;
        }
        let mut file = create_file(&destination)?;
        let mut remaining = size;
        let mut buffer = [0u8; 64 * 1024];
        while remaining != 0 {
            let count = remaining.min(buffer.len() as u64) as usize;
            reader.read_exact(&mut buffer[..count])?;
            file.write_all(&buffer[..count])?;
            remaining -= count as u64;
        }
        file.sync_all()?;
        drop(file);
        let padding = (BLOCK as u64 - size % BLOCK as u64) % BLOCK as u64;
        let mut padding_bytes = [0u8; BLOCK];
        reader.read_exact(&mut padding_bytes[..padding as usize])?;
    }
    if fixture_tree(stage_parent, verified.root_name)? != pin.tree_sha256.to_ascii_lowercase() {
        return Err(invalid("Windows component fixture tree digest mismatch"));
    }
    Ok(root)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{write::GzEncoder, Compression};
    use std::{
        fs,
        io::Write,
        path::PathBuf,
        time::{SystemTime, UNIX_EPOCH},
    };

    struct OwnedStage(PathBuf);

    impl OwnedStage {
        fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "rdx-viewer-extract-fixture-{}-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            fs::write(
                path.join(".rdx-fixture-owned"),
                b"rdx-viewer-extract-fixture",
            )
            .unwrap();
            Self(path)
        }

        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl Drop for OwnedStage {
        fn drop(&mut self) {
            use std::os::windows::fs::MetadataExt;

            if fs::symlink_metadata(&self.0).is_ok_and(|metadata| {
                metadata.is_dir() && metadata.file_attributes() & REPARSE_POINT == 0
            }) && fs::read(self.0.join(".rdx-fixture-owned")).ok().as_deref()
                == Some(b"rdx-viewer-extract-fixture")
            {
                fs::remove_dir_all(&self.0).unwrap();
            }
        }
    }

    #[derive(Clone)]
    struct Entry {
        path: String,
        kind: u8,
        data: Vec<u8>,
    }

    fn entry(path: impl Into<String>, kind: u8, data: impl Into<Vec<u8>>) -> Entry {
        Entry {
            path: path.into(),
            kind,
            data: data.into(),
        }
    }

    fn fake_pe() -> Vec<u8> {
        let mut bytes = vec![0; 512];
        bytes[..2].copy_from_slice(b"MZ");
        bytes[0x3c..0x40].copy_from_slice(&128u32.to_le_bytes());
        bytes[128..132].copy_from_slice(b"PE\0\0");
        bytes[132..134].copy_from_slice(&0x8664u16.to_le_bytes());
        bytes[152..154].copy_from_slice(&0x20bu16.to_le_bytes());
        bytes
    }

    fn manifest(version: &str) -> Vec<u8> {
        let mut manifest = app_manifest();
        manifest["version"] = serde_json::json!(version);
        serde_json::to_vec(&manifest).unwrap()
    }

    const ROOT_NAME: &str = APP_ROOT;

    fn installed_name(archive_hash: &str) -> String {
        format!("{ROOT_NAME}-{archive_hash}")
    }

    fn fixture() -> Vec<Entry> {
        fixture_version("1.2.3")
    }

    /// The app's archive as the packager makes it: one root, the executable and the manifest.
    fn fixture_version(version: &str) -> Vec<Entry> {
        vec![
            entry(ROOT_NAME, b'5', []),
            entry(format!("{ROOT_NAME}/rdx-app-windows.exe"), b'0', fake_pe()),
            entry(
                format!("{ROOT_NAME}/rdx-component.json"),
                b'0',
                manifest(version),
            ),
        ]
    }

    fn write_octal(block: &mut [u8], value: u64) {
        let digits = format!("{value:o}");
        let digit_width = block.len() - 1;
        block[..digit_width].fill(b'0');
        let offset = digit_width - digits.len();
        block[offset..offset + digits.len()].copy_from_slice(digits.as_bytes());
    }

    fn tar_bytes(entries: &[Entry]) -> Vec<u8> {
        let mut tar = Vec::new();
        for entry in entries {
            let mut header = [0u8; BLOCK];
            let name = if entry.kind == b'5' {
                format!("{}/", entry.path)
            } else {
                entry.path.clone()
            };
            header[..name.len()].copy_from_slice(name.as_bytes());
            let mode = if entry.kind == b'5' || entry.path.ends_with(".exe") {
                0o755
            } else {
                0o644
            };
            write_octal(&mut header[100..108], mode);
            write_octal(&mut header[108..116], 0);
            write_octal(&mut header[116..124], 0);
            write_octal(&mut header[124..136], entry.data.len() as u64);
            write_octal(&mut header[136..148], 0);
            header[148..156].fill(b' ');
            header[156] = entry.kind;
            header[257..262].copy_from_slice(b"ustar");
            header[263..265].copy_from_slice(b"00");
            let checksum = header.iter().map(|byte| u64::from(*byte)).sum();
            write_octal(&mut header[148..156], checksum);
            tar.extend_from_slice(&header);
            tar.extend_from_slice(&entry.data);
            tar.resize(tar.len().div_ceil(BLOCK) * BLOCK, 0);
        }
        tar.resize(tar.len() + 2 * BLOCK, 0);
        tar
    }

    fn gzip(tar: &[u8]) -> Vec<u8> {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(tar).unwrap();
        encoder.finish().unwrap()
    }

    fn tree_digest(entries: &[Entry]) -> String {
        let mut rows: Vec<_> = entries
            .iter()
            .map(|entry| {
                if entry.kind == b'5' {
                    serde_json::json!([entry.path, "directory"])
                } else {
                    serde_json::json!([
                        entry.path,
                        "file",
                        entry.data.len(),
                        hex_digest(&Sha256::digest(&entry.data))
                    ])
                }
            })
            .collect();
        rows.sort_by(|left, right| left[0].as_str().cmp(&right[0].as_str()));
        hex_digest(&Sha256::digest(serde_json::to_vec(&rows).unwrap()))
    }

    fn pin<'a>(archive: &[u8], archive_hash: &'a str, tree_hash: &'a str) -> ComponentPin<'a> {
        pin_version("1.2.3", archive, archive_hash, tree_hash)
    }

    fn pin_version<'a>(
        version: &'a str,
        archive: &[u8],
        archive_hash: &'a str,
        tree_hash: &'a str,
    ) -> ComponentPin<'a> {
        ComponentPin {
            channel: "development",
            version,
            control_protocol: 5,
            session_protocol: 4,
            kind: ComponentKind::App {
                owner_wire: 2,
                direct_version: 2,
            },
            compressed_bytes: archive.len() as u64,
            archive_sha256: archive_hash,
            tree_sha256: tree_hash,
            max_expanded_bytes: 1024 * 1024,
            max_entries: 20,
            max_file_bytes: 4096,
            max_path_bytes: 255,
            max_depth: 8,
        }
    }

    fn assert_rejected(entries: &[Entry]) {
        let archive = gzip(&tar_bytes(entries));
        let archive_hash = hex_digest(&Sha256::digest(&archive));
        let tree_hash = tree_digest(entries);
        assert!(verify_archive(&archive, &pin(&archive, &archive_hash, &tree_hash)).is_err());
    }

    #[test]
    fn accepts_exact_pinned_archive() {
        let entries = fixture();
        let archive = gzip(&tar_bytes(&entries));
        let archive_hash = hex_digest(&Sha256::digest(&archive));
        let tree_hash = tree_digest(&entries);
        let verified = verify_archive(&archive, &pin(&archive, &archive_hash, &tree_hash)).unwrap();
        assert_eq!(verified.root_name, ROOT_NAME);
    }

    #[test]
    fn extracts_only_exact_pinned_archive_to_fresh_fixture_stage() {
        let entries = fixture();
        let archive = gzip(&tar_bytes(&entries));
        let archive_hash = hex_digest(&Sha256::digest(&archive));
        let tree_hash = tree_digest(&entries);
        let stage = OwnedStage::new();
        let root = extract_fixture(
            &archive,
            &pin(&archive, &archive_hash, &tree_hash),
            stage.path(),
        )
        .unwrap();
        assert_eq!(root.file_name().unwrap(), ROOT_NAME);
        assert_eq!(
            fs::read(root.join("rdx-component.json")).unwrap(),
            entries[2].data
        );
        assert_eq!(fixture_tree(stage.path(), ROOT_NAME).unwrap(), tree_hash);
        fs::write(root.join("injected.txt"), b"extra").unwrap();
        assert_ne!(fixture_tree(stage.path(), ROOT_NAME).unwrap(), tree_hash);
    }

    #[test]
    fn fixture_extraction_rejects_unpinned_and_existing_destinations_without_overwrite() {
        let entries = fixture();
        let archive = gzip(&tar_bytes(&entries));
        let archive_hash = hex_digest(&Sha256::digest(&archive));
        let tree_hash = tree_digest(&entries);
        let stage = OwnedStage::new();
        let wrong_hash = "0".repeat(64);
        assert!(extract_fixture(
            &archive,
            &pin(&archive, &wrong_hash, &tree_hash),
            stage.path()
        )
        .is_err());
        let root = stage.path().join(ROOT_NAME);
        assert!(!root.exists());
        fs::create_dir(&root).unwrap();
        let sentinel = root.join("sentinel.txt");
        fs::write(&sentinel, b"keep").unwrap();
        assert!(extract_fixture(
            &archive,
            &pin(&archive, &archive_hash, &tree_hash),
            stage.path()
        )
        .is_err());
        assert_eq!(fs::read(sentinel).unwrap(), b"keep");
    }

    #[test]
    fn ntfs_first_install_reuse_and_occupied_destination() {
        let entries = fixture();
        let archive = gzip(&tar_bytes(&entries));
        let archive_hash = hex_digest(&Sha256::digest(&archive));
        let tree_hash = tree_digest(&entries);
        let trusted = pin(&archive, &archive_hash, &tree_hash);
        let stage = OwnedStage::new();
        let components = stage.path().join("components");
        let wrong_hash = "0".repeat(64);
        assert!(crate::windows_component_publish::publish_at(
            &archive,
            &pin(&archive, &wrong_hash, &tree_hash),
            &components,
            1,
        )
        .is_err());
        assert!(!components.exists());

        let installed =
            crate::windows_component_publish::publish_at(&archive, &trusted, &components, 1)
                .unwrap();
        assert_eq!(
            fs::read(installed.join("rdx-component.json")).unwrap(),
            entries[2].data
        );
        assert_eq!(
            crate::windows_component_publish::publish_at(&archive, &trusted, &components, 1,)
                .unwrap(),
            installed
        );
        fs::write(installed.join("sentinel.txt"), b"keep").unwrap();
        assert!(
            crate::windows_component_publish::publish_at(&archive, &trusted, &components, 1,)
                .is_err()
        );
        assert_eq!(fs::read(installed.join("sentinel.txt")).unwrap(), b"keep");
    }

    #[test]
    fn pinned_offline_install_reuses_cache_and_rejects_changed_executable() {
        let entries = fixture();
        let archive = gzip(&tar_bytes(&entries));
        let archive_hash = hex_digest(&Sha256::digest(&archive));
        let tree_hash = tree_digest(&entries);
        let trusted = pin(&archive, &archive_hash, &tree_hash);
        let stage = OwnedStage::new();
        let components = stage.path().join("components");
        let executable =
            crate::windows_component_fetch::ensure_pinned_at(&trusted, &components, 1, &archive)
                .unwrap();
        assert_eq!(fs::read(&executable).unwrap(), entries[1].data);
        fs::remove_dir_all(executable.parent().unwrap()).unwrap();
        let restored =
            crate::windows_component_fetch::ensure_pinned_at(&trusted, &components, 1, b"offline")
                .unwrap();
        assert_eq!(restored, executable);
        fs::write(&restored, b"changed").unwrap();
        assert!(crate::windows_component_fetch::ensure_pinned_at(
            &trusted,
            &components,
            1,
            &archive,
        )
        .is_err());
    }

    /// The names in each `.retired-` folder of `components`, where a repair keeps the entries
    /// it replaced, and whether a repair left a stage behind.
    fn left_by_repairs(components: &std::path::Path) -> (Vec<Vec<String>>, bool) {
        let mut retired = Vec::new();
        let mut is_stage_left = false;
        for entry in fs::read_dir(components).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name().to_string_lossy().into_owned();
            is_stage_left |= name.starts_with(".stage-");
            if name.starts_with(".retired-") {
                let mut names: Vec<_> = fs::read_dir(entry.path())
                    .unwrap()
                    .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                    .collect();
                names.sort();
                retired.push(names);
            }
        }
        (retired, is_stage_left)
    }

    /// A repair puts the pinned tree in place of the installed one, the pinned tree itself
    /// included, and keeps every entry it replaced in a `.retired-` folder; a damaged tree is
    /// replaced the same way. It changes nothing while anything but the app that asked runs from
    /// the tree, nor where it has neither a source nor the archive in the cache.
    #[test]
    fn a_repair_replaces_the_installed_tree_and_keeps_what_it_replaced() {
        let entries = fixture();
        let archive = gzip(&tar_bytes(&entries));
        let archive_hash = hex_digest(&Sha256::digest(&archive));
        let tree_hash = tree_digest(&entries);
        let trusted = pin(&archive, &archive_hash, &tree_hash);
        let stage = OwnedStage::new();
        let components = stage.path().join("components");
        let from_source = || Ok(archive.clone());
        let installed =
            crate::windows_component_publish::publish_at(&archive, &trusted, &components, 1)
                .unwrap();
        let program = installed.join("rdx-app-windows.exe");
        let repaired = crate::windows_app_install::repair_at(
            &trusted,
            &components,
            1,
            Some(from_source),
            &mut |_| Ok(false),
            &mut |_| Ok(false),
        );
        assert_eq!(repaired.unwrap(), program);
        let existing = || crate::windows_component_publish::existing_at(&trusted, &components, 1);
        assert_eq!(existing().unwrap().as_deref(), Some(installed.as_path()));
        let pinned_names = vec![
            "rdx-app-windows.exe".to_owned(),
            "rdx-component.json".to_owned(),
        ];
        assert_eq!(
            left_by_repairs(&components),
            (vec![pinned_names.clone()], false)
        );

        fs::write(&program, b"changed").unwrap();
        fs::write(installed.join("extra.txt"), b"added").unwrap();
        assert!(existing().is_err());
        let in_use = crate::windows_app_install::repair_at(
            &trusted,
            &components,
            1,
            Some(from_source),
            &mut |path| Ok(path == installed.as_path()),
            &mut |_| Ok(false),
        );
        let refusal = in_use.unwrap_err().to_string();
        assert!(refusal.contains("is running"), "{refusal}");
        assert_eq!(fs::read(&program).unwrap(), b"changed");
        assert_eq!(
            left_by_repairs(&components),
            (vec![pinned_names.clone()], false)
        );

        let cache = components.join(format!("archive-{archive_hash}.tar.gz"));
        fs::remove_file(&cache).unwrap();
        let without_source = crate::windows_app_install::repair_at(
            &trusted,
            &components,
            1,
            None::<fn() -> io::Result<Vec<u8>>>,
            &mut |_| Ok(false),
            &mut |_| Ok(false),
        );
        assert_eq!(without_source.unwrap_err().kind(), io::ErrorKind::NotFound);
        assert_eq!(fs::read(&program).unwrap(), b"changed");

        crate::windows_app_install::repair_at(
            &trusted,
            &components,
            1,
            Some(from_source),
            &mut |_| Ok(false),
            &mut |_| Ok(false),
        )
        .unwrap();
        assert_eq!(existing().unwrap().as_deref(), Some(installed.as_path()));
        assert!(!installed.join("extra.txt").exists());
        // The `.retired-` folder of the first repair, which nothing runs from, was removed
        // before this one kept what it replaced: repairs do not pile up copies of the app.
        let mut damaged_names = pinned_names;
        damaged_names.insert(0, "extra.txt".to_owned());
        assert_eq!(left_by_repairs(&components), (vec![damaged_names], false));
    }

    /// A repair whose new tree fails its last check, once every entry was moved, puts every
    /// entry back where it was: the installed tree as it was, no stage and no `.retired-`
    /// folder left. The tree is made to fail by a file added to the stage while the repair
    /// looks whether the app runs, as anything that changed it meanwhile would.
    #[test]
    fn a_repair_whose_new_tree_fails_its_last_check_puts_everything_back() {
        let entries = fixture();
        let archive = gzip(&tar_bytes(&entries));
        let archive_hash = hex_digest(&Sha256::digest(&archive));
        let tree_hash = tree_digest(&entries);
        let trusted = pin(&archive, &archive_hash, &tree_hash);
        let stage = OwnedStage::new();
        let components = stage.path().join("components");
        let installed =
            crate::windows_component_publish::publish_at(&archive, &trusted, &components, 1)
                .unwrap();
        let program = installed.join("rdx-app-windows.exe");
        fs::write(&program, b"damaged").unwrap();
        let names = |folder: &std::path::Path| {
            let mut names: Vec<_> = fs::read_dir(folder)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        };
        let before = names(&installed);
        let mut is_tampered = false;
        let refused = crate::windows_app_install::repair_at(
            &trusted,
            &components,
            1,
            Some(|| Ok(archive.clone())),
            &mut |path| {
                if path == installed.as_path() {
                    for entry in fs::read_dir(&components)? {
                        let entry = entry?;
                        if entry.file_name().to_string_lossy().starts_with(".stage-") {
                            fs::write(entry.path().join(ROOT_NAME).join("extra.txt"), b"x")?;
                            is_tampered = true;
                        }
                    }
                }
                Ok(false)
            },
            &mut |_| Ok(false),
        );
        assert!(is_tampered, "the repair's stage was not found");
        assert!(refused.is_err(), "a tree that failed its check was kept");
        assert_eq!(names(&installed), before);
        assert_eq!(fs::read(&program).unwrap(), b"damaged");
        assert_eq!(left_by_repairs(&components), (Vec::new(), false));
    }

    /// The app that asked for a repair runs from the tree being repaired, with its current
    /// directory in it, which Windows will not let be moved: the repair moves its program and
    /// every file beside it aside, puts the fresh tree in their place and leaves it running. A
    /// second repair it asks for leaves the `.retired-` folder it runs from as it is, since that
    /// folder is judged by the look that passes over nothing (here a stand-in that finds the
    /// running program in the first repair's folder), not the one that passes over the app.
    #[test]
    fn a_repair_goes_on_while_the_app_that_asked_runs_from_the_tree() {
        let system = std::env::var_os("SystemRoot").expect("SystemRoot is set");
        let program = fs::read(PathBuf::from(system).join(r"System32\PING.EXE")).unwrap();
        let mut entries = fixture();
        entries[1].data = program;
        let archive = gzip(&tar_bytes(&entries));
        let archive_hash = hex_digest(&Sha256::digest(&archive));
        let tree_hash = tree_digest(&entries);
        let mut trusted = pin(&archive, &archive_hash, &tree_hash);
        trusted.max_file_bytes = 1024 * 1024;
        let stage = OwnedStage::new();
        let components = stage.path().join("components");
        let installed =
            crate::windows_component_publish::publish_at(&archive, &trusted, &components, 1)
                .unwrap();
        let mut asking = std::process::Command::new(installed.join("rdx-app-windows.exe"))
            .args(["-n", "30", "127.0.0.1"])
            .current_dir(&installed)
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let asking_ran = asking.try_wait().unwrap().is_none();
        // A file the running app may still open, named to come before its program, which
        // Windows will not let be deleted while it runs.
        fs::write(installed.join("app-resource.dat"), b"in use").unwrap();
        let repair = |is_retired_in_use: &mut dyn FnMut(&std::path::Path) -> io::Result<bool>| {
            crate::windows_app_install::repair_at(
                &trusted,
                &components,
                1,
                Some(|| Ok(archive.clone())),
                &mut |_| Ok(false),
                is_retired_in_use,
            )
        };
        let repaired = repair(&mut |_| Ok(false));
        let asking_runs = asking.try_wait().unwrap().is_none();
        let retired_by_first: Vec<PathBuf> = fs::read_dir(&components)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with(".retired-")
            })
            .collect();
        let repaired_again = repair(&mut |path| {
            Ok(retired_by_first.iter().any(|first| first == path) && asking.try_wait()?.is_none())
        });
        let asking_still_runs = asking.try_wait().unwrap().is_none();
        asking.kill().unwrap();
        asking.wait().unwrap();
        assert!(asking_ran, "the fixture program exited at launch");
        repaired.unwrap();
        repaired_again.unwrap();
        assert!(asking_runs, "the app that asked did not go on running");
        assert!(
            asking_still_runs,
            "the app that asked ended in the second repair"
        );
        assert_eq!(
            crate::windows_component_publish::existing_at(&trusted, &components, 1)
                .unwrap()
                .as_deref(),
            Some(installed.as_path())
        );
        let pinned_names = vec![
            "rdx-app-windows.exe".to_owned(),
            "rdx-component.json".to_owned(),
        ];
        let mut asked_from = pinned_names.clone();
        asked_from.insert(0, "app-resource.dat".to_owned());
        let (mut retired, is_stage_left) = left_by_repairs(&components);
        retired.sort();
        assert_eq!(retired, vec![asked_from, pinned_names]);
        assert!(!is_stage_left, "a repair left its stage");
    }

    /// Runs the acquisition with `check` between its steps; returns what it gave and the
    /// stages it reported.
    fn acquire(
        trusted: &ComponentPin<'_>,
        components: &std::path::Path,
        archive: &[u8],
        check: &mut dyn FnMut() -> io::Result<()>,
    ) -> (io::Result<PathBuf>, Vec<crate::component::InstallStage>) {
        let mut stages = Vec::new();
        let installed = crate::windows_component_fetch::ensure_at(
            trusted,
            components,
            1,
            |_| Ok(archive.to_vec()),
            check,
            &mut |stage| stages.push(stage),
        );
        (installed, stages)
    }

    #[test]
    fn an_install_reports_each_stage_as_it_begins_and_an_installed_component_reports_none() {
        use crate::component::InstallStage::{Downloading, Extracting, Publishing, Verifying};
        let entries = fixture();
        let archive = gzip(&tar_bytes(&entries));
        let archive_hash = hex_digest(&Sha256::digest(&archive));
        let tree_hash = tree_digest(&entries);
        let trusted = pin(&archive, &archive_hash, &tree_hash);
        let stage = OwnedStage::new();
        let components = stage.path().join("components");
        let run = || acquire(&trusted, &components, &archive, &mut || Ok(()));
        // Nothing is cached yet, so the archive is fetched and checked before it is unpacked.
        let (installed, stages) = run();
        let fetched = [Verifying, Downloading, Verifying, Extracting, Publishing];
        assert_eq!(stages, fetched);
        // The tree is in place: it is only verified.
        assert_eq!(run().1, []);
        fs::remove_dir_all(installed.unwrap().parent().unwrap()).unwrap();
        assert_eq!(run().1, [Verifying, Extracting, Publishing]);
    }

    #[test]
    fn a_cancel_between_the_stages_ends_the_install_before_anything_is_published() {
        use crate::component::InstallStage::{Downloading, Verifying};
        let entries = fixture();
        let archive = gzip(&tar_bytes(&entries));
        let archive_hash = hex_digest(&Sha256::digest(&archive));
        let tree_hash = tree_digest(&entries);
        let trusted = pin(&archive, &archive_hash, &tree_hash);
        let stage = OwnedStage::new();
        let components = stage.path().join("components");
        let mut checks = 0;
        // The first check lets the archive be fetched; the cancel arrives before it is unpacked.
        let mut cancel_after_fetch = || {
            checks += 1;
            if checks > 1 {
                Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"))
            } else {
                Ok(())
            }
        };
        let (installed, stages) = acquire(&trusted, &components, &archive, &mut cancel_after_fetch);
        assert_eq!(installed.unwrap_err().kind(), io::ErrorKind::Interrupted);
        assert_eq!(stages, [Verifying, Downloading, Verifying]);
        let published = crate::windows_component_publish::existing_at(&trusted, &components, 1);
        assert!(published.unwrap().is_none());
    }

    #[test]
    fn ntfs_new_pin_installs_alongside_earlier_pin() {
        let first_entries = fixture();
        let first_archive = gzip(&tar_bytes(&first_entries));
        let first_hash = hex_digest(&Sha256::digest(&first_archive));
        let first_tree = tree_digest(&first_entries);
        let first = pin(&first_archive, &first_hash, &first_tree);
        let second_entries = fixture_version("1.2.4");
        let second_archive = gzip(&tar_bytes(&second_entries));
        let second_hash = hex_digest(&Sha256::digest(&second_archive));
        let second_tree = tree_digest(&second_entries);
        let second = pin_version("1.2.4", &second_archive, &second_hash, &second_tree);
        let stage = OwnedStage::new();
        let components = stage.path().join("components");
        let first_root =
            crate::windows_component_publish::publish_at(&first_archive, &first, &components, 1)
                .unwrap();
        let second_root =
            crate::windows_component_publish::publish_at(&second_archive, &second, &components, 1)
                .unwrap();
        assert_ne!(first_root, second_root);
        assert_eq!(
            fs::read(first_root.join("rdx-component.json")).unwrap(),
            first_entries[2].data
        );
        assert_eq!(
            fs::read(second_root.join("rdx-component.json")).unwrap(),
            second_entries[2].data
        );
        assert_eq!(
            crate::windows_component_publish::existing_at(&second, &components, 1).unwrap(),
            Some(second_root)
        );
        assert_eq!(
            crate::windows_component_publish::existing_at(&first, &components, 1).unwrap(),
            Some(first_root)
        );
    }

    #[test]
    fn ntfs_publication_serializes_two_installers() {
        let entries = fixture();
        let archive = gzip(&tar_bytes(&entries));
        let archive_hash = hex_digest(&Sha256::digest(&archive));
        let tree_hash = tree_digest(&entries);
        let stage = OwnedStage::new();
        let components = stage.path().join("components");
        let results = std::thread::scope(|scope| {
            let first = scope.spawn(|| {
                crate::windows_component_publish::publish_at(
                    &archive,
                    &pin(&archive, &archive_hash, &tree_hash),
                    &components,
                    1,
                )
            });
            let second = scope.spawn(|| {
                crate::windows_component_publish::publish_at(
                    &archive,
                    &pin(&archive, &archive_hash, &tree_hash),
                    &components,
                    1,
                )
            });
            [first.join().unwrap(), second.join().unwrap()]
        });
        assert_eq!(results[0].as_ref().unwrap(), results[1].as_ref().unwrap());
        assert_eq!(
            fixture_tree_at(&components, &installed_name(&archive_hash), ROOT_NAME).unwrap(),
            tree_hash
        );
    }

    #[test]
    fn ntfs_publication_preserves_destination_created_after_precheck() {
        let entries = fixture();
        let archive = gzip(&tar_bytes(&entries));
        let archive_hash = hex_digest(&Sha256::digest(&archive));
        let tree_hash = tree_digest(&entries);
        let trusted = pin(&archive, &archive_hash, &tree_hash);
        let stage = OwnedStage::new();
        let components = stage.path().join("components");
        let destination = components.join(installed_name(&archive_hash));
        let sentinel = destination.join("sentinel.txt");
        let result = crate::windows_component_publish::publish_at_with(
            &archive,
            &trusted,
            &components,
            1,
            |_| {
                fs::create_dir(&destination)?;
                fs::write(&sentinel, b"keep")
            },
        );
        assert!(result.is_err());
        assert_eq!(fs::read(&sentinel).unwrap(), b"keep");
    }

    #[test]
    fn ntfs_publication_uses_checked_source_handle_after_path_swap() {
        let entries = fixture();
        let archive = gzip(&tar_bytes(&entries));
        let archive_hash = hex_digest(&Sha256::digest(&archive));
        let tree_hash = tree_digest(&entries);
        let trusted = pin(&archive, &archive_hash, &tree_hash);
        let stage = OwnedStage::new();
        let components = stage.path().join("components");
        let destination = components.join(installed_name(&archive_hash));
        let mut attempted = false;
        let result = crate::windows_component_publish::publish_at_with(
            &archive,
            &trusted,
            &components,
            1,
            |source| {
                fs::rename(source, source.with_file_name("held-verified"))?;
                attempted = true;
                fs::create_dir(source)?;
                fs::write(source.join("unverified.txt"), b"never publish")
            },
        );
        assert!(
            attempted,
            "path replacement attempt did not run: {result:?}"
        );
        assert!(
            destination.exists(),
            "verified directory was not published: {result:?}"
        );
        assert_eq!(
            fixture_tree_at(&components, &installed_name(&archive_hash), ROOT_NAME).unwrap(),
            tree_hash
        );
        assert!(!destination.join("unverified.txt").exists());
        assert!(
            result.is_err(),
            "nonempty adversarial stage must be reported"
        );
    }

    #[test]
    fn ntfs_publication_pins_destination_parent_against_path_swap() {
        let entries = fixture();
        let archive = gzip(&tar_bytes(&entries));
        let archive_hash = hex_digest(&Sha256::digest(&archive));
        let tree_hash = tree_digest(&entries);
        let trusted = pin(&archive, &archive_hash, &tree_hash);
        let stage = OwnedStage::new();
        let components = stage.path().join("components");
        let displaced = stage.path().join("displaced-components");
        let ancestor = stage.path().to_path_buf();
        let displaced_ancestor = ancestor.with_file_name("displaced-stage");
        let mut blocked = false;
        let mut ancestor_blocked = false;
        let installed = crate::windows_component_publish::publish_at_with(
            &archive,
            &trusted,
            &components,
            1,
            |_| match fs::rename(&components, &displaced) {
                Ok(()) => {
                    fs::rename(&displaced, &components)?;
                    Err(io::Error::other("pinned destination parent was renamed"))
                }
                Err(error) => {
                    blocked = error.raw_os_error()
                        == Some(windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION as i32);
                    if blocked {
                        match fs::rename(&ancestor, &displaced_ancestor) {
                            Ok(()) => {
                                fs::rename(&displaced_ancestor, &ancestor)?;
                                Err(io::Error::other("pinned ancestor was renamed"))
                            }
                            Err(error) => {
                                ancestor_blocked = error.raw_os_error()
                                    == Some(
                                        windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION
                                            as i32,
                                    );
                                if ancestor_blocked {
                                    Ok(())
                                } else {
                                    Err(error)
                                }
                            }
                        }
                    } else {
                        Err(error)
                    }
                }
            },
        )
        .unwrap();
        assert!(blocked);
        assert!(ancestor_blocked);
        assert_eq!(installed.parent(), Some(components.as_path()));
        assert_eq!(
            fixture_tree_at(&components, &installed_name(&archive_hash), ROOT_NAME).unwrap(),
            tree_hash
        );
    }

    #[test]
    fn ntfs_reuse_rejects_named_stream_and_foreign_acl() {
        let entries = fixture();
        let archive = gzip(&tar_bytes(&entries));
        let archive_hash = hex_digest(&Sha256::digest(&archive));
        let tree_hash = tree_digest(&entries);
        let trusted = pin(&archive, &archive_hash, &tree_hash);
        let stage = OwnedStage::new();
        let components = stage.path().join("components");
        let installed =
            crate::windows_component_publish::publish_at(&archive, &trusted, &components, 1)
                .unwrap();
        let manifest = installed.join("rdx-component.json");
        let stream = PathBuf::from(format!("{}:fixture", manifest.display()));
        fs::write(&stream, b"keep").unwrap();
        let error =
            crate::windows_component_publish::publish_at(&archive, &trusted, &components, 1)
                .unwrap_err();
        assert!(error.to_string().contains("named data stream"), "{error}");
        assert_eq!(fs::read(&stream).unwrap(), b"keep");
        fs::remove_file(&stream).unwrap();

        let output = std::process::Command::new("icacls")
            .arg(&manifest)
            .args(["/grant", "*S-1-1-0:R"])
            .output()
            .unwrap();
        assert!(output.status.success());
        let error =
            crate::windows_component_publish::publish_at(&archive, &trusted, &components, 1)
                .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("foreign Windows component ACL grant"),
            "{error}"
        );
        assert_eq!(fs::read(&manifest).unwrap(), entries[2].data);
    }

    #[test]
    fn ntfs_reuse_rejects_reparse_member() {
        let entries = fixture();
        let archive = gzip(&tar_bytes(&entries));
        let archive_hash = hex_digest(&Sha256::digest(&archive));
        let tree_hash = tree_digest(&entries);
        let trusted = pin(&archive, &archive_hash, &tree_hash);
        let stage = OwnedStage::new();
        let components = stage.path().join("components");
        let installed =
            crate::windows_component_publish::publish_at(&archive, &trusted, &components, 1)
                .unwrap();
        let link = installed.join("extra-link");
        if std::os::windows::fs::symlink_dir(stage.path(), &link).is_err() {
            let command = format!(
                "mklink /J \"{}\" \"{}\"",
                link.display(),
                stage.path().display()
            );
            let output = std::process::Command::new("cmd")
                .args(["/C", &command])
                .output()
                .unwrap();
            assert!(output.status.success(), "reparse fixture unavailable");
        }
        use std::os::windows::fs::MetadataExt;
        assert_ne!(
            fs::symlink_metadata(&link).unwrap().file_attributes() & REPARSE_POINT,
            0
        );
        let error =
            crate::windows_component_publish::publish_at(&archive, &trusted, &components, 1)
                .unwrap_err();
        assert!(matches!(
            error.kind(),
            io::ErrorKind::InvalidData | io::ErrorKind::PermissionDenied
        ));
        fs::remove_dir(&link).unwrap();
    }

    #[test]
    fn installed_components_uses_known_folder_and_build_channel() {
        let mut trusted = pin(&[], "0", "0");
        trusted.channel = rdx_control::CHANNEL;
        let path = crate::windows_component_publish::installed_components(&trusted).unwrap();
        assert_eq!(
            path,
            rdx_control::installed_lan_root()
                .unwrap()
                .with_file_name("components")
        );
        trusted.channel = if rdx_control::CHANNEL == "release" {
            "development"
        } else {
            "release"
        };
        assert!(crate::windows_component_publish::installed_components(&trusted).is_err());
    }

    /// Each channel's app has the root `scripts/package_windows_app.mjs` stages for it, and a
    /// channel with no app of its own has none.
    #[test]
    fn each_channel_names_its_own_app_root() {
        let mut trusted = pin(&[], "0", "0");
        assert_eq!(
            names(&trusted).unwrap(),
            ("rdx-app-development-win32-x64", "rdx-app-windows.exe")
        );
        trusted.channel = "release";
        assert_eq!(
            names(&trusted).unwrap(),
            ("rdx-app-win32-x64", "rdx-app-windows.exe")
        );
        for channel in ["", "beta", "Release"] {
            trusted.channel = channel;
            assert!(names(&trusted).is_err(), "{channel:?}");
        }
    }

    #[test]
    fn rejects_external_pin_mismatch_and_bounds() {
        let entries = fixture();
        let archive = gzip(&tar_bytes(&entries));
        let archive_hash = hex_digest(&Sha256::digest(&archive));
        let tree_hash = tree_digest(&entries);
        let mut trusted = pin(&archive, &archive_hash, &tree_hash);
        trusted.compressed_bytes -= 1;
        assert!(verify_archive(&archive, &trusted).is_err());
        trusted.compressed_bytes += 1;
        let wrong_digest = "0".repeat(64);
        trusted.archive_sha256 = &wrong_digest;
        assert!(verify_archive(&archive, &trusted).is_err());
        trusted.archive_sha256 = &archive_hash;
        trusted.tree_sha256 = &wrong_digest;
        assert!(verify_archive(&archive, &trusted).is_err());
        trusted.tree_sha256 = &tree_hash;
        trusted.max_expanded_bytes = 512;
        assert!(verify_archive(&archive, &trusted).is_err());
        trusted.max_expanded_bytes = 1024 * 1024;
        trusted.max_entries = 2;
        assert!(verify_archive(&archive, &trusted).is_err());
        trusted.max_entries = 20;
        trusted.channel = "release";
        assert!(verify_archive(&archive, &trusted).is_err());
        trusted.channel = "development";
        trusted.control_protocol = 4;
        assert!(verify_archive(&archive, &trusted).is_err());
    }

    #[test]
    fn rejects_unsafe_members_even_when_archive_is_pinned() {
        let root = ROOT_NAME;
        let mut entries = fixture();
        entries.push(entry(format!("{root}/../escape.txt"), b'0', b"x".to_vec()));
        assert_rejected(&entries);
        let mut entries = fixture();
        entries.push(entry(format!("{root}/Setup.exe"), b'0', fake_pe()));
        assert_rejected(&entries);
        let mut entries = fixture();
        entries.push(entry(
            format!("{root}/RDX-COMPONENT.JSON"),
            b'0',
            b"x".to_vec(),
        ));
        assert_rejected(&entries);
        let mut entries = fixture();
        entries.push(entry(format!("{root}/link"), b'2', b"x".to_vec()));
        assert_rejected(&entries);
        let mut entries = fixture();
        entries.push(entry(format!("{root}/CON.txt"), b'0', b"x".to_vec()));
        assert_rejected(&entries);
        let mut entries = fixture();
        entries.push(entry(format!("{root}/CONIN$.txt"), b'0', b"x".to_vec()));
        assert_rejected(&entries);
        let mut entries = fixture();
        entries.push(entry(format!("{root}/LPT0.txt"), b'0', b"x".to_vec()));
        assert_rejected(&entries);
        let mut entries = fixture();
        entries.push(entry(format!("{root}/ALIAS~1.DLL"), b'0', b"x".to_vec()));
        assert_rejected(&entries);
        let mut entries = fixture();
        entries.push(entry(format!("{root}/bad name.dll"), b'0', b"x".to_vec()));
        assert_rejected(&entries);
    }

    #[test]
    fn rejects_manifest_and_executable_mismatch() {
        let mut entries = fixture();
        entries[2].data = manifest("wrong");
        assert_rejected(&entries);
        let mut entries = fixture();
        entries[1].data[..2].copy_from_slice(b"NO");
        assert_rejected(&entries);
        let mut entries = fixture();
        entries.remove(1);
        assert_rejected(&entries);
    }

    #[test]
    fn rejects_bad_header_and_trailing_gzip_data() {
        let entries = fixture();
        let mut tar = tar_bytes(&entries);
        tar[148] = b'7';
        let archive = gzip(&tar);
        let archive_hash = hex_digest(&Sha256::digest(&archive));
        let tree_hash = tree_digest(&entries);
        assert!(verify_archive(&archive, &pin(&archive, &archive_hash, &tree_hash)).is_err());

        let mut archive = gzip(&tar_bytes(&entries));
        archive.push(0);
        let archive_hash = hex_digest(&Sha256::digest(&archive));
        assert!(verify_archive(&archive, &pin(&archive, &archive_hash, &tree_hash)).is_err());
    }

    const APP_ROOT: &str = "rdx-app-development-win32-x64";

    /// The manifest the packager writes for the app (`scripts/package_windows_app.mjs`).
    fn app_manifest() -> serde_json::Value {
        serde_json::json!({
            "component":"app", "version":"1.2.3", "channel":"development",
            "architecture":"x86_64", "control_protocol":5, "owner_wire":2,
            "session_protocol":4, "direct_version":2
        })
    }

    /// The app's archive with `manifest` in it.
    fn app_fixture(manifest: &serde_json::Value) -> Vec<Entry> {
        vec![
            entry(APP_ROOT, b'5', []),
            entry(format!("{APP_ROOT}/rdx-app-windows.exe"), b'0', fake_pe()),
            entry(
                format!("{APP_ROOT}/rdx-component.json"),
                b'0',
                serde_json::to_vec(manifest).unwrap(),
            ),
        ]
    }

    /// Verifies `entries` against a pin made exactly for them, so that only what the pin
    /// requires of the archive can refuse it.
    fn verify_as(
        entries: &[Entry],
        make: for<'a> fn(&[u8], &'a str, &'a str) -> ComponentPin<'a>,
    ) -> io::Result<VerifiedArchive> {
        let archive = gzip(&tar_bytes(entries));
        let archive_hash = hex_digest(&Sha256::digest(&archive));
        let tree_hash = tree_digest(entries);
        verify_archive(&archive, &make(&archive, &archive_hash, &tree_hash))
    }

    #[test]
    fn an_app_archive_verifies_only_with_the_apps_manifest() {
        let verified = verify_as(&app_fixture(&app_manifest()), pin).unwrap();
        assert_eq!(verified.root_name, APP_ROOT);
        let mut wrong = Vec::new();
        for (field, value) in [
            ("component", serde_json::json!("viewer")),
            ("owner_wire", serde_json::json!(1)),
            ("direct_version", serde_json::json!(1)),
            ("control_protocol", serde_json::json!(4)),
            ("version", serde_json::json!("1.2.4")),
            ("media_abi", serde_json::json!(6)),
        ] {
            let mut manifest = app_manifest();
            manifest[field] = value;
            wrong.push((field, app_fixture(&manifest)));
        }
        let mut manifest = app_manifest();
        manifest.as_object_mut().unwrap().remove("direct_version");
        wrong.push(("no direct_version", app_fixture(&manifest)));
        let mut entries = app_fixture(&app_manifest());
        entries.remove(1);
        wrong.push(("no executable", entries));
        let mut entries = app_fixture(&app_manifest());
        entries[1].path = format!("{APP_ROOT}/rdx-viewer-development.exe");
        wrong.push(("another executable", entries));
        let mut entries = app_fixture(&app_manifest());
        entries[1].data[..2].copy_from_slice(b"NO");
        wrong.push(("not PE", entries));
        let mut entries = app_fixture(&app_manifest());
        entries.insert(1, entry(format!("{APP_ROOT}/resources"), b'5', []));
        entries[3].path = format!("{APP_ROOT}/resources/rdx-component.json");
        wrong.push(("a manifest under resources", entries));
        for (case, entries) in wrong {
            assert!(verify_as(&entries, pin).is_err(), "accepted: {case}");
        }
        // A pin for an app that speaks other versions is refused before the archive is read.
        let entries = app_fixture(&app_manifest());
        let archive = gzip(&tar_bytes(&entries));
        let archive_hash = hex_digest(&Sha256::digest(&archive));
        let tree_hash = tree_digest(&entries);
        for kind in [
            ComponentKind::App {
                owner_wire: 1,
                direct_version: 2,
            },
            ComponentKind::App {
                owner_wire: 2,
                direct_version: 1,
            },
        ] {
            let trusted = ComponentPin {
                kind,
                ..pin(&archive, &archive_hash, &tree_hash)
            };
            assert!(verify_archive(&archive, &trusted).is_err(), "{kind:?}");
        }
    }

    /// What a join reads of a lookup of the app that gave none.
    fn fault(error: &io::Error) -> Option<&'static str> {
        use crate::component::AppLookupError;
        match error.get_ref()?.downcast_ref::<AppLookupError>()? {
            AppLookupError::Absent(_) => Some("absent"),
            AppLookupError::InvalidPin(_) => Some("invalid pin"),
            AppLookupError::Mismatch(_) => Some("mismatch"),
        }
    }

    /// The compiled catalog is read only in the form `scripts/package_windows_app.mjs`
    /// writes (`pinCatalog`), for this CLI's version and channel, with no source or an HTTPS
    /// one, and any other is an invalid pin: the app is then unavailable.
    #[test]
    fn the_compiled_app_catalog_is_read_only_in_the_packagers_form() {
        use crate::windows_app_install::parse_catalog;
        if rdx_control::CHANNEL != "development" {
            return;
        }
        let pin = serde_json::json!({
            "component":"app", "version":env!("CARGO_PKG_VERSION"),
            "rust_target":"x86_64-pc-windows-msvc", "component_architecture":"x86_64",
            "control_protocol":5, "owner_wire":2, "session_protocol":4, "direct_version":2,
            "app_name":APP_ROOT, "url":"", "compressed_bytes":4096,
            "archive_sha256":"a".repeat(64), "tree_sha256":"b".repeat(64),
            "max_expanded_bytes":8192, "max_entries":3, "max_file_bytes":2048,
            "max_path_bytes":255, "max_depth":16
        });
        let catalog = |pin: serde_json::Value| serde_json::json!({"schema_version":1, "channel":"development", "artifacts":[pin]});
        let parsed = parse_catalog(&catalog(pin.clone()).to_string()).unwrap();
        let read = parsed.pin();
        assert_eq!(
            (read.archive_sha256, read.tree_sha256, read.compressed_bytes),
            ("a".repeat(64).as_str(), "b".repeat(64).as_str(), 4096)
        );
        // A pin may name where its archive is downloaded from, over HTTPS.
        let mut sourced = pin.clone();
        sourced["url"] = serde_json::json!(format!(
            "https://dl.example/components/archive-{}.tar.gz",
            "a".repeat(64)
        ));
        assert!(parse_catalog(&catalog(sourced).to_string()).is_ok());
        let mut refused = Vec::new();
        for (field, value) in [
            ("component", serde_json::json!("viewer")),
            ("version", serde_json::json!("0.0.0-other")),
            ("rust_target", serde_json::json!("aarch64-pc-windows-msvc")),
            ("component_architecture", serde_json::json!("aarch64")),
            ("control_protocol", serde_json::json!(4)),
            ("owner_wire", serde_json::json!(1)),
            ("session_protocol", serde_json::json!(3)),
            ("direct_version", serde_json::json!(1)),
            (
                "app_name",
                serde_json::json!("rdx-viewer-development-win32-x64"),
            ),
            ("url", serde_json::json!("http://dl.example/app.tar.gz")),
            (
                "url",
                serde_json::json!("https://user@example.com/app.tar.gz"),
            ),
            (
                "url",
                serde_json::json!("https://dl.example/app.tar.gz#part"),
            ),
            ("url", serde_json::json!("archive.tar.gz")),
            ("archive_sha256", serde_json::json!("a".repeat(63))),
            ("max_entries", serde_json::json!(0)),
            ("media_abi", serde_json::json!(6)),
        ] {
            let mut changed = pin.clone();
            changed[field] = value;
            refused.push((field, catalog(changed)));
        }
        refused.push(("two apps", {
            let mut two = catalog(pin.clone());
            two["artifacts"] = serde_json::json!([pin.clone(), pin.clone()]);
            two
        }));
        refused.push(("release channel", {
            let mut release = catalog(pin.clone());
            release["channel"] = serde_json::json!("release");
            release
        }));
        refused.push(("schema 2", {
            let mut later = catalog(pin.clone());
            later["schema_version"] = serde_json::json!(2);
            later
        }));
        for (case, text) in refused {
            let error = parse_catalog(&text.to_string()).err();
            let fault = error.as_ref().and_then(fault);
            assert_eq!(fault, Some("invalid pin"), "{case}");
        }
    }

    #[test]
    fn an_app_pin_without_a_source_installs_only_from_its_archive_in_the_cache() {
        use crate::component::InstallStage::{Extracting, Publishing, Verifying};
        use crate::windows_app_install::{available_at, ensure_at, existing_app_at};
        let entries = app_fixture(&app_manifest());
        let archive = gzip(&tar_bytes(&entries));
        let archive_hash = hex_digest(&Sha256::digest(&archive));
        let tree_hash = tree_digest(&entries);
        let trusted = pin(&archive, &archive_hash, &tree_hash);
        let stage = OwnedStage::new();
        let components = stage.path().join("components");
        let ensure = |stages: &mut Vec<_>| {
            ensure_at(
                &trusted,
                &components,
                1,
                None,
                &mut || Ok(()),
                &mut |stage| stages.push(stage),
            )
        };
        let mut stages = Vec::new();
        // Neither installed nor in the cache: absent, and nothing is made or reported.
        let absent = available_at(&trusted, &components, 1, false).unwrap_err();
        assert_eq!(fault(&absent), Some("absent"));
        assert_eq!(fault(&ensure(&mut stages).unwrap_err()), Some("absent"));
        assert_eq!(stages, []);
        assert!(!components.exists());
        // The archive in the cache, where build_dev.ps1 seeds it.
        crate::windows_component_publish::cached_archive_at(&trusted, &components, 1, || {
            Ok(archive.clone())
        })
        .unwrap();
        // A cache that cannot be read now (here another process holds the archive without
        // sharing it) is a mismatch, which a join refuses with why.
        {
            use std::os::windows::fs::OpenOptionsExt;
            let held = fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(components.join(format!("archive-{archive_hash}.tar.gz")))
                .unwrap();
            let busy = available_at(&trusted, &components, 1, false).unwrap_err();
            assert_eq!(fault(&busy), Some("mismatch"), "{busy}");
            drop(held);
        }
        available_at(&trusted, &components, 1, false).unwrap();
        let executable = ensure(&mut stages).unwrap();
        assert_eq!(stages, [Verifying, Extracting, Publishing]);
        assert_eq!(
            executable,
            components
                .join(format!("{APP_ROOT}-{archive_hash}"))
                .join("rdx-app-windows.exe")
        );
        assert_eq!(fs::read(&executable).unwrap(), entries[1].data);
        // Installed: only verified.
        stages.clear();
        assert_eq!(ensure(&mut stages).unwrap(), executable);
        assert_eq!(stages, []);
        assert_eq!(
            existing_app_at(&trusted, &components, 1).unwrap(),
            executable
        );
        // A changed tree is never launched: it is a mismatch, with the archive still cached,
        // also for the interface's lookup of the installed app, so a join is refused with why.
        fs::write(&executable, b"changed").unwrap();
        let changed = available_at(&trusted, &components, 1, false).unwrap_err();
        assert_eq!(fault(&changed), Some("mismatch"));
        assert!(ensure(&mut stages).is_err());
        let chosen =
            crate::installed_viewer::require_app(|| existing_app_at(&trusted, &components, 1));
        let refused = chosen.unwrap_err().to_string();
        assert!(refused.starts_with("RDX app: "), "{refused}");
        // What it is refused with names the app, not the viewer.
        let reason = changed.to_string();
        assert!(
            reason.starts_with("RDX app: ") && !reason.contains("viewer"),
            "{reason}"
        );
    }

    /// An app pin that names a source is available before anything is cached, since a join
    /// downloads it: the download is verified against the pin, installed
    /// and from then on only verified. A download that is not the pinned archive installs
    /// nothing.
    #[test]
    fn an_app_pin_with_a_source_installs_from_its_verified_download() {
        use crate::component::InstallStage::{Downloading, Extracting, Publishing, Verifying};
        use crate::windows_app_install::{available_at, ensure_at};
        let entries = app_fixture(&app_manifest());
        let archive = gzip(&tar_bytes(&entries));
        let archive_hash = hex_digest(&Sha256::digest(&archive));
        let tree_hash = tree_digest(&entries);
        let trusted = pin(&archive, &archive_hash, &tree_hash);
        let stage = OwnedStage::new();
        let components = stage.path().join("components");
        available_at(&trusted, &components, 1, true).unwrap();
        assert_eq!(
            fault(&available_at(&trusted, &components, 1, false).unwrap_err()),
            Some("absent")
        );
        let mut damaged = archive.clone();
        let last = damaged.len() - 1;
        damaged[last] ^= 1;
        let mut stages = Vec::new();
        let refused = ensure_at(
            &trusted,
            &components,
            1,
            Some(&mut |_: &mut dyn FnMut() -> io::Result<()>| Ok(damaged.clone())),
            &mut || Ok(()),
            &mut |stage| stages.push(stage),
        );
        assert!(refused.is_err());
        assert!(!components
            .join(format!("{APP_ROOT}-{archive_hash}"))
            .exists());
        stages.clear();
        let install = |stages: &mut Vec<_>| {
            ensure_at(
                &trusted,
                &components,
                1,
                Some(&mut |_: &mut dyn FnMut() -> io::Result<()>| Ok(archive.clone())),
                &mut || Ok(()),
                &mut |stage| stages.push(stage),
            )
        };
        let executable = install(&mut stages).unwrap();
        assert_eq!(
            stages,
            [Verifying, Downloading, Verifying, Extracting, Publishing]
        );
        assert_eq!(fs::read(&executable).unwrap(), entries[1].data);
        stages.clear();
        assert_eq!(install(&mut stages).unwrap(), executable);
        assert_eq!(stages, []);
    }

    /// An archive in the cache that does not verify against the pin is a mismatch, not an
    /// absent app: something is there, and it is not what this CLI pins.
    #[test]
    fn a_cached_app_archive_that_does_not_verify_is_a_mismatch() {
        use crate::windows_app_install::available_at;
        let entries = app_fixture(&app_manifest());
        let archive = gzip(&tar_bytes(&entries));
        let archive_hash = hex_digest(&Sha256::digest(&archive));
        let tree_hash = tree_digest(&entries);
        let trusted = pin(&archive, &archive_hash, &tree_hash);
        let stage = OwnedStage::new();
        let components = stage.path().join("components");
        crate::windows_component_publish::cached_archive_at(&trusted, &components, 1, || {
            Ok(archive.clone())
        })
        .unwrap();
        let cached = components.join(format!("archive-{archive_hash}.tar.gz"));
        let mut damaged = archive.clone();
        let last = damaged.len() - 1;
        damaged[last] ^= 1;
        for bytes in [&archive[..archive.len() - 1], &damaged[..]] {
            fs::write(&cached, bytes).unwrap();
            let error = available_at(&trusted, &components, 1, false).unwrap_err();
            assert_eq!(fault(&error), Some("mismatch"), "{error}");
        }
    }
}
