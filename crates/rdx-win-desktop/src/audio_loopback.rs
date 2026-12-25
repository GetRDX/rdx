//! System sound capture of the Windows host (Windows Direct host design §4.10, issue #165):
//! WASAPI loopback in shared, event-driven mode at 48 kHz stereo PCM16, in
//! `native/audio_loopback.cpp`. A stream is opened, read and dropped on one thread, which owns
//! its COM apartment; a [`StopSignal`] ends a wait from any thread.

use std::fmt;

/// What a loopback stream captures.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LoopbackMode {
    /// Every process's sound but that of this process and its descendants (process loopback in
    /// exclude mode); it follows a change of the default device by itself.
    ExcludeProcessTree(u32),
    /// The mix of the default render endpoint. Its packet times are when the device will play
    /// the sound, not when it was captured; whether that shows as an offset to the counter is for
    /// P6 to decide (pending).
    Endpoint,
}

/// Where opening or reading a stream failed, with the system's HRESULT.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LoopbackError {
    Open {
        stage: OpenStage,
        hresult: i32,
    },
    Read {
        hresult: i32,
    },
    /// A packet larger than the read buffer.
    PacketTooLarge,
    /// The stop event could not be made.
    StopSignal,
    /// The capture thread could not start, or ended before it said whether capture opened.
    Thread,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OpenStage {
    Invalid,
    Com,
    Activate,
    Format,
    Service,
    Start,
    Unknown(i32),
}

impl fmt::Display for LoopbackError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Open { stage, hresult } => {
                write!(
                    f,
                    "sound capture could not open ({stage:?}, 0x{hresult:08x})"
                )
            }
            Self::Read { hresult } => write!(f, "sound capture failed (0x{hresult:08x})"),
            Self::PacketTooLarge => f.write_str("sound capture gave a packet over its bound"),
            Self::StopSignal => f.write_str("sound capture could not make its stop event"),
            Self::Thread => f.write_str("sound capture's thread did not start"),
        }
    }
}

impl std::error::Error for LoopbackError {}

#[cfg(windows)]
pub use capture::{LoopbackCapture, SoundSink};
#[cfg(windows)]
pub use system::{LoopbackStream, Packet, Read, StopSignal};

/// Interleaved samples in one block: 10 ms of 48 kHz stereo, left then right.
pub const BLOCK_SAMPLES: usize = 960;

#[cfg(windows)]
mod system {
    use super::blocks::PacketFacts;
    use super::{LoopbackError, LoopbackMode, OpenStage};
    use std::ffi::c_void;
    use std::marker::PhantomData;
    use std::ptr::NonNull;
    use std::time::Duration;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::Media::Audio::{
        AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY, AUDCLNT_BUFFERFLAGS_SILENT,
        AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR,
    };
    use windows_sys::Win32::System::Threading::SetEvent;

    const MODE_PROCESS_EXCLUDE: i32 = 1;
    const MODE_ENDPOINT: i32 = 2;
    const READ_TIMEOUT: i32 = 0;
    const READ_PACKET: i32 = 1;
    const READ_STOPPED: i32 = 2;
    const READ_TOO_LARGE: i32 = -2;

    #[repr(C)]
    #[derive(Default)]
    struct NativePacket {
        frames: u32,
        flags: u32,
        device_position: u64,
        qpc_position: u64,
    }

    unsafe extern "C" {
        fn rdx_loopback_open(
            mode: i32,
            process_id: u32,
            stop_event: *mut c_void,
            out: *mut *mut c_void,
            hresult: *mut i32,
        ) -> i32;
        fn rdx_loopback_read(
            stream: *mut c_void,
            samples: *mut i16,
            capacity_frames: u32,
            timeout_ms: u32,
            packet: *mut NativePacket,
            hresult: *mut i32,
        ) -> i32;
        fn rdx_loopback_close(stream: *mut c_void);
        fn rdx_loopback_stop_event() -> HANDLE;
    }

    /// Ends a stream's wait from any thread. It must outlive every stream opened with it.
    pub struct StopSignal(HANDLE);

    // SAFETY: an event handle may be signalled and closed from any thread.
    unsafe impl Send for StopSignal {}
    // SAFETY: SetEvent is thread-safe.
    unsafe impl Sync for StopSignal {}

    impl StopSignal {
        pub fn new() -> Result<Self, LoopbackError> {
            // SAFETY: makes a manual-reset, unnamed event that self then owns.
            let handle = unsafe { rdx_loopback_stop_event() };
            if handle.is_null() {
                return Err(LoopbackError::StopSignal);
            }
            Ok(Self(handle))
        }

