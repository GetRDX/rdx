//! Takes the one program out of a downloaded `rdx` archive: `rdx` at the root of the macOS
//! and Linux tar.gz, `rdx.exe` at the root of the Windows zip.
//!
//! Every member is looked at before anything is taken. A path that is absolute, climbs with
//! `..`, names a drive or a stream, or is not text refuses the whole archive, and so does a
//! link or any special file anywhere in it. Other plain files and folders are left in the
//! archive: a Mac's `tar` adds `._rdx` beside `rdx` when the file has extended attributes.
//! The program must be there exactly once and within `MAX_ARTIFACT_BYTES`.
use super::manifest::MAX_ARTIFACT_BYTES;
use flate2::read::GzDecoder;
use std::io::{self, Read, Seek, Write};

/// How a platform's archive is packed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    TarGz,
    Zip,
}

const UNSAFE_MEMBER: &str =
    "The downloaded archive holds a link or a path outside itself. Nothing was installed.";
const TOO_LARGE: &str =
    "The program in the downloaded archive is larger than rdx update takes. Nothing was installed.";

fn missing(name: &str) -> String {
    format!("The downloaded archive has no {name} at its root. Nothing was installed.")
}

fn twice(name: &str) -> String {
    format!("The downloaded archive holds {name} more than once. Nothing was installed.")
}

fn unreadable(error: impl std::fmt::Display) -> String {
    format!("The downloaded archive could not be read ({error}). Nothing was installed.")
}

