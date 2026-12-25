use super::*;
use std::time::Duration;

struct Fixture {
    owner: Owner,
    connection: ConnectionId,
    key: AttemptKey,
    window: WindowBinding,
    now: Instant,
    /// What the window names when it accepts the session.
    limit: RecoveryLimit,
}

impl Fixture {
    fn new(mode: RequestMode) -> Self {
        let now = Instant::now();
        let mut owner = Owner::new().unwrap();
        let connection = owner.accept_terminal(now).unwrap();
        let key = owner
            .open(connection, RequestId::new().unwrap(), mode, now)
            .unwrap();
        let window = WindowBinding {
            window: WindowId::new().unwrap(),
            renderer: RendererEpoch(1),
        };
        Self {
            owner,
            connection,
            key,
            window,
            now,
            limit: RecoveryLimit::default(),
        }
    }

    fn admitted(&mut self) {
        self.owner
            .authenticated_admission(
                self.key,
                self.window,
                self.now + Duration::from_secs(30),
                self.now,
            )
            .unwrap();
    }

    fn loaded(&mut self) {
        self.admitted();
        self.owner
            .window_ready(self.key, self.window, self.now)
            .unwrap();
        self.owner
            .first_frame(self.key, self.window, self.now)
            .unwrap();
    }

    fn ready(&mut self) -> ReadyToTransfer {
        self.loaded();
        let transfer = self.owner.propose_transfer(self.key, self.now).unwrap();
        self.owner
            .window_accepts_ownership(self.key, self.window, transfer, self.limit, self.now)
            .unwrap()
    }

    fn query(&mut self, ready: &ReadyToTransfer, now: Instant) -> HistoricalResult {
        let connection = self.owner.accept_result_query(now).unwrap();
        self.owner
            .result_query(connection, ready.key, &ready.token, now)
            .unwrap()
    }

    fn gui_owned(&mut self) {
        let ready = self.ready();
        self.owner
            .release(self.connection, self.key, ready.key.transfer, self.now)
            .unwrap();
        self.owner.terminal_eof(self.connection, self.now);
    }

    fn lost_gui(&mut self) {
        self.gui_owned();
        self.owner.admission_lost(self.key, self.now).unwrap();
        assert_eq!(
            self.owner.direct_recovery_outcome(
                self.key,
                ViewerOutcome::ConnectionLost,
                None,
                self.now
            ),
            Ok(true)
        );
    }
}

#[test]
fn direct_retry_waits_for_cleanup_and_readiness_without_retransferring_ownership() {
    let mut f = Fixture::new(RequestMode::Direct);
    f.lost_gui();
    assert_eq!(
        f.owner
            .direct_recovery_snapshot(f.key, f.now)
            .unwrap()
            .phase,
        DirectRecoveryPhase::Cleaning
    );
    assert_eq!(f.owner.direct_retry(f.key, f.now), Err(Error::State));
    assert_eq!(
        f.owner
            .direct_recovery_outcome(f.key, ViewerOutcome::ConnectionLost, None, f.now),
        Ok(true)
    );
    f.owner.cleanup_complete(f.key).unwrap();
    let waiting = f.owner.direct_recovery_snapshot(f.key, f.now).unwrap();
    assert_eq!(waiting.phase, DirectRecoveryPhase::Waiting);
    assert_eq!(waiting.retry_after, Some(f.now + DIRECT_RETRY_SPACING));
    assert_eq!(f.owner.direct_retry(f.key, f.now), Err(Error::State));
    let retry = f
        .owner
        .direct_retry(f.key, f.now + DIRECT_RETRY_SPACING)
        .unwrap();
    assert_eq!(retry.request, f.key.request);
    assert!(retry.number.get() > f.key.number.get());
    assert_eq!(
        f.owner.direct_retry(f.key, f.now + DIRECT_RETRY_SPACING),
        Err(Error::State)
    );
    assert_eq!(
        f.owner.snapshot(retry).unwrap().ownership,
        Ownership::GuiOwned
    );
    assert_eq!(
        f.owner.need_code(
            retry,
            f.now + Duration::from_secs(10),
            f.now + DIRECT_RETRY_SPACING
        ),
        Err(Error::State)
    );
    let next_window = WindowBinding {
        renderer: RendererEpoch(2),
        ..f.window
    };
    f.owner
        .authenticated_admission(
            retry,
            next_window,
            f.now + Duration::from_secs(20),
            f.now + DIRECT_RETRY_SPACING,
        )
        .unwrap();
    f.owner
        .window_ready(retry, next_window, f.now + DIRECT_RETRY_SPACING)
        .unwrap();
    assert_eq!(
        f.owner.snapshot(retry).unwrap().phase,
        AttemptPhase::Negotiating
    );
    f.owner
        .first_frame(retry, next_window, f.now + DIRECT_RETRY_SPACING)
        .unwrap();
    assert_eq!(f.owner.snapshot(retry).unwrap().phase, AttemptPhase::Active);
    assert_eq!(
        f.owner
            .propose_transfer(retry, f.now + DIRECT_RETRY_SPACING),
        Err(Error::State)
    );
    assert_eq!(
        f.owner
            .direct_recovery_snapshot(f.key, f.now + DIRECT_RETRY_SPACING)
            .unwrap()
            .phase,
        DirectRecoveryPhase::Active
    );
}

#[test]
fn direct_retry_spacing_backs_off_to_a_bounded_interval() {
    assert_eq!(direct_retry_spacing(0), Duration::from_secs(2));
    assert_eq!(direct_retry_spacing(1), Duration::from_secs(4));
    assert_eq!(direct_retry_spacing(2), Duration::from_secs(8));
    assert_eq!(direct_retry_spacing(3), MAX_DIRECT_RETRY_SPACING);
    assert_eq!(direct_retry_spacing(u8::MAX), MAX_DIRECT_RETRY_SPACING);
    assert_eq!(DIRECT_RETRY_SPACING, direct_retry_spacing(0));
}

