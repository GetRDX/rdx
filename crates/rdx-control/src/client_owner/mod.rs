//! Serialized client lifecycle policy. Runtime adapters supply authenticated and
//! exact-window events and acknowledge cleanup.
mod ledger;
mod types;
#[cfg(target_os = "windows")]
mod windows_terminal;
pub mod wire;

pub use types::*;
#[cfg(target_os = "windows")]
pub use windows_terminal::WindowsTerminalClient;

use crate::ViewerOutcome;
use ledger::Ledger;
use std::{
    collections::{HashMap, VecDeque},
    time::Instant,
};
use wire::ErrorCode;

struct DirectLease {
    origin: AttemptKey,
    current: AttemptKey,
    /// What the window named when it took the session.
    limit: RecoveryLimit,
    state: DirectLeaseState,
}

#[derive(Clone, Copy)]
enum DirectLeaseState {
    Active,
    /// A deadline of None lasts until the window is closed.
    Recovering {
        deadline: Option<Instant>,
        retry_after: Instant,
        cleanup_confirmed: bool,
        retries_started: u8,
    },
    Retrying {
        deadline: Option<Instant>,
        retries_started: u8,
    },
    Ending(ViewerOutcome),
}

impl DirectLease {
    fn snapshot(&self, now: Instant) -> DirectRecoverySnapshot {
        let (phase, deadline, retry_after, retries_started) = match self.state {
            DirectLeaseState::Active => (DirectRecoveryPhase::Active, None, None, 0),
            DirectLeaseState::Recovering {
                deadline,
                retry_after,
                cleanup_confirmed,
                retries_started,
            } => {
                let phase = if !cleanup_confirmed {
                    DirectRecoveryPhase::Cleaning
                } else if retry_after > now {
                    DirectRecoveryPhase::Waiting
                } else {
                    DirectRecoveryPhase::Ready
                };
                (phase, deadline, Some(retry_after), retries_started)
            }
            DirectLeaseState::Retrying {
                deadline,
                retries_started,
            } => (
                DirectRecoveryPhase::Retrying,
                deadline,
                None,
                retries_started,
            ),
            DirectLeaseState::Ending(_) => (DirectRecoveryPhase::Ending, None, None, 0),
        };
        DirectRecoverySnapshot {
            origin: self.origin,
            current: self.current,
            phase,
            deadline,
            retry_after,
            retries_started,
        }
    }
}

struct Request {
    current: AttemptKey,
    mode: RequestMode,
    cleanup_confirmed: bool,
    renewal_sequence: u64,
}

struct Terminal {
    expires: Instant,
    request: Option<Request>,
}

#[derive(Clone, Copy)]
enum Transfer {
    Proposed { key: TransferKey, deadline: Instant },
    Ready { key: TransferKey, deadline: Instant },
    Committed(TransferKey),
}

impl Transfer {
    fn key(self) -> TransferKey {
        match self {
            Self::Proposed { key, .. } | Self::Ready { key, .. } | Self::Committed(key) => key,
        }
    }
}

struct Attempt {
    key: AttemptKey,
    phase: AttemptPhase,
    ownership: Ownership,
    phase_deadline: Option<Instant>,
    lease_deadline: Instant,
    window: Option<WindowBinding>,
    loaded: bool,
    first_frame: bool,
    transfer: Option<Transfer>,
    stop_reason: Option<StopReason>,
    /// The recovery limit its window named on accepting the session.
    recovery: RecoveryLimit,
}

impl Attempt {
    fn new(key: AttemptKey, mode: RequestMode, lease_deadline: Instant, now: Instant) -> Self {
        Self {
            key,
            phase: AttemptPhase::Starting,
            ownership: match mode {
                RequestMode::Direct => Ownership::TerminalOwned,
                RequestMode::Managed => Ownership::ManagedLease,
            },
            phase_deadline: Some(now + TRANSFER_DEADLINE),
            lease_deadline,
            window: None,
            loaded: false,
            first_frame: false,
            transfer: None,
            stop_reason: None,
            recovery: RecoveryLimit::default(),
        }
    }

    fn snapshot(&self) -> AttemptSnapshot {
        AttemptSnapshot {
            key: self.key,
            phase: self.phase,
            ownership: self.ownership,
            window: self.window,
            stop_reason: self.stop_reason,
            phase_deadline: self.phase_deadline,
            lease_deadline: self.lease_deadline,
        }
    }

