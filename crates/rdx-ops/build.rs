use sha2::{Digest, Sha256};
use std::{env, fs, path::Path};

/// Apple Team IDs are ten uppercase letters or digits.
fn is_team_identifier(value: &str) -> bool {
    value.len() == 10
        && value
            .bytes()
            .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit())
}

include!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../build/source_revision.rs"
));

fn main() {
    println!("cargo:rerun-if-env-changed=RDX_BUILD_CHANNEL");
    println!("cargo:rerun-if-env-changed=RDX_RELEASE_TEAM_ID");
    let team = env::var("RDX_RELEASE_TEAM_ID").ok();
    if let Some(team) = &team {
        assert!(
            is_team_identifier(team),
            "RDX_RELEASE_TEAM_ID must be a ten-character Apple Team ID"
        );
    }
    // An unset channel defaults to release at runtime and fails closed there; only an
    // explicit release build must prove which publisher it trusts.
    assert!(
        env::var("RDX_BUILD_CHANNEL").as_deref() != Ok("release") || team.is_some(),
        "a release build requires RDX_RELEASE_TEAM_ID, the publisher's Apple Team ID"
    );
    emit_source_revision();
    emit_update_keys();
    emit_update_test_feed();
    println!("cargo:rerun-if-env-changed=RDX_RELEASE_PINS");
    println!("cargo:rerun-if-env-changed=RDX_RELEASE_PINS_SHA256");
    if env::var_os("CARGO_FEATURE_MACOS_RELEASE_CATALOG").is_some() {
        embed_release_pins(team.as_deref());
    } else {
        assert!(
            env::var_os("RDX_RELEASE_PINS").is_none(),
            "RDX_RELEASE_PINS requires --features macos-release-catalog"
        );
    }
}

/// Compiles in the public key each channel's update manifests must be signed with
/// (`src/update/publisher.rs`): `update-keys/<channel>.pub`, 64 lowercase hexadecimal digits and
/// a newline. A build without them, or with a malformed one, does not build, and nothing else
/// can name a key, so every published build trusts exactly the committed keys. The one
/// exception is a test build of the development channel (`emit_update_test_feed`), which is
/// never published: it cannot be built with `RDX_UPDATE_BASE_URL`, which every published
/// development build names, and `scripts/publish_dev_build.sh` refuses an archive whose `rdx`
/// holds the string only a test build holds (`TEST_BUILD_MARKER`, `src/update/fetch.rs`).
fn emit_update_keys() {
    // Read by `option_env!` in `src/update.rs`.
    println!("cargo:rerun-if-env-changed=RDX_UPDATE_BASE_URL");
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("update-keys");
    for (channel, name) in [("development", "DEVELOPMENT"), ("release", "RELEASE")] {
        let path = directory.join(format!("{channel}.pub"));
        println!("cargo:rerun-if-changed={}", path.display());
        let text = fs::read_to_string(&path).unwrap_or_else(|error| {
            panic!(
                "the {channel} channel's update key {} cannot be read ({error}); rdx-ops builds only with each channel's committed key",
                path.display()
            )
        });
        let key = public_key(&text).unwrap_or_else(|| {
            panic!(
                "{} must hold 64 lowercase hexadecimal digits and a newline",
                path.display()
            )
        });
        println!("cargo:rustc-env=RDX_UPDATE_KEY_{name}={key}");
    }
}

/// A test build's update feed (`RDX_UPDATE_TEST_FEED`, the absolute path of a folder) and the
/// throwaway key it trusts for the development channel in place of the committed one
/// (`RDX_UPDATE_TEST_KEY`, 64 lowercase hexadecimal digits): `rdx update` then reads the feed's
/// files from that folder instead of over https, and its whole-app update takes a fault
/// (`RDX_UPDATE_TEST_FAULT`), so a machine can be taken through an app update that fails
/// (`cfg(rdx_update_test_feed)`). Signatures, manifests and digests are checked as ever. Both or
/// neither, and only in a development build: a release build, or one whose channel is unset,
/// cannot be made with them. Nor can one that names `RDX_UPDATE_BASE_URL`, which every
/// published development build is compiled with (`scripts/beta/build.py --component-base-url`,
/// `scripts/windows/build_dev.ps1 -ComponentBaseUrl`, `scripts/release/linux_ci_build.sh`).
fn emit_update_test_feed() {
    println!("cargo:rustc-check-cfg=cfg(rdx_update_test_feed)");
    println!("cargo:rerun-if-env-changed=RDX_UPDATE_TEST_FEED");
    println!("cargo:rerun-if-env-changed=RDX_UPDATE_TEST_KEY");
    let (feed, key) = match (given("RDX_UPDATE_TEST_FEED"), given("RDX_UPDATE_TEST_KEY")) {
        (None, None) => return,
        (Some(feed), Some(key)) => (feed, key),
        _ => {
            panic!("RDX_UPDATE_TEST_FEED and RDX_UPDATE_TEST_KEY are given together or not at all")
        }
    };
    assert_eq!(
        env::var("RDX_BUILD_CHANNEL").as_deref(),
        Ok("development"),
        "RDX_UPDATE_TEST_FEED and RDX_UPDATE_TEST_KEY require RDX_BUILD_CHANNEL=development"
    );
    assert!(
        env::var_os("RDX_UPDATE_BASE_URL").is_none(),
        "RDX_UPDATE_TEST_FEED and RDX_UPDATE_TEST_KEY refuse RDX_UPDATE_BASE_URL, which every published development build sets: unset it to make a test build"
    );
    assert!(
        Path::new(&feed).is_absolute(),
        "RDX_UPDATE_TEST_FEED must be the absolute path of a folder"
    );
    assert!(
        key.len() == 64 && public_key(&key).is_some(),
        "RDX_UPDATE_TEST_KEY must be 64 lowercase hexadecimal digits"
    );
    println!("cargo:rustc-cfg=rdx_update_test_feed");
    println!("cargo:rustc-env=RDX_UPDATE_TEST_FEED={feed}");
    println!("cargo:rustc-env=RDX_UPDATE_TEST_KEY={key}");
}

