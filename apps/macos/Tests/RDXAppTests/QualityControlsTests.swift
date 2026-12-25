import AppKit
import XCTest
import RDXCore
@testable import RDXApp

/// What the pill's quality popover offers and does, how the core's notice becomes a toast,
/// and how the statistics panel keeps to the window. The core decides everything else (the
/// ranges, the sending, the notice's timing); here the shell is held to asking for exactly
/// what was chosen and to disabling what the host cannot take. No session starts, so nothing
/// reads or writes the viewer's quality file.
@MainActor
final class QualityControlsTests: XCTestCase {
    private let balanced = QualitySettings(
        mode: .auto, scalePermille: 1000, priority: 2, maxFps: 0, maxBitrateKbps: 0,
        reduceAudio: true, filter: .auto)

    private func status(
        _ requested: QualitySettings? = nil, availability: QualityAvailability = .available,
        fitPermille: UInt16? = 1000, soundPoint: SoundPoint? = nil
    ) -> QualityStatus {
        QualityStatus(
            availability: availability, pending: false, requested: requested ?? balanced,
            nativeWidth: 3456, nativeHeight: 2234, captureWidth: nil, captureHeight: nil,
            fitPermille: fitPermille, fpsCap: nil, maxQp: nil, targetBitrateKbps: nil, ceilingKbps: nil,
            clamped: QualityClamped(size: false, fps: false, bitrate: false), condition: nil,
            lastChange: nil, lastReason: nil, lastChangeAgeMs: nil,
            live: QualityLive(size: false, maxQp: false, fps: false), soundPoint: soundPoint)
    }

    /// A session whose host settled `audio` unless `hasSound` says otherwise: the sound
    /// row is there only then.
    private func model(_ status: QualityStatus?, hasSound: Bool = true) -> (SessionModel, ChromeActionsRecorder) {
        let model = SessionModel()
        let recorder = ChromeActionsRecorder()
        model.actions = recorder
        model.quality = status
        model.features = hasSound ? ["input", "audio"] : ["input"]
        return (model, recorder)
    }

    private func rows(_ model: SessionModel) -> [String: MenuRow] {
        Dictionary(uniqueKeysWithValues: model.sections(for: .quality).flatMap(\.rows).map { ($0.id, $0) })
    }

    // MARK: Controls

    func testTowardAHostWithoutQualityEveryControlButTheFilterIsDisabledAndTheSectionSaysWhy() {
        let (model, _) = model(status(availability: .hostUnsupported))
        let all = rows(model)
        for id in ["mode-auto", "mode-manual", "preset-sharp-text", "preset-smooth-motion", "preset-low-bandwidth",
                   "priority", "scale", "fps", "bitrate", "reduce-sound"] {
            XCTAssertEqual(all[id]?.isEnabled, false, id)
        }
        XCTAssertEqual(all["filter"]?.isEnabled, true, "the filter applies in the viewer, whatever the host is")
        XCTAssertEqual(all["statistics"]?.isEnabled, true)
        XCTAssertEqual(model.sections(for: .quality).first?.note, qualityWords().hostUnsupported)

        for availability in [QualityAvailability.available, .unknown] {
            let (open, _) = self.model(status(availability: availability))
            XCTAssertTrue(rows(open).values.allSatisfy(\.isEnabled), "\(availability)")
            XCTAssertNotEqual(open.sections(for: .quality).first?.note, qualityWords().hostUnsupported)
        }
    }

    func testBeforeTheSessionHasAStatusThePopoverOffersOnlyTheStatistics() {
        let (model, _) = model(nil)
        XCTAssertEqual(Set(rows(model).keys), ["statistics"])
    }

