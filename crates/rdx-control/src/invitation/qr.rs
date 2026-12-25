use super::Invitation;
use crate::invalid;
use qrcodegen_no_heap::{QrCode, QrCodeEcc, Version};
use rdx_protocol::qr_invitation;
use std::io::{self, Write};
use zeroize::Zeroizing;

/// A host's Tailscale route, which `with_tailscale` adds to the code.
pub use qr_invitation::TailscaleRoute;

/// The largest code a host draws: its private IPv4 core with the longest IPv4 segment, 169
/// characters, fits version 7 at Medium.
const MAX_VERSION: Version = Version::new(7);
const QR_BUFFER: usize = MAX_VERSION.buffer_len();
/// The widest printed row: the widest code's modules and the quiet zone, three bytes each.
const ROW_BYTES: usize = (MAX_VERSION.value() as usize * 4 + 17 + 8) * "█".len();

/// The mobile invitation as a host draws it. Its text and the strict parser are
/// `rdx_protocol::qr_invitation`'s, which the viewer core reads without this crate.
pub struct QrInvitation(qr_invitation::QrInvitation);

impl QrInvitation {
    pub fn from_private(invitation: &Invitation) -> io::Result<Self> {
        invitation.validate()?;
        qr_invitation::QrInvitation::new(
            invitation.address,
            invitation
                .host_key
                .as_slice()
                .try_into()
                .map_err(|_| invalid("invalid QR invitation"))?,
            invitation.pairing_instance,
            invitation.code,
        )
        .map(Self)
    }

    /// Adds the host's Tailscale route. A host names its tailnet IPv4 address; an IPv6 route is
    /// refused, since it could outgrow the largest code a host draws. Version 7 holds an IPv4
    /// segment only because the core is always a private IPv4 address, which `from_private`
    /// requires through `Invitation::validate`. The route's port is RDX's: `TailscaleRoute::new`
    /// refuses any other.
    pub fn with_tailscale(self, route: TailscaleRoute) -> io::Result<Self> {
        if !route.address().is_ipv4() {
            return Err(invalid("invalid QR invitation"));
        }
        Ok(Self(self.0.with_tailscale(route)))
    }

    /// Includes the four-module quiet zone and rounds the final half row up.
    pub fn dimensions(&self) -> io::Result<(u16, u16)> {
        self.with_qr(|qr| Ok(dimensions(qr)))
    }

    /// Hands each printed row to `row`, top to bottom: two module rows as half blocks, the quiet
    /// zone included. The text is borrowed from a buffer that is zeroized afterwards, so a
    /// screen that draws cells itself never needs a copy of the whole code.
    pub fn for_each_row(&self, row: impl FnMut(&str) -> io::Result<()>) -> io::Result<()> {
        self.with_qr(|qr| rows(qr, row))
    }

    /// The caller must verify an interactive terminal and sufficient dimensions. Each line sets
    /// the colours and resets them before its newline, so a line stands on its own: output
    /// passed on line by line keeps every row, and the line after the code is not coloured.
    /// A row that fails partway is still followed by the reset, which is tried all the same.
    pub fn write(&self, out: &mut impl Write) -> io::Result<()> {
        self.with_qr(|qr| write_rows(qr, out))
    }

    /// The invitation's text (`RDX://PAIR/1/…`), for a screen that draws the code itself, as
    /// the RDX app does. It holds the pairing code: show it, never log it.
    pub fn text(&self) -> Zeroizing<String> {
        let (uri, length) = self.0.uri();
        Zeroizing::new(String::from_utf8_lossy(&uri[..length]).into_owned())
    }

