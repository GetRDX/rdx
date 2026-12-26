use super::*;
use crate::{lan::LanIngress, HostInstance};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    io::{BufRead, Read, Write},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

fn event(value: Value) {
    static OUTPUT: Mutex<()> = Mutex::new(());
    let _guard = OUTPUT.lock().unwrap();
    println!("RDX_ACTIVATION {value}");
    std::io::stdout().flush().unwrap();
}
fn digest(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}
pub(super) fn boundary(point: &str) {
    if std::env::var_os("RDX_ACTIVATION_ROLE").is_some() {
        event(json!({"event":"boundary","point":point}));
    }
}
pub(super) fn fault(point: &str) -> Result<(), StoreError> {
    static USED: AtomicBool = AtomicBool::new(false);
    if std::env::var("RDX_ACTIVATION_FAULT").ok().as_deref() != Some(point)
        || USED.swap(true, Ordering::SeqCst)
    {
        return Ok(());
    }
    event(json!({"event":"fault","point":point}));
    if std::env::var("RDX_ACTIVATION_FAULT_ACTION").ok().as_deref() == Some("crash") {
        std::process::exit(86);
    }
    Err(StoreError::Io)
}
fn error(op: &str, error: impl std::fmt::Display) {
    event(json!({"event":"error","op":op,"error":error.to_string()}));
}
fn store_error(error: StoreError) -> &'static str {
    match error {
        StoreError::Unsupported => "unsupported",
        StoreError::UnsafePath => "unsafe_path",
        StoreError::Corrupt => "corrupt",
        StoreError::Io => "io",
        StoreError::Timeout => "timeout",
        StoreError::Busy => "busy",
        StoreError::Exhausted => "exhausted",
        StoreError::Rejected => "rejected",
    }
}
fn exchange_error(error: ExchangeError) -> String {
    match error {
        ExchangeError::Storage(e) => store_error(e).into(),
        // The driver's classes are older than `Declined`: a channel the host closed is a
        // transport failure to it.
        ExchangeError::Declined
        | ExchangeError::ConnectTimeout
        | ExchangeError::ConnectRefused
        | ExchangeError::Tls => "transport".into(),
        e => format!("{e:?}").to_ascii_lowercase(),
    }
}
fn key(value: &Value) -> [u8; 44] {
    serde_json::from_value::<Vec<u8>>(value["peer_key"].clone())
        .unwrap()
        .try_into()
        .unwrap()
}
fn inspect(root: &std::path::Path, role: &str) {
    let name = if role == "host" {
        "inbound.json"
    } else {
        "outbound.json"
    };
    let bytes = std::fs::read(root.join(name)).unwrap();
    assert!(bytes.len() <= 1024 * 1024);
    let value: Value = serde_json::from_slice(&bytes).unwrap();
    let records = value["records"].as_array().unwrap();
    let states: Vec<_> = records
        .iter()
        .map(|r| {
            if role == "host" {
                r["state"].clone()
            } else {
                r["state"]["state"].clone()
            }
        })
        .collect();
    let peers = value["peers"].as_array().unwrap();
    event(
        json!({"event":"inspect","revision":value["revision"],"debit_count":value["debits"].as_array().map_or(0,Vec::len),"runtime_seconds":value["runtime_seconds"].as_u64().unwrap_or(0),"peer_count":peers.len(),"record_count":records.len(),"state_kinds":states,"generations":peers.iter().map(|p|p["generation"].clone()).collect::<Vec<_>>()}),
    );
}
fn until() -> Instant {
    Instant::now() + Duration::from_secs(15)
}

