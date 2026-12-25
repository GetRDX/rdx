//! The preferences of the GPUI interface (`apps/interface`): its
//! theme override, its choice of monospace face and its in-app text size. They are the
//! interface's own, not the viewer's (`viewer-settings.json`), so no `rdx viewer` command and
//! no TUI row exists for them. The text size is the in-app one, read where the operating
//! system gives none (macOS has no system text size); a shell uses it only when the OS gave
//! no factor.
//!
//! Each platform keeps them where its other app preferences live: `CFPreferences` in the
//! interface's own domain on macOS, strings under `HKEY_CURRENT_USER\Software\RDX\<channel>`
//! on Windows, `app-prefs.json` in the channel directory on Linux. The domain is named
//! outright on macOS, never "the current application", because the native viewer may read
//! the theme later. A value that cannot be read, or that this build does not know, takes the
//! default: none of these values grants anything.
//!
//! A run with its own `RDX_STATE_DIR` neither reads nor writes them, as it saves no other
//! setting of the installed channel.

use std::io;

/// Which light or dark look the interface takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Theme {
    /// Follow the operating system.
    #[default]
    System,
    Light,
    Dark,
}

impl Theme {
    fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        match text {
            "system" => Some(Self::System),
            "light" => Some(Self::Light),
            "dark" => Some(Self::Dark),
            _ => None,
        }
    }
}

/// Which monospace face the interface's text uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mono {
    /// JetBrains Mono, shipped with the interface.
    #[default]
    Bundled,
    /// The system's own monospace face.
    System,
}

impl Mono {
    fn as_str(self) -> &'static str {
        match self {
            Self::Bundled => "bundled",
            Self::System => "system",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        match text {
            "bundled" => Some(Self::Bundled),
            "system" => Some(Self::System),
            _ => None,
        }
    }
}

/// The interface's in-app text size, as a percent of the normal size. Only the steps of
/// `STEPS` exist, so a stored value that is not one of them cannot reach a window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextSize(u16);

impl TextSize {
    /// The percents the interface offers: 100% to 200% in 25% steps.
    pub const STEPS: [u16; 5] = [100, 125, 150, 175, 200];

    pub fn percent(self) -> u16 {
        self.0
    }

    /// The factor the percent stands for, 1.0 at 100%.
    pub fn scale(self) -> f32 {
        f32::from(self.0) / 100.0
    }

    /// One step up; the largest size stays where it is.
    pub fn larger(self) -> Self {
        self.step(1)
    }

    /// One step down; the normal size stays where it is.
    pub fn smaller(self) -> Self {
        self.step(-1)
    }

    fn step(self, by: isize) -> Self {
        let at = Self::STEPS
            .iter()
            .position(|percent| *percent == self.0)
            .unwrap_or(0);
        let to = at.saturating_add_signed(by).min(Self::STEPS.len() - 1);
        Self(Self::STEPS[to])
    }

    fn as_str(self) -> String {
        self.0.to_string()
    }

    fn parse(text: &str) -> Option<Self> {
        Self::STEPS
            .iter()
            .find(|percent| percent.to_string() == text)
            .map(|percent| Self(*percent))
    }
}

impl Default for TextSize {
    fn default() -> Self {
        Self(Self::STEPS[0])
    }
}

/// What the interface keeps between runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AppPrefs {
    pub theme: Theme,
    pub mono: Mono,
    /// The in-app text size, used where the operating system gives no text size of its own.
    pub text_size: TextSize,
    /// Whether the updater checks by itself; on until it is turned off.
    pub check_for_updates: bool,
    /// Whether the Welcome was finished once; it is shown at launch until it was.
    pub welcome_shown: bool,
}

impl Default for AppPrefs {
    fn default() -> Self {
        Self {
            theme: Theme::default(),
            mono: Mono::default(),
            text_size: TextSize::default(),
            check_for_updates: true,
            welcome_shown: false,
        }
    }
}

/// Which of the values a save changes.
#[derive(Debug, Clone, Copy)]
#[cfg_attr(target_os = "linux", allow(dead_code))]
enum Key {
    Theme,
    Mono,
    TextSize,
    CheckForUpdates,
    WelcomeShown,
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
impl Key {
    /// The value's name, the same on macOS and Windows. The two flags have the names the
    /// macOS and Windows apps keep them by.
    fn name(self) -> &'static str {
        match self {
            Self::Theme => "RDXTheme",
            Self::Mono => "RDXMono",
            Self::TextSize => "RDXTextSize",
            Self::CheckForUpdates => "RDXCheckForUpdatesAutomatically",
            Self::WelcomeShown => "RDXWelcomeShown",
        }
    }
}

