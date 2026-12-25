//! A join's worker, driven by a stand-in for the bridge's client whose steps each test
//! scripts, and once through the real client.

use super::*;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;

const ROW: &str = "tailscale:studio-mac";
const ATTEMPT: u64 = 3;

/// What the stand-in bridge was asked, and how its join went.
#[derive(Default)]
struct Seen {
    finds: AtomicUsize,
    /// Each join's target and the application it shows alone.
    asked: Mutex<Vec<(JoinTarget, Option<AppId>)>>,
    is_stopped: AtomicBool,
    is_let_go: AtomicBool,
}

/// A bridge whose join gives the steps it was scripted with, then waits to be stopped if it
/// `waits`, or else ends unsaid. Stopping it says `canceled`, as the bridge does once its
/// input closes.
#[derive(Clone)]
struct Script {
    seen: Arc<Seen>,
    starts: bool,
    steps: Vec<Result<Step, Fault>>,
    waits: bool,
    /// Told once the join waits for its first step.
    waiting: Option<mpsc::Sender<()>>,
    /// Its join panics once its scripted steps are spent, where it would wait or end unsaid.
    panics: bool,
}

impl Script {
    fn of(steps: &[Result<Step, Fault>]) -> Self {
        Self {
            seen: Arc::default(),
            starts: true,
            steps: steps.to_vec(),
            waits: false,
            waiting: None,
            panics: false,
        }
    }
}

struct ScriptStream {
    seen: Arc<Seen>,
    steps: VecDeque<Result<Step, Fault>>,
    waits: bool,
    waiting: Option<mpsc::Sender<()>>,
    panics: bool,
    cancelled: mpsc::Receiver<Step>,
    stop: Option<mpsc::Sender<Step>>,
}

struct ScriptStop {
    seen: Arc<Seen>,
    cancel: mpsc::Sender<Step>,
}

impl Bridge for Script {
    type Stream = ScriptStream;
    fn join(
        &self,
        target: &JoinTarget,
        display: Option<u8>,
        app: Option<&AppId>,
    ) -> Result<ScriptStream, Fault> {
        assert_eq!(display, None, "a row's Connect names no display");
        let asked = (target.clone(), app.cloned());
        self.seen.asked.lock().unwrap().push(asked);
        if !self.starts {
            return Err(Fault::Failed);
        }
        let (stop, cancelled) = mpsc::channel();
        Ok(ScriptStream {
            seen: Arc::clone(&self.seen),
            steps: self.steps.iter().cloned().collect(),
            waits: self.waits,
            waiting: self.waiting.clone(),
            panics: self.panics,
            cancelled,
            stop: Some(stop),
        })
    }
}

impl Stream for ScriptStream {
    type Stop = ScriptStop;
    fn next_event(&mut self) -> Result<Step, Fault> {
        if let Some(waiting) = self.waiting.take() {
            waiting.send(()).unwrap();
        }
        if let Some(step) = self.steps.pop_front() {
            return step;
        }
        assert!(!self.panics, "a fault while the join is read");
        if self.waits {
            return self.cancelled.recv().map_err(|_| Fault::Failed);
        }
        Err(Fault::Failed)
    }
    fn stopper(&mut self) -> Option<ScriptStop> {
        self.stop.take().map(|cancel| ScriptStop {
            seen: Arc::clone(&self.seen),
            cancel,
        })
    }
}

impl Stop for ScriptStop {
    fn stop(self) {
        self.seen.is_stopped.store(true, Ordering::SeqCst);
        let canceled = Step::Failed {
            kind: JoinFailure::Canceled,
        };
        let _ = self.cancel.send(canceled);
    }
}

impl Drop for ScriptStream {
    fn drop(&mut self) {
        self.seen.is_let_go.store(true, Ordering::SeqCst);
    }
}

/// A row that is no saved pairing's must not open the pairing store.
fn never_asked() -> Result<Vec<SavedLanHost>, SavedLanHostsError> {
    panic!("the saved LAN hosts were asked for a row that is no saved pairing's")
}

/// Workers whose every join finds `script` (or `found`'s fault), and what they tell.
fn stand_in(
    script: &Script,
    found: Result<(), Fault>,
) -> (Workers<Script>, async_channel::Receiver<Word>) {
    let script = script.clone();
    let (words, heard) = async_channel::unbounded();
    let find = move || {
        script.seen.finds.fetch_add(1, Ordering::SeqCst);
        found.map(|()| script.clone())
    };
    let workers = Workers {
        find: Box::new(find),
        saved: Box::new(never_asked),
        cancels: Cancels::new(),
        words,
    };
    (workers, heard)
}

fn studio() -> Target {
    Target::Tailscale {
        device: "studio-mac".to_owned(),
    }
}

fn job<H>(target: Target, hold: H) -> Job<H> {
    Job {
        row_id: ROW.to_owned(),
        attempt: ATTEMPT,
        target,
        app: None,
        hold,
    }
}

fn told(heard: &async_channel::Receiver<Word>) -> Vec<Word> {
    std::iter::from_fn(|| heard.try_recv().ok()).collect()
}

