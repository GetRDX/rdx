//! Exact Rust mirror of the frozen Windows ACX virtual microphone driver ABI in
//! `native/windows/virtmic/public_ioctl.h`.
//!
//! Freezing this ABI decouples Microsoft Partner Center Attestation Signing of
//! `rdx_virtmic.sys` from regular user-mode `rdx-host.exe` releases. Compile-time
//! assertions and unit tests guard exact sizes, field offsets, GUID bytes, and IOCTL codes.

/// Win32 GUID layout matching `<guiddef.h>` (`_GUID`).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Guid {
    pub data1: u32,
    pub data2: u16,
    pub data3: u16,
    pub data4: [u8; 8],
}

/// Private exclusive control/injection PnP device interface exposed by `rdx_virtmic.sys`:
/// `{21A9F9FF-79DC-4815-A6FA-AA8B26437207}`.
pub const GUID_DEVINTERFACE_RDX_VIRTMIC_CONTROL: Guid = Guid {
    data1: 0x21a9_f9ff,
    data2: 0x79dc,
    data3: 0x4815,
    data4: [0xa6, 0xfa, 0xaa, 0x8b, 0x26, 0x43, 0x72, 0x07],
};

/// Frozen ABI & driver version constants.
pub const RDX_VIRTMIC_ABI_VERSION: u32 = 1;
pub const RDX_VIRTMIC_DRIVER_VERSION_MAJOR: u32 = 1;
pub const RDX_VIRTMIC_DRIVER_VERSION_MINOR: u32 = 0;
pub const RDX_VIRTMIC_DRIVER_VERSION: u32 =
    (RDX_VIRTMIC_DRIVER_VERSION_MAJOR << 16) | RDX_VIRTMIC_DRIVER_VERSION_MINOR;

/// Unique root-enumerated Hardware ID and audio endpoint display name.
pub const RDX_VIRTMIC_HARDWARE_ID: &str = r"ROOT\RDXVirtualMic";
pub const RDX_VIRTMIC_ENDPOINT_NAME: &str = "RDX Microphone";

/// Audio stream & kernel ring buffer constants (48 kHz mono).
pub const RDX_VIRTMIC_SAMPLE_RATE: u32 = 48_000;
pub const RDX_VIRTMIC_CHANNELS: u32 = 1;
pub const RDX_VIRTMIC_BITS_PER_SAMPLE_S16: u32 = 16;
pub const RDX_VIRTMIC_BITS_PER_SAMPLE_F32: u32 = 32;
pub const RDX_VIRTMIC_FRAME_10MS: u32 = 480;
pub const RDX_VIRTMIC_FRAME_20MS: u32 = 960;
pub const RDX_VIRTMIC_MAX_WRITE_FRAMES: u32 = 1_920;
pub const RDX_VIRTMIC_RING_CAPACITY_FRAMES: u32 = 9_600;
pub const RDX_VIRTMIC_FADE_FRAMES: u32 = 240;

/// PCM sample format tags for [`RdxVirtMicWritePcmHeader::format`].
pub const RDX_VIRTMIC_FORMAT_PCM_S16: u32 = 1;
pub const RDX_VIRTMIC_FORMAT_PCM_F32: u32 = 2;

/// Optional bitflags for [`RdxVirtMicState::flags`].
pub const RDX_VIRTMIC_STATE_FLAG_NONE: u32 = 0x0000_0000;
pub const RDX_VIRTMIC_STATE_FLAG_FLUSH: u32 = 0x0000_0001;
pub const RDX_VIRTMIC_STATE_VALID_FLAGS: u32 = RDX_VIRTMIC_STATE_FLAG_FLUSH;

/// Windows `CTL_CODE` constants (`<winioctl.h>`).
pub const FILE_DEVICE_SOUND: u32 = 0x0000_001d;
pub const METHOD_BUFFERED: u32 = 0;
pub const FILE_READ_ACCESS: u32 = 0x0001;
pub const FILE_WRITE_ACCESS: u32 = 0x0002;

