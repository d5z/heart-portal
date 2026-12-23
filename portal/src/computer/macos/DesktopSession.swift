// Portal Computer for Being. Adapted from stablyai/orca (MIT), copyright 2026 Lovecast Inc. See NOTICE.
import AppKit
import ApplicationServices
import CoreGraphics
import Darwin
import Foundation
import ImageIO
import ScreenCaptureKit
import Security

struct DesktopRequest: Decodable {
    let id: Int
    let operation: String
    let input: [String: JSONValue]
}

enum JSONValue: Decodable {
    case string(String)
    case number(Double)
    case bool(Bool)
    case object([String: JSONValue])
    case array([JSONValue])
    case null

    init(from decoder: Decoder) throws {
        let container = try decoder.singleValueContainer()
        if container.decodeNil() {
            self = .null
        } else if let value = try? container.decode(Bool.self) {
            self = .bool(value)
        } else if let value = try? container.decode(Double.self) {
            self = .number(value)
        } else if let value = try? container.decode(String.self) {
            self = .string(value)
        } else if let value = try? container.decode([JSONValue].self) {
            self = .array(value)
        } else {
            self = .object(try container.decode([String: JSONValue].self))
        }
    }

    var string: String? {
        if case let .string(value) = self { return value }
        return nil
    }

    var number: Double? {
        if case let .number(value) = self { return value }
        return nil
    }

    var bool: Bool? {
        if case let .bool(value) = self { return value }
        return nil
    }
}

enum ComputerError: Error {
    case coded(String, String)
    case accessibilityUntrusted(String)

    var code: String {
        switch self {
        case let .coded(code, _):
            return code
        case .accessibilityUntrusted:
            return "permission_denied"
        }
    }

    var message: String {
        switch self {
        case let .coded(_, message), let .accessibilityUntrusted(message):
            return message
        }
    }

    static let screenLocked = ComputerError.coded("screen_locked", ScreenLock.lockedMessage)
}

struct TargetApp {
    let name: String
    let bundleId: String?
    let pid: pid_t
    let app: NSRunningApplication

    var needsManualAccessibilityMode: Bool {
        // Chromium/Electron apps often need this private AX mode, but applying it
        // broadly can corrupt native Cocoa app trees into app-root-only nodes. Not every
        // Electron app either: it turns on screen-reader mode, which VS Code and its forks react to.
        if let url = app.bundleURL, FileManager.default.fileExists(atPath: url.appendingPathComponent("Contents/Frameworks/Electron Framework.framework").path) {
            return true
        }
        // Gecko ships its engine as Contents/MacOS/XUL, which covers Firefox, its forks, Thunderbird and Zotero.
        if let bundleURL = app.bundleURL,
           FileManager.default.fileExists(atPath: bundleURL.appendingPathComponent("Contents/MacOS/XUL").path) {
            return true
        }
        guard let bundleId = bundleId?.lowercased() else {
            return false
        }
        return bundleId.hasPrefix("com.bytedance.") || bundleId.hasPrefix("com.lark.") || bundleId.hasPrefix("com.electron.lark") || bundleId.hasPrefix("org.chromium") || bundleId.hasPrefix("com.google.chrome") ||
            bundleId.hasPrefix("com.microsoft.edgemac") ||
            bundleId.hasPrefix("com.brave.browser") ||
            bundleId.hasPrefix("com.operasoftware.opera") ||
            bundleId.hasPrefix("com.vivaldi.vivaldi") ||
            bundleId == "com.github.electron" ||
            bundleId == "com.tinyspeck.slackmacgap" ||
            bundleId == "com.spotify.client" ||
            bundleId == "com.hnc.discord" ||
            bundleId == "com.microsoft.teams2" ||
            bundleId == "notion.id"
    }

    var isKnownBrowser: Bool {
        let bundle = bundleId?.lowercased() ?? ""
        let appName = name.lowercased()
        return bundle == "com.apple.safari" ||
            bundle == "org.mozilla.firefox" ||
            bundle == "company.thebrowser.browser" ||
            bundle == "app.zen-browser.zen" ||
            bundle.hasPrefix("com.google.chrome") ||
            bundle.hasPrefix("com.microsoft.edgemac") ||
            bundle.hasPrefix("com.brave.browser") ||
            bundle.hasPrefix("com.operasoftware.opera") ||
            bundle.hasPrefix("com.vivaldi.vivaldi") ||
            appName == "safari" ||
            appName == "firefox" ||
            appName == "arc" ||
            appName == "zen" ||
            appName.contains("chrome") ||
            appName.contains("chromium") ||
            appName.contains("edge") ||
            appName.contains("brave") ||
            appName.contains("opera") ||
            appName.contains("vivaldi")
    }
}

final class Control {
    let index: Int
    let element: AXUIElement
    let localFrame: CGRect?
    let actions: [String]
    let signature: String
    let disabled: Bool
    let description: ControlDescription
    let depth: Int

    init(index: Int, element: AXUIElement, localFrame: CGRect?, actions: [String], signature: String, disabled: Bool, description: ControlDescription, depth: Int) {
        self.description = description
        self.depth = depth
        self.index = index
        self.element = element
        self.localFrame = localFrame
        self.actions = actions
        self.signature = signature
        self.disabled = disabled
    }
}

/// A snapshot that read one element's subtree; its elements also keep the window's earlier ones.
struct SnapshotScope {
    let rootIndex: Int
    let walkedIndexes: Set<Int>
}

struct Snapshot {
    let id: String
    let app: TargetApp
    let windowTitle: String
    let windowBounds: CGRect
    let windowId: CGWindowID
    let windowLayer: Int
    let windowVisibility: WindowVisibility
    let treeText: String
    let focusedElementId: Int?
    let screenshot: ScreenshotPayload?
    let screenshotStatus: ScreenshotStatus
    let screenshotEngine: String?
    let elements: [Int: Control]
    let elementOrder: [Int]
    let nextFreshElementIndex: Int
    let scanLimit: Int
    let truncated: Bool
    let cutoffParents: Set<Int>
    let maxDepthReached: Bool
    let scope: SnapshotScope?
    /// On-screen windows of the app (menus and sheets included), so a new or closed window counts as a change.
    let appWindowIds: [CGWindowID]
    // One verified insertion can lose its AX focus marker during the post-input
    // redraw. Keep its recipient private to this snapshot, never a page index.
    var typedField: Control?

    func showsSameState(as other: Snapshot) -> Bool {
        treeText == other.treeText && windowBounds == other.windowBounds && appWindowIds == other.appWindowIds
            && windowVisibility == other.windowVisibility
    }

    func withoutScreenshotPayload() -> Snapshot {
        Snapshot(
            id: id,
            app: app,
            windowTitle: windowTitle,
            windowBounds: windowBounds,
            windowId: windowId,
            windowLayer: windowLayer,
            windowVisibility: windowVisibility,
            treeText: treeText,
            focusedElementId: focusedElementId,
            screenshot: nil,
            screenshotStatus: .skipped,
            screenshotEngine: nil,
            elements: elements,
            elementOrder: elementOrder,
            nextFreshElementIndex: nextFreshElementIndex,
            scanLimit: scanLimit,
            truncated: truncated,
            cutoffParents: cutoffParents,
            maxDepthReached: maxDepthReached,
            scope: scope,
            appWindowIds: appWindowIds,
            typedField: typedField
        )
    }
}

struct ScreenshotPayload {
    let data: String
    let format: ScreenshotFormat
    let width: Int
    let height: Int
    let scale: Double
}

struct CapturedImage {
    let image: CGImage
    let engine: String
}

/// A window an agent can observe: on screen, or off screen with an accessibility element it can still read.
private struct ObservableWindow {
    let candidate: WindowCandidate
    /// Set for on-screen windows only when the app's window list was read; buildSnapshot matches the rest later.
    let element: AXUIElement?
    let visibility: WindowVisibility
}

enum ScreenshotStatus {
    case captured
    case skipped
    case failed(String)
}

private struct OffscreenLookups {
    var elements: [CGWindowID: AXUIElement] = [:]
    var misses: [CGWindowID: Date] = [:]
}

/// Membership in any Space does not identify the current Space. Offscreen
/// candidates may also be hidden, minimized or waiting for accessibility.
private struct WindowInventory {
    let windows: [ObservableWindow]
    let unreadableOffscreen: Set<CGWindowID>
    /// Every window the app has, closed-but-kept ones included.
    let windowIds: Set<CGWindowID>
}

private struct ScrollDirectionCacheKey: Hashable {
    let pid: pid_t
    let windowId: CGWindowID
    let axis: ScrollDirection.Axis
}

final class DesktopSession {
    // Desktop checks the requesting scene and task. This pipe retains the
    // latest issued references for each window, without any image data.
    private struct Observation {
        let snapshot: Snapshot
        let visible: Set<Int>
        let parents: Set<Int>
        let created = Date()
    }
    private var last: Snapshot?
    private var issued: [Observation] = []

    /// Per app, window elements already read (valid while the window lives) for when a window moves to another Space,
    /// and when a remote-token lookup last missed, since a window becomes findable only once some client reads it.
    private var offscreenLookups: [pid_t: OffscreenLookups] = [:]
    /// Set by a foreground:true click that went to a target window that never took focus, for the front-app restore after it.
    private var unfocusedTargetClick: UnfocusedTargetClick?
    /// Set by an AXPress on a toggle, with its value before the press, for the readback after the action's observation.
    private var pressedToggle: (element: AXUIElement, value: Int)?
    /// When this provider last asked each app process for its full accessibility tree.
    private var manualAccessibilityRequests: [pid_t: (launched: Date?, at: Date)] = [:]
    /// Per window and axis, whether AXScroll*ByPage moves the scroll bar opposite its name.
    private var invertedScrollAxes: [ScrollDirectionCacheKey: Bool] = [:]
    /// Set when a secondary action's AX call answered with an error, for the observation after it to judge.
    private var unconfirmedActionError: (action: String, error: AXError)?
    /// Set once a Screen Recording check waited out its settle, so a helper without the grant waits once, not per snapshot.
    private var screenCaptureDenied = false

    init() {
        // the system-wide element sets the wait for every AX call in this process, so a hung app costs one bounded timeout whatever the macOS default.
        _ = AXUIElementSetMessagingTimeout(AXUIElementCreateSystemWide(), AccessibilityMessaging.timeoutSeconds)
    }

    func handle(_ operation: String, input: [String: JSONValue]) throws -> [String: Any] {
        if operation == "computer.status" {
            var status = providerHandshake()
            status["authorizedHost"] = authorizedParent()
            status["accessibility"] = accessibilityTrustedSettled()
            status["screenRecording"] = screenCaptureTrustedSettled()
            status["supportsScreenshot"] = true
            status["screenLocked"] = ScreenLock.isLocked()
            status["nextPermission"] = jsonNullable(["accessibility", "screenRecording"].first { status[$0] as? Bool != true })
            return status
        }
        guard authorizedParent() else {
            throw ComputerError.coded("permission_denied", "Portal Computer must be started by Being.")
        }
        guard !ScreenLock.isLocked() else { throw ComputerError.screenLocked }
        var params = input
        params["noScreenshot"] = .bool(input["screenshot"]?.bool != true)
        if operation == "computer.apps" { return ["apps": listApps().map(renderListedApp)] }
        if operation == "computer.windows" { return try listWindows(params: params) }
        issued.removeAll { Date().timeIntervalSince($0.created) > 120 || $0.snapshot.app.app.isTerminated }
        defer { last = nil }
        if operation == "computer.launch" {
            return try launchApp(params: params)
        }
        if operation == "computer.observe" && input["snapshot_id"] == nil {
            // Desktop only supplies this private selector for consecutive
            // queries within a single approved batch. Render the full native
            // tree again so search and pagination keep their usual semantics.
            if let source = params["filter_snapshot_id"]?.string,
               let prior = issued.first(where: { $0.snapshot.id == source })?.snapshot,
               prior.scope == nil, prior.scanLimit == ControlTree.maxNodes,
               params["app"]?.string == "pid:\(prior.app.pid)",
               try requestedWindowId(params) == prior.windowId,
               params["query"]?.string != nil, !isForegroundRequest(params),
               params["noScreenshot"]?.bool == true, accessibilityTrustedSettled() {
                return render(prior, params: params)
            }
            if isForegroundRequest(params) { params = try recoverRequestedWindow(params: params) }
            return render(try observe(params: params), params: params)
        }
        guard let position = issued.firstIndex(where: { $0.snapshot.id == input["snapshot_id"]?.string }) else {
            throw ComputerError.coded("snapshot_stale", "Read the target window again with computer.observe.")
        }
        let observation = issued[position]
        for index in try requestedElementIndexes(params) where !observation.visible.contains(index) {
            guard operation == "computer.observe", observation.parents.contains(index) else {
                throw ComputerError.coded("snapshot_stale", "Only use indexes on the latest page.")
            }
        }
        let previous = issued.remove(at: position).snapshot
        last = previous
        params["app"] = .string("pid:\(previous.app.pid)")
        params["window_id"] = .number(Double(previous.windowId))
        switch operation {
        case "computer.observe":
            if isForegroundRequest(params) { params = try recoverRequestedWindow(params: params) }
            params["rootElementIndex"] = params.removeValue(forKey: "element")
            return render(try observe(params: params), params: params)
        case "computer.focus": return try actionResult(.move, params: params, action: focus)
        case "computer.click": return try actionResult(.click, params: params, action: click)
        case "computer.action": return try actionResult(.click, params: params, action: performSecondaryAction)
        case "computer.set-value": return try actionResult(.input, params: params, action: setValue)
        case "computer.type": return try actionResult(.input, params: params, action: typeText)
        case "computer.key":
            return try actionResult(.input, params: params) { try pressKey(params: $0, previous: previous) }
        case "computer.hotkey": return try actionResult(.input, params: params, action: hotkey)
        case "computer.paste": return try actionResult(.input, params: params, action: pasteText)
        case "computer.scroll": return try actionResult(.scroll, params: params, action: scroll)
        case "computer.drag": return try actionResult(.drag, params: params, action: drag)
        default: throw ComputerError.coded("invalid_argument", "Unknown computer action.")
        }
    }

    private func focus(params: [String: JSONValue]) throws -> [String: Any] {
        let state = try currentSnapshot(params: params)
        let target = try element(state, requiredInteger(params, "element"))
        try requireEnabled(target, snapshot: state)
        let field = target.element
        if !isForegroundRequest(params), AccessibilityWindowRole.isWindow(field, role: target.description.role) {
            try requireNoForegroundEffect(.raisesWindow)
        }
        guard !AXSnapshotReader().isSecureTextElement(field) else {
            throw ComputerError.coded("focus_changed", "Cannot focus a secure field.")
        }
        // Off-screen Electron windows can acknowledge AXFocused without moving
        // the caret. Resolve that before the first focus request, just as for keys.
        if !isForegroundRequest(params) {
            try requireBackgroundInputReachable(state, isKeyInput: true)
        }
        let application = AXUIElementCreateApplication(state.app.pid)
        if let focused = focusedElement(appElement: application), CFEqual(focused, field),
           containingWindow(focused).flatMap(windowNumber) == state.windowId {
            return actionMetadata(path: "accessibility", actionName: "AXFocused",
                                  verification: verifiedAction(property: "focus"))
        }
        guard AXUIElementSetAttributeValue(field, kAXFocusedAttribute as CFString, kCFBooleanTrue) == .success else {
            throw ComputerError.coded("focus_changed", "The requested field cannot receive focus. Check the selected window.")
        }
        var verified = false
        for attempt in 0..<4 {
            if attempt > 0 { Thread.sleep(forTimeInterval: 0.05) }
            guard !ScreenLock.isLocked() else { throw ComputerError.screenLocked }
            if let focused = focusedElement(appElement: application), CFEqual(focused, field),
               containingWindow(focused).flatMap(windowNumber) == state.windowId {
                verified = true
                break
            }
        }
        return actionMetadata(path: "accessibility", actionName: "AXFocused",
                              verification: verified ? verifiedAction(property: "focus") : unverifiedAction(reason: "readback_unsupported"))
    }

    private var resolvedClickPoint: CGPoint?

    private func actionResult(_ kind: ActionPointer.Kind, params requestParams: [String: JSONValue], action runAction: ([String: JSONValue]) throws -> [String: Any]) throws -> [String: Any] {
        let app = try resolveApp(try requiredString(requestParams, "app"))
        // the main run loop keeps NSRunningApplication current while requests run on connection threads.
        let frontBefore = ForegroundDelivery.Observation(
            frontmost: app.app.isActive,
            focusedWindowID: app.app.isActive ? focusedWindowId(of: app) : nil
        )
        var userFrontApp = isForegroundRequest(requestParams) ? NSWorkspace.shared.frontmostApplication : nil
        // A direct native foreground request is handled before the first read.
        var params = isForegroundRequest(requestParams) ? try recoverRequestedWindow(params: requestParams) : requestParams
        unfocusedTargetClick = nil
        pressedToggle = nil
        unconfirmedActionError = nil
        // after the delivery read, so a click that brought the app forward still reports foreground.
        defer {
            if let click = unfocusedTargetClick, let userFrontApp {
                restoreUserFrontApp(userFrontApp, target: app, before: click)
            }
        }
        resolvedClickPoint = nil
        var action: [String: Any]
        do {
            action = try runAction(params)
        } catch let reason as ForegroundNeeded {
            // Only pre-delivery checks may request this transition. Never retry
            // an OS error, a stale recipient or an unverified action.
            guard !isForegroundRequest(params), let target = try cachedSnapshot(params: params) else {
                throw ComputerError.coded("window_not_focused", "The requested window is not ready for input. Observe it again.")
            }
            guard !ScreenLock.isLocked() else { throw ComputerError.screenLocked }
            params["foreground"] = .bool(true)
            if reason == .windowVisibility || !isWindowFocused(pid: target.app.pid, id: target.windowId) {
                userFrontApp = NSWorkspace.shared.frontmostApplication
                params = try recoverRequestedWindow(params: params)
            }
            guard !ScreenLock.isLocked() else { throw ComputerError.screenLocked }
            guard isWindowFocused(pid: target.app.pid, id: target.windowId),
                  WindowCapture.onScreenWindowIDs(pid: target.app.pid).contains(target.windowId) else {
                throw ComputerError.coded("window_not_focused", "Could not focus the selected window. No input was sent. Check the window and Accessibility permission.")
            }
            // Revalidate the original PID, window, controls and focus after activation.
            do {
                action = try runAction(params)
            } catch is ForegroundNeeded {
                throw ComputerError.coded("window_not_focused", "The window lost focus before delivery. Observe it again.")
            }
            action["foregroundReason"] = reason.rawValue
        }
        if #available(macOS 13, *), action["skipped"] == nil, let target = last,
           let pointer = ActionPointer(kind, in: target, params: params, at: resolvedClickPoint) {
            WindowPreview.indicate(pointer, pid: target.app.pid, windowId: target.windowId)
        }
        // the action's currentSnapshot just cached this target's tree from before the action;
        // a subtree read can't be compared with the whole-window read that follows.
        let before = action["path"] as? String == "accessibility" && action["verification"] == nil
            ? (try? cachedSnapshot(params: params)).flatMap { $0.scope == nil ? $0 : nil }
            : nil
        let verification = action["verification"] as? [String: Any]
        let typed = verification?["state"] as? String == "verified" && verification?["property"] as? String == "focusedText"
            ? last.flatMap(focusedRecord) : nil
        var snapshot: Snapshot
        do {
            let after = try observe(params: params)
            if let before, after.showsSameState(as: before) {
                if let changed = try observeLateChange(before: before, params: params) {
                    snapshot = changed
                } else if let failure = unconfirmedActionError {
                    throw ComputerError.coded("accessibility_error", "AXUIElementPerformAction(\(failure.action)) answered with AXError \(failure.error.rawValue) and the window shows no change about a second later, so it most likely did not run. Run computer.observe to check before retrying.")
                } else {
                    // an AX call can succeed and do nothing, as AXPress does on many web controls.
                    action["verification"] = unverifiedAction(reason: "suspected_noop")
                    snapshot = after
                }
            } else if before == nil, let failure = unconfirmedActionError {
                throw ComputerError.coded("accessibility_error", "AXUIElementPerformAction(\(failure.action)) answered with AXError \(failure.error.rawValue); it may still have taken effect. Run computer.observe to check before retrying.")
            } else {
                snapshot = after
            }
        } catch let error as ComputerError where error.code == "window_not_found" || error.code == "window_stale" {
            // Closing a sheet or menu can remove the action's window. The
            // next window needs its own observation and approval.
            throw ComputerError.coded("window_changed", "The selected window is no longer readable after input. Do not repeat it. Run computer.windows and observe the relevant window to verify the result.")
        } catch let error as ComputerError where error.code == "accessibility_error" {
            throw error
        } catch {
            throw ComputerError.coded("action_unconfirmed", "The action may have run. Inspect the selected window again before doing anything else. Never replay an uncertain input.")
        }
        snapshot.typedField = typed
        // read after the observation, which gives a toggle the app applies a few milliseconds later (SwiftUI) time to land.
        if action["verification"] == nil, let toggle = pressedToggle,
           ToggleClickReadback.changed(toggle.element, from: toggle.value, ax: AccessibilityClickReadback()) {
            action["verification"] = verifiedAction(property: "value")
        }
        // measured after the settle reads, since apps that activate themselves on AXPress (Electron, sheet openers) do it a turn later.
        let frontAfter = frontmostObservation(of: app)
        let tookForeground = ForegroundDelivery.tookForeground(
            before: frontBefore,
            after: frontAfter,
            targetWindowID: snapshot.windowId,
            restoreRequested: isForegroundRequest(params)
        )
        action["delivery"] = tookForeground ? "foreground" : "background"
        return render(snapshot, params: params, action: action)
    }

    /// Re-reads the target for about a second, since apps often apply an action on a later run-loop turn.
    /// Returns the observation to report once something changed, or nil if nothing did.
    private func observeLateChange(before: Snapshot, params: [String: JSONValue]) throws -> Snapshot? {
        let quietParams = params.merging(["noScreenshot": .bool(true)]) { _, replacement in replacement }
        let deadline = Date().addingTimeInterval(1)
        while Date() < deadline {
            Thread.sleep(forTimeInterval: 0.2)
            let polled = try observe(params: quietParams)
            if !polled.showsSameState(as: before) {
                if params["noScreenshot"]?.bool == true { return polled }
                return try observe(params: params)
            }
        }
        return nil
    }

    /// Brings the requested window forward for foreground:true, once per request, and returns the params pinned
    /// to that window: raising reorders the window list, so a --window-index could name another window afterwards.
    private func recoverRequestedWindow(params: [String: JSONValue]) throws -> [String: JSONValue] {
        let app = try resolveApp(try requiredString(params, "app"))
        // the window-index cache keys are not per app, so another app's snapshot can sit under the same index.
        let cached = try cachedSnapshot(params: params).flatMap { $0.app.pid == app.pid ? $0 : nil }
        // a stale index fails after the raise, which would take over the user's screen for nothing.
        try requireCachedElements(cached: cached, requestedIndexes: try requestedElementIndexes(params))
        let windows = windowInventory(app: app, appElement: AXUIElementCreateApplication(app.pid)).windows
        let byIndex = try requestedWindowIndex(params).flatMap { index in
            windows.filter { $0.candidate.layer == 0 }.dropFirst(index).first?.candidate.windowId
        }
        // the cached snapshot is the window the agent's element indexes were read from, even if the index now names another.
        let windowId = try requestedWindowId(params) ?? cached?.windowId ?? byIndex
        if params["window_index"] != nil, windowId == nil {
            throw ComputerError.coded("window_not_found", "Choose a listed window before bringing it forward.")
        }
        if windowId == nil, !windows.contains(where: { $0.candidate.layer == 0 }), params["snapshot_id"] == nil {
            // This is an explicitly authorized foreground observation of an app.
            // Pin the read to its PID even when reopening creates a new window.
            _ = try bringRunningAppForward(app, windows: windows)
            var pinned = params
            pinned["app"] = .string("pid:\(app.pid)")
            return pinned
        }
        // App-only recovery never raises an existing readable window.
        guard let windowId else { return params }
        guard let target = windows.first(where: { $0.candidate.windowId == windowId }) else {
            throw ComputerError.coded("window_not_found", "window \(Int(windowId)) of \(app.name) is closed or cannot be read, so nothing was raised; run computer.windows and pick a listed window")
        }
        try recoverWindow(app, target: target)
        // the raise reorders windows and focus, so later reads must not pick the target again; the id wins over
        // the index when both are set, and the index still keys the snapshot cache.
        var pinned = params
        pinned["window_id"] = .number(Double(windowId))
        return pinned
    }

