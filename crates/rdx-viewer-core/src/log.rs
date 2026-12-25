//! The core's log lines, through the sink its shell supplies.
//!
//! A line holds reason names, path classes and counts, and never an address, a device or
//! host name, a node id, key material or anything of real input. Attempt lifecycle and
//! session state changes are logged at notice, because a field problem is debugged from
//! them. What can repeat is limited to one line per 10 s with a count.

use crate::facade::{LogCategory, LogLevel, LogSink};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

const REPEAT_AFTER: Duration = Duration::from_secs(10);

pub(crate) struct Log {
    sink: Arc<dyn LogSink>,
    /// By line: when it was last written, and how often it was held back since.
    repeated: Mutex<HashMap<&'static str, (Duration, u32)>>,
}

impl Log {
    pub(crate) fn new(sink: Arc<dyn LogSink>) -> Self {
        Self {
            sink,
            repeated: Mutex::new(HashMap::new()),
        }
    }

    pub(crate) fn notice(&self, category: LogCategory, message: String) {
        self.sink.log(LogLevel::Notice, category, message);
    }

    pub(crate) fn error(&self, category: LogCategory, message: String) {
        self.sink.log(LogLevel::Error, category, message);
    }

    /// A line that may come again and again: `line` is written at most once per 10 s, with
    /// how many times it was held back in between.
    pub(crate) fn repeating(
        &self,
        level: LogLevel,
        category: LogCategory,
        line: &'static str,
        now: Duration,
    ) {
        let held_back = {
            let mut repeated = self.repeated.lock().unwrap_or_else(PoisonError::into_inner);
            match repeated.get_mut(line) {
                Some((last, held_back)) if now < *last + REPEAT_AFTER => {
                    *held_back += 1;
                    return;
                }
                Some(entry) => std::mem::replace(entry, (now, 0)).1,
                None => {
                    repeated.insert(line, (now, 0));
                    0
                }
            }
        };
        let message = match held_back {
            0 => line.to_owned(),
            count => format!("{line} ({count} more in the last 10 s)"),
        };
        self.sink.log(level, category, message);
    }
}