    /// A retry of a recovery that gives up at `deadline`, or never. A GUI-owned attempt has
    /// no terminal lease, so without a deadline the phase's own stands in its place.
    fn gui_retry(key: AttemptKey, deadline: Option<Instant>, now: Instant) -> Self {
        let phase_deadline = deadline.map_or(now + TRANSFER_DEADLINE, |deadline| {
            (now + TRANSFER_DEADLINE).min(deadline)
        });
        let mut attempt = Self::new(key, RequestMode::Direct, phase_deadline, now);
        attempt.ownership = Ownership::GuiOwned;
        attempt.phase_deadline = Some(phase_deadline);
        attempt
    }
}

/// All calls must be serialized by the trusted Rust runtime. Time regressions
/// are clamped to the latest observation so stale events cannot revive a lease.
pub struct Owner {
    incarnation: OwnerInstance,
    phase: OwnerPhase,
    sequence: u64,
    last_now: Option<Instant>,
    terminals: HashMap<ConnectionId, Terminal>,
    queries: HashMap<ConnectionId, Instant>,
    attempts: HashMap<AttemptKey, Attempt>,
    direct_leases: HashMap<AttemptKey, DirectLease>,
    pending_recovery_ends: VecDeque<DirectRecoveryEnd>,
    prompts: HashMap<AttemptKey, PromptId>,
    ledger: Ledger,
}

impl Owner {
    pub fn new() -> Result<Self, Error> {
        Ok(Self {
            incarnation: OwnerInstance::new()?,
            phase: OwnerPhase::Accepting,
            sequence: 0,
            last_now: None,
            terminals: HashMap::new(),
            queries: HashMap::new(),
            attempts: HashMap::new(),
            direct_leases: HashMap::new(),
            pending_recovery_ends: VecDeque::new(),
            prompts: HashMap::new(),
            ledger: Ledger::default(),
        })
    }

    pub fn incarnation(&self) -> OwnerInstance {
        self.incarnation
    }
    pub fn phase(&self) -> OwnerPhase {
        self.phase
    }
    pub fn snapshot(&self, key: AttemptKey) -> Option<AttemptSnapshot> {
        self.attempts.get(&key).map(Attempt::snapshot)
    }
    pub fn stopping(&self) -> Vec<(AttemptKey, StopReason)> {
        self.attempts
            .values()
            .filter_map(|attempt| attempt.stop_reason.map(|reason| (attempt.key, reason)))
            .collect()
    }
    pub fn can_idle_exit(&self) -> bool {
        self.terminals.is_empty()
            && self.queries.is_empty()
            && self.attempts.is_empty()
            && self.direct_leases.is_empty()
            && self.pending_recovery_ends.is_empty()
    }

    pub fn direct_recovery_snapshot(
        &mut self,
        origin: AttemptKey,
        now: Instant,
    ) -> Option<DirectRecoverySnapshot> {
        let now = self.observe(now);
        self.direct_leases
            .get(&origin)
            .map(|lease| lease.snapshot(now))
    }

    pub fn take_direct_recovery_ends(&mut self) -> Vec<DirectRecoveryEnd> {
        self.pending_recovery_ends.drain(..).collect()
    }

    pub fn accept_terminal(&mut self, now: Instant) -> Result<ConnectionId, Error> {
        let now = self.observe(now);
        self.accepting()?;
        if self.terminals.len() + self.queries.len() >= MAX_REQUESTS {
            return Err(Error::Capacity);
        }
        let connection = self.next_connection()?;
        self.terminals.insert(
            connection,
            Terminal {
                expires: now + TERMINAL_LEASE,
                request: None,
            },
        );
        Ok(connection)
    }

    pub fn accept_result_query(&mut self, now: Instant) -> Result<ConnectionId, Error> {
        let now = self.observe(now);
        self.accepting()?;
        if self.queries.len() >= MAX_RESULT_QUERIES
            || self.terminals.len() + self.queries.len() >= MAX_REQUESTS
        {
            return Err(Error::Capacity);
        }
        let connection = self.next_connection()?;
        self.queries.insert(connection, now + QUERY_DEADLINE);
        Ok(connection)
    }

    pub fn discovery_renew(&mut self, connection: ConnectionId, now: Instant) -> Result<(), Error> {
        let now = self.observe(now);
        self.accepting()?;
        self.terminal(connection)?;
        self.terminals
            .get_mut(&connection)
            .ok_or(Error::Connection)?
            .expires = now + TERMINAL_LEASE;
        Ok(())
    }

    /// Keeps an agent's terminal for [`AGENT_LEASE`] from `now`: until when, for the runtime's
    /// own deadline.
    #[cfg(feature = "agent-mcp")]
    pub fn agent_renew(
        &mut self,
        connection: ConnectionId,
        now: Instant,
    ) -> Result<Instant, Error> {
        let now = self.observe(now);
        self.accepting()?;
        self.terminal(connection)?;
        let terminal = self
            .terminals
            .get_mut(&connection)
            .ok_or(Error::Connection)?;
        // A terminal's lease is its attempt's too: an agent is a terminal of its own.
        if terminal.request.is_some() {
            return Err(Error::AlreadyOpened);
        }
        terminal.expires = now + AGENT_LEASE;
        Ok(terminal.expires)
    }

