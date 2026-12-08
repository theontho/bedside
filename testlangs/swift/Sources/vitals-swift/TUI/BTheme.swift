// Colours and options for the btop-style view, read from the user's btop
// setup so the view matches their btop: `btop.conf` names a theme
// (`color_theme`), and theme files hold `theme[key]="#rrggbb"` lines.
// "Default" is btop's built-in palette (its values, recorded as data).

struct Theme {
    var mainBg, mainFg, title, hiFg, inactiveFg, graphText, meterBg, divLine: Ink
    var cpuBox, memBox, netBox, procBox: Ink
    var temp, cpu, free, cached, available, used, download, upload, process: Grad
}

private func g3(_ a: UInt32, _ b: UInt32, _ c: UInt32) -> Grad { Grad(s: .hex(a), m: .hex(b), e: .hex(c)) }

/// btop's built-in "Default" theme.
let DEFAULT_THEME = Theme(
    mainBg: .hex(0x000000), mainFg: .hex(0xcccccc), title: .hex(0xeeeeee), hiFg: .hex(0xb54040),
    inactiveFg: .hex(0x404040), graphText: .hex(0x606060), meterBg: .hex(0x404040), divLine: .hex(0x303030),
    cpuBox: .hex(0x556d59), memBox: .hex(0x6c6c4b), netBox: .hex(0x5c588d), procBox: .hex(0x805252),
    temp: g3(0x4897d4, 0x5474e8, 0xff40b6), cpu: g3(0x77ca9b, 0xcbc06c, 0xdc4c4c),
    free: g3(0x384f21, 0xb5e685, 0xdcff85), cached: g3(0x163350, 0x74e6fc, 0x26c5ff),
    available: g3(0x4e3f0e, 0xffd77a, 0xffb814), used: g3(0x592b26, 0xd9626d, 0xff4769),
    download: g3(0x291f75, 0x4f43a3, 0xb0a9de), upload: g3(0x620665, 0x7d4180, 0xdcafde),
    process: g3(0x80d0a3, 0xdcd179, 0xd45454))

/// btop.conf options this view follows.
struct BOpts {
    var background = true
    var rounded = true
    var singleGraph = false
    var invertLower = true
    var coretemp = true
    var cpuFreq = true
    var battery = true
    var batteryWatts = true
    var netSync = true
    var swapDisk = true
    var ioStat = true
    var uptime = true
    var updateMs: UInt32 = 2000
}

var gTheme = DEFAULT_THEME
var gBOpts = BOpts()

private func trimSet(_ s: Substring, _ set: [Character]) -> Substring {
    var a = s.startIndex, b = s.endIndex
    while a < b && set.contains(s[a]) { a = s.index(after: a) }
    while b > a && set.contains(s[s.index(before: b)]) { b = s.index(before: b) }
    return s[a..<b]
}

/// "#rrggbb", "#gg" (grey) or "r g b" (decimal). nil for anything else.
func parseColor(_ v: Substring) -> Ink? {
    let t = trimSet(v, [" ", "\t"])
    if t.hasPrefix("#") {
        let h = t.dropFirst()
        if h.utf8.count == 6, h.utf8.allSatisfy({ isHex($0) }), let x = UInt32(h, radix: 16) { return .hex(x) }
        if h.utf8.count == 2, h.utf8.allSatisfy({ isHex($0) }), let x = UInt8(h, radix: 16) { return .rgb(x, x, x) }
    }
    let parts = t.split(whereSeparator: { $0 == " " || $0 == "\t" })
    if parts.count != 3 { return nil }
    var c: [UInt8] = []
    for p in parts {
        guard p.utf8.allSatisfy({ $0 >= 48 && $0 <= 57 || $0 == UInt8(ascii: "+") }), let x = UInt8(p) else { return nil }
        c.append(x)
    }
    return .rgb(c[0], c[1], c[2])
}

private func isHex(_ c: UInt8) -> Bool { (c >= 48 && c <= 57) || (c >= 65 && c <= 70) || (c >= 97 && c <= 102) }

private func avg(_ a: UInt8, _ b: UInt8) -> UInt8 { UInt8((UInt16(a) + UInt16(b) + 1) / 2) }

