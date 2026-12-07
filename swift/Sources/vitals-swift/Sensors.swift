// Sensor list for the sensors panel: every temperature, fan, voltage,
// current and power reading the host exposes, grouped, plus battery details.
// Read on demand (an `n` request) and throttled; a few readings are also
// stored as series by the collectors (temperatures, fans and battery power;
// see docs/PROTOCOL.md). The text format is in docs/PROTOCOL.md (`n` / `N`).

/// Group order for display. Unknown groups sort last.
let SENSOR_GROUPS = ["cpu", "gpu", "soc", "memory", "drives", "battery", "fans", "board", "power", "other", "voltage", "current"]

func sensorGroupRank(_ g: String) -> Int { SENSOR_GROUPS.firstIndex(of: g) ?? SENSOR_GROUPS.count }

struct SensorEntry {
    var group = ""
    var label = ""
    var unit = "" // C rpm V A W % mAh min cycles, or "" (count or text)
    var value: Double? = nil
    /// upper bound for a meter: fan max rpm, critical temperature, design capacity
    var max: Double? = nil
    /// non-numeric value (battery state)
    var text = ""
}

private func sensorFmt(_ unit: String, _ v: Double) -> String {
    if unit == "V" || unit == "A" { return zf(v, 3) }
    if unit == "W" || unit == "C" { return zf(v, 2) }
    return zf(v, 0)
}

/// group TAB label TAB unit TAB value [TAB max]
func sensorRow(_ out: inout [UInt8], _ group: String, _ label: String, _ unit: String, _ value: Double?, _ max: Double?) {
    guard let v = value, v.isFinite else { return }
    textField(&out, Array(group.utf8))
    out.append(9)
    textField(&out, Array(label.utf8))
    out.append(9)
    textField(&out, Array(unit.utf8))
    out.append(9)
    out.append(contentsOf: sensorFmt(unit, v).utf8)
    if let m = max, m.isFinite, m > 0 {
        out.append(9)
        out.append(contentsOf: sensorFmt(unit, m).utf8)
    }
    out.append(10)
}

/// A text value (unit empty): "battery TAB State TAB TAB charging".
func sensorText(_ out: inout [UInt8], _ group: String, _ label: String, _ text: String) {
    textField(&out, Array(group.utf8))
    out.append(9)
    textField(&out, Array(label.utf8))
    out.append(contentsOf: [9, 9])
    textField(&out, Array(text.utf8))
    out.append(10)
}

/// Parse an `N` payload: `key=value` header lines up to an empty line, then rows.
func parseSensors(_ text: [UInt8], _ max: Int) -> [SensorEntry] {
    let lines = text.split(separator: 10, omittingEmptySubsequences: false)
    var li = 0
    while li < lines.count {
        let l = lines[li]
        li += 1
        if l.isEmpty { break }
    }
    var rows: [SensorEntry] = []
    while li < lines.count {
        if rows.count == max { break }
        let line = lines[li]
        li += 1
        if line.isEmpty { continue }
        let f = line.split(separator: 9, omittingEmptySubsequences: false)
        if f.count < 4 { continue }
        var e = SensorEntry()
        e.group = String(decoding: f[0], as: UTF8.self)
        e.label = String(decoding: f[1], as: UTF8.self)
        e.unit = String(decoding: f[2], as: UTF8.self)
        let v = String(decoding: f[3], as: UTF8.self)
        if let x = Double(v), x.isFinite { e.value = x } else { e.text = v }
        if f.count > 4 { e.max = Double(String(decoding: f[4], as: UTF8.self)) }
        rows.append(e)
    }
    return rows
}

// ---------------------------------------------------------------- battery

/// Battery details (macOS AppleSmartBattery, Linux power_supply).
struct BatteryInfo {
    var pct: Double? = nil
    var state = "" // charging, discharging, full, not charging, on AC
    var cycles: Double? = nil
    var designCycles: Double? = nil
    var health: Double? = nil // % of design capacity
    var fullMah: Double? = nil
    var designMah: Double? = nil
    var fullWh: Double? = nil
    var designWh: Double? = nil
    var watts: Double? = nil // + charging, - discharging
    var volts: Double? = nil
    var amps: Double? = nil
    var temp: Double? = nil
    var minutes: Double? = nil // to empty (discharging) or to full (charging)
    var adapterW: Double? = nil

