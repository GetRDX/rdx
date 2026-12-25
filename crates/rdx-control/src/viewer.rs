use crate::{client_owner::OwnerInstance, invalid, valid_nonce, MAX_FRAME, PUBLIC_PORT};
use serde::{Deserialize, Serialize};
use std::{
    io::{self, Read, Write},
    net::{IpAddr, SocketAddr},
};

pub const CONTROL_PROTOCOL: u8 = 5;
pub const MAX_ENDPOINTS: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Target {
    Literal {
        address: String,
    },
    Selected {
        endpoints: Vec<String>,
        node: String,
    },
}

pub fn validate_address(value: &str) -> io::Result<SocketAddr> {
    let address: SocketAddr = value
        .parse()
        .map_err(|_| invalid("invalid public address"))?;
    let tailnet = match address.ip() {
        IpAddr::V4(ip) => ip.octets()[0] == 100 && (64..=127).contains(&ip.octets()[1]),
        IpAddr::V6(ip) => ip.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0],
    };
    if !tailnet
        || address.port() != PUBLIC_PORT
        || address.to_string() != value
        || matches!(address, SocketAddr::V6(ip) if ip.scope_id() != 0 || ip.flowinfo() != 0)
    {
        return Err(invalid("invalid canonical Tailscale public address"));
    }
    Ok(address)
}

pub fn valid_node(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b':' | b'.'))
}

impl Target {
    pub fn validate(&self) -> io::Result<()> {
        match self {
            Self::Literal { address } => {
                validate_address(address)?;
            }
            Self::Selected { endpoints, node } => {
                if endpoints.is_empty() || endpoints.len() > MAX_ENDPOINTS || !valid_node(node) {
                    return Err(invalid("invalid selected viewer target"));
                }
                let mut ipv6 = false;
                for (index, endpoint) in endpoints.iter().enumerate() {
                    let address = validate_address(endpoint)?;
                    if endpoints[..index].contains(endpoint) || (ipv6 && address.is_ipv4()) {
                        return Err(invalid("viewer endpoints must be unique and IPv4-first"));
                    }
                    ipv6 |= address.is_ipv6();
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Message {
    ViewerHello { nonce: String, owner: OwnerInstance },
    ViewerAttached { nonce: String },
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Frame {
    ViewerHello {
        schema_version: u8,
        nonce: String,
        owner: OwnerInstance,
    },
    ViewerAttached {
        schema_version: u8,
        nonce: String,
    },
}

impl Message {
    fn validate(&self) -> io::Result<()> {
        let nonce = match self {
            Self::ViewerHello { nonce, .. } | Self::ViewerAttached { nonce } => nonce,
        };
        if valid_nonce(nonce) {
            Ok(())
        } else {
            Err(invalid("invalid viewer bootstrap nonce"))
        }
    }
}

pub fn write(stream: &mut impl Write, message: Message) -> io::Result<()> {
    message.validate()?;
    let frame = match message {
        Message::ViewerHello { nonce, owner } => Frame::ViewerHello {
            schema_version: CONTROL_PROTOCOL,
            nonce,
            owner,
        },
        Message::ViewerAttached { nonce } => Frame::ViewerAttached {
            schema_version: CONTROL_PROTOCOL,
            nonce,
        },
    };
    let bytes =
        serde_json::to_vec(&frame).map_err(|_| invalid("invalid viewer bootstrap frame"))?;
    if bytes.is_empty() || bytes.len() > MAX_FRAME {
        return Err(invalid("local message too large"));
    }
    stream.write_all(&(bytes.len() as u32).to_be_bytes())?;
    stream.write_all(&bytes)?;
    stream.flush()
}

pub fn read(stream: &mut impl Read) -> io::Result<Message> {
    let mut length = [0u8; 4];
    stream.read_exact(&mut length)?;
    let length = u32::from_be_bytes(length) as usize;
    if length == 0 || length > MAX_FRAME {
        return Err(invalid("invalid local message size"));
    }
    let mut bytes = vec![0u8; length];
    stream.read_exact(&mut bytes)?;
    let frame: Frame =
        serde_json::from_slice(&bytes).map_err(|_| invalid("invalid viewer bootstrap frame"))?;
    let (schema_version, message) = match frame {
        Frame::ViewerHello {
            schema_version,
            nonce,
            owner,
        } => (schema_version, Message::ViewerHello { nonce, owner }),
        Frame::ViewerAttached {
            schema_version,
            nonce,
        } => (schema_version, Message::ViewerAttached { nonce }),
    };
    if schema_version != CONTROL_PROTOCOL {
        return Err(invalid(
            "incompatible viewer protocol; update the viewer component",
        ));
    }
    message.validate()?;
    Ok(message)
}

#[cfg(unix)]
pub fn read_socket(
    stream: &mut std::os::unix::net::UnixStream,
    timeout: std::time::Duration,
) -> io::Result<Message> {
    read(&mut crate::local::DeadlineReader::new(stream, timeout))
}
