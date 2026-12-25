use super::*;
use crate::observe::Dev;
use crate::testdir::Quiet;

fn shared() -> Shared {
    let services = Quiet(None);
    let dev = Dev::arm(&services, &crate::facade::StartOptions::default());
    Shared::new(Arc::new(Quiet(None)), Log::new(Arc::new(Quiet(None))), dev)
}

/// The probe reads t0 as the moment its own press was handed to the endpoint, and calls a
/// press that sent nothing `not_sent`. The session's thread sends too (a heartbeat), and
/// every send stamps from inside the input lock, so a press that cleared and read the stamp
/// outside that hold could be given a heartbeat's time.
#[test]
fn a_press_is_stamped_by_its_own_packets_and_by_no_heartbeat() {
    let shared = Arc::new(shared());
    let is_done = Arc::new(AtomicBool::new(false));
    let heartbeats = {
        let (shared, is_done) = (shared.clone(), is_done.clone());
        std::thread::spawn(move || {
            while !is_done.load(Ordering::Acquire) {
                shared.input(|_, _, _| shared.dev.input_sent(1));
            }
        })
    };
    for round in 0..20_000 {
        assert_eq!(
            shared.input_stamped(|_, _, _| {}),
            None,
            "round {round}: nothing was sent"
        );
    }
    is_done.store(true, Ordering::Release);
    heartbeats.join().unwrap();

    // What the press itself sends is its t0, and the next press starts afresh.
    assert_eq!(
        shared.input_stamped(|_, _, _| shared.dev.input_sent(7)),
        Some(7)
    );
    assert_eq!(shared.input_stamped(|_, _, _| {}), None);
}

/// The saved settings are read on a blocking task, and the shell may choose before they
/// arrive: its choice stands, in either order, and nothing goes to the host before the
/// settings are settled or once the session is over.
#[test]
fn a_choice_the_shell_makes_stands_whether_the_saved_settings_come_before_or_after() {
    let saved = QualitySettings {
        mode: QualityMode::Manual,
        scale_permille: 500,
        ..QualitySettings::default()
    };
    let chosen = QualitySettings {
        max_fps: 30,
        ..QualitySettings::default()
    };
    let start = Start {
        settings: saved,
        fallback: QualitySettings::default(),
        are_notices_off: false,
        saves_settings: false,
    };
    let wanted = |shared: &Shared| shared.quality_wanted().map(|(settings, _)| settings);

    let first_chosen = shared();
    first_chosen.quality_admitted(true);
    first_chosen.set_quality(chosen).unwrap();
    assert_eq!(wanted(&first_chosen), None, "not settled yet");
    first_chosen.quality_resolved(start);
    assert_eq!(wanted(&first_chosen), Some(chosen));
    let save = first_chosen.quality_take_save().unwrap();
    assert_eq!(save.settings, Some(chosen));
    assert_eq!(first_chosen.quality_take_save(), None, "taken once");

    let first_saved = shared();
    first_saved.quality_admitted(true);
    first_saved.quality_resolved(start);
    let (before, serial) = first_saved.quality_wanted().unwrap();
    assert_eq!(before, saved);
    assert_eq!(first_saved.quality_take_save(), None, "nothing chosen");
    first_saved.set_quality(chosen).unwrap();
    let (after, next) = first_saved.quality_wanted().unwrap();
    assert_eq!((after, next), (chosen, serial.wrapping_add(1)));

    let out_of_range = QualitySettings {
        scale_permille: 0,
        ..chosen
    };
    assert_eq!(
        first_saved.set_quality(out_of_range),
        Err(QualityError::Invalid)
    );
    first_saved.quality_over();
    assert_eq!(wanted(&first_saved), None, "over");
    assert_eq!(
        first_saved.set_quality(chosen),
        Err(QualityError::Unavailable)
    );
}

/// Switch to Auto takes down the notice that offered it and silences nothing: harm that
/// goes on under auto brings the reason back once its five minutes are past, now with the
/// quality settings to open. Only `dismiss_notice(Session)` silences a reason.
#[test]
fn switching_to_auto_withdraws_the_notice_and_the_reason_may_return() {
    use crate::facade::QualityCondition;
    use rdx_input::quality::{Change, Condition, Reason};
    let manual = QualitySettings {
        mode: QualityMode::Manual,
        ..QualitySettings::default()
    };
    let state = State {
        manual: true,
        size_clamped: false,
        fps_clamped: false,
        bitrate_clamped: false,
        size_change_pending: false,
        sound: None,
        serial: 1,
        native_width: 2560,
        native_height: 1600,
        capture_width: 2560,
        capture_height: 1600,
        fps_cap: 60,
        max_qp: 36,
        target_bitrate_kbps: 12_000,
        ceiling_kbps: 40_000,
        fec_percent: 10,
        condition: Condition::BandwidthLimited,
        last_change: Change::None,
        last_reason: Reason::Requested,
        last_change_age_ms: 0,
        floor_long_edge: 960,
        fps_bound: 120,
        live_size: true,
        live_max_qp: true,
        live_fps: true,
    };
    let shared = shared();
    shared.quality_admitted(true);
    shared.quality_resolved(Start {
        settings: manual,
        fallback: QualitySettings::default(),
        are_notices_off: false,
        saves_settings: false,
    });
    shared.quality_state(state, Duration::ZERO);
    // A slow picture from the first frame on, ticked once a second.
    let tick = |secs: i64| {
        let facts = Facts {
            now_us: secs * 1_000_000,
            first_presented_us: Some(0),
            picture_delay_p50_us: Some(200_000),
            ..Facts::default()
        };
        shared.quality_tick(facts, None);
        locked(&shared.quality).shown
    };
    let raised = (0..=10).find_map(tick).unwrap();
    assert_eq!(raised.action, NoticeAction::SwitchToAuto);

    shared
        .set_quality(QualitySettings {
            mode: QualityMode::Auto,
            ..manual
        })
        .unwrap();
    assert_eq!(locked(&shared.quality).shown, None, "withdrawn");
    let again = (11..=320).find_map(|secs| tick(secs).map(|notice| (secs, notice)));
    assert_eq!(
        again,
        Some((
            310,
            QualityNotice {
                reason: QualityCondition::BandwidthLimited,
                action: NoticeAction::OpenQualitySettings,
            }
        ))
    );
}

