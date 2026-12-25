//! The splice as a guest's browser and a host's dial meet it: the page it serves, and what it
//! refuses to carry.

use std::{net::SocketAddr, time::Duration};

use futures_util::{SinkExt, StreamExt};
use rdx_guest::{GuestLink, MAX_MESSAGE};
use rdx_guest_link::Splice;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};
use tokio_tungstenite::{connect_async, tungstenite::Message};

/// The file names of every script of the page, read from the page's source: the entry its
/// `<script>` names and each module a page script imports by a path of the page's own (not the
/// generated `./pkg/`).
fn page_scripts() -> Vec<String> {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("page");
    let html = std::fs::read_to_string(dir.join("index.html")).unwrap();
    let entry = html
        .split("<script type=\"module\" src=\"{{v}}/")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .expect("the page names its entry script");
    let mut scripts = vec![entry.to_string()];
    for file in std::fs::read_dir(&dir).unwrap() {
        let path = file.unwrap().path();
        if path.extension().is_none_or(|extension| extension != "js") {
            continue;
        }
        let source = std::fs::read_to_string(path).unwrap();
        for import in source.split(" from \"").skip(1) {
            let target = import.split('"').next().unwrap();
            let Some(script) = target.strip_prefix("./") else {
                panic!("{target} is not relative to the versioned directory");
            };
            if script.ends_with(".js") && !script.starts_with("pkg/") {
                scripts.push(script.to_string());
            }
        }
    }
    scripts.sort();
    scripts.dedup();
    assert!(
        scripts.len() > 1,
        "the page's imports were found: {scripts:?}"
    );
    scripts
}

const PKG_SCRIPT: &str = "rdx_guest_page.js";
const PKG_WASM: &str = "rdx_guest_page_bg.wasm";
const WASM: &[u8] = b"\0asm\x01\0\0\0";

/// The names the page's entry imports in braces from the package's script, read from its source
/// (each `a as b` by the exported `a`).
fn package_imports() -> Vec<String> {
    let source = include_str!("../page/guest.js");
    let statement = source
        .split(&format!("from \"./pkg/{PKG_SCRIPT}\""))
        .next()
        .and_then(|before| before.rsplit("import").next())
        .expect("the page imports the package's script");
    let braced = statement
        .split_once('{')
        .and_then(|(_, rest)| rest.split_once('}'))
        .map(|(names, _)| names)
        .expect("the page imports names from the package's script");
    let names: Vec<String> = braced
        .split(',')
        .map(|name| name.split_whitespace().next().unwrap_or("").to_string())
        .filter(|name| !name.is_empty())
        .collect();
    assert!(!names.is_empty(), "the page's package imports were found");
    names
}

/// A package script the page can link against: a constant for each name the page imports from
/// it, then `last`, which gives the default export.
fn package_script(last: &str) -> String {
    let mut script: String = package_imports()
        .iter()
        .map(|name| format!("export const {name} = 0;\n"))
        .collect();
    script.push_str(last);
    script
}

/// The package files of a splice that runs: its script and its WebAssembly.
fn matching_package() -> Assets {
    let script = package_script("export default function init() {}\n");
    Assets::new(&[(PKG_SCRIPT, script.as_bytes()), (PKG_WASM, WASM)])
}

/// A directory of page-package files that is removed with it.
struct Assets(std::path::PathBuf);

impl Assets {
    fn new(files: &[(&str, &[u8])]) -> Self {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let number = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rdx-guest-splice-assets-{}-{number}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        for (name, bytes) in files {
            std::fs::write(dir.join(name), bytes).unwrap();
        }
        // A test build with a relay build id judges its packages by that id.
        if let Some(id) = option_env!("RDX_RELAY_BUILD_ID") {
            std::fs::write(dir.join("build-id"), format!("{id}\n")).unwrap();
        }
        Self(dir)
    }
}