/// What is stored of each value: the three choices as text, the two flags as booleans.
#[cfg_attr(
    not(any(target_os = "macos", target_os = "windows", target_os = "linux")),
    allow(dead_code)
)]
#[derive(Default)]
struct Stored {
    theme: Option<String>,
    mono: Option<String>,
    text_size: Option<String>,
    check_for_updates: Option<bool>,
    welcome_shown: Option<bool>,
}

#[cfg_attr(
    not(any(target_os = "macos", target_os = "windows", target_os = "linux")),
    allow(dead_code)
)]
fn decode(stored: &Stored) -> AppPrefs {
    AppPrefs {
        theme: stored
            .theme
            .as_deref()
            .and_then(Theme::parse)
            .unwrap_or_default(),
        mono: stored
            .mono
            .as_deref()
            .and_then(Mono::parse)
            .unwrap_or_default(),
        text_size: stored
            .text_size
            .as_deref()
            .and_then(TextSize::parse)
            .unwrap_or_default(),
        check_for_updates: stored.check_for_updates.unwrap_or(true),
        welcome_shown: stored.welcome_shown.unwrap_or(false),
    }
}

/// The saved preferences. It never fails: what cannot be read, or is not known, takes the
/// default. It reads the OS store or a file, so a shell calls it off the thread that draws.
pub fn load() -> AppPrefs {
    installed_place().map_or_else(AppPrefs::default, |place| load_from(&place))
}

/// Saves the theme. Nothing is saved, and the answer is Ok, in a run with its own
/// `RDX_STATE_DIR`.
pub fn save_theme(theme: Theme) -> io::Result<()> {
    match installed_place() {
        Some(place) => save_to(&place, Key::Theme, |prefs| prefs.theme = theme),
        None => Ok(()),
    }
}

/// Saves the monospace choice. Nothing is saved, and the answer is Ok, in a run with its own
/// `RDX_STATE_DIR`.
pub fn save_mono(mono: Mono) -> io::Result<()> {
    match installed_place() {
        Some(place) => save_to(&place, Key::Mono, |prefs| prefs.mono = mono),
        None => Ok(()),
    }
}

/// Saves the in-app text size. Nothing is saved, and the answer is Ok, in a run with its own
/// `RDX_STATE_DIR`.
pub fn save_text_size(text_size: TextSize) -> io::Result<()> {
    match installed_place() {
        Some(place) => save_to(&place, Key::TextSize, |prefs| prefs.text_size = text_size),
        None => Ok(()),
    }
}

/// Saves whether the updater checks by itself. Nothing is saved, and the answer is Ok, in a
/// run with its own `RDX_STATE_DIR`.
pub fn save_check_for_updates(on: bool) -> io::Result<()> {
    match installed_place() {
        Some(place) => save_to(&place, Key::CheckForUpdates, |prefs| {
            prefs.check_for_updates = on;
        }),
        None => Ok(()),
    }
}

/// Saves that the Welcome was finished. Nothing is saved, and the answer is Ok, in a run with
/// its own `RDX_STATE_DIR`.
pub fn save_welcome_shown() -> io::Result<()> {
    match installed_place() {
        Some(place) => save_to(&place, Key::WelcomeShown, |prefs| {
            prefs.welcome_shown = true;
        }),
        None => Ok(()),
    }
}

fn load_from(place: &store::Place) -> AppPrefs {
    decode(&store::read(place))
}

fn save_to(place: &store::Place, key: Key, change: impl FnOnce(&mut AppPrefs)) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        store::save(place, key, change)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let mut prefs = load_from(place);
        change(&mut prefs);
        store::write(place, key, &prefs)
    }
}

/// Where the installed channel keeps them, or None where a run names its own state
/// directory.
fn installed_place() -> Option<store::Place> {
    store::place_for(std::env::var_os("RDX_STATE_DIR").as_deref())
}

#[cfg(target_os = "macos")]
mod store {
    use super::{AppPrefs, Key, Stored};
    use std::ffi::{c_char, c_void, CStr, CString};
    use std::io;

    pub(super) type Place = String;

