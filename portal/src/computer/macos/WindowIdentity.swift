// Portal Computer for Being. Adapted from stablyai/orca (MIT), copyright 2026 Lovecast Inc. See NOTICE.
import ApplicationServices
import CoreGraphics
import Darwin
import Foundation

enum WindowIdentity {
    private enum Failure: Error {
        case unreadable
    }

    /// Nil permits geometry fallback; unreadable identity must refuse input.
    static func windowID(of element: AXUIElement) throws -> CGWindowID? {
        var nativeAbsent = true
        if let getWindow {
            var windowID: CGWindowID = 0
            let status = getWindow(element, &windowID)
            if status == .success, windowID != 0 { return windowID }
            nativeAbsent = status == .attributeUnsupported || status == .noValue
        }

        var value: CFTypeRef?
        switch AXUIElementCopyAttributeValue(element, "AXWindowNumber" as CFString, &value) {
        case .success:
            guard let number = value as? NSNumber,
                  CFGetTypeID(number) != CFBooleanGetTypeID(),
                  let windowID = CGWindowID(exactly: number.doubleValue), windowID != 0
            else { throw Failure.unreadable }
            return windowID
        case .attributeUnsupported, .noValue:
            guard nativeAbsent else { throw Failure.unreadable }
            return nil
        default:
            throw Failure.unreadable
        }
    }

    private typealias GetWindow = @convention(c) (AXUIElement, UnsafeMutablePointer<CGWindowID>) -> AXError

    // AppKit and WebKit windows often omit AXWindowNumber.
    private static let getWindow: GetWindow? = {
        guard let symbol = dlsym(UnsafeMutableRawPointer(bitPattern: -2), "_AXUIElementGetWindow") else { return nil }
        // SAFETY: HIServices exports AXError _AXUIElementGetWindow(AXUIElementRef, CGWindowID *).
        return unsafeBitCast(symbol, to: GetWindow.self)
    }()
}

enum AccessibilityWindowRole {
    private static let windowSubroles: Set<String> = [
        "AXStandardWindow", "AXDialog", "AXSystemDialog", "AXFloatingWindow", "AXSystemFloatingWindow"
    ]

    static func isWindow(role: String?, subrole: () -> String?) -> Bool {
        if role == "AXWindow" { return true }
        // Premiere exposes its windows as layout areas, a role also used for inner canvases.
        guard role == "AXLayoutArea" else { return false }
        return subrole().map(windowSubroles.contains) ?? false
    }

    static func isWindow(_ element: AXUIElement, role: String?) -> Bool {
        isWindow(role: role) {
            var subrole: CFTypeRef?
            guard AXUIElementCopyAttributeValue(element, kAXSubroleAttribute as CFString, &subrole) == .success else { return nil }
            return subrole as? String
        }
    }
}

/// Finds an app's accessibility windows on other Spaces, which `kAXWindowsAttribute` leaves out,
/// by rebuilding element references from remote tokens (the technique AltTab uses).
/// Only finds windows some accessibility client has read before: an app numbers its elements in the order it first hands them out.
enum RemoteAccessibilityWindows {
    /// Windows are usually handed out first (ids 42-73 measured in apps open for days); a window first read after
    /// a large tree walk gets a later id.
    static let elementIdLimit: UInt64 = 20_000
    /// About 12 µs per id; the budget bounds a slow app.
    static let scanBudgetSeconds: CFAbsoluteTime = 0.5

