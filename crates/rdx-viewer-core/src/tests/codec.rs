//! The codec of a session (docs/direct.md §3.3, §3.4), through the facade against the host
//! end in process: the attempt offers what the presenter decodes and the codec the user
//! asked for, the host chooses, and every frame and the statistics name its choice.

use super::host::{Host, HostOptions};
use super::{pair, wait_for, Root, Shell, Viewer};
use crate::facade::*;
use rdx_direct_media::CodecSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// The presenter decodes HEVC. A host that also encodes it runs the session in HEVC unless
/// the user asked for H.264; a host with H.264 alone runs it in H.264 whatever was asked.
#[test]
fn a_session_runs_in_the_codec_the_host_chose_from_the_presenters_and_the_users() {
    use VideoCodec::{Av1, Hevc, H264};
    let mac_host = CodecSet::of(&[H264, Hevc]);
    let all_host = CodecSet::of(&[H264, Hevc, Av1]);
    struct Case {
        encoders: CodecSet,
        wanted: Option<VideoCodec>,
        decoders: u32,
        codec: VideoCodec,
        expected_offer: (u16, u8),
    }
    let cases = [
        Case {
            encoders: mac_host,
            wanted: None,
            decoders: 3,
            codec: Hevc,
            expected_offer: (3, 0),
        },
        Case {
            encoders: mac_host,
            wanted: Some(H264),
            decoders: 3,
            codec: H264,
            expected_offer: (3, 1),
        },
        Case {
            encoders: CodecSet::H264_ONLY,
            wanted: Some(Hevc),
            decoders: 3,
            codec: H264,
            expected_offer: (3, 2),
        },
        Case {
            encoders: all_host,
            wanted: None,
            decoders: 7,
            codec: Av1,
            expected_offer: (7, 0),
        },
        Case {
            encoders: mac_host,
            wanted: Some(Av1),
            decoders: 7,
            codec: Hevc,
            expected_offer: (7, 3),
        },
    ];
    for case in cases {
        let options = HostOptions {
            encoders: case.encoders,
            ..HostOptions::default()
        };
        let host = Host::start(options);
        let viewer = join_asking(&host, case.wanted, case.decoders);
        viewer.seen.wait_for_state(SessionState::Presenting);
        wait_for("a report that names the codec", || {
            let reported = viewer.seen.stats.lock().unwrap();
            reported.last().is_some_and(|stats| stats.codec.is_some())
        });
        assert_eq!(
            viewer.session.stats().codec,
            Some(case.codec),
            "{:?}",
            case.wanted
        );
        let offered = host.seen.codec_offers.lock().unwrap().clone();
        assert!(!offered.is_empty());
        assert!(
            offered.iter().all(|actual| *actual == case.expected_offer),
            "{offered:?}, expected {:?}",
            case.expected_offer
        );
        let codecs = viewer.presenter.codecs.lock().unwrap().clone();
        assert!(!codecs.is_empty());
        let wire_id = u16::from(case.codec.id());
        assert!(codecs.iter().all(|codec| *codec == wire_id), "{codecs:?}");
        let validated = format!(
            "attempt 1 validated, path class wired, codec {}",
            case.codec.name()
        );
        let lines = viewer.lines().join("\n");
        assert!(lines.contains(&validated), "{lines}");
    }
}

/// A presenter that says it decodes a codec and fails every frame in it ends its attempt
/// `decode_failure`. The next attempt does not offer that codec, so a host that encodes another
/// runs it in the next best one, and the session presents rather than failing after three
/// attempts.
#[test]
fn a_codec_this_computer_cannot_decode_is_not_offered_again_in_the_session() {
    use VideoCodec::{Hevc, H264};
    struct Case {
        encoders: CodecSet,
        wanted: Option<VideoCodec>,
        decoders: u32,
        behaviour: u32,
        failing: VideoCodec,
        next: VideoCodec,
    }
    let cases = [Case {
        encoders: CodecSet::of(&[H264, Hevc]),
        wanted: None,
        decoders: 3,
        behaviour: super::FAILS_TO_DECODE_HEVC,
        failing: Hevc,
        next: H264,
    }];
    for case in cases {
        let options = HostOptions {
            encoders: case.encoders,
            ..HostOptions::default()
        };
        let host = Host::start(options);
        let viewer = join_asking(&host, case.wanted, case.decoders);
        viewer
            .presenter
            .behaviour
            .store(case.behaviour, Ordering::Release);
        let reason = AttemptReason::DecodeFailure;
        wait_for("the second attempt presenting", || {
            viewer.seen.states()
                == [
                    SessionState::Recovering { reason },
                    SessionState::Presenting,
                ]
        });
        wait_for("a report that names the next codec", || {
            let reported = viewer.seen.stats.lock().unwrap();
            reported
                .last()
                .is_some_and(|stats| stats.codec == Some(case.next))
        });
        let codecs = viewer.presenter.codecs.lock().unwrap().clone();
        let (failing, next) = (u16::from(case.failing.id()), u16::from(case.next.id()));
        let first_next = codecs.iter().position(|codec| *codec == next).unwrap();
        assert!(first_next > 0, "{codecs:?}");
        assert!(
            codecs[..first_next].iter().all(|codec| *codec == failing),
            "{codecs:?}"
        );
        assert!(
            codecs[first_next..].iter().all(|codec| *codec == next),
            "{codecs:?}"
        );
        let lines = viewer.lines().join("\n");
        let given_up = format!(
            "attempt 1: {} could not be decoded, so later attempts do not offer it",
            case.failing.name()
        );
        assert!(lines.contains(&given_up), "{lines}");
    }
}

/// Pairs with `host` and joins it asking for `codec`.
fn join_asking(host: &Host, codec: Option<VideoCodec>, decoders: u32) -> Viewer {
    let root = Root::new("viewer");
    pair(&root, host.route);
    let shell = Shell {
        root: root.0.to_str().unwrap().to_owned(),
        lines: Arc::default(),
        has_interface: AtomicBool::new(true),
        observation: None,
        clipboard: None,
        settings: None,
        is_metered: AtomicBool::new(false),
    };
    let options = StartOptions {
        codec,
        ..StartOptions::default()
    };
    Viewer::start_at_decoding(
        root,
        Target::lan(host.route.to_string()),
        shell,
        options,
        |_| {},
        decoders,
    )
}
