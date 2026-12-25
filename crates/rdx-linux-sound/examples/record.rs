//! Records the default output's monitor as the host does, for a few seconds, into a WAV file,
//! and prints each block's stamp step: `record <seconds> <out.wav>`. A development check of
//! what capture hands a session (docs/direct.md §23.10); it plays nothing.

#[cfg(target_os = "linux")]
fn main() {
    use rdx_linux_sound::{MonitorCapture, SoundError, SoundSink, BLOCK_SAMPLES};
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    fn now_us() -> i64 {
        let mut time = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: a valid clock and place for its answer.
        unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut time) };
        time.tv_sec * 1_000_000 + time.tv_nsec / 1_000
    }

    /// The samples, each block's stamp with when it was handed on, and a fault.
    type Record = (Vec<i16>, Vec<(i64, i64)>, Option<SoundError>);
    #[derive(Clone, Default)]
    struct Kept(Arc<Mutex<Record>>);
    impl SoundSink for Kept {
        fn block(&mut self, samples: &[i16; BLOCK_SAMPLES], first_sample_us: i64) {
            let mut kept = self.0.lock().unwrap();
            kept.0.extend_from_slice(samples);
            kept.1.push((first_sample_us, now_us()));
        }
        fn failed(&mut self, error: SoundError) {
            self.0.lock().unwrap().2 = Some(error);
        }
    }

    let args: Vec<String> = std::env::args().collect();
    let seconds: u64 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(5);
    let out = args.get(2).cloned().unwrap_or_else(|| "record.wav".into());
    let kept = Kept::default();
    let mut capture = MonitorCapture::start(kept.clone(), now_us).expect("capture opens");
    std::thread::sleep(std::time::Duration::from_secs(seconds));
    capture.stop();
    let (samples, stamps, failure) = kept.0.lock().unwrap().clone();
    println!("blocks {} failure {failure:?}", stamps.len());
    let mut steps = std::collections::BTreeMap::<i64, u32>::new();
    for pair in stamps.windows(2) {
        *steps
            .entry((pair[1].0 - pair[0].0) / 100 * 100)
            .or_default() += 1;
    }
    println!("stamp steps (us, rounded to 100): {steps:?}");
    let ahead = stamps.iter().filter(|(at, handed)| at > handed).count();
    let lag: Vec<i64> = stamps.iter().map(|(at, handed)| handed - at).collect();
    println!(
        "ahead of clock: {ahead}; hand-over lag min {} max {}",
        lag.iter().min().unwrap_or(&0),
        lag.iter().max().unwrap_or(&0)
    );
    let zero_blocks = samples
        .chunks(BLOCK_SAMPLES)
        .filter(|block| block.iter().all(|s| *s == 0))
        .count();
    println!("all-zero blocks: {zero_blocks}");
    let data: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
    let mut file = std::fs::File::create(&out).expect("output file");
    let mut header = Vec::new();
    header.extend_from_slice(b"RIFF");
    header.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
    header.extend_from_slice(b"WAVEfmt ");
    header.extend_from_slice(&16u32.to_le_bytes());
    header.extend_from_slice(&1u16.to_le_bytes());
    header.extend_from_slice(&2u16.to_le_bytes());
    header.extend_from_slice(&48_000u32.to_le_bytes());
    header.extend_from_slice(&(48_000u32 * 4).to_le_bytes());
    header.extend_from_slice(&4u16.to_le_bytes());
    header.extend_from_slice(&16u16.to_le_bytes());
    header.extend_from_slice(b"data");
    header.extend_from_slice(&(data.len() as u32).to_le_bytes());
    file.write_all(&header)
        .and_then(|()| file.write_all(&data))
        .expect("written");
    println!("wrote {out}");
}

#[cfg(not(target_os = "linux"))]
fn main() {}
