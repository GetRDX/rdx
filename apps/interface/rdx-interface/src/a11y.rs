//! What GPUI's element builders do not say to AccessKit, said through an element's
//! synthetic-children hook (`A11ySubtreeBuilder::parent_node`), which runs while the element's
//! own node is still open.

use gpui::{A11ySubtreeBuilder, Role, accesskit};

/// A disabled control: macOS answers `isAccessibilityEnabled` false (with the vendored
/// `accesskit_macos`, "dimmed"), AT-SPI drops ENABLED and SENSITIVE, UIA reports
/// IsEnabled false. The control is also left out of the Tab order by its caller.
pub fn mark_disabled(builder: &mut A11ySubtreeBuilder) {
    builder.parent_node().set_disabled();
}

/// A told live region: its words are the outcome of a press or of typing in this window, so they
/// are said at once (`Live::Assertive`: AT-SPI `object:announcement` with detail1 2, UIA
/// LiveSetting Assertive). macOS says every live region at high priority, ambient ones too
/// (`vendor/PATCHES.md`, D8).
pub fn mark_told(builder: &mut A11ySubtreeBuilder) {
    builder.parent_node().set_live(accesskit::Live::Assertive);
}

/// An ambient live region: its words are a change the world made, not one a press in this
/// window asked for, so they wait their turn (`Live::Polite`: AT-SPI `object:announcement` with
/// detail1 1, UIA LiveSetting Polite). macOS says them at high priority all the same
/// (`vendor/PATCHES.md`, D8).
pub fn mark_ambient(builder: &mut A11ySubtreeBuilder) {
    builder.parent_node().set_live(accesskit::Live::Polite);
}

/// A told live region under the element's node that says `words` and draws nothing: a synthetic
/// `Role::Label`, whose value is what an adapter announces as it appears and as it changes
/// (`key` keeps its node the same one between drawings). Assertive on AT-SPI and UIA, at high
/// priority on macOS, like [`mark_told`].
pub fn push_told_words(builder: &mut A11ySubtreeBuilder, key: &str, words: &str) {
    let mut region = accesskit::Node::new(Role::Label);
    region.set_value(words);
    region.set_live(accesskit::Live::Assertive);
    let id = builder.synthetic_node_id(key);
    builder.push_child(id, region);
}

/// Something under way, such as a row whose join is connecting.
pub fn mark_busy(builder: &mut A11ySubtreeBuilder) {
    builder.parent_node().set_busy();
}

/// Static words as one AccessKit text run under the element's node, so an adapter can offer
/// them as text: Orca speaks a heading's words only from its Text interface (`vendor/PATCHES.md`,
/// accesskit_consumer). A run's lists hold `u8`s, so words longer than 255 characters, or with
/// a character longer than 255 bytes, get no run.
pub fn push_text_run(builder: &mut A11ySubtreeBuilder, words: &str) {
    let Ok(character_lengths) = words
        .chars()
        .map(|character| u8::try_from(character.len_utf8()))
        .collect::<Result<Vec<u8>, _>>()
    else {
        return;
    };
    if character_lengths.is_empty() || character_lengths.len() > usize::from(u8::MAX) {
        return;
    }
    let word_starts = word_starts(words);
    let mut run = accesskit::Node::new(Role::TextRun);
    run.set_value(words);
    run.set_character_lengths(character_lengths);
    run.set_word_starts(word_starts);
    let id = builder.synthetic_node_id("rdx-text-run");
    builder.push_child(id, run);
}

/// A word starts at the first character after whitespace (AccessKit's convention), the first
/// character excepted. The caller has checked that the words are at most 255 characters.
fn word_starts(words: &str) -> Vec<u8> {
    let mut was_space = true;
    let mut starts = Vec::new();
    for (index, character) in words.chars().enumerate() {
        let is_space = character.is_whitespace();
        if was_space && !is_space && index != 0 {
            starts.extend(u8::try_from(index).ok());
        }
        was_space = is_space;
    }
    starts
}

/// A code as a screen reader should say it: each character on its own, so it is spelled out
/// rather than read as a word, with a pause where the code's hyphen stands.
pub fn spelled(code: &str) -> String {
    code.split('-')
        .filter(|group| !group.is_empty())
        .map(|group| {
            group
                .chars()
                .map(String::from)
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect::<Vec<_>>()
        .join(", ")
}
