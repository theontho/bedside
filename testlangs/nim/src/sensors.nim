## Sensor list for the sensors panel: every temperature, fan, voltage,
## current and power reading the host exposes, grouped, plus battery
## details. Read on demand (an `n` request) and throttled; a few readings
## are also stored as series by the collectors (temperatures, fans and
## battery power). A port of sensors.zig; the text format is in
## docs/PROTOCOL.md (`n` / `N`).

import std/[strutils, algorithm, math, parseutils]
import sys
when not isWindows:
  import std/posix

const groups* = ["cpu", "gpu", "soc", "memory", "drives", "battery", "fans", "board", "power", "other", "voltage",
                 "current"]

proc groupRank*(g: string): int =
  ## Group order for display; unknown groups sort last.
  for i, x in groups:
    if x == g: return i
  groups.len

type
  Entry* = object
    group*, label*, unit*: string   ## unit: C rpm V A W % mAh min cycles, or ""
    value*: float64                 ## NaN when absent (then `text` may hold a word)
    max*: float64                   ## NaN when absent: fan max, critical temperature, design capacity
    text*: string

proc zparseFloat*(s: string, v: var float64): bool =
  ## Zig std.fmt.parseFloat: the whole string is a number (inf/nan too).
  if s.len == 0: return false
  var x: float64
  if parseutils.parseFloat(s, x) != s.len: return false
  v = x
  true

proc finite(v: float64): bool {.inline.} = not v.isNaN and classify(v) notin {fcInf, fcNegInf}

proc field(outp: var string, s: string) =
  for ch in s: outp.add(if ch == '\t' or ch == '\n' or ch == '\r': ' ' else: ch)

proc fmtVal(unit: string, v: float64): string =
  if unit == "V" or unit == "A": zfmt(v, 3)
  elif unit == "W" or unit == "C": zfmt(v, 2)
  else: zfmt(v, 0)

proc writeRow*(outp: var string, group, label, unit: string, value: float64, max = NaN) =
  ## group TAB label TAB unit TAB value [TAB max]; nothing when value is absent.
  if not finite(value): return
  field(outp, group)
  outp.add '\t'
  field(outp, label)
  outp.add '\t'
  field(outp, unit)
  outp.add '\t'
  outp.add fmtVal(unit, value)
  if finite(max) and max > 0:
    outp.add '\t'
    outp.add fmtVal(unit, max)
  outp.add '\n'

proc writeText*(outp: var string, group, label, text: string) =
  ## A text value (unit empty): "battery TAB State TAB TAB charging".
  field(outp, group)
  outp.add '\t'
  field(outp, label)
  outp.add "\t\t"
  field(outp, text)
  outp.add '\n'

proc parse*(text: string, rows: var seq[Entry], maxRows: int) =
  ## Parse an `N` payload: `key=value` header lines up to an empty line,
  ## then rows.
  rows.setLen(0)
  let lines = text.split('\n')
  var li = 0
  while li < lines.len:
    inc li
    if lines[li - 1].len == 0: break
  while li < lines.len:
    let line = lines[li]
    inc li
    if rows.len == maxRows: break
    if line.len == 0: continue
    let f = line.split('\t')
    if f.len < 4: continue
    var e = Entry(group: f[0], label: f[1], unit: f[2], value: NaN, max: NaN)
    var x: float64
    if zparseFloat(f[3], x) and finite(x): e.value = x
    if e.value.isNaN: e.text = f[3]
    if f.len > 4:
      if zparseFloat(f[4], x): e.max = x
    rows.add e

# ---------------------------------------------------------------- battery

type
  Battery* = object
    ## Battery details (macOS AppleSmartBattery, Linux power_supply); NaN
    ## fields are absent.
    pct*: float64
    state*: string   ## charging, discharging, full, not charging, on AC
    cycles*, designCycles*: float64
    health*: float64 ## % of design capacity
    fullMah*, designMah*, fullWh*, designWh*: float64
    watts*: float64  ## + charging, - discharging
    volts*, amps*, temp*: float64
    minutes*: float64 ## to empty (discharging) or to full (charging)
    adapterW*: float64

proc newBattery*(): Battery =
  Battery(pct: NaN, cycles: NaN, designCycles: NaN, health: NaN, fullMah: NaN, designMah: NaN, fullWh: NaN,
          designWh: NaN, watts: NaN, volts: NaN, amps: NaN, temp: NaN, minutes: NaN, adapterW: NaN)

