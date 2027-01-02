#![forbid(unsafe_code)]

mod keys;
mod lane;

pub use lane::{DatagramStep, MicPacket};

use std::collections::BTreeSet;

use rdx_guest::{
    choose_codec, ButtonPointer, Buttons, Codec, CursorMode, CursorUpdate, GuestAnswer,
    GuestRequest, GuestViewport, HandshakeError, Key, Media, MicHostState, MicRequest,
    MicRequestFlags, MicRequestState, MicState, Motion, P2pConsent, P2pRtcSignal, PaceStats,
    PageSession, PageStep, Pointer, QualityAudio, QualityRequest, RtcSignalKind, Video, VideoCodec,
    Wheel, GUEST_REFUSAL, MAX_MOTION, MAX_WHEEL, OFFERS_EXT_CURSOR, OFFERS_EXT_DIAGNOSTICS,
    OFFERS_EXT_MICROPHONE, OFFERS_KEYS, OFFERS_POINTER, OFFERS_QUALITY, OFFERS_SOUND,
};
use rdx_input::{
    quality::{Preset, Settings},
    KeyTransition, PhysicalKey,
};
use wasm_bindgen::prelude::*;

/// The most a frame may measure on either side before the browser is asked to decode it.
const MAX_SIDE: u16 = 4096;

/// A Web Connect grant's length (`docs/web-connect.md`): the tab hands it to the relay whole and
/// binds its handshake to it, and reads nothing in it.
pub const WEB_GRANT_LEN: usize = 206;

/// The page's ephemeral browser key for one Web Connect dial: its public half goes to the
/// account service, which names it in the grant, and its private half never leaves this tab.
#[wasm_bindgen]
pub struct WebKey {
    private: zeroize::Zeroizing<[u8; 32]>,
    public: [u8; 32],
}

#[wasm_bindgen]
impl WebKey {
    pub fn make() -> Result<WebKey, JsValue> {
        let (private, public) =
            rdx_guest::web_keypair().map_err(|_| JsValue::from_str(GUEST_REFUSAL))?;
        Ok(WebKey { private, public })
    }

    /// Takes a 32-byte X25519 private key generated in the browser (e.g. WebCrypto before WASM
    /// finished loading) and derives its public half. Rejects wrong lengths and all-zero keys.
    #[wasm_bindgen(js_name = fromPrivate)]
    pub fn from_private(private: &[u8]) -> Result<WebKey, JsValue> {
        Self::of_private(private).map_err(|_| JsValue::from_str(GUEST_REFUSAL))
    }

    #[wasm_bindgen(getter)]
    pub fn public(&self) -> Vec<u8> {
        self.public.to_vec()
    }
}

impl WebKey {
    fn of_private(private: &[u8]) -> Result<WebKey, HandshakeError> {
        let bytes: [u8; 32] = private.try_into().map_err(|_| HandshakeError::Malformed)?;
        if bytes.iter().all(|&b| b == 0) {
            return Err(HandshakeError::Malformed);
        }
        let mut owned = zeroize::Zeroizing::new(bytes);
        let public = rdx_guest::web_public_key(&owned);
        if public.iter().all(|&b| b == 0) {
            owned.fill(0);
            return Err(HandshakeError::Malformed);
        }
        Ok(WebKey {
            private: owned,
            public,
        })
    }
}

/// What [`GuestTab::password_answer`] throws when the password is not the computer's.
pub const WEB_PASSWORD_WRONG: &str = "wrong";
/// What it throws when the computer takes no password tries for now.
pub const WEB_PASSWORD_PAUSED: &str = "paused";

/// Finished Web Connect password exchange produced off the UI thread by [`WebPassword::finish`].
/// Both the final OPAQUE message (`last`) and derived 32-byte `psk` are wiped on drop.
#[wasm_bindgen]
pub struct WebPasswordFinished {
    last: Vec<u8>,
    psk: zeroize::Zeroizing<[u8; 32]>,
}

#[wasm_bindgen]
impl WebPasswordFinished {
    #[wasm_bindgen(getter)]
    pub fn last(&self) -> Vec<u8> {
        self.last.clone()
    }

    #[wasm_bindgen(getter)]
    pub fn psk(&self) -> Vec<u8> {
        self.psk.to_vec()
    }
}

/// The page's side of a connection password's exchange (`docs/web-connect.md`, "The connection
/// password"): handed to [`GuestTab::start_web`], whose message 1 carries its first message,
/// so that only a page holding the grant's browser key makes a try. The password stays
/// inside, and is wiped when this is freed.
#[wasm_bindgen]
pub struct WebPassword {
    login: Option<rdx_guest::PagePasswordLogin>,
    request: Vec<u8>,
}

#[wasm_bindgen]
impl WebPassword {
    /// Starts with the typed password. A password of the wrong length starts nothing.
    pub fn start(password: &str) -> Result<WebPassword, JsValue> {
        let (login, request) = rdx_guest::PagePasswordLogin::start(password.as_bytes())
            .map_err(|_| JsValue::from_str(GUEST_REFUSAL))?;
        Ok(WebPassword {
            login: Some(login),
            request,
        })
    }

    /// The OPAQUE login request bytes to carry inside message 1 when the heavy KDF runs in a
    /// dedicated Web Worker via [`WebPassword::finish`].
    pub fn request(&self) -> Vec<u8> {
        self.request.clone()
    }

    /// Runs the 64 MiB Argon2id OPAQUE finish step standalone (typically inside `password-worker.js`)
    /// so UI/touch events never stall. Throws [`WEB_PASSWORD_WRONG`], [`WEB_PASSWORD_PAUSED`], or
    /// the refusal string on failure.
    pub fn finish(&mut self, answer: &[u8], grant: &[u8]) -> Result<WebPasswordFinished, JsValue> {
        self.finish_exchange(answer, grant)
            .map_err(JsValue::from_str)
    }
}

impl WebPassword {
    fn finish_exchange(
        &mut self,
        answer: &[u8],
        grant: &[u8],
    ) -> Result<WebPasswordFinished, &'static str> {
        if answer == rdx_guest::password_paused_frame() {
            return Err(WEB_PASSWORD_PAUSED);
        }
        if grant.len() != WEB_GRANT_LEN {
            return Err(GUEST_REFUSAL);
        }
        let login = self.login.take().ok_or(GUEST_REFUSAL)?;
        match login.finish(answer, grant) {
            Ok((last, psk)) => Ok(WebPasswordFinished { last, psk }),
            Err(rdx_guest::WebPasswordError::Wrong) => Err(WEB_PASSWORD_WRONG),
            Err(_) => Err(GUEST_REFUSAL),
        }
    }
}

#[wasm_bindgen(js_name = connectingSentence)]
pub fn connecting_sentence() -> String {
    rdx_words::app_shell::PALETTE_SESSION_CONNECTING.into()
}

#[wasm_bindgen(js_name = reconnectingSentence)]
pub fn reconnecting_sentence() -> String {
    rdx_words::guest::RECONNECTING.into()
}

/// The most a [`GuestTab::motion`] moves on either axis, so the page splits a larger sum into
/// messages of at most this much.
#[wasm_bindgen(js_name = maxMotion)]
pub fn max_motion() -> i32 {
    i32::from(MAX_MOTION)
}

/// The most a [`GuestTab::wheel`] scrolls on either axis, so the page splits a larger sum into
/// messages of at most this much.
#[wasm_bindgen(js_name = maxWheel)]
pub fn max_wheel() -> i32 {
    i32::from(MAX_WHEEL)
}

/// Crate build version for privacy-safe browser diagnostics headers.
#[wasm_bindgen(js_name = buildVersion)]
pub fn build_version() -> String {
    env!("CARGO_PKG_VERSION").into()
}

#[wasm_bindgen]
pub struct GuestTab {
    session: PageSession,
    hello: Vec<u8>,
    /// A tab that refused a frame takes nothing more.
    refused: bool,
    /// The codecs the host offered, once it has. A host that offered none is sent no choice.
    offer: Option<u8>,
    /// Extended host capabilities from `Media::OfferExt` (e.g. `OFFERS_EXT_CURSOR`,
    /// `OFFERS_EXT_MICROPHONE`).
    offer_ext: Option<u16>,
    /// Latest host `Media::MicState` received after `OFFERS_EXT_MICROPHONE`.
    mic_state: Option<MicState>,
    /// Whether a video key frame was read: a frame that is not one needs the frames since the
    /// last, so none is handed on before the first.
    has_key: bool,
    /// Whether the tab told the host it listens, which it does once.
    is_listening: bool,
    /// The keys the tab told the host are down and has not let go of.
    held: BTreeSet<PhysicalKey>,
    /// A Web Connect tab's password exchange, and the grant it is bound to, until the host
    /// answered it.
    password: Option<(WebPassword, Vec<u8>)>,
    /// True when the password exchange runs in `password-worker.js` and the tab awaits one call
    /// to [`GuestTab::apply_web_psk`] before taking message 2.
    awaits_external_psk: bool,
}

fn guest_request(
    viewport_width: Option<u16>,
    viewport_height: Option<u16>,
    viewport_dpr_permille: Option<u16>,
    viewport_display_rate: Option<u8>,
    codecs_mask: Option<u8>,
) -> GuestRequest {
    let viewport = match (viewport_width, viewport_height, viewport_dpr_permille) {
        (Some(width), Some(height), Some(dpr_permille)) => GuestViewport::new(
            width,
            height,
            dpr_permille,
            viewport_display_rate.unwrap_or(0),
        ),
        _ => None,
    };
    GuestRequest {
        input: true,
        viewport,
        codecs: codecs_mask.unwrap_or(0) & rdx_guest::KNOWN_CODECS,
    }
}

#[wasm_bindgen]
impl GuestTab {
    pub fn start(
        id: &str,
        fragment: &str,
        viewport_width: Option<u16>,
        viewport_height: Option<u16>,
        viewport_dpr_permille: Option<u16>,
        viewport_display_rate: Option<u8>,
        codecs_mask: Option<u8>,
    ) -> Result<GuestTab, JsValue> {
        let request = guest_request(
            viewport_width,
            viewport_height,
            viewport_dpr_permille,
            viewport_display_rate,
            codecs_mask,
        );
        let (session, hello) = PageSession::start(id.as_bytes(), fragment.as_bytes(), request)
            .map_err(|_| JsValue::from_str(GUEST_REFUSAL))?;
        Ok(GuestTab::from_session(session, hello, None, false))
    }

    /// A Web Connect tab: message 1 under `key`, to the host key the grant names, carrying
    /// the first message of `password` where the computer has one. The page sends the grant to
    /// the relay first, then `hello`; with a password, the host's next message goes to
    /// [`GuestTab::password_answer`]. A host key that is not 32 bytes or a grant that is not
    /// whole starts nothing.
    #[wasm_bindgen(js_name = startWeb)]
    #[allow(clippy::too_many_arguments)]
    pub fn start_web(
        key: &WebKey,
        host_key: &[u8],
        grant: &[u8],
        password: Option<WebPassword>,
        viewport_width: Option<u16>,
        viewport_height: Option<u16>,
        viewport_dpr_permille: Option<u16>,
        viewport_display_rate: Option<u8>,
        codecs_mask: Option<u8>,
    ) -> Result<GuestTab, JsValue> {
        let request = guest_request(
            viewport_width,
            viewport_height,
            viewport_dpr_permille,
            viewport_display_rate,
            codecs_mask,
        );
        Self::web(key, host_key, grant, password, request)
            .map_err(|_| JsValue::from_str(GUEST_REFUSAL))
    }

    /// A Web Connect tab whose OPAQUE password KDF runs in a Web Worker: message 1 carries the
    /// raw `password_request` bytes from [`WebPassword::request`], and the derived 32-byte PSK is
    /// handed back via [`GuestTab::apply_web_psk`] once [`WebPassword::finish`] completes.
    #[wasm_bindgen(js_name = startWebWithRequest)]
    #[allow(clippy::too_many_arguments)]
    pub fn start_web_with_request(
        key: &WebKey,
        host_key: &[u8],
        grant: &[u8],
        password_request: Option<Vec<u8>>,
        viewport_width: Option<u16>,
        viewport_height: Option<u16>,
        viewport_dpr_permille: Option<u16>,
        viewport_display_rate: Option<u8>,
        codecs_mask: Option<u8>,
    ) -> Result<GuestTab, JsValue> {
        let request = guest_request(
            viewport_width,
            viewport_height,
            viewport_dpr_permille,
            viewport_display_rate,
            codecs_mask,
        );
        let request_bytes = password_request.as_deref().unwrap_or(&[]);
        Self::web_with_request(
            key,
            host_key,
            grant,
            request_bytes,
            request,
            !request_bytes.is_empty(),
        )
        .map_err(|_| JsValue::from_str(GUEST_REFUSAL))
    }

    /// Applies the 32-byte PSK derived off-thread by [`WebPassword::finish`] before taking the
    /// host's Noise message 2. Callable once, only on a non-refused tab created with a non-empty
    /// password request via [`GuestTab::start_web_with_request`].
    #[wasm_bindgen(js_name = applyWebPsk)]
    pub fn apply_web_psk(&mut self, psk: &[u8]) -> Result<(), JsValue> {
        self.install_web_psk(psk)
            .map_err(|_| JsValue::from_str(GUEST_REFUSAL))
    }

    /// Feeds an authenticated end-to-end smoothed RTT (in µs) into the datagram lane's adaptive
    /// reorder grace. Non-finite, non-positive, or refused-tab calls are ignored.
    #[wasm_bindgen(js_name = setDatagramSrttUs)]
    pub fn set_datagram_srtt_us(&mut self, srtt_us: f64) {
        if self.refused || !srtt_us.is_finite() || srtt_us <= 0.0 {
            return;
        }
        self.session.set_datagram_srtt_us(srtt_us as u64);
    }

    /// Feeds a single-leg carrier RTT (in µs, e.g. WebTransport `getStats().smoothedRtt`).
    /// Never overwrites an established E2E `srtt_us`. Non-finite, non-positive, or refused-tab
    /// calls are ignored.
    #[wasm_bindgen(js_name = setDatagramCarrierRttUs)]
    pub fn set_datagram_carrier_rtt_us(&mut self, rtt_us: f64) {
        if self.refused || !rtt_us.is_finite() || rtt_us <= 0.0 {
            return;
        }
        self.session.set_datagram_carrier_rtt_us(rtt_us as u64);
    }

    /// Most recently recorded single-leg carrier RTT in µs, or `undefined` when unmeasured or refused.
    #[wasm_bindgen(js_name = datagramCarrierRttUs)]
    pub fn datagram_carrier_rtt_us(&self) -> Option<f64> {
        if self.refused {
            return None;
        }
        self.session.datagram_carrier_rtt_us().map(|us| us as f64)
    }

    /// The host's answer to the password's first message: the work of the password's hash
    /// runs here (a second or two), and the tab takes the exchange's key for the host's
    /// message 2. Gives the last message, to send. Throws [`WEB_PASSWORD_WRONG`] when the
    /// password is not the computer's, [`WEB_PASSWORD_PAUSED`] when the computer takes no
    /// tries for now, and the one refusal for anything else.
    #[wasm_bindgen(js_name = passwordAnswer)]
    pub fn password_answer(&mut self, answer: &[u8]) -> Result<Vec<u8>, JsValue> {
        self.answer_password(answer).map_err(JsValue::from_str)
    }

    /// Whether a tab started without a password was told the computer has one now.
    #[wasm_bindgen(js_name = isPasswordNeeded)]
    pub fn is_password_needed(bytes: &[u8]) -> bool {
        bytes == rdx_guest::password_needed_frame()
    }

    pub fn hello(&self) -> Vec<u8> {
        self.hello.clone()
    }

    #[wasm_bindgen(js_name = hasFeedback)]
    pub fn has_feedback(&self) -> bool {
        !self.refused && self.session.feedback_pending()
    }

    #[wasm_bindgen(js_name = takeFeedback)]
    pub fn take_feedback(&mut self) -> Result<Option<Vec<u8>>, JsValue> {
        if self.refused {
            return Err(JsValue::from_str(GUEST_REFUSAL));
        }
        self.session
            .take_feedback()
            .map_err(|_| JsValue::from_str(GUEST_REFUSAL))
    }

    /// Whether the host offered local OS cursor updates via `Media::OfferExt`.
    #[wasm_bindgen(js_name = offersCursor)]
    pub fn offers_cursor(&self) -> bool {
        self.offer_ext
            .is_some_and(|bits| bits & OFFERS_EXT_CURSOR != 0)
    }

    /// Tells the host whether this page renders its own local OS cursor (`local = true`) or falls
    /// back to host-rendered video cursor (`local = false`). Refused unless the host offered local
    /// cursor via `Media::OfferExt` and before any refused frame.
    #[wasm_bindgen(js_name = cursorMode)]
    pub fn cursor_mode(&mut self, local: bool) -> Result<Vec<u8>, JsValue> {
        self.set_cursor_mode(local)
            .map_err(|_| JsValue::from_str(GUEST_REFUSAL))
    }

    /// Whether the host offered viewer-to-host microphone forwarding (`OFFERS_EXT_MICROPHONE`).
    #[wasm_bindgen(js_name = hostOffersMic)]
    pub fn host_offers_mic(&self) -> bool {
        !self.refused
            && self
                .offer_ext
                .is_some_and(|bits| bits & OFFERS_EXT_MICROPHONE != 0)
    }

    /// Latest host `MicState` wire code (`0 Ready`, `1 Active`, `2 HostOff`, `3 DriverMissing`,
    /// `4 DriverError`, `5 Paused`, `6 Disallowed`), or `undefined` before the host sends one.
    #[wasm_bindgen(js_name = micState)]
    pub fn mic_state(&self) -> Option<u8> {
        if self.refused {
            return None;
        }
        self.mic_state.map(|state| state.state as u8)
    }

    /// Whether the host's latest `MicState` advertised 10 ms mono Opus acceptance.
    #[wasm_bindgen(js_name = micAccepts10ms)]
    pub fn mic_accepts_10ms(&self) -> bool {
        !self.refused && self.mic_state.is_some_and(|state| state.flags.accepts_10ms)
    }

    /// Seals tag `36` (`Media::MicRequest`) with `state` (`0 Off`, `1 Active`, `2 PushToTalk`)
    /// and `aec_active` (`FLAG_VIEWER_AEC_ACTIVE`). Refused unless the host offered
    /// `OFFERS_EXT_MICROPHONE`, `state` is known, and the tab has not refused a frame.
    #[wasm_bindgen(js_name = setMicRequest)]
    pub fn set_mic_request(&mut self, state: u8, aec_active: bool) -> Result<Vec<u8>, JsValue> {
        self.seal_mic_request(state, aec_active)
            .map_err(|_| JsValue::from_str(GUEST_REFUSAL))
    }

    /// Whether the host offered opt-in pacing diagnostics via `Media::OfferExt`.
    #[wasm_bindgen(js_name = offersDiagnostics)]
    pub fn offers_diagnostics(&self) -> bool {
        self.offer_ext
            .is_some_and(|bits| bits & OFFERS_EXT_DIAGNOSTICS != 0)
    }

    /// Opts into (`enabled = true`) or pauses (`enabled = false`) host `PaceStats` diagnostics.
    /// Returns an empty `Uint8Array` when the host did not advertise `OFFERS_EXT_DIAGNOSTICS`,
    /// preserving backwards compatibility with older hosts.
    #[wasm_bindgen(js_name = sendDiagnosticsMode)]
    pub fn send_diagnostics_mode(&mut self, enabled: bool) -> Result<Vec<u8>, JsValue> {
        self.diagnostics_mode(enabled)
            .map_err(|_| JsValue::from_str(GUEST_REFUSAL))
    }

    /// Whether the host offered the pointer's buttons, movement and wheel: only then are
    /// [`motion`](Self::motion) and [`wheel`](Self::wheel) sent, and only then does
    /// [`pointerButtons`](Self::pointer_buttons) carry more than the primary button.
    #[wasm_bindgen(js_name = offersPointer)]
    pub fn offers_pointer(&self) -> bool {
        self.offer.is_some_and(|bits| bits & OFFERS_POINTER != 0)
    }

    /// The message that points at `x`, `y` with `buttons` held (bit 0 primary, 1 secondary, 2
    /// middle). To a host that offered the pointer it carries the whole set; to any other host,
    /// before its offer too, it is the older pointer with the primary button alone, so that a
    /// right or middle press never reaches that host as a left one. Refused for a position past
    /// 16 bits, a bit that is no button, and once the tab has refused a frame.
    #[wasm_bindgen(js_name = pointerButtons)]
    pub fn pointer_buttons(&mut self, x: u32, y: u32, buttons: u8) -> Result<Vec<u8>, JsValue> {
        self.button_pointer(x, y, buttons)
            .map_err(|_| JsValue::from_str(GUEST_REFUSAL))
    }

    /// The message that moves the pointer by `dx`, `dy` and then holds `buttons`. One message
    /// moves at most [`maxMotion`](max_motion) each way, so the page splits a larger sum. Refused
    /// unless the host offered the pointer, past that bound, for a bit that is no button, and
    /// once the tab has refused a frame: a host ends the session over a movement it did not
    /// offer.
    pub fn motion(&mut self, dx: i32, dy: i32, buttons: u8) -> Result<Vec<u8>, JsValue> {
        self.movement(dx, dy, buttons)
            .map_err(|_| JsValue::from_str(GUEST_REFUSAL))
    }

    /// The message that scrolls by `dx`, `dy` pixels at the host's cursor, at most 4,096 each
    /// way. Refused unless the host offered the pointer, past that bound, and once the tab has
    /// refused a frame.
    pub fn wheel(&mut self, dx: i32, dy: i32) -> Result<Vec<u8>, JsValue> {
        self.wheel_steps(dx, dy)
            .map_err(|_| JsValue::from_str(GUEST_REFUSAL))
    }

    /// The message that tells the host this tab is done with every frame up to and including
    /// `frame`, drawn or never to be drawn: a step's `frame`, for a numbered frame only. The
    /// host ends the session over a number it has not sent or one at or below a number already
    /// said, so a tab says each number once, only rising. Refused before the host's answer and
    /// once the tab has refused a frame.
    pub fn shown(&mut self, frame: u32) -> Result<Vec<u8>, JsValue> {
        if self.refused {
            return Err(JsValue::from_str(GUEST_REFUSAL));
        }
        self.session
            .seal(&Media::Shown(frame))
            .map_err(|_| JsValue::from_str(GUEST_REFUSAL))
    }

    /// The message that asks the host for `codec` (0 JPEG, 1 H.264, 2 HEVC, 3 AV1) from its next frame
    /// on. Choosing a video codec again asks for a key frame. Refused before the host's offer,
    /// for a codec it did not offer, and once the tab has refused a frame: a host ends the
    /// session over a choice it did not offer. The page chooses with `pickCodec`, of the codecs
    /// its browser decodes.
    pub fn choose(&mut self, codec: u8) -> Result<Vec<u8>, JsValue> {
        self.choice(codec)
            .map_err(|_| JsValue::from_str(GUEST_REFUSAL))
    }

    /// The message that tells the host this tab listens to its sound, from here on. Said once,
    /// only to a host that offered sound, and only on the person's say, since a browser plays
    /// nothing before a gesture: refused before the offer, for an offer without sound, a second
    /// time, and once the tab has refused a frame.
    pub fn listen(&mut self) -> Result<Vec<u8>, JsValue> {
        self.listening()
            .map_err(|_| JsValue::from_str(GUEST_REFUSAL))
    }

    /// The message for one key event: `code` is its `KeyboardEvent.code`, `down` whether it is a
    /// keydown and `repeat` the event's own `repeat`. A keyup is the key's up, a keydown that
    /// repeats its repeat, any other keydown its down. `None`, and nothing to send, for a code
    /// the page does not send, for an up or a repeat of a key the tab does not hold, for a repeat
    /// of a modifier (as a native viewer drops them), and for a down of a modifier it holds
    /// already. A down of another key it holds already is sent as a repeat: its up never came.
    /// The tab keeps the keys it holds, for [`GuestTab::release_key`]. Refused before an offer of
    /// keys and once the tab has refused a frame: a host that did not offer keys ends the session
    /// over one.
    pub fn key(
        &mut self,
        code: &str,
        down: bool,
        repeat: bool,
    ) -> Result<Option<Vec<u8>>, JsValue> {
        self.key_event(code, down, repeat)
            .map_err(|_| JsValue::from_str(GUEST_REFUSAL))
    }

    /// The message that lets go of one key the tab holds, the keys that are not modifiers first,
    /// or `None` once it holds none or has refused a frame. The page calls it until `None` when
    /// the picture loses the keyboard, since the keyups then go elsewhere.
    #[wasm_bindgen(js_name = releaseKey)]
    pub fn release_key(&mut self) -> Option<Vec<u8>> {
        self.release_one()
    }

    /// The message that lets go of one key the tab holds that is not a modifier, leaving the
    /// modifiers held, or `None` when it holds none or has refused a frame. The page calls it
    /// until `None` before it sends Command's up: a browser on a Mac sends no up for a key
    /// pressed while Command was held, so the host would otherwise keep it.
    #[wasm_bindgen(js_name = releaseOrdinaryKey)]
    pub fn release_ordinary_key(&mut self) -> Option<Vec<u8>> {
        self.release_where(|key| !key.is_modifier())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn quality(
        &mut self,
        serial: u16,
        manual: bool,
        scale_permille: u16,
        priority: u8,
        max_fps: u8,
        max_bitrate_kbps: u32,
        reduce_audio: bool,
    ) -> Result<Vec<u8>, JsValue> {
        let settings = Settings {
            manual,
            scale_permille,
            priority,
            max_fps,
            max_bitrate_kbps,
            reduce_audio,
        };
        self.quality_request(serial, settings)
            .map_err(|_| JsValue::from_str(GUEST_REFUSAL))
    }

    /// The video codec byte (1 H.264, 2 HEVC, 3 AV1) pre-negotiated from message 3's codec mask
    /// once the host's `Offer` arrives, or `None` when a `Choose` message is still required.
    #[wasm_bindgen(js_name = preNegotiatedCodec)]
    pub fn pre_negotiated_codec(&self) -> Option<u8> {
        if self.refused {
            return None;
        }
        self.session.pre_negotiated_codec().map(Codec::byte)
    }

    /// Whether the host advertised WebRTC DataChannel P2P support (`HOST_CAP_WEBRTC_P2P`).
    #[wasm_bindgen(js_name = hostSupportsWebRtcP2p)]
    pub fn host_supports_webrtc_p2p(&self) -> bool {
        !self.refused && self.session.host_supports_webrtc_p2p()
    }

    /// Seals a bilateral P2P consent message (tag 26) for the stream. Refused unless the host
    /// advertised WebRTC P2P support and the tab has not refused a frame.
    #[wasm_bindgen(js_name = p2pConsent)]
    pub fn p2p_consent(&mut self, allow: bool) -> Result<Vec<u8>, JsValue> {
        self.seal_p2p_consent(allow)
            .map_err(|_| JsValue::from_str(GUEST_REFUSAL))
    }

    /// Seals a WebRTC P2P signaling message (tag 28: 1 Offer, 2 Answer, 3 Candidate, 4 EndOfCandidates).
    /// Refused unless the host advertised WebRTC P2P support and the payload is well-formed.
    #[wasm_bindgen(js_name = p2pRtcSignal)]
    pub fn p2p_rtc_signal(
        &mut self,
        attempt_id: u8,
        kind: u8,
        payload: &str,
    ) -> Result<Vec<u8>, JsValue> {
        self.seal_p2p_rtc_signal(attempt_id, kind, payload)
            .map_err(|_| JsValue::from_str(GUEST_REFUSAL))
    }

    pub fn take(&mut self, bytes: &[u8]) -> Step {
        if self.refused {
            return Step::of(StepKind::Refused, Vec::new());
        }
        let step = self.step(bytes);
        self.refused = step.kind == StepKind::Refused;
        step
    }
}

impl GuestTab {
    fn from_session(
        session: PageSession,
        hello: Vec<u8>,
        password: Option<(WebPassword, Vec<u8>)>,
        awaits_external_psk: bool,
    ) -> GuestTab {
        GuestTab {
            session,
            hello,
            refused: false,
            offer: None,
            offer_ext: None,
            mic_state: None,
            has_key: false,
            is_listening: false,
            held: BTreeSet::new(),
            password,
            awaits_external_psk,
        }
    }

