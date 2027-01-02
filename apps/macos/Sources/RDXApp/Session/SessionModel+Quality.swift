import RDXCore

// The quality popover and the poor-connection toast (quality controls design, sections 2 and
// 10; viewer shell design, section 5). The core decides every range, what is sent and when a
// notice shows; this only asks for what was chosen, disables what the host cannot take and
// words it all with `rdx-words`' words.

/// The scale slider's reach, in percent of the host display's native long edge, at the stops
/// it snaps to.
enum ScaleSlider {
    static let step = 5
    /// The host never captures below a 960-pixel long edge (`rdx_capture_size_for_viewport`).
    static let hostFloorLongEdge = 960
    /// The least the slider goes when the host's display size is not known yet: the least
    /// `--scale` takes.
    static let unknownFloor = 10

    /// From the stop that keeps the host's floor to the window's fit (one captured pixel per
    /// displayed pixel), which the floor outranks in a window smaller than it.
    static func bounds(native: (width: UInt32, height: UInt32)?, fitPermille: UInt16?) -> ClosedRange<Int> {
        let low = native.map { floorStop(longEdge: Int(max($0.width, $0.height))) } ?? unknownFloor
        let high = fitPermille.map { min(100, Int($0) / (step * 10) * step) } ?? 100
        return low...max(low, high)
    }

    private static func floorStop(longEdge: Int) -> Int {
        guard longEdge > 0 else { return unknownFloor }
        let percent = (hostFloorLongEdge * 100 + longEdge - 1) / longEdge
        return min(100, (percent + step - 1) / step * step)
    }

    /// The stop nearest `percent`, kept within `bounds`.
    static func snapped(_ percent: Double, within bounds: ClosedRange<Int>) -> Int {
        let stop = Int((percent / Double(step)).rounded()) * step
        return min(max(stop, bounds.lowerBound), bounds.upperBound)
    }
}

@MainActor
struct QualityControls {
    let status: QualityStatus
    let isEnabled: Bool
    let hasSound: Bool
    let includesFilter: Bool
    var scaleBounds: ClosedRange<Int>? = nil
    let update: (@escaping (inout QualitySettings) -> Void) -> Void

    var sections: [MenuSection] {
        let settings = status.requested
        var sections: [MenuSection] = []
        if status.availability == .hostUnsupported {
            sections.append(MenuSection(id: "unsupported", heading: nil, note: Words.quality.hostUnsupported, rows: []))
        }
        sections.append(MenuSection(id: "mode", heading: nil, note: qualitySummary(settings: settings), rows: [
            modeRow("mode-auto", Words.quality.modeAuto, mode: .auto, current: settings.mode, isEnabled: isEnabled),
            modeRow("mode-manual", Words.quality.modeManual, mode: .manual, current: settings.mode, isEnabled: isEnabled),
        ]))
        sections.append(MenuSection(id: "presets", heading: nil, note: nil, rows: [
            presetRow("preset-sharp-text", Words.quality.presetSharpText, .sharpText, isEnabled: isEnabled),
            presetRow("preset-smooth-motion", Words.quality.presetSmoothMotion, .smoothMotion, isEnabled: isEnabled),
            presetRow("preset-low-bandwidth", Words.quality.presetLowBandwidth, .lowBandwidth, isEnabled: isEnabled),
        ]))
        sections.append(MenuSection(id: "limits", heading: nil, note: nil, rows: [
            priorityRow(settings, isEnabled: isEnabled),
            scaleRow(status, isEnabled: isEnabled),
            fpsRow(settings, isEnabled: isEnabled),
            bitrateRow(settings, isEnabled: isEnabled),
        ]))
        if hasSound {
            sections.append(MenuSection(id: "sound", heading: nil, note: status.soundPoint == .reduced ? Words.quality.soundReduced : nil, rows: [
                reduceSoundRow(settings, isEnabled: isEnabled),
            ]))
        }
        if includesFilter {
            sections.append(MenuSection(id: "filter", heading: nil, note: nil, rows: [filterRow(settings)]))
        }
        return sections
    }