impl Drop for Assets {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn splice() -> Splice {
    Splice::bind(SocketAddr::from(([127, 0, 0, 1], 0)), None)
        .await
        .expect("bind")
}

async fn splice_with(assets: &Assets) -> Splice {
    Splice::bind(
        SocketAddr::from(([127, 0, 0, 1], 0)),
        Some(assets.0.clone()),
    )
    .await
    .expect("bind")
}

/// A splice over the page package's two files.
async fn splice_with_package() -> (Splice, Assets) {
    let assets = matching_package();
    (splice_with(&assets).await, assets)
}

/// A response: its status, its headers lower-cased, and its body.
struct Response {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Response {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find_map(|(key, value)| (key == name).then_some(value.as_str()))
    }
}

async fn fetch(splice: &Splice, path: &str) -> Response {
    let mut stream = TcpStream::connect(splice.local_addr()).await.unwrap();
    let request = format!("GET {path} HTTP/1.1\r\nHost: getrdx.io\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut bytes = Vec::new();
    stream.read_to_end(&mut bytes).await.unwrap();
    let split = bytes
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("a head and a body");
    let head = String::from_utf8(bytes[..split].to_vec()).unwrap();
    let status = head.split(' ').nth(1).unwrap().parse().unwrap();
    let headers = head
        .lines()
        .skip(1)
        .filter_map(|line| line.split_once(": "))
        .map(|(name, value)| (name.to_ascii_lowercase(), value.to_ascii_lowercase()))
        .collect();
    Response {
        status,
        headers,
        body: bytes[split + 4..].to_vec(),
    }
}

/// The page of a fresh id, as the guest's browser is sent it.
async fn page(splice: &Splice) -> Response {
    let id = GuestLink::mint().expect("random source").id().text();
    fetch(splice, &format!("/g/{id}")).await
}

/// The directory every address in `html` starts with: `/v/` and 16 lower-case hex digits.
fn versioned_dir(html: &str) -> String {
    let start = html.find("/v/").expect("the page names a version");
    let dir = &html[start..start + "/v/".len() + 16];
    assert!(
        dir["/v/".len()..]
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')),
        "{dir}"
    );
    dir.to_string()
}

/// Every address the page loads: the values of its `href` and `src` attributes.
fn page_addresses(html: &str) -> Vec<&str> {
    ["href=\"", "src=\""]
        .iter()
        .flat_map(|attribute| html.split(attribute).skip(1))
        .filter_map(|rest| rest.split('"').next())
        .collect()
}

/// The page is the one document that is never cached, and every address it loads is under one
/// version: that is what lets the rest be cached for good.
#[tokio::test]
async fn the_guest_page_is_not_cached_and_names_only_versioned_assets() {
    let (splice, _assets) = splice_with_package().await;
    let response = page(&splice).await;
    assert_eq!(response.status, 200);
    assert_eq!(
        response.header("content-type"),
        Some("text/html; charset=utf-8")
    );
    assert_eq!(response.header("cache-control"), Some("no-store"));
    assert_eq!(
        response.header("permissions-policy"),
        Some("microphone=(self)")
    );
    let html = String::from_utf8(response.body).unwrap();
    // No address in the page carries a fragment, the secret's place.
    assert!(!html.contains('#'));
    assert!(!html.contains("side="));
    let dir = versioned_dir(&html);
    let addresses = page_addresses(&html);
    for address in &addresses {
        assert!(address.starts_with(&format!("{dir}/")), "{address}");
    }
    let mut named = vec!["guest.css".to_string(), format!("pkg/{PKG_SCRIPT}")];
    named.extend(page_scripts());
    for file in named {
        assert!(
            addresses.contains(&format!("{dir}/{file}").as_str()),
            "{file}"
        );
    }
}

/// The page's style, scripts and package files are each served under the page's version, for
/// good, and not framed, referred or sniffed, under a policy that admits only this origin's
/// script and style.
#[tokio::test]
async fn each_versioned_asset_is_cacheable_for_good_and_carries_the_policy() {
    let (splice, _assets) = splice_with_package().await;
    let dir = versioned_dir(&String::from_utf8(page(&splice).await.body).unwrap());
    let js = "text/javascript; charset=utf-8";
    let mut served = vec![("guest.css".to_string(), "text/css; charset=utf-8")];
    for script in page_scripts() {
        served.push((script, js));
    }
    served.push((format!("pkg/{PKG_SCRIPT}"), js));
    served.push((format!("pkg/{PKG_WASM}"), "application/wasm"));
    for (file, kind) in served {
        let response = fetch(&splice, &format!("{dir}/{file}")).await;
        assert_eq!(response.status, 200, "{file}");
        assert_eq!(response.header("content-type"), Some(kind), "{file}");
        assert_eq!(
            response.header("cache-control"),
            Some("public, max-age=31536000, immutable"),
            "{file}"
        );
        assert_eq!(response.header("referrer-policy"), Some("no-referrer"));
        assert_eq!(response.header("x-content-type-options"), Some("nosniff"));
        assert_eq!(response.header("x-frame-options"), Some("deny"));
        assert_eq!(
            response.header("cross-origin-opener-policy"),
            Some("same-origin")
        );
        let policy = response
            .header("content-security-policy")
            .expect("a policy");
        assert!(policy.contains("frame-ancestors 'none'"), "{policy}");
        assert!(policy.contains("style-src 'self'"), "{policy}");
        assert!(!policy.contains("unsafe-inline"), "{policy}");
    }
    let wasm = fetch(&splice, &format!("{dir}/pkg/{PKG_WASM}")).await;
    assert_eq!(wasm.body, WASM);
}

/// Static worker and AudioWorklet scripts are served under the page's version with immutable
/// caching and their dedicated strict CSP3 headers.
#[tokio::test]
async fn worker_scripts_are_served_under_the_version_with_strict_csp3_policies() {
    let (splice, _assets) = splice_with_package().await;
    let dir = versioned_dir(&String::from_utf8(page(&splice).await.body).unwrap());
    let cases = [
        (
            "sound-worklet.js",
            "default-src 'none'; script-src 'self'; connect-src 'none'; img-src 'none'; \
             style-src 'none'; worker-src 'none'; base-uri 'none'; frame-ancestors 'none'",
            include_str!("../page/sound-worklet.js").as_bytes(),
        ),
        (
            "mic-worklet.js",
            "default-src 'none'; script-src 'self'; connect-src 'none'; img-src 'none'; \
             style-src 'none'; worker-src 'none'; base-uri 'none'; frame-ancestors 'none'",
            include_str!("../page/mic-worklet.js").as_bytes(),
        ),
        (
            "video-worker.js",
            "default-src 'none'; script-src 'self'; connect-src 'none'; img-src 'none'; \
             style-src 'none'; worker-src 'none'; base-uri 'none'; frame-ancestors 'none'",
            include_str!("../page/video-worker.js").as_bytes(),
        ),
        (
            "password-worker.js",
            "default-src 'none'; script-src 'self' 'wasm-unsafe-eval'; connect-src 'self'; \
             img-src 'none'; style-src 'none'; worker-src 'none'; base-uri 'none'; \
             frame-ancestors 'none'",
            include_str!("../page/password-worker.js").as_bytes(),
        ),
    ];
    for (file, expected_policy, expected_body) in cases {
        let response = fetch(&splice, &format!("{dir}/{file}")).await;
        assert_eq!(response.status, 200, "{file}");
        assert_eq!(
            response.header("content-type"),
            Some("text/javascript; charset=utf-8"),
            "{file}"
        );
        assert_eq!(
            response.header("cache-control"),
            Some("public, max-age=31536000, immutable"),
            "{file}"
        );
        assert_eq!(
            response.header("referrer-policy"),
            Some("no-referrer"),
            "{file}"
        );
        assert_eq!(
            response.header("x-content-type-options"),
            Some("nosniff"),
            "{file}"
        );
        assert_eq!(
            response.header("content-security-policy"),
            Some(expected_policy),
            "{file}"
        );
        assert_eq!(response.body, expected_body, "{file}");
    }
}

/// Only the current version's own files are served, and a miss is never cached: an old page's
/// version, an address from before versions, a file the splice does not hold and one it does
/// not serve are each answered not found and not cached.
#[tokio::test]
async fn an_unknown_version_or_file_is_not_found_and_not_cached() {
    let script = package_script("export default 1;");
    let assets = Assets::new(&[
        (PKG_SCRIPT, script.as_bytes()),
        (PKG_WASM, WASM),
        ("notes.txt", b"x"),
    ]);
    let splice = splice_with(&assets).await;
    let dir = versioned_dir(&String::from_utf8(page(&splice).await.body).unwrap());
    let stale = "/v/0000000000000000";
    assert_ne!(dir, stale);
    for path in [
        format!("{stale}/guest.css"),
        format!("{stale}/pkg/{PKG_SCRIPT}"),
        "/guest.js".to_string(),
        "/guest.css".to_string(),
        format!("/pkg/{PKG_SCRIPT}"),
        format!("{dir}/pkg/absent_bg.wasm"),
        format!("{dir}/pkg/notes.txt"),
        format!("{dir}/secret.js"),
    ] {
        let response = fetch(&splice, &path).await;
        assert_eq!(response.status, 404, "{path}");
        assert_eq!(response.header("cache-control"), Some("no-store"), "{path}");
    }
}

/// The version changes with a byte of the page package, so that a deploy is never served from
/// an old cache entry, and stays the same for the same bytes.
#[tokio::test]
async fn the_version_follows_the_bytes_of_the_package() {
    let version = |last: &'static str| async move {
        let script = package_script(last);
        let assets = Assets::new(&[(PKG_SCRIPT, script.as_bytes()), (PKG_WASM, WASM)]);
        let splice = splice_with(&assets).await;
        versioned_dir(&String::from_utf8(page(&splice).await.body).unwrap())
    };
    let first = version("export default 1;").await;
    assert_eq!(first, version("export default 1;").await);
    assert_ne!(first, version("export default 2;").await);
}

/// A splice told to serve a package it cannot read does not start, rather than serve a page
/// whose package is missing.
#[tokio::test]
async fn an_unreadable_assets_directory_stops_the_splice_from_starting() {
    let assets = Assets::new(&[]);
    let missing = assets.0.join("missing");
    let started = Splice::bind(SocketAddr::from(([127, 0, 0, 1], 0)), Some(missing)).await;
    assert!(started.is_err());
}

/// A splice over a package that lacks names the page imports from it does not start, and says
/// which: a browser refuses to link the page's entry against such a package, and the guest sees
/// only a black page.
#[tokio::test]
async fn a_package_that_lacks_names_the_page_imports_stops_the_splice_from_starting() {
    let assets = Assets::new(&[
        (PKG_SCRIPT, b"export default function init() {}\n"),
        (PKG_WASM, WASM),
    ]);
    let started = Splice::bind(
        SocketAddr::from(([127, 0, 0, 1], 0)),
        Some(assets.0.clone()),
    )
    .await;
    let Err(error) = started else {
        panic!("the splice started on a package that lacks the page's imports");
    };
    let said = error.to_string();
    for name in package_imports() {
        assert!(said.contains(&name), "{name}: {said}");
    }
}

/// The variables a splice reads its secret from, which no tool run here inherits.
const SECRET_VARIABLES: [&str; 2] = ["GUEST_SPLICE_SECRET", "GUEST_UNPROXIED_SPLICE_SECRET"];

/// The splice tool's exit code and what it wrote to stdout and stderr.
fn splice_tool(args: &[&std::ffi::OsStr]) -> (Option<i32>, String, String) {
    splice_tool_with(args, &[])
}

/// The same, with the environment variables `env` set.
fn splice_tool_with(
    args: &[&std::ffi::OsStr],
    env: &[(&str, &str)],
) -> (Option<i32>, String, String) {
    use std::process::{Command, Stdio};
    let mut command = Command::new(env!("CARGO_BIN_EXE_rdx-guest-splice"));
    for name in SECRET_VARIABLES {
        command.env_remove(name);
    }
    let mut tool = command
        .envs(env.iter().copied())
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the splice tool runs");
    // Only a guard against a tool that started a splice and waits for Ctrl-C.
    let until = std::time::Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = tool.try_wait().expect("the tool's status") {
            break status;
        }
        if std::time::Instant::now() > until {
            let _ = tool.kill();
            let _ = tool.wait();
            panic!("{args:?}: the tool started a splice");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let read = |stream: &mut dyn std::io::Read| {
        let mut said = String::new();
        stream.read_to_string(&mut said).expect("the tool's words");
        said
    };
    let out = read(&mut tool.stdout.take().expect("stdout"));
    let err = read(&mut tool.stderr.take().expect("stderr"));
    (status.code(), out, err)
}

/// `--check` judges a package as a starting splice does and exits, so that an install can
/// refuse a package before it replaces the running one: 0 for one the page runs on, 1 naming
/// what a package lacks, 2 without a package to check.
#[test]
fn the_splice_tool_checks_a_package_and_exits() {
    let check = std::ffi::OsStr::new("--check");
    let assets = std::ffi::OsStr::new("--assets");
    let matching = matching_package();
    let (code, out, err) = splice_tool(&[assets, matching.0.as_os_str(), check]);
    assert_eq!(code, Some(0), "{err}");
    assert!(out.contains(&matching.0.display().to_string()), "{out}");

    let lacking = Assets::new(&[
        (PKG_SCRIPT, b"export default function init() {}\n"),
        (PKG_WASM, WASM),
    ]);
    let (code, _, err) = splice_tool(&[assets, lacking.0.as_os_str(), check]);
    assert_eq!(code, Some(1), "{err}");
    for name in package_imports() {
        assert!(err.contains(&name), "{name}: {err}");
    }

    let (code, _, err) = splice_tool(&[check]);
    assert_eq!(code, Some(2), "{err}");
}

#[tokio::test]
async fn a_message_larger_than_noise_allows_is_not_carried() {
    let splice = splice().await;
    let id = GuestLink::mint().expect("random source").id().text();
    let url = |side: &str| format!("ws://{}/g/{id}?side={side}", splice.local_addr());
    let (host, _) = connect_async(url("host")).await.expect("host");
    let (guest, _) = connect_async(url("guest")).await.expect("guest");
    let (_host_write, mut host_read) = host.split();
    let (mut guest_write, mut guest_read) = guest.split();
    let _ = guest_write
        .send(Message::Binary(vec![7; MAX_MESSAGE + 1].into()))
        .await;
    let reached = tokio::time::timeout(Duration::from_secs(5), host_read.next())
        .await
        .expect("the splice ended the pipe");
    assert!(
        !matches!(reached, Some(Ok(Message::Binary(_)))),
        "the host was handed an oversized message"
    );
    let closed = tokio::time::timeout(Duration::from_secs(5), guest_read.next())
        .await
        .expect("the splice closed the guest");
    assert!(!matches!(closed, Some(Ok(Message::Binary(_)))));
}

/// A connection that sends no request is closed at the splice's header limit, 10 seconds.
///
/// Time is paused and the test arms no timer of its own on that clock: a paused clock jumps
/// to the next timer whenever the runtime is idle, so a test timer could fire before the
/// splice had accepted the connection and armed its own. The splice's limit is then the only
/// timer, and the time it took is exactly that limit. A real-time guard, outside the runtime,
/// ends a splice that never closes it.
#[test]
fn a_connection_that_sends_no_request_is_closed() {
    let (done, finished) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .expect("runtime");
        let waited = runtime.block_on(async {
            let splice = splice().await;
            let mut stream = TcpStream::connect(splice.local_addr()).await.unwrap();
            let started = tokio::time::Instant::now();
            let mut rest = Vec::new();
            let read = stream.read_to_end(&mut rest).await;
            assert!(read.is_err() || rest.is_empty(), "{read:?}");
            started.elapsed()
        });
        let _ = done.send(waited);
    });
    let waited = finished
        .recv_timeout(Duration::from_secs(60))
        .expect("the splice closed a silent connection");
    assert!(
        (Duration::from_secs(10)..Duration::from_secs(11)).contains(&waited),
        "{waited:?}"
    );
}

