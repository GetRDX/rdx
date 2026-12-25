import AppKit
import QuartzCore
import RDXCore

/// Where one guest session reports. The core calls on threads of its own, one call at a time,
/// and each call only hands off to the main queue and returns. The newest picture waits in one
/// place: a slow main queue skips the pictures it missed, as the core does for the shell.
final class GuestEventsBridge: GuestEvents, @unchecked Sendable {
    @MainActor weak var window: GuestWindow?
    private let lock = NSLock()
    private var newest: CGImage?
    private var pictureGeneration: UInt64 = 0

    func onGuestState(state: GuestState) {
        let picture = lock.withLock {
            pictureGeneration &+= 1
            defer { newest = nil }
            return newest
        }
        DispatchQueue.main.async { [self] in
            if let picture { window?.received(picture: picture) }
            window?.received(state)
        }
    }

    func onGuestQuality(status: QualityStatus) {
        DispatchQueue.main.async { [weak self] in self?.window?.received(quality: status) }
    }

    func onGuestPicture(picture: GuestPicture) {
        guard let image = GuestImage.make(picture) else { return }
        lock.lock()
        let isIdle = newest == nil
        newest = image
        let generation = pictureGeneration
        lock.unlock()
        guard isIdle else { return }
        DispatchQueue.main.async { [weak self] in
            guard let self, let image = self.takeNewest(generation: generation) else { return }
            self.window?.received(picture: image)
        }
    }

    private func takeNewest(generation: UInt64) -> CGImage? {
        lock.lock()
        defer { lock.unlock() }
        guard generation == pictureGeneration else { return nil }
        let image = newest
        newest = nil
        return image
    }
}

/// A guest link's window: the host's screen as pictures, or as HEVC or H.264 through the
/// presenter where this Mac has one, the host's sound with a Mute button in the title bar where
/// the host shares it, the pointer sent back, and the session's end said in the window. It is a
/// window of its own, with none of an owner's session machinery: no pill or keyboard.
/// Closing it ends the session.
@MainActor
final class GuestWindow: NSWindow, NSWindowDelegate {
    /// The host's name the link was opened for.
    let host: String
    private let pictureView = GuestPictureView()
    private let sound = GuestSound()
    private let mic: GuestMic
    private let quality = GuestQuality()
    private var session: GuestSession?
    private var isClosed = false
    private var life = GuestWindowLife()
    /// How long closing waits for the core to report the session's end: the host is told
    /// goodbye first, and a held button let go.
    private static let closeBound: TimeInterval = 5
    /// Where the next window opens, so that several do not lie exactly over one another.
    private static var cascade = NSPoint.zero
    /// Told when the session ends, which leaves the window open with the reason.
    var isRunningChanged: ((Bool) -> Void)?
    /// Told once, when closing begins: the person closed the window, or the app quits. The
    /// window stays until the session reports its end.
    var didRequestClose: (() -> Void)?
    /// Told once, as the window closes.
    var didFinish: (() -> Void)?

    init(host: String) {
        self.host = host
        self.mic = GuestMic(host: host, sound: sound)
        super.init(contentRect: NSRect(x: 0, y: 0, width: 960, height: 600),
                   styleMask: [.titled, .closable, .miniaturizable, .resizable], backing: .buffered, defer: false)
        title = windowTitle(name: host)
        contentMinSize = NSSize(width: 320, height: 200)
        isReleasedWhenClosed = false
        delegate = self
        pictureView.configure(host: host)
        pictureView.setAccessibilityLabel(remoteDesktopOf(name: host))
        pictureView.onPointer = { [weak self] send in
            self?.session?.pointer(x: send.pixel.x, y: send.pixel.y, down: send.down)
        }
        pictureView.onClose = { [weak self] in
            self?.requestClose()
        }
        contentView = pictureView
        sound.place(in: self)
        mic.place(in: self)
        quality.place(in: self)
        center()
        Self.cascade = cascadeTopLeft(from: Self.cascade)
    }

