## Stand-in entry point for the TUI until src/vitals.nim exists:
## tui_driver [--host H] [--dump WxH | --dump-ansi WxH] [--zoom N] [--jobs]
##            [--style S] [--privacy N] [--fleet] [--config PATH]
import std/[os, strutils]
import ../src/[config, tui]

var o: TuiOpts
var host = ""
var cfgPath = ""
var i = 1
let n = paramCount()
proc arg(): string =
  inc i
  if i > n: quit("missing value", 2)
  paramStr(i)
while i <= n:
  let a = paramStr(i)
  case a
  of "--host": host = arg()
  of "--dump": o.dumpSpec = arg()
  of "--dump-ansi":
    o.dumpSpec = arg()
    o.dumpAnsi = true
  of "--zoom": o.dumpZoom = max(0, (try: parseInt(arg()) except ValueError: 0))
  of "--jobs": o.dumpJobs = true
  of "--style": o.styleOverride = arg()
  of "--privacy": o.privacy = min(2, (try: parseInt(arg()) except ValueError: 1))
  of "--fleet": o.fleetStart = true
  of "--config": cfgPath = arg()
  else: quit("unknown option " & a, 2)
  inc i
let cfg = load(cfgPath)
runTui(cfg, host, o)