/// The status a WebSocket upgrade to `side` of a fresh id is answered with, carrying each of
/// `tickets` as an `x-rdx-ticket` header.
async fn upgrade_status(splice: &Splice, side: &str, tickets: &[&str]) -> u16 {
    use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Error};
    let id = GuestLink::mint().expect("random source").id().text();
    let url = format!("ws://{}/g/{id}?side={side}", splice.local_addr());
    let mut request = url.into_client_request().unwrap();
    for ticket in tickets {
        request
            .headers_mut()
            .append("x-rdx-ticket", ticket.parse().unwrap());
    }
    match connect_async(request).await {
        Ok((_, response)) => response.status().as_u16(),
        Err(Error::Http(response)) => response.status().as_u16(),
        Err(error) => panic!("{error}"),
    }
}

/// A ticket's form: 128 base64url characters.
const TICKET: &str = "oJql9HpnWYAv-VX43C0qFKXJnSO-l_hkEn_5ODRVpPAbNo-SlC3a8xVGFtbvdYiiLKKguO3MfrdLADBk2OgSpLMxNnxNqpOs9umP-D6UZRWlM1PzX-bXGzXSJXRyduYN";

/// A ticket is the host's to give: a guest's upgrade that carries one is refused, and so is a
/// host's that carries one not of a ticket's form, or two. A host's one ticket, or none on a
/// splice that does not meter, is let through.
#[tokio::test]
async fn only_a_host_dial_carries_one_ticket_of_its_form() {
    let splice = splice().await;
    assert_eq!(upgrade_status(&splice, "guest", &[TICKET]).await, 400);
    assert_eq!(upgrade_status(&splice, "host", &[&TICKET[1..]]).await, 400);
    let wrong = format!("{}=", &TICKET[1..]);
    assert_eq!(upgrade_status(&splice, "host", &[&wrong]).await, 400);
    assert_eq!(
        upgrade_status(&splice, "host", &[TICKET, TICKET]).await,
        400
    );
    assert_eq!(upgrade_status(&splice, "host", &[TICKET]).await, 101);
    assert_eq!(upgrade_status(&splice, "host", &[]).await, 101);
    assert_eq!(upgrade_status(&splice, "guest", &[]).await, 101);
}

fn relay_claim(id: rdx_guest::LinkId, seed: u8, generation: u64) -> String {
    use ed25519_dalek::Signer;
    let key = ed25519_dalek::SigningKey::from_bytes(&[seed; 32]);
    let public = key.verifying_key().to_bytes();
    let mut message = b"RDX-RELAY-CLAIM\x01".to_vec();
    message.extend_from_slice(&id.as_bytes());
    message.extend_from_slice(&public);
    message.extend_from_slice(&generation.to_be_bytes());
    let hex = |bytes: &[u8]| {
        bytes
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    };
    format!(
        "1.{}.{}.{}",
        hex(&public),
        generation,
        hex(&key.sign(&message).to_bytes())
    )
}

type RelaySocket = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>;

async fn relay_dial(
    splice: &Splice,
    id: rdx_guest::LinkId,
    side: &str,
    claims: &[&str],
) -> Result<RelaySocket, u16> {
    use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Error};
    let mut request = format!("ws://{}/g/{}?side={side}", splice.local_addr(), id.text())
        .into_client_request()
        .unwrap();
    for claim in claims {
        request
            .headers_mut()
            .append("x-rdx-relay-claim", claim.parse().unwrap());
    }
    match connect_async(request).await {
        Ok((socket, _)) => Ok(socket),
        Err(Error::Http(response)) => Err(response.status().as_u16()),
        Err(error) => panic!("{error}"),
    }
}

async fn relay_binary(socket: &mut RelaySocket, expected: &[u8]) {
    let message = tokio::time::timeout(Duration::from_secs(2), relay_message(socket))
        .await
        .expect("the current pairing carries its bytes");
    assert!(matches!(message, Message::Binary(bytes) if bytes == expected));
}

async fn relay_message(socket: &mut RelaySocket) -> Message {
    loop {
        let message = socket
            .next()
            .await
            .expect("the relay socket stays open")
            .expect("the relay socket carries a valid frame");
        if matches!(message, Message::Ping(_)) {
            socket.flush().await.unwrap();
        } else {
            return message;
        }
    }
}

async fn relay_closed(socket: &mut RelaySocket) {
    let message = tokio::time::timeout(Duration::from_secs(2), socket.next())
        .await
        .expect("the retired connection closes");
    assert!(matches!(
        message,
        Some(Ok(Message::Close(_)) | Err(_)) | None
    ));
}