    /// On-screen windows, plus minimized, hidden and other-Space windows that accessibility can still read.
    private func requestManualAccessibility(_ appElement: AXUIElement, app: TargetApp) {
        manualAccessibilityRequests = manualAccessibilityRequests.filter { pidIsLive($0.key) }
        let launched = app.app.launchDate
        let last = manualAccessibilityRequests[app.pid].flatMap { $0.launched == launched ? $0.at : nil }
        // Chromium turns its full tree on 2 s after the last request and each request restarts that wait, so not on
        // every snapshot. Ask again now and then, since VoiceOver turning off drops the mode and it never reads back as on.
        if let last, Date().timeIntervalSince(last) < 30 {
            return
        }
        guard enableManualAccessibility(appElement) else {
            return
        }
        manualAccessibilityRequests[app.pid] = (launched, Date())
        if last == nil {
            // until the full tree is on, AXPress on web content does nothing (measured on Electron 43).
            Thread.sleep(forTimeInterval: 2.5)
        }
    }

    private func windowInventory(app: TargetApp, appElement: AXUIElement) -> WindowInventory {
        let all = WindowCapture.candidates(pid: app.pid, includeOffScreen: true)
        let offScreen = all.filter { !$0.isOnScreen && $0.layer == 0 }
        var elements: [CGWindowID: AXUIElement] = [:]
        var unreadable = Set<CGWindowID>()
        let stageManager = StageManagerWindows.isEnabled
        var status = AXError.success
        var stalled = false
        func mayBeOffStage(_ candidate: WindowCandidate) -> Bool {
            stageManager && candidate.layer == 0 && StageManagerWindows.mayBeThumbnail(candidate.bounds)
        }
        if !offScreen.isEmpty || all.contains(where: mayBeOffStage) {
            var listed: CFTypeRef?
            status = AXUIElementCopyAttributeValue(appElement, kAXWindowsAttribute as CFString, &listed)
            for window in (listed as? [AXUIElement]) ?? [] {
                let readStart = CFAbsoluteTimeGetCurrent()
                if let id = windowNumber(window) {
                    elements[id] = window
                } else if CFAbsoluteTimeGetCurrent() - readStart >= Double(AccessibilityMessaging.timeoutSeconds) * 0.9 {
                    // an app that stalls after listing its windows costs each read the messaging timeout while the request lock is held.
                    stalled = true
                    break
                }
            }
        }
        if !offScreen.isEmpty {
            let unlisted = offScreen.map(\.windowId).filter { elements[$0] == nil }
            // closed windows the app keeps belong to no Space; without SkyLight, try them all.
            let inSpaces = WindowSpaces.windowsInAnySpace(unlisted) ?? Set(unlisted)
            // kAXWindowsAttribute leaves out windows on other Spaces; skip the lookup when the app stopped answering.
            if status != .cannotComplete, !stalled {
                // the app still returns its main and focused window from another Space, which the remote-token
                // scan misses until something has read that window once.
                for attribute in [kAXMainWindowAttribute, kAXFocusedWindowAttribute] where !inSpaces.isSubset(of: elements.keys) {
                    if let window = copyElement(appElement, attribute), let id = windowNumber(window), inSpaces.contains(id) {
                        elements[id] = window
                    }
                }
                let live = Set(all.map(\.windowId))
                let wanted = inSpaces.subtracting(elements.keys)
                elements.merge(offscreenWindows(pid: app.pid, windowIds: wanted, live: live)) { listed, _ in listed }
            }
            unreadable = inSpaces.subtracting(elements.keys)
        }
        var appHidden: Bool?
        /// The window at its accessibility frame, since CoreGraphics reports an off-stage window at its strip thumbnail.
        func offStage(_ candidate: WindowCandidate, _ element: AXUIElement) -> ObservableWindow? {
            guard mayBeOffStage(candidate), let frame = absoluteFrame(element),
                  StageManagerWindows.isOffStage(windowServerBounds: candidate.bounds, accessibilityFrame: frame)
            else { return nil }
            var window = candidate
            window.bounds = frame
            window.isOnScreen = false
            return ObservableWindow(candidate: window, element: element, visibility: .offStage(inStrip: candidate.isOnScreen))
        }
        let windows = all.compactMap { candidate -> ObservableWindow? in
            if candidate.isOnScreen {
                let element = elements[candidate.windowId]
                return element.flatMap { offStage(candidate, $0) } ?? ObservableWindow(candidate: candidate, element: element, visibility: .onScreen)
            }
            guard candidate.layer == 0, let element = elements[candidate.windowId] else { return nil }
            let visibility: WindowVisibility
            if boolAttribute(element, kAXMinimizedAttribute as String) == true {
                visibility = .minimized
            } else {
                if appHidden == nil { appHidden = boolAttribute(appElement, kAXHiddenAttribute as String) == true }
                // Stage Manager takes windows past the visible strip off screen, still at their thumbnail's bounds.
                if appHidden != true, let window = offStage(candidate, element) { return window }
                visibility = appHidden == true ? .appHidden : .offscreen
            }
            return ObservableWindow(candidate: candidate, element: element, visibility: visibility)
        }
        return WindowInventory(windows: windows, unreadableOffscreen: unreadable, windowIds: Set(all.map(\.windowId)))
    }

    private func offscreenWindows(pid: pid_t, windowIds: Set<CGWindowID>, live: Set<CGWindowID>) -> [CGWindowID: AXUIElement] {
        var lookups = offscreenLookups[pid] ?? OffscreenLookups()
        lookups.elements = lookups.elements.filter { live.contains($0.key) && windowNumber($0.value) == $0.key }
        lookups.misses = lookups.misses.filter { live.contains($0.key) }
        let wanted = windowIds.filter { id in
            lookups.elements[id] == nil && lookups.misses[id].map { Date().timeIntervalSince($0) >= 10 } ?? true
        }
        if !wanted.isEmpty {
            let found = RemoteAccessibilityWindows.windows(pid: pid, wanted: wanted)
            for id in wanted {
                if let element = found[id] {
                    lookups.elements[id] = element
                } else {
                    lookups.misses[id] = Date()
                }
            }
        }
        offscreenLookups = offscreenLookups.filter { pidIsLive($0.key) }
        offscreenLookups[pid] = lookups
        return lookups.elements.filter { windowIds.contains($0.key) }
    }

    private func observe(params: [String: JSONValue]) throws -> Snapshot {
        let query = try requiredString(params, "app")
        let windowId = try requestedWindowId(params)
        let windowIndex = try requestedWindowIndex(params)
        let app = try resolveApp(query)
        let subtree = try requestedSubtree(params: params, app: app)
        // A page beyond the initial walk, and an action on it, must be able to
        // reach the same control even if the window is one flat list.
        let offset = Int(params["offset"]?.number ?? 0)
        let end = offset + Int(params["max_elements"]?.number ?? 200)
        let previousCount = params["snapshot_id"] == nil ? 0 : last?.elements.count ?? 0
        let scanLimit = params["query"] != nil ? ControlTree.maxNodes :
            min(ControlTree.maxNodes, max(1200, previousCount, end + 1))
        let snapshot = try buildSnapshot(
            app: app,
            scanLimit: scanLimit,
            includeScreenshot: params["noScreenshot"]?.bool != true,
            screenshotOptions: screenshotOptions(params),
            windowId: subtree.map(\.base.windowId) ?? windowId,
            windowIndex: subtree == nil ? windowIndex : nil,
            subtree: subtree,
            previousSnapshot: { [last, issued] id in
                if let last, last.app.pid == app.pid, last.windowId == id { return last }
                return issued.first { $0.snapshot.app.pid == app.pid && $0.snapshot.windowId == id }?.snapshot
            }
        )
        last = snapshot.withoutScreenshotPayload()
        return snapshot
    }

    /// Resolves `rootElementIndex` against this caller's last snapshot of the window, whose indexes it extends.
    private func requestedSubtree(params: [String: JSONValue], app: TargetApp) throws -> (root: Control, base: Snapshot)? {
        guard let rootIndex = try optionalInteger(params, "rootElementIndex") else { return nil }
        guard let base = try cachedSnapshot(params: params), base.app.pid == app.pid else {
            throw ComputerError.coded("element_not_found", "element needs a computer.observe snapshot of this app/window first")
        }
        return (try element(base, rootIndex), base)
    }

    private func cachedSnapshot(params: [String: JSONValue]) throws -> Snapshot? {
        guard let last, let window = try requestedWindowId(params), last.windowId == window,
              params["app"]?.string == "pid:\(last.app.pid)" else { return nil }
        return last
    }

    private func currentSnapshot(params: [String: JSONValue], needsFocus: Bool = false) throws -> Snapshot {
        let cached = try cachedSnapshot(params: params)
        let requestedIndexes = try requestedElementIndexes(params)
        let observeParams = params.merging(["noScreenshot": .bool(true)]) { _, replacement in replacement }
        // elements read with element, focused ones included, may lie past the whole-window node limit,
        // so only their subtree can re-find them.
        if let scope = cached?.scope,
           requestedIndexes.isEmpty ? needsFocus : requestedIndexes.allSatisfy(scope.walkedIndexes.contains),
           let scoped = try? observe(params: observeParams.merging(["rootElementIndex": .number(Double(scope.rootIndex))]) { _, replacement in replacement }),
           !requestedIndexes.isEmpty || scoped.focusedElementId != nil {
            try validateRequestedElements(cached: cached, current: scoped, requestedIndexes: requestedIndexes)
            return scoped
        }
        // cached AX frames can be stale after a window move or resize, and
        // stale geometry can turn an intended action into a misclick.
        let snapshot = try observe(params: observeParams)
        if let cached, params["x"] != nil || params["from_x"] != nil,
           (cached.windowBounds.size != snapshot.windowBounds.size || cached.windowTitle != snapshot.windowTitle) {
            throw ComputerError.coded("snapshot_stale", "The window changed. Inspect the current screenshot before using a point.")
        }
        try validateRequestedElements(cached: cached, current: snapshot, requestedIndexes: requestedIndexes)
        return snapshot
    }

    private func currentKeyboardSnapshot(params: [String: JSONValue]) throws -> Snapshot {
        let prior = last
        var current = try currentSnapshot(params: params, needsFocus: true)
        // Targeted AX insertion does not depend on the key window. Key events must
        // still belong to this window after the approval UI or a Chromium redraw.
        if params["element"] != nil && params["if_empty"]?.bool != true { return current }
        let application = AXUIElementCreateApplication(current.app.pid)
        var focused = focusedElement(appElement: application)
        // A Chromium redraw can leave AXFocusedUIElement empty for a frame.
        // Re-read once while the very same control is still in the key window.
        // Never set focus or send keys to recover a missing recipient.
        if focused == nil, let original = prior.flatMap(focusedRecord),
           let field = current.elements[original.index], !field.disabled,
           CFEqual(field.element, original.element), field.signature == original.signature,
           current.focusedElementId == nil || current.focusedElementId == original.index,
           focusedWindowId(of: current.app) == current.windowId {
            Thread.sleep(forTimeInterval: 0.05)
            guard !ScreenLock.isLocked() else { throw ComputerError.screenLocked }
            if current.focusedElementId == nil {
                current = try currentSnapshot(params: params, needsFocus: true)
            }
            focused = focusedElement(appElement: application)
            guard let recovered = focused, let fresh = focusedRecord(current),
                  CFEqual(recovered, original.element), CFEqual(fresh.element, recovered),
                  fresh.signature == original.signature else {
                throw ComputerError.coded("focus_changed", "The original input did not regain focus. No keys were sent.")
            }
        }
        let recipient = focused.flatMap(containingWindow) ?? copyElement(application, kAXFocusedWindowAttribute as String)
        let keyWindow = recipient.flatMap(windowNumber)
        if !isForegroundRequest(params), let prior, let original = focusedRecord(prior),
           !AXSnapshotReader().isSecureTextElement(original.element),
           !current.windowVisibility.takesBackgroundKeys || (keyWindow != nil && keyWindow != current.windowId) {
            try validateRequestedElements(cached: prior, current: current, requestedIndexes: [original.index])
            // Preserve the original recipient for comparison after activation.
            last = prior
            throw current.windowVisibility.takesBackgroundKeys ? ForegroundNeeded.keyWindow : ForegroundNeeded.windowVisibility
        }
        guard let focused, !AXSnapshotReader().isSecureTextElement(focused), keyWindow == current.windowId else {
            throw ComputerError.coded("focus_changed", "Check the current window. Use computer.focus on the observed input before typing.")
        }
        if let prior, let oldID = prior.focusedElementId, let old = prior.elements[oldID],
           !CFEqual(old.element, focused) {
            guard let fresh = focusedRecord(current), CFEqual(fresh.element, focused), fresh.signature == old.signature,
                  fresh.localFrame == old.localFrame, fresh.localFrame != nil else {
                throw ComputerError.coded("focus_changed", "Focus moved to another control. Inspect the window and focus the intended field.")
            }
        }
        return current
    }

    private func requestedElementIndexes(_ params: [String: JSONValue]) throws -> [Int] {
        try ["element", "from_element", "to_element"].compactMap { key -> Int? in
            guard params[key]?.number != nil else { return nil }
            return try optionalInteger(params, key)
        }
    }

    private func requireCachedElements(cached: Snapshot?, requestedIndexes: [Int]) throws {
        guard !requestedIndexes.isEmpty else { return }
        guard let cached else {
            throw ComputerError.coded("element_not_found", "element indexes require a fresh computer.observe snapshot for this app/window")
        }
        for index in requestedIndexes where cached.elements[index] == nil {
            throw ComputerError.coded("snapshot_stale", "element \(index) is stale; run computer.observe again and use a fresh element index")
        }
    }

    private func validateRequestedElements(cached: Snapshot?, current: Snapshot, requestedIndexes: [Int]) throws {
        try requireCachedElements(cached: cached, requestedIndexes: requestedIndexes)
        guard let cached else { return }
        for index in requestedIndexes {
            // a subtree read also carries the window's earlier records, which prove nothing about the element now.
            guard let expected = cached.elements[index],
                  let actual = current.elements[index],
                  current.scope?.walkedIndexes.contains(index) ?? true
            else {
                throw ComputerError.coded("snapshot_stale", "element \(index) is stale; run computer.observe again and use a fresh element index")
            }
            guard expected.signature == actual.signature else {
                throw ComputerError.coded("snapshot_stale", "element \(index) changed since the last snapshot; run computer.observe again and use a fresh element index")
            }
        }
    }

    private func ensureWindowStillAvailable(_ snapshot: Snapshot) throws {
        guard WindowCapture.candidates(pid: snapshot.app.pid).contains(where: { $0.windowId == snapshot.windowId }) else {
            throw ComputerError.coded("window_stale", "window \(Int(snapshot.windowId)) is no longer available; run computer.observe again to refresh the target window")
        }
    }

    /// Without `includingWindowlessAccessoryApps`, apps without a Dock icon are listed only while they show a window,
    /// since they include dozens of windowless system agents; resolving still finds one whose window is minimized or hidden.
    private func listApps(includingWindowlessAccessoryApps: Bool = false) -> [TargetApp] {
        var seen = Set<String>()
        let accessoryWindowOwners = includingWindowlessAccessoryApps ? nil : WindowCapture.ownersOfStandardWindows()
        return NSWorkspace.shared.runningApplications
            .filter { app in
                guard !app.isTerminated, app.processIdentifier != getppid(), app.processIdentifier != getpid(), !blockedBundleIds.contains(app.bundleIdentifier ?? "") else { return false }
                if app.activationPolicy == .regular { return true }
                guard app.activationPolicy == .accessory else { return false }
                return accessoryWindowOwners?.contains(app.processIdentifier) ?? true
            }
            .compactMap { app in
                guard let name = app.localizedName, !name.isEmpty else { return nil }
                let pid = app.processIdentifier
                guard pid > 0, pidIsLive(pid) else { return nil }
                let key = (app.bundleIdentifier ?? "pid:\(pid)").lowercased()
                guard seen.insert(key).inserted else { return nil }
                return TargetApp(name: name, bundleId: app.bundleIdentifier, pid: pid, app: app)
            }
            .sorted { lhs, rhs in
                if lhs.app.isActive != rhs.app.isActive {
                    return lhs.app.isActive && !rhs.app.isActive
                }
                return lhs.name.localizedCaseInsensitiveCompare(rhs.name) == .orderedAscending
            }
    }

    private func renderListedApp(_ app: TargetApp) -> [String: Any] {
        [
            "name": app.name,
            "bundle_id": jsonNullable(app.bundleId),
            "pid": Int(app.pid),
            "accessory": app.app.activationPolicy == .accessory,
            "isRunning": true,
            "lastUsedAt": NSNull(),
            "useCount": NSNull(),
        ]
    }

    private func providerHandshake() -> [String: Any] {
        [
            "platform": "darwin",
            "provider": "portal-computer",
            "providerVersion": "1.0.0",
            "protocolVersion": 1,
            "supports": [
                "apps": [
                    "list": true,
                    "bundleIds": true,
                    "pids": true,
                    "launch": true,
                ],
                "windows": [
                    "list": true,
                    "targetById": true,
                    "targetByIndex": true,
                    "focus": true,
                    "moveResize": false,
                ],
                "observation": [
                    "screenshot": true,
                    "treeDiff": true,
                    "subtree": true,
                    "annotatedScreenshot": false,
                    "elementFrames": true,
                    "ocr": false,
                    "disabledState": true,
                ],
                "actions": [
                    "click": true,
                    "typeText": true,
                    "typeTextElement": true,
                    "pressKey": true,
                    "hotkey": true,
                    "pasteText": true,
                    "scroll": true,
                    "drag": true,
                    "setValue": true,
                    "performAction": true,
                ],
                "surfaces": [
                    "menus": false,
                    "dialogs": false,
                    "dock": false,
                    "menubar": false,
                ],
                "input": [
                    "background": WindowInput.isAvailable,
                ],
            ],
        ]
    }

    private func resolveApp(_ query: String) throws -> TargetApp {
        let trimmed = query.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else {
            throw ComputerError.coded("invalid_argument", "app query must not be empty")
        }
        if let pid = parsePid(trimmed) {
            if let app = appByPid(pid) {
                try rejectBlockedApp(app)
                return app
            }
            throw ComputerError.coded("app_not_found", "app '\(trimmed)' not found")
        }
        if blockedBundleIds.contains(trimmed) {
            throw ComputerError.coded("app_blocked", "app '\(trimmed)' is blocked for safety")
        }
        let matching = listApps(includingWindowlessAccessoryApps: true).filter { matches($0, query: trimmed) }
        // a name query should pick the app over a same-named helper without a Dock icon, even an active one.
        if let app = matching.first(where: { $0.app.activationPolicy == .regular }) ?? matching.first {
            try rejectBlockedApp(app)
            return app
        }
        throw ComputerError.coded("app_not_found", "app '\(trimmed)' not found")
    }

    private func rejectBlockedApp(_ app: TargetApp) throws {
        if let bundle = app.bundleId, blockedBundleIds.contains(bundle) {
            throw ComputerError.coded("app_blocked", "app '\(bundle)' is blocked for safety")
        }
    }

    private func launchApp(params: [String: JSONValue]) throws -> [String: Any] {
        let query = try requiredString(params, "app").trimmingCharacters(in: .whitespacesAndNewlines)
        let activate = params["activate"]?.bool == true
        // A running process may have no open window. Only an explicit
        // activation may raise an existing window or send a reopen event.
        var running = listApps(includingWindowlessAccessoryApps: true).first { matches($0, query: query) }
        let url = running?.app.bundleURL ?? installedApplicationURL(query)
        if running == nil, let url, let bundleId = Bundle(url: url)?.bundleIdentifier {
            if blockedBundleIds.contains(bundleId) {
                throw ComputerError.coded("app_blocked", "app '\(bundleId)' is blocked for safety")
            }
            if let instance = NSRunningApplication.runningApplications(withBundleIdentifier: bundleId)
                .first(where: { !$0.isTerminated }) {
                running = appByPid(instance.processIdentifier)
            }
        }
        if let running {
            try rejectBlockedApp(running)
            if !activate { return renderLaunch(running, launched: false) }
            let inventory = windowInventory(app: running, appElement: AXUIElementCreateApplication(running.pid))
            let reopened = try bringRunningAppForward(running, windows: inventory.windows)
            return renderLaunch(running, launched: false, reopenRequested: reopened)
        }
        guard let url else {
            throw ComputerError.coded("app_not_found", "app '\(query)' is not running and no installed app has that name or bundle ID")
        }
        let pid = try openApplication(at: url, query: query, activate: activate)
        guard let app = appByPid(pid) else {
            throw ComputerError.coded("app_launch_failed", "'\(query)' exited right after it launched")
        }
        // Launch Services reports the app once it checks in; activation, asked for or not, lands after it finishes launching.
        let deadline = Date().addingTimeInterval(5)
        while !app.app.isFinishedLaunching, !app.app.isTerminated, Date() < deadline {
            Thread.sleep(forTimeInterval: 0.05)
        }
        if app.app.isTerminated {
            throw ComputerError.coded("app_launch_failed", "'\(query)' quit while it was starting")
        }
        return renderLaunch(app, launched: true)
    }

    /// A tray app can retain WindowServer surfaces after withdrawing its last AX
    /// window. Activating that process cannot deliver the app's reopen event.
    private func bringRunningAppForward(_ app: TargetApp, windows: [ObservableWindow]) throws -> Bool {
        let window = windows.first { $0.candidate.layer == 0 && $0.candidate.isOnScreen }
            ?? windows.first { $0.candidate.layer == 0 }
        if window == nil, let url = app.app.bundleURL, app.app.isFinishedLaunching {
            guard !app.app.isTerminated else { throw ComputerError.coded("app_not_found", "The selected app exited.") }
            guard !ScreenLock.isLocked() else { throw ComputerError.screenLocked }
            let pid = try openApplication(at: url, query: app.name, activate: true)
            guard pid == app.pid, !app.app.isTerminated else {
                throw ComputerError.coded("window_changed", "The application process changed while reopening. Run computer.windows again.")
            }
            return true
        }
        if let window { try recoverWindow(app, target: window) }
        return false
    }

    private func openApplication(at url: URL, query: String, activate: Bool) throws -> pid_t {
        do {
            return try BlockingAsync.run(timeout: 30, timeoutMessage: "launching '\(query)' timed out") {
                let configuration = NSWorkspace.OpenConfiguration()
                configuration.activates = activate
                return try await NSWorkspace.shared.openApplication(at: url, configuration: configuration).processIdentifier
            }
        } catch let error as ComputerError {
            throw error
        } catch {
            throw ComputerError.coded("app_launch_failed", "could not launch '\(query)': \(error.localizedDescription)")
        }
    }

    private func renderLaunch(_ app: TargetApp, launched: Bool, reopenRequested: Bool = false) -> [String: Any] {
        // measured, not taken from the request; an app may activate itself however it was started.
        let frontmost = NSWorkspace.shared.frontmostApplication?.processIdentifier == app.pid
        let windows = WindowCapture.candidates(pid: app.pid).filter { $0.layer == 0 }
        var result: [String: Any] = [
            "app": ["name": app.name, "bundle_id": jsonNullable(app.bundleId), "pid": Int(app.pid)],
            "launched": launched,
            "reopenRequested": reopenRequested,
            "hasOnScreenWindow": !windows.isEmpty,
            "delivery": frontmost ? "foreground" : "background",
        ]
        // Only preview a known window of the launched app. If it is still opening,
        // the first observation will supply the target instead.
        if windows.count == 1, let only = windows.first, only.isOnScreen {
            result["previewWindowId"] = Int(only.windowId)
        } else if frontmost, let id = focusedWindowId(of: app), windows.contains(where: { $0.windowId == id }) {
            result["previewWindowId"] = Int(id)
        }
        return result
    }

    private func listWindows(params: [String: JSONValue]) throws -> [String: Any] {
        let app = try resolveApp(try requiredString(params, "app"))
        let appElement = AXUIElementCreateApplication(app.pid)
        let inventory = windowInventory(app: app, appElement: appElement)
        let listed = inventory.windows.filter { $0.candidate.layer == 0 }
        // without Screen Recording, CoreGraphics leaves out other apps' window titles; accessibility still reads them.
        var accessibilityTitles: [CGWindowID: String] = [:]
        let untitled = listed.filter { $0.candidate.title == nil }
        if !untitled.isEmpty {
            // a hung app costs each read the messaging timeout while the request lock is held, so one such read ends the scan.
            let deadline = CFAbsoluteTimeGetCurrent() + Double(AccessibilityMessaging.timeoutSeconds) * 0.9
            // an other-Space window's element comes from the inventory; the app's window list leaves it out.
            for window in untitled where CFAbsoluteTimeGetCurrent() < deadline {
                if let element = window.element, let title = stringAttribute(element, kAXTitleAttribute as String) {
                    accessibilityTitles[window.candidate.windowId] = title
                }
            }
            let missing = Set(untitled.map(\.candidate.windowId)).subtracting(accessibilityTitles.keys)
            if !missing.isEmpty, CFAbsoluteTimeGetCurrent() < deadline {
                for window in copyArray(appElement, kAXWindowsAttribute as String) ?? [] where CFAbsoluteTimeGetCurrent() < deadline {
                    if let id = windowNumber(window), missing.contains(id), let title = stringAttribute(window, kAXTitleAttribute as String) {
                        accessibilityTitles[id] = title
                    }
                }
            }
        }
        let windows = listed
            .enumerated()
            .map { index, window -> [String: Any] in
                let candidate = window.candidate
                let title: String = candidate.title ?? accessibilityTitles[candidate.windowId] ?? ""
                return [
                    "index": index,
                    "app": [
                        "name": app.name,
                        "bundle_id": jsonNullable(app.bundleId),
                        "pid": Int(app.pid),
                    ],
                    "id": Int(candidate.windowId),
                    "title": title,
                    "x": Int(candidate.bounds.origin.x.rounded()),
                    "y": Int(candidate.bounds.origin.y.rounded()),
                    "width": Int(candidate.bounds.width.rounded()),
                    "height": Int(candidate.bounds.height.rounded()),
                    "isMinimized": window.visibility == .minimized,
                    "isOffscreen": window.visibility != .onScreen,
                    "screenIndex": jsonNullable(screenIndex(for: candidate.bounds)),
                    "isMain": NSNull(),
                    "platform": [
                        "layer": candidate.layer,
                        "alpha": candidate.alpha,
                    ],
                ]
            }
        return [
            "app": renderListedApp(app),
            "unreadableOffscreenCount": inventory.unreadableOffscreen.count,
            "windows": windows,
        ]
    }

