//! Read-only inspection of installed components for `rdx doctor`.
//!
//! Presence and compatibility come from the same checks the launch path uses, so a component
//! reported as matching would also pass launch validation. Nothing here starts a component.
//! The report and its words are the same on macOS, Linux and Windows; what differs is the
//! lookup that decides which of them a component gets.
#[cfg(any(target_os = "macos", target_os = "linux"))]
use crate::component::Component;
#[cfg(any(all(target_os = "macos", not(feature = "in-app")), target_os = "linux"))]
use crate::component_catalog;
#[cfg(target_os = "linux")]
use crate::component_install;
#[cfg(target_os = "macos")]
use crate::installed;
use rdx_control::{CHANNEL, MEDIA_ABI, SESSION_PROTOCOL};
use rdx_words::mic::doctor::DoctorState;
use serde::Serialize;
use std::io;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ComponentState {
    /// Installed and accepted by this CLI's launch validation.
    Matches,
    NotInstalled,
    /// Present, or its state could not be established, but launch validation rejects it.
    NotVerified,
    /// Windows and Linux: this build of the CLI was compiled without the trusted catalog
    /// that names the component, so none can be installed or accepted for it.
    NoCatalog,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct ComponentReport {
    pub state: ComponentState,
    /// Present only for a matching component, where validation requires the channel and the
    /// protocols to equal the CLI's.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub control_protocol: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_protocol: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub media_abi: Option<u8>,
}

impl ComponentReport {
    fn without_details(state: ComponentState) -> Self {
        Self {
            state,
            version: None,
            channel: None,
            control_protocol: None,
            session_protocol: None,
            media_abi: None,
        }
    }

    /// A component launch validation accepted: `version` is the one it carries and
    /// `control_protocol` the one its kind speaks.
    pub fn matching(version: &str, control_protocol: u8) -> Self {
        Self {
            state: ComponentState::Matches,
            version: Some(version.to_owned()),
            channel: Some(CHANNEL),
            control_protocol: Some(control_protocol),
            session_protocol: Some(SESSION_PROTOCOL),
            media_abi: Some(MEDIA_ABI),
        }
    }

    /// A component this build has no trusted catalog for.
    pub fn no_catalog() -> Self {
        Self::without_details(ComponentState::NoCatalog)
    }

    /// The report for what launch validation came to: `found` is where the component is
    /// installed, or why it is not accepted. `accepted` makes the report of what was found.
    pub fn of_lookup<T>(found: &io::Result<T>, accepted: impl FnOnce(&T) -> Self) -> Self {
        match found {
            Ok(component) => accepted(component),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                Self::without_details(ComponentState::NotInstalled)
            }
            Err(_) => Self::without_details(ComponentState::NotVerified),
        }
    }

    /// One short human line, such as `installed 0.1.0 (development), matches this CLI`.
    pub fn describe(&self) -> String {
        match (self.state, &self.version, self.channel) {
            (ComponentState::Matches, Some(version), Some(channel)) => {
                format!("installed {version} ({channel}), matches this CLI")
            }
            (ComponentState::NotInstalled, ..) => "not installed".into(),
            (ComponentState::NoCatalog, ..) => {
                "unavailable: this build has no trusted catalog for it".into()
            }
            _ => "installed but not usable with this CLI; update or reinstall the matching RDX components".into(),
        }
    }
}

/// Read-only virtual microphone driver status for `rdx doctor` and `rdx host mic status`.
///
/// Uses `rdx_words::mic::doctor::DoctorState` for machine-readable wire names, GUI-safe
/// summaries, and CLI-only next-step hints. Strictly read-only: never prompts for admin/UAC/TCC,
/// never opens exclusive Windows control handles, and never modifies audio devices.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VirtualMicReport {
    pub state: &'static str,
    pub summary: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub driver_version: Option<String>,
}

impl VirtualMicReport {
    pub fn of(state: DoctorState, driver_version: Option<String>) -> Self {
        Self {
            state: state.as_str(),
            summary: state.summary(),
            hint: state.cli_hint(),
            driver_version,
        }
    }

    pub fn doctor_state(&self) -> DoctorState {
        DoctorState::ALL
            .into_iter()
            .find(|candidate| candidate.as_str() == self.state)
            .unwrap_or(DoctorState::Unsupported)
    }

    /// Plain-English line for CLI `rdx doctor` and `rdx host mic status`.
    pub fn describe(&self) -> String {
        match self.hint {
            Some(hint) => format!("{} {hint}", self.summary),
            None => self.summary.to_owned(),
        }
    }
}

/// Channel-parameterized macOS CoreAudio HAL driver identifiers matching
/// `native/macos/virtmic/rdx_virtmic_abi.h`.
#[cfg(target_os = "macos")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MacOsVirtMicChannel {
    pub driver_name: &'static str,
    pub exec_name: &'static str,
    pub bundle_id: &'static str,
    pub sink_uid: &'static str,
}

#[cfg(target_os = "macos")]
pub const MACOS_HAL_PLUGINS_DIR: &str = "/Library/Audio/Plug-Ins/HAL";

#[cfg(target_os = "macos")]
pub fn macos_virtmic_channel(channel: &str) -> Option<MacOsVirtMicChannel> {
    match channel {
        "release" => Some(MacOsVirtMicChannel {
            driver_name: "RDXMicrophone.driver",
            exec_name: "RDXMicrophone",
            bundle_id: "dev.panicisreal.rdx.audio.release",
            sink_uid: "dev.panicisreal.rdx.mic.release.sink",
        }),
        "development" => Some(MacOsVirtMicChannel {
            driver_name: "RDXMicrophoneDevelopment.driver",
            exec_name: "RDXMicrophoneDevelopment",
            bundle_id: "dev.panicisreal.rdx.audio.development",
            sink_uid: "dev.panicisreal.rdx.mic.development.sink",
        }),
        "adhoc" => Some(MacOsVirtMicChannel {
            driver_name: "RDXMicrophoneAdHoc.driver",
            exec_name: "RDXMicrophoneAdHoc",
            bundle_id: "dev.panicisreal.rdx.audio.adhoc",
            sink_uid: "dev.panicisreal.rdx.mic.adhoc.sink",
        }),
        _ => None,
    }
}

/// In-process cache for repeated read-only virtual microphone checks (such as
/// `Request::WatchStatus`'s 500 ms loop). On macOS, caches the expensive `codesign` and host
/// bundle verification keyed on filesystem metadata fingerprints while keeping `lstat` and
/// CoreAudio enumeration live on every call. Strictly read-only; writes nothing to disk.
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[derive(Default)]
pub struct VirtualMicCache {
    #[cfg(target_os = "macos")]
    macos: macos_virtual_mic::VerifyCache,
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
impl VirtualMicCache {
    pub fn inspect(&mut self) -> VirtualMicReport {
        #[cfg(target_os = "macos")]
        {
            macos_virtual_mic::inspect_cached(&mut self.macos)
        }
        #[cfg(not(target_os = "macos"))]
        {
            inspect_virtual_mic()
        }
    }
}

/// Read-only inspection of this computer's virtual microphone availability.
/// Never prompts for admin/UAC/TCC, never opens exclusive Windows handles, and never changes
/// audio devices.
pub fn inspect_virtual_mic() -> VirtualMicReport {
    #[cfg(target_os = "macos")]
    {
        macos_virtual_mic::inspect()
    }
    #[cfg(target_os = "linux")]
    {
        linux_virtual_mic::inspect()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        VirtualMicReport::of(DoctorState::Unsupported, None)
    }
}

/// Read-only CoreAudio enumeration result on macOS (without starting IO or prompting for TCC).
#[cfg(any(test, target_os = "macos"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MacOsCoreAudioProbe {
    pub plugin_loaded: bool,
    pub abi_version: Option<i32>,
    pub sink_present: bool,
}

/// Expected ABI version from `native/macos/virtmic/rdx_virtmic_abi.h`.
#[cfg(any(test, target_os = "macos"))]
pub const RDX_VIRTMIC_ABI_VERSION: i32 = 1;