    pub fn finish_managed(&mut self, connection: ConnectionId) -> Result<(), Error> {
        let terminal = self
            .terminals
            .get_mut(&connection)
            .ok_or(Error::Connection)?;
        if let Some(request) = &terminal.request {
            if request.mode != RequestMode::Managed || !request.cleanup_confirmed {
                return Err(Error::AlreadyOpened);
            }
        }
        terminal.request = None;
        Ok(())
    }

    pub fn open(
        &mut self,
        connection: ConnectionId,
        request: RequestId,
        mode: RequestMode,
        now: Instant,
    ) -> Result<AttemptKey, Error> {
        let now = self.observe(now);
        self.accepting()?;
        self.terminal(connection)?;
        if self.terminals[&connection].request.is_some() {
            return Err(Error::AlreadyOpened);
        }
        if self.terminals.values().any(|terminal| {
            terminal
                .request
                .as_ref()
                .is_some_and(|context| context.current.request == request)
        }) || self.attempts.keys().any(|key| key.request == request)
            || self.direct_leases.keys().any(|key| key.request == request)
        {
            return Err(Error::DuplicateRequest);
        }
        if self.attempts.len() >= MAX_ATTEMPTS {
            return Err(Error::Capacity);
        }
        if self.pending_recovery_ends.len() >= MAX_REQUESTS
            || (mode == RequestMode::Direct
                && self.direct_leases.len() + self.pending_recovery_ends.len() >= MAX_REQUESTS)
        {
            return Err(Error::Capacity);
        }
        let key = AttemptKey {
            owner: self.incarnation,
            request,
            number: self.next_attempt_number()?,
        };
        let terminal = self
            .terminals
            .get_mut(&connection)
            .ok_or(Error::Connection)?;
        terminal.request = Some(Request {
            current: key,
            mode,
            cleanup_confirmed: false,
            renewal_sequence: 0,
        });
        self.attempts
            .insert(key, Attempt::new(key, mode, terminal.expires, now));
        Ok(key)
    }

    pub fn managed_retry(
        &mut self,
        connection: ConnectionId,
        prior: AttemptKey,
        now: Instant,
    ) -> Result<AttemptKey, Error> {
        let now = self.observe(now);
        self.accepting()?;
        self.owned_request(connection, prior)?;
        let context = self.terminals[&connection]
            .request
            .as_ref()
            .ok_or(Error::Request)?;
        if context.mode != RequestMode::Managed || !context.cleanup_confirmed {
            return Err(Error::State);
        }
        if self.attempts.len() >= MAX_ATTEMPTS {
            return Err(Error::Capacity);
        }
        let key = AttemptKey {
            number: self.next_attempt_number()?,
            ..prior
        };
        let terminal = self
            .terminals
            .get_mut(&connection)
            .ok_or(Error::Connection)?;
        let context = terminal.request.as_mut().ok_or(Error::Request)?;
        context.current = key;
        context.cleanup_confirmed = false;
        self.attempts.insert(
            key,
            Attempt::new(key, RequestMode::Managed, terminal.expires, now),
        );
        Ok(key)
    }

    /// A GUI-owned retry keeps the original request and starts only after exact cleanup.
    pub fn direct_retry(&mut self, origin: AttemptKey, now: Instant) -> Result<AttemptKey, Error> {
        let now = self.observe(now);
        self.accepting()?;
        let lease = self.direct_leases.get(&origin).ok_or(Error::Request)?;
        let DirectLeaseState::Recovering {
            deadline,
            retry_after,
            cleanup_confirmed: true,
            retries_started,
        } = lease.state
        else {
            return Err(Error::State);
        };
        if deadline.is_some_and(|deadline| deadline <= now) {
            return Err(Error::Expired);
        }
        if retry_after > now {
            return Err(Error::State);
        }
        if self.attempts.len() >= MAX_ATTEMPTS {
            return Err(Error::Capacity);
        }
        let key = AttemptKey {
            number: self.next_attempt_number()?,
            ..origin
        };
        let lease = self.direct_leases.get_mut(&origin).ok_or(Error::Request)?;
        lease.current = key;
        // Without a deadline retries go on as long as the window stays open: the count
        // only picks the spacing, which is longest from the fourth on.
        lease.state = DirectLeaseState::Retrying {
            deadline,
            retries_started: retries_started.saturating_add(1),
        };
        self.attempts
            .insert(key, Attempt::gui_retry(key, deadline, now));
        Ok(key)
    }