    type Reference = *const c_void;
    const UTF8: u32 = 0x0800_0100;
    /// The values are short words; the rest is room for a longer one, which reads as unknown.
    const CAPACITY: usize = 64;

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFStringCreateWithCString(
            allocator: Reference,
            text: *const c_char,
            encoding: u32,
        ) -> Reference;
        fn CFStringGetCString(
            string: Reference,
            buffer: *mut c_char,
            size: isize,
            encoding: u32,
        ) -> u8;
        fn CFStringGetTypeID() -> usize;
        fn CFBooleanGetTypeID() -> usize;
        fn CFBooleanGetValue(boolean: Reference) -> u8;
        static kCFBooleanTrue: Reference;
        static kCFBooleanFalse: Reference;
        fn CFGetTypeID(value: Reference) -> usize;
        fn CFRelease(value: Reference);
        fn CFPreferencesCopyAppValue(key: Reference, application: Reference) -> Reference;
        fn CFPreferencesSetAppValue(key: Reference, value: Reference, application: Reference);
        fn CFPreferencesAppSynchronize(application: Reference) -> u8;
    }

    struct Owned(Reference);

    impl Owned {
        fn string(text: &str) -> Option<Self> {
            let text = CString::new(text).ok()?;
            // SAFETY: `text` is a live NUL-terminated string for the call.
            let made = unsafe { CFStringCreateWithCString(std::ptr::null(), text.as_ptr(), UTF8) };
            (!made.is_null()).then_some(Self(made))
        }
    }

    impl Drop for Owned {
        fn drop(&mut self) {
            // SAFETY: a non-null value from a Create or Copy call, released once.
            unsafe { CFRelease(self.0) };
        }
    }

    /// The development channel's interface has a domain of its own, so the two never read
    /// each other's choice.
    pub(super) fn place_for(state_dir: Option<&std::ffi::OsStr>) -> Option<Place> {
        if state_dir.is_some() {
            return None;
        }
        Some(
            match rdx_control::CHANNEL {
                "release" => "dev.panicisreal.rdx.interface",
                _ => "dev.panicisreal.rdx.interface.development",
            }
            .to_owned(),
        )
    }

    fn read_value(domain: &Owned, key: Key) -> Option<String> {
        let name = Owned::string(key.name())?;
        // SAFETY: both are live CFStrings; the copy is ours to release.
        let value = unsafe { CFPreferencesCopyAppValue(name.0, domain.0) };
        if value.is_null() {
            return None;
        }
        let value = Owned(value);
        // SAFETY: `value` is a live CF object.
        if unsafe { CFGetTypeID(value.0) != CFStringGetTypeID() } {
            return None;
        }
        let mut buffer = [0 as c_char; CAPACITY];
        // SAFETY: the buffer is live and the size is its length.
        let is_copied = unsafe {
            CFStringGetCString(value.0, buffer.as_mut_ptr(), CAPACITY as isize, UTF8) != 0
        };
        if !is_copied {
            return None;
        }
        // SAFETY: a successful copy ends the text with a NUL inside the buffer.
        let text = unsafe { CStr::from_ptr(buffer.as_ptr()) };
        text.to_str().ok().map(str::to_owned)
    }

    /// A flag, as the macOS app's `UserDefaults` keeps it: a CFBoolean. Anything else is
    /// unknown.
    fn read_flag(domain: &Owned, key: Key) -> Option<bool> {
        let name = Owned::string(key.name())?;
        // SAFETY: both are live CFStrings; the copy is ours to release.
        let value = unsafe { CFPreferencesCopyAppValue(name.0, domain.0) };
        if value.is_null() {
            return None;
        }
        let value = Owned(value);
        // SAFETY: `value` is a live CF object, read as a CFBoolean only once it is one.
        unsafe {
            if CFGetTypeID(value.0) != CFBooleanGetTypeID() {
                return None;
            }
            Some(CFBooleanGetValue(value.0) != 0)
        }
    }

    pub(super) fn read(place: &Place) -> Stored {
        let Some(domain) = Owned::string(place) else {
            return Stored::default();
        };
        Stored {
            theme: read_value(&domain, Key::Theme),
            mono: read_value(&domain, Key::Mono),
            text_size: read_value(&domain, Key::TextSize),
            check_for_updates: read_flag(&domain, Key::CheckForUpdates),
            welcome_shown: read_flag(&domain, Key::WelcomeShown),
        }
    }

    pub(super) fn write(place: &Place, key: Key, prefs: &AppPrefs) -> io::Result<()> {
        let unusable = || io::Error::other("the preference could not be named");
        let domain = Owned::string(place).ok_or_else(unusable)?;
        let name = Owned::string(key.name()).ok_or_else(unusable)?;
        let text = match key {
            Key::Theme => Some(prefs.theme.as_str().to_owned()),
            Key::Mono => Some(prefs.mono.as_str().to_owned()),
            Key::TextSize => Some(prefs.text_size.as_str()),
            Key::CheckForUpdates | Key::WelcomeShown => None,
        };
        // A text is a CFString of ours; a flag is one of the two CFBoolean constants, which
        // are never released.
        let owned = match text {
            Some(text) => Some(Owned::string(&text).ok_or_else(unusable)?),
            None => None,
        };
        let flag = match key {
            Key::CheckForUpdates => prefs.check_for_updates,
            _ => prefs.welcome_shown,
        };
        // SAFETY: the two constants are CoreFoundation's own, live for the process.
        let value = owned.as_ref().map_or(
            unsafe {
                if flag {
                    kCFBooleanTrue
                } else {
                    kCFBooleanFalse
                }
            },
            |owned| owned.0,
        );
        // SAFETY: the name and domain are live CFStrings and the value a live CF object.
        let is_saved = unsafe {
            CFPreferencesSetAppValue(name.0, value, domain.0);
            CFPreferencesAppSynchronize(domain.0) != 0
        };
        if is_saved {
            Ok(())
        } else {
            Err(io::Error::other("the preference could not be saved"))
        }
    }

    /// Removes every value of a domain a test wrote.
    #[cfg(test)]
    pub(super) fn remove_all(place: &Place) {
        let Some(domain) = Owned::string(place) else {
            return;
        };
        for key in [
            Key::Theme,
            Key::Mono,
            Key::TextSize,
            Key::CheckForUpdates,
            Key::WelcomeShown,
        ] {
            if let Some(name) = Owned::string(key.name()) {
                // SAFETY: live CFStrings; a null value removes the key.
                unsafe { CFPreferencesSetAppValue(name.0, std::ptr::null(), domain.0) };
            }
        }
        // SAFETY: a live CFString.
        unsafe { CFPreferencesAppSynchronize(domain.0) };
    }
}