    func write(_ out: inout [UInt8]) {
        let g = "battery"
        sensorRow(&out, g, "Charge", "%", pct, 100)
        if !state.isEmpty { sensorText(&out, g, "State", state) }
        sensorRow(&out, g, "Health", "%", health, 100)
        sensorRow(&out, g, "Cycles", "cycles", cycles, designCycles)
        sensorRow(&out, g, "Full charge", "mAh", fullMah, designMah)
        sensorRow(&out, g, "Full charge", "Wh", fullWh, designWh)
        sensorRow(&out, g, "Power", "W", watts, nil)
        sensorRow(&out, g, "Voltage", "V", volts, nil)
        sensorRow(&out, g, "Current", "A", amps, nil)
        sensorRow(&out, g, "Temperature", "C", temp, nil)
        sensorRow(&out, g, watts != nil && watts! > 0 ? "Time to full" : "Time left", "min", minutes, nil)
        sensorRow(&out, g, "Adapter", "W", adapterW, nil)
    }
}

/// Linux /sys/class/power_supply/<BAT>/uevent (POWER_SUPPLY_* lines).
func parseUevent(_ text: [UInt8]) -> BatteryInfo {
    var b = BatteryInfo()
    var st = ""
    var enNow: Double? = nil, chNow: Double? = nil, cur: Double? = nil, pw: Double? = nil
    for line in text.split(separator: 10, omittingEmptySubsequences: false) {
        guard let eq = line.firstIndex(of: UInt8(ascii: "=")) else { continue }
        if !line.starts(with: "POWER_SUPPLY_".utf8) { continue }
        let k = String(decoding: line[(line.startIndex + 13)..<eq], as: UTF8.self)
        let v = String(decoding: line[(eq + 1)...], as: UTF8.self)
        let x = Double(v)
        switch k {
        case "STATUS": st = v
        case "CAPACITY": b.pct = x
        case "CYCLE_COUNT": b.cycles = x
        case "ENERGY_FULL": b.fullWh = x.map { $0 / 1e6 }
        case "ENERGY_FULL_DESIGN": b.designWh = x.map { $0 / 1e6 }
        case "ENERGY_NOW": enNow = x.map { $0 / 1e6 }
        case "CHARGE_FULL": b.fullMah = x.map { $0 / 1e3 }
        case "CHARGE_FULL_DESIGN": b.designMah = x.map { $0 / 1e3 }
        case "CHARGE_NOW": chNow = x.map { $0 / 1e3 }
        case "POWER_NOW": pw = x.map { $0 / 1e6 }
        case "CURRENT_NOW": cur = x.map { $0 / 1e6 }
        case "VOLTAGE_NOW": b.volts = x.map { $0 / 1e6 }
        case "TEMP": b.temp = x.map { $0 / 10 }
        default: break
        }
    }
    b.state = st == "Charging" ? "charging" : st == "Discharging" ? "discharging" : st == "Full" ? "full" : st == "Not charging" ? "not charging" : ""
    let sign: Double = b.state == "discharging" ? -1 : 1
    if pw == nil, let a = cur, let v = b.volts { pw = a * v }
    if let p = pw { b.watts = sign * abs(p) }
    if let a = cur { b.amps = sign * abs(a) }
    if let f = b.fullWh, let d = b.designWh, d > 0 {
        b.health = 100 * f / d
    } else if let f = b.fullMah, let d = b.designMah, d > 0 {
        b.health = 100 * f / d
    }
    // time left from energy (or charge) and the current draw
    if let w = b.watts, abs(w) > 0.05 {
        if let e = enNow {
            let full = b.fullWh ?? e
            b.minutes = 60 * (w < 0 ? e : Swift.max(full - e, 0)) / abs(w)
        } else if let q = chNow, let a = b.amps, abs(a) > 0.001 {
            let full = b.fullMah ?? q
            b.minutes = 60 * (a < 0 ? q : Swift.max(full - q, 0)) / 1000 / abs(a)
        }
    }
    if b.state.isEmpty && b.pct == nil { return BatteryInfo() }
    return b
}

// ---------------------------------------------------------------- Linux hwmon

/// Group of an hwmon chip by its driver name.
func chipGroup(_ name: String) -> String {
    let sw = { (p: String) in name.hasPrefix(p) }
    if name == "k10temp" || name == "zenpower" || name == "coretemp" || name == "cpu_thermal" || sw("x86_pkg") { return "cpu" }
    if name == "amdgpu" || name == "radeon" || name == "nouveau" || name == "i915" || name == "xe" { return "gpu" }
    if name == "nvme" || name == "drivetemp" { return "drives" }
    if name == "spd5118" || name == "jc42" { return "memory" }
    if sw("BAT") || name == "battery" { return "battery" }
    if sw("nct") || sw("it8") || sw("w83") || sw("f71") || sw("asus") || name == "gigabyte_wmi" || name == "dell_smm" || name == "thinkpad" || sw("applesmc") {
        return "board"
    }
    return "other"
}

