// Portal Computer for Being. Adapted from stablyai/orca (MIT), copyright 2026 Lovecast Inc. See NOTICE.
import CoreGraphics
import Foundation

struct ControlDescription: Equatable {
    var role: String
    var roleDescription: String?
    var title: String?
    var label: String?
    var linkText: String?
    var value: String?
    var placeholder: String?
    var url: String?
    var traits: [String]
    var rawActions: [String]
    var childCount: Int
    var summary: String?
    var rowSummary: String?
    var webAreaDepth: Int?

    // Keep the original AXURL for identity checks only. Link targets sent to
    // the model omit credentials, query parameters and fragment state.
    var webLink: String? {
        guard role == "AXLink", let url, var parts = URLComponents(string: url),
              let scheme = parts.scheme?.lowercased(), scheme == "https" || scheme == "http",
              let host = parts.host, !host.isEmpty else { return nil }
        parts.user = nil
        parts.password = nil
        parts.query = nil
        parts.fragment = nil
        return parts.string
    }

    init(
        role: String,
        roleDescription: String? = nil,
        title: String? = nil,
        label: String? = nil,
        linkText: String? = nil,
        value: String? = nil,
        placeholder: String? = nil,
        url: String? = nil,
        traits: [String] = [],
        rawActions: [String] = [],
        childCount: Int = 0,
        summary: String? = nil,
        rowSummary: String? = nil,
        webAreaDepth: Int? = nil
    ) {
        self.role = role
        self.roleDescription = roleDescription
        self.title = title
        self.label = label
        self.linkText = linkText
        self.value = value
        self.placeholder = placeholder
        self.url = url
        self.traits = traits
        self.rawActions = rawActions
        self.childCount = childCount
        self.summary = summary
        self.rowSummary = rowSummary
        self.webAreaDepth = webAreaDepth
    }
}

struct SnapshotTabStripCompaction: Equatable {
    var retainedIndexes: Set<Int>
    var omittedCount: Int

    init(retainedIndexes: Set<Int>, omittedCount: Int) {
        self.retainedIndexes = retainedIndexes
        self.omittedCount = omittedCount
    }
}

enum ControlPresentation {
    static func shouldProbeSecureTextMetadata(role: String) -> Bool {
        let normalized = role.lowercased()
        return normalized.contains("text") ||
            normalized.contains("field") ||
            normalized.contains("password") ||
            normalized.contains("search") ||
            normalized.contains("combo")
    }

    static func supportsAttribute(_ attribute: String, advertisedAttributes: Set<String>?) -> Bool {
        guard let advertisedAttributes else { return true }
        // SwiftUI controls (Calculator's keys, System Settings' sidebar) list only AXAttributedDescription,
        // yet answer AXDescription.
        if attribute == "AXDescription", advertisedAttributes.contains("AXAttributedDescription") {
            return true
        }
        return advertisedAttributes.contains(attribute)
    }

    static func displayName(_ node: ControlDescription) -> String? {
        if let title = clean(node.title) {
            return title
        }
        if node.role == "AXLink", let url = clean(node.url), let text = clean(node.linkText ?? node.label ?? node.value) {
            return "[\(markdownEscaped(text))](\(url))"
        }
        if node.role == "AXWebArea" {
            return clean(node.label) ?? clean(node.value)
        }
        if ["AXButton", "AXPopUpButton", "AXImage"].contains(node.role) {
            return clean(node.label)
        }
        if ["AXRow", "AXCell", "AXOutlineRow"].contains(node.role) {
            return clean(node.rowSummary)
        }
        return clean(node.label)
    }

    static func meaningfulActions(_ rawActions: [String], role: String) -> [String] {
        let noisy: Set<String> = [
            "AXPress",
            "AXShowDefaultUI",
            "AXShowAlternateUI",
            "AXShowMenu",
            "AXScrollToVisible",
            "AXConfirm",
            "AXRaise",
        ]
        return rawActions.filter { action in
            if noisy.contains(action) { return false }
            if role == "AXMenu" || role == "AXMenuItem" {
                return action != "AXCancel" && action != "AXPick"
            }
            if role == "AXScrollArea",
               action == "AXScrollLeftByPage" || action == "AXScrollRightByPage",
               (rawActions.contains("AXScrollUpByPage") || rawActions.contains("AXScrollDownByPage")) {
                return false
            }
            return true
        }
    }

