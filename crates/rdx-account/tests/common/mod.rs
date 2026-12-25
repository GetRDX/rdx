//! The account service on 127.0.0.1 for the tests: it answers each request as the test says
//! and keeps what it was sent, its path and the headers the service reads among them. It
//! runs on threads of its own. Also an app plan signer of the tests' own, which writes the
//! format from `docs/app-plans.md` and not through the crate.
//!
//! Each test binary that includes this module uses part of it.
#![allow(dead_code)]

use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    path::PathBuf,
    sync::{mpsc, Arc, Mutex},
    thread,
    time::{Duration, SystemTime},
};

use ed25519_dalek::{Signer, SigningKey};
use rdx_account::{Account, Service};
use serde_json::{json, Value};

pub const ANON: &str = "sb_publishable_test-key-0123456789";
pub const EMAIL: &str = "owner@example.com";
pub const USER: &str = "00112233-4455-6677-8899-aabbccddeeff";
pub const HOLDER: [u8; 16] = [
    0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff,
];
pub const SEED: [u8; 32] = [0x07; 32];

/// What one request carried.
#[derive(Debug, Clone)]
pub struct Seen {
    pub method: String,
    pub target: String,
    pub apikey: Option<String>,
    pub authorization: Option<String>,
    pub user_agent: Option<String>,
    pub body: Value,
}

pub struct Reply {
    pub status: u16,
    pub kind: &'static str,
    pub bytes: Vec<u8>,
}

pub fn json_reply(status: u16, body: Value) -> Reply {
    Reply {
        status,
        kind: "application/json",
        bytes: body.to_string().into_bytes(),
    }
}

pub fn plan_reply(bytes: Vec<u8>) -> Reply {
    Reply {
        status: 200,
        kind: "application/octet-stream",
        bytes,
    }
}

pub type Answer = Arc<dyn Fn(&Seen) -> Reply + Send + Sync>;

pub struct FakeService {
    pub address: SocketAddr,
    seen: Mutex<mpsc::Receiver<Seen>>,
}

impl FakeService {
    pub fn start(answer: impl Fn(&Seen) -> Reply + Send + Sync + 'static) -> Self {
        let answer: Answer = Arc::new(answer);
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind");
        let address = listener.local_addr().expect("address");
        let (sent, seen) = mpsc::channel();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { break };
                let answer = Arc::clone(&answer);
                let sent = sent.clone();
                thread::spawn(move || serve(stream, &answer, &sent));
            }
        });
        Self {
            address,
            seen: Mutex::new(seen),
        }
    }

    pub fn url(&self) -> String {
        format!("http://{}", self.address)
    }

    /// Every request already in, in the order they came.
    pub fn drain(&self) -> Vec<Seen> {
        self.seen.lock().expect("requests").try_iter().collect()
    }
}

/// An account in `dir` of the service at `url`, which checks plans with the key of [`SEED`].
pub fn account(dir: PathBuf, url: &str) -> Account {
    let service = Service::new(url, ANON).expect("a loopback service");
    let key = SigningKey::from_bytes(&SEED).verifying_key();
    Account::new(dir, service, key)
}

/// The session the service gives for a right code: an hour, unless `expires_in` says.
pub fn session(access: &str, refresh: &str, expires_in: u64) -> Value {
    json!({
        "access_token": access,
        "token_type": "bearer",
        "expires_in": expires_in,
        "refresh_token": refresh,
        "user": { "id": USER, "email": EMAIL },
    })
}

/// An app plan in the layout the spec gives, signed with `seed`.
pub fn app_plan(seed: &[u8; 32], channel: u8, tier: u8, end: u64, holder: &[u8; 16]) -> Vec<u8> {
    let mut body = b"RDX-APP-PLAN/1\0".to_vec();
    body.push(channel);
    body.push(tier);
    body.extend_from_slice(&end.to_be_bytes());
    body.extend_from_slice(holder);
    let signature = SigningKey::from_bytes(seed).sign(&body);
    body.extend_from_slice(&signature.to_bytes());
    body
}

/// The channel byte of this build's plans.
pub fn channel() -> u8 {
    match rdx_protocol::CHANNEL {
        "development" => 1,
        _ => 2,
    }
}

pub fn unix(time: SystemTime) -> u64 {
    time.duration_since(SystemTime::UNIX_EPOCH)
        .expect("after 1970")
        .as_secs()
}

/// A plan of this build's channel for the signed-in account, ending `life` after `now`.
pub fn plan_for(now: SystemTime, life: Duration, tier: u8) -> Vec<u8> {
    app_plan(&SEED, channel(), tier, unix(now + life), &HOLDER)
}

fn serve(stream: TcpStream, answer: &Answer, sent: &mpsc::Sender<Seen>) {
    let mut reader = BufReader::new(stream.try_clone().expect("clone"));
    let mut writer = stream;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let mut words = line.split_whitespace();
        let method = words.next().unwrap_or_default().to_owned();
        let target = words.next().unwrap_or_default().to_owned();
        let (mut length, mut apikey, mut authorization, mut user_agent) = (0, None, None, None);
        loop {
            let mut header = String::new();
            if reader.read_line(&mut header).unwrap_or(0) == 0 {
                return;
            }
            let header = header.trim_end();
            if header.is_empty() {
                break;
            }
            let (name, value) = header.split_once(':').unwrap_or((header, ""));
            let value = value.trim().to_owned();
            match name.to_ascii_lowercase().as_str() {
                "content-length" => length = value.parse().unwrap_or(0),
                "apikey" => apikey = Some(value),
                "authorization" => authorization = Some(value),
                "user-agent" => user_agent = Some(value),
                _ => {}
            }
        }
        let mut body = vec![0; length];
        if reader.read_exact(&mut body).is_err() {
            return;
        }
        let seen = Seen {
            method,
            target,
            apikey,
            authorization,
            user_agent,
            body: serde_json::from_slice(&body).unwrap_or(Value::Null),
        };
        let reply = answer(&seen);
        let _ = sent.send(seen);
        let head = format!(
            "HTTP/1.1 {} X\r\ncontent-type: {}\r\ncontent-length: {}\r\n\r\n",
            reply.status,
            reply.kind,
            reply.bytes.len()
        );
        if writer.write_all(head.as_bytes()).is_err() || writer.write_all(&reply.bytes).is_err() {
            return;
        }
    }
}
