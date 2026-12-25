//! A Web Connect session in a real browser, on one machine (`docs/web-connect.md`): a relay with
//! a test grant key, a host standing by with a stand-in screen, and a small server that plays
//! the site's part (the session page, the guest page's files from `site/public/web/`, and a grant
//! for the page's browser key, signed with the test key). It prints the page's address and what
//! the host says, and every pointer and key the browser sends.
//!
//!   scripts/site/web_assets.sh
//!   cargo run -p rdx-guest-link --example web_connect_probe -- site/public/web [password]
//!
//! With a password, the host has that connection password and the page asks for it, and every
//! try the host counts is printed.
//!
//! Nothing here reaches the account service or a real relay.

use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use ed25519_dalek::{Signer, SigningKey};
use rdx_guest::web_keypair;
use rdx_guest_link::{
    register_web_password, system_clock, ButtonPointer, DesktopFault, GuestService, Motion,
    Picture, Pointer, ServiceConfig, SharedDesktop, Splice, WebConfig, WebPasswordFile,
    WebPasswordState, WebPasswords, WebTry, Wheel,
};
use rdx_input::{KeyTransition, PhysicalKey};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

const HOLDER: [u8; 16] = [0x11; 16];
const HOST: [u8; 16] = [0x22; 16];
const HOST_TEXT: &str = "22222222-2222-2222-2222-222222222222";
const SIDE: u16 = 64;

fn signer() -> SigningKey {
    SigningKey::from_bytes(&[7; 32])
}