    fn with_qr<T>(&self, use_qr: impl FnOnce(&QrCode<'_>) -> io::Result<T>) -> io::Result<T> {
        let (uri, length) = self.0.uri();
        with_text_qr(&uri[..length], use_qr)
    }
}

/// The code-free invitation `RDX://HOST/1/` as a host draws it: its key and its Tailscale
/// route, with no pairing code. It is drawn where a host has no LAN address to pair on, for a
/// phone that joins over Tailscale, which the host lets in by its grant alone.
pub struct HostQr(qr_invitation::HostInvitation);

impl HostQr {
    /// The code for the key `host_key` and `route`. As for a pairing code, a host names its
    /// tailnet IPv4 address only.
    pub fn new(host_key: &[u8; 44], route: TailscaleRoute) -> io::Result<Self> {
        if !route.address().is_ipv4() {
            return Err(invalid("invalid QR invitation"));
        }
        qr_invitation::HostInvitation::new(*host_key, route).map(Self)
    }

    /// As `QrInvitation::dimensions`.
    pub fn dimensions(&self) -> io::Result<(u16, u16)> {
        self.with_qr(|qr| Ok(dimensions(qr)))
    }

    /// As `QrInvitation::for_each_row`.
    pub fn for_each_row(&self, row: impl FnMut(&str) -> io::Result<()>) -> io::Result<()> {
        self.with_qr(|qr| rows(qr, row))
    }

    /// As `QrInvitation::write`.
    pub fn write(&self, out: &mut impl Write) -> io::Result<()> {
        self.with_qr(|qr| write_rows(qr, out))
    }

