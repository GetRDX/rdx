//! The pull of the output device's real-time callback (§6.4): `frames` frames of interleaved
//! 48 kHz stereo `f32`, always all of them, silence when there is nothing to play. Mute
//! outputs zeros and skips decoding; volume is a gain of 0 to 1 with a 5 ms ramp (both set
//! through the buffer's [`Control`](crate::Control)). It takes no lock, allocates and frees
//! nothing, and accepts any number of frames per call.

use crate::buffer::Buffer;
use crate::CHANNELS;

/// Fills `out` and gives the frames filled: all of them. A sample left over after the last
/// whole frame is zeroed. `output_time_us` is when the first frame reaches the device, on
/// the viewer core's clock, the clock the receive thread stamps arrivals with.
pub fn render(buffer: &mut Buffer, out: &mut [f32], output_time_us: i64) -> usize {
    let frames = out.len() / CHANNELS;
    let (whole, rest) = out.split_at_mut(frames * CHANNELS);
    buffer.render_into(whole, output_time_us);
    rest.fill(0.0);
    frames
}