    private func appByPid(_ pid: pid_t) -> TargetApp? {
        guard pid != getppid(), pid != getpid() else { return nil }
        // The first window can be published before Launch Services exposes the
        // new PID to a helper that was already running. Never substitute another app.
        let deadline = Date().addingTimeInterval(0.6)
        while pidIsLive(pid) {
            if let app = NSRunningApplication(processIdentifier: pid), !app.isTerminated,
               let name = app.localizedName {
                return TargetApp(name: name, bundleId: app.bundleIdentifier, pid: pid, app: app)
            }
            if Date() >= deadline { break }
            Thread.sleep(forTimeInterval: 0.05)
        }
        return nil
    }

    private func buildSnapshot(
        app: TargetApp,
        scanLimit: Int,
        includeScreenshot: Bool,
        screenshotOptions: ScreenshotOptions,
        windowId: CGWindowID?,
        windowIndex: Int?,
        subtree: (root: Control, base: Snapshot)?,
        previousSnapshot: (CGWindowID) -> Snapshot?
    ) throws -> Snapshot {
        guard accessibilityTrustedSettled() else {
            // the lock can start mid-request, and macOS reports Accessibility as untrusted behind it.
            if ScreenLock.isLocked() {
                throw ComputerError.screenLocked
            }
            // agents retry failed observations. Only the explicit setup flow
            // should open macOS privacy prompts/settings; runtime calls stay quiet.
            throw ComputerError.accessibilityUntrusted(
                "Being needs Accessibility permission. Run `computer.permissions` or open macOS Privacy & Security, grant Accessibility to Being, then retry."
            )
        }
        let appElement = AXUIElementCreateApplication(app.pid)
        var role: CFTypeRef?
        let probeStart = CFAbsoluteTimeGetCurrent()
        // a hung app costs one timeout per AX read; walking it anyway held the request lock for every agent until the 60 s RPC timeout.
        if AccessibilityMessaging.timedOut(AXUIElementCopyAttributeValue(appElement, kAXRoleAttribute as CFString, &role), since: probeStart) {
            throw AccessibilityMessaging.appNotResponding(app.name)
        }
        if app.needsManualAccessibilityMode {
            requestManualAccessibility(appElement, app: app)
        }
        var inventory = windowInventory(app: app, appElement: appElement)
        // Launch Services can finish before the first window exists. Refresh
        // the window list for an unpinned read only, always on the same PID.
        if windowId == nil, windowIndex == nil, inventory.windows.isEmpty {
            let deadline = ProcessInfo.processInfo.systemUptime + 1.5
            while inventory.windows.isEmpty && ProcessInfo.processInfo.systemUptime < deadline {
                Thread.sleep(forTimeInterval: 0.1)
                if ScreenLock.isLocked() { throw ComputerError.screenLocked }
                guard !app.app.isTerminated else {
                    throw ComputerError.coded("app_not_found", "The app exited before its window became available.")
                }
                inventory = windowInventory(app: app, appElement: appElement)
            }
        }
        let observable = inventory.windows
        let focused = try focusedWindow(appElement: appElement, app: app, inventory: inventory)
        let focusedTitle = stringAttribute(focused, kAXTitleAttribute as String) ?? app.name
        let canCaptureScreenshot = includeScreenshot && canCaptureScreen()
        guard let capture = WindowCapture.resolve(
            candidates: observable.map(\.candidate),
            titleHint: focusedTitle,
            windowId: windowId,
            windowIndex: windowIndex,
            captureImage: canCaptureScreenshot
        ) else {
            if let windowId, inventory.unreadableOffscreen.contains(windowId) {
                throw unreadableOffscreenError(app)
            }
            let reason = windowId != nil || windowIndex != nil ? "no window matching the requested selector; run computer.windows and pick a listed one" : "no window to observe"
            throw ComputerError.coded("window_not_found", "app '\(app.name)' has \(reason)")
        }
        let target = observable.first { $0.candidate.windowId == capture.windowId }
        let visibility = target?.visibility ?? .onScreen
        guard let window = target?.element ?? matchingWindow(appElement: appElement, capture: capture, focused: focused, explicitTarget: windowId != nil || windowIndex != nil) else {
            throw ComputerError.coded("window_not_found", "could not match accessibility window to requested window; run computer.observe again or retry without a window selector")
        }
        // a window first read after a large tree walk gets a remote-token id past the lookup's range, so keep the element
        // for when the window moves to another Space.
        offscreenLookups = offscreenLookups.filter { pidIsLive($0.key) }
        var lookups = offscreenLookups[app.pid] ?? OffscreenLookups()
        lookups.elements = lookups.elements.filter { inventory.windowIds.contains($0.key) }
        lookups.elements[capture.windowId] = window
        offscreenLookups[app.pid] = lookups
        let title = stringAttribute(window, kAXTitleAttribute as String) ?? capture.title ?? app.name
        let renderer = ControlTree(
            scanLimit: scanLimit,
            windowBounds: capture.bounds,
            focused: focusedElement(appElement: appElement),
            compactBrowserTabs: app.isKnownBrowser
        )
        if let subtree {
            guard let ancestors = ancestorChain(of: subtree.root.element, in: window) else {
                throw ComputerError.coded("element_not_found", "element \(subtree.root.index) is no longer in this window; run computer.observe again and use a fresh element index")
            }
            renderer.render(subtree.root.element, ancestors: ancestors)
        } else {
            renderer.render(window)
        }
        if renderer.appStoppedResponding {
            throw AccessibilityMessaging.appNotResponding(app.name)
        }
        let previous = subtree?.base ?? previousSnapshot(capture.windowId)
        let indexes = renderer.carryOverIndexes(from: previous)
        var elements = renderer.records
        var elementOrder = indexes.order
        if let subtree {
            // elements outside the subtree keep resolving, so the agent can still act on what the whole-window read showed.
            // Re-reading the same subtree replaces its last walk, so rows scrolled away don't pile up.
            let replaced = subtree.base.scope.flatMap { $0.rootIndex == subtree.root.index ? $0.walkedIndexes : nil } ?? []
            let kept = subtree.base.elements.filter { !replaced.contains($0.key) && renderer.records[$0.key] == nil }
            elements = kept.merging(renderer.records) { _, walked in walked }
            elementOrder = subtree.base.elementOrder.filter { kept[$0] != nil } + indexes.order
        }
        // what CoreGraphics captures of an off-stage window is its Stage Manager thumbnail.
        let screenshot = includeScreenshot && !visibility.isOffStage ? capture.screenshotPayload(screenshotOptions) : nil
        let screenshotStatus: ScreenshotStatus = if screenshot != nil {
            .captured
        } else if includeScreenshot && !canCaptureScreenshot {
            .failed("Grant Screen Recording permission to Being or pass screenshot:false to inspect accessibility state only.")
        } else if includeScreenshot && visibility != .onScreen {
            .failed("the window \(visibility.reason), so it has no pixels to capture; the accessibility tree is still current. Pass screenshot:false to skip the capture.")
        } else if includeScreenshot {
            .failed("window screenshot capture returned no image; retry with screenshot:false if accessibility state is sufficient.")
        } else {
            .skipped
        }
        return Snapshot(
            id: UUID().uuidString,
            app: app,
            windowTitle: title,
            windowBounds: capture.bounds,
            windowId: capture.windowId,
            windowLayer: capture.layer,
            windowVisibility: visibility,
            treeText: renderTreeText(app: app, title: title, rootIndex: subtree?.root.index, lines: renderer.lines, focused: renderer.focusedSummary),
            focusedElementId: renderer.focusedElementId,
            screenshot: screenshot,
            screenshotStatus: screenshotStatus,
            screenshotEngine: capture.image?.engine,
            elements: elements,
            elementOrder: elementOrder,
            nextFreshElementIndex: indexes.nextFreshIndex,
            scanLimit: scanLimit,
            truncated: renderer.truncated,
            cutoffParents: renderer.cutoffParents,
            maxDepthReached: renderer.maxDepthReached,
            scope: subtree.map { SnapshotScope(rootIndex: $0.root.index, walkedIndexes: Set(indexes.order)) },
            appWindowIds: observable.filter { $0.visibility == .onScreen }.map(\.candidate.windowId).sorted()
        )
    }

    private func canCaptureScreen() -> Bool {
        // the settle covers a fresh helper's transient denials, so a helper without the grant waits it out once.
        let granted = screenCaptureDenied ? screenCaptureTrusted() : screenCaptureTrustedSettled()
        screenCaptureDenied = !granted
        return granted
    }

    // The complete native tree stays in this session. Pages carry stable indexes,
    // plus ancestor names so matches in two different conversations can be told apart.
    private func render(_ snapshot: Snapshot, params: [String: JSONValue], action: [String: Any]? = nil) -> [String: Any] {
        let offset = Int(params["offset"]?.number ?? 0)
        let limit = Int(params["max_elements"]?.number ?? 200)
        let query = params["query"]?.string?.lowercased() ?? ""
        var matches = 0
        var allMatchesEnabled = true
        var rows = [[String: Any]]()
        var parents = [(depth: Int, index: Int, title: String)]()
        var readableParents = snapshot.cutoffParents
        for index in snapshot.elementOrder {
            if let scope = snapshot.scope, !scope.walkedIndexes.contains(index) { continue }
            // Secure controls were excluded during the walk, before reading any values.
            guard let record = snapshot.elements[index] else { continue }
            let node = record.description
            let name = [node.title, node.label, node.linkText, node.placeholder, node.rowSummary, node.summary]
                .compactMap { $0 }.first { !$0.isEmpty } ?? ""
            let value = node.value ?? ""
            let link = node.webLink
            while let last = parents.last, last.depth >= record.depth { parents.removeLast() }
            defer { parents.append((record.depth, index, String(name.prefix(80)))) }
            if !query.isEmpty {
                let fields = [name, value, node.role, node.label, node.placeholder, node.summary,
                              node.rowSummary, node.roleDescription, node.linkText, link].compactMap { $0 }
                if !(fields + node.traits + record.actions).contains(where: { $0.lowercased().contains(query) }) { continue }
            }
            matches += 1
            if record.disabled { allMatchesEnabled = false }
            guard matches > offset, rows.count < limit else { continue }
            var row: [String: Any] = [
                "index": index, "role": node.role, "name": String(name.prefix(160)),
                "actions": record.actions, "enabled": !record.disabled,
            ]
            if !value.isEmpty { row["value"] = String(value.prefix(400)) }
            if let link { row["url"] = String(link.prefix(512)) }
            if let text = node.linkText, text != name { row["linkText"] = String(text.prefix(160)) }
            if !node.traits.isEmpty { row["traits"] = node.traits }
            if let label = node.label, label != name { row["label"] = String(label.prefix(160)) }
            if let role = node.roleDescription { row["roleDescription"] = role }
            if let summary = node.rowSummary ?? node.summary, summary != name { row["summary"] = String(summary.prefix(240)) }
            if let placeholder = node.placeholder, placeholder != name { row["placeholder"] = String(placeholder.prefix(120)) }
            if let parent = parents.last {
                row["parent"] = parent.index
                readableParents.insert(parent.index)
            }
            if snapshot.cutoffParents.contains(index) { row["hasMoreChildren"] = true }
            if !query.isEmpty {
                let ancestors = parents.filter { !$0.title.isEmpty }.suffix(5)
                readableParents.formUnion(ancestors.map(\.index))
                row["ancestors"] = ancestors.map { ["index": $0.index, "name": $0.title] as [String: Any] }
            }
            if let rect = record.localFrame {
                row["frame"] = ["x": rect.minX, "y": rect.minY, "width": rect.width, "height": rect.height]
            }
            if snapshot.focusedElementId == index { row["focused"] = true }
            rows.append(row)
        }
        let canExtend = query.isEmpty && snapshot.truncated && snapshot.elements.count < ControlTree.maxNodes &&
            !snapshot.maxDepthReached && !rows.isEmpty
        let more = offset + rows.count < matches || canExtend
        var page: [String: Any] = [
            "id": snapshot.id, "app": ["name": snapshot.app.name, "pid": snapshot.app.pid, "bundle_id": snapshot.app.bundleId ?? ""] as [String: Any],
            "window": ["id": snapshot.windowId, "title": snapshot.windowTitle,
                       "x": snapshot.windowBounds.minX, "y": snapshot.windowBounds.minY,
                       "width": snapshot.windowBounds.width, "height": snapshot.windowBounds.height,
                       "isMinimized": snapshot.windowVisibility == .minimized, "isOffscreen": snapshot.windowVisibility != .onScreen,
                       "screenIndex": jsonNullable(screenIndex(for: snapshot.windowBounds)),
                       "platform": ["layer": snapshot.windowLayer]] as [String: Any],
            "coordinateSpace": "window", "elements": rows, "offset": offset, "matchedCount": matches,
            "elementCount": snapshot.scope?.walkedIndexes.count ?? snapshot.elements.count,
            "truncated": more || snapshot.truncated, "scanTruncated": snapshot.truncated,
        ]
        if let focus = snapshot.focusedElementId { page["focusedElementId"] = focus }
        if !query.isEmpty { page["allMatchesEnabled"] = allMatchesEnabled }
        if more { page["nextOffset"] = offset + rows.count }
        if let scope = snapshot.scope { page["rootElement"] = scope.rootIndex }
        // Consecutive filters can expose a row before the final page. Retain
        // it for subtree reads only. A final screenshot rebuilds the tree,
        // so an index alone never proves that it is still the same control.
        var roots = snapshot.cutoffParents
        if let source = params["filter_snapshot_id"]?.string,
           case let .array(indexes) = params["batch_read_indexes"],
           let prior = issued.first(where: { $0.snapshot.id == source }),
           prior.snapshot.app.pid == snapshot.app.pid, prior.snapshot.windowId == snapshot.windowId {
            for value in indexes {
                guard let number = value.number, let index = Int(exactly: number),
                      prior.visible.contains(index) || prior.parents.contains(index),
                      let old = prior.snapshot.elements[index], let current = snapshot.elements[index],
                      old.signature == current.signature, CFEqual(old.element, current.element) else { continue }
                roots.insert(index)
            }
            readableParents.formUnion(roots)
        }
        if !roots.isEmpty || snapshot.truncated { page["subtreeRoots"] = roots.sorted() }
        if snapshot.truncated {
            page["scanLimit"] = snapshot.scanLimit
            page["maxNodes"] = ControlTree.maxNodes
            page["maxDepth"] = ControlTree.maxDepth
            page["maxDepthReached"] = snapshot.maxDepthReached
            page["hint"] = "Read the remaining pages, then computer.observe with snapshot_id and a visible parent element to inspect its children."
        }
        issued.removeAll { $0.snapshot.app.pid == snapshot.app.pid && $0.snapshot.windowId == snapshot.windowId }
        if issued.count >= 32 { issued.removeFirst() }
        issued.append(Observation(snapshot: snapshot.withoutScreenshotPayload(),
                                  visible: Set(rows.compactMap { $0["index"] as? Int }), parents: readableParents))
        var result: [String: Any] = ["snapshot": page, "screenshotStatus": renderScreenshotStatus(snapshot.screenshotStatus, snapshot: snapshot)]
        if let shot = snapshot.screenshot {
            result["screenshot"] = ["data": shot.data, "mimeType": "image/" + shot.format.rawValue]
            result["imageSize"] = ["width": shot.width, "height": shot.height, "pixelsPerPoint": shot.scale] as [String: Any]
        }
        if var action {
            action["targetWindowId"] = snapshot.windowId
            action["verified"] = (action["verification"] as? [String: Any])?["state"] as? String == "verified"
            result["action"] = action
        }
        return result
    }

    private func click(params: [String: JSONValue]) throws -> [String: Any] {
        let snapshot = try currentSnapshot(params: params)
        let button = try mouseButton(params["mouse_button"]?.string)
        let count = try positiveInteger(params["count"]?.number, defaultValue: 1, name: "count")
        guard count <= SyntheticMouseClickDelivery.maxClickCount else {
            throw ComputerError.coded(
                "invalid_argument",
                "clickCount must be at most \(SyntheticMouseClickDelivery.maxClickCount)"
            )
        }
        let modifiers = try parseClickModifiers(params["modifiers"]?.string)
        let foreground = isForegroundRequest(params)
        if let elementIndex = try optionalInteger(params, "element") {
            let record = try element(snapshot, elementIndex)
            try requireEnabled(record, snapshot: snapshot)
            if !foreground {
                try requireNoForegroundEffect(clickEffect(button: button, modifiers: modifiers, on: record.element))
            }
            let readback = AccessibilityClickReadback()
            let plainClick = modifiers.isEmpty && count <= 1 && button == .left
            let unselectedRow = plainClick && RowSelectionClick.isUnselectedRow(record.element, ax: readback)
            let toggleValue = plainClick && !unselectedRow ? ToggleClickReadback.valueBeforePress(record.element, ax: readback) : nil
            if modifiers.isEmpty,
               count <= 1,
               button.hasAccessibilityAction,
               let actionName = try performClickAction(record: record, mouseButton: button) {
                guard unselectedRow else {
                    pressedToggle = toggleValue.map { (record.element, $0) }
                    return actionMetadata(path: "accessibility", actionName: actionName)
                }
                return rowClickMetadata(
                    try RowSelectionClick.confirm(record.element, ax: readback),
                    path: "accessibility",
                    actionName: actionName
                )
            }
            if !foreground {
                try requireBackgroundInputReachable(snapshot)
            }
            let point = try pointerTarget(record, snapshot: snapshot)
            resolvedClickPoint = point
            unfocusedTargetClick = try clickPointer(at: point, button: button, count: count, modifiers: modifiers, snapshot: snapshot, foreground: foreground, element: record.element)
            guard unselectedRow else {
                return actionMetadata(
                    path: "synthetic",
                    fallbackReason: "actionUnsupported",
                    verification: unverifiedAction(reason: "synthetic_input")
                )
            }
            return rowClickMetadata(
                try RowSelectionClick.confirm(record.element, ax: readback),
                path: "synthetic",
                actionName: nil
            )
        }
        if !foreground {
            try requireBackgroundInputReachable(snapshot)
        }
        let point = try coordinatePoint(params: params, xKey: "x", yKey: "y", snapshot: snapshot)
        unfocusedTargetClick = try clickPointer(at: point, button: button, count: count, modifiers: modifiers, snapshot: snapshot, foreground: foreground)
        return actionMetadata(
            path: "synthetic",
            verification: unverifiedAction(reason: "synthetic_input")
        )
    }

    /// The selection reading back on verifies a row click; a row it never selected stays unverified.
    private func rowClickMetadata(_ outcome: RowSelectionClick.Outcome, path: String, actionName: String?) -> [String: Any] {
        let fallbackReason = path == "synthetic" ? "actionUnsupported" : nil
        switch outcome {
        case .selectedByClick:
            return actionMetadata(path: path, actionName: actionName, fallbackReason: fallbackReason, verification: verifiedAction(property: "selection"))
        case let .selectedByWrite(attribute):
            return actionMetadata(path: "accessibility", actionName: attribute, fallbackReason: fallbackReason, verification: verifiedAction(property: "selection"))
        case .unselected:
            // an accessibility click leaves verification to the tree diff, which reports suspected_noop if nothing changed.
            return path == "synthetic"
                ? actionMetadata(path: path, fallbackReason: fallbackReason, verification: unverifiedAction(reason: "synthetic_input"))
                : actionMetadata(path: path, actionName: actionName)
        }
    }

    private func requireEnabled(_ record: Control, snapshot: Snapshot) throws {
        let ax = AccessibilityActionability(pid: snapshot.app.pid)
        let enabled = ElementActionability.waitUntilEnabled(record.element, ax: ax)
        if ax.unanswered { throw AccessibilityMessaging.appNotResponding(snapshot.app.name) }
        guard enabled else { throw notEnabledError(record) }
    }

    /// The screen point a pointer click on the element should use, once it is enabled, in view and on top there.
    private func pointerTarget(_ record: Control, snapshot: Snapshot) throws -> CGPoint {
        // its own wait budget, so time spent enabling or trying AXPress cannot cut short the settle after a scroll.
        let ax = AccessibilityActionability(pid: snapshot.app.pid)
        let target = try ElementActionability.pointerTarget(record.element, windowFrame: snapshot.windowBounds, ax: ax)
        if ax.unanswered { throw AccessibilityMessaging.appNotResponding(snapshot.app.name) }
        switch target {
        case let .ready(point):
            return point
        case .notEnabled:
            throw notEnabledError(record)
        case .noFrame:
            throw ComputerError.coded("element_not_clickable", "element \(record.index) has no clickable frame; no click was sent")
        case let .outOfView(scrolled):
            let reason = scrolled ? "is still out of view after scrolling it into view" : "is out of view and cannot be scrolled into view"
            throw ComputerError.coded("element_not_clickable", "element \(record.index) \(reason), so no click was sent; scroll its container, run computer.observe again and retry")
        case let .covered(by: cover):
            throw ComputerError.coded("element_not_clickable", "element \(record.index) is covered by \(describeElement(cover)), so no click was sent; close or finish what covers it, run computer.observe again and retry")
        }
    }

    private func notEnabledError(_ record: Control) -> ComputerError {
        .coded("element_not_enabled", "element \(record.index) is disabled, so no input was sent; do what enables it first, then run computer.observe and retry once its line no longer lists disabled")
    }

    private func performClickAction(record: Control, mouseButton: MouseButtonSelection) throws -> String? {
        if mouseButton == .right {
            return try performAction(record.element, "AXShowMenu") ? "AXShowMenu" : nil
        }
        for action in ["AXPress", "AXConfirm", "AXOpen"] {
            if try performAction(record.element, action) {
                return action
            }
        }
        return nil
    }

    private func performSecondaryAction(params: [String: JSONValue]) throws -> [String: Any] {
        let snapshot = try currentSnapshot(params: params)
        let record = try element(snapshot, try requiredInteger(params, "element"))
        let requested = try requiredString(params, "action")
        // a custom action keeps its case ("Delete"), so an exact match picks it over AXDelete ("delete").
        let action = record.actions.first { ControlPresentation.prettyAction($0) == requested }
            ?? record.actions.first { ControlPresentation.prettyAction($0).caseInsensitiveCompare(requested) == .orderedSame || $0.caseInsensitiveCompare(requested) == .orderedSame }
        guard let action else {
            throw ComputerError.coded("action_not_supported", "'\(requested)' is not a valid secondary action for element \(record.index)")
        }
        // scrolling a control into view does not operate it.
        if action != "AXScrollToVisible" {
            try requireEnabled(record, snapshot: snapshot)
        }
        if !isForegroundRequest(params) {
            try requireNoForegroundEffect(ForegroundEffect.ofAction(action, target: WindowInput.pressTarget(record.element)))
        }
        switch try sendAction(record.element, action) {
        case .performed:
            break
        case .notOffered:
            throw ComputerError.coded("accessibility_error", "element \(record.index) no longer offers \(action), so nothing was sent; run computer.observe again")
        case let .failed(error):
            // these two say the element is gone or accessibility is off, so nothing ran.
            if error == .invalidUIElement || error == .apiDisabled {
                throw ComputerError.coded("accessibility_error", "AXUIElementPerformAction(\(action)) failed with AXError \(error.rawValue), so nothing ran; run computer.observe again")
            }
            // an app can run an action and still answer with an error (Chrome's AXZoomWindow); a failure made callers run it twice.
            unconfirmedActionError = (action, error)
            return actionMetadata(path: "accessibility", actionName: action, fallbackReason: "actionReportedError")
        }
        return actionMetadata(path: "accessibility", actionName: action)
    }

