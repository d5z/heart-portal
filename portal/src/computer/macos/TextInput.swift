// Portal Computer for Being. Adapted from stablyai/orca (MIT), copyright 2026 Lovecast Inc. See NOTICE.
import CoreFoundation
import CoreGraphics
import Foundation

/// Truncate like Int(Double), but refuse non-finite/out-of-range values so malformed requests cannot crash the agent.
func boundedInteger<T: BinaryInteger>(_ value: Double, as type: T.Type = T.self) -> T? {
    T(exactly: value.rounded(.towardZero))
}

struct InputError: Error, Equatable {
    let message: String

    init(_ message: String) {
        self.message = message
    }
}

enum MouseButtonSelection: String, Equatable, Sendable, CaseIterable {
    case left
    case right
    case middle

    /// Why: AXPress/AXShowMenu only model primary and secondary intent, so a middle
    /// click has no accessibility equivalent and must reach the app as real events.
    var hasAccessibilityAction: Bool {
        self != .middle
    }
}

enum ActionArgumentValidation {
    static func positiveInteger(
        _ value: Double?,
        defaultValue: Int,
        name: String
    ) -> Result<Int, InputError> {
        guard let value else { return .success(defaultValue) }
        guard value.isFinite, value > 0, let parsed = boundedInteger(value, as: Int.self) else {
            return .failure(InputError("\(name) must be a positive integer"))
        }
        return .success(parsed)
    }

    static func positiveNumber(
        _ value: Double?,
        defaultValue: Double,
        name: String
    ) -> Result<Double, InputError> {
        guard let value else { return .success(defaultValue) }
        guard value.isFinite, value > 0 else {
            return .failure(InputError("\(name) must be a positive number"))
        }
        return .success(value)
    }

    static func mouseButton(
        _ value: String?
    ) -> Result<MouseButtonSelection, InputError> {
        guard let value else { return .success(.left) }
        guard let button = MouseButtonSelection(rawValue: value) else {
            return .failure(InputError("unsupported mouse button '\(value)'"))
        }
        return .success(button)
    }

    static func scrollDirection(_ value: String) -> Result<ScrollDirection, InputError> {
        guard let direction = ScrollDirection(rawValue: value) else {
            return .failure(InputError("unsupported scroll direction: \(value)"))
        }
        return .success(direction)
    }
}

struct KeyModifier: Equatable, Sendable {
    let keyCode: CGKeyCode
    let flag: CGEventFlags

    init(keyCode: CGKeyCode, flag: CGEventFlags) {
        self.keyCode = keyCode
        self.flag = flag
    }
}

struct ParsedKey: Equatable, Sendable {
    let keyCode: CGKeyCode
    let modifiers: [KeyModifier]

    init(keyCode: CGKeyCode, modifiers: [KeyModifier]) {
        self.keyCode = keyCode
        self.modifiers = modifiers
    }

    var isSelectAll: Bool {
        keyCode == 0 && modifiers.count == 1 && modifiers[0].flag == .maskCommand
    }
}

enum KeyboardLayout {
    private static let shiftModifier = KeyModifier(keyCode: 56, flag: .maskShift)
    // trim ASCII whitespace only so non-ASCII/control characters cannot bypass upstream validation.
    private static let asciiWhitespace = CharacterSet(charactersIn: " \t\r\n")

    static func parse(_ spec: String) throws -> ParsedKey {
        guard let parts = tokenize(spec) else {
            throw InputError("unsupported key '\(spec)'")
        }
        var modifiers: [KeyModifier] = []
        var keyName: String?
        for part in parts {
            if let modifier = modifier(part) {
                if !modifiers.contains(where: { $0.flag == modifier.flag }) {
                    modifiers.append(modifier)
                }
            } else {
                guard keyName == nil else {
                    throw InputError("unsupported key '\(spec)'")
                }
                keyName = part
            }
        }
        guard let keyName else {
            throw InputError("unsupported key '\(spec)'")
        }
        if keyName == "+" {
            // '+' on a US ANSI layout is Shift+= (keyCode 24); avoid duplicating Shift if already present.
            if !modifiers.contains(where: { $0.flag == .maskShift }) {
                modifiers.append(shiftModifier)
            }
            return ParsedKey(keyCode: 24, modifiers: modifiers)
        }
        guard let keyCode = codes[keyName] else {
            throw InputError("unsupported key '\(spec)'")
        }
        return ParsedKey(keyCode: keyCode, modifiers: modifiers)
    }

