// Portal Computer for Being. Adapted from stablyai/orca (MIT), copyright 2026 Lovecast Inc. See NOTICE.
import CoreGraphics
import Foundation

/// The accessibility reads an element action needs before it sends input, so the policy runs against a fake tree in tests.
protocol ElementActionabilityAccessibility {
    associatedtype Element
    /// AXEnabled; nil when the element does not publish it.
    func isEnabled(_ element: Element) -> Bool?
    /// Frame in global top-left screen points.
    func frame(of element: Element) -> CGRect?
    func role(of element: Element) -> String?
    func subrole(of element: Element) -> String?
    func parent(of element: Element) -> Element?
    func isSame(_ lhs: Element, _ rhs: Element) -> Bool
    /// AXModal: an app-modal window blocks input to the app's other windows.
    func isModal(_ window: Element) -> Bool
    /// The target app's own topmost element at a screen point; nil when the app cannot say.
    func element(at point: CGPoint) -> Element?
    /// Asks the app to scroll the element into view; false when the element does not offer that.
    func scrollToVisible(_ element: Element) throws -> Bool
    /// Pauses before the next check; false once the wait budget is spent.
    func waitBeforeRetry() -> Bool
}

/// Checks that an element can take an action before any input is sent: it is enabled and, for pointer
/// input, it is in view (scrolled there if needed) and is what the app hit-tests under the click point.
enum ElementActionability {
    enum PointerTarget<Element> {
        case ready(CGPoint)
        case notEnabled
        case noFrame
        /// Nothing of the element shows inside its window and scroll areas.
        case outOfView(scrolled: Bool)
        /// Another element is on top at every point tried.
        case covered(by: Element)
    }

    static let maxAncestorDepth = 64

    /// Waits briefly for a disabled element to enable; an element that publishes no AXEnabled counts as enabled.
    static func waitUntilEnabled<AX: ElementActionabilityAccessibility>(_ element: AX.Element, ax: AX) -> Bool {
        while ax.isEnabled(element) == false {
            guard ax.waitBeforeRetry() else { return false }
        }
        return true
    }

    /// Where a pointer click on the element lands, re-checked until it holds or the wait budget runs out.
    static func pointerTarget<AX: ElementActionabilityAccessibility>(
        _ element: AX.Element,
        windowFrame: CGRect,
        ax: AX
    ) throws -> PointerTarget<AX.Element> {
        var scrolled = false
        var scrollTried = false
        var settledFrame: CGRect?
        var last: PointerTarget<AX.Element> = .noFrame
        // one scroll at most, so a target that keeps failing cannot scroll the user's view around.
        func scrollOnce() throws -> Bool {
            guard !scrollTried else { return false }
            scrollTried = true
            scrolled = try ax.scrollToVisible(element)
            return scrolled
        }
        repeat {
            guard ax.isEnabled(element) != false else {
                last = .notEnabled
                continue
            }
            guard let frame = ax.frame(of: element), frame.width > 0, frame.height > 0 else {
                return .noFrame
            }
            // a scroll can animate, and a click mid-animation lands where the element used to be.
            if scrolled, settledFrame.map({ !framesMatch($0, frame) }) ?? true {
                settledFrame = frame
                last = .outOfView(scrolled: true)
                continue
            }
            let (clip, ancestors) = clipRect(of: element, windowFrame: windowFrame, ax: ax)
            let visible = frame.intersection(clip)
            // an element bigger than its viewport cannot be brought fully into view, so it is clicked where it shows.
            let fits = frame.width <= clip.width && frame.height <= clip.height
            if visible.isEmpty || (fits && !visible.contains(CGPoint(x: frame.midX, y: frame.midY))), try scrollOnce() {
                last = .outOfView(scrolled: true)
                continue
            }
            guard !visible.isEmpty else {
                last = .outOfView(scrolled: scrolled)
                if scrolled { continue }
                return last
            }
            switch hitTarget(element, visible: visible, ancestors: ancestors, ax: ax) {
            case let .direct(point):
                return .ready(point)
            case let .ancestorOnly(point):
                // a scroller not exposed as AXScrollArea (a web overflow div) can hide the element behind its own container.
                guard try scrollOnce() else { return .ready(point) }
                last = .outOfView(scrolled: true)
            case let .covered(by: cover):
                last = .covered(by: cover)
                // a table or sticky header inside the scroll area can cover a row that scrolling would clear.
                _ = try scrollOnce()
            }
        } while ax.waitBeforeRetry()
        return last
    }

