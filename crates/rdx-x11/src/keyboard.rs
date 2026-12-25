use std::collections::BTreeMap;
use x11rb::protocol::xkb::GetNamesReply;

fn name(usage: u16) -> Option<[u8; 4]> {
    let letters = [
        *b"AC01", *b"AB05", *b"AB03", *b"AC03", *b"AD03", *b"AC04", *b"AC05", *b"AC06", *b"AD08",
        *b"AC07", *b"AC08", *b"AC09", *b"AB07", *b"AB06", *b"AD09", *b"AD10", *b"AD01", *b"AD04",
        *b"AC02", *b"AD05", *b"AD07", *b"AB04", *b"AD02", *b"AB02", *b"AD06", *b"AB01",
    ];
    if (4..=29).contains(&usage) {
        return Some(letters[usize::from(usage - 4)]);
    }
    if (0x1e..=0x27).contains(&usage) {
        let n = (usage - 0x1e + 1) as u8;
        return Some([b'A', b'E', b'0' + n / 10, b'0' + n % 10]);
    }
    let f = match usage {
        0x3a..=0x45 => Some(usage - 0x3a + 1),
        0x68..=0x73 => Some(usage - 0x68 + 13),
        _ => None,
    };
    if let Some(n) = f {
        return Some([b'F', b'K', b'0' + (n / 10) as u8, b'0' + (n % 10) as u8]);
    }
    if (0x59..=0x61).contains(&usage) {
        return Some([b'K', b'P', b'1' + (usage - 0x59) as u8, 0]);
    }
    Some(match usage {
        0x28 => *b"RTRN",
        0x29 => *b"ESC\0",
        0x2a => *b"BKSP",
        0x2b => *b"TAB\0",
        0x2c => *b"SPCE",
        0x2d => *b"AE11",
        0x2e => *b"AE12",
        0x2f => *b"AD11",
        0x30 => *b"AD12",
        0x31 => *b"BKSL",
        0x33 => *b"AC10",
        0x34 => *b"AC11",
        0x35 => *b"TLDE",
        0x36 => *b"AB08",
        0x37 => *b"AB09",
        0x38 => *b"AB10",
        0x39 => *b"CAPS",
        0x46 => *b"PRSC",
        0x47 => *b"SCLK",
        0x48 => *b"PAUS",
        0x49 => *b"INS\0",
        0x4a => *b"HOME",
        0x4b => *b"PGUP",
        0x4c => *b"DELE",
        0x4d => *b"END\0",
        0x4e => *b"PGDN",
        0x4f => *b"RGHT",
        0x50 => *b"LEFT",
        0x51 => *b"DOWN",
        0x52 => *b"UP\0\0",
        0x53 => *b"NMLK",
        0x54 => *b"KPDV",
        0x55 => *b"KPMU",
        0x56 => *b"KPSU",
        0x57 => *b"KPAD",
        0x58 => *b"KPEN",
        0x62 => *b"KP0\0",
        0x63 => *b"KPDL",
        0x64 => *b"LSGT",
        0x65 => *b"COMP",
        0x66 => *b"POWR",
        0x67 => *b"KPEQ",
        0xe0 => *b"LCTL",
        0xe1 => *b"LFSH",
        0xe2 => *b"LALT",
        0xe3 => *b"LWIN",
        0xe4 => *b"RCTL",
        0xe5 => *b"RTSH",
        0xe6 => *b"RALT",
        0xe7 => *b"RWIN",
        _ => return None,
    })
}

pub(crate) fn resolve(reply: &GetNamesReply) -> BTreeMap<u16, u8> {
    let mut names = BTreeMap::new();
    if let Some(keys) = &reply.value_list.key_names {
        for (index, key) in keys.iter().enumerate() {
            let code = usize::from(reply.first_key) + index;
            if code < usize::from(reply.min_key_code)
                || code > usize::from(reply.max_key_code)
                || code > 255
            {
                continue;
            }
            names
                .entry(key.name)
                .and_modify(|code| *code = None)
                .or_insert(Some(code as u8));
        }
    }
    if let Some(aliases) = &reply.value_list.key_aliases {
        for alias in aliases {
            let code = names.get(&alias.real).copied().flatten();
            names
                .entry(alias.alias)
                .and_modify(|existing| *existing = None)
                .or_insert(code);
        }
    }
    (4..=0x73)
        .chain(0xe0..=0xe7)
        .filter_map(|usage| {
            name(usage)
                .and_then(|name| names.get(&name).copied().flatten())
                .map(|code| (usage, code))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn physical_names_are_not_character_or_keycode_arithmetic() {
        assert_eq!(name(4), Some(*b"AC01"));
        assert_eq!(name(20), Some(*b"AD01"));
        assert_eq!(name(0x27), Some(*b"AE10"));
        assert_eq!(name(0x73), Some(*b"FK24"));
        assert_eq!(name(0xe5), Some(*b"RTSH"));
        assert_eq!(name(0x32), None);
    }
}
