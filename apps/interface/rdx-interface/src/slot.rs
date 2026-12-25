//! The single-instance interface slot (`rdx_app::instance`), held by this process.
//!
//! [`claim`] runs before GPUI starts: a launch that finds the slot held hands its launch over
//! and ends without a window. The holder's callback only forwards each event into a channel; a
//! task on GPUI's foreground executor acts on it. The callback may run on the instance's own
//! thread or, for a Quit the holder brings about itself (`keep` with nothing, `quit`), on the
//! caller's thread inside that call, so it neither blocks nor touches GPUI.
//!
//! The interface is kept while a window is open or a join is pending (`InterfaceInstance::keep`).
//! The windows are counted here as each closes; the joins are the connector's to count, through
//! [`adjust_pending_joins`].

use gpui::{AnyWindowHandle, App, AsyncApp, BorrowAppContext, Global};
use rdx_app::instance::{self, InterfaceEvent, InterfaceInstance, InterfaceServed, QuitAnswer};
use std::io;
use std::process::ExitCode;
use std::rc::Rc;
use std::sync::Arc;

/// The slot this process holds, and the events it is told.
pub struct Slot {
    instance: Rc<InterfaceInstance>,
    told: async_channel::Receiver<InterfaceEvent>,
    terminated: async_channel::Receiver<()>,
}

/// The served slot and the joins last counted into it.
struct Keeping {
    instance: Rc<InterfaceInstance>,
    joins: u32,
    is_quitting: bool,
}

impl Global for Keeping {}

/// Moves the process-wide count of pending joins by `by` (told before a join starts so the
/// interface stays alive, and again as each join ends). Using a relative delta keeps the count
/// accurate if the home window closes while joins are pending and later reopens with a new
/// connector. Before the slot is served there is nothing to keep.
pub fn adjust_pending_joins(by: i32, cx: &mut App) {
    if !cx.has_global::<Keeping>() {
        return;
    }
    let (instance, joins) = cx.update_global::<Keeping, _>(|keeping, _| {
        keeping.joins = keeping.joins.saturating_add_signed(by);
        (keeping.instance.clone(), keeping.joins)
    });
    instance.keep(window_count(cx), joins);
}

/// Takes the slot, or hands this launch to its holder (None: nothing is left to do here).
/// `terminated` says when SIGTERM came, which is Quit (`terminate.rs`); it is taken before the
/// slot is claimed, so a SIGTERM during start-up is told once the app runs.
pub fn claim(terminated: async_channel::Receiver<()>) -> io::Result<Option<Slot>> {
    let (tell, told) = async_channel::unbounded();
    let on: Arc<dyn Fn(InterfaceEvent) + Send + Sync> = Arc::new(move |event| {
        // Closed only once the app has ended; nothing is left to act on then.
        let _ = tell.try_send(event);
    });
    Ok(match instance::claim_interface(on)? {
        InterfaceServed::Here(instance) => Some(Slot {
            instance: Rc::new(instance),
            told,
            terminated,
        }),
        InterfaceServed::HandedOver => None,
    })
}

/// `--ask-quit`: asks the running interface to quit, which it does only where it is of this
/// build and no join is pending in it. Where none runs there is nothing to quit, which is a
/// success too.
pub fn ask_quit() -> ExitCode {
    match instance::ask_interface_to_quit() {
        Ok(QuitAnswer::Quitting | QuitAnswer::NotRunning) => ExitCode::SUCCESS,
        Ok(QuitAnswer::Kept) => ExitCode::FAILURE,
        Err(error) => {
            eprintln!("The running interface could not be asked to quit: {error}");
            ExitCode::FAILURE
        }
    }
}

impl Slot {
    /// Acts on the slot's events for the app's life. The open windows are counted into the
    /// instance now and as each closes, with the joins [`adjust_pending_joins`] last told, and
    /// the instance ends when the app quits by other means. When `RaiseHome` arrives after the
    /// home window closed while pending joins kept the process alive, `reopen` opens a new home
    /// window so the relaunch is never dropped on a closed handle.
    pub fn serve(
        self,
        mut home: AnyWindowHandle,
        mut reopen: impl FnMut(&mut App) -> Option<AnyWindowHandle> + 'static,
        cx: &mut App,
    ) {
        let Self {
            instance,
            told,
            terminated,
        } = self;
        cx.set_global(Keeping {
            instance: instance.clone(),
            joins: 0,
            is_quitting: false,
        });
        instance.keep(window_count(cx), 0);
        cx.on_window_closed(|cx, _| {
            let keeping = cx.global::<Keeping>();
            keeping.instance.keep(window_count(cx), keeping.joins);
        })
        .detach();
        cx.on_app_quit(move |cx| {
            if cx.has_global::<Keeping>() {
                cx.update_global::<Keeping, _>(|keeping, _| {
                    keeping.is_quitting = true;
                });
            }
            instance.quit();
            async {}
        })
        .detach();
        // Quit as the slot's own Quit ends the app: on the main thread, and `on_app_quit` lets the
        // slot go. The channel closes unanswered where there is no SIGTERM.
        cx.spawn(async move |cx: &mut AsyncApp| {
            if terminated.recv().await.is_ok() {
                cx.update(|cx| cx.quit());
            }
        })
        .detach();
        cx.spawn(async move |cx: &mut AsyncApp| {
            while let Ok(event) = told.recv().await {
                if act(event, &mut home, &mut reopen, cx) {
                    break;
                }
            }
        })
        .detach();
    }
}

fn window_count(cx: &App) -> u32 {
    u32::try_from(cx.windows().len()).unwrap_or(u32::MAX)
}

/// Acts on one event on the main thread, and says whether it was the last.
fn act(
    event: InterfaceEvent,
    home: &mut AnyWindowHandle,
    reopen: &mut impl FnMut(&mut App) -> Option<AnyWindowHandle>,
    cx: &mut AsyncApp,
) -> bool {
    match event {
        InterfaceEvent::RaiseHome => {
            let raised = home
                .update(cx, |_, window, cx| {
                    window.activate_window();
                    cx.activate(true);
                })
                .is_ok();
            if !raised {
                // If the home window closed while pending joins kept this process alive,
                // reopen it instead of dropping the raise on a dead handle.
                let reopened = cx.update(|cx| {
                    let can_reopen = cx.has_global::<Keeping>() && {
                        let keeping = cx.global::<Keeping>();
                        !keeping.is_quitting && (keeping.joins > 0 || window_count(cx) > 0)
                    };
                    if !can_reopen {
                        return None;
                    }
                    let reopened = reopen(cx)?;
                    let (instance, joins) = {
                        let keeping = cx.global::<Keeping>();
                        (keeping.instance.clone(), keeping.joins)
                    };
                    instance.keep(window_count(cx), joins);
                    cx.activate(true);
                    Some(reopened)
                });
                if let Some(reopened) = reopened {
                    *home = reopened;
                }
            }
            false
        }
        InterfaceEvent::Quit => {
            cx.update(|cx| {
                if cx.has_global::<Keeping>() {
                    cx.update_global::<Keeping, _>(|keeping, _| {
                        keeping.is_quitting = true;
                    });
                }
                cx.quit();
            });
            true
        }
    }
}