    /// The part of the screen the element can show in (its window and every scroll area it sits in), plus its ancestors.
    static func clipRect<AX: ElementActionabilityAccessibility>(
        of element: AX.Element,
        windowFrame: CGRect,
        ax: AX
    ) -> (CGRect, [AX.Element]) {
        var visible = windowFrame
        var ancestors: [AX.Element] = []
        var current = element
        for _ in 0..<maxAncestorDepth {
            guard let parent = ax.parent(of: current) else { break }
            ancestors.append(parent)
            let role = ax.role(of: parent)
            if role == "AXScrollArea", let clip = ax.frame(of: parent) {
                visible = visible.intersection(clip)
            }
            if AccessibilityWindowRole.isWindow(role: role, subrole: { ax.subrole(of: parent) }) { break }
            current = parent
        }
        return (visible, ancestors)
    }

    enum Hit<Element> {
        /// The element, inside it, or a hit that shows nothing covers it.
        case direct(CGPoint)
        /// Only the element's own ancestors answered, as when it is see-through to hit tests.
        case ancestorOnly(CGPoint)
        case covered(by: Element)
    }

    static func hitTarget<AX: ElementActionabilityAccessibility>(
        _ element: AX.Element,
        visible: CGRect,
        ancestors: [AX.Element],
        ax: AX
    ) -> Hit<AX.Element> {
        var ancestorPoint: CGPoint?
        var coveredBy: AX.Element?
        for point in candidatePoints(in: visible) {
            guard let hit = ax.element(at: point) else { return .direct(point) }
            switch owner(of: hit, element, ancestors: ancestors, ax: ax) {
            case .clear:
                return .direct(point)
            case .ancestor:
                ancestorPoint = ancestorPoint ?? point
            case .cover:
                coveredBy = coveredBy ?? hit
            }
        }
        if let ancestorPoint { return .ancestorOnly(ancestorPoint) }
        // SAFETY: candidatePoints is never empty, so a loop without a direct or ancestor hit recorded a cover.
        return .covered(by: coveredBy!)
    }

    private enum HitOwner {
        /// The element, inside it, or a hit that shows nothing of the target window is on top.
        case clear
        case ancestor
        case cover
    }

    private static func owner<AX: ElementActionabilityAccessibility>(
        of hit: AX.Element,
        _ element: AX.Element,
        ancestors: [AX.Element],
        ax: AX
    ) -> HitOwner {
        if ancestors.contains(where: { ax.isSame($0, hit) }) { return .ancestor }
        var current = hit
        for _ in 0..<maxAncestorDepth {
            if ax.isSame(current, element) { return .clear }
            // reaching the element's own container first means the hit sits beside the element, on top of it.
            if ancestors.contains(where: { ax.isSame($0, current) }) { return .cover }
            let hitRole = ax.role(of: current)
            if AccessibilityWindowRole.isWindow(role: hitRole, subrole: { ax.subrole(of: current) }) {
                // the app hit-tests its topmost window, but background input is stamped with the target window,
                // so only a modal window on top blocks it; the foreground fence checks other windows on top.
                return ax.isModal(current) ? .cover : .clear
            }
            if hitRole == "AXApplication" {
                // the app found none of its windows there (hidden, minimized, another Space), which says nothing.
                return .clear
            }
            guard let parent = ax.parent(of: current) else { return .cover }
            current = parent
        }
        return .cover
    }

    /// The centre first, then the middle of each quadrant, so a partly covered element is still reachable.
    static func candidatePoints(in rect: CGRect) -> [CGPoint] {
        let center = CGPoint(x: rect.midX, y: rect.midY)
        let quarters = [(0.25, 0.25), (0.75, 0.25), (0.25, 0.75), (0.75, 0.75)].map {
            CGPoint(x: rect.minX + rect.width * $0.0, y: rect.minY + rect.height * $0.1)
        }
        return [center] + quarters
    }

    private static func framesMatch(_ lhs: CGRect, _ rhs: CGRect) -> Bool {
        abs(lhs.minX - rhs.minX) < 0.5 && abs(lhs.minY - rhs.minY) < 0.5
            && abs(lhs.width - rhs.width) < 0.5 && abs(lhs.height - rhs.height) < 0.5
    }
}

