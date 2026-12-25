//! When a QUALITY_REQUEST goes out (`docs/superpowers/specs/2026-10-07-quality-controls-design.md`,
//! "Wire", Rates): at once on the first change, then at most every 250 ms while the values
//! change, and once a second for the report. A pure rule on the core's clock: the session's
//! thread asks it whether a request is due and tells it what went out.
//!
//! A host is held to 32 `control` signals a second of every kind together, so the requests
//! stay at four a second however fast a shell changes its settings; the newest settings win,
//! and the last of them always goes out.

use std::time::Duration;

/// While the settings change, a request at most this often.
pub(crate) const CHANGE_INTERVAL: Duration = Duration::from_millis(250);
/// With nothing changed, the request again this often, for its receive report.
pub(crate) const REPORT_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Default)]
pub(crate) struct Sender {
    /// The serial of the request that went out last, and when.
    sent: Option<(u16, Duration)>,
}

impl Sender {
    /// When the request with `serial` is due.
    pub(crate) fn due_at(&self, serial: u16) -> Duration {
        match self.sent {
            None => Duration::ZERO,
            Some((sent, at)) if sent != serial => at + CHANGE_INTERVAL,
            Some((_, at)) => at + REPORT_INTERVAL,
        }
    }

    pub(crate) fn is_due(&self, serial: u16, now: Duration) -> bool {
        now >= self.due_at(serial)
    }

    /// The request with `serial` went out at `now`.
    pub(crate) fn sent(&mut self, serial: u16, now: Duration) {
        self.sent = Some((serial, now));
    }
}

/// The serial after `serial`: it wraps, and is never 0, which a state says before it applied
/// any request.
pub(crate) fn next_serial(serial: u16) -> u16 {
    match serial.wrapping_add(1) {
        0 => 1,
        next => next,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn ms(value: u64) -> Duration {
        Duration::from_millis(value)
    }

    /// Runs the session loop's turn once a millisecond from `from` to `to`, with the serial
    /// `serial_at` gives, and returns each request that went out: when, and its serial.
    fn run(
        sender: &mut Sender,
        from: u64,
        to: u64,
        serial_at: impl Fn(u64) -> u16,
    ) -> Vec<(u64, u16)> {
        let mut sent = Vec::new();
        for at in from..=to {
            let serial = serial_at(at);
            if sender.is_due(serial, ms(at)) {
                sender.sent(serial, ms(at));
                sent.push((at, serial));
            }
        }
        sent
    }

    /// The spec's sender row: a hundred changes in one second go out as at most four
    /// requests, and the last value is delivered once the interval allows.
    #[test]
    fn a_hundred_changes_in_a_second_go_out_as_four_requests_and_then_the_last_value() {
        let mut sender = Sender::default();
        // The session's first request, a while before the changes start.
        sender.sent(1, ms(0));
        // A change every 10 ms from 1000 ms to 1990 ms: serials 2 to 101.
        let serial_at = |at: u64| match at {
            ..1000 => 1,
            1000..2000 => 2 + ((at - 1000) / 10) as u16,
            _ => 101,
        };
        let sent = run(&mut sender, 1, 3200, serial_at);
        let in_the_second: Vec<_> = sent
            .iter()
            .filter(|(at, _)| (1000..2000).contains(at))
            .collect();
        assert_eq!(in_the_second.len(), 4, "{sent:?}");
        assert_eq!(
            in_the_second[0],
            &(1000, 2),
            "the first change goes at once"
        );
        // The last value goes once the interval after the last request allows, and then
        // only the report follows, once a second.
        assert_eq!(
            sent.iter().find(|(_, serial)| *serial == 101),
            Some(&(2000, 101))
        );
        assert_eq!(&sent[sent.len() - 2..], [(2000, 101), (3000, 101)]);
    }

    #[test]
    fn the_first_request_goes_at_once_and_a_quiet_session_reports_once_a_second() {
        let mut sender = Sender::default();
        assert_eq!(sender.due_at(1), Duration::ZERO);
        let sent = run(&mut sender, 500, 3600, |_| 1);
        assert_eq!(sent, [(500, 1), (1500, 1), (2500, 1), (3500, 1)]);
        // A change goes at once when the last request is 250 ms old, and waits the rest of
        // the 250 ms when it is younger.
        assert_eq!(run(&mut sender, 3750, 3750, |_| 2), [(3750, 2)]);
        assert_eq!(run(&mut sender, 3800, 4000, |_| 3), [(4000, 3)]);
    }

    #[test]
    fn a_serial_wraps_past_zero() {
        assert_eq!(next_serial(1), 2);
        assert_eq!(next_serial(u16::MAX), 1);
    }
}