#[cfg(target_os = "windows")]
mod store {
    use super::{AppPrefs, Key, Stored};
    use std::ffi::c_void;
    use std::io;
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{
        RegGetValueW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_DWORD, REG_SZ, RRF_RT_REG_DWORD,
        RRF_RT_REG_SZ,
    };

    /// The key under `HKEY_CURRENT_USER`, the one the Windows shell's flags use.
    pub(super) type Place = String;

    /// The values are short words; a longer one reads as unknown.
    const CAPACITY: usize = 32;

    pub(super) fn place_for(state_dir: Option<&std::ffi::OsStr>) -> Option<Place> {
        state_dir
            .is_none()
            .then(|| format!(r"Software\RDX\{}", rdx_control::CHANNEL))
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn read_value(key: &[u16], name: Key) -> Option<String> {
        let name = wide(name.name());
        let mut buffer = [0u16; CAPACITY];
        let mut size = std::mem::size_of_val(&buffer) as u32;
        // SAFETY: the names are NUL-terminated and live for the call; the buffer and `size`
        // are live locals of the size the call is told.
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                name.as_ptr(),
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                buffer.as_mut_ptr().cast::<c_void>(),
                &mut size,
            )
        };
        if status != ERROR_SUCCESS {
            return None;
        }
        let length = buffer.iter().position(|unit| *unit == 0)?;
        String::from_utf16(&buffer[..length]).ok()
    }

    /// A flag, as the Windows app keeps it: a `DWORD`, on where it is not zero.
    fn read_flag(key: &[u16], name: Key) -> Option<bool> {
        let name = wide(name.name());
        let mut data = 0u32;
        let mut size = std::mem::size_of::<u32>() as u32;
        // SAFETY: the names are NUL-terminated and live for the call; `data` and `size` are
        // live locals of the size the call is told.
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                name.as_ptr(),
                RRF_RT_REG_DWORD,
                std::ptr::null_mut(),
                std::ptr::from_mut(&mut data).cast::<c_void>(),
                &mut size,
            )
        };
        (status == ERROR_SUCCESS).then_some(data != 0)
    }

    pub(super) fn read(place: &Place) -> Stored {
        let key = wide(place);
        Stored {
            theme: read_value(&key, Key::Theme),
            mono: read_value(&key, Key::Mono),
            text_size: read_value(&key, Key::TextSize),
            check_for_updates: read_flag(&key, Key::CheckForUpdates),
            welcome_shown: read_flag(&key, Key::WelcomeShown),
        }
    }

    pub(super) fn write(place: &Place, key: Key, prefs: &AppPrefs) -> io::Result<()> {
        let subkey = wide(place);
        let name = wide(key.name());
        let text = match key {
            Key::Theme => Some(prefs.theme.as_str().to_owned()),
            Key::Mono => Some(prefs.mono.as_str().to_owned()),
            Key::TextSize => Some(prefs.text_size.as_str()),
            Key::CheckForUpdates | Key::WelcomeShown => None,
        };
        let flag = u32::from(match key {
            Key::CheckForUpdates => prefs.check_for_updates,
            _ => prefs.welcome_shown,
        });
        let data = text.as_deref().map(wide);
        let (kind, bytes, size) = match &data {
            Some(data) => (
                REG_SZ,
                data.as_ptr().cast::<c_void>(),
                std::mem::size_of_val(data.as_slice()) as u32,
            ),
            None => (
                REG_DWORD,
                std::ptr::from_ref(&flag).cast::<c_void>(),
                std::mem::size_of::<u32>() as u32,
            ),
        };
        // SAFETY: the strings are NUL-terminated and live for the call, and `size` counts the
        // bytes `bytes` points at, which live for the call too; the key is created in this
        // account's own hive.
        let status = unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                subkey.as_ptr(),
                name.as_ptr(),
                kind,
                bytes,
                size,
            )
        };
        if status == ERROR_SUCCESS {
            Ok(())
        } else {
            Err(io::Error::from_raw_os_error(status as i32))
        }
    }

    /// Removes the key a test wrote.
    #[cfg(test)]
    pub(super) fn remove_all(place: &Place) {
        use windows_sys::Win32::System::Registry::RegDeleteTreeW;
        let subkey = wide(place);
        // SAFETY: a NUL-terminated string that lives for the call.
        unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, subkey.as_ptr()) };
    }
}