/// Copies the program `name` at the root of `archive` into `out`, and returns its size.
pub fn extract(
    format: Format,
    archive: impl Read + Seek,
    name: &str,
    out: &mut impl Write,
) -> Result<u64, String> {
    match format {
        Format::TarGz => extract_tar(archive, name, out),
        Format::Zip => extract_zip(archive, name, out),
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Member {
    Program,
    Other,
}

/// What a member's path is: the program, something else inside the archive, or refused.
fn member(path: &[u8], name: &str) -> Result<Member, String> {
    let text = std::str::from_utf8(path).map_err(|_| UNSAFE_MEMBER.to_owned())?;
    let is_rooted = text.starts_with(['/', '\\']) || text.contains([':', '\0']);
    let parts: Vec<&str> = text
        .split(['/', '\\'])
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    if is_rooted || parts.contains(&"..") {
        return Err(UNSAFE_MEMBER.to_owned());
    }
    Ok(if parts == [name] {
        Member::Program
    } else {
        Member::Other
    })
}

/// Copies at most `MAX_ARTIFACT_BYTES` from `from`, refusing anything longer.
fn copy_capped(from: &mut impl Read, out: &mut impl Write) -> Result<u64, String> {
    let copied = io::copy(&mut from.take(MAX_ARTIFACT_BYTES + 1), out).map_err(unreadable)?;
    if copied > MAX_ARTIFACT_BYTES {
        return Err(TOO_LARGE.to_owned());
    }
    Ok(copied)
}

fn extract_tar(archive: impl Read, name: &str, out: &mut impl Write) -> Result<u64, String> {
    use tar::EntryType;
    let mut archive = tar::Archive::new(GzDecoder::new(archive));
    let mut found = None;
    for entry in archive.entries().map_err(unreadable)? {
        let mut entry = entry.map_err(unreadable)?;
        let kind = member(&entry.path_bytes(), name)?;
        match entry.header().entry_type() {
            EntryType::Regular | EntryType::Continuous => {}
            EntryType::Directory | EntryType::XGlobalHeader | EntryType::XHeader
                if kind == Member::Other =>
            {
                continue
            }
            _ => return Err(UNSAFE_MEMBER.to_owned()),
        }
        if kind == Member::Other {
            continue;
        }
        if found.is_some() {
            return Err(twice(name));
        }
        if entry.header().size().map_err(unreadable)? > MAX_ARTIFACT_BYTES {
            return Err(TOO_LARGE.to_owned());
        }
        found = Some(copy_capped(&mut entry, out)?);
    }
    found.ok_or_else(|| missing(name))
}

fn extract_zip(archive: impl Read + Seek, name: &str, out: &mut impl Write) -> Result<u64, String> {
    let mut archive = zip::ZipArchive::new(archive).map_err(unreadable)?;
    let mut found = None;
    for index in 0..archive.len() {
        let mut file = archive.by_index(index).map_err(unreadable)?;
        let kind = member(file.name_raw(), name)?;
        if file.is_symlink() {
            return Err(UNSAFE_MEMBER.to_owned());
        }
        if file.is_dir() && kind == Member::Program {
            return Err(missing(name));
        }
        if file.is_dir() || kind == Member::Other {
            continue;
        }
        if found.is_some() {
            return Err(twice(name));
        }
        if file.size() > MAX_ARTIFACT_BYTES {
            return Err(TOO_LARGE.to_owned());
        }
        found = Some(copy_capped(&mut file, out)?);
    }
    found.ok_or_else(|| missing(name))
}

/// The most files a whole app's archive may hold, and the most bytes they may hold together.
const MAX_TREE_FILES: usize = 10_000;
const MAX_TREE_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// The relative path of a member of a whole app's archive, refused as `member` refuses one.
fn tree_member(path: &[u8]) -> Result<std::path::PathBuf, String> {
    let text = std::str::from_utf8(path).map_err(|_| UNSAFE_MEMBER.to_owned())?;
    let is_rooted = text.starts_with(['/', '\\']) || text.contains([':', '\0']);
    let parts: Vec<&str> = text
        .split(['/', '\\'])
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    if is_rooted || parts.contains(&"..") {
        return Err(UNSAFE_MEMBER.to_owned());
    }
    Ok(parts.iter().collect())
}

/// Unpacks every member of the zip `archive` (a whole app's folder, `rdx update` of the rdx
/// bundled with the app on Windows) under `into`, a new empty folder, and returns the files
/// it wrote, relative to `into`. Every member is looked at before anything is written: a
/// path outside the archive, a link or more than the archive may hold refuses all of it.
#[cfg_attr(not(all(windows, feature = "in-app")), allow(dead_code))]
pub fn extract_tree_zip(
    archive: impl Read + Seek,
    into: &std::path::Path,
) -> Result<Vec<std::path::PathBuf>, String> {
    let mut archive = zip::ZipArchive::new(archive).map_err(unreadable)?;
    let mut files = Vec::new();
    let mut total = 0u64;
    for index in 0..archive.len() {
        let file = archive.by_index(index).map_err(unreadable)?;
        let path = tree_member(file.name_raw())?;
        if file.is_symlink() {
            return Err(UNSAFE_MEMBER.to_owned());
        }
        if file.is_dir() || path.as_os_str().is_empty() {
            continue;
        }
        total = total.saturating_add(file.size());
        files.push(path);
        if files.len() > MAX_TREE_FILES || total > MAX_TREE_BYTES {
            return Err(TOO_LARGE.to_owned());
        }
    }
    let mut seen = std::collections::BTreeSet::new();
    if !files.iter().all(|path| seen.insert(path.clone())) {
        return Err(twice("a file"));
    }
    let unwritten = |error: io::Error| {
        format!("The downloaded app could not be unpacked ({error}). Nothing was installed.")
    };
    for index in 0..archive.len() {
        let mut file = archive.by_index(index).map_err(unreadable)?;
        let path = tree_member(file.name_raw())?;
        if file.is_dir() || path.as_os_str().is_empty() {
            continue;
        }
        let target = into.join(&path);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(unwritten)?;
        }
        let mut out = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)
            .map_err(unwritten)?;
        let declared = file.size();
        let copied = io::copy(&mut (&mut file).take(declared + 1), &mut out).map_err(unreadable)?;
        if copied != declared {
            return Err(unreadable("a file is not the size its header says"));
        }
        out.sync_all().map_err(unwritten)?;
    }
    Ok(files)
}

