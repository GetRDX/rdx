//! Sound capture probe (P6 of the Windows Direct host design, §6). Run it in the interactive
//! desktop session. Children of this probe play short, very quiet tones (about -44 dBFS) while
//! a loopback stream asked for 48 kHz stereo PCM16 captures, in three phases:
//!
//! - `exclude-child`: process loopback excluding tone A's process tree, while A and B play.
//!   A must be absent and B present, which shows both exclusion and capture of others' sound.
//! - `exclude-self`: process loopback excluding this probe's tree (as the host excludes its
//!   own) while A, a child, plays. A must be absent.
//! - `endpoint`: loopback of the default render endpoint while A and B play: both present.
//!
//! For each phase it prints one JSON object of numbers: whether the format was accepted, the
//! packet sizes and the intervals between deliveries of sound, each packet's first-sample time
//! against `host_time_us` at delivery, stream-position gaps and the share of 10 ms windows
//! holding each tone, and each tone's level over the whole capture, which other sound playing on
//! the computer barely reaches. `--tone HZ MS` is the children's own mode.
//!
//! A last phase, `capture`, runs the host's own backend (`LoopbackCapture`) while A, a child,
//! plays: each 10 ms block's first-sample time against `host_time_us` when it arrives, the
//! intervals between blocks, and the share of blocks holding A, which must be none. Its
//! `blocks` count means something only with sound playing from outside the excluded tree.
//!
//! Each stream phase also reports how far the counter's step between packets strays from the
//! frames the previous packet held (`qpc_error_us_p99`, `qpc_error_us_max`) and how many packets
//! would break the host's continuity rule (a flagged discontinuity or a position that skips,
//! `continuity_breaks`). A read that fails mid-phase keeps the measurements taken so far and adds
//! `read_failed` to the line.

#[cfg(not(windows))]
fn main() {}

#[cfg(windows)]
fn main() {
    probe::run();
}

#[cfg(windows)]
mod probe {
    use rdx_win_desktop::audio_loopback::{
        LoopbackCapture, LoopbackError, LoopbackMode, LoopbackStream, Read, SoundSink, StopSignal,
        BLOCK_SAMPLES,
    };
    use rdx_win_desktop::direct_encoder::host_time_us;
    use std::process::{Child, Command, Stdio};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use windows_sys::Win32::Media::Audio::{PlaySoundW, SND_MEMORY, SND_NODEFAULT, SND_SYNC};

    const RATE: u32 = 48_000;
    const TONE_A_HZ: u32 = 1_500;
    const TONE_B_HZ: u32 = 2_100;
    /// A frequency neither tone plays: what "present" reads on sound that is not a tone.
    const CONTROL_HZ: u32 = 1_800;
    /// About -44 dBFS: audible only up close at high volume.
    const AMPLITUDE: f64 = 200.0;
    const FADE_FRAMES: usize = 960;
    const TONE_MS: u32 = 2_800;
    /// The tones start before capture opens, so the excluded child exists to be named.
    const SETTLE: Duration = Duration::from_millis(400);
    const CAPTURE_US: i64 = 2_000_000;
    const WINDOW_FRAMES: usize = 480;
    /// A window holds a tone when its magnitude passes a quarter of the tone's own.
    const PRESENT_MAGNITUDE: f64 = AMPLITUDE * WINDOW_FRAMES as f64 / 2.0 / 4.0;
    const CAPACITY_FRAMES: usize = 4_800;

    pub fn run() {
        let args: Vec<String> = std::env::args().collect();
        if args.get(1).map(String::as_str) == Some("--tone") {
            let hz = args[2].parse().expect("tone frequency");
            let ms = args[3].parse().expect("tone length");
            std::process::exit(if play_tone(hz, ms) { 0 } else { 2 });
        }
        let own = std::process::id();
        phase("exclude-child", &[TONE_A_HZ, TONE_B_HZ], |children| {
            LoopbackMode::ExcludeProcessTree(children[0].id())
        });
        phase("baseline", &[], |_| LoopbackMode::ExcludeProcessTree(own));
        phase("exclude-self", &[TONE_A_HZ], |_| {
            LoopbackMode::ExcludeProcessTree(own)
        });
        phase("endpoint", &[TONE_A_HZ, TONE_B_HZ], |_| {
            LoopbackMode::Endpoint
        });
        backend();
    }

    struct Recorder(Arc<Mutex<Measure>>);

