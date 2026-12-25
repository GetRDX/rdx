//! The app's `log` logger: warnings and errors from any crate (the signals crate's among them),
//! one line each on standard error. Nothing below a warning is kept.

use log::{Level, LevelFilter, Log, Metadata, Record};

struct StderrLogger;

static LOGGER: StderrLogger = StderrLogger;

/// Installs the logger, once, before anything logs.
pub fn install() {
    if let Err(error) = log::set_logger(&LOGGER) {
        eprintln!("Warnings are not shown: {error}");
        return;
    }
    log::set_max_level(LevelFilter::Warn);
}

impl Log for StderrLogger {
    fn enabled(&self, metadata: &Metadata) -> bool {
        metadata.level() <= Level::Warn
    }

    fn log(&self, record: &Record) {
        if self.enabled(record.metadata()) {
            eprintln!("{}", line(record));
        }
    }

    fn flush(&self) {}
}

/// One record as one line: its level, where it came from, and its words, each line break in
/// them a space.
fn line(record: &Record) -> String {
    let words = record.args().to_string().replace(['\r', '\n'], " ");
    format!("{} {}: {words}", record.level(), record.target())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A message that breaks lines still takes one line, so the next one cannot pass for a
    /// line of it.
    #[test]
    fn a_record_is_one_line() {
        let said = line(
            &Record::builder()
                .level(Level::Warn)
                .target("rdx_interface_signals")
                .args(format_args!("the watch ended\r\nnothing follows"))
                .build(),
        );
        assert_eq!(
            said,
            "WARN rdx_interface_signals: the watch ended  nothing follows"
        );
    }
}