enum HwKind: Int {
    case temp = 0, fan, inV, curr, power
}

private let HW_PREFIX = ["temp", "fan", "in", "curr", "power"]
private let HW_UNIT = ["C", "rpm", "V", "A", "W"]
private let HW_DIV: [Double] = [1000, 1, 1000, 1000, 1e6]

/// "temp3_input" -> (temp, 3); also power1_average.
func hwmonFile(_ name: String) -> (kind: HwKind, n: UInt32)? {
    let b = Array(name.utf8)
    guard let us = b.firstIndex(of: UInt8(ascii: "_")) else { return nil }
    let suffix = String(decoding: b[(us + 1)...], as: UTF8.self)
    if suffix != "input" && suffix != "average" { return nil }
    for (k, p) in HW_PREFIX.enumerated() {
        let pb = Array(p.utf8)
        if !b.starts(with: pb) || pb.count > us { continue }
        let digits = b[pb.count..<us]
        if digits.isEmpty { continue }
        guard digits.allSatisfy({ $0 >= 48 && $0 <= 57 }), let n = UInt32(String(decoding: digits, as: UTF8.self)) else { continue }
        let kind = HwKind(rawValue: k)!
        // power: prefer *_input, *_average only when no input exists (checked by the caller)
        if suffix != "input" && kind != .power { return nil }
        return (kind, n)
    }
    return nil
}

/// A plausible reading (absent sensors report 0, -273 or huge values).
func hwPlausible(_ kind: HwKind, _ v: Double) -> Bool {
    switch kind {
    case .temp: return v > -40 && v < 200 && v != 0
    case .fan: return v >= 0 && v < 30000
    case .inV: return v > -100 && v < 1000
    case .curr: return v > -1000 && v < 1000
    case .power: return v >= 0 && v < 5000
    }
}

struct HwItem {
    var fd: Int32
    var kind: HwKind
    var group: String
    var label = ""
    var max: Double? = nil
    var slow = false // nvme / drivetemp: device commands, every 10 s
    var board = false
    /// read periodically by the collector (t.board, fan.N)
    var stored = false
    var value: Double? = nil
}

/// Every hwmon reading (Linux), read on demand at most every 2 s (drive
/// sensors every 10 s).
final class Hwmon {
    var root = "/sys/class/hwmon"
    private(set) var items: [HwItem] = []
    var scanNs: UInt64 = 0
    private var readNs: UInt64 = 0
    private var slowNs: UInt64 = 0

    init() {}
    deinit { closeAll() }

    private func closeAll() {
        for it in items { close(it.fd) }
        items.removeAll()
    }

    func scan() {
        closeAll()
        var names = Array(listDirRaw(root).prefix(64)).map { String(decoding: Array($0.utf8).prefix(15), as: UTF8.self) }
        // hwmonN in numeric order, so the list order is stable
        names.sort { a, b in
            let x = Array(a.utf8), y = Array(b.utf8)
            if x.count != y.count { return x.count < y.count }
            return x.lexicographicallyPrecedes(y)
        }
        for n in names { scanChip(n) }
    }