    impl SoundSink for Recorder {
        fn block(&mut self, samples: &[i16; BLOCK_SAMPLES], first_sample_us: i64) {
            let now = host_time_us();
            let mut measure = self.0.lock().unwrap();
            measure.packets += 1;
            measure.blocks += 1;
            measure.lags_us.push(now - first_sample_us);
            if let Some(last) = measure.last_sound_us.replace(now) {
                measure.intervals_us.push((now - last) as u64);
            }
            measure.pending.extend_from_slice(samples);
            analyse(&mut measure);
        }

        fn failed(&mut self, error: LoopbackError) {
            println!(
                "{{\"phase\":\"capture\",\"failed\":true,{}}}",
                error_fields(error)
            );
        }
    }

    fn backend() {
        let mut child = spawn_tone(TONE_A_HZ);
        std::thread::sleep(SETTLE);
        let measure = Arc::new(Mutex::new(Measure::default()));
        match LoopbackCapture::start(Recorder(Arc::clone(&measure))) {
            Ok(capture) => {
                println!(
                    "{{\"phase\":\"capture\",\"note\":\"blocks mean something only with sound \
                     playing from outside the excluded tree\"}}"
                );
                std::thread::sleep(Duration::from_micros(CAPTURE_US as u64));
                drop(capture);
                print_measure("capture", &measure.lock().unwrap());
            }
            Err(error) => println!(
                "{{\"phase\":\"capture\",\"format_accepted\":false,{}}}",
                error_fields(error)
            ),
        }
        let _ = child.wait();
    }

