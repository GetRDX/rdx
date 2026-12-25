//! The maintenance exchange: which build a host runs, and a request that it update itself.
//!
//! It is asked of a host that lets this device in, exactly as a desktop session is: over
//! Tailscale the host judges the peer by its identity and grant before anything is read, and
//! over LAN the peer proves its saved pairing first. A peer that is refused hears the refusal
//! and nothing else, and nothing of a maintenance request is ever read from it.
//!
//! # The frozen rule
//!
//! Unlike every other admission frame, these frames do not change with the session protocol.
//! A computer of any later protocol must be able to ask a host of this one which build it
//! runs and to update it, and a host of a later protocol must answer a computer of this one.
//! So:
//!
//! - The request frame ([`Request`]) keeps its fields, and the host reads it whatever its
//!   `version` says. A later protocol adds operations as new [`Ask`] words, never fields.
//! - The answers ([`Answer`]) keep their fields and words. They are read whatever their
//!   `version` says, and a field a later host adds is ignored, so one may be added.
//! - A host's hello keeps `session`, `host_node`, `host_instance` and `client_node`, and its
//!   refusal `host_node` and `client_node`, within [`crate::admission`]'s frame limit. A
//!   maintenance request reads either whatever else it carries ([`Greeting`]).
//! - Over LAN the pairing proof, its answer and the ALPN `rdx-lan-maint/1` that carries them
//!   stay as they are, and every host accepts that ALPN.
//!
//! A host from before this exchange reads no such request and closes the connection before
//! it answers, which the asking side reads as [`BuildAnswer::Unsupported`] or
//! [`UpdateAnswer::Unsupported`].

use crate::{HostInstance, PeerIdentity};
use serde::{Deserialize, Serialize};

#[cfg(all(
    feature = "host-config",
    feature = "experimental-lan",
    any(target_os = "macos", target_os = "linux", target_os = "windows")
))]
pub mod saved;

/// What a maintenance request asks of a host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Ask {
    /// Which build it runs ([`BuildReport`]).
    Build,
    /// That it hand an update over to its installed CLI ([`UpdateAnswer`]).
    Update,
}

/// The one request frame of the exchange, which a host reads strictly. Frozen, but for one
/// field that a computer sends only to a host that reads it.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Request {
    Maintenance {
        /// The asking computer's session protocol. Nobody reads it: a host of any protocol
        /// answers this frame.
        version: u32,
        session: [u8; 32],
        host_node: PeerIdentity,
        host_instance: HostInstance,
        ask: Ask,
        /// 32 fresh bytes of the asking computer's own, which a host signs its answer over,
        /// as an admission acceptance over Tailscale. A host from before it reads the frame
        /// strictly and closes, so it goes only to a host whose key that computer pinned,
        /// which signed for it before and so reads it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        viewer_nonce: Option<[u8; 32]>,
    },
}

/// The answers of the exchange. Frozen: each is read whatever its `version` says, and fields
/// a later host adds are ignored.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum Answer {
    Build {
        /// The host's session protocol, for whoever reads the frame by eye. Not read.
        #[serde(default, skip_deserializing)]
        version: u32,
        session: [u8; 32],
        host_instance: HostInstance,
        build: BuildReport,
        /// The host's key and its signature over the answer, as in an admission acceptance
        /// over Tailscale, in answer to a request with a nonce. Both or neither.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_key: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_key_signature: Option<String>,
    },
    Update {
        #[serde(default, skip_deserializing)]
        version: u32,
        session: [u8; 32],
        host_instance: HostInstance,
        /// `started`, `up_to_date` or `refused`.
        answer: String,
        /// Why a host refused, one word ([`UpdateRefusal`]). Only with `refused`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        /// As in [`Self::Build`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_key: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_key_signature: Option<String>,
    },
    /// A host that let the peer in and does not answer this request: one whose hosting mode
    /// has no maintenance, such as a one-shot host.
    MaintenanceUnavailable {
        #[serde(default, skip_deserializing)]
        version: u32,
        session: [u8; 32],
        /// As in [`Self::Build`]: a viewer that pinned the host's key believes that the host
        /// has no maintenance only by that key.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_key: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_key_signature: Option<String>,
    },
}