/// Fails the current retry with a transient transport error and returns when the next retry may start.
fn fail_retry_transiently(f: &mut Fixture, attempt: AttemptKey, now: Instant) -> Option<Instant> {
    f.owner.admission_lost(attempt, now).unwrap();
    let recovering = f
        .owner
        .direct_recovery_outcome(
            attempt,
            ViewerOutcome::ConnectionLost,
            Some(ErrorCode::ConnectionFailed),
            now,
        )
        .unwrap();
    f.owner.cleanup_complete(attempt).unwrap();
    recovering.then(|| {
        f.owner
            .direct_recovery_snapshot(f.key, now)
            .unwrap()
            .retry_after
            .unwrap()
    })
}

#[test]
fn direct_retry_rides_out_a_long_outage_with_backoff_inside_one_budget() {
    let mut f = Fixture::new(RequestMode::Direct);
    f.lost_gui();
    f.owner.cleanup_complete(f.key).unwrap();
    let mut retry_at = f.now + direct_retry_spacing(0);
    let mut started = 0u8;
    // A ninety-second outage must not exhaust recovery.
    while retry_at < f.now + Duration::from_secs(90) {
        assert_eq!(
            f.owner
                .direct_retry(f.key, retry_at - Duration::from_millis(1)),
            Err(Error::State),
            "retry {started} must wait for its backoff"
        );
        let attempt = f.owner.direct_retry(f.key, retry_at).unwrap();
        started += 1;
        let failed_at = retry_at + Duration::from_secs(1);
        let next = fail_retry_transiently(&mut f, attempt, failed_at)
            .expect("recovery continues during a long outage");
        assert_eq!(next, failed_at + direct_retry_spacing(started));
        retry_at = next;
    }
    // The backoff fits ten retries into the two minutes of a window that named no limit.
    assert!((6..10).contains(&started));
    assert_eq!(
        f.owner
            .direct_recovery_snapshot(f.key, retry_at)
            .unwrap()
            .deadline,
        Some(f.now + DIRECT_RECOVERY_DEADLINE)
    );
    let attempt = f.owner.direct_retry(f.key, retry_at).unwrap();
    f.owner
        .authenticated_admission(
            attempt,
            WindowBinding {
                renderer: RendererEpoch(2),
                ..f.window
            },
            retry_at + Duration::from_secs(20),
            retry_at,
        )
        .unwrap();
}

#[test]
fn direct_retry_budget_ends_recovery_after_the_last_retry_fails() {
    let mut f = Fixture::new(RequestMode::Direct);
    f.lost_gui();
    f.owner.cleanup_complete(f.key).unwrap();
    // Instant failures reach the retry cap before the recovery deadline.
    let mut retry_at = Some(f.now + direct_retry_spacing(0));
    let mut started = 0u8;
    while let Some(at) = retry_at {
        let attempt = f.owner.direct_retry(f.key, at).unwrap();
        started += 1;
        retry_at = fail_retry_transiently(&mut f, attempt, at);
    }
    assert_eq!(started, 10, "the backoff fits ten into two minutes");
    assert!(DIRECT_RECOVERY_DEADLINE >= Duration::from_secs(120));
    assert_eq!(f.owner.direct_recovery_snapshot(f.key, f.now), None);
    assert_eq!(
        f.owner.take_direct_recovery_ends(),
        vec![DirectRecoveryEnd {
            origin: f.key,
            outcome: ViewerOutcome::ConnectionLost,
        }]
    );
}

/// The limit the window named when it took the session is the recovery's: retries that fail
/// at once go on, backing off, until no retry could start inside it, and the recovery then
/// ends as a lost connection. None named, or a number past an hour, is two minutes.
#[test]
fn direct_recovery_keeps_trying_for_the_limit_the_window_named() {
    for (secs, limit) in [
        (Some(30), 30),
        (Some(600), 600),
        (None, 120),
        (Some(u32::MAX), 120),
    ] {
        let mut f = Fixture::new(RequestMode::Direct);
        f.limit = RecoveryLimit::from_secs(secs);
        f.lost_gui();
        f.owner.cleanup_complete(f.key).unwrap();
        let deadline = f.now + Duration::from_secs(limit);
        let snapshot = f.owner.direct_recovery_snapshot(f.key, f.now).unwrap();
        assert_eq!(snapshot.deadline, Some(deadline), "{secs:?}");
        let mut retry_at = Some(f.now + direct_retry_spacing(0));
        let mut last = f.now;
        while let Some(at) = retry_at {
            assert!(at < deadline, "{secs:?}: a retry due after the limit");
            let attempt = f.owner.direct_retry(f.key, at).unwrap();
            last = at;
            retry_at = fail_retry_transiently(&mut f, attempt, at);
        }
        assert!(
            last + MAX_DIRECT_RETRY_SPACING >= deadline,
            "{secs:?}: gave up {:?} before the limit",
            deadline - last
        );
        assert_eq!(f.owner.direct_recovery_snapshot(f.key, last), None);
        assert_eq!(
            f.owner.take_direct_recovery_ends(),
            vec![DirectRecoveryEnd {
                origin: f.key,
                outcome: ViewerOutcome::ConnectionLost,
            }],
            "{secs:?}"
        );
    }
}

/// A window that named 0 is recovered for as long as it stays open: retries go on at the
/// longest spacing, past any span the app offers and past the count a byte holds, until the
/// window's close calls the recovery off.
#[test]
fn direct_recovery_until_the_window_closes_retries_until_it_is_called_off() {
    let mut f = Fixture::new(RequestMode::Direct);
    f.limit = RecoveryLimit::from_secs(Some(0));
    f.lost_gui();
    f.owner.cleanup_complete(f.key).unwrap();
    let mut at = f.now + direct_retry_spacing(0);
    for _ in 0..300 {
        let attempt = f.owner.direct_retry(f.key, at).unwrap();
        let next = fail_retry_transiently(&mut f, attempt, at).expect("recovery goes on");
        assert!(next > at && next - at <= MAX_DIRECT_RETRY_SPACING);
        at = next;
    }
    assert!(at > f.now + Duration::from_secs(u64::from(MAX_DIRECT_RECOVERY_SECS)));
    let snapshot = f.owner.direct_recovery_snapshot(f.key, at).unwrap();
    assert_eq!(snapshot.deadline, None);
    assert_eq!(snapshot.phase, DirectRecoveryPhase::Ready);
    f.owner.cancel_direct_recovery(f.key, at).unwrap();
    assert_eq!(f.owner.direct_recovery_snapshot(f.key, at), None);
    assert_eq!(
        f.owner.take_direct_recovery_ends(),
        vec![DirectRecoveryEnd {
            origin: f.key,
            outcome: ViewerOutcome::IntentionalDisconnect,
        }]
    );
}