        /// Every read from here on returns [`Read::Stopped`].
        pub fn signal(&self) {
            // SAFETY: the handle is a live event owned by self.
            unsafe { SetEvent(self.0) };
        }
    }

    impl Drop for StopSignal {
        fn drop(&mut self) {
            // SAFETY: the handle is owned by self and closed once.
            unsafe { CloseHandle(self.0) };
        }
    }

    /// One delivered packet's facts; its samples are in the caller's buffer.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct Packet {
        pub frames: u32,
        /// The packet is silence: nothing was copied.
        pub silent: bool,
        pub discontinuity: bool,
        /// `qpc_100ns` is not to be trusted.
        pub timestamp_error: bool,
        /// The stream position of the first frame, in frames.
        pub device_position: u64,
        /// The performance counter at the first frame, in 100 ns units.
        pub qpc_100ns: u64,
    }

    impl Packet {
        pub(super) fn facts(&self) -> PacketFacts {
            PacketFacts {
                frames: self.frames,
                device_position: self.device_position,
                silent: self.silent,
                discontinuity: self.discontinuity,
                timestamp_error: self.timestamp_error,
                qpc_100ns: self.qpc_100ns,
            }
        }
    }

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum Read {
        Packet(Packet),
        Timeout,
        Stopped,
    }

    /// An open loopback stream. Not Send: it lives on the thread that opened it.
    pub struct LoopbackStream<'stop> {
        raw: NonNull<c_void>,
        _stop: PhantomData<&'stop StopSignal>,
        _thread: PhantomData<*const ()>,
    }

    impl<'stop> LoopbackStream<'stop> {
        /// Opens and starts a stream asked for 48 kHz stereo PCM16.
        pub fn open(mode: LoopbackMode, stop: &'stop StopSignal) -> Result<Self, LoopbackError> {
            let (mode, process_id) = match mode {
                LoopbackMode::ExcludeProcessTree(id) => (MODE_PROCESS_EXCLUDE, id),
                LoopbackMode::Endpoint => (MODE_ENDPOINT, 0),
            };
            let mut raw = std::ptr::null_mut();
            let mut hresult = 0;
            // SAFETY: the out pointers are valid; the stop event outlives the stream ('stop).
            let stage =
                unsafe { rdx_loopback_open(mode, process_id, stop.0, &mut raw, &mut hresult) };
            match (stage, NonNull::new(raw)) {
                (0, Some(raw)) => Ok(Self {
                    raw,
                    _stop: PhantomData,
                    _thread: PhantomData,
                }),
                (stage, _) => Err(LoopbackError::Open {
                    stage: open_stage(stage),
                    hresult,
                }),
            }
        }

        /// Waits up to `timeout` for the next packet and copies its interleaved samples into
        /// `samples` (nothing for a silent packet).
        pub fn read(
            &mut self,
            samples: &mut [i16],
            timeout: Duration,
        ) -> Result<Read, LoopbackError> {
            let capacity = u32::try_from(samples.len() / 2).unwrap_or(u32::MAX);
            let timeout_ms = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX - 1);
            let mut packet = NativePacket::default();
            let mut hresult = 0;
            // SAFETY: the stream is live and this thread's; the buffer holds `capacity` frames.
            let status = unsafe {
                rdx_loopback_read(
                    self.raw.as_ptr(),
                    samples.as_mut_ptr(),
                    capacity,
                    timeout_ms,
                    &mut packet,
                    &mut hresult,
                )
            };
            match status {
                READ_PACKET => Ok(Read::Packet(Packet {
                    frames: packet.frames,
                    silent: packet.flags & AUDCLNT_BUFFERFLAGS_SILENT as u32 != 0,
                    discontinuity: packet.flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY as u32
                        != 0,
                    timestamp_error: packet.flags & AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR as u32 != 0,
                    device_position: packet.device_position,
                    qpc_100ns: packet.qpc_position,
                })),
                READ_TIMEOUT => Ok(Read::Timeout),
                READ_STOPPED => Ok(Read::Stopped),
                READ_TOO_LARGE => Err(LoopbackError::PacketTooLarge),
                _ => Err(LoopbackError::Read { hresult }),
            }
        }
    }

    impl Drop for LoopbackStream<'_> {
        fn drop(&mut self) {
            // SAFETY: the stream is live and closed once, on its own thread.
            unsafe { rdx_loopback_close(self.raw.as_ptr()) };
        }
    }

    fn open_stage(stage: i32) -> OpenStage {
        match stage {
            1 => OpenStage::Invalid,
            2 => OpenStage::Com,
            3 => OpenStage::Activate,
            4 => OpenStage::Format,
            5 => OpenStage::Service,
            6 => OpenStage::Start,
            other => OpenStage::Unknown(other),
        }
    }
}

