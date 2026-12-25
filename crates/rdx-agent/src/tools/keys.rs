//! Key names and characters as HID usages of the keyboard page (0x07), which is what the
//! wire carries. Characters follow the US layout, the one a host's usages are named for.

pub(super) const LEFT_CTRL: u16 = 0xe0;
pub(super) const LEFT_SHIFT: u16 = 0xe1;
pub(super) const LEFT_ALT: u16 = 0xe2;
pub(super) const LEFT_GUI: u16 = 0xe3;
pub(super) const V: u16 = 0x19;

const LETTER_A: u16 = 0x04;
const DIGIT_1: u16 = 0x1e;
const DIGIT_0: u16 = 0x27;
const ENTER: u16 = 0x28;
const TAB: u16 = 0x2b;
const SPACE: u16 = 0x2c;
const F1: u16 = 0x3a;

const NAMED: &[(&str, u16)] = &[
    ("cmd", LEFT_GUI),
    ("command", LEFT_GUI),
    ("meta", LEFT_GUI),
    ("win", LEFT_GUI),
    ("super", LEFT_GUI),
    ("ctrl", LEFT_CTRL),
    ("control", LEFT_CTRL),
    ("alt", LEFT_ALT),
    ("option", LEFT_ALT),
    ("shift", LEFT_SHIFT),
    ("enter", ENTER),
    ("return", ENTER),
    ("escape", 0x29),
    ("esc", 0x29),
    ("backspace", 0x2a),
    ("tab", TAB),
    ("space", SPACE),
    ("insert", 0x49),
    ("home", 0x4a),
    ("pageup", 0x4b),
    ("delete", 0x4c),
    ("end", 0x4d),
    ("pagedown", 0x4e),
    ("right", 0x4f),
    ("left", 0x50),
    ("down", 0x51),
    ("up", 0x52),
];

/// The unshifted and shifted characters of the US layout's punctuation keys.
const PUNCTUATION: &[(char, char, u16)] = &[
    ('-', '_', 0x2d),
    ('=', '+', 0x2e),
    ('[', '{', 0x2f),
    (']', '}', 0x30),
    ('\\', '|', 0x31),
    (';', ':', 0x33),
    ('\'', '"', 0x34),
    ('`', '~', 0x35),
    (',', '<', 0x36),
    ('.', '>', 0x37),
    ('/', '?', 0x38),
];

/// The characters above the digits 1 to 9 and 0.
const SHIFTED_DIGITS: &str = "!@#$%^&*()";

/// The key that types `character` on a US layout, and whether it needs shift.
pub(super) fn us_key(character: char) -> Option<(u16, bool)> {
    let offset = |base: char| u16::try_from(u32::from(character) - u32::from(base)).ok();
    match character {
        'a'..='z' => Some((LETTER_A + offset('a')?, false)),
        'A'..='Z' => Some((LETTER_A + offset('A')?, true)),
        '0' => Some((DIGIT_0, false)),
        '1'..='9' => Some((DIGIT_1 + offset('1')?, false)),
        ' ' => Some((SPACE, false)),
        '\n' => Some((ENTER, false)),
        '\t' => Some((TAB, false)),
        _ => shifted_digit(character).or_else(|| punctuation(character)),
    }
}

fn shifted_digit(character: char) -> Option<(u16, bool)> {
    let index = SHIFTED_DIGITS.chars().position(|c| c == character)?;
    let usage = if index == 9 {
        DIGIT_0
    } else {
        DIGIT_1 + index as u16
    };
    Some((usage, true))
}

fn punctuation(character: char) -> Option<(u16, bool)> {
    PUNCTUATION.iter().find_map(|&(plain, shifted, usage)| {
        if character == plain {
            Some((usage, false))
        } else if character == shifted {
            Some((usage, true))
        } else {
            None
        }
    })
}

/// The keys `text` types, or None when one of its characters has no US key.
pub(super) fn strokes(text: &str) -> Option<Vec<(u16, bool)>> {
    text.chars().map(us_key).collect()
}

fn function_key(name: &str) -> Option<u16> {
    let number: u16 = name.strip_prefix('f')?.parse().ok()?;
    // Checked before adding, so a name like f65535 cannot overflow.
    if (1..=12).contains(&number) {
        Some(F1 + number - 1)
    } else {
        None
    }
}

/// The usages of one key name: a modifier, a named key, `f1` to `f12`, or a single
/// character, which brings shift with it when the US layout needs it (`?` is shift+/).
fn usages_of(name: &str) -> Option<Vec<u16>> {
    if let Some(&(_, usage)) = NAMED.iter().find(|(named, _)| *named == name) {
        return Some(vec![usage]);
    }
    if let Some(usage) = function_key(name) {
        return Some(vec![usage]);
    }
    let mut characters = name.chars();
    let (Some(character), None) = (characters.next(), characters.next()) else {
        return None;
    };
    // Names are read without case, so a letter never brings shift.
    match us_key(character)? {
        (usage, true) if !character.is_ascii_alphabetic() => Some(vec![LEFT_SHIFT, usage]),
        (usage, _) => Some(vec![usage]),
    }
}

/// `cmd+shift+4` as the usages to press, in order. A combo ending in `+` (`cmd++`) presses
/// the plus character.
pub(super) fn parse_combo(combo: &str) -> Result<Vec<u16>, String> {
    let combo = combo.trim().to_lowercase();
    let (head, is_plus) = if combo == "+" {
        ("", true)
    } else if let Some(head) = combo.strip_suffix("++") {
        (head, true)
    } else {
        (combo.as_str(), false)
    };
    let mut names: Vec<&str> = if head.is_empty() {
        Vec::new()
    } else {
        head.split('+').map(str::trim).collect()
    };
    if is_plus {
        names.push("+");
    }
    if names.is_empty() {
        return Err("The combo names no key.".into());
    }
    let mut usages = Vec::new();
    for name in names {
        let named = usages_of(name).ok_or_else(|| {
            format!("{name:?} is not a key name: use letters, digits, punctuation, enter, tab, escape, backspace, delete, space, arrows, home, end, pageup, pagedown, f1 to f12, and cmd, ctrl, alt or shift.")
        })?;
        let brings_shift = named.len() > 1;
        for usage in named {
            if brings_shift && usage == LEFT_SHIFT && usages.contains(&usage) {
                continue;
            }
            if usages.contains(&usage) {
                return Err(format!("The combo presses {name:?} twice."));
            }
            usages.push(usage);
        }
    }
    Ok(usages)
}