/// Classifies macOS virtual microphone readiness from filesystem, signature, version, and
/// read-only CoreAudio facts.
#[cfg(any(test, target_os = "macos"))]
pub fn classify_macos_virtmic(
    installed_exists: bool,
    signature_ok: bool,
    installed_version: Option<(&str, &str)>,
    bundled_version: Option<(&str, &str)>,
    coreaudio: MacOsCoreAudioProbe,
) -> DoctorState {
    if !installed_exists {
        return DoctorState::NotInstalled;
    }
    if !signature_ok {
        return DoctorState::NotVerified;
    }
    if let (Some(installed), Some(bundled)) = (installed_version, bundled_version) {
        if installed != bundled {
            return DoctorState::Outdated;
        }
    }
    if !coreaudio.plugin_loaded {
        return DoctorState::RestartRequired;
    }
    if coreaudio.abi_version != Some(RDX_VIRTMIC_ABI_VERSION) {
        return DoctorState::Outdated;
    }
    if !coreaudio.sink_present {
        return DoctorState::RestartRequired;
    }
    DoctorState::Ready
}

/// Extracts a `<string>...</string>` value for `<key>key</key>` from an XML `Info.plist`.
#[cfg(any(test, target_os = "macos"))]
pub fn plist_string(xml: &str, key: &str) -> Option<String> {
    let needle = format!("<key>{key}</key>");
    let after_key = xml.split_once(&needle)?.1;
    let after_open = after_key.split_once("<string>")?.1;
    let value = after_open.split_once("</string>")?.0.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

#[cfg(target_os = "macos")]
pub mod macos_virtual_mic {
    use super::*;
    use std::ffi::{c_char, c_void, CString};
    use std::fs;
    use std::io::Read;
    use std::path::{Path, PathBuf};
    use std::ptr;

    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
    const K_CF_NUMBER_SINT32_TYPE: isize = 3;
    const K_AUDIO_OBJECT_SYSTEM_OBJECT: u32 = 1;
    const K_AUDIO_OBJECT_UNKNOWN: u32 = 0;
    const K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL: u32 = u32::from_be_bytes(*b"glob");
    const K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN: u32 = 0;
    const K_AUDIO_HARDWARE_PROPERTY_TRANSLATE_BUNDLE_ID_TO_PLUGIN: u32 =
        u32::from_be_bytes(*b"bidp");
    const K_AUDIO_HARDWARE_PROPERTY_TRANSLATE_UID_TO_DEVICE: u32 = u32::from_be_bytes(*b"uidd");
    /// `kRDXMicPropertyVersion` (`'rdxv'`) from `native/macos/virtmic/rdx_virtmic_abi.h`.
    const K_RDX_MIC_PROPERTY_VERSION: u32 = 0x7264_7876;

    #[repr(C)]
    struct AudioObjectPropertyAddress {
        selector: u32,
        scope: u32,
        element: u32,
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFStringCreateWithCString(
            alloc: *const c_void,
            c_str: *const c_char,
            encoding: u32,
        ) -> *const c_void;
        fn CFNumberGetValue(number: *const c_void, the_type: isize, value_ptr: *mut c_void) -> u8;
        fn CFGetTypeID(cf: *const c_void) -> usize;
        fn CFNumberGetTypeID() -> usize;
        fn CFRelease(cf: *const c_void);
    }

    #[link(name = "CoreAudio", kind = "framework")]
    unsafe extern "C" {
        fn AudioObjectGetPropertyData(
            object_id: u32,
            address: *const AudioObjectPropertyAddress,
            qualifier_data_size: u32,
            qualifier_data: *const c_void,
            data_size: *mut u32,
            out_data: *mut c_void,
        ) -> i32;
    }

    struct CfGuard(*const c_void);
    impl Drop for CfGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { CFRelease(self.0) };
            }
        }
    }

    fn translate_string_to_object(selector: u32, text: &str) -> u32 {
        let Ok(cstr) = CString::new(text) else {
            return K_AUDIO_OBJECT_UNKNOWN;
        };
        let cf = CfGuard(unsafe {
            CFStringCreateWithCString(ptr::null(), cstr.as_ptr(), K_CF_STRING_ENCODING_UTF8)
        });
        if cf.0.is_null() {
            return K_AUDIO_OBJECT_UNKNOWN;
        }
        let address = AudioObjectPropertyAddress {
            selector,
            scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
            element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
        };
        let mut object_id = K_AUDIO_OBJECT_UNKNOWN;
        let mut size = std::mem::size_of::<u32>() as u32;
        let cf_ref = cf.0;
        let status = unsafe {
            AudioObjectGetPropertyData(
                K_AUDIO_OBJECT_SYSTEM_OBJECT,
                &address,
                std::mem::size_of::<*const c_void>() as u32,
                (&cf_ref as *const *const c_void).cast(),
                &mut size,
                (&mut object_id as *mut u32).cast(),
            )
        };
        if status == 0 {
            object_id
        } else {
            K_AUDIO_OBJECT_UNKNOWN
        }
    }

    fn read_abi_version(plugin_id: u32) -> Option<i32> {
        let address = AudioObjectPropertyAddress {
            selector: K_RDX_MIC_PROPERTY_VERSION,
            scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
            element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
        };
        let mut cf_number: *const c_void = ptr::null();
        let mut size = std::mem::size_of::<*const c_void>() as u32;
        let status = unsafe {
            AudioObjectGetPropertyData(
                plugin_id,
                &address,
                0,
                ptr::null(),
                &mut size,
                (&mut cf_number as *mut *const c_void).cast(),
            )
        };
        if status != 0 || cf_number.is_null() {
            return None;
        }
        let guard = CfGuard(cf_number);
        let is_number = unsafe { CFGetTypeID(guard.0) == CFNumberGetTypeID() };
        if !is_number {
            return None;
        }
        let mut value: i32 = 0;
        let ok = unsafe {
            CFNumberGetValue(
                guard.0,
                K_CF_NUMBER_SINT32_TYPE,
                (&mut value as *mut i32).cast(),
            )
        };
        (ok != 0).then_some(value)
    }

    /// Queries CoreAudio read-only for the plugin bundle ID, ABI version, and hidden sink UID.
    pub fn probe_coreaudio(channel: MacOsVirtMicChannel) -> MacOsCoreAudioProbe {
        let plugin_id = translate_string_to_object(
            K_AUDIO_HARDWARE_PROPERTY_TRANSLATE_BUNDLE_ID_TO_PLUGIN,
            channel.bundle_id,
        );
        if plugin_id == K_AUDIO_OBJECT_UNKNOWN {
            return MacOsCoreAudioProbe {
                plugin_loaded: false,
                abi_version: None,
                sink_present: false,
            };
        }
        let abi_version = read_abi_version(plugin_id);
        let sink_id = translate_string_to_object(
            K_AUDIO_HARDWARE_PROPERTY_TRANSLATE_UID_TO_DEVICE,
            channel.sink_uid,
        );
        MacOsCoreAudioProbe {
            plugin_loaded: true,
            abi_version,
            sink_present: sink_id != K_AUDIO_OBJECT_UNKNOWN,
        }
    }

    /// Reads `(CFBundleShortVersionString, CFBundleVersion)` from `<driver>/Contents/Info.plist`.
    fn read_bundle_versions(driver_path: &Path) -> Option<(String, String)> {
        let plist_path = driver_path.join("Contents/Info.plist");
        let meta = fs::symlink_metadata(&plist_path).ok()?;
        if !meta.file_type().is_file() {
            return None;
        }
        let file = fs::File::open(&plist_path).ok()?;
        let mut bytes = Vec::new();
        file.take(16 * 1024).read_to_end(&mut bytes).ok()?;
        let xml = String::from_utf8(bytes).ok()?;
        let short = plist_string(&xml, "CFBundleShortVersionString")?;
        let bundle = plist_string(&xml, "CFBundleVersion").unwrap_or_else(|| short.clone());
        Some((short, bundle))
    }

    /// Path to the channel-specific `.driver` nested inside `host_bundle`.
    pub fn driver_path_in_host_bundle(host_bundle: &Path, channel: MacOsVirtMicChannel) -> PathBuf {
        host_bundle
            .join("Contents/Library/Audio/Plug-Ins/HAL")
            .join(channel.driver_name)
    }

    /// Path to the channel-specific `.driver` nested inside the verified installed host bundle.
    pub fn bundled_driver_path(channel: MacOsVirtMicChannel) -> io::Result<PathBuf> {
        let host = installed::bundle_component(Component::Host)?;
        Ok(driver_path_in_host_bundle(&host, channel))
    }

    pub fn installed_driver_path(channel: MacOsVirtMicChannel) -> PathBuf {
        Path::new(MACOS_HAL_PLUGINS_DIR).join(channel.driver_name)
    }

    fn host_bundle_candidate_path() -> Option<PathBuf> {
        let home = rdx_control::account_home().ok()?;
        let name = Component::Host.app_name().ok()?;
        Some(home.join("Applications").join(name))
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct FileStat {
        dev: u64,
        ino: u64,
        mode: u32,
        size: u64,
        ctime: i64,
        ctime_nsec: i64,
        mtime: i64,
        mtime_nsec: i64,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct BundleFingerprint {
        installed_dir: FileStat,
        installed_contents: Option<FileStat>,
        installed_plist: Option<FileStat>,
        installed_macos_dir: Option<FileStat>,
        installed_binary: Option<FileStat>,
        installed_code_resources: Option<FileStat>,
        host_dir: Option<FileStat>,
        host_plist: Option<FileStat>,
        host_manifest: Option<FileStat>,
        host_code_resources: Option<FileStat>,
        bundled_driver_dir: Option<FileStat>,
        bundled_driver_plist: Option<FileStat>,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(super) struct VerifiedDriverFacts {
        pub(super) signature_ok: bool,
        pub(super) installed_ver: Option<(String, String)>,
        pub(super) bundled_ver: Option<(String, String)>,
    }

    #[derive(Debug, PartialEq, Eq)]
    pub(super) enum CachedFacts {
        Absent,
        UnreadableRoot,
        Present(VerifiedDriverFacts),
    }

    enum ProbeFingerprint {
        Absent,
        UnreadableRoot,
        Ready(Box<BundleFingerprint>),
        UnreadableChild,
    }

    fn stat_path(path: &Path) -> Result<Option<FileStat>, ()> {
        use std::os::unix::fs::MetadataExt;
        match fs::symlink_metadata(path) {
            Ok(meta) => Ok(Some(FileStat {
                dev: meta.dev(),
                ino: meta.ino(),
                mode: meta.mode(),
                size: meta.size(),
                ctime: meta.ctime(),
                ctime_nsec: meta.ctime_nsec(),
                mtime: meta.mtime(),
                mtime_nsec: meta.mtime_nsec(),
            })),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                Ok(None)
            }
            Err(_) => Err(()),
        }
    }

    fn fingerprint_paths(
        installed_driver: &Path,
        exec_name: &str,
        host_bundle: Option<&Path>,
        driver_name: &str,
    ) -> ProbeFingerprint {
        let installed_dir = match stat_path(installed_driver) {
            Ok(Some(stat)) => stat,
            Ok(None) => return ProbeFingerprint::Absent,
            Err(()) => return ProbeFingerprint::UnreadableRoot,
        };
        let collect = || -> Result<BundleFingerprint, ()> {
            let installed_contents = stat_path(&installed_driver.join("Contents"))?;
            let installed_plist = stat_path(&installed_driver.join("Contents/Info.plist"))?;
            let installed_macos_dir = stat_path(&installed_driver.join("Contents/MacOS"))?;
            let installed_binary =
                stat_path(&installed_driver.join("Contents/MacOS").join(exec_name))?;
            let installed_code_resources =
                stat_path(&installed_driver.join("Contents/_CodeSignature/CodeResources"))?;
            let (
                host_dir,
                host_plist,
                host_manifest,
                host_code_resources,
                bundled_driver_dir,
                bundled_driver_plist,
            ) = match host_bundle {
                Some(host) => {
                    let nested = host
                        .join("Contents/Library/Audio/Plug-Ins/HAL")
                        .join(driver_name);
                    (
                        stat_path(host)?,
                        stat_path(&host.join("Contents/Info.plist"))?,
                        stat_path(&host.join("Contents/Resources/rdx-component.json"))?,
                        stat_path(&host.join("Contents/_CodeSignature/CodeResources"))?,
                        stat_path(&nested)?,
                        stat_path(&nested.join("Contents/Info.plist"))?,
                    )
                }
                None => (None, None, None, None, None, None),
            };
            Ok(BundleFingerprint {
                installed_dir,
                installed_contents,
                installed_plist,
                installed_macos_dir,
                installed_binary,
                installed_code_resources,
                host_dir,
                host_plist,
                host_manifest,
                host_code_resources,
                bundled_driver_dir,
                bundled_driver_plist,
            })
        };
        match collect() {
            Ok(fp) => ProbeFingerprint::Ready(Box::new(fp)),
            Err(()) => ProbeFingerprint::UnreadableChild,
        }
    }

    #[derive(Default)]
    pub(super) struct VerifyCache {
        entry: Option<(Box<BundleFingerprint>, VerifiedDriverFacts)>,
    }

    impl VerifyCache {
        pub(super) fn resolve(
            &mut self,
            installed_driver: &Path,
            exec_name: &str,
            host_bundle: Option<&Path>,
            driver_name: &str,
            verify: impl FnOnce() -> VerifiedDriverFacts,
        ) -> CachedFacts {
            match fingerprint_paths(installed_driver, exec_name, host_bundle, driver_name) {
                ProbeFingerprint::Absent => {
                    self.entry = None;
                    CachedFacts::Absent
                }
                ProbeFingerprint::UnreadableRoot => {
                    self.entry = None;
                    CachedFacts::UnreadableRoot
                }
                ProbeFingerprint::UnreadableChild => {
                    self.entry = None;
                    CachedFacts::Present(verify())
                }
                ProbeFingerprint::Ready(fp_before) => {
                    if let Some((cached_fp, facts)) = &self.entry {
                        if cached_fp == &fp_before {
                            return CachedFacts::Present(facts.clone());
                        }
                    }
                    let facts = verify();
                    if matches!(
                        fingerprint_paths(installed_driver, exec_name, host_bundle, driver_name),
                        ProbeFingerprint::Ready(fp_after) if fp_after == fp_before
                    ) {
                        self.entry = Some((fp_before, facts.clone()));
                    } else {
                        self.entry = None;
                    }
                    CachedFacts::Present(facts)
                }
            }
        }
    }

    fn verify_driver_facts(
        installed_path: &Path,
        channel: MacOsVirtMicChannel,
    ) -> VerifiedDriverFacts {
        let signature_ok =
            installed::verify_driver_signature(installed_path, channel.bundle_id).is_ok();
        let installed_ver = read_bundle_versions(installed_path);
        let bundled_ver = bundled_driver_path(channel)
            .ok()
            .and_then(|path| read_bundle_versions(&path));
        VerifiedDriverFacts {
            signature_ok,
            installed_ver,
            bundled_ver,
        }
    }

    fn report_from_facts(
        channel: MacOsVirtMicChannel,
        facts: &VerifiedDriverFacts,
    ) -> VirtualMicReport {
        let coreaudio = if facts.signature_ok {
            probe_coreaudio(channel)
        } else {
            MacOsCoreAudioProbe {
                plugin_loaded: false,
                abi_version: None,
                sink_present: false,
            }
        };
        let state = classify_macos_virtmic(
            true,
            facts.signature_ok,
            facts
                .installed_ver
                .as_ref()
                .map(|(short, bundle)| (short.as_str(), bundle.as_str())),
            facts
                .bundled_ver
                .as_ref()
                .map(|(short, bundle)| (short.as_str(), bundle.as_str())),
            coreaudio,
        );
        VirtualMicReport::of(
            state,
            facts.installed_ver.as_ref().map(|(short, _)| short.clone()),
        )
    }

    pub fn inspect() -> VirtualMicReport {
        let Some(channel) = macos_virtmic_channel(CHANNEL) else {
            return VirtualMicReport::of(DoctorState::Unsupported, None);
        };
        let installed_path = installed_driver_path(channel);
        match fs::symlink_metadata(&installed_path) {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return VirtualMicReport::of(DoctorState::NotInstalled, None);
            }
            Err(_) => return VirtualMicReport::of(DoctorState::NotVerified, None),
        }
        let facts = verify_driver_facts(&installed_path, channel);
        report_from_facts(channel, &facts)
    }

    pub(super) fn inspect_cached(cache: &mut VerifyCache) -> VirtualMicReport {
        let Some(channel) = macos_virtmic_channel(CHANNEL) else {
            return VirtualMicReport::of(DoctorState::Unsupported, None);
        };
        let installed_path = installed_driver_path(channel);
        let host_bundle = host_bundle_candidate_path();
        match cache.resolve(
            &installed_path,
            channel.exec_name,
            host_bundle.as_deref(),
            channel.driver_name,
            || verify_driver_facts(&installed_path, channel),
        ) {
            CachedFacts::Absent => VirtualMicReport::of(DoctorState::NotInstalled, None),
            CachedFacts::UnreadableRoot => VirtualMicReport::of(DoctorState::NotVerified, None),
            CachedFacts::Present(facts) => report_from_facts(channel, &facts),
        }
    }
}