fn channel() -> u8 {
    if rdx_protocol::CHANNEL == "development" {
        1
    } else {
        2
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_secs()
}

fn signed(mut body: Vec<u8>) -> Vec<u8> {
    let signature = signer().sign(&body);
    body.extend_from_slice(&signature.to_bytes());
    body
}

fn seat() -> String {
    let mut body = b"RDX-WEB-SEAT/1\0\0".to_vec();
    body.push(channel());
    body.extend_from_slice(&HOLDER);
    body.extend_from_slice(&HOST);
    body.extend_from_slice(&(unix_now() + 600).to_be_bytes());
    URL_SAFE_NO_PAD.encode(signed(body))
}

fn grant(host_key: &[u8; 32], browser_key: &[u8; 32]) -> Vec<u8> {
    let mut id = [0u8; 16];
    getrandom::getrandom(&mut id).expect("random source");
    let mut body = b"RDX-WEB-GRANT/1\0".to_vec();
    body.push(channel());
    body.push(1);
    body.extend_from_slice(&HOLDER);
    body.extend_from_slice(&HOST);
    body.extend_from_slice(host_key);
    body.extend_from_slice(browser_key);
    body.extend_from_slice(&id);
    body.extend_from_slice(&(unix_now() + 60).to_be_bytes());
    body.extend_from_slice(&3600u32.to_be_bytes());
    signed(body)
}

/// Four coloured bands, so a drawn picture can be told from a blank canvas, and every pointer,
/// movement and wheel step, with the buttons as their bits (1 primary, 2 secondary, 4 middle),
/// and every key.
struct Bands;

impl SharedDesktop for Bands {
    fn begin(&mut self) -> Result<(), DesktopFault> {
        println!("desktop: begin");
        Ok(())
    }

    fn picture(&mut self) -> Result<Option<Picture>, DesktopFault> {
        let colours: [[u8; 4]; 4] = [
            [220, 40, 40, 255],
            [40, 200, 40, 255],
            [40, 40, 220, 255],
            [230, 230, 40, 255],
        ];
        let side = usize::from(SIDE);
        let mut rgba = Vec::with_capacity(side * side * 4);
        for y in 0..side {
            for _ in 0..side {
                rgba.extend_from_slice(&colours[y * 4 / side]);
            }
        }
        Ok(Some(Picture {
            width: SIDE,
            height: SIDE,
            rgba,
        }))
    }

    fn point(&mut self, pointer: Pointer, size: (u16, u16)) -> Result<(), DesktopFault> {
        println!(
            "desktop: pointer {} {} {} of {}x{}",
            pointer.x,
            pointer.y,
            if pointer.down { "down" } else { "up" },
            size.0,
            size.1
        );
        Ok(())
    }

    fn end(&mut self) {
        println!("desktop: end");
    }

    fn applies_keys(&self) -> bool {
        true
    }

    fn key(&mut self, key: PhysicalKey, transition: KeyTransition) -> Result<(), DesktopFault> {
        let transition = match transition {
            KeyTransition::Down => "down",
            KeyTransition::Up => "up",
            KeyTransition::Repeat => "repeat",
        };
        println!("desktop: key 0x{:02x} {transition}", key.usage());
        Ok(())
    }

    fn applies_pointer(&self) -> bool {
        true
    }

    fn pointer(&mut self, pointer: ButtonPointer, size: (u16, u16)) -> Result<(), DesktopFault> {
        println!(
            "desktop: pointer {} {} buttons {} of {}x{}",
            pointer.x,
            pointer.y,
            pointer.buttons.bits(),
            size.0,
            size.1
        );
        Ok(())
    }

    fn motion(&mut self, motion: Motion) -> Result<(), DesktopFault> {
        println!(
            "desktop: motion {} {} buttons {}",
            motion.dx(),
            motion.dy(),
            motion.buttons().bits()
        );
        Ok(())
    }

    fn wheel(&mut self, wheel: Wheel) -> Result<(), DesktopFault> {
        println!("desktop: wheel {} {}", wheel.dx(), wheel.dy());
        Ok(())
    }
}

/// A password kept in memory, whose tries are printed.
struct Probed {
    setup: Vec<u8>,
    record: Vec<u8>,
}

impl WebPasswords for Probed {
    fn current(&self) -> WebPasswordState {
        WebPasswordFile::from_bytes(&self.setup, &self.record)
            .map_or(WebPasswordState::Unreadable, |file| {
                WebPasswordState::Set(Box::new(file))
            })
    }
    fn begin(&self, _: SystemTime) -> WebTry {
        println!("password: a try counted");
        WebTry::Counted
    }
    fn failed(&self, _: SystemTime) {
        println!("password: wrong");
    }
    fn succeeded(&self) {
        println!("password: right");
    }
}

fn page(relay: SocketAddr, version: &str, password: bool) -> String {
    let v = format!("/web/{version}");
    let password = u8::from(password);
    format!(
        "<!DOCTYPE html>\n<html lang=\"en\" data-web-host=\"{HOST_TEXT}\" data-web-relay=\"{relay}\" data-web-grant=\"/grant\" data-web-password=\"{password}\">\n<head>\n<meta charset=\"utf-8\">\n<title>RDX Web Connect</title>\n<link rel=\"stylesheet\" href=\"{v}/guest.css\">\n</head>\n<body>\n<canvas id=\"c\" width=\"2\" height=\"2\"></canvas>\n<p id=\"m\"></p>\n<script type=\"module\" src=\"{v}/guest.js\"></script>\n</body>\n</html>\n"
    )
}

async fn respond(stream: &mut TcpStream, status: &str, kind: &str, body: &[u8]) {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes()).await;
    let _ = stream.write_all(body).await;
}

fn content_type(path: &Path) -> &'static str {
    match path.extension().and_then(|ext| ext.to_str()) {
        Some("js") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("wasm") => "application/wasm",
        _ => "application/octet-stream",
    }
}

