//! Device-list refresh pacing shared by the terminal interface and the app.
use rdx_session::Changes;
use std::time::Duration;

/// Device discovery repeats this long after the previous discovery result arrived.
pub const REFRESH_INTERVAL: Duration = Duration::from_secs(15);

/// Calls `notify` for each change, until it says the interface is gone. The changes are
/// already given out at most once a second.
pub async fn forward(mut changes: Changes, mut notify: impl FnMut() -> bool) {
    loop {
        changes.changed().await;
        if !notify() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tokio::sync::mpsc;

    /// A tick of the local Tailscale reaches the interface, a flood of them arrives at the
    /// pace `Changes` gives them out at, and the watch ends with the interface.
    #[tokio::test(start_paused = true)]
    async fn each_change_is_told_to_the_interface_at_most_once_a_second_until_it_is_gone() {
        let (tick, ticked) = mpsc::channel(1);
        let began = tokio::time::Instant::now();
        let times = Arc::new(Mutex::new(Vec::new()));
        let told = times.clone();
        let watch = tokio::spawn(forward(Changes::new(ticked), move || {
            let mut told = told.lock().unwrap();
            told.push(began.elapsed());
            // The interface is gone at the third.
            told.len() < 3
        }));
        for _ in 0..2500 {
            let _ = tick.try_send(());
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        assert!(watch.is_finished(), "the watch outlived the interface");
        let times = times.lock().unwrap();
        let gaps: Vec<_> = times.windows(2).map(|pair| pair[1] - pair[0]).collect();
        assert_eq!(times.len(), 3);
        assert!(
            gaps.iter().all(|gap| *gap >= Duration::from_secs(1)),
            "{times:?}"
        );
    }
}
