//! In-process `GuestOpen`: validates a pasted guest link with `rdx_guest::GuestUrl::parse` and
//! hands it directly to the enclosing RDX app (`RDX.app` via LaunchServices on macOS; sibling
//! `rdx-app-windows.exe --rdx-guest` on Windows).

use rdx_control::app_bridge::{Answer, GuestOpenFailure, Secret};

/// Hands `link` to the RDX app where it reads as a guest link, and says how that went.
pub fn open(link: &Secret) -> Answer {
    if rdx_guest::GuestUrl::parse(link.expose()).is_err() {
        return Answer::Refused {
            sentence: rdx_words::guest::NOT_A_GUEST_LINK.to_owned(),
        };
    }
    Answer::GuestOpened {
        failure: hand(link.expose()).err(),
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn hand(_link: &str) -> Result<(), GuestOpenFailure> {
    Err(GuestOpenFailure::AppMissing)
}

#[cfg(target_os = "macos")]
fn hand(link: &str) -> Result<(), GuestOpenFailure> {
    let app = app()?;
    launch_services::open_with(&app, link)
}

#[cfg(target_os = "windows")]
fn hand(link: &str) -> Result<(), GuestOpenFailure> {
    let app = app()?;
    let mut launch = guest_launch(&app, link)
        .spawn()
        .map_err(|_| GuestOpenFailure::NotHanded)?;
    handed(ended_within(&mut launch, LAUNCH_WITHIN))
}

#[cfg(target_os = "windows")]
const LAUNCH_WITHIN: std::time::Duration = std::time::Duration::from_secs(20);

/// Resolves the RDX app to hand the guest link to.
///
/// In `in-app` builds, directly resolves the enclosing `RDX.app` bundle (macOS) or sibling
/// `rdx-app-windows.exe` (Windows) via [`crate::app_tree::enclosing_app()`] with zero CLI pin
/// lookup. Standalone builds fall back to `installed_viewer::app_to_hand()`.
#[cfg(any(target_os = "macos", target_os = "windows"))]
fn app() -> Result<std::path::PathBuf, GuestOpenFailure> {
    #[cfg(feature = "in-app")]
    {
        let tree = crate::app_tree::enclosing_app().map_err(|_| GuestOpenFailure::AppMissing)?;
        #[cfg(target_os = "macos")]
        {
            Ok(tree)
        }
        #[cfg(target_os = "windows")]
        {
            let exe = tree.join("rdx-app-windows.exe");
            if exe.is_file() {
                Ok(exe)
            } else {
                Err(GuestOpenFailure::AppMissing)
            }
        }
    }
    #[cfg(not(feature = "in-app"))]
    {
        crate::installed_viewer::app_to_hand().map_err(app_failure)
    }
}

#[cfg(all(
    not(feature = "in-app"),
    any(target_os = "macos", target_os = "windows")
))]
fn app_failure(failure: rdx_control::app_bridge::JoinFailure) -> GuestOpenFailure {
    use rdx_control::app_bridge::JoinFailure;
    match failure {
        JoinFailure::AppMissing => GuestOpenFailure::AppMissing,
        JoinFailure::PinMismatch => GuestOpenFailure::PinMismatch,
        _ => GuestOpenFailure::NotHanded,
    }
}

#[cfg(target_os = "macos")]
mod launch_services {
    use super::GuestOpenFailure;
    use std::ffi::c_void;
    use std::path::Path;
    use std::ptr;

    type Reference = *const c_void;
    const UTF8: u32 = 0x0800_0100;
    const LAUNCH_DEFAULTS: u32 = 0x0000_0001;

