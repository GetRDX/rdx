use super::*;
use std::ffi::CStr;

/// The host's manifest, at `resources/rdx-component.json`.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    component: String,
    version: String,
    channel: String,
    architecture: String,
    control_protocol: u8,
    session_protocol: u8,
    media_abi: u8,
}

/// The RDX app's manifest, at the tree's top beside its one program, as
/// `scripts/package_linux_app.py` writes it: the owner wire and Direct in place of the media ABI.
#[derive(serde::Deserialize)]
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

/// The architecture a component is built for, as its manifest names it, and the ELF machine of
/// its programs: the host's and the RDX app's are this computer's.
fn architecture_of(_component: Component) -> (&'static str, u16) {
    if cfg!(target_arch = "aarch64") {
        ("aarch64", 183)
    } else {
        ("x86_64", 62)
    }
}

/// Why a manifest was not read.
enum Unread {
    /// There is none to read: it is gone, it is not a regular file, or it is not JSON at all.
    Damaged(io::Error),
    /// One is there and is refused: JSON of another shape (a field this build does not know, as
    /// a newer build's manifest may hold), a file with more than one name, a mode others may
    /// change or a size past the limit, or a read that failed.
    Refused(io::Error),
}

impl Unread {
    fn into_error(self) -> io::Error {
        match self {
            Self::Damaged(error) | Self::Refused(error) => error,
        }
    }
}

fn read_manifest<T: serde::de::DeserializeOwned>(root: &File, relative: &str) -> Result<T, Unread> {
    // Gone, or a link in its place, which `O_NOFOLLOW` will not open.
    let mut file =
        open_relative_file(root, relative).map_err(|error| match error.raw_os_error() {
            Some(libc::ENOENT | libc::ELOOP) => Unread::Damaged(error),
            _ => Unread::Refused(error),
        })?;
    let metadata = file.metadata().map_err(Unread::Refused)?;
    if !metadata.is_file() {
        return Err(Unread::Damaged(failure(
            "integrity",
            "invalid Linux component manifest file",
        )));
    }
    if metadata.nlink() != 1 || metadata.len() > 4096 || !safe_mode(metadata.mode() & 0o7777, false)
    {
        return Err(Unread::Refused(failure(
            "integrity",
            "invalid Linux component manifest file",
        )));
    }
    let mut bytes = Vec::new();
    Read::by_ref(&mut file)
        .take(4097)
        .read_to_end(&mut bytes)
        .map_err(Unread::Refused)?;
    if bytes.len() > 4096 {
        return Err(Unread::Refused(failure(
            "integrity",
            "Linux manifest exceeds its limit",
        )));
    }
    serde_json::from_slice(&bytes).map_err(|error| {
        let invalid = failure("integrity", "invalid Linux component manifest");
        match error.classify() {
            serde_json::error::Category::Syntax | serde_json::error::Category::Eof => {
                Unread::Damaged(invalid)
            }
            serde_json::error::Category::Data | serde_json::error::Category::Io => {
                Unread::Refused(invalid)
            }
        }
    })
}

/// What an installed component's manifest names: its component, channel and architecture, and
/// its versions.
struct Named {
    component: String,
    channel: String,
    architecture: String,
    profile: ComponentProfile,
}

/// The versions an installed component of this channel names, whatever they are, once its
/// manifest says it is `pin`'s component of this channel and architecture.
fn owned_manifest(root: &File, wanted: Component) -> io::Result<ComponentProfile> {
    owned_by_name(
        read_named(root, wanted).map_err(Unread::into_error)?,
        wanted,
    )
}

/// Reads the manifest of `wanted` in `root`, whatever it names.
fn read_named(root: &File, wanted: Component) -> Result<Named, Unread> {
    let (component, channel, architecture, profile) = match wanted {
        Component::App => {
            let manifest: AppManifest = read_manifest(root, "rdx-component.json")?;
            let profile = ComponentProfile {
                version: manifest.version,
                control_protocol: manifest.control_protocol,
                session_protocol: manifest.session_protocol,
                media_abi: None,
                owner_wire: Some(manifest.owner_wire),
                direct_version: Some(manifest.direct_version),
            };
            (
                manifest.component,
                manifest.channel,
                manifest.architecture,
                profile,
            )
        }
        Component::Host => {
            let manifest: Manifest = read_manifest(root, "resources/rdx-component.json")?;
            let profile = ComponentProfile {
                version: manifest.version,
                control_protocol: manifest.control_protocol,
                session_protocol: manifest.session_protocol,
                media_abi: Some(manifest.media_abi),
                owner_wire: None,
                direct_version: None,
            };
            (
                manifest.component,
                manifest.channel,
                manifest.architecture,
                profile,
            )
        }
    };
    Ok(Named {
        component,
        channel,
        architecture,
        profile,
    })
}

