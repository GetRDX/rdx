use std::{
    net::SocketAddr,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant, SystemTime},
};

use ed25519_dalek::SigningKey;
use futures_util::{SinkExt, StreamExt};
use rdx_guest::{
    Codec, Control, GuestAnswer, GuestRequest, Media, PageSession, PageStep, Picture, Pointer,
    VideoCodec,
};
use rdx_guest_link::{
    sign, system_clock, DesktopFault, FrameWake, GuestService, Latched, LinkEventKind, MintRequest,
    ServiceConfig, SharedDesktop, Splice, VideoFault, VideoFrame, VideoRate, VideoSource,
};
use tokio_tungstenite::{connect_async, tungstenite::Message};

struct Source {
    epoch: Instant,
    size: (u16, u16),
    fps: u32,
    encode_delay: Duration,
    last: u128,
    rate: VideoRate,
    rates: Arc<Mutex<Vec<VideoRate>>>,
    pending: Option<(Instant, VideoFrame)>,
}

impl VideoSource for Source {
    fn codecs(&self) -> u8 {
        Codec::H264.bit()
    }

    fn latch(&mut self) -> Result<Option<Latched>, VideoFault> {
        let number = self.epoch.elapsed().as_nanos() * u128::from(self.fps) / 1_000_000_000;
        let is_new = number > self.last;
        self.last = number;
        Ok(Some(Latched {
            width: self.size.0,
            height: self.size.1,
            is_new,
        }))
    }

    fn submit(&mut self, _: (u16, u16), _: VideoCodec, key: bool) -> Result<(), VideoFault> {
        let length = (self.rate.bits_per_second / 8 / self.rate.frames_per_second).max(16) as usize;
        let annex_b = vec![0x55; length];
        self.pending = Some((
            Instant::now() + self.encode_delay,
            VideoFrame { key, annex_b },
        ));
        Ok(())
    }

    fn poll(&mut self) -> rdx_guest_link::VideoPoll {
        match self.pending.as_ref() {
            Some((ready, _)) if Instant::now() < *ready => rdx_guest_link::VideoPoll::Pending,
            Some(_) => {
                let mut frame = self.pending.take().unwrap().1;
                frame.annex_b[..8]
                    .copy_from_slice(&(self.epoch.elapsed().as_micros() as u64).to_le_bytes());
                rdx_guest_link::VideoPoll::Frame(frame)
            }
            None => rdx_guest_link::VideoPoll::Failed,
        }
    }

    fn set_rate(&mut self, rate: VideoRate) {
        self.rate = rate;
        self.rates.lock().unwrap().push(rate);
    }
}

struct Desktop {
    source: Option<Source>,
    fps: u32,
    running: Arc<AtomicBool>,
    wake_task: Option<std::thread::JoinHandle<()>>,
}

impl SharedDesktop for Desktop {
    fn begin(&mut self) -> Result<(), DesktopFault> {
        Ok(())
    }
    fn picture(&mut self) -> Result<Option<Picture>, DesktopFault> {
        Ok(Some(Picture {
            width: 2,
            height: 2,
            rgba: vec![255; 16],
        }))
    }
    fn point(&mut self, _: Pointer, _: (u16, u16)) -> Result<(), DesktopFault> {
        Ok(())
    }
    fn end(&mut self) {
        self.running.store(false, Ordering::Relaxed);
        if let Some(task) = self.wake_task.take() {
            task.join().unwrap();
        }
    }
    fn video(&mut self) -> Option<Box<dyn VideoSource>> {
        self.source
            .take()
            .map(|source| Box::new(source) as Box<dyn VideoSource>)
    }
    fn watch(&mut self, wake: FrameWake) {
        let running = self.running.clone();
        let period = Duration::from_secs_f64(1.0 / f64::from(self.fps));
        running.store(true, Ordering::Relaxed);
        self.wake_task = Some(std::thread::spawn(move || {
            let mut due = Instant::now();
            while running.load(Ordering::Relaxed) {
                wake.frame();
                due += period;
                std::thread::sleep(due.saturating_duration_since(Instant::now()));
            }
        }));
    }
}

impl Drop for Desktop {
    fn drop(&mut self) {
        self.end();
    }
}

fn option(args: &[String], name: &str, default: u32) -> u32 {
    args.windows(2)
        .find(|pair| pair[0] == name)
        .map_or(default, |pair| pair[1].parse().expect("numeric option"))
}

