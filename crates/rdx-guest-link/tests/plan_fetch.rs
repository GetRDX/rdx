//! `rdx-guest-plan fetch` as its owner runs it against an `issue-plan` on 127.0.0.1: the usage
//! key is made here and only its public half is sent, the access token comes from the
//! environment and never from the command line, and the bundle is a new file only its owner
//! may read.

mod fake_http;

use std::{
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::Arc,
    time::{Duration, SystemTime},
};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use ed25519_dalek::SigningKey;
use fake_http::{json, Answer, FakeHttp, Reply};
use rdx_guest_link::sign;
#[cfg(unix)]
use rdx_guest_link::{PlanFile, UsageKey};
use serde_json::{json as body, Value};

const TOKEN: &str = "a-user-access-token";
const WAIT: Duration = Duration::from_secs(5);

/// A folder of the test's own, removed when the test ends.
struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Self {
        let mut nonce = [0u8; 8];
        getrandom::getrandom(&mut nonce).expect("random source");
        let hex: String = nonce.iter().map(|byte| format!("{byte:02x}")).collect();
        let path = std::env::temp_dir().join(format!("rdx-guest-plan-{name}-{hex}"));
        std::fs::create_dir(&path).expect("a folder");
        Self(path)
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn plan() -> Vec<u8> {
    let key = SigningKey::from_bytes(&[0x11; 32]);
    sign(
        SystemTime::now() + Duration::from_secs(3600),
        &[7; 16],
        &key,
    )
    .expect("sign")
}

fn issuer(plan: Vec<u8>) -> FakeHttp {
    let answer: Answer = Arc::new(move |_: &Value| {
        let headers = vec![
            ("content-type".into(), "application/octet-stream".into()),
            ("x-rdx-plan-kind".into(), "pass".into()),
        ];
        Reply::Status(200, headers, plan.clone())
    });
    FakeHttp::start(answer)
}

fn fetch(issuer: &str, out: &Path, token: Option<&str>) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rdx-guest-plan"));
    command
        .args(["fetch", "--issuer", issuer, "--out"])
        .arg(out)
        .env_remove("RDX_GUEST_TOKEN");
    if let Some(token) = token {
        command.env("RDX_GUEST_TOKEN", token);
    }
    command.output().expect("the tool runs")
}

/// The bundle holds the plan the issuer signed and the private half of the key whose public
/// half was sent, with the token, as `usage_key` alone.
#[cfg(unix)]
#[test]
fn a_fetched_bundle_holds_the_plan_and_the_key_whose_public_half_was_sent() {
    let folder = Folder::new("fetch");
    let plan = plan();
    let issuer = issuer(plan.clone());
    let out = folder.0.join("plan.bundle");
    let ran = fetch(&issuer.url(), &out, Some(TOKEN));
    assert!(
        ran.status.success(),
        "{}",
        String::from_utf8_lossy(&ran.stderr)
    );
    let asked = issuer.next(WAIT).expect("the issuer was asked");
    assert_eq!(
        asked.authorization.as_deref(),
        Some(&*format!("Bearer {TOKEN}"))
    );
    let sent = asked.body.as_object().expect("an object");
    assert_eq!(sent.keys().collect::<Vec<_>>(), ["usage_key"]);
    let bytes = std::fs::read(&out).expect("the bundle");
    let mode = std::fs::metadata(&out)
        .expect("its mode")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
    let file = PlanFile::read(&bytes).expect("a bundle");
    assert_eq!(file.plan(), plan.as_slice());
    let usage = file.usage().expect("its usage key");
    assert_eq!(asked.body["usage_key"], usage.public_text());
    let printed = String::from_utf8_lossy(&ran.stdout) + String::from_utf8_lossy(&ran.stderr);
    assert!(!printed.contains(TOKEN));
}