/// What a maintenance request reads of a host's greeting: the hello of any protocol, or the
/// refusal in its place. Fields a later protocol adds are ignored. Frozen.
#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum Greeting {
    Hello {
        session: [u8; 32],
        host_node: PeerIdentity,
        host_instance: HostInstance,
        client_node: PeerIdentity,
    },
    Refused {
        host_node: PeerIdentity,
        client_node: PeerIdentity,
        /// The host's key and its signature over the refusal, where it holds a key.
        #[serde(default)]
        host_key: Option<String>,
        #[serde(default)]
        host_key_signature: Option<String>,
    },
}

/// The build a host runs, in its own words. Every field is the host's report of itself, and
/// the asking side shows it as that.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildReport {
    /// `release`, `development` or another channel name.
    pub channel: String,
    /// The package version it was built as.
    pub version: String,
    /// The commit a development build was made from, 7 to 40 lowercase hex digits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    /// When that commit was made, in Unix seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub committed: Option<u64>,
    /// Its operating system, as Rust names it (`macos`, `windows`, `linux`).
    pub platform: String,
    /// Its architecture, as Rust names it (`aarch64`, `x86_64`).
    pub architecture: String,
    pub session_protocol: u32,
    pub control_protocol: u32,
    pub media_abi: u32,
    /// How the last update this host was asked for ended, where it knows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_update: Option<LastUpdate>,
}

/// How the last update a host was asked for ended, or that it is under way, from the receipt
/// its updater left.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastUpdate {
    /// One word: this build's updater writes `started` as it begins, then `updated`,
    /// `up_to_date` or `failed`.
    pub outcome: String,
    /// Where a failed update stopped, one word: this build's updater writes `check` (the
    /// channel's newest build could not be read, the cause not told apart),
    /// `check_unreachable` (its manifest could not be fetched), `check_refused` (the manifest
    /// was refused), `install`, `stop` (the host still runs), `start` (no host runs), `restart` (the new
    /// build's host did not start, and the rdx installed before it runs), or, where nothing
    /// newer was installed, `stop_without_install` or `start_without_install`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<String>,
    /// When it ended, in Unix seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished: Option<u64>,
    /// When the host handed this update over, in Unix seconds of the host's clock. Every
    /// receipt of one update carries the same time, so an asking computer tells the update
    /// it asked for from an earlier one by it, without comparing two computers' clocks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested: Option<u64>,
}

/// The longest word a report or an answer carries.
const MAX_WORD: usize = 32;

/// Whether `value` is one word of the exchange: 1 to 32 of `a-z` and `_`.
pub(crate) fn is_word(value: &str) -> bool {
    (1..=MAX_WORD).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte == b'_')
}

/// Whether `value` is a platform or architecture name: 1 to 16 of `a-z`, `0-9` and `_`.
fn is_platform_name(value: &str) -> bool {
    (1..=16).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
}

impl BuildReport {
    /// Whether every field keeps the report's rules, so that none of it can drive the
    /// terminal or the line it is shown in. A report that breaks one is refused whole.
    pub fn is_carried(&self) -> bool {
        let is_channel = (1..=16).contains(&self.channel.len())
            && self.channel.bytes().all(|byte| byte.is_ascii_lowercase());
        let is_version = (1..=64).contains(&self.version.len())
            && self
                .version
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'+' | b'-'));
        let is_revision = self.revision.as_deref().is_none_or(|revision| {
            (7..=40).contains(&revision.len())
                && revision
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        });
        let is_last_update = self
            .last_update
            .as_ref()
            .is_none_or(|last| is_word(&last.outcome) && last.step.as_deref().is_none_or(is_word));
        is_channel
            && is_version
            && is_revision
            && is_platform_name(&self.platform)
            && is_platform_name(&self.architecture)
            && is_last_update
    }
}

/// What a host answered when asked which build it runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuildAnswer {
    Reported(Box<BuildReport>),
    /// The host does not answer this request: it is from before it, or its hosting mode has
    /// no maintenance.
    Unsupported,
}

/// Why a host did not start an update.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateRefusal {
    /// It runs elevated on Windows, where its updater would run elevated too.
    Elevated,
    /// It runs in the foreground of a terminal, which an update would end for good.
    Foreground,
    /// It knows no installed CLI to hand the update to.
    NoCli,
    /// An update is already running there.
    Running,
    /// It could not tell how it was started, so it could not be restarted the same way.
    UnknownStart,
    /// Its updater failed to start, or said nothing in time.
    Failed,
    /// A reason this build does not know.
    Other,
}