    private func modeRow(_ id: String, _ title: String, mode: QualityMode, current: QualityMode, isEnabled: Bool) -> MenuRow {
        MenuRow(id: id, title: title, spoken: title, style: .radio(mode == current), isEnabled: isEnabled,
                perform: { self.update { $0.mode = mode } })
    }

    private func presetRow(_ id: String, _ title: String, _ preset: QualityPreset, isEnabled: Bool) -> MenuRow {
        MenuRow(id: id, title: title, spoken: title, style: .button, isEnabled: isEnabled, perform: {
            self.update { settings in
                let filter = settings.filter
                settings = qualityPreset(preset: preset)
                settings.filter = filter
            }
        })
    }

    private func priorityRow(_ settings: QualitySettings, isEnabled: Bool) -> MenuRow {
        let words = Words.quality
        let named = [0: words.priorityPerformance, 1: words.priorityLeaningPerformance, 2: words.priorityBalanced,
                     3: words.priorityLeaningQuality, 4: words.priorityQuality]
        let text = named[Int(settings.priority)] ?? String(settings.priority)
        let slider = SliderRow(
            value: Double(settings.priority), range: 0...4, step: 1, valueText: text,
            ends: (words.priorityPerformance, words.priorityQuality),
            set: { value in self.update { $0.priority = UInt8(min(4, max(0, value.rounded()))) } })
        return MenuRow(id: "priority", title: Words.quality.priority,
                       spoken: [Words.quality.priority, text].joined(separator: ", "),
                       style: .slider(slider), isEnabled: isEnabled, perform: {})
    }

    private func scaleRow(_ status: QualityStatus, isEnabled: Bool) -> MenuRow {
        let native = status.nativeWidth.flatMap { width in status.nativeHeight.map { (width: width, height: $0) } }
        let bounds = scaleBounds ?? ScaleSlider.bounds(native: native, fitPermille: status.fitPermille)
        let percent = ScaleSlider.snapped(Double(status.requested.scalePermille) / 10, within: bounds)
        let text = qualityPercent(percent: UInt32(percent))
        let slider = SliderRow(
            value: Double(percent), range: Double(bounds.lowerBound)...Double(bounds.upperBound),
            step: Double(ScaleSlider.step), valueText: text, ends: nil,
            set: { value in
                let stop = ScaleSlider.snapped(value, within: bounds)
                self.update { $0.scalePermille = UInt16(stop * 10) }
            })
        return MenuRow(id: "scale", title: Words.quality.resolution, spoken: Words.quality.resolution + ", " + text,
                       style: .slider(slider), isEnabled: isEnabled, perform: {})
    }

    private func fpsRow(_ settings: QualitySettings, isEnabled: Bool) -> MenuRow {
        let options = Self.options([0, 15, 30, 60, 120], including: Int(settings.maxFps)) {
            $0 == 0 ? Words.quality.noLimit : qualityFps(fps: UInt32($0))
        }
        return choiceRow("fps", Words.quality.frameRate, options, selected: Int(settings.maxFps), isEnabled: isEnabled) {
            tag in self.update { $0.maxFps = UInt8(clamping: tag) }
        }
    }

    private func bitrateRow(_ settings: QualitySettings, isEnabled: Bool) -> MenuRow {
        let options = Self.options([0, 1000, 2000, 4000, 8000, 16000], including: Int(settings.maxBitrateKbps)) {
            $0 == 0 ? Words.quality.noLimit : qualityMbps(kbps: UInt32($0))
        }
        return choiceRow("bitrate", Words.quality.bitrate, options, selected: Int(settings.maxBitrateKbps), isEnabled: isEnabled) {
            tag in self.update { $0.maxBitrateKbps = UInt32(clamping: tag) }
        }
    }