/// Classifies Linux virtual microphone readiness from read-only library + runtime socket checks.
#[cfg(any(test, target_os = "linux"))]
pub fn classify_linux_virtmic(
    pipewire_lib: bool,
    pipewire_socket: bool,
    pulse_lib: bool,
    pulse_socket: bool,
) -> DoctorState {
    if (pipewire_lib && pipewire_socket) || (pulse_lib && pulse_socket) {
        DoctorState::Ready
    } else {
        DoctorState::NotInstalled
    }
}

#[cfg(target_os = "linux")]
mod linux_virtual_mic {
    use super::*;
    use std::path::Path;

    fn library_folders() -> Vec<PathBuf> {
        let multiarch = format!("{}-linux-gnu", std::env::consts::ARCH);
        [
            "/lib".to_owned(),
            "/lib64".to_owned(),
            "/usr/lib".to_owned(),
            "/usr/lib64".to_owned(),
            "/usr/local/lib".to_owned(),
            format!("/lib/{multiarch}"),
            format!("/usr/lib/{multiarch}"),
        ]
        .into_iter()
        .map(PathBuf::from)
        .collect()
    }

    fn runtime_dir() -> Option<PathBuf> {
        if let Some(dir) =
            std::env::var_os("PIPEWIRE_RUNTIME_DIR").or_else(|| std::env::var_os("XDG_RUNTIME_DIR"))
        {
            let path = PathBuf::from(dir);
            if path.is_dir() {
                return Some(path);
            }
        }
        let uid = unsafe { libc::geteuid() };
        let fallback = PathBuf::from(format!("/run/user/{uid}"));
        fallback.is_dir().then_some(fallback)
    }

