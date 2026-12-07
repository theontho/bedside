## vitals-nim: compact system stats daemon and TUI (Nim port of vitals).

import std/[os, posix, strutils]
import sys, config, daemon, status, report, dev
import jobs
import tui

const usage = """vitals: compact system stats daemon and TUI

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

type Args = object
  list: seq[string]

proc opt(a: Args, name: string, v: var string): bool =
  ## Value of --name (or --name=value) anywhere in the arguments.
  for i, x in a.list:
    if x == name and i + 1 < a.list.len:
      v = a.list[i + 1]
      return true
    if x.startsWith(name) and x.len > name.len and x[name.len] == '=':
      v = x[name.len + 1 .. ^1]
      return true
  false

proc optOr(a: Args, name, dflt: string): string =
  if not a.opt(name, result): result = dflt

proc flag(a: Args, name: string): bool = name in a.list

proc parseU64(s: string, dflt: uint64): uint64 =
  try: uint64(parseBiggestUInt(s)) except ValueError: dflt

proc main(): int =
  # the RAPL helper and sockets: a closed pipe must not kill any command
  signal(SIGPIPE, SIG_IGN)
  let argv = commandLineParams()
  let args = Args(list: argv)
  if args.flag("-h") or args.flag("--help"):
    outWrite(usage)
    outFlush()
    return 0
  if args.flag("-V") or args.flag("--version"):
    outWrite("vitals " & versionString & " (vitals-nim)\n")
    outFlush()
    return 0
  # reject unknown options rather than ignoring them
  block:
    const withValue = ["--by", "--config", "--data", "--dump", "--dump-ansi", "--host", "--interval", "--listen",
      "--metrics", "--since", "--sleep-ms", "--socket", "--step", "--style", "--privacy", "--until", "--zoom", "-n",
      "--out", "--seed", "--from"]
    const flags = ["--jobs", "--json", "--wall", "--csv", "--fleet"]
    var i = 0
    while i < args.list.len:
      let x = args.list[i]
      if x.len >= 2 and x[0] == '-':
        let eq = x.find('=')
        let name = if eq >= 0: x[0 ..< eq] else: x
        var known = false
        if name in withValue:
          known = true
          if name.len == x.len: inc i   # skip its value
        if x in flags: known = true
        if not known:
          eprint("vitals: unknown option " & x & "\n\n" & usage)
          return 2
      inc i
  var cfg: Config
  try:
    cfg = load(args.optOr("--config", ""))
  except ConfigError as e:
    eprint("vitals: config: " & e.msg & "\n")
    return 2
  var v: string
  if args.opt("--data", v): cfg.dataDir = v
  if args.opt("--socket", v): cfg.socket = v
  if args.opt("--listen", v):
    # vitals-nim extension (as in vitals-c): a second daemon can use its own
    # port without touching the shared config
    cfg.listen = @[]
    for t in v.split(','):
      if t.len > 0 and t != "none": cfg.listen.add t
  if args.opt("--interval", v):
    # Zig main: parse as u32 (keep the config value on failure), clamp 1..3600
    var iv = int64(cfg.interval)
    try:
      let p = parseBiggestInt(v)
      if p >= 0 and p <= int64(high(uint32)): iv = p
    except ValueError: discard
    cfg.interval = uint32(clamp(iv, 1'i64, 3600'i64))
    cfg.tiers.raw.interval = cfg.interval
  let cmd = if argv.len > 0 and argv[0].len > 0 and argv[0][0] != '-': argv[0] else: "tui"
  var host: string
  let hasHost = args.opt("--host", host)
  var since: string
  let hasSince = args.opt("--since", since)
  try:
    case cmd
    of "tui":
      var o: TuiOpts
      var spec: string
      if args.opt("--dump", spec): o.dumpSpec = spec
      elif args.opt("--dump-ansi", spec):
        o.dumpSpec = spec
        o.dumpAnsi = true
      if o.dumpSpec.len == 0 and (isatty(0) == 0 or isatty(1) == 0):
        eprint("vitals: the TUI needs a terminal (use --dump WxH for text output)\n")
        return 2
      if args.opt("--zoom", v):
        try: o.dumpZoom = parseInt(v) except ValueError: o.dumpZoom = 0
        if o.dumpZoom < 0 or o.dumpZoom > 255: o.dumpZoom = 0   # Zig: parseInt(u8) catch 0
        if o.dumpZoom > 4:
          # Zig 783f5bc panics here ("invalid enum value"); the installed
          # vitals-zig rejects it with this message
          eprint("vitals: --zoom takes 0 to 4\n")
          return 2
      o.dumpJobs = args.flag("--jobs")
      o.styleOverride = args.optOr("--style", "")
      if args.opt("--privacy", v):
        var p = 1
        try: p = parseInt(v) except ValueError: p = 1
        if p < 0 or p > 255: p = 1   # Zig: parseInt(u8) catch 1
        o.privacy = min(2, p)
      o.fleetStart = args.flag("--fleet")
      runTui(cfg, (if hasHost: host else: ""), o)
    of "daemon":
      if not daemonMain(cfg): return 1
    of "summary":
      summary(cfg, host, hasHost, since, hasSince, args.flag("--json"))
    of "jobs":
      var by: string
      let hasBy = args.opt("--by", by)
      jobsCmd(cfg, host, hasHost, since, hasSince, by, hasBy, args.flag("--json"))
    of "export":
      var until, step, metrics: string
      let hu = args.opt("--until", until)
      let hs = args.opt("--step", step)
      let hm = args.opt("--metrics", metrics)
      exportCsv(cfg, host, hasHost, since, hasSince, until, hu, step, hs, metrics, hm, args.flag("--wall"))
    of "import-host-telemetry":
      eprint("vitals: import-host-telemetry is not implemented in vitals-nim (no xz decoder; use vitals-zig)\n")
      return 2
    of "status":
      status(cfg)
    of "fsck":
      if fsck(cfg) > 0: return 1
    of "chunk-stats":
      if not chunkStats(if argv.len > 1: argv[1] else: ""): return 1
    of "recode":
      if argv.len < 3: return 2
      return recode(argv[1], argv[2])
    of "rebuild-rollups":
      if argv.len < 3: return 2
      return rebuildRollups(cfg, argv[1], argv[2])
    of "fuzz-chunks":
      return fuzzChunks(args.optOr("--from", ""), args.optOr("--out", ""), parseU64(args.optOr("-n", ""), 10000),
                        parseU64(args.optOr("--seed", ""), 7))
    of "fuzz-wal":
      return fuzzWal(parseU64(args.optOr("-n", ""), 2000), parseU64(args.optOr("--seed", ""), 7))
    of "bench-sample":
      return benchSample(int(min(parseU64(args.optOr("-n", ""), 20), 1_000_000)),
                         int(min(parseU64(args.optOr("--sleep-ms", ""), 100), 3_600_000)))
    of "bench-jobs":
      benchJobs(cfg, int(min(parseU64(args.optOr("-n", ""), 20), 1_000_000)))
    else:
      eprint("vitals: unknown command '" & cmd & "'\n\n" & usage)
      return 2
  except ReportError as e:
    outFlush()
    if e.msg.len > 0 and e.msg != "BadArgs" and e.msg != "Connect": eprint("vitals: " & e.msg & "\n")
    return 1
  0

when isMainModule:
  quit(main())