    static func shouldElide(_ node: ControlDescription) -> Bool {
        guard node.role == "AXGroup" || node.role == "AXUnknown" else { return false }
        guard displayName(node) == nil,
              node.traits.isEmpty,
              meaningfulActions(node.rawActions, role: node.role).isEmpty,
              clean(node.summary) == nil
        else {
            return false
        }
        if node.webAreaDepth != nil, node.childCount > 1 {
            return false
        }
        return true
    }

    static func shouldSuppressChildren(_ node: ControlDescription) -> Bool {
        if node.role == "AXMenuBarItem" {
            return true
        }
        let name = displayName(node)
        if node.role == "AXLink" && name?.hasPrefix("[") == true {
            return true
        }
        let hasCompactLabel = name != nil || clean(node.value) != nil || clean(node.summary) != nil
        return hasCompactLabel && compactControlRoles.contains(node.role)
    }

    static func shouldSuppressChildren(role: String, name: String? = nil) -> Bool {
        shouldSuppressChildren(ControlDescription(role: role, title: name))
    }

    static func tabStripCompaction(
        parent: ControlDescription,
        children: [ControlDescription]
    ) -> SnapshotTabStripCompaction? {
        guard isBrowserTabStripContainer(parent) else { return nil }
        let tabIndexes = Set(children.indices.filter { isBrowserTabLike(children[$0]) })
        guard tabIndexes.count >= 10 else { return nil }

        let selectedTabIndexes = Set(tabIndexes.filter { isSelectedBrowserTab(children[$0]) })
        guard !selectedTabIndexes.isEmpty else { return nil }

        let nonTabIndexes = Set(children.indices.filter { !tabIndexes.contains($0) })
        let retainedIndexes = nonTabIndexes.union(selectedTabIndexes)
        let omittedCount = tabIndexes.count - selectedTabIndexes.count
        guard omittedCount > 0 else { return nil }
        return SnapshotTabStripCompaction(retainedIndexes: retainedIndexes, omittedCount: omittedCount)
    }

    static func line(index: Int, node: ControlDescription) -> String {
        let name = displayName(node)
        let roleText = roleText(node)
        let meaningful = meaningfulActions(node.rawActions, role: node.role)
        var line = roleText.isEmpty ? "\(index)" : "\(index) \(roleText)"
        if !node.traits.isEmpty { line += " (\(node.traits.joined(separator: ", ")))" }
        if let name { line += " \(sanitize(name))" }
        if node.role != "AXLink", let description = clean(node.label), description != name {
            line += ", Description: \(sanitize(description))"
        }
        if let valueSegment = formattedValueSegment(roleText: roleText, name: name, value: node.value) {
            line += valueSegment
        }
        if let placeholder = clean(node.placeholder), placeholder != name, placeholder != node.value {
            line += name == nil && clean(node.value) == nil ? " Placeholder: \(sanitize(placeholder))" : ", Placeholder: \(sanitize(placeholder))"
        }
        if let summary = clean(node.summary), summary != name {
            line += ", Text: \(sanitize(summary))"
        } else if let rowSummary = clean(node.rowSummary), rowSummary != name {
            line += ", Text: \(sanitize(rowSummary))"
        }
        if !meaningful.isEmpty {
            line += ", Secondary Actions: \(meaningful.map(prettyAction).joined(separator: ", "))"
        }
        return line
    }

    static func roleText(_ node: ControlDescription) -> String {
        if node.role == "AXGroup" || node.role == "AXUnknown" {
            return "container"
        }
        if node.role == "AXLink" {
            return "link"
        }
        if node.role == "AXWebArea" {
            return clean(node.roleDescription) ?? "html content"
        }
        if node.role == "AXMenuBarItem" {
            return ""
        }
        if let value = clean(node.roleDescription) {
            return value.lowercased()
        }
        if node.role.hasPrefix("AX") {
            return splitCamelCase(String(node.role.dropFirst(2))).lowercased()
        }
        return node.role
    }

    static func prettyAction(_ action: String) -> String {
        if action == "AXZoomWindow" {
            return "zoom the window"
        }
        // a custom action reads "Name:Copy\nTarget:0x0\nSelector:(null)"; only the name means anything.
        if action.hasPrefix("Name:"),
           let name = clean(action.dropFirst("Name:".count).prefix { !$0.isNewline }.trimmingCharacters(in: .whitespaces)) {
            return name
        }
        let stripped = action.hasPrefix("AX") ? String(action.dropFirst(2)) : action
        // an action name can span several lines; one element renders as one line.
        return sanitize(splitCamelCase(stripped.replacingOccurrences(of: "ByPage", with: "")).lowercased())
    }

