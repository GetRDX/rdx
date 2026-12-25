//! Pairing with a nearby host from the home window's list, by the code that host shows.
//!
//! Only a first LAN pairing asks for a code, and nothing ever asks for approval: the host
//! decides by the code, and what is saved is a pairing this computer joins by afterwards.
//! A code is typed into the machine `rdx join` types its code into. It is never logged and
//! never kept: the field's buffer is zeroized when the code is sent and when the sheet
//! closes, and the states below print no code.

use super::directory::{guarded, DeviceDirectory, DirectoryError};
use crate::directory::Ask;
use crate::pairing::{Entry, Typed};
use std::fmt;
use std::sync::Arc;
use zeroize::Zeroizing;

/// Where a pairing from the list stands.
#[cfg_attr(feature = "bindings", derive(uniffi::Enum))]
#[derive(Clone, PartialEq, Eq)]
pub enum PairingState {
    /// The code so far, as the field shows it: uppercase, in the host's `XXXX-XXXX` form.
    Entering {
        shown: String,
        is_complete: bool,
    },
    /// The code was sent; the host has not answered.
    Pairing,
    Paired,
    /// The sentence `rdx join` says of the same outcome. The field is empty again and
    /// takes another code.
    Failed {
        sentence: String,
    },
    Cancelled,
}

/// Which state, never the code.
impl fmt::Debug for PairingState {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(match self {
            Self::Entering { .. } => "PairingState::Entering(..)",
            Self::Pairing => "PairingState::Pairing",
            Self::Paired => "PairingState::Paired",
            Self::Failed { .. } => "PairingState::Failed(..)",
            Self::Cancelled => "PairingState::Cancelled",
        })
    }
}

/// The code field of a pairing with one nearby host. It is the machine `rdx join` types
/// its code into: the host's alphabet only, uppercased, the hyphen put in by itself, and a
/// buffer that is zeroized. Only a first LAN pairing asks for a code.
///
/// A directory has one entry open at a time: beginning another closes the one before,
/// which is told as `Cancelled` first. Every method may be called from any thread and
/// returns at once; what it did arrives as
/// [`DirectoryEvents::on_pairing`](super::DirectoryEvents::on_pairing), in order, on the
/// directory's thread.
#[cfg_attr(feature = "bindings", derive(uniffi::Object))]
pub struct PairingEntry {
    directory: Arc<DeviceDirectory>,
    entry: Arc<Entry>,
}

#[cfg_attr(feature = "bindings", uniffi::export)]
impl PairingEntry {
    /// Begins pairing with the host of the row `row` ([`DeviceRow::id`](super::DeviceRow)),
    /// which must be a row with a Pair button; what follows arrives as
    /// [`DirectoryEvents::on_pairing`](super::DirectoryEvents::on_pairing) of the
    /// directory's events, an empty `Entering` first. A directory that has closed begins
    /// nothing: it answers [`DirectoryError::Unavailable`], or, where it is closing just
    /// now, tells the entry as `Cancelled`.
    #[cfg_attr(feature = "bindings", uniffi::constructor)]
    pub fn begin(
        directory: Arc<DeviceDirectory>,
        row: String,
    ) -> Result<Arc<PairingEntry>, DirectoryError> {
        let unknown = Err(DirectoryError::UnknownRow);
        let entry = guarded(unknown, || directory.directory().entry_for(&row))?;
        Ok(Arc::new(PairingEntry { directory, entry }))
    }

    /// Typed text. Characters outside the host's alphabet are dropped.
    pub fn key(&self, text: String) {
        let text = Zeroizing::new(text);
        self.typed(self.entry.text(&text));
    }

    pub fn backspace(&self) {
        self.typed(self.entry.backspace());
    }

    /// Pasted text, taken as typed text is.
    pub fn paste(&self, text: String) {
        let text = Zeroizing::new(text);
        self.typed(self.entry.text(&text));
    }

    /// Sends a complete code to the host. An incomplete one is not sent.
    pub fn submit(&self) {
        self.typed(self.entry.submit());
    }

    /// Ends the entry and zeroizes what was typed. A code that is with the host is not
    /// waited for: if the host takes it after all, the pairing is saved and listed.
    /// Idempotent.
    pub fn cancel(&self) {
        self.typed(self.entry.cancel());
    }
}

impl PairingEntry {
    /// Leaves what a key did for the directory's thread, which tells the shell.
    fn typed(&self, typed: Typed) {
        let id = self.entry.id;
        let ask = match typed {
            Typed::Changed => Ask::Typed(id),
            Typed::Submitted(code) => Ask::Submit(id, code),
            Typed::Cancelled => Ask::Cancelled(id),
            Typed::Ignored => return,
        };
        self.directory.directory().ask(ask);
    }
}

/// A sheet that nothing holds any more is closed.
impl Drop for PairingEntry {
    fn drop(&mut self) {
        self.cancel();
    }
}