#[test]
fn direct_retry_stops_when_a_retry_is_rejected_by_authentication_or_pairing() {
    for (outcome, error) in [
        (ViewerOutcome::Fatal, Some(ErrorCode::AuthenticationFailed)),
        (
            ViewerOutcome::ConnectionLost,
            Some(ErrorCode::PairingFailed),
        ),
    ] {
        let mut f = Fixture::new(RequestMode::Direct);
        f.lost_gui();
        f.owner.cleanup_complete(f.key).unwrap();
        let retry_at = f.now + direct_retry_spacing(0);
        let attempt = f.owner.direct_retry(f.key, retry_at).unwrap();
        f.owner.admission_lost(attempt, retry_at).unwrap();
        assert!(!f
            .owner
            .direct_recovery_outcome(attempt, outcome, error, retry_at)
            .unwrap());
        f.owner.cleanup_complete(attempt).unwrap();
        assert_eq!(f.owner.direct_recovery_snapshot(f.key, retry_at), None);
        assert_eq!(
            f.owner.take_direct_recovery_ends(),
            vec![DirectRecoveryEnd {
                origin: f.key,
                outcome,
            }]
        );
    }
}

#[test]
fn phase_expired_retry_can_continue_without_extending_recovery_deadline() {
    let mut f = Fixture::new(RequestMode::Direct);
    f.lost_gui();
    f.owner.cleanup_complete(f.key).unwrap();
    let first = f
        .owner
        .direct_retry(f.key, f.now + DIRECT_RETRY_SPACING)
        .unwrap();
    let timed_out = f.now + DIRECT_RETRY_SPACING + TRANSFER_DEADLINE;
    f.owner.advance(timed_out);
    assert_eq!(
        f.owner.snapshot(first).unwrap().stop_reason,
        Some(StopReason::PhaseExpired)
    );
    assert!(f
        .owner
        .direct_recovery_outcome(
            first,
            ViewerOutcome::IntentionalDisconnect,
            Some(ErrorCode::Cancelled),
            timed_out,
        )
        .unwrap());
    f.owner.cleanup_complete(first).unwrap();
    let second = f
        .owner
        .direct_retry(f.key, timed_out + direct_retry_spacing(1))
        .unwrap();
    assert!(second.number.get() > first.number.get());
    assert_eq!(
        f.owner
            .direct_recovery_snapshot(f.key, timed_out + direct_retry_spacing(1))
            .unwrap()
            .deadline,
        Some(f.now + DIRECT_RECOVERY_DEADLINE)
    );
}

#[test]
fn direct_recovery_rejects_fatal_remote_and_uncertain_outcomes() {
    for (outcome, error) in [
        (ViewerOutcome::Fatal, Some(ErrorCode::AuthenticationFailed)),
        (ViewerOutcome::RemoteEnded, None),
        (
            ViewerOutcome::ConnectionLost,
            Some(ErrorCode::PairingFailed),
        ),
    ] {
        let mut f = Fixture::new(RequestMode::Direct);
        f.gui_owned();
        f.owner.admission_lost(f.key, f.now).unwrap();
        assert!(!f
            .owner
            .direct_recovery_outcome(f.key, outcome, error, f.now)
            .unwrap());
        f.owner.cleanup_complete(f.key).unwrap();
        assert_eq!(f.owner.direct_recovery_snapshot(f.key, f.now), None);
        assert!(f.owner.take_direct_recovery_ends().is_empty());
    }
    let mut f = Fixture::new(RequestMode::Direct);
    f.gui_owned();
    f.owner.admission_lost(f.key, f.now).unwrap();
    assert!(!f
        .owner
        .direct_recovery_outcome(
            f.key,
            ViewerOutcome::CleanupUncertain,
            Some(ErrorCode::CleanupUncertain),
            f.now,
        )
        .unwrap());
    assert_eq!(f.owner.direct_recovery_snapshot(f.key, f.now), None);
    assert!(f.owner.take_direct_recovery_ends().is_empty());
}

#[test]
fn direct_recovery_cancel_and_expiry_end_only_after_exact_cleanup() {
    let mut f = Fixture::new(RequestMode::Direct);
    f.lost_gui();
    f.owner.cancel_direct_recovery(f.key, f.now).unwrap();
    assert_eq!(f.owner.take_direct_recovery_ends(), Vec::new());
    f.owner.cleanup_complete(f.key).unwrap();
    assert_eq!(
        f.owner.take_direct_recovery_ends(),
        vec![DirectRecoveryEnd {
            origin: f.key,
            outcome: ViewerOutcome::IntentionalDisconnect,
        }]
    );
    assert_eq!(f.owner.cancel_direct_recovery(f.key, f.now), Ok(()));

    let mut f = Fixture::new(RequestMode::Direct);
    f.lost_gui();
    f.owner.cleanup_complete(f.key).unwrap();
    let retry = f
        .owner
        .direct_retry(f.key, f.now + DIRECT_RETRY_SPACING)
        .unwrap();
    f.owner
        .cancel_direct_recovery(f.key, f.now + DIRECT_RETRY_SPACING)
        .unwrap();
    assert_eq!(
        f.owner.snapshot(retry).unwrap().stop_reason,
        Some(StopReason::Cancelled)
    );
    assert!(f.owner.take_direct_recovery_ends().is_empty());
    f.owner.cleanup_complete(retry).unwrap();
    assert_eq!(
        f.owner.take_direct_recovery_ends(),
        vec![DirectRecoveryEnd {
            origin: f.key,
            outcome: ViewerOutcome::IntentionalDisconnect,
        }]
    );

    let mut f = Fixture::new(RequestMode::Direct);
    f.lost_gui();
    f.owner.cleanup_complete(f.key).unwrap();
    f.owner.advance(f.now + DIRECT_RECOVERY_DEADLINE);
    assert_eq!(
        f.owner
            .direct_recovery_snapshot(f.key, f.now + DIRECT_RECOVERY_DEADLINE),
        None
    );
    assert!(!f.owner.can_idle_exit());
    assert_eq!(
        f.owner.take_direct_recovery_ends(),
        vec![DirectRecoveryEnd {
            origin: f.key,
            outcome: ViewerOutcome::ConnectionLost,
        }]
    );
    assert!(f.owner.can_idle_exit());
}

