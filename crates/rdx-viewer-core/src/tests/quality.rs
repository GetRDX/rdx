//! The quality controls against a host end in process: what goes out to a host with and
//! without `quality`, what its QUALITY_STATE does, how fast requests go, what is saved for
//! each host, and the notice.

use super::host::{Command, Host, HostOptions};
use super::{pair, wait_for, wait_for_within, Root, Shell, Viewer, PATIENCE};
use crate::facade::*;
use crate::frame_sink::RDX_FRAME_FILTER_SHARP;
use rdx_devices::quality::{self as file, host_key, HostKey, Identity};
use rdx_direct_media::{NOTICE_GRACE, NOTICE_HOLD};
use rdx_input::quality::{encode_state, Change, Condition, Reason, Request, SoundPoint, State};
use rdx_input::viewport::Viewport;
use rdx_session::lan::pairings::{pairings_under, PairingRole};
use rdx_session::FEATURE_QUALITY;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// A host of this step: it honours `quality` beside what every host honours.
pub(super) fn quality_host() -> Host {
    let mut options = HostOptions::default();
    options.features.push(FEATURE_QUALITY);
    Host::start(options)
}

/// A QUALITY_STATE as a host of this step sends one, for the request of `serial`.
pub(super) fn a_state(serial: u16) -> State {
    State {
        manual: true,
        size_clamped: false,
        fps_clamped: true,
        bitrate_clamped: false,
        size_change_pending: false,
        sound: None,
        serial,
        native_width: 2560,
        native_height: 1600,
        capture_width: 1280,
        capture_height: 800,
        fps_cap: 60,
        max_qp: 36,
        target_bitrate_kbps: 12_000,
        ceiling_kbps: 40_000,
        fec_percent: 10,
        condition: Condition::BandwidthLimited,
        last_change: Change::SizeDown,
        last_reason: Reason::Requested,
        last_change_age_ms: 1500,
        floor_long_edge: 960,
        fps_bound: 120,
        live_size: true,
        live_max_qp: true,
        live_fps: true,
    }
}

pub(super) fn state_message(state: State) -> Vec<u8> {
    encode_state(state).unwrap().to_vec()
}

fn half_manual() -> QualitySettings {
    QualitySettings {
        mode: QualityMode::Manual,
        scale_permille: 500,
        priority: 0,
        ..QualitySettings::default()
    }
}

/// A shell on the pairing store at `store` that keeps its settings in `settings`.
fn shell(store: &Root, settings: Option<&Root>) -> Shell {
    Shell {
        root: store.0.to_str().unwrap().to_owned(),
        lines: Arc::default(),
        has_interface: AtomicBool::new(true),
        observation: None,
        clipboard: None,
        settings: settings.map(|root| root.0.to_str().unwrap().to_owned()),
        is_metered: AtomicBool::new(false),
    }
}

/// Joins `host` from a store paired with it, with `options` and the settings folder.
fn join(host: &Host, options: StartOptions, settings: Option<&Root>) -> Viewer {
    let store = Root::new("viewer");
    pair(&store, host.route);
    let shell = shell(&store, settings);
    Viewer::start_with(store, host, shell, options, |_| {})
}

/// The newest request the host was sent.
fn last_request(host: &Host) -> Option<Request> {
    host.seen
        .quality_requests()
        .last()
        .map(|(_, request)| *request)
}

/// The key `rdx quality` finds the host by: from the pinned key of the store's one pairing
/// with a host, as it reads saved pairings.
fn key_of_the_paired_host(store: &str) -> HostKey {
    let pairings = pairings_under(std::path::Path::new(store)).unwrap();
    let host = pairings
        .iter()
        .find(|pairing| pairing.role() == PairingRole::Viewer)
        .unwrap();
    let pinned: &[u8; 44] = host.peer_key().try_into().unwrap();
    host_key(Identity::LanKey(pinned))
}

/// The display refresh rate in the newest receive report the host was sent.
fn reported_refresh(host: &Host) -> Option<u8> {
    last_request(host)?
        .report
        .map(|report| report.display_refresh_hz)
}

/// The presenter knows the display's refresh rate and the core does not: what it reports,
/// first and again when its window moves to another display, is what the host's display cap
/// is chosen from. A rate beyond a byte is the byte's largest, and unknown stays 0.
#[test]
fn the_refresh_rate_the_presenter_reports_is_in_the_receive_report_to_the_host() {
    let host = quality_host();
    let viewer = join(&host, StartOptions::default(), None);
    wait_for("a receive report", || reported_refresh(&host).is_some());
    assert_eq!(reported_refresh(&host), Some(0), "unknown until it is said");

    for (reported, expected) in [(120, 120), (60, 60), (1000, 255), (0, 0), (144, 144)] {
        viewer.presenter.report_display_refresh(reported);
        wait_for("the refresh rate at the host", || {
            reported_refresh(&host) == Some(expected)
        });
    }
}