    pub fn renew(
        &mut self,
        connection: ConnectionId,
        key: AttemptKey,
        sequence: u64,
        now: Instant,
    ) -> Result<(), Error> {
        let now = self.observe(now);
        self.owned_request(connection, key)?;
        let mode = self.terminals[&connection]
            .request
            .as_ref()
            .ok_or(Error::Request)?
            .mode;
        match self.attempts.get(&key) {
            Some(attempt) if attempt.ownership == Ownership::GuiOwned => return Err(Error::State),
            Some(attempt)
                if attempt.phase == AttemptPhase::Stopping && mode == RequestMode::Direct =>
            {
                return Err(Error::State)
            }
            None if mode == RequestMode::Direct => return Err(Error::State),
            _ => {}
        }
        let terminal = self
            .terminals
            .get_mut(&connection)
            .ok_or(Error::Connection)?;
        let context = terminal.request.as_mut().ok_or(Error::Request)?;
        if sequence <= context.renewal_sequence {
            return Err(Error::RenewalSequence);
        }
        context.renewal_sequence = sequence;
        terminal.expires = now + TERMINAL_LEASE;
        if let Some(attempt) = self.attempts.get_mut(&key) {
            if attempt.phase != AttemptPhase::Stopping {
                attempt.lease_deadline = terminal.expires;
            }
        }
        Ok(())
    }

    pub fn need_code(
        &mut self,
        key: AttemptKey,
        deadline: Instant,
        now: Instant,
    ) -> Result<PromptId, Error> {
        let now = self.observe(now);
        if deadline <= now {
            return Err(Error::Expired);
        }
        let attempt = self.attempts.get_mut(&key).ok_or(Error::Attempt)?;
        if attempt.ownership == Ownership::GuiOwned {
            return Err(Error::State);
        }
        if !matches!(
            attempt.phase,
            AttemptPhase::Starting | AttemptPhase::Connecting | AttemptPhase::Pairing
        ) {
            return Err(Error::State);
        }
        let prompt = PromptId::new()?;
        attempt.phase = AttemptPhase::WaitingForCode;
        attempt.phase_deadline = Some(deadline);
        self.prompts.insert(key, prompt);
        Ok(prompt)
    }

    pub fn code_supplied(
        &mut self,
        connection: ConnectionId,
        key: AttemptKey,
        prompt: PromptId,
        now: Instant,
    ) -> Result<(), Error> {
        let now = self.observe(now);
        self.owned_request(connection, key)?;
        let attempt = self.attempts.get_mut(&key).ok_or(Error::Attempt)?;
        if attempt.phase != AttemptPhase::WaitingForCode {
            return Err(Error::State);
        }
        if self.prompts.get(&key) != Some(&prompt) {
            return Err(Error::Binding);
        }
        self.prompts.remove(&key);
        attempt.phase = AttemptPhase::Pairing;
        attempt.phase_deadline = Some(now + TRANSFER_DEADLINE);
        Ok(())
    }

    pub fn connecting(
        &mut self,
        key: AttemptKey,
        deadline: Instant,
        now: Instant,
    ) -> Result<(), Error> {
        let now = self.observe(now);
        if deadline <= now {
            return Err(Error::Expired);
        }
        let attempt = self.attempts.get_mut(&key).ok_or(Error::Attempt)?;
        if !matches!(
            attempt.phase,
            AttemptPhase::Starting | AttemptPhase::Pairing
        ) {
            return Err(Error::State);
        }
        attempt.phase = AttemptPhase::Connecting;
        attempt.phase_deadline = Some(deadline);
        Ok(())
    }

    /// The caller must derive admission from the authenticated remote session.
    pub fn authenticated_admission(
        &mut self,
        key: AttemptKey,
        binding: WindowBinding,
        deadline: Instant,
        now: Instant,
    ) -> Result<(), Error> {
        let now = self.observe(now);
        if deadline <= now {
            return Err(Error::Expired);
        }
        let attempt = self.attempts.get_mut(&key).ok_or(Error::Attempt)?;
        if !matches!(
            attempt.phase,
            AttemptPhase::Starting | AttemptPhase::Pairing | AttemptPhase::Connecting
        ) {
            return Err(Error::State);
        }
        attempt.phase = AttemptPhase::Negotiating;
        attempt.phase_deadline = Some(deadline);
        attempt.window = Some(binding);
        attempt.loaded = false;
        attempt.first_frame = false;
        self.prompts.remove(&key);
        Ok(())
    }

    pub fn window_ready(
        &mut self,
        key: AttemptKey,
        binding: WindowBinding,
        now: Instant,
    ) -> Result<(), Error> {
        self.readiness(key, binding, true, now)
    }

