//! The tables the owner reads of what the RDX account holds: `rdx host guest list` and
//! `rdx auth devices`. Columns are padded to their widest cell, times read relative to now, and
//! text the service was sent by another computer is made safe for the terminal.

use std::time::{SystemTime, UNIX_EPOCH};

/// Now, in seconds since 1970.
pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| {
            i64::try_from(since.as_secs()).unwrap_or(i64::MAX)
        })
}

/// `rows` as lines, each cell padded to its column's widest, with no trailing space.
pub fn lines<const N: usize>(rows: &[[String; N]]) -> Vec<String> {
    let widths: Vec<usize> = (0..N)
        .map(|column| rows.iter().map(|row| row[column].chars().count()).max())
        .map(Option::unwrap_or_default)
        .collect();
    rows.iter()
        .map(|row| {
            let cells = row
                .iter()
                .zip(&widths)
                .map(|(cell, width)| format!("{cell:<width$}"));
            cells.collect::<Vec<_>>().join("  ").trim_end().to_owned()
        })
        .collect()
}

/// Text another computer chose, as a table shows it: it is not trusted with the terminal, so
/// control characters are dropped, and one longer than `width` is cut.
pub fn printable(text: &str, width: usize) -> String {
    let text: String = text
        .chars()
        .filter(|character| !character.is_control())
        .collect();
    if text.chars().count() <= width {
        return text;
    }
    let cut: String = text.chars().take(width.saturating_sub(1)).collect();
    format!("{cut}…")
}

/// `at` as the time from `now` that an owner reads at a glance: minutes, hours, then days.
pub fn when(at: i64, now: i64) -> String {
    let seconds = now.abs_diff(at);
    let (amount, unit) = match seconds {
        0..=3599 => (seconds / 60, "min"),
        3600..=86_399 => (seconds / 3600, "h"),
        _ => (
            seconds / 86_400,
            if seconds < 2 * 86_400 { "day" } else { "days" },
        ),
    };
    match (at <= now, amount) {
        (true, 0) => "just now".to_owned(),
        (true, _) => format!("{amount} {unit} ago"),
        (false, 0) => "in under 1 min".to_owned(),
        (false, _) => format!("in {amount} {unit}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_792_663_200;

    /// A name a host chose cannot move the cursor or recolour the terminal, and a long one
    /// does not widen the table.
    #[test]
    fn text_from_another_computer_is_stripped_of_control_characters_and_cut() {
        assert_eq!(printable("Mac\u{1b}[31m\nbook", 24), "Mac[31mbook");
        let cut = printable(&"x".repeat(40), 24);
        assert_eq!(cut.chars().count(), 24);
        assert!(cut.ends_with('…'));
    }

    #[test]
    fn times_read_in_the_largest_whole_unit_before_or_after_now() {
        for (at, expected) in [
            (NOW, "just now"),
            (NOW - 59, "just now"),
            (NOW - 60, "1 min ago"),
            (NOW - 3600, "1 h ago"),
            (NOW - 86_400, "1 day ago"),
            (NOW - 5 * 86_400, "5 days ago"),
            (NOW + 30, "in under 1 min"),
            (NOW + 7200, "in 2 h"),
        ] {
            assert_eq!(when(at, NOW), expected);
        }
    }
}