#[test]
fn direct_recovery_abort_is_fatal_and_waits_for_exact_cleanup() {
    let mut f = Fixture::new(RequestMode::Direct);
    f.lost_gui();
    f.owner.abort_direct_recovery(f.key, f.now).unwrap();
    assert!(f.owner.take_direct_recovery_ends().is_empty());
    assert_eq!(
        f.owner.direct_retry(f.key, f.now + DIRECT_RETRY_SPACING),
        Err(Error::State)
    );
    f.owner.cleanup_complete(f.key).unwrap();
    assert_eq!(
        f.owner.take_direct_recovery_ends(),
        vec![DirectRecoveryEnd {
            origin: f.key,
            outcome: ViewerOutcome::Fatal
        }]
    );
    assert_eq!(f.owner.abort_direct_recovery(f.key, f.now), Ok(()));

    let mut f = Fixture::new(RequestMode::Direct);
    f.lost_gui();
    f.owner.cleanup_complete(f.key).unwrap();
    let retry_at = f.now + DIRECT_RETRY_SPACING;
    let retry = f.owner.direct_retry(f.key, retry_at).unwrap();
    f.owner.abort_direct_recovery(f.key, retry_at).unwrap();
    f.owner.cancel_direct_recovery(f.key, retry_at).unwrap();
    assert_eq!(
        f.owner.snapshot(retry).unwrap().stop_reason,
        Some(StopReason::Cancelled)
    );
    assert!(f.owner.take_direct_recovery_ends().is_empty());
    f.owner.cleanup_complete(retry).unwrap();
    assert_eq!(
        f.owner.take_direct_recovery_ends(),
        vec![DirectRecoveryEnd {
            origin: f.key,
            outcome: ViewerOutcome::Fatal
        }]
    );
    assert_eq!(f.owner.direct_recovery_snapshot(f.key, retry_at), None);
}

#[test]
fn transfer_requires_admission_current_window_first_frame_and_fresh_acceptance() {
    let mut f = Fixture::new(RequestMode::Direct);
    assert_eq!(
        f.owner.window_ready(f.key, f.window, f.now),
        Err(Error::State)
    );
    assert_eq!(f.owner.propose_transfer(f.key, f.now), Err(Error::State));
    f.admitted();
    f.owner.window_ready(f.key, f.window, f.now).unwrap();
    assert_eq!(f.owner.propose_transfer(f.key, f.now), Err(Error::State));
    let stale = WindowBinding {
        renderer: RendererEpoch(0),
        ..f.window
    };
    assert_eq!(
        f.owner.first_frame(f.key, stale, f.now),
        Err(Error::Binding)
    );
    f.owner.first_frame(f.key, f.window, f.now).unwrap();
    let transfer = f.owner.propose_transfer(f.key, f.now).unwrap();
    assert_eq!(
        f.owner.release(f.connection, f.key, transfer, f.now),
        Err(Error::State)
    );
    assert!(matches!(
        f.owner
            .window_accepts_ownership(f.key, stale, transfer, RecoveryLimit::default(), f.now),
        Err(Error::Binding)
    ));
    assert!(matches!(
        f.owner.window_accepts_ownership(
            f.key,
            f.window,
            TransferId::new().unwrap(),
            RecoveryLimit::default(),
            f.now
        ),
        Err(Error::Binding)
    ));
    let ready = f
        .owner
        .window_accepts_ownership(f.key, f.window, transfer, RecoveryLimit::default(), f.now)
        .unwrap();
    assert!(matches!(
        f.owner.window_accepts_ownership(
            f.key,
            f.window,
            transfer,
            RecoveryLimit::default(),
            f.now
        ),
        Err(Error::State)
    ));
    assert_eq!(f.query(&ready, f.now), HistoricalResult::Pending);
    assert_eq!(
        f.owner.release(f.connection, f.key, transfer, f.now),
        Ok(HistoricalResult::Committed)
    );
    assert_eq!(
        f.owner.release(f.connection, f.key, transfer, f.now),
        Ok(HistoricalResult::Committed)
    );
    assert_eq!(
        f.owner.snapshot(f.key).unwrap().ownership,
        Ownership::GuiOwned
    );
}

#[test]
fn repeated_admission_cannot_replace_window_or_extend_readiness_deadline() {
    let mut f = Fixture::new(RequestMode::Direct);
    f.admitted();
    let deadline = f.owner.snapshot(f.key).unwrap().phase_deadline;
    let replacement = WindowBinding {
        renderer: RendererEpoch(2),
        ..f.window
    };
    assert_eq!(
        f.owner
            .authenticated_admission(f.key, replacement, f.now + Duration::from_secs(60), f.now),
        Err(Error::State)
    );
    assert_eq!(f.owner.snapshot(f.key).unwrap().phase_deadline, deadline);
    assert_eq!(
        f.owner.first_frame(f.key, replacement, f.now),
        Err(Error::Binding)
    );
    assert_eq!(f.owner.propose_transfer(f.key, f.now), Err(Error::State));
}

#[test]
fn lost_acknowledgment_survives_eof_and_window_close_with_fixed_retention() {
    let mut f = Fixture::new(RequestMode::Direct);
    let ready = f.ready();
    f.owner
        .release(f.connection, f.key, ready.key.transfer, f.now)
        .unwrap();
    f.owner.terminal_eof(f.connection, f.now);
    assert_eq!(f.owner.snapshot(f.key).unwrap().phase, AttemptPhase::Active);
    f.owner.window_closed(f.key, f.window, f.now).unwrap();
    f.owner.cleanup_complete(f.key).unwrap();
    assert!(f.owner.can_idle_exit());
    assert_eq!(
        f.query(&ready, f.now + Duration::from_secs(299)),
        HistoricalResult::Committed
    );
    assert_eq!(
        f.query(&ready, f.now + RESULT_RETENTION),
        HistoricalResult::Unknown
    );
}

