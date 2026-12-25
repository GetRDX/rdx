//! Visible pairing-code entry shared by terminal front-ends and the app.
//!
//! The host prints codes as `XXXX-XXXX`, so the prompt echoes what is typed in that same
//! shape: characters are uppercased, the hyphen appears on its own after the fourth
//! character, and a typed hyphen or space there is accepted without doubling it. The code
//! is single-use, short-lived and already on the host's screen, so echoing it adds no
//! exposure; the buffer is still zeroized like any other copy of the code.

use rdx_session::lan::PairingCode;
use zeroize::{Zeroize, Zeroizing};

pub const ALPHABET: &[u8] = b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ";
const LENGTH: usize = 8;
pub const GROUP: usize = 4;
const SEPARATOR: u8 = b'-';
const ERASE: &[u8] = b"\x08 \x08";
const BELL: u8 = 0x07;
const NEWLINE: &[u8] = b"\r\n";
const ESCAPE: u16 = 0x1b;

/// What the terminal should do after one key.
pub enum Step {
    Editing,
    Submitted(PairingCode),
    Cancelled,
}

/// Bytes to write back to the terminal for one batch of keys. It rings at most once per
/// batch so a pasted sentence does not ring for every rejected character.
#[derive(Default)]
pub struct Echo(Zeroizing<Vec<u8>>);

impl Echo {
    pub fn bytes(&self) -> &[u8] {
        &self.0
    }

    fn push(&mut self, bytes: &[u8]) {
        self.0.extend_from_slice(bytes);
    }

    fn bell(&mut self) {
        if !self.0.contains(&BELL) {
            self.0.push(BELL);
        }
    }
}

/// Terminal escape sequences (arrow and function keys, bracketed paste markers) must not
/// leak their final letters into the code: `ESC [ A` would otherwise add a valid `A`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Sequence {
    None,
    Escape,
    /// Escape ended a read. The next read may carry the rest of a key sequence, or it may
    /// be the Escape key itself followed by an ordinary key.
    EscapeEnded,
    Csi,
    Ss3,
}

pub struct CodeEntry {
    code: Zeroizing<[u8; LENGTH]>,
    length: usize,
    separator_shown: bool,
    sequence: Sequence,
}

impl Default for CodeEntry {
    fn default() -> Self {
        Self {
            code: Zeroizing::new([0; LENGTH]),
            length: 0,
            separator_shown: false,
            sequence: Sequence::None,
        }
    }
}

/// Shows only how much was typed: the state must be printable without exposing the code.
impl std::fmt::Debug for CodeEntry {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "CodeEntry({} entered)", self.length)
    }
}

impl CodeEntry {
    /// Applies one input unit: a byte from a Unix terminal or a UTF-16 unit from the
    /// Windows console.
    pub fn key(&mut self, key: u16, echo: &mut Echo) -> Step {
        if self.in_sequence(key) {
            return Step::Editing;
        }
        match key {
            0x0d | 0x0a => return self.submit(echo),
            0x03 | 0x04 | 0x1a => return self.cancel(echo),
            0x08 | 0x7f => self.backspace(echo),
            0x15 => self.clear(echo),
            ESCAPE => self.sequence = Sequence::Escape,
            0x20 | 0x2d => self.separator(echo),
            // UTF-8 continuation bytes and UTF-16 low surrogates belong to a character
            // whose first unit was already rejected.
            0x80..=0xbf | 0xdc00..=0xdfff => {}
            0x21..=0x7e => self.character(key as u8, echo),
            _ => echo.bell(),
        }
        Step::Editing
    }

    /// One key for a front-end that draws the field itself from `visible`, so there is no
    /// terminal echo to keep. The rules stay exactly those of `key`.
    pub fn press(&mut self, key: u16) -> Step {
        self.key(key, &mut Echo::default())
    }

    /// What is on screen: the characters entered so far and whether the hyphen after the
    /// fourth is shown. The hyphen is its own backspace step, so a drawn field must follow
    /// this flag rather than assume one. Backspacing past the fourth character leaves the
    /// hyphen on screen while the state forgets it, so a longer entry always shows it.
    pub fn visible(&self) -> (&[u8], bool) {
        (
            &self.code[..self.length],
            self.separator_shown || self.length > GROUP,
        )
    }

    /// Ends one read. A lone Escape key press is not followed by more bytes in the same
    /// read, so it must not swallow the next key typed; a sequence split right after its
    /// Escape still continues with `[` or `O`, neither of which is a code character.
    pub fn end_batch(&mut self) {
        if self.sequence == Sequence::Escape {
            self.sequence = Sequence::EscapeEnded;
        }
    }

    /// True while typed characters are on screen without a submitted line ending, so the
    /// caller can move to a fresh line before printing anything else.
    pub fn has_visible_input(&self) -> bool {
        self.length > 0 || self.separator_shown
    }