/// The words of a join that ended with the row in `state`.
fn ended(state: ConnectState) -> Vec<Word> {
    vec![
        Word::Update(ConnectUpdate {
            row_id: ROW.to_owned(),
            attempt: ATTEMPT,
            state,
        }),
        Word::Ended,
    ]
}

/// What a join holds of the directory: it notes, as it is let go of, whether the bridge had
/// been let go of and how many words had been told.
struct Hold {
    seen: Arc<Seen>,
    heard: async_channel::Receiver<Word>,
    noted: Arc<Mutex<Option<(bool, usize)>>>,
}

impl Drop for Hold {
    fn drop(&mut self) {
        let is_let_go = self.seen.is_let_go.load(Ordering::SeqCst);
        *self.noted.lock().unwrap() = Some((is_let_go, self.heard.len()));
    }
}

#[test]
fn a_join_lets_go_of_the_bridge_then_its_hold_then_tells_the_rows_state_then_that_it_ended() {
    let script = Script::of(&[
        Ok(Step::Preparing),
        Ok(Step::Launching),
        Ok(Step::HandedOver),
    ]);
    let (workers, heard) = stand_in(&script, Ok(()));
    let noted = Arc::default();
    let hold = Hold {
        seen: Arc::clone(&script.seen),
        heard: heard.clone(),
        noted: Arc::clone(&noted),
    };
    workers.run(job(studio(), hold));
    assert_eq!(
        *noted.lock().unwrap(),
        Some((true, 2)),
        "the hold was let go of after the bridge, with only stage progress told before the final outcome"
    );
    assert_eq!(
        told(&heard),
        vec![
            Word::Update(ConnectUpdate {
                row_id: ROW.to_owned(),
                attempt: ATTEMPT,
                state: ConnectState::Preparing,
            }),
            Word::Update(ConnectUpdate {
                row_id: ROW.to_owned(),
                attempt: ATTEMPT,
                state: ConnectState::Launching,
            }),
            Word::Update(ConnectUpdate {
                row_id: ROW.to_owned(),
                attempt: ATTEMPT,
                state: ConnectState::Opened,
            }),
            Word::Ended,
        ]
    );
    let device = "studio-mac".to_owned().try_into().unwrap();
    assert_eq!(
        *script.seen.asked.lock().unwrap(),
        vec![(JoinTarget::Tailscale { device }, None)]
    );
}

/// A join of one application hands that application to the bridge with the row's target.
#[test]
fn a_join_of_one_app_asks_the_bridge_for_that_app() {
    let script = Script::of(&[Ok(Step::Preparing), Ok(Step::HandedOver)]);
    let (workers, heard) = stand_in(&script, Ok(()));
    let app: AppId = "com.apple.TextEdit".to_owned().try_into().unwrap();
    workers.run(Job {
        app: Some(app.clone()),
        ..job(studio(), ())
    });
    assert_eq!(
        told(&heard),
        vec![
            Word::Update(ConnectUpdate {
                row_id: ROW.to_owned(),
                attempt: ATTEMPT,
                state: ConnectState::Preparing,
            }),
            Word::Update(ConnectUpdate {
                row_id: ROW.to_owned(),
                attempt: ATTEMPT,
                state: ConnectState::Opened,
            }),
            Word::Ended,
        ]
    );
    let device = "studio-mac".to_owned().try_into().unwrap();
    assert_eq!(
        *script.seen.asked.lock().unwrap(),
        vec![(JoinTarget::Tailscale { device }, Some(app))]
    );
}

/// The worker tells apart where a join ended: no `rdx` found, the bridge not started, the
/// bridge ended unsaid before or after it launched the app, or its last step.
#[test]
fn a_join_ends_with_the_failure_of_the_stage_it_ended_at() {
    let preparing = Ok(Step::Preparing);
    let launching = Ok(Step::Launching);
    let unreachable = Ok(Step::Failed {
        kind: JoinFailure::Unreachable,
    });
    let cases = [
        (Err(Fault::Failed), true, vec![], words::HELPER_FAILED, true),
        (Ok(()), false, vec![], words::HELPER_FAILED, true),
        (Ok(()), true, vec![preparing], words::HELPER_STOPPED, true),
        (
            Ok(()),
            true,
            vec![preparing, launching],
            words::JOIN_UNCONFIRMED,
            false,
        ),
        (
            Ok(()),
            true,
            vec![preparing, unreachable],
            words::JOIN_UNREACHABLE,
            true,
        ),
    ];
    for (found, starts, steps, sentence, can_retry) in cases {
        let script = Script {
            starts,
            ..Script::of(&steps)
        };
        let (workers, heard) = stand_in(&script, found);
        workers.run(job(studio(), ()));
        let mut expected = Vec::new();
        if found.is_ok() && starts {
            for step in &steps {
                match step {
                    Ok(Step::Preparing) => expected.push(Word::Update(ConnectUpdate {
                        row_id: ROW.to_owned(),
                        attempt: ATTEMPT,
                        state: ConnectState::Preparing,
                    })),
                    Ok(Step::Launching) => expected.push(Word::Update(ConnectUpdate {
                        row_id: ROW.to_owned(),
                        attempt: ATTEMPT,
                        state: ConnectState::Launching,
                    })),
                    _ => {}
                }
            }
        }
        expected.extend(ended(failed(sentence, can_retry)));
        assert_eq!(told(&heard), expected, "{found:?} {starts} {steps:?}");
        let asked = script.seen.asked.lock().unwrap().len();
        assert_eq!(asked, usize::from(found.is_ok()), "{found:?}");
    }
}