#[test]
fn cancel_and_eof_seal_pending_and_never_commit_later() {
    for cancel in [false, true] {
        let mut f = Fixture::new(RequestMode::Direct);
        let ready = f.ready();
        if cancel {
            f.owner.cancel(f.connection, f.key, f.now).unwrap();
        } else {
            f.owner.terminal_eof(f.connection, f.now);
        }
        assert_eq!(f.query(&ready, f.now), HistoricalResult::NotCommitted);
        assert_ne!(
            f.owner
                .release(f.connection, f.key, ready.key.transfer, f.now),
            Ok(HistoricalResult::Committed)
        );
        f.owner.advance(f.now + RESULT_RETENTION);
        assert_eq!(
            f.owner.snapshot(f.key).unwrap().phase,
            AttemptPhase::Stopping
        );
        assert!(!f.owner.can_idle_exit());
        f.owner.cleanup_complete(f.key).unwrap();
        assert!(f.owner.can_idle_exit());
    }
}

#[test]
fn renewals_use_increasing_sequences_and_cannot_resurrect_expired_leases() {
    let mut f = Fixture::new(RequestMode::Direct);
    assert_eq!(
        f.owner.renew(f.connection, f.key, 0, f.now),
        Err(Error::RenewalSequence)
    );
    let later = f.now + Duration::from_secs(4);
    f.owner.renew(f.connection, f.key, 1, later).unwrap();
    assert_eq!(
        f.owner.renew(f.connection, f.key, 1, later),
        Err(Error::RenewalSequence)
    );
    assert_eq!(
        f.owner.renew(f.connection, f.key, 0, later),
        Err(Error::RenewalSequence)
    );
    f.owner.advance(f.now + Duration::from_secs(6));
    assert_eq!(
        f.owner.snapshot(f.key).unwrap().phase,
        AttemptPhase::Starting
    );
    f.owner.advance(f.now + Duration::from_secs(9));
    assert_eq!(
        f.owner.snapshot(f.key).unwrap().stop_reason,
        Some(StopReason::LeaseExpired)
    );
    assert!(f.owner.renew(f.connection, f.key, 2, later).is_err());
    assert_eq!(
        f.owner.snapshot(f.key).unwrap().phase,
        AttemptPhase::Stopping
    );
}

#[test]
fn phase_deadlines_are_independent_of_the_lease_and_remain_absolute() {
    let mut f = Fixture::new(RequestMode::Direct);
    let deadline = f.now + Duration::from_secs(13);
    f.owner.connecting(f.key, deadline, f.now).unwrap();
    for seconds in [4, 8, 12] {
        f.owner
            .renew(
                f.connection,
                f.key,
                seconds,
                f.now + Duration::from_secs(seconds),
            )
            .unwrap();
        assert_eq!(
            f.owner.snapshot(f.key).unwrap().phase_deadline,
            Some(deadline)
        );
    }
    f.owner.advance(deadline);
    assert_eq!(
        f.owner.snapshot(f.key).unwrap().stop_reason,
        Some(StopReason::PhaseExpired)
    );
}

#[test]
fn proposal_and_release_each_have_a_fresh_absolute_fifteen_second_deadline() {
    let mut f = Fixture::new(RequestMode::Direct);
    f.loaded();
    let transfer = f.owner.propose_transfer(f.key, f.now).unwrap();
    for seconds in [4, 8, 12] {
        f.owner
            .renew(
                f.connection,
                f.key,
                seconds,
                f.now + Duration::from_secs(seconds),
            )
            .unwrap();
    }
    let accepted = f.now + Duration::from_secs(14);
    let ready = f
        .owner
        .window_accepts_ownership(
            f.key,
            f.window,
            transfer,
            RecoveryLimit::default(),
            accepted,
        )
        .unwrap();
    assert_eq!(ready.release_by, f.now + Duration::from_secs(29));
    for seconds in [16, 20, 24, 28] {
        f.owner
            .renew(
                f.connection,
                f.key,
                seconds,
                f.now + Duration::from_secs(seconds),
            )
            .unwrap();
    }
    assert_eq!(
        f.query(&ready, f.now + Duration::from_secs(28)),
        HistoricalResult::Pending
    );
    f.owner.advance(ready.release_by);
    assert_eq!(
        f.owner.snapshot(f.key).unwrap().stop_reason,
        Some(StopReason::PhaseExpired)
    );
    assert_eq!(
        f.query(&ready, ready.release_by),
        HistoricalResult::NotCommitted
    );
    assert_eq!(
        f.owner
            .release(f.connection, f.key, transfer, ready.release_by),
        Ok(HistoricalResult::NotCommitted)
    );
}

#[test]
fn proposal_expiry_prevents_late_window_acceptance() {
    let mut f = Fixture::new(RequestMode::Direct);
    f.loaded();
    let transfer = f.owner.propose_transfer(f.key, f.now).unwrap();
    for seconds in [4, 8, 12] {
        f.owner
            .renew(
                f.connection,
                f.key,
                seconds,
                f.now + Duration::from_secs(seconds),
            )
            .unwrap();
    }
    assert!(matches!(
        f.owner.window_accepts_ownership(
            f.key,
            f.window,
            transfer,
            RecoveryLimit::default(),
            f.now + TRANSFER_DEADLINE
        ),
        Err(Error::State)
    ));
    assert_eq!(f.owner.ledger.len(), 0);
}

#[test]
fn pending_lease_expiry_is_sealed_before_records_are_reaped() {
    let mut f = Fixture::new(RequestMode::Direct);
    let ready = f.ready();
    let expired = f.now + Duration::from_secs(20);
    assert_eq!(f.query(&ready, expired), HistoricalResult::NotCommitted);
    assert_eq!(
        f.query(&ready, expired + Duration::from_secs(299)),
        HistoricalResult::NotCommitted
    );
    assert_eq!(
        f.query(&ready, expired + RESULT_RETENTION),
        HistoricalResult::Unknown
    );
}