pub const RDX_VIRTMIC_IOCTL_FUNC_GET_INFO: u32 = 0x800;
pub const RDX_VIRTMIC_IOCTL_FUNC_SET_STATE: u32 = 0x801;
pub const RDX_VIRTMIC_IOCTL_FUNC_WRITE_PCM: u32 = 0x802;

pub const fn ctl_code(device_type: u32, function: u32, method: u32, access: u32) -> u32 {
    (device_type << 16) | (access << 14) | (function << 2) | method
}

pub const IOCTL_RDX_VIRTMIC_GET_INFO: u32 = ctl_code(
    FILE_DEVICE_SOUND,
    RDX_VIRTMIC_IOCTL_FUNC_GET_INFO,
    METHOD_BUFFERED,
    FILE_READ_ACCESS,
);
pub const IOCTL_RDX_VIRTMIC_SET_STATE: u32 = ctl_code(
    FILE_DEVICE_SOUND,
    RDX_VIRTMIC_IOCTL_FUNC_SET_STATE,
    METHOD_BUFFERED,
    FILE_WRITE_ACCESS,
);
pub const IOCTL_RDX_VIRTMIC_WRITE_PCM: u32 = ctl_code(
    FILE_DEVICE_SOUND,
    RDX_VIRTMIC_IOCTL_FUNC_WRITE_PCM,
    METHOD_BUFFERED,
    FILE_WRITE_ACCESS,
);

/// Output payload for `IOCTL_RDX_VIRTMIC_GET_INFO` (32 bytes, naturally aligned).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RdxVirtMicInfo {
    pub abi_version: u32,
    pub driver_version: u32,
    pub sample_rate: u32,
    pub channels: u32,
    pub bits_per_sample: u32,
    pub active_readers: u32,
    pub jack_connected: u32,
    pub armed: u32,
}

/// Input payload for `IOCTL_RDX_VIRTMIC_SET_STATE` (16 bytes, naturally aligned).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RdxVirtMicState {
    pub armed: u32,
    pub jack_connected: u32,
    pub sample_rate: u32,
    pub flags: u32,
}

/// Input prefix for `IOCTL_RDX_VIRTMIC_WRITE_PCM` (16 bytes, naturally aligned).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RdxVirtMicWritePcmHeader {
    pub format: u32,
    pub frame_count: u32,
    pub flags: u32,
    pub sequence: u32,
}

/// Output payload for `IOCTL_RDX_VIRTMIC_WRITE_PCM` (32 bytes, naturally aligned).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RdxVirtMicWritePcmResult {
    pub ring_fill_frames: u32,
    pub ring_capacity_frames: u32,
    pub wavert_position_frames: u64,
    pub underruns: u64,
    pub overruns: u64,
}

