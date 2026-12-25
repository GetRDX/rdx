//! Desktop capture and input smoke test for the interactive session. `--rate` (P2 of the
//! Windows Direct host design) instead measures how fast frames arrive: with `--seconds N` (at
//! least 16, default 30) a window changes colour at the display's refresh rate for `N - 11`
//! seconds, then the desktop is left still. It prints one JSON line of numbers: the arrival
//! rate and gaps while moving, and the frames that arrive during the last 10 still seconds.
//! Capture here is the one that serves WebRTC, capped at 60 frames a second.

#[cfg(not(windows))]
fn main() {
    eprintln!("Windows is required");
    std::process::exit(2);
}

#[cfg(windows)]
mod windows {
    use rdx_input::{Action, Button, Edge, KeyTransition, PhysicalKey, Point};
    use rdx_win_desktop::{BgraFrame, Capture, DesktopError, InputLease};
    use std::{
        ffi::c_void,
        sync::atomic::{AtomicBool, Ordering},
        time::{Duration, Instant},
    };

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct Receipts {
        key_down: u32,
        key_up: u32,
        moves: u32,
        button_down: u32,
        button_up: u32,
        wheel: u32,
    }

    unsafe extern "C" {
        fn rdx_fixture_open() -> *mut c_void;
        fn rdx_fixture_close(window: *mut c_void);
        fn rdx_fixture_is_foreground(window: *mut c_void) -> i32;
        fn rdx_fixture_pump(milliseconds: u32);
        fn rdx_fixture_center(window: *mut c_void, x: *mut i32, y: *mut i32) -> i32;
        fn rdx_fixture_titlebar_point(window: *mut c_void, x: *mut i32, y: *mut i32) -> i32;
        fn rdx_fixture_blue(window: *mut c_void);
        fn rdx_fixture_receipts(output: *mut Receipts);
        fn rdx_fixture_step(window: *mut c_void);
        fn rdx_fixture_refresh_hz() -> u32;
    }

    struct Fixture(*mut c_void);

    impl Fixture {
        fn open() -> Result<Self, String> {
            let window = unsafe { rdx_fixture_open() };
            if window.is_null() {
                Err("fixture window unavailable".into())
            } else {
                Ok(Self(window))
            }
        }

        fn pump(&self, milliseconds: u32) {
            unsafe { rdx_fixture_pump(milliseconds) };
        }

        fn is_foreground(&self) -> bool {
            unsafe { rdx_fixture_is_foreground(self.0) == 1 }
        }

        fn center(&self) -> Result<(i32, i32), String> {
            let (mut x, mut y) = (0, 0);
            if unsafe { rdx_fixture_center(self.0, &mut x, &mut y) } == 1 {
                Ok((x, y))
            } else {
                Err("fixture center unavailable".into())
            }
        }

        fn titlebar_point(&self) -> Result<(i32, i32), String> {
            let (mut x, mut y) = (0, 0);
            if unsafe { rdx_fixture_titlebar_point(self.0, &mut x, &mut y) } == 1 {
                Ok((x, y))
            } else {
                Err("fixture title bar unavailable".into())
            }
        }

        /// Changes the window once per display refresh, returning when it has been shown.
        fn step(&self) {
            unsafe { rdx_fixture_step(self.0) };
        }

        fn receipts(&self) -> Receipts {
            let mut result = Receipts::default();
            unsafe { rdx_fixture_receipts(&mut result) };
            result
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            unsafe { rdx_fixture_close(self.0) };
        }
    }

    fn sample(frame: &BgraFrame, x: i32, y: i32) -> Option<[u8; 4]> {
        let column = usize::try_from(x.checked_sub(frame.geometry.left)?).ok()?;
        let row = usize::try_from(y.checked_sub(frame.geometry.top)?).ok()?;
        if column >= frame.geometry.width as usize || row >= frame.geometry.height as usize {
            return None;
        }
        let offset = (row * frame.geometry.width as usize + column) * 4;
        frame.pixels[offset..offset + 4].try_into().ok()
    }