    pub fn inspect_in(lib_folders: &[PathBuf], runtime: Option<&Path>) -> VirtualMicReport {
        let has_lib = |name: &str| lib_folders.iter().any(|folder| folder.join(name).is_file());
        let has_sock =
            |rel: &str| runtime.is_some_and(|dir| std::fs::symlink_metadata(dir.join(rel)).is_ok());
        let state = classify_linux_virtmic(
            has_lib("libpipewire-0.3.so.0"),
            has_sock("pipewire-0"),
            has_lib("libpulse.so.0"),
            has_sock("pulse/native"),
        );
        VirtualMicReport::of(state, None)
    }

    pub fn inspect() -> VirtualMicReport {
        inspect_in(&library_folders(), runtime_dir().as_deref())
    }
}

/// Classifies Windows virtual microphone readiness from strictly read-only PnP checks.
#[cfg(any(test, target_os = "windows"))]
#[cfg_attr(target_os = "windows", allow(dead_code))]
pub fn classify_windows_virtmic(
    acx_present: bool,
    acx_installed_any: bool,
    third_party_available: bool,
) -> DoctorState {
    if acx_present {
        DoctorState::Ready
    } else if acx_installed_any {
        DoctorState::RestartRequired
    } else if third_party_available {
        DoctorState::ThirdPartyAvailable
    } else {
        DoctorState::NotInstalled
    }
}

#[cfg(target_os = "windows")]
#[allow(dead_code)]
mod windows_virtual_mic {
    use super::*;
    use std::ptr;
    use windows_sys::Win32::Foundation::{FreeLibrary, HMODULE};
    use windows_sys::Win32::System::LibraryLoader::{
        GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32,
    };

    /// `GUID_DEVINTERFACE_RDX_VIRTMIC_CONTROL` (`{21A9F9FF-79DC-4815-A6FA-AA8B26437207}`)
    /// from `native/windows/virtmic/public_ioctl.h`.
    #[repr(C)]
    struct Guid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    const CONTROL_GUID: Guid = Guid {
        data1: 0x21a9_f9ff,
        data2: 0x79dc,
        data3: 0x4815,
        data4: [0xa6, 0xfa, 0xaa, 0x8b, 0x26, 0x43, 0x72, 0x07],
    };

    const CR_SUCCESS: u32 = 0;
    const CM_GET_DEVICE_INTERFACE_LIST_PRESENT: u32 = 0;
    const CM_GET_DEVICE_INTERFACE_LIST_ALL_DEVICES: u32 = 1;
    const CM_GETIDLIST_FILTER_PRESENT: u32 = 0x0000_0100;

    type CmGetDevIfaceSizeW =
        unsafe extern "system" fn(*mut u32, *const Guid, *const u16, u32) -> u32;
    type CmGetDevIdSizeW = unsafe extern "system" fn(*mut u32, *const u16, u32) -> u32;
    type CmGetDevIdListW = unsafe extern "system" fn(*const u16, *mut u16, u32, u32) -> u32;

    struct Dll(HMODULE);
    impl Drop for Dll {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { FreeLibrary(self.0) };
            }
        }
    }

    fn load_cfgmgr32() -> Option<Dll> {
        let name: Vec<u16> = "cfgmgr32.dll\0".encode_utf16().collect();
        let handle =
            unsafe { LoadLibraryExW(name.as_ptr(), ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32) };
        (!handle.is_null()).then_some(Dll(handle))
    }

    fn interface_exists(dll: &Dll, flags: u32) -> bool {
        let Some(sym) = (unsafe {
            GetProcAddress(dll.0, c"CM_Get_Device_Interface_List_SizeW".as_ptr().cast())
        }) else {
            return false;
        };
        let get_size: CmGetDevIfaceSizeW = unsafe { std::mem::transmute(sym) };
        let mut len: u32 = 0;
        let cr = unsafe { get_size(&mut len, &CONTROL_GUID, ptr::null(), flags) };
        // An empty double-NUL list has length <= 1.
        cr == CR_SUCCESS && len > 1
    }

    fn third_party_vbcable_present(dll: &Dll) -> bool {
        let (Some(size_sym), Some(list_sym)) = (unsafe {
            (
                GetProcAddress(dll.0, c"CM_Get_Device_ID_List_SizeW".as_ptr().cast()),
                GetProcAddress(dll.0, c"CM_Get_Device_ID_ListW".as_ptr().cast()),
            )
        }) else {
            return false;
        };
        let get_size: CmGetDevIdSizeW = unsafe { std::mem::transmute(size_sym) };
        let get_list: CmGetDevIdListW = unsafe { std::mem::transmute(list_sym) };
        let mut len: u32 = 0;
        if unsafe { get_size(&mut len, ptr::null(), CM_GETIDLIST_FILTER_PRESENT) } != CR_SUCCESS
            || len <= 1
            || len > 2 * 1024 * 1024
        {
            return false;
        }
        let mut buf = vec![0u16; len as usize];
        if unsafe {
            get_list(
                ptr::null(),
                buf.as_mut_ptr(),
                len,
                CM_GETIDLIST_FILTER_PRESENT,
            )
        } != CR_SUCCESS
        {
            return false;
        }
        buf.split(|&ch| ch == 0)
            .filter(|slice| !slice.is_empty())
            .any(|slice| {
                let id = String::from_utf16_lossy(slice).to_ascii_uppercase();
                id.contains("VBAUDIOVACWDM") || id.contains("VBCABLE")
            })
    }

    pub fn inspect() -> VirtualMicReport {
        let Some(dll) = load_cfgmgr32() else {
            return VirtualMicReport::of(DoctorState::NotInstalled, None);
        };
        let present = interface_exists(&dll, CM_GET_DEVICE_INTERFACE_LIST_PRESENT);
        let any = present || interface_exists(&dll, CM_GET_DEVICE_INTERFACE_LIST_ALL_DEVICES);
        let third_party = !any && third_party_vbcable_present(&dll);
        VirtualMicReport::of(classify_windows_virtmic(present, any, third_party), None)
    }
}

