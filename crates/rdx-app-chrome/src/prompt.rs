//! When a guest link's question takes the person's keys and pointer: not for a moment after it
//! shows, so that a key or click meant for what was under it (Return struck as the question
//! came up) does not answer it, and never from a key's auto-repeat, so that a key held down
//! from before it showed does not either. The Win32 question is `win::prompt`.

/// How long after it shows a question takes no key or pointer input, in milliseconds.
pub const SETTLE_MS: u64 = 500;
/// The bit of a key message's `lParam` that says the key was down before it: an auto-repeat.
const REPEAT_BIT: isize = 1 << 30;

/// What a message to the question is, for [`takes`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Input {
    /// A key pressed, or the character of one, with its message's `lParam`.
    Press { lparam: isize },
    /// A key let go.
    Release,
    /// The pointer in the window.
    Pointer,
    /// Anything else: painting, focus, the close button, a screen reader's actions.
    Other,
}

/// Whether a question that showed at `shown_ms` takes `input` at `now_ms`, both read from one
/// clock that never goes back.
pub fn takes(shown_ms: u64, now_ms: u64, input: Input) -> bool {
    match input {
        Input::Other => true,
        Input::Press { lparam } if lparam & REPEAT_BIT != 0 => false,
        Input::Press { .. } | Input::Release | Input::Pointer => {
            now_ms.saturating_sub(shown_ms) >= SETTLE_MS
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PRESS: Input = Input::Press { lparam: 1 };
    const REPEAT: Input = Input::Press {
        lparam: 1 | REPEAT_BIT,
    };

    /// For [`SETTLE_MS`] after it shows a question takes no key and no pointer, and from then
    /// on every one but a key's auto-repeat; what is neither is taken all along.
    #[test]
    fn a_question_takes_keys_and_pointer_only_once_settled_and_never_a_repeat() {
        let shown = 10_000;
        for input in [PRESS, Input::Release, Input::Pointer] {
            assert!(!takes(shown, shown, input), "{input:?} as it showed");
            assert!(
                !takes(shown, shown + SETTLE_MS - 1, input),
                "{input:?} just before it settled"
            );
            assert!(
                takes(shown, shown + SETTLE_MS, input),
                "{input:?} once settled"
            );
        }
        assert!(
            !takes(shown, shown + 60_000, REPEAT),
            "a repeat, long after"
        );
        assert!(takes(shown, shown, Input::Other), "what is no input");
    }
}
