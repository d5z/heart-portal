import AppKit
import CoreImage
import ScreenCaptureKit

// ScreenCaptureKit shares a connection across captures. Keep the stream in the
// same process as snapshots, but off the tool's stdin/stdout and action queue.
@available(macOS 13, *)
final class WindowPreview: NSObject, SCStreamDelegate, SCStreamOutput {
    private struct Command: Decodable {
        let id: Int
        let pid: pid_t?
        let windowId: CGWindowID?
        let reveal: Bool?
    }

    private let id: Int
    private let pid: pid_t
    private let windowId: CGWindowID
    private let pipe: FileHandle
    private let context = CIContext()
    private var task: Task<Void, Never>?
    // All mutable session state and frame delivery belong to queue. The next
    // request must also wait for teardown after a separate stop command.
    private static var captureTail: Task<Void, Never>?
    private var activeStream: SCStream?
    private var interrupted: Failure?
    private var phase = Phase.starting
    private var pointerSequence = 0
    @MainActor private var marker: ActionPointerPanel?
    private static var current: WindowPreview?
    private static let queue = DispatchQueue(label: "town.beings.portal-computer.preview")

    private init(_ id: Int, _ pid: pid_t, _ windowId: CGWindowID, _ pipe: FileHandle) {
        self.id = id
        self.pid = pid
        self.windowId = windowId
        self.pipe = pipe
    }

    static func listen() {
        // Only the desktop driver supplies a duplex local socket. Check it
        // before AppKit opens other descriptors on status-only invocations.
        let fd: Int32 = 3
        var address = sockaddr()
        var size = socklen_t(MemoryLayout.size(ofValue: address))
        guard getpeername(fd, &address, &size) == 0, address.sa_family == AF_UNIX else { return }
        DispatchQueue.global().async {
            let pipe = FileHandle(fileDescriptor: fd, closeOnDealloc: true)
            let decoder = JSONDecoder()
            while let data = readRequest(fd),
                  let command = try? decoder.decode(Command.self, from: data),
                  command.id > 0, authorizedParent() {
                queue.sync {
                    if command.reveal == true {
                        guard let session = current, session.id == command.id,
                              session.targetFailure() == nil else { return }
                        revealPreviewWindow(pid: session.pid, windowId: session.windowId)
                        return
                    }
                    guard let pid = command.pid, let windowId = command.windowId else {
                        if current?.id == command.id { current?.stop() }
                        return
                    }
                    current?.stop()
                    let next = WindowPreview(command.id, pid, windowId, pipe)
                    current = next
                    next.start()
                }
            }
            queue.sync { current?.stop() }
        }
    }

    // Share the stream identity and ordering with frames, even on an idle
    // window where ScreenCaptureKit has no new sample to deliver.
    static func indicate(_ value: ActionPointer, pid: pid_t, windowId: CGWindowID) {
        queue.async {
            guard let session = current, session.pid == pid, session.windowId == windowId,
                  session.task != nil, session.phase != .paused, session.phase != .stopped,
                  session.targetFailure() == nil else { return }
            session.pointerSequence += 1
            var pointer = value
            pointer.seq = session.pointerSequence
            guard let data = try? JSONEncoder().encode(pointer) else { return }
            let line = "{\"id\":\(session.id),\"pointer\":\(String(decoding: data, as: UTF8.self))}\n"
            do { try session.pipe.write(contentsOf: Data(line.utf8)) }
            catch { return session.stop() }
            DispatchQueue.main.async {
                let panel = session.marker ?? ActionPointerPanel()
                session.marker = panel
                panel.indicate(value, windowId: windowId, pid: pid)
            }
        }
    }

    enum Failure: String, Error {
        case permission, window, protected, locked, stream, timeout, userStopped

        static func from(_ error: Error) -> Failure {
            if let failure = error as? Failure { return failure }
            switch (error as? SCStreamError)?.code {
            case .userStopped: return .userStopped
            case .userDeclined: return .permission
            default: return .stream
            }
        }

        var canRetry: Bool { self == .stream || self == .timeout }
    }

    private enum Phase {
        case starting, live, paused, stopped
    }

    private func start() {
        let previous = Self.captureTail
        let next = Task.detached {
            await previous?.value
            guard !Task.isCancelled else { return }
            do {
                // A daemon interruption or a missing first sample can outlive
                // a single stream. Retry only this exact window, never input.
                do {
                    try await self.capture()
                } catch {
                    try Task.checkCancellation()
                    guard Failure.from(error).canRetry else { throw error }
                    try await Task.sleep(for: .milliseconds(200))
                    try await self.capture()
                }
            } catch {
                let failure = Failure.from(error)
                Self.queue.sync { self.stop(failure) }
            }
        }
        task = next
        Self.captureTail = next
    }

    private func stop(_ failure: Failure? = nil) {
        guard let task else { return }
        self.task = nil
        task.cancel()
        if Self.current === self { Self.current = nil }
        DispatchQueue.main.async {
            self.marker?.hide()
            self.marker = nil
        }
        var detail = ""
        if let failure {
            detail = failure == .userStopped ? ",\"userStopped\":true" : ",\"reason\":\"\(failure.rawValue)\""
        }
        try? pipe.write(contentsOf: Data("{\"id\":\(id)\(detail)}\n".utf8))
    }

