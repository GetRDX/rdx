use std::{
    alloc::{GlobalAlloc, Layout, System},
    net::SocketAddr,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};

use futures_util::{SinkExt, StreamExt};
use rdx_guest::{GuestLink, MAX_MESSAGE};
use rdx_guest_link::Splice;
use tokio::{net::TcpStream, time::Instant};
use tokio_tungstenite::{
    client_async,
    tungstenite::{Bytes, Message},
    WebSocketStream,
};

const THROUGHPUT_MESSAGES: usize = 4_096;
const LATENCY_ROUNDS: usize = 1_000;
const SAMPLES: usize = 5;

static ALLOCATIONS: AtomicU64 = AtomicU64::new(0);
static ALLOCATED_BYTES: AtomicU64 = AtomicU64::new(0);

struct CountingAllocator;

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        ALLOCATED_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        ALLOCATED_BYTES.fetch_add(new_size as u64, Ordering::Relaxed);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

struct Throughput {
    mbps: f64,
    allocations: u64,
    allocated_bytes: u64,
}

type Socket = WebSocketStream<TcpStream>;

async fn connect(addr: SocketAddr, id: &str, side: &str) -> Socket {
    let stream = TcpStream::connect(addr).await.expect("connect to splice");
    stream.set_nodelay(true).expect("set TCP_NODELAY");
    let url = format!("ws://{addr}/g/{id}?side={side}");
    client_async(url, stream)
        .await
        .expect("upgrade at splice")
        .0
}

async fn pair(splice: &Splice) -> (Socket, Socket) {
    let id = GuestLink::mint().expect("random source").id().text();
    let host = connect(splice.local_addr(), &id, "host").await;
    let guest = connect(splice.local_addr(), &id, "guest").await;
    (host, guest)
}

async fn throughput(splice: &Splice) -> Throughput {
    let (host, guest) = pair(splice).await;
    let (mut host_write, _) = host.split();
    let (_, mut guest_read) = guest.split();
    let payload = Bytes::from(vec![0x5a; MAX_MESSAGE]);
    ALLOCATIONS.store(0, Ordering::Relaxed);
    ALLOCATED_BYTES.store(0, Ordering::Relaxed);
    let started = Instant::now();
    let send = async {
        for _ in 0..THROUGHPUT_MESSAGES {
            host_write
                .send(Message::Binary(payload.clone()))
                .await
                .expect("send payload");
        }
    };
    let receive = async {
        let mut bytes = 0usize;
        while bytes < THROUGHPUT_MESSAGES * MAX_MESSAGE {
            match guest_read.next().await.expect("relay remained open") {
                Ok(Message::Binary(payload)) => bytes += payload.len(),
                Ok(_) => {}
                Err(error) => panic!("receive payload: {error}"),
            }
        }
    };
    tokio::join!(send, receive);
    let seconds = started.elapsed().as_secs_f64();
    Throughput {
        mbps: (THROUGHPUT_MESSAGES * MAX_MESSAGE * 8) as f64 / seconds / 1_000_000.0,
        allocations: ALLOCATIONS.load(Ordering::Relaxed),
        allocated_bytes: ALLOCATED_BYTES.load(Ordering::Relaxed),
    }
}

async fn round_trip_latency(splice: &Splice) -> (f64, f64) {
    let (mut host, mut guest) = pair(splice).await;
    let payload = Bytes::from_static(b"shown 00000000000000000000000000");
    let (done, hold_open) = tokio::sync::oneshot::channel();
    let echo = tokio::spawn(async move {
        for _ in 0..LATENCY_ROUNDS {
            let message = guest.next().await.expect("request").expect("request frame");
            guest.send(message).await.expect("echo response");
        }
        let _ = hold_open.await;
    });
    let mut samples = Vec::with_capacity(LATENCY_ROUNDS);
    for round in 0..LATENCY_ROUNDS {
        let started = Instant::now();
        host.send(Message::Binary(payload.clone()))
            .await
            .expect("send request");
        let response = match host.next().await {
            Some(Ok(response)) => response,
            Some(Err(error)) => panic!("response {round}: {error}"),
            None => panic!("response {round} ended"),
        };
        assert_eq!(response.into_data(), payload);
        samples.push(started.elapsed().as_secs_f64() * 1_000.0);
    }
    let _ = done.send(());
    echo.await.expect("echo task");
    samples.sort_by(f64::total_cmp);
    (
        samples[LATENCY_ROUNDS / 2],
        samples[LATENCY_ROUNDS * 95 / 100],
    )
}

async fn slow_reader(splice: &Splice) -> (usize, Duration) {
    let (host, guest) = pair(splice).await;
    let (mut host_write, _) = host.split();
    let (_, mut guest_read) = guest.split();
    const MESSAGES: u64 = 256;
    let completed = Arc::new(AtomicU64::new(0));
    let written = Arc::clone(&completed);
    let writer = tokio::spawn(async move {
        let payload = Bytes::from(vec![0xa5; MAX_MESSAGE]);
        for _ in 0..MESSAGES {
            host_write
                .send(Message::Binary(payload.clone()))
                .await
                .expect("slow-reader send");
            written.fetch_add(1, Ordering::Release);
        }
        host_write
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    let sent = completed.load(Ordering::Acquire);
    assert!(
        sent < MESSAGES,
        "stalled reader must backpressure the sender"
    );
    let started = Instant::now();
    tokio::time::timeout(Duration::from_secs(5), async {
        for _ in 0..MESSAGES {
            assert!(matches!(
                guest_read.next().await,
                Some(Ok(Message::Binary(_)))
            ));
        }
    })
    .await
    .expect("slow-reader drain timed out");
    drop(writer.await.expect("writer task"));
    (sent as usize, started.elapsed())
}

#[tokio::main]
async fn main() {
    let splice = Splice::bind(SocketAddr::from(([127, 0, 0, 1], 0)), None)
        .await
        .expect("bind splice");
    throughput(&splice).await;
    let mut rates = Vec::with_capacity(SAMPLES);
    for sample in 1..=SAMPLES {
        let throughput = throughput(&splice).await;
        println!(
            "throughput sample={sample} mbps={:.1} allocations={} allocated_mib={:.1}",
            throughput.mbps,
            throughput.allocations,
            throughput.allocated_bytes as f64 / 1_048_576.0
        );
        rates.push(throughput.mbps);
    }
    rates.sort_by(f64::total_cmp);
    let (p50_ms, p95_ms) = round_trip_latency(&splice).await;
    let (accepted, drain) = slow_reader(&splice).await;
    println!("throughput median_mbps={:.1}", rates[SAMPLES / 2]);
    println!("round_trip p50_ms={p50_ms:.3} p95_ms={p95_ms:.3}");
    println!(
        "slow_reader accepted_before_backpressure={accepted} drain_ms={:.1}",
        drain.as_secs_f64() * 1_000.0
    );
}