    pub fn first_frame(
        &mut self,
        key: AttemptKey,
        binding: WindowBinding,
        now: Instant,
    ) -> Result<(), Error> {
        self.readiness(key, binding, false, now)
    }

    pub fn propose_transfer(&mut self, key: AttemptKey, now: Instant) -> Result<TransferId, Error> {
        let now = self.observe(now);
        let attempt = self.attempts.get_mut(&key).ok_or(Error::Attempt)?;
        if attempt.ownership != Ownership::TerminalOwned
            || attempt.phase != AttemptPhase::Negotiating
            || !attempt.loaded
            || !attempt.first_frame
        {
            return Err(Error::State);
        }
        let transfer = TransferId::new()?;
        let deadline = now + TRANSFER_DEADLINE;
        attempt.transfer = Some(Transfer::Proposed {
            key: TransferKey {
                owner: self.incarnation,
                attempt: key,
                transfer,
            },
            deadline,
        });
        attempt.phase = AttemptPhase::TransferPending;
        attempt.phase_deadline = Some(deadline);
        Ok(transfer)
    }

    /// The window takes the session, naming how long a recovery of it may last.
    pub fn window_accepts_ownership(
        &mut self,
        key: AttemptKey,
        binding: WindowBinding,
        transfer: TransferId,
        recovery: RecoveryLimit,
        now: Instant,
    ) -> Result<ReadyToTransfer, Error> {
        let now = self.observe(now);
        let attempt = self.attempts.get_mut(&key).ok_or(Error::Attempt)?;
        if attempt.phase != AttemptPhase::TransferPending {
            return Err(Error::State);
        }
        if attempt.window != Some(binding) {
            return Err(Error::Binding);
        }
        let Some(Transfer::Proposed {
            key: transfer_key,
            deadline,
        }) = attempt.transfer
        else {
            return Err(Error::State);
        };
        if transfer_key.transfer != transfer {
            return Err(Error::Binding);
        }
        if deadline <= now {
            return Err(Error::Expired);
        }
        let token = ResultToken::generate()?;
        let release_by = now + TRANSFER_DEADLINE;
        self.ledger.reserve(transfer_key, &token, release_by)?;
        attempt.transfer = Some(Transfer::Ready {
            key: transfer_key,
            deadline: release_by,
        });
        attempt.recovery = recovery;
        attempt.phase_deadline = Some(release_by);
        Ok(ReadyToTransfer {
            key: transfer_key,
            token,
            release_by,
        })
    }

    pub fn release(
        &mut self,
        connection: ConnectionId,
        key: AttemptKey,
        transfer: TransferId,
        now: Instant,
    ) -> Result<HistoricalResult, Error> {
        let now = self.observe(now);
        self.owned_request(connection, key)?;
        let historical = self.ledger.status(TransferKey {
            owner: self.incarnation,
            attempt: key,
            transfer,
        });
        if matches!(
            historical,
            HistoricalResult::Committed | HistoricalResult::NotCommitted
        ) {
            return Ok(historical);
        }
        let attempt = self.attempts.get_mut(&key).ok_or(Error::Attempt)?;
        let value = attempt.transfer.ok_or(Error::State)?;
        if value.key().transfer != transfer {
            return Err(Error::Binding);
        }
        if matches!(value, Transfer::Committed(_)) {
            return Ok(HistoricalResult::Committed);
        }
        if attempt.phase != AttemptPhase::TransferPending {
            return Err(Error::State);
        }
        let Transfer::Ready {
            key: transfer_key,
            deadline,
        } = value
        else {
            return Err(Error::State);
        };
        if deadline <= now {
            return Err(Error::Expired);
        }
        if !self.direct_leases.contains_key(&key)
            && self.direct_leases.len() + self.pending_recovery_ends.len() >= MAX_REQUESTS
        {
            return Err(Error::Capacity);
        }
        self.ledger
            .seal(transfer_key, HistoricalResult::Committed, now);
        attempt.transfer = Some(Transfer::Committed(transfer_key));
        attempt.ownership = Ownership::GuiOwned;
        attempt.phase = AttemptPhase::Active;
        attempt.phase_deadline = None;
        let limit = attempt.recovery;
        self.direct_leases.insert(
            key,
            DirectLease {
                origin: key,
                current: key,
                limit,
                state: DirectLeaseState::Active,
            },
        );
        Ok(HistoricalResult::Committed)
    }

    pub fn transfer_status(
        &mut self,
        connection: ConnectionId,
        key: TransferKey,
        now: Instant,
    ) -> Result<HistoricalResult, Error> {
        self.observe(now);
        self.owned_request(connection, key.attempt)?;
        Ok(self.ledger.status(key))
    }

