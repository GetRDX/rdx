use std::fmt;

use crate::guest::GuestOpenRefusal;

const BUILT_IN_KEY: Option<&str> = option_env!("RDX_GUEST_PLAN_KEY");

pub fn channel_byte() -> Option<u8> {
    match rdx_protocol::CHANNEL {
        "development" => Some(1),
        "release" => Some(2),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanKeyError {
    Missing,
    Unreadable,
    NoChannel,
}

impl fmt::Display for PlanKeyError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(match self {
            Self::Missing => rdx_words::guest::NO_PLAN_KEY,
            Self::Unreadable => rdx_words::guest::PLAN_KEY_UNREADABLE,
            Self::NoChannel => rdx_words::guest::NO_PLAN_CHANNEL,
        })
    }
}

impl std::error::Error for PlanKeyError {}

impl From<PlanKeyError> for GuestOpenRefusal {
    fn from(error: PlanKeyError) -> Self {
        match error {
            PlanKeyError::Missing => Self::NoPlanKey,
            PlanKeyError::Unreadable => Self::PlanKeyUnreadable,
            PlanKeyError::NoChannel => Self::NoPlanChannel,
        }
    }
}

pub fn built_in_key() -> Result<[u8; 32], PlanKeyError> {
    channel_byte().ok_or(PlanKeyError::NoChannel)?;
    let text = BUILT_IN_KEY.ok_or(PlanKeyError::Missing)?;
    if text.len() != 64 || !text.is_ascii() {
        return Err(PlanKeyError::Unreadable);
    }
    let mut bytes = [0u8; 32];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[index * 2..index * 2 + 2], 16)
            .map_err(|_| PlanKeyError::Unreadable)?;
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn built_in_key_reports_missing_when_env_unset() {
        if BUILT_IN_KEY.is_none() {
            assert_eq!(built_in_key(), Err(PlanKeyError::Missing));
        }
    }
}
