use rdx_session::{
    lan::{
        discovery::{key_digest, Browser, PublicationState},
        local_addresses, ExperimentalLanHost, ExperimentalStoreChannel, LanListener,
    },
    PUBLIC_PORT,
};
use serde_json::{json, Value};
use std::{
    env, fs,
    net::{IpAddr, SocketAddr, TcpListener},
    path::PathBuf,
    process::ExitCode,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::time::sleep;

const POLL: Duration = Duration::from_millis(250);
const PHASE_TIMEOUT: Duration = Duration::from_secs(12);

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    match run().await {
        Ok(report) => {
            println!("{}", json!({"event": "final", "report": report}));
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<Value, Box<dyn std::error::Error>> {
    if env::consts::OS != "macos" {
        return Err("LAN discovery probe requires macOS".into());
    }
    let arguments: Vec<_> = env::args_os().skip(1).collect();
    let [root, address, port] = arguments.as_slice() else {
        return Err("usage: lan_discovery ROOT ADDRESS PORT".into());
    };
    let root = PathBuf::from(root);
    let address: IpAddr = address.to_str().ok_or("address is not UTF-8")?.parse()?;
    let port: u16 = port.to_str().ok_or("port is not UTF-8")?.parse()?;
    if port != PUBLIC_PORT {
        return Err(format!("port must be {PUBLIC_PORT}").into());
    }
    if fs::read_dir(&root)?.next().is_some() {
        return Err("fixture root must be empty".into());
    }
    let available = local_addresses()?;
    if !available.contains(&address) {
        return Err("configured address is not eligible".into());
    }
    let endpoint = SocketAddr::new(address, port);
    if !rdx_session::lan::discovery::eligible_route(endpoint) {
        return Err("configured route is not eligible".into());
    }
    TcpListener::bind(endpoint)
        .map_err(|error| format!("configured endpoint is occupied: {error}"))?;

    let started = Instant::now();
    let browser = Browser::start()?;
    event("browser_started", started, json!({}));
    let host = Arc::new(
        ExperimentalLanHost::open(
            root,
            ExperimentalStoreChannel::Development,
            tokio::time::Instant::now() + Duration::from_secs(10),
        )
        .await?,
    );
    event("store_opened", started, json!({"apfs_gate": "passed"}));
    let digest = key_digest(host.public_key());
    let mut listener = LanListener::new(Arc::clone(&host));
    wait_for_publication(&mut listener, address, endpoint, started).await?;
    let record_id = wait_for_record(
        &browser,
        &digest,
        endpoint,
        true,
        "record_available",
        started,
        Instant::now() + PHASE_TIMEOUT,
    )
    .await?
    .ok_or("available record had no id")?;
    let removal_deadline = Instant::now() + PHASE_TIMEOUT;
    withdraw(&mut listener, started, "withdrawn").await?;
    wait_for_record(
        &browser,
        &digest,
        endpoint,
        false,
        "record_removed",
        started,
        removal_deadline,
    )
    .await?;
    remain_absent(&browser, &digest, started).await?;

    wait_for_publication(&mut listener, address, endpoint, started).await?;
    wait_for_record(
        &browser,
        &digest,
        endpoint,
        true,
        "record_republished",
        started,
        Instant::now() + PHASE_TIMEOUT,
    )
    .await?;
    let final_removal_deadline = Instant::now() + PHASE_TIMEOUT;
    withdraw(&mut listener, started, "final_withdrawn").await?;
    wait_for_record(
        &browser,
        &digest,
        endpoint,
        false,
        "final_record_removed",
        started,
        final_removal_deadline,
    )
    .await?;

    drop(listener);
    drop(browser);
    let release = TcpListener::bind(endpoint)?;
    event("endpoint_rebound", started, json!({"bound_count": 1}));
    drop(release);
    drop(host);

    Ok(json!({
        "schema_version": 1,
        "result": "passed",
        "port": port,
        "record_id": record_id,
        "elapsed_ms": started.elapsed().as_millis(),
        "scope": "same_mac_native_lan_discovery",
    }))
}

async fn wait_for_publication(
    listener: &mut LanListener,
    selected: IpAddr,
    endpoint: SocketAddr,
    started: Instant,
) -> Result<(), Box<dyn std::error::Error>> {
    let deadline = Instant::now() + PHASE_TIMEOUT;
    loop {
        let excluded: Vec<_> = local_addresses()?
            .into_iter()
            .filter(|candidate| *candidate != selected)
            .collect();
        listener.refresh(&excluded, endpoint.port()).await?;
        if Instant::now() >= deadline {
            return Err("publication did not become available before deadline".into());
        }
        if listener.bound_addrs() != [endpoint] {
            return Err("listener did not bind exactly the selected endpoint".into());
        }
        if listener.publication_state() == PublicationState::Available {
            event(
                "publication_available",
                started,
                json!({"bound_count": 1, "publication": "available"}),
            );
            return Ok(());
        }
        sleep(POLL).await;
    }
}

async fn withdraw(
    listener: &mut LanListener,
    started: Instant,
    phase: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    listener.refresh(&local_addresses()?, PUBLIC_PORT).await?;
    if !listener.bound_addrs().is_empty() {
        return Err("withdrawal retained a bound endpoint".into());
    }
    event(phase, started, json!({"bound_count": 0}));
    Ok(())
}

async fn wait_for_record(
    browser: &Browser,
    digest: &str,
    endpoint: SocketAddr,
    expected: bool,
    phase: &str,
    started: Instant,
    deadline: Instant,
) -> Result<Option<u64>, Box<dyn std::error::Error>> {
    loop {
        let snapshot = browser.snapshot();
        if snapshot.partial {
            return Err("browser snapshot was partial".into());
        }
        if Instant::now() >= deadline {
            eprintln!(
                "{}",
                json!({
                    "diagnostic": "browser_timeout",
                    "phase": phase,
                    "partial": snapshot.partial,
                    "records": snapshot.records.len(),
                    "own_key_route_counts": snapshot.records.iter()
                        .filter(|record| record.key_hint.as_deref() == Some(digest))
                        .map(|record| record.routes.len()).collect::<Vec<_>>(),
                    "selected_route_records": snapshot.records.iter()
                        .filter(|record| record.routes.contains(&endpoint)).count(),
                })
            );
            return Err(format!("timed out waiting for {phase}").into());
        }
        let available = snapshot.records.iter().find(|record| {
            record.key_hint.as_deref() == Some(digest) && record.routes.contains(&endpoint)
        });
        let digest_present = snapshot
            .records
            .iter()
            .any(|record| record.key_hint.as_deref() == Some(digest));
        if (expected && available.is_some()) || (!expected && !digest_present) {
            event(
                phase,
                started,
                json!({
                    "matching_record": expected,
                    "matched_route_count": available.map(|record| record.routes.len()),
                }),
            );
            return Ok(available.map(|record| record.id));
        }
        sleep(POLL).await;
    }
}

async fn remain_absent(
    browser: &Browser,
    digest: &str,
    started: Instant,
) -> Result<(), Box<dyn std::error::Error>> {
    let deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < deadline {
        let snapshot = browser.snapshot();
        if snapshot.partial {
            return Err("browser snapshot was partial".into());
        }
        if snapshot
            .records
            .iter()
            .any(|record| record.key_hint.as_deref() == Some(digest))
        {
            return Err("withdrawn record reappeared".into());
        }
        sleep(POLL).await;
    }
    event(
        "record_remained_absent",
        started,
        json!({"matching_record": false}),
    );
    Ok(())
}

fn event(phase: &str, started: Instant, details: Value) {
    println!(
        "{}",
        json!({
            "event": "phase",
            "phase": phase,
            "elapsed_ms": started.elapsed().as_millis(),
            "details": details,
        })
    );
}