/// A presenter that is gone knows no display: the next one, or none, starts from unknown.
#[test]
fn a_detached_presenters_refresh_rate_is_not_reported_on() {
    let host = quality_host();
    let viewer = join(&host, StartOptions::default(), None);
    viewer.presenter.report_display_refresh(120);
    wait_for("the refresh rate at the host", || {
        reported_refresh(&host) == Some(120)
    });
    // SAFETY: the viewer's own handle, detached again, harmlessly, when the viewer drops.
    unsafe { crate::frame_sink::rdx_viewer_session_detach_frame_sink(viewer.handle) };
    wait_for("unknown again at the host", || {
        reported_refresh(&host) == Some(0)
    });
}

/// "Unsupported host": a host that did not answer with `quality` is sent nothing of it, the
/// status says so, the filter still applies in the viewer and the session goes on.
#[test]
fn a_host_without_quality_is_sent_no_request_and_the_session_goes_on() {
    let host = Host::start(HostOptions::default());
    let sharp = QualitySettings {
        filter: QualityFilter::Sharp,
        ..half_manual()
    };
    let options = StartOptions {
        quality: Some(sharp),
        ..StartOptions::default()
    };
    let viewer = join(&host, options, None);
    viewer.seen.wait_for_state(SessionState::Presenting);
    wait_for("the status", || {
        viewer.session.quality().availability == QualityAvailability::HostUnsupported
    });
    wait_for("the filter at the presenter", || {
        viewer
            .presenter
            .filters
            .lock()
            .unwrap()
            .contains(&RDX_FRAME_FILTER_SHARP)
    });
    assert!(viewer
        .seen
        .quality()
        .iter()
        .any(|status| status.availability == QualityAvailability::HostUnsupported));

    // A change after the host answered: a request would go at once, and the size behind it
    // only once it stood for 250 ms.
    assert_eq!(
        viewer.session.set_quality(QualitySettings::default()),
        Ok(())
    );
    viewer.session.viewport(1024, 640);
    let size = Viewport::Pixels {
        width: 1024,
        height: 640,
    };
    wait_for("the size at the host", || {
        host.seen.viewports().contains(&size)
    });
    assert_eq!(host.seen.quality_requests(), []);
    assert_eq!(viewer.session.state(), SessionState::Presenting);
    assert!(!viewer.session.quality().pending, "nothing was asked of it");
}

/// A host with `quality` is sent the settings at once, with a serial a state can echo, and
/// its state reaches the status and the numbers.
#[test]
fn a_host_with_quality_gets_the_settings_and_its_state_reaches_the_shell() {
    let host = quality_host();
    let options = StartOptions {
        quality: Some(half_manual()),
        ..StartOptions::default()
    };
    let viewer = join(&host, options, None);
    wait_for("a request", || last_request(&host).is_some());
    let request = last_request(&host).unwrap();
    assert_ne!(request.serial, 0, "0 is a state's before any request");
    assert!(request.manual);
    assert_eq!((request.scale_permille, request.priority), (500, 0));
    assert!(viewer.session.quality().pending, "not yet applied");

    host.send(Command::Control(state_message(a_state(request.serial))));
    wait_for("the state in the status", || {
        viewer
            .seen
            .quality()
            .last()
            .is_some_and(|status| status.capture_width == Some(1280) && !status.pending)
    });
    let status = viewer.session.quality();
    assert_eq!(status.availability, QualityAvailability::Available);
    assert_eq!(status.requested, half_manual());
    assert_eq!(status.condition, Some(QualityCondition::BandwidthLimited));
    assert_eq!(status.last_reason, Some(QualityReason::Requested));
    assert!(status.clamped.fps);
    wait_for("the state in the numbers", || {
        let stats = viewer.session.stats();
        stats.host_capture_width == Some(1280) && stats.quality_last_change_age_ms.is_some()
    });
    let stats = viewer.session.stats();
    assert_eq!(stats.host_target_bitrate_bps, Some(12_000_000));
    assert_eq!(
        (stats.host_fps_cap, stats.host_max_qp),
        (Some(60), Some(36))
    );
    assert_eq!(stats.quality_last_change, Some(QualityChange::SizeDown));
    assert!(stats.quality_last_change_age_ms >= Some(1500));
}

