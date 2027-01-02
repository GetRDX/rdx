//! RDX Direct: the native media and input path's protocol, both endpoints and the viewer C ABI
//! (docs/direct.md). In code the feature is "direct media" (`dm`).

mod addr;
mod codec;
mod consts;
mod control;
mod crypto;
mod fec;
pub mod ffi;
pub mod host;
mod net;
mod rdxi;
mod reason;
mod rng;
#[cfg(any(test, feature = "impair"))]
pub mod sim;
mod stats;
mod time;
pub mod v2;
pub mod viewer;
mod wire;

#[cfg(test)]
mod testutil;

pub use addr::{host_candidate_address, is_local_network};
pub use codec::{choose_codec, choose_codec_for_link, CodecPreference, CodecSet, VideoCodec};
pub use consts::{
    BITRATE_CEILING_MAX_LAN, DATAGRAM_MTU_RUNGS, DATAGRAM_TAILSCALE_MIN, DATAGRAM_TAILSCALE_STEP_1,
    NOTICE_DELAY_MS, NOTICE_GRACE, NOTICE_HOLD, QUALITY_AUDIO_REDUCE_BELOW, QUALITY_BITRATE_FLOOR,
    QUALITY_DOWN_BPS_PER_MP, QUALITY_MAX_SIZE_CHANGES_PER_MIN, QUALITY_PACE_MIN,
    QUALITY_SWITCH_KEY_FEC, QUALITY_UP_BPS_PER_MP, RCAS_SHARPNESS, SHARP_FILTER_BUDGET_MS,
};
pub use consts::{
    DM_VERSION, KIND_DM_ANSWER, KIND_DM_HOST_STATE, KIND_DM_OFFER, KIND_DM_STATE, PUBLIC_PORT,
};
pub use control::{is_dm_control, is_dm_paths};
pub use reason::Reason;
pub use time::now_us;
pub use v2::{
    decode_paths, BindingError, DmVersion, GrantError, PathClass, PathEntry, PathsError,
    UnsupportedVersion, Via, ROUTED_PENALTY,
};