#[cfg(target_os = "linux")]
mod store {
    use super::{AppPrefs, Key, Stored};
    use serde::{Deserialize, Serialize};
    use std::io::{self, Read, Write};
    use std::path::{Path, PathBuf};
    use std::sync::{Mutex, PoisonError};

    /// The channel directory, which holds the file.
    pub(super) type Place = PathBuf;

    pub(super) const FILE_NAME: &str = "app-prefs.json";
    const SCHEMA: u32 = 1;
    /// The file is a few dozen bytes; a larger one is not ours.
    const LIMIT: u64 = 4096;

    /// Saves of one process take turns, so that two cannot lose each other's change.
    static SAVING: Mutex<()> = Mutex::new(());

    /// The flag the Linux app keeps that its Welcome was finished: a file of this name in the
    /// same folder (`rdx-app-linux`'s `welcome`). It is read where the interface's own file
    /// says nothing yet, and the next save writes what it said into that file.
    pub(super) const OLD_WELCOME_FLAG: &str = "welcome-shown";

    #[derive(Serialize)]
    struct Document {
        schema: u32,
        theme: &'static str,
        mono: &'static str,
        text_size: String,
        check_for_updates: bool,
        welcome_shown: bool,
    }

    #[derive(Deserialize)]
    struct Saved {
        schema: u32,
        theme: Option<String>,
        mono: Option<String>,
        text_size: Option<String>,
        check_for_updates: Option<bool>,
        welcome_shown: Option<bool>,
    }

    pub(super) fn place_for(state_dir: Option<&std::ffi::OsStr>) -> Option<Place> {
        crate::services::settings_folder(state_dir).map(PathBuf::from)
    }

    pub(super) fn read(directory: &Place) -> Stored {
        read_dir(directory)
    }

    fn read_dir(directory: &Path) -> Stored {
        let mut stored = read_file(&directory.join(FILE_NAME)).unwrap_or_default();
        if stored.welcome_shown.is_none() {
            let old = std::fs::symlink_metadata(directory.join(OLD_WELCOME_FLAG));
            stored.welcome_shown = old.is_ok_and(|old| old.is_file()).then_some(true);
        }
        stored
    }

    pub(super) fn read_file(path: &Path) -> Option<Stored> {
        use std::os::unix::fs::OpenOptionsExt;
        // A link, FIFO, or anything but a plain file is not ours. Opening with
        // `O_NOFOLLOW | O_NONBLOCK` and checking `is_file()` on the opened descriptor avoids
        // symlink TOCTOU and prevents blocking on a FIFO.
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .ok()?;
        if !file.metadata().ok()?.is_file() {
            return None;
        }
        let mut bytes = Vec::new();
        file.take(LIMIT + 1).read_to_end(&mut bytes).ok()?;
        if bytes.len() as u64 > LIMIT {
            return None;
        }
        let document: Saved = serde_json::from_slice(&bytes).ok()?;
        (document.schema == SCHEMA).then_some(Stored {
            theme: document.theme,
            mono: document.mono,
            text_size: document.text_size,
            check_for_updates: document.check_for_updates,
            welcome_shown: document.welcome_shown,
        })
    }

    pub(super) fn save(
        directory: &Place,
        _key: Key,
        change: impl FnOnce(&mut AppPrefs),
    ) -> io::Result<()> {
        // The channel directory belongs to the LAN store, which refuses one made any other
        // way, so the store makes it first, as the app does before a join.
        rdx_session::lan::make_installed_store().map_err(io::Error::other)?;
        save_file(directory, change)
    }

