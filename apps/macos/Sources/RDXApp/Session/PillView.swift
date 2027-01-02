import AppKit
import RDXCore
import SwiftUI

/// The pill over the video (viewer shell design, sections 5 and 14): 36 pt high, fully
/// rounded, a system material with a hairline edge and a soft shadow, always dark over video.
/// Icon buttons are 28 pt with 16 pt symbols; only the path has text. The hint of what the
/// keyboard does stands under it.
struct PillView: View {
    let model: SessionModel
    @FocusState private var focused: PillKind?

    var body: some View {
        VStack(spacing: 4) {
            HStack(spacing: 4) {
                ForEach(model.pillItems) { item in
                    PillButton(model: model, item: item, focus: $focused)
                }
            }
            .padding(.horizontal, 8)
            .frame(height: 36)
            .glassCapsule()
            .glassGroup(spacing: 8)
            .shadow(color: .black.opacity(0.35), radius: 8, y: 2)
            if let hint = model.hint {
                Text(hint)
                    .font(.system(size: 11))
                    .foregroundStyle(Color.white.opacity(0.9))
                    .padding(.horizontal, 8)
                    .padding(.vertical, 2)
                    .background(Capsule().fill(Color.black.opacity(0.45)))
            }
        }
        .fixedSize()
        .environment(\.colorScheme, .dark)
        .onChange(of: model.focusRequest) { _, _ in
            focused = model.pillItems.first?.kind
        }
        .onKeyPress(.escape) {
            model.actions?.returnToDesktop()
            return .handled
        }
    }
}

private struct PillButton: View {
    let model: SessionModel
    let item: PillItem
    var focus: FocusState<PillKind?>.Binding
    @State private var isHovering = false

    private var isDisconnectHovered: Bool { item.kind == .disconnect && isHovering }

    var body: some View {
        Button(action: tap) {
            HStack(spacing: 8) {
                Image(systemName: item.symbol)
                    .font(.system(size: item.kind == .path ? 8 : 16, weight: .medium))
                    .foregroundStyle(item.isLive ? Color.red : (item.isAmber ? Color.orange : Color.white))
                if let text = item.text {
                    Text(text).font(.system(size: 13)).foregroundStyle(Color.white)
                }
                if let action = item.action {
                    Text(action).font(.system(size: 13, weight: .semibold)).foregroundStyle(Color.white)
                }
            }
            .frame(minWidth: 28, minHeight: 28)
            .padding(.horizontal, item.text == nil ? 0 : 6)
            .background(Capsule().fill(
                isDisconnectHovered ? Color.red.opacity(0.55)
                    : (item.isLive ? Color.red.opacity(0.22)
                        : (isHovering ? Color.white.opacity(0.14) : Color.clear))))
            .contentShape(Capsule())
        }
        .buttonStyle(.plain)
        .focusable()
        .focused(focus, equals: item.kind)
        .onHover { isHovering = $0 }
        .help(item.spoken)
        .accessibilityLabel(item.spoken)
        .accessibilityHint(item.kind.popover == nil ? "" : Words.all.showsOptions)
        .popover(isPresented: isPresented, arrowEdge: .bottom) {
            if let popover = item.kind.popover {
                PopoverList(model: model, popover: popover)
            }
        }
    }

    private var isPresented: Binding<Bool> {
        Binding(
            get: { item.kind.popover != nil && model.openPopover == item.kind.popover },
            set: { isOpen in
                if isOpen { model.setPopover(item.kind.popover) }
                else if model.openPopover == item.kind.popover { model.setPopover(nil) }
            })
    }

    private func tap() {
        switch item.kind {
        case .fullscreen: model.actions?.toggleFullscreen()
        case .disconnect: model.actions?.disconnect()
        case .agent: model.actions?.agentControl()
        case .path, .quality, .keyboard, .clipboard, .sound, .microphone, .display:
            model.setPopover(model.openPopover == item.kind.popover ? nil : item.kind.popover)
        }
    }
}

