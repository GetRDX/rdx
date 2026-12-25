//! The Windows host's sound path on real hardware (the Windows Direct host design, §4.10):
//! the host's own capture (`LoopbackCapture`, process loopback without this process's tree),
//! judged block by block by the lane's own silence rule (`rdx_direct_audio::silence`). Run it
//! in the interactive desktop session, for `--seconds N` (default 6).
//!
//! It plays nothing itself: its own sound would be excluded, as the host's is. What it hears is
//! whatever else plays on the computer. It prints one JSON object of numbers: how long capture
//! took to open (`open_ms`), how many blocks came and how many held sound, the intervals
//! between them, how far each block's first sample lies before the host clock when it arrives
//! (`lead_us_max` must stay below zero), and for each time the silence rule paused, how long
//! after the end of the last block that held sound the pausing block arrived. Sound that never
//! stops leaves nothing to pause on, which the object says by `pauses` 0.

#[cfg(not(all(windows, feature = "direct-audio", feature = "windows-owned-session")))]
fn main() {}

#[cfg(all(windows, feature = "direct-audio", feature = "windows-owned-session"))]
fn main() {
    probe::run();
}

#[cfg(all(windows, feature = "direct-audio", feature = "windows-owned-session"))]
mod probe {
    use rdx_direct_audio::silence::Silence;
    use rdx_win_desktop::audio_loopback::{
        LoopbackCapture, LoopbackError, SoundSink, BLOCK_SAMPLES,
    };
    use rdx_win_desktop::direct_encoder::host_time_us;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    /// A block's length on the host clock.
    const BLOCK_US: i64 = 10_000;

    /// One block as it arrived.
    #[derive(Clone, Copy)]
    struct Arrival {
        at_us: i64,
        first_sample_us: i64,
        samples: [i16; BLOCK_SAMPLES],
    }

    #[derive(Default)]
    struct Taken {
        blocks: Vec<Arrival>,
        fault: Option<LoopbackError>,
    }

    struct Recorder(Arc<Mutex<Taken>>);

    impl SoundSink for Recorder {
        fn block(&mut self, samples: &[i16; BLOCK_SAMPLES], first_sample_us: i64) {
            let at_us = host_time_us();
            if let Ok(mut taken) = self.0.try_lock() {
                taken.blocks.push(Arrival {
                    at_us,
                    first_sample_us,
                    samples: *samples,
                });
            }
        }

        fn failed(&mut self, error: LoopbackError) {
            if let Ok(mut taken) = self.0.lock() {
                taken.fault = Some(error);
            }
        }
    }

    pub fn run() {
        let args: Vec<String> = std::env::args().collect();
        let seconds = match args.iter().position(|arg| arg == "--seconds") {
            Some(at) => args[at + 1].parse().expect("--seconds takes a number"),
            None => 6,
        };
        let taken = Arc::new(Mutex::new(Taken::default()));
        let opening = std::time::Instant::now();
        let started = LoopbackCapture::start(Recorder(Arc::clone(&taken)));
        let open_ms = opening.elapsed().as_millis();
        let capture = match started {
            Ok(capture) => capture,
            Err(error) => {
                println!("{{\"started\":false,\"open_ms\":{open_ms},\"error\":\"{error}\"}}");
                return;
            }
        };
        std::thread::sleep(Duration::from_secs(seconds));
        drop(capture);
        let taken = taken.lock().expect("recorder");
        report(&taken, seconds, open_ms);
    }

    fn percentile(values: &mut [i64], fraction: f64) -> i64 {
        if values.is_empty() {
            return 0;
        }
        values.sort_unstable();
        let at = ((values.len() - 1) as f64 * fraction).round() as usize;
        values[at]
    }

    fn report(taken: &Taken, seconds: u64, open_ms: u128) {
        let blocks = &taken.blocks;
        let mut silence = Silence::new();
        let mut was_paused = false;
        let mut sound_ended_us = None;
        let mut pauses_ms = Vec::new();
        let mut with_sound = 0;
        for block in blocks {
            let is_paused = silence.is_paused_after(&block.samples);
            if block.samples.iter().any(|sample| *sample != 0) {
                with_sound += 1;
                sound_ended_us = Some(block.first_sample_us + BLOCK_US);
            }
            if is_paused && !was_paused {
                if let Some(ended) = sound_ended_us {
                    pauses_ms.push((block.at_us - ended) / 1_000);
                }
            }
            was_paused = is_paused;
        }
        let mut intervals: Vec<i64> = blocks.windows(2).map(|w| w[1].at_us - w[0].at_us).collect();
        let interval_max = intervals.iter().copied().max().unwrap_or(0);
        let interval_p50 = percentile(&mut intervals, 0.5);
        let interval_p99 = percentile(&mut intervals, 0.99);
        let leads: Vec<i64> = blocks.iter().map(|b| b.first_sample_us - b.at_us).collect();
        let lead_max = leads.iter().copied().max().unwrap_or(0);
        let ahead = leads.iter().filter(|lead| **lead > 0).count();
        let in_order = blocks
            .windows(2)
            .all(|w| w[1].first_sample_us > w[0].first_sample_us);
        let fault = taken
            .fault
            .map_or("null".to_owned(), |error| format!("\"{error}\""));
        println!(
            "{{\"started\":true,\"open_ms\":{open_ms},\"seconds\":{seconds},\"blocks\":{},\"with_sound\":{with_sound},\
             \"interval_us_p50\":{interval_p50},\"interval_us_p99\":{interval_p99},\
             \"interval_us_max\":{interval_max},\"lead_us_max\":{lead_max},\"ahead\":{ahead},\
             \"in_order\":{in_order},\"pauses\":{},\"pause_after_sound_ms\":{:?},\"fault\":{fault}}}",
            blocks.len(),
            pauses_ms.len(),
            pauses_ms,
        );
    }
}
