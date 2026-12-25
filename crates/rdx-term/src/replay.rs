//! The newest rows of a plain `capture-pane -p` that fit a byte bound.
//!
//! Pane reset replay, history fitting, and UTF-8 tail tracking are not in this crate.
//! They move with pane streaming.

/// A `pane_capture` result: the newest rows within the byte bound.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneCapture {
    pub data: Vec<u8>,
    pub line_count: u32,
    pub truncated: bool,
}

/// The newest `requested_lines` rows of a plain capture, joined by LF, dropping the oldest
/// rows that do not fit `maximum_bytes`. `truncated` says rows were left out.
pub fn bounded_pane_capture(
    output: &[u8],
    requested_lines: u32,
    maximum_bytes: usize,
) -> PaneCapture {
    let stripped = strip_capture_line_feed(output);
    let mut rows: Vec<&[u8]> = if stripped.is_empty() {
        Vec::new()
    } else {
        stripped.split(|&byte| byte == b'\n').collect()
    };
    while rows.last().is_some_and(|row| row.is_empty()) {
        rows.pop();
    }
    let requested_count = usize::try_from(requested_lines)
        .unwrap_or(usize::MAX)
        .min(rows.len());
    let requested = &rows[rows.len() - requested_count..];
    let mut kept = 0;
    let mut kept_bytes = 0;
    for row in requested.iter().rev() {
        let separator = usize::from(kept > 0);
        if row.len() + separator > maximum_bytes - kept_bytes {
            break;
        }
        kept += 1;
        kept_bytes += row.len() + separator;
    }
    let selected = &requested[requested.len() - kept..];
    PaneCapture {
        data: selected.join(&b'\n'),
        line_count: u32::try_from(kept).unwrap_or(u32::MAX),
        truncated: rows.len() > requested.len() || kept < requested.len(),
    }
}

fn strip_capture_line_feed(output: &[u8]) -> &[u8] {
    output.strip_suffix(b"\n").unwrap_or(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_capture_keeps_the_newest_rows_within_its_bound() {
        let whole = bounded_pane_capture(b"one\ntwo\nthree\n\n\n", 5, 1_000);
        assert_eq!(
            whole,
            PaneCapture {
                data: b"one\ntwo\nthree".to_vec(),
                line_count: 3,
                truncated: false
            }
        );

        let fewer = bounded_pane_capture(b"one\ntwo\nthree\n", 2, 1_000);
        assert_eq!(
            fewer,
            PaneCapture {
                data: b"two\nthree".to_vec(),
                line_count: 2,
                truncated: true
            }
        );

        let bounded = bounded_pane_capture(b"one\ntwo\nthree\n", 3, 9);
        assert_eq!(
            bounded,
            PaneCapture {
                data: b"two\nthree".to_vec(),
                line_count: 2,
                truncated: true
            }
        );

        assert_eq!(
            bounded_pane_capture(b"", 3, 9),
            PaneCapture {
                data: Vec::new(),
                line_count: 0,
                truncated: false
            }
        );
    }
}
