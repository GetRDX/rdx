//! The pairing store on iOS, through the crate's public calls, as the viewer core uses it in
//! an iOS app. It runs on the iOS simulator (target `aarch64-apple-ios-sim`, a runner of
//! `xcrun simctl spawn <device>`), whose processes see the Mac's own APFS volume: a folder
//! there stands for the app's container. A real device's container is not reached from here.
//!
//! The store's own rules (atomic replacement, refusals of hostile files, durability under
//! faults) are tested on macOS, which runs the same Unix code; what is iOS's alone is that the
//! viewer's side of the store is there, where it is made, and the way to it.
//!
//! The containers are made in `RDX_LAN_TEST_ROOT`, a folder of the Mac's account that nobody
//! else may write to on the whole way from `/` (the simulator's own home is writable by its
//! group, which the store refuses), and the one test of a container under `/var` in
//! `RDX_LAN_TEST_VAR_ROOT`, the account's temporary folder as `/var/folders/...`. A runner
//! hands them in as `SIMCTL_CHILD_RDX_LAN_TEST_ROOT` and `SIMCTL_CHILD_RDX_LAN_TEST_VAR_ROOT`.
#![cfg(all(target_os = "ios", feature = "experimental-lan"))]

use rdx_session::lan::{
    ExperimentalLanHelper, ExperimentalLanHost, ExperimentalStoreChannel, HostIdentity, StoreError,
};
use std::ffi::{c_char, c_int, c_void, CString};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::time::Instant;

const CHANNEL: ExperimentalStoreChannel = ExperimentalStoreChannel::Development;
const PATIENCE: Duration = Duration::from_secs(20);
static CONTAINERS: AtomicU32 = AtomicU32::new(0);

/// A folder that stands for an app's container, with its `Library/Application Support` as an
/// app finds it: the account's own, readable by others and writable by nobody else. Removed
/// with the test.
struct Container(PathBuf);

impl Container {
    fn new() -> Self {
        Self::in_folder("RDX_LAN_TEST_ROOT")
    }

    /// A container in the folder the variable `name` names.
    fn in_folder(name: &str) -> Self {
        let parent = std::env::var_os(name)
            .map(PathBuf::from)
            .unwrap_or_else(|| panic!("{name}: the folder for the test's containers"));
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let count = CONTAINERS.fetch_add(1, Ordering::Relaxed);
        let path = parent.join(format!(
            "rdx-ios-store-{}-{unique}-{count}",
            std::process::id()
        ));
        std::fs::DirBuilder::new()
            .mode(0o755)
            .recursive(true)
            .create(path.join("Library/Application Support"))
            .unwrap();
        Self(path)
    }

    fn application_support(&self) -> PathBuf {
        self.0.join("Library/Application Support")
    }

    /// Where the app keeps its store.
    fn store(&self) -> PathBuf {
        self.application_support().join("RDX/development/LAN")
    }

    /// Every path in the container, to tell that nothing was made in it.
    fn listing(&self) -> Vec<PathBuf> {
        fn walk(folder: &Path, found: &mut Vec<PathBuf>) {
            for entry in std::fs::read_dir(folder).unwrap() {
                let path = entry.unwrap().path();
                found.push(path.clone());
                if std::fs::symlink_metadata(&path).unwrap().is_dir() {
                    walk(&path, found);
                }
            }
        }
        let mut found = Vec::new();
        walk(&self.0, &mut found);
        found.sort();
        found
    }
}

impl Drop for Container {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o7777
}