/// The accessibility reads and writes a row click needs, so the click policy runs against a fake tree in tests.
protocol RowSelectionAccessibility {
    associatedtype Element
    func role(of element: Element) -> String?
    func isSelected(_ element: Element) -> Bool?
    func parent(of element: Element) -> Element?
    func isSettable(_ attribute: String, on element: Element) -> Bool
    /// Sets AXSelected to true; false when the app refused the write.
    func setSelected(_ element: Element) throws -> Bool
    /// Replaces the container's selection with the member; false when the app refused the write.
    func setSelection(_ attribute: String, of container: Element, to member: Element) throws -> Bool
    /// Re-checks for a moment, since apps apply a selection on a later run-loop turn.
    func settles(_ check: () -> Bool) -> Bool
}

/// A plain click on a list, table or outline row means "select it", yet AXPress on a row often answers
/// success and selects nothing. For a row that read unselected, the selection reading back on is what
/// makes the click count.
enum RowSelectionClick {
    static let rowRoles: Set<String> = ["AXRow", "AXCell", "AXOutlineRow"]
    static let containerRoles: Set<String> = ["AXTable", "AXOutline", "AXList", "AXGrid"]
    static let maxContainerDepth = 6

    enum Outcome: Equatable {
        case selectedByClick
        case selectedByWrite(attribute: String)
        case unselected
    }

    /// Rows that read selected already, or publish no selection, prove nothing by reading selected afterwards.
    static func isUnselectedRow<AX: RowSelectionAccessibility>(_ element: AX.Element, ax: AX) -> Bool {
        guard let role = ax.role(of: element), rowRoles.contains(role) else { return false }
        return selectionShows(element, ax: ax) == false
    }

    /// Call after a click reached the app. A selection write is idempotent, so it is safe even when the
    /// click did something else; it still comes second because it skips the app's own click handling.
    static func confirm<AX: RowSelectionAccessibility>(_ element: AX.Element, ax: AX) throws -> Outcome {
        if ax.settles({ selectionShows(element, ax: ax) == true }) {
            return .selectedByClick
        }
        guard let attribute = try writeSelection(element, ax: ax),
              ax.settles({ selectionShows(element, ax: ax) == true })
        else {
            return .unselected
        }
        return .selectedByWrite(attribute: attribute)
    }

    /// A cell in a table that selects whole rows reads selected through its row.
    static func selectionShows<AX: RowSelectionAccessibility>(_ element: AX.Element, ax: AX) -> Bool? {
        let own = ax.isSelected(element)
        guard own != true, let row = enclosingRow(of: element, ax: ax) else { return own }
        let rowSelected = ax.isSelected(row)
        return rowSelected == true ? true : own ?? rowSelected
    }

    /// Returns the first write the app accepted. It stops there: a selection that has not shown yet may
    /// still land, and a second write could then select something else.
    private static func writeSelection<AX: RowSelectionAccessibility>(_ element: AX.Element, ax: AX) throws -> String? {
        let row = enclosingRow(of: element, ax: ax)
        let isCell = ax.role(of: element) == "AXCell"
        var child = element
        for _ in 0..<maxContainerDepth {
            guard let parent = ax.parent(of: child) else { break }
            guard let role = ax.role(of: parent), containerRoles.contains(role) else {
                child = parent
                continue
            }
            // a spreadsheet owns cell selection on AXSelectedCells; a table that selects rows takes the
            // cell's row; AXSelectedChildren only takes the container's own children.
            let writes: [(String, AX.Element)] = (isCell ? [("AXSelectedCells", element)] : []) + [("AXSelectedRows", row ?? element), ("AXSelectedChildren", child)]
            for (attribute, member) in writes where ax.isSettable(attribute, on: parent) {
                if try ax.setSelection(attribute, of: parent, to: member) {
                    return attribute
                }
            }
            // an outer list's selection is not this row's; writing it would change something else.
            break
        }
        // last, because in a multi-select list AXSelected may add the row to the selection instead of replacing it.
        for target in [element, row].compactMap({ $0 }) where ax.isSettable("AXSelected", on: target) {
            if try ax.setSelected(target) {
                return "AXSelected"
            }
        }
        return nil
    }