/// A join that found the host slow, which took the connection and did not answer in time, is
/// what the session says of the host until the host admits it, whatever the joins after it
/// found: a loaded host closes a later connection unanswered once it holds as many as it takes,
/// while it still checks earlier ones. Admission lets it go, so a join after a later loss says
/// only what it found itself.
#[test]
fn a_join_that_found_the_host_slow_is_said_until_the_host_admits_the_session() {
    use crate::facade::Unanswered::{Nothing, Slow};
    let shared = shared();
    let failed = |found| {
        shared.note_unanswered(found);
        shared.set_retrying(Some(FailReason::Unreachable));
        shared.unanswered()
    };
    assert_eq!(failed(Some(Nothing)), Some(Nothing));
    assert_eq!(failed(Some(Slow)), Some(Slow), "nothing, then slow");
    assert_eq!(failed(Some(Nothing)), Some(Slow), "slow, then nothing");
    assert_eq!(
        failed(None),
        Some(Slow),
        "slow, then a join that found neither"
    );
    shared.set_retrying(None);
    shared.clear_unanswered();
    assert_eq!(shared.unanswered(), None, "admitted");
    assert_eq!(
        failed(Some(Nothing)),
        Some(Nothing),
        "nothing after admission"
    );
    let unreachable = SessionState::Failed {
        reason: FailReason::Unreachable,
    };
    assert_eq!(failed(Some(Slow)), Some(Slow));
    shared.note_unanswered(Some(Nothing));
    shared.set_state(unreachable, None);
    assert_eq!(shared.unanswered(), Some(Slow), "failed after a slow join");
}

/// Rejoining after a lost connection resets session-scoped quality state (`is_resolved`,
/// `has_sent`, `received`) so the new session waits for its saved settings and does not
/// report the old session's `QUALITY_STATE`, while keeping a choice the person made.
#[test]
fn quality_admitted_on_rejoin_resets_session_state_and_keeps_user_choice() {
    use rdx_input::quality::{Change, Condition, Reason};
    let chosen = QualitySettings {
        mode: QualityMode::Manual,
        max_fps: 30,
        ..QualitySettings::default()
    };
    let start = Start {
        settings: QualitySettings::default(),
        fallback: QualitySettings::default(),
        are_notices_off: false,
        saves_settings: false,
    };
    let state = State {
        manual: true,
        size_clamped: false,
        fps_clamped: false,
        bitrate_clamped: false,
        size_change_pending: false,
        sound: None,
        serial: 2,
        native_width: 2560,
        native_height: 1600,
        capture_width: 2560,
        capture_height: 1600,
        fps_cap: 30,
        max_qp: 32,
        target_bitrate_kbps: 10_000,
        ceiling_kbps: 40_000,
        fec_percent: 5,
        condition: Condition::Good,
        last_change: Change::None,
        last_reason: Reason::Requested,
        last_change_age_ms: 0,
        floor_long_edge: 960,
        fps_bound: 120,
        live_size: true,
        live_max_qp: true,
        live_fps: true,
    };
    let shared = shared();
    shared.quality_admitted(true);
    shared.quality_resolved(start);
    shared.set_quality(chosen).unwrap();
    shared.quality_sent();
    shared.quality_state(state, Duration::ZERO);
    assert!(shared.quality_wanted().is_some());
    assert_eq!(shared.quality_status().native_width, Some(2560));

    // Rejoin: must wait for `quality_resolved` again and drop stale Session 1 state.
    shared.quality_admitted(true);
    assert_eq!(shared.quality_wanted(), None);
    let status = shared.quality_status();
    assert_eq!(status.native_width, None);
    assert!(!status.pending);
    assert_eq!(status.requested, chosen);

    // Resolving restores sendability and preserves the user's chosen settings.
    shared.quality_resolved(start);
    let (wanted, _) = shared.quality_wanted().unwrap();
    assert_eq!(wanted, chosen);
}