    fn wait_color(capture: &Capture, fixture: &Fixture, blue: bool) -> Result<u64, String> {
        let (x, y) = fixture.center()?;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            fixture.pump(20);
            if let Some(frame) = capture
                .next(Duration::from_millis(200))
                .map_err(|e| e.to_string())?
            {
                if frame.pixels.len() != frame.geometry.byte_len().map_err(|e| e.to_string())? {
                    return Err("frame length mismatch".into());
                }
                if let Some(pixel) = sample(&frame, x, y) {
                    let matches = if blue {
                        pixel[0] > pixel[2].saturating_add(100)
                    } else {
                        pixel[2] > pixel[0].saturating_add(100)
                    };
                    if matches {
                        return Ok(frame.sequence);
                    }
                }
            }
        }
        Err("synthetic color did not appear in captured primary display".into())
    }

    fn point(capture: &Capture, x: i32, y: i32) -> Result<Point, String> {
        let geometry = capture.geometry();
        let local_x = x.checked_sub(geometry.left).ok_or("x overflow")?;
        let local_y = y.checked_sub(geometry.top).ok_or("y overflow")?;
        if local_x < 0
            || local_y < 0
            || local_x >= geometry.width as i32
            || local_y >= geometry.height as i32
        {
            return Err("fixture is outside primary display".into());
        }
        Ok(Point {
            x: (u64::try_from(local_x).unwrap() * 65535 / u64::from((geometry.width - 1).max(1)))
                as u16,
            y: (u64::try_from(local_y).unwrap() * 65535 / u64::from((geometry.height - 1).max(1)))
                as u16,
        })
    }

    fn wait_receipt(fixture: &Fixture, predicate: impl Fn(Receipts) -> bool) -> Result<(), String> {
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            fixture.pump(20);
            if predicate(fixture.receipts()) {
                return Ok(());
            }
        }
        Err("native input receipt timed out".into())
    }

    fn reject_nonclient(window: usize, action: Action) -> Result<(), String> {
        let mut input = InputLease::start_test_window(window).map_err(|e| e.to_string())?;
        let result = input.apply(action);
        input.stop().map_err(|e| e.to_string())?;
        if matches!(result, Err(DesktopError::Unavailable)) {
            Ok(())
        } else {
            Err("nonclient input was not rejected".into())
        }
    }

    const STILL: Duration = Duration::from_secs(10);
    /// Frames of the last motion still arrive after it stops; they are not counted as still.
    const SETTLE: Duration = Duration::from_secs(1);
    const RATE_CAP_FPS: u8 = 60;

    fn percentile(sorted: &[u64], fraction: f64) -> u64 {
        sorted
            .get(((sorted.len().saturating_sub(1)) as f64 * fraction).round() as usize)
            .copied()
            .unwrap_or(0)
    }

    /// `--seconds N`, else 30.
    fn seconds_argument() -> Result<u64, String> {
        let arguments: Vec<String> = std::env::args().collect();
        let Some(position) = arguments.iter().position(|arg| arg == "--seconds") else {
            return Ok(30);
        };
        arguments
            .get(position + 1)
            .and_then(|text| text.parse().ok())
            .ok_or_else(|| "--seconds takes a whole number".to_string())
    }

    /// Frame arrival while a window changes at the display's refresh rate, then while nothing
    /// changes. Frames are taken by their own thread, so a slow main loop loses none.
    fn rate(seconds: u64) -> Result<(), String> {
        let total = Duration::from_secs(seconds);
        if total < STILL + SETTLE + Duration::from_secs(5) {
            return Err("--rate needs --seconds of at least 16".into());
        }
        let fixture = Fixture::open()?;
        fixture.pump(300);
        let mut capture = Capture::start(RATE_CAP_FPS).map_err(|e| e.to_string())?;
        let geometry = capture.geometry();
        let started = Instant::now();
        let moving_until = started + total - STILL - SETTLE;
        let still_from = moving_until + SETTLE;
        let stopped = AtomicBool::new(false);
        let frames = std::thread::scope(|scope| -> Result<Vec<(Instant, u64)>, String> {
            let reader = scope.spawn(|| {
                let mut frames = Vec::new();
                while !stopped.load(Ordering::Acquire) {
                    match capture.next(Duration::from_millis(100)) {
                        Ok(Some(frame)) => frames.push((frame.captured_at, frame.sequence)),
                        Ok(None) => (),
                        Err(error) => return Err(error.to_string()),
                    }
                }
                Ok(frames)
            });
            while Instant::now() < moving_until {
                fixture.step();
            }
            while Instant::now() < started + total {
                fixture.pump(50);
            }
            stopped.store(true, Ordering::Release);
            reader.join().map_err(|_| "reader panicked".to_string())?
        })?;
        capture.stop().map_err(|e| e.to_string())?;
        let moving: Vec<_> = frames
            .iter()
            .filter(|(at, _)| *at <= moving_until)
            .collect();
        let still = frames.iter().filter(|(at, _)| *at > still_from).count();
        let mut gaps: Vec<u64> = moving
            .windows(2)
            .map(|pair| pair[1].0.duration_since(pair[0].0).as_micros() as u64)
            .collect();
        gaps.sort_unstable();
        let moving_seconds = (total - STILL - SETTLE).as_secs_f64();
        let skipped = moving
            .first()
            .zip(moving.last())
            .map_or(0, |(first, last)| {
                (last.1 - first.1 + 1).saturating_sub(moving.len() as u64)
            });
        println!(
            "{{\"probe\":\"duplication_rate\",\"width\":{},\"height\":{},\"display_hz\":{},\"capture_cap_fps\":{RATE_CAP_FPS},\"moving\":{{\"seconds\":{moving_seconds:.0},\"frames\":{},\"per_second\":{:.1},\"gap_us\":{{\"p50\":{},\"p99\":{},\"max\":{}}},\"skipped\":{skipped}}},\"still\":{{\"seconds\":{},\"frames\":{still}}}}}",
            geometry.width,
            geometry.height,
            unsafe { rdx_fixture_refresh_hz() },
            moving.len(),
            moving.len() as f64 / moving_seconds,
            percentile(&gaps, 0.5),
            percentile(&gaps, 0.99),
            gaps.last().copied().unwrap_or(0),
            STILL.as_secs(),
        );
        Ok(())
    }

    pub fn run() -> Result<(), String> {
        if std::env::args().any(|arg| arg == "--rate") {
            return rate(seconds_argument()?);
        }
        if std::env::args().any(|arg| arg == "--probe-headless") {
            if !matches!(Capture::start(30), Err(DesktopError::Unavailable)) {
                return Err("headless capture did not fail closed".into());
            }
            if !matches!(
                InputLease::start_test_window(0),
                Err(DesktopError::Unavailable)
            ) {
                return Err("invalid input target did not fail closed".into());
            }
            if let Ok(fixture) = Fixture::open() {
                if !matches!(
                    InputLease::start_test_window(fixture.0 as usize),
                    Err(DesktopError::Unavailable)
                ) {
                    return Err("session 0 accepted a test window for input".into());
                }
            }
            println!("headless capture and input unavailable");
            return Ok(());
        }

        let fixture = Fixture::open()?;
        fixture.pump(100);
        let mut capture = Capture::start(30).map_err(|e| e.to_string())?;
        let first = wait_color(&capture, &fixture, false)?;
        unsafe { rdx_fixture_blue(fixture.0) };
        let second = wait_color(&capture, &fixture, true)?;
        if second <= first {
            return Err("frame sequence did not advance".into());
        }

        let (x, y) = fixture.center()?;
        let center = point(&capture, x, y)?;
        let drag = point(&capture, x + 30, y + 20)?;
        let (title_x, title_y) = fixture.titlebar_point()?;
        let title_bar = point(&capture, title_x, title_y)?;
        reject_nonclient(fixture.0 as usize, Action::Move(title_bar))?;
        reject_nonclient(
            fixture.0 as usize,
            Action::Button {
                button: Button::Primary,
                edge: Edge::Down,
                point: title_bar,
            },
        )?;
        reject_nonclient(
            fixture.0 as usize,
            Action::Wheel {
                point: title_bar,
                horizontal: 0,
                vertical: 120,
            },
        )?;
        let key = PhysicalKey::new(0x04).unwrap();
        let mut input =
            InputLease::start_test_window(fixture.0 as usize).map_err(|e| e.to_string())?;
        let baseline = fixture.receipts();
        input
            .apply(Action::Key {
                key,
                transition: KeyTransition::Down,
            })
            .map_err(|e| e.to_string())?;
        wait_receipt(&fixture, |r| r.key_down > baseline.key_down)?;
        input
            .apply(Action::Key {
                key,
                transition: KeyTransition::Up,
            })
            .map_err(|e| e.to_string())?;
        wait_receipt(&fixture, |r| r.key_up > baseline.key_up)?;
        input.apply(Action::Move(drag)).map_err(|e| e.to_string())?;
        fixture.pump(100);
        let move_baseline = fixture.receipts();
        input
            .apply(Action::Move(center))
            .map_err(|e| e.to_string())?;
        wait_receipt(&fixture, |r| r.moves > move_baseline.moves)?;
        input
            .apply(Action::Button {
                button: Button::Primary,
                edge: Edge::Down,
                point: center,
            })
            .map_err(|e| e.to_string())?;
        wait_receipt(&fixture, |r| r.button_down > baseline.button_down)?;
        input.apply(Action::Move(drag)).map_err(|e| e.to_string())?;
        input
            .apply(Action::Button {
                button: Button::Primary,
                edge: Edge::Up,
                point: drag,
            })
            .map_err(|e| e.to_string())?;
        wait_receipt(&fixture, |r| {
            r.button_up > baseline.button_up && r.moves > baseline.moves + 1
        })?;
        input
            .apply(Action::Wheel {
                point: center,
                horizontal: 0,
                vertical: 120,
            })
            .map_err(|e| e.to_string())?;
        wait_receipt(&fixture, |r| r.wheel > baseline.wheel)?;
        input.stop().map_err(|e| e.to_string())?;

        let before_expiry = fixture.receipts();
        let mut expiry =
            InputLease::start_test_window(fixture.0 as usize).map_err(|e| e.to_string())?;
        expiry
            .apply(Action::Key {
                key,
                transition: KeyTransition::Down,
            })
            .map_err(|e| e.to_string())?;
        wait_receipt(&fixture, |r| r.key_down > before_expiry.key_down)?;
        wait_receipt(&fixture, |r| r.key_up > before_expiry.key_up)?;
        expiry.stop().map_err(|e| e.to_string())?;

        let before_stop = fixture.receipts();
        let mut stopped =
            InputLease::start_test_window(fixture.0 as usize).map_err(|e| e.to_string())?;
        stopped
            .apply(Action::Key {
                key,
                transition: KeyTransition::Down,
            })
            .map_err(|e| e.to_string())?;
        wait_receipt(&fixture, |r| r.key_down > before_stop.key_down)?;
        stopped.stop().map_err(|e| e.to_string())?;
        wait_receipt(&fixture, |r| r.key_up > before_stop.key_up)?;

        let before_focus_loss = fixture.receipts();
        let mut focus_loss =
            InputLease::start_test_window(fixture.0 as usize).map_err(|e| e.to_string())?;
        focus_loss
            .apply(Action::Key {
                key,
                transition: KeyTransition::Down,
            })
            .map_err(|e| e.to_string())?;
        focus_loss
            .apply(Action::Button {
                button: Button::Primary,
                edge: Edge::Down,
                point: center,
            })
            .map_err(|e| e.to_string())?;
        wait_receipt(&fixture, |r| {
            r.key_down > before_focus_loss.key_down && r.button_down > before_focus_loss.button_down
        })?;
        let covering = Fixture::open()?;
        covering.pump(100);
        if !covering.is_foreground() {
            return Err("covering fixture did not take foreground focus".into());
        }
        if !matches!(
            InputLease::start_test_window(fixture.0 as usize),
            Err(DesktopError::Unavailable)
        ) {
            return Err("background test target accepted input".into());
        }
        wait_receipt(&covering, |r| r.key_up > 0 && r.button_up > 0)?;
        if !matches!(focus_loss.stop(), Err(DesktopError::CleanupUncertain)) {
            return Err("focus-loss release did not report uncertainty".into());
        }
        drop(covering);
        capture.stop().map_err(|e| e.to_string())?;
        println!("primary BGRA changed; key, pointer, drag, wheel, expiry, stop, nonclient guard, and focus-loss releases received");
        Ok(())
    }
}

#[cfg(windows)]
fn main() {
    if let Err(error) = windows::run() {
        eprintln!("{error}");
        std::process::exit(1);
    }
}
