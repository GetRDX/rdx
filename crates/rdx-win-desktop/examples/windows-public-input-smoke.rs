#[cfg(not(windows))]
fn main() {}

#[cfg(windows)]
mod windows {
    use rdx_input::{Grant, Point, ReceiveOutcome, SessionEpoch};
    use rdx_win_desktop::{Capture, DesktopError, PublicInputWorker};
    use std::{
        ffi::c_void,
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
        fn rdx_fixture_pump(milliseconds: u32);
        fn rdx_fixture_center(window: *mut c_void, x: *mut i32, y: *mut i32) -> i32;
        fn rdx_fixture_receipts(output: *mut Receipts);
    }
    struct Fixture(*mut c_void);
    impl Drop for Fixture {
        fn drop(&mut self) {
            unsafe { rdx_fixture_close(self.0) };
        }
    }
    impl Fixture {
        fn open() -> Result<Self, String> {
            let window = unsafe { rdx_fixture_open() };
            if window.is_null() {
                Err("fixture unavailable".into())
            } else {
                Ok(Self(window))
            }
        }
        fn pump(&self, millis: u32) {
            unsafe { rdx_fixture_pump(millis) };
        }
        fn receipts(&self) -> Receipts {
            let mut value = Receipts::default();
            unsafe { rdx_fixture_receipts(&mut value) };
            value
        }
        fn center(&self) -> Result<(i32, i32), String> {
            let (mut x, mut y) = (0, 0);
            if unsafe { rdx_fixture_center(self.0, &mut x, &mut y) } != 1 {
                return Err("fixture center unavailable".into());
            }
            Ok((x, y))
        }
        fn wait(&self, predicate: impl Fn(Receipts) -> bool) -> Result<(), String> {
            self.wait_within(Duration::from_secs(2), predicate)
        }
        fn wait_within(
            &self,
            limit: Duration,
            predicate: impl Fn(Receipts) -> bool,
        ) -> Result<(), String> {
            let until = Instant::now() + limit;
            while Instant::now() < until {
                self.pump(20);
                if predicate(self.receipts()) {
                    return Ok(());
                }
            }
            let value = self.receipts();
            Err(format!("receipt timed out: key_down={} key_up={} moves={} button_down={} button_up={} wheel={}",
                value.key_down, value.key_up, value.moves, value.button_down, value.button_up, value.wheel))
        }
    }
    fn packet(grant: Grant, sequence: u64, kind: u8, body: &[u8]) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(30 + body.len());
        bytes.extend_from_slice(b"RDXI");
        bytes.push(1);
        bytes.push(kind);
        bytes.extend_from_slice(&grant.epoch.get().to_be_bytes());
        bytes.extend_from_slice(&grant.token.get().to_be_bytes());
        bytes.extend_from_slice(&sequence.to_be_bytes());
        bytes.extend_from_slice(body);
        bytes
    }
    fn point(capture: &Capture, x: i32, y: i32) -> Result<Point, String> {
        let g = capture.geometry();
        let x = x.checked_sub(g.left).ok_or("x outside capture")?;
        let y = y.checked_sub(g.top).ok_or("y outside capture")?;
        if x < 0 || y < 0 || x >= g.width as i32 || y >= g.height as i32 {
            return Err("fixture outside capture".into());
        }
        Ok(Point {
            x: (u64::try_from(x).unwrap() * 65535 / u64::from((g.width - 1).max(1))) as u16,
            y: (u64::try_from(y).unwrap() * 65535 / u64::from((g.height - 1).max(1))) as u16,
        })
    }
    pub fn run() -> Result<(), String> {
        if std::env::args().any(|arg| arg == "--probe-headless") {
            if !matches!(Capture::start(30), Err(DesktopError::Unavailable)) {
                return Err("session 0 capture accepted".into());
            }
            println!("headless_public_input_fail_closed");
            return Ok(());
        }
        let fixture = Fixture::open()?;
        fixture.pump(100);
        let mut capture = Capture::start(30).map_err(|e| e.to_string())?;
        let until = Instant::now() + Duration::from_secs(5);
        let binding = loop {
            if Instant::now() >= until {
                return Err("capture binding timed out".into());
            }
            fixture.pump(10);
            if let Some(frame) = capture
                .next(Duration::from_millis(100))
                .map_err(|e| e.to_string())?
            {
                if let Ok(binding) = capture.binding_after_frame(&frame) {
                    break binding;
                }
            }
        };
        let (x, y) = fixture.center()?;
        let at = point(&capture, x, y)?;
        let mut worker = PublicInputWorker::start(binding, SessionEpoch::new(7).unwrap())
            .map_err(|e| e.to_string())?;
        worker.connected(true).map_err(|e| e.to_string())?;
        let grant = worker
            .take_grant()
            .map_err(|e| e.to_string())?
            .ok_or("grant missing")?;
        worker
            .enqueue(&packet(grant, 1, 1, &[]))
            .map_err(|e| e.to_string())?;
        let baseline = fixture.receipts();
        let mut move_body = Vec::new();
        move_body.extend_from_slice(&at.x.to_be_bytes());
        move_body.extend_from_slice(&at.y.to_be_bytes());
        worker
            .enqueue(&packet(grant, 2, 4, &move_body))
            .map_err(|e| e.to_string())?;
        worker
            .enqueue(&packet(grant, 3, 6, &[0, 4, 1]))
            .map_err(|e| e.to_string())?;
        let mut button = vec![0, 1];
        button.extend_from_slice(&move_body);
        worker
            .enqueue(&packet(grant, 4, 5, &button))
            .map_err(|e| e.to_string())?;
        button[1] = 0;
        worker
            .enqueue(&packet(grant, 5, 5, &button))
            .map_err(|e| e.to_string())?;
        let mut wheel = move_body.clone();
        wheel.extend_from_slice(&0i16.to_be_bytes());
        wheel.extend_from_slice(&120i16.to_be_bytes());
        worker
            .enqueue(&packet(grant, 6, 7, &wheel))
            .map_err(|e| e.to_string())?;
        fixture.wait(|r| {
            r.moves > baseline.moves
                && r.key_down > baseline.key_down
                && r.button_down > baseline.button_down
                && r.button_up > baseline.button_up
                && r.wheel > baseline.wheel
        })?;
        fixture.pump(1200);
        fixture.wait(|r| r.key_up > baseline.key_up)?;
        let before_stale = fixture.receipts().key_down;
        let after_expiry = worker.enqueue(&packet(grant, 7, 6, &[0, 4, 1]));
        if matches!(after_expiry, Ok(ReceiveOutcome::Applied)) {
            return Err("expired worker applied stale input".into());
        }
        fixture.pump(100);
        if fixture.receipts().key_down != before_stale {
            return Err("stale input reached fixture".into());
        }
        // An expired lease ends with its epoch, not with the worker: the next one is granted.
        let grant = next_lease(&worker, grant)?;
        let mut button_down = vec![0, 1];
        button_down.extend_from_slice(&move_body);
        let held = hold_and_revoke(&fixture, &worker, grant, &button_down)?;
        // A worker the host is done with releases what its lease holds at once: it has ended
        // well before its 100 ms idle wait would have run out.
        let stopping = Instant::now();
        worker.stop(Duration::from_millis(50)).map_err(|e| {
            format!(
                "stop with a held key: {e} after {} ms",
                stopping.elapsed().as_millis()
            )
        })?;
        fixture.wait(|r| r.key_down > held.key_down && r.key_up > held.key_up)?;
        capture.stop().map_err(|e| e.to_string())?;
        println!(
            "public_input_receipts pointer key button wheel held_release clean_stop lease_revoked"
        );
        Ok(())
    }

    /// The lease after one ended: granted at once, under a newer epoch, and armed by its Reset.
    fn next_lease(worker: &PublicInputWorker, ended: Grant) -> Result<Grant, String> {
        let grant = worker
            .take_grant()
            .map_err(|e| format!("next lease refused: {e}"))?
            .ok_or("next lease not granted at once")?;
        if grant.epoch.get() <= ended.epoch.get() {
            return Err("next lease kept the ended epoch".into());
        }
        applied(worker, grant, 1, 1, &[], "next lease's reset")?;
        Ok(grant)
    }

    fn applied(
        worker: &PublicInputWorker,
        grant: Grant,
        sequence: u64,
        kind: u8,
        body: &[u8],
        what: &str,
    ) -> Result<(), String> {
        match worker.enqueue(&packet(grant, sequence, kind, body)) {
            Ok(ReceiveOutcome::Applied) => Ok(()),
            other => Err(format!("{what} not applied: {other:?}")),
        }
    }

    /// A Direct attempt ends while the viewer holds a key and the primary button: revoking the
    /// lease releases both on the desktop, nothing stamped under the ended lease applies
    /// afterwards, and the next attempt's lease types again. It ends with a key just pressed
    /// in that lease, for the worker's stop to release, and the receipts from before it.
    fn hold_and_revoke(
        fixture: &Fixture,
        worker: &PublicInputWorker,
        grant: Grant,
        button_down: &[u8],
    ) -> Result<Receipts, String> {
        let baseline = fixture.receipts();
        applied(worker, grant, 2, 6, &[0, 4, 1], "held key")?;
        applied(worker, grant, 3, 5, button_down, "held button")?;
        let held_at = Instant::now();
        fixture.wait(|r| r.key_down > baseline.key_down && r.button_down > baseline.button_down)?;
        let held = fixture.receipts();
        if held.key_up != baseline.key_up || held.button_up != baseline.button_up {
            return Err("held input released before the revocation".into());
        }
        // The lease expires a second after packet 3; past half of that the release below
        // could be its expiry rather than the revocation.
        if held_at.elapsed() > Duration::from_millis(500) {
            return Err("held wait too slow to tell revocation from expiry".into());
        }
        worker
            .revoke_lease()
            .map_err(|e| format!("revocation failed: {e}"))?;
        // Well inside the lease's one second of inactivity, so its expiry cannot stand in.
        fixture.wait_within(Duration::from_millis(300), |r| {
            r.key_up > baseline.key_up && r.button_up > baseline.button_up
        })?;
        let revoked = fixture.receipts();
        if let Ok(ReceiveOutcome::Applied) = worker.enqueue(&packet(grant, 4, 6, &[0, 5, 1])) {
            return Err("revoked lease applied input".into());
        }
        fixture.pump(100);
        if fixture.receipts().key_down != revoked.key_down {
            return Err("revoked lease's input reached fixture".into());
        }
        let next = next_lease(worker, grant)?;
        applied(worker, next, 2, 6, &[0, 5, 1], "next attempt's key down")?;
        applied(worker, next, 3, 6, &[0, 5, 0], "next attempt's key up")?;
        fixture.wait(|r| r.key_down > revoked.key_down && r.key_up > revoked.key_up)?;
        let typed = fixture.receipts();
        applied(worker, next, 4, 6, &[0, 6, 1], "key held into stop")?;
        Ok(typed)
    }
}

#[cfg(windows)]
fn main() {
    if let Err(error) = windows::run() {
        eprintln!("{error}");
        std::process::exit(1);
    }
}
