import AppKit
import ApplicationServices
import CoreGraphics
import CoreImage
import Foundation
import ScreenCaptureKit
import Security

private func signingInfo(_ code: SecCode) -> [String: Any]? {
    var fixed: SecStaticCode?
    guard SecCodeCopyStaticCode(code, [], &fixed) == errSecSuccess, let fixed else { return nil }
    var info: CFDictionary?
    guard SecCodeCopySigningInformation(fixed, SecCSFlags(rawValue: kSecCSSigningInformation), &info) == errSecSuccess
    else { return nil }
    return info as? [String: Any]
}

func authorizedParent() -> Bool {
    var parent: SecCode?
    guard SecCodeCopyGuestWithAttributes(nil, [kSecGuestAttributePid as String: NSNumber(value: getppid())] as CFDictionary, [], &parent) == errSecSuccess,
          let parent, SecCodeCheckValidity(parent, [], nil) == errSecSuccess,
          let info = signingInfo(parent),
          let identifier = NSRunningApplication(processIdentifier: getppid())?.bundleIdentifier,
          ["town.beings.portal-desktop", "town.beings.portal-desktop.development", "com.github.Electron"].contains(identifier)
    else { return false }
    var own: SecCode?
    guard SecCodeCopySelf([], &own) == errSecSuccess, let own, let ownInfo = signingInfo(own) else { return false }
    if let team = ownInfo[kSecCodeInfoTeamIdentifier as String] as? String {
        return identifier == "town.beings.portal-desktop"
            && info[kSecCodeInfoIdentifier as String] as? String == identifier
            && info[kSecCodeInfoTeamIdentifier as String] as? String == team
    }
    return true
}

@available(macOS 13, *)
private final class Capture: NSObject, SCStreamOutput {
    private let completed = DispatchSemaphore(value: 0)
    private var image: CGImage?

    func stream(_ stream: SCStream, didOutputSampleBuffer sampleBuffer: CMSampleBuffer, of type: SCStreamOutputType) {
        guard type == .screen, image == nil, CMSampleBufferIsValid(sampleBuffer),
              let attachments = CMSampleBufferGetSampleAttachmentsArray(sampleBuffer, createIfNecessary: false) as? [[SCStreamFrameInfo: Any]],
              let status = attachments.first?[.status] as? Int, SCFrameStatus(rawValue: status) == .complete,
              let buffer = CMSampleBufferGetImageBuffer(sampleBuffer) else { return }
        let source = CIImage(cvPixelBuffer: buffer)
        image = CIContext().createCGImage(source, from: source.extent)
        if image != nil { completed.signal() }
    }

    func take(_ id: CGWindowID, bounds: CGRect) throws -> CGImage {
        let contentReady = DispatchSemaphore(value: 0)
        var content: SCShareableContent?
        var contentError: Error?
        SCShareableContent.getExcludingDesktopWindows(true, onScreenWindowsOnly: false) { result, error in
            content = result
            contentError = error
            contentReady.signal()
        }
        guard contentReady.wait(timeout: .now() + 8) == .success,
              let source = content?.windows.first(where: { $0.windowID == id })
        else { throw ComputerError.coded("capture_unavailable", contentError?.localizedDescription ?? "The selected window is unavailable for capture.") }
        let configuration = screenshotConfiguration(for: bounds)
        configuration.queueDepth = 1
        let stream = SCStream(filter: SCContentFilter(desktopIndependentWindow: source), configuration: configuration, delegate: nil)
        try stream.addStreamOutput(self, type: .screen, sampleHandlerQueue: DispatchQueue(label: "town.beings.portal-computer.capture"))
        stream.startCapture { error in
            if error != nil { self.completed.signal() }
        }
        let received = completed.wait(timeout: .now() + 8)
        let stopped = DispatchSemaphore(value: 0)
        stream.stopCapture { _ in stopped.signal() }
        _ = stopped.wait(timeout: .now() + 2)
        guard received == .success, let image else { throw ComputerError.coded("capture_unavailable", "The selected window did not provide a screenshot.") }
        return image
    }
}

func captureWindowFrame(_ id: CGWindowID, _ bounds: CGRect) -> CGImage? {
    guard #available(macOS 13, *) else { return nil }
    return try? Capture().take(id, bounds: bounds)
}
private func writeResponse(_ response: [String: Any]) {
    guard let data = try? JSONSerialization.data(withJSONObject: response, options: [.sortedKeys]),
          let output = String(data: data, encoding: .utf8) else { return }
    print(output)
    fflush(stdout)
}

func readRequest(_ fd: Int32 = STDIN_FILENO) -> Data? {
    var data = Data()
    var byte: UInt8 = 0
    while read(fd, &byte, 1) == 1 {
        if byte == 10 { return data }
        guard data.count < 256_000 else { return nil }
        data.append(byte)
    }
    return nil
}


// Rust enters on the process main thread, before creating its Tokio runtime.
@_cdecl("portal_desktop_computer")
public func runDesktopComputer() {
    PortalComputerHost.run()
}

enum PortalComputerHost {
    static let pasteLock = NSLock()

    static func run() {
        guard #available(macOS 13, *) else { return }
        WindowPreview.listen()
        signal(SIGTERM, SIG_IGN)
        let termination = DispatchSource.makeSignalSource(signal: SIGTERM, queue: .global())
        termination.setEventHandler {
            pasteLock.lock()
            _exit(0)
        }
        termination.resume()
        defer { termination.cancel() }
        let application = NSApplication.shared
        application.setActivationPolicy(.accessory)
        DispatchQueue.global(qos: .userInitiated).async {
            let session = DesktopSession()
            let decoder = JSONDecoder()
            while let data = readRequest() {
                guard let request = try? decoder.decode(DesktopRequest.self, from: data), request.id > 0 else {
                    writeResponse(["id": NSNull(), "error": ["code": "invalid_request", "message": "Expected id, operation and input."]])
                    continue
                }
                autoreleasepool {
                    do {
                        let result = try session.handle(request.operation, input: request.input)
                        writeResponse(["id": request.id, "result": result])
                    } catch let error as ComputerError {
                        writeResponse(["id": request.id, "error": ["code": error.code, "message": error.message]])
                    } catch {
                        writeResponse(["id": request.id, "error": ["code": "action_unconfirmed", "message": "Check the window before continuing."]])
                    }
                }
            }
            DispatchQueue.main.async { NSApp.terminate(nil) }
        }
        application.run()
    }
}