    private func filterRow(_ settings: QualitySettings) -> MenuRow {
        let words = Words.quality
        let filters: [QualityFilter] = [.auto, .bilinear, .sharp]
        let options = zip(filters.indices, [words.filterAuto, words.filterBilinear, words.filterSharp])
            .map { ChoiceOption(tag: $0, title: $1) }
        let selected = filters.firstIndex(of: settings.filter) ?? 0
        return choiceRow("filter", Words.quality.filter, options, selected: selected, isEnabled: true) { tag in
            guard filters.indices.contains(tag) else { return }
            self.update { $0.filter = filters[tag] }
        }
    }

    private func reduceSoundRow(_ settings: QualitySettings, isEnabled: Bool) -> MenuRow {
        let title = Words.quality.reduceSound
        let isOn = settings.reduceAudio
        return MenuRow(id: "reduce-sound", title: title, spoken: title + ", " + (isOn ? Words.quality.on : Words.quality.off),
                       style: .toggle(isOn), isEnabled: isEnabled, perform: { self.update { $0.reduceAudio = !isOn } })
    }

    private func choiceRow(_ id: String, _ title: String, _ options: [ChoiceOption], selected: Int, isEnabled: Bool,
                           set: @escaping (Int) -> Void) -> MenuRow {
        let current = options.first { $0.tag == selected }?.title ?? ""
        return MenuRow(id: id, title: title, spoken: title + ", " + current,
                       style: .choice(ChoiceRow(options: options, selected: selected, set: set)),
                       isEnabled: isEnabled, perform: {})
    }

    private static func options(_ standard: [Int], including current: Int, title: (Int) -> String) -> [ChoiceOption] {
        Set(standard + [current]).sorted().map { ChoiceOption(tag: $0, title: title($0)) }
    }
}

extension SessionModel {

    var qualitySections: [MenuSection] {
        var sections: [MenuSection] = []
        if let status = quality {
            sections += QualityControls(status: status, isEnabled: status.availability != .hostUnsupported,
                                        hasSound: isSoundSettled, includesFilter: true) { [weak self] change in
                self?.ask(change)
            }.sections
        }
        if !isAppStream {
            let modes = ScaleMode.allCases
            let options = modes.enumerated().map { ChoiceOption(tag: $0.offset, title: $0.element.label) }
            let selected = modes.firstIndex(of: scaleMode) ?? 0
            let row = MenuRow(
                id: "scale-mode",
                title: "View scale",
                spoken: "View scale, " + scaleMode.label,
                style: .choice(ChoiceRow(options: options, selected: selected) { [weak actions] tag in
                    guard modes.indices.contains(tag) else { return }
                    actions?.setScaleMode(modes[tag])
                }),
                isEnabled: true,
                perform: {}
            )
            sections.append(MenuSection(id: "scale-mode", heading: nil, note: nil, rows: [row]))
        }
        sections.append(MenuSection(id: "statistics", heading: nil, note: nil, rows: [
            toggle("statistics", .showStatistics, isOn: isShowingStatistics) { [weak actions] on in
                actions?.setStatistics(on)
            },
        ]))
        return sections
    }

    private func ask(_ change: (inout QualitySettings) -> Void) {
        guard var settings = quality?.requested else { return }
        change(&settings)
        actions?.setQuality(settings)
    }

    // MARK: The notice

    /// The toast for a notice the core raised: its sentence, its one action, and "Don't show
    /// again for this host". Either of the first two opens the quality popover, and "Switch to
    /// Auto" asks the core for auto first. None for a condition that has no sentence.
    func noticeToast(for notice: QualityNotice) -> (message: String, actions: [ToastAction])? {
        guard let message = noticeSentence(reason: notice.reason) else { return nil }
        let main: ToastAction
        switch notice.action {
        case .switchToAuto:
            main = ToastAction(title: Words.quality.switchToAuto) { [weak self] in
                self?.ask { $0.mode = .auto }
                self?.setPopover(.quality)
            }
        case .openQualitySettings:
            main = ToastAction(title: Words.quality.openQualitySettings) { [weak self] in self?.setPopover(.quality) }
        }
        let silence = ToastAction(title: Words.quality.dontShowAgainForThisHost) { [weak self] in
            self?.actions?.dismissNotice(.host)
        }
        return (message, [main, silence])
    }
}
