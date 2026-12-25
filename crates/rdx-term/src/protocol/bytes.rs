use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use serde::de::{self, Deserializer};
use serde::{Deserialize, Serialize, Serializer};

/// Bytes written on the wire as canonical padded standard base64 (`data`, `captured_data`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Base64Bytes(pub Vec<u8>);

/// Decodes `text` only when it is the exact canonical padded encoding of what it decodes to,
/// the rule the Node helper applies by re-encoding (`Buffer.toString("base64") === value`).
pub(crate) fn decode_canonical(text: &str) -> Option<Vec<u8>> {
    let decoded = STANDARD.decode(text).ok()?;
    (STANDARD.encode(&decoded) == text).then_some(decoded)
}

/// Canonical padded standard base64.
pub(crate) fn encode(bytes: &[u8]) -> String {
    STANDARD.encode(bytes)
}

impl Serialize for Base64Bytes {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&encode(&self.0))
    }
}

impl<'de> Deserialize<'de> for Base64Bytes {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        decode_canonical(&text)
            .map(Self)
            .ok_or_else(|| de::Error::custom("bytes must be canonical padded base64"))
    }
}
