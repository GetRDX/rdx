//! Terminal adapters for the shared pairing-code entry machine.

use rdx_control::client_owner::wire::PairingCode;
use rdx_devices::code_entry;

pub(crate) use code_entry::Echo;
#[cfg(test)]
use code_entry::ALPHABET;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub(crate) use code_entry::GROUP;

pub(crate) enum Step {
    Editing,
    Submitted(PairingCode),
    Cancelled,
}

#[derive(Default)]
pub(crate) struct CodeEntry(code_entry::CodeEntry);

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
impl std::fmt::Debug for CodeEntry {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(formatter)
    }
}

impl CodeEntry {
    pub(crate) fn key(&mut self, key: u16, echo: &mut Echo) -> Step {
        terminal_step(self.0.key(key, echo))
    }

    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    pub(crate) fn press(&mut self, key: u16) -> Step {
        terminal_step(self.0.press(key))
    }

    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    pub(crate) fn visible(&self) -> (&[u8], bool) {
        self.0.visible()
    }

    pub(crate) fn end_batch(&mut self) {
        self.0.end_batch();
    }

    pub(crate) fn has_visible_input(&self) -> bool {
        self.0.has_visible_input()
    }
}

fn terminal_step(step: code_entry::Step) -> Step {
    match step {
        code_entry::Step::Editing => Step::Editing,
        code_entry::Step::Submitted(code) => code
            .expose(|bytes| PairingCode::parse(bytes))
            .map_or(Step::Editing, Step::Submitted),
        code_entry::Step::Cancelled => Step::Cancelled,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LENGTH: usize = 8;

    #[test]
    fn accepted_alphabet_matches_the_wire_and_host_code_alphabets() {
        for byte in 0..=u8::MAX {
            let wire = PairingCode::parse(&[byte; LENGTH]).is_ok();
            assert_eq!(ALPHABET.contains(&byte), wire, "{byte}");
            // The host generates codes from this alphabet and accepts either case.
            let host = rdx_session::lan::PairingCode::parse(&[byte; LENGTH]).is_ok();
            let typed = byte.to_ascii_uppercase();
            assert_eq!(ALPHABET.contains(&typed), host, "{byte}");
        }
    }
}