#[test]
fn wrong_connection_cannot_mutate_another_request_or_reuse_its_id() {
    let mut f = Fixture::new(RequestMode::Direct);
    let prompt = f
        .owner
        .need_code(f.key, f.now + Duration::from_secs(20), f.now)
        .unwrap();
    let other = f.owner.accept_terminal(f.now).unwrap();
    assert_eq!(
        f.owner
            .open(other, f.key.request, RequestMode::Direct, f.now),
        Err(Error::DuplicateRequest)
    );
    let other_key = f
        .owner
        .open(other, RequestId::new().unwrap(), RequestMode::Direct, f.now)
        .unwrap();
    assert_eq!(
        f.owner.code_supplied(other, f.key, prompt, f.now),
        Err(Error::Binding)
    );
    assert_eq!(f.owner.renew(other, f.key, 1, f.now), Err(Error::Binding));
    assert_eq!(f.owner.cancel(other, f.key, f.now), Err(Error::Binding));
    f.owner.terminal_eof(other, f.now);
    assert_eq!(
        f.owner.snapshot(other_key).unwrap().stop_reason,
        Some(StopReason::TerminalEof)
    );
    assert_eq!(
        f.owner.snapshot(f.key).unwrap().phase,
        AttemptPhase::WaitingForCode
    );
    f.owner
        .code_supplied(f.connection, f.key, prompt, f.now)
        .unwrap();
    let ready = f.ready();
    let stranger = f.owner.accept_terminal(f.now).unwrap();
    assert!(f
        .owner
        .release(stranger, f.key, ready.key.transfer, f.now)
        .is_err());
    assert_eq!(f.query(&ready, f.now), HistoricalResult::Pending);
}

#[test]
fn query_capability_cannot_authorize_mutation_and_is_one_use() {
    let mut f = Fixture::new(RequestMode::Direct);
    let ready = f.ready();
    for operation in 0..4 {
        let query = f.owner.accept_result_query(f.now).unwrap();
        let result = match operation {
            0 => f.owner.renew(query, f.key, 1, f.now),
            1 => f.owner.cancel(query, f.key, f.now),
            2 => f
                .owner
                .release(query, f.key, ready.key.transfer, f.now)
                .map(|_| ()),
            _ => f
                .owner
                .open(query, RequestId::new().unwrap(), RequestMode::Direct, f.now)
                .map(|_| ()),
        };
        assert_eq!(result, Err(Error::Role));
        assert_eq!(
            f.owner.result_query(query, ready.key, &ready.token, f.now),
            Err(Error::Connection)
        );
    }
    let query = f.owner.accept_result_query(f.now).unwrap();
    assert_eq!(
        f.owner.result_query(query, ready.key, &ready.token, f.now),
        Ok(HistoricalResult::Pending)
    );
    assert_eq!(
        f.owner.result_query(query, ready.key, &ready.token, f.now),
        Err(Error::Connection)
    );
    assert_eq!(
        f.owner.snapshot(f.key).unwrap().phase,
        AttemptPhase::TransferPending
    );
}

#[test]
fn result_lookup_requires_the_exact_tuple_and_token() {
    let mut f = Fixture::new(RequestMode::Direct);
    let ready = f.ready();
    let wrong = ResultToken::parse(&[0; 32]).unwrap();
    let query = f.owner.accept_result_query(f.now).unwrap();
    assert_eq!(
        f.owner.result_query(query, ready.key, &wrong, f.now),
        Ok(HistoricalResult::Unknown)
    );
    for key in [
        TransferKey {
            owner: OwnerInstance::new().unwrap(),
            ..ready.key
        },
        TransferKey {
            transfer: TransferId::new().unwrap(),
            ..ready.key
        },
        TransferKey {
            attempt: AttemptKey {
                request: RequestId::new().unwrap(),
                ..f.key
            },
            ..ready.key
        },
    ] {
        let query = f.owner.accept_result_query(f.now).unwrap();
        assert_eq!(
            f.owner.result_query(query, key, &ready.token, f.now),
            Ok(HistoricalResult::Unknown)
        );
    }
    for length in [0, 31, 33, 1024] {
        assert!(matches!(
            ResultToken::parse(&vec![0; length]),
            Err(Error::MalformedToken)
        ));
    }
}

#[test]
fn parent_eof_stops_every_session_and_closes_only_after_all_cleanup() {
    let mut f = Fixture::new(RequestMode::Direct);
    let ready = f.ready();
    f.owner
        .release(f.connection, f.key, ready.key.transfer, f.now)
        .unwrap();
    let second = f.owner.accept_terminal(f.now).unwrap();
    let second_key = f
        .owner
        .open(
            second,
            RequestId::new().unwrap(),
            RequestMode::Managed,
            f.now,
        )
        .unwrap();
    f.owner.parent_eof(f.now);
    assert_eq!(f.owner.phase(), OwnerPhase::Draining);
    assert_eq!(f.owner.stopping().len(), 2);
    assert_eq!(f.owner.accept_terminal(f.now), Err(Error::Draining));
    assert_eq!(
        f.owner.ledger.status(ready.key),
        HistoricalResult::Committed
    );
    f.owner.cleanup_complete(f.key).unwrap();
    assert_eq!(f.owner.phase(), OwnerPhase::Draining);
    f.owner.cleanup_complete(second_key).unwrap();
    assert_eq!(f.owner.phase(), OwnerPhase::Closed);
    assert!(f.owner.can_idle_exit());
}

#[test]
fn managed_session_remains_terminal_owned_and_retry_requires_cleanup() {
    let mut f = Fixture::new(RequestMode::Managed);
    f.loaded();
    assert_eq!(f.owner.snapshot(f.key).unwrap().phase, AttemptPhase::Active);
    assert_eq!(f.owner.propose_transfer(f.key, f.now), Err(Error::State));
    assert_eq!(
        f.owner.managed_retry(f.connection, f.key, f.now),
        Err(Error::State)
    );
    f.owner.window_closed(f.key, f.window, f.now).unwrap();
    assert_eq!(
        f.owner.managed_retry(f.connection, f.key, f.now),
        Err(Error::State)
    );
    f.owner.cleanup_complete(f.key).unwrap();
    let next = f.owner.managed_retry(f.connection, f.key, f.now).unwrap();
    assert!(next.number.get() > f.key.number.get());
    assert_eq!(next.owner, f.key.owner);
    assert_eq!(
        f.owner.first_frame(f.key, f.window, f.now),
        Err(Error::Attempt)
    );
    assert_eq!(
        f.owner.renew(f.connection, f.key, 1, f.now),
        Err(Error::Binding)
    );
    f.owner.terminal_eof(f.connection, f.now);
    assert_eq!(
        f.owner.snapshot(next).unwrap().stop_reason,
        Some(StopReason::TerminalEof)
    );
}