#[tokio::test]
async fn only_a_newer_claim_by_the_same_host_retires_its_old_pairing() {
    let splice = splice().await;
    let id = GuestLink::mint().unwrap().id();
    let first = relay_claim(id, 0x38, 1);
    let second = relay_claim(id, 0x38, 2);
    let third = relay_claim(id, 0x38, 3);
    let mut host = relay_dial(&splice, id, "host", &[&first]).await.unwrap();
    let mut guest = relay_dial(&splice, id, "guest", &[]).await.unwrap();
    guest.send(Message::Binary(vec![1].into())).await.unwrap();
    relay_binary(&mut host, &[1]).await;

    let stranger = relay_claim(id, 0x39, 2);
    for invalid in [Some(first.as_str()), Some(stranger.as_str()), None] {
        let mut refused = relay_dial(&splice, id, "host", invalid.as_slice())
            .await
            .unwrap();
        relay_closed(&mut refused).await;
        guest.send(Message::Binary(vec![2].into())).await.unwrap();
        relay_binary(&mut host, &[2]).await;
    }

    let mut replacement = relay_dial(&splice, id, "host", &[&second]).await.unwrap();
    relay_closed(&mut host).await;
    relay_closed(&mut guest).await;
    let mut fresh = relay_dial(&splice, id, "guest", &[]).await.unwrap();
    fresh.send(Message::Binary(vec![3].into())).await.unwrap();
    relay_binary(&mut replacement, &[3]).await;
    replacement
        .send(Message::Binary(vec![4].into()))
        .await
        .unwrap();
    relay_binary(&mut fresh, &[4]).await;
    fresh.close(None).await.unwrap();
    relay_closed(&mut replacement).await;
    relay_closed(&mut fresh).await;

    let mut replay = relay_dial(&splice, id, "host", &[&second]).await.unwrap();
    relay_closed(&mut replay).await;
    let mut early_guest = relay_dial(&splice, id, "guest", &[]).await.unwrap();
    early_guest
        .send(Message::Binary(vec![5].into()))
        .await
        .unwrap();
    let mut next_host = relay_dial(&splice, id, "host", &[&third]).await.unwrap();
    relay_binary(&mut next_host, &[5]).await;
    next_host
        .send(Message::Binary(vec![6].into()))
        .await
        .unwrap();
    relay_binary(&mut early_guest, &[6]).await;
}

#[tokio::test]
async fn a_claim_cannot_upgrade_an_occupied_legacy_host() {
    let splice = splice().await;
    let id = GuestLink::mint().unwrap().id();
    let mut host = relay_dial(&splice, id, "host", &[]).await.unwrap();
    let mut guest = relay_dial(&splice, id, "guest", &[]).await.unwrap();
    guest.send(Message::Binary(vec![1].into())).await.unwrap();
    relay_binary(&mut host, &[1]).await;
    let mut refused = relay_dial(&splice, id, "host", &[&relay_claim(id, 0x38, 1)])
        .await
        .unwrap();
    relay_closed(&mut refused).await;
    guest.send(Message::Binary(vec![2].into())).await.unwrap();
    relay_binary(&mut host, &[2]).await;
}

#[tokio::test]
async fn relay_claim_headers_fail_closed_before_websocket_upgrade() {
    let splice = splice().await;
    let id = GuestLink::mint().unwrap().id();
    let claim = relay_claim(id, 0x38, 1);
    let other = relay_claim(GuestLink::mint().unwrap().id(), 0x38, 1);
    let mut bad_signature = claim.clone();
    let tail = if bad_signature.ends_with('0') {
        "1"
    } else {
        "0"
    };
    bad_signature.replace_range(bad_signature.len() - 1.., tail);
    let mut wrong_key: Vec<_> = claim.split('.').map(str::to_owned).collect();
    wrong_key[1] = relay_claim(id, 0x39, 1)
        .split('.')
        .nth(1)
        .unwrap()
        .to_owned();
    let weak = format!("1.01{}.1.01{}", "00".repeat(31), "00".repeat(63));
    let malformed = [
        "broken".to_owned(),
        claim.replace(".1.", ".01."),
        claim.replace(".1.", ".0."),
        claim.replace(".1.", ".18446744073709551616."),
        format!("{claim}.extra"),
        claim.to_ascii_uppercase(),
        bad_signature,
        wrong_key.join("."),
        claim.replace(".1.", ".2."),
        weak,
        other,
    ];
    let mut cases = vec![
        ("guest", vec![claim.as_str()]),
        ("guest", vec!["broken"]),
        ("host", vec![claim.as_str(), claim.as_str()]),
    ];
    cases.extend(malformed.iter().map(|value| ("host", vec![value.as_str()])));
    for (side, claims) in cases {
        assert!(
            matches!(relay_dial(&splice, id, side, &claims).await, Err(400)),
            "{side}"
        );
    }
}

#[tokio::test]
async fn empty_claim_history_cannot_exhaust_capacity_or_evict_an_active_host() {
    let splice = splice().await;
    let active_id = GuestLink::mint().unwrap().id();
    let active_claim = relay_claim(active_id, 0x38, 1);
    let mut active_host = relay_dial(&splice, active_id, "host", &[&active_claim])
        .await
        .unwrap();
    let mut active_guest = relay_dial(&splice, active_id, "guest", &[]).await.unwrap();
    active_guest
        .send(Message::Binary(vec![1].into()))
        .await
        .unwrap();
    relay_binary(&mut active_host, &[1]).await;

    let history = async {
        for _ in 0..511 {
            let id = GuestLink::mint().unwrap().id();
            let mut host = relay_dial(&splice, id, "host", &[&relay_claim(id, 0x39, 1)])
                .await
                .unwrap();
            host.close(None).await.unwrap();
            relay_closed(&mut host).await;
        }
    };
    tokio::select! {
        () = history => (),
        _ = relay_message(&mut active_host) => panic!("active host received a non-Ping frame during history"),
        _ = relay_message(&mut active_guest) => panic!("active guest received a non-Ping frame during history"),
    }

    let fresh_id = GuestLink::mint().unwrap().id();
    let mut fresh_host = relay_dial(
        &splice,
        fresh_id,
        "host",
        &[&relay_claim(fresh_id, 0x39, 1)],
    )
    .await
    .unwrap();
    let mut fresh_guest = relay_dial(&splice, fresh_id, "guest", &[]).await.unwrap();
    fresh_guest
        .send(Message::Binary(vec![2].into()))
        .await
        .unwrap();
    relay_binary(&mut fresh_host, &[2]).await;
    active_guest
        .send(Message::Binary(vec![3].into()))
        .await
        .unwrap();
    relay_binary(&mut active_host, &[3]).await;
    let mut stranger = relay_dial(
        &splice,
        active_id,
        "host",
        &[&relay_claim(active_id, 0x39, 2)],
    )
    .await
    .unwrap();
    relay_closed(&mut stranger).await;
    active_guest
        .send(Message::Binary(vec![4].into()))
        .await
        .unwrap();
    relay_binary(&mut active_host, &[4]).await;
}