    pub fn result_query(
        &mut self,
        connection: ConnectionId,
        key: TransferKey,
        token: &ResultToken,
        now: Instant,
    ) -> Result<HistoricalResult, Error> {
        self.observe(now);
        if self.queries.remove(&connection).is_none() {
            return Err(Error::Connection);
        }
        Ok(self.ledger.query(key, token))
    }

    pub fn cancel(
        &mut self,
        connection: ConnectionId,
        key: AttemptKey,
        now: Instant,
    ) -> Result<(), Error> {
        let now = self.observe(now);
        self.owned_request(connection, key)?;
        if self.attempts.get(&key).ok_or(Error::Attempt)?.ownership == Ownership::GuiOwned {
            return Err(Error::State);
        }
        self.stop(key, StopReason::Cancelled, now);
        Ok(())
    }

    pub fn terminal_eof(&mut self, connection: ConnectionId, now: Instant) {
        let now = self.observe(now);
        self.queries.remove(&connection);
        if let Some(terminal) = self.terminals.remove(&connection) {
            if let Some(request) = terminal.request {
                if self
                    .attempts
                    .get(&request.current)
                    .is_some_and(|attempt| attempt.ownership != Ownership::GuiOwned)
                {
                    self.stop(request.current, StopReason::TerminalEof, now);
                }
            }
        }
    }

    pub fn window_closed(
        &mut self,
        key: AttemptKey,
        binding: WindowBinding,
        now: Instant,
    ) -> Result<(), Error> {
        let now = self.observe(now);
        if self.attempts.get(&key).ok_or(Error::Attempt)?.window != Some(binding) {
            return Err(Error::Binding);
        }
        self.direct_leases.retain(|_, lease| lease.current != key);
        self.stop(key, StopReason::WindowClosed, now);
        Ok(())
    }

    pub fn admission_lost(&mut self, key: AttemptKey, now: Instant) -> Result<(), Error> {
        let now = self.observe(now);
        if !self.attempts.contains_key(&key) {
            return Err(Error::Attempt);
        }
        self.stop(key, StopReason::AdmissionLost, now);
        Ok(())
    }

    /// The runtime calls this after classifying the completed session outcome.
    /// Recovery never follows an intentional, remote, fatal, or uncertain end.
    pub fn direct_recovery_outcome(
        &mut self,
        key: AttemptKey,
        outcome: ViewerOutcome,
        error: Option<ErrorCode>,
        now: Instant,
    ) -> Result<bool, Error> {
        let now = self.observe(now);
        let attempt = self.attempts.get(&key).ok_or(Error::Attempt)?;
        let recoverable = attempt.ownership == Ownership::GuiOwned
            && attempt.phase == AttemptPhase::Stopping
            && matches!(
                (attempt.stop_reason, outcome, error),
                (
                    Some(StopReason::AdmissionLost),
                    ViewerOutcome::ConnectionLost,
                    None
                ) | (
                    Some(StopReason::AdmissionLost),
                    ViewerOutcome::ConnectionLost,
                    Some(
                        ErrorCode::Unavailable
                            | ErrorCode::Busy
                            | ErrorCode::Expired
                            | ErrorCode::ConnectionFailed,
                    ),
                ) | (
                    Some(StopReason::PhaseExpired),
                    ViewerOutcome::IntentionalDisconnect | ViewerOutcome::ConnectionLost,
                    Some(ErrorCode::Cancelled | ErrorCode::Expired),
                )
            );
        let origin = self
            .direct_leases
            .iter()
            .find_map(|(origin, lease)| (lease.current == key).then_some(*origin));
        let Some(origin) = origin else {
            return Ok(false);
        };
        if outcome == ViewerOutcome::CleanupUncertain {
            self.direct_leases.remove(&origin);
            return Ok(false);
        }
        let lease = self.direct_leases.get_mut(&origin).ok_or(Error::Request)?;
        if matches!(lease.state, DirectLeaseState::Ending(_)) {
            return Ok(false);
        }
        if !recoverable {
            if matches!(lease.state, DirectLeaseState::Active) {
                self.direct_leases.remove(&origin);
            } else {
                lease.state = DirectLeaseState::Ending(outcome);
            }
            return Ok(false);
        }
        // A retry that could not start before the deadline ends the recovery now, rather
        // than at the deadline.
        let starts_in_time = |deadline: Option<Instant>, retry_after: Instant| {
            deadline.is_none_or(|deadline| retry_after < deadline)
        };
        lease.state = match lease.state {
            DirectLeaseState::Active => {
                let deadline = lease.limit.deadline_from(now);
                let retry_after = now + direct_retry_spacing(0);
                if starts_in_time(deadline, retry_after) {
                    DirectLeaseState::Recovering {
                        deadline,
                        retry_after,
                        cleanup_confirmed: false,
                        retries_started: 0,
                    }
                } else {
                    self.direct_leases.remove(&origin);
                    return Ok(false);
                }
            }
            DirectLeaseState::Retrying {
                deadline,
                retries_started,
            } if starts_in_time(deadline, now + direct_retry_spacing(retries_started)) => {
                DirectLeaseState::Recovering {
                    deadline,
                    retry_after: now + direct_retry_spacing(retries_started),
                    cleanup_confirmed: false,
                    retries_started,
                }
            }
            DirectLeaseState::Recovering { .. } => return Ok(true),
            _ => {
                lease.state = DirectLeaseState::Ending(outcome);
                return Ok(false);
            }
        };
        Ok(true)
    }