/// A QUALITY_STATE this viewer cannot read is the host breaking the protocol.
#[test]
fn a_quality_state_the_viewer_cannot_read_fails_the_session() {
    let host = quality_host();
    let viewer = join(&host, StartOptions::default(), None);
    viewer.seen.wait_for_state(SessionState::Presenting);
    let mut short = state_message(a_state(0));
    short.pop();
    host.send(Command::Control(short));
    viewer.seen.wait_for_state(SessionState::Failed {
        reason: FailReason::Protocol,
    });
}

/// "Sender rate": a hundred changes in a second go out at most every 250 ms, and the last
/// of them always does. The bound is on the viewer's own sends, which arrive no closer
/// together than they went: N requests of changed settings span at least N - 1 intervals.
#[test]
fn a_hundred_changes_in_a_second_go_out_as_few_requests_and_the_last_one_arrives() {
    let host = quality_host();
    let viewer = join(&host, StartOptions::default(), None);
    wait_for("the first request", || last_request(&host).is_some());
    let first = last_request(&host).unwrap().serial;
    let started = std::time::Instant::now();
    for step in 0..100u8 {
        let settings = QualitySettings {
            max_fps: 5 + step,
            ..QualitySettings::default()
        };
        viewer.session.set_quality(settings).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let last = QualitySettings {
        max_fps: 104,
        ..QualitySettings::default()
    };
    wait_for("the last value", || {
        last_request(&host).is_some_and(|request| request.max_fps == 104)
    });
    let requests = host.seen.quality_requests();
    let arrived_at = requests
        .iter()
        .find(|(_, request)| request.max_fps == 104)
        .unwrap()
        .0;
    let changed: Vec<_> = requests
        .iter()
        .filter(|(at, request)| *at <= arrived_at && request.serial != first)
        .collect();
    let span = arrived_at.duration_since(started).as_millis();
    let allowed = span / 250 + 1;
    assert!(
        (changed.len() as u128) <= allowed,
        "{} requests in {span} ms",
        changed.len()
    );
    assert_eq!(viewer.session.quality().requested, last);
}

/// "Persistence", the core's half: each host's settings are saved under its own key, the
/// key `rdx quality` finds it by, and come back for it alone; the file holds no name and no
/// address.
#[test]
fn each_hosts_settings_are_saved_under_its_key_and_come_back_for_it_alone() {
    let settings = Root::new("settings");
    let host_a = quality_host();
    let store_a = Root::new("viewer");
    pair(&store_a, host_a.route);
    let key_a = key_of_the_paired_host(store_a.0.to_str().unwrap());
    let flags = StartOptions {
        quality: Some(half_manual()),
        ..StartOptions::default()
    };
    let first = Viewer::start_with(
        Root::new("viewer-unused"),
        &host_a,
        shell(&store_a, Some(&settings)),
        flags,
        |_| {},
    );
    let saved = |key: &HostKey| file::load(&settings.0).get(key).copied();
    wait_for("the flags saved for the host", || saved(&key_a).is_some());
    assert_eq!(saved(&key_a).unwrap().settings.scale_permille, 500);
    first.session.close();
    first.seen.wait_for_state(SessionState::Ended {
        reason: EndedReason::Closed,
    });

    // The same host again, without flags: what was saved for it.
    let again = Viewer::start_with(
        Root::new("viewer-unused"),
        &host_a,
        shell(&store_a, Some(&settings)),
        StartOptions::default(),
        |_| {},
    );
    wait_for("the saved settings", || {
        viewer_requests(&again) == half_manual()
    });
    wait_for("them at the host", || {
        last_request(&host_a).is_some_and(|request| request.scale_permille == 500)
    });
    drop(again);
    drop(first);
    drop(host_a);

    // Another host: the defaults, and a change of its own saved beside the first's.
    let host_b = quality_host();
    let other = join(&host_b, StartOptions::default(), Some(&settings));
    wait_for("a request", || last_request(&host_b).is_some());
    assert_eq!(last_request(&host_b).unwrap().scale_permille, 1000);
    assert_eq!(viewer_requests(&other), QualitySettings::default());
    let capped = QualitySettings {
        max_fps: 30,
        ..QualitySettings::default()
    };
    other.session.set_quality(capped).unwrap();
    let held = || file::load(&settings.0);
    wait_for("the second host saved", || held().hosts.len() == 2);
    let file = held();
    assert_eq!(file.get(&key_a).unwrap().settings.scale_permille, 500);
    let key_b = file
        .hosts
        .iter()
        .find(|entry| entry.key != key_a)
        .unwrap()
        .key;
    assert_eq!(file.get(&key_b).unwrap().settings.max_fps, 30);

    let text = std::fs::read_to_string(settings.0.join(file::FILE_NAME)).unwrap();
    for named in ["viewer", "127.0.0.1", "::1", "localhost"] {
        assert!(!text.contains(named), "{named} in the file");
    }
}

fn viewer_requests(viewer: &Viewer) -> QualitySettings {
    viewer.session.quality().requested
}

/// An entry that cannot be read is the defaults and is not rewritten; a file that cannot
/// be read is left as it is, and the session goes on with its flags.
#[test]
fn an_unreadable_entry_or_file_gives_the_defaults_and_is_left_alone() {
    let settings = Root::new("settings");
    let host = quality_host();
    let store = Root::new("viewer");
    pair(&store, host.route);
    let key = key_of_the_paired_host(store.0.to_str().unwrap()).to_hex();
    let path = settings.0.join(file::FILE_NAME);
    let entry = format!(
        r#"{{"schema_version":1,"hosts":[{{"key":"{key}","mode":"manual","scale_permille":5000,"priority":1,"max_fps":0,"max_bitrate_kbps":0,"reduce_audio":false,"filter":"auto","notices_off":false}}]}}"#
    );
    std::fs::write(&path, &entry).unwrap();
    let viewer = Viewer::start_with(
        Root::new("viewer-unused"),
        &host,
        shell(&store, Some(&settings)),
        StartOptions::default(),
        |_| {},
    );
    wait_for("a request", || last_request(&host).is_some());
    assert_eq!(viewer_requests(&viewer), QualitySettings::default());
    assert_eq!(last_request(&host).unwrap().scale_permille, 1000);
    viewer.session.close();
    viewer.seen.wait_for_state(SessionState::Ended {
        reason: EndedReason::Closed,
    });
    assert_eq!(std::fs::read_to_string(&path).unwrap(), entry);
    drop(viewer);

    let garbled = "{\"schema_version\":1,";
    std::fs::write(&path, garbled).unwrap();
    let options = StartOptions {
        quality: Some(half_manual()),
        ..StartOptions::default()
    };
    let viewer = Viewer::start_with(
        Root::new("viewer-unused"),
        &host,
        shell(&store, Some(&settings)),
        options,
        |_| {},
    );
    let refused = "the quality settings file cannot be read: nothing is saved to it";
    wait_for("the refused save", || {
        viewer.lines().iter().any(|line| line.ends_with(refused))
    });
    assert_eq!(viewer_requests(&viewer), half_manual());
    viewer
        .session
        .set_quality(QualitySettings::default())
        .unwrap();
    viewer.session.close();
    viewer.seen.wait_for_state(SessionState::Ended {
        reason: EndedReason::Closed,
    });
    assert_eq!(std::fs::read_to_string(&path).unwrap(), garbled);
    let said = viewer
        .lines()
        .iter()
        .filter(|line| line.ends_with(refused))
        .count();
    assert_eq!(said, 1, "said once, and not tried again");
}

/// Issue #166: the bitrate ceiling the person saved in the viewer's settings for the network
/// a session is on (`rdx viewer bitrate-ceiling`, the app's Settings window) is what it asks
/// its host for, and the lower of it and a limit saved for one host is asked of that host.
/// A session on the local network asks the local ceiling, and the cellular one from the moment
/// the platform says the network is metered. The ceiling is never written into the host's
/// entry, and a session started with quality flags (the hand form's `--quality`) asks what
/// its flags say, not the ceiling.
#[test]
fn the_saved_ceiling_of_the_network_is_asked_for_and_the_lower_of_it_and_a_hosts_limit_holds() {
    let settings = Root::new("settings");
    let host = quality_host();
    let store = Root::new("viewer");
    pair(&store, host.route);
    let key = key_of_the_paired_host(store.0.to_str().unwrap());
    let save_ceilings = |local: u32, cellular: u32| {
        let text = format!(
            r#"{{"schema_version":1,"cursor_mode":"local","modifier_swap":true,"system_shortcuts":true,"media_inside_tailscale":false,"show_statistics":false,"window_width":1280,"window_height":800,"pill_anchor":5000,"bitrate_ceiling_local_kbps":{local},"bitrate_ceiling_remote_kbps":3000,"bitrate_ceiling_cellular_kbps":{cellular}}}"#
        );
        std::fs::write(settings.0.join(rdx_devices::settings::FILE_NAME), text).unwrap();
    };
    let save_host_limit = |kbps: u32| {
        let text = format!(
            r#"{{"schema_version":1,"hosts":[{{"key":"{}","mode":"auto","scale_permille":1000,"priority":2,"max_fps":0,"max_bitrate_kbps":{kbps},"reduce_audio":true,"filter":"auto","notices_off":false}}]}}"#,
            key.to_hex()
        );
        std::fs::write(settings.0.join(file::FILE_NAME), text).unwrap();
    };
    let asks = |kbps: u32| {
        wait_for("the bitrate asked for", || {
            last_request(&host).is_some_and(|request| request.max_bitrate_kbps == kbps)
        });
    };
    let session = |options: StartOptions, asked: u32| {
        let viewer = Viewer::start_with(
            Root::new("viewer-unused"),
            &host,
            shell(&store, Some(&settings)),
            options,
            |_| {},
        );
        asks(asked);
        viewer
    };
    let close = |viewer: Viewer| {
        viewer.session.close();
        viewer.seen.wait_for_state(SessionState::Ended {
            reason: EndedReason::Closed,
        });
    };

    save_ceilings(800_000, 6_000);
    let viewer = session(StartOptions::default(), 800_000);
    assert_eq!(
        viewer_requests(&viewer).max_bitrate_kbps,
        0,
        "the host's own"
    );
    viewer.shell.is_metered.store(true, Ordering::Release);
    asks(6_000);
    viewer.shell.is_metered.store(false, Ordering::Release);
    asks(800_000);
    close(viewer);

    save_host_limit(8_000);
    close(session(StartOptions::default(), 8_000));

    save_ceilings(10_000, 0);
    save_host_limit(16_000);
    let viewer = session(StartOptions::default(), 10_000);
    viewer.shell.is_metered.store(true, Ordering::Release);
    asks(16_000);
    let requested = viewer_requests(&viewer);
    assert_eq!(requested.max_bitrate_kbps, 16_000, "the host's, as saved");
    viewer
        .session
        .set_quality(QualitySettings {
            max_fps: 30,
            ..requested
        })
        .unwrap();
    wait_for("the change saved", || {
        file::load(&settings.0)
            .get(&key)
            .is_some_and(|entry| entry.settings.max_fps == 30)
    });
    let saved = file::load(&settings.0).get(&key).copied().unwrap();
    assert_eq!(
        saved.settings.max_bitrate_kbps, 16_000,
        "the host's, not the ceiling"
    );
    close(viewer);

    let flagged = StartOptions {
        quality: Some(QualitySettings::default()),
        forget_quality: true,
        ..StartOptions::default()
    };
    close(session(flagged, 0));
}

/// The frame-rate cap the person saved in the viewer's settings (`rdx viewer frame-rate`,
/// the app's settings) is the most frames a second a session asks every host for, and the
/// lower of it and a rate saved for one host is asked of that host. The cap is never written
/// into the host's entry, and a session started with quality flags asks what its flags say.
#[test]
fn the_saved_frame_rate_cap_is_asked_for_and_the_lower_of_it_and_a_hosts_rate_holds() {
    let settings = Root::new("settings");
    let host = quality_host();
    let store = Root::new("viewer");
    pair(&store, host.route);
    let key = key_of_the_paired_host(store.0.to_str().unwrap());
    let save_cap = |cap: u8| {
        let text = format!(
            r#"{{"schema_version":1,"cursor_mode":"local","modifier_swap":true,"system_shortcuts":true,"media_inside_tailscale":false,"show_statistics":false,"window_width":1280,"window_height":800,"frame_rate_cap":{cap}}}"#
        );
        std::fs::write(settings.0.join(rdx_devices::settings::FILE_NAME), text).unwrap();
    };
    let save_host_rate = |fps: u8| {
        let text = format!(
            r#"{{"schema_version":1,"hosts":[{{"key":"{}","mode":"auto","scale_permille":1000,"priority":2,"max_fps":{fps},"max_bitrate_kbps":0,"reduce_audio":true,"filter":"auto","notices_off":false}}]}}"#,
            key.to_hex()
        );
        std::fs::write(settings.0.join(file::FILE_NAME), text).unwrap();
    };
    let session = |options: StartOptions, asked: u8| {
        let viewer = Viewer::start_with(
            Root::new("viewer-unused"),
            &host,
            shell(&store, Some(&settings)),
            options,
            |_| {},
        );
        wait_for("the frame rate asked for", || {
            last_request(&host).is_some_and(|request| request.max_fps == asked)
        });
        let requested = viewer_requests(&viewer);
        viewer.session.close();
        viewer.seen.wait_for_state(SessionState::Ended {
            reason: EndedReason::Closed,
        });
        requested
    };

    save_cap(60);
    assert_eq!(
        session(StartOptions::default(), 60).max_fps,
        0,
        "the host's own"
    );
    save_host_rate(30);
    session(StartOptions::default(), 30);
    save_host_rate(120);
    session(StartOptions::default(), 60);
    assert_eq!(
        file::load(&settings.0).get(&key).unwrap().settings.max_fps,
        120,
        "the host's, not the cap"
    );
    let flagged = StartOptions {
        quality: Some(QualitySettings::default()),
        forget_quality: true,
        ..StartOptions::default()
    };
    session(flagged, 0);
}

/// The notice: a condition with harm, past the grace after the first frame, reaches the
/// shell; "Don't show again for this host" withdraws it and is saved for the host, also for
/// a session that remembers no settings.
#[test]
fn a_notice_is_shown_and_a_dismissal_for_the_host_is_saved() {
    let settings = Root::new("settings");
    let host = quality_host();
    let store = Root::new("viewer");
    pair(&store, host.route);
    let key = key_of_the_paired_host(store.0.to_str().unwrap());
    let options = StartOptions {
        quality: Some(half_manual()),
        forget_quality: true,
        ..StartOptions::default()
    };
    let viewer = Viewer::start_with(
        Root::new("viewer-unused"),
        &host,
        shell(&store, Some(&settings)),
        options,
        |_| {},
    );
    viewer.seen.wait_for_state(SessionState::Presenting);
    let paused = State {
        sound: Some(SoundPoint::Paused),
        ..a_state(1)
    };
    host.send(Command::Control(state_message(paused)));
    let shown = QualityNotice {
        reason: QualityCondition::BandwidthLimited,
        action: NoticeAction::SwitchToAuto,
    };
    // No notice comes before the grace and the hold have run out, and those are measured on
    // the one-second sample ticks.
    let before_a_notice = Duration::from_micros(u64::try_from(NOTICE_GRACE + NOTICE_HOLD).unwrap());
    wait_for_within(PATIENCE + before_a_notice, "the notice", || {
        viewer.seen.notices() == [Some(shown)]
    });
    viewer.session.dismiss_notice(NoticeScope::Host);
    wait_for("it withdrawn", || {
        viewer.seen.notices() == [Some(shown), None]
    });
    let saved = || file::load(&settings.0).get(&key).copied();
    wait_for("the dismissal saved", || saved().is_some());
    let entry = saved().unwrap();
    assert!(entry.notices_off);
    assert_eq!(
        entry.settings.scale_permille, 1000,
        "the flags are not remembered"
    );
}

/// "New stats" over the impairment simulator at `loss5`, with a presenter that shows every
/// second frame: the loss over an interval is about the profile's 5 %, and the frames left
/// unshown are half those shown, as without loss.
#[cfg(feature = "development")]
#[test]
fn at_five_percent_loss_the_numbers_say_so_and_count_the_frames_left_unshown() {
    use super::PRESENTS_EVERY_SECOND_FRAME;
    use std::sync::atomic::Ordering;
    let host = Host::start(HostOptions::default());
    let store = Root::new("viewer");
    pair(&store, host.route);
    let shell = shell(&store, None);
    let viewer = Viewer::start_with(store, &host, shell, StartOptions::default(), |session| {
        session.inject_fault("impair:0:loss5".into()).unwrap();
    });
    viewer.seen.wait_for_state(SessionState::Presenting);
    viewer
        .presenter
        .behaviour
        .store(PRESENTS_EVERY_SECOND_FRAME, Ordering::Release);
    wait_for("a second at five percent", || {
        let reported = viewer.seen.stats.lock().unwrap();
        reported.last().is_some_and(|stats| {
            let (Some(loss), Some(presented), Some(left)) = (
                stats.loss_fraction,
                stats.frames_presented_per_second,
                stats.frames_decoded_not_presented,
            ) else {
                return false;
            };
            let is_half = (left as f64 - presented / 2.0).abs() <= presented / 8.0 + 2.0;
            (0.02..=0.09).contains(&loss) && presented > 20.0 && is_half
        })
    });
}