    /// The windows of `pid` whose window ids are in `wanted`.
    static func windows(pid: pid_t, wanted: Set<CGWindowID>) -> [CGWindowID: AXUIElement] {
        guard let createWithRemoteToken, !wanted.isEmpty else { return [:] }
        let deadline = CFAbsoluteTimeGetCurrent() + scanBudgetSeconds
        var found: [CGWindowID: AXUIElement] = [:]
        for elementId in 0..<elementIdLimit where CFAbsoluteTimeGetCurrent() < deadline {
            guard let element = createWithRemoteToken(token(pid: pid, elementId: elementId) as CFData)?.takeRetainedValue() else {
                continue
            }
            var role: CFTypeRef?
            let status = AXUIElementCopyAttributeValue(element, kAXRoleAttribute as CFString, &role)
            // an app that stops answering would otherwise cost the AX timeout for every remaining id.
            if status == .cannotComplete { break }
            guard status == .success, AccessibilityWindowRole.isWindow(element, role: role as? String),
                  let windowID = try? WindowIdentity.windowID(of: element),
                  wanted.contains(windowID)
            else { continue }
            found[windowID] = element
            if found.count == wanted.count { break }
        }
        return found
    }

    /// The pid, a zero word, the "coco" tag, then the element id.
    static func token(pid: pid_t, elementId: UInt64) -> Data {
        var token = Data()
        withUnsafeBytes(of: pid.littleEndian) { token.append(contentsOf: $0) }
        withUnsafeBytes(of: Int32(0)) { token.append(contentsOf: $0) }
        withUnsafeBytes(of: Int32(0x636F_636F).littleEndian) { token.append(contentsOf: $0) }
        withUnsafeBytes(of: elementId.littleEndian) { token.append(contentsOf: $0) }
        return token
    }

    private typealias CreateWithRemoteToken = @convention(c) (CFData) -> Unmanaged<AXUIElement>?

    private static let createWithRemoteToken: CreateWithRemoteToken? = {
        guard let symbol = dlsym(UnsafeMutableRawPointer(bitPattern: -2), "_AXUIElementCreateWithRemoteToken") else { return nil }
        // SAFETY: HIServices exports AXUIElementRef _AXUIElementCreateWithRemoteToken(CFDataRef), returning a +1 reference.
        return unsafeBitCast(symbol, to: CreateWithRemoteToken.self)
    }()
}

enum StageManagerWindows {
    /// Read on every call, so it follows the user turning Stage Manager on or off; Macs without it skip the off-stage check.
    static var isEnabled: Bool {
        CFPreferencesCopyAppValue("GloballyEnabled" as CFString, "com.apple.WindowManager" as CFString) as? Bool == true
    }

    /// Strip thumbnails measure about 80-250 pt, so only windows that small to CoreGraphics need their accessibility frame read.
    static func mayBeThumbnail(_ windowServerBounds: CGRect) -> Bool {
        windowServerBounds.width <= 400 && windowServerBounds.height <= 400
    }

    /// Off stage when CoreGraphics reports a strip thumbnail well under the accessibility frame on both axes.
    static func isOffStage(windowServerBounds: CGRect, accessibilityFrame: CGRect) -> Bool {
        windowServerBounds.width < accessibilityFrame.width * 0.8 && windowServerBounds.height < accessibilityFrame.height * 0.8
    }
}

/// Which windows belong to a Space. Minimized, hidden and other-Space windows do; a closed window an app keeps around does not.
enum WindowSpaces {
    /// Nil when SkyLight's lookup is missing, so closed windows can't be told apart from other-Space ones.
    static func windowsInAnySpace(_ windowIDs: [CGWindowID]) -> Set<CGWindowID>? {
        guard let symbols else { return nil }
        let connection = symbols.mainConnection()
        return Set(windowIDs.filter { windowID in
            let spaces = symbols.copySpacesForWindows(connection, allSpacesMask, [NSNumber(value: windowID)] as CFArray)?
                .takeRetainedValue() as? [NSNumber]
            return spaces?.isEmpty == false
        })
    }

    private static let allSpacesMask: Int32 = 0x7

    private typealias MainConnectionID = @convention(c) () -> Int32
    private typealias CopySpacesForWindows = @convention(c) (Int32, Int32, CFArray) -> Unmanaged<CFArray>?

    private struct Symbols {
        let mainConnection: MainConnectionID
        let copySpacesForWindows: CopySpacesForWindows
    }

