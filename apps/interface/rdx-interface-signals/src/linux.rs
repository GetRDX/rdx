//! Linux: the XDG settings portal (`org.freedesktop.portal.Settings`) through ashpd, on the
//! async-io runtime GPUI's Linux backend already takes it with. The `org.freedesktop.appearance`
//! keys come first; GNOME's own keys answer where a portal lacks them. Linux has no
//! transparency setting, forced colours or system colour scheme, so those stay `None`.
//!
//! Every portal call shares one deadline of about a second, so a missing session bus or portal
//! gives `None`, never a hang.

use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ashpd::desktop::settings::{ColorScheme, Contrast, ReducedMotion, Settings};
use futures_lite::{FutureExt as _, StreamExt as _};

use crate::Reading;

const DEADLINE: Duration = Duration::from_secs(1);
const GNOME_INTERFACE: &str = "org.gnome.desktop.interface";
const GNOME_A11Y_INTERFACE: &str = "org.gnome.desktop.a11y.interface";
const APPEARANCE: &str = "org.freedesktop.appearance";
/// The namespaces whose changes may change a [`Reading`].
const WATCHED: [&str; 3] = [APPEARANCE, GNOME_INTERFACE, GNOME_A11Y_INTERFACE];

/// `future`'s output, or `None` once `deadline` has passed.
async fn by<T>(deadline: Instant, future: impl Future<Output = T>) -> Option<T> {
    async { Some(future.await) }
        .or(async {
            async_io::Timer::at(deadline).await;
            None
        })
        .await
}

/// An answer that arrived in time and succeeded.
fn ok<T>(answer: Option<ashpd::Result<T>>) -> Option<T> {
    answer.and_then(Result::ok)
}

pub(crate) fn read() -> Reading {
    async_io::block_on(read_portal(Instant::now() + DEADLINE))
}

async fn read_portal(deadline: Instant) -> Reading {
    let Some(Ok(settings)) = by(deadline, Settings::new()).await else {
        return Reading::default();
    };
    let dark = ok(by(deadline, settings.color_scheme()).await).and_then(|scheme| match scheme {
        ColorScheme::PreferDark => Some(true),
        ColorScheme::PreferLight => Some(false),
        ColorScheme::NoPreference => None,
    });
    let mut increased_contrast =
        ok(by(deadline, settings.contrast()).await).map(|contrast| contrast == Contrast::High);
    if increased_contrast.is_none() {
        increased_contrast = ok(by(
            deadline,
            settings.read::<bool>(GNOME_A11Y_INTERFACE, "high-contrast"),
        )
        .await);
    }
    let portal_motion = ok(by(deadline, settings.reduced_motion()).await)
        .map(|motion| motion == ReducedMotion::ReducedMotion);
    let gnome_animations = match portal_motion {
        Some(_) => None,
        None => ok(by(
            deadline,
            settings.read::<bool>(GNOME_INTERFACE, "enable-animations"),
        )
        .await),
    };
    let accent = ok(by(deadline, settings.accent_color()).await)
        .and_then(|c| crate::rgb_from_unit(c.red(), c.green(), c.blue()));
    let text_scale = ok(by(
        deadline,
        settings.read::<f64>(GNOME_INTERFACE, "text-scaling-factor"),
    )
    .await)
    .and_then(crate::text_scale);
    Reading {
        dark,
        increased_contrast,
        reduce_motion: crate::reduce_motion_from(portal_motion, gnome_animations),
        accent,
        text_scale,
        ..Reading::default()
    }
}

/// A thread that follows the portal's `SettingChanged` signal. Dropping the Watch closes the
/// stop channel, which ends the thread's wait, and joins the thread.
pub(crate) struct Watch {
    stop: Option<async_channel::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

pub(crate) fn watch(on_change: Arc<dyn Fn() + Send + Sync>) -> std::io::Result<Watch> {
    let (stop, stopped) = async_channel::bounded::<()>(1);
    let (ready, is_ready) = std::sync::mpsc::sync_channel::<std::io::Result<()>>(1);
    let thread = std::thread::Builder::new()
        .name("rdx-interface-signals-watch".to_owned())
        .spawn(move || async_io::block_on(follow(on_change, stopped, ready)))?;
    let watch = Watch {
        stop: Some(stop),
        thread: Some(thread),
    };
    // A thread that ended before saying it was ready is treated as a failed start; `watch`
    // then drops, which joins it.
    match is_ready.recv() {
        Ok(Ok(())) => Ok(watch),
        Ok(Err(error)) => Err(error),
        Err(_) => Err(std::io::Error::other(
            "the settings watch thread ended before it started",
        )),
    }
}

async fn follow(
    on_change: Arc<dyn Fn() + Send + Sync>,
    stopped: async_channel::Receiver<()>,
    ready: std::sync::mpsc::SyncSender<std::io::Result<()>>,
) {
    let deadline = Instant::now() + DEADLINE;
    let not_started = || {
        std::io::Error::new(
            std::io::ErrorKind::NotConnected,
            "the settings portal did not answer within a second",
        )
    };
    // `watch` waits on the receiver until one of these is sent, so a send cannot fail.
    let Some(settings) = ok(by(deadline, Settings::new()).await) else {
        let _ = ready.send(Err(not_started()));
        return;
    };
    let Some(mut changes) = ok(by(deadline, settings.receive_setting_changed()).await) else {
        let _ = ready.send(Err(not_started()));
        return;
    };
    if ready.send(Ok(())).is_err() {
        return;
    }
    loop {
        // `recv` ends with an error once the Watch drops its sender; nothing is ever sent.
        // `or` polls its first future first, so the stop goes first: a stream that is always
        // ready would otherwise starve it, and the Watch's drop would wait on its join forever.
        let next = async {
            let _ = stopped.recv().await;
            None
        }
        .or(async { changes.next().await.map(Some) })
        .await;
        match next {
            Some(Some(setting)) if WATCHED.contains(&setting.namespace()) => on_change(),
            Some(Some(_)) => {}
            // The stream ended (the bus went away) or the Watch was dropped.
            Some(None) | None => return,
        }
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(thread) = self.thread.take() {
            // A panic in `on_change` ended the thread; there is nothing to clean up after it,
            // and a drop cannot report it.
            let _ = thread.join();
        }
    }
}
