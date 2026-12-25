//! Whether this computer tells a host it joins what it is called, and what that name is.
//!
//! The choice is one setting per installed channel, kept beside the protected LAN store so that
//! reading it never opens pairing storage. A missing file keeps the default, which is to share.
//! A file that cannot be read withholds the name: a choice to keep it private must not be lost
//! to a damaged file. The name is the one this computer's system holds for it, and is never
//! logged.
use super::sibling;
use crate::peer_name::{self, Sharing};
use serde::{Deserialize, Serialize};
#[cfg(feature = "installed-paths")]
use std::io;
use std::path::Path;

const FILE_NAME: &str = "lan-name-sharing.json";
const SCHEMA_VERSION: u8 = 1;
const LIMIT: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Setting {
    On,
    Off,
    /// The setting could not be read: the file is damaged or is not this program's, or the
    /// place it is kept could not be found. The name is withheld, as if sharing were off.
    Unreadable,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    schema_version: u8,
    share: bool,
}

/// The installed channel's setting.
#[cfg(feature = "installed-paths")]
pub fn setting() -> Setting {
    match sibling::channel_directory() {
        Ok(directory) => read_in(&directory),
        Err(_) => Setting::Unreadable,
    }
}

/// The setting kept beside the store at `root`, for a program that is handed its store's root
/// and opens its helper there: the choice it goes by is the one beside that same store, and
/// nothing outside the root's own place is read. The root is the store's own directory, laid
/// out as the installed one is: called `LAN`, in a directory that is this program's. A store
/// with no such place beside it (see [`sibling::beside`]) has no saved choice to go by, and
/// the name is withheld. So is it for a root that is not given whole, from the top, which the
/// store does not open either: what such a root names depends on where the process stands.
pub fn setting_beside(root: &Path) -> Setting {
    match sibling::beside(root).filter(|_| root.is_absolute()) {
        Some(directory) => read_in(directory),
        None => Setting::Unreadable,
    }
}

/// Saves the installed channel's setting for every later join.
#[cfg(feature = "installed-paths")]
pub fn set_installed(share: bool) -> io::Result<()> {
    // The store creates RDX, the channel and LAN its own way, on a computer that never paired
    // too. A channel directory made any other way is one the store later refuses to open.
    super::store::installed_context().map_err(io::Error::other)?;
    write_in(&sibling::channel_directory()?, share)
}

/// What a join from this computer does about its name, by `setting` and the name `local`
/// reads, which is asked for only when the name is to be shared. A person's choice to keep it
/// private, or a saved choice that can no longer be read, withholds it, and a host then drops
/// the name it kept. Only a name that could not be read says nothing either way, so a host
/// keeps the one it has. The setting and the name are read apart, so that a caller can wait
/// for each only so long: a name read that stalls must not count as a choice to withhold.
pub fn sharing(setting: Setting, local: impl FnOnce() -> Option<String>) -> Sharing {
    match setting {
        Setting::Off | Setting::Unreadable => Sharing::Withhold,
        Setting::On => local()
            .as_deref()
            .and_then(peer_name::shape)
            .map_or(Sharing::Unavailable, Sharing::Share),
    }
}

/// This computer's own name as the system holds it, before it is cut to a name.
pub fn local() -> Option<String> {
    system::host_name()
}

fn read_in(directory: &Path) -> Setting {
    let bytes = match sibling::read_private(directory, FILE_NAME, LIMIT) {
        Ok(None) => return Setting::On,
        Ok(Some(bytes)) => bytes,
        Err(_) => return Setting::Unreadable,
    };
    match serde_json::from_slice::<Document>(&bytes) {
        Ok(Document {
            schema_version: SCHEMA_VERSION,
            share,
        }) => {
            if share {
                Setting::On
            } else {
                Setting::Off
            }
        }
        _ => Setting::Unreadable,
    }
}

#[cfg(feature = "installed-paths")]
fn write_in(directory: &Path, share: bool) -> io::Result<()> {
    let bytes = serde_json::to_vec(&Document {
        schema_version: SCHEMA_VERSION,
        share,
    })?;
    sibling::replace(directory, FILE_NAME, &bytes)
}

#[cfg(target_os = "macos")]
mod system {
    use std::ffi::{c_char, c_void, CStr};

