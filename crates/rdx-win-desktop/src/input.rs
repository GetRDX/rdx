use crate::{keymap::scan_code, wheel::Wheel, DesktopError};
use rdx_input::{Action, Button, Edge, KeyTransition, PhysicalKey};
use std::{
    collections::BTreeSet,
    ffi::c_void,
    sync::mpsc::{self, RecvTimeoutError, Sender},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const LEASE: Duration = Duration::from_millis(1500);

unsafe extern "C" {
    fn rdx_test_target_active(window: *mut c_void) -> i32;
    fn rdx_move(window: *mut c_void, x: u16, y: u16) -> i32;
    fn rdx_button(window: *mut c_void, button: u32, down: i32) -> i32;
    fn rdx_key(window: *mut c_void, scan: u16, extended: i32, down: i32) -> i32;
    fn rdx_release_button(window: *mut c_void, button: u32) -> i32;
    fn rdx_release_key(window: *mut c_void, scan: u16, extended: i32) -> i32;
    fn rdx_wheel(window: *mut c_void, horizontal: i16, vertical: i16) -> i32;
}

fn release_key(window: *mut c_void, key: PhysicalKey) -> i32 {
    match scan_code(key.usage()) {
        Some(scan) => unsafe { rdx_release_key(window, scan.code, i32::from(scan.extended)) },
        None => -1,
    }
}

enum Operation {
    Apply(Action),
    Renew,
    Stop,
}

struct Request {
    operation: Operation,
    reply: Sender<Result<(), DesktopError>>,
}

#[derive(Default)]
struct Held {
    keys: BTreeSet<PhysicalKey>,
    buttons: BTreeSet<Button>,
    wheel: Wheel,
}

impl Held {
    fn emit(result: i32) -> Result<(), DesktopError> {
        if result == 1 {
            Ok(())
        } else if result == -1 {
            Err(DesktopError::UnsupportedInput)
        } else {
            Err(DesktopError::Unavailable)
        }
    }

    fn apply(&mut self, window: *mut c_void, action: Action) -> Result<(), DesktopError> {
        if unsafe { rdx_test_target_active(window) } != 1 {
            return Err(DesktopError::Unavailable);
        }
        match action {
            Action::Move(point) => {
                Self::emit(unsafe { rdx_move(window, point.x, point.y) })?;
            }
            Action::Button {
                button,
                edge,
                point,
            } => {
                if (edge == Edge::Down && self.buttons.contains(&button))
                    || (edge == Edge::Up && !self.buttons.contains(&button))
                {
                    return Ok(());
                }
                Self::emit(unsafe { rdx_move(window, point.x, point.y) })?;
                let code = match button {
                    Button::Primary => 0,
                    Button::Secondary => 1,
                    Button::Middle => 2,
                    Button::Back => 3,
                    Button::Forward => 4,
                };
                Self::emit(unsafe { rdx_button(window, code, i32::from(edge == Edge::Down)) })?;
                if edge == Edge::Down {
                    self.buttons.insert(button);
                } else {
                    self.buttons.remove(&button);
                }
            }
            Action::Key { key, transition } => {
                if match transition {
                    KeyTransition::Down => self.keys.contains(&key),
                    KeyTransition::Up => !self.keys.contains(&key),
                    KeyTransition::Repeat => !self.keys.contains(&key) || key.is_modifier(),
                } {
                    return Ok(());
                }
                let scan = scan_code(key.usage()).ok_or(DesktopError::UnsupportedInput)?;
                Self::emit(unsafe {
                    rdx_key(
                        window,
                        scan.code,
                        i32::from(scan.extended),
                        i32::from(transition != KeyTransition::Up),
                    )
                })?;
                match transition {
                    KeyTransition::Down => {
                        self.keys.insert(key);
                    }
                    KeyTransition::Up => {
                        self.keys.remove(&key);
                    }
                    KeyTransition::Repeat => (),
                }
            }
            Action::Wheel {
                point,
                horizontal,
                vertical,
            } => {
                Self::emit(unsafe { rdx_move(window, point.x, point.y) })?;
                let (horizontal, vertical) = self.wheel.units(horizontal, vertical);
                Self::emit(unsafe { rdx_wheel(window, horizontal, vertical) })?;
            }
        }
        Ok(())
    }

    fn release(&mut self, window: *mut c_void) -> Result<(), DesktopError> {
        if self.keys.is_empty() && self.buttons.is_empty() {
            return Ok(());
        }
        let mut uncertain = unsafe { rdx_test_target_active(window) } != 1;
        for key in self.keys.iter().filter(|key| !key.is_modifier()) {
            uncertain |= release_key(window, *key) != 1;
        }
        for button in &self.buttons {
            let code = match button {
                Button::Primary => 0,
                Button::Secondary => 1,
                Button::Middle => 2,
                Button::Back => 3,
                Button::Forward => 4,
            };
            uncertain |= unsafe { rdx_release_button(window, code) } != 1;
        }
        for key in self.keys.iter().filter(|key| key.is_modifier()) {
            uncertain |= release_key(window, *key) != 1;
        }
        self.keys.clear();
        self.buttons.clear();
        if uncertain {
            Err(DesktopError::CleanupUncertain)
        } else {
            Ok(())
        }
    }
}

/// Input is available only to a foreground window owned by this test process.
/// No public host or session path calls this feature-gated type.
pub struct InputLease {
    sender: Sender<Request>,
    thread: Option<JoinHandle<Result<(), DesktopError>>>,
    terminal: Option<Result<(), DesktopError>>,
}

impl InputLease {
    pub fn start_test_window(hwnd: usize) -> Result<Self, DesktopError> {
        if hwnd == 0 || unsafe { rdx_test_target_active(hwnd as *mut c_void) } != 1 {
            return Err(DesktopError::Unavailable);
        }
        let (sender, receiver) = mpsc::channel::<Request>();
        let thread = thread::Builder::new()
            .name("rdx-win-test-input".into())
            .spawn(move || {
                let window = hwnd as *mut c_void;
                let mut held = Held::default();
                let mut deadline = Instant::now() + LEASE;
                loop {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        break held.release(window);
                    }
                    match receiver.recv_timeout(remaining) {
                        Ok(request) => {
                            if Instant::now() >= deadline {
                                let _ = request.reply.send(Err(DesktopError::WorkerStopped));
                                break held.release(window);
                            }
                            let outcome = match request.operation {
                                Operation::Apply(action) => held.apply(window, action),
                                Operation::Renew => {
                                    if unsafe { rdx_test_target_active(window) } == 1 {
                                        Ok(())
                                    } else {
                                        Err(DesktopError::Unavailable)
                                    }
                                }
                                Operation::Stop => {
                                    let result = held.release(window);
                                    let _ = request.reply.send(result);
                                    break result;
                                }
                            };
                            if outcome.is_ok() {
                                deadline = Instant::now() + LEASE;
                            }
                            let fatal = matches!(
                                outcome,
                                Err(DesktopError::Unavailable | DesktopError::CleanupUncertain)
                            );
                            let _ = request.reply.send(outcome);
                            if fatal {
                                break held.release(window);
                            }
                        }
                        Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => {
                            break held.release(window);
                        }
                    }
                }
            })
            .map_err(|_| DesktopError::Unavailable)?;
        Ok(Self {
            sender,
            thread: Some(thread),
            terminal: None,
        })
    }

    fn request(&self, operation: Operation) -> Result<(), DesktopError> {
        let (reply, result) = mpsc::channel();
        self.sender
            .send(Request { operation, reply })
            .map_err(|_| DesktopError::WorkerStopped)?;
        result.recv().map_err(|_| DesktopError::WorkerStopped)?
    }

    pub fn apply(&self, action: Action) -> Result<(), DesktopError> {
        self.request(Operation::Apply(action))
    }
    pub fn renew(&self) -> Result<(), DesktopError> {
        self.request(Operation::Renew)
    }

    pub fn stop(&mut self) -> Result<(), DesktopError> {
        if let Some(thread) = self.thread.take() {
            let request = self.request(Operation::Stop);
            let terminal = thread.join().unwrap_or(Err(DesktopError::CleanupUncertain));
            let outcome = match request {
                Ok(()) | Err(DesktopError::WorkerStopped) => terminal,
                Err(error) => Err(error),
            };
            self.terminal = Some(outcome);
            outcome
        } else {
            self.terminal.unwrap_or(Ok(()))
        }
    }
}

impl Drop for InputLease {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}