    /// The original committed attempt identifies this lease across all retry attempts.
    pub fn cancel_direct_recovery(
        &mut self,
        origin: AttemptKey,
        now: Instant,
    ) -> Result<(), Error> {
        self.end_direct_recovery(origin, ViewerOutcome::IntentionalDisconnect, now)
    }

    /// A renderer failure ends the exact GUI-owned lease after its worker is cleaned up.
    pub fn abort_direct_recovery(&mut self, origin: AttemptKey, now: Instant) -> Result<(), Error> {
        self.end_direct_recovery(origin, ViewerOutcome::Fatal, now)
    }

    fn end_direct_recovery(
        &mut self,
        origin: AttemptKey,
        outcome: ViewerOutcome,
        now: Instant,
    ) -> Result<(), Error> {
        let now = self.observe(now);
        if origin.owner != self.incarnation {
            return Err(Error::Binding);
        }
        let Some(lease) = self.direct_leases.get(&origin) else {
            return Ok(());
        };
        if matches!(lease.state, DirectLeaseState::Ending(_)) {
            return Ok(());
        }
        let current = lease.current;
        let already_clean = matches!(
            lease.state,
            DirectLeaseState::Recovering {
                cleanup_confirmed: true,
                ..
            }
        );
        if already_clean {
            self.direct_leases.remove(&origin);
            self.pending_recovery_ends
                .push_back(DirectRecoveryEnd { origin, outcome });
        } else {
            self.direct_leases
                .get_mut(&origin)
                .ok_or(Error::Request)?
                .state = DirectLeaseState::Ending(outcome);
            self.stop(current, StopReason::Cancelled, now);
        }
        Ok(())
    }

    pub fn parent_eof(&mut self, now: Instant) {
        let now = self.observe(now);
        self.phase = OwnerPhase::Draining;
        let keys: Vec<_> = self.attempts.keys().copied().collect();
        for key in keys {
            self.stop(key, StopReason::ParentEof, now);
        }
        self.terminals.clear();
        self.queries.clear();
        self.direct_leases.clear();
        self.pending_recovery_ends.clear();
        self.finish_draining();
    }

    /// Called only after the runtime has reaped workers and released the attempt's resources.
    pub fn cleanup_complete(&mut self, key: AttemptKey) -> Result<(), Error> {
        let attempt = self.attempts.get(&key).ok_or(Error::Attempt)?;
        if attempt.phase != AttemptPhase::Stopping {
            return Err(Error::State);
        }
        self.attempts.remove(&key);
        self.prompts.remove(&key);
        let mut ended = Vec::new();
        for lease in self.direct_leases.values_mut() {
            if lease.current == key {
                if let DirectLeaseState::Recovering {
                    cleanup_confirmed, ..
                } = &mut lease.state
                {
                    *cleanup_confirmed = true;
                }
                if let DirectLeaseState::Ending(outcome) = lease.state {
                    ended.push(DirectRecoveryEnd {
                        origin: lease.origin,
                        outcome,
                    });
                }
            }
        }
        self.direct_leases.retain(|_, lease| {
            lease.current != key || matches!(lease.state, DirectLeaseState::Recovering { .. })
        });
        self.pending_recovery_ends.extend(ended);
        for terminal in self.terminals.values_mut() {
            if let Some(request) = &mut terminal.request {
                if request.current == key {
                    request.cleanup_confirmed = true;
                }
            }
        }
        self.finish_draining();
        Ok(())
    }

    pub fn advance(&mut self, now: Instant) {
        self.observe(now);
    }