    func testChoosingAModeAsksForThatModeAndKeepsEverythingElse() throws {
        var asked = balanced
        asked.priority = 4
        asked.maxFps = 30
        asked.filter = .sharp
        let (model, recorder) = model(status(asked))
        guard case .radio(let isAuto)? = rows(model)["mode-auto"]?.style,
              case .radio(let isManual)? = rows(model)["mode-manual"]?.style else { return XCTFail("two modes") }
        XCTAssertTrue(isAuto)
        XCTAssertFalse(isManual)

        try XCTUnwrap(rows(model)["mode-manual"]).perform()
        var expected = asked
        expected.mode = .manual
        XCTAssertEqual(recorder.asked, [expected])
    }

    func testAPresetAsksForTheCoresPresetAndKeepsTheViewersFilter() throws {
        var current = balanced
        current.filter = .bilinear
        let (model, recorder) = model(status(current))
        try XCTUnwrap(rows(model)["preset-low-bandwidth"]).perform()
        var expected = qualityPreset(preset: .lowBandwidth)
        expected.filter = .bilinear
        XCTAssertEqual(recorder.asked, [expected])
        XCTAssertEqual(expected.mode, .manual, "a preset is a manual setting")
    }

    func testTheSlidersAskForTheStopsTheyAreMovedTo() throws {
        let (model, recorder) = model(status())
        guard case .slider(let priority)? = rows(model)["priority"]?.style,
              case .slider(let scale)? = rows(model)["scale"]?.style else { return XCTFail("two sliders") }
        XCTAssertEqual(priority.range, 0...4)
        XCTAssertEqual(priority.value, 2)
        XCTAssertEqual(scale.value, 100, "percent of the host's native long edge")

        priority.set(4)
        scale.set(62.4)
        var first = balanced
        first.priority = 4
        var second = balanced
        second.scalePermille = 600
        XCTAssertEqual(recorder.asked, [first, second], "the scale snaps to 5 %")
    }

    func testEveryPrioritySliderStopShowsItsOwnWord() {
        let words = qualityWords()
        for (priority, text) in [(0, words.priorityPerformance), (1, words.priorityLeaningPerformance),
                                 (2, words.priorityBalanced), (3, words.priorityLeaningQuality),
                                 (4, words.priorityQuality)] {
            var settings = balanced
            settings.priority = UInt8(priority)
            let (model, _) = self.model(status(settings))
            guard case .slider(let slider)? = rows(model)["priority"]?.style else { return XCTFail("a slider") }
            XCTAssertEqual(slider.valueText, text)
        }
    }

    func testTheScaleSliderRunsFromTheHostsFloorToTheWindowFit() {
        let native = (width: UInt32(3456), height: UInt32(2234))
        XCTAssertEqual(ScaleSlider.bounds(native: native, fitPermille: 1000), 30...100,
                       "960 of 3456 pixels is 27.8 %, rounded up to a stop")
        XCTAssertEqual(ScaleSlider.bounds(native: native, fitPermille: 523), 30...50,
                       "a window that shows half the picture cannot use more")
        XCTAssertEqual(ScaleSlider.bounds(native: native, fitPermille: 120), 30...30,
                       "the floor holds whatever the window")
        XCTAssertEqual(ScaleSlider.bounds(native: nil, fitPermille: nil), 10...100)
        XCTAssertEqual(ScaleSlider.bounds(native: (width: 800, height: 600), fitPermille: 1000), 100...100,
                       "a display under the floor has nothing to scale")
    }

    func testALimitOutsideTheStandardChoicesIsStillOfferedAndSelected() throws {
        var odd = balanced
        odd.maxFps = 45
        odd.maxBitrateKbps = 2500
        let (model, recorder) = model(status(odd))
        guard case .choice(let fps)? = rows(model)["fps"]?.style,
              case .choice(let bitrate)? = rows(model)["bitrate"]?.style else { return XCTFail("two choices") }
        XCTAssertEqual(fps.selected, 45)
        XCTAssertTrue(fps.options.contains { $0.tag == 0 }, "no limit is a choice")
        XCTAssertEqual(fps.options.map(\.tag), fps.options.map(\.tag).sorted())
        XCTAssertEqual(bitrate.selected, 2500)

        fps.set(60)
        bitrate.set(0)
        var first = odd
        first.maxFps = 60
        var second = odd
        second.maxBitrateKbps = 0
        XCTAssertEqual(recorder.asked, [first, second])
    }