// Compile-time ABI layout & IOCTL value invariants.
const _: () = {
    assert!(std::mem::size_of::<Guid>() == 16);
    assert!(std::mem::size_of::<RdxVirtMicInfo>() == 32);
    assert!(std::mem::size_of::<RdxVirtMicState>() == 16);
    assert!(std::mem::size_of::<RdxVirtMicWritePcmHeader>() == 16);
    assert!(std::mem::size_of::<RdxVirtMicWritePcmResult>() == 32);

    assert!(std::mem::offset_of!(RdxVirtMicInfo, abi_version) == 0);
    assert!(std::mem::offset_of!(RdxVirtMicInfo, driver_version) == 4);
    assert!(std::mem::offset_of!(RdxVirtMicInfo, sample_rate) == 8);
    assert!(std::mem::offset_of!(RdxVirtMicInfo, channels) == 12);
    assert!(std::mem::offset_of!(RdxVirtMicInfo, bits_per_sample) == 16);
    assert!(std::mem::offset_of!(RdxVirtMicInfo, active_readers) == 20);
    assert!(std::mem::offset_of!(RdxVirtMicInfo, jack_connected) == 24);
    assert!(std::mem::offset_of!(RdxVirtMicInfo, armed) == 28);

    assert!(std::mem::offset_of!(RdxVirtMicState, armed) == 0);
    assert!(std::mem::offset_of!(RdxVirtMicState, jack_connected) == 4);
    assert!(std::mem::offset_of!(RdxVirtMicState, sample_rate) == 8);
    assert!(std::mem::offset_of!(RdxVirtMicState, flags) == 12);

    assert!(std::mem::offset_of!(RdxVirtMicWritePcmHeader, format) == 0);
    assert!(std::mem::offset_of!(RdxVirtMicWritePcmHeader, frame_count) == 4);
    assert!(std::mem::offset_of!(RdxVirtMicWritePcmHeader, flags) == 8);
    assert!(std::mem::offset_of!(RdxVirtMicWritePcmHeader, sequence) == 12);

    assert!(std::mem::offset_of!(RdxVirtMicWritePcmResult, ring_fill_frames) == 0);
    assert!(std::mem::offset_of!(RdxVirtMicWritePcmResult, ring_capacity_frames) == 4);
    assert!(std::mem::offset_of!(RdxVirtMicWritePcmResult, wavert_position_frames) == 8);
    assert!(std::mem::offset_of!(RdxVirtMicWritePcmResult, underruns) == 16);
    assert!(std::mem::offset_of!(RdxVirtMicWritePcmResult, overruns) == 24);

    assert!(IOCTL_RDX_VIRTMIC_GET_INFO == 0x001d_6000);
    assert!(IOCTL_RDX_VIRTMIC_SET_STATE == 0x001d_a004);
    assert!(IOCTL_RDX_VIRTMIC_WRITE_PCM == 0x001d_a008);
};