    static func sanitize(_ value: String) -> String {
        value.replacingOccurrences(of: "\n", with: " ").replacingOccurrences(of: "\r", with: " ")
    }

    private static func clean(_ value: String?) -> String? {
        guard let value else { return nil }
        let sanitized = sanitize(value)
        return sanitized.isEmpty ? nil : sanitized
    }

    private static func formattedValueSegment(roleText: String, name: String?, value: String?) -> String? {
        guard let value = clean(value), value != name else { return nil }
        if roleText == "heading", Int(value) != nil {
            return nil
        }
        if roleText == "text" || roleText == "text entry area" || roleText == "scroll bar" || roleText == "value indicator" {
            return " \(value)"
        }
        return ", Value: \(value)"
    }

    private static func markdownEscaped(_ value: String) -> String {
        sanitize(value)
            .replacingOccurrences(of: "\\", with: "\\\\")
            .replacingOccurrences(of: "[", with: "\\[")
            .replacingOccurrences(of: "]", with: "\\]")
    }

    private static func isBrowserTabStripContainer(_ node: ControlDescription) -> Bool {
        let roleText = roleText(node)
        let title = clean(node.title)?.lowercased() ?? ""
        let label = clean(node.label)?.lowercased() ?? ""
        let description = clean(node.roleDescription)?.lowercased() ?? ""
        return roleText == "scroll area" ||
            description == "tab bar" ||
            title == "tab bar" ||
            label == "tab bar"
    }

    private static func isBrowserTabLike(_ node: ControlDescription) -> Bool {
        let roleDescription = clean(node.roleDescription)?.lowercased() ?? ""
        return node.role == "AXTab" || roleDescription == "tab"
    }

    private static func isSelectedBrowserTab(_ node: ControlDescription) -> Bool {
        node.traits.contains("selected") || clean(node.value) == "1"
    }

    private static func splitCamelCase(_ value: String) -> String {
        var result = ""
        for character in value {
            if character.isUppercase, !result.isEmpty {
                result.append(" ")
            }
            result.append(character)
        }
        return result
    }

    private static let compactControlRoles: Set<String> = [
        "AXButton",
        "AXCheckBox",
        "AXComboBox",
        "AXDisclosureTriangle",
        "AXHeading",
        "AXMenuItem",
        "AXPopUpButton",
        "AXRadioButton",
        "AXStaticText",
        "AXTab",
    ]
}

/// The standard AX role descriptions HIServices ships, in every system language.
/// Why: AXRoleDescription comes back in the app's language, but role queries and render checks expect English.
struct StandardRoleDescriptions: Sendable {
    /// Role, then lowercased description in any language, to its English description.
    private let englishByRole: [String: [String: String]]

    /// `tables` maps each localization to its descriptions, keyed by `role` or `role:subrole`.
    init(tables: [String: [String: String]]) {
        let english = tables["en"] ?? tables["English"] ?? [:]
        var candidates: [String: [String: Set<String>]] = [:]
        for table in tables.values {
            for (key, description) in table {
                guard let englishDescription = english[key] else { continue }
                let role = String(key.prefix { $0 != ":" })
                candidates[role, default: [:]][description.lowercased(), default: []].insert(englishDescription)
            }
        }
        // matching by role alone skips an AXSubrole read per node; a description two keys of one role share
        // is ambiguous without it, so the role's own wins and anything else stays as written.
        englishByRole = candidates.reduce(into: [:]) { result, entry in
            let roleEnglish = english[entry.key]
            result[entry.key] = entry.value.compactMapValues { matches in
                matches.count == 1 ? matches.first : roleEnglish.flatMap { matches.contains($0) ? $0 : nil }
            }
        }
    }

    /// Reads the table the running macOS localizes role descriptions from, so it matches what apps report.
    static func system() -> StandardRoleDescriptions {
        let path = "/System/Library/Frameworks/ApplicationServices.framework/Frameworks/HIServices.framework"
        guard let bundle = Bundle(path: path) else { return StandardRoleDescriptions(tables: [:]) }
        // recent macOS ships every language in one .loctable; older releases keep a .strings file per .lproj.
        if let url = bundle.url(forResource: "RoleDescriptions", withExtension: "loctable"),
           let tables = NSDictionary(contentsOf: url) as? [String: Any] {
            return StandardRoleDescriptions(tables: tables.compactMapValues { $0 as? [String: String] })
        }
        let tables = bundle.localizations.compactMap { localization in
            bundle.url(forResource: "RoleDescriptions", withExtension: "strings", subdirectory: nil, localization: localization)
                .flatMap { NSDictionary(contentsOf: $0) as? [String: String] }
                .map { (localization, $0) }
        }
        return StandardRoleDescriptions(tables: Dictionary(tables, uniquingKeysWith: { first, _ in first }))
    }