    fn web_with_request(
        key: &WebKey,
        host_key: &[u8],
        grant: &[u8],
        password_request: &[u8],
        guest: GuestRequest,
        awaits_external_psk: bool,
    ) -> Result<GuestTab, HandshakeError> {
        let host_key: &[u8; 32] = host_key.try_into().map_err(|_| HandshakeError::Malformed)?;
        if grant.len() != WEB_GRANT_LEN {
            return Err(HandshakeError::Malformed);
        }
        let keys = rdx_guest::WebKeys {
            own_private: &key.private,
            peer_public: host_key,
            psk: &rdx_guest::NO_PASSWORD,
            grant,
        };
        let (session, hello) = PageSession::start_web_with(keys, guest, password_request)
            .map_err(|_| HandshakeError::Failed)?;
        Ok(GuestTab::from_session(
            session,
            hello,
            None,
            awaits_external_psk,
        ))
    }

    fn web(
        key: &WebKey,
        host_key: &[u8],
        grant: &[u8],
        password: Option<WebPassword>,
        guest: GuestRequest,
    ) -> Result<GuestTab, HandshakeError> {
        let request = password.as_ref().map_or(&[][..], |p| &p.request[..]);
        let mut tab = Self::web_with_request(key, host_key, grant, request, guest, false)?;
        tab.password = password.map(|password| (password, grant.to_vec()));
        Ok(tab)
    }

    fn install_web_psk(&mut self, psk: &[u8]) -> Result<(), HandshakeError> {
        if self.refused || !self.awaits_external_psk {
            return Err(HandshakeError::Failed);
        }
        let psk: [u8; 32] = psk.try_into().map_err(|_| HandshakeError::Malformed)?;
        let psk = zeroize::Zeroizing::new(psk);
        self.awaits_external_psk = false;
        self.session.web_psk(&psk)
    }

    /// [`GuestTab::password_answer`], with what it throws as text.
    fn answer_password(&mut self, answer: &[u8]) -> Result<Vec<u8>, &'static str> {
        if self.refused {
            self.password = None;
            return Err(GUEST_REFUSAL);
        }
        let (mut password, grant) = self.password.take().ok_or(GUEST_REFUSAL)?;
        let finished = password.finish_exchange(answer, &grant)?;
        self.session
            .web_psk(&finished.psk)
            .map_err(|_| GUEST_REFUSAL)?;
        Ok(finished.last)
    }

    fn quality_request(
        &mut self,
        serial: u16,
        settings: Settings,
    ) -> Result<Vec<u8>, HandshakeError> {
        if self.refused
            || !settings.valid()
            || !self.offer.is_some_and(|offer| offer & OFFERS_QUALITY != 0)
        {
            return Err(HandshakeError::Failed);
        }
        self.session
            .seal(&Media::QualityRequest(QualityRequest { serial, settings }))
    }

    pub(crate) fn next_key_media(
        &self,
        code: &str,
        down: bool,
        repeat: bool,
    ) -> Result<Option<(PhysicalKey, KeyTransition)>, HandshakeError> {
        let offers_keys = self.offer.is_some_and(|bits| bits & OFFERS_KEYS != 0);
        if self.refused || !offers_keys {
            return Err(HandshakeError::Failed);
        }
        let Some(key) = keys::usage(code) else {
            return Ok(None);
        };
        let is_held = self.held.contains(&key);
        let transition = match (down, repeat) {
            (false, _) if is_held => KeyTransition::Up,
            (true, true) if is_held && !key.is_modifier() => KeyTransition::Repeat,
            (true, false) if !is_held => KeyTransition::Down,
            // A browser sent no up for the held key (a key pressed under Command on a Mac), so
            // this is the person's next press: a repeat, which every host types again.
            (true, false) if !key.is_modifier() => KeyTransition::Repeat,
            _ => return Ok(None),
        };
        Ok(Some((key, transition)))
    }

    pub(crate) fn apply_key_transition(&mut self, key: PhysicalKey, transition: KeyTransition) {
        match transition {
            KeyTransition::Down => {
                self.held.insert(key);
            }
            KeyTransition::Up => {
                self.held.remove(&key);
            }
            KeyTransition::Repeat => {}
        }
    }

    /// [`GuestTab::key`], with what it throws as an error.
    fn key_event(
        &mut self,
        code: &str,
        down: bool,
        repeat: bool,
    ) -> Result<Option<Vec<u8>>, HandshakeError> {
        let Some((key, transition)) = self.next_key_media(code, down, repeat)? else {
            return Ok(None);
        };
        let sealed = self.session.seal(&Media::Key(Key { key, transition }))?;
        self.apply_key_transition(key, transition);
        Ok(Some(sealed))
    }

    pub(crate) fn next_release_key(&self) -> Option<PhysicalKey> {
        let ordinary = self.held.iter().find(|key| !key.is_modifier());
        ordinary.or_else(|| self.held.first()).copied()
    }

    pub(crate) fn next_release_where(
        &self,
        is_wanted: impl Fn(&PhysicalKey) -> bool,
    ) -> Option<PhysicalKey> {
        self.held.iter().find(|key| is_wanted(key)).copied()
    }

    /// [`GuestTab::release_key`]: the first key held that is not a modifier, else the first
    /// modifier, is no longer held, whether or not its up seals.
    fn release_one(&mut self) -> Option<Vec<u8>> {
        let key = self.next_release_key()?;
        self.release(key)
    }

    /// [`GuestTab::release_ordinary_key`]: the first held key `is_wanted` accepts.
    fn release_where(&mut self, is_wanted: impl Fn(&PhysicalKey) -> bool) -> Option<Vec<u8>> {
        let key = self.next_release_where(is_wanted)?;
        self.release(key)
    }

    /// The key is no longer held, whether or not its up seals; nothing once a frame was refused.
    fn release(&mut self, key: PhysicalKey) -> Option<Vec<u8>> {
        if self.refused {
            return None;
        }
        self.held.remove(&key);
        let transition = KeyTransition::Up;
        self.session.seal(&Media::Key(Key { key, transition })).ok()
    }

    fn set_cursor_mode(&mut self, local: bool) -> Result<Vec<u8>, HandshakeError> {
        if self.refused || !self.offers_cursor() {
            return Err(HandshakeError::Failed);
        }
        let mode = if local {
            CursorMode::Local
        } else {
            CursorMode::Remote
        };
        self.session.seal(&Media::CursorMode(mode))
    }

    fn diagnostics_mode(&mut self, enabled: bool) -> Result<Vec<u8>, HandshakeError> {
        if self.refused {
            return Err(HandshakeError::Failed);
        }
        if !self.offers_diagnostics() {
            return Ok(Vec::new());
        }
        self.session.seal(&Media::DiagnosticsMode(enabled))
    }

    pub(crate) fn seal_mic_request(
        &mut self,
        state: u8,
        aec_active: bool,
    ) -> Result<Vec<u8>, HandshakeError> {
        if self.refused || !self.host_offers_mic() {
            return Err(HandshakeError::Failed);
        }
        let state = MicRequestState::from_wire(state).map_err(|_| HandshakeError::Malformed)?;
        self.session.seal(&Media::MicRequest(MicRequest {
            state,
            flags: MicRequestFlags {
                viewer_aec_active: aec_active,
                prefer_10ms: false,
            },
        }))
    }

    fn listening(&mut self) -> Result<Vec<u8>, HandshakeError> {
        let offers_sound = self.offer.is_some_and(|bits| bits & OFFERS_SOUND != 0);
        if self.refused || !offers_sound || self.is_listening {
            return Err(HandshakeError::Failed);
        }
        let sealed = self.session.seal(&Media::Listen)?;
        self.is_listening = true;
        Ok(sealed)
    }

    pub(crate) fn build_button_pointer(
        &self,
        x: u32,
        y: u32,
        buttons: u8,
    ) -> Result<Media, HandshakeError> {
        let (Ok(x), Ok(y), Some(buttons)) =
            (u16::try_from(x), u16::try_from(y), Buttons::new(buttons))
        else {
            return Err(HandshakeError::Malformed);
        };
        if self.refused {
            return Err(HandshakeError::Failed);
        }
        Ok(if self.offers_pointer() {
            Media::ButtonPointer(ButtonPointer { x, y, buttons })
        } else {
            let down = buttons.contains(Buttons::PRIMARY);
            Media::Pointer(Pointer { x, y, down })
        })
    }

    fn button_pointer(&mut self, x: u32, y: u32, buttons: u8) -> Result<Vec<u8>, HandshakeError> {
        let media = self.build_button_pointer(x, y, buttons)?;
        self.session.seal(&media)
    }

    pub(crate) fn build_movement(
        &self,
        dx: i32,
        dy: i32,
        buttons: u8,
    ) -> Result<Media, HandshakeError> {
        let (Ok(dx), Ok(dy), Some(buttons)) =
            (i16::try_from(dx), i16::try_from(dy), Buttons::new(buttons))
        else {
            return Err(HandshakeError::Malformed);
        };
        let motion = Motion::new(dx, dy, buttons).ok_or(HandshakeError::Malformed)?;
        if self.refused || !self.offers_pointer() {
            return Err(HandshakeError::Failed);
        }
        Ok(Media::Motion(motion))
    }

    fn movement(&mut self, dx: i32, dy: i32, buttons: u8) -> Result<Vec<u8>, HandshakeError> {
        let media = self.build_movement(dx, dy, buttons)?;
        self.session.seal(&media)
    }

    pub(crate) fn build_wheel_steps(&self, dx: i32, dy: i32) -> Result<Media, HandshakeError> {
        let (Ok(dx), Ok(dy)) = (i16::try_from(dx), i16::try_from(dy)) else {
            return Err(HandshakeError::Malformed);
        };
        let wheel = Wheel::new(dx, dy).ok_or(HandshakeError::Malformed)?;
        if self.refused || !self.offers_pointer() {
            return Err(HandshakeError::Failed);
        }
        Ok(Media::Wheel(wheel))
    }

    fn wheel_steps(&mut self, dx: i32, dy: i32) -> Result<Vec<u8>, HandshakeError> {
        let media = self.build_wheel_steps(dx, dy)?;
        self.session.seal(&media)
    }

    fn choice(&mut self, codec: u8) -> Result<Vec<u8>, HandshakeError> {
        let codec = Codec::of_byte(codec).ok_or(HandshakeError::Malformed)?;
        let is_offered = self.offer.is_some_and(|codecs| codec.is_offered(codecs));
        if self.refused || !is_offered {
            return Err(HandshakeError::Failed);
        }
        self.session.seal(&Media::Choose(codec))
    }

    fn seal_p2p_consent(&mut self, allow: bool) -> Result<Vec<u8>, HandshakeError> {
        if self.refused {
            return Err(HandshakeError::Failed);
        }
        self.session.seal(&Media::P2pConsent(P2pConsent {
            allow,
            can_probe: false,
        }))
    }

    fn seal_p2p_rtc_signal(
        &mut self,
        attempt_id: u8,
        kind: u8,
        payload: &str,
    ) -> Result<Vec<u8>, HandshakeError> {
        if self.refused {
            return Err(HandshakeError::Failed);
        }
        let kind = RtcSignalKind::from_byte(kind).ok_or(HandshakeError::Malformed)?;
        self.session.seal(&Media::P2pRtcSignal(P2pRtcSignal {
            attempt_id,
            kind,
            payload: payload.to_owned(),
        }))
    }

    fn step(&mut self, bytes: &[u8]) -> Step {
        match self.session.take(bytes) {
            Ok(PageStep::Send(bytes)) => Step::of(StepKind::Send, bytes),
            Ok(PageStep::Answer(GuestAnswer::Accepted { input })) => Step {
                input,
                ..Step::of(StepKind::Answer, Vec::new())
            },
            // A guest's words from the host. Sound before the page listened never gets here:
            // the reader refuses it.
            Ok(
                PageStep::Answer(_)
                | PageStep::Media(
                    Media::Shown(_)
                    | Media::Choose(_)
                    | Media::Listen
                    | Media::QualityRequest(_)
                    | Media::ReceiveProgressEnabled
                    | Media::ReceiveProgress(_)
                    | Media::Key(_)
                    | Media::ButtonPointer(_)
                    | Media::Motion(_)
                    | Media::Wheel(_)
                    | Media::CursorMode(_)
                    | Media::DiagnosticsMode(_)
                    | Media::MicRequest(_)
                    | Media::MicAudio(_),
                ),
            )
            | Err(_) => Step::of(StepKind::Refused, Vec::new()),
            Ok(PageStep::Media(Media::OfferExt(bits))) => {
                self.offer_ext = Some(bits);
                Step {
                    offers_cursor: bits & OFFERS_EXT_CURSOR != 0,
                    offers_diagnostics: bits & OFFERS_EXT_DIAGNOSTICS != 0,
                    offers_microphone: bits & OFFERS_EXT_MICROPHONE != 0,
                    ..Step::of(StepKind::OfferExt, Vec::new())
                }
            }
            Ok(PageStep::Media(Media::MicState(state))) => {
                if !self.host_offers_mic() {
                    Step::of(StepKind::Refused, Vec::new())
                } else {
                    self.mic_state = Some(state);
                    Step {
                        mic_state: state.state as u8,
                        mic_accepts_10ms: state.flags.accepts_10ms,
                        ..Step::of(StepKind::MicState, Vec::new())
                    }
                }
            }
            Ok(PageStep::Media(Media::PaceStats(stats))) => Step {
                pace_stats: stats,
                ..Step::of(StepKind::PaceStats, Vec::new())
            },
            Ok(PageStep::Media(Media::Cursor(update))) => match update {
                CursorUpdate::Keyword(keyword) => Step {
                    cursor_keyword: keyword.byte(),
                    ..Step::of(StepKind::CursorKeyword, Vec::new())
                },
                CursorUpdate::Shape(shape) => {
                    if !shape.is_valid() {
                        Step::of(StepKind::Refused, Vec::new())
                    } else {
                        Step {
                            width: shape.width,
                            height: shape.height,
                            cursor_id: shape.id,
                            cursor_hotspot_x: shape.hotspot_x,
                            cursor_hotspot_y: shape.hotspot_y,
                            cursor_scale: shape.scale,
                            ..Step::of(StepKind::CursorShape, shape.png)
                        }
                    }
                }
                CursorUpdate::Use(id) => Step {
                    cursor_id: id,
                    ..Step::of(StepKind::CursorUse, Vec::new())
                },
                CursorUpdate::Hidden => Step::of(StepKind::CursorHidden, Vec::new()),
            },
            Ok(PageStep::Media(Media::Sound(sound))) => lane::sound_step(sound),
            Ok(PageStep::Datagram(step)) => Self::lane_message(step),
            Ok(PageStep::Media(Media::QualityState(state))) => Step {
                quality_serial: state.serial,
                quality_native_width: state.native_width,
                quality_native_height: state.native_height,
                quality_width: state.width,
                quality_height: state.height,
                quality_fps: state.fps,
                quality_bitrate_kbps: state.bitrate_kbps,
                quality_audio: match state.audio {
                    QualityAudio::Unavailable => 0,
                    QualityAudio::Full => 1,
                    QualityAudio::Reduced => 2,
                    QualityAudio::Paused => 3,
                },
                ..Step::of(StepKind::QualityState, Vec::new())
            },
            Ok(PageStep::Media(Media::Offer(codecs))) => {
                self.offer = Some(codecs);
                Step {
                    offered: codecs,
                    ..Step::of(StepKind::Offer, Vec::new())
                }
            }
            Ok(PageStep::Media(Media::Video(video))) => self.video_step(video),
            Ok(PageStep::Media(Media::Jpeg(jpeg))) => match jpeg_size(&jpeg.bytes) {
                Some(size)
                    if size == (jpeg.width, jpeg.height)
                        && size.0 <= MAX_SIDE
                        && size.1 <= MAX_SIDE =>
                {
                    Step {
                        width: jpeg.width,
                        height: jpeg.height,
                        frame: jpeg.frame,
                        ..Step::of(StepKind::Jpeg, jpeg.bytes)
                    }
                }
                _ => Step::of(StepKind::Refused, Vec::new()),
            },
            Ok(PageStep::Media(Media::Pointer(_))) => Step::of(StepKind::Pointer, Vec::new()),
            Ok(PageStep::Receiving(progress)) => Step {
                receive_frame: progress.frame(),
                received_bytes: progress.received_bytes(),
                total_bytes: progress.total_bytes(),
                ..Step::of(StepKind::Receiving, Vec::new())
            },
            Ok(PageStep::Media(Media::P2pConsent(consent))) => Step {
                p2p_allow: consent.allow,
                ..Step::of(StepKind::P2pConsent, Vec::new())
            },
            Ok(PageStep::Media(Media::P2pRtcSignal(signal))) => Step {
                p2p_attempt_id: signal.attempt_id,
                p2p_signal_kind: signal.kind as u8,
                p2p_signal_payload: signal.payload,
                ..Step::of(StepKind::P2pRtcSignal, Vec::new())
            },
            Ok(PageStep::Pending | PageStep::Media(Media::P2pCandidates(_))) => {
                Step::of(StepKind::Pending, Vec::new())
            }
        }
    }

    /// A video frame for the browser's decoder, which is configured from a key frame's codec
    /// string. The page cannot check the picture's size before the decoder has it, so the size
    /// its header gave is held to the same bound as a JPEG's.
    fn video_step(&mut self, video: Video) -> Step {
        let refused = || Step::of(StepKind::Refused, Vec::new());
        if video.width > MAX_SIDE || video.height > MAX_SIDE || !(video.key || self.has_key) {
            return refused();
        }
        let codec = if video.key {
            let Some(codec) = codec_string(video.codec, &video.bytes) else {
                return refused();
            };
            self.has_key = true;
            Some(codec)
        } else {
            None
        };
        Step {
            width: video.width,
            height: video.height,
            frame: Some(video.frame),
            key: video.key,
            codec,
            video_codec: video.codec.byte(),
            ..Step::of(StepKind::Video, video.bytes)
        }
    }
}

/// The WebCodecs codec string of a key frame in `codec`, read from the first sequence
/// parameter set of its Annex B access unit, or for AV1 from the sequence header OBU its
/// temporal unit starts with; `None` when it has none, or the unit ends before what the string
/// needs.
fn codec_string(codec: VideoCodec, bytes: &[u8]) -> Option<String> {
    match codec {
        VideoCodec::H264 => h264_codec_of(bytes),
        VideoCodec::Hevc => hevc_codec_of(bytes),
        VideoCodec::Av1 => av1_codec_of(bytes),
    }
}

/// The OBU type of an AV1 sequence header (AV1 §6.2.2).
const AV1_SEQUENCE_HEADER: u8 = 1;

/// "av01." and the profile, the level and tier, and the bit depth of the sequence header OBU an
/// AV1 key frame starts with, as the AV1 codec ISO media file format binding (§5) writes them for
/// WebCodecs: `av01.P.LLT.DD`. The OBU must be the temporal unit's first, carry its size field
/// and fit in the unit, as a host frames every key frame (docs/direct.md §3.3).
fn av1_codec_of(obus: &[u8]) -> Option<String> {
    let header = *obus.first()?;
    let has_extension = header & 0x04 != 0;
    // The forbidden bit is clear, the type is a sequence header, and the size field is there.
    if header & 0x80 != 0 || (header >> 3) & 0x0f != AV1_SEQUENCE_HEADER || header & 0x02 == 0 {
        return None;
    }
    let at = 1 + usize::from(has_extension);
    let (size, used) = leb128(obus.get(at..)?)?;
    let start = at + used;
    let payload = obus.get(start..start.checked_add(usize::try_from(size).ok()?)?)?;
    let sequence = av1_sequence(payload)?;
    let tier = if sequence.tier == 0 { 'M' } else { 'H' };
    Some(format!(
        "av01.{}.{:02}{tier}.{:02}",
        sequence.profile, sequence.level, sequence.bit_depth
    ))
}

/// An unsigned LEB128 number of at most eight bytes (AV1 §4.10.5), and how many bytes it took.
fn leb128(bytes: &[u8]) -> Option<(u64, usize)> {
    let mut value = 0u64;
    for (index, byte) in bytes.iter().take(8).enumerate() {
        value |= u64::from(byte & 0x7f) << (index * 7);
        if byte & 0x80 == 0 {
            return Some((value, index + 1));
        }
    }
    None
}

/// What a codec string takes from a sequence header.
#[derive(Debug, PartialEq, Eq)]
struct Av1Sequence {
    profile: u8,
    /// `seq_level_idx` of the first operating point.
    level: u8,
    tier: u8,
    bit_depth: u8,
}

/// Reads bits from the most significant bit of the first byte on.
struct Bits<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Bits<'_> {
    fn read(&mut self, count: u32) -> Option<u32> {
        let mut value = 0u32;
        for _ in 0..count {
            let byte = *self.bytes.get(self.at / 8)?;
            let bit = (byte >> (7 - self.at % 8)) & 1;
            value = (value << 1) | u32::from(bit);
            self.at += 1;
        }
        Some(value)
    }

    fn flag(&mut self) -> Option<bool> {
        Some(self.read(1)? == 1)
    }

    /// `uvlc()` (AV1 §4.10.3).
    fn uvlc(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while !self.flag()? {
            zeros += 1;
            if zeros >= 32 {
                return None;
            }
        }
        Some(self.read(zeros)? + ((1u32 << zeros) - 1))
    }
}

/// A sequence header OBU's payload up to its colour config's bit depth (AV1 §5.5): the
/// profile, the first operating point's level and tier, and the bit depth. `None` for a
/// payload that ends first, or a profile above 2.
fn av1_sequence(payload: &[u8]) -> Option<Av1Sequence> {
    let mut bits = Bits {
        bytes: payload,
        at: 0,
    };
    let profile = u8::try_from(bits.read(3)?).ok()?;
    if profile > 2 {
        return None;
    }
    let _still_picture = bits.flag()?;
    let reduced = bits.flag()?;
    let (level, tier);
    if reduced {
        level = bits.read(5)?;
        tier = 0;
    } else {
        let mut buffer_delay_bits = 0;
        let has_timing = bits.flag()?;
        let mut has_decoder_model = false;
        if has_timing {
            bits.read(32)?; // num_units_in_display_tick
            bits.read(32)?; // time_scale
            if bits.flag()? {
                bits.uvlc()?; // num_ticks_per_picture_minus_1
            }
            has_decoder_model = bits.flag()?;
            if has_decoder_model {
                buffer_delay_bits = bits.read(5)? + 1;
                bits.read(32)?; // num_units_in_decoding_tick
                bits.read(5)?; // buffer_removal_time_length_minus_1
                bits.read(5)?; // frame_presentation_time_length_minus_1
            }
        }
        let has_initial_display_delay = bits.flag()?;
        let operating_points = bits.read(5)? + 1;
        let (mut first_level, mut first_tier) = (0, 0);
        for point in 0..operating_points {
            bits.read(12)?; // operating_point_idc
            let point_level = bits.read(5)?;
            let point_tier = if point_level > 7 { bits.read(1)? } else { 0 };
            if has_decoder_model && bits.flag()? {
                bits.read(buffer_delay_bits)?; // decoder_buffer_delay
                bits.read(buffer_delay_bits)?; // encoder_buffer_delay
                bits.read(1)?; // low_delay_mode_flag
            }
            if has_initial_display_delay && bits.flag()? {
                bits.read(4)?; // initial_display_delay_minus_1
            }
            if point == 0 {
                (first_level, first_tier) = (point_level, point_tier);
            }
        }
        (level, tier) = (first_level, first_tier);
    }
    let width_bits = bits.read(4)? + 1;
    let height_bits = bits.read(4)? + 1;
    bits.read(width_bits)?; // max_frame_width_minus_1
    bits.read(height_bits)?; // max_frame_height_minus_1
    if !reduced && bits.flag()? {
        bits.read(4)?; // delta_frame_id_length_minus_2
        bits.read(3)?; // additional_frame_id_length_minus_1
    }
    bits.read(3)?; // use_128x128_superblock, enable_filter_intra, enable_intra_edge_filter
    if !reduced {
        bits.read(4)?; // enable_interintra_compound, masked_compound, warped_motion, dual_filter
        let has_order_hint = bits.flag()?;
        if has_order_hint {
            bits.read(2)?; // enable_jnt_comp, enable_ref_frame_mvs
        }
        // seq_choose_screen_content_tools, else seq_force_screen_content_tools.
        let screen_content_tools = if bits.flag()? { 2 } else { bits.read(1)? };
        if screen_content_tools > 0 && !bits.flag()? {
            bits.read(1)?; // seq_force_integer_mv
        }
        if has_order_hint {
            bits.read(3)?; // order_hint_bits_minus_1
        }
    }
    bits.read(3)?; // enable_superres, enable_cdef, enable_restoration
    let high_bit_depth = bits.flag()?;
    let bit_depth = match (profile, high_bit_depth) {
        (2, true) => {
            if bits.flag()? {
                12
            } else {
                10
            }
        }
        (_, true) => 10,
        (_, false) => 8,
    };
    Some(Av1Sequence {
        profile,
        level: u8::try_from(level).ok()?,
        tier: u8::try_from(tier).ok()?,
        bit_depth,
    })
}