    fn in_sequence(&mut self, key: u16) -> bool {
        match self.sequence {
            Sequence::None => false,
            Sequence::EscapeEnded => {
                self.sequence = match key {
                    0x5b => Sequence::Csi,
                    0x4f => Sequence::Ss3,
                    _ => Sequence::None,
                };
                self.sequence != Sequence::None
            }
            Sequence::Escape => {
                self.sequence = match key {
                    0x5b => Sequence::Csi,
                    0x4f => Sequence::Ss3,
                    _ => Sequence::None,
                };
                true
            }
            Sequence::Csi => {
                if !(0x20..=0x3f).contains(&key) {
                    self.sequence = Sequence::None;
                }
                true
            }
            Sequence::Ss3 => {
                self.sequence = Sequence::None;
                true
            }
        }
    }

    fn character(&mut self, byte: u8, echo: &mut Echo) {
        let byte = byte.to_ascii_uppercase();
        if self.length == LENGTH || !ALPHABET.contains(&byte) {
            echo.bell();
            return;
        }
        if self.length == GROUP && !self.separator_shown {
            self.show_separator(echo);
        }
        self.code[self.length] = byte;
        self.length += 1;
        echo.push(&[byte]);
        if self.length == GROUP {
            self.show_separator(echo);
        }
    }

    fn separator(&mut self, echo: &mut Echo) {
        if self.length == GROUP && !self.separator_shown {
            self.show_separator(echo);
        }
    }

    fn show_separator(&mut self, echo: &mut Echo) {
        self.separator_shown = true;
        echo.push(&[SEPARATOR]);
    }

    /// Steps back one visible character, treating the hyphen as its own character.
    fn backspace(&mut self, echo: &mut Echo) {
        if self.length == GROUP && self.separator_shown {
            self.separator_shown = false;
        } else if self.length > 0 {
            self.length -= 1;
            self.code[self.length].zeroize();
            self.separator_shown = self.length == GROUP;
        } else {
            return;
        }
        echo.push(ERASE);
    }

    fn clear(&mut self, echo: &mut Echo) {
        while self.has_visible_input() {
            self.backspace(echo);
        }
    }

    fn submit(&mut self, echo: &mut Echo) -> Step {
        if self.length != LENGTH {
            echo.bell();
            return Step::Editing;
        }
        let code = PairingCode::parse(&self.code[..]);
        self.reset();
        echo.push(NEWLINE);
        // Only alphabet characters are ever stored, so parsing cannot fail; if it somehow
        // did, the entry starts over rather than submitting anything.
        code.map_or(Step::Editing, Step::Submitted)
    }

    fn cancel(&mut self, echo: &mut Echo) -> Step {
        if self.has_visible_input() {
            echo.push(NEWLINE);
        }
        self.reset();
        Step::Cancelled
    }