fn set_mode(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

// Declared in the SDK's sys/acl.h.
unsafe extern "C" {
    fn acl_from_text(text: *const c_char) -> *mut c_void;
    fn acl_set_file(path: *const c_char, kind: c_int, acl: *mut c_void) -> c_int;
    fn acl_free(object: *mut c_void) -> c_int;
}

/// An entry of `path`'s access list that lets everyone add a file to it, as
/// `chmod +a "everyone allow add_file"` writes one (in the list's text, a folder's
/// `add_file` is spelled `write`).
fn grant_to_everyone(path: &Path) {
    const ACL_TYPE_EXTENDED: c_int = 0x100;
    let text = c"!#acl 1\ngroup:ABCDEFAB-CDEF-ABCD-EFAB-CDEF0000000C:everyone:12:allow:write\n";
    let path = CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: both strings end in a nul, and the list is freed once it is set.
    unsafe {
        let acl = acl_from_text(text.as_ptr());
        assert!(!acl.is_null(), "{}", std::io::Error::last_os_error());
        let set = acl_set_file(path.as_ptr(), ACL_TYPE_EXTENDED, acl);
        let error = std::io::Error::last_os_error();
        acl_free(acl);
        assert_eq!(set, 0, "{error}");
    }
}

async fn open_in_container(root: &Path) -> Result<ExperimentalLanHelper, StoreError> {
    let until = Instant::now() + PATIENCE;
    ExperimentalLanHelper::open_in_app_container(root.to_owned(), CHANNEL, until).await
}

/// The store opens on iOS, makes this device's identity once and keeps it: a second opening
/// presents the same key, with no pairing saved, and what the store wrote is the account's
/// alone. Before the store had an iOS backend every opening was refused as unsupported, and
/// an iOS app could save no pairing.
#[test]
fn a_store_opens_on_ios_and_keeps_its_identity_across_openings() {
    let container = Container::new();
    let root = container.store();
    std::fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(&root)
        .unwrap();
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
    runtime().block_on(async {
        let first = ExperimentalLanHelper::open(root.clone(), CHANNEL, Instant::now() + PATIENCE)
            .await
            .expect("the store opens on iOS");
        let key = *first.public_key();
        let saved = first.saved_pairings(Instant::now() + PATIENCE).await;
        assert!(saved.expect("the saved pairings").is_empty());
        drop(first);

        let again = loop {
            let until = Instant::now() + PATIENCE;
            match ExperimentalLanHelper::open(root.clone(), CHANNEL, until).await {
                // The first opening lets go of its role on its own thread.
                Err(StoreError::Busy) => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                opened => break opened.expect("the store opens again"),
            }
        };
        assert_eq!(*again.public_key(), key, "the identity was made anew");
    });
    for name in ["identity.json", "inbound.json", "outbound.json"] {
        assert_eq!(mode(&root.join(name)), 0o600, "{name}");
    }
    assert_eq!(mode(&root), 0o700);
}

/// An app opens its store in its own container with no folder made for it: the opening makes
/// `RDX/<channel>/LAN` under Application Support, each the account's own with mode 0700, and
/// a later opening finds the same identity there. A folder of another shape, of the other
/// channel, or anywhere in the container but its Application Support (its Documents, Caches
/// or tmp) is refused, with nothing made.
#[test]
fn an_app_opens_its_store_in_its_container_with_nothing_made_for_it() {
    let container = Container::new();
    let support = container.application_support();
    let root = container.store();
    runtime().block_on(async {
        for (refused, channel) in [
            (support.join("RDX/release/LAN"), CHANNEL),
            (root.clone(), ExperimentalStoreChannel::Release),
            (support.join("LAN"), CHANNEL),
            (container.0.join("Documents/RDX/development/LAN"), CHANNEL),
            (
                container.0.join("Library/Caches/RDX/development/LAN"),
                CHANNEL,
            ),
            (container.0.join("tmp/RDX/development/LAN"), CHANNEL),
        ] {
            let before = container.listing();
            let opened = ExperimentalLanHelper::open_in_app_container(
                refused.clone(),
                channel,
                Instant::now() + PATIENCE,
            )
            .await;
            assert!(matches!(opened, Err(StoreError::UnsafePath)), "{refused:?}");
            assert_eq!(container.listing(), before, "{refused:?}");
        }

        let first = ExperimentalLanHelper::open_in_app_container(
            root.clone(),
            CHANNEL,
            Instant::now() + PATIENCE,
        )
        .await
        .expect("the store opens in the container");
        let key = *first.public_key();
        drop(first);
        let again = loop {
            let until = Instant::now() + PATIENCE;
            match ExperimentalLanHelper::open_in_app_container(root.clone(), CHANNEL, until).await {
                Err(StoreError::Busy) => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                opened => break opened.expect("the store opens again"),
            }
        };
        assert_eq!(*again.public_key(), key, "the identity was made anew");
    });
    for made in root.ancestors().take(3) {
        assert_eq!(mode(made), 0o700, "{made:?}");
    }
    assert_eq!(mode(&support), 0o755);
}

/// A container that another account could swap or fill is refused, with nothing made in it:
/// a folder on the way that is a link, that others may write to, or whose access list grants
/// anybody anything, above the store's Application Support as well as that folder itself. An
/// iPhone app also runs on a Mac, where such accounts exist. (A list that only denies is
/// let pass: the account's home on the way to these containers has one.)
#[test]
fn a_container_with_a_link_or_a_folder_others_may_write_to_on_the_way_is_refused() {
    enum Change {
        Link,
        Mode(u32),
        Grant,
    }
    let cases = [
        ("Library", Change::Link),
        ("Library", Change::Mode(0o775)),
        ("", Change::Mode(0o757)),
        ("Library/Application Support", Change::Link),
        ("Library/Application Support", Change::Mode(0o777)),
        ("", Change::Grant),
        ("Library", Change::Grant),
    ];
    for (folder, change) in cases {
        let container = Container::new();
        let changed = container.0.join(folder);
        match change {
            Change::Link => {
                let real = container.0.join("elsewhere");
                std::fs::rename(&changed, &real).unwrap();
                std::os::unix::fs::symlink(&real, &changed).unwrap();
            }
            Change::Mode(mode) => set_mode(&changed, mode),
            Change::Grant => grant_to_everyone(&changed),
        }
        let before = container.listing();
        let opened = runtime().block_on(open_in_container(&container.store()));
        assert!(
            matches!(opened, Err(StoreError::UnsafePath)),
            "{folder:?}: {:?}",
            opened.err()
        );
        assert_eq!(container.listing(), before, "{folder:?}");
    }
}

/// The one link the way may take is the system's own `/var`, which is how iOS names an app's
/// container (`/var/mobile/Containers/...`): a container under it opens.
#[test]
fn a_container_named_under_var_opens_through_the_systems_own_link() {
    let container = Container::in_folder("RDX_LAN_TEST_VAR_ROOT");
    assert!(container.0.starts_with("/var/"), "{:?}", container.0);
    let opened = runtime().block_on(open_in_container(&container.store()));
    opened.expect("the store opens under /var");
}

/// The host's side of the store is not there on iOS, whose app pairs and joins but hosts
/// nothing: a host's opening and its identity's are refused as unsupported, and nothing is
/// made in the store's folder.
#[test]
fn the_hosts_side_of_the_store_is_unsupported_on_ios() {
    let container = Container::new();
    let root = container.store();
    std::fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(&root)
        .unwrap();
    runtime().block_on(async {
        let until = Instant::now() + PATIENCE;
        let host = ExperimentalLanHost::open(root.clone(), CHANNEL, until).await;
        assert!(
            matches!(host, Err(StoreError::Unsupported)),
            "a host opened"
        );
        let identity = HostIdentity::open(root.clone(), CHANNEL, until).await;
        assert!(
            matches!(identity, Err(StoreError::Unsupported)),
            "a host identity opened"
        );
    });
    assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
}
