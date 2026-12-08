// ~/.config/vitals-swift/config.toml: the same small TOML subset as vitals.
// `[section]`, `key = value` with numbers, "strings", true/false and
// ["string", ...] arrays, and # comments.

struct Host {
    var name: String
    var addr: String
}

struct PlugConfig {
    var kind = ""
    var url = ""
    var channel: UInt32 = 0
    var interval: UInt32 = 10
}

struct Config {
    var dataDir = ""
    var socket = ""
    var interval: UInt32 = isMacOS ? 2 : 1
    var fsyncSeconds: UInt32 = 5
    var pricePerKwh: Double? = nil
    var currency = "$"
    var baselineWatts: Double = 30
    var psuEfficiency: Double = 0.9
    var tiers = Tiers()
    var jobsRetention: Int64 = 180 * 86400
    var listen: [String] = []
    var hosts: [Host] = []
    var plug = PlugConfig()
    var agentCoordDir = ""
    var cgroupRoot = ""
    var jobs = true
    /// TUI look: "classic" or "btop".
    var style = "btop"
    /// btop view memory box: "merged" (stacked bar + stacked graph) or "split".
    var memGraphs = "merged"
    /// btop view theme: a btop theme name or path ("" = what btop.conf says).
    var btopTheme = ""
    /// TUI: how long a host switched away from keeps its state ([cache] ttl).
    var cacheTtl: Int64 = 900
    /// TUI: mouse reporting (clicks, wheel, swipes). Off keeps the
    /// terminal's own text selection without holding Shift.
    var mouse = true
    /// [api] proc_args: who gets process command lines: "local" (the Unix
    /// socket only; TCP clients get names), "all" or "none".
    var procArgs = "local"
}

/// Name used for the default config, state and socket paths (shared with
/// vitals; the installed vitals-swift passes --data/--socket/--listen).
let APP = "vitals-swift"

private func expand(_ p: String) -> String {
    p.hasPrefix("~/") ? "\(home())/\(p.dropFirst(2))" : p
}

func defaultSocket(_ dataDir: String) -> String {
    if let x = getenvStr("XDG_RUNTIME_DIR") { return "\(x)/\(APP).sock" }
    return joinPath(dataDir, "sock")
}

/// Load the config from `path` (or the default location); a missing default file = defaults.
func loadConfig(_ path: String?) throws -> Config {
    var cfg = Config()
    let p: String
    if let path = path {
        p = path
    } else if let x = getenvStr("XDG_CONFIG_HOME") {
        p = "\(x)/\(APP)/config.toml"
    } else {
        p = "\(home())/.config/\(APP)/config.toml"
    }
    var text = ""
    do {
        text = String(decoding: try readFile(p, max: 1 << 20), as: UTF8.self)
    } catch let e as VError {
        // Zig's sys.readFileAlloc fails with NotFound, Access or Sys
        if e == VError.notFound { if path != nil { throw e } }
        else if e.name == "Access" { throw e }
        else { throw VError("Sys") }
    }
    try applyConfig(&cfg, text)
    finishConfig(&cfg)
    return cfg
}

/// Fill in path defaults that depend on the environment.
func finishConfig(_ cfg: inout Config) {
    if cfg.dataDir.isEmpty {
        if let x = getenvStr("XDG_STATE_HOME") {
            cfg.dataDir = "\(x)/\(APP)"
        } else {
            cfg.dataDir = "\(home())/.local/state/\(APP)"
        }
    }
    if cfg.socket.isEmpty { cfg.socket = defaultSocket(cfg.dataDir) }
    if cfg.agentCoordDir.isEmpty { cfg.agentCoordDir = "\(home())/.local/state/agent-coord" }
    if cfg.cgroupRoot.isEmpty {
        let uid = getuid()
        cfg.cgroupRoot = "/sys/fs/cgroup/user.slice/user-\(uid).slice/user@\(uid).service"
    }
    cfg.tiers.raw.interval = cfg.interval
}

private func unquote(_ v: String) -> String {
    let b = Array(v.utf8)
    if b.count >= 2 && (b[0] == UInt8(ascii: "\"") || b[0] == UInt8(ascii: "'")) && b[b.count - 1] == b[0] {
        return String(decoding: b[1..<(b.count - 1)], as: UTF8.self)
    }
    return v
}