/// Validates that a driver's `IOCTL_RDX_VIRTMIC_GET_INFO` response matches our frozen ABI contract.
pub fn validate_driver_info(info: &RdxVirtMicInfo) -> Result<(), &'static str> {
    if info.abi_version != RDX_VIRTMIC_ABI_VERSION {
        return Err("RDX virtual microphone driver ABI version mismatch");
    }
    if info.sample_rate != RDX_VIRTMIC_SAMPLE_RATE {
        return Err("RDX virtual microphone driver sample rate mismatch");
    }
    if info.channels != RDX_VIRTMIC_CHANNELS {
        return Err("RDX virtual microphone driver channel count mismatch");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn parse_c_u32_define(header: &str, name: &str) -> u32 {
        let prefix = format!("#define {name}");
        for line in header.lines() {
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix(&prefix) {
                if !rest.starts_with(char::is_whitespace) {
                    continue;
                }
                let token = rest
                    .split("/*")
                    .next()
                    .unwrap_or("")
                    .trim()
                    .trim_end_matches(['u', 'U']);
                if let Some(hex) = token
                    .strip_prefix("0x")
                    .or_else(|| token.strip_prefix("0X"))
                {
                    return u32::from_str_radix(hex, 16)
                        .unwrap_or_else(|e| panic!("bad hex for {name} ({token}): {e}"));
                }
                return token
                    .parse::<u32>()
                    .unwrap_or_else(|e| panic!("bad decimal for {name} ({token}): {e}"));
            }
        }
        panic!("missing #define {name} in public_ioctl.h");
    }

    fn parse_c_hex_u32(token: &str) -> u32 {
        let trimmed = token.trim().trim_end_matches(['u', 'U']);
        let hex = trimmed
            .strip_prefix("0x")
            .or_else(|| trimmed.strip_prefix("0X"))
            .unwrap_or_else(|| panic!("expected hex literal, got {token:?}"));
        u32::from_str_radix(hex, 16).unwrap_or_else(|e| panic!("bad hex literal {token:?}: {e}"))
    }

    fn parse_guid_fields(tokens: &[&str]) -> Guid {
        assert_eq!(
            tokens.len(),
            11,
            "GUID must have 11 numeric fields (data1, data2, data3, 8x data4), got {tokens:?}"
        );
        let data1 = parse_c_hex_u32(tokens[0]);
        let data2 = u16::try_from(parse_c_hex_u32(tokens[1])).expect("data2 u16");
        let data3 = u16::try_from(parse_c_hex_u32(tokens[2])).expect("data3 u16");
        let mut data4 = [0u8; 8];
        for (slot, tok) in data4.iter_mut().zip(&tokens[3..11]) {
            *slot = u8::try_from(parse_c_hex_u32(tok)).expect("data4 byte");
        }
        Guid {
            data1,
            data2,
            data3,
            data4,
        }
    }

    /// Parses the compiled `DEFINE_GUID(GUID_DEVINTERFACE_RDX_VIRTMIC_CONTROL, ...)` hex bytes
    /// directly from `public_ioctl.h` (never trusting comments).
    fn parse_define_guid(header: &str, symbol: &str) -> Guid {
        let start = header
            .find("DEFINE_GUID(")
            .expect("missing DEFINE_GUID(...) in public_ioctl.h");
        let body = &header[start + "DEFINE_GUID(".len()..];
        let end = body.find(')').expect("unterminated DEFINE_GUID(...)");
        let items: Vec<&str> = body[..end]
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        assert_eq!(
            items.first().copied(),
            Some(symbol),
            "unexpected DEFINE_GUID symbol in public_ioctl.h"
        );
        parse_guid_fields(&items[1..])
    }

    /// Parses the portable `#define RDX_VIRTMIC_CONTROL_GUID_INITIALIZER { ... }` hex bytes.
    fn parse_portable_guid_initializer(header: &str) -> Guid {
        let marker = "#define RDX_VIRTMIC_CONTROL_GUID_INITIALIZER";
        let start = header
            .find(marker)
            .expect("missing RDX_VIRTMIC_CONTROL_GUID_INITIALIZER in public_ioctl.h");
        let after = &header[start + marker.len()..];
        let open = after.find('{').expect("missing '{' in GUID initializer");
        let rest = &after[open + 1..];
        let close = rest
            .find("} }")
            .expect("missing '} }' closing GUID initializer");
        let cleaned = rest[..close].replace(['{', '}', '\\'], " ");
        let items: Vec<&str> = cleaned
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        parse_guid_fields(&items)
    }

    /// Protects cross-language Rust <-> C ABI agreement against the frozen kernel header
    /// `native/windows/virtmic/public_ioctl.h`. Fails immediately if any constant, compiled
    /// `DEFINE_GUID` hex byte, IOCTL code, or struct size diverges.
    #[test]
    fn rust_abi_matches_public_ioctl_header_constants_sizes_offsets_and_guid() {
        let header_path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../native/windows/virtmic/public_ioctl.h");
        let header = std::fs::read_to_string(&header_path)
            .expect("read native/windows/virtmic/public_ioctl.h");

        assert_eq!(
            RDX_VIRTMIC_ABI_VERSION,
            parse_c_u32_define(&header, "RDX_VIRTMIC_ABI_VERSION")
        );
        assert_eq!(
            RDX_VIRTMIC_SAMPLE_RATE,
            parse_c_u32_define(&header, "RDX_VIRTMIC_SAMPLE_RATE")
        );
        assert_eq!(
            RDX_VIRTMIC_CHANNELS,
            parse_c_u32_define(&header, "RDX_VIRTMIC_CHANNELS")
        );
        assert_eq!(
            RDX_VIRTMIC_FRAME_10MS,
            parse_c_u32_define(&header, "RDX_VIRTMIC_FRAME_10MS")
        );
        assert_eq!(
            RDX_VIRTMIC_MAX_WRITE_FRAMES,
            parse_c_u32_define(&header, "RDX_VIRTMIC_MAX_WRITE_FRAMES")
        );
        assert_eq!(
            RDX_VIRTMIC_RING_CAPACITY_FRAMES,
            parse_c_u32_define(&header, "RDX_VIRTMIC_RING_CAPACITY_FRAMES")
        );
        assert_eq!(
            RDX_VIRTMIC_FADE_FRAMES,
            parse_c_u32_define(&header, "RDX_VIRTMIC_FADE_FRAMES")
        );
        assert_eq!(
            RDX_VIRTMIC_FORMAT_PCM_S16,
            parse_c_u32_define(&header, "RDX_VIRTMIC_FORMAT_PCM_S16")
        );
        assert_eq!(
            RDX_VIRTMIC_FORMAT_PCM_F32,
            parse_c_u32_define(&header, "RDX_VIRTMIC_FORMAT_PCM_F32")
        );
        assert_eq!(
            RDX_VIRTMIC_STATE_FLAG_FLUSH,
            parse_c_u32_define(&header, "RDX_VIRTMIC_STATE_FLAG_FLUSH")
        );
        assert_eq!(
            RDX_VIRTMIC_IOCTL_FUNC_GET_INFO,
            parse_c_u32_define(&header, "RDX_VIRTMIC_IOCTL_FUNC_GET_INFO")
        );
        assert_eq!(
            RDX_VIRTMIC_IOCTL_FUNC_SET_STATE,
            parse_c_u32_define(&header, "RDX_VIRTMIC_IOCTL_FUNC_SET_STATE")
        );
        assert_eq!(
            RDX_VIRTMIC_IOCTL_FUNC_WRITE_PCM,
            parse_c_u32_define(&header, "RDX_VIRTMIC_IOCTL_FUNC_WRITE_PCM")
        );
        assert_eq!(
            parse_define_guid(&header, "GUID_DEVINTERFACE_RDX_VIRTMIC_CONTROL"),
            GUID_DEVINTERFACE_RDX_VIRTMIC_CONTROL,
            "compiled DEFINE_GUID hex bytes must match Rust GUID_DEVINTERFACE_RDX_VIRTMIC_CONTROL"
        );
        assert_eq!(
            parse_portable_guid_initializer(&header),
            GUID_DEVINTERFACE_RDX_VIRTMIC_CONTROL,
            "portable GUID initializer hex bytes must match Rust GUID_DEVINTERFACE_RDX_VIRTMIC_CONTROL"
        );
        assert!(header.contains("sizeof(RDX_VIRTMIC_INFO) == 32"));
        assert!(header.contains("sizeof(RDX_VIRTMIC_STATE) == 16"));
        assert!(header.contains("sizeof(RDX_VIRTMIC_WRITE_PCM_HEADER) == 16"));
        assert!(header.contains("sizeof(RDX_VIRTMIC_WRITE_PCM_RESULT) == 32"));

        // Verify validate_driver_info accepts ABI v1 and rejects mismatched ABI/format.
        let good = RdxVirtMicInfo {
            abi_version: RDX_VIRTMIC_ABI_VERSION,
            driver_version: RDX_VIRTMIC_DRIVER_VERSION,
            sample_rate: RDX_VIRTMIC_SAMPLE_RATE,
            channels: RDX_VIRTMIC_CHANNELS,
            bits_per_sample: RDX_VIRTMIC_BITS_PER_SAMPLE_S16,
            active_readers: 0,
            jack_connected: 0,
            armed: 0,
        };
        assert_eq!(validate_driver_info(&good), Ok(()));
        assert!(validate_driver_info(&RdxVirtMicInfo {
            abi_version: 2,
            ..good
        })
        .is_err());
        assert!(validate_driver_info(&RdxVirtMicInfo {
            sample_rate: 44_100,
            ..good
        })
        .is_err());
    }
}
