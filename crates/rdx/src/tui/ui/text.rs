//! Text helpers. Everything that came from the network, a peer or a pairing file goes through
//! `safe_text` (via `cell` or `shown`) before it is drawn, so escape and bidi control characters cannot reach the terminal.
use crate::discovery::{safe_line, safe_text};
use ratatui::text::Span;

const SPINNER: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];

pub fn width(text: &str) -> usize {
    Span::raw(text).width()
}

/// Shortens `text` to `max` columns, ending in an ellipsis when it was cut.
pub fn fit(text: &str, max: usize) -> String {
    if width(text) <= max {
        return text.to_string();
    }
    let mut out = String::new();
    let mut used = 0;
    for c in text.chars() {
        let columns = width(c.encode_utf8(&mut [0; 4]));
        if used + columns + 1 > max {
            break;
        }
        out.push(c);
        used += columns;
    }
    if max > 0 {
        out.push('…');
    }
    out
}

/// Cleaned, fitted to `columns` and padded with spaces to exactly that width.
pub fn cell(value: &str, columns: usize) -> String {
    let text = fit(&safe_text(value), columns);
    let padding = columns.saturating_sub(width(&text));
    format!("{text}{}", " ".repeat(padding))
}

pub fn shown(value: &str, columns: usize) -> String {
    fit(&safe_text(value), columns)
}

/// Cleaned and cut to `columns`, keeping the end of the text behind a leading ellipsis.
pub fn shown_tail(value: &str, columns: usize) -> String {
    let text = safe_text(value);
    if width(&text) <= columns {
        return text;
    }
    let mut kept = Vec::new();
    let mut used = 0;
    for c in text.chars().rev() {
        let next = used + width(c.encode_utf8(&mut [0; 4]));
        if next + 1 > columns {
            break;
        }
        kept.push(c);
        used = next;
    }
    if columns == 0 {
        return String::new();
    }
    kept.push('…');
    kept.iter().rev().collect()
}

/// Cleaned and wrapped at word breaks into at most `max_rows` lines of at most `columns`; a
/// word longer than a line is split, and text that needs more lines ends in an ellipsis.
/// Always at least one line.
pub fn wrap(value: &str, columns: usize, max_rows: usize) -> Vec<String> {
    wrap_cleaned(&safe_text(value), columns, max_rows)
}

/// `wrap` for a sentence of RDX's own that names several devices, cleaned and all of it, in
/// as many rows as it takes. Each name in it was cut to its length where it was read, and
/// `safe_text` would end the whole sentence at the length of one name, with nothing to show
/// for the rest. So it is cleaned word by word, each within the bound of a whole line.
pub fn wrap_whole(value: &str, columns: usize) -> Vec<String> {
    let words: Vec<String> = value.split_whitespace().map(safe_line).collect();
    wrap_cleaned(&words.join(" "), columns, usize::MAX)
}

/// `wrap` for text that was cleaned already, of whatever length the cleaning left it.
fn wrap_cleaned(text: &str, columns: usize, max_rows: usize) -> Vec<String> {
    let columns = columns.max(1);
    let mut lines = Vec::new();
    let mut line = String::new();
    for word in text.split_whitespace() {
        for piece in split_word(word, columns) {
            let gap = usize::from(!line.is_empty());
            if width(&line) + gap + width(&piece) > columns {
                lines.push(std::mem::take(&mut line));
            }
            if !line.is_empty() {
                line.push(' ');
            }
            line.push_str(&piece);
        }
    }
    lines.push(line);
    if lines.len() > max_rows.max(1) {
        lines.truncate(max_rows.max(1));
        if let Some(last) = lines.last_mut() {
            *last = fit(&format!("{last}…"), columns);
        }
    }
    lines
}

/// A whole line of RDX's own output, cleaned and all of it, in rows of at most `columns`.
/// It is cleaned as such a line is kept (`safe_line`): `safe_text` would end it at the
/// length of a name or a reason. A line that fits is one row with its own spacing, since
/// what a command printed can be aligned in columns; only a wider one is wrapped, as `wrap`
/// does.
pub fn rows(value: &str, columns: usize) -> Vec<String> {
    let line = safe_line(value);
    if width(&line) <= columns {
        return vec![line];
    }
    wrap_cleaned(&line, columns, usize::MAX)
}

/// A word cut into pieces that each fit `columns`.
fn split_word(word: &str, columns: usize) -> Vec<String> {
    let mut pieces = Vec::new();
    let mut piece = String::new();
    for c in word.chars() {
        if width(&piece) + width(c.encode_utf8(&mut [0; 4])) > columns {
            pieces.push(std::mem::take(&mut piece));
        }
        piece.push(c);
    }
    pieces.push(piece);
    pieces
}

pub fn spinner(frame: u64) -> char {
    SPINNER[(frame / 2) as usize % SPINNER.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fitting_cuts_with_an_ellipsis_and_never_exceeds_the_width() {
        assert_eq!(fit("short", 10), "short");
        assert_eq!(fit("a long device name", 8), "a long …");
        assert_eq!(fit("abc", 0), "");
        assert_eq!(cell("ab", 5), "ab   ");
        assert_eq!(cell("abcdefgh", 5), "abcd…");
        assert!(width(&fit("日本語のホスト名", 7)) <= 7);
    }

    /// What a command printed can be aligned in columns, which wrapping undoes, so only a
    /// line that does not fit is wrapped. It is wrapped whole, also past the length a name
    /// or a reason is cut at.
    #[test]
    fn a_line_that_fits_keeps_its_spacing_and_a_longer_one_loses_none_of_its_words() {
        let aligned = "  Over Tailscale:          rdx join synthetic";
        assert_eq!(rows(aligned, 54), [aligned]);
        let long = vec!["Synthetic words"; 40].join(" ");
        let wrapped = rows(&long, 54);
        assert!(wrapped.iter().all(|row| width(row) <= 54), "{wrapped:?}");
        assert_eq!(wrapped.join(" "), long);
    }

    /// A sentence that names many devices is longer than a whole line is kept, and loses
    /// none of its words. What could steer the terminal is taken out of it all the same.
    #[test]
    fn a_sentence_of_any_length_is_wrapped_whole_and_cleaned() {
        let hostile = vec!["Synthetic\u{1b}[31m host\u{202e}"; 200].join(", ");
        let cleaned = vec!["Synthetic[31m host"; 200].join(", ");
        assert!(cleaned.chars().count() > 1024);
        let wrapped = wrap_whole(&hostile, 54);
        assert!(wrapped.iter().all(|row| width(row) <= 54), "{wrapped:?}");
        assert_eq!(wrapped.join(" "), cleaned);
    }

    #[test]
    fn a_long_value_keeps_its_end_behind_a_leading_ellipsis() {
        assert_eq!(shown_tail("short", 10), "short");
        assert_eq!(shown_tail("abcdefghij", 5), "…ghij");
        assert_eq!(shown_tail("abc", 0), "");
        assert!(width(&shown_tail("日本語のホスト名", 7)) <= 7);
    }
}