    pub(super) fn save_file(
        directory: &Path,
        change: impl FnOnce(&mut AppPrefs),
    ) -> io::Result<()> {
        // Serialize the entire read-modify-write so concurrent saves cannot lose each other's
        // updates.
        let _turn = SAVING.lock().unwrap_or_else(PoisonError::into_inner);
        let mut prefs = super::decode(&read_dir(directory));
        change(&mut prefs);
        write_file_locked(directory, &prefs)
    }

    fn write_file_locked(directory: &Path, prefs: &AppPrefs) -> io::Result<()> {
        use std::os::unix::fs::OpenOptionsExt;
        let bytes = serde_json::to_vec(&Document {
            schema: SCHEMA,
            theme: prefs.theme.as_str(),
            mono: prefs.mono.as_str(),
            text_size: prefs.text_size.as_str(),
            check_for_updates: prefs.check_for_updates,
            welcome_shown: prefs.welcome_shown,
        })?;
        let temporary = directory.join(format!("{FILE_NAME}.{}.tmp", std::process::id()));
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&temporary)?;
        let saved = file
            .write_all(&bytes)
            .and_then(|()| file.sync_all())
            .and_then(|()| std::fs::rename(&temporary, directory.join(FILE_NAME)));
        if saved.is_err() {
            let _ = std::fs::remove_file(&temporary);
        }
        saved
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
mod store {
    use super::{AppPrefs, Key, Stored};
    use std::io;

    pub(super) type Place = ();

    pub(super) fn place_for(_state_dir: Option<&std::ffi::OsStr>) -> Option<Place> {
        None
    }

    pub(super) fn read(_place: &Place) -> Stored {
        Stored::default()
    }

    pub(super) fn write(_place: &Place, _key: Key, _prefs: &AppPrefs) -> io::Result<()> {
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
}

#[cfg(all(
    test,
    any(target_os = "macos", target_os = "windows", target_os = "linux")
))]
mod tests {
    use super::*;

    /// A place of this test's own, removed when it ends, so no test touches the installed one.
    struct Scratch {
        place: store::Place,
    }

    #[cfg(not(target_os = "linux"))]
    impl Scratch {
        fn new(name: &str) -> Self {
            let tail = format!("test.{}.{name}", std::process::id());
            #[cfg(target_os = "macos")]
            let place = format!("dev.panicisreal.rdx.interface.{tail}");
            #[cfg(target_os = "windows")]
            let place = format!(r"Software\RDX\{tail}");
            Self { place }
        }
    }

    #[cfg(not(target_os = "linux"))]
    impl Drop for Scratch {
        fn drop(&mut self) {
            store::remove_all(&self.place);
        }
    }