/// The macOS component as a launch would find it. A development CLI built without the app's
/// pin can neither install nor accept an app, and says so; the `rdx` bundled with the app
/// pins no app and inspects the bundle it ships in; the host it finds in the Applications
/// folder.
#[cfg(target_os = "macos")]
pub fn inspect(component: Component) -> ComponentReport {
    // The rdx bundled with the app pins no app: its app is the bundle it ships in.
    #[cfg(feature = "in-app")]
    if component == Component::App {
        return report(component, &installed::bundle_component(component));
    }
    #[cfg(not(feature = "in-app"))]
    if component == Component::App && !may_pin_app(&component_catalog::production()) {
        return ComponentReport::no_catalog();
    }
    report(component, &installed::bundle_component(component))
}

/// Whether `catalog` pins the app, or holds an app pin it could not use, which the app's lookup
/// then says. An unreadable catalog may: the lookup says what is wrong.
#[cfg(all(target_os = "macos", not(feature = "in-app")))]
fn may_pin_app(catalog: &io::Result<component_catalog::Catalog>) -> bool {
    catalog.as_ref().map_or(true, |catalog| {
        catalog.app_pin_error.is_some()
            || catalog
                .artifacts
                .iter()
                .any(|pin| pin.component == Component::App)
    })
}

/// The Linux component as a start would find it: the one this build's catalog pins, verified
/// where it is installed, and nothing installed. A catalog that pins none is a build that can
/// neither install nor accept one.
#[cfg(target_os = "linux")]
pub fn inspect(component: Component) -> ComponentReport {
    // The rdx bundled with the app pins no app: its app is the folder it runs from.
    #[cfg(feature = "in-app")]
    if component == Component::App {
        let found = crate::component::bundled_app().map(|app| app.path().to_owned());
        return report(component, &found);
    }
    inspect_in(component, &component_catalog::production())
}

/// `inspect` against `catalog`, or the reason it could not be read.
#[cfg(target_os = "linux")]
fn inspect_in(
    component: Component,
    catalog: &io::Result<component_catalog::Catalog>,
) -> ComponentReport {
    let catalog = match catalog {
        Ok(catalog) => catalog,
        Err(error) => return report(component, &Err(io::Error::from(error.kind()))),
    };
    if !catalog
        .artifacts
        .iter()
        .any(|pin| pin.component == component)
    {
        return ComponentReport::no_catalog();
    }
    let found = component_install::existing(component, catalog);
    report(
        component,
        &found.map(|installed| installed.path().to_owned()),
    )
}

/// The report for `component` when launch validation came to `found`: where the component
/// is installed, or why it is not accepted. For a caller that goes on to read the bundle.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn report(component: Component, found: &io::Result<PathBuf>) -> ComponentReport {
    ComponentReport::of_lookup(found, |_| {
        let matching =
            ComponentReport::matching(env!("CARGO_PKG_VERSION"), component.control_protocol());
        // The app's manifest carries the Direct version in place of the media ABI.
        match component {
            Component::App => ComponentReport {
                media_abi: None,
                ..matching
            },
            Component::Host => matching,
        }
    })
}

/// What the Linux app says where GTK 4 is missing: it cannot start without it.
#[cfg(target_os = "linux")]
pub const NO_GTK: &str = "GTK 4 is not installed (libgtk-4.so.1), so the RDX app cannot open a window: install it from the system's packages (libgtk-4-1 on Debian and Ubuntu, gtk4 on Fedora).";

/// What the Linux app says where it has no decoder: it refuses every session without one.
#[cfg(target_os = "linux")]
pub const NO_DECODER: &str = "No video decoder for the RDX app: install Cisco's openh264 2.3 to 2.6 (libopenh264-7 on Debian and Ubuntu, openh264 on Fedora and Arch), or VA-API (libva.so.2 and libva-drm.so.2) with a driver for the GPU. RDX does not use FFmpeg.";

/// What the Linux app needs of this computer that RDX does not ship: GTK 4, and a video
/// decoder, VA-API or openh264 (whose file names `rdx_openh264::abi::KNOWN` holds). Found by
/// name in the system's library folders; nothing is loaded or run, so a library of a release
/// the app refuses, or Fedora's `noopenh264` stand-in, counts here as installed.
#[cfg(target_os = "linux")]
#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct AppRuntime {
    /// A sentence for each thing that is missing; none where all is there.
    pub missing: Vec<&'static str>,
}

#[cfg(target_os = "linux")]
impl AppRuntime {
    pub fn describe(&self) -> String {
        if self.missing.is_empty() {
            "GTK 4 and a video decoder are installed".into()
        } else {
            self.missing.join(" ")
        }
    }
}

/// The app's runtime as this computer's library folders hold it.
#[cfg(target_os = "linux")]
pub fn app_runtime() -> AppRuntime {
    let multiarch = format!("{}-linux-gnu", std::env::consts::ARCH);
    let folders = [
        "/lib".to_owned(),
        "/lib64".to_owned(),
        "/usr/lib".to_owned(),
        "/usr/lib64".to_owned(),
        "/usr/local/lib".to_owned(),
        format!("/lib/{multiarch}"),
        format!("/usr/lib/{multiarch}"),
    ];
    let folders = folders.map(PathBuf::from);
    app_runtime_in(&folders)
}

#[cfg(target_os = "linux")]
fn app_runtime_in(folders: &[PathBuf]) -> AppRuntime {
    let has = |name: &str| folders.iter().any(|folder| folder.join(name).is_file());
    let has_vaapi = has("libva.so.2") && has("libva-drm.so.2");
    let has_openh264 = rdx_openh264::abi::KNOWN
        .iter()
        .any(|release| has(release.file));
    let mut missing = Vec::new();
    if !has("libgtk-4.so.1") {
        missing.push(NO_GTK);
    }
    if !(has_vaapi || has_openh264) {
        missing.push(NO_DECODER);
    }
    AppRuntime { missing }
}

/// The Windows host as a start would find it: the package this CLI's catalog pins, verified
/// where a start runs it from (the administrator-only copy when sign-in startup runs one,
/// else the account's own folder), and nothing started.
#[cfg(target_os = "windows")]
pub fn inspect_host() -> ComponentReport {
    #[cfg(feature = "windows-host-catalog")]
    {
        let found = what_a_start_runs(
            crate::windows_startup::elevated_host(),
            crate::windows_host_install::check_fixed,
            crate::windows_host_install::check_package,
        );
        ComponentReport::of_lookup(&found, |_| {
            ComponentReport::matching(env!("CARGO_PKG_VERSION"), rdx_control::CONTROL_PROTOCOL)
        })
    }
    #[cfg(not(feature = "windows-host-catalog"))]
    ComponentReport::no_catalog()
}

/// The Windows RDX app as a join would find it: the one this CLI's catalog pins, verified where
/// it is installed, and nothing installed.
#[cfg(target_os = "windows")]
pub fn inspect_app() -> ComponentReport {
    if !cfg!(feature = "windows-app-catalog") {
        return ComponentReport::no_catalog();
    }
    if crate::app_tree::BUNDLED {
        return app_report(&crate::windows_app_install::bundled());
    }
    app_report(&crate::windows_app_install::existing())
}

