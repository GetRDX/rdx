//! Verification of a pinned, installed Windows host package before launch.

use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom},
    os::windows::fs::{MetadataExt, OpenOptionsExt},
    path::{Component, Path, PathBuf},
};

const FILE_SHARE_READ: u32 = 1;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
const MAX_MANIFEST_BYTES: u64 = 4096;
const MAX_BINARY_BYTES: u64 = 1024 * 1024 * 1024;

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

/// Digests come from the trusted CLI build or a verified release catalog.
#[derive(Clone)]
pub(crate) struct HostPin<'a> {
    pub root: PathBuf,
    pub channel: &'a str,
    pub version: &'a str,
    pub control_protocol: u8,
    pub session_protocol: u8,
    pub media_abi: u8,
    pub manifest_sha256: &'a str,
    pub host_sha256: &'a str,
    pub media_sha256: &'a str,
    pub startup_sha256: Option<&'a str>,
}

/// Keeps the verified binaries open without write/delete sharing during launch.
// Only the host-catalog build launches hosts and reads these; default test builds still
// exercise verification, so the fields are unread there rather than dead.
#[cfg_attr(not(feature = "windows-host-catalog"), allow(dead_code))]
pub(crate) struct VerifiedHost {
    pub path: PathBuf,
    pub startup_path: Option<PathBuf>,
    pub(crate) host: File,
    pub(crate) media: File,
    pub(crate) startup: Option<File>,
    pub(crate) manifest: File,
    pub(crate) directories: Vec<File>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    schema_version: u8,
    component: String,
    version: String,
    channel: String,
    architecture: String,
    control_protocol: u8,
    session_protocol: u8,
    media_abi: u8,
}

fn exact_digest(actual: &[u8], expected: &str) -> io::Result<()> {
    if expected.len() != 64
        || !expected.bytes().all(|byte| byte.is_ascii_hexdigit())
        || actual
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
            != expected.to_ascii_lowercase()
    {
        return Err(invalid("Windows component digest mismatch"));
    }
    Ok(())
}

fn checked_root(path: &Path) -> io::Result<PathBuf> {
    if !path.is_absolute()
        || path
            .components()
            .any(|part| matches!(part, Component::CurDir | Component::ParentDir))
    {
        return Err(invalid(
            "Windows component root must be absolute and normalized",
        ));
    }
    for ancestor in path.ancestors().take_while(|parent| parent.exists()) {
        let metadata = fs::symlink_metadata(ancestor)?;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(invalid("Windows component path contains a reparse point"));
        }
    }
    let root = path.canonicalize()?;
    if !fs::symlink_metadata(&root)?.is_dir() {
        return Err(invalid("Windows component root is not a directory"));
    }
    Ok(root)
}

fn exact_package_files(root: &Path, startup: bool) -> io::Result<()> {
    let mut names = fs::read_dir(root)?
        .map(|entry| {
            entry?
                .file_name()
                .into_string()
                .map_err(|_| invalid("invalid Windows component file name"))
        })
        .collect::<io::Result<Vec<_>>>()?;
    names.sort_unstable();
    let expected = if startup {
        &[
            "rdx-component.json",
            "rdx-host.exe",
            "rdx-startup.exe",
            "rdx_media.dll",
        ][..]
    } else {
        &["rdx-component.json", "rdx-host.exe", "rdx_media.dll"][..]
    };
    if !names
        .iter()
        .map(String::as_str)
        .eq(expected.iter().copied())
    {
        return Err(invalid("unexpected Windows component package contents"));
    }
    Ok(())
}

fn open_file(root: &Path, name: &str, limit: u64) -> io::Result<File> {
    let path = root.join(name);
    let metadata = fs::symlink_metadata(&path)?;
    if !metadata.is_file()
        || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || metadata.len() == 0
        || metadata.len() > limit
    {
        return Err(invalid("invalid Windows component file"));
    }
    let file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(path)?;
    if file.metadata()?.len() != metadata.len() {
        return Err(invalid("Windows component changed during verification"));
    }
    Ok(file)
}

fn digest(file: &mut File, expected: &str) -> io::Result<()> {
    file.seek(SeekFrom::Start(0))?;
    let mut hash = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hash.update(&buffer[..count]);
    }
    exact_digest(&hash.finalize(), expected)
}