/// Unpacks every member of the tar.gz `archive` (a whole app's folder, `rdx update` of the
/// rdx bundled with the app on Linux) under `into`, a new empty folder, and returns the files
/// it wrote, relative to `into`. As [`extract_tree_zip`], every member is looked at before
/// anything is written, and a path outside the archive, a link, a special file or more than
/// the archive may hold refuses all of it. A file that any of its header's execute bits mark
/// is written 0755, every other one 0644: nothing else of the header's mode is taken.
#[cfg_attr(not(all(target_os = "linux", feature = "in-app")), allow(dead_code))]
pub fn extract_tree_tar_gz(
    mut archive: impl Read + Seek,
    into: &std::path::Path,
) -> Result<Vec<std::path::PathBuf>, String> {
    use tar::EntryType;
    let mut files = Vec::new();
    let mut total = 0u64;
    {
        let mut reader = tar::Archive::new(GzDecoder::new(&mut archive));
        for entry in reader.entries().map_err(unreadable)? {
            let entry = entry.map_err(unreadable)?;
            let path = tree_member(&entry.path_bytes())?;
            match entry.header().entry_type() {
                EntryType::Regular | EntryType::Continuous => {}
                EntryType::Directory | EntryType::XGlobalHeader | EntryType::XHeader => continue,
                _ => return Err(UNSAFE_MEMBER.to_owned()),
            }
            if path.as_os_str().is_empty() {
                return Err(UNSAFE_MEMBER.to_owned());
            }
            total = total.saturating_add(entry.header().size().map_err(unreadable)?);
            files.push(path);
            if files.len() > MAX_TREE_FILES || total > MAX_TREE_BYTES {
                return Err(TOO_LARGE.to_owned());
            }
        }
    }
    let mut seen = std::collections::BTreeSet::new();
    if !files.iter().all(|path| seen.insert(path.clone())) {
        return Err(twice("a file"));
    }
    archive.rewind().map_err(unreadable)?;
    let unwritten = |error: io::Error| {
        format!("The downloaded app could not be unpacked ({error}). Nothing was installed.")
    };
    let mut reader = tar::Archive::new(GzDecoder::new(archive));
    for entry in reader.entries().map_err(unreadable)? {
        let mut entry = entry.map_err(unreadable)?;
        if !matches!(
            entry.header().entry_type(),
            EntryType::Regular | EntryType::Continuous
        ) {
            continue;
        }
        let path = tree_member(&entry.path_bytes())?;
        let target = into.join(&path);
        if let Some(parent) = path.parent() {
            make_folders(into, parent).map_err(unwritten)?;
        }
        let is_program = entry.header().mode().map_err(unreadable)? & 0o111 != 0;
        let mut out = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)
            .map_err(unwritten)?;
        // Set outright, so neither the header's other bits nor the umask decide it.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = if is_program { 0o755 } else { 0o644 };
            out.set_permissions(std::fs::Permissions::from_mode(mode))
                .map_err(unwritten)?;
        }
        #[cfg(not(unix))]
        let _ = is_program;
        let declared = entry.header().size().map_err(unreadable)?;
        let copied =
            io::copy(&mut (&mut entry).take(declared + 1), &mut out).map_err(unreadable)?;
        if copied != declared {
            return Err(unreadable("a file is not the size its header says"));
        }
        out.sync_all().map_err(unwritten)?;
    }
    Ok(files)
}

