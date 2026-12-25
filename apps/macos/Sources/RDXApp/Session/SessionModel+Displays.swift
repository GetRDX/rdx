import RDXCore

// The pill's Display control and its popover (display-switch design, section 6): the host's
// displays by the core's labels with a mark on the one shown, and Next and Previous. The core
// decides which displays exist and whether one may be chosen; this lists them and asks the
// window for the choice.

extension SessionModel {
    var displaySections: [MenuSection] {
        guard let list = shownDisplays else { return [] }
        let rows = list.displays.enumerated().map { index, display -> MenuRow in
            let title = displayLabel(display: display)
            let isCurrent = display.id == list.current
            return MenuRow(
                id: "display-\(display.id)", title: title, spoken: isCurrent ? title + ", " + Words.quality.on : title,
                style: .radio(isCurrent), isEnabled: display.isSelectable, closesPopover: true,
                perform: { [weak self] in self?.run(.choose(position: index + 1)) })
        }
        let steps = [(DisplayCommand.next, Words.display.next, "next"), (.previous, Words.display.previous, "previous")]
            .map { command, title, id in
                MenuRow(id: "display-" + id, title: title, spoken: title, style: .button,
                        isEnabled: DisplayChoices.target(of: command, in: list) != nil,
                        perform: { [weak self] in self?.run(command) })
            }
        return [MenuSection(id: "displays", heading: nil, note: nil, rows: rows),
                MenuSection(id: "display-steps", heading: nil, note: nil, rows: steps)]
    }

    /// Asks the window for the display `command` reaches, if it reaches one.
    func run(_ command: DisplayCommand) {
        guard let id = DisplayChoices.target(of: command, in: shownDisplays) else { return }
        actions?.selectDisplay(id: id)
    }
}