fn pe_x64(file: &mut File, dll: bool, gui: bool) -> io::Result<()> {
    let size = file.metadata()?.len();
    if size < 0x100 {
        return Err(invalid("Windows component is not a PE binary"));
    }
    let mut dos = [0u8; 64];
    file.seek(SeekFrom::Start(0))?;
    file.read_exact(&mut dos)?;
    if &dos[..2] != b"MZ" {
        return Err(invalid("Windows component is not a PE binary"));
    }
    let offset = u32::from_le_bytes(dos[0x3c..0x40].try_into().unwrap()) as u64;
    if !(64..=1024 * 1024).contains(&offset) || offset + 26 > size {
        return Err(invalid("invalid Windows PE header offset"));
    }
    let mut pe = [0u8; 26];
    file.seek(SeekFrom::Start(offset))?;
    file.read_exact(&mut pe)?;
    let characteristics = u16::from_le_bytes(pe[22..24].try_into().unwrap());
    if &pe[..4] != b"PE\0\0"
        || u16::from_le_bytes(pe[4..6].try_into().unwrap()) != 0x8664
        || u16::from_le_bytes(pe[24..26].try_into().unwrap()) != 0x20b
        || (characteristics & 0x2000 != 0) != dll
    {
        return Err(invalid(
            "Windows component must be the expected x64 PE kind",
        ));
    }
    if gui {
        if u16::from_le_bytes(pe[20..22].try_into().unwrap()) < 70 || offset + 94 > size {
            return Err(invalid("Windows startup owner lacks a PE subsystem"));
        }
        let mut subsystem = [0u8; 2];
        file.seek(SeekFrom::Start(offset + 92))?;
        file.read_exact(&mut subsystem)?;
        if u16::from_le_bytes(subsystem) != 2 {
            return Err(invalid("Windows startup owner must use the GUI subsystem"));
        }
    }
    Ok(())
}