proc write*(b: Battery, outp: var string) =
  const g = "battery"
  writeRow(outp, g, "Charge", "%", b.pct, 100)
  if b.state.len > 0: writeText(outp, g, "State", b.state)
  writeRow(outp, g, "Health", "%", b.health, 100)
  writeRow(outp, g, "Cycles", "cycles", b.cycles, b.designCycles)
  writeRow(outp, g, "Full charge", "mAh", b.fullMah, b.designMah)
  writeRow(outp, g, "Full charge", "Wh", b.fullWh, b.designWh)
  writeRow(outp, g, "Power", "W", b.watts)
  writeRow(outp, g, "Voltage", "V", b.volts)
  writeRow(outp, g, "Current", "A", b.amps)
  writeRow(outp, g, "Temperature", "C", b.temp)
  writeRow(outp, g, (if not b.watts.isNaN and b.watts > 0: "Time to full" else: "Time left"), "min", b.minutes)
  writeRow(outp, g, "Adapter", "W", b.adapterW)

proc parseUevent*(text: string): Battery =
  ## Linux /sys/class/power_supply/<BAT>/uevent (POWER_SUPPLY_* lines).
  var b = newBattery()
  var st = ""
  var enNow, chNow, cur, pw = NaN
  for line in text.split('\n'):
    let eq = line.find('=')
    if eq < 0: continue
    if not line.startsWith("POWER_SUPPLY_"): continue
    if eq < "POWER_SUPPLY_".len: continue
    let k = line["POWER_SUPPLY_".len ..< eq]
    let v = line[eq + 1 .. ^1]
    var x = NaN
    var t: float64
    if zparseFloat(v, t): x = t
    case k
    of "STATUS": st = v
    of "CAPACITY": b.pct = x
    of "CYCLE_COUNT": b.cycles = x
    of "ENERGY_FULL": b.fullWh = x / 1e6
    of "ENERGY_FULL_DESIGN": b.designWh = x / 1e6
    of "ENERGY_NOW": enNow = x / 1e6
    of "CHARGE_FULL": b.fullMah = x / 1e3
    of "CHARGE_FULL_DESIGN": b.designMah = x / 1e3
    of "CHARGE_NOW": chNow = x / 1e3
    of "POWER_NOW": pw = x / 1e6
    of "CURRENT_NOW": cur = x / 1e6
    of "VOLTAGE_NOW": b.volts = x / 1e6
    of "TEMP": b.temp = x / 10
    else: discard
  b.state = case st
    of "Charging": "charging"
    of "Discharging": "discharging"
    of "Full": "full"
    of "Not charging": "not charging"
    else: ""
  let sign = if b.state == "discharging": -1.0 else: 1.0
  if pw.isNaN and not cur.isNaN and not b.volts.isNaN: pw = cur * b.volts
  if not pw.isNaN: b.watts = sign * abs(pw)
  if not cur.isNaN: b.amps = sign * abs(cur)
  if not b.fullWh.isNaN and not b.designWh.isNaN and b.designWh > 0: b.health = 100 * b.fullWh / b.designWh
  elif not b.fullMah.isNaN and not b.designMah.isNaN and b.designMah > 0: b.health = 100 * b.fullMah / b.designMah
  # time left from energy (or charge) and the current draw
  if not b.watts.isNaN and abs(b.watts) > 0.05:
    let w = b.watts
    if not enNow.isNaN:
      let full = if b.fullWh.isNaN: enNow else: b.fullWh
      b.minutes = 60 * (if w < 0: enNow else: max(full - enNow, 0.0)) / abs(w)
    elif not chNow.isNaN and not b.amps.isNaN and abs(b.amps) > 0.001:
      let a = b.amps
      let full = if b.fullMah.isNaN: chNow else: b.fullMah
      b.minutes = 60 * (if a < 0: chNow else: max(full - chNow, 0.0)) / 1000 / abs(a)
  if b.state.len == 0 and b.pct.isNaN: return newBattery()
  b