    private func setValue(params: [String: JSONValue]) throws -> [String: Any] {
        let snapshot = try currentSnapshot(params: params)
        let record = try element(snapshot, try requiredInteger(params, "element"))
        let expected = try requiredStringAllowingEmpty(params, "value")
        try requireEnabled(record, snapshot: snapshot)
        try requireNotFileNameField(record)
        guard isSettable(record.element, kAXValueAttribute as String) else {
            throw ComputerError.coded("value_not_settable", "element \(record.index) is not settable")
        }
        let current = rawAttributeValue(record.element, kAXValueAttribute as String)
        let coercion = AttributeValueCoercion(existingValue: current, requested: expected)
        let result: AXError
        let writeStart = CFAbsoluteTimeGetCurrent()
        switch coercion.writeValue {
        case .string:
            result = AXUIElementSetAttributeValue(record.element, kAXValueAttribute as CFString, expected as CFString)
        case let .integer(value):
            result = AXUIElementSetAttributeValue(record.element, kAXValueAttribute as CFString, NSNumber(value: value))
        case let .double(value):
            result = AXUIElementSetAttributeValue(record.element, kAXValueAttribute as CFString, NSNumber(value: value))
        case let .boolean(value):
            result = AXUIElementSetAttributeValue(record.element, kAXValueAttribute as CFString, value ? kCFBooleanTrue : kCFBooleanFalse)
        }
        if AccessibilityMessaging.timedOut(result, since: writeStart) {
            throw AccessibilityMessaging.unanswered("the value write")
        }
        guard result == .success else {
            throw ComputerError.coded("accessibility_error", "AXUIElementSetAttributeValue failed with \(result.rawValue)")
        }
        let verification: [String: Any]
        let readback = settledValueReadback(record.element) { readback in
            if case .mismatch = coercion.compare(readback: readback) { return false }
            return true
        }
        switch coercion.compare(readback: readback) {
        case .match:
            verification = verifiedAction(property: "value")
        case let .mismatch(actualPreview):
            // a secure field can read back masked, so its value neither disproves the write nor gets shown.
            verification = AXSnapshotReader().isSecureTextElement(record.element)
                ? unverifiedAction(reason: "readback_unsupported")
                : unverifiedAction(reason: "value_mismatch", actualPreview: actualPreview)
        case .unsupported:
            verification = unverifiedAction(reason: "readback_unsupported")
        }
        return actionMetadata(path: "accessibility", actionName: "AXSetValue", verification: verification)
    }

    private func typeText(params: [String: JSONValue]) throws -> [String: Any] {
        let original = last.flatMap(focusedRecord)
        let snapshot = try currentKeyboardSnapshot(params: params)
        let text = try requiredString(params, "text")
        let elementIndex = try optionalInteger(params, "element")
        if params["if_empty"]?.bool == true {
            guard let original, let focused = focusedRecord(snapshot),
                  elementIndex == nil || focused.index == elementIndex,
                  CFEqual(original.element, focused.element), original.signature == focused.signature else {
                throw ComputerError.coded("focus_changed", "Focus the intended field and inspect its contents before inserting a draft.")
            }
            do {
                var action = try insertDraft(text, into: focused.element, snapshot: snapshot, params: params)
                // Both insertion paths already compare the full AX value, even
                // when the field is beyond this page or the visible text is clipped.
                let check = action["verification"] as? [String: Any]
                let matched = check?["state"] as? String == "verified" && check?["property"] as? String == "focusedText"
                action["draftStatus"] = matched ? "verified" : "unconfirmed"
                return action
            } catch DraftGuard.notEmpty {
                var action = actionMetadata(path: "accessibility", verification: unverifiedAction(reason: "not_empty"))
                action["skipped"] = "not_empty"
                action["draftStatus"] = "preserved"
                return action
            }
        }
        if let elementIndex {
            return try typeTextIntoElement(try element(snapshot, elementIndex), text: text)
        }
        let focused = focusedRecord(snapshot)?.element
        if let focused, let verification = try TextInput.replaceSelection(focused, with: text) {
            return actionMetadata(path: "accessibility", actionName: "AXReplaceSelection", verification: verification)
        }
        let insertion = TextInput.Insertion(into: focused, text: text)
        // read before the keys, which can move focus; a focused list or tab acts on them instead of storing them.
        let focusIsControl = focused.map { !WindowInput.isChromiumNode($0) && TypedTextFocus.actsOnTypedKeys(role: stringAttribute($0, kAXRoleAttribute as String)) } ?? false
        try deliverKeys(try withTransportErrors { try WindowInput.textEvents(text) }, snapshot: snapshot, params: params)
        return actionMetadata(
            path: "synthetic",
            actionName: "typeText",
            verification: insertion?.verification() ?? unverifiedAction(reason: focusIsControl ? "focus_not_text_field" : "synthetic_input")
        )
    }

    private func insertDraft(_ text: String, into field: AXUIElement, snapshot: Snapshot, params: [String: JSONValue]) throws -> [String: Any] {
        let application = AXUIElementCreateApplication(snapshot.app.pid)
        func checkEmpty() throws {
            guard !ScreenLock.isLocked() else { throw ComputerError.screenLocked }
            guard let role = stringAttribute(field, kAXRoleAttribute as String),
                  role == kAXTextAreaRole as String || role == kAXTextFieldRole as String,
                  !AXSnapshotReader().isSecureTextElement(field, role: role), !isFileNameField(field),
                  boolAttribute(field, kAXEnabledAttribute as String) == true,
                  isSettable(field, kAXValueAttribute as String) || boolAttribute(field, "AXEditable") == true,
                  let value = rawStringAttribute(field, kAXValueAttribute as String) else {
                throw ComputerError.coded("draft_unreadable", "Cannot verify an editable, non-secure text field. No input was sent.")
            }
            guard let actual = focusedElement(appElement: application), CFEqual(actual, field),
                  let window = containingWindow(actual), windowNumber(window) == snapshot.windowId else {
                throw ComputerError.coded("focus_changed", "The draft recipient changed. No input was sent.")
            }
            // A visible prompt is not evidence on its own. Inspect the actual
            // content nodes again after any key-window handoff.
            guard value.isEmpty || TextInput.Insertion.displaysGeneratedText(field, value: value)
                    || (TextInput.emptyEditorKitField(field, value: value) &&
                        TextInsertionReadback.editorKitContent(value) != text) else {
                throw DraftGuard.notEmpty
            }
        }
        try checkEmpty()
        if !WindowInput.isChromiumNode(field) {
            guard let verification = try TextInput.replaceSelection(field, with: text, onlyIfEmpty: true) else {
                throw ComputerError.coded("draft_unreadable", "Cannot verify an empty editable field. No input was sent.")
            }
            return actionMetadata(path: "accessibility", actionName: "AXReplaceSelection", verification: verification)
        }
        let insertion = TextInput.Insertion(into: field, text: text)
        let events = try withTransportErrors { try WindowInput.textEvents(text) }
        // The key-window handoff can take several frames. Check again inside
        // the delivery scope, immediately before posting the first event.
        try deliverKeys(events, snapshot: snapshot, params: params, beforePosting: checkEmpty)
        return actionMetadata(path: "synthetic", actionName: "typeText",
                              verification: insertion?.verification() ?? unverifiedAction(reason: "synthetic_input"))
    }

    private func typeTextIntoElement(_ record: Control, text: String) throws -> [String: Any] {
        try requireNotFileNameField(record)
        // typing at focus instead would put the text in whatever field has focus, not the requested one.
        if WindowInput.isChromiumNode(record.element) {
            throw ComputerError.coded("value_not_settable", "element \(record.index) is web content, which ignores accessibility text insertion; click it, then run computer.type without element")
        }
        guard isSettable(record.element, kAXValueAttribute as String),
              rawStringAttribute(record.element, kAXValueAttribute as String) != nil
        else {
            throw ComputerError.coded("value_not_settable", "element \(record.index) text is not settable; click it, then run computer.type without element")
        }
        guard let verification = try TextInput.replaceSelection(record.element, with: text, property: "elementText") else {
            throw ComputerError.coded("accessibility_error", "text insertion into element \(record.index) did not confirm; run computer.observe to check the field before retrying")
        }
        // a secure field can read back masked, so its value neither disproves the write nor gets shown.
        if verification["state"] as? String != "verified", AXSnapshotReader().isSecureTextElement(record.element) {
            return actionMetadata(path: "accessibility", actionName: "AXReplaceSelection", verification: unverifiedAction(reason: "readback_unsupported"))
        }
        return actionMetadata(path: "accessibility", actionName: "AXReplaceSelection", verification: verification)
    }

    private func pressKey(params: [String: JSONValue], previous: Snapshot) throws -> [String: Any] {
        let events = try Input.keyEvents(try requiredString(params, "key"))
        if let field = previous.typedField {
            let current = try currentSnapshot(params: params, needsFocus: true)
            let changed = ComputerError.coded("focus_changed", "Cannot confirm the original text field. No key was sent.")
            guard let value = previous.elements[field.index]?.description.value else { throw changed }
            for state in [previous, current] {
                guard state.app.pid == previous.app.pid, state.windowId == previous.windowId,
                      state.focusedElementId == nil || state.focusedElementId == field.index,
                      let fresh = state.elements[field.index], !fresh.disabled,
                      CFEqual(fresh.element, field.element), fresh.signature == field.signature,
                      fresh.description.value == value else { throw changed }
            }
            let application = AXUIElementCreateApplication(current.app.pid)
            func probe() throws -> KeyboardInputSafety.TextFocus {
                guard !ScreenLock.isLocked() else { throw ComputerError.screenLocked }
                let element = field.element
                guard pidAttribute(element) == current.app.pid,
                      containingWindow(element).flatMap(windowNumber) == current.windowId,
                      let role = stringAttribute(element, kAXRoleAttribute as String), role == field.description.role,
                      !AXSnapshotReader().isSecureTextElement(element, role: role),
                      boolAttribute(element, kAXEnabledAttribute as String) == true,
                      stringAttribute(element, kAXValueAttribute as String) == value else { return .changed }
                switch copyElementProbe(application, kAXFocusedUIElementAttribute as String) {
                case .value(let actual): return CFEqual(actual, element) ? .original : .changed
                case .absent:
                    guard focusedWindowId(of: current.app) == current.windowId,
                          role == kAXTextFieldRole as String || role == kAXTextAreaRole as String,
                          rawStringAttribute(element, kAXValueAttribute as String) == value else { return .unavailable }
                    return .absent
                case .unavailable: return .unavailable
                }
            }
            guard try probe() != .changed else { throw changed }
            // A background app receives a temporary key window. Wait for its
            // AX focus inside that scope, immediately before the first event.
            try deliverKeys(events, snapshot: current, params: params) {
                guard try KeyboardInputSafety.settleTextFocus(read: probe, restore: {
                    AXUIElementSetAttributeValue(field.element, kAXFocusedAttribute as CFString, kCFBooleanTrue) == .success
                }) else { throw changed }
            }
        } else {
            let snapshot = try currentKeyboardSnapshot(params: params)
            try deliverKeys(events, snapshot: snapshot, params: params)
        }
        return actionMetadata(
            path: "synthetic",
            actionName: "pressKey",
            verification: unverifiedAction(reason: "synthetic_input")
        )
    }

    private func hotkey(params: [String: JSONValue]) throws -> [String: Any] {
        let snapshot = try currentKeyboardSnapshot(params: params)
        let parsed = try parseKey(try requiredString(params, "key"))
        if parsed.isSelectAll, let focused = focusedRecord(snapshot), TextInput.selectAll(focused.element) {
            return actionMetadata(
                path: "accessibility",
                actionName: "AXSelectAll",
                verification: TextInput.selectionVerification(focused.element)
            )
        }
        try deliverKeys(try Input.keyEvents(parsed), snapshot: snapshot, params: params)
        return actionMetadata(
            path: "synthetic",
            actionName: "hotkey",
            verification: unverifiedAction(reason: "synthetic_input")
        )
    }

    private func pasteText(params: [String: JSONValue]) throws -> [String: Any] {
        let snapshot = try currentKeyboardSnapshot(params: params)
        let text = try requiredString(params, "text")
        let focused = focusedRecord(snapshot)?.element
        if let focused, let verification = try TextInput.replaceSelection(focused, with: text) {
            return actionMetadata(path: "accessibility", actionName: "AXReplaceSelection", verification: verification)
        }
        guard params["clipboard"]?.bool == true else {
            throw ComputerError.coded("unsupported_action", "This control requires clipboard:true for paste. Use computer.type at the focused field to avoid the clipboard.")
        }
        let pasteKeys = try Input.keyEvents("cmd+v")
        if !isForegroundRequest(params) {
            // refuse before the clipboard is replaced, so clipboard history never records text that was not sent.
            try requireBackgroundInputReachable(snapshot, isKeyInput: true)
        }
        let insertion = TextInput.Insertion(into: focused, text: text)
        try Input.withPasteboardText(text) {
            try deliverKeys(pasteKeys, snapshot: snapshot, params: params)
        }
        return actionMetadata(
            path: "clipboard",
            actionName: "paste",
            verification: insertion?.verification() ?? unverifiedAction(reason: "clipboard_paste")
        )
    }

    private func scroll(params: [String: JSONValue]) throws -> [String: Any] {
        let snapshot = try currentSnapshot(params: params)
        let direction = try scrollDirection(try requiredString(params, "direction"))
        let pages = try positiveNumber(params["pages"]?.number, defaultValue: 1, name: "pages")
        let pageCount = pages.rounded() == pages ? boundedInteger(pages, as: Int.self) : nil
        let scrollAX = WindowScroll()
        if let elementIndex = try optionalInteger(params, "element") {
            let record = try element(snapshot, elementIndex)
            let target = enclosingScrollTarget(from: record.element, direction: direction, allowDirectUnverified: true, ax: scrollAX)
            if scrollAX.unanswered { throw AccessibilityMessaging.appNotResponding(snapshot.app.name) }
            if let target, !target.crossedWebArea, let pageCount,
               let result = try runVerifiedPageScroll(
                   scrollArea: target.scrollArea,
                   direction: direction,
                   pageCount: pageCount,
                   snapshot: snapshot,
                   allowUnverifiedAction: target.isDirectElement,
                   ax: scrollAX
               ) {
                return result
            }
            guard let point = center(record.localFrame, in: snapshot.windowBounds) else {
                throw ComputerError.coded("element_not_found", "element \(record.index) has no scrollable frame")
            }
            return try scrollPointerObserved(at: point, direction: direction, pages: pages, pageCount: nil, snapshot: snapshot, params: params, target: target, fallbackReason: "actionUnsupported", ax: scrollAX)
        }
        let point = try coordinatePoint(params: params, xKey: "x", yKey: "y", snapshot: snapshot)
        let target = scrollTargetAtPoint(point, direction: direction, snapshot: snapshot, ax: scrollAX)
        if scrollAX.unanswered { throw AccessibilityMessaging.appNotResponding(snapshot.app.name) }
        return try scrollPointerObserved(at: point, direction: direction, pages: pages, pageCount: pageCount, snapshot: snapshot, params: params, target: target, fallbackReason: nil, ax: scrollAX)
    }

    private func runVerifiedPageScroll(
        scrollArea: AXUIElement,
        direction: ScrollDirection,
        pageCount: Int,
        snapshot: Snapshot,
        allowUnverifiedAction: Bool = false,
        fallbackReason: String? = nil,
        ax: WindowScroll
    ) throws -> [String: Any]? {
        invertedScrollAxes = invertedScrollAxes.filter { pidIsLive($0.key.pid) }
        let cacheKey = ScrollDirectionCacheKey(pid: snapshot.app.pid, windowId: snapshot.windowId, axis: direction.axis)
        let outcome = try ScrollDelivery.performPageScroll(
            scrollArea: scrollArea,
            direction: direction,
            pageCount: pageCount,
            knownInverted: invertedScrollAxes[cacheKey] ?? false,
            allowUnverifiedAction: allowUnverifiedAction,
            ax: ax
        )
        switch outcome {
        case let .moved(actionName, position, verified, detectedInverted):
            if ax.unanswered { throw AccessibilityMessaging.unanswered(actionName) }
            if let detectedInverted { invertedScrollAxes[cacheKey] = detectedInverted }
            return actionMetadata(path: "accessibility", actionName: actionName, fallbackReason: fallbackReason, verification: verified ? verifiedAction(property: "scrollPosition") : nil, scrollPosition: position)
        case let .atBoundary(actionName, position), let .noNetChange(actionName, position):
            return actionMetadata(path: "accessibility", actionName: actionName, fallbackReason: fallbackReason, verification: unverifiedAction(reason: "suspected_noop"), scrollPosition: position)
        case let .wrongDirection(actionName, position):
            return actionMetadata(path: "accessibility", actionName: actionName, fallbackReason: fallbackReason, verification: unverifiedAction(reason: "scroll_direction_mismatch"), scrollPosition: position)
        case .noEffect, .unsupported:
            if ax.unanswered { throw AccessibilityMessaging.appNotResponding(snapshot.app.name) }
            return nil
        }
    }

    private func scrollPointerObserved(
        at point: CGPoint,
        direction: ScrollDirection,
        pages: Double,
        pageCount: Int?,
        snapshot: Snapshot,
        params: [String: JSONValue],
        target: ScrollTarget?,
        fallbackReason: String?,
        ax: WindowScroll
    ) throws -> [String: Any] {
        let before = target.flatMap { ax.scrollBarReading(of: $0.scrollArea, axis: direction.axis) }
        if ax.unanswered { throw AccessibilityMessaging.appNotResponding(snapshot.app.name) }
        try scrollPointer(at: point, direction: direction.rawValue, pages: pages, snapshot: snapshot, params: params)
        guard let target, let before else {
            return actionMetadata(path: "synthetic", fallbackReason: fallbackReason)
        }
        let after = ax.waitForScrollBarChange(of: target.scrollArea, axis: direction.axis, from: before.value, tolerance: before.tolerance())
        if ax.unanswered { throw AccessibilityMessaging.unanswered("scroll") }
        switch ScrollDelivery.classifyPointerScroll(before: before, after: after, direction: direction, crossedWebArea: target.crossedWebArea) {
        case let .verified(position):
            return actionMetadata(path: "synthetic", fallbackReason: fallbackReason, verification: verifiedAction(property: "scrollPosition"), scrollPosition: position)
        case let .wrongDirection(position):
            return actionMetadata(path: "synthetic", fallbackReason: fallbackReason, verification: unverifiedAction(reason: "scroll_direction_mismatch"), scrollPosition: position)
        case let .unchangedNative(position, atBoundary):
            // some native AppKit views ignore background wheel events while accepting AXScroll*ByPage.
            if !atBoundary, let pageCount,
               let fallback = try runVerifiedPageScroll(scrollArea: target.scrollArea, direction: direction, pageCount: pageCount, snapshot: snapshot, fallbackReason: "syntheticNoEffect", ax: ax) {
                return fallback
            }
            return actionMetadata(path: "synthetic", fallbackReason: fallbackReason, verification: unverifiedAction(reason: "suspected_noop"), scrollPosition: position)
        case let .unchangedWeb(position):
            return actionMetadata(path: "synthetic", fallbackReason: fallbackReason, verification: unverifiedAction(reason: "synthetic_input"), scrollPosition: position)
        case .indeterminate:
            return actionMetadata(path: "synthetic", fallbackReason: fallbackReason, verification: unverifiedAction(reason: "synthetic_input"))
        }
    }

    private func scrollTargetAtPoint(_ point: CGPoint, direction: ScrollDirection, snapshot: Snapshot, ax: WindowScroll) -> ScrollTarget? {
        guard let hit = elementAtPoint(point, pid: snapshot.app.pid) else { return nil }
        let recipient = pointerRecipient(of: hit, targetPID: snapshot.app.pid) { WindowCapture.candidates(pid: snapshot.app.pid) }
        guard recipient == .focused(syntheticClickRecipient(pid: snapshot.app.pid, windowId: snapshot.windowId)) else { return nil }
        return enclosingScrollTarget(from: hit, direction: direction, ax: ax)
    }

    private func drag(params: [String: JSONValue]) throws -> [String: Any] {
        let snapshot = try currentSnapshot(params: params)
        let start: CGPoint
        let end: CGPoint
        var fromRecord: Control?
        if let fromIndex = try optionalInteger(params, "from_element"),
           let toIndex = try optionalInteger(params, "to_element") {
            let from = try element(snapshot, fromIndex)
            fromRecord = from
            let to = try element(snapshot, toIndex)
            guard let fromPoint = center(from.localFrame, in: snapshot.windowBounds),
                  let toPoint = center(to.localFrame, in: snapshot.windowBounds)
            else {
                throw ComputerError.coded("element_not_found", "drag element has no frame")
            }
            start = fromPoint
            end = toPoint
        } else {
            start = try coordinatePoint(params: params, xKey: "from_x", yKey: "from_y", snapshot: snapshot)
            end = try coordinatePoint(params: params, xKey: "to_x", yKey: "to_y", snapshot: snapshot)
        }
        guard snapshot.windowBounds.contains(start), snapshot.windowBounds.contains(end) else {
            throw ComputerError.coded("target_changed", "Both drag targets must be visible in the selected window.")
        }
        if isForegroundRequest(params) {
            try requireForegroundPointerTarget(snapshot, at: start)
        } else {
            try requireBackgroundInputReachable(snapshot)
            // the mouse-down lands on whatever is under the start point, which can open a menu over the user.
            guard let startElement = elementAtPoint(start, pid: snapshot.app.pid) ?? fromRecord?.element else {
                throw unidentifiedBackgroundTarget
            }
            _ = try backgroundPointerHit(startElement, snapshot: snapshot)
            try requireNoForegroundEffect(ForegroundEffect.ofPress(WindowInput.pressTarget(startElement)))
        }
        try withTransportErrors {
            try WindowInput.drag(inputTarget(snapshot), from: start, to: end)
        }
        return actionMetadata(path: "synthetic")
    }

    private func element(_ snapshot: Snapshot, _ index: Int) throws -> Control {
        guard let record = snapshot.elements[index], !AXSnapshotReader().isSecureTextElement(record.element) else {
            throw ComputerError.coded("element_not_found", "element \(index) is not in the current cached snapshot for \(snapshot.app.name); run computer.observe again and use a fresh element index")
        }
        return record
    }

    private func focusedRecord(_ snapshot: Snapshot) -> Control? {
        guard let focusedElementId = snapshot.focusedElementId else {
            return nil
        }
        return snapshot.elements[focusedElementId]
    }
}

let blockedBundleIds: Set<String> = [
    "town.beings.portal-desktop", "town.beings.portal-desktop.development", "com.aspect.heart-portal", "com.github.Electron",
    "com.1password.1password",
    "com.1password.safari",
    "com.bitwarden.desktop",
    "com.dashlane.dashlanephonefinal",
    "com.lastpass.LastPass",
    "com.nordsec.nordpass",
    "me.proton.pass.electron",
    "me.proton.pass.catalyst",
]

private func requiredString(_ params: [String: JSONValue], _ key: String) throws -> String {
    guard let value = params[key]?.string, !value.isEmpty else {
        throw ComputerError.coded("invalid_argument", "missing \(key)")
    }
    return value
}

private func requiredStringAllowingEmpty(_ params: [String: JSONValue], _ key: String) throws -> String {
    guard let value = params[key]?.string else {
        throw ComputerError.coded("invalid_argument", "missing \(key)")
    }
    return value
}

private func requiredNumber(_ params: [String: JSONValue], _ key: String) throws -> Double {
    guard let value = params[key]?.number, value.isFinite else {
        throw ComputerError.coded("invalid_argument", "missing \(key)")
    }
    return value
}

private func requiredInteger(_ params: [String: JSONValue], _ key: String) throws -> Int {
    guard let value = boundedInteger(try requiredNumber(params, key), as: Int.self) else {
        throw ComputerError.coded("invalid_argument", "\(key) is out of range")
    }
    return value
}

private func optionalInteger(_ params: [String: JSONValue], _ key: String) throws -> Int? {
    guard let raw = params[key]?.number else { return nil }
    guard let value = boundedInteger(raw, as: Int.self) else {
        throw ComputerError.coded("invalid_argument", "\(key) is out of range")
    }
    return value
}

private func positiveInteger(_ value: Double?, defaultValue: Int, name: String) throws -> Int {
    switch ActionArgumentValidation.positiveInteger(value, defaultValue: defaultValue, name: name) {
    case let .success(value):
        return value
    case let .failure(error):
        throw ComputerError.coded("invalid_argument", error.message)
    }
}

private func positiveNumber(_ value: Double?, defaultValue: Double, name: String) throws -> Double {
    switch ActionArgumentValidation.positiveNumber(value, defaultValue: defaultValue, name: name) {
    case let .success(value):
        return value
    case let .failure(error):
        throw ComputerError.coded("invalid_argument", error.message)
    }
}

