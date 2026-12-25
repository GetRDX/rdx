//! When the viewer tells the host the size of its view (`rdx_input::viewport`, "The viewer
//! sends ... only when the rounded size changes, after 250 ms without further change and at
//! most four times a second").
//!
//! A host captures at the size it is told and pays a key frame for every change, and it ends
//! a session that sends it more than 32 `control` signals in a second, counted where it
//! reads them: after a stalled connection they arrive together. So the newest size wins,
//! nothing is sent while a size is still changing, and the session loop sends no size while
//! the one before it is not yet written.

use rdx_input::viewport::{Viewport, MAX_VIEWPORT_EDGE};
use std::time::Duration;

/// A changed size must stand this long before it is sent.
const SETTLE: Duration = Duration::from_millis(250);
/// At most four a second.
const MIN_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Default)]
pub(crate) struct ViewportSender {
    /// The newest size the shell reported, and since when it stands.
    wanted: Option<(Viewport, Duration)>,
    /// The last size sent, and when.
    sent: Option<(Viewport, Duration)>,
}

impl ViewportSender {
    /// The view has this size in device pixels; 0 by 0 asks for the display's native size.
    /// A size the wire does not carry is ignored: a host ends the session on one.
    pub(crate) fn request(&mut self, width: u16, height: u16, now: Duration) {
        let is_edge = |edge: u16| (1..=MAX_VIEWPORT_EDGE).contains(&edge);
        let viewport = match (width, height) {
            (0, 0) => Viewport::Native,
            _ if is_edge(width) && is_edge(height) => Viewport::Pixels { width, height },
            _ => return,
        };
        if self.wanted.map(|(wanted, _)| wanted) != Some(viewport) {
            self.wanted = Some((viewport, now));
        }
    }

    /// The newest size the shell reported in pixels, for the probe's record of the view and
    /// the window fit of the quality controls. None for the native size.
    pub(crate) fn wanted_size(&self) -> Option<(u16, u16)> {
        match self.wanted? {
            (Viewport::Pixels { width, height }, _) => Some((width, height)),
            (Viewport::Native, _) => None,
        }
    }

    /// When the size to send is due. None while there is nothing to send.
    pub(crate) fn due_at(&self) -> Option<Duration> {
        let (wanted, since) = self.wanted?;
        match self.sent {
            // The first size goes at once: the host captures at its own until then.
            None => Some(since),
            Some((sent, _)) if sent == wanted => None,
            Some((_, sent_at)) => Some((since + SETTLE).max(sent_at + MIN_INTERVAL)),
        }
    }

    /// The size to send now, if one is due.
    pub(crate) fn due(&self, now: Duration) -> Option<Viewport> {
        let is_due = self.due_at().is_some_and(|at| now >= at);
        self.wanted.filter(|_| is_due).map(|(wanted, _)| wanted)
    }

    /// `viewport` went out now.
    pub(crate) fn sent(&mut self, viewport: Viewport, now: Duration) {
        self.sent = Some((viewport, now));
    }

    /// The session joined its host again: the host it now has was told no size, and the
    /// newest one goes at once.
    pub(crate) fn unsent(&mut self) {
        self.sent = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn ms(value: u64) -> Duration {
        Duration::from_millis(value)
    }

    fn pixels(width: u16, height: u16) -> Viewport {
        Viewport::Pixels { width, height }
    }

    /// Sends what is due at `now`, as the session loop does.
    fn send(sender: &mut ViewportSender, now: Duration) -> Option<Viewport> {
        let due = sender.due(now)?;
        sender.sent(due, now);
        Some(due)
    }

    #[test]
    fn the_first_size_goes_at_once_and_a_change_only_once_it_stood_for_250_ms() {
        let mut sender = ViewportSender::default();
        assert_eq!(send(&mut sender, ms(0)), None, "no size is known");
        sender.request(1280, 800, ms(10));
        assert_eq!(send(&mut sender, ms(10)), Some(pixels(1280, 800)));
        sender.request(1280, 800, ms(500));
        assert_eq!(sender.due_at(), None, "the same size is not sent again");

        // A drag: the size changes every 50 ms and nothing goes out until it stands.
        for step in 0..10u16 {
            let now = ms(1000 + u64::from(step) * 50);
            sender.request(1300 + step, 800, now);
            assert_eq!(send(&mut sender, now), None, "{step}");
        }
        assert_eq!(sender.due_at(), Some(ms(1450 + 250)));
        assert_eq!(send(&mut sender, ms(1699)), None);
        assert_eq!(send(&mut sender, ms(1700)), Some(pixels(1309, 800)));
        assert_eq!(send(&mut sender, ms(1701)), None, "sent once");
    }

    #[test]
    fn sizes_go_out_at_most_four_a_second_and_one_the_wire_cannot_carry_never() {
        let mut sender = ViewportSender::default();
        sender.request(800, 600, ms(0));
        send(&mut sender, ms(0));
        // A size that stood long enough, right after a send: it still waits out the interval.
        sender.request(900, 600, ms(1));
        send(&mut sender, ms(251));
        sender.request(1000, 600, ms(252));
        sender.request(1000, 600, ms(400));
        assert_eq!(
            sender.due_at(),
            Some(ms(502)),
            "from when the size first stood"
        );
        assert_eq!(send(&mut sender, ms(502)), Some(pixels(1000, 600)));

        for (width, height) in [(0, 600), (800, 0), (16385, 600), (800, 16385)] {
            sender.request(width, height, ms(1000));
            assert_eq!(sender.due_at(), None, "{width} by {height}");
        }
        sender.request(16384, 1, ms(2000));
        assert_eq!(send(&mut sender, ms(2250)), Some(pixels(16384, 1)));
        sender.request(0, 0, ms(3000));
        assert_eq!(send(&mut sender, ms(3250)), Some(Viewport::Native));
    }
}
