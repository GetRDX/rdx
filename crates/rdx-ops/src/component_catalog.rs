use crate::component::Component;
use serde::Deserialize;
use std::{io, path::PathBuf};

#[cfg(feature = "distribution-fixture")]
const _: () = match rdx_control::CHANNEL.as_bytes() {
    b"development" => (),
    _ => panic!("distribution fixture requires development channel"),
};

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ArtifactPin {
    pub component: Component,
    pub version: String,
    pub rust_target: String,
    pub component_architecture: String,
    pub control_protocol: u8,
    pub session_protocol: u8,
    #[serde(default, deserialize_with = "crate::component::version_field")]
    pub media_abi: Option<u8>,
    #[serde(default, deserialize_with = "crate::component::version_field")]
    pub owner_wire: Option<u8>,
    #[serde(default, deserialize_with = "crate::component::version_field")]
    pub direct_version: Option<u8>,
    pub app_name: String,
    pub url: String,
    pub compressed_bytes: u64,
    pub archive_sha256: String,
    pub tree_sha256: String,
    pub max_expanded_bytes: u64,
    pub max_entries: u32,
    pub max_file_bytes: u64,
    pub max_path_bytes: u32,
    pub max_depth: u16,
    #[cfg(target_os = "macos")]
    pub codesign_requirement: String,
    #[cfg(target_os = "macos")]
    pub team_identifier: String,
}

pub(crate) struct Catalog {
    pub isolated_root: Option<PathBuf>,
    pub private_root: PathBuf,
    pub cache_root: PathBuf,
    pub attempt_root: PathBuf,
    pub artifacts: Vec<ArtifactPin>,
    pub app_pin_error: Option<String>,
    pub existing_trust: ExistingTrust,
    pub fixture: bool,
    pub loopback_source: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ExistingTrust {
    // Only macOS development builds adopt an installed component without an exact pin.
    #[cfg(target_os = "macos")]
    CompatibleDevelopment,
    ExactPin,
}

pub(crate) fn production() -> io::Result<Catalog> {
    #[cfg(target_os = "macos")]
    {
        let home = rdx_control::account_home()?;
        let root = home.join("Library/Caches/RDX").join(rdx_control::CHANNEL);
        let mut catalog = Catalog {
            isolated_root: None,
            private_root: root.clone(),
            cache_root: root.join("components"),
            attempt_root: root.join("attempts"),
            artifacts: Vec::new(),
            app_pin_error: None,
            existing_trust: if rdx_control::CHANNEL == "development" {
                ExistingTrust::CompatibleDevelopment
            } else {
                ExistingTrust::ExactPin
            },
            fixture: false,
            loopback_source: false,
        };
        if let Some(bytes) = option_env!("RDX_DEVELOPMENT_COMPONENT_PINS") {
            catalog.artifacts = development_component_pins(bytes.as_bytes(), rdx_control::CHANNEL)?;
            for pin in &catalog.artifacts {
                crate::component_install::verify_pin(pin, &catalog)?;
            }
        }
        load_development_app_pins(
            &mut catalog,
            option_env!("RDX_DEVELOPMENT_APP_PINS").map(str::as_bytes),
            rdx_control::CHANNEL,
        );
        #[cfg(feature = "macos-release-catalog")]
        return embedded_macos_release(catalog, include_bytes!(env!("RDX_COMPILED_RELEASE_PINS")));
        #[cfg(not(feature = "macos-release-catalog"))]
        return Ok(catalog);
    }
    #[cfg(target_os = "linux")]
    {
        let home = rdx_control::account_home()?;
        let root = home.join(".local/share/rdx").join(rdx_control::CHANNEL);
        let catalog = Catalog {
            private_root: root.clone(),
            cache_root: root.join("cache"),
            attempt_root: root.join("attempts"),
            isolated_root: Some(root),
            artifacts: Vec::new(),
            app_pin_error: None,
            existing_trust: ExistingTrust::ExactPin,
            fixture: false,
            loopback_source: false,
        };
        #[cfg(feature = "development-catalog")]
        let mut catalog = development(catalog, include_str!(env!("RDX_DEVELOPMENT_CATALOG")))?;
        #[cfg(not(feature = "development-catalog"))]
        let mut catalog = catalog;
        if rdx_control::CHANNEL == "release" {
            // A release CLI's pins are all or nothing, as on macOS: one it cannot use stops it.
            for (bytes, component) in [
                (LINUX_HOST_CATALOG, Component::Host),
                (LINUX_APP_CATALOG, Component::App),
            ] {
                let Some(bytes) = bytes else { continue };
                let pins = linux_release_pins(bytes, rdx_control::CHANNEL, component)?;
                for pin in &pins {
                    crate::component_install::verify_pin(pin, &catalog)?;
                }
                catalog.artifacts.extend(pins);
            }
            return Ok(catalog);
        }
        if let Some(bytes) = LINUX_HOST_CATALOG {
            let pins = development_component_pins(bytes, rdx_control::CHANNEL)?;
            for pin in &pins {
                crate::component_install::verify_pin(pin, &catalog)?;
            }
            catalog.artifacts.extend(pins);
        }
        load_development_app_pins(&mut catalog, LINUX_APP_CATALOG, rdx_control::CHANNEL);
        Ok(catalog)
    }
}

/// The RDX app's pin, compiled in from the file `RDX_LINUX_APP_CATALOG` names
/// (`scripts/package_linux_app.py` writes it), for the channel the CLI is built for.
#[cfg(all(target_os = "linux", feature = "linux-app-catalog"))]
const LINUX_APP_CATALOG: Option<&[u8]> = Some(include_bytes!(env!("RDX_LINUX_APP_CATALOG")));
#[cfg(all(target_os = "linux", not(feature = "linux-app-catalog")))]
const LINUX_APP_CATALOG: Option<&[u8]> = None;

#[cfg(all(feature = "linux-app-catalog", target_os = "linux"))]
const _: () = match rdx_control::CHANNEL.as_bytes() {
    b"development" | b"release" => (),
    _ => panic!("the Linux app catalog requires the development or release channel"),
};

/// The host's pin, compiled in from the file `RDX_LINUX_HOST_CATALOG` names
/// (`scripts/package_linux_app.py --component host` writes it). Like the macOS host's, it is
/// all or nothing: a CLI whose host pin is unusable does not run at all.
#[cfg(all(target_os = "linux", feature = "linux-host-catalog"))]
const LINUX_HOST_CATALOG: Option<&[u8]> = Some(include_bytes!(env!("RDX_LINUX_HOST_CATALOG")));
#[cfg(all(target_os = "linux", not(feature = "linux-host-catalog")))]
const LINUX_HOST_CATALOG: Option<&[u8]> = None;

#[cfg(all(feature = "linux-host-catalog", target_os = "linux"))]
const _: () = match rdx_control::CHANNEL.as_bytes() {
    b"development" | b"release" => (),
    _ => panic!("the Linux host catalog requires the development or release channel"),
};

/// Whether the release pins compiled into this CLI name the RDX app: `build.rs` sets this from the
/// pins it embeds, whatever the environment held, so only a CLI built with an app pin offers it.
pub(crate) const RELEASE_PINS_APP: bool =
    cfg!(all(target_os = "macos", feature = "macos-release-catalog"))
        && match option_env!("RDX_RELEASE_PINS_APP") {
            Some(value) => matches!(value.as_bytes(), b"1"),
            None => false,
        };

#[cfg(target_os = "macos")]
const _: () = match (
    option_env!("RDX_DEVELOPMENT_APP_PINS"),
    rdx_control::CHANNEL.as_bytes(),
) {
    (None, _) | (Some(_), b"development") => (),
    (Some(_), _) => panic!("development app pins require the development channel"),
};

#[cfg(target_os = "macos")]
const _: () = match (
    option_env!("RDX_DEVELOPMENT_COMPONENT_PINS"),
    rdx_control::CHANNEL.as_bytes(),
) {
    (None, _) | (Some(_), b"development") => (),
    (Some(_), _) => panic!("development component pins require the development channel"),
};

/// The host a published development build downloads, compiled in by
/// `scripts/beta/build.py --component-base-url` on macOS and by `linux-host-catalog` on Linux.
/// Unlike the app's pin, it is all or nothing: a CLI whose host pin is unusable must not run at
/// all.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn development_component_pins(bytes: &[u8], channel: &str) -> io::Result<Vec<ArtifactPin>> {
    let refused = || {
        rdx_control::invalid("integrity: compiled development pins must name one host to download")
    };
    let file: CompiledPinFile = serde_json::from_slice(bytes).map_err(|_| refused())?;
    if file.schema_version != 1
        || file.channel != "development"
        || channel != "development"
        || file.artifacts.len() != 1
        || file.artifacts[0].component != Component::Host
        || file.artifacts[0].url.is_empty()
    {
        return Err(refused());
    }
    Ok(file.artifacts)
}