    /// Walks up through wrappers such as AXGroup, stopping at a container or another cell.
    private static func enclosingRow<AX: RowSelectionAccessibility>(of element: AX.Element, ax: AX) -> AX.Element? {
        guard ax.role(of: element) == "AXCell" else { return nil }
        var child = element
        for _ in 0..<maxContainerDepth {
            guard let parent = ax.parent(of: child),
                  let role = ax.role(of: parent),
                  role != "AXCell",
                  !containerRoles.contains(role)
            else {
                return nil
            }
            if rowRoles.contains(role) {
                return parent
            }
            child = parent
        }
        return nil
    }
}

/// The accessibility reads a toggle click needs, so the readback policy runs against a fake tree in tests.
protocol ToggleClickAccessibility {
    associatedtype Element
    func role(of element: Element) -> String?
    /// AXValue as a number: 0 off, 1 on, 2 mixed; nil when the element publishes none.
    func toggleValue(of element: Element) -> Int?
}

/// AXPress answers success whether or not the control changed. For a checkbox, switch, radio button or
/// disclosure triangle, its value reading back changed is what makes the press count.
enum ToggleClickReadback {
    // a switch is an AXCheckBox with the AXSwitch subrole.
    static let toggleRoles: Set<String> = ["AXCheckBox", "AXRadioButton", "AXDisclosureTriangle"]

    /// The value a press should change, or nil when reading it back afterwards would prove nothing.
    static func valueBeforePress<AX: ToggleClickAccessibility>(_ element: AX.Element, ax: AX) -> Int? {
        guard let role = ax.role(of: element), toggleRoles.contains(role),
              let value = ax.toggleValue(of: element)
        else {
            return nil
        }
        // pressing a selected radio button leaves it selected.
        return role == "AXRadioButton" && value != 0 ? nil : value
    }

    /// Call once the app has had a moment to apply the press: SwiftUI applies it a few milliseconds later.
    static func changed<AX: ToggleClickAccessibility>(_ element: AX.Element, from before: Int, ax: AX) -> Bool {
        ax.toggleValue(of: element).map { $0 != before } ?? false
    }
}

enum ScrollDirection: String, Sendable {
    case up, down, left, right

    enum Axis: String, Sendable {
        case vertical, horizontal
    }

    var axis: Axis {
        self == .up || self == .down ? .vertical : .horizontal
    }

    /// Expected sign of the scroll bar AXValue delta (0 = top/left, 1 = bottom/right).
    var expectedSign: Double {
        self == .down || self == .right ? 1 : -1
    }

    var opposite: ScrollDirection {
        switch self {
        case .up: return .down
        case .down: return .up
        case .left: return .right
        case .right: return .left
        }
    }

    var pageAction: String {
        switch self {
        case .up: return "AXScrollUpByPage"
        case .down: return "AXScrollDownByPage"
        case .left: return "AXScrollLeftByPage"
        case .right: return "AXScrollRightByPage"
        }
    }
}

struct ScrollBarReading: Equatable, Sendable {
    let value: Double
    let minValue: Double
    let maxValue: Double

    init(value: Double, minValue: Double = 0, maxValue: Double = 1) {
        self.value = value
        self.minValue = minValue
        self.maxValue = maxValue
    }

    var span: Double { maxValue - minValue }

    func tolerance(fraction: Double = 1e-6) -> Double {
        max(span * fraction, 1e-9)
    }

    func isAtTargetBoundary(for direction: ScrollDirection) -> Bool {
        guard span > 0 else { return true }
        let eps = tolerance()
        return direction.expectedSign > 0 ? value >= maxValue - eps : value <= minValue + eps
    }

    func isAtOppositeBoundary(for direction: ScrollDirection) -> Bool {
        isAtTargetBoundary(for: direction.opposite)
    }
}

struct ScrollPositionReport: Equatable, Sendable {
    let axis: ScrollDirection.Axis
    let before: Double
    let after: Double

    init(axis: ScrollDirection.Axis, before: Double, after: Double) {
        self.axis = axis
        self.before = before
        self.after = after
    }
}

enum ScrollBarDelta: Equatable, Sendable {
    case expected, opposite, unchanged
}

protocol ScrollDeliveryAccessibility {
    associatedtype Element
    func availableActions(of element: Element) -> [String]
    func scrollBarReading(of element: Element, axis: ScrollDirection.Axis) -> ScrollBarReading?
    func runAction(_ action: String, on element: Element) throws -> Bool
    func waitForScrollBarChange(of element: Element, axis: ScrollDirection.Axis, from previous: Double, tolerance: Double) -> ScrollBarReading?
}

