//! The signer as the publish scripts run it: the key it makes, the signature it writes and what
//! its own check accepts.
#![cfg(unix)]

use std::{
    fs,
    os::unix::fs::{symlink, PermissionsExt},
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::atomic::{AtomicU32, Ordering},
};

/// A folder of the test's own, removed when it ends.
struct Folder(PathBuf);

impl Folder {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!(
            "rdx-update-sign-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        fs::create_dir(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        Self(path)
    }

    fn join(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn signer(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_rdx-update-sign"))
        .args(args)
        .output()
        .unwrap()
}

fn text(path: &Path) -> &str {
    path.to_str().unwrap()
}

/// Makes a key at `path` and returns the public key it printed.
fn generate(path: &Path) -> String {
    let made = signer(&["generate", "--out", text(path)]);
    assert!(made.status.success(), "{made:?}");
    String::from_utf8(made.stdout)
        .unwrap()
        .trim_end()
        .to_owned()
}

fn is_hex(text: &str, digits: usize) -> bool {
    text.len() == digits
        && text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

const MANIFEST: &[u8] = br#"{"schema":1,"version":"0.2.0-rc.1","channel":"development","revision":"0123456789ab","committed":1760000000,"artifacts":{}}
"#;

/// A key is made private to its owner and its public half is all that is printed; what it signs
/// passes the check against that public key, and nothing else does: not one changed byte of the
/// manifest, and not the same manifest against another key.
#[test]
fn a_new_key_signs_a_manifest_that_only_its_own_public_key_accepts() {
    let folder = Folder::new();
    let key = folder.join("update.key");
    let public = generate(&key);
    assert!(is_hex(&public, 64), "printed {public:?}");
    let mode = fs::metadata(&key).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let shown = signer(&["public", "--key", text(&key)]);
    assert_eq!(String::from_utf8(shown.stdout).unwrap().trim_end(), public);

    let public_file = folder.join("update.pub");
    fs::write(&public_file, format!("{public}\n")).unwrap();
    let manifest = folder.join("manifest.json");
    fs::write(&manifest, MANIFEST).unwrap();
    let signature = folder.join("manifest.json.sig");
    let signed = signer(&[
        "sign",
        "--key",
        text(&key),
        text(&manifest),
        "--out",
        text(&signature),
    ]);
    assert!(signed.status.success(), "{signed:?}");
    let written = fs::read_to_string(&signature).unwrap();
    assert!(
        written.ends_with('\n') && is_hex(written.trim_end(), 128),
        "{written:?}"
    );
    let verify = |public: &Path, manifest: &Path| {
        signer(&[
            "verify",
            "--public",
            text(public),
            text(manifest),
            text(&signature),
        ])
    };
    assert!(verify(&public_file, &manifest).status.success());

    let changed = folder.join("changed.json");
    let mut bytes = MANIFEST.to_vec();
    bytes[40] ^= 1;
    fs::write(&changed, bytes).unwrap();
    assert_eq!(verify(&public_file, &changed).status.code(), Some(1));

    let other = folder.join("other.pub");
    fs::write(&other, format!("{}\n", generate(&folder.join("other.key")))).unwrap();
    assert_eq!(verify(&other, &manifest).status.code(), Some(1));

    // A public key file that is not one says so apart from a signature that does not verify, so
    // the publish scripts can tell a broken checkout from a wrong key.
    let malformed = folder.join("malformed.pub");
    fs::write(&malformed, format!("{}\n", public.to_uppercase())).unwrap();
    assert_eq!(verify(&malformed, &manifest).status.code(), Some(2));
}

/// A key is never written over a file that is there, so a second `generate` cannot lose the key
/// a channel's builds already trust.
#[test]
fn a_new_key_never_replaces_a_file() {
    let folder = Folder::new();
    let key = folder.join("update.key");
    fs::write(&key, b"kept").unwrap();
    let refused = signer(&["generate", "--out", text(&key)]);
    assert_eq!(refused.status.code(), Some(2));
    assert!(refused.stdout.is_empty());
    assert_eq!(fs::read(&key).unwrap(), b"kept");
}

/// The signing key is taken only from a regular file of the caller's that nobody else may read
/// or write: a key others could read or replace is not one to sign builds with.
#[test]
fn a_key_that_others_could_read_or_that_is_a_link_is_refused() {
    let folder = Folder::new();
    let key = folder.join("update.key");
    generate(&key);
    let manifest = folder.join("manifest.json");
    fs::write(&manifest, MANIFEST).unwrap();
    let sign = |key: &Path| signer(&["sign", "--key", text(key), text(&manifest)]);
    assert!(sign(&key).status.success());

    let link = folder.join("link.key");
    symlink(&key, &link).unwrap();
    let through_link = sign(&link);
    assert_eq!(through_link.status.code(), Some(2));
    assert!(through_link.stdout.is_empty());

    fs::set_permissions(&key, fs::Permissions::from_mode(0o640)).unwrap();
    let shared = sign(&key);
    assert_eq!(shared.status.code(), Some(2));
    assert!(shared.stdout.is_empty());
    let said = String::from_utf8(shared.stderr).unwrap();
    assert!(said.contains("others"), "{said}");
}