impl UpdateRefusal {
    const WORDS: [(Self, &'static str); 6] = [
        (Self::Elevated, "elevated"),
        (Self::Foreground, "foreground"),
        (Self::NoCli, "no_cli"),
        (Self::Running, "running"),
        (Self::UnknownStart, "unknown_start"),
        (Self::Failed, "failed"),
    ];

    /// Its word on the wire. [`Self::Other`] is never sent.
    pub fn word(self) -> &'static str {
        Self::WORDS
            .iter()
            .find(|(refusal, _)| *refusal == self)
            .map_or("other", |(_, word)| *word)
    }

    /// The refusal `word` names: a word this build does not know is [`Self::Other`].
    pub fn from_word(word: &str) -> Self {
        Self::WORDS
            .iter()
            .find(|(_, known)| *known == word)
            .map_or(Self::Other, |(refusal, _)| *refusal)
    }
}

/// What a host answered when asked to update.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateAnswer {
    /// Its updater started, and outlives the host it stops and starts again.
    Started,
    /// It runs the newest build there is.
    UpToDate,
    Refused(UpdateRefusal),
    /// The host does not answer this request: it is from before it, or its hosting mode has
    /// no maintenance.
    Unsupported,
}

const STARTED: &str = "started";
const UP_TO_DATE: &str = "up_to_date";
const REFUSED: &str = "refused";

/// The frame a host answers an update request with. [`UpdateAnswer::Unsupported`] is the
/// frame of a host that does not answer maintenance.
#[cfg(feature = "host")]
pub(crate) fn update_frame(
    session: [u8; 32],
    host_instance: HostInstance,
    answer: UpdateAnswer,
) -> Answer {
    let version = u32::from(rdx_protocol::SESSION_PROTOCOL);
    let (word, reason) = match answer {
        UpdateAnswer::Started => (STARTED, None),
        UpdateAnswer::UpToDate => (UP_TO_DATE, None),
        UpdateAnswer::Refused(refusal) => (REFUSED, Some(refusal.word().to_owned())),
        UpdateAnswer::Unsupported => {
            return Answer::MaintenanceUnavailable {
                version,
                session,
                host_key: None,
                host_key_signature: None,
            };
        }
    };
    Answer::Update {
        version,
        session,
        host_instance,
        answer: word.to_owned(),
        reason,
        host_key: None,
        host_key_signature: None,
    }
}

impl Answer {
    /// The key and signature an answer carries, which are then taken out of it. None of
    /// either for an answer that carries none.
    pub(crate) fn take_key(&mut self) -> (Option<String>, Option<String>) {
        match self {
            Self::Build {
                host_key,
                host_key_signature,
                ..
            }
            | Self::Update {
                host_key,
                host_key_signature,
                ..
            }
            | Self::MaintenanceUnavailable {
                host_key,
                host_key_signature,
                ..
            } => (host_key.take(), host_key_signature.take()),
        }
    }

    /// Signs the answer with `key` and `signature`.
    #[cfg(feature = "host")]
    pub(crate) fn signed(mut self, signed: (Option<String>, Option<String>)) -> Self {
        let (Self::Build {
            host_key,
            host_key_signature,
            ..
        }
        | Self::Update {
            host_key,
            host_key_signature,
            ..
        }
        | Self::MaintenanceUnavailable {
            host_key,
            host_key_signature,
            ..
        }) = &mut self;
        (*host_key, *host_key_signature) = signed;
        self
    }
}

/// What the asking side heard from a host it was let in by, once it asked.
#[derive(Debug)]
pub(crate) enum Heard {
    Answer(Box<Answer>),
    /// The host ended the connection cleanly before the first byte of an answer, which is
    /// what a host from before this exchange does when it is asked.
    Closed,
}

/// The build in `heard`, the answer to the build request of `session` at `instance`. A report
/// that breaks the report's rules is refused whole, so none of it is ever shown.
pub(crate) fn build_answer(
    instance: &HostInstance,
    session: [u8; 32],
    heard: Heard,
) -> Result<BuildAnswer, crate::Error> {
    let Heard::Answer(answer) = heard else {
        return Ok(BuildAnswer::Unsupported);
    };
    match *answer {
        Answer::Build {
            session: received,
            host_instance,
            build,
            ..
        } if received == session && host_instance == *instance && build.is_carried() => {
            Ok(BuildAnswer::Reported(Box::new(build)))
        }
        Answer::MaintenanceUnavailable {
            session: received, ..
        } if received == session => Ok(BuildAnswer::Unsupported),
        _ => Err(crate::Error::InvalidProtocol),
    }
}

