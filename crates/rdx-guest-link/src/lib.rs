#![forbid(unsafe_code)]

#[cfg(feature = "billing")]
mod billing;
#[cfg(any(unix, windows))]
pub mod control;
mod dial;
/// The billing functions the tests stand up on 127.0.0.1, which the integration tests share.
#[cfg(all(test, any(feature = "meter", feature = "billing")))]
#[path = "../tests/fake_http/mod.rs"]
mod fake_http;
#[cfg(feature = "billing")]
mod issue;
pub mod lane;
mod links;
#[cfg(feature = "meter")]
mod meter;
#[cfg(feature = "billing")]
mod owner_links;
pub mod p2p;
#[cfg(feature = "webrtc-p2p")]
pub mod p2p_webrtc;
mod page_package;
mod plan;
mod relay_claim;
mod report;
pub use rdx_control::rfc3339;
pub mod route;
mod service;
mod share;
mod splice;
mod ticket;
mod web_grant;
mod web_host;
mod web_password;
pub mod web_runner;
mod web_seat;
mod wire;

pub use dial::{Clock, NotAdmitted};
#[cfg(feature = "billing")]
pub use issue::{issue_plan, IssueError, Issued, SIGNED_OUT};
pub use links::MAX_LINKS;
#[cfg(feature = "meter")]
pub use meter::{Meter, MeterError};
#[cfg(feature = "billing")]
pub use owner_links::{list_links, revoke_link, LinkStatus, LinksError, OwnedLink};
pub use page_package::{built_in_relay_build_id, check_page_package, PackageError};
pub use plan::{built_in_key, bundle, sign, Plan, PlanError, PlanFile, PlanKeyError};
pub use rdx_guest::{
    register_web_password, web_keypair, web_public_key, WebPasswordError, WebPasswordFile,
    MAX_WEB_PASSWORD, MIN_WEB_PASSWORD,
};
pub use rdx_guest::{
    ButtonPointer, Buttons, Codec, Control, CursorKeyword, CursorMode, CursorShape, CursorUpdate,
    LinkId, MicAudio, MicHostState, MicRequest, MicRequestFlags, MicRequestState, MicState,
    MicStateFlags, Motion, Picture, Pointer, Sound, VideoCodec, Wheel, HOST_CAP_DATAGRAM_MIC,
    OFFERS_EXT_CURSOR, OFFERS_EXT_MICROPHONE,
};
pub use service::{
    system_clock, BillingRefusal, GuestService, LinkClose, LinkEvent, LinkEventKind, MintRefusal,
    MintRequest, Minted, OwnerGate, ServiceConfig, StartError,
};
pub use share::{
    cursor_feed, scaled, sound_feed, CursorFeed, CursorSample, CursorSender, DesktopFault,
    FrameWake, Latched, MicFeed, MicSink, SessionEnd, SessionSummary, SharedDesktop, SoundFeed,
    SoundOpusProfile, SoundQuality, SoundSender, SoundSent, VideoFault, VideoFrame, VideoPoll,
    VideoRate, VideoSource, MAX_VIDEO_FPS, MAX_VIDEO_SIDE,
};
pub use splice::{
    is_safe_stun_attr_addr, new_handout_key, read_handout_key, HandoutKeyError, Handouts, Splice,
    GUEST_CLOSE_REFUSED, WEB_CLOSE_BUSY, WEB_CLOSE_GRANT, WEB_CLOSE_OFFLINE, WEB_CLOSE_REFUSED,
};
#[cfg(feature = "webtransport")]
pub use splice::{WebTransport, WebTransportError};
pub use ticket::{Ticket, UsageKey};
pub use web_grant::{
    built_in_grant_key, GrantKeyError, GrantRefusal, SeenGrants, ThisHost, WebGrant, WebTier,
    CLOCK_SKEW, GRANT_LEN, MAX_ALLOWANCE,
};
pub use web_host::{
    built_in_web_relay, SeatSource, WebConfig, WebEvent, WebGate, WebHandle, WebRefusal,
    WebStartError,
};
pub use web_password::{no_password, NoPassword, WebPasswordState, WebPasswords, WebTry};
pub use wire::DialFault;

#[cfg(all(feature = "x11", target_os = "linux"))]
pub mod desktop;
// The X11 desktop's input lane, which its tests drive against a real controller on any computer.
#[cfg(any(test, all(feature = "x11", target_os = "linux")))]
mod input_lane;
