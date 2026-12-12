## ~/.config/vitals-nim/config.toml: a small TOML subset. Supports `[section]`,
## `key = value` with numbers, "strings", true/false and ["string", ...]
## arrays, and # comments.

import std/strutils
import sys, store
when isWindows:
  import winapi
else:
  import std/posix

type
  Host* = object
    name*, address*: string

  PlugCfg* = object
    kind*, url*: string
    channel*: uint32
    interval*: uint32

  Config* = object
    dataDir*, socket*: string
    interval*: uint32
    fsyncSeconds*: uint32
    hasPrice*: bool
    pricePerKwh*: float64
    currency*: string
    baselineWatts*, psuEfficiency*: float64
    tiers*: Tiers
    jobsRetention*: int64
    listen*: seq[string]
    hosts*: seq[Host]
    plug*: PlugCfg
    agentCoordDir*, cgroupRoot*: string
    jobs*: bool
    style*: string        ## TUI look: "classic" or "btop"
    memGraphs*: string    ## btop memory box: "merged" or "split"
    btopTheme*: string    ## btop theme name or path ("" = btop.conf)
    cacheTtl*: int64      ## TUI: how long a host switched away from keeps its state
    mouse*: bool          ## TUI: mouse reporting (clicks, wheel, swipes)
    procArgs*: string     ## [api] proc_args: "local" (Unix socket only), "all" or "none"

  ConfigError* = object of CatchableError

proc defaultConfig*(): Config =
  Config(interval: (if isMacos: 2 else: 1), fsyncSeconds: 5, currency: "$", baselineWatts: 30,
         psuEfficiency: 0.9, tiers: defaultTiers(), jobsRetention: 180 * 86400,
         plug: PlugCfg(interval: 10), jobs: true, style: "btop", memGraphs: "merged", cacheTtl: 900,
         mouse: true, procArgs: "local")

proc expand(p: string): string =
  if p.startsWith("~/"): homePath(p[2 .. ^1]) else: p

proc unquote(v: string): string =
  if v.len >= 2 and (v[0] == '"' or v[0] == '\'') and v[^1] == v[0]: v[1 .. ^2] else: v

proc stripComment(line: string): string =
  var inStr = '\0'
  for i, ch in line:
    if inStr != '\0':
      if ch == inStr: inStr = '\0'
    elif ch == '"' or ch == '\'': inStr = ch
    elif ch == '#': return line[0 ..< i]
  line

proc parseArray(v: string): seq[string] =
  let inner = v.strip(chars = {' ', '[', ']'})
  for item in inner.split(','):
    let t = unquote(item.strip(chars = {' '}))
    if t.len > 0: result.add t

proc bad(msg = "BadConfig") {.noreturn.} =
  raise newException(ConfigError, msg)

proc num(v: string): float64 =
  try: parseFloat(v) except ValueError: bad()

proc toU32(d: float64, lo, hi: uint32): uint32 =
  ## A config number as u32 in [lo, hi]: NaN is lo, huge values saturate
  ## (Zig main 8b786d5).
  if not (d >= float64(lo)): return lo
  if d >= float64(hi): return hi
  uint32(d)

