use super::{
    invalid,
    messages::{JsonTerminalCommand, JsonTerminalEvent},
    *,
};
use crate::client_owner::*;
use serde::de::DeserializeOwned;
use std::io::{self, Read, Write};
use zeroize::Zeroizing;

const PARENT_COMMAND: u8 = 1;
const PARENT_EVENT: u8 = 2;
const TERMINAL_COMMAND: u8 = 3;
const TERMINAL_EVENT: u8 = 4;
const CODE: u8 = 17;
const RESULT_QUERY: u8 = 18;
const READY_TO_TRANSFER: u8 = 19;
#[cfg(feature = "agent-mcp")]
const AGENT_CHUNK: u8 = 20;
#[cfg(feature = "agent-mcp")]
const TERMINAL_EVENTS: &[u8] = &[TERMINAL_EVENT, READY_TO_TRANSFER, AGENT_CHUNK];
#[cfg(not(feature = "agent-mcp"))]
const TERMINAL_EVENTS: &[u8] = &[TERMINAL_EVENT, READY_TO_TRANSFER];
/// A chunk's number, before its bytes.
#[cfg(feature = "agent-mcp")]
const CHUNK_INDEX_BYTES: usize = 4;
const ATTEMPT_BYTES: usize = 72;
const TRANSFER_BYTES: usize = 136;
const CODE_BYTES: usize = ATTEMPT_BYTES + 32 + 8;
const QUERY_BYTES: usize = TRANSFER_BYTES + 32;
const READY_BYTES: usize = TRANSFER_BYTES + 32 + 8;

pub fn read_parent_command(stream: &mut impl Read) -> io::Result<ParentCommand> {
    let (_, bytes) = read_frame(stream, MAX_PARENT_FRAME, &[PARENT_COMMAND])?;
    let message: ParentCommand = json(&bytes)?;
    message.validate()?;
    Ok(message)
}

pub fn write_parent_command(stream: &mut impl Write, message: &ParentCommand) -> io::Result<()> {
    message.validate()?;
    let bytes = Zeroizing::new(serde_json::to_vec(message).map_err(|_| invalid())?);
    write_frame(stream, PARENT_COMMAND, &bytes, MAX_PARENT_FRAME)
}

pub fn read_parent_event(stream: &mut impl Read) -> io::Result<ParentEvent> {
    let (_, bytes) = read_frame(stream, MAX_PARENT_FRAME, &[PARENT_EVENT])?;
    let message: ParentEvent = json(&bytes)?;
    message.validate()?;
    Ok(message)
}

pub fn write_parent_event(stream: &mut impl Write, message: &ParentEvent) -> io::Result<()> {
    message.validate()?;
    let bytes = Zeroizing::new(serde_json::to_vec(message).map_err(|_| invalid())?);
    write_frame(stream, PARENT_EVENT, &bytes, MAX_PARENT_FRAME)
}

pub fn read_terminal_command(stream: &mut impl Read) -> io::Result<TerminalCommand> {
    let (tag, bytes) = read_frame(
        stream,
        MAX_TERMINAL_FRAME,
        &[TERMINAL_COMMAND, CODE, RESULT_QUERY],
    )?;
    let message = match tag {
        TERMINAL_COMMAND => TerminalCommand::from(json::<JsonTerminalCommand>(&bytes)?),
        CODE => TerminalCommand::Code {
            attempt: decode_attempt(&bytes[..ATTEMPT_BYTES])?,
            prompt: PromptId::from_bytes(array(&bytes[ATTEMPT_BYTES..ATTEMPT_BYTES + 32])?),
            code: PairingCode::parse(&bytes[ATTEMPT_BYTES + 32..])?,
        },
        RESULT_QUERY => TerminalCommand::ResultQuery {
            key: decode_transfer(&bytes[..TRANSFER_BYTES])?,
            token: ResultToken::parse(&bytes[TRANSFER_BYTES..]).map_err(|_| invalid())?,
        },
        _ => return Err(invalid()),
    };
    message.validate()?;
    Ok(message)
}