/// The NAL unit type of an H.264 sequence parameter set.
const H264_SPS: u8 = 7;
/// The NAL unit type of an HEVC sequence parameter set.
const HEVC_SPS: u8 = 33;

/// The first NAL unit of an Annex B access unit whose header byte `is_wanted`, from its header on.
fn find_unit(annex_b: &[u8], is_wanted: impl Fn(u8) -> bool) -> Option<&[u8]> {
    let mut at = 0;
    while let Some(start) = after_start_code(annex_b, at) {
        let rest = &annex_b[start..];
        // A unit ends where the next start code, or the zero before a four-byte one, begins:
        // inside a unit two zeros are never followed by a byte below 3.
        let end = rest
            .windows(3)
            .position(|window| window[0] == 0 && window[1] == 0 && window[2] <= 1)
            .unwrap_or(rest.len());
        let unit = &rest[..end];
        if unit.first().is_some_and(|header| is_wanted(*header)) {
            return Some(unit);
        }
        at = start + end;
    }
    None
}

/// "avc1." and the hex of the profile, the constraint flags and the level of an H.264 key
/// frame's first sequence parameter set (NAL unit type 7).
fn h264_codec_of(annex_b: &[u8]) -> Option<String> {
    let unit = find_unit(annex_b, |header| header & 0x1f == H264_SPS)?;
    let [_, profile, constraints, level, ..] = *unit else {
        return None;
    };
    Some(format!("avc1.{profile:02x}{constraints:02x}{level:02x}"))
}

/// The bytes of the SPS an HEVC codec string is made of: its first byte, then
/// `profile_tier_level` up to the level (ISO/IEC 23008-2 §7.3.3, 7.3.2.2.1): 1 byte of
/// space, tier and profile, 4 of compatibility flags, 6 of constraint flags and the level.
const HEVC_SPS_PROFILE_BYTES: usize = 13;

/// "hvc1." and the profile, compatibility flags, tier and level, and constraint bytes of an
/// HEVC key frame's first sequence parameter set (NAL unit type 33), as ISO/IEC 14496-15 Annex
/// E.3 writes them for WebCodecs: the profile space as a letter (none for 0) and the profile
/// in decimal, the 32 compatibility flags in hex with their bit order reversed (flag 0 is the
/// stream's first bit and the string's last), "L" or "H" for the tier and the level in decimal,
/// and the six constraint bytes in hex without the trailing zero ones.
fn hevc_codec_of(annex_b: &[u8]) -> Option<String> {
    let unit = find_unit(annex_b, |header| (header >> 1) & 0x3f == HEVC_SPS)?;
    // The unit's header is two bytes. The fields are read from the payload without its emulation
    // prevention bytes: an encoder writes one wherever the flags or constraint bytes hold two
    // zeros in a row, which is in every ordinary SPS.
    let rbsp = unescape(unit.get(2..)?, HEVC_SPS_PROFILE_BYTES);
    let [_, tier_and_profile, c0, c1, c2, c3, k0, k1, k2, k3, k4, k5, level] = *rbsp.as_slice()
    else {
        return None;
    };
    let space = match tier_and_profile >> 6 {
        0 => String::new(),
        space => char::from(b'A' + space - 1).to_string(),
    };
    let tier = if tier_and_profile & 0x20 == 0 {
        'L'
    } else {
        'H'
    };
    let compatibility = u32::from_be_bytes([c0, c1, c2, c3]).reverse_bits();
    let constraints = [k0, k1, k2, k3, k4, k5];
    let kept = constraints.len()
        - constraints
            .iter()
            .rev()
            .take_while(|byte| **byte == 0)
            .count();
    let constraints: String = constraints[..kept]
        .iter()
        .map(|byte| format!(".{byte:X}"))
        .collect();
    Some(format!(
        "hvc1.{space}{}.{compatibility:x}.{tier}{level}{constraints}",
        tier_and_profile & 0x1f
    ))
}

/// The first `wanted` bytes of a NAL unit's payload with its emulation prevention bytes (a 3 after
/// two zeros) taken out; fewer when the unit ends first.
fn unescape(payload: &[u8], wanted: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(wanted);
    let mut zeros = 0;
    for byte in payload {
        if out.len() == wanted {
            break;
        }
        if zeros >= 2 && *byte == 3 {
            zeros = 0;
            continue;
        }
        zeros = if *byte == 0 { zeros + 1 } else { 0 };
        out.push(*byte);
    }
    out
}

/// The index just past the first start code (0, 0, 1) at or after `from`.
fn after_start_code(bytes: &[u8], from: usize) -> Option<usize> {
    let position = bytes
        .get(from..)?
        .windows(3)
        .position(|window| window == [0, 0, 1])?;
    Some(from + position + 3)
}

/// The width and height a JPEG's one frame header (SOF) gives, read without decoding it, by
/// walking its segments to the first scan (SOS). `None` for bytes that reach no scan, that have
/// no frame header or a second one before the scan, or whose frame header's length is not that
/// of its components.
fn jpeg_size(bytes: &[u8]) -> Option<(u16, u16)> {
    if !bytes.starts_with(&[0xff, 0xd8]) {
        return None;
    }
    let mut size = None;
    let mut at = 2;
    loop {
        if *bytes.get(at)? != 0xff {
            return None;
        }
        while *bytes.get(at)? == 0xff {
            at += 1;
        }
        let marker = *bytes.get(at)?;
        at += 1;
        match marker {
            // Markers that stand alone.
            0x01 | 0xd0..=0xd7 => continue,
            0xda => return size,
            // Another image or its end before the scan.
            0xd8 | 0xd9 => return None,
            _ => {}
        }
        let length = usize::from(u16::from_be_bytes([*bytes.get(at)?, *bytes.get(at + 1)?]));
        if length < 2 {
            return None;
        }
        if is_frame_header(marker) {
            if size.is_some() {
                return None;
            }
            size = Some(frame_size(bytes.get(at..at + length)?)?);
        }
        at += length;
    }
}

/// SOF0 to SOF15, which are not DHT, JPG and DAC.
fn is_frame_header(marker: u8) -> bool {
    matches!(marker, 0xc0..=0xcf) && !matches!(marker, 0xc4 | 0xc8 | 0xcc)
}

/// A frame header's segment from its length on: length, precision, height, width, the count
/// of components and three bytes for each.
fn frame_size(segment: &[u8]) -> Option<(u16, u16)> {
    let components = usize::from(*segment.get(7)?);
    if segment.len() != 8 + 3 * components {
        return None;
    }
    let height = u16::from_be_bytes([segment[3], segment[4]]);
    let width = u16::from_be_bytes([segment[5], segment[6]]);
    Some((width, height))
}

#[wasm_bindgen]
pub enum QualityPreset {
    Native,
    SharpText,
    SmoothMotion,
    LowBandwidth,
}

impl From<QualityPreset> for Preset {
    fn from(value: QualityPreset) -> Self {
        match value {
            QualityPreset::Native => Preset::Native,
            QualityPreset::SharpText => Preset::SharpText,
            QualityPreset::SmoothMotion => Preset::SmoothMotion,
            QualityPreset::LowBandwidth => Preset::LowBandwidth,
        }
    }
}

#[wasm_bindgen]
pub struct QualitySettings(Settings);

#[wasm_bindgen]
impl QualitySettings {
    #[wasm_bindgen(getter)]
    pub fn manual(&self) -> bool {
        self.0.manual
    }
    #[wasm_bindgen(getter = scalePermille)]
    pub fn scale_permille(&self) -> u16 {
        self.0.scale_permille
    }
    #[wasm_bindgen(getter)]
    pub fn priority(&self) -> u8 {
        self.0.priority
    }
    #[wasm_bindgen(getter = maxFps)]
    pub fn max_fps(&self) -> u8 {
        self.0.max_fps
    }
    #[wasm_bindgen(getter = maxBitrateKbps)]
    pub fn max_bitrate_kbps(&self) -> u32 {
        self.0.max_bitrate_kbps
    }
    #[wasm_bindgen(getter = reduceAudio)]
    pub fn reduce_audio(&self) -> bool {
        self.0.reduce_audio
    }
}

#[wasm_bindgen(js_name = qualityDefaults)]
pub fn quality_defaults() -> QualitySettings {
    QualitySettings(Settings::guest_default())
}

#[wasm_bindgen(js_name = qualityPreset)]
pub fn quality_preset(preset: QualityPreset) -> QualitySettings {
    QualitySettings(Settings::preset(preset.into()))
}

#[wasm_bindgen]
pub struct QualityWords;

#[wasm_bindgen]
impl QualityWords {
    #[wasm_bindgen(getter)]
    pub fn quality(&self) -> String {
        rdx_words::quality::QUALITY.into()
    }
    #[wasm_bindgen(getter)]
    pub fn applying(&self) -> String {
        rdx_words::quality::APPLYING.into()
    }
    #[wasm_bindgen(getter)]
    pub fn mode(&self) -> String {
        rdx_words::quality::MODE.into()
    }
    #[wasm_bindgen(getter)]
    pub fn presets(&self) -> String {
        rdx_words::quality::PRESETS.into()
    }
    #[wasm_bindgen(getter)]
    pub fn native(&self) -> String {
        rdx_words::quality::NATIVE.into()
    }
    #[wasm_bindgen(getter = enforcedFrameLimit)]
    pub fn enforced_frame_limit(&self) -> String {
        rdx_words::quality::ENFORCED_FRAME_LIMIT.into()
    }
    #[wasm_bindgen(getter = targetBitrate)]
    pub fn target_bitrate(&self) -> String {
        rdx_words::quality::TARGET_BITRATE.into()
    }
    #[wasm_bindgen(getter)]
    pub fn unavailable(&self) -> String {
        rdx_words::quality::UNAVAILABLE.into()
    }
    #[wasm_bindgen(getter)]
    pub fn auto(&self) -> String {
        rdx_words::quality::MODE_AUTO.into()
    }
    #[wasm_bindgen(getter)]
    pub fn manual(&self) -> String {
        rdx_words::quality::MODE_MANUAL.into()
    }
    #[wasm_bindgen(getter = sharpText)]
    pub fn sharp_text(&self) -> String {
        rdx_words::quality::PRESET_SHARP_TEXT.into()
    }
    #[wasm_bindgen(getter = smoothMotion)]
    pub fn smooth_motion(&self) -> String {
        rdx_words::quality::PRESET_SMOOTH_MOTION.into()
    }
    #[wasm_bindgen(getter = lowBandwidth)]
    pub fn low_bandwidth(&self) -> String {
        rdx_words::quality::PRESET_LOW_BANDWIDTH.into()
    }
    #[wasm_bindgen(getter)]
    pub fn performance(&self) -> String {
        rdx_words::quality::PRIORITY_PERFORMANCE.into()
    }
    #[wasm_bindgen(getter = leaningPerformance)]
    pub fn leaning_performance(&self) -> String {
        rdx_words::quality::PRIORITY_LEANING_PERFORMANCE.into()
    }
    #[wasm_bindgen(getter)]
    pub fn balanced(&self) -> String {
        rdx_words::quality::PRIORITY_BALANCED.into()
    }
    #[wasm_bindgen(getter = leaningQuality)]
    pub fn leaning_quality(&self) -> String {
        rdx_words::quality::PRIORITY_LEANING_QUALITY.into()
    }
    #[wasm_bindgen(getter = qualityPriority)]
    pub fn quality_priority(&self) -> String {
        rdx_words::quality::PRIORITY_QUALITY.into()
    }
    #[wasm_bindgen(getter)]
    pub fn priority(&self) -> String {
        rdx_words::quality::QUALITY_PRIORITY.into()
    }
    #[wasm_bindgen(getter)]
    pub fn resolution(&self) -> String {
        rdx_words::quality::QUALITY_RESOLUTION.into()
    }
    #[wasm_bindgen(getter = frameRate)]
    pub fn frame_rate(&self) -> String {
        rdx_words::quality::QUALITY_FRAME_RATE.into()
    }
    #[wasm_bindgen(getter)]
    pub fn bitrate(&self) -> String {
        rdx_words::quality::QUALITY_BITRATE.into()
    }
    #[wasm_bindgen(getter = noLimit)]
    pub fn no_limit(&self) -> String {
        rdx_words::quality::QUALITY_NO_LIMIT.into()
    }
    #[wasm_bindgen(getter = reduceSound)]
    pub fn reduce_sound(&self) -> String {
        rdx_words::quality::REDUCE_SOUND.into()
    }
    #[wasm_bindgen(getter)]
    pub fn filter(&self) -> String {
        rdx_words::quality::QUALITY_FILTER.into()
    }
    #[wasm_bindgen(getter = filterAuto)]
    pub fn filter_auto(&self) -> String {
        rdx_words::quality::FILTER_AUTO.into()
    }
    #[wasm_bindgen(getter = filterBilinear)]
    pub fn filter_bilinear(&self) -> String {
        rdx_words::quality::FILTER_BILINEAR.into()
    }
    #[wasm_bindgen(getter = filterSharp)]
    pub fn filter_sharp(&self) -> String {
        rdx_words::quality::FILTER_SHARP.into()
    }
    #[wasm_bindgen(getter = hostUnsupported)]
    pub fn host_unsupported(&self) -> String {
        rdx_words::quality::HOST_UNSUPPORTED.into()
    }
    #[wasm_bindgen(getter = currentOutput)]
    pub fn current_output(&self) -> String {
        rdx_words::quality::CURRENT_OUTPUT.into()
    }
    #[wasm_bindgen(getter = soundUnavailable)]
    pub fn sound_unavailable(&self) -> String {
        rdx_words::quality::SOUND_UNAVAILABLE.into()
    }
    #[wasm_bindgen(getter = soundFull)]
    pub fn sound_full(&self) -> String {
        rdx_words::quality::SOUND_FULL.into()
    }
    #[wasm_bindgen(getter = soundReduced)]
    pub fn sound_reduced(&self) -> String {
        rdx_words::quality::SOUND_REDUCED.into()
    }
    #[wasm_bindgen(getter = soundPaused)]
    pub fn sound_paused(&self) -> String {
        rdx_words::quality::SOUND_PAUSED.into()
    }
}

#[wasm_bindgen(js_name = qualityWords)]
pub fn quality_words() -> QualityWords {
    QualityWords
}

/// GUI-safe viewer microphone wording sourced 100% from `rdx_words::mic::*` for the browser
/// Guest and Web Connect pages (`mic.js`).
#[wasm_bindgen]
pub struct MicWords;

#[wasm_bindgen]
impl MicWords {
    #[wasm_bindgen(getter)]
    pub fn microphone(&self) -> String {
        rdx_words::mic::MICROPHONE.into()
    }
    #[wasm_bindgen(getter = micOn)]
    pub fn mic_on(&self) -> String {
        rdx_words::mic::MIC_ON.into()
    }
    #[wasm_bindgen(getter = micOff)]
    pub fn mic_off(&self) -> String {
        rdx_words::mic::MIC_OFF.into()
    }
    #[wasm_bindgen(getter = micMuted)]
    pub fn mic_muted(&self) -> String {
        rdx_words::mic::MIC_MUTED.into()
    }
    #[wasm_bindgen(getter = micLive)]
    pub fn mic_live(&self) -> String {
        rdx_words::mic::MIC_LIVE.into()
    }
    #[wasm_bindgen(getter = micMode)]
    pub fn mic_mode(&self) -> String {
        rdx_words::mic::MIC_MODE.into()
    }
    #[wasm_bindgen(getter = holdToTalk)]
    pub fn hold_to_talk(&self) -> String {
        rdx_words::mic::MIC_HOLD_TO_TALK.into()
    }
    #[wasm_bindgen(getter)]
    pub fn continuous(&self) -> String {
        rdx_words::mic::MIC_CONTINUOUS.into()
    }
    #[wasm_bindgen(getter = inputDevice)]
    pub fn input_device(&self) -> String {
        rdx_words::mic::MIC_INPUT_DEVICE.into()
    }
    #[wasm_bindgen(getter = defaultInput)]
    pub fn default_input(&self) -> String {
        rdx_words::mic::MIC_DEFAULT_INPUT.into()
    }
    #[wasm_bindgen(getter = noiseSuppression)]
    pub fn noise_suppression(&self) -> String {
        rdx_words::mic::MIC_NOISE_SUPPRESSION.into()
    }
    #[wasm_bindgen(getter = noiseSuppressionNote)]
    pub fn noise_suppression_note(&self) -> String {
        rdx_words::mic::MIC_NOISE_SUPPRESSION_NOTE.into()
    }
    #[wasm_bindgen(getter = permissionDenied)]
    pub fn permission_denied(&self) -> String {
        rdx_words::mic::MIC_PERMISSION_DENIED.into()
    }
    #[wasm_bindgen(getter = noInputDevice)]
    pub fn no_input_device(&self) -> String {
        rdx_words::mic::MIC_NO_INPUT_DEVICE.into()
    }
    #[wasm_bindgen(getter = browserUnsupported)]
    pub fn browser_unsupported(&self) -> String {
        rdx_words::mic::MIC_BROWSER_UNSUPPORTED.into()
    }
    #[wasm_bindgen(getter = hostDriverMissing)]
    pub fn host_driver_missing(&self) -> String {
        rdx_words::mic::MIC_HOST_DRIVER_MISSING.into()
    }
    #[wasm_bindgen(getter = hostUnsupported)]
    pub fn host_unsupported(&self) -> String {
        rdx_words::mic::MIC_HOST_UNSUPPORTED.into()
    }
    #[wasm_bindgen(getter = hostDisabled)]
    pub fn host_disabled(&self) -> String {
        rdx_words::mic::MIC_HOST_DISABLED.into()
    }
    #[wasm_bindgen(getter = guestDisallowed)]
    pub fn guest_disallowed(&self) -> String {
        rdx_words::mic::MIC_GUEST_DISALLOWED.into()
    }
    #[wasm_bindgen(getter = driverError)]
    pub fn driver_error(&self) -> String {
        rdx_words::mic::MIC_DRIVER_ERROR.into()
    }
    #[wasm_bindgen(getter = pausedForConnection)]
    pub fn paused_for_connection(&self) -> String {
        rdx_words::mic::MIC_PAUSED_FOR_CONNECTION.into()
    }
    #[wasm_bindgen(getter = bluetoothHfpNote)]
    pub fn bluetooth_hfp_note(&self) -> String {
        rdx_words::mic::MIC_BLUETOOTH_HFP_NOTE.into()
    }
    #[wasm_bindgen(getter = turnedOffReconnect)]
    pub fn turned_off_reconnect(&self) -> String {
        rdx_words::mic::MIC_TURNED_OFF_RECONNECT.into()
    }
    #[wasm_bindgen(getter = turnedOffInterrupted)]
    pub fn turned_off_interrupted(&self) -> String {
        rdx_words::mic::MIC_TURNED_OFF_INTERRUPTED.into()
    }
    #[wasm_bindgen(getter = aecUnavailableNote)]
    pub fn aec_unavailable_note(&self) -> String {
        rdx_words::mic::MIC_AEC_UNAVAILABLE_NOTE.into()
    }
    #[wasm_bindgen(getter = voiceIsolationNote)]
    pub fn voice_isolation_note(&self) -> String {
        rdx_words::mic::MIC_VOICE_ISOLATION_NOTE.into()
    }
}

#[wasm_bindgen(js_name = micWords)]
pub fn mic_words() -> MicWords {
    MicWords
}

#[wasm_bindgen(js_name = micHostDriverMissingOn)]
pub fn mic_host_driver_missing_on(host: &str) -> String {
    rdx_words::mic::host_driver_missing_on(host)
}

/// Maps a wire `MicHostState` byte (`2 HostOff`, `3 DriverMissing`, `4 DriverError`, `5 Paused`,
/// `6 Disallowed`) to its GUI-safe note from `rdx_words::mic::*`, or `undefined` for `Ready` /
/// `Active` / unknown codes.
#[wasm_bindgen(js_name = micStateNote)]
pub fn mic_state_note(state: u8) -> Option<String> {
    let note = match MicHostState::from_wire(state).ok()? {
        MicHostState::HostOff => rdx_words::mic::MIC_HOST_DISABLED,
        MicHostState::DriverMissing => rdx_words::mic::MIC_HOST_DRIVER_MISSING,
        MicHostState::DriverError => rdx_words::mic::MIC_DRIVER_ERROR,
        MicHostState::Paused => rdx_words::mic::MIC_PAUSED_FOR_CONNECTION,
        MicHostState::Disallowed => rdx_words::mic::MIC_GUEST_DISALLOWED,
        MicHostState::Ready | MicHostState::Active => return None,
    };
    Some(note.to_owned())
}

/// The codec to choose (0 JPEG, 1 H.264, 2 HEVC, 3 AV1) of what the host `offered` and the
/// browser decodes: AV1, then HEVC, then H.264, then JPEG, as the wire crate orders them. Ask
/// again without the codec that failed for the next in line.
#[wasm_bindgen(js_name = pickCodec)]
pub fn pick_codec(offered: u8, can_h264: bool, can_hevc: bool, can_av1: bool) -> u8 {
    let decodes = (if can_h264 { Codec::H264.bit() } else { 0 })
        | (if can_hevc { Codec::Hevc.bit() } else { 0 })
        | (if can_av1 { Codec::Av1.bit() } else { 0 });
    choose_codec(offered, decodes).byte()
}

#[wasm_bindgen]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepKind {
    Send,
    Answer,
    /// A compressed frame, for the browser to decode: `jpeg` has its bytes, and `frame` its
    /// number.
    Jpeg,
    Pointer,
    Pending,
    Refused,
    /// The host's offer of codecs besides JPEG, and sound: `offered` has it for `pickCodec`, and
    /// `offersSound` says whether sound is in it.
    Offer,
    /// An H.264 or HEVC frame, for the browser's decoder: `video` has its bytes in Annex B,
    /// `frame` its number, `key` whether it is a key frame, `videoCodec` its codec and `codec` a
    /// key frame's codec string.
    Video,
    /// One Opus packet of the host's sound, after the tab listened: `sound` has its bytes and `soundSeq` its
    /// number, by the stream or by datagram.
    Sound,
    QualityState,
    Receiving,
    /// The host accepted the datagram HELLO: the attempt's keys are made and the host probes the carrier.
    LaneAnswered,
    /// The host refused the HELLO; `laneReason` says why (1 no lane, 2 off, 3 size, 4 not video, 5 bad key,
    /// 6 too early). The attempt has ended.
    LaneRefused,
    /// The host accepted the HELLO but the exchange failed: `reply` is a SILENT to send on the stream now.
    LaneKeysFailed,
    /// Video goes by datagram from frame `laneFrom`. The page calls `datagramTimer` at once, which hands on the
    /// frames already complete.
    LaneSwitched,
    /// The attempt ended, `laneReason` saying why (§3.4's fallback reasons, 1 to 8); with `laneFrom`, video is
    /// back on the stream from that frame, a key frame. Its keys are gone, and the page closes its datagram reads.
    LaneEnded,
    /// Host bilateral P2P consent signal (tag 26); `p2pAllow` carries whether the host allows direct P2P.
    P2pConsent,
    /// Host WebRTC P2P signaling message (tag 28); `p2pAttemptId`, `p2pSignalKind`, and `p2pSignalPayload` carry it.
    P2pRtcSignal,
    /// The host's extended capability offer: `offersCursor` says whether local OS cursor is offered.
    OfferExt,
    /// A standard CSS cursor keyword update: `cursorKeyword` holds its 0..=14 allowlisted code.
    CursorKeyword,
    /// A custom PNG cursor shape update: `cursorId`, `width`, `height`, `cursorHotspotX`,
    /// `cursorHotspotY`, `cursorScale`, and `cursorPng()`.
    CursorShape,
    /// Reuse a previously cached custom PNG cursor by `cursorId`.
    CursorUse,
    /// Hide the cursor over the canvas (`cursor: none`).
    CursorHidden,
    /// Opt-in host pacing and congestion diagnostics snapshot (tag 35).
    PaceStats,
    /// Host microphone availability/status update (tag 37): `micState` and `micAccepts10ms`.
    MicState,
}

/// What one message from the host did. The bytes of a frame cross to the page as one typed
/// array, never as text.
#[wasm_bindgen]
pub struct Step {
    kind: StepKind,
    input: bool,
    width: u16,
    height: u16,
    frame: Option<u32>,
    key: bool,
    codec: Option<String>,
    video_codec: u8,
    offered: u8,
    reset: bool,
    pause: bool,
    quality_serial: u16,
    quality_native_width: u16,
    quality_native_height: u16,
    quality_width: u16,
    quality_height: u16,
    quality_fps: u8,
    quality_bitrate_kbps: u32,
    quality_audio: u8,
    receive_frame: Option<u32>,
    received_bytes: u32,
    total_bytes: u32,
    sound_seq: Option<u32>,
    lane_reason: u8,
    lane_from: Option<u32>,
    p2p_allow: bool,
    p2p_attempt_id: u8,
    p2p_signal_kind: u8,
    p2p_signal_payload: String,
    offers_cursor: bool,
    offers_diagnostics: bool,
    offers_microphone: bool,
    mic_state: u8,
    mic_accepts_10ms: bool,
    cursor_keyword: u8,
    cursor_id: u32,
    cursor_hotspot_x: u16,
    cursor_hotspot_y: u16,
    cursor_scale: u8,
    pace_stats: PaceStats,
    bytes: Vec<u8>,
}

impl Step {
    fn of(kind: StepKind, bytes: Vec<u8>) -> Self {
        Self {
            kind,
            input: false,
            width: 0,
            height: 0,
            frame: None,
            key: false,
            codec: None,
            video_codec: 0,
            offered: 0,
            reset: false,
            pause: false,
            quality_serial: 0,
            quality_native_width: 0,
            quality_native_height: 0,
            quality_width: 0,
            quality_height: 0,
            quality_fps: 0,
            quality_bitrate_kbps: 0,
            quality_audio: 0,
            receive_frame: None,
            received_bytes: 0,
            total_bytes: 0,
            sound_seq: None,
            lane_reason: 0,
            lane_from: None,
            p2p_allow: false,
            p2p_attempt_id: 0,
            p2p_signal_kind: 0,
            p2p_signal_payload: String::new(),
            offers_cursor: false,
            offers_diagnostics: false,
            offers_microphone: false,
            mic_state: 0,
            mic_accepts_10ms: false,
            cursor_keyword: 0,
            cursor_id: 0,
            cursor_hotspot_x: 0,
            cursor_hotspot_y: 0,
            cursor_scale: 1,
            pace_stats: PaceStats::default(),
            bytes,
        }
    }
}