#[test]
fn accepted_unopened_contexts_and_queries_are_bounded_and_expire() {
    let now = Instant::now();
    let mut owner = Owner::new().unwrap();
    for _ in 0..MAX_RESULT_QUERIES {
        owner.accept_result_query(now).unwrap();
    }
    assert_eq!(owner.accept_result_query(now), Err(Error::Capacity));
    for _ in 0..MAX_REQUESTS - MAX_RESULT_QUERIES {
        owner.accept_terminal(now).unwrap();
    }
    assert_eq!(owner.accept_terminal(now), Err(Error::Capacity));
    owner.advance(now + QUERY_DEADLINE);
    assert!(owner.can_idle_exit());
    let stale = owner.accept_result_query(now + QUERY_DEADLINE).unwrap();
    owner.advance(now + QUERY_DEADLINE * 2);
    assert_eq!(owner.queries.get(&stale), None);
    for _ in 0..MAX_REQUESTS {
        owner.accept_terminal(now + QUERY_DEADLINE * 2).unwrap();
    }
    assert_eq!(
        owner.accept_terminal(now + QUERY_DEADLINE * 2),
        Err(Error::Capacity)
    );
}

#[test]
fn stopping_attempts_consume_capacity_until_cleanup() {
    let mut f = Fixture::new(RequestMode::Direct);
    f.owner.cancel(f.connection, f.key, f.now).unwrap();
    for _ in 1..MAX_ATTEMPTS {
        let connection = f.owner.accept_terminal(f.now).unwrap();
        f.owner
            .open(
                connection,
                RequestId::new().unwrap(),
                RequestMode::Direct,
                f.now,
            )
            .unwrap();
    }
    let last = f.owner.accept_terminal(f.now).unwrap();
    assert_eq!(
        f.owner
            .open(last, RequestId::new().unwrap(), RequestMode::Direct, f.now),
        Err(Error::Capacity)
    );
    f.owner.cleanup_complete(f.key).unwrap();
    assert!(f
        .owner
        .open(last, RequestId::new().unwrap(), RequestMode::Direct, f.now)
        .is_ok());
}

#[test]
fn old_incarnation_and_reused_request_ids_cannot_address_new_attempts() {
    let mut f = Fixture::new(RequestMode::Direct);
    let old = f.key;
    f.owner.cancel(f.connection, f.key, f.now).unwrap();
    f.owner.cleanup_complete(f.key).unwrap();
    f.owner.terminal_eof(f.connection, f.now);
    let connection = f.owner.accept_terminal(f.now).unwrap();
    let replacement = f
        .owner
        .open(connection, old.request, RequestMode::Direct, f.now)
        .unwrap();
    assert_ne!(replacement, old);
    assert_eq!(f.owner.admission_lost(old, f.now), Err(Error::Attempt));
    let mut restarted = Owner::new().unwrap();
    let new_connection = restarted.accept_terminal(f.now).unwrap();
    let new_key = restarted
        .open(new_connection, old.request, RequestMode::Direct, f.now)
        .unwrap();
    assert_ne!(new_key.owner, old.owner);
    assert_eq!(
        restarted.cancel(f.connection, new_key, f.now),
        Err(Error::Connection)
    );
    assert_eq!(restarted.admission_lost(old, f.now), Err(Error::Attempt));
}

#[test]
fn result_capacity_is_reserved_before_offering_transfer_without_eviction() {
    let mut f = Fixture::new(RequestMode::Direct);
    let first = f.ready();
    f.owner.cancel(f.connection, f.key, f.now).unwrap();
    f.owner.cleanup_complete(f.key).unwrap();
    f.owner.terminal_eof(f.connection, f.now);
    for _ in 1..MAX_RESULTS {
        f.connection = f.owner.accept_terminal(f.now).unwrap();
        f.key = f
            .owner
            .open(
                f.connection,
                RequestId::new().unwrap(),
                RequestMode::Direct,
                f.now,
            )
            .unwrap();
        let ready = f.ready();
        assert_ne!(first.token.as_bytes(), ready.token.as_bytes());
        f.owner.cancel(f.connection, f.key, f.now).unwrap();
        f.owner.cleanup_complete(f.key).unwrap();
        f.owner.terminal_eof(f.connection, f.now);
    }
    f.connection = f.owner.accept_terminal(f.now).unwrap();
    f.key = f
        .owner
        .open(
            f.connection,
            RequestId::new().unwrap(),
            RequestMode::Direct,
            f.now,
        )
        .unwrap();
    f.loaded();
    let transfer = f.owner.propose_transfer(f.key, f.now).unwrap();
    assert!(matches!(
        f.owner.window_accepts_ownership(
            f.key,
            f.window,
            transfer,
            RecoveryLimit::default(),
            f.now
        ),
        Err(Error::Capacity)
    ));
    assert_eq!(f.owner.ledger.len(), MAX_RESULTS);
    assert_eq!(f.query(&first, f.now), HistoricalResult::NotCommitted);
    assert_eq!(
        f.owner.release(f.connection, f.key, transfer, f.now),
        Err(Error::State)
    );
}

#[test]
fn managed_renewal_during_slow_cleanup_keeps_only_the_request_alive() {
    let mut f = Fixture::new(RequestMode::Managed);
    f.owner.cancel(f.connection, f.key, f.now).unwrap();
    let stopped = f.owner.snapshot(f.key).unwrap();
    for seconds in [4, 8, 12, 16] {
        let now = f.now + Duration::from_secs(seconds);
        f.owner.renew(f.connection, f.key, seconds, now).unwrap();
        assert_eq!(f.owner.snapshot(f.key).unwrap(), stopped);
        assert_eq!(
            f.owner.managed_retry(f.connection, f.key, now),
            Err(Error::State)
        );
    }
    f.owner.cleanup_complete(f.key).unwrap();
    let later = f.now + Duration::from_secs(18);
    f.owner.renew(f.connection, f.key, 17, later).unwrap();
    let next = f.owner.managed_retry(f.connection, f.key, later).unwrap();
    assert_eq!(
        f.owner.snapshot(next).unwrap().lease_deadline,
        later + TERMINAL_LEASE
    );
}