    /// Opens `link` in this window. It returns at once and the session reports through the
    /// window; a link the core refuses throws, with nothing sent anywhere.
    ///
    /// The presenter is made first and attached as soon as the session is open, well before
    /// the host can offer its video codecs, of which the session chooses only those the attached
    /// presenter decodes. Without one the session stays on JPEG. The sound is asked for as soon
    /// as the session is open too, so that the session listens as soon as the host offers it.
    func start(link: String) throws {
        let bridge = GuestEventsBridge()
        bridge.window = self
        let video = GuestVideo(view: pictureView.videoHost)
        do {
            session = try GuestSession.open(link: link, events: bridge)
        } catch {
            video?.close()
            throw error
        }
        if let session {
            sound.listen(to: session)
            mic.connect(to: session)
            quality.connect(to: session)
        }
        guard let video, let session, video.attach(to: session) else {
            video?.close()
            return
        }
        pictureView.present(video)
    }

    func show() {
        makeKeyAndOrderFront(nil)
    }

    /// Closing the window, or Quit, disconnects the session and leaves the window up until the
    /// session reports its end (or the bound passes): the core lets go of a held button and
    /// says goodbye to the host first, and the app must not end before that.
    func requestClose() {
        if windowShouldClose(self) { close() }
    }

    func windowShouldClose(_ sender: NSWindow) -> Bool {
        switch life.closeRequested() {
        case .closeNow:
            return true
        case .wait:
            return false
        case .disconnectAndWait:
            pictureView.onPointer = nil
            mic.stop()
            quality.stop()
            didRequestClose?()
            session?.disconnect()
            DispatchQueue.main.asyncAfter(deadline: .now() + Self.closeBound) { [weak self] in
                guard let self, self.life.givenUpWaiting() else { return }
                self.close()
            }
            return false
        }
    }

    func windowWillClose(_ notification: Notification) {
        guard !isClosed else { return }
        isClosed = true
        session?.disconnect()
        sound.stop()
        mic.end()
        quality.stop()
        session = nil
        pictureView.onPointer = nil
        pictureView.closeVideo()
        // After the close: the owner of this window lets go of it in the callback.
        DispatchQueue.main.async { [weak self] in self?.didFinish?() }
    }

    // MARK: From the session

    func received(_ state: GuestState) {
        // The end is let through while closing: it is what the close waits for.
        guard !isClosed else { return }
        switch state {
        case .reconnecting:
            sound.stop()
            mic.stop()
            pictureView.closeVideo()
            pictureView.showEnd(guestReconnectingSentence(), actionTitle: Words.all.cancel)
            announce(guestReconnectingSentence())
        case .connecting:
            sound.prepare()
            if let session { pictureView.connect(to: session) }
        case .connected:
            break
        case .showing:
            pictureView.showing()
        case .ended(_, let sentence):
            sound.stop()
            mic.end()
            quality.stop()
            session = nil
            isRunningChanged?(false)
            if life.ended() {
                close()
            } else {
                pictureView.showEnd(sentence)
                announce(sentence)
            }
        }
    }

    func received(quality status: QualityStatus) {
        guard !isClosed else { return }
        quality.received(status)
    }

    func received(picture: CGImage) {
        guard !isClosed else { return }
        pictureView.show(picture)
    }

    private func announce(_ text: String) {
        guard !text.isEmpty else { return }
        NSAccessibility.post(element: pictureView, notification: .announcementRequested, userInfo: [
            .announcement: text, .priority: NSAccessibilityPriorityLevel.high.rawValue,
        ])
    }
}

/// A view that takes no click: the picture view under it does.
private final class GuestLayerView: NSView {
    override func hitTest(_ point: NSPoint) -> NSView? { nil }
}

/// The host's latest picture, drawn as large as the view holds with its shape kept (bars
/// above and below, or beside), and the primary button's pointer sent in the picture's pixels.
/// A JPEG picture is drawn in a layer of its own; video is drawn by the presenter in
/// `videoHost`, above it, while the session presents video.
@MainActor
final class GuestPictureView: NSView {
    /// Told where the pointer is, in the picture's pixels, and whether its button is down.
    var onPointer: ((GuestPointerSend) -> Void)?
    /// Told when the guest clicks Cancel or Close on the connecting/end overlay card.
    var onClose: (() -> Void)?
    /// The view the presenter's layer goes into: above the JPEG picture, below the spinner and
    /// the end of the session.
    let videoHost: NSView = GuestLayerView()
    private let imageView = GuestLayerView()
    private let imageLayer = CALayer()
    private let spinner = NSProgressIndicator()
    private var progressCard: NSView?
    private var video: GuestVideo?
    /// The size of the picture shown last, a JPEG picture's or the video's, in which the
    /// pointer is read.
    private var pixels: (width: Int, height: Int)?
    private var imagePixels: (width: Int, height: Int)?
    private var videoPixels: (width: Int, height: Int)?
    private var gesture = GuestPointerGesture()
    private var tracking: NSTrackingArea?
    private var endCard: NSView?

