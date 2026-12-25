//! Line-ending conversion between the wire (LF) and the Windows clipboard (CRLF).

/// Windows clipboard text uses CRLF; the wire carries LF. A lone CR is kept.
pub fn to_crlf(text: &str) -> String {
    let mut converted = String::with_capacity(text.len() + text.matches('\n').count());
    let mut previous = '\0';
    for character in text.chars() {
        if character == '\n' && previous != '\r' {
            converted.push('\r');
        }
        converted.push(character);
        previous = character;
    }
    converted
}

/// Converts CRLF pairs to LF and leaves every other character unchanged.
pub fn to_lf(text: &str) -> String {
    text.replace("\r\n", "\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lf_becomes_crlf_without_doubling_existing_pairs() {
        assert_eq!(to_crlf("a\nb\r\nc\rd\n"), "a\r\nb\r\nc\rd\r\n");
        assert_eq!(to_crlf(""), "");
        assert_eq!(to_crlf("\n\n"), "\r\n\r\n");
    }

    #[test]
    fn crlf_becomes_lf_and_lone_cr_is_kept() {
        assert_eq!(to_lf("a\r\nb\rc\n"), "a\nb\rc\n");
        assert_eq!(to_lf(&to_crlf("x\ny\n")), "x\ny\n");
    }
}