private struct PopoverList: View {
    let model: SessionModel
    let popover: PillPopover

    var body: some View {
        MenuPopoverList(sections: model.sections(for: popover), maxHeight: maxHeight) {
            model.setPopover(nil)
        }
    }

    private var maxHeight: CGFloat {
        let visible = model.screenVisibleHeight.map(CGFloat.init)
            ?? (NSScreen.main ?? NSScreen.screens.first)?.visibleFrame.height
            ?? 800
        return ChromeLayout.popoverMaxHeight(visibleHeight: visible)
    }
}

struct MenuPopoverList: View {
    let sections: [MenuSection]
    let maxHeight: CGFloat
    let close: () -> Void

    var body: some View {
        ViewThatFits(in: .vertical) {
            menu
            ScrollView(.vertical) {
                menu
            }
            .scrollBounceBehavior(.basedOnSize)
        }
        .frame(maxHeight: maxHeight)
        .fixedSize(horizontal: false, vertical: true)
    }

    private var menu: some View {
        VStack(alignment: .leading, spacing: 8) {
            ForEach(sections) { section in
                VStack(alignment: .leading, spacing: 4) {
                    if let heading = section.heading {
                        Text(heading).font(.system(size: 11, weight: .semibold)).foregroundStyle(.secondary)
                    }
                    if let note = section.note {
                        Text(note)
                            .font(.system(size: 11))
                            .foregroundStyle(.secondary)
                            .fixedSize(horizontal: false, vertical: true)
                    }
                    ForEach(section.rows) { row in
                        MenuRowView(row: row, close: close)
                    }
                }
            }
        }
        .padding(12)
        .frame(minWidth: 220, maxWidth: 320, alignment: .leading)
    }
}

private struct MenuRowView: View {
    let row: MenuRow
    let close: () -> Void
    @State private var isHovering = false

    var body: some View {
        switch row.style {
        case .slider(let slider):
            SliderRowView(row: row, slider: slider)
        case .choice(let choice):
            ChoiceRowView(row: row, choice: choice)
        case .meter(let percent):
            MeterRowView(row: row, percent: percent)
        case .holdToTalk(let isHeld, let setHeld):
            HoldToTalkRowView(row: row, isHeld: isHeld, setHeld: setHeld)
        case .toggle, .radio, .button, .value:
            pressable
        }
    }

    private var pressable: some View {
        Button {
            row.perform()
            if row.closesPopover { close() }
        } label: {
            HStack(spacing: 8) {
                switch row.style {
                case .toggle(let isOn):
                    Image(systemName: isOn ? "checkmark.square.fill" : "square").accessibilityHidden(true)
                case .radio(let isOn):
                    Image(systemName: isOn ? "largecircle.fill.circle" : "circle").accessibilityHidden(true)
                case .button, .value, .slider, .choice, .meter, .holdToTalk:
                    EmptyView()
                }
                Text(row.title).font(.system(size: 13))
                if case .value(let value) = row.style {
                    Spacer(minLength: 16)
                    Text(value).font(.system(size: 13)).foregroundStyle(.secondary)
                }
            }
            .frame(maxWidth: .infinity, minHeight: 24, alignment: .leading)
            .padding(.horizontal, 6)
            .background(
                RoundedRectangle(cornerRadius: 5)
                    .fill(isHovering && row.isEnabled ? Color.primary.opacity(0.08) : Color.clear)
            )
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .disabled(!row.isEnabled)
        .onHover { isHovering = $0 }
        .accessibilityLabel(row.spoken)
        .accessibilityAddTraits(isChosen ? .isSelected : [])
    }

    /// A radio row's chosen option is read as selected; a toggle's state is already in `spoken`.
    private var isChosen: Bool {
        if case .radio(true) = row.style { return true }
        return false
    }
}

/// A title with its value, the slider, and the words under its ends where it has them.
private struct SliderRowView: View {
    let row: MenuRow
    let slider: SliderRow