/// The value of the variable `name`, None where it is unset; one that is not Unicode does not
/// build.
fn given(name: &str) -> Option<String> {
    match env::var(name) {
        Ok(value) => Some(value),
        Err(env::VarError::NotPresent) => None,
        Err(env::VarError::NotUnicode(_)) => panic!("{name} must be Unicode"),
    }
}

/// The 64 lowercase hexadecimal digits of a public key, followed by at most one newline.
fn public_key(text: &str) -> Option<&str> {
    let digits = text
        .strip_suffix("\r\n")
        .or_else(|| text.strip_suffix('\n'))
        .unwrap_or(text);
    let is_key = digits.len() == 64
        && digits
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    is_key.then_some(digits)
}

fn is_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

/// Compiles the release host pin, and the RDX app's where there is one, into `rdx-ops`.
/// The pins come from the reviewed output of the release pipeline and are checked here against
/// the digest the reviewer saw, the publisher's Team ID, and this build's version, so a swapped
/// or stale file cannot build. `RDX_RELEASE_PINS_APP` tells `rdx-ops` whether it pins the app.
fn embed_release_pins(team: Option<&str>) {
    assert_eq!(
        env::var("CARGO_CFG_TARGET_OS").as_deref(),
        Ok("macos"),
        "release pins require macOS"
    );
    assert_eq!(
        env::var("RDX_BUILD_CHANNEL").as_deref(),
        Ok("release"),
        "release pins require an explicit release channel"
    );
    let team = team.expect("release pins require RDX_RELEASE_TEAM_ID");
    let source = env::var("RDX_RELEASE_PINS").expect("RDX_RELEASE_PINS is required");
    let reviewed =
        env::var("RDX_RELEASE_PINS_SHA256").expect("RDX_RELEASE_PINS_SHA256 is required");
    assert!(is_digest(&reviewed), "invalid reviewed pins digest");
    let path = Path::new(&source);
    assert!(
        path.is_absolute()
            && fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_file()),
        "RDX_RELEASE_PINS must be an absolute regular file"
    );
    println!("cargo:rerun-if-changed={}", path.display());
    let bytes = fs::read(path).expect("release pins are unreadable");
    assert!(bytes.len() <= 64 * 1024, "release pins are too large");
    assert_eq!(
        format!("{:x}", Sha256::digest(&bytes)),
        reviewed,
        "release pins do not match the reviewed digest"
    );
    let document: serde_json::Value =
        serde_json::from_slice(&bytes).expect("release pins are malformed");
    assert_eq!(
        document["schema_version"], 1,
        "unsupported release pins schema"
    );
    assert_eq!(
        document["channel"], "release",
        "release pins must be for the release channel"
    );
    let pins = document["artifacts"]
        .as_array()
        .expect("release pins need artifacts");
    let mut components: Vec<_> = pins.iter().map(|pin| pin["component"].as_str()).collect();
    components.sort_unstable();
    let has_app = components == [Some("app"), Some("host")];
    assert!(
        has_app || components == [Some("host")],
        "release pins must hold exactly one host, and at most one app"
    );
    let version = env::var("CARGO_PKG_VERSION").unwrap();
    for pin in pins {
        assert_eq!(
            pin["team_identifier"], team,
            "a pin was signed by a different team"
        );
        assert_eq!(
            pin["version"],
            version.as_str(),
            "a pin is for a different version"
        );
        let requirement = pin["codesign_requirement"].as_str().unwrap_or_default();
        assert!(
            requirement.starts_with("=identifier \"dev.panicisreal.rdx.")
                && requirement.contains("anchor apple generic")
                && requirement.contains(team),
            "a pin has no Developer ID requirement for this team"
        );
        assert!(
            is_digest(pin["tree_sha256"].as_str().unwrap_or_default()),
            "invalid tree hash"
        );
        if pin["component"] == "app" {
            // The app speaks the owner wire and Direct, not the media ABI, and is only ever
            // downloaded from its source, never copied into place.
            assert!(
                pin["owner_wire"].is_u64()
                    && pin["direct_version"].is_u64()
                    && pin.get("media_abi").is_none(),
                "the app pin must name its owner wire and Direct version and no media ABI"
            );
            assert!(
                pin["url"]
                    .as_str()
                    .is_some_and(|url| url.starts_with("https://")),
                "the app pin must name its https download source"
            );
        }
    }
    let snapshot = Path::new(&env::var("OUT_DIR").unwrap()).join("release-pins.json");
    fs::write(&snapshot, &bytes).expect("release pins snapshot could not be written");
    println!(
        "cargo:rustc-env=RDX_COMPILED_RELEASE_PINS={}",
        snapshot.display()
    );
    println!("cargo:rustc-env=RDX_RELEASE_PINS_APP={}", u8::from(has_app));
}
