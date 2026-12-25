//! Registration bookkeeping for the Windows DNS-SD backend. Native callbacks carry an integer
//! token instead of a pointer, so an unexpected, repeated, or late callback can only update a
//! slot that still exists and never reaches freed memory. It holds no native handles, so its
//! rules are tested on every platform.
#![cfg_attr(not(windows), allow(dead_code))]
use super::PublicationState;
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Slot {
    /// Latest registration status. A later failure, such as a conflict, replaces a success.
    registered: Option<bool>,
    /// Whether the system ever reported the service as announced.
    announced: bool,
    deregistering: bool,
    withdrawn: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Step {
    /// The system has not reported the outcome this step depends on yet.
    Wait,
    Deregister,
    /// Nothing is announced and no further callback is expected; native state may be freed.
    Release,
}

impl Slot {
    fn complete(&mut self, succeeded: bool) {
        if self.deregistering {
            self.withdrawn = true;
        } else {
            self.registered = Some(succeeded);
            self.announced |= succeeded;
        }
    }
    pub(super) fn state(&self) -> PublicationState {
        match self.registered {
            None => PublicationState::Pending,
            Some(true) => PublicationState::Available,
            Some(false) => PublicationState::Unavailable,
        }
    }
    pub(super) fn retire_step(&self) -> Step {
        if self.withdrawn || (self.registered == Some(false) && !self.announced) {
            Step::Release
        } else if self.deregistering || self.registered.is_none() {
            Step::Wait
        } else {
            Step::Deregister
        }
    }
}

/// Every registration the process has handed to the system, keyed by its callback token.
pub(super) struct Registry {
    slots: BTreeMap<usize, Slot>,
    last: usize,
}

impl Registry {
    pub(super) const fn new() -> Self {
        Self {
            slots: BTreeMap::new(),
            last: 0,
        }
    }
    /// Reserves a non-zero token, or `None` when tokens are exhausted.
    pub(super) fn insert(&mut self) -> Option<usize> {
        self.last = self.last.checked_add(1)?;
        self.slots.insert(self.last, Slot::default());
        Some(self.last)
    }
    /// Applies one native completion; tokens that were released are ignored.
    pub(super) fn complete(&mut self, token: usize, succeeded: bool) {
        if let Some(slot) = self.slots.get_mut(&token) {
            slot.complete(succeeded);
        }
    }
    pub(super) fn slot(&self, token: usize) -> Option<Slot> {
        self.slots.get(&token).copied()
    }
    /// Marks the next completion as the withdrawal. Call it before asking the system to
    /// deregister, because the completion may arrive before that call returns.
    pub(super) fn begin_deregister(&mut self, token: usize) {
        if let Some(slot) = self.slots.get_mut(&token) {
            slot.deregistering = true;
        }
    }
    /// Records that the system refused to deregister, and reports whether the registration
    /// can be released because it never announced anything.
    pub(super) fn refused(&mut self, token: usize) -> bool {
        let Some(slot) = self.slots.get_mut(&token) else {
            return true;
        };
        // A completion that raced the refused call was not a withdrawal.
        slot.deregistering = false;
        slot.withdrawn = false;
        slot.registered.is_some() && !slot.announced
    }
    pub(super) fn remove(&mut self, token: usize) {
        self.slots.remove(&token);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registered(registry: &mut Registry, succeeded: bool) -> usize {
        let token = registry.insert().unwrap();
        registry.complete(token, succeeded);
        token
    }

    #[test]
    fn tokens_are_non_zero_and_unique() {
        let mut registry = Registry::new();
        let first = registry.insert().unwrap();
        let second = registry.insert().unwrap();
        assert_ne!(first, 0);
        assert_ne!(first, second);
        registry.last = usize::MAX;
        assert_eq!(registry.insert(), None);
    }

    #[test]
    fn registration_reports_pending_then_the_latest_status() {
        let mut registry = Registry::new();
        let token = registry.insert().unwrap();
        assert_eq!(
            registry.slot(token).unwrap().state(),
            PublicationState::Pending
        );
        registry.complete(token, true);
        assert_eq!(
            registry.slot(token).unwrap().state(),
            PublicationState::Available
        );
        registry.complete(token, false);
        assert_eq!(
            registry.slot(token).unwrap().state(),
            PublicationState::Unavailable
        );
    }

    #[test]
    fn extra_registration_callbacks_never_count_as_withdrawal() {
        let mut registry = Registry::new();
        let token = registered(&mut registry, true);
        registry.complete(token, true);
        registry.complete(token, false);
        assert_eq!(
            registry.slot(token).unwrap().retire_step(),
            Step::Deregister
        );
        registry.begin_deregister(token);
        assert_eq!(registry.slot(token).unwrap().retire_step(), Step::Wait);
        registry.complete(token, true);
        assert_eq!(registry.slot(token).unwrap().retire_step(), Step::Release);
    }

    #[test]
    fn pending_registrations_wait_for_their_outcome_before_withdrawal() {
        let mut registry = Registry::new();
        let token = registry.insert().unwrap();
        assert_eq!(registry.slot(token).unwrap().retire_step(), Step::Wait);
        registry.complete(token, true);
        assert_eq!(
            registry.slot(token).unwrap().retire_step(),
            Step::Deregister
        );
    }

    #[test]
    fn only_never_announced_registrations_skip_deregistration() {
        let mut registry = Registry::new();
        let failed = registered(&mut registry, false);
        assert_eq!(registry.slot(failed).unwrap().retire_step(), Step::Release);
        let conflicted = registered(&mut registry, true);
        registry.complete(conflicted, false);
        assert_eq!(
            registry.slot(conflicted).unwrap().retire_step(),
            Step::Deregister
        );
    }

    #[test]
    fn refused_deregistration_is_retried_unless_nothing_was_announced() {
        let mut registry = Registry::new();
        let announced = registered(&mut registry, true);
        registry.begin_deregister(announced);
        assert!(!registry.refused(announced));
        assert_eq!(
            registry.slot(announced).unwrap().retire_step(),
            Step::Deregister
        );
        let pending = registry.insert().unwrap();
        registry.begin_deregister(pending);
        assert!(!registry.refused(pending), "it may still become announced");
        assert_eq!(registry.slot(pending).unwrap().retire_step(), Step::Wait);
        let failed = registered(&mut registry, false);
        registry.begin_deregister(failed);
        assert!(registry.refused(failed));
    }

    #[test]
    fn callbacks_for_released_tokens_are_ignored() {
        let mut registry = Registry::new();
        let token = registered(&mut registry, true);
        registry.remove(token);
        registry.complete(token, true);
        assert_eq!(registry.slot(token), None);
        assert!(registry.refused(token));
    }
}
