//! The "Pair a new device" sheet: this computer's pairing code, for another device to type,
//! drawn inside the home window over the shared modal sheet ([`crate::sheet`]). It shows This
//! PC's pairing section as the hub gives it ([`pairing_section`]) through the block renderer,
//! and above it one line of what is happening ([`Line`]), decided here in plain Rust
//! ([`CodeSheet`]) from what the hub draws, the acts pressed in the sheet and what the hub
//! told while it is open.
//!
//! The code is a secret: nothing here logs it, and the code kept to tell one code from the
//! next is wiped when it is let go of.

pub mod paint;
#[cfg(test)]
mod tests;

use rdx_app_chrome::hub::{Act, Block, Control, Tone};
use rdx_words::{app_shell, interface};
use zeroize::Zeroizing;

/// This PC's pairing section of `blocks`: the blocks after its heading, up to the next heading.
/// A page that holds no heading at all is one the status has not been read for yet (waiting,
/// still waiting with Retry, or its failure with Retry), and is drawn whole.
///
/// `status_failure` is why the status could not be read again while the last one is kept
/// (`Hub::host_block`'s failure): the section's buttons wait then, so the page's own line of it
/// and the Check Again under it, wherever the hub drew them, come first.
pub fn pairing_section(blocks: Vec<Block>, status_failure: Option<&str>) -> Vec<Block> {
    let is_heading = |block: &Block| matches!(block, Block::Heading(_));
    if !blocks.iter().any(is_heading) {
        return blocks;
    }
    let mut drawn = status_failure
        .map(|sentence| failure_of(&blocks, sentence))
        .unwrap_or_default();
    drawn.extend(
        blocks
            .into_iter()
            .skip_while(|block| {
                !matches!(block, Block::Heading(text) if text == app_shell::SECTION_PAIRING)
            })
            .skip(1)
            .take_while(|block| !is_heading(block)),
    );
    drawn
}

/// This PC's page as its own page draws it: every block but the pairing section's heading and
/// the blocks under it ([`pairing_section`]), which the sheet shows; Show Pairing Code at the
/// page's head opens it.
pub fn without_pairing_section(blocks: Vec<Block>) -> Vec<Block> {
    let mut is_in_section = false;
    blocks
        .into_iter()
        .filter(|block| {
            if let Block::Heading(text) = block {
                is_in_section = text == app_shell::SECTION_PAIRING;
            }
            !is_in_section
        })
        .collect()
}

/// The failure line of `blocks` that says `sentence` (its first line), with the row of buttons
/// under it where that row holds Check Again.
fn failure_of(blocks: &[Block], sentence: &str) -> Vec<Block> {
    let says = |block: &Block| {
        matches!(
            block,
            Block::Paragraph { text, tone: Tone::Failure }
                if text.lines().next() == sentence.lines().next()
        )
    };
    let Some(at) = blocks.iter().position(says) else {
        return Vec::new();
    };
    let retry = blocks.get(at + 1).filter(|block| {
        matches!(block, Block::Buttons(controls)
            if controls.iter().any(|control| matches!(control, Control::Button { act: Act::Refresh, .. })))
    });
    std::iter::once(&blocks[at]).chain(retry).cloned().collect()
}

/// The one line the sheet says above the section.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Line {
    None,
    /// A code was asked for and has not come.
    Asking,
    /// The code on screen ran out of time.
    Expired,
    /// HOST-SUPPLIED: the hub's sentence for a code refused or not shown, or another failure
    /// of This PC while the sheet is open.
    Failed(String),
    /// HOST-SUPPLIED: what went well, as the hub said it (Reset Pairing Attempts).
    Said(String),
}

impl Line {
    /// The line's words, as its live region says them. None: no line.
    pub fn words(&self) -> Option<&str> {
        match self {
            Line::None => None,
            Line::Asking => Some(app_shell::WORKING),
            Line::Expired => Some(interface::CODE_EXPIRED),
            Line::Failed(text) | Line::Said(text) => Some(text),
        }
    }
}

/// What the sheet knows between its drawings.
#[derive(Default)]
pub struct CodeSheet {
    is_open: bool,
    /// SECRET: a code was asked for while this one (or none) was on screen.
    asked: Option<Zeroizing<String>>,
    /// The last drawing showed a code.
    had_code: bool,
    /// The person put the code away (Done): its going is no news.
    is_put_away: bool,
    is_expired: bool,
    /// HOST-SUPPLIED: the latest thing the hub told while the sheet is open.
    told: Option<(String, bool)>,
}

impl CodeSheet {
    pub fn is_open(&self) -> bool {
        self.is_open
    }

    /// The sheet opens with nothing said.
    pub fn open(&mut self) {
        *self = Self {
            is_open: true,
            ..Self::default()
        };
    }

    pub fn close(&mut self) {
        *self = Self::default();
    }

    /// `act` was pressed in the sheet, while `section` was drawn.
    pub fn pressed(&mut self, act: &Act, section: &[Block]) {
        self.told = None;
        match act {
            Act::ShowCode => {
                self.is_expired = false;
                self.asked = Some(Zeroizing::new(
                    code_of(section).unwrap_or_default().to_owned(),
                ));
            }
            Act::HideCode => {
                self.is_expired = false;
                self.is_put_away = true;
            }
            _ => {}
        }
    }

    /// The hub told `text` while the sheet is open.
    pub fn told(&mut self, text: String, ok: bool) {
        self.asked = None;
        if !ok {
            self.is_expired = false;
        }
        self.told = Some((text, ok));
    }

    /// What the sheet says above `section`, drawn now.
    pub fn line(&mut self, section: &[Block]) -> Line {
        let shown = code_of(section);
        let is_answered = can_ask(section)
            || shown
                .is_some_and(|code| self.asked.as_deref().is_some_and(|asked| **asked != *code));
        if is_answered {
            self.asked = None;
        }
        let is_refused = matches!(self.told, Some((_, false)));
        if shown.is_some() {
            self.is_put_away = false;
            self.is_expired = false;
        } else if self.had_code && !self.is_put_away && self.asked.is_none() && !is_refused {
            self.is_expired = true;
        }
        self.had_code = shown.is_some();
        match &self.told {
            _ if self.asked.is_some() => Line::Asking,
            Some((text, false)) => Line::Failed(text.clone()),
            _ if self.is_expired => Line::Expired,
            Some((text, true)) => Line::Said(text.clone()),
            None => Line::None,
        }
    }
}

/// SECRET: the code `section` shows, if any.
fn code_of(section: &[Block]) -> Option<&str> {
    section.iter().find_map(|block| match block {
        Block::Code { code, .. } if !code.is_empty() => Some(code.as_str()),
        _ => None,
    })
}

/// Whether `section`'s Show Pairing Code (or New Code) can be pressed now.
fn can_ask(section: &[Block]) -> bool {
    section.iter().any(|block| match block {
        Block::Buttons(controls) => controls.iter().any(|control| {
            matches!(
                control,
                Control::Button {
                    act: Act::ShowCode,
                    enabled: true,
                    ..
                }
            )
        }),
        _ => false,
    })
}