    type Reference = *const c_void;
    const UTF8: u32 = 0x0800_0100;
    /// A host name is at most 63 bytes; the rest is room for a longer answer and its end.
    const CAPACITY: usize = 256;

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRelease(value: Reference);
        fn CFStringGetCString(
            string: Reference,
            buffer: *mut c_char,
            size: isize,
            encoding: u32,
        ) -> u8;
    }
    #[link(name = "SystemConfiguration", kind = "framework")]
    unsafe extern "C" {
        fn SCDynamicStoreCopyLocalHostName(store: Reference) -> Reference;
    }

    fn text(buffer: &[c_char; CAPACITY]) -> Option<String> {
        // Both calls end what they wrote with a zero or wrote nothing usable.
        let bytes: Vec<u8> = buffer.iter().map(|c| *c as u8).collect();
        let name = CStr::from_bytes_until_nul(&bytes).ok()?.to_str().ok()?;
        (!name.is_empty()).then(|| name.to_owned())
    }

    /// The name this computer answers to on the local network, set in Sharing settings. It
    /// stays the same on every network, which the name a network hands out does not.
    fn local_host_name() -> Option<String> {
        let name = unsafe { SCDynamicStoreCopyLocalHostName(std::ptr::null()) };
        if name.is_null() {
            return None;
        }
        let mut buffer = [0; CAPACITY];
        let is_copied =
            unsafe { CFStringGetCString(name, buffer.as_mut_ptr(), CAPACITY as isize, UTF8) } != 0;
        unsafe { CFRelease(name) };
        if !is_copied {
            return None;
        }
        text(&buffer)
    }

    /// The kernel's host name without its domain. A computer that was never given a name
    /// answers `localhost`, which names nothing.
    fn kernel_host_name() -> Option<String> {
        let mut buffer = [0; CAPACITY];
        // One byte is kept back so that a name cut at the capacity still ends with a zero.
        if unsafe { libc::gethostname(buffer.as_mut_ptr(), CAPACITY - 1) } != 0 {
            return None;
        }
        let name = text(&buffer)?;
        let label = name.split('.').next().unwrap_or_default();
        let is_name = !label.is_empty() && !label.eq_ignore_ascii_case("localhost");
        is_name.then(|| label.to_owned())
    }

    pub(super) fn host_name() -> Option<String> {
        local_host_name().or_else(kernel_host_name)
    }
}

#[cfg(target_os = "windows")]
mod system {
    /// The computer's DNS host name.
    pub(super) fn host_name() -> Option<String> {
        crate::lan::discovery::computer_name()
    }
}

/// The static host name the system starts with, else the kernel's, which a network may hand
/// out: a host name, as macOS sends its local host name. The pretty name a person may give the
/// computer is not sent, since it often holds that person's own name. Each is read from the
/// file it is kept in, so nothing is started and no bus is asked.
#[cfg(target_os = "linux")]
mod system {
    use std::io::Read;

    const STATIC_NAME: &str = "/etc/hostname";
    const KERNEL_NAME: &str = "/proc/sys/kernel/hostname";
    /// More than either file holds; the rest of a larger one is not read.
    const LIMIT: u64 = 4096;

    fn read(path: &str) -> Option<String> {
        let mut text = String::new();
        let file = std::fs::File::open(path).ok()?;
        file.take(LIMIT).read_to_string(&mut text).ok()?;
        Some(text)
    }

    pub(super) fn host_name() -> Option<String> {
        chosen(read(STATIC_NAME), read(KERNEL_NAME))
    }

    /// The static host name where it names this computer, else the kernel's.
    pub(super) fn chosen(static_name: Option<String>, kernel: Option<String>) -> Option<String> {
        static_name
            .as_deref()
            .and_then(host_label)
            .or_else(|| kernel.as_deref().and_then(host_label))
    }