/// A dial of `side` at `id` with `headers`, each line as given: the socket, or the status it
/// was refused with.
async fn dial_with(
    splice: &Splice,
    id: rdx_guest::LinkId,
    side: &str,
    headers: &[(&'static str, &str)],
) -> Result<RelaySocket, u16> {
    use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Error};
    let url = format!("ws://{}/g/{}?side={side}", splice.local_addr(), id.text());
    let mut request = url.into_client_request().unwrap();
    for (name, value) in headers {
        request.headers_mut().append(*name, value.parse().unwrap());
    }
    match connect_async(request).await {
        Ok((socket, _)) => Ok(socket),
        Err(Error::Http(response)) => Err(response.status().as_u16()),
        Err(error) => panic!("{error}"),
    }
}

/// A splice without a WebTransport endpoint has no datagram lane: `side=lane` is refused before
/// the upgrade, a lane-capable host is offered nothing, and a page's ask is told `no-carrier` at
/// once and reaches nobody else.
#[tokio::test]
async fn a_splice_without_an_endpoint_has_no_lane_and_says_so_at_once() {
    let splice = splice().await;
    let id = GuestLink::mint().unwrap().id();
    let proof = format!("1.1.{}", "00".repeat(64));
    let lane = [("x-rdx-lane-proof", proof.as_str())];
    assert_eq!(dial_with(&splice, id, "lane", &lane).await.err(), Some(400));
    assert_eq!(dial_with(&splice, id, "lane", &[]).await.err(), Some(400));

    let claim = relay_claim(id, 0x38, 1);
    let capable = [("x-rdx-relay-claim", claim.as_str()), ("x-rdx-lane", "1")];
    let mut host = dial_with(&splice, id, "host", &capable).await.unwrap();
    let mut guest = dial_with(&splice, id, "guest", &[]).await.unwrap();
    guest
        .send(Message::Text(r#"{"v":1,"t":"carrier?"}"#.into()))
        .await
        .unwrap();
    let answer = tokio::time::timeout(Duration::from_secs(2), guest.next())
        .await
        .expect("an answer");
    let no_carrier = r#"{"v":1,"t":"no-carrier"}"#;
    assert!(
        matches!(&answer, Some(Ok(Message::Text(text))) if text.as_str() == no_carrier),
        "{answer:?}"
    );
    guest.send(Message::Binary(vec![1].into())).await.unwrap();
    relay_binary(&mut host, &[1]).await;
    host.send(Message::Binary(vec![2].into())).await.unwrap();
    relay_binary(&mut guest, &[2]).await;
}

/// Without an endpoint the page's policy and root are today's, byte for byte.
#[tokio::test]
async fn without_an_endpoint_the_page_policy_and_root_are_unchanged() {
    let response = page(&splice().await).await;
    assert_eq!(
        response.header("content-security-policy"),
        Some(
            "default-src 'none'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self'; \
             img-src blob:; worker-src 'self'; connect-src 'self'; base-uri 'none'; \
             form-action 'none'; frame-ancestors 'none'"
        )
    );
    let html = String::from_utf8(response.body).unwrap();
    assert!(html.contains("<html lang=\"en\">"));
    assert!(!html.contains("data-rig"));
    assert!(!html.contains("data-carrier"));
    assert!(!html.contains("data-stun"));
}

/// Own-relay `data-stun` is emitted on the served guest page root ONLY when `--stun-addr` /
/// `stun_addr` is configured, never using third-party STUN, and rejects unsafe attribute values.
#[tokio::test]
async fn splice_emits_own_relay_data_stun_only_when_configured() {
    let with_stun = Splice::bind_with_stun(
        SocketAddr::from(([127, 0, 0, 1], 0)),
        None,
        Some("203.0.113.10:3478".to_owned()),
    )
    .await
    .expect("splice with own-relay stun");
    let response = page(&with_stun).await;
    let html = String::from_utf8(response.body).unwrap();
    assert!(
        html.contains(r#"<html lang="en" data-stun="stun:203.0.113.10:3478">"#),
        "expected own-relay data-stun on root element"
    );

    let rejected = Splice::bind_with_stun(
        SocketAddr::from(([127, 0, 0, 1], 0)),
        None,
        Some("203.0.113.10\":3478".to_owned()),
    )
    .await;
    assert!(rejected.is_err(), "HTML quote in stun_addr must be refused");
}

/// A splice built without WebTransport refuses each of its flags rather than starting without
/// the endpoint it was asked for.
#[cfg(not(feature = "webtransport"))]
#[test]
fn the_splice_tool_without_webtransport_refuses_its_flags() {
    for flag in [
        "--webtransport-bind",
        "--webtransport-url",
        "--webtransport-cert",
        "--webtransport-key",
        "--webtransport-self-signed",
        "--rig",
    ] {
        let args = ["--bind", "127.0.0.1:0", flag, "127.0.0.1:0"].map(std::ffi::OsStr::new);
        let (code, _, err) = splice_tool(&args);
        assert_eq!(code, Some(1), "{flag}: {err}");
        assert_eq!(
            err.trim_end(),
            rdx_words::guest::SPLICE_TOOL_NO_WEBTRANSPORT,
            "{flag}"
        );
    }
}

/// The words of `args`, for the splice tool.
fn words_of<'a>(args: &'a [&'a str]) -> Vec<&'a std::ffi::OsStr> {
    args.iter().map(std::ffi::OsStr::new).collect()
}

/// A seed file of `bytes` and `mode` in `dir`.
#[cfg(unix)]
fn seed_file(dir: &Assets, name: &str, bytes: &[u8], mode: u32) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.0.join(name);
    std::fs::write(&path, bytes).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
    path
}

#[cfg(unix)]
const SEED_TEXT: &str = "303132333435363738393a3b3c3d3e3f404142434445464748494a4b4c4d4e4f\n";

/// `--handout-key-new` writes 32 random bytes as 64 lower-case hex digits and a newline to a new
/// file only its owner may open, and prints the key's public half; it never writes over what is
/// at its path. `--handout-key-public` prints the same half from the file.
#[cfg(unix)]
#[test]
fn the_splice_tool_makes_a_handout_key_only_in_a_new_private_file() {
    use std::os::unix::fs::PermissionsExt;
    let dir = Assets::new(&[]);
    let path = dir.0.join("handout.key");
    let path_text = path.to_str().unwrap();
    let (code, out, err) = splice_tool(&words_of(&["--handout-key-new", path_text]));
    assert_eq!(code, Some(0), "{err}");
    let written = std::fs::read(&path).unwrap();
    assert_eq!(written.len(), 65);
    assert_eq!(written[64], b'\n');
    let mode = std::fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    let digits = std::str::from_utf8(&written[..64]).unwrap();
    assert!(digits
        .bytes()
        .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')));
    let seed: Vec<u8> = (0..64)
        .step_by(2)
        .map(|at| u8::from_str_radix(&digits[at..at + 2], 16).unwrap())
        .collect();
    let key = rdx_guest_link::route::HandoutKey::from_seed(seed.try_into().unwrap());
    let public: String = key.public().iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(out.trim_end(), public);

    let (code, out, err) = splice_tool(&words_of(&["--handout-key-new", path_text]));
    assert_eq!(code, Some(1));
    assert_eq!(
        err.trim_end(),
        rdx_words::guest::SPLICE_TOOL_HANDOUT_KEY_EXISTS
    );
    assert!(out.is_empty(), "{out}");
    assert_eq!(std::fs::read(&path).unwrap(), written, "written over");

    let (code, out, err) = splice_tool(&words_of(&["--handout-key-public", path_text]));
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(out.trim_end(), public);
}

/// A seed file the relay cannot trust stops it from starting, and `--handout-key-public` too:
/// one that others than its owner may open, one not in its one form, an oversized one, one that
/// is missing or not a file. So does an authority not in a browser's spelling.
#[cfg(unix)]
#[test]
fn the_splice_tool_refuses_a_handout_key_it_cannot_trust() {
    use rdx_words::guest as words;
    let dir = Assets::new(&[]);
    let (mode, form) = (
        words::SPLICE_TOOL_HANDOUT_KEY_MODE,
        words::SPLICE_TOOL_HANDOUT_KEY_FORM,
    );
    let cases: [(&str, String, u32, &str); 9] = [
        ("group reads", SEED_TEXT.to_owned(), 0o640, mode),
        ("others read", SEED_TEXT.to_owned(), 0o644, mode),
        ("group runs", SEED_TEXT.to_owned(), 0o610, mode),
        ("short", SEED_TEXT[1..].to_owned(), 0o600, form),
        ("upper case", SEED_TEXT.to_uppercase(), 0o600, form),
        ("two newlines", format!("{SEED_TEXT}\n"), 0o600, form),
        (
            "a carriage return",
            SEED_TEXT.replace('\n', "\r\n"),
            0o600,
            form,
        ),
        ("a space", format!(" {SEED_TEXT}"), 0o600, form),
        ("oversized", "a".repeat(4097), 0o600, form),
    ];
    let mut files: Vec<(&str, std::path::PathBuf, &str)> = cases
        .iter()
        .enumerate()
        .map(|(at, (name, text, mode, said))| {
            let path = seed_file(&dir, &format!("seed-{at}"), text.as_bytes(), *mode);
            (*name, path, *said)
        })
        .collect();
    let unreadable = words::SPLICE_TOOL_HANDOUT_KEY_UNREADABLE;
    files.push(("missing", dir.0.join("none"), unreadable));
    files.push(("a directory", dir.0.clone(), unreadable));
    for (name, path, said) in &files {
        let path = path.to_str().unwrap();
        let to = "192.0.2.7:4433";
        let start = [
            "--bind",
            "127.0.0.1:0",
            "--handout-key",
            path,
            "--handout-to",
            to,
        ];
        for args in [&start[..], &["--handout-key-public", path]] {
            let (code, out, err) = splice_tool(&words_of(args));
            assert_eq!(code, Some(1), "{name}: {args:?}");
            assert_eq!(err.trim_end(), *said, "{name}: {args:?}");
            assert!(out.is_empty(), "{name}: {out}");
        }
    }

    let good = seed_file(&dir, "good", SEED_TEXT.as_bytes(), 0o600);
    let good = good.to_str().unwrap();
    for to in [
        "192.0.2.7:443",
        "https://192.0.2.7",
        "Relay.example",
        "192.0.2.7:4433/",
    ] {
        let args = [
            "--bind",
            "127.0.0.1:0",
            "--handout-key",
            good,
            "--handout-to",
            to,
        ];
        let (code, _, err) = splice_tool(&words_of(&args));
        assert_eq!(code, Some(1), "{to}");
        assert_eq!(err.trim_end(), words::SPLICE_TOOL_HANDOUT_TO, "{to}");
    }
}

/// The handout flags go only together, never with the datagram lane's endpoint, and the two
/// key commands one at a time: anything else is the usage.
#[test]
fn the_splice_tool_takes_the_handout_flags_together_and_never_with_the_endpoint() {
    let bind = ["--bind", "127.0.0.1:0"];
    let key = ["--handout-key", "handout.key"];
    let to = ["--handout-to", "192.0.2.7:4433"];
    let endpoint = ["--webtransport-bind", "127.0.0.1:0"];
    let cases: [Vec<&str>; 6] = [
        [&bind[..], &key].concat(),
        [&bind[..], &to].concat(),
        [&bind[..], &["--handout-key"], &to].concat(),
        [&bind[..], &key, &to, &endpoint].concat(),
        vec!["--handout-key-new", "a", "--handout-key-public", "b"],
        vec!["--handout-key-new"],
    ];
    for args in cases {
        let (code, _, err) = splice_tool(&words_of(&args));
        assert_eq!(code, Some(2), "{args:?}");
        assert_eq!(
            err.trim_end(),
            rdx_words::guest::SPLICE_TOOL_USAGE,
            "{args:?}"
        );
    }
}

/// A splice tool that is running, stopped when dropped.
#[cfg(unix)]
struct Running(std::process::Child);

#[cfg(unix)]
impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The splice tool started with `args`, and the address it printed first.
#[cfg(unix)]
fn running_tool(args: &[&str]) -> (Running, SocketAddr) {
    running_tool_with(args, &[])
}

/// The same, with the environment variables `env` set.
#[cfg(unix)]
fn running_tool_with(args: &[&str], env: &[(&str, &str)]) -> (Running, SocketAddr) {
    use std::io::BufRead;
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_rdx-guest-splice"));
    for name in SECRET_VARIABLES {
        command.env_remove(name);
    }
    let mut tool = Running(
        command
            .envs(env.iter().copied())
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("the splice tool runs"),
    );
    let stdout = tool.0.stdout.take().expect("stdout");
    let (line, printed) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let first = std::io::BufReader::new(stdout).lines().next();
        let _ = line.send(first.and_then(Result::ok));
    });
    // Only a guard against a tool that neither ends nor prints its address.
    let first = printed
        .recv_timeout(Duration::from_secs(20))
        .expect("the tool printed")
        .unwrap_or_else(|| panic!("{args:?}: the tool ended"));
    (tool, first.parse().expect("an address"))
}

/// `--rig` is enough with `--handout-to`: the relay starts, and its page's root says it hands out
/// on a rig.
#[cfg(unix)]
#[test]
fn a_rig_relay_with_handouts_starts_and_says_so() {
    use std::io::{Read, Write};
    let dir = Assets::new(&[]);
    let key = seed_file(&dir, "handout.key", SEED_TEXT.as_bytes(), 0o600);
    let args = [
        "--bind",
        "127.0.0.1:0",
        "--handout-key",
        key.to_str().unwrap(),
        "--handout-to",
        "192.0.2.7:4433",
        "--rig",
    ];
    let (_tool, addr) = running_tool(&args);
    let id = GuestLink::mint().unwrap().id().text();
    let mut stream = std::net::TcpStream::connect(addr).unwrap();
    let request =
        format!("GET /g/{id} HTTP/1.1\r\nHost: relay.example\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).unwrap();
    let mut page = String::new();
    stream.read_to_string(&mut page).unwrap();
    assert!(
        page.contains(r#"<html lang="en" data-route="handout" data-rig="1">"#),
        "{page}"
    );
}

/// The public half of §3.3's handout key, which a direct machine may accept.
const ROUTE_KEY: &str = "8bb04e1c1b83dddf311f5bcddf7c50ede3c0802f47ec796e2a131cf41298d9f3";

/// The public half of the handout key of `seed`, as `--handout-key-public` prints it.
fn route_key(seed: u8) -> String {
    let key = rdx_guest_link::route::HandoutKey::from_seed([seed; 32]);
    key.public()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The direct machine refuses to start without the handout keys it accepts, on keys it must not
/// trust, with what only a protected relay serves, and without a meter unless it is a rig's; each
/// refusal says why, and none of the key commands runs. `--route-accept` without `--unproxied`
/// is the usage.
#[test]
fn the_splice_tool_refuses_a_direct_machine_it_cannot_run() {
    use rdx_words::guest as words;
    let dir = Assets::new(&[]);
    let new_key = dir.0.join("handout.key");
    let new_key = new_key.to_str().unwrap();
    let assets = dir.0.to_str().unwrap();
    let (other, third) = (route_key(0x22), route_key(0x33));
    let weak = format!("01{}", "00".repeat(31));
    let not_a_point = format!("02{}", "00".repeat(31));
    let upper = ROUTE_KEY.to_uppercase();
    let rig = ["--unproxied", "--bind", "127.0.0.1:0", "--rig"];
    let accept = ["--route-accept", ROUTE_KEY];
    let with = |more: &[&str]| -> Vec<String> {
        rig.iter()
            .chain(more)
            .map(|word| word.to_string())
            .collect()
    };
    let plus = |more: &[&str]| with(&[&accept[..], more].concat());
    let refused = words::SPLICE_TOOL_UNPROXIED_REFUSED;
    let three = [
        &accept[..],
        &["--route-accept", &other, "--route-accept", &third],
    ]
    .concat();
    let cases: Vec<(&str, Vec<String>, i32, &str)> = vec![
        (
            "no key",
            with(&[]),
            2,
            words::SPLICE_TOOL_ROUTE_ACCEPT_MISSING,
        ),
        (
            "three keys",
            with(&three),
            1,
            words::SPLICE_TOOL_ROUTE_ACCEPT_TOO_MANY,
        ),
        (
            "a weak key",
            with(&["--route-accept", &weak]),
            1,
            words::SPLICE_TOOL_ROUTE_ACCEPT_WEAK,
        ),
        (
            "a key twice",
            plus(&accept),
            1,
            words::SPLICE_TOOL_ROUTE_ACCEPT_DUPLICATE,
        ),
        (
            "upper case",
            with(&["--route-accept", &upper]),
            1,
            words::SPLICE_TOOL_ROUTE_ACCEPT_SPELLING,
        ),
        (
            "not a point",
            with(&["--route-accept", &not_a_point]),
            1,
            words::SPLICE_TOOL_ROUTE_ACCEPT_NOT_A_KEY,
        ),
        ("a page", plus(&["--assets", assets]), 2, refused),
        (
            "a handout key",
            plus(&["--handout-key", new_key]),
            2,
            refused,
        ),
        (
            "a handout address",
            plus(&["--handout-to", "192.0.2.7:4433"]),
            2,
            refused,
        ),
        (
            "a new handout key",
            plus(&["--handout-key-new", new_key]),
            2,
            refused,
        ),
        (
            "a handout key's public half",
            plus(&["--handout-key-public", new_key]),
            2,
            refused,
        ),
        (
            "no meter and no rig",
            [
                "--unproxied",
                "--bind",
                "127.0.0.1:0",
                "--route-accept",
                ROUTE_KEY,
            ]
            .map(str::to_owned)
            .to_vec(),
            2,
            words::SPLICE_TOOL_UNPROXIED_METER,
        ),
        (
            "a key without --unproxied",
            ["--bind", "127.0.0.1:0", "--route-accept", ROUTE_KEY]
                .map(str::to_owned)
                .to_vec(),
            2,
            words::SPLICE_TOOL_USAGE,
        ),
    ];
    for (name, args, code, said) in cases {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let (exit, out, err) = splice_tool(&words_of(&args));
        assert_eq!(exit, Some(code), "{name}: {err}");
        assert_eq!(err.trim_end(), said, "{name}");
        assert!(out.is_empty(), "{name}: {out}");
    }
    assert!(!dir.0.join("handout.key").exists(), "a key was made");
}

/// A plain request to `addr` for `path`: the status and the policy it was answered with.
#[cfg(unix)]
fn status_and_policy(addr: SocketAddr, path: &str) -> (u16, String) {
    use std::io::{Read, Write};
    let mut stream = std::net::TcpStream::connect(addr).unwrap();
    let request =
        format!("GET {path} HTTP/1.1\r\nHost: direct.example\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).unwrap();
    let status = answer.split(' ').nth(1).unwrap().parse().unwrap();
    let policy = answer
        .lines()
        .find_map(|line| line.strip_prefix("Content-Security-Policy: "))
        .expect("a policy");
    (status, policy.to_owned())
}

/// With `--rig` a direct machine starts without a meter, and with two keys as during a rotation;
/// it serves no page, and its policy is the plain one.
#[cfg(unix)]
#[test]
fn a_rig_direct_machine_starts_without_a_meter_and_serves_no_page() {
    let other = route_key(0x22);
    let args = [
        "--unproxied",
        "--bind",
        "127.0.0.1:0",
        "--route-accept",
        ROUTE_KEY,
        "--route-accept",
        &other,
        "--rig",
    ];
    let (_tool, addr) = running_tool(&args);
    let id = GuestLink::mint().unwrap().id().text();
    for path in ["/".to_owned(), format!("/g/{id}")] {
        let (status, policy) = status_and_policy(addr, &path);
        assert_eq!(status, 404, "{path}");
        assert_eq!(
            policy,
            "default-src 'none'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self'; \
             img-src blob:; worker-src 'self'; connect-src 'self'; base-uri 'none'; \
             form-action 'none'; frame-ancestors 'none'"
        );
    }
}

/// A metered direct machine reads its own splice secret from GUEST_UNPROXIED_SPLICE_SECRET when
/// no `--secret-file` names one, and never the protected relay's GUEST_SPLICE_SECRET (§7).
#[cfg(all(unix, feature = "meter"))]
#[test]
fn a_direct_machine_reads_its_own_secret_and_never_the_relays() {
    let secret = "a-direct-machine-secret-of-at-least-32-characters";
    let args = [
        "--unproxied",
        "--bind",
        "127.0.0.1:0",
        "--route-accept",
        ROUTE_KEY,
        "--meter",
        "http://127.0.0.1:9/report-relay",
    ];
    let relays = [("GUEST_SPLICE_SECRET", secret)];
    let (code, _, err) = splice_tool_with(&words_of(&args), &relays);
    assert_eq!(code, Some(1), "{err}");
    assert_eq!(err.trim_end(), rdx_words::guest::SPLICE_TOOL_SECRET);
    let own = [("GUEST_UNPROXIED_SPLICE_SECRET", secret)];
    let (_tool, addr) = running_tool_with(&args, &own);
    assert_eq!(status_and_policy(addr, "/").0, 404);
}

/// Duplicate `side=` query parameters are rejected with 400, bare CR/LF in HTTP headers close
/// the connection without answering, and a lone guest closes at 60s even if it sends Ping/Text.
#[test]
fn http_smuggling_and_lone_guest_keepalive_abuses_are_rejected() {
    let (done, finished) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let (release, hold) = std::sync::mpsc::channel::<()>();
            let holding = tokio::task::spawn_blocking(move || {
                let _ = hold.recv();
            });
            let splice = splice().await;
            let id = GuestLink::mint().unwrap().id().text();

            // Duplicate `side=` is refused with 400.
            let dup = fetch(&splice, &format!("/g/{id}?side=guest&side=host")).await;
            assert_eq!(dup.status, 400);

            // Bare LF and bare CR inside header lines are rejected by `read_headers`.
            for raw in [
                format!("GET /g/{id} HTTP/1.1\r\nHost: x\nX-Injected: 1\r\n\r\n"),
                format!("GET /g/{id} HTTP/1.1\r\nHost: x\rX-Injected: 1\r\n\r\n"),
            ] {
                let mut stream = TcpStream::connect(splice.local_addr()).await.unwrap();
                stream.write_all(raw.as_bytes()).await.unwrap();
                let mut resp = Vec::new();
                let _ = stream.read_to_end(&mut resp).await;
                assert!(resp.is_empty(), "bare CR/LF got HTTP response: {resp:?}");
            }

            // A lone guest cannot extend its 60s idle deadline by sending Ping or Text frames.
            let url = format!("ws://{}/g/{id}?side=guest", splice.local_addr());
            let (mut guest, _) = connect_async(url).await.expect("guest");
            tokio::task::yield_now().await;
            for _ in 0..3 {
                tokio::time::advance(Duration::from_secs(15)).await;
                guest.send(Message::Ping(vec![1].into())).await.unwrap();
                guest
                    .send(Message::Text(r#"{"v":1,"t":"noop"}"#.into()))
                    .await
                    .unwrap();
                tokio::task::yield_now().await;
            }
            tokio::time::advance(Duration::from_secs(20)).await;
            let (ring, rung) = tokio::sync::oneshot::channel::<()>();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs(5));
                let _ = ring.send(());
            });
            let closed = tokio::select! {
                () = async {
                    while let Some(msg) = guest.next().await {
                        if matches!(msg, Ok(Message::Close(_)) | Err(_)) {
                            break;
                        }
                    }
                } => true,
                _ = rung => false,
            };
            assert!(closed, "lone guest stayed open past 60s via Ping/Text");
            drop(release);
            holding.await.expect("the hold");
        });
        let _ = done.send(());
    });
    finished
        .recv_timeout(Duration::from_secs(30))
        .expect("hardening checks finished");
}

/// `--bind`, `--meter`, and `--secret-file` require values (`named()`), and `--client-ip-header`
/// on a non-loopback `--bind` is refused unless `--trust-proxy` is explicitly passed.
#[test]
fn the_splice_tool_enforces_named_flags_and_trust_proxy_for_non_loopback_client_ip_header() {
    let dir = Assets::new(&[]);
    let dir_path = dir.0.to_str().unwrap();
    let cases: Vec<Vec<&str>> = vec![
        vec!["--bind"],
        vec!["--bind", "--rig"],
        vec!["--bind", "127.0.0.1:0", "--meter"],
        vec![
            "--bind",
            "127.0.0.1:0",
            "--meter",
            "http://127.0.0.1:9/fn",
            "--secret-file",
        ],
        vec![
            "--bind",
            "0.0.0.0:0",
            "--meter",
            "http://127.0.0.1:9/fn",
            "--client-ip-header",
            "CF-Connecting-IP",
        ],
    ];
    for args in cases {
        let (code, _, err) = splice_tool_with(
            &words_of(&args),
            &[(
                "GUEST_SPLICE_SECRET",
                "a-splice-secret-of-at-least-32-characters",
            )],
        );
        assert_eq!(code, Some(2), "{args:?}: {err}");
        assert_eq!(
            err.trim_end(),
            rdx_words::guest::SPLICE_TOOL_USAGE,
            "{args:?}"
        );
    }

    // `--secret-file` pointing to a directory fails cleanly (exit 1, SPLICE_TOOL_SECRET).
    #[cfg(feature = "meter")]
    {
        let (code, _, err) = splice_tool(&words_of(&[
            "--bind",
            "127.0.0.1:0",
            "--meter",
            "http://127.0.0.1:9/fn",
            "--secret-file",
            dir_path,
        ]));
        assert_eq!(code, Some(1), "{err}");
        assert_eq!(err.trim_end(), rdx_words::guest::SPLICE_TOOL_SECRET);
    }
    #[cfg(not(feature = "meter"))]
    let _ = dir_path;
}

/// An open guest pipe whose guest stops answering WebSocket Pings (half-open dead socket after
/// tab/app backgrounding) is evicted by the splice's Ping/Pong liveness check, closing the host's
/// side and freeing the slot so a reconnecting host and guest can pair again.
#[test]
fn a_silent_half_open_guest_is_evicted_by_ping_timeout_so_reconnect_pairs() {
    let (done, finished) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let splice = splice().await;
            let id = GuestLink::mint().unwrap().id().text();
            let host_url = format!("ws://{}/g/{id}?side=host", splice.local_addr());
            let guest_url = format!("ws://{}/g/{id}?side=guest", splice.local_addr());
            let (mut host, _) = connect_async(&host_url).await.expect("host");
            let (mut silent_guest, _) = connect_async(&guest_url).await.expect("guest");

            // Exchange one frame so both sides are definitely paired in `splice::run()` before
            // pausing the clock; after this `silent_guest` is never polled again.
            silent_guest
                .send(Message::Binary(vec![0x01].into()))
                .await
                .expect("initial send");
            let initial = tokio::time::timeout(Duration::from_secs(5), async {
                while let Some(Ok(msg)) = host.next().await {
                    if let Message::Binary(bytes) = msg {
                        return Some(bytes.to_vec());
                    }
                }
                None
            })
            .await
            .expect("initial frame in time");
            assert_eq!(initial, Some(vec![0x01]));

            // Advance virtual time past the ping interval (5s) + pong wait (5s); the silent guest
            // never reads or answers the relay's Ping, while the host actively reads.
            let host_closed = tokio::spawn(async move {
                while let Some(msg) = host.next().await {
                    if matches!(msg, Ok(Message::Close(_)) | Err(_)) {
                        return true;
                    }
                }
                true
            });
            tokio::time::pause();
            for _ in 0..12 {
                tokio::time::advance(Duration::from_secs(1)).await;
                tokio::task::yield_now().await;
            }
            tokio::time::resume();
            assert!(
                tokio::time::timeout(Duration::from_secs(5), host_closed)
                    .await
                    .expect("host closed in time")
                    .expect("task"),
                "host did not close when silent guest timed out"
            );
            drop(silent_guest);

            // The dead slot is now freed: a reconnecting host and guest pair cleanly.
            let (mut host2, _) = connect_async(&host_url).await.expect("host2");
            let (mut guest2, _) = connect_async(&guest_url).await.expect("guest2");
            guest2
                .send(Message::Binary(vec![0x42].into()))
                .await
                .expect("send");
            let received = tokio::time::timeout(Duration::from_secs(5), async {
                while let Some(Ok(msg)) = host2.next().await {
                    if let Message::Binary(bytes) = msg {
                        return Some(bytes.to_vec());
                    }
                }
                None
            })
            .await
            .expect("received in time");
            assert_eq!(received, Some(vec![0x42]));
        });
        let _ = done.send(());
    });
    finished
        .recv_timeout(Duration::from_secs(30))
        .expect("liveness test finished");
}