private func scrollDirection(_ value: String) throws -> ScrollDirection {
    switch ActionArgumentValidation.scrollDirection(value) {
    case let .success(value):
        return value
    case let .failure(error):
        throw ComputerError.coded("invalid_argument", error.message)
    }
}

private struct ScrollTarget {
    let scrollArea: AXUIElement
    let crossedWebArea: Bool
    let isDirectElement: Bool
}

private func enclosingScrollTarget(
    from start: AXUIElement,
    direction: ScrollDirection,
    allowDirectUnverified: Bool = false,
    ax: WindowScroll
) -> ScrollTarget? {
    var current: AXUIElement? = start
    var crossedWebArea = false
    var selected: (scrollArea: AXUIElement, isDirectElement: Bool)?
    var fallbackScrollArea: (scrollArea: AXUIElement, isDirectElement: Bool)?
    for depth in 0..<64 {
        guard !ax.unanswered, let node = current else { break }
        let role = ax.stringAttribute(node, kAXRoleAttribute as String)
        if role == "AXWebArea" {
            crossedWebArea = true
            if selected != nil { break }
        }
        if selected == nil {
            let isDirectElement = depth == 0
            let nodeActions = ax.availableActions(of: node)
            let hasDirectPageAction = allowDirectUnverified && isDirectElement && nodeActions.contains(direction.pageAction)
            let hasPageAction = nodeActions.contains(direction.pageAction) || nodeActions.contains(direction.opposite.pageAction)
            if role == "AXScrollArea" {
                if hasDirectPageAction || ax.scrollBarElement(of: node, axis: direction.axis) != nil {
                    selected = (scrollArea: node, isDirectElement: isDirectElement)
                    if crossedWebArea { break }
                } else if fallbackScrollArea == nil {
                    fallbackScrollArea = (scrollArea: node, isDirectElement: isDirectElement)
                }
            } else if hasDirectPageAction || (hasPageAction && ax.scrollBarElement(of: node, axis: direction.axis) != nil) {
                selected = (scrollArea: node, isDirectElement: isDirectElement)
                if crossedWebArea { break }
            }
        }
        if AccessibilityWindowRole.isWindow(
            role: role,
            subrole: { ax.stringAttribute(node, kAXSubroleAttribute as String) }
        ) || role == "AXApplication" {
            break
        }
        current = ax.copyElement(node, kAXParentAttribute as String)
    }
    guard let chosen = selected ?? fallbackScrollArea else { return nil }
    return ScrollTarget(scrollArea: chosen.scrollArea, crossedWebArea: crossedWebArea, isDirectElement: chosen.isDirectElement)
}

/// Once the app stops answering, later reads return nothing at once so a hung app costs one timeout, not dozens.
private final class WindowScroll: ScrollDeliveryAccessibility {
    private(set) var unanswered = false

    func availableActions(of element: AXUIElement) -> [String] {
        guard !unanswered else { return [] }
        var value: CFArray?
        let start = CFAbsoluteTimeGetCurrent()
        let result = AXUIElementCopyActionNames(element, &value)
        unanswered = AccessibilityMessaging.timedOut(result, since: start)
        guard result == .success, let value else { return [] }
        return value as? [String] ?? []
    }

    func scrollBarElement(of scrollArea: AXUIElement, axis: ScrollDirection.Axis) -> AXUIElement? {
        let attribute = axis == .vertical ? "AXVerticalScrollBar" : "AXHorizontalScrollBar"
        if let bar = copyElement(scrollArea, attribute) {
            return bar
        }
        guard !unanswered, let children = copyArray(scrollArea, kAXChildrenAttribute as String) else {
            return nil
        }
        let expectedOrientation = axis == .vertical ? "AXVerticalOrientation" : "AXHorizontalOrientation"
        for child in children {
            guard !unanswered else { return nil }
            guard stringAttribute(child, kAXRoleAttribute as String) == "AXScrollBar" else { continue }
            if let orientation = stringAttribute(child, "AXOrientation") {
                if orientation == expectedOrientation {
                    return child
                }
                continue
            }
            if let frame = absoluteFrame(child), !frame.isEmpty, (frame.height >= frame.width) == (axis == .vertical) {
                return child
            }
        }
        return nil
    }

    func scrollBarReading(of element: AXUIElement, axis: ScrollDirection.Axis) -> ScrollBarReading? {
        guard let bar = scrollBarElement(of: element, axis: axis),
              let value = numberAttribute(bar, kAXValueAttribute as String)?.doubleValue,
              value.isFinite
        else {
            return nil
        }
        let minValue = numberAttribute(bar, "AXMinValue")?.doubleValue
        let maxValue = numberAttribute(bar, "AXMaxValue")?.doubleValue
        guard !unanswered else { return nil }
        let resolvedMin = (minValue?.isFinite == true) ? minValue! : 0
        let resolvedMax = (maxValue?.isFinite == true) ? maxValue! : 1
        guard resolvedMax > resolvedMin, (resolvedMin...resolvedMax).contains(value) else { return nil }
        return ScrollBarReading(value: value, minValue: resolvedMin, maxValue: resolvedMax)
    }

    func runAction(_ action: String, on element: AXUIElement) throws -> Bool {
        guard !unanswered else { return false }
        return try performAction(element, action)
    }

    func waitForScrollBarChange(
        of element: AXUIElement,
        axis: ScrollDirection.Axis,
        from previous: Double,
        tolerance: Double
    ) -> ScrollBarReading? {
        var latest: ScrollBarReading?
        var lastChanged: Double?
        let deadline = CFAbsoluteTimeGetCurrent() + 0.25
        _ = PermissionTrustSettling.settle(timeoutMs: 200, intervalMs: 25) {
            guard !unanswered, CFAbsoluteTimeGetCurrent() < deadline else { return true }
            guard let reading = scrollBarReading(of: element, axis: axis) else {
                latest = nil
                return true
            }
            latest = reading
            if abs(reading.value - previous) > tolerance {
                if let settled = lastChanged, abs(reading.value - settled) <= tolerance {
                    return true
                }
                lastChanged = reading.value
            }
            return false
        }
        return latest
    }

    func stringAttribute(_ element: AXUIElement, _ attribute: String) -> String? {
        guard let value = read(element, attribute),
              CFGetTypeID(value) == CFStringGetTypeID(),
              let string = value as? String
        else {
            return nil
        }
        let trimmed = string.trimmingCharacters(in: .whitespacesAndNewlines)
        return trimmed.isEmpty ? nil : trimmed
    }

    func copyElement(_ element: AXUIElement, _ attribute: String) -> AXUIElement? {
        guard let value = read(element, attribute), CFGetTypeID(value) == AXUIElementGetTypeID() else {
            return nil
        }
        return (value as! AXUIElement)
    }

    private func copyArray(_ element: AXUIElement, _ attribute: String) -> [AXUIElement]? {
        read(element, attribute) as? [AXUIElement]
    }

    private func numberAttribute(_ element: AXUIElement, _ attribute: String) -> NSNumber? {
        read(element, attribute) as? NSNumber
    }

    private func absoluteFrame(_ element: AXUIElement) -> CGRect? {
        var point = CGPoint.zero
        var size = CGSize.zero
        guard let position = read(element, kAXPositionAttribute as String),
              let extent = read(element, kAXSizeAttribute as String),
              CFGetTypeID(position) == AXValueGetTypeID(),
              CFGetTypeID(extent) == AXValueGetTypeID(),
              AXValueGetValue(position as! AXValue, .cgPoint, &point),
              AXValueGetValue(extent as! AXValue, .cgSize, &size)
        else {
            return nil
        }
        return CGRect(origin: point, size: size)
    }

    private func read(_ element: AXUIElement, _ attribute: String) -> CFTypeRef? {
        guard !unanswered else { return nil }
        var value: CFTypeRef?
        let start = CFAbsoluteTimeGetCurrent()
        let result = AXUIElementCopyAttributeValue(element, attribute as CFString, &value)
        unanswered = AccessibilityMessaging.timedOut(result, since: start)
        return result == .success ? value : nil
    }
}

private func parsePid(_ query: String) -> pid_t? {
    guard query.hasPrefix("pid:") else { return nil }
    guard let pid = Int32(query.dropFirst(4)), pid > 0 else { return nil }
    return pid
}

private func installedApplicationURL(_ query: String) -> URL? {
    guard !query.contains("/"), !query.contains(":"), !query.contains("\\\\"), !query.isEmpty else { return nil }
    if let url = NSWorkspace.shared.urlForApplication(withBundleIdentifier: query) {
        return url
    }
    let bundleName = query.lowercased().hasSuffix(".app") ? query : "\(query).app"
    let folders = [
        "/Applications",
        "/Applications/Utilities",
        "/System/Applications",
        "/System/Applications/Utilities",
        NSHomeDirectory() + "/Applications",
    ]
    return folders
        .map { URL(fileURLWithPath: $0).appendingPathComponent(bundleName) }
        .first { FileManager.default.fileExists(atPath: $0.path) }
}

private func matches(_ app: TargetApp, query: String) -> Bool {
    app.name.caseInsensitiveCompare(query) == .orderedSame ||
        app.bundleId?.caseInsensitiveCompare(query) == .orderedSame
}

private func pidIsLive(_ pid: pid_t) -> Bool {
    kill(pid, 0) == 0
}

private func accessibilityTrusted() -> Bool {
    AXIsProcessTrusted()
}

private func accessibilityTrustedSettled() -> Bool {
    // Fresh helper processes can receive transient TCC preflight denials before the real grant settles.
    PermissionTrustSettling.settle(probe: accessibilityTrusted).settled
}

private func screenCaptureTrusted() -> Bool {
    CGPreflightScreenCaptureAccess()
}

func screenCaptureTrustedSettled() -> Bool {
    PermissionTrustSettling.settle(timeoutMs: 2_000, probe: screenCaptureTrusted).settled
}

/// Returns whether it turned a mode on.
private func enableManualAccessibility(_ appElement: AXUIElement) -> Bool {
    if isSettable(appElement, "AXManualAccessibility") {
        return AXUIElementSetAttributeValue(appElement, "AXManualAccessibility" as CFString, kCFBooleanTrue) == .success
    }
    // the older, broader switch, so only for apps that lack AXManualAccessibility and only when it is off.
    guard boolAttribute(appElement, "AXEnhancedUserInterface") != true else {
        return false
    }
    // Chromium applies it but answers kAXErrorNotImplemented, so the result says nothing.
    _ = AXUIElementSetAttributeValue(appElement, "AXEnhancedUserInterface" as CFString, kCFBooleanTrue)
    return true
}

private func focusedWindow(appElement: AXUIElement, app: TargetApp, inventory: WindowInventory) throws -> AXUIElement {
    let observable = inventory.windows
    let systemWide = AXUIElementCreateSystemWide()
    if let window = lookupUsableWindow(systemWide: systemWide, appElement: appElement, app: app) {
        return window
    }
    if observable.contains(where: { $0.visibility == .onScreen }) {
        var settledWindow: AXUIElement?
        let outcome = PermissionTrustSettling.settle {
            settledWindow = lookupUsableWindow(
                systemWide: systemWide,
                appElement: appElement,
                app: app
            )
            return settledWindow != nil
        }
        if let window = settledWindow, outcome.settled {
            return window
        }
        if ScreenLock.isLocked() {
            throw ComputerError.screenLocked
        }
        var windows: CFTypeRef?
        if AXUIElementCopyAttributeValue(appElement, kAXWindowsAttribute as CFString, &windows) == .apiDisabled {
            throw ComputerError.coded("permission_denied", "app '\(app.name)' has visible windows but macOS refuses accessibility reads (AX reads stayed blocked for \(outcome.waitedMs)ms after retries). You may need to toggle Being off and on again under Accessibility in System Settings.")
        }
    }
    let offScreen = observable.filter { $0.visibility != .onScreen && $0.element != nil }
    if let window = (offScreen.first { $0.visibility != .minimized } ?? offScreen.first)?.element {
        return window
    }
    if observable.contains(where: { $0.visibility == .onScreen }) {
        throw ComputerError.coded("window_not_found", "Visible window not yet accessible for '\(app.name)'. Check computer.windows and retry computer.observe with the listed window_id.")
    }
    if !inventory.unreadableOffscreen.isEmpty {
        throw unreadableOffscreenError(app)
    }
    throw ComputerError.coded("window_not_found", "No readable window yet for '\(app.name)'. Check computer.windows. If none is readable, use computer.observe with app and foreground:true once to reopen.")
}

private func unreadableOffscreenError(_ app: TargetApp) -> ComputerError {
    .coded("window_not_found", "Offscreen window unreadable for '\(app.name)'. Its desktop is unknown. Check computer.windows. If none is readable, use computer.observe with app and foreground:true once to reopen.")
}

private func lookupUsableWindow(
    systemWide: AXUIElement,
    appElement: AXUIElement,
    app: TargetApp
) -> AXUIElement? {
    if let window = focusedSystemWindow(systemWide: systemWide, app: app) {
        return window
    }
    if let window = copyElement(appElement, kAXFocusedWindowAttribute as String), usableWindow(window) {
        return window
    }
    if let main = copyElement(appElement, kAXMainWindowAttribute as String), usableWindow(main) {
        return main
    }
    if let windows = copyArray(appElement, kAXWindowsAttribute as String) {
        return windows.first(where: usableWindow)
    }
    return nil
}

private func focusedSystemWindow(systemWide: AXUIElement, app: TargetApp) -> AXUIElement? {
    guard let focusedApp = copyElement(systemWide, kAXFocusedApplicationAttribute as String),
          pidAttribute(focusedApp) == app.pid
    else {
        return nil
    }
    if let window = copyElement(systemWide, kAXFocusedWindowAttribute as String), usableWindow(window) {
        return window
    }
    if let window = copyElement(focusedApp, kAXFocusedWindowAttribute as String), usableWindow(window) {
        return window
    }
    if let windows = copyArray(focusedApp, kAXWindowsAttribute as String) {
        return windows.first(where: usableWindow)
    }
    return nil
}

private func isWindowFocused(pid: pid_t, id: CGWindowID) -> Bool {
    focusedSyntheticClickRecipient(
        targetPID: pid,
        targetCandidates: { WindowCapture.candidates(pid: pid) }
    ) == .focused(syntheticClickRecipient(pid: pid, windowId: id))
}

private enum AXElementProbe {
    case value(AXUIElement)
    case absent
    case unavailable
}

private func copyElementProbe(_ element: AXUIElement, _ attribute: String) -> AXElementProbe {
    var value: CFTypeRef?
    switch AXUIElementCopyAttributeValue(element, attribute as CFString, &value) {
    case .success:
        guard let value else { return .unavailable }
        return .value(value as! AXUIElement)
    case .noValue:
        return .absent
    default:
        return .unavailable
    }
}

private func currentSyntheticClickRecipient(
    snapshot: Snapshot,
    point: CGPoint
) -> SyntheticMouseClickDelivery.RecipientObservation {
    let target = syntheticClickRecipient(pid: snapshot.app.pid, windowId: snapshot.windowId)
    var cachedTargetCandidates: [WindowCandidate]?
    func targetCandidates() -> [WindowCandidate] {
        if let cachedTargetCandidates { return cachedTargetCandidates }
        let candidates = WindowCapture.candidates(pid: snapshot.app.pid)
        cachedTargetCandidates = candidates
        return candidates
    }
    switch focusedSyntheticClickRecipient(
        targetPID: snapshot.app.pid,
        targetCandidates: targetCandidates
    ) {
    case let .focused(focused):
        guard focused == target else { return .focused(focused) }
        switch hitTestSyntheticClickRecipient(
            at: point,
            targetPID: snapshot.app.pid,
            targetCandidates: targetCandidates
        ) {
        case let .focused(recipient):
            return .focused(recipient)
        case .dismissed, .unavailable:
            return .unavailable
        }
    case .dismissed:
        return .dismissed
    case .unavailable:
        return .unavailable
    }
}

/// Some panels stay visible without becoming key even after an explicit foreground request.
/// Permit a click only while that panel still owns the point in the active application.
private func unfocusedPanelRecipient(snapshot: Snapshot, point: CGPoint) -> SyntheticMouseClickDelivery.RecipientObservation {
    guard NSWorkspace.shared.frontmostApplication?.processIdentifier == snapshot.app.pid else { return .unavailable }
    let candidates = WindowCapture.candidates(pid: snapshot.app.pid)
    guard candidates.contains(where: { $0.windowId == snapshot.windowId }) else { return .dismissed }
    let hit = hitTestSyntheticClickRecipient(at: point, targetPID: snapshot.app.pid) { candidates }
    return hit == .dismissed ? .unavailable : hit
}

private func requireForegroundPointerTarget(_ snapshot: Snapshot, at point: CGPoint) throws {
    let target = syntheticClickRecipient(pid: snapshot.app.pid, windowId: snapshot.windowId)
    guard currentSyntheticClickRecipient(snapshot: snapshot, point: point) == .focused(target) else {
        throw ComputerError.coded("window_not_focused", "The selected window no longer owns the target point or lost focus. No input was sent. Observe it again.")
    }
}

private func focusedSyntheticClickRecipient(
    targetPID: pid_t,
    targetCandidates: () -> [WindowCandidate]
) -> SyntheticMouseClickDelivery.RecipientObservation {
    let systemWide = AXUIElementCreateSystemWide()
    let focusedApp: AXUIElement
    switch copyElementProbe(systemWide, kAXFocusedApplicationAttribute as String) {
    case let .value(value):
        focusedApp = value
    case .absent:
        return .dismissed
    case .unavailable:
        return .unavailable
    }
    guard let ownerPID = pidAttribute(focusedApp) else { return .unavailable }

    let focusedWindow: AXUIElement
    switch copyElementProbe(focusedApp, kAXFocusedWindowAttribute as String) {
    case let .value(value):
        focusedWindow = value
    case .absent:
        guard ownerPID == targetPID else { return .unavailable }
        return .dismissed
    case .unavailable:
        return .unavailable
    }

    guard pidAttribute(focusedWindow) == ownerPID else { return .unavailable }
    return pointerRecipient(of: focusedWindow, targetPID: targetPID, targetCandidates: targetCandidates)
}

private func hitTestSyntheticClickRecipient(
    at point: CGPoint,
    targetPID: pid_t,
    targetCandidates: () -> [WindowCandidate]
) -> SyntheticMouseClickDelivery.RecipientObservation {
    guard Float(point.x).isFinite, Float(point.y).isFinite else { return .unavailable }
    // Input is routed to this process and window. A floating window from another
    // app (including Being itself) can cover the point without receiving the event.
    var hitElement: AXUIElement?
    switch AXUIElementCopyElementAtPosition(
        AXUIElementCreateApplication(targetPID),
        Float(point.x),
        Float(point.y),
        &hitElement
    ) {
    case .success:
        break
    case .noValue:
        return .dismissed
    default:
        return .unavailable
    }
    guard let hitElement else { return .unavailable }
    return pointerRecipient(of: hitElement, targetPID: targetPID, targetCandidates: targetCandidates)
}

private func pointerRecipient(
    of element: AXUIElement,
    targetPID: pid_t,
    targetCandidates: () -> [WindowCandidate]
) -> SyntheticMouseClickDelivery.RecipientObservation {
    guard let ownerPID = pidAttribute(element), let window = containingWindow(element) else {
        return .unavailable
    }
    do {
        if let windowID = try WindowIdentity.windowID(of: window) {
            return .focused(syntheticClickRecipient(pid: ownerPID, windowId: windowID))
        }
    } catch {
        return .unavailable
    }
    guard ownerPID == targetPID, let frame = absoluteFrame(window),
          let windows = copyArray(AXUIElementCreateApplication(ownerPID), kAXWindowsAttribute as String)
    else { return .unavailable }
    var matches: [AXUIElement] = []
    for candidate in windows {
        guard let candidateFrame = absoluteFrame(candidate) else { return .unavailable }
        if windowFramesMatch(candidateFrame, frame) { matches.append(candidate) }
    }
    guard matches.count == 1, CFEqual(matches[0], window),
          let candidate = SyntheticMouseClickDelivery.uniqueWindowCandidate(
            from: targetCandidates(),
            matching: { windowFramesMatch($0.bounds, frame) }
          )
    else { return .unavailable }
    return .focused(syntheticClickRecipient(pid: ownerPID, windowId: candidate.windowId))
}

/// The element's parents from `window` down, or nil when it is no longer inside `window`.
private func ancestorChain(of element: AXUIElement, in window: AXUIElement) -> [AXUIElement]? {
    var chain: [AXUIElement] = []
    var current = element
    while !CFEqual(current, window) {
        guard chain.count < 256, let parent = copyElement(current, kAXParentAttribute as String) else { return nil }
        chain.append(parent)
        current = parent
    }
    return chain.reversed()
}

private func containingWindow(_ element: AXUIElement) -> AXUIElement? {
    var current = element
    for _ in 0..<64 {
        if isAccessibilityWindow(current) {
            return current
        }
        if let window = copyElement(current, kAXWindowAttribute as String) {
            return window
        }
        guard let parent = copyElement(current, kAXParentAttribute as String) else {
            return nil
        }
        current = parent
    }
    return nil
}

private func syntheticClickRecipient(
    pid: pid_t,
    windowId: CGWindowID
) -> SyntheticMouseClickDelivery.Recipient {
    SyntheticMouseClickDelivery.Recipient(ownerPID: pid, windowID: windowId)
}

private func requireTargetWindowFocused(_ snapshot: Snapshot, restoreWindowRequested: Bool) throws {
    guard let failure = KeyboardInputSafety.syntheticInputFocusFailure(
        targetWindowFocused: isWindowFocused(pid: snapshot.app.pid, id: snapshot.windowId),
        restoreWindowRequested: restoreWindowRequested
    ) else {
        return
    }
    switch failure {
    case .targetNotFocused, .targetNotFocusedAfterRestore:
        throw ComputerError.coded("window_not_focused", "Keyboard input requires the selected window to be focused. Nothing was sent. Check the window and Accessibility permission.")
    }
}

private func isForegroundRequest(_ params: [String: JSONValue]) -> Bool {
    params["foreground"]?.bool == true
}

/// A preflight decision, never a failure returned after input delivery.
private enum ForegroundNeeded: String, Error {
    case menu, dialog, windowVisibility, keyWindow
}

private func requireBackgroundInputReachable(_ snapshot: Snapshot, isKeyInput: Bool = false) throws {
    let visibility = snapshot.windowVisibility
    guard !(isKeyInput ? visibility.takesBackgroundKeys : visibility.takesBackgroundPointer) else { return }
    throw ForegroundNeeded.windowVisibility
}

private func frontmostObservation(of app: TargetApp) -> ForegroundDelivery.Observation {
    let frontmost = boolAttribute(AXUIElementCreateApplication(app.pid), kAXFrontmostAttribute as String) == true
    return ForegroundDelivery.Observation(frontmost: frontmost, focusedWindowID: frontmost ? focusedWindowId(of: app) : nil)
}

private func focusedWindowId(of app: TargetApp) -> CGWindowID? {
    copyElement(AXUIElementCreateApplication(app.pid), kAXFocusedWindowAttribute as String).flatMap(windowNumber)
}

private func inputTarget(_ snapshot: Snapshot) -> WindowInput.Target {
    WindowInput.Target(pid: snapshot.app.pid, windowID: snapshot.windowId, windowFrame: snapshot.windowBounds)
}

private func withTransportErrors<T>(_ body: () throws -> T) throws -> T {
    do {
        return try body()
    } catch let failure as WindowInput.Failure {
        switch failure {
        case let .unavailable(missingSymbols):
            throw ComputerError.coded("background_unavailable", "Window-targeted input is unavailable on this macOS version (missing \(missingSymbols.joined(separator: ", "))). Nothing was sent. Use a supported accessibility action instead.")
        case .processNotFound:
            throw ComputerError.coded("app_not_found", "the target app quit before input was delivered")
        case .eventCreationFailed:
            throw ComputerError.coded("accessibility_error", "failed to create input event")
        case .targetWindowNotKey:
            throw ForegroundNeeded.keyWindow
        case let .focusRecordFailed(status):
            throw ComputerError.coded("window_not_focused", "background key-window focus record failed (status \(status)); input may already have been delivered, so inspect current state before retrying")
        }
    }
}

private func clickPointer(
    at point: CGPoint,
    button: MouseButtonSelection,
    count: Int,
    modifiers: [KeyModifier],
    snapshot: Snapshot,
    foreground: Bool,
    element: AXUIElement? = nil
) throws -> UnfocusedTargetClick? {
    if foreground {
        return try Input.click(at: point, button: button, count: count, modifiers: modifiers, targetWindow: snapshot)
    }
    guard let hitElement = element ?? elementAtPoint(point, pid: snapshot.app.pid) else {
        throw unidentifiedBackgroundTarget
    }
    let hit = try backgroundPointerHit(hitElement, snapshot: snapshot)
    // an element click already checked its target before trying AXPress.
    if element == nil {
        try requireNoForegroundEffect(clickEffect(button: button, modifiers: modifiers, on: hitElement))
    }
    try withTransportErrors {
        try WindowInput.click(
            inputTarget(snapshot),
            at: point,
            button: button,
            clickCount: count,
            flags: eventFlags(modifiers),
            hit: hit
        )
    }
    return nil
}

