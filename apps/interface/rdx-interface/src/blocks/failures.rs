//! The voice of each failure paragraph a surface draws. A failure paragraph is a told live
//! region whose new words wait until the keyboard has settled ([`crate::live`]), each by its
//! place among the surface's blocks; one the surface's owner already said in words of its own
//! (the Welcome's step words, [`super::Blocks::say_failures`]) is read where the reader comes to
//! it, and never turned live with the same words, since an adapter announces a node that turns
//! live (accesskit_macos `node_updated`).

use crate::kit::Voice;
use crate::live::{HeldLines, Moment, Speak};
use rdx_app_chrome::hub::{Block, Tone};
use std::collections::HashMap;

#[derive(Default)]
pub(super) struct FailureWords {
    held: HeldLines<usize>,
    /// HOST-SUPPLIED in part; never logged. The paragraphs the owner said, by place, while
    /// those words stand there.
    said: HashMap<usize, String>,
}

impl FailureWords {
    /// The owner says the failure paragraphs at these places, with these words, were said:
    /// they replace the ones it said before.
    pub(super) fn say(&mut self, said: Vec<(usize, String)>) {
        self.said = said.into_iter().collect();
    }

    /// Each failure paragraph of `blocks`, by its place, and how it is voiced in this drawing
    /// judged `at`; and when the window is to be woken for those that wait. A said paragraph
    /// whose words changed or went is said no more.
    pub(super) fn judge(&mut self, blocks: &[Block], at: Moment) -> (HashMap<usize, Voice>, Speak) {
        let failures: Vec<(usize, &str)> = blocks
            .iter()
            .enumerate()
            .filter_map(|(index, block)| match block {
                Block::Paragraph {
                    text,
                    tone: Tone::Failure,
                } => Some((index, text.as_str())),
                _ => None,
            })
            .collect();
        self.said.retain(|index, said| {
            failures
                .iter()
                .any(|(at, words)| at == index && *words == said.as_str())
        });
        let mut voices = HashMap::with_capacity(failures.len());
        let mut told = Vec::with_capacity(failures.len());
        for (index, words) in failures {
            if self.said.contains_key(&index) {
                voices.insert(index, Voice::Plain);
            } else {
                told.push((index, words));
            }
        }
        let judged = self.held.speak(told.iter().copied(), at);
        for (index, _) in told {
            let voice = match judged.of(&index) {
                Some(Speak::Now) => Voice::Told,
                Some(Speak::Later(_)) | None => Voice::Held,
            };
            voices.insert(index, voice);
        }
        (voices, judged.wake())
    }
}