/// Static assets negotiate Gzip compression via `Accept-Encoding` (with `Vary: Accept-Encoding`
/// and `q=0` identity fallback) and reuse HTTP/1.1 keep-alive connections across multiple GETs
/// while preserving all security headers.
#[tokio::test]
async fn static_assets_negotiate_gzip_and_reuse_http_keep_alive() {
    let splice = splice().await;
    let landing = page(&splice).await;
    let html = String::from_utf8(landing.body).unwrap();
    let version_prefix = html
        .split("<script type=\"module\" src=\"")
        .nth(1)
        .and_then(|rest| rest.split("/guest.js\"").next())
        .expect("versioned asset prefix");
    let guest_path = format!("{version_prefix}/guest.js");
    let css_path = format!("{version_prefix}/guest.css");

    let mut stream = TcpStream::connect(splice.local_addr()).await.unwrap();

    async fn read_http(stream: &mut TcpStream) -> Response {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let header_end = loop {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
            let n = stream.read(&mut chunk).await.unwrap();
            assert!(n > 0, "unexpected EOF while reading keep-alive headers");
            buf.extend_from_slice(&chunk[..n]);
        };
        let head = std::str::from_utf8(&buf[..header_end - 4]).unwrap();
        let mut lines = head.split("\r\n");
        let status = lines
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse::<u16>()
            .unwrap();
        let headers: Vec<(String, String)> = lines
            .map(|line| {
                let (k, v) = line.split_once(':').unwrap();
                (k.trim().to_ascii_lowercase(), v.trim().to_string())
            })
            .collect();
        let content_len: usize = headers
            .iter()
            .find(|(k, _)| k == "content-length")
            .unwrap()
            .1
            .parse()
            .unwrap();
        let mut body = buf[header_end..].to_vec();
        while body.len() < content_len {
            let n = stream.read(&mut chunk).await.unwrap();
            assert!(n > 0, "unexpected EOF while reading keep-alive body");
            body.extend_from_slice(&chunk[..n]);
        }
        body.truncate(content_len);
        Response {
            status,
            headers,
            body,
        }
    }

    // Request 1: uncompressed baseline on keep-alive connection (q=0 rejects gzip).
    let req1 = format!(
        "GET {guest_path} HTTP/1.1\r\nHost: 127.0.0.1\r\nAccept-Encoding: gzip;q=0\r\nConnection: keep-alive\r\n\r\n"
    );
    stream.write_all(req1.as_bytes()).await.unwrap();
    let res1 = read_http(&mut stream).await;
    assert_eq!(res1.status, 200);
    assert_eq!(res1.header("content-encoding"), None);
    assert_eq!(res1.header("vary"), Some("Accept-Encoding"));
    assert_eq!(res1.header("connection"), Some("keep-alive"));
    assert_eq!(res1.header("x-content-type-options"), Some("nosniff"));

    // Request 2 on the SAME TCP connection: gzip-compressed guest.js.
    let req2 = format!(
        "GET {guest_path} HTTP/1.1\r\nHost: 127.0.0.1\r\nAccept-Encoding: gzip, br\r\nConnection: keep-alive\r\n\r\n"
    );
    stream.write_all(req2.as_bytes()).await.unwrap();
    let res2 = read_http(&mut stream).await;
    assert_eq!(res2.status, 200);
    assert_eq!(res2.header("content-encoding"), Some("gzip"));
    assert_eq!(res2.header("vary"), Some("Accept-Encoding"));
    assert_eq!(res2.header("connection"), Some("keep-alive"));
    assert_eq!(res2.header("x-content-type-options"), Some("nosniff"));
    assert!(
        res2.body.len() < res1.body.len(),
        "gzip ({}) should be smaller than raw ({})",
        res2.body.len(),
        res1.body.len()
    );
    assert_eq!(&res2.body[..2], &[0x1f, 0x8b], "valid gzip header");

    // Request 3 on the SAME TCP connection with Connection: close.
    let req3 = format!(
        "GET {css_path} HTTP/1.1\r\nHost: 127.0.0.1\r\nAccept-Encoding: gzip\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(req3.as_bytes()).await.unwrap();
    let res3 = read_http(&mut stream).await;
    assert_eq!(res3.status, 200);
    assert_eq!(res3.header("content-encoding"), Some("gzip"));
    assert_eq!(res3.header("connection"), Some("close"));
    let mut eof = [0u8; 8];
    assert_eq!(stream.read(&mut eof).await.unwrap(), 0, "connection closed");
}
