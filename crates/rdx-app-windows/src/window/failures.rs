//! Which failures of the chrome are written to the log.
//!
//! The chrome is refreshed, painted and ticked many times a second. A failure that repeats on
//! each of them is written once, not forty times a second, also while two steps fail in
//! turn, and a step that failed and then worked is written again when it fails again.

/// The failure each step that is failing now last wrote: the step, and its error code.
#[derive(Debug, Default)]
pub struct FailureLog {
    failing: Vec<(&'static str, i32)>,
}

impl FailureLog {
    /// Whether the outcome of `step` is to be written: `failure` is its error code, or None
    /// when it worked.
    pub fn should_write(&mut self, step: &'static str, failure: Option<i32>) -> bool {
        let known = self.failing.iter().position(|(failed, _)| *failed == step);
        match (failure, known) {
            (None, Some(index)) => {
                self.failing.swap_remove(index);
                false
            }
            (None, None) => false,
            (Some(code), Some(index)) => {
                std::mem::replace(&mut self.failing[index].1, code) != code
            }
            (Some(code), None) => {
                self.failing.push((step, code));
                true
            }
        }
    }
}
