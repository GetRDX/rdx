//! Reason codes (docs/direct.md §3.7).

macro_rules! reasons {
    ($($name:ident = $code:literal, $text:literal;)*) => {
        /// Why an attempt ended or was refused. The discriminant is the wire code.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        #[repr(u8)]
        pub enum Reason {
            $($name = $code,)*
        }

        impl Reason {
            pub fn from_code(code: u8) -> Option<Self> {
                match code {
                    $($code => Some(Self::$name),)*
                    _ => None,
                }
            }

            /// The name JavaScript uses (`DmReason`, §13.5).
            pub fn name(self) -> &'static str {
                match self {
                    $(Self::$name => $text,)*
                }
            }
        }
    };
}

reasons! {
    None = 0, "none";
    HandshakeTimeout = 1, "handshake_timeout";
    LivenessTimeout = 2, "liveness_timeout";
    LossStorm = 3, "loss_storm";
    DecodeFailure = 4, "decode_failure";
    EncoderFailure = 5, "encoder_failure";
    NoVideo = 6, "no_video";
    ClosedByPeer = 7, "closed_by_peer";
    InternalError = 8, "internal_error";
    RateLimited = 9, "rate_limited";
    Disabled = 10, "disabled";
    SessionEnding = 11, "session_ending";
    RttTooHigh = 12, "rtt_too_high";
    Unsupported = 13, "unsupported";
    BindFailed = 14, "bind_failed";
    InvalidAnswer = 15, "invalid_answer";
    UserStopped = 16, "user_stopped";
    Superseded = 17, "superseded";
    AnswerTimeout = 18, "answer_timeout";
    InvalidOffer = 19, "invalid_offer";
    SocketError = 20, "socket_error";
    PathMtu = 21, "path_mtu";
    NoHello = 22, "no_hello";
    TargetRefused = 23, "target_refused";
    InputStalled = 24, "input_stalled";
    InputLimit = 25, "input_limit";
}

impl Reason {
    pub fn code(self) -> u8 {
        self as u8
    }
}

#[cfg(test)]
mod tests {
    use super::Reason;

    #[test]
    fn every_code_round_trips_and_unknown_codes_are_rejected() {
        for code in 0..=25u8 {
            let reason = Reason::from_code(code).expect("known code");
            assert_eq!(reason.code(), code);
            assert!(!reason.name().is_empty());
        }
        for code in 26..=255u8 {
            assert_eq!(Reason::from_code(code), None);
        }
        assert_eq!(Reason::NoHello.name(), "no_hello");
        assert_eq!(Reason::InputLimit.code(), 25);
    }
}