/// The versions `named` holds, once it names `wanted` of this channel and architecture.
fn owned_by_name(named: Named, wanted: Component) -> io::Result<ComponentProfile> {
    if named.component != wanted.name()
        || named.channel != rdx_control::CHANNEL
        || named.architecture != architecture_of(wanted).0
    {
        return Err(failure(
            "integrity",
            "Linux component belongs to another channel",
        ));
    }
    Ok(named.profile)
}

/// Reads an installed component of this channel whatever its version.
pub(super) fn owned_profile(path: &Path, pin: &ArtifactPin) -> io::Result<ComponentProfile> {
    owned_manifest(&open_directory(path)?, pin.component)
}

/// What a repair reads of the copy at `path`, the place `pin`'s component is installed: its
/// versions where its manifest names that component of this channel and architecture, and
/// none where there is no manifest to read (gone, not a regular file, or not JSON at all),
/// which is a damaged copy of rdx's own, as one whose signature no longer verifies is on
/// macOS. A manifest that names another channel, component or architecture, JSON that is not
/// this build's manifest (a newer build's may hold a field this one does not know), one
/// `read_manifest` refuses for its names, mode or size, or a folder that cannot be opened, is
/// an error: that copy is not the repair's to replace.
pub(super) fn repair_profile(
    path: &Path,
    pin: &ArtifactPin,
) -> io::Result<Option<ComponentProfile>> {
    let root = open_directory(path)?;
    match read_named(&root, pin.component) {
        Ok(named) => owned_by_name(named, pin.component).map(Some),
        Err(Unread::Damaged(_)) => Ok(None),
        Err(Unread::Refused(error)) => Err(error),
    }
}

pub(super) fn verify_app(path: &Path, pin: &ArtifactPin) -> io::Result<()> {
    verify_tree(path, pin.component, &pin_profile(pin))?;
    reject_symlinks(&open_directory(path)?)
}

/// What this build's own app names in its manifest: the build the bundled `rdx` came with.
#[cfg_attr(not(feature = "in-app"), allow(dead_code))]
fn own_app_profile() -> ComponentProfile {
    ComponentProfile {
        version: env!("CARGO_PKG_VERSION").to_owned(),
        control_protocol: Component::App.control_protocol(),
        session_protocol: rdx_control::SESSION_PROTOCOL,
        media_abi: None,
        owner_wire: Some(rdx_control::client_owner::wire::PROTOCOL),
        direct_version: Some(crate::component::APP_DIRECT_VERSION),
    }
}

/// The folder the bundled `rdx` runs from, as its app: the app's manifest names this build's
/// channel, version, architecture and protocols, its program is an ELF program of this
/// architecture, and neither the program nor the folder can be changed by anyone but this
/// user and the system (`app_cli::is_trusted`, the rule the app holds this `rdx` to). No
/// digest is compared: whoever can replace files in that folder can already replace this
/// `rdx`. The folder also holds this `rdx` and the host's archive, so it is not held to
/// having nothing else in it.
#[cfg_attr(not(feature = "in-app"), allow(dead_code))]
pub(super) fn verify_bundled_app(path: &Path) -> io::Result<()> {
    let program = path.join(crate::component::LINUX_APP_EXECUTABLE);
    if !rdx_session::lan::app_cli::is_trusted(&program) {
        return Err(failure(
            "integrity",
            "the RDX app beside this rdx is in a folder others can change",
        ));
    }
    verify_tree(path, Component::App, &own_app_profile())
}

/// The app an update downloaded: a manifest of this channel and architecture that names the
/// published `version`, with `rdx-app-linux` and `rdx-interface` ELF programs of this
/// architecture. Its protocols are not compared with this build's: they are the new build's own.
#[cfg_attr(not(feature = "in-app"), allow(dead_code))]
pub(super) fn verify_new_app(path: &Path, version: &str) -> io::Result<()> {
    let root = open_directory(path)?;
    if owned_manifest(&root, Component::App)?.version != version {
        return Err(failure(
            "integrity",
            "the downloaded app is not the build the manifest names",
        ));
    }
    check_programs(&root, Component::App)?;
    let machine = architecture_of(Component::App).1;
    let interface = rdx_control::interface::program_in_app(path)
        .ok_or_else(|| failure("integrity", "this channel has no Linux interface"))?;
    let relative = interface
        .strip_prefix(path)
        .ok()
        .and_then(Path::to_str)
        .ok_or_else(|| failure("integrity", "the interface is outside the app's folder"))?;
    check_elf(&root, relative, true, machine)
}