/// Why: some macOS apps invert AXScroll*ByPage actions, so verify scroll bar AXValue direction.
enum ScrollDelivery {
    enum PageOutcome: Equatable, Sendable {
        case moved(actionName: String, position: ScrollPositionReport?, verified: Bool, detectedInverted: Bool?)
        case atBoundary(actionName: String, position: ScrollPositionReport)
        case noNetChange(actionName: String, position: ScrollPositionReport)
        case wrongDirection(actionName: String, position: ScrollPositionReport)
        case noEffect(actionName: String, position: ScrollPositionReport)
        case unsupported
    }

    enum PointerObservation: Equatable, Sendable {
        case verified(ScrollPositionReport)
        case wrongDirection(ScrollPositionReport)
        case unchangedNative(ScrollPositionReport, atBoundary: Bool)
        case unchangedWeb(ScrollPositionReport)
        case indeterminate
    }

    static func classifyDelta(before: Double, after: Double, direction: ScrollDirection, tolerance: Double) -> ScrollBarDelta {
        let signed = (after - before) * direction.expectedSign
        if signed > tolerance { return .expected }
        if signed < -tolerance { return .opposite }
        return .unchanged
    }

    static func classifyPointerScroll(
        before: ScrollBarReading,
        after: ScrollBarReading?,
        direction: ScrollDirection,
        crossedWebArea: Bool
    ) -> PointerObservation {
        guard let after else { return .indeterminate }
        let position = ScrollPositionReport(axis: direction.axis, before: before.value, after: after.value)
        switch classifyDelta(before: before.value, after: after.value, direction: direction, tolerance: before.tolerance()) {
        case .expected: return .verified(position)
        case .opposite: return .wrongDirection(position)
        case .unchanged:
            return crossedWebArea
                ? .unchangedWeb(position)
                : .unchangedNative(position, atBoundary: before.isAtTargetBoundary(for: direction))
        }
    }

    static func performPageScroll<AX: ScrollDeliveryAccessibility>(
        scrollArea: AX.Element,
        direction: ScrollDirection,
        pageCount: Int,
        knownInverted: Bool,
        allowUnverifiedAction: Bool = false,
        ax: AX
    ) throws -> PageOutcome {
        let count = max(1, pageCount)
        let availableActions = ax.availableActions(of: scrollArea)
        let useInverted = knownInverted && availableActions.contains(direction.opposite.pageAction)
        let primaryDirection = useInverted ? direction.opposite : direction
        let primaryAction = primaryDirection.pageAction
        let alternateAction = primaryDirection.opposite.pageAction

        guard let before = ax.scrollBarReading(of: scrollArea, axis: direction.axis) else {
            guard allowUnverifiedAction, availableActions.contains(direction.pageAction) else { return .unsupported }
            var performed = false
            for _ in 0..<count {
                guard try ax.runAction(direction.pageAction, on: scrollArea) else { break }
                performed = true
            }
            guard performed else { return .unsupported }
            return .moved(actionName: direction.pageAction, position: nil, verified: false, detectedInverted: nil)
        }

        guard availableActions.contains(primaryAction) else { return .unsupported }
        if before.isAtTargetBoundary(for: direction) {
            return .atBoundary(actionName: primaryAction, position: ScrollPositionReport(axis: direction.axis, before: before.value, after: before.value))
        }

        let eps = before.tolerance()
        guard try ax.runAction(primaryAction, on: scrollArea) else { return .unsupported }
        guard let afterFirst = ax.waitForScrollBarChange(of: scrollArea, axis: direction.axis, from: before.value, tolerance: eps) else {
            return .moved(actionName: primaryAction, position: nil, verified: false, detectedInverted: nil)
        }

        switch classifyDelta(before: before.value, after: afterFirst.value, direction: direction, tolerance: eps) {
        case .expected:
            return try finishPageScroll(
                scrollArea: scrollArea,
                action: primaryAction,
                direction: direction,
                remaining: count - 1,
                before: before,
                current: afterFirst,
                detectedInverted: useInverted,
                ax: ax
            )

        case .opposite:
            // some AppKit scroll views invert AXScrollDownByPage/AXScrollUpByPage; undo and step with the opposite action.
            guard availableActions.contains(alternateAction), try ax.runAction(alternateAction, on: scrollArea) else {
                return .wrongDirection(actionName: primaryAction, position: ScrollPositionReport(axis: direction.axis, before: before.value, after: afterFirst.value))
            }
            guard let afterUndo = ax.waitForScrollBarChange(of: scrollArea, axis: direction.axis, from: afterFirst.value, tolerance: eps) else {
                return .moved(actionName: alternateAction, position: nil, verified: false, detectedInverted: nil)
            }
            guard classifyDelta(before: afterFirst.value, after: afterUndo.value, direction: direction, tolerance: eps) == .expected else {
                return .wrongDirection(actionName: primaryAction, position: ScrollPositionReport(axis: direction.axis, before: before.value, after: afterUndo.value))
            }
            let undoOvershotStart = classifyDelta(before: before.value, after: afterUndo.value, direction: direction, tolerance: eps) == .expected
            let remaining = undoOvershotStart ? count - 1 : count
            return try finishPageScroll(
                scrollArea: scrollArea,
                action: alternateAction,
                direction: direction,
                remaining: remaining,
                before: before,
                current: afterUndo,
                detectedInverted: !useInverted,
                ax: ax
            )

        case .unchanged:
            // at the opposite boundary, an inverted primary action is a no-op and probing the alternate cannot move backwards.
            if before.isAtOppositeBoundary(for: direction),
               availableActions.contains(alternateAction),
               try ax.runAction(alternateAction, on: scrollArea) {
                guard let afterProbe = ax.waitForScrollBarChange(of: scrollArea, axis: direction.axis, from: before.value, tolerance: eps) else {
                    return .moved(actionName: alternateAction, position: nil, verified: false, detectedInverted: nil)
                }
                switch classifyDelta(before: before.value, after: afterProbe.value, direction: direction, tolerance: eps) {
                case .expected:
                    return try finishPageScroll(
                        scrollArea: scrollArea,
                        action: alternateAction,
                        direction: direction,
                        remaining: count - 1,
                        before: before,
                        current: afterProbe,
                        detectedInverted: !useInverted,
                        ax: ax
                    )
                case .opposite:
                    return .wrongDirection(actionName: alternateAction, position: ScrollPositionReport(axis: direction.axis, before: before.value, after: afterProbe.value))
                case .unchanged:
                    break
                }
            }
            return .noEffect(actionName: primaryAction, position: ScrollPositionReport(axis: direction.axis, before: before.value, after: afterFirst.value))
        }
    }