proc duration(v: string): int64 =
  ## A bare number in the retention section means days. Overflow is an
  ## error; the result is clamped to 0..2^62 so `now - retention` is safe.
  var d: int64
  var bare = false
  try:
    let n = parseBiggestInt(v)
    bare = true
    if n > high(int64) div 86400 or n < low(int64) div 86400: bad()
    d = n * 86400
  except ValueError: discard
  if not bare:
    d = parseDuration(v)
    if d < 0: bad()
  clamp(d, 0'i64, saneLimit)

proc defaultSocket*(dataDir: string): string =
  when isWindows:
    defaultPipeName()
  else:
    let x = getenvOr("XDG_RUNTIME_DIR", "")
    if x.len > 0: x & "/vitals-nim.sock" else: dataDir & "/sock"

proc apply*(cfg: var Config, text: string) =
  ## Raises ConfigError.
  var section = ""
  var hosts: seq[Host]
  var lineno = 0
  for raw in text.split('\n'):
    inc lineno
    let line = stripComment(raw).strip(chars = {' ', '\t', '\r'})
    if line.len == 0: continue
    if line[0] == '[':
      section = line.strip(chars = {' ', '[', ']'})
      continue
    let eq = line.find('=')
    if eq < 0:
      eprint("vitals: config line " & $lineno & ": expected key = value\n")
      bad()
    let key = unquote(line[0 ..< eq].strip(chars = {' ', '\t'}))
    let valRaw = line[eq + 1 .. ^1].strip(chars = {' ', '\t'})
    let val = unquote(valRaw)
    if section.len == 0 or section == "power":
      case key
      of "data_dir", "dir": cfg.dataDir = expand(val)
      of "interval": cfg.interval = toU32(num(val), 1, 3600)
      of "fsync_seconds": cfg.fsyncSeconds = toU32(num(val), 1, high(uint32))
      of "price_per_kwh":
        cfg.pricePerKwh = num(val)
        cfg.hasPrice = true
      of "currency": cfg.currency = val
      of "baseline_watts": cfg.baselineWatts = num(val)
      of "psu_efficiency": cfg.psuEfficiency = num(val)
      of "agent_coord_dir": cfg.agentCoordDir = expand(val)
      of "cgroup_root": cfg.cgroupRoot = val
      of "jobs": cfg.jobs = val != "false"
      of "style": cfg.style = val
      of "mouse": cfg.mouse = val != "false"
      of "mem_graphs": cfg.memGraphs = val
      of "btop_theme": cfg.btopTheme = expand(val)
      else: discard
    elif section == "retention":
      let d = duration(val)
      case key
      of "raw": cfg.tiers.raw.retention = d
      of "1m": cfg.tiers.m1.retention = d
      of "15m": cfg.tiers.m15.retention = d
      of "jobs": cfg.jobsRetention = d
      else: discard
    elif section == "cache":
      if key == "ttl":
        let d = parseDuration(val)
        if d < 0: bad()
        cfg.cacheTtl = d
    elif section == "api":
      if key == "socket": cfg.socket = expand(val)
      elif key == "listen": cfg.listen = parseArray(valRaw)
      elif key == "proc_args": cfg.procArgs = val
    elif section == "hosts":
      hosts.add Host(name: key, address: val)
    elif section == "plug" or section == "power.plug":
      case key
      of "type": cfg.plug.kind = val
      of "url": cfg.plug.url = val
      of "channel": cfg.plug.channel = toU32(num(val), 0, high(uint32))
      of "interval": cfg.plug.interval = toU32(num(val), 1, high(uint32))
      else: discard
  if hosts.len > 0: cfg.hosts = hosts

proc load*(path: string): Config =
  ## Load from path (or the default location; a missing default file means
  ## defaults). Raises ConfigError (or IOError for an explicit missing path).
  result = defaultConfig()
  let p = if path.len > 0: path
          elif getenvOr("XDG_CONFIG_HOME", "").len > 0: getenvOr("XDG_CONFIG_HOME", "") & "/vitals-nim/config.toml"
          else: homePath(".config/vitals-nim/config.toml")
  var text: string
  if not readFileMax(p, 1 shl 20, text):
    if lastErrNotFound() and path.len == 0: text = ""
    elif lastErrNotFound(): bad("NotFound")
    else: bad("Sys")
  result.apply(text)
  if result.dataDir.len == 0:
    when isWindows:
      let la = getenvOr("LOCALAPPDATA", "")
      result.dataDir = if la.len > 0: la & "/vitals-nim" else: homePath(".local/state/vitals-nim")
    else:
      let x = getenvOr("XDG_STATE_HOME", "")
      result.dataDir = if x.len > 0: x & "/vitals-nim" else: homePath(".local/state/vitals-nim")
  if result.socket.len == 0: result.socket = defaultSocket(result.dataDir)
  if result.agentCoordDir.len == 0: result.agentCoordDir = homePath(".local/state/agent-coord")
  if result.cgroupRoot.len == 0:
    when not isWindows:
      let uid = getuid()
      result.cgroupRoot = "/sys/fs/cgroup/user.slice/user-" & $uid & ".slice/user@" & $uid & ".service"
  result.tiers.raw.interval = result.interval