private func stripComment(_ line: String) -> String {
    var inStr: UInt8 = 0
    let b = Array(line.utf8)
    for (i, ch) in b.enumerated() {
        if inStr != 0 {
            if ch == inStr { inStr = 0 }
        } else if ch == UInt8(ascii: "\"") || ch == UInt8(ascii: "'") {
            inStr = ch
        } else if ch == UInt8(ascii: "#") {
            return String(decoding: b[0..<i], as: UTF8.self)
        }
    }
    return line
}

private func parseArray(_ v: String) -> [String] {
    trimChars(v, " []").split(separator: ",", omittingEmptySubsequences: false)
        .map { unquote(trimChars(String($0), " ")) }
        .filter { !$0.isEmpty }
}

/// A bare number in the retention section means days.
private func duration(_ v: String) throws -> Int64 {
    let d: Int64
    if let n = Int64(v) {
        let (r, o) = n.multipliedReportingOverflow(by: 86400)
        if o { throw VError("BadConfig") }
        d = r
    } else {
        guard let p = parseDuration(v) else { throw VError("BadConfig") }
        d = p
    }
    // `now - retention` must not overflow (as Zig main 8b786d5)
    return min(max(d, 0), SANE_TIME)
}

private func num(_ v: String) throws -> Double {
    guard let d = Double(v) else { throw VError("BadConfig") }
    return d
}

/// Config integers: clamped (a huge or NaN value in the file must not trap;
/// Zig panics in @intFromFloat here).
private func toU32(_ v: String, _ lo: UInt32, _ hi: UInt32) throws -> UInt32 {
    let d = try num(v)
    if !(d >= Double(lo)) { return lo }
    if d >= Double(hi) { return hi }
    return UInt32(d)
}

/// Line number of the last config error, for the message.
var configErrorLine = 0

func applyConfig(_ cfg: inout Config, _ text: String) throws {
    var section = ""
    for (lineno, raw) in splitAll(text, "\n").enumerated() {
        let line = trimChars(stripComment(raw), " \t\r")
        if line.isEmpty { continue }
        if line.hasPrefix("[") {
            section = trimChars(line, " []")
            continue
        }
        guard let eq = line.firstIndex(of: "=") else {
            configErrorLine = lineno + 1
            eprint("\(PROG): config line \(lineno + 1): expected key = value\n")
            throw VError("BadConfig")
        }
        let key = unquote(trimChars(String(line[..<eq]), " \t"))
        let valRaw = trimChars(String(line[line.index(after: eq)...]), " \t")
        let val = unquote(valRaw)
        switch section {
        case "", "power":
            switch key {
            case "data_dir", "dir": cfg.dataDir = expand(val)
            case "interval": cfg.interval = try toU32(val, 1, 3600)
            case "fsync_seconds": cfg.fsyncSeconds = try toU32(val, 1, .max)
            case "price_per_kwh": cfg.pricePerKwh = try num(val)
            case "currency": cfg.currency = val
            case "baseline_watts": cfg.baselineWatts = try num(val)
            case "psu_efficiency": cfg.psuEfficiency = try num(val)
            case "agent_coord_dir": cfg.agentCoordDir = expand(val)
            case "cgroup_root": cfg.cgroupRoot = val
            case "jobs": cfg.jobs = val != "false"
            case "style": cfg.style = val
            case "mouse": cfg.mouse = val != "false"
            case "mem_graphs": cfg.memGraphs = val
            case "btop_theme": cfg.btopTheme = expand(val)
            default: break
            }
        case "retention":
            let d = try duration(val)
            switch key {
            case "raw": cfg.tiers.raw.retention = d
            case "1m": cfg.tiers.m1.retention = d
            case "15m": cfg.tiers.m15.retention = d
            case "jobs": cfg.jobsRetention = d
            default: break
            }
        case "cache":
            if key == "ttl" {
                guard let d = parseDuration(val) else { throw VError("BadConfig") }
                cfg.cacheTtl = d
            }
        case "api":
            switch key {
            case "socket": cfg.socket = expand(val)
            case "listen": cfg.listen = parseArray(valRaw)
            case "proc_args": cfg.procArgs = val
            default: break
            }
        case "hosts":
            cfg.hosts.append(Host(name: key, addr: val))
        case "plug", "power.plug":
            switch key {
            case "type": cfg.plug.kind = val
            case "url": cfg.plug.url = val
            case "channel": cfg.plug.channel = try toU32(val, 0, .max)
            case "interval": cfg.plug.interval = try toU32(val, 1, .max)
            default: break
            }
        default:
            break
        }
    }
}
