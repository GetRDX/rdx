//! Exact tmux object ids: `$N` sessions (workspaces), `@N` windows (tabs), `%N` panes.

const WORKSPACE_SIGIL: u8 = b'$';
const TAB_SIGIL: u8 = b'@';
const PANE_SIGIL: u8 = b'%';

/// Whether `value` is an exact tmux session id such as `$0`, with no leading zero.
pub fn is_workspace_id(value: &str) -> bool {
    is_exact_id(value, WORKSPACE_SIGIL)
}

/// Whether `value` is an exact tmux window id such as `@0`, with no leading zero.
pub fn is_tab_id(value: &str) -> bool {
    is_exact_id(value, TAB_SIGIL)
}

/// Whether `value` is an exact tmux pane id such as `%0`, with no leading zero.
pub fn is_pane_id(value: &str) -> bool {
    is_exact_id(value, PANE_SIGIL)
}

fn is_exact_id(value: &str, sigil: u8) -> bool {
    match value.as_bytes().split_first() {
        Some((&first, number)) if first == sigil => is_canonical_decimal(number),
        _ => false,
    }
}

/// `0` or a run of ASCII digits that does not start with `0` (JavaScript's `0|[1-9]\d*`).
pub(crate) fn is_canonical_decimal(number: &[u8]) -> bool {
    match number {
        [b'0'] => true,
        [first, rest @ ..] => (b'1'..=b'9').contains(first) && rest.iter().all(u8::is_ascii_digit),
        [] => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_id_is_its_sigil_and_a_decimal_number_without_a_leading_zero() {
        for (value, workspace, tab, pane) in [
            ("$0", true, false, false),
            ("$12", true, false, false),
            ("@0", false, true, false),
            ("@40", false, true, false),
            ("%0", false, false, true),
            ("%7", false, false, true),
            ("$01", false, false, false),
            ("@01", false, false, false),
            ("%01", false, false, false),
            ("$", false, false, false),
            ("%", false, false, false),
            ("", false, false, false),
            ("0", false, false, false),
            ("$-1", false, false, false),
            ("$1a", false, false, false),
            ("% 1", false, false, false),
            ("$\u{0661}", false, false, false),
            ("dev", false, false, false),
        ] {
            assert_eq!(is_workspace_id(value), workspace, "{value:?}");
            assert_eq!(is_tab_id(value), tab, "{value:?}");
            assert_eq!(is_pane_id(value), pane, "{value:?}");
        }
    }
}