proc linuxBattery*(b: var Battery): bool =
  ## Linux batteries: the first power_supply of type Battery (uevent).
  when not isWindows:
    for name in listDir("/sys/class/power_supply"):
      var ok: bool
      let ty = readSmallOpt("/sys/class/power_supply/" & name & "/type", ok)
      if not ok or ty != "Battery": continue
      let fd = posix.open(cstring("/sys/class/power_supply/" & name & "/uevent"), O_RDONLY or O_CLOEXEC)
      if fd < 0: continue
      var buf = newString(2048)
      let n = preadAll(fd, buf)
      discard posix.close(fd)
      if n < 0: continue
      buf.setLen(n)
      let x = parseUevent(buf)
      if not x.pct.isNaN or x.state.len > 0:
        b = x
        return true
  false

# ---------------------------------------------------------------- Linux hwmon

proc chipGroup*(name: string): string =
  ## Group of an hwmon chip by its driver name.
  let sw = proc (p: string): bool = name.startsWith(p)
  if name in ["k10temp", "zenpower", "coretemp", "cpu_thermal"] or sw("x86_pkg"): return "cpu"
  if name in ["amdgpu", "radeon", "nouveau", "i915", "xe"]: return "gpu"
  if name in ["nvme", "drivetemp"]: return "drives"
  if name in ["spd5118", "jc42"]: return "memory"
  if sw("BAT") or name == "battery": return "battery"
  if sw("nct") or sw("it8") or sw("w83") or sw("f71") or sw("asus") or name in ["gigabyte_wmi", "dell_smm", "thinkpad"] or
     sw("applesmc"): return "board"
  "other"

proc isBoardChip*(name: string): bool = chipGroup(name) == "board"

type
  Kind* = enum
    kTemp, kFan, kIn, kCurr, kPower

const
  kindPrefix = ["temp", "fan", "in", "curr", "power"]
  kindUnit* = ["C", "rpm", "V", "A", "W"]
  kindDiv = [1000.0, 1.0, 1000.0, 1000.0, 1e6]

proc hwmonFile*(name: string, kind: var Kind, n: var uint32): bool =
  ## "temp3_input" -> (temp, 3); also power1_average.
  let us = name.find('_')
  if us < 0: return false
  let suffix = name[us + 1 .. ^1]
  if suffix != "input" and suffix != "average": return false
  for k, p in kindPrefix:
    if not name.startsWith(p): continue
    if us < p.len: continue
    let digits = name[p.len ..< us]
    if digits.len == 0: continue
    var ok = true
    for ch in digits:
      if ch notin {'0'..'9'}: ok = false
    if not ok: continue
    var v: uint64
    try: v = parseBiggestUInt(digits)
    except ValueError: continue
    if v > uint64(high(uint32)): continue
    let kd = Kind(k)
    # power: prefer *_input, *_average only when no input exists
    if suffix != "input" and kd != kPower: return false
    kind = kd
    n = uint32(v)
    return true
  false

proc plausible*(kind: Kind, v: float64): bool =
  ## A plausible reading (absent sensors report 0, -273 or huge values).
  case kind
  of kTemp: v > -40 and v < 200 and v != 0
  of kFan: v >= 0 and v < 30000
  of kIn: v > -100 and v < 1000
  of kCurr: v > -1000 and v < 1000
  of kPower: v >= 0 and v < 5000

type
  Item* = object
    fd*: cint
    when isWindows:
      path*: string
    kind*: Kind
    group*: string
    label*: string
    max*: float64        ## NaN: none
    slow*: bool          ## nvme / drivetemp: device commands, every 10 s
    board*: bool
    stored*: bool        ## read periodically by the collector (t.board, fan.N)
    value*: float64      ## NaN: none

  Hwmon* = ref object
    ## Every hwmon reading (Linux), read on demand at most every 2 s (drive
    ## sensors every 10 s).
    root*: string
    items*: seq[Item]
    scanNs*, readNs, slowNs: uint64

proc newHwmon*(): Hwmon = Hwmon(root: "/sys/class/hwmon")

proc closeAll(h: Hwmon) =
  when not isWindows:
    for it in h.items: discard posix.close(it.fd)
  h.items.setLen(0)

proc close*(h: Hwmon) = h.closeAll()

