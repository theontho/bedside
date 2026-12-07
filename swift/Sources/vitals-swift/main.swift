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
    // reject unknown options rather than ignoring them
    let withValue: Set<String> = ["--by", "--config", "--data", "--dump", "--dump-ansi", "--host", "--interval", "--listen", "--metrics",
                                  "--since", "--sleep-ms", "--socket", "--step", "--style", "--privacy", "--until", "--zoom", "-n",
                                  "--out", "--seed", "--from"]
    let flags: Set<String> = ["--jobs", "--json", "--wall", "--csv", "--fleet"]
    var i = 0
    while i < args.list.count {
        let x = args.list[i]
        i += 1
        if x.utf8.count < 2 || !x.hasPrefix("-") { continue }
        let name = x.firstIndex(of: "=").map { String(x[..<$0]) } ?? x
        if withValue.contains(name) {
            if name == x { i += 1 } // skip its value
            continue
        }
        if !flags.contains(x) {
            eprint("\(PROG): unknown option \(x)\n\n\(usage)")
            return 2
        }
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
    let cmd = argv.count > 1 && !argv[1].hasPrefix("-") ? argv[1] : "tui"
    let host = args.opt("--host")
    do {
        switch cmd {
        case "tui":
            let ansi = args.opt("--dump-ansi")
            let spec = args.opt("--dump") ?? ansi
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
            if argv.count < 3 || argv[2].hasPrefix("-") {
                eprint("usage: vitals import-host-telemetry DIR [--data DIR]\n")
                return 2
            }
            try importHostTelemetry(cfg, argv[2])
        case "chunk-stats":
            try chunkStats(argv.count > 2 ? argv[2] : "")
        case "recode":
            return recode(argv.count > 2 ? argv[2] : "", argv.count > 3 ? argv[3] : "")
        case "rebuild-rollups":
            return rebuildRollups(argv.count > 2 ? argv[2] : "", argv.count > 3 ? argv[3] : "", cfg)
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