/// The site's part, for one request.
async fn serve(
    mut stream: TcpStream,
    assets: Arc<PathBuf>,
    relay: SocketAddr,
    version: Arc<String>,
    host_key: [u8; 32],
    password: bool,
) {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        let Ok(read) = stream.read(&mut chunk).await else {
            return;
        };
        if read == 0 {
            return;
        }
        buf.extend_from_slice(&chunk[..read]);
        if let Some(at) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break at + 4;
        }
        if buf.len() > 65536 {
            return;
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let mut words = head.split_whitespace();
    let (method, path) = (words.next().unwrap_or(""), words.next().unwrap_or(""));
    let length = head
        .lines()
        .find_map(|line| {
            line.to_ascii_lowercase()
                .strip_prefix("content-length:")
                .map(|v| v.trim().parse::<usize>().unwrap_or(0))
        })
        .unwrap_or(0);
    while buf.len() < head_end + length {
        let Ok(read) = stream.read(&mut chunk).await else {
            return;
        };
        if read == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..read]);
    }
    let body = &buf[head_end..];
    match (method, path) {
        ("GET", "/") => {
            respond(
                &mut stream,
                "200 OK",
                "text/html; charset=utf-8",
                page(relay, &version, password).as_bytes(),
            )
            .await
        }
        ("POST", "/grant") => {
            let asked: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
            let key = asked["browser_key"]
                .as_str()
                .and_then(|text| URL_SAFE_NO_PAD.decode(text).ok());
            let Some(key) = key.and_then(|key| <[u8; 32]>::try_from(key).ok()) else {
                println!("site: a grant request without a key");
                return respond(
                    &mut stream,
                    "400 Bad Request",
                    "application/json",
                    br#"{"error":"bad_request"}"#,
                )
                .await;
            };
            println!(
                "site: grant for host {}",
                asked["host"].as_str().unwrap_or("?")
            );
            let answer = serde_json::json!({
                "grant": URL_SAFE_NO_PAD.encode(grant(&host_key, &key)),
                "host_key": URL_SAFE_NO_PAD.encode(host_key),
            });
            respond(
                &mut stream,
                "200 OK",
                "application/json",
                answer.to_string().as_bytes(),
            )
            .await;
        }
        ("GET", path) if path.starts_with("/web/") => {
            let relative = &path["/web/".len()..];
            let is_safe = !relative.contains("..")
                && relative
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(&b));
            let file = assets.join(relative);
            match (is_safe, std::fs::read(&file)) {
                (true, Ok(bytes)) => {
                    respond(&mut stream, "200 OK", content_type(&file), &bytes).await
                }
                _ => respond(&mut stream, "404 Not Found", "text/plain", b"not found").await,
            }
        }
        _ => respond(&mut stream, "404 Not Found", "text/plain", b"not found").await,
    }
}

#[tokio::main]
async fn main() {
    let assets = PathBuf::from(
        std::env::args()
            .nth(1)
            .expect("usage: web_connect_probe <site/public/web>"),
    );
    let current: serde_json::Value =
        serde_json::from_slice(&std::fs::read(assets.join("current.json")).expect("current.json"))
            .expect("json");
    let version = Arc::new(current["version"].as_str().expect("a version").to_owned());
    let password = std::env::args().nth(2).map(|typed| {
        let (setup, record) = register_web_password(typed.as_bytes())
            .expect("a password of 8 to 256 bytes")
            .to_bytes();
        Arc::new(Probed {
            setup: setup.to_vec(),
            record,
        })
    });
    let has_password = password.is_some();

    let splice = Splice::bind_web(
        SocketAddr::from(([127, 0, 0, 1], 0)),
        None,
        signer().verifying_key(),
    )
    .await
    .expect("bind the relay");
    let relay = splice.local_addr();
    let config = ServiceConfig {
        plan_key: SigningKey::from_bytes(&[9; 32]).verifying_key(),
        clock: system_clock(),
        owner_session: Arc::new(|| false),
        host_name: String::new(),
    };
    let (service, _links) = GuestService::start(config, Box::new(Bands)).expect("start the host");
    let (host_private, host_public) = web_keypair().expect("a key");
    let web = WebConfig {
        relay: format!("ws://{relay}"),
        holder: HOLDER,
        host_id: HOST,
        host_private,
        grant_key: signer().verifying_key(),
        seat: Arc::new(|| Some(seat())),
        enabled: Arc::new(|| true),
        sound: Arc::new(|| false),
        password: match password {
            Some(password) => password,
            None => rdx_guest_link::no_password(),
        },
    };
    let (_handle, events) = service.serve_web(web).expect("a standby");
    std::thread::spawn(move || {
        while let Ok(event) = events.recv() {
            println!("host: {event:?}");
        }
    });

    let site = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .expect("bind the site");
    println!("page: http://{}/", site.local_addr().expect("address"));
    let assets = Arc::new(assets);
    loop {
        let Ok((stream, _)) = site.accept().await else {
            continue;
        };
        tokio::spawn(serve(
            stream,
            Arc::clone(&assets),
            relay,
            Arc::clone(&version),
            host_public,
            has_password,
        ));
        tokio::time::sleep(Duration::from_millis(0)).await;
    }
}