proc readSmallZ(path: string, cap: int, ok: var bool): string =
  ## Zig sys.readSmall: at most `cap` bytes, trimmed of " \t\r\n".
  ok = false
  when isWindows:
    var buf: string
    if not readFileMax(path, cap, buf): return ""
    ok = true
    buf.strip(chars = {' ', '\t', '\r', '\n'})
  else:
    let fd = posix.open(path.cstring, O_RDONLY or O_CLOEXEC)
    if fd < 0: return ""
    defer: discard posix.close(fd)
    var buf = newString(cap)
    let n = preadAll(fd, buf)
    if n < 0: return ""
    buf.setLen(n)
    ok = true
    buf.strip(chars = {' ', '\t', '\r', '\n'})

proc scanChip(h: Hwmon, hw: string) =
  var ok: bool
  let chipRaw = readSmallZ(h.root & "/" & hw & "/name", 64, ok)
  if not ok: return
  var chip = chipRaw
  let group = chipGroup(chip)
  # a drive's sensors are named after the drive (nvme0, sda)
  when not isWindows:
    if chip == "nvme":
      var lb = newString(256)
      let n = readlink(cstring(h.root & "/" & hw & "/device"), cast[cstring](addr lb[0]), lb.len)
      if n > 0:
        let t = lb[0 ..< n]
        let base = t[t.rfind('/') + 1 .. ^1]
        if base.startsWith("nvme"): chip = base[0 ..< min(base.len, 64)]
    elif chip == "drivetemp":
      let disks = listDir(h.root & "/" & hw & "/device/block")
      if disks.len > 0: chip = disks[0][0 ..< min(disks[0].len, 64)]
  let dir = h.root & "/" & hw
  var files: seq[string]
  var kd: Kind
  var kn: uint32
  for f in listDir(dir):
    if files.len == 128 or f.len >= 24 or not hwmonFile(f, kd, kn): continue
    files.add f
  files.sort(proc (a, b: string): int =
    var ka, kb: Kind
    var na, nb: uint32
    discard hwmonFile(a, ka, na)
    discard hwmonFile(b, kb, nb)
    if ka != kb: return cmp(ord(ka), ord(kb))
    if na != nb: return cmp(na, nb)
    # *_input before *_average
    let ai = a.endsWith("_input")
    let bi = b.endsWith("_input")
    if ai and not bi: -1 elif bi and not ai: 1 else: 0)
  for fi, f in files:
    var kind: Kind
    var n: uint32
    discard hwmonFile(f, kind, n)
    # power: skip *_average when *_input of the same sensor exists
    if kind == kPower and f.endsWith("_average") and fi > 0:
      var pk: Kind
      var pn: uint32
      if hwmonFile(files[fi - 1], pk, pn) and pk == kPower and pn == n: continue
    when isWindows:
      var item = Item(fd: -1, path: dir & "/" & f, kind: kind, max: NaN, value: NaN)
    else:
      let fd = posix.open(cstring(dir & "/" & f), O_RDONLY or O_CLOEXEC)
      if fd < 0: continue
      var item = Item(fd: fd, kind: kind, max: NaN, value: NaN)
    item.group =
      if kind == kFan and group != "gpu": "fans"
      elif kind == kIn: (if group == "gpu": group else: "voltage")
      elif kind == kCurr: (if group == "gpu": group else: "current")
      else: group
    item.board = group == "board" and kind == kTemp
    item.slow = group == "drives"
    item.stored = item.board or (kind == kFan and item.group == "fans")
    let pre = kindPrefix[ord(kind)]
    var lok: bool
    let lab = readSmallZ(dir & "/" & pre & $n & "_label", 64, lok)
    var text = if lok: (if lab.len > 0: chip & " " & lab else: chip) else: chip & " " & pre & $n
    if text.len > 64: text = chip   # Zig: bufPrint into 64 bytes fails
    item.label = utf8Prefix(text, 64)
    let maxName = case kind
      of kTemp: "crit"
      of kFan, kIn, kCurr: "max"
      of kPower: "cap"
    var mok: bool
    let ms = readSmallZ(dir & "/" & pre & $n & "_" & maxName, 32, mok)
    if mok:
      var m: float64
      if zparseFloat(ms, m) and m > 0: item.max = m / kindDiv[ord(kind)]
    h.items.add item