pub(crate) fn verify(pin: &HostPin<'_>) -> io::Result<VerifiedHost> {
    if !matches!(pin.channel, "development" | "release") {
        return Err(invalid("unsupported Windows component channel"));
    }
    let root = checked_root(&pin.root)?;
    exact_package_files(&root, pin.startup_sha256.is_some())?;
    let mut manifest_file = open_file(&root, "rdx-component.json", MAX_MANIFEST_BYTES)?;
    let mut manifest_bytes = Vec::new();
    manifest_file.read_to_end(&mut manifest_bytes)?;
    let manifest_hash = Sha256::digest(&manifest_bytes);
    exact_digest(&manifest_hash, pin.manifest_sha256)?;
    let manifest: Manifest = serde_json::from_slice(&manifest_bytes)
        .map_err(|_| invalid("invalid Windows component manifest"))?;
    let expected_schema = if pin.startup_sha256.is_some() { 2 } else { 1 };
    if manifest.schema_version != expected_schema
        || manifest.component != "host"
        || manifest.version != pin.version
        || manifest.channel != pin.channel
        || manifest.architecture != "x86_64"
        || manifest.control_protocol != pin.control_protocol
        || manifest.session_protocol != pin.session_protocol
        || manifest.media_abi != pin.media_abi
    {
        return Err(invalid("incompatible Windows host component"));
    }
    let mut host = open_file(&root, "rdx-host.exe", MAX_BINARY_BYTES)?;
    let mut media = open_file(&root, "rdx_media.dll", MAX_BINARY_BYTES)?;
    pe_x64(&mut host, false, false)?;
    pe_x64(&mut media, true, false)?;
    digest(&mut host, pin.host_sha256)?;
    digest(&mut media, pin.media_sha256)?;
    let startup = if let Some(expected) = pin.startup_sha256 {
        let mut file = open_file(&root, "rdx-startup.exe", MAX_BINARY_BYTES)?;
        pe_x64(&mut file, false, true)?;
        digest(&mut file, expected)?;
        Some(file)
    } else {
        None
    };
    Ok(VerifiedHost {
        path: root.join("rdx-host.exe"),
        startup_path: startup.as_ref().map(|_| root.join("rdx-startup.exe")),
        host,
        media,
        startup,
        manifest: manifest_file,
        directories: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_pe(dll: bool) -> Vec<u8> {
        let mut bytes = vec![0u8; 512];
        bytes[..2].copy_from_slice(b"MZ");
        bytes[0x3c..0x40].copy_from_slice(&128u32.to_le_bytes());
        bytes[128..132].copy_from_slice(b"PE\0\0");
        bytes[132..134].copy_from_slice(&0x8664u16.to_le_bytes());
        bytes[148..150].copy_from_slice(&240u16.to_le_bytes());
        bytes[150..152].copy_from_slice(&(if dll { 0x2000u16 } else { 0 }).to_le_bytes());
        bytes[152..154].copy_from_slice(&0x20bu16.to_le_bytes());
        bytes
    }

    #[test]
    fn exact_package_pin_rejects_tampering_and_wrong_binary_kind() -> io::Result<()> {
        let root = std::env::temp_dir().join(format!(
            "rdx-windows-component-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&root)?;
        let manifest = serde_json::to_vec(&serde_json::json!({
            "schema_version":1, "component":"host", "version":"test", "channel":"development",
            "architecture":"x86_64", "control_protocol":4,
            "session_protocol":4, "media_abi":6
        }))?;
        let host = fake_pe(false);
        let media = fake_pe(true);
        fs::write(root.join("rdx-component.json"), &manifest)?;
        fs::write(root.join("rdx-host.exe"), &host)?;
        fs::write(root.join("rdx_media.dll"), &media)?;
        let manifest_hash = format!("{:x}", Sha256::digest(&manifest));
        let host_hash = format!("{:x}", Sha256::digest(&host));
        let media_hash = format!("{:x}", Sha256::digest(&media));
        let pin = HostPin {
            root: root.clone(),
            channel: "development",
            version: "test",
            control_protocol: 4,
            session_protocol: 4,
            media_abi: 6,
            manifest_sha256: &manifest_hash,
            host_sha256: &host_hash,
            media_sha256: &media_hash,
            startup_sha256: None,
        };
        assert!(verify(&pin)?.startup_path.is_none());
        let mut wrong_architecture = host.clone();
        wrong_architecture[132..134].copy_from_slice(&0x14cu16.to_le_bytes());
        fs::write(root.join("rdx-host.exe"), &wrong_architecture)?;
        assert!(verify(&pin).is_err());
        fs::write(root.join("rdx-host.exe"), &host)?;
        fs::write(root.join("rdx_media.dll"), &host)?;
        assert!(verify(&pin).is_err());
        fs::write(root.join("rdx_media.dll"), &media)?;
        fs::write(root.join("rdx-component.json"), b"{}")?;
        assert!(verify(&pin).is_err());
        fs::write(root.join("rdx-component.json"), &manifest)?;
        fs::write(root.join("unexpected.dll"), b"not pinned")?;
        assert!(verify(&pin).is_err());
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn schema_two_requires_exact_pinned_gui_owner() -> io::Result<()> {
        let root = std::env::temp_dir().join(format!(
            "rdx-windows-startup-component-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&root)?;
        let manifest = serde_json::to_vec(&serde_json::json!({
            "schema_version":2, "component":"host", "version":"test", "channel":"development",
            "architecture":"x86_64", "control_protocol":4,
            "session_protocol":4, "media_abi":6
        }))?;
        let host = fake_pe(false);
        let media = fake_pe(true);
        let mut startup = fake_pe(false);
        startup[220..222].copy_from_slice(&2u16.to_le_bytes());
        fs::write(root.join("rdx-component.json"), &manifest)?;
        fs::write(root.join("rdx-host.exe"), &host)?;
        fs::write(root.join("rdx_media.dll"), &media)?;
        fs::write(root.join("rdx-startup.exe"), &startup)?;
        let manifest_hash = format!("{:x}", Sha256::digest(&manifest));
        let host_hash = format!("{:x}", Sha256::digest(&host));
        let media_hash = format!("{:x}", Sha256::digest(&media));
        let startup_hash = format!("{:x}", Sha256::digest(&startup));
        let pin = HostPin {
            root: root.clone(),
            channel: "development",
            version: "test",
            control_protocol: 4,
            session_protocol: 4,
            media_abi: 6,
            manifest_sha256: &manifest_hash,
            host_sha256: &host_hash,
            media_sha256: &media_hash,
            startup_sha256: Some(&startup_hash),
        };
        let verified = verify(&pin)?;
        assert_eq!(
            verified.startup_path,
            Some(root.canonicalize()?.join("rdx-startup.exe"))
        );
        drop(verified);
        let mut wrong = startup.clone();
        wrong[220..222].copy_from_slice(&3u16.to_le_bytes());
        fs::write(root.join("rdx-startup.exe"), &wrong)?;
        assert!(verify(&pin).is_err());
        wrong = startup.clone();
        wrong[132..134].copy_from_slice(&0x14cu16.to_le_bytes());
        fs::write(root.join("rdx-startup.exe"), &wrong)?;
        assert!(verify(&pin).is_err());
        wrong = startup.clone();
        wrong[300] ^= 1;
        fs::write(root.join("rdx-startup.exe"), &wrong)?;
        assert!(verify(&pin).is_err());
        fs::write(root.join("rdx-startup.exe"), &startup)?;
        let mut legacy_manifest: serde_json::Value = serde_json::from_slice(&manifest)?;
        legacy_manifest["schema_version"] = 1.into();
        let legacy_bytes = serde_json::to_vec(&legacy_manifest)?;
        let legacy_digest = format!("{:x}", Sha256::digest(&legacy_bytes));
        fs::write(root.join("rdx-component.json"), &legacy_bytes)?;
        assert!(verify(&HostPin {
            manifest_sha256: &legacy_digest,
            ..pin.clone()
        })
        .is_err());
        fs::write(root.join("rdx-component.json"), &manifest)?;
        assert!(verify(&HostPin {
            startup_sha256: None,
            ..pin.clone()
        })
        .is_err());
        fs::write(root.join("unexpected.dll"), b"extra")?;
        assert!(verify(&pin).is_err());
        fs::remove_file(root.join("unexpected.dll"))?;
        fs::remove_file(root.join("rdx-startup.exe"))?;
        assert!(verify(&pin).is_err());
        fs::remove_dir_all(root)?;
        Ok(())
    }
}