    func testTheFilterIsAskedForByItsStopAndSoundReductionByItsRow() throws {
        let (model, recorder) = model(status(soundPoint: .reduced))
        guard case .choice(let filter)? = rows(model)["filter"]?.style else { return XCTFail("a filter choice") }
        XCTAssertEqual(filter.options.map(\.title),
                       [qualityWords().filterAuto, qualityWords().filterBilinear, qualityWords().filterSharp])
        filter.set(2)
        try XCTUnwrap(rows(model)["reduce-sound"]).perform()
        var sharp = balanced
        sharp.filter = .sharp
        var quiet = balanced
        quiet.reduceAudio = false
        XCTAssertEqual(recorder.asked, [sharp, quiet])
        XCTAssertEqual(rows(model)["reduce-sound"]?.title, qualityWords().reduceSound)
        XCTAssertTrue(model.sections(for: .quality).contains { $0.note == qualityWords().soundReduced },
                      "beside the sound control while the host has reduced sound")
    }

    /// There is no sound to reduce before a host settles `audio` (decision b; the Windows
    /// shell's rule): the row and its note are not offered, and the rest are.
    func testSoundReductionIsOfferedOnlyOnceTheHostSettledAudio() {
        let (silent, _) = model(status(soundPoint: .reduced), hasSound: false)
        XCTAssertNil(rows(silent)["reduce-sound"])
        XCTAssertFalse(silent.sections(for: .quality).contains { $0.note == qualityWords().soundReduced })
        XCTAssertNotNil(rows(silent)["filter"])
        let (sounding, _) = model(status(soundPoint: .reduced))
        XCTAssertNotNil(rows(sounding)["reduce-sound"])
    }

    // MARK: The notice

    func testANoticeIsShownWithItsSentenceItsActionAndAWayToSilenceItForTheHost() throws {
        let (model, recorder) = model(status())
        let notice = QualityNotice(reason: .bandwidthLimited, action: .openQualitySettings)
        let toast = try XCTUnwrap(model.noticeToast(for: notice))
        XCTAssertEqual(toast.message, noticeSentence(reason: .bandwidthLimited))
        XCTAssertEqual(toast.actions.map(\.title),
                       [qualityWords().openQualitySettings, qualityWords().dontShowAgainForThisHost])

        toast.actions[0].perform()
        XCTAssertEqual(recorder.popovers, [.quality], "opening the settings opens the quality popover")
        XCTAssertEqual(recorder.dismissed, [])
        toast.actions[1].perform()
        XCTAssertEqual(recorder.dismissed, [.host])
        XCTAssertEqual(recorder.popovers, [.quality], "silencing a host opens nothing")
    }

    func testSwitchToAutoChangesTheModeAloneAndThenOpensTheSettings() throws {
        var manual = balanced
        manual.mode = .manual
        manual.scalePermille = 700
        manual.maxFps = 30
        manual.reduceAudio = false
        let (model, recorder) = model(status(manual))
        let toast = try XCTUnwrap(model.noticeToast(for: QualityNotice(reason: .hostBusy, action: .switchToAuto)))
        XCTAssertEqual(toast.actions.first?.title, qualityWords().switchToAuto)
        toast.actions[0].perform()
        var expected = manual
        expected.mode = .auto
        XCTAssertEqual(recorder.asked, [expected])
        XCTAssertEqual(recorder.popovers, [.quality])
    }

    func testAConditionThatHasNoSentenceRaisesNoToast() {
        let (model, _) = model(status())
        for reason in [QualityCondition.good, .metered, .other(200)] {
            XCTAssertNil(model.noticeToast(for: QualityNotice(reason: reason, action: .openQualitySettings)))
        }
    }

    // MARK: The statistics panel

