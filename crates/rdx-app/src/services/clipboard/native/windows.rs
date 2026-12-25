use super::{run, Deadline, Operation, Outcome, Permit};
use windows_sys::Win32::System::{
    DataExchange::{GetClipboardSequenceNumber, IsClipboardFormatAvailable},
    Ole::CF_UNICODETEXT,
};

pub(super) fn read(operation: Operation, deadline: Deadline, permit: &Permit<'_>) -> Outcome {
    if deadline.expired() {
        return Outcome::Expired {};
    }
    // These metadata calls take no clipboard ownership and retain no pointers.
    let before = unsafe { GetClipboardSequenceNumber() };
    match run(operation, deadline, permit) {
        Outcome::NoText {} => {
            let (sequence, unicode, after) = unsafe {
                (
                    GetClipboardSequenceNumber(),
                    IsClipboardFormatAvailable(u32::from(CF_UNICODETEXT)) != 0,
                    GetClipboardSequenceNumber(),
                )
            };
            // The worker reports both absent text and an empty string as NoText.
            // A stable Unicode format distinguishes an empty string without another read.
            if before != 0 && before == sequence && sequence == after && unicode {
                Outcome::Text {
                    text: String::new(),
                }
            } else {
                Outcome::NoText {}
            }
        }
        outcome @ (Outcome::Text { .. }
        | Outcome::Png { .. }
        | Outcome::Verified { .. }
        | Outcome::AccessAllowed {}
        | Outcome::Written {}
        | Outcome::Denied {}
        | Outcome::SetupRequired {}
        | Outcome::TooLarge {}
        | Outcome::Expired {}
        | Outcome::Cancelled {}
        | Outcome::Unknown {}
        | Outcome::Failed {}) => outcome,
    }
}