#[cfg(windows)]
mod capture {
    use super::blocks::BlockAssembler;
    use super::system::{LoopbackStream, Read, StopSignal};
    use super::{LoopbackError, LoopbackMode, BLOCK_SAMPLES};
    use std::sync::{mpsc, Arc};
    use std::thread::{self, JoinHandle};
    use std::time::Duration;

    /// The largest packet read: 100 ms, five times the shared buffer.
    const CAPACITY_FRAMES: usize = 4_800;
    /// How long a read waits before it waits again; the stop event ends a wait at once.
    const READ_WAIT: Duration = Duration::from_millis(100);
    /// How long a read waits while a stream that gives nothing is gone on with as silence
    /// (`BlockAssembler::idle`): twice a packet's 10 ms, so that a stream that delivers wakes
    /// no extra turn.
    const SILENCE_WAIT: Duration = Duration::from_millis(20);

    /// Where captured sound goes. Both calls run on the capture thread.
    pub trait SoundSink: Send + 'static {
        /// One block of 10 ms: interleaved 48 kHz stereo, with its first sample's time on the
        /// host clock (`host_time_us`). Times only increase. While the stream gives nothing
        /// after sound, blocks of zeros go on from where it ended, for a second at most, each
        /// handed on some 20 ms after it ends. It must not block.
        fn block(&mut self, samples: &[i16; BLOCK_SAMPLES], first_sample_us: i64);
        /// Capture stopped by a fault; nothing follows.
        fn failed(&mut self, error: LoopbackError);
    }

    /// The system's sound without this process's own: process loopback excluding this
    /// process's tree (the design's primary; whether P6 keeps it over endpoint loopback is
    /// pending), on a thread of its own until dropped.
    pub struct LoopbackCapture {
        stop: Arc<StopSignal>,
        thread: Option<JoinHandle<()>>,
    }

    impl LoopbackCapture {
        /// Opens capture and returns once it runs, or with why it could not open.
        pub fn start(sink: impl SoundSink) -> Result<Self, LoopbackError> {
            let stop = Arc::new(StopSignal::new()?);
            let (opened_in, opened) = mpsc::sync_channel(1);
            let thread_stop = Arc::clone(&stop);
            let thread = thread::Builder::new()
                .name("rdx-sound-capture".into())
                .spawn(move || run(&thread_stop, sink, opened_in))
                .map_err(|_| LoopbackError::Thread)?;
            let answer = opened.recv().unwrap_or(Err(LoopbackError::Thread));
            match answer {
                Ok(()) => Ok(Self {
                    stop,
                    thread: Some(thread),
                }),
                Err(error) => {
                    let _ = thread.join();
                    Err(error)
                }
            }
        }
    }

    impl Drop for LoopbackCapture {
        /// Stops capture and waits for its thread; no sink call runs after this returns.
        fn drop(&mut self) {
            self.stop.signal();
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    fn run(
        stop: &StopSignal,
        mut sink: impl SoundSink,
        opened: mpsc::SyncSender<Result<(), LoopbackError>>,
    ) {
        let mode = LoopbackMode::ExcludeProcessTree(std::process::id());
        let mut stream = match LoopbackStream::open(mode, stop) {
            Ok(stream) => stream,
            Err(error) => {
                let _ = opened.send(Err(error));
                return;
            }
        };
        let _ = opened.send(Ok(()));
        let mut buffer = vec![0i16; CAPACITY_FRAMES * 2];
        let mut assembler = BlockAssembler::default();
        loop {
            let wait = if assembler.is_filling() {
                SILENCE_WAIT
            } else {
                READ_WAIT
            };
            match stream.read(&mut buffer, wait) {
                Ok(Read::Packet(packet)) => {
                    let samples = &buffer[..packet.frames as usize * 2];
                    assembler.push(packet.facts(), samples, &mut |block, time| {
                        sink.block(block, time)
                    });
                }
                // While nothing plays the stream may give no packet at all: it goes on as
                // silence, so that the sender sees silent blocks and pauses.
                Ok(Read::Timeout) => {
                    let now_us = crate::direct_encoder::host_time_us();
                    assembler.idle(now_us, &mut |block, time| sink.block(block, time));
                }
                Ok(Read::Stopped) => return,
                Err(error) => {
                    sink.failed(error);
                    return;
                }
            }
        }
    }
}

#[cfg(any(windows, test))]
mod blocks {
    //! Packets to 10 ms blocks: what the capture thread hands on, with each block's
    //! first-sample time on the host clock (`host_time_us`, the performance counter in µs).

    pub(crate) use super::BLOCK_SAMPLES;

    /// Frames in one block: 10 ms at 48 kHz.
    pub(crate) const BLOCK_FRAMES: usize = BLOCK_SAMPLES / 2;
    const RATE: i64 = 48_000;
    /// How far in the past a block of made-up silence must lie before it is handed on: a
    /// packet that is only late (P6 measured its first sample about 10 ms before it is
    /// delivered) still finds its time free.
    pub(crate) const FILL_LAG_US: i64 = 20_000;
    /// How far back silence may still be handed on: the capture thread asks every 20 ms while
    /// it fills, so only a thread that was held up (the computer slept) finds more missing.
    /// What lies further back is let go, and the zeros go on from [`FILL_LAG_US`] before the
    /// host clock, so the sender is never given a burst of blocks long past.
    pub(crate) const FILL_CATCH_UP_US: i64 = 100_000;
    /// Blocks of made-up silence after the last packet: one second, five times the 200 ms of
    /// silent blocks after which the Direct sender pauses, so that it pauses also when a few
    /// are lost on the way. After that nothing is handed on until a packet comes.
    pub(crate) const FILL_LIMIT_BLOCKS: usize = 100;
    /// One packet's facts as WASAPI gave them.
    #[derive(Clone, Copy, Debug)]
    pub(crate) struct PacketFacts {
        pub(crate) frames: u32,
        /// The stream position of the packet's first frame, in frames.
        pub(crate) device_position: u64,
        pub(crate) silent: bool,
        pub(crate) discontinuity: bool,
        pub(crate) timestamp_error: bool,
        /// The performance counter at the packet's first frame, in 100 ns units.
        pub(crate) qpc_100ns: u64,
    }

    /// Fills one block at a time from contiguous packets. A packet with no trustworthy time, or
    /// one that does not continue where the previous one ended (by stream position, or flagged
    /// as a discontinuity), drops the part block, so every block holds 10 ms of contiguous
    /// sound timed at its first frame. A silent packet counts as that many frames of zeros:
    /// the counter gives only the time, so its jitter never stops a block. Whether to send
    /// silence is for the sender, which sees blocks of zeros.
    pub(crate) struct BlockAssembler {
        samples: [i16; BLOCK_SAMPLES],
        filled: usize,
        block_us: i64,
        /// The stream position the next packet must start at, while the stream is contiguous.
        expected_position: Option<u64>,
        last_sent_us: i64,
        /// The time of the frame after the last one taken, while the stream has a time that
        /// silence can go on from: none before the first packet and after a broken one.
        silence_from_us: Option<i64>,
        /// Blocks of silence made up since the last packet.
        silence_blocks: usize,
    }

    impl Default for BlockAssembler {
        fn default() -> Self {
            Self {
                samples: [0; BLOCK_SAMPLES],
                filled: 0,
                block_us: 0,
                expected_position: None,
                last_sent_us: i64::MIN,
                silence_from_us: None,
                silence_blocks: 0,
            }
        }
    }

    fn frames_us(frames: usize) -> i64 {
        frames as i64 * 1_000_000 / RATE
    }

    impl BlockAssembler {
        /// Takes one packet's interleaved samples (none needed for a silent one) and hands on every
        /// block it completes.
        pub(crate) fn push(
            &mut self,
            packet: PacketFacts,
            samples: &[i16],
            emit: &mut dyn FnMut(&[i16; BLOCK_SAMPLES], i64),
        ) {
            let frames = packet.frames as usize;
            let usable = !packet.timestamp_error
                && packet.qpc_100ns != 0
                && (packet.silent || samples.len() >= frames * 2);
            if !usable {
                self.break_stream();
                return;
            }
            self.silence_blocks = 0;
            self.take(packet, samples, emit);
        }

        /// Whether a stream that gives nothing now would be gone on with as silence: after a
        /// packet with a time, until [`FILL_LIMIT_BLOCKS`] of it were handed on.
        pub(crate) fn is_filling(&self) -> bool {
            self.silence_from_us.is_some() && self.silence_blocks < FILL_LIMIT_BLOCKS
        }

        /// No packet came, and the host clock reads `now_us`. While [`Self::is_filling`], the
        /// stream goes on as silence from where it ended: the part block is completed with
        /// zeros and whole blocks of zeros follow, each handed on once it ends
        /// [`FILL_LAG_US`] before `now_us`, under the rules of a silent packet. A packet that
        /// comes after does not continue them: it starts a block of its own. Silence further
        /// back than [`FILL_CATCH_UP_US`] is let go with the part block, and the zeros go on
        /// from [`FILL_LAG_US`] before `now_us`.
        pub(crate) fn idle(
            &mut self,
            now_us: i64,
            emit: &mut dyn FnMut(&[i16; BLOCK_SAMPLES], i64),
        ) {
            let (Some(from_us), Some(position)) = (self.silence_from_us, self.expected_position)
            else {
                return;
            };
            if !self.is_filling() {
                return;
            }
            let until_us = now_us.saturating_sub(FILL_LAG_US);
            if until_us.saturating_sub(from_us) > FILL_CATCH_UP_US {
                self.filled = 0;
                self.silence_from_us = Some(until_us);
                return;
            }
            let elapsed = usize::try_from(until_us.saturating_sub(from_us)).unwrap_or(0);
            let available = elapsed.saturating_mul(RATE as usize) / 1_000_000;
            let blocks = ((self.filled + available) / BLOCK_FRAMES)
                .min(FILL_LIMIT_BLOCKS - self.silence_blocks);
            if blocks == 0 {
                return;
            }
            // At least one block: more frames than the part block holds.
            let frames = blocks * BLOCK_FRAMES - self.filled;
            let silence = PacketFacts {
                frames: frames as u32,
                device_position: position,
                silent: true,
                discontinuity: false,
                timestamp_error: false,
                qpc_100ns: from_us as u64 * 10,
            };
            self.silence_blocks += blocks;
            self.take(silence, &[], emit);
        }

        /// Takes a usable packet's frames into blocks.
        fn take(
            &mut self,
            packet: PacketFacts,
            samples: &[i16],
            emit: &mut dyn FnMut(&[i16; BLOCK_SAMPLES], i64),
        ) {
            let frames = packet.frames as usize;
            let start_us = (packet.qpc_100ns / 10) as i64;
            self.silence_from_us = Some(start_us + frames_us(frames));
            let continues = self.expected_position == Some(packet.device_position);
            if packet.discontinuity || !continues {
                self.filled = 0;
            }
            self.expected_position = Some(packet.device_position + u64::from(packet.frames));
            let mut taken = 0;
            while taken < frames {
                if self.filled == 0 {
                    self.block_us = start_us + frames_us(taken);
                }
                let count = (BLOCK_FRAMES - self.filled).min(frames - taken);
                let target = &mut self.samples[self.filled * 2..(self.filled + count) * 2];
                if packet.silent {
                    target.fill(0);
                } else {
                    target.copy_from_slice(&samples[taken * 2..(taken + count) * 2]);
                }
                self.filled += count;
                taken += count;
                if self.filled == BLOCK_FRAMES {
                    self.filled = 0;
                    if self.block_us > self.last_sent_us {
                        self.last_sent_us = self.block_us;
                        emit(&self.samples, self.block_us);
                    }
                }
            }
        }

        fn break_stream(&mut self) {
            self.filled = 0;
            self.expected_position = None;
            self.silence_from_us = None;
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// A packet at `time_us` on the host clock (100 ns units, as WASAPI states it) whose
        /// first frame is stream frame `position`.
        fn packet(frames: u32, time_us: i64, position: u64) -> PacketFacts {
            PacketFacts {
                frames,
                device_position: position,
                silent: false,
                discontinuity: false,
                timestamp_error: false,
                qpc_100ns: time_us as u64 * 10,
            }
        }

        /// Interleaved samples counting up from `first`, so order and loss show.
        fn ramp(first: i16, frames: u32) -> Vec<i16> {
            (0..frames as i32 * 2)
                .map(|i| first.wrapping_add(i as i16))
                .collect()
        }

        #[derive(Default)]
        struct Blocks(Vec<(Vec<i16>, i64)>);

        impl Blocks {
            fn feed(
                &mut self,
                assembler: &mut BlockAssembler,
                facts: PacketFacts,
                samples: &[i16],
            ) {
                assembler.push(facts, samples, &mut |block, time| {
                    self.0.push((block.to_vec(), time))
                });
            }

            fn times(&self) -> Vec<i64> {
                self.0.iter().map(|(_, time)| *time).collect()
            }
        }

        #[test]
        fn whole_packets_become_blocks_timed_by_the_performance_counter() {
            let mut assembler = BlockAssembler::default();
            let mut blocks = Blocks::default();
            blocks.feed(&mut assembler, packet(480, 5_000_000, 0), &ramp(0, 480));
            blocks.feed(&mut assembler, packet(480, 5_010_000, 480), &ramp(960, 480));
            assert_eq!(blocks.times(), [5_000_000, 5_010_000]);
            assert_eq!(blocks.0[0].0, ramp(0, 480));
            assert_eq!(blocks.0[1].0, ramp(960, 480));
        }

        #[test]
        fn packets_of_other_sizes_join_and_split_with_each_block_timed_at_its_first_frame() {
            let mut assembler = BlockAssembler::default();
            let mut blocks = Blocks::default();
            // 300 + 300 + 360 frames: a block ends inside the second packet and the next
            // inside the third. 300 frames are 6250 us.
            blocks.feed(&mut assembler, packet(300, 1_000_000, 0), &ramp(0, 300));
            blocks.feed(&mut assembler, packet(300, 1_006_250, 300), &ramp(600, 300));
            blocks.feed(
                &mut assembler,
                packet(360, 1_012_500, 600),
                &ramp(1200, 360),
            );
            assert_eq!(blocks.times(), [1_000_000, 1_010_000]);
            assert_eq!(blocks.0[0].0, ramp(0, 480));
            assert_eq!(blocks.0[1].0, ramp(960, 480));
        }

        #[test]
        fn one_packet_can_complete_two_blocks_and_leave_a_part_block() {
            let mut assembler = BlockAssembler::default();
            let mut blocks = Blocks::default();
            blocks.feed(&mut assembler, packet(240, 8_000_000, 0), &ramp(0, 240));
            // 960 frames after 240: blocks end at frames 480 and 960, 240 frames stay.
            blocks.feed(&mut assembler, packet(960, 8_005_000, 240), &ramp(480, 960));
            assert_eq!(blocks.times(), [8_000_000, 8_010_000]);
            assert_eq!(blocks.0[0].0, ramp(0, 480));
            assert_eq!(blocks.0[1].0, ramp(960, 480));
            blocks.feed(
                &mut assembler,
                packet(240, 8_025_000, 1200),
                &ramp(2400, 240),
            );
            assert_eq!(blocks.times().len(), 3);
            assert_eq!(blocks.0[2].0, ramp(1920, 480));
        }

        #[test]
        fn a_silent_packet_is_zeros_that_complete_the_part_block_before_it() {
            let mut assembler = BlockAssembler::default();
            let mut blocks = Blocks::default();
            blocks.feed(&mut assembler, packet(240, 2_000_000, 0), &ramp(1, 240));
            let silent = PacketFacts {
                silent: true,
                ..packet(480, 2_005_000, 240)
            };
            blocks.feed(&mut assembler, silent, &[]);
            blocks.feed(&mut assembler, packet(480, 2_015_000, 720), &ramp(7, 480));
            assert_eq!(blocks.times(), [2_000_000, 2_010_000]);
            let mut first = ramp(1, 240);
            first.resize(BLOCK_SAMPLES, 0);
            assert_eq!(blocks.0[0].0, first);
            let mut second = vec![0; 480];
            second.extend(ramp(7, 240));
            assert_eq!(blocks.0[1].0, second);
        }

        #[test]
        fn a_break_in_the_stream_starts_a_new_block_at_the_next_packet() {
            let flagged = PacketFacts {
                discontinuity: true,
                ..packet(480, 3_005_000, 240)
            };
            // A position that skips frames: packets were lost.
            let skipped = packet(480, 3_005_000, 1_000);
            for broken in [flagged, skipped] {
                let mut assembler = BlockAssembler::default();
                let mut blocks = Blocks::default();
                blocks.feed(&mut assembler, packet(240, 3_000_000, 0), &ramp(0, 240));
                blocks.feed(&mut assembler, broken, &ramp(100, 480));
                let start = (broken.qpc_100ns / 10) as i64;
                assert_eq!(blocks.times(), [start], "{broken:?}");
                assert_eq!(blocks.0[0].0, ramp(100, 480));
            }
        }

        #[test]
        fn counter_jitter_between_contiguous_packets_does_not_stop_a_block() {
            let mut assembler = BlockAssembler::default();
            let mut blocks = Blocks::default();
            blocks.feed(&mut assembler, packet(240, 4_000_000, 0), &ramp(0, 240));
            blocks.feed(&mut assembler, packet(480, 4_012_000, 240), &ramp(480, 480));
            assert_eq!(blocks.times(), [4_000_000]);
            assert_eq!(blocks.0[0].0, ramp(0, 480));
        }

        #[test]
        fn a_packet_without_a_trustworthy_time_sends_nothing() {
            let mut assembler = BlockAssembler::default();
            let mut blocks = Blocks::default();
            let flagged = PacketFacts {
                timestamp_error: true,
                ..packet(480, 6_000_000, 0)
            };
            let zero = PacketFacts {
                qpc_100ns: 0,
                ..packet(480, 6_010_000, 480)
            };
            blocks.feed(&mut assembler, flagged, &ramp(0, 480));
            blocks.feed(&mut assembler, zero, &ramp(0, 480));
            assert!(blocks.0.is_empty());
            blocks.feed(&mut assembler, packet(480, 6_020_000, 960), &ramp(0, 480));
            assert_eq!(blocks.times(), [6_020_000]);
        }

        #[test]
        fn a_timestamp_error_in_a_part_block_drops_it_and_the_next_packet_starts_afresh() {
            let mut assembler = BlockAssembler::default();
            let mut blocks = Blocks::default();
            blocks.feed(&mut assembler, packet(240, 9_000_000, 0), &ramp(0, 240));
            let flagged = PacketFacts {
                timestamp_error: true,
                ..packet(240, 9_005_000, 240)
            };
            blocks.feed(&mut assembler, flagged, &ramp(240, 240));
            // Contiguous by position, but the stream was broken: it starts a block of its own.
            blocks.feed(&mut assembler, packet(480, 9_010_000, 480), &ramp(500, 480));
            assert_eq!(blocks.times(), [9_010_000]);
            assert_eq!(blocks.0[0].0, ramp(500, 480));
        }

        /// Blocks of zeros the assembler hands on when `idle` is called at each of `times`.
        fn idle_at(assembler: &mut BlockAssembler, blocks: &mut Blocks, times: &[i64]) {
            for now in times {
                assembler.idle(*now, &mut |block, time| {
                    blocks.0.push((block.to_vec(), time))
                });
            }
        }

        /// Unit 8b: WASAPI may deliver no packet at all while nothing plays, and the sender
        /// sends PAUSE only after 200 ms of silent blocks it is given. After sound, a stream
        /// that gives nothing goes on as zeros, 10 ms apart from where the sound ended, each
        /// handed on only once it lies [`FILL_LAG_US`] in the past, so that a packet that is
        /// merely late is not overtaken by them.
        #[test]
        fn after_sound_a_stream_that_gives_nothing_goes_on_as_silence() {
            let mut assembler = BlockAssembler::default();
            let mut blocks = Blocks::default();
            blocks.feed(&mut assembler, packet(480, 1_000_000, 0), &ramp(1, 480));
            blocks.feed(&mut assembler, packet(480, 1_010_000, 480), &ramp(9, 480));
            // The sound ends at 1_020_000. A late packet is still possible within the lag.
            idle_at(
                &mut assembler,
                &mut blocks,
                &[1_020_000, 1_030_000 + FILL_LAG_US - 1],
            );
            assert_eq!(blocks.times(), [1_000_000, 1_010_000], "nothing yet");
            idle_at(&mut assembler, &mut blocks, &[1_030_000 + FILL_LAG_US]);
            assert_eq!(blocks.times()[2..], [1_020_000]);
            idle_at(&mut assembler, &mut blocks, &[1_065_000 + FILL_LAG_US]);
            assert_eq!(
                blocks.times()[2..],
                [1_020_000, 1_030_000, 1_040_000, 1_050_000]
            );
            assert!(blocks.0[2..]
                .iter()
                .all(|(block, _)| block.iter().all(|s| *s == 0)));
        }

        /// The part block the sound left is completed with zeros at its own time, and the
        /// zeros go on for a second at most: long enough for the sender to pause, after which
        /// nothing more is handed on until a packet comes.
        #[test]
        fn silence_completes_the_part_block_and_stops_after_a_second() {
            let mut assembler = BlockAssembler::default();
            let mut blocks = Blocks::default();
            blocks.feed(&mut assembler, packet(240, 2_000_000, 0), &ramp(3, 240));
            assert!(assembler.is_filling());
            // The capture thread asks every 20 ms while it fills, for well over a second.
            let turns: Vec<i64> = (1..=70).map(|turn| 2_000_000 + turn * 20_000).collect();
            idle_at(&mut assembler, &mut blocks, &turns);
            assert_eq!(blocks.0.len(), FILL_LIMIT_BLOCKS);
            let mut first = ramp(3, 240);
            first.resize(BLOCK_SAMPLES, 0);
            assert_eq!(blocks.0[0], (first, 2_000_000));
            let expected: Vec<i64> = (0..FILL_LIMIT_BLOCKS as i64)
                .map(|block| 2_000_000 + block * 10_000)
                .collect();
            assert_eq!(blocks.times(), expected);
            assert!(!assembler.is_filling());
        }

        /// Review of unit 8b: a capture thread that was held up (the computer slept) does not
        /// hand on the silence it missed, which would reach the sender as a burst of blocks
        /// long past. Silence further back than [`FILL_CATCH_UP_US`] is let go, with the part
        /// block, and the zeros go on from [`FILL_LAG_US`] before the host clock.
        #[test]
        fn silence_missed_in_a_stall_is_never_sent_late() {
            let mut assembler = BlockAssembler::default();
            let mut blocks = Blocks::default();
            blocks.feed(&mut assembler, packet(240, 4_000_000, 0), &ramp(3, 240));
            let woke = 4_000_000 + 10_000_000;
            idle_at(&mut assembler, &mut blocks, &[woke]);
            assert_eq!(
                blocks.times(),
                [] as [i64; 0],
                "nothing from before the stall"
            );
            assert!(assembler.is_filling());
            idle_at(&mut assembler, &mut blocks, &[woke + 30_000]);
            let resumed = woke - FILL_LAG_US;
            // 30 ms later, the three blocks that end by then less the lag.
            assert_eq!(
                blocks.times(),
                [resumed, resumed + 10_000, resumed + 20_000]
            );
            assert!(blocks
                .0
                .iter()
                .all(|(block, _)| block.iter().all(|s| *s == 0)));
        }

        /// Silence is said only after sound with a time that can be trusted: never before the
        /// first packet, and never after a packet without a trustworthy time, until the next
        /// one that has one.
        #[test]
        fn no_silence_is_made_up_without_a_trusted_time_to_go_on_from() {
            let mut assembler = BlockAssembler::default();
            let mut blocks = Blocks::default();
            assert!(!assembler.is_filling());
            idle_at(&mut assembler, &mut blocks, &[5_000_000]);
            blocks.feed(&mut assembler, packet(480, 5_000_000, 0), &ramp(0, 480));
            let flagged = PacketFacts {
                timestamp_error: true,
                ..packet(480, 5_010_000, 480)
            };
            blocks.feed(&mut assembler, flagged, &ramp(0, 480));
            assert!(!assembler.is_filling());
            idle_at(&mut assembler, &mut blocks, &[6_000_000]);
            assert_eq!(blocks.times(), [5_000_000]);
            blocks.feed(&mut assembler, packet(480, 6_000_000, 960), &ramp(0, 480));
            idle_at(&mut assembler, &mut blocks, &[6_020_000 + FILL_LAG_US]);
            assert_eq!(blocks.times(), [5_000_000, 6_000_000, 6_010_000]);
        }

        /// Sound that comes back after made-up silence starts a block of its own at its own
        /// time, later than the silence, and the zeros start again from a second at most once
        /// it ends.
        #[test]
        fn sound_after_made_up_silence_starts_afresh_at_its_own_time() {
            let mut assembler = BlockAssembler::default();
            let mut blocks = Blocks::default();
            blocks.feed(&mut assembler, packet(480, 3_000_000, 0), &ramp(0, 480));
            idle_at(&mut assembler, &mut blocks, &[3_030_000 + FILL_LAG_US]);
            assert_eq!(blocks.times(), [3_000_000, 3_010_000, 3_020_000]);
            // The stream's position did not move while it gave nothing.
            blocks.feed(&mut assembler, packet(240, 3_045_000, 480), &ramp(5, 240));
            blocks.feed(&mut assembler, packet(240, 3_050_000, 720), &ramp(485, 240));
            assert_eq!(blocks.times()[3..], [3_045_000]);
            assert_eq!(blocks.0[3].0, ramp(5, 480));
            assert!(assembler.is_filling());
            idle_at(&mut assembler, &mut blocks, &[3_065_000 + FILL_LAG_US]);
            assert_eq!(blocks.times()[4..], [3_055_000]);
        }

        #[test]
        fn a_block_never_goes_out_at_or_before_the_last_one_sent() {
            // The mailbox refuses a block out of order, and its refusal ends capture.
            let mut assembler = BlockAssembler::default();
            let mut blocks = Blocks::default();
            blocks.feed(&mut assembler, packet(480, 7_000_000, 0), &ramp(0, 480));
            blocks.feed(&mut assembler, packet(480, 7_000_000, 480), &ramp(0, 480));
            blocks.feed(&mut assembler, packet(480, 6_990_000, 960), &ramp(0, 480));
            blocks.feed(&mut assembler, packet(480, 7_000_001, 1_440), &ramp(0, 480));
            assert_eq!(blocks.times(), [7_000_000, 7_000_001]);
        }
    }
}