/// `path` holds `component` of this channel and architecture with the versions of
/// `expected`, and its programs are ELF programs of this architecture.
fn verify_tree(path: &Path, component: Component, expected: &ComponentProfile) -> io::Result<()> {
    let root = open_directory(path)?;
    if owned_manifest(&root, component)? != *expected {
        return Err(failure(
            "integrity",
            "incompatible Linux component manifest",
        ));
    }
    check_programs(&root, component)
}

/// The component's programs in `root` are ELF programs of this architecture.
fn check_programs(root: &File, component: Component) -> io::Result<()> {
    // Since issue 402 the host links no media library: a `direct` session needs none.
    let binaries: &[(&str, bool)] = match (component, rdx_control::CHANNEL) {
        (Component::Host, "development" | "release") => &[("rdx-host", true)],
        (Component::App, "development" | "release") => {
            &[(crate::component::LINUX_APP_EXECUTABLE, true)]
        }
        _ => {
            return Err(failure("integrity", "unsupported Linux channel"));
        }
    };
    let machine = architecture_of(component).1;
    for &(relative, executable) in binaries {
        check_elf(root, relative, executable, machine)?;
    }
    Ok(())
}

/// `relative` in `root` is one plain ELF file for `machine`, executable where it must be.
fn check_elf(root: &File, relative: &str, executable: bool, machine: u16) -> io::Result<()> {
    {
        let mut file = open_relative_file(root, relative)?;
        let metadata = file.metadata()?;
        if !metadata.is_file()
            || metadata.nlink() != 1
            || (executable && metadata.mode() & 0o111 == 0)
            || !safe_mode(metadata.mode() & 0o7777, false)
            || metadata.len() > MAX_FILE_BYTES
        {
            return Err(failure("integrity", "invalid Linux component binary"));
        }
        let mut header = [0; 64];
        file.read_exact(&mut header)?;
        let elf_type = u16::from_le_bytes([header[16], header[17]]);
        let valid_type = if executable {
            matches!(elf_type, 2 | 3)
        } else {
            elf_type == 3
        };
        if &header[..7] != b"\x7fELF\x02\x01\x01"
            || !valid_type
            || u16::from_le_bytes([header[18], header[19]]) != machine
            || u32::from_le_bytes(header[20..24].try_into().unwrap()) != 1
            || u16::from_le_bytes([header[52], header[53]]) != 64
        {
            return Err(failure(
                "integrity",
                "Linux component binary is not ELF for this architecture",
            ));
        }
    }
    Ok(())
}

/// The host's tree and the app's hold no link: each is a few plain files.
fn reject_symlinks(root: &File) -> io::Result<()> {
    let mut entries = Vec::new();
    collect(root, ".", &mut entries, 0, &mut || Ok(false))?;
    for relative in entries {
        if metadata(root, &relative)?.file_type().is_symlink() {
            return Err(failure(
                "integrity",
                "Linux component tree contains a symlink",
            ));
        }
    }
    Ok(())
}

pub(super) fn prepare_root(root: &Path, fixture: bool) -> io::Result<()> {
    if !fixture {
        let home = root
            .ancestors()
            .nth(4)
            .ok_or_else(|| failure("integrity", "invalid Linux channel root"))?;
        if home.canonicalize()? != home
            || root != home.join(".local/share/rdx").join(rdx_control::CHANNEL)
        {
            return Err(failure("integrity", "noncanonical Linux channel root"));
        }
        let mut directory = open_directory(home)?;
        let metadata = directory.metadata()?;
        if metadata.uid() != unsafe { libc::geteuid() } || metadata.mode() & 0o7022 != 0 {
            return Err(failure(
                "destination_conflict",
                "unsafe Linux home directory",
            ));
        }
        for name in [".local", "share", "rdx", rdx_control::CHANNEL] {
            match mkdir_at(&directory, name, 0o700) {
                Ok(()) => (),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
                Err(error) => return Err(error),
            }
            directory = open_directory_at(&directory, name)?;
            let metadata = directory.metadata()?;
            if metadata.uid() != unsafe { libc::geteuid() } || metadata.mode() & 0o7022 != 0 {
                return Err(failure(
                    "destination_conflict",
                    "unsafe Linux channel ancestor",
                ));
            }
        }
    }
    let metadata = open_directory(root)?.metadata()?;
    if metadata.uid() != unsafe { libc::geteuid() } || metadata.mode() & 0o7077 != 0 {
        return Err(failure(
            "destination_conflict",
            "Linux channel root must be private",
        ));
    }
    Ok(())
}

