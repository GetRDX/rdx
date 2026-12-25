//! Text rules shared by requests and frames, matching the Node helper's JavaScript.

const C0_LAST: char = '\u{1f}';
const DEL: char = '\u{7f}';
const C1_LAST: char = '\u{9f}';
const UTF8_CONTINUATION_MASK: u8 = 0b1100_0000;
const UTF8_CONTINUATION_BITS: u8 = 0b1000_0000;

/// The helper's control characters: U+0000-U+001F and U+007F-U+009F.
pub(crate) fn is_control(character: char) -> bool {
    character <= C0_LAST || (DEL..=C1_LAST).contains(&character)
}

pub(crate) fn has_control(text: &str) -> bool {
    text.chars().any(is_control)
}

/// JavaScript's `String.prototype.trim` set: WhiteSpace (Zs, tab, VT, FF, BOM) and line
/// terminators. It differs from Rust's `char::is_whitespace` by U+FEFF (trimmed here) and
/// U+0085 (not trimmed here; it is a control character, refused anyway).
fn is_js_whitespace(character: char) -> bool {
    matches!(
        character,
        '\u{09}'
            | '\u{0a}'
            | '\u{0b}'
            | '\u{0c}'
            | '\u{0d}'
            | '\u{20}'
            | '\u{a0}'
            | '\u{1680}'
            | '\u{2000}'
            ..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
    )
}

/// Whether `text.trim()` would be empty in JavaScript.
pub(crate) fn is_blank(text: &str) -> bool {
    text.chars().all(is_js_whitespace)
}

/// `cleanBoundedText`: every control character becomes a space, then the text is cut to at
/// most `maximum_bytes` UTF-8 bytes on a character boundary.
pub(crate) fn clean_bounded_text(text: &str, maximum_bytes: usize) -> String {
    let cleaned: String = text
        .chars()
        .map(|character| {
            if is_control(character) {
                ' '
            } else {
                character
            }
        })
        .collect();
    if cleaned.len() <= maximum_bytes {
        return cleaned;
    }
    let bytes = cleaned.as_bytes();
    let mut end = maximum_bytes;
    while end > 0 && bytes[end] & UTF8_CONTINUATION_MASK == UTF8_CONTINUATION_BITS {
        end -= 1;
    }
    cleaned[..end].to_owned()
}