#[test]
#[ignore = "synthetic separate-process durable LAN pairing proof"]
fn activation_process_role() {
    let role = std::env::var("RDX_ACTIVATION_ROLE").unwrap();
    assert!(matches!(
        role.as_str(),
        "host" | "helper" | "installed_helper"
    ));
    let root = PathBuf::from(std::env::var_os("RDX_ACTIVATION_ROOT").unwrap());
    if role == "installed_helper" {
        assert_eq!(rdx_control::installed_lan_root().unwrap(), root);
    }
    let open_ms = std::env::var("RDX_ACTIVATION_OPEN_MS")
        .ok()
        .map(|v| v.parse::<u64>().unwrap())
        .unwrap_or(3000);
    assert!((1..=10000).contains(&open_ms));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async move {
        let _serial=crate::lan::tests::PASSWORD_TESTS.lock().await;
        let (send,mut commands)=tokio::sync::mpsc::channel::<Value>(8);
        std::thread::spawn(move || {
            let mut input=std::io::stdin().lock();
            loop {
                let mut line=String::new();let count=input.by_ref().take(4097).read_line(&mut line).unwrap();
                if count==0 {break;}assert!(line.len()<=4096);
                let value:Value=serde_json::from_str(&line).unwrap();
                let stop=value["op"]=="stop";
                if send.blocking_send(value).is_err()||stop {break;}
            }
        });
        let deadline=Instant::now()+Duration::from_millis(open_ms);
        if role=="host" {
            let host=match ExperimentalLanHost::open(root.clone(),ExperimentalStoreChannel::Development,deadline).await {Ok(h)=>Arc::new(h),Err(e)=>{error("open",store_error(e));return;}};
            let listener=tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let instance:HostInstance="a".repeat(64).parse().unwrap();
            event(json!({"event":"ready","role":"host","key_digest":digest(host.public_key()),"port":listener.local_addr().unwrap().port()}));
            let mut serving=tokio::task::JoinSet::new();
            let mut grant=None;
            loop {tokio::select! {
                incoming=listener.accept()=> {
                    let (socket,_)=incoming.unwrap();let host=host.clone();let instance=instance.clone();
                    serving.spawn(async move {match host.ingress(socket,&instance,until()).await {Ok(LanIngress::Timing(_))=>(),Ok(LanIngress::PairingHandled(outcome))=>event(json!({"event":"handled","outcome":format!("{outcome:?}").to_ascii_lowercase()})),Ok(LanIngress::AuthenticatedIntent(_))=>panic!("pairing listener authenticated a session"),Err(crate::lan::LanIngressError::Pairing(e))=>error("accept",exchange_error(e)),Err(crate::lan::LanIngressError::Session(_))=>panic!("pairing listener reached session admission")}});
                },
                Some(_)=serving.join_next(),if !serving.is_empty()=> {},
                command=commands.recv()=> {
                    let Some(command)=command else {break;};
                    let op=command["op"].as_str().unwrap();
                    match op {
                        "invite"=> {
                            let code=PairingCode::parse(command["code"].as_str().unwrap().as_bytes()).unwrap();
                            let lifetime=Duration::from_millis(command["lifetime_ms"].as_u64().unwrap_or(120000));
                            match host.open_durable_invitation(code,grant.take(),lifetime).await {Ok(_)=>event(json!({"event":"invited"})),Err(e)=>error(op,exchange_error(e))}
                        },
                        "inspect"=>inspect(&root,"host"),
                        "revoke"=>match host.revoke(&key(&command),command["expected_generation"].as_u64().unwrap(),until()).await {Ok(g)=>event(json!({"event":"revoked","generation":g})),Err(e)=>error(op,store_error(e))},
                        "repair"=>match host.authorize_repair(&key(&command),command["expected_generation"].as_u64().unwrap(),until()).await {Ok(g)=>{event(json!({"event":"repair_authorized","generation":g.generation()}));grant=Some(g);},Err(e)=>error(op,store_error(e))},
                        "check"=> {
                            let peer=if command.get("peer_key").is_some() {Some((key(&command),command["generation"].as_u64().unwrap()))} else {
                                let value:Value=serde_json::from_slice(&std::fs::read(root.join("inbound.json")).unwrap()).unwrap();
                                value["peers"].as_array().unwrap().first().map(|p|(serde_json::from_value::<Vec<u8>>(p["key"].clone()).unwrap().try_into().unwrap(),p["generation"].as_u64().unwrap()))
                            };
                            let current=if let Some((key,generation))=peer {host.check_current(&key,generation,until()).await.is_ok()} else {false};event(json!({"event":"checked","current":current}));
                        },
                        "stop"=>{event(json!({"event":"stopped"}));break;},
                        _=>panic!("unknown synthetic command"),
                    }
                },
            }}
            serving.abort_all();while serving.join_next().await.is_some() {}
        } else {
            let opened = if role == "installed_helper" {
                ExperimentalLanHelper::open_installed(deadline).await
            } else {
                ExperimentalLanHelper::open(
                    root.clone(),
                    ExperimentalStoreChannel::Development,
                    deadline,
                )
                .await
            };
            let helper = match opened {
                Ok(helper) => helper,
                Err(error_value) => {
                    error("open", store_error(error_value));
                    return;
                }
            };
            event(json!({"event":"ready","role":"helper","key_digest":digest(helper.public_key())}));
            let mut approved:Option<OutboundApproved>=None;
            while let Some(command)=commands.recv().await {
                let op=command["op"].as_str().unwrap();
                match op {
                    "pair"|"resume"=> {
                        let target=command["target"].as_str().unwrap().parse().unwrap();
                        let result=if op=="pair" {helper.pair(target,PairingCode::parse(command["code"].as_str().unwrap().as_bytes()).unwrap(),until()).await} else {helper.resume(PendingHandle(serde_json::from_value(command["handle"].clone()).unwrap()),target,until()).await};
                        match result {Ok(a)=>{let current=a.check_current(until()).await.is_ok();event(json!({"event":"paired","handle":a.handle().bytes(),"receipt_digest":a.receipt_digest().iter().map(|b|format!("{b:02x}")).collect::<String>(),"current":current}));approved=Some(a);},Err(e)=>error(op,exchange_error(e))}
                    },
                    "pending"=>match helper.pending(until()).await {Ok(p)=>event(json!({"event":"pending","pending":p.iter().map(|p|json!({"handle":p.handle().bytes(),"route_hint":p.route_hint().to_string(),"peer_key":p.peer_key(),"generation":p.generation()})).collect::<Vec<_>>()})),Err(e)=>error(op,store_error(e))},
                    "saved"=>match helper.saved_pairings(until()).await {Ok(p)=>event(json!({"event":"saved","saved":p.iter().map(|p|json!({"handle":p.handle().bytes(),"route_hint":p.route_hint().to_string(),"peer_key":p.peer_key(),"generation":p.generation(),"state":format!("{:?}",p.state()).to_ascii_lowercase()})).collect::<Vec<_>>()})),Err(e)=>error(op,store_error(e))},
                    "inspect"=>inspect(&root,"helper"),
                    "revoke"=>match helper.revoke(&key(&command),command["expected_generation"].as_u64().unwrap(),until()).await {Ok(g)=>event(json!({"event":"revoked","generation":g})),Err(e)=>error(op,store_error(e))},
                    "repair"=>match helper.authorize_repair(&key(&command),command["expected_generation"].as_u64().unwrap(),until()).await {Ok(g)=>event(json!({"event":"repair_authorized","generation":g.generation()})),Err(e)=>error(op,store_error(e))},
                    "check"=>{let current=if let Some(a)=&approved {a.check_current(until()).await.is_ok()}else{false};event(json!({"event":"checked","current":current}));},
                    "cancel"=>match helper.cancel_pending(PendingHandle(serde_json::from_value(command["handle"].clone()).unwrap()),until()).await {Ok(())=>event(json!({"event":"cancelled"})),Err(e)=>error(op,store_error(e))},
                    "stop"=>{event(json!({"event":"stopped"}));break;},
                    _=>panic!("unknown synthetic command"),
                }
            }
        }
    });
}