    private static func finishPageScroll<AX: ScrollDeliveryAccessibility>(
        scrollArea: AX.Element,
        action: String,
        direction: ScrollDirection,
        remaining: Int,
        before: ScrollBarReading,
        current: ScrollBarReading,
        detectedInverted: Bool,
        ax: AX
    ) throws -> PageOutcome {
        guard let final = try runAdditionalPages(
            scrollArea: scrollArea,
            action: action,
            direction: direction,
            remaining: remaining,
            current: current,
            ax: ax
        ) else {
            return .moved(actionName: action, position: nil, verified: false, detectedInverted: nil)
        }
        let report = ScrollPositionReport(axis: direction.axis, before: before.value, after: final.value)
        switch classifyDelta(before: before.value, after: final.value, direction: direction, tolerance: before.tolerance()) {
        case .expected:
            return .moved(actionName: action, position: report, verified: true, detectedInverted: detectedInverted)
        case .opposite:
            return .wrongDirection(actionName: action, position: report)
        case .unchanged:
            // page actions moved the view then returned to start, so report suspected_noop without wheel fallback.
            return .noNetChange(actionName: action, position: report)
        }
    }

    private static func runAdditionalPages<AX: ScrollDeliveryAccessibility>(
        scrollArea: AX.Element,
        action: String,
        direction: ScrollDirection,
        remaining: Int,
        current initial: ScrollBarReading,
        ax: AX
    ) throws -> ScrollBarReading? {
        var current = initial
        guard remaining > 0 else { return current }
        for _ in 0..<remaining {
            if current.isAtTargetBoundary(for: direction) { break }
            let eps = current.tolerance()
            guard try ax.runAction(action, on: scrollArea) else { break }
            guard let next = ax.waitForScrollBarChange(of: scrollArea, axis: direction.axis, from: current.value, tolerance: eps) else {
                return nil
            }
            let step = classifyDelta(before: current.value, after: next.value, direction: direction, tolerance: eps)
            current = next
            guard step == .expected else { break }
        }
        return current
    }
}