pub fn write_terminal_command(
    stream: &mut impl Write,
    message: &TerminalCommand,
) -> io::Result<()> {
    message.validate()?;
    let (tag, bytes) = match message {
        TerminalCommand::Code {
            attempt,
            prompt,
            code,
        } => {
            let mut bytes = Zeroizing::new(Vec::with_capacity(CODE_BYTES));
            encode_attempt(&mut bytes, *attempt);
            bytes.extend_from_slice(prompt.as_bytes());
            bytes.extend_from_slice(code.as_bytes());
            (CODE, bytes)
        }
        TerminalCommand::ResultQuery { key, token } => {
            let mut bytes = Zeroizing::new(Vec::with_capacity(QUERY_BYTES));
            encode_transfer(&mut bytes, *key);
            bytes.extend_from_slice(token.as_bytes());
            (RESULT_QUERY, bytes)
        }
        _ => (TERMINAL_COMMAND, Zeroizing::new(message.json()?)),
    };
    write_frame(stream, tag, &bytes, MAX_TERMINAL_FRAME)
}

pub fn read_terminal_event(stream: &mut impl Read) -> io::Result<TerminalEvent> {
    let (tag, bytes) = read_frame(stream, MAX_TERMINAL_FRAME, TERMINAL_EVENTS)?;
    let message = match tag {
        TERMINAL_EVENT => TerminalEvent::from(json::<JsonTerminalEvent>(&bytes)?),
        READY_TO_TRANSFER => TerminalEvent::ReadyToTransfer {
            key: decode_transfer(&bytes[..TRANSFER_BYTES])?,
            token: ResultToken::parse(&bytes[TRANSFER_BYTES..TRANSFER_BYTES + 32])
                .map_err(|_| invalid())?,
            release_in_ms: u64::from_be_bytes(array(&bytes[TRANSFER_BYTES + 32..])?),
        },
        #[cfg(feature = "agent-mcp")]
        AGENT_CHUNK => TerminalEvent::AgentChunk {
            index: u32::from_be_bytes(array(&bytes[..CHUNK_INDEX_BYTES])?),
            bytes: bytes[CHUNK_INDEX_BYTES..].to_vec(),
        },
        _ => return Err(invalid()),
    };
    message.validate()?;
    Ok(message)
}

pub fn write_terminal_event(stream: &mut impl Write, message: &TerminalEvent) -> io::Result<()> {
    message.validate()?;
    let (tag, bytes) = match message {
        TerminalEvent::ReadyToTransfer {
            key,
            token,
            release_in_ms,
        } => {
            let mut bytes = Zeroizing::new(Vec::with_capacity(READY_BYTES));
            encode_transfer(&mut bytes, *key);
            bytes.extend_from_slice(token.as_bytes());
            bytes.extend_from_slice(&release_in_ms.to_be_bytes());
            (READY_TO_TRANSFER, bytes)
        }
        #[cfg(feature = "agent-mcp")]
        TerminalEvent::AgentChunk {
            index,
            bytes: chunk,
        } => {
            let mut bytes = Zeroizing::new(Vec::with_capacity(CHUNK_INDEX_BYTES + chunk.len()));
            bytes.extend_from_slice(&index.to_be_bytes());
            bytes.extend_from_slice(chunk);
            (AGENT_CHUNK, bytes)
        }
        _ => (TERMINAL_EVENT, Zeroizing::new(message.json()?)),
    };
    write_frame(stream, tag, &bytes, MAX_TERMINAL_FRAME)
}

fn json<T: DeserializeOwned>(bytes: &[u8]) -> io::Result<T> {
    serde_json::from_slice(bytes).map_err(|_| invalid())
}