    static func parseModifiers(_ spec: String?) throws -> [KeyModifier] {
        guard let spec else {
            return []
        }
        let parts = spec.split(separator: "+", omittingEmptySubsequences: false)
            .map { String($0).trimmingCharacters(in: asciiWhitespace).lowercased() }
        guard !parts.isEmpty, !parts.contains(where: \.isEmpty) else {
            throw InputError("click modifiers require modifier keys only")
        }
        var modifiers: [KeyModifier] = []
        for part in parts {
            guard let modifier = modifier(part) else {
                throw InputError("unsupported click modifier '\(part)'")
            }
            if !modifiers.contains(where: { $0.flag == modifier.flag }) {
                modifiers.append(modifier)
            }
        }
        return modifiers
    }

    private static func tokenize(_ spec: String) -> [String]? {
        let trimmed = spec.trimmingCharacters(in: asciiWhitespace)
        guard !trimmed.isEmpty else {
            return nil
        }
        if trimmed == "+" {
            return ["+"]
        }
        let rawParts = trimmed.split(separator: "+", omittingEmptySubsequences: false)
            .map { String($0).trimmingCharacters(in: asciiWhitespace).lowercased() }
        let parts: [String]
        // a trailing "+ +" or "++" represents a literal '+' key after the '+' chord separator.
        if rawParts.count >= 3, rawParts[rawParts.count - 1].isEmpty, rawParts[rawParts.count - 2].isEmpty {
            parts = Array(rawParts.dropLast(2)) + ["+"]
        } else {
            parts = rawParts
        }
        guard !parts.contains(where: \.isEmpty) else {
            return nil
        }
        return parts
    }

    private static func modifier(_ part: String) -> KeyModifier? {
        switch part {
        case "cmd", "command", "meta", "super", "win", "cmdorctrl", "commandorcontrol":
            return KeyModifier(keyCode: 55, flag: .maskCommand)
        case "ctrl", "control":
            return KeyModifier(keyCode: 59, flag: .maskControl)
        case "alt", "option":
            return KeyModifier(keyCode: 58, flag: .maskAlternate)
        case "shift":
            return shiftModifier
        default:
            return nil
        }
    }

    private static let codes: [String: CGKeyCode] = [
        "a": 0, "s": 1, "d": 2, "f": 3, "h": 4, "g": 5, "z": 6, "x": 7, "c": 8, "v": 9,
        "b": 11, "q": 12, "w": 13, "e": 14, "r": 15, "y": 16, "t": 17, "1": 18, "2": 19,
        "3": 20, "4": 21, "6": 22, "5": 23, "=": 24, "9": 25, "7": 26, "-": 27, "8": 28,
        "0": 29, "]": 30, "o": 31, "u": 32, "[": 33, "i": 34, "p": 35, "return": 36,
        "enter": 36, "l": 37, "j": 38, "'": 39, "k": 40, ";": 41, "\\": 42, ",": 43,
        "/": 44, "n": 45, "m": 46, ".": 47, "tab": 48, "space": 49, "`": 50,
        "backspace": 51, "delete": 51, "escape": 53, "esc": 53, "left": 123, "right": 124,
        "arrowup": 126, "arrowdown": 125, "arrowleft": 123, "arrowright": 124, "down": 125, "up": 126, "insert": 114, "home": 115, "pageup": 116, "page_up": 116,
        "forwarddelete": 117, "end": 119, "pagedown": 121, "page_down": 121,
    ]
}

/// Checks that text sent as keys or a paste landed: predict the field's value, then read it back.
enum TextInsertionReadback {
    enum Outcome: Equatable {
        case landed
        case mismatch
        /// The field stopped answering, or was still changing when the wait ran out.
        case undetermined
    }

    // Feishu's EditorKit exposes a prompt line above empty blocks. The caret
    // starts at the first block, each represented by a single zero-width space.
    static func hasEditorKitPrompt(_ value: String, selection: Range<Int>?) -> Bool {
        guard let selection, selection.isEmpty, value.hasSuffix("\n\u{200B}"),
              let lineBreak = value.firstIndex(of: "\n"), lineBreak != value.startIndex,
              selection.lowerBound == value[..<lineBreak].utf16.count + 1 else { return false }
        return value[value.index(after: lineBreak)...].split(separator: "\n", omittingEmptySubsequences: false)
            .allSatisfy { $0 == "\u{200B}" }
    }