    private func scanChip(_ hw: String) {
        guard let chipRaw = readSmall64("\(root)/\(hw)/name") else { return }
        var chip = String(decoding: Array(chipRaw.utf8).prefix(64), as: UTF8.self)
        let group = chipGroup(chip)
        // a drive's sensors are named after the drive (nvme0, sda)
        if chip == "nvme" {
            if let t = readLinkPath("\(root)/\(hw)/device") {
                let base = t.split(separator: "/", omittingEmptySubsequences: false).last.map(String.init) ?? t
                if base.hasPrefix("nvme") { chip = String(decoding: Array(base.utf8).prefix(64), as: UTF8.self) }
            }
        } else if chip == "drivetemp" {
            if let disk = firstDirEntry("\(root)/\(hw)/device/block") { chip = String(decoding: Array(disk.utf8).prefix(64), as: UTF8.self) }
        }
        let dir = "\(root)/\(hw)"
        var files: [String] = []
        for f in listDirRaw(dir) {
            if files.count == 128 || f.utf8.count >= 24 || hwmonFile(f) == nil { continue }
            files.append(f)
        }
        files.sort { a, b in
            let fa = hwmonFile(a)!, fb = hwmonFile(b)!
            if fa.kind != fb.kind { return fa.kind.rawValue < fb.kind.rawValue }
            if fa.n != fb.n { return fa.n < fb.n }
            // *_input before *_average
            return a.hasSuffix("_input") && !b.hasSuffix("_input")
        }
        for (fi, f) in files.enumerated() {
            let hf = hwmonFile(f)!
            // power: skip *_average when *_input of the same sensor exists
            if hf.kind == .power && f.hasSuffix("_average") && fi > 0, let pf = hwmonFile(files[fi - 1]), pf.kind == .power && pf.n == hf.n { continue }
            let fd = open("\(dir)/\(f)", O_RDONLY | O_CLOEXEC)
            if fd < 0 { continue }
            let g: String
            if hf.kind == .fan && group != "gpu" {
                g = "fans"
            } else {
                switch hf.kind {
                case .inV: g = group == "gpu" ? group : "voltage"
                case .curr: g = group == "gpu" ? group : "current"
                default: g = group
                }
            }
            var item = HwItem(fd: fd, kind: hf.kind, group: g)
            item.board = group == "board" && hf.kind == .temp
            item.slow = group == "drives"
            item.stored = item.board || (hf.kind == .fan && item.group == "fans")
            let pre = HW_PREFIX[hf.kind.rawValue]
            var text: String
            if let l = readSmall64("\(dir)/\(pre)\(hf.n)_label") {
                text = l.isEmpty ? chip : "\(chip) \(l)"
            } else {
                text = "\(chip) \(pre)\(hf.n)"
            }
            // as Zig: a label that does not fit its 64-byte buffer is the chip alone
            if text.utf8.count > 64 { text = chip }
            item.label = utf8Prefix(text, 64)
            let div = HW_DIV[hf.kind.rawValue]
            let maxName: String
            switch hf.kind {
            case .temp: maxName = "crit"
            case .fan, .inV, .curr: maxName = "max"
            case .power: maxName = "cap"
            }
            if let ms = readSmall64("\(dir)/\(pre)\(hf.n)_\(maxName)"), let m = Double(ms), m > 0 { item.max = m / div }
            items.append(item)
        }
    }

    /// Read every item for the panel (scan first if needed), at most every
    /// 2 s; drive sensors (device commands) at most every 10 s.
    func refreshAll(_ nowNs: UInt64) {
        if scanNs == 0 {
            scan()
            scanNs = nowNs
        }
        if readNs != 0 && nowNs &- readNs < 2_000_000_000 { return }
        readNs = nowNs
        let slow = slowNs == 0 || nowNs &- slowNs >= 10_000_000_000
        if slow { slowNs = nowNs }
        for i in items.indices {
            if items[i].slow && !slow && items[i].value != nil { continue }
            readItem(i)
        }
    }

    /// Read only the items kept as series (board temperatures, fans).
    func refreshStored() {
        for i in items.indices where items[i].stored { readItem(i) }
    }

    func valueAt(_ i: Int) -> Double? { i < items.count ? items[i].value : nil }

    private var rbuf = [UInt8](repeating: 0, count: 32)

    private func readItem(_ i: Int) {
        let n = preadCount(items[i].fd, &rbuf)
        if n < 0 {
            items[i].value = nil
            return
        }
        var a = 0, e = n
        while a < e && (rbuf[a] == 32 || rbuf[a] == 10) { a += 1 }
        while e > a && (rbuf[e - 1] == 32 || rbuf[e - 1] == 10) { e -= 1 }
        guard let x = Double(String(decoding: rbuf[a..<e], as: UTF8.self)) else {
            items[i].value = nil
            return
        }
        let v = x / HW_DIV[items[i].kind.rawValue]
        items[i].value = hwPlausible(items[i].kind, v) ? v : nil
    }

    func write(_ out: inout [UInt8]) {
        for it in items { sensorRow(&out, it.group, it.label, HW_UNIT[it.kind.rawValue], it.value, it.max) }
    }

    /// Hottest motherboard temperature (t.board), from the last refresh.
    func boardMax() -> Double? {
        var m: Double? = nil
        for it in items where it.board {
            if let v = it.value { m = m.map { Swift.max($0, v) } ?? v }
        }
        return m
    }
}

