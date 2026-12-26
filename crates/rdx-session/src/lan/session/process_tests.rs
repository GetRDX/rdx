use super::*;
use crate::lan::{
    ExperimentalStoreChannel, LanIngress, LanIngressError, PairingCode, SavedPairingState,
    StoreError,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    io::{BufRead, Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{net::TcpListener, sync::mpsc, task::JoinSet};

fn event(value: Value) {
    static OUTPUT: Mutex<()> = Mutex::new(());
    let _guard = OUTPUT.lock().unwrap();
    println!("RDX_SESSION {value}");
    std::io::stdout().flush().unwrap();
}
fn digest(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}
fn error(op: &str, code: &str) {
    event(json!({"event":"error","op":op,"code":code}));
}
fn session_error(error: Error) -> &'static str {
    match error {
        Error::DaemonUnavailable => "daemon_unavailable",
        Error::Unauthorized => "unauthorized",
        Error::TargetMismatch => "target_mismatch",
        Error::InvalidProtocol => "invalid_protocol",
        Error::Io => "io",
        Error::ConnectionTimeout => "connection_timeout",
        Error::IdentityTimeout => "identity_timeout",
        Error::HandshakeTimeout => "handshake_timeout",
        Error::Timeout => "timeout",
        Error::Closed => "closed",
        Error::LimitExceeded => "limit_exceeded",
        Error::Busy => "busy",
        Error::NotPermitted => "not_permitted",
        Error::DirectUnavailable => "direct_unavailable",
        Error::PairingNotAccepted => "pairing_not_accepted",
    }
}
fn store_error(error: StoreError) -> &'static str {
    match error {
        StoreError::Unsupported => "storage_unsupported",
        StoreError::UnsafePath => "storage_unsafe_path",
        StoreError::Corrupt => "storage_corrupt",
        StoreError::Io => "storage_io",
        StoreError::Timeout => "storage_timeout",
        StoreError::Busy => "storage_busy",
        StoreError::Exhausted => "storage_exhausted",
        StoreError::Rejected => "storage_rejected",
    }
}
fn exchange_error(error: crate::lan::ExchangeError) -> &'static str {
    use crate::lan::ExchangeError::*;
    match error {
        InvalidCode => "exchange_invalid_code",
        Authentication => "exchange_authentication",
        PeerMismatch => "exchange_peer_mismatch",
        Protocol => "exchange_protocol",
        // The driver's classes are older than `Declined`: a channel the host closed is a
        // transport failure to it.
        Transport | Declined | ConnectRefused | Tls => "exchange_transport",
        Timeout | ConnectTimeout => "exchange_timeout",
        Expired => "exchange_expired",
        Exhausted => "exchange_exhausted",
        Consumed => "exchange_consumed",
        Busy => "exchange_busy",
        Crypto => "exchange_crypto",
        Storage(error) => store_error(error),
    }
}
fn until(command: &Value) -> Instant {
    let ms = command["timeout_ms"].as_u64().unwrap_or(5000);
    assert!((1..=15000).contains(&ms));
    Instant::now() + Duration::from_millis(ms)
}
fn document(root: &Path, role: &str) -> Value {
    let file = std::fs::File::open(root.join(if role == "host" {
        "inbound.json"
    } else {
        "outbound.json"
    }))
    .unwrap();
    let mut bytes = Vec::new();
    file.take(1024 * 1024 + 1).read_to_end(&mut bytes).unwrap();
    assert!(bytes.len() <= 1024 * 1024);
    serde_json::from_slice(&bytes).unwrap()
}
fn revocation(root: &Path, role: &str, command: &Value) -> ([u8; 44], u64) {
    let value = document(root, role);
    let peers = value["peers"].as_array().unwrap();
    assert_eq!(peers.len(), 1);
    let key = serde_json::from_value::<Vec<u8>>(peers[0]["key"].clone())
        .unwrap()
        .try_into()
        .unwrap();
    let generation = command["expected_generation"]
        .as_u64()
        .unwrap_or_else(|| peers[0]["generation"].as_u64().unwrap());
    (key, generation)
}
struct Sessions {
    active: Option<Session>,
    created: u64,
}
impl Sessions {
    fn new() -> Self {
        Self {
            active: None,
            created: 0,
        }
    }
    fn connected(&mut self, session: Session) {
        let PeerIdentity::Lan(peer) = session.peer_identity() else {
            panic!("expected LAN identity");
        };
        self.created += 1;
        event(
            json!({"event":"connected","peer_kind":"lan","peer_digest":digest(peer.as_bytes()),"sessions_created":self.created}),
        );
        self.active = Some(session);
    }
    async fn command(
        &mut self,
        command: &Value,
        root: &Path,
        role: &str,
        pending: bool,
        owner: bool,
    ) -> bool {
        let op = command["op"].as_str().unwrap();
        match op {
            "send" => {
                let kind = command["kind"].as_str().unwrap();
                let sequence = command["sequence"].as_u64().unwrap();
                let payload = format!("synthetic-{sequence}");
                let signal = match kind {
                    "offer" => crate::Signal::Offer { sdp: payload },
                    "answer" => crate::Signal::Answer { sdp: payload },
                    "ice" => crate::Signal::Ice {
                        mid: "synthetic".into(),
                        mline: 0,
                        candidate: payload,
                    },
                    "clipboard" => crate::Signal::Clipboard {
                        message: crate::clipboard::ClipboardMessage::Chunk {
                            id: format!("{sequence:032x}").try_into().unwrap(),
                            offset: 0,
                            bytes: payload.into_bytes(),
                        },
                    },
                    _ => panic!("unknown synthetic signal"),
                };
                let result = match &mut self.active {
                    Some(s) => match signal {
                        crate::Signal::Clipboard { message } => {
                            match s.enqueue_clipboard(message) {
                                Ok(Some(receipt)) => receipt.complete().await,
                                Ok(None) => Err(Error::Busy),
                                Err(e) => Err(e),
                            }
                        }
                        signal => s.send(signal).await,
                    },
                    None => Err(Error::Closed),
                };
                match result {
                    Ok(()) => event(json!({"event":"sent","kind":kind,"sequence":sequence})),
                    Err(e) => error(op, session_error(e)),
                }
            }
            "receive" => {
                let ms = command["timeout_ms"].as_u64().unwrap_or(1000);
                assert!((1..=5000).contains(&ms));
                let result = match &mut self.active {
                    Some(s) => s.receive(Duration::from_millis(ms)).await,
                    None => Err(Error::Closed),
                };
                match result {
                    Ok(Some(signal)) => {
                        let (kind, payload) = match signal {
                            crate::Signal::Offer { sdp } => ("offer", sdp),
                            crate::Signal::Answer { sdp } => ("answer", sdp),
                            crate::Signal::Ice { candidate, .. } => ("ice", candidate),
                            crate::Signal::Clipboard {
                                message: crate::clipboard::ClipboardMessage::Chunk { bytes, .. },
                            } => ("clipboard", String::from_utf8(bytes).unwrap()),
                            _ => panic!("unexpected synthetic signal"),
                        };
                        let sequence: u64 =
                            payload.strip_prefix("synthetic-").unwrap().parse().unwrap();
                        event(json!({"event":"received","kind":kind,"sequence":sequence}));
                    }
                    Ok(None) => event(json!({"event":"idle"})),
                    Err(e) => {
                        if let Some(mut session) = self.active.take() {
                            session.close().await.unwrap();
                        }
                        error(op, session_error(e));
                    }
                }
            }
            "close" => {
                if let Some(mut session) = self.active.take() {
                    session.close().await.unwrap();
                }
                event(json!({"event":"closed"}));
            }
            "inspect" => {
                let value = document(root, role);
                event(
                    json!({"event":"inspected","sessions_created":self.created,"has_session":self.active.is_some(),"has_pending":pending,"owner_present":owner,"debit_count":value["debits"].as_array().map_or(0,Vec::len),"generations":value["peers"].as_array().unwrap().iter().map(|p|p["generation"].clone()).collect::<Vec<_>>()}),
                );
            }
            _ => return false,
        }
        true
    }
}
fn snapshot(active: bool) -> HostStatus {
    HostStatus {
        availability: Default::default(),
        listener: "listening".into(),
        screen_capture: "unverified".into(),
        accessibility: "unverified".into(),
        desktop: "unverified".into(),
        occupancy: if active { "active" } else { "idle" }.into(),
    }
}
async fn host_role(root: PathBuf, mut commands: mpsc::Receiver<Value>) {
    let opened = ExperimentalLanHost::open(
        root.clone(),
        ExperimentalStoreChannel::Development,
        Instant::now() + Duration::from_secs(5),
    )
    .await;
    let mut host = match opened {
        Ok(h) => Some(Arc::new(h)),
        Err(e) => {
            error("open", store_error(e));
            return;
        }
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let instance: HostInstance = std::env::var("RDX_SESSION_INSTANCE")
        .unwrap_or_else(|_| "a".repeat(64))
        .parse()
        .unwrap();
    event(
        json!({"event":"ready","role":"host","pairing_port":port,"session_port":port,"key_digest":digest(host.as_ref().unwrap().public_key())}),
    );
    let mut accepting = JoinSet::new();
    let mut pending: Option<crate::PendingRequest> = None;
    let mut sessions = Sessions::new();
    let mut unpaired = crate::lan::timing::UnpairedAvailability::default();
    loop {
        tokio::select! {
            accepted = listener.accept(), if host.is_some() && accepting.len() < 4 => {
                let (socket,_) = accepted.unwrap(); let host = host.as_ref().unwrap().clone(); let instance = instance.clone();
                accepting.spawn(async move { host.ingress(socket,&instance,Instant::now()+Duration::from_secs(15)).await });
            },
            Some(result) = accepting.join_next(), if !accepting.is_empty() => {
                match result {
                    Ok(Ok(LanIngress::Timing(request))) => {let held=sessions.active.is_some(); let answer=unpaired.answer(&snapshot(held),held); let _=request.respond(instance.clone(),answer).await;},
                    Ok(Ok(LanIngress::PairingHandled(_))) => {},
                    Ok(Ok(LanIngress::AuthenticatedIntent(AuthenticatedIntent::Status(request)))) => {
                        match request.status(snapshot(sessions.active.is_some())).await {
                            Ok(()) => event(json!({"event":"status_served","sessions_created":sessions.created})), Err(e) => error("status",session_error(e)),
                        }
                    },
                    Ok(Ok(LanIngress::AuthenticatedIntent(AuthenticatedIntent::Desktop(request)))) => {
                        if pending.is_some() || sessions.active.is_some() { if let Err(e) = request.busy().await { error("busy",session_error(e)); } }
                        else { pending = Some(request); event(json!({"event":"pending","operation":"desktop"})); }
                    },
                    Ok(Err(LanIngressError::Pairing(e))) => error("pair_accept",exchange_error(e)),
                    Ok(Err(LanIngressError::Session(e))) => error("admit",session_error(e)),
                    Err(_) => {},
                }
            },
            command = commands.recv() => {
                let Some(command) = command else { break; }; let op = command["op"].as_str().unwrap();
                match op {
                    "invite" => {
                        let Some(host) = &host else { error(op,"closed"); continue; };
                        let code = PairingCode::parse(command["code"].as_str().unwrap().as_bytes()).unwrap();
                        match host.open_invitation(code).await { Ok(_) => event(json!({"event":"invited"})), Err(e) => error(op,exchange_error(e)) }
                    },
                    "accept" => {
                        let Some(request) = pending.take() else { error(op,"closed"); continue; };
                        match request.desktop(&crate::DesktopService::with_direct(clipboard_only())).await { Ok(session) => sessions.connected(session), Err(e) => error(op,session_error(e)) }
                    },
                    "busy" => {
                        let Some(request) = pending.take() else { error(op,"closed"); continue; };
                        match request.busy().await { Ok(()) => event(json!({"event":"busy"})), Err(e) => error(op,session_error(e)) }
                    },
                    "deny" => { pending.take(); event(json!({"event":"denied"})); },
                    "revoke" => {
                        let Some(host) = &host else { error(op,"closed"); continue; };
                        let (key,generation) = revocation(&root,"host",&command);
                        match host.revoke(&key,generation,until(&command)).await { Ok(generation) => event(json!({"event":"revoked","generation":generation})), Err(e) => error(op,store_error(e)) }
                    },
                    "drop_owner" => {
                        accepting.abort_all();
                        while accepting.join_next().await.is_some() {}
                        host.take(); event(json!({"event":"owner_dropped"}));
                    },
                    "stop" => { event(json!({"event":"stopped"})); break; },
                    _ => assert!(sessions.command(&command,&root,"host",pending.is_some(),host.is_some()).await,"unknown synthetic command"),
                }
            }
        }
    }
    accepting.abort_all();
    while accepting.join_next().await.is_some() {}
    if let Some(mut session) = sessions.active.take() {
        session.close().await.unwrap();
    }
}
enum HelperResult {
    Paired(PendingHandle),
    Status(Box<LanObservation>),
    Connected(Box<Session>),
}
async fn helper_role(root: PathBuf, mut commands: mpsc::Receiver<Value>) {
    let opened = ExperimentalLanHelper::open(
        root.clone(),
        ExperimentalStoreChannel::Development,
        Instant::now() + Duration::from_secs(5),
    )
    .await;
    let mut helper = match opened {
        Ok(h) => Some(Arc::new(h)),
        Err(e) => {
            error("open", store_error(e));
            return;
        }
    };
    event(
        json!({"event":"ready","role":"helper","key_digest":digest(helper.as_ref().unwrap().public_key())}),
    );
    let mut handle = None;
    let mut observation: Option<LanObservation> = None;
    let mut work = JoinSet::new();
    let mut operation: Option<String> = None;
    let mut sessions = Sessions::new();
    loop {
        tokio::select! {
            Some(result) = work.join_next(), if !work.is_empty() => {
                let op = operation.take().unwrap();
                match result {
                    Ok(Ok(HelperResult::Paired(saved))) => { handle = Some(saved); event(json!({"event":"paired","current":true})); },
                    Ok(Ok(HelperResult::Status(status))) => {
                        event(json!({"event":"status","instance":status.target().instance(),"peer_digest":digest(status.target().peer().as_bytes()),"occupancy":status.status().occupancy,"sessions_created":sessions.created}));
                        observation = Some(*status);
                    },
                    Ok(Ok(HelperResult::Connected(session))) => sessions.connected(*session),
                    Ok(Err(code)) => error(&op,code), Err(_) => error(&op,"closed"),
                }
            },
            command = commands.recv() => {
                let Some(command) = command else { break; }; let op = command["op"].as_str().unwrap();
                match op {
                    "pair" | "status" | "connect" => {
                        if !work.is_empty() || (op == "connect" && sessions.active.is_some()) { error(op,"busy"); continue; }
                        let Some(helper) = &helper else { error(op,"closed"); continue; }; let helper = helper.clone();
                        let target = command["target"].as_str().unwrap().parse().unwrap();
                        let deadline = if op == "pair" { Instant::now()+Duration::from_secs(15) } else { until(&command) };
                        let selected = if command["observed"].as_bool().unwrap_or(false) { Some(observation.as_ref().expect("status before observed connect").target().clone()) } else { None };
                        let op = op.to_owned(); operation = Some(op.clone());
                        work.spawn(async move {
                            match op.as_str() {
                                "pair" => helper.pair(target,PairingCode::parse(command["code"].as_str().unwrap().as_bytes()).unwrap(),deadline).await.map(|a|HelperResult::Paired(a.handle())).map_err(exchange_error),
                                "status" => helper.query_status(handle.ok_or("unauthorized")?,target,deadline).await.map(Box::new).map(HelperResult::Status).map_err(session_error),
                                "connect" => helper.connect_desktop_with(handle.ok_or("unauthorized")?,target,selected.as_ref(),&Sharing::Share("Synthetic viewer".into()),crate::DesktopRequest { transport: crate::Transport::Direct, features: clipboard_only() },deadline).await.map(Box::new).map(HelperResult::Connected).map_err(session_error),
                                _ => unreachable!(),
                            }
                        });
                    },
                    "load" => {
                        let Some(helper) = &helper else { error(op,"closed"); continue; };
                        match helper.saved_pairings(until(&command)).await {
                            Ok(saved) => {
                                let saved: Vec<_> = saved.into_iter().filter(|p|p.state()==SavedPairingState::Approved).collect();
                                if saved.len()!=1 { error(op,"unauthorized"); } else { handle = Some(saved[0].handle()); event(json!({"event":"loaded"})); }
                            }, Err(e) => error(op,store_error(e)),
                        }
                    },
                    "revoke" => {
                        let Some(helper) = &helper else { error(op,"closed"); continue; };
                        let (key,generation) = revocation(&root,"helper",&command);
                        match helper.revoke(&key,generation,until(&command)).await { Ok(generation) => event(json!({"event":"revoked","generation":generation})), Err(e) => error(op,store_error(e)) }
                    },
                    "drop_owner" => {
                        work.abort_all(); while work.join_next().await.is_some() {}
                        if let Some(op) = operation.take() { error(&op,"closed"); }
                        helper.take(); event(json!({"event":"owner_dropped"}));
                    },
                    "stop" => { event(json!({"event":"stopped"})); break; },
                    _ => assert!(sessions.command(&command,&root,"helper",!work.is_empty(),helper.is_some()).await,"unknown synthetic command"),
                }
            }
        }
    }
    work.abort_all();
    while work.join_next().await.is_some() {}
    if let Some(mut session) = sessions.active.take() {
        session.close().await.unwrap();
    }
}

/// What both roles settle: a `direct` session, the only kind a host runs, that carries the
/// synthetic signals as clipboard chunks.
fn clipboard_only() -> crate::Features {
    crate::Features::new(vec![crate::FEATURE_CLIPBOARD.to_owned()]).unwrap()
}

#[test]
#[ignore = "synthetic separate-process remembered LAN Session proof"]
fn session_process_role() {
    let role = std::env::var("RDX_SESSION_ROLE").unwrap();
    assert!(role == "host" || role == "helper");
    let root = PathBuf::from(std::env::var_os("RDX_SESSION_ROOT").unwrap());
    let (send, commands) = mpsc::channel(8);
    std::thread::spawn(move || {
        let mut input = std::io::stdin().lock();
        loop {
            let mut line = String::new();
            let count = input.by_ref().take(4097).read_line(&mut line).unwrap();
            if count == 0 {
                break;
            }
            assert!(line.len() <= 4096);
            let value: Value = serde_json::from_str(&line).unwrap();
            let stop = value["op"] == "stop";
            if send.blocking_send(value).is_err() || stop {
                break;
            }
        }
    });
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            if role == "host" {
                host_role(root, commands).await;
            } else {
                helper_role(root, commands).await;
            }
        });
}

#[tokio::test]
async fn receive_terminal_error_releases_role_session_but_idle_retains_it() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (peer, accepted) = tokio::join!(
        TcpStream::connect(listener.local_addr().unwrap()),
        listener.accept()
    );
    let stream = AuthorizedConnection::fixture(
        accepted.unwrap().0,
        crate::tailscale::VerifiedConnection {
            local_node: "host-fixture".into(),
            remote_node: "helper-fixture".into(),
        },
    );
    let mut sessions = Sessions {
        active: Some(Session::verified(stream, [7; 32])),
        created: 1,
    };
    assert!(
        sessions
            .command(
                &json!({"op":"receive","timeout_ms":1}),
                Path::new("."),
                "host",
                false,
                true
            )
            .await
    );
    assert!(sessions.active.is_some());
    drop(peer.unwrap());
    assert!(
        sessions
            .command(
                &json!({"op":"receive","timeout_ms":1000}),
                Path::new("."),
                "host",
                false,
                true
            )
            .await
    );
    assert!(sessions.active.is_none());
    assert_eq!(sessions.created, 1);
}
