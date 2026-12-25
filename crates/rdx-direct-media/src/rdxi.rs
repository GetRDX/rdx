//! RDXI input packet framing and the input class it implies (§5.13).

const MAGIC: &[u8; 4] = b"RDXI";
const VERSION: u8 = 1;
const HEADER_LEN: usize = 30;
pub(crate) const MIN_LEN: usize = HEADER_LEN;
pub(crate) const MAX_LEN: usize = 38;

/// Reliable items are delivered in order and retransmitted; latest items keep only the newest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum InputClass {
    Reliable = 1,
    Latest = 2,
}

impl InputClass {
    pub fn from_code(code: u8) -> Option<Self> {
        match code {
            1 => Some(Self::Reliable),
            2 => Some(Self::Latest),
            _ => None,
        }
    }
}

pub(crate) const TYPE_HEARTBEAT: u8 = 2;
pub(crate) const TYPE_MOVE: u8 = 4;

fn body_len(message_type: u8) -> Option<usize> {
    Some(match message_type {
        1..=3 => 0,
        4 => 4,
        5 => 6,
        6 => 3,
        7 => 8,
        _ => return None,
    })
}

/// The class of a well-framed RDXI input packet (magic, version, known type, length for that type), else None.
pub(crate) fn input_class(packet: &[u8]) -> Option<InputClass> {
    if !(MIN_LEN..=MAX_LEN).contains(&packet.len()) || &packet[..4] != MAGIC || packet[4] != VERSION
    {
        return None;
    }
    let message_type = packet[5];
    if packet.len() != HEADER_LEN + body_len(message_type)? {
        return None;
    }
    Some(match message_type {
        TYPE_HEARTBEAT | TYPE_MOVE => InputClass::Latest,
        _ => InputClass::Reliable,
    })
}

/// RDXI kind of a grant, host to viewer.
const KIND_GRANT: u8 = 0x80;
/// The one lifetime a grant names, in milliseconds (`rdx_input::LEASE_LIFETIME`).
const GRANT_LIFETIME_MS: u16 = 1500;

/// The epoch of a grant as `rdx_input::Grant::encode` makes it: the magic, version 1, kind 0x80, a nonzero
/// epoch, a nonzero lease token and the lifetime of 1500 ms, in exactly 24 bytes. None for anything else, by
/// the rules `rdx_input::viewer::parse_grant` reads one by, so that a body one end seals is one the other
/// takes.
pub(crate) fn grant_epoch(grant: &[u8]) -> Option<u64> {
    if grant.len() != crate::v2::GRANT_BODY_LEN
        || &grant[..4] != MAGIC
        || grant[4] != VERSION
        || grant[5] != KIND_GRANT
    {
        return None;
    }
    let number = |at: usize| u64::from_be_bytes(grant[at..at + 8].try_into().expect("eight bytes"));
    let (epoch, token) = (number(6), number(14));
    let lifetime = u16::from_be_bytes([grant[22], grant[23]]);
    (epoch != 0 && token != 0 && lifetime == GRANT_LIFETIME_MS).then_some(epoch)
}

/// The RDXI message type byte of a framed packet.
pub(crate) fn message_type(packet: &[u8]) -> u8 {
    packet[5]
}

#[cfg(any(test, feature = "sim"))]
pub(crate) fn packet(message_type: u8, fill: u8) -> Vec<u8> {
    let mut bytes = b"RDXI\x01".to_vec();
    bytes.push(message_type);
    bytes.resize(HEADER_LEN, fill);
    bytes.resize(HEADER_LEN + body_len(message_type).unwrap_or(0), fill);
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn class_follows_the_message_type() {
        for (message_type, class) in [
            (1, InputClass::Reliable),
            (2, InputClass::Latest),
            (3, InputClass::Reliable),
            (4, InputClass::Latest),
            (5, InputClass::Reliable),
            (6, InputClass::Reliable),
            (7, InputClass::Reliable),
        ] {
            assert_eq!(
                input_class(&packet(message_type, 0)),
                Some(class),
                "type {message_type}"
            );
        }
        assert_eq!(packet(7, 0).len(), 38);
        assert_eq!(packet(1, 0).len(), 30);
    }

    #[test]
    fn framing_errors_are_rejected() {
        let good = packet(6, 0);
        assert_eq!(input_class(&good[..32]), None, "length for the type");
        let mut magic = good.clone();
        magic[0] = b'X';
        assert_eq!(input_class(&magic), None);
        let mut version = good.clone();
        version[4] = 2;
        assert_eq!(input_class(&version), None);
        let mut unknown = packet(1, 0);
        unknown[5] = 8;
        assert_eq!(input_class(&unknown), None);
        assert_eq!(input_class(&[]), None);
        assert_eq!(input_class(&[0; 39]), None);
    }
}
