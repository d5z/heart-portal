import AppKit

/// A visual hint for a delivered action. Only window-relative coordinates
/// travel to Being. No system pointer or input event is involved.
struct ActionPointer: Encodable {
    enum Kind: String, Encodable { case move, click, drag, scroll, input }
    var seq = 0
    let kind: Kind
    let x: CGFloat
    let y: CGFloat

    init?(_ kind: Kind, in snapshot: Snapshot, params: [String: JSONValue], at target: CGPoint?) {
        let bounds = snapshot.windowBounds
        let local = CGRect(origin: .zero, size: bounds.size)
        let point: CGPoint
        let prefix = kind == .drag ? "to_" : ""
        if let target {
            point = CGPoint(x: target.x - bounds.minX, y: target.y - bounds.minY)
        } else if let x = params[prefix + "x"]?.number, let y = params[prefix + "y"]?.number {
            point = CGPoint(x: x, y: y)
        } else {
            let index = params[prefix + "element"]?.number.flatMap { Int(exactly: $0) } ?? snapshot.focusedElementId
            guard let index, let rect = snapshot.elements[index]?.localFrame else { return nil }
            let visible = rect.intersection(local)
            guard !visible.isEmpty else { return nil }
            point = CGPoint(x: visible.midX, y: visible.midY)
        }
        guard local.contains(point) else { return nil }
        self.kind = kind
        x = point.x / bounds.width
        y = point.y / bounds.height
    }
}

/// A click-through marker over *visible* portions of the operated window.
/// For covered targets only the in-chat preview displays the marker.
@MainActor
final class ActionPointerPanel: NSPanel {
    private var expiration: Timer?
    private let size: CGFloat = 40

    init() {
        super.init(contentRect: NSRect(x: 0, y: 0, width: size, height: size),
                   styleMask: [.borderless, .nonactivatingPanel], backing: .buffered, defer: true)
        isOpaque = false
        backgroundColor = .clear
        hasShadow = false
        ignoresMouseEvents = true
        hidesOnDeactivate = false
        isReleasedWhenClosed = false
        collectionBehavior = [.transient, .ignoresCycle, .fullScreenAuxiliary]
        contentView = Glyph(frame: NSRect(origin: .zero, size: frame.size))
        setAccessibilityElement(false)
    }

    override var canBecomeKey: Bool { false }
    override var canBecomeMain: Bool { false }

    func hide() {
        expiration?.invalidate()
        expiration = nil
        orderOut(nil)
    }

    func indicate(_ pointer: ActionPointer, windowId: CGWindowID, pid: pid_t) {
        hide()
        // WindowServer lists windows front to back. Do not paint over the
        // user's app if it covers the target or moves in front of it.
        func place() -> Bool {
            guard let windows = CGWindowListCopyWindowInfo([.optionOnScreenOnly, .excludeDesktopElements], 0) as? [[String: Any]],
                  let target = windows.firstIndex(where: { $0[kCGWindowNumber as String] as? CGWindowID == windowId }),
                  windows[target][kCGWindowOwnerPID as String] as? pid_t == pid,
                  let bounds = Self.bounds(of: windows[target]) else { return false }
            let point = CGPoint(x: bounds.minX + bounds.width * pointer.x, y: bounds.minY + bounds.height * pointer.y)
            for other in windows[..<target] {
                if other[kCGWindowOwnerPID as String] as? pid_t == getpid() { continue }
                if Self.bounds(of: other)?.contains(point) == true { return false }
            }
            setFrameOrigin(NSPoint(x: point.x - size / 2, y: CGDisplayBounds(CGMainDisplayID()).height - point.y - size / 2))
            return true
        }
        guard place() else { return }
        orderFrontRegardless()
        let until = ProcessInfo.processInfo.systemUptime + 2.4
        expiration = Timer.scheduledTimer(withTimeInterval: 0.12, repeats: true) { [weak self] timer in
            MainActor.assumeIsolated {
                guard let self, self.expiration === timer else { return }
                if ProcessInfo.processInfo.systemUptime >= until || !place() { self.hide() }
            }
        }
    }

    private static func bounds(of info: [String: Any]) -> CGRect? {
        guard (info[kCGWindowAlpha as String] as? CGFloat ?? 1) > 0.01,
              let dict = info[kCGWindowBounds as String] as? NSDictionary else { return nil }
        return CGRect(dictionaryRepresentation: dict)
    }

    private final class Glyph: NSView {
        override var isFlipped: Bool { true }
        override func draw(_ dirtyRect: NSRect) {
            let tip = CGPoint(x: bounds.midX, y: bounds.midY)
            let arrow = NSBezierPath()
            func point(_ x: CGFloat, _ y: CGFloat) -> CGPoint { CGPoint(x: tip.x + x, y: tip.y + y) }
            arrow.move(to: point(0, 2.5))
            arrow.curve(to: point(2.5, 0), controlPoint1: point(-0.6, 0.6), controlPoint2: point(0.6, -0.6))
            arrow.line(to: point(15, 4.5))
            arrow.curve(to: point(15, 8), controlPoint1: point(17, 5.2), controlPoint2: point(17, 7.2))
            arrow.line(to: point(10, 10))
            arrow.line(to: point(8, 15))
            arrow.curve(to: point(4.5, 15), controlPoint1: point(7.2, 17), controlPoint2: point(5.2, 17))
            arrow.close()
            arrow.lineWidth = 1.5
            arrow.lineJoinStyle = .round
            NSColor(calibratedRed: 0.58, green: 0.62, blue: 0.66, alpha: 0.97).setFill()
            arrow.fill()
            NSColor.white.withAlphaComponent(0.95).setStroke()
            arrow.stroke()
        }
    }
}
