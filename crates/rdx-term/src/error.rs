//! The helper's own refusals, written as error frames (`TmuxRPCError` in the Node helper).
//!
//! A message is a fixed sentence: it never carries pane bytes, tmux's stderr, paths, host or
//! user names.

use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelperError {
    pub code: &'static str,
    pub message: String,
    /// The helper cannot go on serving this client.
    pub fatal: bool,
}

impl HelperError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            fatal: false,
        }
    }

    pub fn fatal(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            fatal: true,
            ..Self::new(code, message)
        }
    }
}

impl fmt::Display for HelperError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for HelperError {}