/// The answer in `heard` to the update request of `session` at `instance`.
pub(crate) fn update_answer(
    instance: &HostInstance,
    session: [u8; 32],
    heard: Heard,
) -> Result<UpdateAnswer, crate::Error> {
    let Heard::Answer(heard) = heard else {
        return Ok(UpdateAnswer::Unsupported);
    };
    match *heard {
        Answer::Update {
            session: received,
            host_instance,
            answer,
            reason,
            ..
        } if received == session && host_instance == *instance => {
            match (answer.as_str(), reason.as_deref()) {
                (STARTED, None) => Ok(UpdateAnswer::Started),
                (UP_TO_DATE, None) => Ok(UpdateAnswer::UpToDate),
                (REFUSED, Some(reason)) if is_word(reason) => {
                    Ok(UpdateAnswer::Refused(UpdateRefusal::from_word(reason)))
                }
                _ => Err(crate::Error::InvalidProtocol),
            }
        }
        Answer::MaintenanceUnavailable {
            session: received, ..
        } if received == session => Ok(UpdateAnswer::Unsupported),
        _ => Err(crate::Error::InvalidProtocol),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn instance(digit: char) -> HostInstance {
        digit.to_string().repeat(64).parse().unwrap()
    }

    pub(crate) fn report() -> BuildReport {
        BuildReport {
            channel: "development".into(),
            version: "0.1.0".into(),
            revision: Some("0123456789ab".into()),
            committed: Some(1_700_000_000),
            platform: "macos".into(),
            architecture: "aarch64".into(),
            session_protocol: 4,
            control_protocol: 4,
            media_abi: 6,
            last_update: None,
        }
    }

    fn node(name: &str) -> PeerIdentity {
        PeerIdentity::Tailscale(crate::NodeId::try_from(name.to_owned()).unwrap())
    }

    /// A host and a computer of any two protocols read these frames, so what this build
    /// writes must never change.
    #[test]
    fn maintenance_frames_keep_their_exact_bytes() {
        let sevens = format!("[7{}]", ",7".repeat(31));
        let a = "a".repeat(64);
        let request = Request::Maintenance {
            version: 4,
            session: [7; 32],
            host_node: node("host-fixture"),
            host_instance: instance('a'),
            ask: Ask::Update,
            viewer_nonce: None,
        };
        assert_eq!(
            serde_json::to_string(&request).unwrap(),
            format!(
                r#"{{"kind":"maintenance","version":4,"session":{sevens},"host_node":"host-fixture","host_instance":"{a}","ask":"update"}}"#
            )
        );
        let build = Answer::Build {
            version: 4,
            session: [7; 32],
            host_instance: instance('a'),
            build: BuildReport {
                last_update: Some(LastUpdate {
                    outcome: "failed".into(),
                    step: Some("install".into()),
                    finished: Some(1_700_000_100),
                    requested: Some(1_700_000_050),
                }),
                ..report()
            },
            host_key: None,
            host_key_signature: None,
        };
        assert_eq!(
            serde_json::to_string(&build).unwrap(),
            format!(
                r#"{{"kind":"build","version":4,"session":{sevens},"host_instance":"{a}","build":{{"channel":"development","version":"0.1.0","revision":"0123456789ab","committed":1700000000,"platform":"macos","architecture":"aarch64","session_protocol":4,"control_protocol":4,"media_abi":6,"last_update":{{"outcome":"failed","step":"install","finished":1700000100,"requested":1700000050}}}}}}"#
            )
        );
        let frames = [
            (
                update_frame([7; 32], instance('a'), UpdateAnswer::Started),
                format!(
                    r#"{{"kind":"update","version":4,"session":{sevens},"host_instance":"{a}","answer":"started"}}"#
                ),
            ),
            (
                update_frame([7; 32], instance('a'), UpdateAnswer::UpToDate),
                format!(
                    r#"{{"kind":"update","version":4,"session":{sevens},"host_instance":"{a}","answer":"up_to_date"}}"#
                ),
            ),
            (
                update_frame(
                    [7; 32],
                    instance('a'),
                    UpdateAnswer::Refused(UpdateRefusal::NoCli),
                ),
                format!(
                    r#"{{"kind":"update","version":4,"session":{sevens},"host_instance":"{a}","answer":"refused","reason":"no_cli"}}"#
                ),
            ),
            (
                update_frame([7; 32], instance('a'), UpdateAnswer::Unsupported),
                format!(r#"{{"kind":"maintenance_unavailable","version":4,"session":{sevens}}}"#),
            ),
        ];
        for (frame, bytes) in frames {
            assert_eq!(serde_json::to_string(&frame).unwrap(), bytes);
        }
    }

    /// Every refusal this build sends has its own word, and reads back as itself. A word of a
    /// later host is a refusal all the same.
    #[test]
    fn refusal_words_read_back_and_an_unknown_one_is_still_a_refusal() {
        for (refusal, _) in UpdateRefusal::WORDS {
            assert_eq!(UpdateRefusal::from_word(refusal.word()), refusal);
        }
        assert_eq!(UpdateRefusal::from_word("disk_full"), UpdateRefusal::Other);
    }

    fn heard(frame: serde_json::Value) -> Heard {
        Heard::Answer(Box::new(serde_json::from_value(frame).unwrap()))
    }

    fn build_frame() -> serde_json::Value {
        serde_json::json!({
            "kind": "build", "version": 4, "session": vec![7; 32], "host_instance": "a".repeat(64),
            "build": serde_json::to_value(report()).unwrap(),
        })
    }

    /// A host of a later protocol answers with another version and fields of its own, and is
    /// read all the same. An answer to another session or instance is not.
    #[test]
    fn a_build_report_of_any_version_is_read_and_one_for_another_request_is_not() {
        let read = |frame| build_answer(&instance('a'), [7; 32], heard(frame));
        assert_eq!(
            read(build_frame()),
            Ok(BuildAnswer::Reported(Box::new(report())))
        );
        let mut later = build_frame();
        later["version"] = serde_json::json!(9);
        later["uptime"] = serde_json::json!(5);
        later["build"]["features"] = serde_json::json!(["x"]);
        assert_eq!(read(later), Ok(BuildAnswer::Reported(Box::new(report()))));
        for (field, value) in [
            ("session", serde_json::json!(vec![8; 32])),
            ("host_instance", serde_json::json!("b".repeat(64))),
        ] {
            let mut other = build_frame();
            other[field] = value;
            assert_eq!(read(other), Err(crate::Error::InvalidProtocol), "{field}");
        }
        let unavailable = serde_json::json!({
            "kind": "maintenance_unavailable", "version": 7, "session": vec![7; 32],
        });
        assert_eq!(read(unavailable), Ok(BuildAnswer::Unsupported));
        let update = serde_json::json!({
            "kind": "update", "session": vec![7; 32], "host_instance": "a".repeat(64),
            "answer": "started",
        });
        assert_eq!(read(update), Err(crate::Error::InvalidProtocol));
        let closed = build_answer(&instance('a'), [7; 32], Heard::Closed);
        assert_eq!(closed, Ok(BuildAnswer::Unsupported));
    }

    /// A report is the host's word about itself, shown as that. One with a field that could
    /// drive the terminal it is printed in is refused whole.
    #[test]
    fn a_report_outside_the_rules_is_refused_whole() {
        assert!(report().is_carried());
        let without_revision = BuildReport {
            revision: None,
            committed: None,
            ..report()
        };
        assert!(without_revision.is_carried());
        let broken = [
            BuildReport {
                channel: "dev\u{1b}[2J".into(),
                ..report()
            },
            BuildReport {
                channel: String::new(),
                ..report()
            },
            BuildReport {
                version: "1.0 beta".into(),
                ..report()
            },
            BuildReport {
                revision: Some("0123ABCDEF".into()),
                ..report()
            },
            BuildReport {
                revision: Some("0123".into()),
                ..report()
            },
            BuildReport {
                platform: "Mac OS".into(),
                ..report()
            },
            BuildReport {
                architecture: "x".repeat(17),
                ..report()
            },
            BuildReport {
                last_update: Some(LastUpdate {
                    outcome: "failed\n".into(),
                    step: None,
                    finished: None,
                    requested: None,
                }),
                ..report()
            },
            BuildReport {
                last_update: Some(LastUpdate {
                    outcome: "failed".into(),
                    step: Some("x".repeat(33)),
                    finished: None,
                    requested: None,
                }),
                ..report()
            },
        ];
        for report in broken {
            assert!(!report.is_carried(), "{report:?}");
            let mut frame = build_frame();
            frame["build"] = serde_json::to_value(&report).unwrap();
            let read = build_answer(&instance('a'), [7; 32], heard(frame));
            assert_eq!(read, Err(crate::Error::InvalidProtocol), "{report:?}");
        }
    }

    fn update(answer: &str, reason: Option<&str>) -> serde_json::Value {
        let mut frame = serde_json::json!({
            "kind": "update", "version": 5, "session": vec![7; 32], "host_instance": "a".repeat(64),
            "answer": answer,
        });
        if let Some(reason) = reason {
            frame["reason"] = reason.into();
        }
        frame
    }

    /// The words of an update answer are fixed, and its reasons may grow: a reason this build
    /// does not know is a refusal still. A reason with any other answer, or a refusal without
    /// one, is no answer of the exchange.
    #[test]
    fn an_update_answer_is_read_by_its_fixed_words() {
        let read = |frame| update_answer(&instance('a'), [7; 32], heard(frame));
        let refused = |refusal| Ok(UpdateAnswer::Refused(refusal));
        assert_eq!(read(update("started", None)), Ok(UpdateAnswer::Started));
        assert_eq!(read(update("up_to_date", None)), Ok(UpdateAnswer::UpToDate));
        assert_eq!(
            read(update("refused", Some("elevated"))),
            refused(UpdateRefusal::Elevated)
        );
        assert_eq!(
            read(update("refused", Some("disk_full"))),
            refused(UpdateRefusal::Other)
        );
        for (answer, reason) in [
            ("refused", None),
            ("refused", Some("Bell\u{7}")),
            ("started", Some("running")),
            ("scheduled", None),
        ] {
            let frame = update(answer, reason);
            assert_eq!(read(frame), Err(crate::Error::InvalidProtocol), "{answer}");
        }
        let mut other = update("started", None);
        other["session"] = serde_json::json!(vec![8; 32]);
        assert_eq!(read(other), Err(crate::Error::InvalidProtocol));
        let closed = update_answer(&instance('a'), [7; 32], Heard::Closed);
        assert_eq!(closed, Ok(UpdateAnswer::Unsupported));
    }

    /// A host reads the request strictly: whatever its version, but with no field it does not
    /// know and no operation it does not have.
    #[test]
    fn a_host_reads_the_request_of_any_version_and_no_other_shape() {
        let frame = || {
            serde_json::json!({
                "kind": "maintenance", "version": 4, "session": vec![7; 32],
                "host_node": "host-fixture", "host_instance": "a".repeat(64), "ask": "build",
            })
        };
        let read = |frame: serde_json::Value| serde_json::from_value::<Request>(frame);
        let mut later = frame();
        later["version"] = serde_json::json!(200_000);
        let Ok(Request::Maintenance { ask, .. }) = read(later) else {
            panic!("a request of a later version was not read");
        };
        assert_eq!(ask, Ask::Build);
        let mut extra = frame();
        extra["force"] = true.into();
        assert!(read(extra).is_err());
        let mut unknown = frame();
        unknown["ask"] = "logs".into();
        assert!(read(unknown).is_err());
    }

    /// A maintenance request reads a hello or a refusal of a later protocol, whose version
    /// and fields it does not know.
    #[test]
    fn a_greeting_of_a_later_protocol_is_read() {
        let hello = serde_json::json!({
            "kind": "hello", "version": 9, "session": vec![7; 32], "host_node": "host-fixture",
            "host_instance": "a".repeat(64), "client_node": "client-fixture", "extra": 1,
        });
        let Ok(Greeting::Hello { host_instance, .. }) = serde_json::from_value(hello) else {
            panic!("a later hello was not read");
        };
        assert_eq!(host_instance, instance('a'));
        let refused = serde_json::json!({
            "kind": "refused", "version": 9, "host_node": "host-fixture",
            "client_node": "client-fixture", "reason": "none",
        });
        assert!(matches!(
            serde_json::from_value(refused),
            Ok(Greeting::Refused { .. })
        ));
        let other = serde_json::json!({"kind": "status", "session": vec![7; 32]});
        assert!(serde_json::from_value::<Greeting>(other).is_err());
    }
}