/// The app's pins of a development build: on macOS `RDX_DEVELOPMENT_APP_PINS`, on Linux the
/// catalog `linux-app-catalog` compiles in. Unlike the host's, an unusable one costs the app
/// alone (`load_development_app_pins`).
fn development_app_pins(bytes: &[u8], channel: &str) -> io::Result<Vec<ArtifactPin>> {
    let file: CompiledPinFile = serde_json::from_slice(bytes)
        .map_err(|_| rdx_control::invalid("integrity: invalid compiled app pins"))?;
    if file.schema_version != 1
        || file.channel != "development"
        || channel != "development"
        || file.artifacts.len() != 1
        || file.artifacts[0].component != Component::App
    {
        return Err(rdx_control::invalid(
            "integrity: compiled app pins require the development channel and exactly one app",
        ));
    }
    Ok(file.artifacts)
}

fn load_development_app_pins(catalog: &mut Catalog, bytes: Option<&[u8]>, channel: &str) {
    let Some(bytes) = bytes else {
        return;
    };
    let pins = development_app_pins(bytes, channel).and_then(|pins| {
        for pin in &pins {
            crate::component_install::verify_pin(pin, catalog)?;
        }
        Ok(pins)
    });
    match pins {
        Ok(pins) => catalog.artifacts.extend(pins),
        Err(error) => {
            catalog.app_pin_error = Some(format!("integrity: invalid compiled app pin: {error}"));
        }
    }
}

/// The one pin of `component` a Linux release CLI compiles in (`scripts/package_linux_app.py
/// --channel release` writes it): of the release channel, which the CLI must be built for, and
/// naming where it is downloaded from, since a release component is never copied into place.
#[cfg(target_os = "linux")]
fn linux_release_pins(
    bytes: &[u8],
    channel: &str,
    component: Component,
) -> io::Result<Vec<ArtifactPin>> {
    let file: CompiledPinFile = serde_json::from_slice(bytes)
        .map_err(|_| rdx_control::invalid("integrity: invalid compiled release pins"))?;
    if file.schema_version != 1
        || file.channel != "release"
        || channel != "release"
        || file.artifacts.len() != 1
        || file.artifacts[0].component != component
        || file.artifacts[0].url.is_empty()
    {
        return Err(rdx_control::invalid(
            "integrity: compiled release pins must name one component to download",
        ));
    }
    Ok(file.artifacts)
}

/// Pins compiled into the CLI: by `build.rs` for a release, and a development build's app
/// pins. They are never read from a file at run time, so nothing a user can write changes
/// which apps the CLI trusts.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CompiledPinFile {
    schema_version: u8,
    channel: String,
    artifacts: Vec<ArtifactPin>,
}

/// The host pin of a release CLI, and its app's where it pins one. They are all or nothing, as
/// `build.rs` checked them: unlike a development build's, a release CLI whose app pin is
/// unusable does not run at all.
#[cfg(all(target_os = "macos", any(feature = "macos-release-catalog", test)))]
fn release_pins(bytes: &[u8], channel: &str) -> io::Result<Vec<ArtifactPin>> {
    let file: CompiledPinFile = serde_json::from_slice(bytes)
        .map_err(|_| rdx_control::invalid("integrity: invalid compiled release pins"))?;
    let count = |component| {
        file.artifacts
            .iter()
            .filter(|pin| pin.component == component)
            .count()
    };
    let apps = count(Component::App);
    if file.schema_version != 1
        || file.channel != "release"
        || channel != "release"
        || count(Component::Host) != 1
        || apps > 1
        || file.artifacts.len() != 1 + apps
    {
        return Err(rdx_control::invalid(
            "integrity: compiled release pins do not describe the release host",
        ));
    }
    // A release app is never copied into place: the CLI acquires it from its source and
    // verifies it exactly as it does the host.
    if file
        .artifacts
        .iter()
        .any(|pin| pin.component == Component::App && pin.url.is_empty())
    {
        return Err(rdx_control::invalid(
            "integrity: a compiled release app pin must name its download source",
        ));
    }
    Ok(file.artifacts)
}

