//! The two windows of a failed launch of the interface (issue #722): the alert that says the
//! home window could not open and offers Repair and Quit, and the small window that shows a
//! repair is running. Plain GTK widgets in the system's own look; every word is
//! `rdx_words::app_shell`'s. When they are shown and what the answers lead to is the app's
//! (`super::app`), following `rdx_app::interface_launch::Recovery`.

use std::cell::Cell;

use gtk::prelude::*;
use rdx_words::app_shell::{LAUNCH_FAILED, QUIT, REPAIR, REPAIRING};
use rdx_words::interface::WINDOW_TITLE;

/// What the person chose in the alert.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Repair,
    Quit,
}

/// The alert: one sentence, with Quit and then Repair (the default; GNOME puts the affirmative
/// action last). Escape and the window's own close answer Quit. The alert is gone when
/// `on_answer` is called, once.
pub fn alert(on_answer: impl FnOnce(Answer) + 'static) -> gtk::MessageDialog {
    let dialog = gtk::MessageDialog::builder()
        .modal(true)
        .message_type(gtk::MessageType::Error)
        .buttons(gtk::ButtonsType::None)
        .text(LAUNCH_FAILED)
        .build();
    dialog.add_button(QUIT, gtk::ResponseType::Close);
    dialog.add_button(REPAIR, gtk::ResponseType::Accept);
    dialog.set_default_response(gtk::ResponseType::Accept);
    let on_answer = Cell::new(Some(on_answer));
    dialog.connect_response(move |dialog, response| {
        dialog.destroy();
        if let Some(on_answer) = on_answer.take() {
            on_answer(answer(response));
        }
    });
    dialog
}

fn answer(response: gtk::ResponseType) -> Answer {
    if response == gtk::ResponseType::Accept {
        Answer::Repair
    } else {
        Answer::Quit
    }
}

/// The window that shows a repair is running: a spinner and one line, no buttons, and no way to
/// close it; the app closes it when the repair answers. Its title is the app's name, as on
/// Windows, so the line is not said twice.
pub fn progress() -> gtk::Window {
    let spinner = gtk::Spinner::new();
    spinner.set_spinning(true);
    let line = gtk::Label::new(Some(REPAIRING));
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    row.set_margin_top(24);
    row.set_margin_bottom(24);
    row.set_margin_start(24);
    row.set_margin_end(24);
    row.append(&spinner);
    row.append(&line);
    let window = gtk::Window::builder()
        .modal(true)
        .deletable(false)
        .resizable(false)
        .title(WINDOW_TITLE)
        .child(&row)
        .build();
    // `deletable(false)` only hides the title bar's button: Alt+F4 or the compositor's close would
    // still destroy the window mid-repair. The app's own `destroy()` bypasses this handler.
    window.connect_close_request(|_| gtk::glib::Propagation::Stop);
    window
}