    #[repr(C)]
    struct ArrayCallBacks {
        _opaque: [u8; 0],
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFTypeArrayCallBacks: ArrayCallBacks;
        fn CFRelease(value: Reference);
        fn CFURLCreateWithBytes(
            allocator: Reference,
            bytes: *const u8,
            length: isize,
            encoding: u32,
            base: Reference,
        ) -> Reference;
        fn CFURLCreateFromFileSystemRepresentation(
            allocator: Reference,
            bytes: *const u8,
            length: isize,
            is_directory: u8,
        ) -> Reference;
        fn CFArrayCreate(
            allocator: Reference,
            values: *const Reference,
            count: isize,
            callbacks: *const ArrayCallBacks,
        ) -> Reference;
    }

    #[repr(C, packed(2))]
    struct LaunchSpec {
        app: Reference,
        items: Reference,
        pass_through: *const c_void,
        flags: u32,
        async_ref: *mut c_void,
    }

    #[link(name = "CoreServices", kind = "framework")]
    unsafe extern "C" {
        fn LSOpenFromURLSpec(spec: *const LaunchSpec, launched: *mut Reference) -> i32;
    }

    struct Owned(Reference);

    impl Owned {
        fn new(value: Reference) -> Option<Self> {
            (!value.is_null()).then_some(Self(value))
        }
    }

    impl Drop for Owned {
        fn drop(&mut self) {
            // SAFETY: created here, non-null, released once.
            unsafe { CFRelease(self.0) };
        }
    }

    pub(super) fn open_with(app: &Path, link: &str) -> Result<(), GuestOpenFailure> {
        let not_handed = GuestOpenFailure::NotHanded;
        let app = app_url(app).ok_or(not_handed)?;
        let item = item_url(link).ok_or(not_handed)?;
        let items = one_item(&item).ok_or(not_handed)?;
        let spec = LaunchSpec {
            app: app.0,
            items: items.0,
            pass_through: ptr::null(),
            flags: LAUNCH_DEFAULTS,
            async_ref: ptr::null_mut(),
        };
        // SAFETY: `spec` holds live CoreFoundation objects outliving the call.
        let status = unsafe { LSOpenFromURLSpec(&spec, ptr::null_mut()) };
        if status == 0 {
            Ok(())
        } else {
            Err(not_handed)
        }
    }

    fn app_url(path: &Path) -> Option<Owned> {
        use std::os::unix::ffi::OsStrExt;
        let bytes = path.as_os_str().as_bytes();
        let length = isize::try_from(bytes.len()).ok()?;
        Owned::new(unsafe {
            CFURLCreateFromFileSystemRepresentation(ptr::null(), bytes.as_ptr(), length, 1)
        })
    }

    fn item_url(link: &str) -> Option<Owned> {
        let length = isize::try_from(link.len()).ok()?;
        Owned::new(unsafe {
            CFURLCreateWithBytes(ptr::null(), link.as_ptr(), length, UTF8, ptr::null())
        })
    }

    fn one_item(item: &Owned) -> Option<Owned> {
        let values = [item.0];
        Owned::new(unsafe {
            CFArrayCreate(
                ptr::null(),
                values.as_ptr(),
                1,
                &raw const kCFTypeArrayCallBacks,
            )
        })
    }
}

#[cfg(target_os = "windows")]
fn guest_launch(app: &std::path::Path, link: &str) -> std::process::Command {
    use std::process::Stdio;
    let mut launch = rdx_windows_lifetime::windowless_command(app);
    launch
        .arg("--rdx-guest")
        .arg(link)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    launch
}

#[cfg(target_os = "windows")]
fn ended_within(
    child: &mut std::process::Child,
    bound: std::time::Duration,
) -> std::io::Result<Option<std::process::ExitStatus>> {
    let deadline = std::time::Instant::now() + bound;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        if std::time::Instant::now() >= deadline {
            return Ok(None);
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

#[cfg(target_os = "windows")]
fn handed(
    ended: std::io::Result<Option<std::process::ExitStatus>>,
) -> Result<(), GuestOpenFailure> {
    match ended {
        Ok(Some(status)) if status.success() => Ok(()),
        _ => Err(GuestOpenFailure::NotHanded),
    }
}
