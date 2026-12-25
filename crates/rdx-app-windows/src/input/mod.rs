//! What the session view makes of the keyboard, the pointer and the host's cursor.
//!
//! The parts that decide something are plain Rust and run without a window: which raw
//! keyboard records are keys ([`raw_keys`]), when the low-level keyboard hook may be held and
//! what it makes of each key ([`hook`]), where a pointer position is on the wire
//! ([`pointer`]) and what the system cursor shows ([`cursor`]). The Win32 edge is [`win`].

pub mod cursor;
pub mod hook;
pub mod pointer;
pub mod raw_keys;
#[cfg(windows)]
pub mod win;

#[cfg(test)]
mod tests;