#[test]
fn cleaned_direct_request_cannot_extend_its_terminal_context() {
    let mut f = Fixture::new(RequestMode::Direct);
    f.owner.cancel(f.connection, f.key, f.now).unwrap();
    f.owner.cleanup_complete(f.key).unwrap();
    assert_eq!(
        f.owner.renew(f.connection, f.key, 1, f.now),
        Err(Error::State)
    );
    f.owner.advance(f.now + TERMINAL_LEASE);
    assert!(f.owner.can_idle_exit());
}

#[test]
fn original_connection_can_recover_committed_release_after_window_cleanup() {
    let mut f = Fixture::new(RequestMode::Direct);
    let ready = f.ready();
    f.owner
        .release(f.connection, f.key, ready.key.transfer, f.now)
        .unwrap();
    f.owner.window_closed(f.key, f.window, f.now).unwrap();
    f.owner.cleanup_complete(f.key).unwrap();
    assert_eq!(
        f.owner
            .release(f.connection, f.key, ready.key.transfer, f.now),
        Ok(HistoricalResult::Committed)
    );
    assert_eq!(
        f.owner.transfer_status(f.connection, ready.key, f.now),
        Ok(HistoricalResult::Committed)
    );
    assert_eq!(f.owner.snapshot(f.key), None);
}

#[test]
fn pairing_gets_its_own_deadline_after_code_entry() {
    let mut f = Fixture::new(RequestMode::Direct);
    let prompt = f
        .owner
        .need_code(f.key, f.now + Duration::from_secs(3), f.now)
        .unwrap();
    let supplied = f.now + Duration::from_secs(2);
    f.owner
        .code_supplied(f.connection, f.key, prompt, supplied)
        .unwrap();
    assert_eq!(
        f.owner.snapshot(f.key).unwrap().phase_deadline,
        Some(supplied + TRANSFER_DEADLINE)
    );
    for seconds in [4, 8, 12, 16] {
        f.owner
            .renew(
                f.connection,
                f.key,
                seconds,
                f.now + Duration::from_secs(seconds),
            )
            .unwrap();
    }
    f.owner.advance(supplied + TRANSFER_DEADLINE);
    assert_eq!(
        f.owner.snapshot(f.key).unwrap().stop_reason,
        Some(StopReason::PhaseExpired)
    );
}

#[test]
fn discovery_terminal_can_open_another_managed_request_only_after_confirmed_cleanup() {
    let now = Instant::now();
    let mut owner = Owner::new().unwrap();
    let connection = owner.accept_terminal(now).unwrap();
    owner
        .discovery_renew(connection, now + Duration::from_secs(1))
        .unwrap();
    let first = owner
        .open(
            connection,
            RequestId::new().unwrap(),
            RequestMode::Managed,
            now + Duration::from_secs(1),
        )
        .unwrap();
    assert!(owner.finish_managed(connection).is_err());
    owner
        .cancel(connection, first, now + Duration::from_secs(2))
        .unwrap();
    assert!(owner.finish_managed(connection).is_err());
    owner.cleanup_complete(first).unwrap();
    owner.finish_managed(connection).unwrap();
    let second = owner
        .open(
            connection,
            RequestId::new().unwrap(),
            RequestMode::Managed,
            now + Duration::from_secs(2),
        )
        .unwrap();
    assert_ne!(first, second);
    assert!(owner
        .renew(connection, first, 1, now + Duration::from_secs(2))
        .is_err());
}

/// A recovery limit too short for even the first retry (1s or 2s vs 2s initial spacing) must
/// not enter `Recovering`, and direct leases + pending recovery ends are bounded by `MAX_REQUESTS`.
#[test]
fn direct_recovery_rejects_unstartable_initial_limit_and_bounds_leases() {
    for secs in [1u32, 2] {
        let mut f = Fixture::new(RequestMode::Direct);
        f.limit = RecoveryLimit::from_secs(Some(secs));
        f.gui_owned();
        f.owner.admission_lost(f.key, f.now).unwrap();
        assert_eq!(
            f.owner
                .direct_recovery_outcome(f.key, ViewerOutcome::ConnectionLost, None, f.now),
            Ok(false),
            "limit {secs}s cannot start first 2s retry"
        );
        assert_eq!(f.owner.direct_recovery_snapshot(f.key, f.now), None);
        f.owner.cleanup_complete(f.key).unwrap();
        assert!(f.owner.take_direct_recovery_ends().is_empty());
    }

    // Fill `MAX_REQUESTS` recovering direct leases whose initial attempts are already cleaned up;
    // the next direct `open()` must fail with `Error::Capacity`.
    let now = Instant::now();
    let mut owner = Owner::new().unwrap();
    for index in 0..MAX_REQUESTS {
        let conn = owner.accept_terminal(now).unwrap();
        let key = owner
            .open(conn, RequestId::new().unwrap(), RequestMode::Direct, now)
            .unwrap();
        let win = WindowBinding {
            window: WindowId::new().unwrap(),
            renderer: RendererEpoch(index as u64 + 1),
        };
        owner
            .authenticated_admission(key, win, now + Duration::from_secs(30), now)
            .unwrap();
        owner.window_ready(key, win, now).unwrap();
        owner.first_frame(key, win, now).unwrap();
        let transfer = owner.propose_transfer(key, now).unwrap();
        let ready = owner
            .window_accepts_ownership(key, win, transfer, RecoveryLimit::from_secs(Some(0)), now)
            .unwrap();
        owner.release(conn, key, ready.key.transfer, now).unwrap();
        owner.terminal_eof(conn, now);
        owner.admission_lost(key, now).unwrap();
        assert_eq!(
            owner.direct_recovery_outcome(key, ViewerOutcome::ConnectionLost, None, now),
            Ok(true)
        );
        owner.cleanup_complete(key).unwrap();
    }
    let extra = owner.accept_terminal(now).unwrap();
    assert_eq!(
        owner.open(extra, RequestId::new().unwrap(), RequestMode::Direct, now),
        Err(Error::Capacity)
    );
}