    override var acceptsFirstResponder: Bool { true }
    /// The window moves only by its title bar: a press in the picture is the guest's.
    override var mouseDownCanMoveWindow: Bool { false }

    /// Sets the view up. Called once, by the window that owns it.
    func configure(host: String) {
        wantsLayer = true
        appearance = NSAppearance(named: .darkAqua)
        layer?.backgroundColor = NSColor.black.cgColor
        imageLayer.contentsGravity = .resize
        imageLayer.magnificationFilter = .linear
        imageLayer.minificationFilter = .trilinear
        for view in [imageView, videoHost] {
            view.frame = bounds
            view.autoresizingMask = [.width, .height]
            addSubview(view)
        }
        imageView.wantsLayer = true
        imageView.layer?.addSublayer(imageLayer)
        spinner.style = .spinning
        spinner.isIndeterminate = true
        spinner.isDisplayedWhenStopped = false
        spinner.translatesAutoresizingMaskIntoConstraints = false

        let card = makeOverlayCard()
        let connectingText = cardTitle(state: .connecting, deviceName: host) ?? ""
        let label = NSTextField(labelWithString: connectingText)
        label.alignment = .center
        label.font = .systemFont(ofSize: 13, weight: .medium)
        label.translatesAutoresizingMaskIntoConstraints = false

        let cancel = NSButton(title: Words.all.cancel, target: self, action: #selector(closePressed))
        cancel.bezelStyle = .rounded
        cancel.translatesAutoresizingMaskIntoConstraints = false

        let stack = NSStackView(views: [spinner, label, cancel])
        stack.orientation = .vertical
        stack.alignment = .centerX
        stack.spacing = 10
        stack.translatesAutoresizingMaskIntoConstraints = false
        card.addSubview(stack)
        addSubview(card)
        progressCard = card
        NSLayoutConstraint.activate([
            stack.leadingAnchor.constraint(equalTo: card.leadingAnchor, constant: 24),
            stack.trailingAnchor.constraint(equalTo: card.trailingAnchor, constant: -24),
            stack.topAnchor.constraint(equalTo: card.topAnchor, constant: 18),
            stack.bottomAnchor.constraint(equalTo: card.bottomAnchor, constant: -18),
            card.centerXAnchor.constraint(equalTo: centerXAnchor),
            card.centerYAnchor.constraint(equalTo: centerYAnchor),
            card.widthAnchor.constraint(greaterThanOrEqualToConstant: 200),
        ])
        spinner.startAnimation(nil)
    }

    @objc private func closePressed() {
        onClose?()
    }

    private func makeOverlayCard() -> NSVisualEffectView {
        let card = NSVisualEffectView()
        card.material = .hudWindow
        card.blendingMode = .withinWindow
        card.state = .active
        card.wantsLayer = true
        card.layer?.cornerRadius = 12
        card.layer?.masksToBounds = true
        card.translatesAutoresizingMaskIntoConstraints = false
        return card
    }

    private var pictureLayout: GuestPictureLayout? { layout(of: pixels) }

    private func layout(of size: (width: Int, height: Int)?) -> GuestPictureLayout? {
        size.map { GuestPictureLayout(width: $0.width, height: $0.height, view: bounds.size) }
    }

    func show(_ image: CGImage) {
        imagePixels = (image.width, image.height)
        pixels = imagePixels
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        imageLayer.contents = image
        placePicture()
        CATransaction.commit()
    }

    /// Shows the session's video through `video`, which this view lays out from now on.
    func present(_ video: GuestVideo) {
        self.video = video
        video.onSize = { [weak self] width, height in self?.videoSized(width: width, height: height) }
        placePicture()
    }

    /// The presenter decoded the first picture of an attempt, or one of another size: the video
    /// is shown now, and the pointer is read in its pixels.
    private func videoSized(width: Int, height: Int) {
        videoPixels = (width, height)
        pixels = videoPixels
        placePicture()
    }

    func connect(to session: GuestSession) {
        guard video == nil, let video = GuestVideo(view: videoHost) else { return }
        guard video.attach(to: session) else {
            video.close()
            return
        }
        present(video)
    }

    func showing() {
        hideProgress()
        endCard?.removeFromSuperview()
        endCard = nil
    }

    func closeVideo() {
        video?.close()
        video = nil
    }

    func hideProgress() {
        spinner.stopAnimation(nil)
        progressCard?.removeFromSuperview()
        progressCard = nil
    }

    /// Says why the session ended, over the last picture.
    func showEnd(_ sentence: String, actionTitle: String = Words.all.close) {
        hideProgress()
        endCard?.removeFromSuperview()
        let label = NSTextField(wrappingLabelWithString: sentence)
        label.alignment = .center
        label.font = .systemFont(ofSize: 13)
        label.isSelectable = false
        label.translatesAutoresizingMaskIntoConstraints = false

        let button = NSButton(title: actionTitle, target: self, action: #selector(closePressed))
        button.bezelStyle = .rounded
        button.keyEquivalent = "\r"
        button.translatesAutoresizingMaskIntoConstraints = false

        let stack = NSStackView(views: [label, button])
        stack.orientation = .vertical
        stack.alignment = .centerX
        stack.spacing = 12
        stack.translatesAutoresizingMaskIntoConstraints = false

        let card = makeOverlayCard()
        card.addSubview(stack)
        addSubview(card)
        endCard = card
        NSLayoutConstraint.activate([
            stack.leadingAnchor.constraint(equalTo: card.leadingAnchor, constant: 20),
            stack.trailingAnchor.constraint(equalTo: card.trailingAnchor, constant: -20),
            stack.topAnchor.constraint(equalTo: card.topAnchor, constant: 16),
            stack.bottomAnchor.constraint(equalTo: card.bottomAnchor, constant: -16),
            card.centerXAnchor.constraint(equalTo: centerXAnchor),
            card.centerYAnchor.constraint(equalTo: centerYAnchor),
            card.widthAnchor.constraint(lessThanOrEqualToConstant: 420),
            card.leadingAnchor.constraint(greaterThanOrEqualTo: leadingAnchor, constant: 16),
            card.trailingAnchor.constraint(lessThanOrEqualTo: trailingAnchor, constant: -16),
        ])
    }

    override func layout() {
        super.layout()
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        placePicture()
        CATransaction.commit()
    }

    private func placePicture() {
        if let image = layout(of: imagePixels) {
            imageLayer.frame = image.rect
        }
        // Before the presenter said a size the video is placed as the JPEG picture is, or over
        // the whole view: a frame it draws then is placed again once its size is known.
        let videoRect = layout(of: videoPixels ?? imagePixels)?.rect ?? videoHost.bounds
        video?.place(videoRect, in: videoHost)
    }

    // MARK: Pointer

    override func updateTrackingAreas() {
        if let tracking { removeTrackingArea(tracking) }
        let area = NSTrackingArea(rect: .zero, options: [.inVisibleRect, .activeInKeyWindow, .mouseMoved],
                                  owner: self, userInfo: nil)
        tracking = area
        addTrackingArea(area)
        super.updateTrackingAreas()
    }

    override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }

    /// The place of `event` measured from the view's top left, which is the picture's.
    private func place(_ event: NSEvent) -> CGPoint {
        let point = convert(event.locationInWindow, from: nil)
        return CGPoint(x: point.x, y: bounds.height - point.y)
    }

    override func mouseMoved(with event: NSEvent) {
        guard let pictureLayout else { return }
        emit(gesture.moved(to: place(event), in: pictureLayout))
    }

    override func mouseDragged(with event: NSEvent) {
        mouseMoved(with: event)
    }

    override func mouseDown(with event: NSEvent) {
        guard let pictureLayout else { return }
        emit(gesture.pressed(at: place(event), in: pictureLayout))
    }

    override func mouseUp(with event: NSEvent) {
        guard let pictureLayout else { return }
        emit(gesture.released(at: place(event), in: pictureLayout))
    }

    private func emit(_ sent: GuestPointerSend?) {
        if let sent { onPointer?(sent) }
    }
}