/// The report of the Windows app launch validation found, or why it is not accepted. Its pin
/// names this CLI's version, and the app speaks Direct in place of the media ABI.
#[cfg(any(test, target_os = "windows"))]
fn app_report<T>(found: &io::Result<T>) -> ComponentReport {
    ComponentReport::of_lookup(found, |_| ComponentReport {
        media_abi: None,
        ..ComponentReport::matching(
            env!("CARGO_PKG_VERSION"),
            rdx_control::viewer::CONTROL_PROTOCOL,
        )
    })
}

/// The host a start would find, out of the three places it can be, in the order a start
/// takes them. `elevated` is the administrator-only copy that sign-in startup runs at the
/// highest run level, when startup runs one (`Some` holds the outcome of checking that copy
/// against the package this build pins); it is the host a start runs then, so a copy that
/// does not verify is not made up for by another. Otherwise `fixed` is the account's own host folder, and
/// `package` the content-addressed package it is refreshed from. A host that is present but
/// rejected is `NotVerified` (an error that is not `NotFound`), never `NotInstalled`.
#[cfg(any(test, all(target_os = "windows", feature = "windows-host-catalog")))]
pub fn what_a_start_runs<T>(
    elevated: Option<io::Result<T>>,
    fixed: impl FnOnce() -> io::Result<Option<io::Result<T>>>,
    package: impl FnOnce() -> io::Result<Option<T>>,
) -> io::Result<T> {
    if let Some(found) = elevated {
        return found.map_err(rejected);
    }
    let present = match fixed()? {
        Some(Ok(host)) => return Ok(host),
        Some(Err(error)) => Some(error),
        None => None,
    };
    match (package()?, present) {
        (Some(host), _) => Ok(host),
        (None, Some(error)) => Err(rejected(error)),
        (None, None) => Err(io::ErrorKind::NotFound.into()),
    }
}