private func elementAtPoint(_ point: CGPoint, pid: pid_t) -> AXUIElement? {
    var found: AXUIElement?
    guard Float(point.x).isFinite, Float(point.y).isFinite,
          AXUIElementCopyElementAtPosition(AXUIElementCreateApplication(pid), Float(point.x), Float(point.y), &found) == .success
    else {
        return nil
    }
    return found
}

private let unidentifiedBackgroundTarget = ComputerError.coded("background_unavailable", "Cannot identify the pointer target. No input was sent. Observe the window again before continuing.")

private func backgroundPointerHit(_ element: AXUIElement, snapshot: Snapshot) throws -> WindowInput.PointerHit {
    let recipient = pointerRecipient(of: element, targetPID: snapshot.app.pid) {
        WindowCapture.candidates(pid: snapshot.app.pid)
    }
    guard recipient == .focused(syntheticClickRecipient(pid: snapshot.app.pid, windowId: snapshot.windowId)) else {
        throw ComputerError.coded("background_unavailable", "The pointer target does not identify the requested window. No input was sent. Observe the window again before continuing.")
    }
    return WindowInput.classifyPointerHit(element)
}

private func clickEffect(button: MouseButtonSelection, modifiers: [KeyModifier], on element: AXUIElement) -> ForegroundEffect? {
    ForegroundEffect.ofClick(
        button: button,
        control: modifiers.contains { $0.flag == .maskControl },
        target: WindowInput.pressTarget(element)
    )
}

/// Check the effect before sending either an accessibility action or a pointer event.
private func requireNoForegroundEffect(_ effect: ForegroundEffect?) throws {
    switch effect {
    case nil:
        return
    case .raisesWindow:
        throw ComputerError.coded("foreground_required", "Target a control inside the window. Portal switches windows automatically when that action requires focus.")
    case .showsMenu:
        throw ForegroundNeeded.menu
    case .opensDialog:
        throw ForegroundNeeded.dialog
    }
}

private func scrollPointer(at point: CGPoint, direction: String, pages: Double, snapshot: Snapshot, params: [String: JSONValue]) throws {
    guard let delta = boundedInteger(max(1, (12 * pages).rounded()), as: Int32.self) else {
        throw ComputerError.coded("invalid_argument", "pages is out of range")
    }
    let wheel1: Int32 = direction == "up" ? delta : direction == "down" ? -delta : 0
    let wheel2: Int32 = direction == "left" ? delta : direction == "right" ? -delta : 0
    if isForegroundRequest(params) {
        try requireForegroundPointerTarget(snapshot, at: point)
    } else {
        try requireBackgroundInputReachable(snapshot)
    }
    try withTransportErrors {
        try WindowInput.scroll(inputTarget(snapshot), at: point, wheel1: wheel1, wheel2: wheel2)
    }
}

private func deliverKeys(_ events: [CGEvent], snapshot: Snapshot, params: [String: JSONValue], beforePosting: () throws -> Void = {}) throws {
    if isForegroundRequest(params) {
        try requireTargetWindowFocused(snapshot, restoreWindowRequested: true)
    } else {
        try requireBackgroundInputReachable(snapshot, isKeyInput: true)
    }
    try withTransportErrors {
        try WindowInput.sendKeys(events, to: inputTarget(snapshot), beforePosting: beforePosting)
    }
}

private func eventFlags(_ modifiers: [KeyModifier]) -> CGEventFlags {
    modifiers.reduce(into: CGEventFlags()) { result, modifier in
        result.insert(modifier.flag)
    }
}

private func matchingWindow(appElement: AXUIElement, capture: WindowCapture, focused: AXUIElement, explicitTarget: Bool) -> AXUIElement? {
    let focusedId = windowNumber(focused)
    if focusedId == capture.windowId { return focused }
    let windows = copyArray(appElement, kAXWindowsAttribute as String) ?? []
    if let byNumber = windows.first(where: { windowNumber($0) == capture.windowId }) {
        return byNumber
    }
    // Geometry cannot override a known, different window identity.
    let unnamed = windows.filter { windowNumber($0) == nil && usableWindow($0) }
    if let byBounds = unnamed.first(where: { window in
        guard let frame = absoluteFrame(window) else { return false }
        let intersection = frame.intersection(capture.bounds)
        return !intersection.isNull && intersection.area >= min(frame.area, capture.bounds.area) * 0.75
    }) {
        return byBounds
    }
    if explicitTarget { return nil }
    if let title = capture.title, !title.isEmpty,
       let byTitle = unnamed.first(where: { stringAttribute($0, kAXTitleAttribute as String) == title }) {
        return byTitle
    }
    return focusedId == nil ? focused : nil
}

/// A foreground:true click on a target window its app never focused, with the app's focused and on-screen windows just before it.
struct UnfocusedTargetClick {
    let focusedWindowID: CGWindowID?
    let windowIDs: Set<CGWindowID>
}

/// After a click on a target window that refused focus, puts back the app the user had in front if the target's
/// app is now in front but the click opened and focused nothing (a new window, menu or popover needs its app in front).
private func restoreUserFrontApp(_ previous: NSRunningApplication, target app: TargetApp, before click: UnfocusedTargetClick) {
    guard previous.processIdentifier != app.pid, !previous.isTerminated,
          focusedWindowId(of: app) == click.focusedWindowID,
          WindowCapture.onScreenWindowIDs(pid: app.pid).isSubset(of: click.windowIDs),
          // last, after the reads above can wait on the app, so a switch the user made meanwhile is never undone.
          NSWorkspace.shared.frontmostApplication?.processIdentifier == app.pid
    else { return }
    _ = previous.activate(options: [])
    _ = AXUIElementSetAttributeValue(AXUIElementCreateApplication(previous.processIdentifier), kAXFrontmostAttribute as CFString, kCFBooleanTrue)
}

/// A user clicking View app has selected this exact shared window. Never
/// substitute a sibling window or reopen a document when the target is gone.
func revealPreviewWindow(pid: pid_t, windowId: CGWindowID) {
    let appElement = AXUIElementCreateApplication(pid)
    guard let app = NSRunningApplication(processIdentifier: pid),
          let window = copyArray(appElement, kAXWindowsAttribute as String)?.first(where: { windowNumber($0) == windowId })
    else { return }
    bringWindowForward(window, in: app, appElement: appElement)
}

/// Brings only the target window forward: no other window of the app, and no LaunchServices reopen that can open a new one.
private func recoverWindow(_ app: TargetApp, target: ObservableWindow) throws {
    let appElement = AXUIElementCreateApplication(app.pid)
    // Windows in the same app can share a frame. Never substitute its key window.
    let id = target.candidate.windowId
    let window = target.element ?? copyArray(appElement, kAXWindowsAttribute as String)?.first { windowNumber($0) == id }
    guard let window, windowNumber(window) == id else {
        throw ComputerError.coded("window_not_found", "Cannot identify the selected window. Nothing was raised. Check computer.windows.")
    }
    bringWindowForward(window, in: app.app, appElement: appElement)
    // AppKit can finish restoring a hidden app or a Space after activation
    // returns. Wait for this window without issuing another activation.
    let deadline = ProcessInfo.processInfo.systemUptime + 1.5
    while ProcessInfo.processInfo.systemUptime < deadline {
        guard !ScreenLock.isLocked() else { throw ComputerError.screenLocked }
        if isWindowFocused(pid: app.pid, id: id), WindowCapture.onScreenWindowIDs(pid: app.pid).contains(id) { return }
        Thread.sleep(forTimeInterval: 0.05)
    }
}

private func bringWindowForward(_ window: AXUIElement, in app: NSRunningApplication, appElement: AXUIElement) {
    if app.isHidden { _ = app.unhide() }
    _ = AXUIElementSetAttributeValue(window, kAXMinimizedAttribute as CFString, kCFBooleanFalse)
    if !app.isActive {
        _ = app.activate(options: [])
        _ = AXUIElementSetAttributeValue(appElement, kAXFrontmostAttribute as CFString, kCFBooleanTrue)
    }
    _ = AXUIElementPerformAction(window, kAXRaiseAction as CFString)
    _ = AXUIElementSetAttributeValue(window, kAXMainAttribute as CFString, kCFBooleanTrue)
    _ = AXUIElementSetAttributeValue(window, kAXFocusedAttribute as CFString, kCFBooleanTrue)
}

private func windowFramesMatch(_ lhs: CGRect, _ rhs: CGRect) -> Bool {
    let tolerance: CGFloat = 2
    return abs(lhs.minX - rhs.minX) <= tolerance &&
        abs(lhs.minY - rhs.minY) <= tolerance &&
        abs(lhs.width - rhs.width) <= tolerance &&
        abs(lhs.height - rhs.height) <= tolerance
}

private func hasRequestedWindowSelector(_ params: [String: JSONValue]) -> Bool {
    params["window_id"] != nil || params["window_index"] != nil
}

private func requestedWindowId(_ params: [String: JSONValue]) throws -> CGWindowID? {
    guard let raw = params["window_id"] else { return nil }
    guard let value = raw.number, value >= 0, let id = boundedInteger(value, as: UInt32.self) else {
        throw ComputerError.coded("invalid_argument", "windowId is out of range")
    }
    return CGWindowID(id)
}

private func requestedWindowIndex(_ params: [String: JSONValue]) throws -> Int? {
    guard let raw = params["window_index"] else { return nil }
    guard let value = raw.number, value >= 0, let index = boundedInteger(value, as: Int.self) else {
        throw ComputerError.coded("invalid_argument", "windowIndex is out of range")
    }
    return index
}

/// The RPC layer validates these, so a value it would refuse is ignored here rather than failing the observe.
private func screenshotOptions(_ params: [String: JSONValue]) -> ScreenshotOptions {
    ScreenshotOptions(
        format: params["screenshot_format"]?.string.flatMap(ScreenshotFormat.init(rawValue:)) ?? .jpeg,
        maxScale: params["screenshot_scale"]?.number.flatMap { $0.isFinite && $0 > 0 ? $0 : nil },
        maxEdge: params["screenshot_max_edge"]?.number.flatMap { $0 >= 1 ? boundedInteger($0, as: Int.self) : nil }
    )
}

private func isAccessibilityWindow(_ element: AXUIElement) -> Bool {
    AccessibilityWindowRole.isWindow(
        role: stringAttribute(element, kAXRoleAttribute as String),
        subrole: { stringAttribute(element, kAXSubroleAttribute as String) }
    )
}

private func usableWindow(_ element: AXUIElement) -> Bool {
    isAccessibilityWindow(element) && boolAttribute(element, kAXMinimizedAttribute as String) != true
}

private func focusedElement(appElement: AXUIElement) -> AXUIElement? {
    copyElement(appElement, kAXFocusedUIElementAttribute as String)
}

private func copyElement(_ element: AXUIElement, _ attribute: String) -> AXUIElement? {
    var value: CFTypeRef?
    guard AXUIElementCopyAttributeValue(element, attribute as CFString, &value) == .success, let value else {
        return nil
    }
    return (value as! AXUIElement)
}

private func copyArray(_ element: AXUIElement, _ attribute: String) -> [AXUIElement]? {
    var value: CFTypeRef?
    guard AXUIElementCopyAttributeValue(element, attribute as CFString, &value) == .success, let value else {
        return nil
    }
    return value as? [AXUIElement]
}

private func pidAttribute(_ element: AXUIElement) -> pid_t? {
    var pid: pid_t = 0
    guard AXUIElementGetPid(element, &pid) == .success else {
        return nil
    }
    return pid
}

private func stringAttribute(_ element: AXUIElement, _ attribute: String) -> String? {
    var value: CFTypeRef?
    guard AXUIElementCopyAttributeValue(element, attribute as CFString, &value) == .success, let value else {
        return nil
    }
    if CFGetTypeID(value) == CFStringGetTypeID(), let string = value as? String {
        let trimmed = string.trimmingCharacters(in: .whitespacesAndNewlines)
        return trimmed.isEmpty ? nil : trimmed
    }
    if CFGetTypeID(value) == CFURLGetTypeID(), let url = value as? URL {
        return url.absoluteString
    }
    return nil
}

private func rawStringAttribute(_ element: AXUIElement, _ attribute: String) -> String? {
    guard let value = rawAttributeValue(element, attribute), CFGetTypeID(value) == CFStringGetTypeID()
    else {
        return nil
    }
    return value as? String
}

/// Reads the value until `settled` accepts it: Chromium answers from a cache that trails a successful write by about 100 ms.
private func settledValueReadback(_ element: AXUIElement, settled: (CFTypeRef) -> Bool) -> CFTypeRef? {
    var readback: CFTypeRef?
    // settle counts only its sleeps, and one slow or failed AX read can take the full 3 s timeout.
    let deadline = CFAbsoluteTimeGetCurrent() + 0.5
    _ = PermissionTrustSettling.settle(timeoutMs: 500, intervalMs: 25) {
        readback = rawAttributeValue(element, kAXValueAttribute as String)
        guard let readback, CFAbsoluteTimeGetCurrent() < deadline else { return true }
        return settled(readback)
    }
    return readback
}

private func rawAttributeValue(_ element: AXUIElement, _ attribute: String) -> CFTypeRef? {
    var value: CFTypeRef?
    guard AXUIElementCopyAttributeValue(element, attribute as CFString, &value) == .success else {
        return nil
    }
    return value
}

private func boolAttribute(_ element: AXUIElement, _ attribute: String) -> Bool? {
    var value: CFTypeRef?
    guard AXUIElementCopyAttributeValue(element, attribute as CFString, &value) == .success else {
        return nil
    }
    return value as? Bool
}

private func numberAttribute(_ element: AXUIElement, _ attribute: String) -> NSNumber? {
    var value: CFTypeRef?
    guard AXUIElementCopyAttributeValue(element, attribute as CFString, &value) == .success else {
        return nil
    }
    return value as? NSNumber
}

private func windowNumber(_ element: AXUIElement) -> CGWindowID? {
    try? WindowIdentity.windowID(of: element)
}

private func absoluteFrame(_ element: AXUIElement) -> CGRect? {
    var positionValue: CFTypeRef?
    var sizeValue: CFTypeRef?
    guard AXUIElementCopyAttributeValue(element, kAXPositionAttribute as CFString, &positionValue) == .success,
          AXUIElementCopyAttributeValue(element, kAXSizeAttribute as CFString, &sizeValue) == .success,
          let positionValue,
          let sizeValue
    else {
        return nil
    }
    var point = CGPoint.zero
    var size = CGSize.zero
    guard AXValueGetValue(positionValue as! AXValue, .cgPoint, &point),
          AXValueGetValue(sizeValue as! AXValue, .cgSize, &size)
    else {
        return nil
    }
    return CGRect(origin: point, size: size)
}

private extension CGRect {
    var area: CGFloat {
        max(width, 0) * max(height, 0)
    }
}

private func actions(_ element: AXUIElement) -> [String] {
    var value: CFArray?
    guard AXUIElementCopyActionNames(element, &value) == .success, let value else {
        return []
    }
    return value as? [String] ?? []
}

private enum AccessibilityMessaging {
    static let timeoutSeconds: Float = 3

    /// Why: AX also returns cannotComplete at once for some attributes; only a call that waited out the timeout means the app is not answering.
    static func timedOut(_ result: AXError, since start: CFAbsoluteTime) -> Bool {
        result == .cannotComplete && CFAbsoluteTimeGetCurrent() - start >= Double(timeoutSeconds) * 0.9
    }

    static func appNotResponding(_ appName: String?) -> ComputerError {
        .coded("action_timeout", "\(appName.map { "'\($0)'" } ?? "The app") is not answering accessibility requests (no reply within \(timeoutSeconds) s); it may be busy or hung. Wait until it responds, then retry.")
    }

    /// The request reached the app, which went quiet while handling it, so the effect may have happened.
    static func unanswered(_ request: String) -> ComputerError {
        .coded("action_timeout", "the app did not answer \(request) within \(timeoutSeconds) s; it may be busy or showing a dialog, and the action may already have taken effect. Run computer.observe to check before retrying.")
    }
}

private func performAction(_ element: AXUIElement, _ action: String) throws -> Bool {
    switch try sendAction(element, action) {
    case .performed: return true
    case .notOffered: return false
    case .failed(let error):
        throw ComputerError.coded("action_unconfirmed", "\(action) returned AXError \(error.rawValue). Check the result before continuing. Do not repeat the action.")
    }
}

private enum ActionAnswer {
    case performed
    /// The element does not list the action, so nothing was sent.
    case notOffered
    /// The action was sent and the app answered with an error; it may have run anyway.
    case failed(AXError)
}

private func sendAction(_ element: AXUIElement, _ action: String) throws -> ActionAnswer {
    var names: CFArray?
    let start = CFAbsoluteTimeGetCurrent()
    let namesResult = AXUIElementCopyActionNames(element, &names)
    if AccessibilityMessaging.timedOut(namesResult, since: start) {
        throw AccessibilityMessaging.appNotResponding(nil)
    }
    guard namesResult == .success,
          let names = names as? [String],
          names.contains(where: { $0.caseInsensitiveCompare(action) == .orderedSame })
    else {
        return .notOffered
    }
    let pressStart = CFAbsoluteTimeGetCurrent()
    let result = AXUIElementPerformAction(element, action as CFString)
    // falling through to another route after a delivered but unanswered press ran the action twice.
    if AccessibilityMessaging.timedOut(result, since: pressStart) {
        throw AccessibilityMessaging.unanswered(action)
    }
    return result == .success ? .performed : .failed(result)
}

/// A file-name field (a Finder name cell) shows and reads back an AX write, but the file keeps its old name.
private func isFileNameField(_ element: AXUIElement) -> Bool {
    rawStringAttribute(element, "AXFilename") != nil
}

private func requireNotFileNameField(_ record: Control) throws {
    guard isFileNameField(record.element) else { return }
    throw ComputerError.coded("value_not_settable", "element \(record.index) shows a file's name; an accessibility write changes what it shows but does not rename the file, so nothing was written; with the field in edit mode, type the name with computer.type without element and press-key Return, or rename the file on disk")
}

private func isSettable(_ element: AXUIElement, _ attribute: String) -> Bool {
    var settable = DarwinBoolean(false)
    return AXUIElementIsAttributeSettable(element, attribute as CFString, &settable) == .success && settable.boolValue
}

/// Once the app stops answering, later reads return nothing at once so a hung app costs one timeout, not dozens.
private final class AccessibilityClickReadback: RowSelectionAccessibility, ToggleClickAccessibility {
    private var unanswered = false

    func role(of element: AXUIElement) -> String? {
        read(element, kAXRoleAttribute as String) as? String
    }

    func toggleValue(of element: AXUIElement) -> Int? {
        (read(element, kAXValueAttribute as String) as? NSNumber)?.intValue
    }

    func isSelected(_ element: AXUIElement) -> Bool? {
        read(element, kAXSelectedAttribute as String) as? Bool
    }

    func parent(of element: AXUIElement) -> AXUIElement? {
        guard let value = read(element, kAXParentAttribute as String),
              CFGetTypeID(value) == AXUIElementGetTypeID()
        else {
            return nil
        }
        return (value as! AXUIElement)
    }

    func isSettable(_ attribute: String, on element: AXUIElement) -> Bool {
        guard !unanswered else { return false }
        var settable = DarwinBoolean(false)
        let start = CFAbsoluteTimeGetCurrent()
        let result = AXUIElementIsAttributeSettable(element, attribute as CFString, &settable)
        unanswered = AccessibilityMessaging.timedOut(result, since: start)
        return result == .success && settable.boolValue
    }

    func setSelected(_ element: AXUIElement) throws -> Bool {
        try write(kAXSelectedAttribute as String, on: element, value: kCFBooleanTrue)
    }

    func setSelection(_ attribute: String, of container: AXUIElement, to member: AXUIElement) throws -> Bool {
        try write(attribute, on: container, value: [member] as CFArray)
    }

    func settles(_ check: () -> Bool) -> Bool {
        // settle counts only its sleeps, and one slow AX read can take the full 3 s timeout.
        let deadline = CFAbsoluteTimeGetCurrent() + 0.3
        var shown = false
        _ = PermissionTrustSettling.settle(timeoutMs: 300, intervalMs: 25) {
            guard !unanswered, CFAbsoluteTimeGetCurrent() < deadline else { return true }
            shown = check()
            return shown
        }
        return shown
    }

    private func read(_ element: AXUIElement, _ attribute: String) -> CFTypeRef? {
        guard !unanswered else { return nil }
        var value: CFTypeRef?
        let start = CFAbsoluteTimeGetCurrent()
        let result = AXUIElementCopyAttributeValue(element, attribute as CFString, &value)
        unanswered = AccessibilityMessaging.timedOut(result, since: start)
        return result == .success ? value : nil
    }

    private func write(_ attribute: String, on element: AXUIElement, value: CFTypeRef) throws -> Bool {
        let start = CFAbsoluteTimeGetCurrent()
        let result = AXUIElementSetAttributeValue(element, attribute as CFString, value)
        if AccessibilityMessaging.timedOut(result, since: start) {
            throw AccessibilityMessaging.unanswered("the \(attribute) write")
        }
        return result == .success
    }
}

/// Once the app stops answering, later reads return nothing at once so a hung app costs one timeout, not dozens.
private final class AccessibilityActionability: ElementActionabilityAccessibility {
    private let appElement: AXUIElement
    // wall time, since one slow AX read can take the full 3 s messaging timeout.
    private let deadline = CFAbsoluteTimeGetCurrent() + 0.5
    private(set) var unanswered = false

    init(pid: pid_t) {
        appElement = AXUIElementCreateApplication(pid)
    }

    func isEnabled(_ element: AXUIElement) -> Bool? {
        read(element, kAXEnabledAttribute as String) as? Bool
    }

    func frame(of element: AXUIElement) -> CGRect? {
        var point = CGPoint.zero
        var size = CGSize.zero
        guard let position = read(element, kAXPositionAttribute as String),
              let extent = read(element, kAXSizeAttribute as String),
              CFGetTypeID(position) == AXValueGetTypeID(),
              CFGetTypeID(extent) == AXValueGetTypeID(),
              AXValueGetValue(position as! AXValue, .cgPoint, &point),
              AXValueGetValue(extent as! AXValue, .cgSize, &size)
        else {
            return nil
        }
        return CGRect(origin: point, size: size)
    }

    func role(of element: AXUIElement) -> String? {
        read(element, kAXRoleAttribute as String) as? String
    }

    func subrole(of element: AXUIElement) -> String? {
        read(element, kAXSubroleAttribute as String) as? String
    }

    func parent(of element: AXUIElement) -> AXUIElement? {
        guard let value = read(element, kAXParentAttribute as String), CFGetTypeID(value) == AXUIElementGetTypeID() else {
            return nil
        }
        return (value as! AXUIElement)
    }

    func isSame(_ lhs: AXUIElement, _ rhs: AXUIElement) -> Bool {
        CFEqual(lhs, rhs)
    }

    func isModal(_ window: AXUIElement) -> Bool {
        read(window, kAXModalAttribute as String) as? Bool == true
    }

    /// Asks the target app itself: background input reaches it whatever other apps' windows are on top.
    func element(at point: CGPoint) -> AXUIElement? {
        guard !unanswered, Float(point.x).isFinite, Float(point.y).isFinite else { return nil }
        var found: AXUIElement?
        let start = CFAbsoluteTimeGetCurrent()
        let result = AXUIElementCopyElementAtPosition(appElement, Float(point.x), Float(point.y), &found)
        unanswered = AccessibilityMessaging.timedOut(result, since: start)
        return result == .success ? found : nil
    }

    func scrollToVisible(_ element: AXUIElement) throws -> Bool {
        try performAction(element, "AXScrollToVisible")
    }

    func waitBeforeRetry() -> Bool {
        let interval = 0.05
        guard !unanswered, CFAbsoluteTimeGetCurrent() + interval < deadline else { return false }
        Thread.sleep(forTimeInterval: interval)
        return true
    }

    private func read(_ element: AXUIElement, _ attribute: String) -> CFTypeRef? {
        guard !unanswered else { return nil }
        var value: CFTypeRef?
        let start = CFAbsoluteTimeGetCurrent()
        let result = AXUIElementCopyAttributeValue(element, attribute as CFString, &value)
        unanswered = AccessibilityMessaging.timedOut(result, since: start)
        return result == .success ? value : nil
    }
}

private func describeElement(_ element: AXUIElement) -> String {
    let role = stringAttribute(element, kAXRoleAttribute as String) ?? "an element"
    guard let label = stringAttribute(element, kAXTitleAttribute as String) ?? stringAttribute(element, kAXDescriptionAttribute as String) else {
        return role
    }
    return "\(role) \"\(preview(label, maxLength: 60))\""
}