/// Nothing is asked without a token, an existing file is never written over, an issuer's
/// refusal writes nothing, and a plain address that is not this computer's is refused.
#[test]
fn a_fetch_without_a_token_over_a_file_or_refused_writes_nothing() {
    let folder = Folder::new("refused");
    let issuer = issuer(plan());
    let out = folder.0.join("plan.bundle");
    assert!(!fetch(&issuer.url(), &out, None).status.success());
    assert!(!out.exists());
    std::fs::write(&out, b"kept").unwrap();
    assert!(!fetch(&issuer.url(), &out, Some(TOKEN)).status.success());
    assert_eq!(std::fs::read(&out).unwrap(), b"kept");
    assert!(issuer.next(Duration::from_millis(200)).is_none());

    let refusing = FakeHttp::start(Arc::new(|_: &Value| {
        json(403, body!({ "error": "unentitled" }))
    }));
    let other = folder.0.join("other.bundle");
    let ran = fetch(&refusing.url(), &other, Some(TOKEN));
    assert!(!ran.status.success());
    let err = String::from_utf8_lossy(&ran.stderr);
    assert!(
        err.contains(&rdx_words::guest::plan_tool_refused("unentitled")),
        "{err}"
    );
    assert!(!err.contains("unentitled"), "{err}");
    assert!(!other.exists());
    assert!(!fetch("http://192.0.2.1/fn", &other, Some(TOKEN))
        .status
        .success());
    assert!(!other.exists());
}

/// The token from `RDX_GUEST_TOKEN` is sent without the space or line end it was set with.
#[test]
fn a_token_from_the_environment_is_sent_trimmed() {
    let folder = Folder::new("trimmed");
    let issuer = issuer(plan());
    let out = folder.0.join("plan.bundle");
    let ran = fetch(&issuer.url(), &out, Some(&format!("  {TOKEN}\n")));
    assert!(
        ran.status.success(),
        "{}",
        String::from_utf8_lossy(&ran.stderr)
    );
    let asked = issuer.next(WAIT).expect("the issuer was asked");
    assert_eq!(
        asked.authorization.as_deref(),
        Some(&*format!("Bearer {TOKEN}"))
    );
}

/// What another program puts at the bundle's path while the issuer is asked is never removed
/// or written over, whether the issuer refuses or issues, and the tool leaves no file of its
/// own behind.
#[test]
fn a_file_put_at_the_path_while_the_issuer_is_asked_is_kept() {
    for status in [403, 200] {
        let folder = Folder::new("theirs");
        let out = folder.0.join("plan.bundle");
        let theirs = out.clone();
        let plan = plan();
        let answer: Answer = Arc::new(move |_: &Value| {
            std::fs::write(&theirs, b"theirs").expect("their file");
            if status == 200 {
                let kind = ("x-rdx-plan-kind".into(), "pass".into());
                Reply::Status(200, vec![kind], plan.clone())
            } else {
                json(status, body!({ "error": "unentitled" }))
            }
        });
        let issuer = FakeHttp::start(answer);
        let ran = fetch(&issuer.url(), &out, Some(TOKEN));
        assert!(!ran.status.success(), "{status}");
        assert_eq!(std::fs::read(&out).unwrap(), b"theirs", "{status}");
        let left: Vec<_> = std::fs::read_dir(&folder.0)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(left, ["plan.bundle"], "{status}");
    }
}

/// Signed locally with `--bundle`, a plan comes with a fresh usage key, in a new private file.
#[cfg(unix)]
#[test]
fn a_locally_signed_bundle_carries_a_fresh_usage_key() {
    let folder = Folder::new("local");
    let key = folder.0.join("issuer.key");
    let made = Command::new(env!("CARGO_BIN_EXE_rdx-guest-plan"))
        .args(["--generate-key", "--key"])
        .arg(&key)
        .output()
        .expect("the tool runs");
    assert!(made.status.success());
    let out = folder.0.join("plan.bundle");
    let end = SystemTime::now() + Duration::from_secs(3600);
    let secs = end
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let signed = Command::new(env!("CARGO_BIN_EXE_rdx-guest-plan"))
        .args(["--bundle", "--end", &secs.to_string(), "--key"])
        .arg(&key)
        .arg("--out")
        .arg(&out)
        .output()
        .expect("the tool runs");
    assert!(
        signed.status.success(),
        "{}",
        String::from_utf8_lossy(&signed.stderr)
    );
    let bytes = std::fs::read(&out).expect("the bundle");
    let mode = std::fs::metadata(&out)
        .expect("its mode")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
    let file = PlanFile::read(&bytes).expect("a bundle");
    let usage: UsageKey = file.usage().expect("a usage key");
    assert_eq!(usage.public_text().len(), 43);
}
