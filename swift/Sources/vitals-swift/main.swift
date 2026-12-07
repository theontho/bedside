// vitals-swift: compact system stats daemon, columnar store and TUI.
// A Swift implementation of vitals (same on-disk format, wire protocol and CLI).

let usage = """
vitals: compact system stats daemon and TUI

usage: vitals [--host NAME|ADDR] [--config PATH]         TUI (default)
       vitals --version | --help
              [--style btop|classic]                   TUI look (b toggles it; config: style)
              [--privacy 1|2]                          for screenshots: 1 hides host names and
                                                       IPs, 2 also CPU/GPU, disk and NIC names (p)
              [--fleet]                                every host at once (f toggles it)
              [--no-mouse]                             no clicks/wheel; the terminal keeps its
                                                       own selection (config: mouse = false)
       vitals daemon [--data DIR] [--socket PATH]        collector + read-only API
       vitals status                                     daemon and storage status
       vitals summary --since 7d [--json]                metric statistics, power and cost
       vitals jobs [--since 7d] [--by label] [--json]    agent-coord job efficiency
       vitals export --since 2h [--until T] [--step S] [--metrics a,b] --csv
       vitals fsck                                       verify stored chunks
       vitals import-host-telemetry DIR                  import host-telemetry archives

"""

/// Command-line options: `--name value` or `--name=value` anywhere.
struct Args {
    var list: [String]

    func opt(_ name: String) -> String? {
        for (i, x) in list.enumerated() {
            if x == name && i + 1 < list.count { return list[i + 1] }
            if x.hasPrefix(name + "=") { return String(x.dropFirst(name.count + 1)) }
        }
        return nil
    }

    func flag(_ name: String) -> Bool { list.contains(name) }
}

/// Static, so it is set up on first use: top-level globals of main.swift
/// are only initialised when main runs, never in the tests.
enum Opts {
static let withValue: Set<String> = ["--by", "--config", "--data", "--dump", "--dump-ansi", "--host", "--interval", "--keys", "--listen", "--metrics",
                                  "--since", "--sleep-ms", "--socket", "--step", "--style", "--privacy", "--scroll", "--until", "--zoom", "-n",
                                  "--out", "--seed", "--from"]
static let flag: Set<String> = ["--jobs", "--json", "--wall", "--csv", "--fleet", "--no-mouse"]
}

/// The positional words of `list` (command, then its arguments), skipping
/// options and their values; `.failure(i)` for an unknown option at index i.
struct UnknownOption: Error { let index: Int }

func splitArgs(_ list: [String]) -> Result<[String], UnknownOption> {
    var out: [String] = []
    var i = 0
    while i < list.count {
        let x = list[i]
        if x.utf8.count < 2 || !x.hasPrefix("-") {
            out.append(x)
            i += 1
            continue
        }
        let name = x.firstIndex(of: "=").map { String(x[..<$0]) } ?? x
        if Opts.withValue.contains(name) {
            if name == x { i += 1 } // skip its value
        } else if !Opts.flag.contains(x) {
            return .failure(UnknownOption(index: i))
        }
        i += 1
    }
    return .success(out)
}

/// Print an error the way vitals does and exit 1.
func fail(_ e: Error) -> Never {
    let name = (e as? VError)?.name ?? "\(e)"
    if name != "BadArgs" && name != "Connect" { eprint("\(PROG): \(name)\n") }
    exit(1)
}