private func frame(_ element: AXUIElement, windowBounds: CGRect) -> CGRect? {
    var positionValue: CFTypeRef?
    var sizeValue: CFTypeRef?
    guard AXUIElementCopyAttributeValue(element, kAXPositionAttribute as CFString, &positionValue) == .success,
          AXUIElementCopyAttributeValue(element, kAXSizeAttribute as CFString, &sizeValue) == .success,
          let positionValue,
          let sizeValue
    else {
        return nil
    }
    var point = CGPoint.zero
    var size = CGSize.zero
    guard AXValueGetValue(positionValue as! AXValue, .cgPoint, &point),
          AXValueGetValue(sizeValue as! AXValue, .cgSize, &size)
    else {
        return nil
    }
    return CGRect(x: point.x - windowBounds.minX, y: point.y - windowBounds.minY, width: size.width, height: size.height)
}

private func elementSignature(_ node: ControlDescription) -> String {
    // cached element validation should prove identity, not reject text
    // controls because their value/placeholder/summary changed after focus.
    [
        node.role,
        node.roleDescription ?? "",
        node.title ?? "",
        node.label ?? "",
        node.linkText ?? "",
        node.url ?? "",
        ControlPresentation.meaningfulActions(node.rawActions, role: node.role).joined(separator: ","),
    ].joined(separator: "\u{1f}")
}

private func center(_ localFrame: CGRect?, in windowBounds: CGRect) -> CGPoint? {
    guard let localFrame else { return nil }
    return CGPoint(x: windowBounds.minX + localFrame.midX, y: windowBounds.minY + localFrame.midY)
}

private func screenIndex(for bounds: CGRect, screens: [NSScreen] = NSScreen.screens) -> Int? {
    // WindowServer uses the primary display's top left. NSScreen frames
    // use its bottom left, which reverses displays arranged vertically.
    var best: Int?
    var area: CGFloat = 0
    for (index, screen) in screens.enumerated() {
        guard let id = screen.deviceDescription[NSDeviceDescriptionKey("NSScreenNumber")] as? CGDirectDisplayID else { continue }
        let overlap = CGDisplayBounds(id).intersection(bounds).area
        if overlap > area {
            best = index
            area = overlap
        }
    }
    return best
}

// Both one-shot capture and the macOS 13 stream fallback must start with
// native window pixels. Apply the caller's size and byte limits at encoding.
@available(macOS 13, *)
func screenshotConfiguration(for bounds: CGRect) -> SCStreamConfiguration {
    let screens = NSScreen.screens
    let scale = screenIndex(for: bounds, screens: screens).map { screens[$0].backingScaleFactor }
        ?? NSScreen.main?.backingScaleFactor ?? 2
    let configuration = SCStreamConfiguration()
    configuration.width = max(1, Int((bounds.width * scale).rounded(.up)))
    configuration.height = max(1, Int((bounds.height * scale).rounded(.up)))
    configuration.scalesToFit = true
    configuration.showsCursor = false
    configuration.capturesAudio = false
    if #available(macOS 14, *) {
        configuration.preservesAspectRatio = true
        configuration.ignoreShadowsSingleWindow = true
        configuration.ignoreGlobalClipSingleWindow = true
    }
    return configuration
}

private func coordinatePoint(params: [String: JSONValue], xKey: String, yKey: String, snapshot: Snapshot) throws -> CGPoint {
    let x = try requiredNumber(params, xKey)
    let y = try requiredNumber(params, yKey)
    guard x >= 0, y >= 0, x < snapshot.windowBounds.width, y < snapshot.windowBounds.height else {
        throw ComputerError.coded("invalid_argument", "Use window coordinates in points within the observed bounds.")
    }
    let point = CGPoint(x: snapshot.windowBounds.minX + x, y: snapshot.windowBounds.minY + y)
    if let hit = elementAtPoint(point, pid: snapshot.app.pid), AXSnapshotReader().isSecureTextElement(hit) {
        throw ComputerError.coded("element_blocked", "Password fields cannot receive input.")
    }
    return point
}

private func mouseButton(_ raw: String?) throws -> MouseButtonSelection {
    switch ActionArgumentValidation.mouseButton(raw) {
    case let .success(button):
        return button
    case let .failure(error):
        throw ComputerError.coded("invalid_argument", error.message)
    }
}

private func renderTreeText(app: TargetApp, title: String, rootIndex: Int?, lines: [String], focused: String?) -> String {
    var output = [
        "App=\(app.bundleId ?? app.name.replacingOccurrences(of: " ", with: "_")) (pid \(app.pid))",
        "Window: \"\(sanitize(title))\", App: \(sanitize(app.name)).",
    ]
    if let rootIndex {
        output.append("Showing element \(rootIndex) and its descendants.")
    }
    output.append("")
    output.append(contentsOf: lines)
    output.append("")
    output.append(focused.map { "The focused UI element is \($0)." } ?? (rootIndex == nil ? "No UI element is currently focused." : "No UI element inside this one is focused."))
    return output.joined(separator: "\n")
}

private func renderScreenshotStatus(_ status: ScreenshotStatus, snapshot: Snapshot) -> [String: Any] {
    let metadata: [String: Any] = [
        "engine": snapshot.screenshotEngine ?? "unknown",
        "window_id": Int(snapshot.windowId),
    ]
    switch status {
    case .captured:
        return ["state": "captured", "metadata": metadata]
    case .skipped:
        return ["state": "skipped", "reason": "no_screenshot_flag"]
    case let .failed(message):
        return ["state": "failed", "code": "screenshot_failed", "message": message, "metadata": metadata]
    }
}

private final class ControlTree {
    let windowBounds: CGRect
    let focused: AXUIElement?
    let compactBrowserTabs: Bool
    var lines: [String] = []
    var records: [Int: Control] = [:]
    var focusedSummary: String?
    var focusedElementId: Int?
    var truncated = false
    var maxDepthReached = false
    private let reader = AXSnapshotReader()
    private var nextIndex = 1
    static let maxNodes = 4800
    let scanLimit: Int
    var cutoffParents = Set<Int>()
    private var parentIndex: Int?
    static let maxDepth = 64

    var appStoppedResponding: Bool { reader.appStoppedResponding }

    init(scanLimit: Int, windowBounds: CGRect, focused: AXUIElement?, compactBrowserTabs: Bool) {
        self.scanLimit = scanLimit
        self.windowBounds = windowBounds
        self.focused = focused
        self.compactBrowserTabs = compactBrowserTabs
    }

    func render(_ element: AXUIElement, depth: Int = 0, ancestors: [AXUIElement] = []) {
        guard !reader.appStoppedResponding else { return }
        guard !ancestors.contains(where: { CFEqual($0, element) }) else { return }

        let role = reader.stringAttribute(element, kAXRoleAttribute as String) ?? "AXUnknown"
        guard !reader.isSecureTextElement(element, role: role) else { return }
        let children = reader.primaryChildren(element, role: role, ancestors: ancestors, windowBounds: windowBounds)
        let value = reader.valueString(element, role: role)
        let placeholder = reader.placeholderString(element)
        let rawActions = reader.actions(element)
        let rowSummary = reader.rowTextSummary(element, role: role)
        let roleDescription = reader.roleDescription(element, role: role)
        let title = reader.stringAttribute(element, kAXTitleAttribute as String)
        let label = reader.stringAttribute(element, kAXDescriptionAttribute as String)
        let url = reader.stringAttribute(element, kAXURLAttribute as String)
        let linkText = role == "AXLink" ? reader.descendantTextSnippets(element, limit: 2, maxDepth: 3).first : nil
        let baseNode = ControlDescription(
            role: role,
            roleDescription: roleDescription,
            title: title,
            label: label,
            linkText: linkText,
            value: value,
            placeholder: placeholder,
            url: url,
            traits: [],
            rawActions: rawActions,
            childCount: children.count,
            rowSummary: rowSummary
        )
        let name = ControlPresentation.displayName(baseNode)
        let meaningful = ControlPresentation.meaningfulActions(rawActions, role: role)
        let localFrame = reader.frame(element, windowBounds: windowBounds)
        let traits = reader.traitsFor(element, role: role)
        let webAreaDepth = reader.webAreaDepth(role: role, ancestors: ancestors)
        let summary = reader.genericTextSummary(element, role: role, name: name, actions: meaningful, traits: traits)
        let node = ControlDescription(
            role: role,
            roleDescription: roleDescription,
            title: title,
            label: label,
            linkText: linkText,
            value: value,
            placeholder: placeholder,
            url: url,
            traits: traits,
            rawActions: rawActions,
            childCount: children.count,
            summary: summary,
            rowSummary: rowSummary,
            webAreaDepth: webAreaDepth
        )
        if ControlPresentation.shouldElide(node) {
            renderChildren(children, depth: depth, ancestors: ancestors + [element])
            return
        }

        let index = nextIndex
        nextIndex += 1
        let line = ControlPresentation.line(index: index, node: node)
        lines.append(String(repeating: "\t", count: depth) + line)
        records[index] = Control(
            index: index,
            element: element,
            localFrame: localFrame,
            actions: rawActions,
            signature: elementSignature(node),
            disabled: traits.contains("disabled"), description: node, depth: depth
        )
        if let focused, CFEqual(focused, element) {
            focusedElementId = index
            focusedSummary = line
        }
        if summary != nil || ControlPresentation.shouldSuppressChildren(node) {
            return
        }
        let parent = parentIndex
        parentIndex = index
        defer { parentIndex = parent }
        if compactBrowserTabs, let tabStripCompaction = tabStripCompaction(parent: node, children: children) {
            let retained = children.enumerated().filter { tabStripCompaction.retainedIndexes.contains($0.offset) }.map(\.element)
            renderChildren(retained, depth: depth + 1, ancestors: ancestors + [element])
            lines.append(
                String(repeating: "\t", count: depth + 1) +
                    "... \(tabStripCompaction.omittedCount) inactive browser tabs omitted"
            )
            return
        }
        let childLineStart = lines.count
        renderChildren(children, depth: depth + 1, ancestors: ancestors + [element])
        if compactBrowserTabs {
            compactRenderedBrowserTabs(parent: node, startLine: childLineStart, depth: depth + 1)
        }
    }

    /// Stops at the node or depth limit with a note of how many children were left, so the agent can read that subtree.
    private func renderChildren(_ children: [AXUIElement], depth: Int, ancestors: [AXUIElement]) {
        for (position, child) in children.enumerated() {
            // browser-tab compaction drops records, so the limit counts what is kept, as on Linux and Windows.
            guard records.count < scanLimit, depth < Self.maxDepth else {
                truncated = true
                if let parentIndex { cutoffParents.insert(parentIndex) }
                maxDepthReached = maxDepthReached || depth >= Self.maxDepth
                lines.append(String(repeating: "\t", count: depth) + "... \(children.count - position) more not shown (snapshot limit)")
                return
            }
            render(child, depth: depth, ancestors: ancestors)
        }
    }

    private func tabStripCompaction(parent: ControlDescription, children: [AXUIElement]) -> SnapshotTabStripCompaction? {
        let childNodes = children.map { child in
            let role = reader.stringAttribute(child, kAXRoleAttribute as String) ?? "AXUnknown"
            return ControlDescription(
                role: role,
                roleDescription: reader.roleDescription(child, role: role),
                title: reader.stringAttribute(child, kAXTitleAttribute as String),
                label: reader.stringAttribute(child, kAXDescriptionAttribute as String),
                value: reader.valueString(child, role: role),
                traits: reader.traitsFor(child, role: role)
            )
        }
        // browsers expose every open tab through AX; retaining only the active
        // tab keeps snapshots focused on the current page instead of stale tab titles.
        return ControlPresentation.tabStripCompaction(parent: parent, children: childNodes)
    }

    private func compactRenderedBrowserTabs(parent: ControlDescription, startLine: Int, depth: Int) {
        guard ControlPresentation.roleText(parent) == "scroll area" else { return }
        let indent = String(repeating: "\t", count: depth)
        let tabLineIndexes = lines.indices.dropFirst(startLine).filter { lineIndex in
            isDirectRenderedBrowserTabLine(lines[lineIndex], indent: indent)
        }
        guard tabLineIndexes.count >= 10 else { return }
        let activeLineIndexes = Set(tabLineIndexes.filter { lineIndex in
            isActiveRenderedBrowserTabLine(lines[lineIndex])
        })
        guard !activeLineIndexes.isEmpty else { return }

        let insertionIndex = tabLineIndexes.first!
        var omittedCount = 0
        for lineIndex in tabLineIndexes.reversed() where !activeLineIndexes.contains(lineIndex) {
            if let recordIndex = renderedElementIndex(lines[lineIndex], indent: indent) {
                records.removeValue(forKey: recordIndex)
                if focusedElementId == recordIndex {
                    focusedElementId = nil
                    focusedSummary = nil
                }
            }
            lines.remove(at: lineIndex)
            omittedCount += 1
        }
        guard omittedCount > 0 else { return }
        lines.insert("\(indent)... \(omittedCount) inactive browser tabs omitted", at: insertionIndex)
    }
}

extension ControlTree {
    /// Swaps the walk-order indexes for ones carried over from the previous snapshot of this window.
    func carryOverIndexes(from previous: Snapshot?) -> (order: [Int], nextFreshIndex: Int) {
        let walked = records.values.sorted { $0.index < $1.index }
        let assignment = StableElementIndexes.assign(
            current: walked.map(\.element),
            previous: previous?.elementOrder.compactMap { index in
                previous?.elements[index].map { (key: $0.element, index: index) }
            } ?? [],
            previousNextFreshIndex: previous?.nextFreshElementIndex ?? 1
        )
        let renumbered = Dictionary(uniqueKeysWithValues: zip(walked.map(\.index), assignment.indexes))
        cutoffParents = Set(cutoffParents.compactMap { renumbered[$0] })
        records = Dictionary(uniqueKeysWithValues: zip(walked, assignment.indexes).map { record, index in
            (index, Control(index: index, element: record.element, localFrame: record.localFrame, actions: record.actions, signature: record.signature, disabled: record.disabled, description: record.description, depth: record.depth))
        })
        lines = lines.map { StableElementIndexes.renumber(line: $0, indexes: renumbered) }
        focusedElementId = focusedElementId.flatMap { renumbered[$0] }
        focusedSummary = focusedSummary.map { StableElementIndexes.renumber(line: $0, indexes: renumbered) }
        return (assignment.indexes, assignment.nextFreshIndex)
    }
}

private final class AXSnapshotReader {
    private enum CachedAttribute {
        case missing
        case found(CFTypeRef)
    }

    private final class ElementCache {
        let element: AXUIElement
        var loadedAttributeNames = false
        var advertisedAttributes: Set<String>?
        var attributes: [String: CachedAttribute] = [:]
        var actions: [String]?
        var settable: [String: Bool] = [:]

        init(element: AXUIElement) {
            self.element = element
        }
    }

    private var elementsByHash: [CFHashCode: [ElementCache]] = [:]
    private static let standardRoleDescriptions = StandardRoleDescriptions.system()

    func stringAttribute(_ element: AXUIElement, _ attribute: String) -> String? {
        guard let value = copyAttribute(element, attribute) else { return nil }
        if CFGetTypeID(value) == CFStringGetTypeID(), let string = value as? String {
            let trimmed = string.trimmingCharacters(in: .whitespacesAndNewlines)
            return trimmed.isEmpty ? nil : trimmed
        }
        if CFGetTypeID(value) == CFURLGetTypeID(), let url = value as? URL {
            return url.absoluteString
        }
        return nil
    }

    func boolAttribute(_ element: AXUIElement, _ attribute: String) -> Bool? {
        copyAttribute(element, attribute) as? Bool
    }

    func numberAttribute(_ element: AXUIElement, _ attribute: String) -> NSNumber? {
        copyAttribute(element, attribute) as? NSNumber
    }

    func copyArray(_ element: AXUIElement, _ attribute: String) -> [AXUIElement]? {
        copyAttribute(element, attribute) as? [AXUIElement]
    }

    func actions(_ element: AXUIElement) -> [String] {
        let cache = cache(for: element)
        if let actions = cache.actions {
            return actions
        }
        var value: CFArray?
        let actions = answered { AXUIElementCopyActionNames(element, &value) } == .success ? value as? [String] ?? [] : []
        cache.actions = actions
        return actions
    }

    func isSettable(_ element: AXUIElement, _ attribute: String) -> Bool {
        let cache = cache(for: element)
        if let cached = cache.settable[attribute] {
            return cached
        }
        var settable = DarwinBoolean(false)
        let value = answered { AXUIElementIsAttributeSettable(element, attribute as CFString, &settable) } == .success && settable.boolValue
        cache.settable[attribute] = value
        return value
    }

    /// Set once the app waits out a messaging timeout; later reads return nothing instead of each waiting it out again.
    private(set) var appStoppedResponding = false

    private func answered(_ call: () -> AXError) -> AXError? {
        guard !appStoppedResponding else { return nil }
        let start = CFAbsoluteTimeGetCurrent()
        let result = call()
        if AccessibilityMessaging.timedOut(result, since: start) {
            appStoppedResponding = true
        }
        return result
    }

    func frame(_ element: AXUIElement, windowBounds: CGRect) -> CGRect? {
        guard let absolute = absoluteFrame(element) else { return nil }
        return CGRect(
            x: absolute.minX - windowBounds.minX,
            y: absolute.minY - windowBounds.minY,
            width: absolute.width,
            height: absolute.height
        )
    }

    func primaryChildren(_ element: AXUIElement, role: String, ancestors: [AXUIElement], windowBounds: CGRect) -> [AXUIElement] {
        if usesRowsAsPrimaryChildren(role: role) {
            let selected = visibleRows(parent: element, ancestors: ancestors, windowBounds: windowBounds)
            if !selected.isEmpty {
                return selected
            }
        }
        return copyArray(element, kAXChildrenAttribute as String) ?? []
    }

    func valueString(_ element: AXUIElement, role: String) -> String? {
        if isSecureTextElement(element, role: role) {
            return "[redacted]"
        }
        if let string = stringAttribute(element, kAXValueAttribute as String) {
            return string
        }
        if let number = numberAttribute(element, kAXValueAttribute as String) {
            return number.stringValue
        }
        return nil
    }

    /// A standard description reads in English whatever the app's language; the app's own wording stays as written.
    func roleDescription(_ element: AXUIElement, role: String) -> String? {
        guard let description = stringAttribute(element, kAXRoleDescriptionAttribute as String) else { return nil }
        return Self.standardRoleDescriptions.english(role: role, description: description) ?? description
    }

    func placeholderString(_ element: AXUIElement) -> String? {
        stringAttribute(element, "AXPlaceholderValue") ?? stringAttribute(element, "AXPlaceholder")
    }

    func traitsFor(_ element: AXUIElement, role: String) -> [String] {
        var traits: [String] = []
        if boolAttribute(element, kAXSelectedAttribute as String) == true { traits.append("selected") }
        if boolAttribute(element, kAXExpandedAttribute as String) == true { traits.append("expanded") }
        if boolAttribute(element, kAXEnabledAttribute as String) == false { traits.append("disabled") }
        if valueSettableRoles.contains(role), isSettable(element, kAXValueAttribute as String) { traits.append("settable") }
        return traits
    }

    func genericTextSummary(
        _ element: AXUIElement,
        role: String,
        name: String?,
        actions: [String],
        traits: [String]
    ) -> String? {
        guard (role == kAXGroupRole as String || role == kAXUnknownRole as String),
              name == nil,
              actions.isEmpty,
              traits.isEmpty,
              isPlainTextSubtree(element, maxDepth: 4)
        else {
            return nil
        }
        let texts = descendantTextSnippets(element, limit: 8, maxDepth: 4)
        guard texts.count >= 2 else { return nil }
        let summary = texts.joined(separator: " ")
        guard summary.count <= 220 else { return nil }
        return summary
    }

    func rowTextSummary(_ element: AXUIElement, role: String) -> String? {
        guard ["AXRow", "AXCell", "AXOutlineRow"].contains(role) else { return nil }
        let texts = descendantTextSnippets(element, limit: 6, maxDepth: 3)
        guard !texts.isEmpty else { return nil }
        return texts.joined(separator: " ")
    }

    func descendantTextSnippets(_ element: AXUIElement, limit: Int, maxDepth: Int) -> [String] {
        var values: [String] = []
        var seen = Set<String>()

        func collect(_ node: AXUIElement, depth: Int) {
            guard values.count < limit, depth <= maxDepth else { return }
            let role = stringAttribute(node, kAXRoleAttribute as String) ?? ""
            if role == kAXStaticTextRole as String || role == "AXLink" {
                for candidate in [
                    stringAttribute(node, kAXValueAttribute as String),
                    stringAttribute(node, kAXTitleAttribute as String),
                    stringAttribute(node, kAXDescriptionAttribute as String),
                ] {
                    guard let candidate else { continue }
                    let text = preview(candidate, maxLength: 80)
                    guard !text.isEmpty, seen.insert(text).inserted else { continue }
                    values.append(text)
                    if values.count >= limit { return }
                }
            }
            for child in copyArray(node, kAXChildrenAttribute as String) ?? [] {
                collect(child, depth: depth + 1)
                if values.count >= limit { return }
            }
        }

        collect(element, depth: 0)
        return values
    }

    func webAreaDepth(role: String, ancestors: [AXUIElement]) -> Int? {
        if role == "AXWebArea" { return 0 }
        guard let index = ancestors.firstIndex(where: { stringAttribute($0, kAXRoleAttribute as String) == "AXWebArea" }) else {
            return nil
        }
        return ancestors.count - index
    }

    private func copyAttribute(_ element: AXUIElement, _ attribute: String) -> CFTypeRef? {
        let cache = cache(for: element)
        if let cached = cache.attributes[attribute] {
            switch cached {
            case .missing:
                return nil
            case let .found(value):
                return value
            }
        }
        if let advertisedAttributes = advertisedAttributes(cache),
           !ControlPresentation.supportsAttribute(attribute, advertisedAttributes: advertisedAttributes) {
            cache.attributes[attribute] = .missing
            return nil
        }
        var value: CFTypeRef?
        guard answered({ AXUIElementCopyAttributeValue(element, attribute as CFString, &value) }) == .success, let value else {
            cache.attributes[attribute] = .missing
            return nil
        }
        cache.attributes[attribute] = .found(value)
        return value
    }

    private func advertisedAttributes(_ cache: ElementCache) -> Set<String>? {
        if cache.loadedAttributeNames {
            return cache.advertisedAttributes
        }
        cache.loadedAttributeNames = true
        var value: CFArray?
        guard answered({ AXUIElementCopyAttributeNames(cache.element, &value) }) == .success, let attributes = value as? [String] else {
            return nil
        }
        cache.advertisedAttributes = Set(attributes)
        return cache.advertisedAttributes
    }

    private func absoluteFrame(_ element: AXUIElement) -> CGRect? {
        guard let positionValue = copyAttribute(element, kAXPositionAttribute as String),
              let sizeValue = copyAttribute(element, kAXSizeAttribute as String)
        else {
            return nil
        }
        var point = CGPoint.zero
        var size = CGSize.zero
        guard AXValueGetValue(positionValue as! AXValue, .cgPoint, &point),
              AXValueGetValue(sizeValue as! AXValue, .cgSize, &size)
        else {
            return nil
        }
        return CGRect(origin: point, size: size)
    }

    private func visibleRows(parent: AXUIElement, ancestors: [AXUIElement], windowBounds: CGRect) -> [AXUIElement] {
        let visibleAttr = copyArray(parent, "AXVisibleRows")
        let scrollAreaFrames = ancestors.compactMap { ancestor -> CGRect? in
            guard stringAttribute(ancestor, kAXRoleAttribute as String) == "AXScrollArea" else { return nil }
            return frame(ancestor, windowBounds: windowBounds)
        }
        let clip = VisibleRowSelection.clipRect(
            windowSize: windowBounds.size,
            parentFrame: frame(parent, windowBounds: windowBounds),
            scrollAreaFrames: scrollAreaFrames
        )
        return VisibleRowSelection.select(
            visibleRows: visibleAttr,
            allRows: { copyArray(parent, kAXRowsAttribute as String) ?? [] },
            clipRect: clip,
            rowFrame: { frame($0, windowBounds: windowBounds) }
        )
    }

    func isSecureTextElement(_ element: AXUIElement) -> Bool {
        isSecureTextElement(element, role: stringAttribute(element, kAXRoleAttribute as String) ?? "")
    }

    func isSecureTextElement(_ element: AXUIElement, role: String) -> Bool {
        guard ControlPresentation.shouldProbeSecureTextMetadata(role: role) else {
            return false
        }
        let haystack = [
            role,
            stringAttribute(element, kAXSubroleAttribute as String) ?? "",
            stringAttribute(element, kAXTitleAttribute as String) ?? "",
            stringAttribute(element, kAXDescriptionAttribute as String) ?? "",
            placeholderString(element) ?? "",
        ].joined(separator: " ").lowercased()
        return haystack.contains("密码") || haystack.contains("验证码") || haystack.contains("secure") ||
            haystack.contains("password") ||
            haystack.contains("passcode") ||
            haystack.contains("verification code") ||
            haystack.contains("one-time code")
    }

