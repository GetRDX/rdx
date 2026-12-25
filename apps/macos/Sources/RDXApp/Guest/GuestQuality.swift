import AppKit
import Observation
import RDXCore
import SwiftUI

@MainActor
@Observable
final class GuestQuality {
    private(set) var status: QualityStatus?
    @ObservationIgnored private weak var session: GuestSession?
    @ObservationIgnored private weak var window: NSWindow?

    var isEnabled: Bool { status?.availability == .available }

    var maxHeight: CGFloat {
        ChromeLayout.popoverMaxHeight(visibleHeight: window?.screen?.visibleFrame.height ?? 800)
    }

    func place(in window: NSWindow) {
        self.window = window
        let accessory = NSTitlebarAccessoryViewController()
        accessory.view = NSHostingView(rootView: GuestQualityButton(model: self))
        accessory.view.frame = NSRect(x: 0, y: 0, width: 40, height: 22)
        accessory.layoutAttribute = .trailing
        window.addTitlebarAccessoryViewController(accessory)
    }

    func connect(to session: GuestSession) {
        self.session = session
        received(session.quality())
    }

    func received(_ status: QualityStatus) {
        guard session != nil else { return }
        self.status = status
    }

    func stop() {
        session = nil
        status = nil
    }

    var sections: [MenuSection] {
        guard let status else { return [] }
        var sections = QualityControls(status: status, isEnabled: isEnabled,
                                       hasSound: status.soundPoint != nil, includesFilter: false,
                                       scaleBounds: 10...100) { [weak self] change in
            self?.update(change)
        }.sections
        var output: [MenuRow] = []
        if let width = status.captureWidth, let height = status.captureHeight {
            output.append(value("capture", Words.quality.resolution, "\(width) × \(height)"))
        }
        if let fps = status.fpsCap {
            output.append(value("frame-limit", Words.quality.enforcedFrameLimit, qualityFps(fps: fps)))
        }
        if let kbps = status.targetBitrateKbps {
            let text = kbps == 0 ? Words.quality.unavailable : qualityMbps(kbps: kbps)
            output.append(value("target-bitrate", Words.quality.targetBitrate, text))
        }
        if status.pending || !output.isEmpty {
            sections.append(MenuSection(id: "output", heading: Words.quality.currentOutput,
                                        note: status.pending ? Words.quality.applying : nil, rows: output))
        }
        return sections
    }

    private func update(_ change: (inout QualitySettings) -> Void) {
        guard let session, isEnabled else { return }
        var settings = session.quality().requested
        change(&settings)
        try? session.setQuality(settings: settings)
    }

    private func value(_ id: String, _ title: String, _ text: String) -> MenuRow {
        MenuRow(id: id, title: title, spoken: title + ", " + text,
                style: .value(text), isEnabled: false, perform: {})
    }
}

private struct GuestQualityButton: View {
    let model: GuestQuality
    @State private var isPresented = false

    private var label: String { pillLabel(control: .quality, isOn: false) ?? "" }

    var body: some View {
        SwiftUI.Button { isPresented.toggle() } label: {
            Image(systemName: "speedometer")
                .frame(width: 32, height: 22)
                .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .disabled(!model.isEnabled)
        .help(label)
        .accessibilityLabel(label)
        .popover(isPresented: $isPresented, arrowEdge: .bottom) {
            MenuPopoverList(sections: model.sections, maxHeight: model.maxHeight) {
                isPresented = false
            }
        }
        .onChange(of: model.status == nil) { _, ended in
            if ended { isPresented = false }
        }
    }
}