fn read_frame(
    stream: &mut impl Read,
    maximum: usize,
    allowed: &[u8],
) -> io::Result<(u8, Zeroizing<Vec<u8>>)> {
    let mut length = [0; 4];
    stream.read_exact(&mut length)?;
    let length = u32::from_be_bytes(length) as usize;
    if !(2..=maximum).contains(&length) {
        return Err(invalid());
    }
    let mut header = [0; 2];
    stream.read_exact(&mut header)?;
    if header[0] != protocol(header[1]) || !allowed.contains(&header[1]) {
        return Err(invalid());
    }
    let payload_length = length - 2;
    check_length(header[1], payload_length)?;
    let mut bytes = Zeroizing::new(vec![0; payload_length]);
    stream.read_exact(&mut bytes)?;
    Ok((header[1], bytes))
}

fn write_frame(stream: &mut impl Write, tag: u8, bytes: &[u8], maximum: usize) -> io::Result<()> {
    let length = bytes.len().checked_add(2).ok_or_else(invalid)?;
    if length > maximum {
        return Err(invalid());
    }
    check_length(tag, bytes.len())?;
    stream.write_all(&(length as u32).to_be_bytes())?;
    stream.write_all(&[protocol(tag), tag])?;
    stream.write_all(bytes)?;
    stream.flush()
}

fn check_length(tag: u8, length: usize) -> io::Result<()> {
    let valid = match tag {
        CODE => length == CODE_BYTES,
        RESULT_QUERY => length == QUERY_BYTES && length + 2 <= MAX_RESULT_QUERY_FRAME,
        READY_TO_TRANSFER => length == READY_BYTES,
        #[cfg(feature = "agent-mcp")]
        AGENT_CHUNK => {
            (CHUNK_INDEX_BYTES + 1..=CHUNK_INDEX_BYTES + MAX_AGENT_CHUNK).contains(&length)
        }
        PARENT_COMMAND | PARENT_EVENT | TERMINAL_COMMAND | TERMINAL_EVENT => length > 0,
        _ => false,
    };
    if valid {
        Ok(())
    } else {
        Err(invalid())
    }
}

fn encode_attempt(bytes: &mut Vec<u8>, key: AttemptKey) {
    bytes.extend_from_slice(key.owner.as_bytes());
    bytes.extend_from_slice(key.request.as_bytes());
    bytes.extend_from_slice(&key.number.get().to_be_bytes());
}
fn encode_transfer(bytes: &mut Vec<u8>, key: TransferKey) {
    bytes.extend_from_slice(key.owner.as_bytes());
    encode_attempt(bytes, key.attempt);
    bytes.extend_from_slice(key.transfer.as_bytes());
}
fn decode_attempt(bytes: &[u8]) -> io::Result<AttemptKey> {
    if bytes.len() != ATTEMPT_BYTES {
        return Err(invalid());
    }
    let key = AttemptKey {
        owner: OwnerInstance::from_bytes(array(&bytes[..32])?),
        request: RequestId::from_bytes(array(&bytes[32..64])?),
        number: AttemptNumber(u64::from_be_bytes(array(&bytes[64..])?)),
    };
    super::messages::attempt(key)?;
    Ok(key)
}
fn decode_transfer(bytes: &[u8]) -> io::Result<TransferKey> {
    if bytes.len() != TRANSFER_BYTES {
        return Err(invalid());
    }
    let key = TransferKey {
        owner: OwnerInstance::from_bytes(array(&bytes[..32])?),
        attempt: decode_attempt(&bytes[32..104])?,
        transfer: TransferId::from_bytes(array(&bytes[104..])?),
    };
    super::messages::transfer(key)?;
    Ok(key)
}
fn array<const N: usize>(bytes: &[u8]) -> io::Result<[u8; N]> {
    bytes.try_into().map_err(|_| invalid())
}

fn protocol(tag: u8) -> u8 {
    if matches!(tag, PARENT_COMMAND | PARENT_EVENT) {
        PARENT_PROTOCOL
    } else {
        PROTOCOL
    }
}