    private static let symbols: Symbols? = {
        let skyLight = dlopen("/System/Library/PrivateFrameworks/SkyLight.framework/SkyLight", RTLD_LAZY)
        guard let main = dlsym(skyLight, "SLSMainConnectionID"),
              let copy = dlsym(skyLight, "SLSCopySpacesForWindows")
        else { return nil }
        // SAFETY: SkyLight exports CGSConnectionID SLSMainConnectionID(void) and
        // CFArrayRef SLSCopySpacesForWindows(CGSConnectionID, CGSSpaceMask, CFArrayRef), returning a +1 array (as yabai uses them).
        return Symbols(
            mainConnection: unsafeBitCast(main, to: MainConnectionID.self),
            copySpacesForWindows: unsafeBitCast(copy, to: CopySpacesForWindows.self)
        )
    }()
}

/// Where an observed window is, which decides the background input it can take.
enum WindowVisibility: Equatable {
    case onScreen
    case minimized
    case appHidden
    case offscreen
    /// In another Stage Manager stage; `inStrip` when CoreGraphics still reports its thumbnail on screen.
    case offStage(inStrip: Bool)

    var reason: String {
        switch self {
        case .onScreen: "is on screen"
        case .minimized: "is minimized"
        case .appHidden: "belongs to a hidden app"
        case .offscreen: "is currently off screen"
        case .offStage: "is in another Stage Manager stage"
        }
    }

    var isOffStage: Bool {
        if case .offStage = self { true } else { false }
    }

    /// Points on an off-stage window would land on its strip thumbnail.
    var takesBackgroundPointer: Bool {
        self == .onScreen
    }

    /// Keys go to the window, not a point, so a window whose thumbnail is on screen takes them like an on-screen one.
    var takesBackgroundKeys: Bool {
        switch self {
        case .onScreen, .offStage(inStrip: true): true
        case .minimized, .appHidden, .offscreen, .offStage(inStrip: false): false
        }
    }
}

enum PermissionTrustSettling {
    struct Outcome: Equatable {
        let settled: Bool
        let attempts: Int
        let waitedMs: Int

        init(settled: Bool, attempts: Int, waitedMs: Int) {
            self.settled = settled
            self.attempts = attempts
            self.waitedMs = waitedMs
        }
    }

    static let defaultTimeoutMs = 1_500
    static let defaultIntervalMs = 100

    static func settle(
        timeoutMs: Int = defaultTimeoutMs,
        intervalMs: Int = defaultIntervalMs,
        sleepMs: (Int) -> Void = { interval in
            Thread.sleep(forTimeInterval: TimeInterval(interval) / 1_000)
        },
        probe: () -> Bool
    ) -> Outcome {
        precondition(timeoutMs >= 0, "timeoutMs must not be negative")
        precondition(intervalMs > 0, "intervalMs must be positive")
        var attempts = 0
        var waitedMs = 0
        while true {
            attempts += 1
            if probe() {
                return Outcome(settled: true, attempts: attempts, waitedMs: waitedMs)
            }
            if waitedMs >= timeoutMs {
                return Outcome(settled: false, attempts: attempts, waitedMs: waitedMs)
            }
            let interval = min(intervalMs, timeoutMs - waitedMs)
            sleepMs(interval)
            waitedMs += interval
        }
    }
}

// display sleep, the screen saver and a manual lock all put the session behind the lock screen, where macOS
// reports Accessibility as untrusted and hides app windows; without this check that reads as a missing permission.
enum ScreenLock {
    static let screenIsLockedKey = "CGSSessionScreenIsLocked"
    static let lockedMessage = "The Mac's screen is locked or asleep, so Portal Computer can't see or control windows. Wake and unlock the Mac, then retry."

    /// Read fresh on every call: the lock can start or end at any moment.
    static func isLocked() -> Bool {
        isLocked(session: CGSessionCopyCurrentDictionary() as? [String: Any])
    }

    /// No session dictionary (no window-server session) or no key is how an unlocked session reports itself.
    static func isLocked(session: [String: Any]?) -> Bool {
        (session?[screenIsLockedKey] as? NSNumber)?.boolValue ?? false
    }
}
