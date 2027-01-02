#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VideoCodec {
    H264 = 1,
    Hevc = 2,
    Av1 = 3,
    Hevc444 = 5,
}

impl VideoCodec {
    pub const ALL: [Self; 4] = [Self::H264, Self::Hevc, Self::Av1, Self::Hevc444];
    pub const BEST_FIRST: [Self; 3] = [Self::Av1, Self::Hevc, Self::H264];

    pub const fn id(self) -> u8 {
        self as u8
    }

    pub const fn from_id(id: u8) -> Option<Self> {
        match id {
            1 => Some(Self::H264),
            2 => Some(Self::Hevc),
            3 => Some(Self::Av1),
            5 => Some(Self::Hevc444),
            _ => None,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::H264 => "h264",
            Self::Hevc => "hevc",
            Self::Av1 => "av1",
            Self::Hevc444 => "hevc444",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum PathClass {
    Wired = 1,
    Wifi = 2,
    Tailscale = 3,
    Other = 4,
}

impl PathClass {
    pub fn code(self) -> u8 {
        self as u8
    }

    pub fn from_code(code: u8) -> Option<Self> {
        match code {
            1 => Some(Self::Wired),
            2 => Some(Self::Wifi),
            3 => Some(Self::Tailscale),
            4 => Some(Self::Other),
            _ => None,
        }
    }

    pub fn cost(self) -> u8 {
        match self {
            Self::Wired => 0,
            Self::Wifi => 10,
            Self::Tailscale | Self::Other => 50,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Wired => "wired",
            Self::Wifi => "wifi",
            Self::Tailscale => "tailscale",
            Self::Other => "other",
        }
    }
}

macro_rules! attempt_reasons {
    ($($name:ident = $code:literal, $text:literal;)*) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        #[repr(u8)]
        pub enum AttemptReason {
            $($name = $code,)*
        }

        impl AttemptReason {
            pub fn code(self) -> u8 {
                self as u8
            }

            pub fn from_code(code: u8) -> Option<Self> {
                match code {
                    $($code => Some(Self::$name),)*
                    _ => None,
                }
            }

            pub fn name(self) -> &'static str {
                match self {
                    $(Self::$name => $text,)*
                }
            }
        }
    };
}

attempt_reasons! {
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
