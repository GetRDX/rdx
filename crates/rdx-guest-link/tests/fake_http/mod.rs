//! A billing function on 127.0.0.1 for the tests: it answers each JSON request as the test
//! says and keeps what it was sent. It runs on a thread and a runtime of its own, so a test's
//! paused clock does not reach it.
//!
//! Each test binary that includes this module uses part of it, so the parts another binary
//! uses read as dead in this one.
#![allow(dead_code)]

use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    sync::{mpsc, Arc, Mutex},
    thread,
    time::Duration,
};

use serde_json::Value;

/// What one request carried.
#[derive(Debug, Clone)]
pub struct Seen {
    pub authorization: Option<String>,
    pub body: Value,
}

/// How the function answers one request.
pub enum Reply {
    /// A status, the headers besides the length, and a body.
    Status(u16, Vec<(String, String)>, Vec<u8>),
    /// Reads the request and never answers, as a function that hangs.
    Silent,
}

pub fn json(status: u16, body: Value) -> Reply {
    text(status, &body.to_string())
}

pub fn text(status: u16, body: &str) -> Reply {
    let kind = ("content-type".to_owned(), "application/json".to_owned());
    Reply::Status(status, vec![kind], body.as_bytes().to_vec())
}

pub type Answer = Arc<dyn Fn(&Value) -> Reply + Send + Sync>;

pub struct FakeHttp {
    pub address: SocketAddr,
    seen: Arc<Mutex<mpsc::Receiver<Seen>>>,
}

impl FakeHttp {
    pub fn start(answer: Answer) -> Self {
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
            seen: Arc::new(Mutex::new(seen)),
        }
    }

    pub fn url(&self) -> String {
        format!("http://{}/fn", self.address)
    }

    /// The next request, within `wait`, for a test that runs on no runtime.
    pub fn next(&self, wait: Duration) -> Option<Seen> {
        self.seen.lock().expect("requests").recv_timeout(wait).ok()
    }

    /// The next request, within `wait` of real time, without holding up the test's runtime.
    /// It is waited for on a blocking thread and not on the runtime's clock, so it also comes
    /// on a paused clock that only the test moves.
    pub async fn arrives(&self, wait: Duration) -> Option<Seen> {
        let seen = Arc::clone(&self.seen);
        tokio::task::spawn_blocking(move || seen.lock().expect("requests").recv_timeout(wait).ok())
            .await
            .expect("the wait")
    }

    /// Every request already in.
    pub fn drain(&self) -> Vec<Seen> {
        self.seen.lock().expect("requests").try_iter().collect()
    }
}

fn serve(stream: TcpStream, answer: &Answer, sent: &mpsc::Sender<Seen>) {
    let mut reader = BufReader::new(stream.try_clone().expect("clone"));
    let mut writer = stream;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let mut length = 0;
        let mut authorization = None;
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
            let value = value.trim();
            if name.eq_ignore_ascii_case("content-length") {
                length = value.parse().unwrap_or(0);
            }
            if name.eq_ignore_ascii_case("authorization") {
                authorization = Some(value.to_owned());
            }
        }
        let mut body = vec![0; length];
        if reader.read_exact(&mut body).is_err() {
            return;
        }
        let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        // Kept before it is answered, so a test sees a request its answer holds back.
        let _ = sent.send(Seen {
            authorization,
            body: body.clone(),
        });
        let reply = answer(&body);
        match reply {
            Reply::Silent => {
                // Holds the connection open until the client goes.
                let _ = reader.read_line(&mut String::new());
                return;
            }
            Reply::Status(status, headers, bytes) => {
                let mut head = format!("HTTP/1.1 {status} X\r\n");
                for (name, value) in headers {
                    head.push_str(&format!("{name}: {value}\r\n"));
                }
                head.push_str(&format!("content-length: {}\r\n\r\n", bytes.len()));
                if writer.write_all(head.as_bytes()).is_err() || writer.write_all(&bytes).is_err() {
                    return;
                }
            }
        }
    }
}