fn stat_at(parent: &File, name: &str) -> io::Result<libc::stat> {
    let name = c_name(name)?;
    let mut metadata = std::mem::MaybeUninit::uninit();
    if unsafe {
        libc::fstatat(
            parent.as_raw_fd(),
            name.as_ptr(),
            metadata.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { metadata.assume_init() })
}

fn checked_kind(metadata: &libc::stat) -> io::Result<u8> {
    let kind = match metadata.st_mode & libc::S_IFMT {
        libc::S_IFDIR => b'D',
        libc::S_IFREG if metadata.st_nlink == 1 => b'F',
        libc::S_IFLNK if metadata.st_nlink == 1 => b'L',
        _ => {
            return Err(failure(
                "integrity",
                "unsupported Linux tree entry or link count",
            ))
        }
    };
    if !safe_mode(metadata.st_mode & 0o7777, kind == b'L') {
        return Err(failure("integrity", "unsafe Linux tree mode"));
    }
    Ok(kind)
}

fn collect(
    directory: &File,
    relative: &str,
    entries: &mut Vec<String>,
    depth: u16,
    cancelled: &mut dyn FnMut() -> io::Result<bool>,
) -> io::Result<()> {
    if depth > MAX_DEPTH {
        return Err(failure("integrity", "tree depth exceeds its limit"));
    }
    let fd = unsafe { libc::fcntl(directory.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let stream = unsafe { libc::fdopendir(fd) };
    if stream.is_null() {
        unsafe {
            libc::close(fd);
        }
        return Err(io::Error::last_os_error());
    }
    struct Directory(*mut libc::DIR);
    impl Drop for Directory {
        fn drop(&mut self) {
            unsafe {
                libc::closedir(self.0);
            }
        }
    }
    let stream = Directory(stream);
    loop {
        check_cancelled(cancelled)?;
        unsafe {
            *libc::__errno_location() = 0;
        }
        let entry = unsafe { libc::readdir(stream.0) };
        if entry.is_null() {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(0) {
                return Err(error);
            }
            break;
        }
        let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) }.to_bytes();
        if name == b"." || name == b".." {
            continue;
        }
        let name = std::str::from_utf8(name)
            .ok()
            .filter(|name| name.is_ascii())
            .ok_or_else(|| failure("integrity", "unsupported Linux tree path"))?;
        let path = format!("{relative}/{name}");
        if path.len() > MAX_PATH_BYTES as usize || entries.len() >= MAX_ENTRIES as usize {
            return Err(failure("integrity", "tree shape exceeds its limit"));
        }
        let metadata = stat_at(directory, name)?;
        let kind = checked_kind(&metadata)?;
        entries.push(path.clone());
        if kind == b'D' {
            collect(
                &open_directory_at(directory, name)?,
                &path,
                entries,
                depth + 1,
                cancelled,
            )?;
        }
    }
    Ok(())
}

pub(super) fn collect_tree(
    root: &File,
    name: &str,
    cancelled: &mut dyn FnMut() -> io::Result<bool>,
) -> io::Result<Vec<(String, PathBuf)>> {
    let mut entries = vec![name.to_owned()];
    collect(root, name, &mut entries, 0, cancelled)?;
    Ok(entries
        .into_iter()
        .map(|relative| (relative, PathBuf::new()))
        .collect())
}

fn parent_at(root: &File, relative: &str) -> io::Result<(File, CString)> {
    let mut parent = root.try_clone()?;
    let mut parts = relative.split('/').peekable();
    while let Some(part) = parts.next() {
        if parts.peek().is_none() {
            return Ok((parent, c_name(if part.is_empty() { "." } else { part })?));
        }
        parent = open_directory_at(&parent, part)?;
    }
    Err(failure("integrity", "empty tree path"))
}

pub(super) fn metadata(root: &File, relative: &str) -> io::Result<fs::Metadata> {
    let (parent, name) = parent_at(root, relative)?;
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let metadata = unsafe { File::from_raw_fd(fd) }.metadata()?;
    if (!metadata.is_dir() && metadata.nlink() != 1)
        || !safe_mode(metadata.mode() & 0o7777, metadata.file_type().is_symlink())
        || metadata.uid() != unsafe { libc::geteuid() }
    {
        return Err(failure(
            "integrity",
            "unsafe Linux tree ownership, link count or mode",
        ));
    }
    Ok(metadata)
}

pub(super) fn read_link(root: &File, relative: &str) -> io::Result<PathBuf> {
    let (parent, name) = parent_at(root, relative)?;
    let mut bytes = vec![0u8; MAX_PATH_BYTES as usize + 1];
    let count = unsafe {
        libc::readlinkat(
            parent.as_raw_fd(),
            name.as_ptr(),
            bytes.as_mut_ptr().cast(),
            bytes.len(),
        )
    };
    if count < 0 {
        return Err(io::Error::last_os_error());
    }
    bytes.truncate(count as usize);
    if bytes.len() > MAX_PATH_BYTES as usize || !bytes.is_ascii() {
        return Err(failure("integrity", "unsupported Linux tree link"));
    }
    Ok(PathBuf::from(
        String::from_utf8(bytes).map_err(|_| failure("integrity", "invalid tree link"))?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// The host's tree, as scripts/package_linux_app.py --component host stages it: its program
    /// for this computer's architecture and its manifest under `resources/`. It needs no media
    /// library since issue 402; a program for another architecture or a link is refused.
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    #[test]
    fn the_host_needs_its_manifest_and_a_program_for_this_architecture() -> io::Result<()> {
        let (triple, arch, machine, other) = if cfg!(target_arch = "aarch64") {
            ("aarch64-unknown-linux-gnu", "aarch64", 183u16, 62u16)
        } else {
            ("x86_64-unknown-linux-gnu", "x86_64", 62u16, 183u16)
        };
        let root = std::env::temp_dir().join(format!(
            "rdx-host-app-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(root.join("resources"))?;
        // New files and folders take their mode from the umask, and a group-writable one is
        // refused, so the fixture sets every mode it depends on.
        for directory in [root.clone(), root.join("resources")] {
            fs::set_permissions(directory, fs::Permissions::from_mode(0o755))?;
        }
        let pin: ArtifactPin = serde_json::from_value(serde_json::json!({
            "component":"host", "version":env!("CARGO_PKG_VERSION"),
            "rust_target":triple, "component_architecture":arch,
            "control_protocol":rdx_control::CONTROL_PROTOCOL,
            "session_protocol":rdx_control::SESSION_PROTOCOL, "media_abi":rdx_control::MEDIA_ABI,
            "app_name":Component::Host.app_name()?, "url":"https://example.invalid/host.app.tar.gz",
            "compressed_bytes":1, "archive_sha256":"0".repeat(64), "tree_sha256":"0".repeat(64),
            "max_expanded_bytes":1, "max_entries":1, "max_file_bytes":1,
            "max_path_bytes":128, "max_depth":8
        }))
        .unwrap();
        let mut header = [0u8; 64];
        header[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        header[16..18].copy_from_slice(&3u16.to_le_bytes());
        header[18..20].copy_from_slice(&machine.to_le_bytes());
        header[20..24].copy_from_slice(&1u32.to_le_bytes());
        header[52..54].copy_from_slice(&64u16.to_le_bytes());
        fs::write(root.join("rdx-host"), header)?;
        fs::set_permissions(root.join("rdx-host"), fs::Permissions::from_mode(0o755))?;
        let no_manifest = verify_app(&root, &pin);
        fs::write(
            root.join("resources/rdx-component.json"),
            serde_json::to_vec(&serde_json::json!({
                "component":"host", "version":pin.version, "channel":rdx_control::CHANNEL,
                "architecture":arch, "control_protocol":pin.control_protocol,
                "session_protocol":pin.session_protocol, "media_abi":pin.media_abi
            }))
            .unwrap(),
        )?;
        fs::set_permissions(
            root.join("resources/rdx-component.json"),
            fs::Permissions::from_mode(0o644),
        )?;
        let complete = verify_app(&root, &pin);
        header[18..20].copy_from_slice(&other.to_le_bytes());
        fs::write(root.join("rdx-host"), header)?;
        let other_architecture = verify_app(&root, &pin);
        header[18..20].copy_from_slice(&machine.to_le_bytes());
        fs::write(root.join("rdx-host"), header)?;
        std::os::unix::fs::symlink("rdx-host", root.join("alias"))?;
        let linked = verify_app(&root, &pin);
        fs::remove_dir_all(root)?;
        assert!(no_manifest.is_err());
        complete?;
        assert!(other_architecture.is_err());
        assert!(linked.is_err());
        Ok(())
    }

    /// The RDX app's tree, as scripts/package_linux_app.py stages it: its manifest and its one
    /// program side by side, the program built for this computer's architecture. Anything else
    /// is refused, whatever its tree hash: the pin is checked by the caller.
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    #[test]
    fn the_app_needs_its_manifest_and_a_program_for_this_architecture() -> io::Result<()> {
        if rdx_control::CHANNEL != "development" {
            return Ok(());
        }
        let (machine, other, architecture, triple) = if cfg!(target_arch = "x86_64") {
            (62u16, 183u16, "x86_64", "x86_64-unknown-linux-gnu")
        } else {
            (183, 62, "aarch64", "aarch64-unknown-linux-gnu")
        };
        let root = std::env::temp_dir().join(format!("rdx-linux-app-{}", rdx_control::nonce()?));
        fs::create_dir(&root)?;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o755))?;
        let pin: ArtifactPin = serde_json::from_value(serde_json::json!({
            "component":"app", "version":env!("CARGO_PKG_VERSION"), "rust_target":triple,
            "component_architecture":architecture, "control_protocol":Component::App.control_protocol(),
            "owner_wire":rdx_control::client_owner::wire::PROTOCOL,
            "session_protocol":rdx_control::SESSION_PROTOCOL,
            "direct_version":crate::component::APP_DIRECT_VERSION,
            "app_name":Component::App.app_name()?, "url":"",
            "compressed_bytes":1, "archive_sha256":"0".repeat(64), "tree_sha256":"0".repeat(64),
            "max_expanded_bytes":1, "max_entries":1, "max_file_bytes":1,
            "max_path_bytes":128, "max_depth":8
        }))
        .unwrap();
        let manifest = serde_json::json!({
            "component":"app", "version":pin.version, "channel":rdx_control::CHANNEL,
            "architecture":architecture, "control_protocol":pin.control_protocol,
            "owner_wire":pin.owner_wire, "session_protocol":pin.session_protocol,
            "direct_version":pin.direct_version
        });
        let write = |name: &str, bytes: &[u8], mode: u32| -> io::Result<()> {
            fs::write(root.join(name), bytes)?;
            fs::set_permissions(root.join(name), fs::Permissions::from_mode(mode))
        };
        let program = |machine: u16| {
            let mut header = [0u8; 64];
            header[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
            header[16..18].copy_from_slice(&3u16.to_le_bytes());
            header[18..20].copy_from_slice(&machine.to_le_bytes());
            header[20..24].copy_from_slice(&1u32.to_le_bytes());
            header[52..54].copy_from_slice(&64u16.to_le_bytes());
            header
        };
        write("rdx-component.json", &serde_json::to_vec(&manifest)?, 0o644)?;
        let missing_program = verify_app(&root, &pin).is_err();
        write("rdx-app-linux", &program(other), 0o755)?;
        let other_architecture = verify_app(&root, &pin).is_err();
        write("rdx-app-linux", &program(machine), 0o644)?;
        let not_executable = verify_app(&root, &pin).is_err();
        write("rdx-app-linux", &program(machine), 0o755)?;
        let accepted = verify_app(&root, &pin);
        let mut refusals = Vec::new();
        for (field, value) in [
            ("media_abi", serde_json::json!(rdx_control::MEDIA_ABI)),
            ("channel", serde_json::json!("release")),
            ("architecture", serde_json::json!("riscv64")),
            ("direct_version", serde_json::json!(1)),
            ("owner_wire", serde_json::json!(1)),
        ] {
            let mut changed = manifest.clone();
            changed[field] = value;
            write("rdx-component.json", &serde_json::to_vec(&changed)?, 0o644)?;
            refusals.push((field, verify_app(&root, &pin).is_err()));
        }
        write("rdx-component.json", &serde_json::to_vec(&manifest)?, 0o644)?;
        std::os::unix::fs::symlink("rdx-app-linux", root.join("alias"))?;
        let with_link = verify_app(&root, &pin).is_err();
        fs::remove_dir_all(&root)?;
        assert!(missing_program, "an app without its program was accepted");
        assert!(
            other_architecture,
            "a program for another architecture was accepted"
        );
        assert!(not_executable, "a program that cannot run was accepted");
        accepted?;
        for (field, refused) in refusals {
            assert!(refused, "a manifest with another {field} was accepted");
        }
        assert!(with_link, "an app tree with a link was accepted");
        Ok(())
    }
}