    fn with_qr<T>(&self, use_qr: impl FnOnce(&QrCode<'_>) -> io::Result<T>) -> io::Result<T> {
        let (uri, length) = self.0.uri();
        with_text_qr(&uri[..length], use_qr)
    }
}

/// Encodes `text` at Medium in the smallest version up to the largest a host draws. The
/// buffers are zeroized afterwards, since a pairing code's text holds its code.
fn with_text_qr<T>(
    text: &[u8],
    use_qr: impl FnOnce(&QrCode<'_>) -> io::Result<T>,
) -> io::Result<T> {
    let text = std::str::from_utf8(text).map_err(|_| invalid("invalid QR invitation"))?;
    let mut scratch = Zeroizing::new([0u8; QR_BUFFER]);
    let mut output = Zeroizing::new([0u8; QR_BUFFER]);
    let qr = QrCode::encode_text(
        text,
        &mut scratch[..],
        &mut output[..],
        QrCodeEcc::Medium,
        Version::MIN,
        MAX_VERSION,
        None,
        false,
    )
    .map_err(|_| invalid("QR invitation does not fit"))?;
    use_qr(&qr)
}

/// Includes the four-module quiet zone and rounds the final half row up.
fn dimensions(qr: &QrCode<'_>) -> (u16, u16) {
    let side = qr.size() as u16 + 8;
    (side, side.div_ceil(2))
}

/// Each line sets the colours and resets them before its newline; a row that fails partway is
/// still followed by the reset, which is tried all the same.
fn write_rows(qr: &QrCode<'_>, out: &mut impl Write) -> io::Result<()> {
    rows(qr, |text| {
        let row = out
            .write_all(b"\x1b[30;107m")
            .and_then(|()| out.write_all(text.as_bytes()));
        let reset = out.write_all(b"\x1b[0m");
        row?;
        reset?;
        out.write_all(b"\n")
    })?;
    out.flush()
}

fn rows(qr: &QrCode<'_>, mut row: impl FnMut(&str) -> io::Result<()>) -> io::Result<()> {
    let side = qr.size() + 8;
    let mut line = Zeroizing::new([0u8; ROW_BYTES]);
    let dark = |x, y| {
        let x = x - 4;
        let y = y - 4;
        x >= 0 && y >= 0 && x < qr.size() && y < qr.size() && qr.get_module(x, y)
    };
    for y in (0..side).step_by(2) {
        let mut length = 0;
        for x in 0..side {
            let symbol = match (dark(x, y), dark(x, y + 1)) {
                (false, false) => " ",
                (true, false) => "▀",
                (false, true) => "▄",
                (true, true) => "█",
            };
            line[length..length + symbol.len()].copy_from_slice(symbol.as_bytes());
            length += symbol.len();
        }
        let text = std::str::from_utf8(&line[..length]).map_err(|_| invalid("invalid QR row"))?;
        row(text)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

    fn host_key() -> [u8; 44] {
        let mut key = [0x66; 44];
        key[..12].copy_from_slice(&[0x30, 0x2a, 0x30, 5, 6, 3, 0x2b, 0x65, 0x70, 3, 0x21, 0]);
        key[12] = 0x58;
        key
    }

    fn fixture(address: &str) -> QrInvitation {
        QrInvitation(
            qr_invitation::QrInvitation::new(
                address.parse().unwrap(),
                host_key(),
                [0x42; 16],
                *b"ABCD2345",
            )
            .unwrap(),
        )
    }

    /// The host's tailnet address on RDX's port with the longest label a segment holds.
    fn longest_route(address: IpAddr) -> qr_invitation::TailscaleRoute {
        qr_invitation::TailscaleRoute::new(
            SocketAddr::new(address, crate::PUBLIC_PORT),
            Some("a-very-long-host-name-24"),
        )
        .unwrap()
    }

    #[test]
    fn dimensions_and_rows() {
        // A host's code with the longest IPv4 segment is version 7 at Medium (spec §1).
        let tailnet = Ipv4Addr::new(100, 64, 0, 10).into();
        for (address, route, dimensions) in [
            ("192.0.2.10:24800", None, (45, 23)),
            ("[2001:db8::10]:24800", None, (49, 25)),
            ("192.0.2.10:24800", Some(longest_route(tailnet)), (53, 27)),
        ] {
            let mut invitation = fixture(address);
            if let Some(route) = route {
                invitation = invitation.with_tailscale(route).unwrap();
            }
            assert_eq!(invitation.dimensions().unwrap(), dimensions);
            let mut rendered = Zeroizing::new(Vec::new());
            invitation.write(&mut *rendered).unwrap();
            let text = std::str::from_utf8(&rendered).unwrap();
            // Each printed line carries its own colours and their reset, so output that is
            // passed on line by line (a Windows background host's, through its launcher)
            // keeps every row black on white and leaves the line after the code uncoloured.
            let lines: Vec<&str> = text.split_terminator('\n').collect();
            assert!(text.ends_with('\n'));
            assert_eq!(lines.len(), usize::from(dimensions.1));
            // A screen that draws the rows itself shows exactly what the terminal is sent.
            let mut drawn = Vec::new();
            invitation
                .for_each_row(|row| {
                    assert_eq!(row.chars().count(), usize::from(dimensions.0));
                    drawn.push(Zeroizing::new(format!("\x1b[30;107m{row}\x1b[0m")));
                    Ok(())
                })
                .unwrap();
            assert_eq!(drawn.len(), lines.len());
            assert!(lines
                .iter()
                .zip(&drawn)
                .all(|(line, row)| *line == row.as_str()));
        }
    }

    /// A row whose write fails partway still has its colours reset, so what the terminal
    /// prints next is not black on white; the failure is still the caller's.
    #[test]
    fn a_row_that_fails_partway_still_resets_the_colours() {
        /// Takes the colour sequences whole and the first bytes of a row, then fails the row.
        struct FailsInRow {
            written: Zeroizing<Vec<u8>>,
            row_writes: usize,
        }
        impl Write for FailsInRow {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                let taken = if bytes.starts_with(b"\x1b") {
                    bytes.len()
                } else {
                    self.row_writes += 1;
                    if self.row_writes > 1 {
                        return Err(io::Error::other("the terminal went away"));
                    }
                    3.min(bytes.len())
                };
                self.written.extend_from_slice(&bytes[..taken]);
                Ok(taken)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut out = FailsInRow {
            written: Zeroizing::new(Vec::new()),
            row_writes: 0,
        };
        let failed = fixture("192.0.2.10:24800").write(&mut out);
        assert_eq!(failed.unwrap_err().to_string(), "the terminal went away");
        assert!(out.written.starts_with(b"\x1b[30;107m"));
        assert!(out.written.ends_with(b"\x1b[0m"));
        assert_eq!(
            out.written.len(),
            b"\x1b[30;107m".len() + 3 + b"\x1b[0m".len()
        );
    }

    /// A host names its tailnet IPv4 address on RDX's port. Another family could outgrow the
    /// largest code a host draws, so it is refused before anything is drawn rather than leaving
    /// a code without its QR; another port is not where the host listens.
    #[test]
    fn a_host_adds_only_an_ipv4_tailscale_route() {
        let tailnet = Ipv6Addr::new(0xfd7a, 0x115c, 0xa1e0, 0, 0, 0, 0, 0x10).into();
        let refused = fixture("192.0.2.10:24800").with_tailscale(longest_route(tailnet));
        assert_eq!(refused.err().unwrap().to_string(), "invalid QR invitation");
        let other_port = SocketAddr::new(Ipv4Addr::new(100, 64, 0, 10).into(), 24800);
        let refused = qr_invitation::TailscaleRoute::new(other_port, None)
            .and_then(|route| fixture("192.0.2.10:24800").with_tailscale(route));
        assert_eq!(refused.err().unwrap().to_string(), "invalid QR invitation");
        // The code-free code holds the same rule.
        let refused = HostQr::new(&host_key(), longest_route(tailnet));
        assert_eq!(refused.err().unwrap().to_string(), "invalid QR invitation");
    }

    /// A code-free code is drawn as a pairing code is, rows and colours alike, and even with
    /// the longest IPv4 route it is smaller than a pairing code with that route.
    #[test]
    fn a_host_code_is_drawn_as_a_pairing_code_is() {
        let tailnet = Ipv4Addr::new(100, 64, 0, 10).into();
        let unlabelled =
            qr_invitation::TailscaleRoute::new(SocketAddr::new(tailnet, crate::PUBLIC_PORT), None)
                .unwrap();
        for (route, dimensions) in [(unlabelled, (41, 21)), (longest_route(tailnet), (45, 23))] {
            let code = HostQr::new(&host_key(), route).unwrap();
            assert_eq!(code.dimensions().unwrap(), dimensions);
            let mut rendered = Vec::new();
            code.write(&mut rendered).unwrap();
            let text = std::str::from_utf8(&rendered).unwrap();
            let lines: Vec<&str> = text.split_terminator('\n').collect();
            assert_eq!(lines.len(), usize::from(dimensions.1));
            let mut drawn = Vec::new();
            code.for_each_row(|row| {
                assert_eq!(row.chars().count(), usize::from(dimensions.0));
                drawn.push(format!("\x1b[30;107m{row}\x1b[0m"));
                Ok(())
            })
            .unwrap();
            assert_eq!(lines, drawn);
        }
        let mut foreign = host_key();
        foreign[3] ^= 1;
        assert!(HostQr::new(&foreign, unlabelled).is_err());
    }

    #[test]
    fn private_invitation_requires_exact_spki_and_valid_delivery_fields() {
        let mut invitation = Invitation {
            instance: "a".repeat(64).parse().unwrap(),
            nonce: "b".repeat(64),
            pairing_instance: [0x42; 16],
            address: SocketAddr::new(Ipv4Addr::new(10, 0, 0, 10).into(), crate::PUBLIC_PORT),
            host_key: host_key().to_vec(),
            code: *b"ABCD2345",
            expires_after_seconds: 120,
        };
        assert!(QrInvitation::from_private(&invitation).is_ok());
        invitation.host_key.push(0);
        assert!(QrInvitation::from_private(&invitation).is_err());
        invitation.host_key.pop();
        invitation.host_key[0] ^= 1;
        assert!(QrInvitation::from_private(&invitation).is_err());
        invitation.host_key[0] ^= 1;
        invitation.expires_after_seconds = 0;
        assert!(QrInvitation::from_private(&invitation).is_err());
    }
}