fn percentile(samples: &mut [u64], percent: usize) -> u64 {
    samples.sort_unstable();
    samples[(samples.len().saturating_sub(1) * percent) / 100]
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let seconds = option(&args, "--seconds", 10).clamp(1, 120);
    let fps = option(&args, "--fps", 240).clamp(1, 240);
    let encode_ms = option(&args, "--encode-ms", 0).min(100);
    let ack_ms = option(&args, "--ack-ms", 0).min(500);
    let size = (
        u16::try_from(option(&args, "--width", 3840)).expect("width must fit in u16"),
        u16::try_from(option(&args, "--height", 2160)).expect("height must fit in u16"),
    );
    assert!(size.0 > 0 && size.1 > 0);
    let epoch = Instant::now();
    let rates = Arc::new(Mutex::new(Vec::new()));
    let desktop = Desktop {
        source: Some(Source {
            epoch,
            size,
            fps,
            encode_delay: Duration::from_millis(u64::from(encode_ms)),
            last: 0,
            rate: VideoRate {
                bits_per_second: 8_000_000,
                frames_per_second: 60,
                max_qp: 44,
            },
            rates: rates.clone(),
            pending: None,
        }),
        fps,
        running: Arc::new(AtomicBool::new(false)),
        wake_task: None,
    };
    let splice = Splice::bind(SocketAddr::from(([127, 0, 0, 1], 0)), None)
        .await
        .expect("splice");
    let key = SigningKey::from_bytes(&[0x22; 32]);
    let plan = sign(SystemTime::now() + Duration::from_secs(300), &[4; 16], &key).expect("plan");
    let (service, events) = GuestService::start(
        ServiceConfig {
            plan_key: key.verifying_key(),
            clock: system_clock(),
            owner_session: Arc::new(|| false),
            host_name: String::new(),
        },
        Box::new(desktop),
    )
    .expect("service");
    let minted = service
        .mint(&MintRequest {
            splice: &format!("ws://{}", splice.local_addr()),
            page: "http://127.0.0.1:9",
            plan: &plan,
            seconds: 240,
            control: Control::ViewOnly,
            sound: false,
            mic: false,
            billing: None,
        })
        .expect("mint");
    tokio::task::spawn_blocking(move || {
        while !matches!(
            events
                .recv_timeout(Duration::from_secs(10))
                .expect("host event")
                .kind,
            LinkEventKind::Waiting
        ) {}
    })
    .await
    .expect("waiting");
    let (path, fragment) = minted.url.split_once('#').unwrap();
    let id = path.rsplit('/').next().unwrap();
    let (mut page, hello) =
        PageSession::start(id.as_bytes(), fragment.as_bytes(), GuestRequest::new(false)).unwrap();
    let (mut socket, _) = connect_async(format!("ws://{}/g/{id}?side=guest", splice.local_addr()))
        .await
        .expect("guest");
    if let tokio_tungstenite::MaybeTlsStream::Plain(tcp) = socket.get_mut() {
        tcp.set_nodelay(true).unwrap();
    }
    socket.send(Message::Binary(hello.into())).await.unwrap();
    let mut began = None;
    let mut count = 0u64;
    let mut bytes = 0u64;
    let mut received_size = (0, 0);
    let mut ages = Vec::new();
    let mut per_second = vec![0u64; seconds as usize];
    let mut acknowledgements = std::collections::VecDeque::new();
    let mut feedback_at = Instant::now();
    let deadline = tokio::time::sleep(Duration::from_secs(u64::from(seconds) + 15));
    tokio::pin!(deadline);
    loop {
        let ack_at = acknowledgements
            .front()
            .map(|(at, _)| *at)
            .unwrap_or_else(|| Instant::now() + Duration::from_secs(3600));
        tokio::select! {
            _ = &mut deadline => { panic!("stream timed out"); }
            _ = tokio::time::sleep_until(ack_at.into()), if !acknowledgements.is_empty() => {
                let (_, number) = acknowledgements.pop_front().unwrap();
                socket.send(Message::Binary(page.seal(&Media::Shown(number)).unwrap().into())).await.unwrap();
            }
            _ = tokio::time::sleep_until(feedback_at.into()), if page.feedback_pending() => {
                if let Some(sealed) = page.take_feedback().expect("feedback") {
                    socket.send(Message::Binary(sealed.into())).await.unwrap();
                    feedback_at = Instant::now() + Duration::from_millis(100);
                }
            }
            incoming = socket.next() => {
                let Message::Binary(data) = incoming.expect("connected").expect("message") else { continue };
                match page.take(&data).expect("Noise/frame") {
                    PageStep::Send(proof) => socket.send(Message::Binary(proof.into())).await.unwrap(),
                    PageStep::Answer(answer) => assert!(matches!(answer, GuestAnswer::Accepted { .. })),
                    PageStep::Media(Media::Offer(_)) => socket.send(Message::Binary(page.seal(&Media::Choose(Codec::H264)).unwrap().into())).await.unwrap(),
                    PageStep::Media(Media::Jpeg(jpeg)) => { acknowledgements.push_back((Instant::now() + Duration::from_millis(u64::from(ack_ms)), jpeg.frame.unwrap())); }
                    PageStep::Media(Media::Video(video)) => {
                        let start = *began.get_or_insert_with(Instant::now);
                        let elapsed = start.elapsed().as_secs_f64();
                        if elapsed >= f64::from(seconds) { break; }
                        count += 1;
                        per_second[elapsed as usize] += 1;
                        bytes += video.bytes.len() as u64;
                        received_size = (video.width, video.height);
                        let sent = u64::from_le_bytes(video.bytes[..8].try_into().unwrap());
                        ages.push((epoch.elapsed().as_micros() as u64).saturating_sub(sent));
                        acknowledgements.push_back((Instant::now() + Duration::from_millis(u64::from(ack_ms)), video.frame));
                    }
                    PageStep::Pending | PageStep::Receiving(_) => {}
                    other => panic!("unexpected {other:?}"),
                }
            }
        }
    }
    socket.close(None).await.unwrap();
    service.stop();
    splice.close().await;
    let rates = rates.lock().unwrap();
    let last = rates.last().unwrap();
    println!(
        "{}",
        serde_json::json!({
            "probe": "guest-stream", "payload": "synthetic-not-decodable", "seconds": seconds,
            "source_fps": fps, "encode_delay_ms": encode_ms, "ack_delay_ms": ack_ms, "source_size": [size.0, size.1],
            "received_size": [received_size.0, received_size.1], "frames": count,
            "fps": count as f64 / f64::from(seconds), "frames_each_second": per_second,
            "mbps": bytes as f64 * 8.0 / f64::from(seconds) / 1_000_000.0,
            "age_p50_us": percentile(&mut ages, 50), "age_p95_us": percentile(&mut ages, 95),
            "last_requested_bps": last.bits_per_second, "last_requested_fps": last.frames_per_second,
        })
    );
}
