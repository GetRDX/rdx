//! A guest link's question on a real window that is never shown: which answer each key, click
//! and close gives, that it is given once and before the window goes, and what the question
//! takes as it shows. The window is counted as a shown one is, so that its end is seen as the
//! app sees it.

use std::time::Duration;

use rdx_app_windows::kit::ElementData;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows::Win32::UI::WindowsAndMessaging::{
    IsWindow, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE,
};

use super::*;

const QUESTION: &str = "Connect to the screen of Example Host?";
const CONNECT: &str = "Connect";
const CANCEL: &str = "Cancel";
/// A key press's `lParam`: one press, not a repeat.
const PRESS: LPARAM = LPARAM(1);
/// An auto-repeat's: bit 30, the key was down already.
const REPEAT: LPARAM = LPARAM(1 | (1 << 30));

/// One answer, with whether the window and its count were still there as it was given.
#[derive(Debug, PartialEq, Eq)]
struct Answer {
    is_connect: bool,
    is_window_there: bool,
    count: usize,
}

struct Fixture {
    prompt: Rc<Prompt>,
    answers: Rc<RefCell<Vec<Answer>>>,
}

impl Fixture {
    /// A question with Connect and Cancel, counted as shown, that settled long ago.
    fn new() -> Fixture {
        // SAFETY: initialises COM for this test thread, as the kit asks.
        let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        let answers: Rc<RefCell<Vec<Answer>>> = Rc::default();
        let window = Rc::new(Cell::new(0isize));
        let (record, seen) = (answers.clone(), window.clone());
        let answered = move |is_connect| {
            // SAFETY: a plain query of a handle, which may be gone.
            let is_window_there = unsafe { IsWindow(Some(HWND(seen.get() as *mut _))) }.as_bool();
            record.borrow_mut().push(Answer {
                is_connect,
                is_window_there,
                count: count(),
            });
        };
        let prompt = Prompt::make(QUESTION, &[CONNECT, CANCEL], Box::new(answered))
            .expect("the question can be made");
        window.set(prompt.hwnd.0 as isize);
        PROMPTS.with(|prompts| {
            prompts
                .borrow_mut()
                .insert(prompt.hwnd.0 as isize, prompt.clone())
        });
        let long_ago = Instant::now().checked_sub(Duration::from_secs(1));
        prompt.shown.set(Some(long_ago.expect("the clock runs")));
        Fixture { prompt, answers }
    }

    /// The question as it shows, before it settled.
    fn just_shown(self) -> Fixture {
        self.prompt
            .shown
            .set(Some(Instant::now() + Duration::from_secs(3600)));
        self
    }

    fn key(&self, key: u16, lparam: LPARAM) {
        self.prompt
            .message(WM_KEYDOWN, WPARAM(usize::from(key)), lparam);
    }

    fn focus(&self, place: usize) {
        let button = self.prompt.buttons[place];
        self.prompt.host.update(|kit| {
            let _ = kit.perform(Action::SetFocus(ElementRef::control(button)));
        });
    }

    fn named(&self, name: &str) -> ElementData {
        let elements = self
            .prompt
            .host
            .view(|kit| kit.snapshot().elements().to_vec());
        elements
            .into_iter()
            .find(|element| element.name == name)
            .unwrap_or_else(|| panic!("no {name}"))
    }

    fn click(&self, name: &str) {
        let bounds = self.named(name).bounds;
        let at = (
            (bounds.left + bounds.right) / 2,
            (bounds.top + bounds.bottom) / 2,
        );
        let point = LPARAM((at.0 as isize & 0xffff) | ((at.1 as isize) << 16));
        self.prompt.message(WM_MOUSEMOVE, WPARAM(0), point);
        self.prompt.message(WM_LBUTTONDOWN, WPARAM(1), point);
        self.prompt.message(WM_LBUTTONUP, WPARAM(0), point);
    }

    fn answers(&self) -> Vec<bool> {
        let answers = self.answers.borrow();
        answers.iter().map(|answer| answer.is_connect).collect()
    }

    fn is_window_there(&self) -> bool {
        // SAFETY: a plain query of a handle, which may be gone.
        unsafe { IsWindow(Some(self.prompt.hwnd)) }.as_bool()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        // SAFETY: destroys the window this fixture made, if it is still there.
        let _ = unsafe { DestroyWindow(self.prompt.hwnd) };
        PROMPTS.with(|prompts| prompts.borrow_mut().clear());
    }
}

/// Return answers Connect whichever button has the keyboard, as the default button of the
/// macOS alert does; Escape, the window's close and the app's end answer Cancel; a click
/// answers its own button.
#[test]
fn return_connects_from_either_button_and_escape_close_and_the_end_cancel() {
    for place in [0, 1] {
        let asked = Fixture::new();
        asked.focus(place);
        asked.key(VK_RETURN.0, PRESS);
        assert_eq!(
            asked.answers(),
            [true],
            "Return with button {place} focused"
        );
    }
    let asked = Fixture::new();
    asked.key(VK_ESCAPE.0, PRESS);
    assert_eq!(asked.answers(), [false], "Escape");
    let asked = Fixture::new();
    asked.prompt.message(WM_CLOSE, WPARAM(0), LPARAM(0));
    assert_eq!(asked.answers(), [false], "the close button");
    let asked = Fixture::new();
    close_all();
    assert_eq!(asked.answers(), [false], "the app's end");
    for (name, is_connect) in [(CONNECT, true), (CANCEL, false)] {
        let asked = Fixture::new();
        asked.click(name);
        assert_eq!(asked.answers(), [is_connect], "a click on {name}");
    }
}

/// A question is answered once, while its window is there and still counted, so that a window
/// the answer opens is counted before the question stops counting; then the window goes, and
/// with it the count.
#[test]
fn a_question_answers_once_before_its_window_goes() {
    let asked = Fixture::new();
    asked.key(VK_RETURN.0, PRESS);
    asked.key(VK_ESCAPE.0, PRESS);
    asked.prompt.message(WM_CLOSE, WPARAM(0), LPARAM(0));
    close_all();
    assert_eq!(
        *asked.answers.borrow(),
        [Answer {
            is_connect: true,
            is_window_there: true,
            count: 1,
        }]
    );
    assert!(!asked.is_window_there(), "the window stayed");
    assert_eq!(count(), 0);
}

/// As it shows a question takes no key and no click, so that what was meant for the window
/// under it does not answer it; once settled it takes them, but never a key's auto-repeat.
#[test]
fn a_question_takes_no_key_or_click_as_it_shows_and_never_a_repeat() {
    let asked = Fixture::new().just_shown();
    asked.key(VK_RETURN.0, PRESS);
    asked.key(VK_ESCAPE.0, PRESS);
    asked.click(CONNECT);
    assert_eq!(asked.answers(), Vec::<bool>::new(), "as it showed");
    assert!(asked.is_window_there());

    let asked = Fixture::new();
    asked.key(VK_RETURN.0, REPEAT);
    asked.key(VK_ESCAPE.0, REPEAT);
    assert_eq!(asked.answers(), Vec::<bool>::new(), "a repeat");
    asked.key(VK_RETURN.0, PRESS);
    assert_eq!(asked.answers(), [true], "a press once settled");
}
