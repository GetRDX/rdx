import AppKit
import RDXCore

// Which display each Display command reaches, and what the Display menu offers (display-switch
// design, section 6). The core owns the list, its labels and the switching; this only turns the
// list into choices. A position is the place in the host's list, 1 being the first, which is
// what the digit chords and `--display` name: the host's arrangement can differ between
// sessions, so a position is the one handle that holds across them.

/// What a person asked for with a menu item, a chord or a popover row.
enum DisplayCommand: Equatable {
    /// The display at this place (1-based) in the host's list.
    case choose(position: Int)
    /// The next display in list order that the host will show, after the last the first.
    case next
    case previous
}

/// One line of the Display menu, as the menu draws it. Whether a command can run now is not
/// here: the key window answers that when the menu validates (`DisplayChoices.target`).
struct DisplayMenuEntry: Equatable {
    enum Kind: Equatable {
        /// A sentence, never enabled.
        case note
        case command(DisplayCommand)
        case separator
    }

    let kind: Kind
    var title = ""
    /// The display shown now.
    var isOn = false
    /// A position the host's list does not reach. Its item stays, hidden, so that its chord is
    /// still the menu's: a chord with no display behind it must not reach the remote computer.
    var isHidden = false
    /// The key that, with Control, Option and Command, runs the command.
    var chord: String?
}

enum DisplayChoices {
    /// Only the first nine positions have a digit.
    static let digitChords = 9

    /// The display a command would show, or nil when it would show none: a position with no
    /// display or with one the host will not switch to, and Next or Previous when no other
    /// display can be shown.
    static func target(of command: DisplayCommand, in list: DisplayList?) -> UInt8? {
        guard let list, list.availability == .available else { return nil }
        switch command {
        case .choose(let position):
            guard list.displays.indices.contains(position - 1) else { return nil }
            let display = list.displays[position - 1]
            return display.isSelectable ? display.id : nil
        case .next: return neighbour(in: list, step: 1)
        case .previous: return neighbour(in: list, step: -1)
        }
    }

    /// Walks the list from the display shown, in the list's order and round the ends, to the
    /// first other display that can be shown. Without a display shown (or one the list does
    /// not hold) Next is the first such display and Previous the last.
    private static func neighbour(in list: DisplayList, step: Int) -> UInt8? {
        let displays = list.displays
        let count = displays.count
        guard count > 0 else { return nil }
        let start = list.current.flatMap { current in displays.firstIndex { $0.id == current } }
        for offset in 1...count {
            let index: Int
            if let start { index = ((start + step * offset) % count + count) % count }
            else { index = step > 0 ? offset - 1 : count - offset }
            let display = displays[index]
            if display.isSelectable, display.id != list.current { return display.id }
        }
        return nil
    }

    /// Whether the position holds the display shown now.
    static func isCurrent(position: Int, in list: DisplayList?) -> Bool {
        guard let list, list.displays.indices.contains(position - 1) else { return false }
        return list.displays[position - 1].id == list.current
    }

    /// The menu for the key window's session: the displays by the core's labels, then Next and
    /// Previous. The nine digit chords always have an item: positions beyond the list are
    /// hidden ones. Toward a host that offers no choice the one sentence stands first.
    static func entries(for list: DisplayList?) -> [DisplayMenuEntry] {
        var entries: [DisplayMenuEntry] = []
        let isOffered = list?.availability == .available
        if list?.availability == .hostUnsupported {
            entries.append(DisplayMenuEntry(kind: .note, title: Words.display.unsupported))
        }
        let displays = isOffered ? (list?.displays ?? []) : []
        for position in 1...max(digitChords, displays.count) {
            let command = DisplayCommand.choose(position: position)
            let chord = position <= digitChords ? String(position) : nil
            if displays.indices.contains(position - 1) {
                let display = displays[position - 1]
                entries.append(DisplayMenuEntry(
                    kind: .command(command), title: displayLabel(display: display),
                    isOn: display.id == list?.current, chord: chord))
            } else {
                entries.append(DisplayMenuEntry(
                    kind: .command(command), title: Words.display.title + " \(position)", isHidden: true, chord: chord))
            }
        }
        if !entries.allSatisfy({ $0.isHidden }) { entries.append(DisplayMenuEntry(kind: .separator)) }
        for (command, title, key) in [(DisplayCommand.next, Words.display.next, NSRightArrowFunctionKey),
                                      (.previous, Words.display.previous, NSLeftArrowFunctionKey)] {
            entries.append(DisplayMenuEntry(kind: .command(command), title: title, chord: String(Unicode.Scalar(UInt32(key))!)))
        }
        return entries
    }
}