/// Apply a theme file over `t`. An unset mid makes a two-stop gradient, an
/// unset end a flat colour.
func parseTheme(_ t: inout Theme, _ text: String) {
    let grads = ["temp", "cpu", "free", "cached", "available", "used", "download", "upload", "process"]
    var stops = [[Ink?]](repeating: [nil, nil, nil], count: 9)
    var seen = [Bool](repeating: false, count: 9)
    for raw in text.split(separator: "\n", omittingEmptySubsequences: false) {
        let line = trimSet(raw, [" ", "\t", "\r"])
        guard line.hasPrefix("theme[") else { continue }
        let rest = line.dropFirst(6)
        guard let close = rest.firstIndex(of: "]") else { continue }
        let key = String(rest[..<close])
        guard let eq = rest[close...].firstIndex(of: "=") else { continue }
        let val = trimSet(rest[rest.index(after: eq)...], [" ", "\t", "\"", "'"])
        let col = parseColor(val)
        if let c = col {
            switch key {
            case "main_bg": t.mainBg = c
            case "main_fg": t.mainFg = c
            case "title": t.title = c
            case "hi_fg": t.hiFg = c
            case "inactive_fg": t.inactiveFg = c
            case "graph_text": t.graphText = c
            case "meter_bg": t.meterBg = c
            case "div_line": t.divLine = c
            case "cpu_box": t.cpuBox = c
            case "mem_box": t.memBox = c
            case "net_box": t.netBox = c
            case "proc_box": t.procBox = c
            default: break
            }
        }
        for (gi, g) in grads.enumerated() where key.hasPrefix(g + "_") {
            let part = key.dropFirst(g.count + 1)
            let k: Int
            switch part {
            case "start": k = 0
            case "mid": k = 1
            case "end": k = 2
            default: continue
            }
            stops[gi][k] = col
            seen[gi] = true
        }
    }
    for gi in 0..<9 where seen[gi] {
        guard let s0 = stops[gi][0] else { continue }
        let e = stops[gi][2] ?? s0
        var m: Ink
        if let mm = stops[gi][1] {
            m = mm
        } else {
            let (a, b) = (s0.rgb8, e.rgb8)
            m = .rgb(avg(a.0, b.0), avg(a.1, b.1), avg(a.2, b.2))
        }
        let g = Grad(s: s0, m: m, e: e)
        switch gi {
        case 0: t.temp = g
        case 1: t.cpu = g
        case 2: t.free = g
        case 3: t.cached = g
        case 4: t.available = g
        case 5: t.used = g
        case 6: t.download = g
        case 7: t.upload = g
        default: t.process = g
        }
    }
}

/// Read btop.conf: returns color_theme and fills the options.
func parseBtopConf(_ o: inout BOpts, _ text: String) -> String? {
    var theme: String? = nil
    for raw in text.split(separator: "\n", omittingEmptySubsequences: false) {
        let line = trimSet(raw, [" ", "\t", "\r"])
        if line.isEmpty || line.hasPrefix("#") { continue }
        guard let eq = line.firstIndex(of: "=") else { continue }
        let key = String(trimSet(line[..<eq], [" ", "\t"]))
        let val = String(trimSet(line[line.index(after: eq)...], [" ", "\t", "\""]))
        let yes = val == "true" || val == "True"
        switch key {
        case "color_theme": theme = val
        case "theme_background": o.background = yes
        case "rounded_corners": o.rounded = yes
        case "cpu_single_graph": o.singleGraph = yes
        case "cpu_invert_lower": o.invertLower = yes
        case "show_coretemp": o.coretemp = yes
        case "show_cpu_freq": o.cpuFreq = yes
        case "show_battery": o.battery = yes
        case "show_battery_watts": o.batteryWatts = yes
        case "net_sync": o.netSync = yes
        case "swap_disk": o.swapDisk = yes
        case "show_io_stat": o.ioStat = yes
        case "show_uptime": o.uptime = yes
        case "update_ms": o.updateMs = UInt32(val) ?? o.updateMs
        default: break
        }
    }
    return theme
}

private func readSmallText(_ path: String) -> String? {
    guard let b = try? readFile(path, max: 64 * 1024) else { return nil }
    return String(decoding: b, as: UTF8.self)
}

private func btopConfigDir() -> String? {
    if let x = getenvStr("XDG_CONFIG_HOME") { return "\(x)/btop" }
    if let h = getenvStr("HOME") { return "\(h)/.config/btop" }
    return nil
}

/// Load options from btop.conf and the theme it names; `over` (vitals
/// config `btop_theme`) is a theme name or path that wins over btop.conf.
func loadBtopTheme(_ over: String) {
    var theme = DEFAULT_THEME
    var o = BOpts()
    let dir = btopConfigDir() ?? ""
    var name = "Default"
    if !dir.isEmpty, let text = readSmallText("\(dir)/btop.conf"), let n = parseBtopConf(&o, text) { name = n }
    gBOpts = o
    if !over.isEmpty { name = over }
    let lower = name.lowercased()
    if !(name.isEmpty || lower == "default" || lower == "tty") {
        var text: String? = nil
        if name.contains("/") {
            text = readSmallText(name)
        } else {
            for d in [dir, "/usr/share/btop", "/usr/local/share/btop", "/opt/homebrew/share/btop"] where !d.isEmpty {
                if let t = readSmallText("\(d)/themes/\(name).theme") {
                    text = t
                    break
                }
            }
        }
        if let t = text { parseTheme(&theme, t) }
    }
    gTheme = theme
}
