//! A guest link and the handshake that opens it: the id in the URL's path, a 32-byte secret in
//! its fragment, and `Noise_NNpsk0` keyed by that secret.
//!
//! **Who is authenticated.** Neither side has a static key, so holding the link is the only
//! thing that authenticates either end, the host included: whoever holds the link can answer
//! as the host as well as dial as the guest. A link therefore has exactly one recipient, and
//! is never posted where more than one person reads it.
//!
//! **What is wiped.** The secret, the derived key and the fragment text are held in
//! [`zeroize::Zeroizing`] and wiped when dropped, but that covers only what this crate owns.
//! snow 0.9.6 copies the key into its handshake state and keeps its chaining key, cipher keys
//! and Curve25519 private keys in plain arrays that it never wipes (snow 0.10.0, the latest
//! release, does not either), and the HKDF state that derives the key from the secret is not
//! wiped. Copies of the key can therefore stay in freed memory.
//!
//! **Using a [`Channel`].** [`Channel::seal`] refuses plaintext above the Noise limit (65,535
//! bytes a message, 16 of them the tag), so a caller frames anything larger itself. Any error
//! from [`Channel::open`] ends the session: a frame that does not open was damaged or put in
//! by someone else on the path, and nothing after it is read.

#![forbid(unsafe_code)]

pub mod datagram;
mod frame;
mod handshake;
mod judge;
mod link;
pub mod p2p;
mod page;
mod text;
mod url;
mod web_password;

pub use datagram::stream::CARRIER_WEBRTC_DC;
pub use datagram::InputPressure;
pub use frame::{
    accept, choose_codec, decode, decode_message, decode_mic_audio, encode, encode_cursor,
    encode_cursor_mode, encode_diagnostics_mode, encode_jpeg, encode_jpeg_chunked,
    encode_mic_audio, encode_mic_state, encode_offer, encode_offer_ext, encode_pace_stats,
    encode_quality_state, encode_sound, encode_video, encode_video_chunked, ButtonPointer, Buttons,
    Codec, CursorKeyword, CursorMode, CursorShape, CursorUpdate, FrameReader, FrameStep,
    GuestMessage, InFlight, Jpeg, Key, Media, MicAudio, Motion, P2pCandidate, P2pCandidateKind,
    P2pCandidates, P2pConsent, P2pRtcSignal, PaceBottleneck, PaceCutReason, PaceLaneKind,
    PaceStats, Picture, Pointer, QualityAudio, QualityRequest, QualityState, ReceiveProgress,
    Receiving, RtcSignalKind, Sound, Video, VideoCodec, Wheel, CURSOR_HOST_CACHE_SHAPES,
    CURSOR_VIEWER_CACHE_SHAPES, KNOWN_CODECS, MAX_CHUNK_PAYLOAD, MAX_CURSOR_CSS_PIXELS,
    MAX_CURSOR_PIXELS, MAX_CURSOR_PNG_BYTES, MAX_CURSOR_SCALE, MAX_JPEG, MAX_MIC_AUDIO, MAX_MOTION,
    MAX_P2P_CANDIDATES, MAX_RTC_SIGNAL, MAX_SOUND, MAX_VIDEO, MAX_WHEEL, MIC_CODEC_OPUS_MONO_10MS,
    MIC_CODEC_OPUS_MONO_20MS, OFFERS_EXT_CURSOR, OFFERS_EXT_DIAGNOSTICS, OFFERS_EXT_MICROPHONE,
    OFFERS_KEYS, OFFERS_POINTER, OFFERS_QUALITY, OFFERS_RECEIVE_PROGRESS, OFFERS_SOUND,
    OFFER_EXT_MAGIC,
};
pub use handshake::{
    answer_web, password_needed_frame, password_paused_frame, refusal_frame, web_keypair,
    web_public_key, Channel, GuestAnswer, GuestRequest, GuestViewport, HandshakeError, HostHello,
    WebKeys, WebOpened, GUEST_REFUSAL, HOST_CAP_CODECS, HOST_CAP_DATAGRAM_INPUT,
    HOST_CAP_DATAGRAM_MIC, HOST_CAP_DATAGRAM_NACK, HOST_CAP_DIRECT_P2P, HOST_CAP_VIEWPORT,
    HOST_CAP_WEBRTC_P2P, MAX_MESSAGE, NO_PASSWORD, PATTERN, WEB_PATTERN,
};
pub use judge::{judge, Control, Deadline, GuestRefusal, Judgment, LiveLink, Now};
pub use link::{GuestLink, LinkId, LinkParseError, Psk, ShortId};
pub use page::{DatagramStats, LaneOutput, LaneStep, PageError, PageSession, PageStep};
pub use rdx_input::mic::{
    MicHostState, MicRequest, MicRequestFlags, MicRequestState, MicState, MicStateFlags,
};
pub use url::GuestUrl;
pub use web_password::{
    register_web_password, HostPasswordLogin, PagePasswordLogin, WebPasswordError, WebPasswordFile,
    MAX_WEB_PASSWORD, MIN_WEB_PASSWORD,
};

pub mod guest {
    pub use crate::handshake::Dial;
}

pub mod host {
    pub use crate::handshake::{Answering, Hello};
}

#[cfg(test)]
mod tests {
    use std::time::{Instant, SystemTime};

    use super::*;

    fn spellings(bytes: &[u8]) -> [String; 2] {
        let hex = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
        [format!("{bytes:?}"), hex]
    }

    #[test]
    fn debug_output_never_carries_the_secret_or_its_key() {
        let link = GuestLink::mint().expect("random source");
        let psk = Psk::of(&link);
        let deadline = Deadline::new(Instant::now(), SystemTime::now());
        let live = LiveLink::new(psk.clone(), Control::Input, deadline);
        let mut secrets = vec![link.fragment().to_string()];
        secrets.extend(spellings(link.secret()));
        secrets.extend(spellings(psk.as_bytes()));

        let id = link.id().text();
        let text = format!(
            "rdx://guest/relay.example.test/g/{id}#{}",
            link.fragment().as_str()
        );
        let url = GuestUrl::parse(&text).expect("a link");
        let refused = GuestUrl::parse(&format!("{text}A")).expect_err("a longer fragment");

        let link_output = format!("{link:?}");
        let url_output = format!("{url:?}");
        for output in [
            &link_output,
            &format!("{psk:?}"),
            &format!("{live:?}"),
            &url_output,
            &format!("{refused:?} {refused}"),
        ] {
            for secret in &secrets {
                assert!(!output.contains(secret.as_str()), "{output}");
            }
        }
        for output in [&link_output, &url_output] {
            assert!(output.contains(&link.id().short().as_str()), "{output}");
            assert!(!output.contains(&id), "{output}");
        }
        assert!(url_output.contains("relay.example.test"), "{url_output}");
    }
}