/// Each folder of `relative` under `into` that is not there yet, made 0755 whatever the umask, so
/// the unpacked app is one only its owner can change.
fn make_folders(into: &std::path::Path, relative: &std::path::Path) -> io::Result<()> {
    let mut folder = into.to_path_buf();
    for part in relative.components() {
        folder.push(part);
        if folder.is_dir() {
            continue;
        }
        std::fs::create_dir(&folder)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o755))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{write::GzEncoder, Compression};
    use std::io::Cursor;

    const PROGRAM: &[u8] = b"\xcf\xfa\xed\xfe a program";

    /// A tar.gz of `(path, kind, data)` members, the path written as given, `..` and all.
    fn tar_gz(members: &[(&str, tar::EntryType, &[u8])]) -> Vec<u8> {
        let mut builder = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
        for (path, kind, data) in members {
            let mut header = tar::Header::new_gnu();
            header.as_old_mut().name[..path.len()].copy_from_slice(path.as_bytes());
            header.set_entry_type(*kind);
            header.set_mode(0o755);
            header.set_size(data.len() as u64);
            if *kind == tar::EntryType::Symlink {
                header.set_link_name("/bin/sh").unwrap();
            }
            header.set_cksum();
            builder.append(&header, *data).unwrap();
        }
        builder.into_inner().unwrap().finish().unwrap()
    }

    fn zip(members: &[(&str, &[u8])]) -> Vec<u8> {
        use zip::write::SimpleFileOptions;
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let options =
            || SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        for (path, data) in members {
            if path.ends_with('/') {
                writer.add_directory(*path, options()).unwrap();
            } else {
                writer.start_file(*path, options()).unwrap();
                writer.write_all(data).unwrap();
            }
        }
        writer.finish().unwrap().into_inner()
    }

    fn taken(format: Format, archive: Vec<u8>, name: &str) -> Result<Vec<u8>, String> {
        let mut out = Vec::new();
        let size = extract(format, Cursor::new(archive), name, &mut out)?;
        assert_eq!(size, out.len() as u64);
        Ok(out)
    }

    /// A Linux app's archive unpacks as its folder, its programs executable and nothing else,
    /// and one that would write outside it, link or hold a device writes nothing.
    #[cfg(unix)]
    #[test]
    fn a_whole_linux_app_unpacks_its_files_with_only_their_execute_bits() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("rdx-tree-tar-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let unpack = |name: &str, archive: Vec<u8>| {
            let into = root.join(name);
            std::fs::create_dir_all(&into).unwrap();
            extract_tree_tar_gz(Cursor::new(archive), &into).map(|files| (into, files))
        };
        let mut builder = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
        for (path, mode, data) in [
            ("RDX/rdx", 0o4700, PROGRAM),
            ("RDX/rdx-component.json", 0o600, b"{}" as &[u8]),
        ] {
            let mut header = tar::Header::new_gnu();
            header.set_path(path).unwrap();
            header.set_mode(mode);
            header.set_size(data.len() as u64);
            header.set_cksum();
            builder.append(&header, data).unwrap();
        }
        let good = builder.into_inner().unwrap().finish().unwrap();
        let (into, files) = unpack("good", good).unwrap();
        // A folder takes 0755 whatever the umask: under 002 a folder others' group can change is
        // one the bundled rdx then refuses as its app.
        // SAFETY: umask only sets this process's mask; it is put back below.
        let previous = unsafe { libc::umask(0o002) };
        let unpacked = unpack(
            "loose",
            tar_gz(&[("RDX/Components/archive", tar::EntryType::Regular, b"x")]),
        );
        unsafe { libc::umask(previous) };
        let (loose, _) = unpacked.unwrap();
        let folder_mode = |path: &str| {
            std::fs::metadata(loose.join(path))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777
        };
        assert_eq!(
            (folder_mode("RDX"), folder_mode("RDX/Components")),
            (0o755, 0o755)
        );
        let mode = |path: &str| {
            std::fs::metadata(into.join(path))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777
        };
        assert_eq!(files.len(), 2);
        assert_eq!(std::fs::read(into.join("RDX/rdx")).unwrap(), PROGRAM);
        assert_eq!(
            (mode("RDX/rdx"), mode("RDX/rdx-component.json")),
            (0o755, 0o644)
        );
        use tar::EntryType::{Regular, Symlink};
        for (name, archive) in [
            (
                "climbs",
                tar_gz(&[("RDX/rdx", Regular, PROGRAM), ("../evil", Regular, b"x")]),
            ),
            ("absolute", tar_gz(&[("/evil", Regular, b"x")])),
            (
                "links",
                tar_gz(&[("RDX/rdx", Regular, PROGRAM), ("RDX/sh", Symlink, b"")]),
            ),
            ("device", tar_gz(&[("RDX/dev", tar::EntryType::Char, b"")])),
        ] {
            assert_eq!(unpack(name, archive).unwrap_err(), UNSAFE_MEMBER, "{name}");
            assert_eq!(
                std::fs::read_dir(root.join(name)).unwrap().count(),
                0,
                "{name}"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_whole_app_is_unpacked_only_when_every_member_stays_inside_it() {
        let root = std::env::temp_dir().join(format!("rdx-tree-zip-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let unpack = |name: &str, archive: Vec<u8>| {
            let into = root.join(name);
            std::fs::create_dir_all(&into).unwrap();
            extract_tree_zip(Cursor::new(archive), &into).map(|files| (into, files))
        };
        let (into, files) = unpack(
            "good",
            zip(&[
                ("rdx.exe", PROGRAM),
                ("Components/", b""),
                ("Components/a.tar.gz", b"x"),
            ]),
        )
        .unwrap();
        assert_eq!(files.len(), 2);
        assert_eq!(std::fs::read(into.join("rdx.exe")).unwrap(), PROGRAM);
        assert_eq!(
            std::fs::read(into.join("Components/a.tar.gz")).unwrap(),
            b"x"
        );
        for (name, archive) in [
            ("climbs", zip(&[("rdx.exe", PROGRAM), ("../evil", b"x")])),
            ("rooted", zip(&[("C:/evil", b"x")])),
            ("absolute", zip(&[("/evil", b"x")])),
        ] {
            assert_eq!(unpack(name, archive).unwrap_err(), UNSAFE_MEMBER, "{name}");
            assert_eq!(
                std::fs::read_dir(root.join(name)).unwrap().count(),
                0,
                "{name} wrote"
            );
        }
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        writer
            .add_symlink(
                "rdx.exe",
                "C:\\Windows\\notepad.exe",
                zip::write::SimpleFileOptions::default(),
            )
            .unwrap();
        let linked = writer.finish().unwrap().into_inner();
        assert_eq!(unpack("linked", linked).unwrap_err(), UNSAFE_MEMBER);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_program_at_the_root_is_taken_and_other_plain_members_stay_behind() {
        use tar::EntryType::{Directory, Regular};
        let archive = tar_gz(&[
            ("./", Directory, b""),
            ("._rdx", Regular, b"attributes"),
            ("./rdx", Regular, PROGRAM),
            ("docs/rdx", Regular, b"not the program"),
        ]);
        assert_eq!(taken(Format::TarGz, archive, "rdx").unwrap(), PROGRAM);
        let archive = zip(&[("docs/", b""), ("rdx.exe", PROGRAM), ("README.txt", b"x")]);
        assert_eq!(taken(Format::Zip, archive, "rdx.exe").unwrap(), PROGRAM);
    }

    #[test]
    fn a_path_outside_the_archive_or_a_link_refuses_the_whole_archive() {
        use tar::EntryType::{Link, Regular, Symlink};
        let tars = [
            tar_gz(&[("rdx", Regular, PROGRAM), ("../rdx", Regular, b"x")]),
            tar_gz(&[("/tmp/rdx", Regular, b"x"), ("rdx", Regular, PROGRAM)]),
            tar_gz(&[("rdx", Symlink, b"")]),
            tar_gz(&[("rdx", Regular, PROGRAM), ("other", Link, b"")]),
        ];
        for archive in tars {
            assert_eq!(
                taken(Format::TarGz, archive, "rdx"),
                Err(UNSAFE_MEMBER.into())
            );
        }
        let zips = [
            zip(&[("rdx.exe", PROGRAM), ("..\\rdx.exe", b"x")]),
            zip(&[("rdx.exe", PROGRAM), ("C:rdx.exe", b"x")]),
            zip(&[("rdx.exe", PROGRAM), ("/rdx.exe", b"x")]),
        ];
        for archive in zips {
            assert_eq!(
                taken(Format::Zip, archive, "rdx.exe"),
                Err(UNSAFE_MEMBER.into())
            );
        }
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default();
        writer
            .add_symlink("rdx.exe", "C:\\Windows\\notepad.exe", options)
            .unwrap();
        let linked = writer.finish().unwrap().into_inner();
        assert_eq!(
            taken(Format::Zip, linked, "rdx.exe"),
            Err(UNSAFE_MEMBER.into())
        );
    }

    #[test]
    fn an_archive_without_the_program_or_with_it_twice_is_refused() {
        use tar::EntryType::Regular;
        let nested = tar_gz(&[("bin/rdx", Regular, PROGRAM)]);
        assert_eq!(taken(Format::TarGz, nested, "rdx"), Err(missing("rdx")));
        let twice_over = tar_gz(&[("rdx", Regular, PROGRAM), ("./rdx", Regular, PROGRAM)]);
        assert_eq!(taken(Format::TarGz, twice_over, "rdx"), Err(twice("rdx")));
        let empty = zip(&[]);
        assert_eq!(
            taken(Format::Zip, empty, "rdx.exe"),
            Err(missing("rdx.exe"))
        );
        let folder = zip(&[("rdx.exe/", b"")]);
        assert_eq!(
            taken(Format::Zip, folder, "rdx.exe"),
            Err(missing("rdx.exe"))
        );
        let wrong_format = zip(&[("rdx", PROGRAM)]);
        assert!(taken(Format::TarGz, wrong_format, "rdx")
            .unwrap_err()
            .contains("could not be read"));
    }

    #[test]
    fn a_program_declared_larger_than_the_cap_is_refused_before_it_is_read() {
        // A tar header that claims more than the cap, with no data behind it: only the
        // declared size can refuse it, as reading would end early instead.
        let mut header = tar::Header::new_gnu();
        header.set_path("rdx").unwrap();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_size(MAX_ARTIFACT_BYTES + 1);
        header.set_cksum();
        let mut raw = header.as_bytes().to_vec();
        raw.extend_from_slice(&[0; 1024]);
        let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
        encoder.write_all(&raw).unwrap();
        let archive = encoder.finish().unwrap();
        assert_eq!(taken(Format::TarGz, archive, "rdx"), Err(TOO_LARGE.into()));

        // A zip whose headers claim more than the cap for a small member: the uncompressed
        // size sits 22 bytes into the local header and 24 into the central directory's.
        let mut archive = zip(&[("rdx.exe", PROGRAM)]);
        let claimed = u32::try_from(MAX_ARTIFACT_BYTES + 1).unwrap().to_le_bytes();
        for (signature, offset) in [(b"PK\x03\x04", 22), (b"PK\x01\x02", 24)] {
            let start = archive
                .windows(4)
                .position(|window| window == signature)
                .unwrap()
                + offset;
            archive[start..start + 4].copy_from_slice(&claimed);
        }
        assert_eq!(
            taken(Format::Zip, archive, "rdx.exe"),
            Err(TOO_LARGE.into())
        );
    }
}