    static func editorKitContent(_ value: String) -> String {
        var content = value[...]
        while content.hasSuffix("\n\u{200B}") { content = content.dropLast(2) }
        if content.first == "\u{200B}" { content = content.dropFirst() }
        if content.last == "\u{200B}" { content = content.dropLast() }
        return String(content)
    }

    /// The value a field should hold once `text` replaces its selection. `selection` is in UTF-16 offsets, as
    /// AXSelectedTextRange reports it. Nil means a readback can't prove the result: a non-empty field with no
    /// selection, a range outside the value or inside a character, text with control characters (Return or Tab
    /// can submit, end editing or move focus instead of being stored), or a value the field already holds.
    static func expectedValue(current: String, selection: Range<Int>?, inserting text: String) -> String? {
        guard !text.unicodeScalars.contains(where: { CharacterSet.controlCharacters.contains($0) }) else {
            return nil
        }
        let units = Array(current.utf16)
        let range: Range<Int>
        if let selection {
            guard selection.lowerBound >= 0, selection.upperBound <= units.count else {
                return nil
            }
            range = selection
        } else if units.isEmpty {
            range = 0..<0
        } else {
            return nil
        }
        let prefix = Array(units[..<range.lowerBound])
        let suffix = Array(units[range.upperBound...])
        let before = String(decoding: prefix, as: UTF16.self)
        let after = String(decoding: suffix, as: UTF16.self)
        // a boundary inside a surrogate pair decodes to U+FFFD, which no real field would read back.
        guard Array(before.utf16) == prefix, Array(after.utf16) == suffix else {
            return nil
        }
        let expected = before + text + after
        return sameText(expected, current) ? nil : expected
    }

    /// Reads the field until it holds `expected`. Keys reach it through the app's event queue, so it can still be
    /// filling after the last key is posted: each change restarts the quiet window, up to `capSeconds` in all.
    static func settle(
        expected: String,
        quietSeconds: Double = 0.5,
        capSeconds: Double = 2,
        intervalSeconds: Double = 0.025,
        now: () -> Double = CFAbsoluteTimeGetCurrent,
        sleep: (Double) -> Void = { Thread.sleep(forTimeInterval: $0) },
        read: () -> String?
    ) -> Outcome {
        let start = now()
        var readback = read()
        // an AX read can block for seconds; the quiet window counts from the answer, not the ask.
        var quietDeadline = now() + quietSeconds
        while let current = readback, !sameText(current, expected) {
            let time = now()
            // past the cap a field may still be filling or a read may have blocked through the quiet window; calling it a mismatch invites typing the rest twice.
            guard time < start + capSeconds else {
                return .undetermined
            }
            guard time < quietDeadline else {
                return .mismatch
            }
            sleep(intervalSeconds)
            readback = read()
            if readback != current {
                quietDeadline = now() + quietSeconds
            }
        }
        return readback == nil ? .undetermined : .landed
    }

    // Chromium contenteditables store typed trailing or repeated spaces as no-break spaces.
    private static func sameText(_ lhs: String, _ rhs: String) -> Bool {
        lhs.replacingOccurrences(of: "\u{00A0}", with: " ") == rhs.replacingOccurrences(of: "\u{00A0}", with: " ")
    }
}

struct AttributeValueCoercion: Equatable {
    enum Value: Equatable {
        case string(String)
        case integer(Int64)
        case double(Double)
        case boolean(Bool)

        var preview: String {
            switch self {
            case let .string(value):
                return value
            case let .integer(value):
                return String(value)
            case let .double(value):
                return String(value)
            case let .boolean(value):
                return String(value)
            }
        }
    }

    enum ReadbackComparison: Equatable {
        case match
        case mismatch(actualPreview: String)
        case unsupported
    }

    let writeValue: Value

    init(existingValue: CFTypeRef?, requested: String) {
        guard let existingValue, let current = Self.decode(existingValue) else {
            writeValue = .string(requested)
            return
        }

        writeValue = Self.coerce(requested, matching: current) ?? .string(requested)
    }

    func compare(readback: CFTypeRef?) -> ReadbackComparison {
        guard let readback, let actual = Self.decode(readback) else {
            return .unsupported
        }
        return actual == writeValue
            ? .match
            : .mismatch(actualPreview: actual.preview)
    }

    private static func coerce(_ requested: String, matching current: Value) -> Value? {
        let trimmed = requested.trimmingCharacters(in: .whitespacesAndNewlines)
        switch current {
        case .string:
            return .string(requested)
        case .integer:
            return parseInteger(trimmed).map(Value.integer)
        case .double:
            guard let value = Double(trimmed), value.isFinite else { return nil }
            return .double(value)
        case .boolean:
            switch trimmed.lowercased() {
            case "true", "1":
                return .boolean(true)
            case "false", "0":
                return .boolean(false)
            default:
                return nil
            }
        }
    }