/// A sysfs value of at most 64 bytes, trimmed (as Zig's readSmall with a 64-byte buffer).
func readSmall64(_ path: String) -> String? {
    let fd = open(path, O_RDONLY | O_CLOEXEC)
    if fd < 0 { return nil }
    defer { close(fd) }
    var buf = [UInt8](repeating: 0, count: 64)
    let n = preadCount(fd, &buf)
    if n < 0 { return nil }
    return trimWS(String(decoding: buf[0..<n], as: UTF8.self))
}

func readLinkPath(_ path: String) -> String? {
    var buf = [CChar](repeating: 0, count: 256)
    let n = readlink(path, &buf, 256)
    if n <= 0 { return nil }
    return String(decoding: buf[0..<n].map { UInt8(bitPattern: $0) }, as: UTF8.self)
}

/// Directory entries in readdir order (without "." and "..").
func listDirRaw(_ path: String) -> [String] { listDir(path) }

func firstDirEntry(_ path: String) -> String? { listDirRaw(path).first }

/// Linux batteries: the first power_supply of type Battery (uevent).
func linuxBattery() -> BatteryInfo? {
    for name in listDirRaw("/sys/class/power_supply") {
        guard let ty = readSmall64("/sys/class/power_supply/\(name)/type"), ty == "Battery" else { continue }
        let fd = open("/sys/class/power_supply/\(name)/uevent", O_RDONLY | O_CLOEXEC)
        if fd < 0 { continue }
        var buf = [UInt8](repeating: 0, count: 2048)
        let n = preadCount(fd, &buf)
        close(fd)
        if n < 0 { continue }
        let b = parseUevent(Array(buf[0..<n]))
        if b.pct != nil || !b.state.isEmpty { return b }
    }
    return nil
}

// ---------------------------------------------------------------- macOS SMC keys

/// Group and descriptive label prefix of an Apple Silicon SMC key. Key
/// meanings beyond these prefixes are model-specific and undocumented, so
/// labels keep the raw key ("P-core Tp01").
func smcGroup(_ key: [UInt8]) -> (group: String, what: String)? {
    if key.count != 4 { return nil }
    let k1 = key[1]
    switch key[0] {
    case UInt8(ascii: "T"):
        if key[2] == UInt8(ascii: "0") && key[3] == UInt8(ascii: "P") && k1 == UInt8(ascii: "s") { return ("other", "Palm rest") }
        switch k1 {
        case UInt8(ascii: "p"): return ("cpu", "P-core")
        case UInt8(ascii: "e"): return ("cpu", "E-core")
        case UInt8(ascii: "C"): return ("cpu", "CPU")
        case UInt8(ascii: "g"), UInt8(ascii: "G"): return ("gpu", "GPU")
        case UInt8(ascii: "m"): return ("memory", "Memory")
        case UInt8(ascii: "s"), UInt8(ascii: "S"): return ("soc", "SoC")
        case UInt8(ascii: "B"): return ("battery", "Battery")
        case UInt8(ascii: "H"): return ("drives", "SSD")
        case UInt8(ascii: "a"): return ("other", "Airflow")
        case UInt8(ascii: "W"): return ("other", "Wi-Fi")
        default: return ("other", "")
        }
    case UInt8(ascii: "P"):
        let names: [(String, String)] = [("PSTR", "System total"), ("PDTR", "DC in"), ("PPBR", "Battery"), ("PDBR", "Display"), ("PBwo", "Display")]
        let ks = String(decoding: key, as: UTF8.self)
        return ("power", names.first { $0.0 == ks }?.1 ?? "")
    case UInt8(ascii: "V"): return ("voltage", key.elementsEqual("VD0R".utf8) ? "DC in" : "")
    case UInt8(ascii: "I"): return ("current", key.elementsEqual("ID0R".utf8) ? "DC in" : "")
    default: return nil
    }
}

/// A reading worth listing: absent temperature sensors read 0 or a few
/// degrees, rails at 0 are off or unused, and round values of 100 W or more,
/// huge voltages or currents are limits or flags, not measurements.
func smcPlausible(_ kind: UInt8, _ v: Double) -> Bool {
    switch kind {
    case UInt8(ascii: "T"): return v > 10 && v < 150
    case UInt8(ascii: "P"): return v != 0 && abs(v) < 400 && !(abs(v) >= 100 && v == v.rounded())
    case UInt8(ascii: "V"): return v != 0 && abs(v) <= 60
    default: return v != 0 && abs(v) <= 40
    }
}