#[test]
fn a_row_whose_target_is_refused_finds_and_starts_nothing() {
    let script = Script::of(&[Ok(Step::HandedOver)]);
    let (workers, heard) = stand_in(&script, Ok(()));
    let unpaired = Target::Lan {
        address: "192.0.2.20".to_owned(),
        pairing: None,
    };
    workers.run(job(unpaired, ()));
    assert_eq!(told(&heard), ended(failed(words::NEEDS_PAIRING, false)));
    assert_eq!(script.seen.finds.load(Ordering::SeqCst), 0);
    assert!(script.seen.asked.lock().unwrap().is_empty());
}

#[test]
fn the_interface_quitting_stops_a_join_under_way_and_any_that_begins_after() {
    let (waiting, is_waiting) = mpsc::channel();
    let under_way = Script {
        waits: true,
        waiting: Some(waiting),
        ..Script::of(&[Ok(Step::Preparing)])
    };
    let (workers, heard) = stand_in(&under_way, Ok(()));
    std::thread::scope(|scope| {
        let joining = scope.spawn(|| workers.run(job(studio(), ())));
        // The join waits for its first step, its stop kept.
        is_waiting.recv().unwrap();
        workers.cancels.cancel_all();
        joining.join().unwrap();
    });
    assert!(under_way.seen.is_stopped.load(Ordering::SeqCst));
    let mut expected = vec![Word::Update(ConnectUpdate {
        row_id: ROW.to_owned(),
        attempt: ATTEMPT,
        state: ConnectState::Preparing,
    })];
    expected.extend(ended(failed(words::JOIN_FAILED, true)));
    assert_eq!(told(&heard), expected);

    // Workers that share these cancels: the interface is quitting for them too.
    let after = Script::of(&[Ok(Step::HandedOver)]);
    let (mut late, heard) = stand_in(&after, Ok(()));
    late.cancels = workers.cancels;
    late.run(job(studio(), ()));
    assert_eq!(told(&heard), ended(failed(words::JOIN_FAILED, true)));
    assert!(
        after.seen.asked.lock().unwrap().is_empty(),
        "no bridge is started once the interface quits"
    );
}

/// A join that panics ends as a failure, is counted out all the same, and lets go of its stop:
/// the interface's Quit later finds nothing of it to stop. Before the bridge said `Launching`
/// the failure may be retried; after, the app may hold the session, so it is unconfirmed and
/// offers no Retry, as a bridge that ended unsaid then.
#[test]
fn a_join_that_panics_ends_as_a_failure_and_still_ends() {
    let cases = [
        (vec![Ok(Step::Preparing)], words::JOIN_FAILED, true),
        (
            vec![Ok(Step::Preparing), Ok(Step::Launching)],
            words::JOIN_UNCONFIRMED,
            false,
        ),
    ];
    for (steps, sentence, can_retry) in cases {
        let panicking = Script {
            panics: true,
            ..Script::of(&steps)
        };
        let (workers, heard) = stand_in(&panicking, Ok(()));
        workers.run(job(studio(), ()));
        let mut expected = Vec::new();
        for step in &steps {
            match step {
                Ok(Step::Preparing) => expected.push(Word::Update(ConnectUpdate {
                    row_id: ROW.to_owned(),
                    attempt: ATTEMPT,
                    state: ConnectState::Preparing,
                })),
                Ok(Step::Launching) => expected.push(Word::Update(ConnectUpdate {
                    row_id: ROW.to_owned(),
                    attempt: ATTEMPT,
                    state: ConnectState::Launching,
                })),
                _ => {}
            }
        }
        expected.extend(ended(failed(sentence, can_retry)));
        assert_eq!(told(&heard), expected, "{steps:?}");
        workers.cancels.cancel_all();
        assert!(
            !panicking.seen.is_stopped.load(Ordering::SeqCst),
            "the Quit found the unwound join's stop still kept"
        );
    }
}

/// `connect-spawn` through the real client: the program it names cannot exist, so the
/// bridge's start fails as a real one that cannot start does.
#[cfg(feature = "development")]
#[test]
fn the_spawn_fault_fails_through_the_real_start_of_the_bridge() {
    let mut faults = Faults::default();
    faults.add("connect-spawn").unwrap();
    let (words, heard) = async_channel::unbounded();
    let workers = Workers {
        find: finder(faults),
        saved: Box::new(never_asked),
        cancels: Cancels::new(),
        words,
    };
    workers.run(job(studio(), ()));
    assert_eq!(told(&heard), ended(failed(words::HELPER_FAILED, true)));
}
