// Whole-machine ("wall") power from the recorded series, shared by the TUI
// cost line, `summary` and `export`. Rules, in order:
//   1. p.wall (smart plug)                       -> measured at the wall
//   2. p.sys  (macOS battery controller)         -> whole machine, DC side
//   3. measured parts, estimated wall = (parts + baseline_watts) / psu_efficiency
//      parts = p.apu, or p.cpu + p.gpu + p.ane + p.dram, or p.pkg + every gN.pw / aN.pw.

enum PowerMethod {
    case plug, system, estimate

    var tag: String {
        switch self {
        case .plug: return "plug"
        case .system: return "system"
        case .estimate: return "estimate"
        }
    }

    var text: String {
        switch self {
        case .plug: return "measured at the wall (smart plug)"
        case .system: return "whole machine (battery controller)"
        case .estimate: return "estimated: (measured parts + baseline) / PSU efficiency"
        }
    }
}

struct Wall {
    var w: Double
    var method: PowerMethod
}

struct PowerParams {
    var baselineWatts: Double = 30
    var psuEfficiency: Double = 0.9
}

/// `look(name)` gives the real value of a series; `names` lists the series
/// present (to find GPU power series).
func wallPower(_ look: (String) -> Double?, _ names: [String], _ p: PowerParams) -> Wall? {
    if let w = look("p.wall") { return Wall(w: w, method: .plug) }
    if let w = look("p.sys") { return Wall(w: w, method: .system) }
    var parts: Double? = nil
    if let w = look("p.apu") {
        parts = w
    } else if let w = look("p.cpu") {
        parts = w + (look("p.gpu") ?? 0) + (look("p.ane") ?? 0) + (look("p.dram") ?? 0)
    } else {
        parts = look("p.pkg")
        for n in names where isGpuPower(n) {
            if let w = look(n) { parts = (parts ?? 0) + w }
        }
    }
    guard let m = parts else { return nil }
    return Wall(w: (m + p.baselineWatts) / max(p.psuEfficiency, 0.1), method: .estimate)
}

/// gN.pw (NVIDIA) and aN.pw (discrete AMD).
func isGpuPower(_ n: String) -> Bool {
    let b = Array(n.utf8)
    return b.count >= 5 && (b[0] == UInt8(ascii: "g") || b[0] == UInt8(ascii: "a")) && b[1] >= 48 && b[1] <= 57 && n.hasSuffix(".pw")
}

/// The series `wallPower` may read, for a query.
func powerInputs(_ names: [String]) -> [String] {
    let fixed: Set<String> = ["p.wall", "p.sys", "p.apu", "p.cpu", "p.gpu", "p.ane", "p.dram", "p.pkg"]
    return names.filter { isGpuPower($0) || fixed.contains($0) }
}