    private func targetFailure() -> Failure? {
        if ScreenLock.isLocked() { return .locked }
        guard pid > 0, pid != getppid(), windowId != kCGNullWindowID,
              let windows = CGWindowListCopyWindowInfo(.optionIncludingWindow, windowId) as? [[String: Any]],
              let window = windows.first, window[kCGWindowOwnerPID as String] as? pid_t == pid
        else { return .window }
        guard let sharing = window[kCGWindowSharingState as String] as? Int, sharing != 0
        else { return .protected }
        return nil
    }

    private func capture() async throws {
        try Task.checkCancellation()
        if ScreenLock.isLocked() { throw Failure.locked }
        guard screenCaptureTrustedSettled() else { throw Failure.permission }
        try Task.checkCancellation()
        if let failure = targetFailure() { throw failure }
        let content = try await SCShareableContent.excludingDesktopWindows(true, onScreenWindowsOnly: false)
        try Task.checkCancellation()
        if let failure = targetFailure() { throw failure }
        guard let window = content.windows.first(where: { $0.windowID == windowId }) else {
            // CoreGraphics still sees the window while the shareable list is refreshing.
            throw Failure.stream
        }
        guard let owner = window.owningApplication, owner.processID == pid else { throw Failure.window }
        guard !blockedBundleIds.contains(owner.bundleIdentifier) else { throw Failure.protected }

        let configuration = SCStreamConfiguration()
        let scale = min(1, 800 / max(window.frame.width, window.frame.height))
        configuration.width = max(1, Int(window.frame.width * scale))
        configuration.height = max(1, Int(window.frame.height * scale))
        configuration.minimumFrameInterval = CMTime(value: 1, timescale: 12)
        configuration.queueDepth = 2
        configuration.capturesAudio = false
        configuration.showsCursor = false
        configuration.scalesToFit = true
        if #available(macOS 14, *) {
            configuration.preservesAspectRatio = true
            configuration.ignoreShadowsSingleWindow = true
            configuration.ignoreGlobalClipSingleWindow = true
        }
        let stream = SCStream(filter: SCContentFilter(desktopIndependentWindow: window),
                              configuration: configuration, delegate: self)
        try stream.addStreamOutput(self, type: .screen, sampleHandlerQueue: Self.queue)
        try Self.queue.sync {
            try Task.checkCancellation()
            self.activeStream = stream
            self.interrupted = nil
            self.phase = .starting
        }
        do {
            try await stream.startCapture()
            let start = ContinuousClock.now
            // An idle window can stop delivering samples even on screen lock.
            while true {
                try Task.checkCancellation()
                if let failure = targetFailure() { throw failure }
                let state = try Self.queue.sync {
                    if let interrupted { throw interrupted }
                    return phase
                }
                // A system pause must resume on this stream. Never start a
                // second capture to work around a pause or a user's stop.
                if state == .starting && start.duration(to: .now) >= .seconds(2) { throw Failure.timeout }
                try await Task.sleep(for: .milliseconds(state == .starting ? 100 : 500))
            }
        } catch {
            Self.queue.sync {
                self.activeStream = nil
                if self.phase == .live { self.pause() }
            }
            try? await stream.stopCapture()
            throw error
        }
    }

    private func pause() {
        guard task != nil, phase != .paused, phase != .stopped else { return }
        phase = .paused
        DispatchQueue.main.async { self.marker?.hide() }
        do { try pipe.write(contentsOf: Data("{\"id\":\(id),\"paused\":true}\n".utf8)) }
        catch { stop() }
    }

    func stream(_ stream: SCStream, didStopWithError error: Error) {
        let failure = Failure.from(error)
        Self.queue.async {
            guard self.activeStream === stream else { return }
            if !failure.canRetry { return self.stop(failure) }
            self.interrupted = failure
            self.pause()
        }
    }

    func stream(_ stream: SCStream, didOutputSampleBuffer sampleBuffer: CMSampleBuffer, of type: SCStreamOutputType) {
        guard task != nil, activeStream === stream, interrupted == nil,
              type == .screen, CMSampleBufferIsValid(sampleBuffer),
              let attachments = CMSampleBufferGetSampleAttachmentsArray(sampleBuffer, createIfNecessary: false) as? [[SCStreamFrameInfo: Any]],
              let status = attachments.first?[.status] as? Int,
              let state = SCFrameStatus(rawValue: status) else { return }
        if let failure = targetFailure() { return stop(failure) }
        if state == .stopped {
            pause()
            phase = .stopped
            // The terminal sample may precede the delegate's stop reason.
            Self.queue.asyncAfter(deadline: .now() + .milliseconds(300)) {
                if self.activeStream === stream, self.interrupted == nil { self.stop(.userStopped) }
            }
            return
        }
        guard phase != .stopped else { return }
        if state == .blank || state == .suspended { return pause() }
        guard state == .complete || state == .started,
              let buffer = CMSampleBufferGetImageBuffer(sampleBuffer) else { return }
        let source = CIImage(cvPixelBuffer: buffer)
        guard let image = context.createCGImage(source, from: source.extent),
              let frame = ScreenshotEncoding.encode(image, windowWidth: source.extent.width,
                                                    options: ScreenshotOptions(format: .jpeg, maxEdge: 800))
        else { return }
        // Decimal IDs and base64 require no escaping, keeping the line bounded.
        let line = "{\"id\":\(id),\"data\":\"\(frame.data.base64EncodedString())\"}\n"
        do {
            try pipe.write(contentsOf: Data(line.utf8))
            phase = .live
        } catch { stop() }
    }
}