    fn observe(&mut self, now: Instant) -> Instant {
        let now = self.last_now.map_or(now, |last| last.max(now));
        self.last_now = Some(now);
        let expired_leases: Vec<_> = self
            .direct_leases
            .iter()
            .filter_map(|(origin, lease)| match lease.state {
                DirectLeaseState::Recovering {
                    deadline: Some(deadline),
                    cleanup_confirmed,
                    ..
                } if deadline <= now => Some((*origin, lease.current, cleanup_confirmed)),
                DirectLeaseState::Retrying {
                    deadline: Some(deadline),
                    ..
                } if deadline <= now => Some((*origin, lease.current, false)),
                _ => None,
            })
            .collect();
        for (origin, current, already_clean) in expired_leases {
            if already_clean {
                self.direct_leases.remove(&origin);
                self.pending_recovery_ends.push_back(DirectRecoveryEnd {
                    origin,
                    outcome: ViewerOutcome::ConnectionLost,
                });
            } else if let Some(lease) = self.direct_leases.get_mut(&origin) {
                lease.state = DirectLeaseState::Ending(ViewerOutcome::ConnectionLost);
            }
            self.stop(current, StopReason::PhaseExpired, now);
        }
        let expired: Vec<_> = self
            .attempts
            .values()
            .filter_map(|attempt| {
                if attempt.phase == AttemptPhase::Stopping {
                    return None;
                }
                if attempt.ownership != Ownership::GuiOwned && attempt.lease_deadline <= now {
                    Some((attempt.key, StopReason::LeaseExpired))
                } else if attempt
                    .phase_deadline
                    .is_some_and(|deadline| deadline <= now)
                {
                    Some((attempt.key, StopReason::PhaseExpired))
                } else {
                    None
                }
            })
            .collect();
        for (key, reason) in expired {
            self.stop(key, reason, now);
        }
        self.ledger.advance(now);
        self.terminals.retain(|_, terminal| terminal.expires > now);
        self.queries.retain(|_, deadline| *deadline > now);
        now
    }

    fn stop(&mut self, key: AttemptKey, reason: StopReason, now: Instant) {
        if let Some(attempt) = self.attempts.get_mut(&key) {
            if attempt.phase == AttemptPhase::Stopping {
                return;
            }
            attempt.phase = AttemptPhase::Stopping;
            attempt.stop_reason = Some(reason);
            attempt.phase_deadline = None;
            self.prompts.remove(&key);
            if let Some(transfer) = attempt.transfer {
                self.ledger
                    .seal(transfer.key(), HistoricalResult::NotCommitted, now);
            }
        }
    }

    fn readiness(
        &mut self,
        key: AttemptKey,
        binding: WindowBinding,
        loaded: bool,
        now: Instant,
    ) -> Result<(), Error> {
        self.observe(now);
        let attempt = self.attempts.get_mut(&key).ok_or(Error::Attempt)?;
        if attempt.phase != AttemptPhase::Negotiating {
            return Err(Error::State);
        }
        if attempt.window != Some(binding) {
            return Err(Error::Binding);
        }
        if loaded {
            attempt.loaded = true;
        } else {
            attempt.first_frame = true;
        }
        if attempt.ownership != Ownership::TerminalOwned && attempt.loaded && attempt.first_frame {
            attempt.phase = AttemptPhase::Active;
            attempt.phase_deadline = None;
            if let Some(lease) = self
                .direct_leases
                .values_mut()
                .find(|lease| lease.current == key)
            {
                lease.state = DirectLeaseState::Active;
            }
        }
        Ok(())
    }

    fn accepting(&self) -> Result<(), Error> {
        if self.phase == OwnerPhase::Accepting {
            Ok(())
        } else {
            Err(Error::Draining)
        }
    }

    fn next_attempt_number(&mut self) -> Result<AttemptNumber, Error> {
        self.sequence = self.sequence.checked_add(1).ok_or(Error::Capacity)?;
        Ok(AttemptNumber(self.sequence))
    }

    fn next_connection(&mut self) -> Result<ConnectionId, Error> {
        self.sequence = self.sequence.checked_add(1).ok_or(Error::Capacity)?;
        Ok(ConnectionId {
            owner: self.incarnation,
            sequence: self.sequence,
        })
    }

    fn terminal(&mut self, connection: ConnectionId) -> Result<(), Error> {
        if self.queries.remove(&connection).is_some() {
            return Err(Error::Role);
        }
        if self.terminals.contains_key(&connection) {
            Ok(())
        } else {
            Err(Error::Connection)
        }
    }

    fn owned_request(&mut self, connection: ConnectionId, key: AttemptKey) -> Result<(), Error> {
        self.terminal(connection)?;
        let context = self.terminals[&connection]
            .request
            .as_ref()
            .ok_or(Error::Request)?;
        if context.current == key {
            Ok(())
        } else {
            Err(Error::Binding)
        }
    }

    fn finish_draining(&mut self) {
        if self.phase == OwnerPhase::Draining && self.attempts.is_empty() {
            self.phase = OwnerPhase::Closed;
        }
    }
}

#[cfg(test)]
mod tests;
