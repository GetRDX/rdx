//! One tmux format record: `|`-separated fields where `#{q:...}` escaped a `|` inside a
//! field with a backslash. Ported from `splitEscapedFields` and the field readers of
//! `tmuxRpcV2.ts`.

use crate::error::HelperError;
use crate::protocol::is_canonical_decimal;

/// The code of every malformed record.
pub(crate) const RECORD_INVALID: &str = "topology_invalid";

/// The largest integer JavaScript represents exactly (`Number.MAX_SAFE_INTEGER`).
const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;

/// Splits on every `|` that no backslash escapes; a backslash keeps the character after it,
/// and a trailing lone backslash is kept.
pub(crate) fn split_escaped_fields(value: &str) -> Vec<String> {
    let mut fields = Vec::new();
    let mut field = String::new();
    let mut characters = value.chars();
    while let Some(character) = characters.next() {
        match character {
            '\\' => field.push(characters.next().unwrap_or('\\')),
            '|' => fields.push(std::mem::take(&mut field)),
            other => field.push(other),
        }
    }
    fields.push(field);
    fields
}

pub(crate) fn invalid(field: &str) -> HelperError {
    HelperError::new(RECORD_INVALID, format!("tmux returned an invalid {field}"))
}

/// A canonical decimal (`0|[1-9]\d*`) of at most `MAX_SAFE_INTEGER`.
pub(crate) fn nonnegative(value: &str, field: &str) -> Result<u64, HelperError> {
    is_canonical_decimal(value.as_bytes())
        .then(|| value.parse::<u64>().ok())
        .flatten()
        .filter(|&number| number <= MAX_SAFE_INTEGER)
        .ok_or_else(|| invalid(field))
}

/// A canonical decimal from 1 through `maximum`.
pub(crate) fn positive(value: &str, field: &str, maximum: u64) -> Result<u64, HelperError> {
    nonnegative(value, field)
        .ok()
        .filter(|&number| number > 0 && number <= maximum)
        .ok_or_else(|| invalid(field))
}

/// `nonnegative` that fits a `u32`.
pub(crate) fn nonnegative_u32(value: &str, field: &str) -> Result<u32, HelperError> {
    u32::try_from(nonnegative(value, field)?).map_err(|_| invalid(field))
}

/// `positive` that fits a `u32`.
pub(crate) fn positive_u32(value: &str, field: &str, maximum: u32) -> Result<u32, HelperError> {
    u32::try_from(positive(value, field, u64::from(maximum))?).map_err(|_| invalid(field))
}

/// `0` or `1`.
pub(crate) fn boolean_field(value: &str, field: &str) -> Result<bool, HelperError> {
    match value {
        "0" => Ok(false),
        "1" => Ok(true),
        _ => Err(invalid(field)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fields_split_only_on_unescaped_separators() {
        assert_eq!(
            split_escaped_fields("STDIO_W|@1|2|name\\|with\\ spaces|1|layout"),
            ["STDIO_W", "@1", "2", "name|with spaces", "1", "layout"]
        );
        assert_eq!(split_escaped_fields("a||b\\\\|"), ["a", "", "b\\", ""]);
        assert_eq!(split_escaped_fields("tail\\"), ["tail\\"]);
        assert_eq!(split_escaped_fields(""), [""]);
    }

    #[test]
    fn numbers_are_canonical_decimals_within_their_range() {
        assert_eq!(nonnegative("0", "x"), Ok(0));
        assert_eq!(nonnegative("9007199254740991", "x"), Ok(MAX_SAFE_INTEGER));
        for refused in ["", "01", "-1", "+1", "1.0", " 1", "9007199254740992", "x"] {
            assert!(nonnegative(refused, "x").is_err(), "{refused:?}");
        }
        assert_eq!(positive("1000", "x", 1000), Ok(1000));
        assert!(positive("0", "x", 1000).is_err());
        assert!(positive("1001", "x", 1000).is_err());
        assert_eq!(nonnegative_u32("4294967295", "x"), Ok(u32::MAX));
        assert!(nonnegative_u32("4294967296", "x").is_err());
        assert_eq!(positive_u32("7", "x", 10), Ok(7));
    }

    #[test]
    fn a_refusal_names_the_field_and_never_the_value() {
        let refusal = boolean_field("yes", "pane dead").unwrap_err();
        assert_eq!(refusal.code, RECORD_INVALID);
        assert_eq!(refusal.message, "tmux returned an invalid pane dead");
        assert_eq!(boolean_field("1", "x"), Ok(true));
        assert_eq!(boolean_field("0", "x"), Ok(false));
        assert!(boolean_field("", "x").is_err());
    }
}