    fn reset(&mut self) {
        self.code.zeroize();
        self.length = 0;
        self.separator_shown = false;
        self.sequence = Sequence::None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Typed {
        echo: Vec<u8>,
        code: Option<[u8; LENGTH]>,
        cancelled: bool,
    }

    fn type_batches(entry: &mut CodeEntry, batches: &[&[u8]]) -> Typed {
        let mut typed = Typed {
            echo: Vec::new(),
            code: None,
            cancelled: false,
        };
        for batch in batches {
            let mut echo = Echo::default();
            for byte in *batch {
                // Front-ends stop reading a batch once the prompt has finished.
                match entry.key(u16::from(*byte), &mut echo) {
                    Step::Editing => continue,
                    Step::Submitted(code) => typed.code = Some(code.expose(|bytes| *bytes)),
                    Step::Cancelled => typed.cancelled = true,
                }
                break;
            }
            entry.end_batch();
            typed.echo.extend_from_slice(echo.bytes());
        }
        typed
    }

    fn type_keys(keys: &[u8]) -> Typed {
        type_batches(&mut CodeEntry::default(), &[keys])
    }

    /// Replays echo bytes the way a terminal would draw them on one line.
    fn screen(echo: &[u8]) -> String {
        let mut line = Vec::new();
        let mut cursor = 0;
        for byte in echo {
            match byte {
                0x08 => cursor -= 1,
                b'\r' | b'\n' | &BELL => {}
                byte => {
                    line.truncate(cursor);
                    line.push(*byte);
                    cursor += 1;
                }
            }
        }
        String::from_utf8(line[..cursor].to_vec())
            .unwrap()
            .trim_end()
            .to_owned()
    }

    #[test]
    fn typed_characters_are_visible_uppercased_and_grouped() {
        let typed = type_keys(b"abcd");
        assert_eq!(typed.echo, b"ABCD-");
        let typed = type_keys(b"abcdefgh\r");
        assert_eq!(typed.echo, b"ABCD-EFGH\r\n");
        assert_eq!(typed.code.as_ref(), Some(b"ABCDEFGH"));
    }

    #[test]
    fn a_typed_separator_after_the_group_is_not_doubled() {
        for input in [&b"ABCD-EFGH\n"[..], b"ABCD EFGH\n", b"abcd--efgh\n"] {
            let typed = type_keys(input);
            assert_eq!(screen(&typed.echo), "ABCD-EFGH");
            assert_eq!(typed.code.as_ref(), Some(b"ABCDEFGH"));
        }
    }

    #[test]
    fn separators_elsewhere_are_ignored_silently() {
        let typed = type_keys(b" -AB-C D-EF GH \n");
        assert_eq!(typed.echo, b"ABCD-EFGH\r\n");
        assert_eq!(typed.code.as_ref(), Some(b"ABCDEFGH"));
    }

    #[test]
    fn pasted_codes_in_every_printed_form_are_accepted() {
        for paste in [
            &b"ABCD-EFGH\n"[..],
            b"abcdefgh\n",
            b"ABCD EFGH\r",
            b"abcd-efgh\r\n",
        ] {
            let typed = type_keys(paste);
            assert_eq!(typed.code.as_ref(), Some(b"ABCDEFGH"), "{paste:?}");
            assert!(!typed.echo.contains(&BELL), "{paste:?}");
        }
    }

    #[test]
    fn backspace_steps_back_across_the_hyphen() {
        let mut entry = CodeEntry::default();
        let typed = type_batches(&mut entry, &[b"ABCDE", b"\x7f"]);
        assert_eq!(screen(&typed.echo), "ABCD-");
        let typed = type_batches(&mut entry, &[b"\x7f"]);
        assert_eq!(typed.echo, ERASE);
        let typed = type_batches(&mut entry, &[b"\x08"]);
        assert_eq!(typed.echo, ERASE);
        let typed = type_batches(&mut entry, &[b"D"]);
        assert_eq!(typed.echo, b"D-");
        let typed = type_batches(&mut entry, &[b"\x7f\x7fE"]);
        assert_eq!(typed.echo, [ERASE, ERASE, b"E-"].concat());
        let typed = type_batches(&mut entry, &[b"FGHJ\n"]);
        assert_eq!(typed.code.as_ref(), Some(b"ABCEFGHJ"));
    }

    #[test]
    fn typing_after_the_erased_hyphen_puts_it_back() {
        let mut entry = CodeEntry::default();
        type_batches(&mut entry, &[b"ABCD\x7f"]);
        let typed = type_batches(&mut entry, &[b"E"]);
        assert_eq!(typed.echo, b"-E");
        let typed = type_batches(&mut entry, &[b"FGH\n"]);
        assert_eq!(typed.code.as_ref(), Some(b"ABCDEFGH"));
    }

    #[test]
    fn backspace_on_an_empty_prompt_writes_nothing() {
        let typed = type_keys(b"\x7f\x08");
        assert!(typed.echo.is_empty());
    }

    #[test]
    fn characters_outside_the_code_alphabet_ring_without_echo() {
        for rejected in *b"01OoIi!\t_" {
            let typed = type_keys(&[b'A', rejected]);
            assert_eq!(typed.echo, [b'A', BELL], "{:?}", rejected as char);
        }
    }

    #[test]
    fn a_batch_of_rejected_characters_rings_once() {
        let typed = type_keys(b"0000");
        assert_eq!(typed.echo, [BELL]);
    }

    #[test]
    fn a_ninth_character_is_rejected_and_the_first_eight_submit() {
        let typed = type_keys(b"23456789A\n");
        assert_eq!(typed.echo, b"2345-6789\x07\r\n");
        assert_eq!(typed.code.as_ref(), Some(b"23456789"));
    }

    #[test]
    fn enter_submits_only_a_complete_code() {
        let mut entry = CodeEntry::default();
        let typed = type_batches(&mut entry, &[b"\n", b"ABCD\n", b"EFG\r"]);
        assert!(typed.code.is_none());
        assert_eq!(typed.echo, b"\x07ABCD-\x07EFG\x07");
        let typed = type_batches(&mut entry, &[b"H\r"]);
        assert_eq!(typed.code.as_ref(), Some(b"ABCDEFGH"));
        assert!(!entry.has_visible_input());
    }

    #[test]
    fn control_c_control_d_and_control_z_cancel() {
        for key in [0x03, 0x04, 0x1a] {
            let mut entry = CodeEntry::default();
            let typed = type_batches(&mut entry, &[b"ABC", &[key]]);
            assert!(typed.cancelled);
            assert_eq!(typed.echo, b"ABC\r\n");
            assert!(typed.code.is_none());
            assert!(!entry.has_visible_input());
        }
        let typed = type_keys(&[0x03]);
        assert!(typed.cancelled);
        assert!(typed.echo.is_empty());
    }

    #[test]
    fn control_u_clears_the_whole_entry() {
        let mut entry = CodeEntry::default();
        type_batches(&mut entry, &[b"ABCDEF"]);
        let typed = type_batches(&mut entry, &[b"\x15"]);
        assert_eq!(typed.echo, ERASE.repeat(7));
        assert!(!entry.has_visible_input());
        let typed = type_batches(&mut entry, &[b"23456789\n"]);
        assert_eq!(typed.code.as_ref(), Some(b"23456789"));
    }

    #[test]
    fn terminal_escape_sequences_add_nothing() {
        let arrows = b"\x1b[A\x1b[B\x1b[C\x1b[D\x1b[1;5D\x1bOP\x1b[3~";
        let typed = type_keys(&[&arrows[..], b"AB"].concat());
        assert_eq!(typed.echo, b"AB");
        let paste = b"\x1b[200~abcd-efgh\x1b[201~\r";
        let typed = type_keys(paste);
        assert_eq!(typed.code.as_ref(), Some(b"ABCDEFGH"));
        assert_eq!(typed.echo, b"ABCD-EFGH\r\n");
    }

    #[test]
    fn a_lone_escape_key_does_not_swallow_the_next_key() {
        let mut entry = CodeEntry::default();
        let typed = type_batches(&mut entry, &[b"\x1b", b"A"]);
        assert_eq!(typed.echo, b"A");
    }

    #[test]
    fn escape_sequences_split_across_reads_are_still_consumed() {
        let mut entry = CodeEntry::default();
        let typed = type_batches(&mut entry, &[b"\x1b[1;", b"5DB"]);
        assert_eq!(typed.echo, b"B");
    }

    #[test]
    fn an_escape_sequence_split_right_after_escape_is_still_consumed() {
        let mut entry = CodeEntry::default();
        let typed = type_batches(&mut entry, &[b"A\x1b", b"[DB"]);
        assert_eq!(typed.echo, b"AB");
        let typed = type_batches(&mut entry, &[b"\x1b", b"OPC"]);
        assert_eq!(typed.echo, b"C");
    }

    #[test]
    fn escape_with_another_key_in_one_read_is_an_alt_chord_and_adds_nothing() {
        let typed = type_keys(b"\x1bAB");
        assert_eq!(typed.echo, b"B");
    }

    #[test]
    fn non_ascii_input_rings_once_per_character() {
        let typed = type_keys("Aé".as_bytes());
        assert_eq!(typed.echo, [b'A', BELL]);
        let mut entry = CodeEntry::default();
        let mut echo = Echo::default();
        for unit in "B😀".encode_utf16() {
            entry.key(unit, &mut echo);
        }
        assert_eq!(echo.bytes(), [b'B', BELL]);
    }

    /// Keys sent through `press` leave the same field on screen as the terminal echo draws.
    #[test]
    fn the_visible_field_matches_what_the_echo_draws() {
        let sequences: [&[u8]; 6] = [
            b"",
            b"ab",
            b"abcd",
            b"abcd-ef",
            b"abcdefg-h-",
            b"abcdef\x15x",
        ];
        for keys in sequences {
            let mut pressed = CodeEntry::default();
            let mut keyed = CodeEntry::default();
            let mut echo = Echo::default();
            for key in keys {
                pressed.press(u16::from(*key));
                keyed.key(u16::from(*key), &mut echo);
            }
            let (entered, separator) = pressed.visible();
            let (first, second) = entered.split_at(entered.len().min(GROUP));
            let drawn = format!(
                "{}{}{}",
                std::str::from_utf8(first).unwrap(),
                if separator { "-" } else { "" },
                std::str::from_utf8(second).unwrap()
            );
            assert_eq!(drawn, screen(echo.bytes()), "{keys:?}");
        }
    }

    #[test]
    fn visible_input_tracks_what_is_on_screen() {
        let mut entry = CodeEntry::default();
        assert!(!entry.has_visible_input());
        type_batches(&mut entry, &[b"A"]);
        assert!(entry.has_visible_input());
        type_batches(&mut entry, &[b"\x7f"]);
        assert!(!entry.has_visible_input());
    }

    #[test]
    fn the_prompt_accepts_the_host_printed_grouping() {
        let printed = format!("{}{}{}", "ABCD", char::from(SEPARATOR), "EFGH");
        let typed = type_keys(format!("{printed}\n").as_bytes());
        assert_eq!(screen(&typed.echo), printed);
        let host = rdx_session::lan::PairingCode::parse(printed.as_bytes()).unwrap();
        host.expose(|code| assert_eq!(typed.code.as_ref(), Some(code)));
    }
}