    /// The English description when `description` is a standard one for the role or one of its subroles in any
    /// language. Other wording is the app's own and returns nil.
    func english(role: String, description: String) -> String? {
        englishByRole[role]?[description.lowercased()]
    }
}

/// Keeps an element's index across snapshots of the same window, so action results can send only
/// the lines that changed.
enum StableElementIndexes {
    /// Only matching AX identities keep their indexes; all other elements receive fresh indexes.
    static func assign<Key: Hashable>(
        current: [Key],
        previous: [(key: Key, index: Int)],
        previousNextFreshIndex: Int
    ) -> (indexes: [Int], nextFreshIndex: Int) {
        let previousIndexByKey = Dictionary(previous.map { ($0.key, $0.index) }, uniquingKeysWith: { first, _ in first })
        var claimed = Set<Int>()
        var assigned = current.map { element -> Int? in
            guard let index = previousIndexByKey[element], claimed.insert(index).inserted else { return nil }
            return index
        }
        var nextFreshIndex = max(previousNextFreshIndex, (previous.map(\.index).max() ?? -1) + 1)
        for position in assigned.indices where assigned[position] == nil {
            assigned[position] = nextFreshIndex
            nextFreshIndex += 1
        }
        return (assigned.compactMap { $0 }, nextFreshIndex)
    }

    /// Rewrites the leading `<tabs><index>` of a rendered element line; other lines pass through.
    static func renumber(line: String, indexes: [Int: Int]) -> String {
        let tabs = line.prefix { $0 == "\t" }
        let rest = line.dropFirst(tabs.count)
        let digits = rest.prefix { $0.isASCII && $0.isNumber }
        guard !digits.isEmpty,
              rest.dropFirst(digits.count).first.map({ $0 == " " }) ?? true,
              let old = Int(digits),
              let new = indexes[old]
        else {
            return line
        }
        return "\(tabs)\(new)\(rest.dropFirst(digits.count))"
    }
}

/// Why: NSTableView's frame spans the full document, so rows must be clipped to the visible viewport.
enum VisibleRowSelection {
    static let maxFallbackRows = 20

    static func clipRect(
        windowSize: CGSize,
        parentFrame: CGRect?,
        scrollAreaFrames: [CGRect]
    ) -> CGRect? {
        var clip: CGRect?
        if windowSize.width > 0, windowSize.height > 0 {
            clip = CGRect(origin: .zero, size: windowSize)
        }
        for scrollAreaFrame in scrollAreaFrames where !scrollAreaFrame.isEmpty {
            clip = clip.map { $0.intersection(scrollAreaFrame) } ?? scrollAreaFrame
        }
        if let parentFrame, !parentFrame.isEmpty {
            clip = clip.map { $0.intersection(parentFrame) } ?? parentFrame
        }
        guard let clip, !clip.isEmpty else { return nil }
        return clip
    }

    static func select<Row>(
        visibleRows: [Row]?,
        allRows: () -> [Row],
        clipRect: CGRect?,
        rowFrame: (Row) -> CGRect?
    ) -> [Row] {
        if let visibleRows, !visibleRows.isEmpty {
            guard let clipRect else { return Array(visibleRows.prefix(maxFallbackRows)) }
            let intersecting = visibleRows.filter { row in
                guard let frame = rowFrame(row), !frame.isEmpty else { return false }
                return frame.intersects(clipRect)
            }
            if !intersecting.isEmpty {
                return intersecting
            }
        }
        let rows = allRows()
        if !rows.isEmpty, let clipRect {
            let intersecting = rows.filter { row in
                guard let frame = rowFrame(row), !frame.isEmpty else { return false }
                return frame.intersects(clipRect)
            }
            if !intersecting.isEmpty {
                return intersecting
            }
        }
        if let visibleRows, !visibleRows.isEmpty {
            return Array(visibleRows.prefix(maxFallbackRows))
        }
        return Array(rows.prefix(maxFallbackRows))
    }
}
