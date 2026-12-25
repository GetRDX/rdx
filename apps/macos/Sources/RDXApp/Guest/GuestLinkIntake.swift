import AppKit
import RDXCore

/// What the app makes of the text of a link it was handed (a URL, or pasted text): a guest link, or something it refuses. The core
/// reads the link (`checkGuestLink`) and words every sentence; the shell decides nothing about
/// what a guest link is.
///
/// A link's secret is its fragment. It is read here and handed on; nothing in this type keeps
/// it, prints it or puts it in a sentence, and a refusal says nothing of what was refused.
enum GuestLinkIntake {
    /// A guest link. `check` says where it goes and whether the person is asked first.
    case accepted(GuestLinkCheck)
    /// Not a guest link, or one the core could not read: `sentence` is what the person is told.
    case refused(sentence: String)

    /// `text` goes to the core exactly as it is: the core decides what a guest link is.
    static func read(_ text: String) -> GuestLinkIntake {
        do {
            return .accepted(try checkGuestLink(link: text))
        } catch {
            return .refused(sentence: sentence(for: error))
        }
    }

    /// The pasteboard's text, read once. Anything but a string is the empty text, which the
    /// core refuses as it refuses any other non-link.
    static func pastedText(from pasteboard: NSPasteboard = .general) -> String {
        pasteboard.string(forType: .string) ?? ""
    }

    /// What the person is told where the core did not begin a session for a link.
    static func sentence(for error: Error) -> String {
        guestErrorSentence(error: (error as? GuestError) ?? .Internal)
    }
}