proc scan*(h: Hwmon) =
  h.closeAll()
  var names: seq[string]
  for hw in listDir(h.root):
    if names.len == 64: break
    names.add hw[0 ..< min(hw.len, 15)]
  # hwmonN in numeric order, so the list order is stable
  names.sort(proc (a, b: string): int =
    if a.len != b.len: return cmp(a.len, b.len)
    cmp(a, b))
  for hw in names: h.scanChip(hw)

var itemBuf = newString(32)   ## one reading at a time; reused

proc readItem(it: var Item) =
  when isWindows:
    var ok: bool
    let s = readSmallZ(it.path, 32, ok)
    if not ok:
      it.value = NaN
      return
    var x: float64
    if not zparseFloat(s, x):
      it.value = NaN
      return
    let v = x / kindDiv[ord(it.kind)]
    it.value = if plausible(it.kind, v): v else: NaN
  else:
    itemBuf.setLen(32)
    let n = preadOnce(it.fd, itemBuf)
    if n < 0:
      it.value = NaN
      return
    # trimmed in place (a leading blank, never seen in sysfs, takes a copy)
    var e = n
    while e > 0 and itemBuf[e - 1] in {' ', '\n'}: dec e
    itemBuf.setLen(e)
    if e > 0 and itemBuf[0] in {' ', '\n'}: itemBuf = itemBuf.strip(chars = {' ', '\n'})
    var x: float64
    if not zparseFloat(itemBuf, x):
      it.value = NaN
      return
    let v = x / kindDiv[ord(it.kind)]
    it.value = if plausible(it.kind, v): v else: NaN

proc refreshAll*(h: Hwmon, now: uint64) =
  ## Read every item for the panel (scan first if needed), at most every 2 s;
  ## drive sensors (device commands) at most every 10 s.
  if h.scanNs == 0:
    h.scan()
    h.scanNs = now
  if h.readNs != 0 and now - h.readNs < 2_000_000_000'u64: return
  h.readNs = now
  let slow = h.slowNs == 0 or now - h.slowNs >= 10_000_000_000'u64
  if slow: h.slowNs = now
  for it in h.items.mitems:
    if it.slow and not slow and not it.value.isNaN: continue
    readItem(it)

proc refreshStored*(h: Hwmon) =
  ## Read only the items kept as series (board temperatures, fans).
  for it in h.items.mitems:
    if it.stored: readItem(it)

proc valueAt*(h: Hwmon, i: int): float64 =
  if i >= 0 and i < h.items.len: h.items[i].value else: NaN

proc write*(h: Hwmon, outp: var string) =
  for it in h.items: writeRow(outp, it.group, it.label, kindUnit[ord(it.kind)], it.value, it.max)

proc boardMax*(h: Hwmon): float64 =
  ## Hottest motherboard temperature (t.board), from the last refresh.
  result = NaN
  for it in h.items:
    if it.board and not it.value.isNaN:
      result = if result.isNaN: it.value else: max(result, it.value)

# ---------------------------------------------------------------- macOS SMC keys

proc smcPowerName(key: string): string =
  case key
  of "PSTR": "System total"
  of "PDTR": "DC in"
  of "PPBR": "Battery"
  of "PDBR", "PBwo": "Display"
  else: ""

proc smcGroup*(key: string, group, what: var string): bool =
  ## Group and descriptive label prefix of an Apple Silicon SMC key. Key
  ## meanings beyond these prefixes are model-specific, so labels keep the
  ## raw key ("P-core Tp01").
  if key.len != 4: return false
  let k1 = key[1]
  case key[0]
  of 'T':
    if key[2 .. 3] == "0P" and k1 == 's':
      group = "other"
      what = "Palm rest"
      return true
    (group, what) = case k1
      of 'p': ("cpu", "P-core")
      of 'e': ("cpu", "E-core")
      of 'C': ("cpu", "CPU")
      of 'g', 'G': ("gpu", "GPU")
      of 'm': ("memory", "Memory")
      of 's', 'S': ("soc", "SoC")
      of 'B': ("battery", "Battery")
      of 'H': ("drives", "SSD")
      of 'a': ("other", "Airflow")
      of 'W': ("other", "Wi-Fi")
      else: ("other", "")
    true
  of 'P':
    group = "power"
    what = smcPowerName(key)
    true
  of 'V':
    group = "voltage"
    what = if key == "VD0R": "DC in" else: ""
    true
  of 'I':
    group = "current"
    what = if key == "ID0R": "DC in" else: ""
    true
  else: false
