//! The host's unit of sound: one 10 ms block of 48 kHz stereo PCM. A WebRTC peer and a
//! Direct session both take it, so it needs no media library.

use std::fmt;

/// A block's timestamp was not a positive capture-clock time the media library can take.
#[derive(Debug, PartialEq, Eq)]
pub struct InvalidAudio;

impl fmt::Display for InvalidAudio {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("invalid audio block timestamp")
    }
}

impl std::error::Error for InvalidAudio {}

/// One 10 ms block of 48 kHz stereo signed PCM, ordered left then right.
pub struct StereoPcm10ms {
    samples: [i16; 960],
    timestamp_us: i64,
}

impl StereoPcm10ms {
    pub fn new(samples: [i16; 960], timestamp_us: i64) -> Result<Self, InvalidAudio> {
        if timestamp_us <= 0 || timestamp_us > i64::MAX / 2000 {
            return Err(InvalidAudio);
        }
        Ok(Self {
            samples,
            timestamp_us,
        })
    }

    pub fn timestamp_us(&self) -> i64 {
        self.timestamp_us
    }

    /// The block's interleaved samples, left then right.
    pub fn samples(&self) -> &[i16; 960] {
        &self.samples
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_block_takes_only_a_positive_timestamp_the_library_can_scale() {
        assert_eq!(StereoPcm10ms::new([0; 960], 0).err(), Some(InvalidAudio));
        assert_eq!(StereoPcm10ms::new([0; 960], -1).err(), Some(InvalidAudio));
        assert_eq!(
            StereoPcm10ms::new([0; 960], i64::MAX / 2000 + 1).err(),
            Some(InvalidAudio)
        );
        let block = StereoPcm10ms::new([7; 960], i64::MAX / 2000).unwrap();
        assert_eq!(block.timestamp_us(), i64::MAX / 2000);
        assert_eq!(block.samples(), &[7; 960]);
    }
}