    private func stats(rttUs: UInt32? = nil, hostFpsCap: UInt32? = nil, codec: VideoCodec? = nil) -> SessionStats {
        SessionStats(
            codec: codec, rttUs: rttUs, rttMinUs: nil, bitrateReceivedBps: nil, framesReceivedPerSecond: nil,
            framesPresentedPerSecond: nil, receiveToDecodeUs: nil, receiveToPresentUs: nil, lossEvents: 0,
            framesRecovered: 0, framesDropped: 0, encodedWidth: nil, encodedHeight: nil, datagramSize: nil,
            selectedPath: nil, tailscalePath: nil, lossFraction: nil, framesDecodedNotPresented: nil,
            hostTargetBitrateBps: nil, hostCaptureRate: nil, hostCaptureWidth: nil, hostCaptureHeight: nil,
            hostFpsCap: hostFpsCap, hostMaxQp: nil, pictureDelayUs: nil, pictureDelayClockErrorUs: nil,
            qualityCondition: nil, qualityLastChange: nil, qualityLastReason: nil, qualityLastChangeAgeMs: nil)
    }

    func testRowsTheCoreHasNoNumberForAreLeftOutSoThePanelFitsASmallWindow() {
        let model = SessionModel()
        XCTAssertEqual(model.statRows.count, 0)
        model.stats = stats()
        let bare = model.statRows.count
        XCTAssertFalse(model.statRows.contains { $0.value == Words.all.statUnknown })
        XCTAssertLessThan(bare, statRows(stats: stats()).count, "the rows without a number are not in the panel")

        model.stats = stats(rttUs: 4260, hostFpsCap: 60)
        let known = model.statRows
        XCTAssertEqual(known.map(\.value).filter { $0 == Words.all.statUnknown }, [])
        XCTAssertTrue(known.contains { $0.value.contains("60") }, "the host's frame-rate cap shows once it is reported")
        XCTAssertEqual(known.count, bare + 2, "the round trip and the frame-rate cap each add their row")
    }

    func testThePanelNeverReachesPastTheWindowsBottomEdge() {
        let bounds = NSRect(x: 0, y: 0, width: 480, height: 320)
        let pill = NSRect(x: 100, y: 16, width: 280, height: 36)
        let tall = ChromeLayout.statsFrame(bounds: bounds, pill: pill, size: NSSize(width: 260, height: 400))
        XCTAssertEqual(tall, NSRect(x: 204, y: 60, width: 260, height: 244), "scrolls inside the room that is left")
        let short = ChromeLayout.statsFrame(bounds: bounds, pill: pill, size: NSSize(width: 260, height: 120))
        XCTAssertEqual(short.height, 120)
    }

    func testALongPopoverStopsAtTheRoomTheScreenLeavesUnderThePill() {
        XCTAssertEqual(ChromeLayout.popoverMaxHeight(visibleHeight: 800), 722)
        XCTAssertEqual(ChromeLayout.popoverMaxHeight(visibleHeight: 200), 160)
        XCTAssertLessThan(ChromeLayout.popoverMaxHeight(visibleHeight: 900), 900)
    }

    func testTheToastStaysInsideTheWindowWhereverThePillStands() {
        let bounds = NSRect(x: 0, y: 0, width: 480, height: 320)
        let size = NSSize(width: 440, height: 40)
        let left = ChromeLayout.toastFrame(bounds: bounds, pill: NSRect(x: 8, y: 16, width: 120, height: 36), size: size)
        XCTAssertEqual(left.minX, 16)
        let right = ChromeLayout.toastFrame(bounds: bounds, pill: NSRect(x: 352, y: 16, width: 120, height: 36), size: size)
        XCTAssertEqual(right.maxX, 464)
        let wide = ChromeLayout.toastFrame(bounds: bounds, pill: NSRect(x: 180, y: 16, width: 120, height: 36),
                                           size: NSSize(width: 900, height: 40))
        XCTAssertEqual(wide.width, 448, "never wider than the window less its margins")
        XCTAssertEqual(wide.minY, 60, "eight points under the pill")
    }
}
