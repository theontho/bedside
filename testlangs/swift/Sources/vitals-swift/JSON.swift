// Minimal JSON: a value parser (agent-coord state.json, the jobs API) and a
// string escaper. Foundation's JSONSerialization is not used.

indirect enum JSON: Equatable {
    case null
    case bool(Bool)
    case num(Double)
    case str(String)
    case arr([JSON])
    case obj([(String, JSON)])

    static func == (a: JSON, b: JSON) -> Bool {
        switch (a, b) {
        case (.null, .null): return true
        case let (.bool(x), .bool(y)): return x == y
        case let (.num(x), .num(y)): return x == y
        case let (.str(x), .str(y)): return x == y
        case let (.arr(x), .arr(y)): return x == y
        case let (.obj(x), .obj(y)):
            return x.count == y.count && zip(x, y).allSatisfy { $0.0 == $1.0 && $0.1 == $1.1 }
        default: return false
        }
    }

    subscript(key: String) -> JSON? {
        if case let .obj(kv) = self { return kv.first { $0.0 == key }?.1 }
        return nil
    }

    var string: String? { if case let .str(s) = self { return s }; return nil }
    var number: Double? { if case let .num(n) = self { return n }; return nil }
    var array: [JSON]? { if case let .arr(a) = self { return a }; return nil }
    var bool: Bool? { if case let .bool(b) = self { return b }; return nil }

    /// String field or "".
    func str(_ key: String) -> String { self[key]?.string ?? "" }
    /// Number field or nil.
    func num(_ key: String) -> Double? { self[key]?.number }

    static func parse(_ text: String) throws -> JSON { try parse(Array(text.utf8)) }

    static func parse(_ bytes: [UInt8]) throws -> JSON {
        var p = JSONParser(s: bytes)
        let v = try p.value()
        p.ws()
        if p.i != p.s.count { throw VError("JSON") }
        return v
    }
}

private struct JSONParser {
    let s: [UInt8]
    var i = 0
    var depth = 0

    init(s: [UInt8]) { self.s = s }

    mutating func ws() {
        while i < s.count && (s[i] == 32 || s[i] == 9 || s[i] == 10 || s[i] == 13) { i += 1 }
    }

    func peek() -> UInt8? { i < s.count ? s[i] : nil }

    mutating func lit(_ word: String, _ v: JSON) throws -> JSON {
        let w = Array(word.utf8)
        guard i + w.count <= s.count, Array(s[i..<(i + w.count)]) == w else { throw VError("JSON") }
        i += w.count
        return v
    }

    mutating func value() throws -> JSON {
        ws()
        guard let c = peek() else { throw VError("JSON") }
        switch c {
        case UInt8(ascii: "{"):
            depth += 1
            if depth > 128 { throw VError("JSON") }
            defer { depth -= 1 }
            return try object()
        case UInt8(ascii: "["):
            depth += 1
            if depth > 128 { throw VError("JSON") }
            defer { depth -= 1 }
            return try array()
        case UInt8(ascii: "\""): return .str(try string())
        case UInt8(ascii: "t"): return try lit("true", .bool(true))
        case UInt8(ascii: "f"): return try lit("false", .bool(false))
        case UInt8(ascii: "n"): return try lit("null", .null)
        case UInt8(ascii: "-"), 48...57: return try number()
        default: throw VError("JSON")
        }
    }

    mutating func object() throws -> JSON {
        i += 1
        var kv: [(String, JSON)] = []
        ws()
        if peek() == UInt8(ascii: "}") {
            i += 1
            return .obj(kv)
        }
        while true {
            ws()
            guard peek() == UInt8(ascii: "\"") else { throw VError("JSON") }
            let k = try string()
            ws()
            guard peek() == UInt8(ascii: ":") else { throw VError("JSON") }
            i += 1
            kv.append((k, try value()))
            ws()
            switch peek() {
            case UInt8(ascii: ","): i += 1
            case UInt8(ascii: "}"):
                i += 1
                return .obj(kv)
            default: throw VError("JSON")
            }
        }
    }

    mutating func array() throws -> JSON {
        i += 1
        var a: [JSON] = []
        ws()
        if peek() == UInt8(ascii: "]") {
            i += 1
            return .arr(a)
        }
        while true {
            a.append(try value())
            ws()
            switch peek() {
            case UInt8(ascii: ","): i += 1
            case UInt8(ascii: "]"):
                i += 1
                return .arr(a)
            default: throw VError("JSON")
            }
        }
    }

    mutating func hex4() throws -> UInt32 {
        guard i + 4 <= s.count, let v = UInt32(String(decoding: s[i..<(i + 4)], as: UTF8.self), radix: 16) else {
            throw VError("JSON")
        }
        i += 4
        return v
    }

    mutating func string() throws -> String {
        i += 1
        var out: [UInt8] = []
        while true {
            guard let c = peek() else { throw VError("JSON") }
            i += 1
            switch c {
            case UInt8(ascii: "\""):
                return String(decoding: out, as: UTF8.self)
            case UInt8(ascii: "\\"):
                guard let e = peek() else { throw VError("JSON") }
                i += 1
                var ch: Unicode.Scalar
                switch e {
                case UInt8(ascii: "\""): ch = "\""
                case UInt8(ascii: "\\"): ch = "\\"
                case UInt8(ascii: "/"): ch = "/"
                case UInt8(ascii: "b"): ch = "\u{8}"
                case UInt8(ascii: "f"): ch = "\u{c}"
                case UInt8(ascii: "n"): ch = "\n"
                case UInt8(ascii: "r"): ch = "\r"
                case UInt8(ascii: "t"): ch = "\t"
                case UInt8(ascii: "u"):
                    var cp = try hex4()
                    if cp >= 0xD800 && cp < 0xDC00 && i + 1 < s.count && s[i] == UInt8(ascii: "\\") && s[i + 1] == UInt8(ascii: "u") {
                        i += 2
                        let lo = try hex4()
                        cp = 0x10000 + ((cp - 0xD800) << 10) + ((lo &- 0xDC00) & 0x3ff)
                    }
                    ch = Unicode.Scalar(cp) ?? "\u{fffd}"
                default: throw VError("JSON")
                }
                out.append(contentsOf: String(Character(ch)).utf8)
            default:
                out.append(c)
            }
        }
    }

    mutating func number() throws -> JSON {
        let st = i
        while i < s.count {
            let c = s[i]
            if c == UInt8(ascii: "-") || c == UInt8(ascii: "+") || c == UInt8(ascii: ".") || c == UInt8(ascii: "e") || c == UInt8(ascii: "E") || (c >= 48 && c <= 57) {
                i += 1
            } else {
                break
            }
        }
        guard let d = Double(String(decoding: s[st..<i], as: UTF8.self)) else { throw VError("JSON") }
        return .num(d)
    }
}

/// Append `s` as a JSON string literal.
func jsonWrite(_ out: inout String, _ s: String) {
    out.append("\"")
    for ch in s.unicodeScalars {
        switch ch {
        case "\"": out.append("\\\"")
        case "\\": out.append("\\\\")
        case "\n": out.append("\\n")
        case "\r": out.append("\\r")
        case "\t": out.append("\\t")
        default:
            if ch.value < 0x20 {
                let h = String(ch.value, radix: 16)
                out.append("\\u" + String(repeating: "0", count: 4 - h.count) + h)
            } else {
                out.unicodeScalars.append(ch)
            }
        }
    }
    out.append("\"")
}

/// `s` as a JSON string literal.
func jsonQuote(_ s: String) -> String {
    var o = ""
    jsonWrite(&o, s)
    return o
}