func runMain() -> Int32 {
    let argv = CommandLine.arguments
    let args = Args(list: Array(argv.dropFirst()))
    if args.flag("-h") || args.flag("--help") {
        say(usage)
        return 0
    }
    if args.flag("-V") || args.flag("--version") {
        say("\(IMPL) \(VERSION)\n")
        return 0
    }
    // reject unknown options rather than ignoring them; the command and its
    // arguments are the words that are not options or option values,
    // wherever they are (`vitals --data D daemon`)
    let pos: [String]
    switch splitArgs(args.list) {
    case .failure(let bad):
        eprint("\(PROG): unknown option \(args.list[bad.index])\n\n\(usage)")
        return 2
    case .success(let p):
        pos = p
    }
    var cfg: Config
    do {
        cfg = try loadConfig(args.opt("--config"))
    } catch {
        eprint("\(PROG): config: \(error)\n")
        return 2
    }
    if let d = args.opt("--data") { cfg.dataDir = d }
    if let s = args.opt("--socket") { cfg.socket = s }
    if let s = args.opt("--interval") {
        cfg.interval = min(max(UInt32(s) ?? cfg.interval, 1), 3600)
        cfg.tiers.raw.interval = cfg.interval
    }
    // --listen ADDR[,ADDR] replaces [api] listen, so a second daemon can serve
    // its own port without changing the shared config; "none" turns TCP off.
    if let l = args.opt("--listen") {
        cfg.listen = l == "none" ? [] : l.split(separator: ",").map(String.init)
    }
    let cmd = pos.first ?? "tui"
    let host = args.opt("--host")
    do {
        switch cmd {
        case "tui":
            let ansi = args.opt("--dump-ansi")
            let spec = args.opt("--dump") ?? ansi
            if let sp = spec, parseDumpSize(sp) == nil {
                eprint("\(PROG): bad --dump size '\(sp)' (want WxH)\n")
                return 2
            }
            if spec == nil && (isatty(0) == 0 || isatty(1) == 0) {
                eprint("\(PROG): the TUI needs a terminal (use --dump WxH for text output)\n")
                return 2
            }
            var opts = TUIOptions()
            opts.dumpSpec = spec
            opts.dumpAnsi = ansi != nil
            opts.dumpZoom = args.opt("--zoom").flatMap { UInt8($0) } ?? 0
            opts.dumpJobs = args.flag("--jobs")
            opts.style = args.opt("--style")
            if let pv = args.opt("--privacy") { opts.privacy = min(2, UInt8(pv) ?? 1) }
            opts.fleet = args.flag("--fleet")
            opts.noMouse = args.flag("--no-mouse")
            opts.dumpKeys = args.opt("--keys")
            if let sc = args.opt("--scroll") {
                guard let v = Int(sc), v >= 0 else {
                    eprint("\(PROG): --scroll takes a number of rows\n")
                    return 2
                }
                opts.dumpScroll = v
            }
            return tuiMain(cfg, host, opts)
        case "daemon":
            return daemonMain(cfg)
        case "summary":
            try summary(cfg, host, args.opt("--since"), args.flag("--json"))
        case "jobs":
            try jobsReport(cfg, host, args.opt("--since"), args.opt("--by"), args.flag("--json"))
        case "export":
            try exportCsv(cfg, host, args.opt("--since"), args.opt("--until"), args.opt("--step"), args.opt("--metrics"), args.flag("--wall"))
        case "import-host-telemetry":
            if pos.count < 2 {
                eprint("usage: vitals import-host-telemetry DIR [--data DIR]\n")
                return 2
            }
            try importHostTelemetry(cfg, pos[1])
        case "chunk-stats":
            try chunkStats(pos.count > 1 ? pos[1] : "")
        case "recode":
            return recode(pos.count > 1 ? pos[1] : "", pos.count > 2 ? pos[2] : "")
        case "rebuild-rollups":
            return rebuildRollups(pos.count > 1 ? pos[1] : "", pos.count > 2 ? pos[2] : "", cfg)
        case "fuzz-chunks":
            return fuzzChunks(args)
        case "fuzz-wal":
            return fuzzWal(args)
        case "bench-sample":
            return benchSample(args)
        case "bench-jobs":
            return benchJobs(cfg, args)
        case "status":
            try status(cfg)
        case "fsck":
            return try fsck(cfg) > 0 ? 1 : 0
        default:
            eprint("\(PROG): unknown command '\(cmd)'\n\n\(usage)")
            return 2
        }
    } catch {
        fail(error)
    }
    return 0
}

// A peer that closes first (a daemon restarting, or at its client cap) must
// not kill the TUI or a CLI command with SIGPIPE: writes fail with EPIPE and
// the connection counts as lost (process-wide, as Rust and Nim do).
signal(SIGPIPE, SIG_IGN)
exit(runMain())