#[wasm_bindgen]
impl Step {
    #[wasm_bindgen(getter)]
    pub fn kind(&self) -> StepKind {
        self.kind
    }

    #[wasm_bindgen(getter)]
    pub fn input(&self) -> bool {
        self.input
    }

    /// A compressed or video frame's number, for `shown`; `undefined` for a frame from an older
    /// host, which is not said to be shown, and for every other step.
    #[wasm_bindgen(getter)]
    pub fn frame(&self) -> Option<u32> {
        self.frame
    }

    #[wasm_bindgen(getter = receiveFrame)]
    pub fn receive_frame(&self) -> Option<u32> {
        self.receive_frame
    }

    #[wasm_bindgen(getter = receivedBytes)]
    pub fn received_bytes(&self) -> u32 {
        self.received_bytes
    }

    #[wasm_bindgen(getter = totalBytes)]
    pub fn total_bytes(&self) -> u32 {
        self.total_bytes
    }

    #[wasm_bindgen(getter)]
    pub fn width(&self) -> u32 {
        u32::from(self.width)
    }

    #[wasm_bindgen(getter)]
    pub fn height(&self) -> u32 {
        u32::from(self.height)
    }

    /// Whether a video frame is a key frame, which a decoder can start from.
    #[wasm_bindgen(getter)]
    pub fn key(&self) -> bool {
        self.key
    }

    /// A video key frame's codec string, such as "avc1.640034", to configure the decoder with;
    /// `undefined` for every other step.
    #[wasm_bindgen(getter)]
    pub fn codec(&self) -> Option<String> {
        self.codec.clone()
    }

    /// The host's offer, to hand `pickCodec` back; the page does not read its bits itself.
    #[wasm_bindgen(getter)]
    pub fn offered(&self) -> u8 {
        self.offered
    }

    /// Whether the offer includes sound.
    #[wasm_bindgen(getter = offersSound)]
    pub fn offers_sound(&self) -> bool {
        self.offered & OFFERS_SOUND != 0
    }

    /// Whether the offer includes keys: the page sends a key only after one that does.
    #[wasm_bindgen(getter = offersKeys)]
    pub fn offers_keys(&self) -> bool {
        self.offered & OFFERS_KEYS != 0
    }

    /// A video frame's codec as a choice names it (1 H.264, 2 HEVC); 0 for every other step.
    #[wasm_bindgen(getter = videoCodec)]
    pub fn video_codec(&self) -> u8 {
        self.video_codec
    }

    /// Whether a sound packet's encoder was made anew before it.
    #[wasm_bindgen(getter)]
    pub fn reset(&self) -> bool {
        self.reset
    }

    /// Whether no sound packet follows a sound packet until sound resumes.
    #[wasm_bindgen(getter)]
    pub fn pause(&self) -> bool {
        self.pause
    }

    #[wasm_bindgen(getter = qualitySerial)]
    pub fn quality_serial(&self) -> u16 {
        self.quality_serial
    }

    #[wasm_bindgen(getter = qualityNativeWidth)]
    pub fn quality_native_width(&self) -> u16 {
        self.quality_native_width
    }

    #[wasm_bindgen(getter = qualityNativeHeight)]
    pub fn quality_native_height(&self) -> u16 {
        self.quality_native_height
    }

    #[wasm_bindgen(getter = qualityWidth)]
    pub fn quality_width(&self) -> u16 {
        self.quality_width
    }

    #[wasm_bindgen(getter = qualityHeight)]
    pub fn quality_height(&self) -> u16 {
        self.quality_height
    }

    #[wasm_bindgen(getter = qualityFps)]
    pub fn quality_fps(&self) -> u8 {
        self.quality_fps
    }

    #[wasm_bindgen(getter = qualityBitrateKbps)]
    pub fn quality_bitrate_kbps(&self) -> u32 {
        self.quality_bitrate_kbps
    }

    #[wasm_bindgen(getter = qualityAudio)]
    pub fn quality_audio(&self) -> u8 {
        self.quality_audio
    }

    /// A sound packet's number, rising with every packet the host's encoder made; `undefined` for every other step.
    #[wasm_bindgen(getter = soundSeq)]
    pub fn sound_seq(&self) -> Option<u32> {
        self.sound_seq
    }

    /// Why a datagram attempt was refused or ended, for `LaneRefused` and `LaneEnded`; 0 for every other step.
    #[wasm_bindgen(getter = laneReason)]
    pub fn lane_reason(&self) -> u8 {
        self.lane_reason
    }

    /// The frame video moves at, for `LaneSwitched` and a `LaneEnded` that returns to the stream; `undefined`
    /// otherwise.
    #[wasm_bindgen(getter = laneFrom)]
    pub fn lane_from(&self) -> Option<u32> {
        self.lane_from
    }

    /// Whether the host allowed P2P in a `P2pConsent` step; `false` for every other step.
    #[wasm_bindgen(getter = p2pAllow)]
    pub fn p2p_allow(&self) -> bool {
        self.p2p_allow
    }

    /// Attempt identifier carried in a `P2pRtcSignal` step; 0 for every other step.
    #[wasm_bindgen(getter = p2pAttemptId)]
    pub fn p2p_attempt_id(&self) -> u8 {
        self.p2p_attempt_id
    }

    /// Signal kind carried in a `P2pRtcSignal` step (1 Offer, 2 Answer, 3 Candidate, 4 EndOfCandidates);
    /// 0 for every other step.
    #[wasm_bindgen(getter = p2pSignalKind)]
    pub fn p2p_signal_kind(&self) -> u8 {
        self.p2p_signal_kind
    }

    /// UTF-8 SDP or ICE candidate payload carried in a `P2pRtcSignal` step; empty otherwise.
    #[wasm_bindgen(getter = p2pSignalPayload)]
    pub fn p2p_signal_payload(&self) -> String {
        self.p2p_signal_payload.clone()
    }

