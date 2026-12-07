// Series registry and naming conventions (units, display, thresholds).

struct Series {
    var name: String
    var scale: UInt32
}

/// Name -> id directory of the series this process records. Ids are dense
/// and stable while the process runs; the directory only grows.
final class Registry {
    var list: [Series] = []
    private var index: [String: Int] = [:]
    /// Bumped whenever a series is added (clients resend the directory).
    var generation: UInt32 = 0

    var count: Int { list.count }

    func find(_ name: String) -> Int? { index[name] }

    /// Return the id for `name`, adding it when new.
    @discardableResult
    func add(_ name: String, _ scale: UInt32) -> Int {
        if let id = index[name] { return id }
        list.append(Series(name: name, scale: scale))
        index[name] = list.count - 1
        generation &+= 1
        return list.count - 1
    }

    subscript(id: Int) -> Series { list[id] }
}

/// One sample: a value per registry id (MISSING when not measured).
final class Sample {
    var t: Int64 = 0
    var vals: [Int64] = []

    func reset(_ n: Int, _ t: Int64) {
        vals.removeAll(keepingCapacity: true)
        vals.append(contentsOf: repeatElement(MISSING, count: n))
        self.t = t
    }

    func set(_ id: Int, _ v: Int64) {
        if id >= vals.count { vals.append(contentsOf: repeatElement(MISSING, count: id + 1 - vals.count)) }
        vals[id] = v
    }

    /// Store a real value: stored = round(v * scale), clamped to +-2e9.
    func setF(_ id: Int, _ scale: UInt32, _ v: Double) {
        if !v.isFinite { return }
        set(id, Int64(min(max(v * Double(scale), -2e9), 2e9).rounded()))
    }

    func get(_ id: Int) -> Int64 { id < vals.count ? vals[id] : MISSING }
}

enum Unit {
    case pct, mib, kibps, watts, celsius, count, mhz, load, rpm
}

/// Display unit from a series name (see docs/PROTOCOL.md, "Series").
func unitOf(_ name: String) -> Unit {
    let sw = { (p: String) in name.hasPrefix(p) }
    let ew = { (p: String) in name.hasSuffix(p) }
    if sw("p.") || name == "batt.w" { return .watts }
    if sw("fan.") { return .rpm }
    if sw("t.") || ew(".temp") { return .celsius }
    if sw("n.") && (ew(".rxtot") || ew(".txtot")) { return .mib }
    if name == "cpu.mhz" { return .mhz }
    if sw("n.") || (sw("d.") && (ew(".r") || ew(".w"))) { return .kibps }
    if sw("d.") && ew(".u") { return .pct }
    if sw("mem.") || sw("swap.used") || sw("swap.total") || sw("zram.") || name == "arc.size" { return .mib }
    if sw("g") && (ew(".mem") || ew(".memt")) { return .mib }
    if sw("g") && (ew(".pw") || ew(".pl")) { return .watts }
    if sw("g") && ew(".t") { return .celsius }
    if sw("g") && (ew(".sm") || ew(".mclk")) { return .mhz }
    if name == "load1" || name == "load5" || name == "load15" { return .load }
    if sw("cpu") || sw("c.") || sw("psi.") || name == "arc.hit" || ew(".u") || ew(".mu") || name == "batt" { return .pct }
    return .count
}

func unitSuffix(_ u: Unit) -> String {
    switch u {
    case .pct: return "%"
    case .mib: return "MiB"
    case .kibps: return "KiB/s"
    case .watts: return "W"
    case .celsius: return "C"
    case .mhz: return "MHz"
    case .rpm: return "rpm"
    default: return ""
    }
}

/// Default "% time above" thresholds for `summary`.
func defaultThreshold(_ name: String) -> Double? {
    let gpu = name.hasPrefix("g")
    if name == "cpu" { return 90 }
    if name == "t.cpu" { return 85 }
    if gpu && name.hasSuffix(".t") { return 80 }
    if gpu && name.hasSuffix(".u") { return 90 }
    if name.hasPrefix("psi.mem") { return 10 }
    if name.hasPrefix("psi.io") { return 20 }
    if name.hasPrefix("d.") && name.hasSuffix(".u") { return 90 }
    return nil
}