    private func isPlainTextSubtree(_ element: AXUIElement, maxDepth: Int) -> Bool {
        var sawText = false
        let allowedContainerRoles: Set<String> = [
            kAXGroupRole as String,
            kAXUnknownRole as String,
            kAXStaticTextRole as String,
            "AXLink",
            "AXImage",
        ]

        func visit(_ node: AXUIElement, depth: Int) -> Bool {
            guard depth <= maxDepth else { return false }
            let role = stringAttribute(node, kAXRoleAttribute as String) ?? "AXUnknown"
            guard allowedContainerRoles.contains(role) else { return false }
            if role == kAXStaticTextRole as String || role == "AXLink" {
                sawText = true
            }
            guard ControlPresentation.meaningfulActions(actions(node), role: role).isEmpty else { return false }
            for child in copyArray(node, kAXChildrenAttribute as String) ?? [] {
                guard visit(child, depth: depth + 1) else { return false }
            }
            return true
        }

        return visit(element, depth: 0) && sawText
    }

    private func cache(for element: AXUIElement) -> ElementCache {
        let hash = CFHash(element)
        if let cache = elementsByHash[hash]?.first(where: { CFEqual($0.element, element) }) {
            return cache
        }
        let cache = ElementCache(element: element)
        elementsByHash[hash, default: []].append(cache)
        return cache
    }
}

private let valueSettableRoles: Set<String> = [
    kAXCheckBoxRole as String,
    kAXComboBoxRole as String,
    kAXRadioButtonRole as String,
    "AXSearchField",
    kAXSliderRole as String,
    kAXTextAreaRole as String,
    kAXTextFieldRole as String,
]

private func usesRowsAsPrimaryChildren(role: String) -> Bool {
    [
        kAXBrowserRole as String,
        kAXListRole as String,
        kAXOutlineRole as String,
        kAXTableRole as String,
    ].contains(role)
}

private func isDirectRenderedBrowserTabLine(_ line: String, indent: String) -> Bool {
    guard line.hasPrefix(indent), !line.dropFirst(indent.count).hasPrefix("\t") else {
        return false
    }
    let text = String(line.dropFirst(indent.count))
    return text.range(of: #"^\d+ tab($| \(|,)"#, options: .regularExpression) != nil
}

private func isActiveRenderedBrowserTabLine(_ line: String) -> Bool {
    line.contains("(selected") || line.contains("Value: 1")
}

private func renderedElementIndex(_ line: String, indent: String) -> Int? {
    let text = line.dropFirst(indent.count)
    let digits = text.prefix { character in
        character >= "0" && character <= "9"
    }
    return Int(digits)
}

private func sanitize(_ value: String) -> String {
    value.replacingOccurrences(of: "\n", with: " ").replacingOccurrences(of: "\r", with: " ")
}

private func preview(_ value: String, maxLength: Int = 120) -> String {
    let clean = sanitize(value)
    if clean.count <= maxLength {
        return clean
    }
    return String(clean.prefix(maxLength)) + "..."
}

private func actionMetadata(
    path: String,
    actionName: String? = nil,
    fallbackReason: String? = nil,
    verification: [String: Any]? = nil,
    scrollPosition: ScrollPositionReport? = nil
) -> [String: Any] {
    var metadata: [String: Any] = [
        "path": path,
        "actionName": jsonNullable(actionName),
        "fallbackReason": jsonNullable(fallbackReason),
    ]
    if let verification {
        metadata["verification"] = verification
    }
    if let scrollPosition {
        metadata["scrollPosition"] = [
            "axis": scrollPosition.axis.rawValue,
            "before": scrollPosition.before,
            "after": scrollPosition.after,
        ]
    }
    return metadata
}

// results never repeat the written text or field contents, so --value-stdin / --text-stdin secrets stay out of transcripts.
private func verifiedAction(property: String) -> [String: Any] {
    ["state": "verified", "property": property]
}

private func unverifiedAction(reason: String, actualPreview: String? = nil) -> [String: Any] {
    [
        "state": "unverified",
        "reason": reason,
        "actualPreview": jsonNullable(actualPreview),
    ]
}

private func jsonNullable<T>(_ value: T?) -> Any {
    value ?? NSNull()
}

private struct WindowCandidate {
    let windowId: CGWindowID
    let layer: Int
    var bounds: CGRect
    let title: String?
    let alpha: CGFloat
    var isOnScreen: Bool
    let sharingState: Int?

    var score: Int {
        var value = Int(bounds.width * bounds.height)
        if layer == 0 { value += 1_000_000_000 }
        if title != nil && title?.isEmpty == false { value += 10_000_000 }
        if alpha >= 0.99 { value += 100_000 }
        return value
    }
}

private struct WindowCapture {
    let windowId: CGWindowID
    let layer: Int
    let bounds: CGRect
    let title: String?
    let image: CapturedImage?

    static func resolve(
        pid: pid_t,
        titleHint: String?,
        windowId: CGWindowID?,
        windowIndex: Int?,
        captureImage: Bool
    ) -> WindowCapture? {
        resolve(
            candidates: candidates(pid: pid),
            titleHint: titleHint,
            windowId: windowId,
            windowIndex: windowIndex,
            captureImage: captureImage
        )
    }

    static func resolve(
        candidates: [WindowCandidate],
        titleHint: String?,
        windowId: CGWindowID?,
        windowIndex: Int?,
        captureImage: Bool
    ) -> WindowCapture? {
        if let windowId {
            guard let candidate = candidates.first(where: { $0.windowId == windowId }) else { return nil }
            return WindowCapture(candidate: candidate, captureImage: captureImage)
        }
        if let windowIndex {
            let visibleWindows = candidates.filter { $0.layer == 0 }
            guard visibleWindows.indices.contains(windowIndex) else { return nil }
            return WindowCapture(candidate: visibleWindows[windowIndex], captureImage: captureImage)
        }
        guard let best = candidates.sorted(by: { lhs, rhs in
            // the focused window's title can name a window on another Space; a visible window still comes first.
            if lhs.isOnScreen != rhs.isOnScreen { return lhs.isOnScreen }
            if let titleHint, lhs.title == titleHint, rhs.title != titleHint { return true }
            if let titleHint, rhs.title == titleHint, lhs.title != titleHint { return false }
            return lhs.score > rhs.score
        }).first else {
            return nil
        }
        return WindowCapture(candidate: best, captureImage: captureImage)
    }

    private init(candidate: WindowCandidate, captureImage: Bool) {
        self.windowId = candidate.windowId
        self.layer = candidate.layer
        self.bounds = candidate.bounds
        self.title = candidate.title
        // probing image APIs before TCC preflight can raise Screen
        // Recording prompts, even for screenshot:false calls.
        if captureImage {
            self.image = Self.captureImage(windowId: candidate.windowId, bounds: candidate.bounds)
        } else {
            self.image = nil
        }
    }

    /// Off-screen windows include minimized, hidden and other-Space ones, but also closed windows apps keep; see `windowInventory`.
    static func candidates(pid: pid_t, includeOffScreen: Bool = false) -> [WindowCandidate] {
        var sharingStateReadable: Bool?
        return windowInfos(includeOffScreen: includeOffScreen)
            .compactMap { info in
                guard info[kCGWindowOwnerPID as String] as? pid_t == pid else { return nil }
                return candidate(info, includeOffScreen: includeOffScreen, sharingStateReadable: &sharingStateReadable)
            }
            .sorted { lhs, rhs in
                lhs.score > rhs.score
            }
    }

    /// Processes with an on-screen window at the normal level, the windows `computer.windows` lists; leaves out the Dock, banners and overlays.
    static func ownersOfStandardWindows() -> Set<pid_t> {
        var sharingStateReadable: Bool?
        return Set(windowInfos(includeOffScreen: false).compactMap { info in
            guard let owner = info[kCGWindowOwnerPID as String] as? pid_t,
                  candidate(info, includeOffScreen: false, sharingStateReadable: &sharingStateReadable)?.layer == 0
            else { return nil }
            return owner
        })
    }

    /// Every on-screen window of the process, however small: menus and popovers count as something a click opened.
    static func onScreenWindowIDs(pid: pid_t) -> Set<CGWindowID> {
        Set(windowInfos(includeOffScreen: false).compactMap { info in
            guard info[kCGWindowOwnerPID as String] as? pid_t == pid, let number = info[kCGWindowNumber as String] as? NSNumber else {
                return nil
            }
            return CGWindowID(number.uint32Value)
        })
    }

    private static func windowInfos(includeOffScreen: Bool) -> [[String: Any]] {
        let options: CGWindowListOption = includeOffScreen ? [.optionAll, .excludeDesktopElements] : [.optionOnScreenOnly]
        return CGWindowListCopyWindowInfo(options, kCGNullWindowID) as? [[String: Any]] ?? []
    }

    /// `sharingStateReadable` caches, for one window list, whether this process holds Screen Recording.
    private static func candidate(_ info: [String: Any], includeOffScreen: Bool, sharingStateReadable: inout Bool?) -> WindowCandidate? {
        guard let number = info[kCGWindowNumber as String] as? NSNumber,
              let layer = info[kCGWindowLayer as String] as? Int,
              let boundsDictionary = info[kCGWindowBounds as String] as? NSDictionary,
              let bounds = CGRect(dictionaryRepresentation: boundsDictionary),
              bounds.width >= 48,
              bounds.height >= 48
        else {
            return nil
        }
        let alpha = info[kCGWindowAlpha as String] as? CGFloat ?? 1
        guard alpha > 0.01 else { return nil }
        let sharing = (info[kCGWindowSharingState as String] as? NSNumber).map { $0.intValue }
        if sharing == 0 {
            // without Screen Recording, CoreGraphics reports 0 for every other app's window, so 0 means
            // "opted out of capture" only with the grant; dropping it otherwise hid every window.
            let readable = sharingStateReadable ?? screenCaptureTrusted()
            sharingStateReadable = readable
            if readable { return nil }
        }
        // CoreGraphics omits the key for off-screen windows, and every window of an on-screen-only list is on screen.
        let isOnScreen = (info[kCGWindowIsOnscreen as String] as? Bool) ?? !includeOffScreen
        return WindowCandidate(
            windowId: CGWindowID(number.uint32Value),
            layer: layer,
            bounds: bounds,
            title: info[kCGWindowName as String] as? String,
            alpha: alpha,
            isOnScreen: isOnScreen,
            sharingState: sharing
        )
    }

    func screenshotPayload(_ options: ScreenshotOptions) -> ScreenshotPayload? {
        let detailed = options.maxScale != nil || options.maxEdge != nil
        guard let image, let encoded = ScreenshotEncoding.encode(
            image.image, windowWidth: bounds.width, options: options,
            maxBytes: detailed ? ScreenshotEncoding.detailedBytes : ScreenshotEncoding.compactBytes
        ) else {
            return nil
        }
        return ScreenshotPayload(
            data: encoded.data.base64EncodedString(),
            format: encoded.format,
            width: encoded.width,
            height: encoded.height,
            scale: Double(encoded.width) / max(Double(bounds.width), 1)
        )
    }

    private static func captureImage(windowId: CGWindowID, bounds: CGRect) -> CapturedImage? {
        if #available(macOS 14, *),
           let image = captureImageWithScreenCaptureKit(windowId: windowId, bounds: bounds) {
            return CapturedImage(image: image, engine: "screenCaptureKit")
        }
        if let image = captureWindowFrame(windowId, bounds) {
            return CapturedImage(image: image, engine: "screenCaptureKit")
        }
        return nil
    }

    @available(macOS 14, *)
    private static func captureImageWithScreenCaptureKit(windowId: CGWindowID, bounds: CGRect) -> CGImage? {
        try? BlockingAsync.run(timeout: 3) {
            let content = try await SCShareableContent.current
            guard let window = content.windows.first(where: { $0.windowID == windowId }) else {
                return nil
            }
            let filter = SCContentFilter(desktopIndependentWindow: window)
            let configuration = screenshotConfiguration(for: bounds)
            return try await SCScreenshotManager.captureImage(contentFilter: filter, configuration: configuration)
        }
    }
}

private final class AsyncBox<T>: @unchecked Sendable {
    var result: Result<T, Error>?
}

private enum BlockingAsync {
    static func run<T>(
        timeout: TimeInterval,
        timeoutMessage: String = "screenshot capture timed out",
        operation: @escaping @Sendable () async throws -> T
    ) throws -> T {
        let semaphore = DispatchSemaphore(value: 0)
        let box = AsyncBox<T>()
        let task = Task.detached {
            do {
                box.result = .success(try await operation())
            } catch {
                box.result = .failure(error)
            }
            semaphore.signal()
        }
        guard semaphore.wait(timeout: .now() + timeout) == .success else {
            task.cancel()
            throw ComputerError.coded("action_timeout", timeoutMessage)
        }
        return try box.result!.get()
    }
}

private enum Input {
    static func click(
        at point: CGPoint,
        button: MouseButtonSelection,
        count: Int,
        modifiers: [KeyModifier],
        targetWindow: Snapshot
    ) throws -> UnfocusedTargetClick? {
        let window = inputTarget(targetWindow)
        let target = syntheticClickRecipient(pid: window.pid, windowId: window.windowID)
        let refusedFocus = !isWindowFocused(pid: targetWindow.app.pid, id: targetWindow.windowId)
        let appFocusedWindow = refusedFocus ? focusedWindowId(of: targetWindow.app) : nil
        let unfocusedClick = refusedFocus && appFocusedWindow != window.windowID
            ? UnfocusedTargetClick(
                focusedWindowID: appFocusedWindow,
                windowIDs: WindowCapture.onScreenWindowIDs(pid: window.pid)
            )
            : nil
        func checkRecipient(delivered: Int) throws {
            let observation = refusedFocus
                ? unfocusedPanelRecipient(snapshot: targetWindow, point: point)
                : currentSyntheticClickRecipient(snapshot: targetWindow, point: point)
            // The last press may close a menu or panel. Never send another press after it closes.
            if delivered == count && observation == .dismissed { return }
            guard observation == .focused(target) else {
                let recovery = delivered == 0
                    ? "No input was sent. Observe the window again."
                    : "\(delivered) press(es) may already have been delivered. Verify before retrying."
                throw ComputerError.coded("window_not_focused", "The pointer recipient changed for pid \(window.pid) window \(window.windowID). \(recovery)")
            }
        }
        let flags = eventFlags(modifiers)
        for press in 1...count {
            try checkRecipient(delivered: press - 1)
            try withTransportErrors {
                try WindowInput.press(window, at: point, button: button, clickState: Int64(press), flags: flags)
            }
            try checkRecipient(delivered: press)
        }
        return unfocusedClick
    }

    static func keyEvents(_ key: String) throws -> [CGEvent] {
        try keyEvents(try parseKey(key))
    }

    static func keyEvents(_ parsed: ParsedKey) throws -> [CGEvent] {
        try withTransportErrors {
            try WindowInput.chordEvents(
                keyCode: parsed.keyCode,
                modifiers: parsed.modifiers.map { (keyCode: $0.keyCode, flag: $0.flag) }
            )
        }
    }

    static func withPasteboardText(_ text: String, _ body: () throws -> Void) throws {
        let pasteboard = NSPasteboard.general
        let previousItems: [NSPasteboardItem] = pasteboard.pasteboardItems?.map { item in
            let copy = NSPasteboardItem()
            for type in item.types {
                if let data = item.data(forType: type) {
                    copy.setData(data, forType: type)
                }
            }
            return copy
        } ?? []
        // The host can cancel by terminating the helper. Keep the restoration
        // inside the same critical section as the temporary clipboard write.
        PortalComputerHost.pasteLock.lock()
        defer { PortalComputerHost.pasteLock.unlock() }
        pasteboard.clearContents()
        pasteboard.setString(text, forType: .string)
        let changeCount = pasteboard.changeCount
        defer {
            // posting Cmd+V returns before the receiver reads the pasteboard.
            usleep(200_000)
            if pasteboard.changeCount == changeCount {
                pasteboard.clearContents()
                if !previousItems.isEmpty {
                    pasteboard.writeObjects(previousItems)
                }
            }
        }
        try body()
    }
}

private enum DraftGuard: Error {
    case notEmpty
}

private enum TextInput {
    static func replaceSelection(_ element: AXUIElement, with text: String, property: String = "focusedText", onlyIfEmpty: Bool = false) throws -> [String: Any]? {
        // Chromium applies AX value writes without the input events pages listen to; a contenteditable gets none, so editors like Discord's never see the text.
        guard !WindowInput.isChromiumNode(element),
              !isFileNameField(element),
              isSettable(element, kAXValueAttribute as String),
              let current = rawStringAttribute(element, kAXValueAttribute as String)
        else {
            return nil
        }
        if onlyIfEmpty && !current.isEmpty { throw DraftGuard.notEmpty }
        let selectedRange = selectedTextRange(element) ?? CFRange(location: current.utf16.count, length: 0)
        let startOffset = max(0, min(selectedRange.location, current.utf16.count))
        let endOffset = max(startOffset, min(startOffset + selectedRange.length, current.utf16.count))
        let start = String.Index(utf16Offset: startOffset, in: current)
        let end = String.Index(utf16Offset: endOffset, in: current)
        let next = String(current[..<start]) + text + String(current[end...])
        let writeStart = CFAbsoluteTimeGetCurrent()
        let result = AXUIElementSetAttributeValue(element, kAXValueAttribute as CFString, next as CFString)
        // typing the text as keys after an unanswered write could enter it twice.
        if AccessibilityMessaging.timedOut(result, since: writeStart) {
            throw AccessibilityMessaging.unanswered("the text write")
        }
        guard result == .success else {
            throw ComputerError.coded("action_unconfirmed", "The text write could not be confirmed. Check the field before continuing. Do not repeat the input.")
        }
        // a cached, out-of-process AX tree can show the old value for a moment; any other value is final.
        let readback = settledValueReadback(element) { next == current || ($0 as? String) != current } as? String
        // A delayed AX read can still show the old text. Never send a second
        // insertion or move the caret until the first write is confirmed.
        guard readback == next else {
            return unverifiedAction(reason: "accessibility_action_unasserted")
        }
        setSelectedTextRange(element, CFRange(location: startOffset + text.utf16.count, length: 0))
        return verifiedAction(property: property)
    }

    /// Text sent as keys or a paste: what the focused field should read once it lands.
    struct Insertion {
        let element: AXUIElement
        let expected: String
        let editorKitPrompt: Bool

        /// Nil when the field can't prove the result: none focused, a secure field, no readable value and selection, or text a readback can't confirm.
        init?(into element: AXUIElement?, text: String) {
            guard let element,
                  !AXSnapshotReader().isSecureTextElement(element),
                  let current = rawStringAttribute(element, kAXValueAttribute as String),
                  // settle re-reads the whole value every 25 ms; a terminal's scrollback or a long document is too costly.
                  current.utf16.count <= 64 * 1024
            else {
                return nil
            }
            var selection = TextInput.selectedTextRange(element).flatMap { range -> Range<Int>? in
                range.location >= 0 && range.length >= 0 && range.length <= Int.max - range.location
                    ? range.location..<(range.location + range.length) : nil
            }
            // A prompt can be part of AXValue. Only predict its removal. Never change
            // the actual selection or send another input during verification.
            editorKitPrompt = TextInsertionReadback.hasEditorKitPrompt(current, selection: selection) &&
                (rawAttributeValue(element, "AXDOMClassList") as? [String])?.contains("editor-kit-container") == true
            if editorKitPrompt {
                guard TextInsertionReadback.editorKitContent(current) != text else { return nil }
                selection = 0..<current.utf16.count
            } else if !current.isEmpty && Self.displaysGeneratedText(element, value: current) {
                selection = 0..<current.utf16.count
            }
            guard let expected = TextInsertionReadback.expectedValue(current: current, selection: selection, inserting: text) else {
                return nil
            }
            self.element = element
            self.expected = expected
        }

        static func displaysGeneratedText(_ field: AXUIElement, value: String) -> Bool {
            guard let role = stringAttribute(field, kAXRoleAttribute as String),
                  role == kAXTextAreaRole as String || role == kAXTextFieldRole as String else { return false }
            // Blink assigns generated content a negative node ID. A real draft, even one
            // identical to the prompt, has a DOM text node. Allow single wrapper groups.
            var node = field
            for _ in 0..<4 {
                guard let children = copyArray(node, kAXChildrenAttribute as String), children.count == 1 else { return false }
                node = children[0]
                let role = stringAttribute(node, kAXRoleAttribute as String)
                if role == kAXGroupRole as String { continue }
                guard role == kAXStaticTextRole as String,
                      let id = stringAttribute(node, "ChromeAXNodeId"), let nodeID = Int(id), nodeID < 0 else { return false }
                return rawStringAttribute(node, kAXValueAttribute as String) == value
            }
            return false
        }

        /// Nil when the readback can't tell: the field stopped answering or was still changing at the cap.
        func verification() -> [String: Any]? {
            let outcome = TextInsertionReadback.settle(expected: expected) {
                guard let value = rawStringAttribute(element, kAXValueAttribute as String) else { return nil }
                return editorKitPrompt ? TextInsertionReadback.editorKitContent(value) : value
            }
            switch outcome {
            case .landed:
                return verifiedAction(property: "focusedText")
            case .mismatch:
                // the field may hold part of the text, so the result never shows what it reads.
                return unverifiedAction(reason: "text_mismatch")
            case .undetermined:
                return nil
            }
        }
    }

    // EditorKit exposes one visible prompt followed by separate, zero-size
    // block markers. Real text, a selection or an attachment must stop input.
    static func emptyEditorKitField(_ field: AXUIElement, value: String) -> Bool {
        guard let selection = selectedTextRange(field), selection.length == 0,
              TextInsertionReadback.hasEditorKitPrompt(value, selection: selection.location..<selection.location),
              (rawAttributeValue(field, "AXDOMClassList") as? [String])?.contains("editor-kit-container") == true,
              let children = copyArray(field, kAXChildrenAttribute as String), children.count == 1,
              stringAttribute(children[0], kAXRoleAttribute as String) == kAXGroupRole as String,
              let nodes = copyArray(children[0], kAXChildrenAttribute as String),
              let prompt = nodes.first, let label = rawStringAttribute(prompt, kAXValueAttribute as String),
              stringAttribute(prompt, kAXRoleAttribute as String) == kAXStaticTextRole as String,
              frame(prompt, windowBounds: .zero)?.isEmpty == false,
              label == String(value.prefix(while: { $0 != "\n" })),
              nodes.count == value.split(separator: "\n").count else { return false }
        return nodes.dropFirst().allSatisfy { node in
            stringAttribute(node, kAXRoleAttribute as String) == kAXStaticTextRole as String &&
                rawStringAttribute(node, kAXValueAttribute as String) == "\u{200B}" &&
                frame(node, windowBounds: .zero)?.size == .zero
        }
    }

    static func selectAll(_ element: AXUIElement) -> Bool {
        guard let current = rawStringAttribute(element, kAXValueAttribute as String) else {
            return false
        }
        return setSelectedTextRange(element, CFRange(location: 0, length: current.utf16.count))
    }

    static func selectionVerification(_ element: AXUIElement) -> [String: Any] {
        guard let current = rawStringAttribute(element, kAXValueAttribute as String),
              let selectedRange = selectedTextRange(element),
              selectedRange.location == 0,
              selectedRange.length == current.utf16.count
        else {
            return unverifiedAction(reason: "provider_unavailable")
        }
        return verifiedAction(property: "selection")
    }

    private static func selectedTextRange(_ element: AXUIElement) -> CFRange? {
        var value: CFTypeRef?
        guard AXUIElementCopyAttributeValue(element, kAXSelectedTextRangeAttribute as CFString, &value) == .success,
              let value,
              CFGetTypeID(value) == AXValueGetTypeID()
        else {
            return nil
        }
        var range = CFRange(location: 0, length: 0)
        guard AXValueGetValue(value as! AXValue, .cfRange, &range) else {
            return nil
        }
        return range
    }

    @discardableResult
    private static func setSelectedTextRange(_ element: AXUIElement, _ range: CFRange) -> Bool {
        var mutableRange = range
        guard let value = AXValueCreate(.cfRange, &mutableRange) else {
            return false
        }
        return AXUIElementSetAttributeValue(element, kAXSelectedTextRangeAttribute as CFString, value) == .success
    }
}

private func parseKey(_ spec: String) throws -> ParsedKey {
    do {
        return try KeyboardLayout.parse(spec)
    } catch let error as InputError {
        throw ComputerError.coded("invalid_argument", error.message)
    }
}

private func parseClickModifiers(_ spec: String?) throws -> [KeyModifier] {
    do {
        return try KeyboardLayout.parseModifiers(spec)
    } catch let error as InputError {
        throw ComputerError.coded("invalid_argument", error.message)
    }
}