    var body: some View {
        VStack(alignment: .leading, spacing: 2) {
            HStack {
                Text(row.title).font(.system(size: 13))
                Spacer(minLength: 16)
                Text(slider.valueText).font(.system(size: 13)).foregroundStyle(.secondary).monospacedDigit()
            }
            Slider(value: Binding(get: { slider.value }, set: slider.set), in: slider.range, step: slider.step)
                .controlSize(.small)
                .disabled(!row.isEnabled)
                .accessibilityLabel(row.title)
                .accessibilityValue(slider.valueText)
            if let ends = slider.ends {
                HStack {
                    Text(ends.low)
                    Spacer()
                    Text(ends.high)
                }
                .font(.system(size: 11))
                .foregroundStyle(.secondary)
                .accessibilityHidden(true)
            }
        }
    }
}

/// A title and a menu of a few values.
private struct ChoiceRowView: View {
    let row: MenuRow
    let choice: ChoiceRow

    var body: some View {
        HStack {
            Text(row.title).font(.system(size: 13))
            Spacer(minLength: 16)
            Picker(row.title, selection: Binding(get: { choice.selected }, set: choice.set)) {
                ForEach(choice.options, id: \.tag) { option in
                    Text(option.title).tag(option.tag)
                }
            }
            .labelsHidden()
            .pickerStyle(.menu)
            .fixedSize()
            .disabled(!row.isEnabled)
        }
        .accessibilityElement(children: .contain)
    }
}

/// Read-only live microphone input level meter (`0...100`%).
private struct MeterRowView: View {
    let row: MenuRow
    let percent: Int

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack {
                Text(row.title)
                    .font(.system(size: 11, weight: row.isEnabled ? .medium : .regular))
                    .foregroundStyle(row.isEnabled ? Color.primary : Color.secondary)
                Spacer(minLength: 8)
            }
            GeometryReader { proxy in
                let fraction = CGFloat(min(100, max(0, percent))) / 100
                ZStack(alignment: .leading) {
                    Capsule().fill(Color.primary.opacity(0.14))
                    Capsule()
                        .fill(row.isEnabled ? Color.red : Color.secondary.opacity(0.4))
                        .frame(width: proxy.size.width * fraction)
                }
            }
            .frame(height: 5)
        }
        .padding(.vertical, 2)
        .accessibilityElement(children: .ignore)
        .accessibilityLabel(row.spoken)
    }
}

/// Press-and-hold control for Hold-to-Talk microphone activation inside the popover.
private struct HoldToTalkRowView: View {
    let row: MenuRow
    let isHeld: Bool
    let setHeld: (Bool) -> Void
    @State private var isPressing = false

    var body: some View {
        HStack(spacing: 8) {
            Image(systemName: isHeld ? "mic.fill" : "mic.slash.fill")
                .foregroundStyle(isHeld ? Color.red : Color.primary)
                .accessibilityHidden(true)
            Text(row.title).font(.system(size: 13, weight: .medium))
            Spacer(minLength: 8)
        }
        .padding(.horizontal, 8)
        .frame(maxWidth: .infinity, minHeight: 28, alignment: .leading)
        .background(
            RoundedRectangle(cornerRadius: 6)
                .fill(isHeld ? Color.red.opacity(0.2) : Color.primary.opacity(0.08)))
        .contentShape(Rectangle())
        .gesture(
            DragGesture(minimumDistance: 0)
                .onChanged { _ in
                    guard row.isEnabled, !isPressing else { return }
                    isPressing = true
                    setHeld(true)
                }
                .onEnded { _ in
                    guard isPressing else { return }
                    isPressing = false
                    setHeld(false)
                }
        )
        .onDisappear {
            if isPressing {
                isPressing = false
                setHeld(false)
            }
        }
        .opacity(row.isEnabled ? 1 : 0.45)
        .accessibilityElement(children: .ignore)
        .accessibilityLabel(row.spoken)
        .accessibilityAddTraits(.isButton)
        .accessibilityAction {
            if row.isEnabled { row.perform() }
        }
    }
}
