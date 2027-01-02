use gpui::{App, Context, Global, Pixels, Subscription, Task, px};
use std::time::{Duration, Instant};

const DEFAULT_INTERVAL: Duration = Duration::from_millis(500);
const PAUSE_DELAY: Duration = Duration::from_millis(300);
pub(crate) const CURSOR_WIDTH: Pixels = px(1.);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CursorBlink {
    interval: Duration,
    idle_timeout: Option<Duration>,
}

impl CursorBlink {
    pub const fn steady() -> Self {
        Self {
            interval: Duration::ZERO,
            idle_timeout: None,
        }
    }

    pub const fn blinking(interval: Duration) -> Self {
        Self {
            interval,
            idle_timeout: None,
        }
    }

    pub const fn with_idle_timeout(mut self, timeout: Duration) -> Self {
        self.idle_timeout = Some(timeout);
        self
    }

    pub fn interval(&self) -> Option<Duration> {
        (!self.interval.is_zero()).then_some(self.interval)
    }

    pub fn idle_timeout(&self) -> Option<Duration> {
        self.interval().and(self.idle_timeout)
    }

    pub fn is_steady(&self) -> bool {
        self.interval.is_zero()
    }

    pub(crate) fn normalized(self) -> Self {
        if self.is_steady() {
            Self::steady()
        } else {
            self
        }
    }
}

impl Default for CursorBlink {
    fn default() -> Self {
        Self::blinking(DEFAULT_INTERVAL)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct CursorBlinkGlobal(CursorBlink);

impl Global for CursorBlinkGlobal {}

pub fn set_cursor_blink(policy: CursorBlink, cx: &mut App) {
    let normalized = policy.normalized();
    if cx
        .try_global::<CursorBlinkGlobal>()
        .is_some_and(|current| current.0 == normalized)
    {
        return;
    }
    cx.set_global(CursorBlinkGlobal(normalized));
}

pub(crate) fn init_global(cx: &mut App) {
    if !cx.has_global::<CursorBlinkGlobal>() {
        cx.set_global(CursorBlinkGlobal(CursorBlink::default()));
    }
}

fn current_policy(cx: &App) -> CursorBlink {
    cx.try_global::<CursorBlinkGlobal>()
        .map(|global| global.0)
        .unwrap_or_default()
        .normalized()
}

pub(crate) struct BlinkCursor {
    visible: bool,
    paused: bool,
    epoch: usize,
    last_activity: Option<Instant>,
    policy: CursorBlink,
    _task: Task<()>,
    _policy_subscription: Subscription,
}

impl BlinkCursor {
    pub(crate) fn new(cx: &mut Context<Self>) -> Self {
        Self {
            visible: false,
            paused: false,
            epoch: 0,
            last_activity: None,
            policy: current_policy(cx),
            _task: Task::ready(()),
            _policy_subscription: cx.observe_global::<CursorBlinkGlobal>(|this, cx| {
                let policy = current_policy(cx);
                if policy == this.policy {
                    return;
                }
                this.policy = policy;
                if this.last_activity.is_some() {
                    this.epoch = this.epoch.wrapping_add(1);
                    this.set_visible(true, cx);
                    this.schedule(cx);
                }
            }),
        }
    }

    pub(crate) fn start(&mut self, cx: &mut Context<Self>) {
        self.epoch = self.epoch.wrapping_add(1);
        self.last_activity = Some(cx.background_executor().now());
        self.paused = false;
        self.set_visible(true, cx);
        self.schedule(cx);
    }

    pub(crate) fn stop(&mut self, cx: &mut Context<Self>) {
        self.epoch = self.epoch.wrapping_add(1);
        self.last_activity = None;
        self.paused = false;
        self._task = Task::ready(());
        self.set_visible(false, cx);
    }

    pub(crate) fn pause(&mut self, cx: &mut Context<Self>) {
        if self.last_activity.is_none() {
            return;
        }
        self.epoch = self.epoch.wrapping_add(1);
        self.last_activity = Some(cx.background_executor().now());
        self.paused = true;
        self.set_visible(true, cx);
        self.schedule(cx);
    }

    pub(crate) fn visible(&self) -> bool {
        self.visible
    }

    fn set_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        if self.visible != visible {
            self.visible = visible;
            cx.notify();
        }
    }

    fn blink_delay(&self, cx: &App) -> Option<Duration> {
        let last_activity = self.last_activity?;
        let elapsed = cx
            .background_executor()
            .now()
            .saturating_duration_since(last_activity);
        compute_blink_delay(self.policy, self.paused, elapsed)
    }
}

pub(crate) fn compute_blink_delay(
    policy: CursorBlink,
    paused: bool,
    elapsed: Duration,
) -> Option<Duration> {
    let interval = policy.interval()?;
    let delay = if paused && elapsed < PAUSE_DELAY {
        PAUSE_DELAY - elapsed
    } else {
        interval
    };
    match policy.idle_timeout() {
        Some(timeout) if elapsed >= timeout => None,
        Some(timeout) => Some(delay.min(timeout - elapsed)),
        None => Some(delay),
    }
}

impl BlinkCursor {
    fn schedule(&mut self, cx: &mut Context<Self>) {
        self._task = Task::ready(());
        let Some(delay) = self.blink_delay(cx) else {
            self.paused = false;
            self.set_visible(true, cx);
            return;
        };
        let epoch = self.epoch;
        let timer = cx.background_executor().timer(delay);
        self._task = cx.spawn(async move |this, cx| {
            timer.await;
            _ = this.update(cx, |this, cx| {
                if epoch != this.epoch {
                    return;
                }
                if this.blink_delay(cx).is_some() {
                    this.paused = false;
                    this.set_visible(!this.visible, cx);
                }
                this.schedule(cx);
            });
        });
    }
}