#[cfg(all(target_os = "macos", feature = "macos-release-catalog"))]
fn embedded_macos_release(mut catalog: Catalog, bytes: &[u8]) -> io::Result<Catalog> {
    catalog.artifacts = release_pins(bytes, rdx_control::CHANNEL)?;
    for pin in &catalog.artifacts {
        crate::component_install::verify_pin(pin, &catalog)?;
    }
    Ok(catalog)
}

#[cfg(feature = "distribution-fixture")]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FixtureCatalog {
    schema_version: u8,
    channel: String,
    isolated_root: PathBuf,
    cache_root: PathBuf,
    attempt_root: PathBuf,
    artifacts: Vec<ArtifactPin>,
}

#[cfg(feature = "distribution-fixture")]
pub(crate) fn fixture() -> io::Result<Catalog> {
    parse_fixture(include_str!(env!("RDX_DISTRIBUTION_FIXTURE")))
}

/// The fixture catalog of a macOS development CLI built to prove the install path
/// (`scripts/stage_component_fixture.py`): the host, served from a loopback source.
#[cfg(feature = "distribution-fixture")]
fn parse_fixture(value: &str) -> io::Result<Catalog> {
    let parsed: FixtureCatalog = serde_json::from_str(value)
        .map_err(|_| rdx_control::invalid("invalid compiled fixture catalog"))?;
    let components = [Component::Host];
    if parsed.schema_version != 1
        || parsed.channel != "development"
        || rdx_control::CHANNEL != "development"
    {
        return Err(rdx_control::invalid(
            "fixture catalog requires the development channel",
        ));
    }
    let root = parsed.isolated_root.canonicalize()?;
    let metadata = std::fs::symlink_metadata(&parsed.isolated_root)?;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    if root != parsed.isolated_root
        || !metadata.file_type().is_dir()
        || metadata.file_type().is_symlink()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.permissions().mode() & 0o077 != 0
        || !root.is_absolute()
        || parsed.artifacts.len() != components.len()
        || !parsed.cache_root.starts_with(&root)
        || !parsed.attempt_root.starts_with(&root)
    {
        return Err(rdx_control::invalid("invalid fixture path boundary"));
    }
    for component in components {
        if parsed
            .artifacts
            .iter()
            .filter(|pin| pin.component == component)
            .count()
            != 1
        {
            return Err(rdx_control::invalid(
                "fixture catalog contains unsupported components",
            ));
        }
    }
    Ok(Catalog {
        isolated_root: Some(root.clone()),
        private_root: root,
        cache_root: parsed.cache_root,
        attempt_root: parsed.attempt_root,
        artifacts: parsed.artifacts,
        app_pin_error: None,
        existing_trust: ExistingTrust::ExactPin,
        fixture: true,
        loopback_source: true,
    })
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn development_catalog_keeps_normal_roots_and_validates_artifact_only_input() {
        let catalog = || Catalog {
            isolated_root: Some(PathBuf::from("/synthetic/.local/share/rdx/development")),
            private_root: PathBuf::from("/synthetic/.local/share/rdx/development"),
            cache_root: PathBuf::from("/synthetic/cache"),
            attempt_root: PathBuf::from("/synthetic/attempts"),
            artifacts: Vec::new(),
            app_pin_error: None,
            existing_trust: ExistingTrust::ExactPin,
            fixture: false,
            loopback_source: false,
        };
        let mut value = serde_json::json!({
            "schema_version": 3, "channel": "development",
            "artifacts": [{"component":"host", "version":env!("CARGO_PKG_VERSION"), "rust_target":"x86_64-unknown-linux-gnu",
                "component_architecture":"x86_64", "control_protocol":rdx_control::CONTROL_PROTOCOL,
                "session_protocol":rdx_control::SESSION_PROTOCOL, "media_abi":rdx_control::MEDIA_ABI,
                "app_name":"rdx-host-development-linux-x64", "url":"http://127.0.0.1:19001/host.app.tar.gz",
                "compressed_bytes":1, "archive_sha256":"0".repeat(64), "tree_sha256":"0".repeat(64),
                "max_expanded_bytes":1, "max_entries":1, "max_file_bytes":1, "max_path_bytes":128, "max_depth":8}]
        });
        if rdx_control::CHANNEL == "development"
            && cfg!(all(target_arch = "x86_64", target_env = "gnu"))
        {
            let parsed = development(catalog(), &value.to_string()).unwrap();
            assert_eq!(parsed.isolated_root, catalog().isolated_root);
            assert_eq!(parsed.cache_root, catalog().cache_root);
            assert_eq!(parsed.attempt_root, catalog().attempt_root);
            assert!(!parsed.fixture);
            assert!(parsed.loopback_source);
            assert_eq!(parsed.artifacts.len(), 1);
        } else {
            assert!(development(catalog(), &value.to_string()).is_err());
        }
        for (field, replacement) in [
            ("schema_version", serde_json::json!(2)),
            ("schema_version", serde_json::json!(4)),
            ("channel", serde_json::json!("release")),
            ("isolated_root", serde_json::json!("/other")),
            ("artifacts", serde_json::json!([])),
        ] {
            let mut invalid = value.clone();
            invalid[field] = replacement;
            assert!(development(catalog(), &invalid.to_string()).is_err());
        }
        for (field, replacement) in [
            ("component", "app"),
            ("rust_target", "aarch64-apple-darwin"),
            ("url", "http://example.invalid/host.app.tar.gz"),
            ("team_identifier", "SYNTHETIC"),
        ] {
            let mut invalid = value.clone();
            invalid["artifacts"][0][field] = replacement.into();
            assert!(development(catalog(), &invalid.to_string()).is_err());
        }
        let duplicate = value["artifacts"][0].clone();
        value["artifacts"].as_array_mut().unwrap().push(duplicate);
        assert!(development(catalog(), &value.to_string()).is_err());
    }

    /// The catalog scripts/package_linux_app.py writes for a program of this computer's
    /// architecture, with no source or with `base_url`, as the CLI compiles it in.
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    fn packaged_catalog(base_url: Option<&str>) -> Vec<u8> {
        packaged("app", base_url)
    }

    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    fn packaged(component: &str, base_url: Option<&str>) -> Vec<u8> {
        packaged_for("development", component, base_url)
    }

    /// The catalog scripts/package_linux_app.py writes for `component` ("app" or "host") on
    /// `channel`.
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    fn packaged_for(channel: &str, component: &str, base_url: Option<&str>) -> Vec<u8> {
        let (arch, machine): (&str, u16) = if cfg!(target_arch = "x86_64") {
            ("x64", 62)
        } else {
            ("arm64", 183)
        };
        let root = std::env::temp_dir().join(format!(
            "rdx-packaged-catalog-{}-{channel}-{component}-{}",
            std::process::id(),
            base_url.is_some()
        ));
        let executable = if component == "host" {
            "rdx-host"
        } else {
            "rdx-app-linux"
        };
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir(&root).unwrap();
        let mut program = vec![0u8; 64];
        program[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        program[16..18].copy_from_slice(&3u16.to_le_bytes());
        program[18..20].copy_from_slice(&machine.to_le_bytes());
        program[20..24].copy_from_slice(&1u32.to_le_bytes());
        program[52..54].copy_from_slice(&64u16.to_le_bytes());
        let app = root.join(executable);
        std::fs::write(&app, &program).unwrap();
        std::fs::set_permissions(&app, std::fs::Permissions::from_mode(0o755)).unwrap();
        let interface = root.join("rdx-interface");
        if component != "host" {
            std::fs::write(&interface, &program).unwrap();
            std::fs::set_permissions(&interface, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let script = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../scripts/package_linux_app.py"
        );
        let mut command = std::process::Command::new("python3");
        command.args([script, "--component", component]);
        command.args(["--channel", channel, "--arch", arch, "--app"]);
        command.arg(&app).arg("--out").arg(root.join("out"));
        if component != "host" {
            command.arg("--interface").arg(&interface);
        }
        if let Some(base_url) = base_url {
            command.args(["--base-url", base_url]);
        }
        let output = command.output().unwrap();
        let catalog = std::fs::read(root.join(format!("out/{component}-catalog.json")));
        std::fs::remove_dir_all(&root).unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        catalog.unwrap()
    }

    /// A release CLI offers the RDX app exactly when the release pins compiled into it name
    /// one, as on macOS: `rdx doctor`, `rdx join` and the release packager all read `has_app`.
    #[test]
    fn a_release_cli_offers_the_app_exactly_when_its_compiled_pins_name_it() -> io::Result<()> {
        if rdx_control::CHANNEL != "release" {
            return Ok(());
        }
        let pins_app = production()?
            .artifacts
            .iter()
            .any(|pin| pin.component == Component::App);
        assert_eq!(crate::component::has_app(), pins_app);
        Ok(())
    }

    /// What scripts/package_linux_app.py writes is what the CLI reads and accepts, with no
    /// source or an HTTPS one, and nothing else of the app is: a change to the packager's form
    /// or to what the CLI requires of an app pin fails here.
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    #[test]
    fn the_app_catalog_package_linux_app_writes_is_read_and_verified() {
        if rdx_control::CHANNEL != "development" {
            return;
        }
        let other_triple = if cfg!(target_arch = "x86_64") {
            "aarch64-unknown-linux-gnu"
        } else {
            "x86_64-unknown-linux-gnu"
        };
        let accepts = |catalog: &[u8]| {
            let mut loaded = linux_catalog(false);
            load_development_app_pins(&mut loaded, Some(catalog), "development");
            loaded.app_pin_error.is_none() && loaded.artifacts.len() == 1
        };
        let written = packaged_catalog(None);
        assert!(accepts(&written), "{}", String::from_utf8_lossy(&written));
        let published = packaged_catalog(Some("https://dl.example/dev"));
        assert!(
            accepts(&published),
            "{}",
            String::from_utf8_lossy(&published)
        );
        let document: serde_json::Value = serde_json::from_slice(&written).unwrap();
        for (field, value) in [
            ("rust_target", serde_json::json!(other_triple)),
            ("component_architecture", serde_json::json!("riscv64")),
            (
                "app_name",
                serde_json::json!("rdx-viewer-development-linux-x64"),
            ),
            ("media_abi", serde_json::json!(rdx_control::MEDIA_ABI)),
            ("direct_version", serde_json::json!(1)),
            ("version", serde_json::json!("0.0.1")),
            (
                "url",
                serde_json::json!("http://dl.example/components/archive-1.tar.gz"),
            ),
            (
                "url",
                serde_json::json!("http://127.0.0.1:9/app.app.tar.gz"),
            ),
        ] {
            let mut changed = document.clone();
            changed["artifacts"][0][field] = value;
            let changed = changed.to_string();
            assert!(!accepts(changed.as_bytes()), "{field}: {changed}");
        }
        // Beside the host's loopback development catalog too, the app names no loopback source.
        let mut loopback = linux_catalog(true);
        load_development_app_pins(&mut loopback, Some(&written), "development");
        assert!(loopback.app_pin_error.is_none());
    }

    /// What scripts/package_linux_app.py writes for the host is what the CLI compiles in with
    /// `linux-host-catalog` and accepts, for this computer's architecture, and a pin for another
    /// architecture or without a source is refused.
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    #[test]
    fn the_host_catalog_package_linux_app_writes_is_read_and_verified() {
        if rdx_control::CHANNEL != "development" {
            return;
        }
        let accepts = |catalog: &[u8]| {
            development_component_pins(catalog, "development").and_then(|pins| {
                for pin in &pins {
                    crate::component_install::verify_pin(pin, &linux_catalog(false))?;
                }
                Ok(pins)
            })
        };
        let published = packaged("host", Some("https://dl.example/dev"));
        let pins = accepts(&published)
            .unwrap_or_else(|error| panic!("{error}: {}", String::from_utf8_lossy(&published)));
        assert_eq!(pins.len(), 1);
        assert_eq!(pins[0].component, Component::Host);
        assert_eq!(pins[0].app_name, Component::Host.app_name().unwrap());
        let other_triple = if cfg!(target_arch = "x86_64") {
            "aarch64-unknown-linux-gnu"
        } else {
            "x86_64-unknown-linux-gnu"
        };
        let document: serde_json::Value = serde_json::from_slice(&published).unwrap();
        for (field, value) in [
            ("rust_target", serde_json::json!(other_triple)),
            ("app_name", serde_json::json!("rdx-host-linux-x64")),
            ("media_abi", serde_json::json!(rdx_control::MEDIA_ABI + 1)),
            ("url", serde_json::json!("")),
        ] {
            let mut changed = document.clone();
            changed["artifacts"][0][field] = value;
            let changed = changed.to_string();
            assert!(accepts(changed.as_bytes()).is_err(), "{field}: {changed}");
        }
    }

    /// An app pin this CLI cannot use costs the app alone: the host the catalog pins stays
    /// pinned, and the app's lookup says why it has none.
    #[test]
    fn an_unusable_app_pin_leaves_the_host_pinned() {
        let host: ArtifactPin = serde_json::from_value(serde_json::json!({
            "component":"host", "version":env!("CARGO_PKG_VERSION"),
            "rust_target":"x86_64-unknown-linux-gnu", "component_architecture":"x86_64",
            "control_protocol":rdx_control::CONTROL_PROTOCOL, "session_protocol":4,
            "media_abi":rdx_control::MEDIA_ABI, "app_name":"rdx-host-development-linux-x64",
            "url":"http://127.0.0.1:19001/host.app.tar.gz",
            "compressed_bytes":1, "archive_sha256":"0".repeat(64), "tree_sha256":"0".repeat(64),
            "max_expanded_bytes":1, "max_entries":1, "max_file_bytes":1, "max_path_bytes":128,
            "max_depth":8
        }))
        .unwrap();
        for (bytes, channel) in [
            ("{}", "development"),
            (
                r#"{"schema_version":1,"channel":"release","artifacts":[]}"#,
                "development",
            ),
        ] {
            let mut catalog = linux_catalog(true);
            catalog.artifacts.push(host.clone());
            load_development_app_pins(&mut catalog, Some(bytes.as_bytes()), channel);
            assert_eq!(catalog.artifacts.len(), 1);
            assert_eq!(catalog.artifacts[0].component, Component::Host);
            assert!(catalog
                .app_pin_error
                .as_deref()
                .is_some_and(|error| error.starts_with("integrity: invalid compiled app pin")));
        }
    }

    /// A Linux release CLI takes exactly one release pin of each component, with a source,
    /// and nothing of the development channel's, of another component or without a source.
    #[test]
    fn a_linux_release_pin_names_one_release_component_and_its_source() {
        let pin = |component: &str| {
            serde_json::json!({
                "component":component, "version":env!("CARGO_PKG_VERSION"),
                "rust_target":"x86_64-unknown-linux-gnu", "component_architecture":"x86_64",
                "control_protocol":rdx_control::CONTROL_PROTOCOL, "session_protocol":4,
                "app_name":format!("rdx-{component}-linux-x64"),
                "url":"https://dl.example/components/archive-0.tar.gz",
                "compressed_bytes":1, "archive_sha256":"0".repeat(64), "tree_sha256":"0".repeat(64),
                "max_expanded_bytes":1, "max_entries":1, "max_file_bytes":1, "max_path_bytes":128,
                "max_depth":8
            })
        };
        // What scripts/package_linux_app.py writes for a release is what a release CLI takes.
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        for (component, name) in [(Component::Host, "host"), (Component::App, "app")] {
            let written = packaged_for("release", name, Some("https://dl.example"));
            let pins = linux_release_pins(&written, "release", component)
                .unwrap_or_else(|error| panic!("{error}: {}", String::from_utf8_lossy(&written)));
            assert!(pins[0].app_name.ends_with(if cfg!(target_arch = "x86_64") {
                "-linux-x64"
            } else {
                "-linux-arm64"
            }));
            assert!(!pins[0].app_name.contains("development"));
        }
        let file = |channel: &str, artifacts: Vec<serde_json::Value>| {
            serde_json::json!({"schema_version":1, "channel":channel, "artifacts":artifacts})
                .to_string()
        };
        for (component, name) in [(Component::Host, "host"), (Component::App, "app")] {
            let good = file("release", vec![pin(name)]);
            let pins = linux_release_pins(good.as_bytes(), "release", component)
                .unwrap_or_else(|error| panic!("{name}: {error}"));
            assert_eq!(pins.len(), 1);
            assert_eq!(pins[0].component, component);
            // A development build never takes release pins this way, nor these pins.
            assert!(linux_release_pins(good.as_bytes(), "development", component).is_err());
            let other = if name == "host" { "app" } else { "host" };
            let mut sourceless = pin(name);
            sourceless["url"] = "".into();
            for refused in [
                file("development", vec![pin(name)]),
                file("release", vec![pin(other)]),
                file("release", vec![pin(name), pin(name)]),
                file("release", vec![]),
                file("release", vec![sourceless]),
                serde_json::json!({"schema_version":2, "channel":"release", "artifacts":[pin(name)]})
                    .to_string(),
            ] {
                assert!(
                    linux_release_pins(refused.as_bytes(), "release", component).is_err(),
                    "{name}: {refused}"
                );
            }
        }
    }

    fn linux_catalog(loopback_source: bool) -> Catalog {
        Catalog {
            isolated_root: Some(PathBuf::from("/synthetic/.local/share/rdx/development")),
            private_root: PathBuf::from("/synthetic/.local/share/rdx/development"),
            cache_root: PathBuf::from("/synthetic/cache"),
            attempt_root: PathBuf::from("/synthetic/attempts"),
            artifacts: Vec::new(),
            app_pin_error: None,
            existing_trust: ExistingTrust::ExactPin,
            fixture: false,
            loopback_source,
        }
    }
}

#[cfg(all(test, target_os = "macos"))]
mod macos_tests {
    use super::*;

    #[test]
    fn production_layout_uses_account_home_and_separate_private_root() -> io::Result<()> {
        let home = rdx_control::account_home()?;
        let catalog = production()?;
        let root = home.join("Library/Caches/RDX").join(rdx_control::CHANNEL);
        assert!(catalog.isolated_root.is_none());
        assert_eq!(catalog.private_root, root);
        assert_eq!(catalog.cache_root, root.join("components"));
        assert_eq!(catalog.attempt_root, root.join("attempts"));
        // A release CLI built with its catalog pins the host, and maybe the app.
        let release_pins = if cfg!(feature = "macos-release-catalog") {
            1 + usize::from(RELEASE_PINS_APP)
        } else {
            0
        };
        assert_eq!(
            catalog.artifacts.len(),
            usize::from(option_env!("RDX_DEVELOPMENT_APP_PINS").is_some())
                + usize::from(option_env!("RDX_DEVELOPMENT_COMPONENT_PINS").is_some())
                + release_pins
        );
        assert_eq!(
            catalog.existing_trust,
            if rdx_control::CHANNEL == "development" {
                ExistingTrust::CompatibleDevelopment
            } else {
                ExistingTrust::ExactPin
            }
        );
        Ok(())
    }

    #[test]
    fn empty_release_catalog_rejects_an_ordinary_installed_lookup() {
        if rdx_control::CHANNEL != "release" || cfg!(feature = "macos-release-catalog") {
            return;
        }
        let error = crate::installed::bundle_component(Component::Host)
            .err()
            .unwrap();
        assert!(error.to_string().starts_with("unavailable:"));
    }

    /// A release CLI offers the RDX app exactly when the release pins compiled into it name one:
    /// what `build.rs` told the CLI agrees with the catalog it embedded. An `in-app` build always
    /// offers the app it ships inside (unified in workspace builds via `rdx-app`).
    #[test]
    fn a_release_cli_offers_the_app_exactly_when_its_compiled_pins_name_it() -> io::Result<()> {
        if rdx_control::CHANNEL != "release" {
            return Ok(());
        }
        let pins_app = production()?
            .artifacts
            .iter()
            .any(|pin| pin.component == Component::App);
        assert_eq!(RELEASE_PINS_APP, pins_app);
        if crate::app_tree::BUNDLED {
            assert!(crate::component::has_app());
        } else {
            assert_eq!(crate::component::has_app(), pins_app);
        }
        Ok(())
    }
}

#[cfg(all(target_os = "linux", any(feature = "development-catalog", test)))]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DevelopmentCatalog {
    schema_version: u8,
    channel: String,
    artifacts: Vec<ArtifactPin>,
}

#[cfg(all(target_os = "linux", any(feature = "development-catalog", test)))]
fn development(mut catalog: Catalog, value: &str) -> io::Result<Catalog> {
    let parsed: DevelopmentCatalog = serde_json::from_str(value)
        .map_err(|_| rdx_control::invalid("invalid compiled development catalog"))?;
    // Schema 3 holds the host alone; 1 and 2 also held the Electron viewer, which is gone.
    let valid_shape = parsed.schema_version == 3
        && parsed.artifacts.len() == 1
        && parsed.artifacts[0].component == Component::Host;
    if parsed.channel != "development" || rdx_control::CHANNEL != "development" || !valid_shape {
        return Err(rdx_control::invalid("invalid compiled development catalog"));
    }
    catalog.artifacts = parsed.artifacts;
    catalog.loopback_source = true;
    for pin in &catalog.artifacts {
        crate::component_install::verify_pin(pin, &catalog)?;
    }
    Ok(catalog)
}

#[cfg(all(test, target_os = "macos"))]
mod release_pin_tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt, path::Path};

    /// Tree hash of `fixture_bundle`, computed independently by scripts/stage_component_fixture.py
    /// (the tool that produces release pins), so a pin built there matches what this CLI checks.
    const PYTHON_TREE_HASH: &str =
        "8a8c2aedba26816cd5ce91f606cb856dbbd88ebb1ac9697af2196473157622e4";

    /// A host pin with the tree hash `tree`.
    fn host_pin_json(tree: &str) -> serde_json::Value {
        let architecture = std::env::consts::ARCH;
        serde_json::json!({
            "component": "host", "version": env!("CARGO_PKG_VERSION"),
            "rust_target": format!("{architecture}-apple-darwin"),
            "component_architecture": architecture,
            "control_protocol": Component::Host.control_protocol(),
            "session_protocol": rdx_control::SESSION_PROTOCOL, "media_abi": rdx_control::MEDIA_ABI,
            "app_name": Component::Host.app_name().unwrap(), "url": "",
            "compressed_bytes": 1, "archive_sha256": "1".repeat(64), "tree_sha256": tree,
            "max_expanded_bytes": 1, "max_entries": 1, "max_file_bytes": 1,
            "max_path_bytes": 128, "max_depth": 8,
            "codesign_requirement": "=identifier \"synthetic\" and anchor apple generic",
            "team_identifier": "ABCDE12345",
        })
    }

    fn pin_file(artifacts: Vec<serde_json::Value>) -> Vec<u8> {
        serde_json::json!({"schema_version": 1, "channel": "release", "artifacts": artifacts})
            .to_string()
            .into_bytes()
    }

    fn catalog() -> Catalog {
        Catalog {
            isolated_root: None,
            private_root: PathBuf::from("/synthetic/private"),
            cache_root: PathBuf::from("/synthetic/cache"),
            attempt_root: PathBuf::from("/synthetic/attempts"),
            artifacts: Vec::new(),
            app_pin_error: None,
            existing_trust: ExistingTrust::ExactPin,
            fixture: false,
            loopback_source: false,
        }
    }

    fn fixture_bundle(parent: &Path) -> PathBuf {
        let app = parent.join("RDX Host.app");
        for (path, mode, contents) in [
            ("", 0o755, None),
            ("Contents", 0o755, None),
            ("Contents/MacOS", 0o755, None),
            ("Contents/Info.plist", 0o644, Some("synthetic plist")),
            ("Contents/MacOS/rdx-host", 0o755, Some("synthetic binary")),
            (
                "Contents/CodeResources",
                0o644,
                Some("synthetic stapled ticket"),
            ),
        ] {
            let target = app.join(path);
            match contents {
                Some(contents) => fs::write(&target, contents).unwrap(),
                None => fs::create_dir_all(&target).unwrap(),
            }
            fs::set_permissions(&target, fs::Permissions::from_mode(mode)).unwrap();
        }
        // A symlink's own mode is hashed, so it is set explicitly rather than left to the
        // umask.
        let link = app.join("Contents/Current");
        std::os::unix::fs::symlink("MacOS", &link).unwrap();
        let path = std::ffi::CString::new(link.to_str().unwrap()).unwrap();
        let status = unsafe {
            libc::fchmodat(
                libc::AT_FDCWD,
                path.as_ptr(),
                0o755,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        assert_eq!(status, 0);
        app
    }

    #[test]
    fn release_pins_require_exactly_one_host_on_the_release_channel() {
        let tree = "2".repeat(64);
        let host = || vec![host_pin_json(&tree)];
        let pins = release_pins(&pin_file(host()), "release").unwrap();
        assert_eq!(pins.len(), 1);
        assert!(release_pins(&pin_file(host()), "development").is_err());
        assert!(release_pins(
            &pin_file(vec![host_pin_json(&tree), host_pin_json(&tree)]),
            "release"
        )
        .is_err());
        let mut unknown = host();
        unknown[0]["unexpected"] = true.into();
        assert!(release_pins(&pin_file(unknown), "release").is_err());
        assert!(release_pins(b"{}", "release").is_err());
        let mut app = app_pin_json();
        app["app_name"] = "RDX.app".into();
        app["url"] = "https://dl.example.com/components/archive-app.tar.gz".into();
        assert_eq!(
            release_pins(&pin_file(vec![app]), "release")
                .err()
                .unwrap()
                .to_string(),
            "integrity: compiled release pins do not describe the release host"
        );
        let mut wrong_channel: serde_json::Value =
            serde_json::from_slice(&pin_file(host())).unwrap();
        wrong_channel["channel"] = "development".into();
        assert!(release_pins(wrong_channel.to_string().as_bytes(), "release").is_err());
    }

    /// A release CLI may pin the RDX app beside its host, as `scripts/release/rc_pins.py` writes
    /// it with a component base, and never an app that would have to be copied into place.
    #[test]
    fn release_pins_may_add_one_app_that_names_its_source() {
        let tree = "2".repeat(64);
        let mut app = app_pin_json();
        app["app_name"] = "RDX.app".into();
        app["url"] = "https://dl.example.com/components/archive-app.tar.gz".into();
        let both = |app: &serde_json::Value| pin_file(vec![host_pin_json(&tree), app.clone()]);
        let pins = release_pins(&both(&app), "release").unwrap();
        assert_eq!(
            pins.iter().map(|pin| pin.component).collect::<Vec<_>>(),
            [Component::Host, Component::App]
        );
        assert!(release_pins(&both(&app), "development").is_err());
        let mut copied = app.clone();
        copied["url"] = "".into();
        assert_eq!(
            release_pins(&both(&copied), "release")
                .unwrap_err()
                .to_string(),
            "integrity: a compiled release app pin must name its download source"
        );
        let two_apps = vec![host_pin_json(&tree), app.clone(), app];
        assert!(release_pins(&pin_file(two_apps), "release").is_err());
    }

    fn app_pin_json() -> serde_json::Value {
        let mut value = host_pin_json(&"2".repeat(64));
        value["component"] = "app".into();
        value["control_protocol"] = Component::App.control_protocol().into();
        value["app_name"] = "RDX Development.app".into();
        value.as_object_mut().unwrap().remove("media_abi");
        value["owner_wire"] = rdx_control::client_owner::wire::PROTOCOL.into();
        value["direct_version"] = 2.into();
        value
    }

    #[test]
    fn development_app_catalog_requires_exactly_one_app_and_development_channel() {
        let base = serde_json::json!({
            "schema_version": 1, "channel": "development", "artifacts": [app_pin_json()],
        });
        let pins = development_app_pins(base.to_string().as_bytes(), "development").unwrap();
        assert_eq!(pins.len(), 1);
        assert_eq!(pins[0].component, Component::App);
        for (field, replacement) in [
            ("schema_version", serde_json::json!(2)),
            ("channel", serde_json::json!("release")),
            ("artifacts", serde_json::json!([])),
            (
                "artifacts",
                serde_json::json!([app_pin_json(), app_pin_json()]),
            ),
            (
                "artifacts",
                serde_json::json!([host_pin_json(&"2".repeat(64))]),
            ),
            ("unexpected", serde_json::json!(true)),
        ] {
            let mut changed = base.clone();
            changed[field] = replacement;
            let error =
                development_app_pins(changed.to_string().as_bytes(), "development").unwrap_err();
            assert!(
                error.to_string().starts_with("integrity:"),
                "{field}: {error}"
            );
        }
        let error = development_app_pins(base.to_string().as_bytes(), "release").unwrap_err();
        assert_eq!(
            error.to_string(),
            "integrity: compiled app pins require the development channel and exactly one app"
        );
    }

    #[test]
    fn development_component_pins_name_one_host_to_download() {
        let source = || {
            let mut pin = host_pin_json(&"2".repeat(64));
            pin["url"] = "https://example.invalid/components/archive-host.tar.gz".into();
            pin
        };
        let base = serde_json::json!({
            "schema_version": 1, "channel": "development", "artifacts": [source()],
        });
        let pins = development_component_pins(base.to_string().as_bytes(), "development").unwrap();
        assert_eq!(
            pins.iter().map(|pin| pin.component).collect::<Vec<_>>(),
            [Component::Host]
        );
        crate::component_install::verify_pin(&pins[0], &catalog()).unwrap();
        let mut no_source = source();
        no_source["url"] = "".into();
        for (field, replacement) in [
            ("schema_version", serde_json::json!(2)),
            ("channel", serde_json::json!("release")),
            ("artifacts", serde_json::json!([])),
            ("artifacts", serde_json::json!([source(), source()])),
            ("artifacts", serde_json::json!([source(), app_pin_json()])),
            ("artifacts", serde_json::json!([no_source])),
            ("unexpected", serde_json::json!(true)),
        ] {
            let mut changed = base.clone();
            changed[field] = replacement;
            let error = development_component_pins(changed.to_string().as_bytes(), "development")
                .unwrap_err();
            assert_eq!(
                error.to_string(),
                "integrity: compiled development pins must name one host to download",
                "{field}"
            );
        }
        assert!(development_component_pins(base.to_string().as_bytes(), "release").is_err());
    }

    #[cfg(target_arch = "aarch64")]
    #[test]
    fn invalid_development_app_pin_does_not_disable_the_host() {
        if rdx_control::CHANNEL != "development" {
            return;
        }
        let base = serde_json::json!({
            "schema_version": 1, "channel": "development", "artifacts": [app_pin_json()],
        });
        let mut wrong_channel = base.clone();
        wrong_channel["channel"] = "release".into();
        let mut invalid_pin = base.clone();
        invalid_pin["artifacts"][0]["direct_version"] = 1.into();
        for (bytes, channel) in [
            ("{}".to_owned(), "development"),
            (wrong_channel.to_string(), "development"),
            (invalid_pin.to_string(), "development"),
            (base.to_string(), "release"),
        ] {
            let mut catalog = catalog();
            catalog.artifacts =
                release_pins(&pin_file(vec![host_pin_json(&"2".repeat(64))]), "release").unwrap();
            load_development_app_pins(&mut catalog, Some(bytes.as_bytes()), channel);
            assert_eq!(catalog.artifacts.len(), 1);
            crate::component_install::verify_pin(&catalog.artifacts[0], &catalog).unwrap();
            assert!(catalog
                .app_pin_error
                .as_deref()
                .unwrap()
                .starts_with("integrity: invalid compiled app pin"));
        }
        let mut absent = catalog();
        load_development_app_pins(&mut absent, None, "development");
        assert!(absent.app_pin_error.is_none());
        let mut valid = catalog();
        load_development_app_pins(&mut valid, Some(base.to_string().as_bytes()), "development");
        assert!(valid.app_pin_error.is_none());
        assert_eq!(valid.artifacts.len(), 1);
        assert_eq!(valid.artifacts[0].component, Component::App);
    }

    /// The catalog `scripts/beta/build.py` compiles in (`app_pin`, `pin_catalog`), with exactly its keys and
    /// the CLI's own protocol numbers: what the packager makes is what the CLI reads and accepts.
    #[cfg(target_arch = "aarch64")]
    #[test]
    fn the_catalog_build_py_makes_is_read_and_verified() {
        if rdx_control::CHANNEL != "development" {
            return;
        }
        let pin = serde_json::json!({
            "component": "app", "version": env!("CARGO_PKG_VERSION"),
            "rust_target": "aarch64-apple-darwin", "component_architecture": "aarch64",
            "control_protocol": Component::App.control_protocol(),
            "owner_wire": rdx_control::client_owner::wire::PROTOCOL,
            "session_protocol": rdx_control::SESSION_PROTOCOL,
            "direct_version": crate::component::APP_DIRECT_VERSION,
            "app_name": "RDX Development.app", "url": "", "compressed_bytes": 1,
            "archive_sha256": "1".repeat(64), "tree_sha256": "2".repeat(64),
            "max_expanded_bytes": 1, "max_entries": 1, "max_file_bytes": 1,
            "max_path_bytes": 512, "max_depth": 32,
            "codesign_requirement": "=identifier \"synthetic\" and anchor apple generic",
            "team_identifier": "ABCDE12345",
        });
        let catalog_json = serde_json::json!({
            "schema_version": 1, "channel": "development", "artifacts": [pin],
        });
        let pins =
            development_app_pins(catalog_json.to_string().as_bytes(), "development").unwrap();
        crate::component_install::verify_pin(&pins[0], &catalog()).unwrap();
    }

    #[cfg(target_arch = "aarch64")]
    #[test]
    fn app_pin_uses_direct_and_owner_wire_versions_and_rejects_mismatch() {
        if rdx_control::CHANNEL != "development" {
            return;
        }
        let value = app_pin_json();
        let parse = |value: &serde_json::Value| {
            serde_json::from_value::<ArtifactPin>(value.clone()).unwrap()
        };
        crate::component_install::verify_pin(&parse(&value), &catalog()).unwrap();
        for (field, replacement) in [
            ("control_protocol", serde_json::json!(4)),
            ("owner_wire", serde_json::json!(1)),
            (
                "session_protocol",
                serde_json::json!(rdx_control::SESSION_PROTOCOL - 1),
            ),
            ("direct_version", serde_json::json!(1)),
            ("media_abi", serde_json::json!(rdx_control::MEDIA_ABI)),
            ("app_name", serde_json::json!("RDX Host Development.app")),
        ] {
            let mut changed = value.clone();
            changed[field] = replacement;
            assert_eq!(
                crate::component_install::verify_pin(&parse(&changed), &catalog())
                    .unwrap_err()
                    .to_string(),
                "integrity: invalid compiled component pin",
                "{field}"
            );
        }
        for field in ["owner_wire", "direct_version"] {
            let mut changed = value.clone();
            changed.as_object_mut().unwrap().remove(field);
            assert_eq!(
                crate::component_install::verify_pin(&parse(&changed), &catalog())
                    .unwrap_err()
                    .to_string(),
                "integrity: invalid compiled component pin",
                "{field}"
            );
        }
        // A development build downloads its app as it downloads the host.
        let mut downloaded = value.clone();
        downloaded["url"] = "https://192.0.2.1/components/archive.tar.gz".into();
        crate::component_install::verify_pin(&parse(&downloaded), &catalog()).unwrap();
        downloaded["url"] = "http://192.0.2.1/components/archive.tar.gz".into();
        assert_eq!(
            crate::component_install::verify_pin(&parse(&downloaded), &catalog())
                .unwrap_err()
                .to_string(),
            "integrity: invalid compiled component source"
        );
    }

    #[test]
    fn a_local_copy_pin_needs_no_url_but_a_plain_http_source_is_refused() {
        let tree = "2".repeat(64);
        let pins = release_pins(&pin_file(vec![host_pin_json(&tree)]), "release").unwrap();
        crate::component_install::verify_pin(&pins[0], &catalog()).unwrap();
        let mut insecure = pins[0].clone();
        insecure.url = "http://example.invalid/host.app.tar.gz".into();
        assert!(crate::component_install::verify_pin(&insecure, &catalog()).is_err());
        insecure.url = "https://example.invalid/host.app.tar.gz".into();
        crate::component_install::verify_pin(&insecure, &catalog()).unwrap();
    }

    #[test]
    fn the_pinned_tree_hash_accepts_the_exact_bundle_and_rejects_any_change() {
        let scratch = std::env::temp_dir().join(format!("rdx-pin-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&scratch);
        fs::create_dir(&scratch).unwrap();
        let app = fixture_bundle(&scratch);
        let pins =
            release_pins(&pin_file(vec![host_pin_json(PYTHON_TREE_HASH)]), "release").unwrap();
        let host = pins
            .iter()
            .find(|pin| pin.component == Component::Host)
            .unwrap();
        let hash = |path: &Path| crate::component_install::tree_sha256(path).unwrap();
        assert_eq!(hash(&app), host.tree_sha256);

        fs::write(app.join("Contents/MacOS/rdx-host"), "tampered binary").unwrap();
        assert_ne!(hash(&app), host.tree_sha256);
        fs::write(app.join("Contents/MacOS/rdx-host"), "synthetic binary").unwrap();
        assert_eq!(hash(&app), host.tree_sha256);
        fs::write(app.join("Contents/extra"), "added").unwrap();
        assert_ne!(hash(&app), host.tree_sha256);
        fs::remove_file(app.join("Contents/extra")).unwrap();
        fs::remove_file(app.join("Contents/CodeResources")).unwrap();
        assert_ne!(
            hash(&app),
            host.tree_sha256,
            "an unstapled copy must not match"
        );
        fs::remove_dir_all(&scratch).unwrap();
    }
}