    #[cfg(target_os = "linux")]
    impl Scratch {
        fn new(name: &str) -> Self {
            use std::os::unix::fs::DirBuilderExt;
            let place =
                std::env::temp_dir().join(format!("rdx-prefs-test-{}-{name}", std::process::id()));
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&place)
                .unwrap();
            Self { place }
        }
    }

    #[cfg(target_os = "linux")]
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.place);
        }
    }

    /// What a save does, against the scratch place. On Linux the real save first has the
    /// installed LAN store make the channel folder, which a test must not do, so the file
    /// writer under it is called directly.
    fn save(place: &store::Place, key: Key, change: impl FnOnce(&mut AppPrefs)) {
        #[cfg(target_os = "linux")]
        {
            let _ = key;
            store::save_file(place, change).unwrap();
        }
        #[cfg(not(target_os = "linux"))]
        {
            let mut prefs = load_from(place);
            change(&mut prefs);
            store::write(place, key, &prefs).unwrap();
        }
    }

    #[test]
    fn nothing_saved_reads_as_the_defaults() {
        let scratch = Scratch::new("fresh");
        assert_eq!(load_from(&scratch.place), AppPrefs::default());
        assert_eq!(AppPrefs::default().theme, Theme::System);
        assert_eq!(AppPrefs::default().mono, Mono::Bundled);
        assert!(AppPrefs::default().check_for_updates);
        assert!(!AppPrefs::default().welcome_shown);
    }

    /// The values are saved one at a time, and a save of one must not undo another.
    #[test]
    fn saving_one_value_keeps_the_others() {
        let scratch = Scratch::new("pair");
        save(&scratch.place, Key::Mono, |prefs| prefs.mono = Mono::System);
        save(&scratch.place, Key::CheckForUpdates, |prefs| {
            prefs.check_for_updates = false;
        });
        save(&scratch.place, Key::Theme, |prefs| {
            prefs.theme = Theme::Dark
        });
        save(&scratch.place, Key::TextSize, |prefs| {
            prefs.text_size = TextSize(150);
        });
        let expected = AppPrefs {
            theme: Theme::Dark,
            mono: Mono::System,
            text_size: TextSize(150),
            check_for_updates: false,
            welcome_shown: false,
        };
        assert_eq!(load_from(&scratch.place), expected);
        save(&scratch.place, Key::WelcomeShown, |prefs| {
            prefs.welcome_shown = true;
        });
        save(&scratch.place, Key::Theme, |prefs| {
            prefs.theme = Theme::Light
        });
        assert_eq!(
            load_from(&scratch.place),
            AppPrefs {
                theme: Theme::Light,
                welcome_shown: true,
                ..expected
            }
        );
        save(&scratch.place, Key::CheckForUpdates, |prefs| {
            prefs.check_for_updates = true;
        });
        assert!(load_from(&scratch.place).check_for_updates);
        save(&scratch.place, Key::TextSize, |prefs| {
            prefs.text_size = TextSize(200);
        });
        let read = load_from(&scratch.place);
        assert_eq!(read.text_size, TextSize(200));
        assert_eq!(read.theme, Theme::Light, "a text size save keeps the theme");
        assert!(read.welcome_shown, "and the flags");
    }

    /// Only the offered steps are a text size; anything else, stored by hand or by another
    /// build, reads as the normal size rather than reaching a window.
    #[test]
    fn a_text_size_that_is_not_a_step_reads_as_the_normal_size() {
        for text in [
            "130", "abc", "300", "", "99", "150.0", " 150", "0150", "-100",
        ] {
            let stored = Stored {
                text_size: Some(text.to_owned()),
                ..Stored::default()
            };
            assert_eq!(decode(&stored).text_size, TextSize(100), "{text:?}");
        }
        for step in TextSize::STEPS {
            let stored = Stored {
                text_size: Some(step.to_string()),
                ..Stored::default()
            };
            assert_eq!(decode(&stored).text_size.percent(), step);
        }
    }

    /// The buttons that make the text larger or smaller stop at the ends of the steps, and
    /// walk every step in between, so the control never needs to guard them.
    #[test]
    fn larger_and_smaller_walk_the_steps_and_stop_at_the_ends() {
        let mut size = TextSize::default();
        assert_eq!(size.percent(), 100);
        assert_eq!(size.smaller(), size);
        for step in &TextSize::STEPS[1..] {
            size = size.larger();
            assert_eq!(size.percent(), *step);
        }
        assert_eq!(size.larger(), size);
        for step in TextSize::STEPS.iter().rev().skip(1) {
            size = size.smaller();
            assert_eq!(size.percent(), *step);
        }
        assert!((TextSize(125).scale() - 1.25).abs() < f32::EPSILON);
    }

    /// A saved text size is gone once the place's values are removed (what the tests do
    /// between runs), so a test never leaves a size behind for the next one.
    #[cfg(not(target_os = "linux"))]
    #[test]
    fn removing_the_values_removes_the_text_size() {
        let scratch = Scratch::new("remove");
        save(&scratch.place, Key::TextSize, |prefs| {
            prefs.text_size = TextSize(175);
        });
        assert_eq!(load_from(&scratch.place).text_size, TextSize(175));
        store::remove_all(&scratch.place);
        assert_eq!(load_from(&scratch.place), AppPrefs::default());
    }

    #[test]
    fn a_value_this_build_does_not_know_takes_the_default() {
        let stored = Stored {
            theme: Some("purple".to_owned()),
            mono: Some(String::new()),
            ..Stored::default()
        };
        assert_eq!(decode(&stored), AppPrefs::default());
        let stored = Stored {
            theme: Some("dark".to_owned()),
            mono: Some("system".to_owned()),
            text_size: Some("175".to_owned()),
            check_for_updates: Some(false),
            welcome_shown: Some(true),
        };
        assert_eq!(
            decode(&stored),
            AppPrefs {
                theme: Theme::Dark,
                mono: Mono::System,
                text_size: TextSize(175),
                check_for_updates: false,
                welcome_shown: true,
            }
        );
    }

    /// The macOS app's `UserDefaults` keeps the two flags as booleans under the names the
    /// interface reads, so a flag it saved reads here; one of another type reads as unknown.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_flag_the_mac_app_saved_as_a_boolean_reads_and_text_does_not() {
        let scratch = Scratch::new("flags");
        let defaults = |args: &[&str]| {
            let done = std::process::Command::new("/usr/bin/defaults")
                .args(args)
                .status()
                .expect("defaults runs");
            assert!(done.success(), "{args:?}");
        };
        defaults(&["write", &scratch.place, "RDXWelcomeShown", "-bool", "true"]);
        defaults(&[
            "write",
            &scratch.place,
            "RDXCheckForUpdatesAutomatically",
            "-string",
            "false",
        ]);
        let read = load_from(&scratch.place);
        assert!(read.welcome_shown);
        assert!(read.check_for_updates, "text is not a flag");
    }

    /// A run with its own state directory must not read or write the installed channel's
    /// choice; the place is what both the load and the saves go through.
    #[test]
    fn a_run_with_its_own_state_directory_keeps_no_preferences() {
        assert!(store::place_for(Some(std::ffi::OsStr::new("isolated"))).is_none());
        assert!(store::place_for(None).is_some());
    }

    #[cfg(target_os = "linux")]
    mod file {
        use super::*;
        use std::os::unix::fs::PermissionsExt;

        #[test]
        fn the_file_is_versioned_private_and_leaves_no_temporary() {
            let scratch = Scratch::new("file");
            save(&scratch.place, Key::Theme, |prefs| {
                prefs.theme = Theme::Dark
            });
            let path = scratch.place.join(store::FILE_NAME);
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                r#"{"schema":1,"theme":"dark","mono":"bundled","text_size":"100","check_for_updates":true,"welcome_shown":false}"#
            );
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
            let names: Vec<_> = std::fs::read_dir(&scratch.place)
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect();
            assert_eq!(names, [std::ffi::OsString::from(store::FILE_NAME)]);
        }

        #[test]
        fn an_unknown_schema_or_broken_file_reads_as_the_defaults() {
            let scratch = Scratch::new("bad");
            let path = scratch.place.join(store::FILE_NAME);
            for content in [
                r#"{"schema":2,"theme":"dark","mono":"system"}"#,
                r#"{"theme":"dark","mono":"system"}"#,
                "{not json",
                "",
            ] {
                std::fs::write(&path, content).unwrap();
                assert_eq!(load_from(&scratch.place), AppPrefs::default(), "{content}");
            }
        }

        #[test]
        fn a_link_in_the_files_place_is_not_followed() {
            let scratch = Scratch::new("link");
            let real = scratch.place.join("real.json");
            std::fs::write(&real, r#"{"schema":1,"theme":"dark","mono":"system"}"#).unwrap();
            std::os::unix::fs::symlink(&real, scratch.place.join(store::FILE_NAME)).unwrap();
            assert_eq!(load_from(&scratch.place), AppPrefs::default());
        }

        /// The Linux app's own flag that its Welcome was finished counts until the
        /// interface's file says otherwise, and the next save keeps it there.
        #[test]
        fn the_linux_apps_welcome_flag_counts_until_the_file_says() {
            let scratch = Scratch::new("old-welcome");
            std::fs::write(scratch.place.join(store::OLD_WELCOME_FLAG), b"").unwrap();
            assert!(load_from(&scratch.place).welcome_shown);
            save(&scratch.place, Key::Theme, |prefs| {
                prefs.theme = Theme::Dark
            });
            std::fs::remove_file(scratch.place.join(store::OLD_WELCOME_FLAG)).unwrap();
            assert!(load_from(&scratch.place).welcome_shown, "kept by the save");
            std::fs::write(
                scratch.place.join(store::FILE_NAME),
                r#"{"schema":1,"welcome_shown":false}"#,
            )
            .unwrap();
            std::fs::write(scratch.place.join(store::OLD_WELCOME_FLAG), b"").unwrap();
            assert!(
                !load_from(&scratch.place).welcome_shown,
                "the file's word wins"
            );
        }

        #[test]
        fn a_fifo_in_the_files_place_does_not_block() {
            use std::ffi::CString;
            use std::os::unix::ffi::OsStrExt;
            let scratch = Scratch::new("fifo");
            let fifo = scratch.place.join(store::FILE_NAME);
            let raw = CString::new(fifo.as_os_str().as_bytes()).unwrap();
            // SAFETY: `raw` is a live NUL-terminated path in this test's own scratch folder.
            assert_eq!(unsafe { libc::mkfifo(raw.as_ptr(), 0o600) }, 0);
            assert_eq!(load_from(&scratch.place), AppPrefs::default());
        }

        #[test]
        fn concurrent_saves_do_not_lose_updates() {
            use std::sync::Barrier;
            for round in 0..10 {
                let scratch = Scratch::new(&format!("race-{round}"));
                let barrier = Barrier::new(2);
                std::thread::scope(|scope| {
                    let place = &scratch.place;
                    let barrier = &barrier;
                    scope.spawn(move || {
                        barrier.wait();
                        save(place, Key::Theme, |prefs| prefs.theme = Theme::Dark);
                    });
                    scope.spawn(move || {
                        barrier.wait();
                        save(place, Key::Mono, |prefs| prefs.mono = Mono::System);
                    });
                });
                let loaded = load_from(&scratch.place);
                assert_eq!(loaded.theme, Theme::Dark, "round {round}");
                assert_eq!(loaded.mono, Mono::System, "round {round}");
            }
        }
    }
}