    private static func parseInteger(_ value: String) -> Int64? {
        if let integer = Int64(value) {
            return integer
        }

        var unsigned = value[...]
        let isNegative = unsigned.first == "-"
        if isNegative || unsigned.first == "+" {
            unsigned = unsigned.dropFirst()
        }

        let exponentIndex = unsigned.firstIndex { $0 == "e" || $0 == "E" }
        let significand = exponentIndex.map { unsigned[..<$0] } ?? unsigned
        let exponentText = exponentIndex.map { unsigned[unsigned.index(after: $0)...] }
        guard exponentText?.contains(where: { $0 == "e" || $0 == "E" }) != true else { return nil }

        let exponent: Int?
        if let exponentText {
            let digits = exponentText.first == "+" || exponentText.first == "-"
                ? exponentText.dropFirst()
                : exponentText
            guard !digits.isEmpty, digits.utf8.allSatisfy({ $0 >= 48 && $0 <= 57 }) else {
                return nil
            }
            exponent = Int(exponentText)
        } else {
            exponent = 0
        }

        let parts = significand.split(separator: ".", omittingEmptySubsequences: false)
        guard parts.count <= 2 else { return nil }
        let whole = parts[0]
        let fraction = parts.count == 2 ? parts[1] : Substring()
        guard !whole.isEmpty || !fraction.isEmpty,
              whole.utf8.allSatisfy({ $0 >= 48 && $0 <= 57 }),
              fraction.utf8.allSatisfy({ $0 >= 48 && $0 <= 57 })
        else {
            return nil
        }

        let digits = whole + fraction
        let significant = digits.drop(while: { $0 == "0" })
        guard !significant.isEmpty else { return 0 }
        guard let exponent else { return nil }

        let trailingZeroCount = significant.reversed().prefix(while: { $0 == "0" }).count
        let normalized: String
        if exponent >= fraction.count {
            let zeroCount = exponent - fraction.count
            guard significant.count <= 19, zeroCount <= 19 - significant.count else { return nil }
            normalized = String(significant) + String(repeating: "0", count: zeroCount)
        } else {
            let removedCount: Int
            if exponent >= 0 {
                removedCount = fraction.count - exponent
            } else {
                guard fraction.count <= trailingZeroCount,
                      exponent.magnitude <= UInt(trailingZeroCount - fraction.count)
                else {
                    return nil
                }
                removedCount = fraction.count + Int(exponent.magnitude)
            }
            guard removedCount <= trailingZeroCount else { return nil }
            normalized = String(significant.dropLast(removedCount))
        }

        return Int64(isNegative ? "-\(normalized)" : normalized)
    }

    private static func decode(_ value: CFTypeRef) -> Value? {
        let typeID = CFGetTypeID(value)
        if typeID == CFStringGetTypeID() {
            return (value as? String).map(Value.string)
        }
        if typeID == CFBooleanGetTypeID() {
            return (value as? Bool).map(Value.boolean)
        }
        guard typeID == CFNumberGetTypeID() else { return nil }

        guard let bridgedNumber = value as? NSNumber else { return nil }
        let number = bridgedNumber as CFNumber
        if CFNumberIsFloatType(number) {
            var decoded = 0.0
            guard CFNumberGetValue(number, .doubleType, &decoded), decoded.isFinite else { return nil }
            return .double(decoded)
        }

        var decoded: Int64 = 0
        guard CFNumberGetValue(number, .sInt64Type, &decoded) else { return nil }
        return .integer(decoded)
    }
}

/// Where text typed at the focus goes when the focused element is not a text field.
enum TypedTextFocus {
    /// Native controls that never store typed text: keys sent while one has focus select, press or do nothing.
    /// Not windows or tables: a terminal or canvas reports its window as focused, and a spreadsheet its grid.
    static let controlRoles: Set<String> = [
        "AXButton", "AXCheckBox", "AXRadioButton", "AXPopUpButton", "AXMenuButton", "AXDisclosureTriangle",
        "AXSlider", "AXTabGroup", "AXList", "AXOutline", "AXToolbar",
    ]

    /// Whether text typed while an element of this role has focus goes to the control instead of into a field.
    static func actsOnTypedKeys(role: String?) -> Bool {
        role.map(controlRoles.contains) ?? false
    }
}
