pub mod qr;
use crate::{invalid, HostInstance, CONTROL_PROTOCOL};
use rdx_protocol::qr_invitation::validate_host_key;
use serde::{Deserialize, Serialize};
use std::{
    io::{self, Read, Write},
    net::SocketAddr,
};
use zeroize::{Zeroize, Zeroizing};

/// Only transmitted on the requesting terminal's private control connection.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Invitation {
    pub instance: HostInstance,
    pub nonce: String,
    pub pairing_instance: [u8; 16],
    pub address: SocketAddr,
    pub host_key: Vec<u8>,
    pub code: [u8; 8],
    pub expires_after_seconds: u32,
}
impl Drop for Invitation {
    fn drop(&mut self) {
        self.code.zeroize();
    }
}
impl Invitation {
    fn validate(&self) -> io::Result<()> {
        if !crate::valid_nonce(&self.nonce)
            || !validate_host_key(&self.host_key)
            || self.address.port() != crate::PUBLIC_PORT
            || !matches!(self.address.ip(), std::net::IpAddr::V4(ip) if ip.is_private())
            || self.expires_after_seconds == 0
            || self.expires_after_seconds > 120
            || !self
                .code
                .iter()
                .all(|b| b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ".contains(b))
        {
            return Err(invalid("invalid private invitation"));
        }
        Ok(())
    }
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Frame {
    schema_version: u8,
    reply: Reply,
}
#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Reply {
    Invitation {
        invitation: Invitation,
    },
    Unchanged {
        instance: HostInstance,
        nonce: String,
    },
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Initial,
    Renew,
}

/// What a command on the host's own computer may have of a Windows host's pairing codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Granted {
    /// Any code, the host's first included.
    Any,
    /// A renewed code only, never the first, which goes with the LAN hosting the host starts
    /// with and which the lease holder asks for.
    Renewal,
}

/// Whom a Windows host gives a pairing code, as a macOS host does by its lifetime
/// (`local.rs`, `control_request`). `owner_nonce` is what the command proved and
/// `command_nonce` the nonce of the host's lease. The lease holder proves it and may have any
/// code. Another command proves nothing and may have a renewal only from a host whose lease
/// holder keeps it in the background with no screen of its own (`is_background`), never
/// from one that a terminal or an interface keeps and shows the codes of, and only while
/// `has_rights`: the command runs with at least the host's own rights, so a command
/// without administrator rights gets no code from an elevated host, whose input reaches
/// elevated windows. `has_rights` is asked only for such a command, last. A command that
/// names a nonce that is not the lease's gets nothing, as does everyone else. The pipe has
/// already refused another account and another session.
pub fn granted(
    owner_nonce: Option<&str>,
    command_nonce: &str,
    is_background: bool,
    has_rights: impl FnOnce() -> bool,
) -> Option<Granted> {
    match owner_nonce {
        Some(nonce) if nonce == command_nonce => Some(Granted::Any),
        Some(_) => None,
        None if is_background && has_rights() => Some(Granted::Renewal),
        None => None,
    }
}

pub fn write(stream: &mut impl Write, invitation: Invitation) -> io::Result<()> {
    invitation.validate()?;
    write_reply(stream, Reply::Invitation { invitation })
}
pub fn unchanged(stream: &mut impl Write, instance: HostInstance, nonce: String) -> io::Result<()> {
    write_reply(stream, Reply::Unchanged { instance, nonce })
}
fn write_reply(stream: &mut impl Write, reply: Reply) -> io::Result<()> {
    let frame = Frame {
        schema_version: CONTROL_PROTOCOL,
        reply,
    };
    let mut counted = crate::Counted(0);
    serde_json::to_writer(&mut counted, &frame)
        .map_err(|_| invalid("invalid private invitation"))?;
    if counted.0 == 0 || counted.0 > 2048 {
        return Err(invalid("invalid private invitation size"));
    }
    let mut bytes = Zeroizing::new(Vec::with_capacity(4 + counted.0));
    bytes.extend_from_slice(&(counted.0 as u32).to_be_bytes());
    serde_json::to_writer(&mut *bytes, &frame)
        .map_err(|_| invalid("invalid private invitation"))?;
    stream.write_all(&bytes)?;
    stream.flush()
}
fn read(stream: &mut impl Read) -> io::Result<Reply> {
    let mut length = [0; 4];
    stream.read_exact(&mut length)?;
    let length = u32::from_be_bytes(length) as usize;
    if length == 0 || length > 2048 {
        return Err(invalid("invalid private invitation size"));
    }
    let mut bytes = Zeroizing::new(vec![0; length]);
    stream.read_exact(&mut bytes)?;
    let frame: Frame =
        serde_json::from_slice(&bytes).map_err(|_| invalid("invalid private invitation"))?;
    if frame.schema_version != CONTROL_PROTOCOL {
        return Err(invalid("incompatible private invitation"));
    }
    match &frame.reply {
        Reply::Invitation { invitation } => invitation.validate()?,
        Reply::Unchanged { nonce, .. } if !crate::valid_nonce(nonce) => {
            return Err(invalid("invalid private invitation identity"))
        }
        _ => (),
    }
    Ok(frame.reply)
}

#[cfg(unix)]
pub fn read_socket(
    stream: &mut std::os::unix::net::UnixStream,
    timeout: std::time::Duration,
) -> io::Result<Reply> {
    read(&mut crate::local::DeadlineReader::new(stream, timeout))
}

#[cfg(windows)]
pub fn read_socket(
    stream: &mut crate::windows::PipeStream,
    timeout: std::time::Duration,
) -> io::Result<Reply> {
    stream.set_read_deadline(Some(std::time::Instant::now() + timeout));
    let result = read(stream);
    stream.set_read_deadline(None);
    result
}

#[cfg(test)]
mod tests {
    use super::{granted, Granted};
    use std::cell::Cell;

    /// Who a Windows host gives a pairing code to. The lease holder has any code and is never
    /// asked about its rights. Another command of the account has a renewal only from a
    /// background host and only with the host's rights. A wrong nonce, a host that a terminal
    /// or an interface keeps, and a command with fewer rights than the host have none.
    #[test]
    fn a_windows_host_gives_its_lease_holder_any_code_and_another_command_a_renewal_from_the_background_only(
    ) {
        let lease = "c".repeat(64);
        let wrong = "d".repeat(64);
        for (owner_nonce, is_background, has_rights, expected, asks_rights) in [
            (
                Some(lease.as_str()),
                false,
                false,
                Some(Granted::Any),
                false,
            ),
            (Some(lease.as_str()), true, false, Some(Granted::Any), false),
            (None, true, true, Some(Granted::Renewal), true),
            (None, true, false, None, true),
            (None, false, true, None, false),
            (Some(wrong.as_str()), true, true, None, false),
            (Some(wrong.as_str()), false, true, None, false),
        ] {
            let asked = Cell::new(false);
            let rights = || {
                asked.set(true);
                has_rights
            };
            let case = format!("{owner_nonce:?} background={is_background} rights={has_rights}");
            assert_eq!(
                granted(owner_nonce, &lease, is_background, rights),
                expected,
                "{case}"
            );
            assert_eq!(asked.get(), asks_rights, "{case}");
        }
    }
}
