//! What keeps the agent's input from the host, and what brings it back: one choice for both
//! drivers, by what the session and its input say of themselves.

use rdx_words::agent::input as words;

/// Where the session stands, as a driver reads it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionPhase {
    Connecting,
    Presenting,
    Recovering,
    /// Failed or ended.
    Over,
}

/// Where the session's input stands, as a driver reads it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InputPhase {
    ViewOnly,
    Released,
    Controlling,
    /// The view holds input and no lease is held.
    Paused,
}

/// What the agent is told of input that does not reach the host now, None while it does.
/// `input` is None while the host has not said whether this device may send input;
/// `is_switching` says the session's own switch of displays is under way.
pub fn input_note(
    session: SessionPhase,
    input: Option<InputPhase>,
    is_switching: bool,
) -> Option<&'static str> {
    use InputPhase::{Controlling, Paused, Released, ViewOnly};
    use SessionPhase::{Connecting, Over, Presenting, Recovering};
    Some(match (session, input) {
        (Over, _) => words::OVER,
        (_, Some(Controlling)) => return None,
        (_, Some(ViewOnly)) => words::VIEW_ONLY,
        (_, Some(Released)) => words::RELEASED,
        (Connecting | Recovering, Some(Paused) | None) => words::RECONNECTING,
        (Presenting, None) => words::NOT_YET_KNOWN,
        (Presenting, Some(Paused)) if is_switching => words::SWITCHING,
        (Presenting, Some(Paused)) => words::HOST_NOT_TAKING,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each state the agent can meet is told its own cause and way back: a paused input is
    /// told apart by whether the session shows the host and whether it switches displays,
    /// and input that reaches the host is told nothing.
    #[test]
    fn each_state_of_input_is_told_what_stopped_it_and_what_brings_it_back() {
        use InputPhase::*;
        use SessionPhase::*;
        let cases = [
            (Presenting, Some(Controlling), false, None),
            (Presenting, Some(Paused), true, Some(words::SWITCHING)),
            (
                Presenting,
                Some(Paused),
                false,
                Some(words::HOST_NOT_TAKING),
            ),
            (Recovering, Some(Paused), false, Some(words::RECONNECTING)),
            (Connecting, None, false, Some(words::RECONNECTING)),
            (Presenting, None, false, Some(words::NOT_YET_KNOWN)),
            (Presenting, Some(ViewOnly), false, Some(words::VIEW_ONLY)),
            (Presenting, Some(Released), false, Some(words::RELEASED)),
            (Over, Some(Paused), false, Some(words::OVER)),
            (Over, Some(Controlling), false, Some(words::OVER)),
        ];
        for (session, input, is_switching, expected) in cases {
            assert_eq!(
                input_note(session, input, is_switching),
                expected,
                "{session:?} {input:?} switching {is_switching}"
            );
        }
    }
}