    /// A sound packet's Opus bytes. Moves the bytes out, so a second call is empty.
    pub fn sound(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.bytes)
    }

    /// The message to send back to the host. Moves the bytes out, so a second call is empty.
    pub fn reply(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.bytes)
    }

    /// A compressed frame's bytes, checked to be the size `width` and `height` say. Moves the
    /// bytes out, so a second call is empty.
    pub fn jpeg(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.bytes)
    }

    /// Whether an `OfferExt` step offered local OS cursor updates.
    #[wasm_bindgen(getter = offersCursor)]
    pub fn offers_cursor(&self) -> bool {
        self.offers_cursor
    }

    /// Whether an `OfferExt` step offered opt-in host pacing diagnostics.
    #[wasm_bindgen(getter = offersDiagnostics)]
    pub fn offers_diagnostics(&self) -> bool {
        self.offers_diagnostics
    }

    /// Whether an `OfferExt` step offered viewer-to-host microphone forwarding.
    #[wasm_bindgen(getter = offersMicrophone)]
    pub fn offers_microphone(&self) -> bool {
        self.offers_microphone
    }

    /// Wire `MicHostState` code carried in a `StepKind.MicState` step (`0 Ready`, `1 Active`,
    /// `2 HostOff`, `3 DriverMissing`, `4 DriverError`, `5 Paused`, `6 Disallowed`).
    #[wasm_bindgen(getter = micState)]
    pub fn mic_state(&self) -> u8 {
        self.mic_state
    }

    /// Whether the host advertised 10 ms mono Opus acceptance in a `StepKind.MicState` step.
    #[wasm_bindgen(getter = micAccepts10ms)]
    pub fn mic_accepts_10ms(&self) -> bool {
        self.mic_accepts_10ms
    }

    #[wasm_bindgen(getter = onDatagrams)]
    pub fn on_datagrams(&self) -> bool {
        self.pace_stats.on_datagrams
    }

    #[wasm_bindgen(getter)]
    pub fn stalled(&self) -> bool {
        self.pace_stats.stalled
    }

    #[wasm_bindgen(getter = dgHeld)]
    pub fn dg_held(&self) -> bool {
        self.pace_stats.dg_held
    }

    #[wasm_bindgen(getter)]
    pub fn proxied(&self) -> bool {
        self.pace_stats.proxied
    }

    #[wasm_bindgen(getter = laneKind)]
    pub fn lane_kind(&self) -> String {
        self.pace_stats.lane_kind.as_str().into()
    }

    #[wasm_bindgen(getter)]
    pub fn bottleneck(&self) -> String {
        self.pace_stats.bottleneck.as_str().into()
    }

    #[wasm_bindgen(getter = lastCutReason)]
    pub fn last_cut_reason(&self) -> String {
        self.pace_stats.last_cut_reason.as_str().into()
    }

    #[wasm_bindgen(getter = maxQp)]
    pub fn max_qp(&self) -> u8 {
        self.pace_stats.max_qp
    }

    #[wasm_bindgen(getter = targetKbps)]
    pub fn target_kbps(&self) -> u32 {
        self.pace_stats.target_kbps
    }

    #[wasm_bindgen(getter = measuredKbps)]
    pub fn measured_kbps(&self) -> u32 {
        self.pace_stats.measured_kbps
    }

    #[wasm_bindgen(getter = carryCapKbps)]
    pub fn carry_cap_kbps(&self) -> u32 {
        self.pace_stats.carry_cap_kbps
    }

    #[wasm_bindgen(getter = ceilingKbps)]
    pub fn ceiling_kbps(&self) -> u32 {
        self.pace_stats.ceiling_kbps
    }

    #[wasm_bindgen(getter = rttMs)]
    pub fn rtt_ms(&self) -> u16 {
        self.pace_stats.rtt_ms
    }

    #[wasm_bindgen(getter = minRttMs)]
    pub fn min_rtt_ms(&self) -> u16 {
        self.pace_stats.min_rtt_ms
    }

    #[wasm_bindgen(getter = jitterMs)]
    pub fn jitter_ms(&self) -> u16 {
        self.pace_stats.jitter_ms
    }

    #[wasm_bindgen(getter = queueMs)]
    pub fn queue_ms(&self) -> u16 {
        self.pace_stats.queue_ms
    }

    #[wasm_bindgen(getter = fecOverheadPermille)]
    pub fn fec_overhead_permille(&self) -> u16 {
        self.pace_stats.fec_overhead_permille
    }

    #[wasm_bindgen(getter = encodeMs)]
    pub fn encode_ms(&self) -> u16 {
        self.pace_stats.encode_ms
    }

    #[wasm_bindgen(getter = sizerCapPermille)]
    pub fn sizer_cap_permille(&self) -> u16 {
        self.pace_stats.sizer_cap_permille
    }

    #[wasm_bindgen(getter = targetFps)]
    pub fn target_fps(&self) -> u8 {
        self.pace_stats.target_fps
    }

    #[wasm_bindgen(getter = inFlight)]
    pub fn in_flight(&self) -> u8 {
        self.pace_stats.in_flight
    }

    #[wasm_bindgen(getter)]
    pub fn cuts(&self) -> u16 {
        self.pace_stats.cuts
    }

    #[wasm_bindgen(getter = lossCuts)]
    pub fn loss_cuts(&self) -> u16 {
        self.pace_stats.loss_cuts
    }

    #[wasm_bindgen(getter = stallCuts)]
    pub fn stall_cuts(&self) -> u16 {
        self.pace_stats.stall_cuts
    }

    #[wasm_bindgen(getter)]
    pub fn raises(&self) -> u16 {
        self.pace_stats.raises
    }

    /// Standard CSS cursor keyword code (0..=14) for `CursorKeyword`.
    #[wasm_bindgen(getter = cursorKeyword)]
    pub fn cursor_keyword(&self) -> u8 {
        self.cursor_keyword
    }

    /// Custom cursor cache id for `CursorShape` and `CursorUse`.
    #[wasm_bindgen(getter = cursorId)]
    pub fn cursor_id(&self) -> u32 {
        self.cursor_id
    }

    /// Custom cursor hotspot X in physical pixels for `CursorShape`.
    #[wasm_bindgen(getter = cursorHotspotX)]
    pub fn cursor_hotspot_x(&self) -> u32 {
        u32::from(self.cursor_hotspot_x)
    }

    /// Custom cursor hotspot Y in physical pixels for `CursorShape`.
    #[wasm_bindgen(getter = cursorHotspotY)]
    pub fn cursor_hotspot_y(&self) -> u32 {
        u32::from(self.cursor_hotspot_y)
    }

    /// Custom cursor scale factor (1..=4) for `CursorShape`.
    #[wasm_bindgen(getter = cursorScale)]
    pub fn cursor_scale(&self) -> u8 {
        self.cursor_scale
    }

    /// A custom PNG cursor's validated bytes. Moves the bytes out, so a second call is empty.
    #[wasm_bindgen(js_name = cursorPng)]
    pub fn cursor_png(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.bytes)
    }

    /// A video frame's bytes in Annex B. Moves the bytes out, so a second call is empty.
    pub fn video(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.bytes)
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant, SystemTime};

    use rdx_guest::{
        host::Hello, judge, Channel, Codec, Control, Deadline, GuestAnswer, GuestLink, HostHello,
        LiveLink, Now, Psk, VideoCodec,
    };

    use super::*;

    /// A Web Connect tab dials with the browser key it made and the host key and grant the
    /// account service gave it: the host holding that key reads its first message, the host
    /// answers, and the tab reads the answer. A host key or grant of the wrong size starts nothing.
    #[test]
    fn a_web_tab_dials_with_its_browser_key_and_the_grant() {
        let key = WebKey::make().unwrap_or_else(|_| panic!("random source"));
        let (host_private, host_public) = rdx_guest::web_keypair().expect("random source");
        let grant = [3u8; WEB_GRANT_LEN];
        assert!(GuestTab::web(
            &key,
            &host_public[..31],
            &grant,
            None,
            GuestRequest::new(true)
        )
        .is_err());
        assert!(GuestTab::web(
            &key,
            &host_public,
            &grant[..205],
            None,
            GuestRequest::new(true)
        )
        .is_err());
        let mut tab = GuestTab::web(&key, &host_public, &grant, None, GuestRequest::new(true))
            .unwrap_or_else(|_| panic!("the keys are whole"));
        let hello = HostHello {
            instance: "ab".repeat(32).parse().expect("64 hex characters"),
            session: [9; 32],
        };
        let page_public: [u8; 32] = key.public().try_into().expect("32 bytes");
        let (answering, message2) = rdx_guest::answer_web(
            &tab.hello(),
            rdx_guest::WebKeys {
                own_private: &host_private,
                peer_public: &page_public,
                psk: &rdx_guest::NO_PASSWORD,
                grant: &grant,
            },
            &hello,
        )
        .expect("message 2");
        let mut step = tab.take(&message2);
        assert_eq!(step.kind(), StepKind::Send);
        let (mut host, asked) = answering.confirm(&step.reply()).expect("message 3");
        assert!(asked.input);
        let answer = GuestAnswer::settle(Control::Input, asked);
        let step = tab.take(&host.seal(&answer.bytes()).expect("answer"));
        assert_eq!(step.kind(), StepKind::Answer);
        assert!(step.input());
    }

    /// With a connection password, message 1 carries the password's first message, which only
    /// the host holding the grant's keys can open; the tab then reads only a message 2 made
    /// under the exchange's key. A wrong password and a paused one each say so.
    #[test]
    fn a_web_tab_with_a_password_dials_under_the_exchange_s_key() {
        let file = rdx_guest::register_web_password(b"correct horse").expect("a password");
        let grant = [3u8; WEB_GRANT_LEN];
        let (host_private, host_public) = rdx_guest::web_keypair().expect("random source");
        let hello = HostHello {
            instance: "ab".repeat(32).parse().expect("64 hex characters"),
            session: [9; 32],
        };
        let start = |typed: &str| {
            let key = WebKey::make().unwrap_or_else(|_| panic!("random source"));
            let password = WebPassword::start(typed).unwrap_or_else(|_| panic!("length"));
            let tab = GuestTab::web(
                &key,
                &host_public,
                &grant,
                Some(password),
                GuestRequest::new(true),
            )
            .unwrap_or_else(|_| panic!("the keys are whole"));
            let page_public: [u8; 32] = key.public().try_into().expect("32 bytes");
            let keys = rdx_guest::WebKeys {
                own_private: &host_private,
                peer_public: &page_public,
                psk: &rdx_guest::NO_PASSWORD,
                grant: &grant,
            };
            let opened = rdx_guest::WebOpened::open(&tab.hello(), keys).expect("message 1");
            let (login, answer) =
                rdx_guest::HostPasswordLogin::start(&file, opened.request(), &grant)
                    .expect("the first message, inside message 1");
            (tab, opened, login, answer)
        };

        let (mut refused_tab, _, _, refused_answer) = start("correct horse");
        assert_eq!(refused_tab.take(&[]).kind(), StepKind::Refused);
        assert_eq!(
            refused_tab.answer_password(&refused_answer),
            Err(GUEST_REFUSAL)
        );

        let (mut wrong, _, _, answer) = start("correct horsf");
        assert!(wrong.answer_password(&answer) == Err(WEB_PASSWORD_WRONG));
        let (mut paused, _, _, _) = start("correct horse");
        assert_eq!(
            paused.answer_password(rdx_guest::password_paused_frame()),
            Err(WEB_PASSWORD_PAUSED)
        );

        let (mut tab, opened, login, answer) = start("correct horse");
        let last = tab
            .answer_password(&answer)
            .unwrap_or_else(|_| panic!("the right password"));
        let host_psk = login.finish(&last).expect("the host's key");
        let (_, under_password) = opened.answer(&host_psk, &hello).expect("message 2");
        assert_eq!(tab.take(&under_password).kind(), StepKind::Send);

        let (mut keyless, opened, _, answer) = start("correct horse");
        keyless
            .answer_password(&answer)
            .unwrap_or_else(|_| panic!("the right password"));
        let (_, under_none) = opened
            .answer(&rdx_guest::NO_PASSWORD, &hello)
            .expect("message 2");
        assert_eq!(keyless.take(&under_none).kind(), StepKind::Refused);
    }

    #[test]
    fn web_key_from_private_matches_host_public_key_and_rejects_bad_keys() {
        assert!(WebKey::of_private(&[1; 31]).is_err());
        assert!(WebKey::of_private(&[0; 32]).is_err());
        let (raw_priv, expected_pub) = rdx_guest::web_keypair().expect("random source");
        let key = WebKey::of_private(&*raw_priv).expect("valid X25519 private key");
        assert_eq!(key.public(), expected_pub);
    }

    #[test]
    fn split_worker_password_exchange_derives_matching_psk_and_guards_reuse() {
        let file = rdx_guest::register_web_password(b"correct horse").expect("a password");
        let grant = [7u8; WEB_GRANT_LEN];
        let (host_private, host_public) = rdx_guest::web_keypair().expect("random source");
        let hello = HostHello {
            instance: "ab".repeat(32).parse().expect("64 hex characters"),
            session: [9; 32],
        };
        let key = WebKey::make().unwrap_or_else(|_| panic!("random source"));

        // Passwordless tab rejects external PSK installation.
        let mut passwordless = GuestTab::web_with_request(
            &key,
            &host_public,
            &grant,
            &[],
            GuestRequest::new(true),
            false,
        )
        .expect("passwordless tab");
        assert!(passwordless.install_web_psk(&[1u8; 32]).is_err());

        let mut worker_pw = WebPassword::start("correct horse").unwrap_or_else(|_| panic!("start"));
        let request = worker_pw.request();
        let mut tab = GuestTab::web_with_request(
            &key,
            &host_public,
            &grant,
            &request,
            GuestRequest::new(true),
            true,
        )
        .expect("tab with external password request");
        let page_public: [u8; 32] = key.public().try_into().expect("32 bytes");
        let opened = rdx_guest::WebOpened::open(
            &tab.hello(),
            rdx_guest::WebKeys {
                own_private: &host_private,
                peer_public: &page_public,
                psk: &rdx_guest::NO_PASSWORD,
                grant: &grant,
            },
        )
        .expect("message 1");
        let (login, answer) = rdx_guest::HostPasswordLogin::start(&file, opened.request(), &grant)
            .expect("host answer");

        let finished = worker_pw
            .finish_exchange(&answer, &grant)
            .expect("worker finish");
        let last = finished.last();
        let psk = finished.psk();
        assert!(tab.install_web_psk(&psk[..31]).is_err());
        tab.install_web_psk(&psk).expect("install derived psk");
        assert!(
            tab.install_web_psk(&psk).is_err(),
            "external psk installs only once"
        );

        let host_psk = login.finish(&last).expect("host verifies last");
        let (_, msg2) = opened.answer(&host_psk, &hello).expect("message 2");
        assert_eq!(tab.take(&msg2).kind(), StepKind::Send);

        // A refused tab also refuses external PSK installation.
        let mut refused_tab = GuestTab::web_with_request(
            &key,
            &host_public,
            &grant,
            &request,
            GuestRequest::new(true),
            true,
        )
        .expect("tab with external password request");
        assert_eq!(refused_tab.take(&[0; 16]).kind(), StepKind::Refused);
        assert!(refused_tab.install_web_psk(&psk).is_err());
    }

    #[test]
    fn local_os_cursor_negotiates_via_offer_ext_and_forwards_validated_updates() {
        let (mut tab, mut host, _) = open_tab(Control::Input);
        assert!(!tab.offers_cursor());
        assert!(
            tab.set_cursor_mode(true).is_err(),
            "cursorMode refused before OfferExt"
        );

        let offer = rdx_guest::encode_offer(OFFERS_POINTER).expect("offer");
        assert_eq!(
            tab.take(&host.seal(&offer).expect("seal offer")).kind(),
            StepKind::Offer
        );
        let offer_ext = rdx_guest::encode_offer_ext(OFFERS_EXT_CURSOR).expect("offer ext");
        let step = tab.take(&host.seal(&offer_ext).expect("seal offer_ext"));
        assert_eq!(step.kind(), StepKind::OfferExt);
        assert!(step.offers_cursor());
        assert!(tab.offers_cursor());

        let mode_msg = tab.set_cursor_mode(true).expect("enable local cursor");
        let plain = host.open(&mode_msg).expect("host opens cursor mode");
        assert_eq!(
            rdx_guest::decode(&plain).expect("decode mode"),
            Media::CursorMode(CursorMode::Local)
        );

        // 1-byte CSS keyword fast path.
        let kw = rdx_guest::encode_cursor(&CursorUpdate::Keyword(rdx_guest::CursorKeyword::Text))
            .expect("encode keyword");
        let step = tab.take(&host.seal(&kw).expect("seal keyword"));
        assert_eq!(step.kind(), StepKind::CursorKeyword);
        assert_eq!(step.cursor_keyword(), rdx_guest::CursorKeyword::Text.byte());

        // Validated 2x PNG cursor shape.
        let mut png = Vec::with_capacity(40);
        png.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]);
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&64u32.to_be_bytes());
        png.extend_from_slice(&64u32.to_be_bytes());
        png.resize(40, 0);
        let shape = rdx_guest::CursorShape {
            id: 7,
            width: 64,
            height: 64,
            hotspot_x: 12,
            hotspot_y: 14,
            scale: 2,
            png: png.clone(),
        };
        let shape_wire =
            rdx_guest::encode_cursor(&CursorUpdate::Shape(shape)).expect("encode shape");
        let mut step = tab.take(&host.seal(&shape_wire).expect("seal shape"));
        assert_eq!(step.kind(), StepKind::CursorShape);
        assert_eq!(step.cursor_id(), 7);
        assert_eq!(step.width(), 64);
        assert_eq!(step.height(), 64);
        assert_eq!(step.cursor_hotspot_x(), 12);
        assert_eq!(step.cursor_hotspot_y(), 14);
        assert_eq!(step.cursor_scale(), 2);
        assert_eq!(step.cursor_png(), png);
        assert!(step.cursor_png().is_empty(), "moves bytes out once");

        // Cache hit (CursorUse) and hidden cursor.
        let use_wire = rdx_guest::encode_cursor(&CursorUpdate::Use(7)).expect("encode use");
        let step = tab.take(&host.seal(&use_wire).expect("seal use"));
        assert_eq!(step.kind(), StepKind::CursorUse);
        assert_eq!(step.cursor_id(), 7);

        let hidden_wire = rdx_guest::encode_cursor(&CursorUpdate::Hidden).expect("encode hidden");
        let step = tab.take(&host.seal(&hidden_wire).expect("seal hidden"));
        assert_eq!(step.kind(), StepKind::CursorHidden);
    }

    #[test]
    fn cursor_update_before_local_opt_in_ends_the_tab() {
        let (mut tab, mut host, _) = open_tab(Control::Input);
        let offer = rdx_guest::encode_offer(OFFERS_POINTER).expect("offer");
        assert_eq!(
            tab.take(&host.seal(&offer).expect("seal offer")).kind(),
            StepKind::Offer
        );
        let offer_ext = rdx_guest::encode_offer_ext(OFFERS_EXT_CURSOR).expect("offer ext");
        assert_eq!(
            tab.take(&host.seal(&offer_ext).expect("seal")).kind(),
            StepKind::OfferExt
        );
        let kw = rdx_guest::encode_cursor(&CursorUpdate::Keyword(rdx_guest::CursorKeyword::Text))
            .expect("encode");
        assert_eq!(
            tab.take(&host.seal(&kw).expect("seal")).kind(),
            StepKind::Refused
        );
    }

    #[test]
    fn set_datagram_srtt_us_forwards_to_reassembly_and_ignores_non_positive_values() {
        use rdx_guest::datagram::{FramePrefix, HostEvent, HostLane, Verdict};

        let (mut tab, mut host, _) = video_tab();
        // Invalid values (NaN, 0, negative, infinity) are ignored cleanly.
        for bad in [f64::NAN, f64::INFINITY, 0.0, -5_000.0] {
            tab.set_datagram_srtt_us(bad);
        }
        // Feed 80 ms SRTT before the datagram attempt starts; live 1 ms probe PINGs override the
        // initial seed, and an explicit carrier SRTT update of 80 ms stretches reorder grace to
        // 20 ms (`srtt/4`) rather than the 5 ms LAN floor.
        tab.set_datagram_srtt_us(80_000.0);
        assert!(tab.datagram_stats_json().contains("\"srttUs\":80000"));

        let hello = lane_hello(&mut tab, &mut host, 0);
        let mut lane = HostLane::default();
        let answered = lane
            .hello(hello, 0, lane_grounds(&host, Some(1148)))
            .expect("answered");
        assert_eq!(
            tab.take(&host.seal(&answered.message).expect("seal"))
                .kind(),
            StepKind::LaneAnswered
        );
        let mut now = 0u64;
        for _ in 0..5 {
            now += 20_000;
            let ping = lane
                .attempt()
                .expect("open")
                .next_ping(now)
                .expect("a PING");
            let mut pong = tab.datagram(ping, now as f64).next_reply().expect("a PONG");
            assert!(matches!(
                lane.attempt().expect("open").take(&mut pong, now + 1_000),
                HostEvent::RoundTrip(_)
            ));
        }
        assert!(tab.datagram_stats_json().contains("\"srttUs\":1000"));
        let attempt = lane.attempt().expect("open");
        assert_eq!(attempt.poll(now, Some(40_000)), Some(Verdict::Pass));
        let switch = attempt.switch_to_datagrams(2, now).expect("passed");
        assert_eq!(
            tab.take(&host.seal(&switch).expect("seal")).kind(),
            StepKind::LaneSwitched
        );
        tab.datagram_timer(now as f64);
        tab.set_datagram_srtt_us(80_000.0);

        // Send shard 0 of frame 2, then complete frame 3 so frame 2 enters reorder grace.
        // With 80 ms SRTT forwarded through the WASM boundary, grace is 20 ms (well past the
        // 5 ms calm-PING floor), so a timer at +12 ms emits no RECOVER while +22 ms does.
        let big = annex_b(&[SPS, &[0x68, 0xee], IDR, &[0x41; 4096]]);
        let prefix = |key| FramePrefix {
            width: 64,
            height: 2,
            codec: VideoCodec::H264,
            key,
            capture_us: 0,
        };
        let attempt = lane.attempt().expect("open");
        let mut s2 = attempt.frame(2, prefix(true), &big, now).expect("frame 2");
        let mut f2_packets = Vec::new();
        while !s2.is_sent() {
            f2_packets.extend(attempt.seal_burst(&mut s2, now));
        }
        assert!(f2_packets.len() >= 2, "multi-shard frame 2");
        let mut s3 = attempt
            .frame(3, prefix(false), &annex_b(&[SLICE]), now)
            .expect("frame 3");
        let mut f3_packets = Vec::new();
        while !s3.is_sent() {
            f3_packets.extend(attempt.seal_burst(&mut s3, now));
        }

        let t0 = now + 10_000;
        tab.datagram(f2_packets[0].clone(), t0 as f64);
        for pkt in f3_packets {
            tab.datagram(pkt, (t0 + 1_000) as f64);
        }
        assert!(
            tab.datagram_timer((t0 + 12_000) as f64)
                .next_reply()
                .is_none(),
            "80 ms SRTT holds 20 ms reorder grace past the 5 ms LAN floor"
        );
        assert!(
            tab.datagram_timer((t0 + 22_000) as f64)
                .next_reply()
                .is_some(),
            "RECOVER fires once the 20 ms SRTT-based grace elapses"
        );
    }

    /// A tab that has finished the handshake with a host that answered, and that host's channel.
    fn open_tab(control: Control) -> (GuestTab, Channel, Step) {
        let link = GuestLink::mint().expect("random source");
        let mut tab = GuestTab::start(
            &link.id().text(),
            &link.fragment(),
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap_or_else(|_| panic!("the link parses"));
        let (mono, wall) = (Instant::now(), SystemTime::now());
        let live = LiveLink::new(
            Psk::of(&link),
            control,
            Deadline::new(
                mono + Duration::from_secs(60),
                wall + Duration::from_secs(60),
            ),
        );
        let judgment = judge(Some(&live), Now { mono, wall }).expect("a held link");
        let (answering, message2) = Hello::read(&tab.hello())
            .expect("message 1")
            .answer(
                &judgment,
                &HostHello {
                    instance: "ab".repeat(32).parse().expect("64 hex characters"),
                    session: [9; 32],
                },
            )
            .expect("message 2");
        let mut proof = tab.take(&message2);
        assert_eq!(proof.kind(), StepKind::Send);
        let (mut host, asked) = answering.confirm(&proof.reply()).expect("message 3");
        let answer = GuestAnswer::settle(control, asked);
        let answered = tab.take(&host.seal(&answer.bytes()).expect("answer"));
        (tab, host, answered)
    }

    #[test]
    fn the_host_answer_says_whether_input_was_granted() {
        let (_, _, answered) = open_tab(Control::Input);
        assert_eq!(answered.kind(), StepKind::Answer);
        assert!(answered.input());
        let (_, _, answered) = open_tab(Control::ViewOnly);
        assert_eq!(answered.kind(), StepKind::Answer);
        assert!(!answered.input());
    }

    /// A host sends JPEG only. A raw picture (tag 1), or a raw desktop header (tag 3) that
    /// declares a 4 GiB frame, ends the tab at once: nothing is held for its chunks.
    #[test]
    fn a_raw_picture_or_desktop_header_ends_the_tab() {
        let mut desktop = vec![3];
        desktop.extend_from_slice(&32_768u16.to_be_bytes());
        desktop.extend_from_slice(&32_767u16.to_be_bytes());
        desktop.extend_from_slice(&(32_768u32 * 32_767 * 4).to_be_bytes());
        let picture = [&[1, 0, 1, 0, 1][..], &[0xff; 4]].concat();
        for (name, message) in [("picture", picture), ("desktop", desktop)] {
            let (mut tab, mut host, _) = open_tab(Control::Input);
            let step = tab.take(&host.seal(&message).expect("seal"));
            assert_eq!(step.kind(), StepKind::Refused, "{name}");
        }
    }

    #[test]
    fn a_message_that_does_not_open_ends_the_tab_with_a_refusal() {
        let (mut tab, _, _) = open_tab(Control::Input);
        assert_eq!(tab.take(&[0; 40]).kind(), StepKind::Refused);
    }

    fn jpeg_of(width: u16, height: u16) -> Vec<u8> {
        let rgb = vec![0x80; usize::from(width) * usize::from(height) * 3];
        let mut bytes = Vec::new();
        jpeg_encoder::Encoder::new(&mut bytes, 70)
            .encode(&rgb, width, height, jpeg_encoder::ColorType::Rgb)
            .expect("a jpeg");
        bytes
    }

    /// `jpeg` with a second frame header, of 5000 by 5000, after its first.
    fn with_second_frame_header(jpeg: &[u8]) -> Vec<u8> {
        let at = jpeg
            .windows(2)
            .position(|marker| marker == [0xff, 0xc0])
            .expect("a baseline frame header");
        let end = at + 2 + usize::from(u16::from_be_bytes([jpeg[at + 2], jpeg[at + 3]]));
        let mut second = jpeg[at..end].to_vec();
        second[5..9].copy_from_slice(&[0x13, 0x88, 0x13, 0x88]);
        [&jpeg[..end], &second, &jpeg[end..]].concat()
    }

    /// A JPEG of 3 by 2 with one component, whose frame header says it is `length` bytes long,
    /// followed by `rest`.
    fn one_component(length: u8, rest: &[u8]) -> Vec<u8> {
        let mut jpeg = vec![
            0xff, 0xd8, 0xff, 0xc0, 0, length, 8, 0, 2, 0, 3, 1, 1, 0x11, 0,
        ];
        jpeg.resize(4 + usize::from(length), 0);
        jpeg.extend_from_slice(rest);
        jpeg
    }

    /// The page hands the browser a JPEG only when the image's own size is the size its frame
    /// header gave and no larger than 4096 on a side; anything else ends the tab. The size is
    /// read from the one frame header before the scan, whose length fits its components.
    #[test]
    fn a_jpeg_reaches_the_browser_only_at_the_size_its_header_gave() {
        let small = jpeg_of(3, 2);
        let wide = jpeg_of(4097, 1);
        let twice = with_second_frame_header(&small);
        let scan = [0xff, 0xda, 0, 8, 1, 1, 0, 0, 0x3f, 0];
        let header_and_scan = one_component(11, &scan);
        let long_header = one_component(14, &scan);
        let no_scan = one_component(11, &[0xff, 0xd9]);
        // (name, the frame header's size, the JPEG, whether the browser is handed it)
        type Case<'a> = (&'a str, (u16, u16), &'a [u8], bool);
        let cases: [Case; 8] = [
            ("as declared", (3, 2), &small, true),
            ("another size", (4, 2), &small, false),
            ("wider than 4096", (4097, 1), &wide, false),
            ("not a jpeg", (3, 2), &[0xff, 0xd8, 0xff, 0xd9], false),
            (
                "a frame header and its scan",
                (3, 2),
                &header_and_scan,
                true,
            ),
            ("a second frame header", (3, 2), &twice, false),
            (
                "a frame header longer than its components",
                (3, 2),
                &long_header,
                false,
            ),
            ("no scan", (3, 2), &no_scan, false),
        ];
        for (name, (width, height), jpeg, shown) in cases {
            let (mut tab, mut host, _) = open_tab(Control::Input);
            let mut kind = StepKind::Pending;
            let mut bytes = Vec::new();
            for message in rdx_guest::encode_jpeg(width, height, 1, jpeg).expect("framed") {
                let mut step = tab.take(&host.seal(&message).expect("seal"));
                kind = step.kind();
                bytes = step.jpeg();
            }
            if shown {
                assert_eq!(kind, StepKind::Jpeg, "{name}");
                assert_eq!(bytes, jpeg, "{name}");
                continue;
            }
            assert_eq!(kind, StepKind::Refused, "{name}");
            let frame = rdx_guest::encode_jpeg(3, 2, 2, &small).expect("framed");
            let after: Vec<StepKind> = frame
                .iter()
                .map(|message| tab.take(&host.seal(message).expect("seal")).kind())
                .collect();
            assert!(
                after.iter().all(|kind| *kind == StepKind::Refused),
                "{name}: a refused tab took {after:?}"
            );
        }
    }

    /// The page hands the browser a frame's number with its JPEG, for the browser to say it has
    /// shown it, and no number for a frame from an older host, which says nothing back.
    #[test]
    fn a_jpeg_step_carries_its_frame_number_and_none_from_an_older_host() {
        let jpeg = jpeg_of(3, 2);
        let numbered = rdx_guest::encode_jpeg(3, 2, 1, &jpeg).expect("framed");
        let mut older = numbered.clone();
        older[0].truncate(9);
        older[0][0] = 5;
        for (name, frame, expected) in [("numbered", numbered, Some(1)), ("older", older, None)] {
            let (mut tab, mut host, _) = open_tab(Control::Input);
            let steps: Vec<Step> = frame
                .iter()
                .map(|message| tab.take(&host.seal(message).expect("seal")))
                .collect();
            let last = steps.last().expect("a step");
            assert_eq!(last.kind(), StepKind::Jpeg, "{name}");
            assert_eq!(last.frame(), expected, "{name}");
        }
    }

    /// A tab that has read its host's offer of `codecs`, and that host's channel.
    fn offered_tab(codecs: u8) -> (GuestTab, Channel, Step) {
        let (mut tab, mut host, _) = open_tab(Control::Input);
        let offer = rdx_guest::encode_offer(codecs).expect("an offer");
        let step = tab.take(&host.seal(&offer).expect("seal"));
        (tab, host, step)
    }

    #[test]
    fn receiving_steps_expose_validated_payload_and_feedback_to_the_browser_writer() {
        let (mut tab, mut host, _) = offered_tab(rdx_guest::OFFERS_RECEIVE_PROGRESS);
        assert!(tab.has_feedback());
        let enable = tab.take_feedback().unwrap().unwrap();
        assert_eq!(
            rdx_guest::decode(&host.open(&enable).unwrap()),
            Ok(Media::ReceiveProgressEnabled)
        );
        let jpeg = jpeg_of(3, 2);
        let messages = rdx_guest::encode_jpeg(3, 2, 1, &jpeg).unwrap();
        assert_eq!(
            tab.take(&host.seal(&messages[0]).unwrap()).kind(),
            StepKind::Pending
        );
        assert!(!tab.has_feedback());
        for (start, end) in [(0, 10), (10, 20), (20, jpeg.len())] {
            let chunk = [&[4][..], &(start as u32).to_be_bytes(), &jpeg[start..end]].concat();
            let step = tab.take(&host.seal(&chunk).unwrap());
            if end < jpeg.len() {
                assert_eq!(step.kind(), StepKind::Receiving);
                assert_eq!(step.receive_frame(), Some(1));
                assert_eq!(step.received_bytes(), end as u32);
                assert_eq!(step.total_bytes(), jpeg.len() as u32);
                assert_eq!(step.frame(), None);
            } else {
                assert_eq!(step.kind(), StepKind::Jpeg);
                assert_eq!(step.frame(), Some(1));
            }
            assert!(tab.has_feedback());
        }
        let receipt = tab.take_feedback().unwrap().unwrap();
        assert_eq!(
            rdx_guest::decode(&host.open(&receipt).unwrap()),
            Ok(Media::ReceiveProgress(rdx_guest::ReceiveProgress {
                frame: 1,
                received: jpeg.len() as u32
            }))
        );
        assert!(!tab.has_feedback());
        assert_eq!(tab.take_feedback().unwrap(), None);
    }

    /// A tab chooses a codec only once its host has offered it, so that an older host, which
    /// ends the session over a tag it does not know, is never sent a choice. JPEG needs no more
    /// than an offer, and what a tab seals the host reads as that choice.
    #[test]
    fn a_tab_chooses_only_a_codec_its_host_offered() {
        let (mut unoffered, _, _) = open_tab(Control::Input);
        assert!(unoffered.choice(1).is_err(), "H.264 before an offer");
        assert!(unoffered.choice(0).is_err(), "JPEG before an offer");

        let (mut tab, mut host, offer) = offered_tab(1);
        assert_eq!(offer.kind(), StepKind::Offer);
        assert_eq!(offer.offered(), Codec::H264.bit());
        for (codec, chosen) in [(1, Codec::H264), (0, Codec::Jpeg)] {
            let sealed = tab.choice(codec).expect("an offered codec");
            let opened = host.open(&sealed).expect("it opens");
            assert_eq!(rdx_guest::decode(&opened), Ok(Media::Choose(chosen)));
        }
        assert!(tab.choice(3).is_err(), "a codec not known");

        let (mut later, _, offer) = offered_tab(0b10);
        assert_eq!(offer.kind(), StepKind::Offer);
        assert_eq!(offer.offered(), Codec::Hevc.bit());
        assert!(later.choice(1).is_err(), "H.264 not offered");
        assert!(later.choice(0).is_ok());
    }

    /// HEVC is chosen, as H.264 is, only once the host offered it.
    #[test]
    fn a_tab_chooses_hevc_only_when_its_host_offered_it() {
        let (mut tab, mut host, offer) = offered_tab(Codec::H264.bit() | Codec::Hevc.bit());
        assert_eq!(offer.offered(), 0b11);
        let sealed = tab.choice(2).expect("HEVC offered");
        let opened = host.open(&sealed).expect("it opens");
        assert_eq!(rdx_guest::decode(&opened), Ok(Media::Choose(Codec::Hevc)));

        let (mut h264_only, _, _) = offered_tab(Codec::H264.bit());
        assert!(h264_only.choice(2).is_err(), "HEVC not offered");
    }

    #[test]
    fn quality_crosses_the_wasm_boundary_only_after_the_host_offers_it() {
        let automatic = quality_defaults();
        assert!(!automatic.manual());
        assert!(automatic.reduce_audio());
        let (mut old_tab, _, _) = offered_tab(Codec::H264.bit());
        assert!(old_tab.quality_request(1, automatic.0).is_err());

        let (mut tab, mut host, _) = offered_tab(Codec::H264.bit() | OFFERS_QUALITY);
        let sealed = tab
            .quality_request(8, automatic.0)
            .expect("valid automatic settings");
        let opened = host.open(&sealed).expect("request opens");
        assert!(matches!(
            rdx_guest::decode(&opened),
            Ok(Media::QualityRequest(QualityRequest {
                serial: 8,
                settings: Settings { manual: false, .. },
            }))
        ));
        let native = quality_preset(QualityPreset::Native);
        assert!(native.manual());
        let sealed = tab
            .quality_request(9, native.0)
            .expect("valid native settings");
        let opened = host.open(&sealed).expect("request opens");
        assert_eq!(
            rdx_guest::decode(&opened),
            Ok(Media::QualityRequest(QualityRequest {
                serial: 9,
                settings: Settings::preset(Preset::Native),
            }))
        );

        let state = rdx_guest::QualityState {
            serial: 9,
            native_width: 3840,
            native_height: 2160,
            width: 3840,
            height: 2160,
            fps: 60,
            bitrate_kbps: 16_000,
            audio: QualityAudio::Full,
        };
        let message = rdx_guest::encode_quality_state(state).expect("state encodes");
        let step = tab.take(&host.seal(&message).expect("state seals"));
        assert_eq!(step.kind(), StepKind::QualityState);
        assert_eq!(step.quality_serial(), 9);
        assert_eq!(
            (step.quality_native_width(), step.quality_native_height()),
            (3840, 2160)
        );
        assert_eq!((step.quality_width(), step.quality_height()), (3840, 2160));
        assert_eq!(
            (step.quality_fps(), step.quality_bitrate_kbps()),
            (60, 16_000)
        );
        assert_eq!(step.quality_audio(), 1);
        assert_eq!(tab.take(&[]).kind(), StepKind::Refused);
        assert!(tab.quality_request(10, automatic.0).is_err());
    }

    /// The order the page chooses in is the wire crate's: AV1, then HEVC, then H.264, then
    /// JPEG, of what the host offered and the browser decodes.
    #[test]
    fn the_page_picks_av1_then_hevc_then_h264_then_jpeg_of_what_both_sides_have() {
        let (h264, hevc, av1) = (Codec::H264.bit(), Codec::Hevc.bit(), Codec::Av1.bit());
        // (offered, the browser decodes H.264, HEVC, AV1, the choice's byte)
        let cases = [
            (h264 | hevc, true, true, false, 2),
            (h264 | hevc, true, false, false, 1),
            (h264 | hevc, false, true, false, 2),
            (h264 | hevc, false, false, false, 0),
            (h264, true, true, false, 1),
            (hevc, true, true, false, 2),
            (hevc, true, false, false, 0),
            (OFFERS_SOUND, true, true, true, 0),
            (OFFERS_SOUND | hevc, true, true, true, 2),
            (h264 | hevc | av1, true, true, true, 3),
            (h264 | hevc | av1, true, true, false, 2),
            (h264 | av1, true, true, true, 3),
            (h264 | hevc, true, true, true, 2),
            (av1, true, true, false, 0),
        ];
        for (offered, can_h264, can_hevc, can_av1, expected) in cases {
            assert_eq!(
                pick_codec(offered, can_h264, can_hevc, can_av1),
                expected,
                "{offered:#04x} {can_h264} {can_hevc} {can_av1}"
            );
        }
    }

    /// libaom's sequence header OBU for 1280x720 realtime 8-bit 4:2:0: profile 0, level 5
    /// (3.1), main tier, no timing info (the presenter's parser test reads the same bytes).
    const LIBAOM_SEQUENCE_HEADER: [u8; 13] = [
        0x0a, 0x0b, 0x00, 0x00, 0x00, 0x2d, 0x4c, 0xff, 0xb3, 0xcd, 0xaf, 0x90, 0x04,
    ];

    /// An AV1 key frame's codec string is read from the sequence header OBU it starts with, as
    /// WebCodecs writes it: profile, two-digit level and tier, two-digit bit depth. A unit that
    /// does not start with a whole sized sequence header has none.
    #[test]
    fn an_av1_key_frame_gets_the_codec_string_its_sequence_header_gives() {
        // A frame OBU (type 6) after the header, which the string does not read.
        let frame_obu = [0x32, 0x02, 0x10, 0x00];
        let key = [&LIBAOM_SEQUENCE_HEADER[..], &frame_obu].concat();
        assert_eq!(super::av1_codec_of(&key).as_deref(), Some("av01.0.05M.08"));
        assert_eq!(
            codec_string(VideoCodec::Av1, &key).as_deref(),
            Some("av01.0.05M.08")
        );
        let frame_first = [&frame_obu[..], &LIBAOM_SEQUENCE_HEADER].concat();
        let delimiter_first = [&[0x12, 0x00][..], &LIBAOM_SEQUENCE_HEADER].concat();
        let mut no_size = LIBAOM_SEQUENCE_HEADER.to_vec();
        no_size[0] &= !0x02;
        let mut forbidden = LIBAOM_SEQUENCE_HEADER.to_vec();
        forbidden[0] |= 0x80;
        for (name, unit) in [
            ("a frame first", frame_first),
            ("a temporal delimiter first", delimiter_first),
            ("no size field", no_size),
            ("the forbidden bit", forbidden),
            ("cut short", LIBAOM_SEQUENCE_HEADER[..10].to_vec()),
            ("empty", Vec::new()),
        ] {
            assert_eq!(super::av1_codec_of(&unit), None, "{name}");
        }
    }

    /// Writes bits from the most significant on, for sequence headers a test makes.
    #[derive(Default)]
    struct BitWriter {
        bytes: Vec<u8>,
        bits: usize,
    }

    impl BitWriter {
        fn put(&mut self, value: u32, count: u32) {
            for bit in (0..count).rev() {
                if self.bits.is_multiple_of(8) {
                    self.bytes.push(0);
                }
                if (value >> bit) & 1 == 1 {
                    *self.bytes.last_mut().unwrap() |= 0x80 >> (self.bits % 8);
                }
                self.bits += 1;
            }
        }

        /// The payload as a sized sequence header OBU.
        fn obu(self) -> Vec<u8> {
            let size = u8::try_from(self.bytes.len()).unwrap();
            assert!(size < 0x80);
            [&[0x0a, size][..], &self.bytes].concat()
        }
    }

    /// The fields of a sequence header after the operating points that the string's bit depth
    /// is read past: a 16 by 16 frame, every tool off, then the colour config's bit depth.
    fn rest_of_header(bits: &mut BitWriter, reduced: bool, high_bit_depth: bool, twelve: bool) {
        bits.put(3, 4); // frame_width_bits_minus_1
        bits.put(3, 4); // frame_height_bits_minus_1
        bits.put(15, 4); // max_frame_width_minus_1
        bits.put(15, 4); // max_frame_height_minus_1
        if !reduced {
            bits.put(0, 1); // frame_id_numbers_present_flag
        }
        bits.put(0, 3); // 128x128 superblock, filter intra, intra edge filter
        if !reduced {
            bits.put(0, 4); // interintra, masked compound, warped motion, dual filter
            bits.put(1, 1); // enable_order_hint
            bits.put(0, 2); // jnt_comp, ref_frame_mvs
            bits.put(1, 1); // seq_choose_screen_content_tools: forced to 2
            bits.put(1, 1); // seq_choose_integer_mv
            bits.put(6, 3); // order_hint_bits_minus_1
        }
        bits.put(0, 3); // superres, cdef, restoration
        bits.put(u32::from(high_bit_depth), 1);
        if high_bit_depth {
            bits.put(u32::from(twelve), 1);
        }
        bits.put(0, 8); // the rest of the colour config, which is not read
    }

    /// The string follows the header's fields: the first operating point's level and tier (a
    /// tier is read only above level 7), a still picture's reduced header, and the bit depth of
    /// profiles 0 to 2, through timing and decoder model info the reader passes over.
    #[test]
    fn an_av1_codec_string_follows_the_sequence_headers_fields() {
        // A reduced still picture header: profile 2, level 9, 12-bit.
        let mut reduced = BitWriter::default();
        reduced.put(2, 3);
        reduced.put(1, 1); // still_picture
        reduced.put(1, 1); // reduced_still_picture_header
        reduced.put(9, 5);
        rest_of_header(&mut reduced, true, true, true);
        assert_eq!(
            super::av1_codec_of(&reduced.obu()).as_deref(),
            Some("av01.2.09M.12")
        );
        // Profile 1, timing and decoder model info, two operating points: the first, level 13
        // high tier with its decoder model and display delay, gives the string. 10-bit.
        let mut full = BitWriter::default();
        full.put(1, 3);
        full.put(0, 2); // still_picture, reduced_still_picture_header
        full.put(1, 1); // timing_info_present_flag
        full.put(1001, 32);
        full.put(60_000, 32);
        full.put(1, 1); // equal_picture_interval
        full.put(0b010, 3); // uvlc 1
        full.put(1, 1); // decoder_model_info_present_flag
        full.put(9, 5); // buffer_delay_length_minus_1: delays of 10 bits
        full.put(1001, 32);
        full.put(4, 5);
        full.put(4, 5);
        full.put(1, 1); // initial_display_delay_present_flag
        full.put(1, 5); // operating_points_cnt_minus_1
        for (level, tier) in [(13, 1), (4, 0)] {
            full.put(0, 12);
            full.put(level, 5);
            if level > 7 {
                full.put(tier, 1);
            }
            full.put(1, 1); // decoder_model_present_for_this_op
            full.put(300, 10);
            full.put(200, 10);
            full.put(0, 1);
            full.put(1, 1); // initial_display_delay_present_for_this_op
            full.put(9, 4);
        }
        rest_of_header(&mut full, false, true, false);
        assert_eq!(
            super::av1_codec_of(&full.obu()).as_deref(),
            Some("av01.1.13H.10")
        );
        // Profile 0, no timing info, one operating point at level 8 main tier, 8-bit.
        let mut main = BitWriter::default();
        main.put(0, 3);
        main.put(0, 2);
        main.put(0, 1); // timing_info_present_flag
        main.put(0, 1); // initial_display_delay_present_flag
        main.put(0, 5);
        main.put(0, 12);
        main.put(8, 5);
        main.put(0, 1); // seq_tier
        rest_of_header(&mut main, false, false, false);
        assert_eq!(
            super::av1_codec_of(&main.obu()).as_deref(),
            Some("av01.0.08M.08")
        );
        // A profile above 2 is not AV1's.
        let mut beyond = BitWriter::default();
        beyond.put(3, 3);
        beyond.put(0, 29);
        assert_eq!(super::av1_codec_of(&beyond.obu()), None);
    }

    /// An Annex B access unit: a start code before each NAL unit.
    fn annex_b(units: &[&[u8]]) -> Vec<u8> {
        units
            .iter()
            .flat_map(|unit| [&[0, 0, 0, 1][..], unit].concat())
            .collect()
    }

    const SPS: &[u8] = &[0x67, 0x64, 0x00, 0x34, 0xac, 0x2b];
    const IDR: &[u8] = &[0x65, 0x88, 0x84];
    const SLICE: &[u8] = &[0x41, 0x9a, 0x02];

    /// A tab that read the host's offer of H.264 and sound, chose H.264, listens and read key frame 1; the host's
    /// channel, and that key frame's bytes.
    fn video_tab() -> (GuestTab, Channel, Vec<u8>) {
        let (mut tab, mut host, _) = open_tab(Control::Input);
        let offer = rdx_guest::encode_offer(Codec::H264.bit() | OFFERS_SOUND).expect("an offer");
        assert_eq!(
            tab.take(&host.seal(&offer).expect("seal")).kind(),
            StepKind::Offer
        );
        for message in [
            tab.choose(Codec::H264.byte())
                .unwrap_or_else(|_| panic!("offered")),
            tab.listen().unwrap_or_else(|_| panic!("offered")),
        ] {
            host.open(&message).expect("open");
        }
        let key = annex_b(&[SPS, &[0x68, 0xee], IDR]);
        for message in
            rdx_guest::encode_video(64, 2, 1, true, VideoCodec::H264, &key).expect("a frame")
        {
            tab.take(&host.seal(&message).expect("seal"));
        }
        (tab, host, key)
    }

    /// The tab's HELLO of `attempt`, as the host reads it.
    fn lane_hello(
        tab: &mut GuestTab,
        host: &mut Channel,
        attempt: u8,
    ) -> rdx_guest::datagram::Hello {
        let hello = tab
            .datagram_hello(attempt, 1211, 1148)
            .unwrap_or_else(|_| panic!("a HELLO"));
        let message =
            rdx_guest::decode_message(&host.open(&hello).expect("open")).expect("decodes");
        let rdx_guest::GuestMessage::Datagram(rdx_guest::datagram::FromPage::Hello(hello)) =
            message
        else {
            panic!("a HELLO");
        };
        hello
    }

    fn lane_grounds(host: &Channel, lane_max: Option<u16>) -> rdx_guest::datagram::Grounds {
        rdx_guest::datagram::Grounds {
            is_off: false,
            is_early: false,
            lane_max,
            is_video: true,
            binding: host.binding(),
        }
    }

    /// A carrier that ends while the HELLO is unanswered: `datagramEnd` gives the SILENT `carrier` to send, and
    /// the host's answer to that HELLO, accepted or refused, and the OVER that follows end the attempt, never the
    /// tab, which then dials again.
    #[test]
    fn a_carrier_that_ends_before_the_answer_ends_only_the_attempt() {
        use rdx_guest::datagram::{Fallback, FromPage, HostLane, Silence, Silenced};
        use rdx_guest::{decode_message, GuestMessage};

        for lane_max in [Some(1148), None] {
            let (mut tab, mut host, _) = video_tab();
            let hello = lane_hello(&mut tab, &mut host, 0);
            let mut ended = tab.datagram_end();
            let silent = ended.stream().expect("a SILENT for the stream");
            assert!(tab.datagram_end().stream().is_none(), "one SILENT");
            let mut lane = HostLane::default();
            let answered = lane
                .hello(hello, 0, lane_grounds(&host, lane_max))
                .expect("answered");
            let message = decode_message(&host.open(&silent).expect("open")).expect("decodes");
            let GuestMessage::Datagram(FromPage::Silent(silent)) = message else {
                panic!("a SILENT");
            };
            assert_eq!((silent.attempt, silent.reason), (0, Silence::Carrier));
            let silenced = lane.silent(silent).expect("in order");
            let step = tab.take(&host.seal(&answered.message).expect("seal"));
            if lane_max.is_some() {
                assert_eq!(silenced, Silenced::End(Fallback::Carrier));
                assert_eq!(
                    step.kind(),
                    StepKind::Pending,
                    "the attempt already ended here"
                );
                let over = lane.over(Fallback::Carrier).expect("open");
                let step = tab.take(&host.seal(&over).expect("seal"));
                assert_eq!(step.kind(), StepKind::LaneEnded);
                assert_eq!(step.lane_reason(), Fallback::Carrier as u8);
            } else {
                assert_eq!(silenced, Silenced::Ignore, "it crossed the refusal");
                assert_eq!(step.kind(), StepKind::LaneRefused);
            }
            assert!(
                tab.datagram_hello(1, 1211, 1148).is_ok(),
                "lane_max {lane_max:?}"
            );
        }
    }

    /// The lane through the tab's exports: HELLO, the host's ANSWER and SWITCH read as `Lane…` steps, PONGs to
    /// its PINGs, a datagram frame handed on as a video step with its key frame's codec string, sound by datagram
    /// with its number; and a frame the tab cannot hand its decoder ends the attempt with SILENT `damaged` while
    /// the tab goes on reading the stream.
    #[test]
    fn the_tab_reads_video_by_datagram_and_ends_only_the_attempt_on_a_frame_it_cannot_decode() {
        use rdx_guest::datagram::{FramePrefix, FromPage, HostEvent, HostLane, Silence, Verdict};
        use rdx_guest::{decode_message, GuestMessage, Sound};

        let (mut tab, mut host, key) = video_tab();
        let hello = lane_hello(&mut tab, &mut host, 0);
        let mut lane = HostLane::default();
        let answered = lane
            .hello(hello, 0, lane_grounds(&host, Some(1148)))
            .expect("answered");
        let step = tab.take(&host.seal(&answered.message).expect("seal"));
        assert_eq!(step.kind(), StepKind::LaneAnswered);

        let mut now = 0u64;
        for _ in 0..5 {
            now += 20_000;
            let ping = lane
                .attempt()
                .expect("open")
                .next_ping(now)
                .expect("a PING");
            let mut pong = tab.datagram(ping, now as f64).next_reply().expect("a PONG");
            let event = lane.attempt().expect("open").take(&mut pong, now + 1_000);
            assert!(matches!(event, HostEvent::RoundTrip(_)));
        }
        let attempt = lane.attempt().expect("open");
        assert_eq!(attempt.poll(now, Some(40_000)), Some(Verdict::Pass));
        let switch = attempt.switch_to_datagrams(2, now).expect("passed");
        let step = tab.take(&host.seal(&switch).expect("seal"));
        assert_eq!(
            (step.kind(), step.lane_from()),
            (StepKind::LaneSwitched, Some(2))
        );
        tab.datagram_timer(now as f64);

        let mut send = |tab: &mut GuestTab, frame: u32, bytes: &[u8]| {
            let prefix = FramePrefix {
                width: 64,
                height: 2,
                codec: VideoCodec::H264,
                key: true,
                capture_us: 0,
            };
            let attempt = lane.attempt().expect("open");
            let mut shards = attempt
                .frame(frame, prefix, bytes, now)
                .expect("on datagrams");
            let mut steps = Vec::new();
            while !shards.is_sent() {
                for packet in attempt.seal_burst(&mut shards, now) {
                    now += 100;
                    steps.push(tab.datagram(packet, now as f64));
                }
            }
            let sound = Sound {
                seq: frame,
                capture_us: 0,
                reset: false,
                pause: false,
                opus: vec![1, 2],
            };
            let audio = attempt
                .audio(&rdx_guest::encode_sound(&sound).expect("sound"))
                .expect("AUDIO");
            steps.push(tab.datagram(audio, now as f64));
            steps
        };
        let mut steps = send(&mut tab, 2, &key);
        let mut frames: Vec<Step> = steps
            .iter_mut()
            .filter_map(DatagramStep::next_frame)
            .collect();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].kind(), StepKind::Video);
        assert_eq!(
            (frames[0].frame(), frames[0].codec()),
            (Some(2), Some("avc1.640034".into()))
        );
        assert_eq!(frames[0].video(), key);
        let mut sounds: Vec<Step> = steps
            .iter_mut()
            .filter_map(DatagramStep::next_sound)
            .collect();
        assert_eq!(sounds[0].sound_seq(), Some(2));
        assert_eq!(sounds[0].sound(), [1, 2]);

        // A key frame with no sequence parameter set: no codec string, so the attempt ends, not the tab.
        let mut steps = send(&mut tab, 3, &annex_b(&[IDR]));
        let silent: Vec<Vec<u8>> = steps.iter_mut().filter_map(DatagramStep::stream).collect();
        assert_eq!(silent.len(), 1, "one SILENT");
        let GuestMessage::Datagram(FromPage::Silent(silent)) =
            decode_message(&host.open(&silent[0]).expect("open")).expect("decodes")
        else {
            panic!("a SILENT");
        };
        assert_eq!(silent.reason, Silence::Damaged);
        assert!(steps.iter_mut().all(|step| step.next_frame().is_none()));
        let sound = rdx_guest::encode_sound(&Sound {
            seq: 9,
            capture_us: 0,
            reset: false,
            pause: false,
            opus: vec![3],
        })
        .expect("sound");
        let step = tab.take(&host.seal(&sound).expect("seal"));
        assert_eq!((step.kind(), step.sound_seq()), (StepKind::Sound, Some(9)));
    }

    /// The page hands the browser a video frame with the codec string its decoder is configured
    /// with, read from the profile, constraints and level of the key frame's first sequence
    /// parameter set. A key frame without one, a size above 4096, and a frame that needs earlier
    /// frames before any key frame end the tab.
    #[test]
    fn a_video_frame_reaches_the_browser_with_the_codec_its_key_frame_names() {
        let key = annex_b(&[SPS, &[0x68, 0xee], IDR]);
        let delimited = annex_b(&[&[0x09, 0xf0], &[0x67, 0x42, 0xc0, 0x1f, 0x8c], IDR]);
        let short_codes = [&[0, 0, 1][..], SPS, &[0, 0, 1], IDR].concat();
        let delta = annex_b(&[SLICE]);
        let cut = annex_b(&[&SPS[..3]]);
        let no_parameter_set = annex_b(&[IDR]);
        // (name, the frames as width, height, whether each is a key frame and its bytes, and the
        // codec string of the last, or none for a refusal)
        type Case<'a> = (&'a str, Vec<(u16, bool, &'a [u8])>, Option<Option<&'a str>>);
        let cases: [Case; 8] = [
            (
                "a key frame",
                vec![(64, true, &key)],
                Some(Some("avc1.640034")),
            ),
            (
                "a delimiter before the parameter set",
                vec![(64, true, &delimited)],
                Some(Some("avc1.42c01f")),
            ),
            (
                "three-byte start codes",
                vec![(64, true, &short_codes)],
                Some(Some("avc1.640034")),
            ),
            (
                "a frame after a key frame",
                vec![(64, true, &key), (64, false, &delta)],
                Some(None),
            ),
            (
                "a frame before any key frame",
                vec![(64, false, &delta)],
                None,
            ),
            (
                "a key frame with no parameter set",
                vec![(64, true, &no_parameter_set)],
                None,
            ),
            ("a parameter set cut short", vec![(64, true, &cut)], None),
            ("wider than 4096", vec![(4097, true, &key)], None),
        ];
        for (name, frames, expected) in cases {
            let (mut tab, mut host, _) = offered_tab(1);
            tab.choice(1).expect("H.264 offered");
            let mut last = None;
            for (number, (width, is_key, bytes)) in (1..).zip(&frames) {
                let messages =
                    rdx_guest::encode_video(*width, 2, number, *is_key, VideoCodec::H264, bytes)
                        .expect("framed");
                for message in messages {
                    last = Some(tab.take(&host.seal(&message).expect("seal")));
                }
            }
            let mut step = last.expect("a step");
            let Some(codec) = expected else {
                assert_eq!(step.kind(), StepKind::Refused, "{name}");
                continue;
            };
            let (width, is_key, bytes) = *frames.last().expect("a frame");
            assert_eq!(step.kind(), StepKind::Video, "{name}");
            assert_eq!(step.codec().as_deref(), codec, "{name}");
            assert_eq!(
                (step.width(), step.height()),
                (u32::from(width), 2),
                "{name}"
            );
            assert_eq!(
                (step.frame(), step.key()),
                (Some(frames.len() as u32), is_key),
                "{name}"
            );
            assert_eq!(step.video(), bytes, "{name}");
        }
    }

    /// A key frame's parameter sets as the encoders wrote them: the VPS and SPS of
    /// `ffmpeg -c:v hevc_videotoolbox` for a 640 by 360 picture (Main, level 2.1), and
    /// libx265's SPS for 1920 by 1080 (Main, 4.0), 1920 by 1200 at level 5.1 (Main 10, high
    /// tier) and 1280 by 720 at level 4.1 (Main, high tier).
    const VT_VPS: &[u8] = &[
        0x40, 0x01, 0x0c, 0x01, 0xff, 0xff, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0xb0, 0x00, 0x00,
        0x03, 0x00, 0x00, 0x03, 0x00, 0x3f, 0x95, 0x98, 0x09,
    ];
    const VT_SPS: &[u8] = &[
        0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0xb0, 0x00, 0x00, 0x03, 0x00, 0x00,
        0x03, 0x00, 0x3f, 0xa0, 0x05, 0x02, 0x01, 0x71, 0xf2, 0xe2, 0x06, 0xee, 0x45, 0x91, 0x4b,
        0xff, 0x2e, 0x7f, 0x13, 0xfa, 0xc0, 0x5a, 0x81, 0x01, 0x01, 0x00, 0x40,
    ];
    const X265_MAIN: &[u8] = &[
        0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00,
        0x03, 0x00, 0x78, 0xa0, 0x03, 0xc0, 0x80, 0x10, 0xe5, 0x96, 0x56, 0x69, 0x24, 0xca, 0xf0,
        0x16, 0x80, 0x80, 0x00, 0x00, 0x03, 0x00, 0x80, 0x00, 0x00, 0x0f, 0x04,
    ];
    const X265_MAIN10_HIGH: &[u8] = &[
        0x42, 0x01, 0x01, 0x22, 0x20, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00,
        0x03, 0x00, 0x99, 0xa0, 0x03, 0xc0, 0x80, 0x12, 0xc4, 0xd9, 0x65, 0x66, 0x92, 0x4c, 0xaf,
        0x01, 0x68, 0x08, 0x00, 0x00, 0x03, 0x00, 0x08, 0x00, 0x00, 0x03, 0x00, 0xf0, 0x40,
    ];
    const X265_MAIN_HIGH: &[u8] = &[
        0x42, 0x01, 0x01, 0x21, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00,
        0x03, 0x00, 0x7b, 0xa0, 0x02, 0x80, 0x80, 0x2d, 0x16, 0x59, 0x59, 0xa4, 0x93, 0x2b, 0xc0,
        0x5a, 0x02, 0x00, 0x00, 0x03, 0x00, 0x02, 0x00, 0x00, 0x03, 0x00, 0x3c, 0x10,
    ];
    /// An IDR slice's NAL header (type 19) and a few bytes.
    const HEVC_IDR: &[u8] = &[0x26, 0x01, 0xaf, 0x08];

    /// The codec string of the key frame `[sps, idr]`.
    fn hevc_codec(sps: &[u8]) -> Option<String> {
        super::hevc_codec_of(&annex_b(&[sps, HEVC_IDR]))
    }

    /// An SPS NAL unit of `space` (profile_space), tier, `profile` (profile_idc), compatibility
    /// `flags` (flag 0 the most significant bit), `constraints` and `level`, with a few bytes
    /// after the level, and the emulation prevention bytes an encoder writes where two zeros
    /// meet a byte below 4.
    fn hevc_sps(
        space: u8,
        is_high: bool,
        profile: u8,
        flags: u32,
        constraints: [u8; 6],
        level: u8,
    ) -> Vec<u8> {
        let mut rbsp = vec![0x01, space << 6 | u8::from(is_high) << 5 | profile];
        rbsp.extend_from_slice(&flags.to_be_bytes());
        rbsp.extend_from_slice(&constraints);
        rbsp.extend_from_slice(&[level, 0xa0, 0x03, 0xc0, 0x80]);
        let mut escaped = vec![0x42, 0x01];
        let mut zeros = 0;
        for byte in rbsp {
            if zeros >= 2 && byte <= 3 {
                escaped.push(3);
                zeros = 0;
            }
            zeros = if byte == 0 { zeros + 1 } else { 0 };
            escaped.push(byte);
        }
        escaped
    }

    /// Sends one video frame and gives the step the tab made of its last message.
    fn send_video(
        tab: &mut GuestTab,
        host: &mut Channel,
        (number, is_key, codec): (u32, bool, VideoCodec),
        bytes: &[u8],
    ) -> Step {
        let mut last = None;
        for message in rdx_guest::encode_video(64, 2, number, is_key, codec, bytes).expect("framed")
        {
            last = Some(tab.take(&host.seal(&message).expect("seal")));
        }
        last.expect("a step")
    }

    /// The SPS is read as the codec the frame's header names, so a stream cannot pass one
    /// codec's parameter set off as the other's.
    #[test]
    fn a_key_frames_parameter_set_is_read_as_the_codec_its_header_names() {
        let h264_key = annex_b(&[SPS, IDR]);
        let hevc_key = annex_b(&[VT_VPS, VT_SPS, HEVC_IDR]);
        // (name, the header's codec, the access unit, the codec string or a refusal)
        type Case<'a> = (&'a str, VideoCodec, &'a [u8], Option<&'a str>);
        let cases: [Case; 4] = [
            (
                "H.264 as H.264",
                VideoCodec::H264,
                &h264_key,
                Some("avc1.640034"),
            ),
            (
                "HEVC as HEVC",
                VideoCodec::Hevc,
                &hevc_key,
                Some("hvc1.1.6.L63.B0"),
            ),
            ("HEVC as H.264", VideoCodec::H264, &hevc_key, None),
            ("H.264 as HEVC", VideoCodec::Hevc, &h264_key, None),
        ];
        for (name, header, bytes, expected) in cases {
            let (mut tab, mut host, _) = offered_tab(0b11);
            tab.choice(header.codec().byte()).expect("offered");
            let step = send_video(&mut tab, &mut host, (1, true, header), bytes);
            match expected {
                Some(codec) => {
                    assert_eq!(step.kind(), StepKind::Video, "{name}");
                    assert_eq!(step.codec().as_deref(), Some(codec), "{name}");
                    assert_eq!(step.video_codec(), header.byte(), "{name}");
                }
                None => assert_eq!(step.kind(), StepKind::Refused, "{name}"),
            }
        }
    }

    /// The codec string an HEVC key frame gets, from the profile, tier, level and constraint
    /// bits of its SPS, which every SPS below writes with emulation prevention bytes.
    #[test]
    fn an_hevc_key_frame_gets_the_codec_string_its_sps_gives() {
        // (name, the SPS, the codec string)
        let cases: [(&str, &[u8], &str); 4] = [
            ("x265 Main 1080p", X265_MAIN, "hvc1.1.6.L120.90"),
            (
                "x265 Main 10 at 5.1, high tier",
                X265_MAIN10_HIGH,
                "hvc1.2.4.H153.90",
            ),
            (
                "x265 Main at 4.1, high tier",
                X265_MAIN_HIGH,
                "hvc1.1.6.H123.90",
            ),
            ("VideoToolbox Main", VT_SPS, "hvc1.1.6.L63.B0"),
        ];
        for (name, sps, expected) in cases {
            assert_eq!(hevc_codec(sps).as_deref(), Some(expected), "{name}");
        }
    }

    /// An SPS built field by field, for what no encoder here wrote: the spec's own example, a
    /// profile space, flags that a wrong bit order would change, and constraint bytes.
    #[test]
    fn an_hevc_codec_string_follows_the_fields_of_the_profile_tier_level() {
        // (name, profile_space, high tier, profile_idc, compatibility flags with flag 0 as the
        // most significant bit, the six constraint bytes, level_idc, the codec string)
        type Case<'a> = (&'a str, u8, bool, u8, u32, [u8; 6], u8, &'a str);
        let b0 = [0xb0, 0, 0, 0, 0, 0];
        let cases: [Case; 6] = [
            (
                "Main at 5.1",
                0,
                false,
                1,
                0x6000_0000,
                b0,
                153,
                "hvc1.1.6.L153.B0",
            ),
            (
                "profile space 1",
                1,
                true,
                1,
                0x4000_0000,
                b0,
                93,
                "hvc1.A1.2.H93.B0",
            ),
            (
                "profile space 3",
                3,
                false,
                4,
                0x0800_0000,
                [0x9f, 0xa8, 0, 0, 0, 0],
                120,
                "hvc1.C4.10.L120.9F.A8",
            ),
            (
                "flags at both ends",
                0,
                false,
                1,
                0x8000_0001,
                b0,
                93,
                "hvc1.1.80000001.L93.B0",
            ),
            (
                "a constraint byte after zeros",
                0,
                false,
                1,
                0x6000_0000,
                [0xb0, 0, 0, 0, 0, 1],
                93,
                "hvc1.1.6.L93.B0.0.0.0.0.1",
            ),
            (
                "no constraint bit set",
                0,
                false,
                1,
                0x6000_0000,
                [0; 6],
                93,
                "hvc1.1.6.L93",
            ),
        ];
        for (name, space, is_high, profile, flags, constraints, level, expected) in cases {
            let sps = hevc_sps(space, is_high, profile, flags, constraints, level);
            assert_eq!(hevc_codec(&sps).as_deref(), Some(expected), "{name}");
        }
    }

    /// An SPS that ends before its level, or an access unit without one, is no key frame the
    /// page hands the browser.
    #[test]
    fn an_hevc_key_frame_without_a_complete_sps_ends_the_tab() {
        let whole = hevc_sps(0, false, 1, 0x6000_0000, [0xb0, 0, 0, 0, 0, 0], 93);
        // The level and the four bytes after it are the last five.
        let cut = whole[..whole.len() - 5].to_vec();
        let cases: [(&str, Vec<u8>); 3] = [
            ("an SPS cut before its level", annex_b(&[&cut, HEVC_IDR])),
            ("no SPS", annex_b(&[VT_VPS, HEVC_IDR])),
            ("an SPS of one byte", annex_b(&[&[0x42], HEVC_IDR])),
        ];
        for (name, bytes) in cases {
            let (mut tab, mut host, _) = offered_tab(0b11);
            tab.choice(2).expect("offered");
            let step = send_video(&mut tab, &mut host, (1, true, VideoCodec::Hevc), &bytes);
            assert_eq!(step.kind(), StepKind::Refused, "{name}");
        }
    }

    /// A tab takes video only in the codec it chose: the reader the wire gives it ends the tab
    /// over any other, and over a first frame in a new codec that is not a key frame.
    #[test]
    fn a_video_frame_in_a_codec_the_tab_did_not_choose_ends_the_tab() {
        let h264 = annex_b(&[SPS, IDR]);
        let hevc = annex_b(&[VT_VPS, VT_SPS, HEVC_IDR]);
        // (name, what the tab chose, the first frame's codec, whether it is a key frame, whether
        // the tab takes it)
        let cases = [
            (
                "H.264 chosen, HEVC sent",
                Some(1),
                VideoCodec::Hevc,
                true,
                false,
            ),
            (
                "HEVC chosen, H.264 sent",
                Some(2),
                VideoCodec::H264,
                true,
                false,
            ),
            (
                "JPEG chosen, H.264 sent",
                Some(0),
                VideoCodec::H264,
                true,
                false,
            ),
            (
                "nothing chosen, HEVC sent",
                None,
                VideoCodec::Hevc,
                true,
                false,
            ),
            (
                "HEVC chosen, a delta first",
                Some(2),
                VideoCodec::Hevc,
                false,
                false,
            ),
            (
                "HEVC chosen, HEVC sent",
                Some(2),
                VideoCodec::Hevc,
                true,
                true,
            ),
        ];
        for (name, chosen, sent, is_key, is_taken) in cases {
            let (mut tab, mut host, _) = offered_tab(0b11);
            if let Some(codec) = chosen {
                tab.choice(codec).expect("offered");
            }
            let bytes = if sent == VideoCodec::Hevc {
                &hevc
            } else {
                &h264
            };
            let step = send_video(&mut tab, &mut host, (1, is_key, sent), bytes);
            let expected = if is_taken {
                StepKind::Video
            } else {
                StepKind::Refused
            };
            assert_eq!(step.kind(), expected, "{name}");
        }
    }

    /// A tab that chose HEVC and then H.264 (its decoder failed) still takes the HEVC frames
    /// in flight, and the first H.264 frame must be a key frame.
    #[test]
    fn frames_in_flight_in_the_old_codec_are_taken_after_a_new_choice() {
        let hevc = annex_b(&[VT_VPS, VT_SPS, HEVC_IDR]);
        let h264 = annex_b(&[SPS, IDR]);
        let (mut tab, mut host, _) = offered_tab(0b11);
        tab.choice(2).expect("offered");
        let first = send_video(&mut tab, &mut host, (1, true, VideoCodec::Hevc), &hevc);
        tab.choice(1).expect("offered");
        let in_flight = send_video(&mut tab, &mut host, (2, false, VideoCodec::Hevc), &hevc);
        let started = send_video(&mut tab, &mut host, (3, true, VideoCodec::H264), &h264);
        assert_eq!(
            [first.kind(), in_flight.kind(), started.kind()],
            [StepKind::Video; 3]
        );
        let old = send_video(&mut tab, &mut host, (4, false, VideoCodec::Hevc), &hevc);
        assert_eq!(
            old.kind(),
            StepKind::Refused,
            "HEVC after the H.264 key frame"
        );
    }

    /// The fallback chooses HEVC, HEVC and then H.264 as decoders fail, and a host that has read
    /// only some of those choices may answer any of them: its first HEVC key frame, then its
    /// first H.264 key frame, are both taken though no frame came between the choices.
    #[test]
    fn a_key_frame_answering_any_choice_the_host_may_not_have_answered_yet_is_taken() {
        let hevc = annex_b(&[VT_VPS, VT_SPS, HEVC_IDR]);
        let h264 = annex_b(&[SPS, IDR]);
        let (mut tab, mut host, _) = offered_tab(0b11);
        for codec in [2, 2, 1] {
            tab.choice(codec).expect("offered");
        }
        let first = send_video(&mut tab, &mut host, (1, true, VideoCodec::Hevc), &hevc);
        let second = send_video(&mut tab, &mut host, (2, true, VideoCodec::H264), &h264);
        assert_eq!([first.kind(), second.kind()], [StepKind::Video; 2]);
    }

    /// The key a host opens from what a tab sealed, as its usage and transition.
    fn opened_key(host: &mut Channel, sealed: &[u8]) -> (u16, KeyTransition) {
        let opened = host.open(sealed).expect("it opens");
        match rdx_guest::decode(&opened) {
            Ok(Media::Key(key)) => (key.key.usage(), key.transition),
            other => panic!("a key: {other:?}"),
        }
    }

    /// A tab sends a key only to a host whose offer had keys, so that a host that did not offer
    /// them, which ends the session over one, is never sent one; once the tab has refused a frame
    /// it sends none and lets go of none.
    #[test]
    fn a_tab_sends_keys_only_after_an_offer_of_them() {
        let (mut unoffered, _, _) = open_tab(Control::Input);
        assert!(unoffered.key_event("KeyA", true, false).is_err());

        let (mut without, _, offer) = offered_tab(Codec::H264.bit() | OFFERS_SOUND);
        assert!(!offer.offers_keys());
        assert!(without.key_event("KeyA", true, false).is_err());

        let (mut tab, mut host, offer) = offered_tab(OFFERS_KEYS);
        assert!(offer.offers_keys());
        let sealed = tab.key_event("KeyA", true, false).expect("offered");
        let sealed = sealed.expect("a key to send");
        assert_eq!(opened_key(&mut host, &sealed), (0x04, KeyTransition::Down));

        assert_eq!(tab.take(&[0; 40]).kind(), StepKind::Refused);
        assert!(tab.key_event("KeyA", false, false).is_err());
        assert_eq!(tab.release_key(), None, "a key held when the tab refused");
    }

    /// A tab sends a key event only where it changes what the host holds: an up and a repeat of a
    /// key it holds, a down of one it does not, and no repeat of a modifier. A code the page does
    /// not send is never sent.
    #[test]
    fn a_tab_sends_a_key_event_only_where_it_changes_what_the_host_holds() {
        let (mut tab, mut host, _) = offered_tab(OFFERS_KEYS);
        // (code, down, repeat, what the host reads, or none for nothing sent)
        let events = [
            ("Power", true, false, None),
            ("KeyA", false, false, None),
            ("KeyA", true, true, None),
            ("KeyA", true, false, Some((0x04, KeyTransition::Down))),
            // A browser that never delivered the key's up (a key pressed under Command on a
            // Mac): the person's new press is a repeat, which every host types again.
            ("KeyA", true, false, Some((0x04, KeyTransition::Repeat))),
            ("KeyA", true, true, Some((0x04, KeyTransition::Repeat))),
            ("ShiftLeft", true, false, Some((0xe1, KeyTransition::Down))),
            ("ShiftLeft", true, false, None),
            ("ShiftLeft", true, true, None),
            ("KeyA", false, false, Some((0x04, KeyTransition::Up))),
            ("KeyA", false, true, None),
            ("ShiftLeft", false, false, Some((0xe1, KeyTransition::Up))),
        ];
        for (at, (code, down, repeat, wanted)) in events.into_iter().enumerate() {
            let sealed = tab.key_event(code, down, repeat).expect("offered");
            let read = sealed.map(|sealed| opened_key(&mut host, &sealed));
            assert_eq!(
                read, wanted,
                "event {at}: {code} down={down} repeat={repeat}"
            );
        }
        assert_eq!(tab.release_key(), None, "every key was let go");
    }

    /// When the picture loses the keyboard the page lets go of every key the tab holds, the keys
    /// that are not modifiers first, as a host lets go of them when a session ends; after that the
    /// tab holds none.
    #[test]
    fn release_key_lets_go_of_the_keys_that_are_not_modifiers_first() {
        let (mut tab, mut host, _) = offered_tab(OFFERS_KEYS);
        for code in ["ShiftLeft", "KeyB", "ControlLeft", "Enter"] {
            let down = tab.key_event(code, true, false).expect("offered");
            let (_, transition) = opened_key(&mut host, &down.expect("a down"));
            assert_eq!(transition, KeyTransition::Down, "{code}");
        }
        let mut released = Vec::new();
        while let Some(sealed) = tab.release_key() {
            released.push(opened_key(&mut host, &sealed));
        }
        assert!(
            released
                .iter()
                .all(|(_, transition)| *transition == KeyTransition::Up),
            "{released:?}"
        );
        let usages: Vec<u16> = released.iter().map(|(usage, _)| *usage).collect();
        let (first, last) = usages.split_at(2.min(usages.len()));
        assert_eq!(
            BTreeSet::from_iter(first.iter().copied()),
            [0x05, 0x28].into()
        );
        assert_eq!(
            BTreeSet::from_iter(last.iter().copied()),
            [0xe0, 0xe1].into()
        );
        assert_eq!(tab.key_event("KeyB", false, false).expect("offered"), None);
    }

    /// Before Command's up the page lets go of the ordinary keys, which a Mac's browser sends no
    /// up for; modifiers stay held, and a tab that refused a frame lets go of nothing.
    #[test]
    fn release_ordinary_key_lets_go_of_no_modifier() {
        let (mut tab, mut host, _) = offered_tab(OFFERS_KEYS);
        for code in ["MetaLeft", "KeyC"] {
            let down = tab.key_event(code, true, false).expect("offered");
            opened_key(&mut host, &down.expect("a down"));
        }
        let sealed = tab.release_ordinary_key().expect("C is held");
        assert_eq!(opened_key(&mut host, &sealed), (0x06, KeyTransition::Up));
        assert_eq!(tab.release_ordinary_key(), None, "only Command is left");
        let sealed = tab.key_event("MetaLeft", false, false).expect("offered");
        let sealed = sealed.expect("Command was still held");
        assert_eq!(opened_key(&mut host, &sealed), (0xe3, KeyTransition::Up));

        let down = tab.key_event("KeyC", true, false).expect("offered");
        opened_key(&mut host, &down.expect("a down"));
        assert_eq!(tab.take(&[0; 40]).kind(), StepKind::Refused);
        assert_eq!(
            tab.release_ordinary_key(),
            None,
            "a tab that refused a frame"
        );
    }

    /// The tab says once that it listens, and only to a host that offered sound.
    #[test]
    fn a_tab_listens_once_and_only_to_a_host_that_offered_sound() {
        let (mut unoffered, _, _) = open_tab(Control::Input);
        assert!(unoffered.listening().is_err(), "before an offer");

        let (mut silent, _, offer) = offered_tab(Codec::H264.bit());
        assert!(!offer.offers_sound());
        assert!(silent.listening().is_err(), "an offer without sound");

        let (mut tab, mut host, offer) = offered_tab(Codec::H264.bit() | OFFERS_SOUND);
        assert!(offer.offers_sound());
        let sealed = tab.listening().expect("sound offered");
        let opened = host.open(&sealed).expect("it opens");
        assert_eq!(rdx_guest::decode(&opened), Ok(Media::Listen));
        assert!(tab.listening().is_err(), "a second listen");
    }

    /// What `sealed` opens to on the host's side.
    fn opened(host: &mut Channel, sealed: &[u8]) -> Result<Media, HandshakeError> {
        rdx_guest::decode(&host.open(sealed).expect("it opens"))
    }

    /// Before an offer and to a host whose offer has no pointer, a tab points with the older
    /// pointer whose button is the primary alone, so a right or middle press never reaches that
    /// host as a left one, and it sends no movement or wheel, which that host would end the
    /// session over.
    #[test]
    fn a_tab_sends_only_the_primary_button_and_no_movement_to_a_host_that_did_not_offer_them() {
        for (name, (mut tab, mut host, _)) in [
            ("before an offer", open_tab(Control::Input)),
            (
                "an offer without the pointer",
                offered_tab(Codec::H264.bit()),
            ),
        ] {
            assert!(!tab.offers_pointer(), "{name}");
            let right = tab.button_pointer(3, 4, 0b010).expect(name);
            let up = Pointer {
                x: 3,
                y: 4,
                down: false,
            };
            assert_eq!(opened(&mut host, &right), Ok(Media::Pointer(up)), "{name}");
            let left_and_right = tab.button_pointer(3, 4, 0b011).expect(name);
            let down = Pointer { down: true, ..up };
            assert_eq!(
                opened(&mut host, &left_and_right),
                Ok(Media::Pointer(down)),
                "{name}"
            );
            assert!(tab.movement(1, 1, 0).is_err(), "{name}: a movement");
            assert!(tab.wheel_steps(0, 1).is_err(), "{name}: a wheel");
        }
    }

    /// To a host that offered the pointer, a tab sends the whole set of buttons with its
    /// pointer, its movement and its wheel, each within its bound; a position past 16 bits, a
    /// bit that is no button and anything once the tab refused a frame are refused.
    #[test]
    fn a_tab_sends_the_pointer_s_buttons_movement_and_wheel_to_a_host_that_offered_them() {
        let (mut tab, mut host, offer) = offered_tab(OFFERS_POINTER);
        assert_eq!(offer.kind(), StepKind::Offer);
        assert!(tab.offers_pointer());
        let sealed = tab.button_pointer(3, 4, 0b110).expect("a pointer");
        assert_eq!(
            opened(&mut host, &sealed),
            Ok(Media::ButtonPointer(ButtonPointer {
                x: 3,
                y: 4,
                buttons: Buttons::new(0b110).expect("buttons"),
            }))
        );
        let sealed = tab.movement(16_384, -16_384, 0b001).expect("a movement");
        let motion = Motion::new(16_384, -16_384, Buttons::PRIMARY).expect("in bounds");
        assert_eq!(opened(&mut host, &sealed), Ok(Media::Motion(motion)));
        let sealed = tab.wheel_steps(4_096, -4_096).expect("a wheel");
        let wheel = Wheel::new(4_096, -4_096).expect("in bounds");
        assert_eq!(opened(&mut host, &sealed), Ok(Media::Wheel(wheel)));
        assert_eq!(max_motion(), 16_384);
        assert_eq!(max_wheel(), 4_096);
        let refused = [
            ("x past 16 bits", tab.button_pointer(65_536, 0, 0)),
            ("a bit that is no button", tab.button_pointer(0, 0, 0b1000)),
            ("a movement past its bound", tab.movement(16_385, 0, 0)),
            ("a movement past 16 bits", tab.movement(0, -70_000, 0)),
            (
                "a movement's bit that is no button",
                tab.movement(0, 0, 0b1000),
            ),
            ("a wheel past its bound", tab.wheel_steps(0, 4_097)),
        ];
        for (name, refused) in refused {
            assert!(refused.is_err(), "{name}");
        }
        assert_eq!(tab.take(&[0; 40]).kind(), StepKind::Refused);
        assert!(tab.button_pointer(1, 1, 0).is_err(), "after a refusal");
        assert!(tab.movement(1, 1, 0).is_err(), "after a refusal");
        assert!(tab.wheel_steps(1, 1).is_err(), "after a refusal");
    }

    fn sound(seq: u32, reset: bool, pause: bool) -> Vec<u8> {
        rdx_guest::encode_sound(&rdx_guest::Sound {
            seq,
            capture_us: 1_000 * u64::from(seq),
            reset,
            pause,
            opus: vec![0xfc, 0xff, 0xfe, seq as u8],
        })
        .expect("a sound packet")
    }

    /// A sound packet reaches the page only after the page listened; before, the host's reader
    /// ends the tab as damaged. After, the tab hands on the Opus bytes and the two flags.
    #[test]
    fn sound_reaches_the_page_only_after_it_listened() {
        let (mut early, mut host, _) = offered_tab(OFFERS_SOUND);
        let step = early.take(&host.seal(&sound(1, false, false)).expect("seal"));
        assert_eq!(step.kind(), StepKind::Refused, "before the listen");

        let (mut tab, mut host, _) = offered_tab(OFFERS_SOUND);
        tab.listening().expect("sound offered");
        let mut first = tab.take(&host.seal(&sound(1, false, false)).expect("seal"));
        assert_eq!(first.kind(), StepKind::Sound);
        assert_eq!(first.sound(), [0xfc, 0xff, 0xfe, 1]);
        assert!(!first.reset() && !first.pause());
        let flagged = tab.take(&host.seal(&sound(2, true, true)).expect("seal"));
        assert_eq!(flagged.kind(), StepKind::Sound);
        assert!(flagged.reset() && flagged.pause());
        let repeated = tab.take(&host.seal(&sound(2, false, false)).expect("seal"));
        assert_eq!(
            repeated.kind(),
            StepKind::Refused,
            "a seq that does not rise"
        );
    }

    /// A host that never offered sound is refused it, listen or not.
    #[test]
    fn sound_from_a_host_that_did_not_offer_it_ends_the_tab() {
        let (mut tab, mut host, _) = offered_tab(Codec::H264.bit());
        let step = tab.take(&host.seal(&sound(1, false, false)).expect("seal"));
        assert_eq!(step.kind(), StepKind::Refused);
    }

    /// What `shown` seals, the host opens and reads as the page's word on that frame.
    #[test]
    fn shown_seals_what_the_host_reads_as_that_frame_shown() {
        let (mut tab, mut host, _) = open_tab(Control::ViewOnly);
        let sealed = tab
            .shown(70_000)
            .unwrap_or_else(|_| panic!("a tab in its media phase seals a shown"));
        let opened = host.open(&sealed).expect("it opens");
        assert_eq!(rdx_guest::decode(&opened), Ok(Media::Shown(70_000)));
    }

    /// Valid viewport arguments passed to `GuestTab::start` reach a host advertising
    /// `HOST_CAP_VIEWPORT`, while missing or out-of-range viewport arguments fall back cleanly to
    /// `viewport: None` without failing the handshake.
    #[test]
    fn start_forwards_valid_viewport_and_falls_back_on_invalid_args() {
        let vp = GuestViewport::new(1280, 720, 2000, 60).expect("valid viewport");
        let vp_zero_rate = GuestViewport::new(1280, 720, 2000, 0).expect("valid viewport");
        let cases = [
            (
                "valid with rate",
                (Some(1280), Some(720), Some(2000), Some(60)),
                Some(vp),
            ),
            (
                "valid omitting rate",
                (Some(1280), Some(720), Some(2000), None),
                Some(vp_zero_rate),
            ),
            ("missing args", (None, None, None, None), None),
            (
                "invalid width falls back",
                (Some(0), Some(720), Some(2000), Some(60)),
                None,
            ),
            (
                "invalid rate falls back",
                (Some(1280), Some(720), Some(2000), Some(3)),
                None,
            ),
        ];
        for (name, (w, h, dpr, rate), expected) in cases {
            let link = GuestLink::mint().expect("random source");
            let mut tab =
                GuestTab::start(&link.id().text(), &link.fragment(), w, h, dpr, rate, None)
                    .unwrap_or_else(|_| panic!("{name}: start should succeed"));
            let (mono, wall) = (Instant::now(), SystemTime::now());
            let live = LiveLink::new(
                Psk::of(&link),
                Control::Input,
                Deadline::new(
                    mono + Duration::from_secs(60),
                    wall + Duration::from_secs(60),
                ),
            );
            let judgment = judge(Some(&live), Now { mono, wall }).expect("held");
            let host_hello = HostHello::with_capabilities(
                "ab".repeat(32).parse().expect("64 hex characters"),
                [9; 32],
                rdx_guest::HOST_CAP_VIEWPORT,
            );
            let (answering, message2) = Hello::read(&tab.hello())
                .expect("message 1")
                .answer(&judgment, &host_hello)
                .expect("message 2");
            let mut proof = tab.take(&message2);
            assert_eq!(proof.kind(), StepKind::Send, "{name}");
            let (_, asked) = answering.confirm(&proof.reply()).expect("message 3");
            assert!(asked.input, "{name}");
            assert_eq!(asked.viewport, expected, "{name}");
        }
    }

    /// `GuestTab` exposes `host_supports_webrtc_p2p`, seals tag 26 consent, tag 28 WebRTC signals,
    /// and `CARRIER_WEBRTC_DC` HELLOs only when `HOST_CAP_WEBRTC_P2P` is negotiated, and surfaces
    /// host `P2pConsent` and `P2pRtcSignal` steps with their getters.
    #[test]
    fn webrtc_p2p_bindings_surface_host_steps_and_gate_outbound_signals() {
        let link = GuestLink::mint().expect("random source");
        let mut tab = GuestTab::start(
            &link.id().text(),
            &link.fragment(),
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap_or_else(|_| panic!("start"));
        let (mono, wall) = (Instant::now(), SystemTime::now());
        let live = LiveLink::new(
            Psk::of(&link),
            Control::Input,
            Deadline::new(
                mono + Duration::from_secs(60),
                wall + Duration::from_secs(60),
            ),
        );
        let judgment = judge(Some(&live), Now { mono, wall }).expect("held");
        let host_hello = HostHello::with_capabilities(
            "ab".repeat(32).parse().expect("64 hex characters"),
            [9; 32],
            rdx_guest::HOST_CAP_WEBRTC_P2P,
        );
        let (answering, message2) = Hello::read(&tab.hello())
            .expect("message 1")
            .answer(&judgment, &host_hello)
            .expect("message 2");
        let mut proof = tab.take(&message2);
        assert_eq!(proof.kind(), StepKind::Send);
        assert!(tab.host_supports_webrtc_p2p());
        let (mut host, asked) = answering.confirm(&proof.reply()).expect("message 3");
        let answer = host
            .seal(&GuestAnswer::settle(Control::Input, asked).bytes())
            .expect("answer");
        assert_eq!(tab.take(&answer).kind(), StepKind::Answer);

        // Outbound consent + signal + WebRTC datagram HELLO.
        let consent_wire = tab.seal_p2p_consent(true).expect("seal consent");
        assert!(matches!(
            rdx_guest::decode_message(&host.open(&consent_wire).expect("open")),
            Ok(rdx_guest::GuestMessage::Media(Media::P2pConsent(
                P2pConsent {
                    allow: true,
                    can_probe: false
                }
            )))
        ));
        let offer_wire = tab
            .seal_p2p_rtc_signal(3, RtcSignalKind::Offer as u8, "v=0\r\n")
            .expect("seal offer");
        assert!(matches!(
            rdx_guest::decode_message(&host.open(&offer_wire).expect("open")),
            Ok(rdx_guest::GuestMessage::Media(Media::P2pRtcSignal(P2pRtcSignal {
                attempt_id: 3,
                kind: RtcSignalKind::Offer,
                payload,
            }))) if payload == "v=0\r\n"
        ));
        assert!(tab.seal_p2p_rtc_signal(3, 99, "bad").is_err());

        // Inbound host P2pConsent and P2pRtcSignal steps.
        let host_consent = host
            .seal(
                &rdx_guest::encode(&Media::P2pConsent(P2pConsent {
                    allow: true,
                    can_probe: false,
                }))
                .expect("encode"),
            )
            .expect("seal");
        let step = tab.take(&host_consent);
        assert_eq!(step.kind(), StepKind::P2pConsent);
        assert!(step.p2p_allow());

        let host_answer = host
            .seal(
                &rdx_guest::encode(&Media::P2pRtcSignal(P2pRtcSignal {
                    attempt_id: 3,
                    kind: RtcSignalKind::Answer,
                    payload: "v=0\r\na=answer\r\n".into(),
                }))
                .expect("encode"),
            )
            .expect("seal");
        let step = tab.take(&host_answer);
        assert_eq!(step.kind(), StepKind::P2pRtcSignal);
        assert_eq!(step.p2p_attempt_id(), 3);
        assert_eq!(step.p2p_signal_kind(), RtcSignalKind::Answer as u8);
        assert_eq!(step.p2p_signal_payload(), "v=0\r\na=answer\r\n");

        // WebRTC datagram HELLO after offer + video choice.
        let offer = host
            .seal(&rdx_guest::encode_offer(VideoCodec::H264.bit()).expect("offer"))
            .expect("seal");
        assert_eq!(tab.take(&offer).kind(), StepKind::Offer);
        let choose = tab.choice(Codec::H264.byte()).expect("choose");
        let _ = host.open(&choose).expect("open choose");
        let hello = tab
            .hello_webrtc(0, rdx_guest::datagram::MAX_DATAGRAM)
            .expect("hello webrtc");
        assert!(matches!(
            rdx_guest::decode_message(&host.open(&hello).expect("open hello")),
            Ok(rdx_guest::GuestMessage::Datagram(
                rdx_guest::datagram::FromPage::Hello(h)
            )) if h.carrier == rdx_guest::CARRIER_WEBRTC_DC
        ));
    }

    #[test]
    fn codecs_mask_in_start_pre_negotiates_video_and_exposes_codec_byte() {
        let link = GuestLink::mint().expect("random source");
        let mask = Codec::H264.bit() | Codec::Av1.bit();
        let mut tab = GuestTab::start(
            &link.id().text(),
            &link.fragment(),
            Some(1280),
            Some(720),
            Some(2000),
            Some(60),
            Some(mask),
        )
        .unwrap_or_else(|_| panic!("start"));
        let (mono, wall) = (Instant::now(), SystemTime::now());
        let live = LiveLink::new(
            Psk::of(&link),
            Control::Input,
            Deadline::new(
                mono + Duration::from_secs(60),
                wall + Duration::from_secs(60),
            ),
        );
        let judgment = judge(Some(&live), Now { mono, wall }).expect("held");
        let host_hello = HostHello::with_capabilities(
            "ab".repeat(32).parse().expect("64 hex characters"),
            [9; 32],
            rdx_guest::HOST_CAP_VIEWPORT | rdx_guest::HOST_CAP_CODECS,
        );
        let (answering, message2) = Hello::read(&tab.hello())
            .expect("message 1")
            .answer(&judgment, &host_hello)
            .expect("message 2");
        let mut proof = tab.take(&message2);
        assert_eq!(proof.kind(), StepKind::Send);
        let (mut host, asked) = answering.confirm(&proof.reply()).expect("message 3");
        assert_eq!(asked.codecs, mask);
        let answer = host
            .seal(&GuestAnswer::settle(Control::Input, asked).bytes())
            .expect("answer");
        assert_eq!(tab.take(&answer).kind(), StepKind::Answer);
        assert_eq!(tab.pre_negotiated_codec(), None);
        let offer = host
            .seal(&rdx_guest::encode_offer(Codec::H264.bit() | Codec::Av1.bit()).expect("offer"))
            .expect("seal");
        assert_eq!(tab.take(&offer).kind(), StepKind::Offer);
        assert_eq!(tab.pre_negotiated_codec(), Some(Codec::Av1.byte()));
    }

    /// WASM diagnostics contract: `OfferExt` exposes `offersDiagnostics`, `sendDiagnosticsMode`
    /// returns an empty byte vec against older hosts without `OFFERS_EXT_DIAGNOSTICS`, opted-in
    /// `StepKind::PaceStats` exposes every field getter with exact string tokens, `datagramStats`
    /// JSON carries all 10 camelCase keys, and `buildVersion` matches `CARGO_PKG_VERSION`.
    #[test]
    fn diagnostics_contract_gates_opt_in_and_exposes_pace_and_datagram_stats() {
        assert_eq!(build_version(), env!("CARGO_PKG_VERSION"));

        let open_tab = || {
            let link = GuestLink::mint().expect("random source");
            let mut tab = GuestTab::start(
                &link.id().text(),
                &link.fragment(),
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap_or_else(|_| panic!("start"));
            let (mono, wall) = (Instant::now(), SystemTime::now());
            let live = LiveLink::new(
                Psk::of(&link),
                Control::Input,
                Deadline::new(
                    mono + Duration::from_secs(60),
                    wall + Duration::from_secs(60),
                ),
            );
            let judgment = judge(Some(&live), Now { mono, wall }).expect("held");
            let host_hello = HostHello {
                instance: "ab".repeat(32).parse().expect("64 hex characters"),
                session: [9; 32],
            };
            let (answering, message2) = Hello::read(&tab.hello())
                .expect("message 1")
                .answer(&judgment, &host_hello)
                .expect("message 2");
            let mut proof = tab.take(&message2);
            let (mut host, asked) = answering.confirm(&proof.reply()).expect("message 3");
            let answer = host
                .seal(&GuestAnswer::settle(Control::Input, asked).bytes())
                .expect("answer");
            assert_eq!(tab.take(&answer).kind(), StepKind::Answer);
            let offer = host
                .seal(&rdx_guest::encode_offer(OFFERS_QUALITY).expect("offer"))
                .expect("seal");
            assert_eq!(tab.take(&offer).kind(), StepKind::Offer);
            (tab, host)
        };

        // Older host without OFFERS_EXT_DIAGNOSTICS: returns empty Vec (no unknown tag 34 sent).
        let (mut old_tab, mut old_host) = open_tab();
        let cursor_only = old_host
            .seal(&rdx_guest::encode_offer_ext(OFFERS_EXT_CURSOR).expect("ext"))
            .expect("seal");
        let ext_step = old_tab.take(&cursor_only);
        assert_eq!(ext_step.kind(), StepKind::OfferExt);
        assert!(ext_step.offers_cursor());
        assert!(!ext_step.offers_diagnostics());
        assert!(!old_tab.offers_diagnostics());
        assert!(old_tab.diagnostics_mode(true).expect("empty ok").is_empty());

        // Newer host advertising OFFERS_EXT_DIAGNOSTICS: opts in and reads StepKind::PaceStats.
        let (mut tab, mut host) = open_tab();
        let ext = host
            .seal(
                &rdx_guest::encode_offer_ext(OFFERS_EXT_CURSOR | OFFERS_EXT_DIAGNOSTICS)
                    .expect("ext"),
            )
            .expect("seal");
        let ext_step = tab.take(&ext);
        assert_eq!(ext_step.kind(), StepKind::OfferExt);
        assert!(ext_step.offers_cursor());
        assert!(ext_step.offers_diagnostics());
        assert!(tab.offers_diagnostics());

        let opt_in = tab.diagnostics_mode(true).expect("sealed opt-in");
        assert_eq!(
            rdx_guest::decode(&host.open(&opt_in).expect("open")),
            Ok(Media::DiagnosticsMode(true))
        );

        let stats = PaceStats {
            on_datagrams: true,
            stalled: false,
            dg_held: true,
            proxied: false,
            lane_kind: rdx_guest::PaceLaneKind::WebRtc,
            bottleneck: rdx_guest::PaceBottleneck::Queue,
            last_cut_reason: rdx_guest::PaceCutReason::Loss,
            max_qp: 36,
            target_kbps: 14_500,
            measured_kbps: 22_100,
            carry_cap_kbps: 0,
            ceiling_kbps: 24_000,
            rtt_ms: 44,
            min_rtt_ms: 38,
            jitter_ms: 7,
            queue_ms: 9,
            fec_overhead_permille: 120,
            encode_ms: 3,
            sizer_cap_permille: 1000,
            target_fps: 60,
            in_flight: 4,
            cuts: 2,
            loss_cuts: 1,
            stall_cuts: 0,
            raises: 7,
        };
        let sealed = host
            .seal(&rdx_guest::encode_pace_stats(&stats))
            .expect("seal stats");
        let step = tab.take(&sealed);
        assert_eq!(step.kind(), StepKind::PaceStats);
        assert!(step.on_datagrams());
        assert!(!step.stalled());
        assert!(step.dg_held());
        assert!(!step.proxied());
        assert_eq!(step.lane_kind(), "webrtc");
        assert_eq!(step.bottleneck(), "queue");
        assert_eq!(step.last_cut_reason(), "loss");
        assert_eq!(step.max_qp(), 36);
        assert_eq!(step.target_kbps(), 14_500);
        assert_eq!(step.measured_kbps(), 22_100);
        assert_eq!(step.carry_cap_kbps(), 0);
        assert_eq!(step.ceiling_kbps(), 24_000);
        assert_eq!(step.rtt_ms(), 44);
        assert_eq!(step.min_rtt_ms(), 38);
        assert_eq!(step.jitter_ms(), 7);
        assert_eq!(step.queue_ms(), 9);
        assert_eq!(step.fec_overhead_permille(), 120);
        assert_eq!(step.encode_ms(), 3);
        assert_eq!(step.sizer_cap_permille(), 1000);
        assert_eq!(step.target_fps(), 60);
        assert_eq!(step.in_flight(), 4);
        assert_eq!(step.cuts(), 2);
        assert_eq!(step.loss_cuts(), 1);
        assert_eq!(step.stall_cuts(), 0);
        assert_eq!(step.raises(), 7);

        // `datagramStats` JSON carries exact allowlisted camelCase keys and reflects SRTT.
        tab.set_datagram_srtt_us(48_000.0);
        let json = tab.datagram_stats_json();
        assert_eq!(
            json,
            r#"{"framesComplete":0,"framesRecovered":0,"lossEvents":0,"recoversSent":0,"shardsReceived":0,"shardsExpected":0,"jitterUs":0,"reorderGraceUs":0,"srttUs":48000,"datagramSize":0}"#
        );

        // `setDatagramCarrierRttUs` stays strictly isolated from E2E `srttUs` and ignores invalid
        // values; `datagramInputPressure` exposes exact camelCase keys for Wave 2 `pointer.js`.
        for bad in [f64::NAN, f64::INFINITY, 0.0, -1_000.0] {
            tab.set_datagram_carrier_rtt_us(bad);
        }
        assert_eq!(tab.datagram_carrier_rtt_us(), None);
        tab.set_datagram_carrier_rtt_us(6_000.0);
        assert_eq!(tab.datagram_carrier_rtt_us(), Some(6_000.0));
        assert!(
            tab.datagram_stats_json().contains("\"srttUs\":48000"),
            "1-leg carrier RTT must never overwrite E2E srttUs"
        );
        assert_eq!(
            tab.datagram_input_pressure_json(),
            r#"{"reliableInFlight":0,"reliableWaiting":0,"srttUs":48000,"outstandingCap":16}"#
        );
        assert_eq!(tab.datagram_input_cadence_ms(), 8.0);
    }

    #[test]
    fn datagram_input_cadence_ms_matches_pressure_rules_without_json() {
        use crate::lane::input_cadence_ms;
        use rdx_guest::InputPressure;

        assert_eq!(
            input_cadence_ms(InputPressure {
                reliable_in_flight: 0,
                reliable_waiting: 0,
                srtt_us: 20_000,
                outstanding_cap: 0,
            }),
            8.0
        );
        assert_eq!(
            input_cadence_ms(InputPressure {
                reliable_in_flight: 2,
                reliable_waiting: 0,
                srtt_us: 20_000,
                outstanding_cap: 16,
            }),
            8.0
        );
        assert_eq!(
            input_cadence_ms(InputPressure {
                reliable_in_flight: 10,
                reliable_waiting: 0,
                srtt_us: 240_000,
                outstanding_cap: 16,
            }),
            20.0
        );
        assert_eq!(
            input_cadence_ms(InputPressure {
                reliable_in_flight: 12,
                reliable_waiting: 0,
                srtt_us: 300_000,
                outstanding_cap: 16,
            }),
            25.0
        );
        assert_eq!(
            input_cadence_ms(InputPressure {
                reliable_in_flight: 16,
                reliable_waiting: 20,
                srtt_us: 800_000,
                outstanding_cap: 16,
            }),
            50.0
        );
        assert_eq!(
            input_cadence_ms(InputPressure {
                reliable_in_flight: 2,
                reliable_waiting: 3,
                srtt_us: 20_000,
                outstanding_cap: 16,
            }),
            22.0
        );
    }

    /// L4 datagram input API contract (#39): unmapped keys return `Ok(None)`, active datagram
    /// attempts emit encrypted `INPUT` replies, and stall/silence drains orphaned reliable actions
    /// into `next_stream_input()` strictly BEFORE `stream()` (`SILENT`) to preserve Noise nonces.
    #[test]
    fn datagram_input_api_routes_over_lane_preserves_none_and_orders_stream_fallback_before_silent()
    {
        use rdx_guest::datagram::{Grounds, HostEvent, HostLane, Verdict, MAX_DATAGRAM};
        use rdx_guest::{
            decode_message, host::Hello, judge, Control, Deadline, GuestLink, GuestMessage,
            HostHello, LiveLink, Now, Psk, HOST_CAP_DATAGRAM_INPUT, HOST_CAP_DATAGRAM_NACK,
        };
        use std::time::{Duration, Instant, SystemTime};

        let link = GuestLink::mint().expect("link");
        let mut tab = GuestTab::start(
            &link.id().text(),
            &link.fragment(),
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap_or_else(|_| panic!("start"));
        let (mono, wall) = (Instant::now(), SystemTime::now());
        let live = LiveLink::new(
            Psk::of(&link),
            Control::Input,
            Deadline::new(
                mono + Duration::from_secs(60),
                wall + Duration::from_secs(60),
            ),
        );
        let judgment = judge(Some(&live), Now { mono, wall }).expect("held");
        let host_hello = HostHello::with_capabilities(
            "ab".repeat(32).parse().expect("64 hex"),
            [9; 32],
            HOST_CAP_DATAGRAM_INPUT | HOST_CAP_DATAGRAM_NACK,
        );
        let (answering, msg2) = Hello::read(&tab.hello())
            .expect("msg1")
            .answer(&judgment, &host_hello)
            .expect("msg2");
        let mut proof = tab.take(&msg2);
        let (mut host, asked) = answering.confirm(&proof.reply()).expect("msg3");
        let answer = host
            .seal(&GuestAnswer::settle(Control::Input, asked).bytes())
            .expect("answer");
        assert_eq!(tab.take(&answer).kind(), StepKind::Answer);
        let offer = host
            .seal(
                &rdx_guest::encode_offer(VideoCodec::H264.bit() | OFFERS_KEYS | OFFERS_POINTER)
                    .expect("offer"),
            )
            .expect("seal");
        assert_eq!(tab.take(&offer).kind(), StepKind::Offer);
        let choose = tab.choice(Codec::H264.byte()).expect("choose");
        assert!(host.open(&choose).is_ok());

        // Before datagram switch: `datagram_key` returns `Ok(None)` ONLY for unmapped keys, and
        // valid keys silently fall back into `next_stream_input()`.
        assert!(tab.host_supports_datagram_input());
        assert!(!tab.can_send_datagram_input());
        assert!(tab
            .send_datagram_key("NotAKey", true, false, 10_000)
            .expect("unmapped ok")
            .is_none());
        let mut fallback_step = tab
            .send_datagram_key("KeyA", true, false, 10_000)
            .expect("key ok")
            .expect("valid key returns step");
        assert!(fallback_step.next_reply().is_none());
        let sealed_key = fallback_step
            .next_stream_input()
            .expect("falls back to stream");
        assert!(matches!(
            decode_message(&host.open(&sealed_key).expect("open")),
            Ok(GuestMessage::Media(Media::Key(k))) if k.transition == KeyTransition::Down
        ));

        // Open datagram lane, pass probe, and switch to datagrams.
        let hello_wire = tab
            .session
            .datagram_hello(0, u32::from(MAX_DATAGRAM), u32::from(MAX_DATAGRAM))
            .expect("hello");
        let GuestMessage::Datagram(rdx_guest::datagram::FromPage::Hello(hello)) =
            decode_message(&host.open(&hello_wire).expect("open")).expect("decode")
        else {
            panic!("expected hello");
        };
        let mut lane = HostLane::default();
        let answered = lane
            .hello(
                hello,
                10_000,
                Grounds {
                    is_off: false,
                    is_early: false,
                    lane_max: Some(MAX_DATAGRAM),
                    is_video: true,
                    binding: host.binding(),
                },
            )
            .expect("answered");
        assert_eq!(
            tab.take(&host.seal(&answered.message).expect("seal"))
                .kind(),
            StepKind::LaneAnswered
        );
        let mut now = 10_000u64;
        for _ in 0..5 {
            now += 20_000;
            let ping = lane.attempt().unwrap().next_ping(now).expect("ping");
            let mut step = tab.datagram(ping, now as f64);
            let mut pong = step.next_reply().expect("pong");
            now += 5_000;
            lane.attempt().unwrap().take(&mut pong, now);
        }
        assert_eq!(
            lane.attempt().unwrap().poll(now, Some(20_000)),
            Some(Verdict::Pass)
        );
        let switch = lane
            .attempt()
            .unwrap()
            .switch_to_datagrams(1, now)
            .expect("switch");
        assert_eq!(
            tab.take(&host.seal(&switch).expect("seal")).kind(),
            StepKind::LaneSwitched
        );
        let _ = tab.datagram_timer(now as f64);
        assert!(tab.can_send_datagram_input());

        // Release KeyA over datagrams -> sealed `INPUT` reply opens on host and yields `INPUT_ACK`.
        now += 10_000;
        let mut rel = tab
            .send_datagram_release_key(now)
            .expect("release key step");
        let mut dg = rel.next_reply().expect("INPUT datagram");
        assert!(rel.next_stream_input().is_none());
        let HostEvent::Input { items, ack } = lane.attempt().unwrap().take(&mut dg, now) else {
            panic!("expected host input event");
        };
        assert_eq!(items.len(), 1);
        let _ = tab.datagram(ack, (now + 5_000) as f64);

        // Send a reliable pointer button press, then let silence expire: `next_stream_input()` MUST
        // open on the host Noise channel strictly BEFORE `stream()` (`SILENT`).
        now += 10_000;
        let mut click = tab
            .send_datagram_pointer_buttons(100, 200, 1, now)
            .expect("click");
        assert!(click.next_reply().is_some());
        let mut quiet = tab.datagram_timer((now + 3_000_000) as f64);
        let replayed = quiet
            .next_stream_input()
            .expect("unacked click replayed on stream");
        let silent = quiet.stream().expect("SILENT quiet");
        // Opening in transmit order (`stream_inputs` BEFORE `stream`) proves Noise nonces align.
        assert!(matches!(
            decode_message(&host.open(&replayed).expect("open replayed first")),
            Ok(GuestMessage::Media(Media::ButtonPointer(p))) if p.x == 100 && p.y == 200
        ));
        assert!(matches!(
            decode_message(&host.open(&silent).expect("open silent second")),
            Ok(GuestMessage::Datagram(
                rdx_guest::datagram::FromPage::Silent(_)
            ))
        ));
    }

    /// M19: when `GuestTab::lane_step` refuses a completed datagram frame in `video_step`, any
    /// unacked reliable datagram inputs are sealed into `next_stream_input()` strictly BEFORE
    /// `stream()` (`SILENT(Damaged)`) so Noise nonces match transmit order.
    #[test]
    fn lane_step_video_refusal_seals_orphaned_inputs_before_silent_damaged() {
        use rdx_guest::datagram::{FramePrefix, Grounds, HostLane, Silence, Verdict, MAX_DATAGRAM};
        use rdx_guest::{
            decode_message, host::Hello, judge, Control, Deadline, GuestLink, GuestMessage,
            HostHello, LiveLink, Now, Psk, HOST_CAP_DATAGRAM_INPUT,
        };
        use std::time::{Duration, Instant, SystemTime};

        let link = GuestLink::mint().expect("link");
        let mut tab = GuestTab::start(
            &link.id().text(),
            &link.fragment(),
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap_or_else(|_| panic!("start"));
        let (mono, wall) = (Instant::now(), SystemTime::now());
        let live = LiveLink::new(
            Psk::of(&link),
            Control::Input,
            Deadline::new(
                mono + Duration::from_secs(60),
                wall + Duration::from_secs(60),
            ),
        );
        let judgment = judge(Some(&live), Now { mono, wall }).expect("held");
        let host_hello = HostHello::with_capabilities(
            "ab".repeat(32).parse().expect("64 hex"),
            [9; 32],
            HOST_CAP_DATAGRAM_INPUT,
        );
        let (answering, msg2) = Hello::read(&tab.hello())
            .expect("msg1")
            .answer(&judgment, &host_hello)
            .expect("msg2");
        let mut proof = tab.take(&msg2);
        let (mut host, asked) = answering.confirm(&proof.reply()).expect("msg3");
        let answer = host
            .seal(&GuestAnswer::settle(Control::Input, asked).bytes())
            .expect("answer");
        assert_eq!(tab.take(&answer).kind(), StepKind::Answer);
        let offer = host
            .seal(
                &rdx_guest::encode_offer(VideoCodec::H264.bit() | OFFERS_KEYS | OFFERS_POINTER)
                    .expect("offer"),
            )
            .expect("seal");
        assert_eq!(tab.take(&offer).kind(), StepKind::Offer);
        let choose = tab.choice(Codec::H264.byte()).expect("choose");
        assert!(host.open(&choose).is_ok());

        let hello_wire = tab
            .session
            .datagram_hello(0, u32::from(MAX_DATAGRAM), u32::from(MAX_DATAGRAM))
            .expect("hello");
        let GuestMessage::Datagram(rdx_guest::datagram::FromPage::Hello(hello)) =
            decode_message(&host.open(&hello_wire).expect("open")).expect("decode")
        else {
            panic!("expected hello");
        };
        let mut lane = HostLane::default();
        let answered = lane
            .hello(
                hello,
                10_000,
                Grounds {
                    is_off: false,
                    is_early: false,
                    lane_max: Some(MAX_DATAGRAM),
                    is_video: true,
                    binding: host.binding(),
                },
            )
            .expect("answered");
        assert_eq!(
            tab.take(&host.seal(&answered.message).expect("seal"))
                .kind(),
            StepKind::LaneAnswered
        );
        let mut now = 10_000u64;
        for _ in 0..5 {
            now += 20_000;
            let ping = lane.attempt().unwrap().next_ping(now).expect("ping");
            let mut step = tab.datagram(ping, now as f64);
            let mut pong = step.next_reply().expect("pong");
            now += 5_000;
            lane.attempt().unwrap().take(&mut pong, now);
        }
        assert_eq!(
            lane.attempt().unwrap().poll(now, Some(20_000)),
            Some(Verdict::Pass)
        );
        let switch = lane
            .attempt()
            .unwrap()
            .switch_to_datagrams(1, now)
            .expect("switch");
        assert_eq!(
            tab.take(&host.seal(&switch).expect("seal")).kind(),
            StepKind::LaneSwitched
        );
        let _ = tab.datagram_timer(now as f64);

        // Queue an unacked reliable datagram key press.
        now += 10_000;
        let mut key_step = tab
            .send_datagram_key("KeyA", true, false, now)
            .expect("key ok")
            .expect("step");
        assert!(key_step.next_reply().is_some());

        // Deliver a single-shard H.264 keyframe missing SPS: `PageSession` accepts it, then
        // `GuestTab::video_step` refuses it and must seal the orphaned key BEFORE `SILENT(Damaged)`.
        let attempt = lane.attempt().unwrap();
        let mut shards = attempt
            .frame(
                1,
                FramePrefix {
                    width: 64,
                    height: 48,
                    codec: VideoCodec::H264,
                    key: true,
                    capture_us: 0,
                },
                &[0, 0, 0, 1, 0x65, 0xaa],
                now,
            )
            .expect("shards");
        let pkt = attempt.seal_burst(&mut shards, now).remove(0);
        let mut step = tab.datagram(pkt, (now + 5_000) as f64);
        assert!(step.next_frame().is_none());
        let replayed = step
            .next_stream_input()
            .expect("orphaned key must be sealed into stream_inputs");
        let silent = step.stream().expect("SILENT(Damaged)");
        assert!(matches!(
            decode_message(&host.open(&replayed).expect("open replayed first")),
            Ok(GuestMessage::Media(Media::Key(k))) if k.transition == KeyTransition::Down
        ));
        assert!(matches!(
            decode_message(&host.open(&silent).expect("open silent second")),
            Ok(GuestMessage::Datagram(
                rdx_guest::datagram::FromPage::Silent(s)
            )) if s.reason == Silence::Damaged
        ));
    }

    /// Browser guest / Web Connect microphone bridge contract:
    /// 1. `OFFERS_EXT_MICROPHONE` sets `host_offers_mic()`, and `Media::MicState` updates
    ///    `mic_state()` / `mic_accepts_10ms()`; unoffered `MicState` and host-sent `MicRequest` /
    ///    `MicAudio` fail closed (`StepKind::Refused`).
    /// 2. `seal_mic_request` encodes tag 36 (`Off`/`Active`/`PushToTalk` + `aec_active`).
    /// 3. `seal_mic_opus` routes to tag 38 Noise stream (`is_datagram == false`) before datagram
    ///    switch, and to datagram `0x31` (`is_datagram == true`, opening on `HostAttempt::take`
    ///    as `HostEvent::MicAudio`) once the datagram lane is active with `HOST_CAP_DATAGRAM_MIC`.
    /// 4. Oversized Opus (>400 bytes), unknown flags, and 10 ms frames when `!accepts_10ms` are
    ///    rejected; `mic_words()` and `mic_state_note()` are strictly GUI-safe.
    #[test]
    fn guest_tab_microphone_negotiation_routing_refusals_and_gui_safe_words() {
        use rdx_guest::datagram::{Grounds, HostEvent, HostLane, Verdict, MAX_DATAGRAM};
        use rdx_guest::{
            decode_message, encode_mic_audio, encode_mic_state, encode_offer_ext, host::Hello,
            judge, Control, Deadline, GuestLink, GuestMessage, HostHello, LiveLink, MicAudio,
            MicHostState, MicRequest, MicRequestFlags, MicRequestState, MicState, MicStateFlags,
            Now, Psk, HOST_CAP_DATAGRAM_MIC, MIC_CODEC_OPUS_MONO_10MS, MIC_CODEC_OPUS_MONO_20MS,
            OFFERS_EXT_MICROPHONE,
        };
        use std::time::{Duration, Instant, SystemTime};

        let link = GuestLink::mint().expect("link");
        let mut tab = GuestTab::start(
            &link.id().text(),
            &link.fragment(),
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap_or_else(|_| panic!("start"));
        let (mono, wall) = (Instant::now(), SystemTime::now());
        let live = LiveLink::new(
            Psk::of(&link),
            Control::Input,
            Deadline::new(
                mono + Duration::from_secs(60),
                wall + Duration::from_secs(60),
            ),
        );
        let judgment = judge(Some(&live), Now { mono, wall }).expect("held");
        let host_hello = HostHello::with_capabilities(
            "ab".repeat(32).parse().expect("64 hex"),
            [7; 32],
            HOST_CAP_DATAGRAM_MIC,
        );
        let (answering, msg2) = Hello::read(&tab.hello())
            .expect("msg1")
            .answer(&judgment, &host_hello)
            .expect("msg2");
        let mut proof = tab.take(&msg2);
        let (mut host, asked) = answering.confirm(&proof.reply()).expect("msg3");
        let answer = host
            .seal(&GuestAnswer::settle(Control::Input, asked).bytes())
            .expect("answer");
        assert_eq!(tab.take(&answer).kind(), StepKind::Answer);
        assert!(tab.host_supports_datagram_mic());
        assert!(!tab.host_offers_mic());
        assert!(!tab.can_send_datagram_mic());
        assert_eq!(tab.mic_state(), None);

        // Before OfferExt(MICROPHONE): viewer cannot send MicRequest.
        assert!(tab.seal_mic_request(1, true).is_err());

        // Host sends Offer first, then OfferExt(OFFERS_EXT_MICROPHONE) before frame 1.
        let offer = host
            .seal(&rdx_guest::encode_offer(VideoCodec::H264.bit()).expect("offer"))
            .expect("seal");
        assert_eq!(tab.take(&offer).kind(), StepKind::Offer);
        let choose = tab.choice(Codec::H264.byte()).expect("choose");
        assert!(host.open(&choose).is_ok());

        let offer_ext = host
            .seal(&encode_offer_ext(OFFERS_EXT_MICROPHONE).expect("offer_ext"))
            .expect("seal");
        let ext_step = tab.take(&offer_ext);
        assert_eq!(ext_step.kind(), StepKind::OfferExt);
        assert!(ext_step.offers_microphone());
        assert!(tab.host_offers_mic());

        // Viewer sends MicRequest(Active, aec=true).
        let req_wire = tab.seal_mic_request(1, true).expect("seal mic request");
        assert_eq!(
            decode_message(&host.open(&req_wire).expect("open")).expect("decode"),
            GuestMessage::Media(Media::MicRequest(MicRequest {
                state: MicRequestState::Active,
                flags: MicRequestFlags {
                    prefer_10ms: false,
                    viewer_aec_active: true,
                },
            }))
        );

        // Host confirms MicState(Active, accepts_10ms=false).
        let active_wire = host
            .seal(&encode_mic_state(MicState {
                state: MicHostState::Active,
                flags: MicStateFlags {
                    accepts_10ms: false,
                },
            }))
            .expect("seal");
        let st = tab.take(&active_wire);
        assert_eq!(st.kind(), StepKind::MicState);
        assert_eq!(st.mic_state(), MicHostState::Active as u8);
        assert!(!st.mic_accepts_10ms());
        assert_eq!(tab.mic_state(), Some(MicHostState::Active as u8));

        // Stream fallback before datagram switch: `is_datagram == false`, Noise tag 38.
        let opus = [0xf8u8, 0x11, 0x22, 0x33];
        let mut stream_pkt = tab
            .seal_mic_opus(1, 123_456, MIC_CODEC_OPUS_MONO_20MS, 0x01, &opus)
            .expect("stream mic opus");
        assert!(!stream_pkt.is_datagram());
        assert_eq!(
            decode_message(&host.open(&stream_pkt.bytes()).expect("open")).expect("decode"),
            GuestMessage::Media(Media::MicAudio(MicAudio {
                seq: 1,
                capture_us: 123_456,
                codec: MIC_CODEC_OPUS_MONO_20MS,
                reset: true,
                pause: false,
                opus: opus.to_vec(),
            }))
        );

        // Validation guards: invalid codec, unknown flags, >400 bytes, and 10ms without accepts_10ms fail.
        assert!(tab.seal_mic_opus(2, 143_456, 0, 0, &opus).is_err());
        assert!(tab
            .seal_mic_opus(2, 143_456, MIC_CODEC_OPUS_MONO_20MS, 0x80, &opus)
            .is_err());
        assert!(tab
            .seal_mic_opus(2, 143_456, MIC_CODEC_OPUS_MONO_20MS, 0, &[0u8; 401])
            .is_err());
        assert!(tab
            .seal_mic_opus(2, 143_456, MIC_CODEC_OPUS_MONO_10MS, 0, &opus)
            .is_err());

        // Upgrade to datagram lane -> `can_send_datagram_mic()` becomes true and `seal_mic_opus`
        // emits datagram 0x31 carrying the 17-byte tag-38 MicAudio payload.
        let hello_wire = tab
            .session
            .datagram_hello(0, u32::from(MAX_DATAGRAM), u32::from(MAX_DATAGRAM))
            .expect("hello");
        let GuestMessage::Datagram(rdx_guest::datagram::FromPage::Hello(hello)) =
            decode_message(&host.open(&hello_wire).expect("open")).expect("decode")
        else {
            panic!("expected hello");
        };
        let mut lane = HostLane::default();
        let answered = lane
            .hello(
                hello,
                10_000,
                Grounds {
                    is_off: false,
                    is_early: false,
                    lane_max: Some(MAX_DATAGRAM),
                    is_video: true,
                    binding: host.binding(),
                },
            )
            .expect("answered");
        assert_eq!(
            tab.take(&host.seal(&answered.message).expect("seal"))
                .kind(),
            StepKind::LaneAnswered
        );
        let mut now = 10_000u64;
        for _ in 0..5 {
            now += 20_000;
            let ping = lane.attempt().unwrap().next_ping(now).expect("ping");
            let mut step = tab.datagram(ping, now as f64);
            let mut pong = step.next_reply().expect("pong");
            now += 5_000;
            lane.attempt().unwrap().take(&mut pong, now);
        }
        assert_eq!(
            lane.attempt().unwrap().poll(now, Some(20_000)),
            Some(Verdict::Pass)
        );
        let switch = lane
            .attempt()
            .unwrap()
            .switch_to_datagrams(1, now)
            .expect("switch");
        assert_eq!(
            tab.take(&host.seal(&switch).expect("seal")).kind(),
            StepKind::LaneSwitched
        );
        let _ = tab.datagram_timer(now as f64);
        assert!(tab.can_send_datagram_mic());
        lane.set_takes_mic(true);

        let mut dg_pkt = tab
            .seal_mic_opus(2, 143_456, MIC_CODEC_OPUS_MONO_20MS, 0x02, &opus)
            .expect("datagram mic opus");
        assert!(dg_pkt.is_datagram());
        let mut dg_bytes = dg_pkt.bytes();
        let HostEvent::MicAudio(got) = lane.attempt().unwrap().take(&mut dg_bytes, now) else {
            panic!("expected HostEvent::MicAudio on datagram 0x31");
        };
        assert_eq!(
            got,
            MicAudio {
                seq: 2,
                capture_us: 143_456,
                codec: MIC_CODEC_OPUS_MONO_20MS,
                reset: false,
                pause: true,
                opus: opus.to_vec(),
            }
        );

        // Host sending viewer-only MicRequest (tag 36, ver 1, Off, flags 0) or MicAudio fails closed.
        let bad_req = host.seal(&[36, 1, 0, 0]).expect("seal");
        assert_eq!(tab.take(&bad_req).kind(), StepKind::Refused);

        let bad_audio = host
            .seal(
                &encode_mic_audio(&MicAudio {
                    seq: 1,
                    capture_us: 0,
                    codec: MIC_CODEC_OPUS_MONO_20MS,
                    reset: false,
                    pause: false,
                    opus: vec![0xf8],
                })
                .expect("audio"),
            )
            .expect("seal");
        assert_eq!(tab.take(&bad_audio).kind(), StepKind::Refused);

        // GUI-safe wording checks.
        let w = mic_words();
        assert_eq!(w.microphone(), rdx_words::mic::MICROPHONE);
        assert_eq!(
            w.browser_unsupported(),
            rdx_words::mic::MIC_BROWSER_UNSUPPORTED
        );
        assert_eq!(
            mic_state_note(MicHostState::DriverMissing as u8).as_deref(),
            Some(rdx_words::mic::MIC_HOST_DRIVER_MISSING)
        );
        assert_eq!(mic_state_note(MicHostState::Active as u8), None);
        assert!(mic_host_driver_missing_on("Studio").contains("Studio"));
    }
}
