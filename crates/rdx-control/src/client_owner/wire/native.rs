use super::invalid;
use base64::{engine::general_purpose::STANDARD, Engine};
use serde::{Deserialize, Serialize};
use std::{fmt, io};
use zeroize::Zeroizing;

pub const MAX_CLIPBOARD_BYTES: usize = 256 * 1024;

#[derive(Clone, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ClipboardText(String);
impl fmt::Debug for ClipboardText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ClipboardText([redacted])")
    }
}
impl Drop for ClipboardText {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        self.0.zeroize();
    }
}
impl ClipboardText {
    pub fn from_text(text: &str) -> io::Result<Self> {
        if text.len() > MAX_CLIPBOARD_BYTES {
            return Err(invalid());
        }
        Ok(Self(STANDARD.encode(text)))
    }
    pub fn decode(&self) -> io::Result<Zeroizing<String>> {
        if self.0.len() > MAX_CLIPBOARD_BYTES.div_ceil(3) * 4 {
            return Err(invalid());
        }
        let bytes = Zeroizing::new(STANDARD.decode(&self.0).map_err(|_| invalid())?);
        if bytes.len() > MAX_CLIPBOARD_BYTES || STANDARD.encode(&*bytes) != self.0 {
            return Err(invalid());
        }
        let text = std::str::from_utf8(&bytes).map_err(|_| invalid())?;
        Ok(Zeroizing::new(text.to_owned()))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct NativeOperationId(String);
impl NativeOperationId {
    pub fn parse(value: &str) -> io::Result<Self> {
        if value.len() != 32
            || !value
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(invalid());
        }
        Ok(Self(value.to_owned()))
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum NativeRequest {
    Read {
        id: NativeOperationId,
        deadline_ns: String,
    },
    Write {
        id: NativeOperationId,
        deadline_ns: String,
        text: ClipboardText,
    },
    Cancel {
        id: NativeOperationId,
    },
}
impl NativeRequest {
    pub fn id(&self) -> &NativeOperationId {
        match self {
            Self::Read { id, .. } | Self::Write { id, .. } | Self::Cancel { id } => id,
        }
    }
    pub fn validate(&self) -> io::Result<()> {
        NativeOperationId::parse(self.id().as_str())?;
        if let Self::Read { deadline_ns, .. } | Self::Write { deadline_ns, .. } = self {
            let deadline = deadline_ns.parse::<u64>().map_err(|_| invalid())?;
            if deadline == 0 || deadline.to_string() != *deadline_ns {
                return Err(invalid());
            }
        }
        if let Self::Write { text, .. } = self {
            text.decode()?;
        }
        Ok(())
    }
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NativeFailure {
    Denied,
    TooLarge,
    Expired,
    Cancelled,
    Failed,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum NativeCompletion {
    Text {
        id: NativeOperationId,
        text: ClipboardText,
    },
    NoText {
        id: NativeOperationId,
    },
    ReadFailed {
        id: NativeOperationId,
        reason: NativeFailure,
    },
    Written {
        id: NativeOperationId,
    },
    NotStarted {
        id: NativeOperationId,
        reason: NativeFailure,
    },
    QuiescedUnknown {
        id: NativeOperationId,
    },
}
impl NativeCompletion {
    pub fn id(&self) -> &NativeOperationId {
        match self {
            Self::Text { id, .. }
            | Self::NoText { id }
            | Self::ReadFailed { id, .. }
            | Self::Written { id }
            | Self::NotStarted { id, .. }
            | Self::QuiescedUnknown { id } => id,
        }
    }
    pub fn is_read(&self) -> bool {
        matches!(
            self,
            Self::Text { .. } | Self::NoText { .. } | Self::ReadFailed { .. }
        )
    }
    pub fn validate(&self) -> io::Result<()> {
        NativeOperationId::parse(self.id().as_str())?;
        if let Self::Text { text, .. } = self {
            text.decode()?;
        }
        Ok(())
    }
}