    /// The host name a file of one holds, without its domain: the first line that is not
    /// blank or a `#` comment. `localhost`, and the kernel's `(none)` for a name never set,
    /// name no computer.
    fn host_label(contents: &str) -> Option<String> {
        let line = contents
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty() && !line.starts_with('#'))?;
        let label = line.split('.').next().unwrap_or_default();
        let is_placeholder =
            label.eq_ignore_ascii_case("localhost") || label.eq_ignore_ascii_case("(none)");
        (!label.is_empty() && !is_placeholder).then(|| label.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lan::sibling::PrivateTestDirectory;

    #[test]
    fn a_missing_setting_shares_and_saved_choices_round_trip() {
        let directory = PrivateTestDirectory::new();
        assert_eq!(read_in(directory.path()), Setting::On);
        write_in(directory.path(), false).unwrap();
        assert_eq!(read_in(directory.path()), Setting::Off);
        assert_eq!(
            std::fs::read(directory.path().join(FILE_NAME)).unwrap(),
            br#"{"schema_version":1,"share":false}"#
        );
        write_in(directory.path(), true).unwrap();
        assert_eq!(read_in(directory.path()), Setting::On);
    }

    #[cfg(unix)]
    #[test]
    fn a_setting_this_program_did_not_write_withholds_the_name() {
        use std::os::unix::fs::PermissionsExt;
        let directory = PrivateTestDirectory::new();
        let path = directory.path().join(FILE_NAME);
        for invalid in [
            &b"not json"[..],
            br#"{"schema_version":2,"share":true}"#,
            br#"{"schema_version":1,"share":true,"extra":1}"#,
            br#"{"schema_version":1}"#,
            &[b' '; LIMIT + 1],
        ] {
            sibling::replace(directory.path(), FILE_NAME, invalid).unwrap();
            assert_eq!(read_in(directory.path()), Setting::Unreadable);
        }
        write_in(directory.path(), true).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o620)).unwrap();
        assert_eq!(read_in(directory.path()), Setting::Unreadable);
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(directory.path().join("elsewhere"), &path).unwrap();
        assert_eq!(read_in(directory.path()), Setting::Unreadable);
    }

    /// A program that is handed its store's root, as the viewer core is, keeps to it. The
    /// setting it goes by is the one beside that root, and opening the store there leaves
    /// nothing beside it.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn a_helper_at_a_given_root_goes_by_the_setting_beside_it_and_leaves_nothing_else() {
        use crate::lan::{
            sibling::TestStorePlace, ExperimentalLanHelper, ExperimentalStoreChannel, StoreError,
        };
        use tokio::time::{Duration, Instant};
        let place = TestStorePlace::new();
        let root = place.root();
        let beside = root.parent().unwrap();
        let soon = || Instant::now() + Duration::from_secs(15);
        // A process owns only a few stores at once, and tests beside this one own some.
        let give_up = Instant::now() + Duration::from_secs(30);
        let helper = loop {
            let channel = ExperimentalStoreChannel::Development;
            match ExperimentalLanHelper::open(root.clone(), channel, soon()).await {
                Err(StoreError::Busy) if Instant::now() < give_up => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                opened => break opened.unwrap(),
            }
        };
        assert!(helper.saved_pairings(soon()).await.unwrap().is_empty());
        // Each choice in turn: a read of any other place would answer the same for both.
        for (share, expected) in [(false, Setting::Off), (true, Setting::On)] {
            write_in(beside, share).unwrap();
            assert_eq!(setting_beside(&root), expected);
        }
        drop(helper);
        let mut left: Vec<_> = std::fs::read_dir(beside)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        left.sort();
        assert_eq!(left, ["LAN", FILE_NAME]);
        // A store with no place of its own beside it has no saved choice to go by, and
        // neither has a root that would be looked for where the process happens to stand.
        assert_eq!(setting_beside(beside), Setting::Unreadable);
        assert_eq!(setting_beside(Path::new("LAN")), Setting::Unreadable);
    }

    #[test]
    fn this_computers_own_name_can_be_read() {
        // The name is somebody's machine name, so a failure here must not print it.
        let is_read = local().is_some_and(|name| !name.is_empty() && !name.contains('\0'));
        assert!(is_read);
    }

    /// A Linux computer sends its static host name, else the kernel's: each without its
    /// domain, and never a placeholder that names no computer.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_linux_computer_reports_its_host_name() {
        let some = |text: &str| Some(text.to_owned());
        let cases = [
            (some("studio.example.com\n"), some("kernel"), Some("studio")),
            (some("# set at install\n\nstudio\n"), None, Some("studio")),
            (some("localhost\n"), some("box.lan\n"), Some("box")),
            (None, some("box\n"), Some("box")),
            (some(""), some("(none)\n"), None),
            (None, some("LOCALHOST.localdomain\n"), None),
            (None, None, None),
        ];
        for (static_name, kernel, expected) in cases {
            let what = format!("{static_name:?} {kernel:?}");
            let name = system::chosen(static_name, kernel);
            assert_eq!(name.as_deref(), expected, "{what}");
        }
    }

    #[test]
    fn a_choice_or_an_unreadable_setting_withholds_and_only_a_readable_name_is_shared() {
        let name = || Some(" synthetic-viewer.example\n".to_owned());
        let nothing_read = || -> Option<String> { panic!("a withheld name was read") };
        let shared = Sharing::Share("synthetic-viewer.example".into());
        assert_eq!(sharing(Setting::On, name), shared);
        assert_eq!(sharing(Setting::On, || None), Sharing::Unavailable);
        let hidden = || Some("\u{200b}".to_owned());
        assert_eq!(sharing(Setting::On, hidden), Sharing::Unavailable);
        assert_eq!(sharing(Setting::Off, nothing_read), Sharing::Withhold);
        assert_eq!(
            sharing(Setting::Unreadable, nothing_read),
            Sharing::Withhold
        );
    }
}