    fn play_tone(hz: u32, ms: u32) -> bool {
        let frames = (RATE * ms / 1000) as usize;
        let mut wav = Vec::with_capacity(44 + frames * 4);
        let data_len = (frames * 4) as u32;
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_len).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&RATE.to_le_bytes());
        wav.extend_from_slice(&(RATE * 4).to_le_bytes());
        wav.extend_from_slice(&4u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_len.to_le_bytes());
        for frame in 0..frames {
            let fade = (frame.min(frames - 1 - frame) as f64 / FADE_FRAMES as f64).min(1.0);
            let phase = 2.0 * std::f64::consts::PI * f64::from(hz) * frame as f64 / f64::from(RATE);
            let sample = (AMPLITUDE * fade * phase.sin()).round() as i16;
            wav.extend_from_slice(&sample.to_le_bytes());
            wav.extend_from_slice(&sample.to_le_bytes());
        }
        // SAFETY: SND_MEMORY reads the WAV image, which outlives the synchronous call.
        unsafe {
            PlaySoundW(
                wav.as_ptr().cast(),
                std::ptr::null_mut(),
                SND_MEMORY | SND_SYNC | SND_NODEFAULT,
            ) != 0
        }
    }

    fn spawn_tone(hz: u32) -> Child {
        Command::new(std::env::current_exe().expect("own path"))
            .args(["--tone", &hz.to_string(), &TONE_MS.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("tone child")
    }

    #[derive(Default)]
    struct Measure {
        packets: u64,
        silent: u64,
        discontinuity: u64,
        timestamp_error: u64,
        zero_qpc: u64,
        position_gaps: u64,
        frames: Vec<u64>,
        intervals_us: Vec<u64>,
        lags_us: Vec<i64>,
        windows: u64,
        with_a: u64,
        with_b: u64,
        with_control: u64,
        pending: Vec<i16>,
        last_sound_us: Option<i64>,
        last_position: Option<(u64, u32)>,
        last_qpc: Option<u64>,
        position_steps: Vec<i64>,
        qpc_steps_100ns: Vec<i64>,
        /// |counter step - the previous packet's frames| in 100 ns units.
        qpc_errors_100ns: Vec<u64>,
        continuity_breaks: u64,
        blocks: u64,
        read_failed: Option<LoopbackError>,
        magnitudes_a: Vec<u64>,
        magnitudes_b: Vec<u64>,
        magnitudes_control: Vec<u64>,
        dominant_hz: Vec<u64>,
        peak: u64,
        /// Every captured left sample, for tone levels over the whole capture.
        left_all: Vec<f64>,
    }

    fn phase(name: &str, tones: &[u32], mode: impl FnOnce(&[Child]) -> LoopbackMode) {
        let mut children: Vec<Child> = tones.iter().map(|&hz| spawn_tone(hz)).collect();
        std::thread::sleep(SETTLE);
        let mode = mode(&children);
        let result = capture(mode);
        for child in &mut children {
            let _ = child.wait();
        }
        match result {
            Ok(measure) => print_measure(name, &measure),
            Err(error) => println!(
                "{{\"phase\":\"{name}\",\"format_accepted\":false,{}}}",
                error_fields(error)
            ),
        }
    }

    fn error_fields(error: LoopbackError) -> String {
        match error {
            LoopbackError::Open { stage, hresult } => {
                format!("\"stage\":\"{stage:?}\",\"hresult\":\"0x{hresult:08x}\"")
            }
            LoopbackError::Read { hresult } => {
                format!("\"stage\":\"read\",\"hresult\":\"0x{hresult:08x}\"")
            }
            other => format!("\"stage\":\"{other:?}\""),
        }
    }

    fn capture(mode: LoopbackMode) -> Result<Measure, LoopbackError> {
        let stop = StopSignal::new()?;
        let mut stream = LoopbackStream::open(mode, &stop)?;
        let mut samples = vec![0i16; CAPACITY_FRAMES * 2];
        let mut measure = Measure::default();
        let deadline = host_time_us() + CAPTURE_US;
        while host_time_us() < deadline {
            let packet = match stream.read(&mut samples, Duration::from_millis(50)) {
                Ok(Read::Packet(packet)) => packet,
                Ok(_) => continue,
                Err(error) => {
                    measure.read_failed = Some(error);
                    break;
                }
            };
            let now = host_time_us();
            measure.packets += 1;
            measure.frames.push(u64::from(packet.frames));
            let previous_frames = measure.last_position.map_or(0, |(_, frames)| frames);
            let position = (packet.device_position, packet.frames);
            if let Some((previous, frames)) = measure.last_position.replace(position) {
                let gap = packet.device_position != previous + u64::from(frames);
                measure.position_gaps += u64::from(gap);
                measure.continuity_breaks += u64::from(gap || packet.discontinuity);
                measure
                    .position_steps
                    .push(packet.device_position as i64 - previous as i64);
            }
            if let Some(previous) = measure.last_qpc.replace(packet.qpc_100ns) {
                let step = packet.qpc_100ns as i64 - previous as i64;
                measure.qpc_steps_100ns.push(step);
                let expected = i64::from(previous_frames) * 10_000_000 / i64::from(RATE);
                measure
                    .qpc_errors_100ns
                    .push((step - expected).unsigned_abs());
            }
            measure.discontinuity += u64::from(packet.discontinuity);
            measure.timestamp_error += u64::from(packet.timestamp_error);
            if packet.qpc_100ns == 0 {
                measure.zero_qpc += 1;
            } else if !packet.timestamp_error {
                measure.lags_us.push(now - (packet.qpc_100ns / 10) as i64);
            }
            if packet.silent {
                measure.silent += 1;
                measure.pending.clear();
                continue;
            }
            if let Some(last) = measure.last_sound_us.replace(now) {
                measure.intervals_us.push((now - last) as u64);
            }
            let count = packet.frames as usize * 2;
            measure.pending.extend_from_slice(&samples[..count]);
            analyse(&mut measure);
        }
        Ok(measure)
    }

    fn analyse(measure: &mut Measure) {
        while measure.pending.len() >= WINDOW_FRAMES * 2 {
            let left: Vec<f64> = measure.pending[..WINDOW_FRAMES * 2]
                .iter()
                .step_by(2)
                .map(|&sample| f64::from(sample))
                .collect();
            measure.pending.drain(..WINDOW_FRAMES * 2);
            measure.left_all.extend_from_slice(&left);
            measure.windows += 1;
            let peak = left
                .iter()
                .map(|sample| sample.abs() as u64)
                .max()
                .unwrap_or(0);
            measure.peak = measure.peak.max(peak);
            measure
                .magnitudes_a
                .push(magnitude(&left, TONE_A_HZ) as u64);
            measure
                .magnitudes_b
                .push(magnitude(&left, TONE_B_HZ) as u64);
            measure
                .magnitudes_control
                .push(magnitude(&left, CONTROL_HZ) as u64);
            let dominant = (1..=100)
                .map(|bin| (magnitude(&left, bin * 100) as u64, u64::from(bin * 100)))
                .max()
                .map_or(0, |(_, hz)| hz);
            measure.dominant_hz.push(dominant);
            measure.with_a += u64::from(magnitude(&left, TONE_A_HZ) > PRESENT_MAGNITUDE);
            measure.with_b += u64::from(magnitude(&left, TONE_B_HZ) > PRESENT_MAGNITUDE);
            measure.with_control += u64::from(magnitude(&left, CONTROL_HZ) > PRESENT_MAGNITUDE);
        }
    }

    /// Goertzel magnitude at `hz`, which is a whole bin of a 10 ms window.
    fn magnitude(window: &[f64], hz: u32) -> f64 {
        let omega = 2.0 * std::f64::consts::PI * f64::from(hz) / f64::from(RATE);
        let coefficient = 2.0 * omega.cos();
        let (mut previous, mut before) = (0.0, 0.0);
        for &sample in window {
            let current = sample + coefficient * previous - before;
            before = previous;
            previous = current;
        }
        (previous * previous + before * before - coefficient * previous * before).sqrt()
    }

    /// A tone's amplitude in sample units over the whole capture: its bin is a fraction of a
    /// hertz wide, so sound that is not a steady tone barely reaches it (a played tone reads
    /// near `AMPLITUDE`).
    fn level(samples: &[f64], hz: u32) -> u64 {
        if samples.is_empty() {
            return 0;
        }
        (2.0 * magnitude(samples, hz) / samples.len() as f64).round() as u64
    }

    fn percentile<T: Copy + Ord + Default>(values: &[T], fraction: f64) -> T {
        if values.is_empty() {
            return T::default();
        }
        let mut sorted = values.to_vec();
        sorted.sort_unstable();
        sorted[((sorted.len() - 1) as f64 * fraction).round() as usize]
    }

    fn share(count: u64, of: u64) -> f64 {
        if of == 0 {
            return 0.0;
        }
        (count as f64 / of as f64 * 1000.0).round() / 1000.0
    }

    fn print_measure(name: &str, m: &Measure) {
        println!(
            "{{\"phase\":\"{name}\",\"format_accepted\":true,\"packets\":{},\"silent\":{},\
             \"discontinuity\":{},\"timestamp_error\":{},\"zero_qpc\":{},\"position_gaps\":{},\
             \"frames_min\":{},\"frames_p50\":{},\"frames_max\":{},\
             \"interval_us_p10\":{},\"interval_us_p50\":{},\"interval_us_p90\":{},\"interval_us_max\":{},\
             \"lag_us_min\":{},\"lag_us_p50\":{},\"lag_us_p90\":{},\"lag_us_max\":{},\
             \"windows\":{},\"share_a\":{},\"share_b\":{},\"share_control\":{},\
             \"position_step_min\":{},\"position_step_p50\":{},\"position_step_max\":{},\
             \"qpc_step_100ns_p50\":{},\"magnitude_a_p50\":{},\"magnitude_b_p50\":{},\
             \"magnitude_control_p50\":{},\"dominant_hz_p50\":{},\"peak\":{},\
             \"level_a\":{},\"level_b\":{},\"level_control\":{},\
             \"qpc_error_us_p99\":{},\"qpc_error_us_max\":{},\"continuity_breaks\":{},\"blocks\":{}{}}}",
            m.packets,
            m.silent,
            m.discontinuity,
            m.timestamp_error,
            m.zero_qpc,
            m.position_gaps,
            percentile(&m.frames, 0.0),
            percentile(&m.frames, 0.5),
            percentile(&m.frames, 1.0),
            percentile(&m.intervals_us, 0.1),
            percentile(&m.intervals_us, 0.5),
            percentile(&m.intervals_us, 0.9),
            percentile(&m.intervals_us, 1.0),
            percentile(&m.lags_us, 0.0),
            percentile(&m.lags_us, 0.5),
            percentile(&m.lags_us, 0.9),
            percentile(&m.lags_us, 1.0),
            m.windows,
            share(m.with_a, m.windows),
            share(m.with_b, m.windows),
            share(m.with_control, m.windows),
            percentile(&m.position_steps, 0.0),
            percentile(&m.position_steps, 0.5),
            percentile(&m.position_steps, 1.0),
            percentile(&m.qpc_steps_100ns, 0.5),
            percentile(&m.magnitudes_a, 0.5),
            percentile(&m.magnitudes_b, 0.5),
            percentile(&m.magnitudes_control, 0.5),
            percentile(&m.dominant_hz, 0.5),
            m.peak,
            level(&m.left_all, TONE_A_HZ),
            level(&m.left_all, TONE_B_HZ),
            level(&m.left_all, CONTROL_HZ),
            percentile(&m.qpc_errors_100ns, 0.99) / 10,
            percentile(&m.qpc_errors_100ns, 1.0) / 10,
            m.continuity_breaks,
            m.blocks,
            m.read_failed.map_or(String::new(), |error| format!(
                ",\"read_failed\":{{{}}}",
                error_fields(error)
            )),
        );
    }
}