/// A host that is there and fails its checks. Whatever the check failed on, even a file
/// missing inside it, the host is present, so it is never read as `NotFound`.
#[cfg(any(test, all(target_os = "windows", feature = "windows-host-catalog")))]
fn rejected(error: io::Error) -> io::Error {
    if error.kind() == io::ErrorKind::NotFound {
        io::Error::new(io::ErrorKind::InvalidData, error)
    } else {
        error
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn missing_bundle_is_not_installed() {
        let report = report(Component::Host, &Err(io::ErrorKind::NotFound.into()));
        assert_eq!(report.state, ComponentState::NotInstalled);
        assert_eq!(report.describe(), "not installed");
        assert!(report.version.is_none());
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn rejected_bundle_is_not_verified_and_hides_details() {
        let report = report(Component::Host, &Err(io::Error::other("synthetic")));
        assert_eq!(report.state, ComponentState::NotVerified);
        assert!(report.describe().contains("not usable"));
        assert!(!report.describe().contains("synthetic"));
        assert!(report.version.is_none());
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn accepted_bundle_reports_the_profile_it_was_validated_against() {
        let report = report(Component::Host, &Ok(PathBuf::from("/synthetic")));
        assert_eq!(report.state, ComponentState::Matches);
        assert_eq!(report.version.as_deref(), Some(env!("CARGO_PKG_VERSION")));
        assert_eq!(report.control_protocol, Some(rdx_control::CONTROL_PROTOCOL));
        assert_eq!(report.session_protocol, Some(SESSION_PROTOCOL));
        assert_eq!(report.media_abi, Some(MEDIA_ABI));
        assert_eq!(
            report.describe(),
            format!(
                "installed {} ({CHANNEL}), matches this CLI",
                env!("CARGO_PKG_VERSION")
            )
        );
    }

    /// The RDX app speaks Direct, not the media ABI: a matching app says so, and none of the
    /// host's media profile.
    #[cfg(target_os = "macos")]
    #[test]
    fn an_accepted_app_reports_its_own_profile_without_a_media_abi() {
        let report = report(Component::App, &Ok(PathBuf::from("/synthetic")));
        assert_eq!(report.state, ComponentState::Matches);
        assert_eq!(
            report.control_protocol,
            Some(Component::App.control_protocol())
        );
        assert_eq!(report.media_abi, None);
        let json = serde_json::to_value(&report).unwrap();
        assert!(json.get("media_abi").is_none(), "{json}");
    }

    /// A bundled macOS CLI pins no app catalog: `doctor` inspects the enclosing bundle via
    /// `installed::bundle_component` instead of returning `NoCatalog`.
    #[cfg(all(target_os = "macos", feature = "in-app"))]
    #[test]
    fn bundled_macos_app_inspection_checks_the_enclosing_bundle_instead_of_no_catalog() {
        let inspected = inspect(Component::App);
        assert_ne!(inspected.state, ComponentState::NoCatalog);
        assert_eq!(
            inspected,
            report(Component::App, &installed::bundle_component(Component::App))
        );
    }

    /// A host left in the fixed folder that no longer verifies (from before a CLI update) is
    /// present and unusable, as macOS says of a rejected bundle: not "not installed".
    #[test]
    fn a_host_present_but_not_verified_is_not_verified_and_an_absent_one_is_not_installed() {
        let state = |fixed: io::Result<Option<io::Result<u8>>>, package: io::Result<Option<u8>>| {
            let found = what_a_start_runs(None, || fixed, || package);
            ComponentReport::of_lookup(&found, |_| ComponentReport::matching("1.2.3", 1)).state
        };
        let rejected = || Some(Err(io::Error::other("synthetic")));
        // A file missing inside the folder is a folder that fails, not an absent one.
        let incomplete = || Some(Err(io::ErrorKind::NotFound.into()));
        assert_eq!(state(Ok(rejected()), Ok(None)), ComponentState::NotVerified);
        assert_eq!(
            state(Ok(incomplete()), Ok(None)),
            ComponentState::NotVerified
        );
        assert_eq!(
            state(Err(io::ErrorKind::PermissionDenied.into()), Ok(None)),
            ComponentState::NotVerified
        );
        assert_eq!(state(Ok(None), Ok(None)), ComponentState::NotInstalled);
        // Launching refreshes the folder from the verified package, so that one is usable.
        assert_eq!(state(Ok(rejected()), Ok(Some(1))), ComponentState::Matches);
        assert_eq!(state(Ok(None), Ok(Some(1))), ComponentState::Matches);
        assert_eq!(state(Ok(Some(Ok(1))), Ok(None)), ComponentState::Matches);
    }

    /// Sign-in startup at the highest run level runs the administrator-only copy, so that is
    /// the host a start runs: it decides alone, and nothing else is looked at.
    #[test]
    fn the_elevated_copy_decides_alone_when_startup_runs_one() {
        let nothing_else = || -> io::Result<Option<io::Result<u8>>> {
            unreachable!("the account's own folder is not what a start runs")
        };
        let no_package = || -> io::Result<Option<u8>> { unreachable!("nor its package") };
        let found = what_a_start_runs(Some(Ok(1)), nothing_else, no_package);
        assert_eq!(found.unwrap(), 1);

        // Another build's copy does not verify, and the account's own matching host does
        // not stand in for it.
        let other_build = Some(Err(io::Error::from(io::ErrorKind::NotFound)));
        let found = what_a_start_runs(other_build, nothing_else, no_package);
        let report = ComponentReport::of_lookup(&found, |_| unreachable!("it is rejected"));
        assert_eq!(report.state, ComponentState::NotVerified);
    }

    /// The Windows app's pin names this CLI's version, and the app speaks the viewer's control
    /// protocol and Direct, not the media ABI. One that is missing is not installed; one that
    /// is there and fails its checks is not verified, and says nothing of what it carries.
    #[test]
    fn a_windows_app_reports_the_clis_version_and_no_media_abi() {
        let report = app_report(&Ok(()));
        assert_eq!(report.state, ComponentState::Matches);
        assert_eq!(report.version.as_deref(), Some(env!("CARGO_PKG_VERSION")));
        assert_eq!(
            report.control_protocol,
            Some(rdx_control::viewer::CONTROL_PROTOCOL)
        );
        assert_eq!(report.session_protocol, Some(SESSION_PROTOCOL));
        let json = serde_json::to_value(&report).unwrap();
        assert!(json.get("media_abi").is_none(), "{json}");
        assert_eq!(
            report.describe(),
            format!(
                "installed {} ({CHANNEL}), matches this CLI",
                env!("CARGO_PKG_VERSION")
            )
        );

        let absent = app_report::<()>(&Err(io::ErrorKind::NotFound.into()));
        assert_eq!(absent.state, ComponentState::NotInstalled);
        let rejected = app_report::<()>(&Err(io::Error::other("synthetic")));
        assert_eq!(rejected.state, ComponentState::NotVerified);
        assert!(rejected.version.is_none() && rejected.control_protocol.is_none());
    }

    /// A build without the catalog is not a component that failed to verify: it says why
    /// nothing can be installed, and carries no details.
    #[test]
    fn a_build_without_a_catalog_says_so_and_reports_no_details() {
        let report = ComponentReport::no_catalog();
        assert_eq!(report.state, ComponentState::NoCatalog);
        assert_eq!(
            report.describe(),
            "unavailable: this build has no trusted catalog for it"
        );
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json, serde_json::json!({ "state": "no_catalog" }));
    }

    /// The Linux app runs on GTK 4 and decodes with VA-API or openh264, none of which RDX ships:
    /// doctor names what is missing in words a person can act on, and nothing where all is
    /// there. VA-API needs both of its libraries, and either decoder is enough.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_apps_runtime_names_what_is_missing_in_plain_words() {
        let folder =
            std::env::temp_dir().join(format!("rdx-app-runtime-{}", rdx_control::nonce().unwrap()));
        std::fs::create_dir(&folder).unwrap();
        let found = |names: &[&str]| {
            for entry in std::fs::read_dir(&folder).unwrap() {
                std::fs::remove_file(entry.unwrap().path()).unwrap();
            }
            for name in names {
                std::fs::write(folder.join(name), b"").unwrap();
            }
            app_runtime_in(std::slice::from_ref(&folder))
        };
        let nothing = found(&[]);
        let gtk_alone = found(&["libgtk-4.so.1"]);
        let half_of_vaapi = found(&["libgtk-4.so.1", "libva.so.2"]);
        let vaapi = found(&["libgtk-4.so.1", "libva.so.2", "libva-drm.so.2"]);
        let openh264 = found(&["libgtk-4.so.1", "libopenh264.so.7"]);
        let newer_openh264 = found(&["libgtk-4.so.1", "libopenh264.so.8"]);
        let ffmpeg_alone = found(&["libgtk-4.so.1", "libavcodec.so.60"]);
        let decoder_alone = found(&["libopenh264.so.8"]);
        std::fs::remove_dir_all(&folder).unwrap();
        assert_eq!(nothing.missing, [NO_GTK, NO_DECODER]);
        assert_eq!(gtk_alone.missing, [NO_DECODER]);
        assert_eq!(half_of_vaapi.missing, [NO_DECODER]);
        assert!(vaapi.missing.is_empty());
        assert!(openh264.missing.is_empty());
        assert!(newer_openh264.missing.is_empty());
        assert_eq!(
            ffmpeg_alone.missing,
            [NO_DECODER],
            "FFmpeg is no decoder RDX uses"
        );
        assert_eq!(decoder_alone.missing, [NO_GTK]);
        assert_eq!(
            openh264.describe(),
            "GTK 4 and a video decoder are installed"
        );
        assert_eq!(nothing.describe(), format!("{NO_GTK} {NO_DECODER}"));
    }

    /// A Linux build whose catalog pins no host or app can neither install nor accept one,
    /// as a Windows build without the catalog cannot: it says so, and never "not installed".
    /// An unreadable catalog is a component that cannot be verified.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_component_the_catalog_does_not_pin_is_said_to_have_no_catalog() {
        use crate::component_catalog::{Catalog, ExistingTrust};
        let root = PathBuf::from("/synthetic");
        let unpinned = Catalog {
            isolated_root: Some(root.clone()),
            private_root: root.clone(),
            cache_root: root.join("cache"),
            attempt_root: root.join("attempts"),
            artifacts: Vec::new(),
            app_pin_error: None,
            existing_trust: ExistingTrust::ExactPin,
            fixture: false,
            loopback_source: false,
        };
        let unpinned = Ok(unpinned);
        for component in [Component::Host, Component::App] {
            let report = inspect_in(component, &unpinned);
            assert_eq!(report.state, ComponentState::NoCatalog, "{component:?}");
        }
        let unreadable = inspect_in(Component::Host, &Err(io::Error::other("synthetic")));
        assert_eq!(unreadable.state, ComponentState::NotVerified);
    }

    /// Protects every `DoctorState` wire word, summary, CLI hint, and JSON shape of
    /// `VirtualMicReport`, plus macOS/Linux/Windows read-only classification rules.
    #[test]
    fn virtual_mic_report_preserves_doctor_states_and_platform_classifications() {
        for state in DoctorState::ALL {
            let report = VirtualMicReport::of(state, None);
            assert_eq!(report.state, state.as_str());
            assert_eq!(report.summary, state.summary());
            assert_eq!(report.hint, state.cli_hint());
            assert_eq!(report.doctor_state(), state);
            let json = serde_json::to_value(&report).unwrap();
            assert_eq!(json["state"], state.as_str());
            assert_eq!(json["summary"], state.summary());
            assert_eq!(json.get("driver_version"), None);
            if let Some(hint) = state.cli_hint() {
                assert_eq!(json["hint"], hint);
                assert!(report.describe().contains(hint));
            } else {
                assert_eq!(json.get("hint"), None);
                assert_eq!(report.describe(), state.summary());
            }
        }

        // macOS classification: missing, untrusted signature, version mismatch, unloaded plugin,
        // wrong ABI, missing hidden sink, and ready.
        let loaded = MacOsCoreAudioProbe {
            plugin_loaded: true,
            abi_version: Some(RDX_VIRTMIC_ABI_VERSION),
            sink_present: true,
        };
        let unloaded = MacOsCoreAudioProbe {
            plugin_loaded: false,
            abi_version: None,
            sink_present: false,
        };
        assert_eq!(
            classify_macos_virtmic(false, false, None, None, unloaded),
            DoctorState::NotInstalled
        );
        assert_eq!(
            classify_macos_virtmic(true, false, None, None, loaded),
            DoctorState::NotVerified
        );
        assert_eq!(
            classify_macos_virtmic(
                true,
                true,
                Some(("1.0.0", "1")),
                Some(("1.0.1", "2")),
                loaded
            ),
            DoctorState::Outdated
        );
        assert_eq!(
            classify_macos_virtmic(
                true,
                true,
                Some(("1.0.0", "1")),
                Some(("1.0.0", "1")),
                unloaded
            ),
            DoctorState::RestartRequired
        );
        assert_eq!(
            classify_macos_virtmic(
                true,
                true,
                Some(("1.0.0", "1")),
                Some(("1.0.0", "1")),
                MacOsCoreAudioProbe {
                    plugin_loaded: true,
                    abi_version: Some(2),
                    sink_present: true,
                }
            ),
            DoctorState::Outdated
        );
        assert_eq!(
            classify_macos_virtmic(
                true,
                true,
                Some(("1.0.0", "1")),
                Some(("1.0.0", "1")),
                MacOsCoreAudioProbe {
                    plugin_loaded: true,
                    abi_version: Some(RDX_VIRTMIC_ABI_VERSION),
                    sink_present: false,
                }
            ),
            DoctorState::RestartRequired
        );
        assert_eq!(
            classify_macos_virtmic(
                true,
                true,
                Some(("1.0.0", "1")),
                Some(("1.0.0", "1")),
                loaded
            ),
            DoctorState::Ready
        );
        assert_eq!(
            plist_string(
                "<dict><key>CFBundleShortVersionString</key><string>1.2.3</string></dict>",
                "CFBundleShortVersionString"
            )
            .as_deref(),
            Some("1.2.3")
        );

        // Linux & Windows read-only classifiers.
        assert_eq!(
            classify_linux_virtmic(true, true, false, false),
            DoctorState::Ready
        );
        assert_eq!(
            classify_linux_virtmic(false, false, true, true),
            DoctorState::Ready
        );
        assert_eq!(
            classify_linux_virtmic(true, false, false, false),
            DoctorState::NotInstalled
        );
        assert_eq!(
            classify_windows_virtmic(true, true, false),
            DoctorState::Ready
        );
        assert_eq!(
            classify_windows_virtmic(false, true, false),
            DoctorState::RestartRequired
        );
        assert_eq!(
            classify_windows_virtmic(false, false, true),
            DoctorState::ThirdPartyAvailable
        );
        assert_eq!(
            classify_windows_virtmic(false, false, false),
            DoctorState::NotInstalled
        );
        #[cfg(target_os = "windows")]
        assert_eq!(
            inspect_virtual_mic(),
            VirtualMicReport::of(DoctorState::Unsupported, None)
        );
    }

    /// Protects `WatchStatus` macOS fingerprint caching: repeated checks reuse verified driver
    /// facts while bundle metadata is unchanged, and immediately re-verify when the installed
    /// `.driver` (plist, Mach-O binary, code signature) or host `.app` bundle (or nested driver
    /// plist) changes, is removed, or mutates mid-verification.
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_virtual_mic_verify_cache_hits_and_invalidates_on_change_or_removal() {
        use macos_virtual_mic::{CachedFacts, VerifiedDriverFacts, VerifyCache};
        use std::fs;

        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        let root = Cleanup(std::env::temp_dir().join(format!(
            "rdx-virtmic-cache-{}",
            rdx_control::nonce().expect("nonce")
        )));
        let driver_name = "RDXMicrophoneDevelopment.driver";
        let exec_name = "RDXMicrophoneDevelopment";
        let installed = root.0.join(driver_name);
        let plist = installed.join("Contents/Info.plist");
        let binary = installed.join("Contents/MacOS").join(exec_name);
        let code_resources = installed.join("Contents/_CodeSignature/CodeResources");
        let host = root.0.join("RDX Host Development.app");
        let nested_plist = host
            .join("Contents/Library/Audio/Plug-Ins/HAL")
            .join(driver_name)
            .join("Contents/Info.plist");

        let mut cache = VerifyCache::default();
        let mut calls = 0usize;
        let facts = |ver: &str, ok: bool| VerifiedDriverFacts {
            signature_ok: ok,
            installed_ver: Some((ver.to_owned(), "1".to_owned())),
            bundled_ver: Some((ver.to_owned(), "1".to_owned())),
        };

        // Absent driver: returns Absent without running expensive verification.
        assert_eq!(
            cache.resolve(&installed, exec_name, Some(&host), driver_name, || {
                calls += 1;
                facts("1.0.0", true)
            }),
            CachedFacts::Absent
        );
        assert_eq!(calls, 0);

        // Create driver bundle: first call misses and populates cache; second hits cache.
        fs::create_dir_all(binary.parent().unwrap()).unwrap();
        fs::create_dir_all(code_resources.parent().unwrap()).unwrap();
        fs::write(&plist, b"plist-v1").unwrap();
        fs::write(&binary, b"macho-v1").unwrap();
        fs::write(&code_resources, b"seal-v1").unwrap();

        assert_eq!(
            cache.resolve(&installed, exec_name, Some(&host), driver_name, || {
                calls += 1;
                facts("1.0.0", true)
            }),
            CachedFacts::Present(facts("1.0.0", true))
        );
        assert_eq!(calls, 1);

        assert_eq!(
            cache.resolve(&installed, exec_name, Some(&host), driver_name, || {
                calls += 1;
                facts("should-not-run", false)
            }),
            CachedFacts::Present(facts("1.0.0", true))
        );
        assert_eq!(calls, 1, "unchanged bundle must hit fingerprint cache");

        // Modifying Info.plist invalidates cache.
        fs::write(&plist, b"plist-v2-longer").unwrap();
        assert_eq!(
            cache.resolve(&installed, exec_name, Some(&host), driver_name, || {
                calls += 1;
                facts("1.0.1", true)
            }),
            CachedFacts::Present(facts("1.0.1", true))
        );
        assert_eq!(calls, 2);

        // Tampering with Mach-O binary invalidates cache.
        fs::write(&binary, b"macho-tampered-bytes").unwrap();
        assert_eq!(
            cache.resolve(&installed, exec_name, Some(&host), driver_name, || {
                calls += 1;
                facts("1.0.1", false)
            }),
            CachedFacts::Present(facts("1.0.1", false))
        );
        assert_eq!(calls, 3);

        // Modifying _CodeSignature/CodeResources invalidates cache.
        fs::write(&code_resources, b"seal-v2-changed").unwrap();
        assert_eq!(
            cache.resolve(&installed, exec_name, Some(&host), driver_name, || {
                calls += 1;
                facts("1.0.1", true)
            }),
            CachedFacts::Present(facts("1.0.1", true))
        );
        assert_eq!(calls, 4);

        // Installing host bundle + nested driver Info.plist invalidates cache, then hits again.
        fs::create_dir_all(nested_plist.parent().unwrap()).unwrap();
        fs::write(&nested_plist, b"nested-plist-v1").unwrap();
        assert_eq!(
            cache.resolve(&installed, exec_name, Some(&host), driver_name, || {
                calls += 1;
                facts("1.0.2", true)
            }),
            CachedFacts::Present(facts("1.0.2", true))
        );
        assert_eq!(calls, 5);
        assert_eq!(
            cache.resolve(&installed, exec_name, Some(&host), driver_name, || {
                calls += 1;
                facts("should-not-run", false)
            }),
            CachedFacts::Present(facts("1.0.2", true))
        );
        assert_eq!(calls, 5);

        // Updating nested driver Info.plist inside host bundle invalidates cache.
        fs::write(&nested_plist, b"nested-plist-v2-updated").unwrap();
        assert_eq!(
            cache.resolve(&installed, exec_name, Some(&host), driver_name, || {
                calls += 1;
                facts("1.0.3", true)
            }),
            CachedFacts::Present(facts("1.0.3", true))
        );
        assert_eq!(calls, 6);

        // Concurrent modification mid-verification must not cache stale facts.
        fs::write(&binary, b"macho-trigger-miss").unwrap();
        assert_eq!(
            cache.resolve(&installed, exec_name, Some(&host), driver_name, || {
                calls += 1;
                fs::write(&binary, b"macho-changed-mid-verify-longer").unwrap();
                facts("stale", false)
            }),
            CachedFacts::Present(facts("stale", false))
        );
        assert_eq!(calls, 7);
        assert_eq!(
            cache.resolve(&installed, exec_name, Some(&host), driver_name, || {
                calls += 1;
                facts("fresh", true)
            }),
            CachedFacts::Present(facts("fresh", true))
        );
        assert_eq!(
            calls, 8,
            "mid-verification mutation must leave cache empty for the next tick"
        );

        // Removing the installed driver clears the cache; reinstalling re-verifies.
        fs::remove_dir_all(&installed).unwrap();
        assert_eq!(
            cache.resolve(&installed, exec_name, Some(&host), driver_name, || {
                calls += 1;
                facts("should-not-run", true)
            }),
            CachedFacts::Absent
        );
        assert_eq!(calls, 8);

        fs::create_dir_all(binary.parent().unwrap()).unwrap();
        fs::write(&plist, b"plist-reinstalled").unwrap();
        fs::write(&binary, b"macho-reinstalled").unwrap();
        assert_eq!(
            cache.resolve(&installed, exec_name, Some(&host), driver_name, || {
                calls += 1;
                facts("1.0.4", true)
            }),
            CachedFacts::Present(facts("1.0.4", true))
        );
        assert_eq!(calls, 9);
    }
}
