## Series registry, samples and naming conventions (units, thresholds).

import std/[strutils, math, tables]
import sys

type
  Series* = object
    name*: string
    scale*: uint32

  Registry* = ref object
    ## Shared by the collector, the database and the daemon.
    list*: seq[Series]
    index: Table[string, int]
    generation*: uint32   ## bumped whenever a series is added

  Sample* = object
    t*: int64
    vals*: seq[int64]     ## one value per registry id (MISSING when not measured)

  Unit* = enum
    uPct, uMib, uKibps, uWatts, uCelsius, uCount, uMhz, uLoad, uRatio, uMbytes, uRpm, uNone

proc newRegistry*(): Registry = Registry()

proc count*(r: Registry): int {.inline.} = r.list.len

proc find*(r: Registry, name: string): int =
  ## id or -1
  r.index.getOrDefault(name, -1)

proc add*(r: Registry, name: string, scale: uint32): int =
  ## The id for `name`, adding it when new.
  let id = r.find(name)
  if id >= 0: return id
  r.list.add Series(name: name, scale: scale)
  r.index[name] = r.list.len - 1
  r.generation = r.generation + 1'u32
  r.list.len - 1

proc get*(r: Registry, id: int): Series {.inline.} = r.list[id]

proc reset*(s: var Sample, n: int, t: int64) =
  s.vals.setLen(n)
  for v in s.vals.mitems: v = MISSING
  s.t = t

proc set*(s: var Sample, id: int, v: int64) =
  if id < 0: return
  while id >= s.vals.len: s.vals.add MISSING
  s.vals[id] = v

proc setF*(s: var Sample, id: int, scale: uint32, v: float64) =
  ## Store a real value: stored = round(v * scale), clamped to +-2e9.
  if v.isNaN or classify(v) in {fcInf, fcNegInf}: return
  s.set(id, int64(round(clamp(v * float64(scale), -2e9, 2e9))))

proc get*(s: Sample, id: int): int64 {.inline.} =
  if id >= 0 and id < s.vals.len: s.vals[id] else: MISSING

proc unitOf*(name: string): Unit =
  ## Infer a display unit from a series name.
  let sw = proc (p: string): bool = name.startsWith(p)
  let ew = proc (p: string): bool = name.endsWith(p)
  if sw("p.") or name == "batt.w": return uWatts
  if sw("fan."): return uRpm
  if sw("t.") or ew(".temp"): return uCelsius
  if sw("n.") and (ew(".rxtot") or ew(".txtot")): return uMib
  if name == "cpu.mhz": return uMhz
  if sw("n.") or (sw("d.") and (ew(".r") or ew(".w"))): return uKibps
  if sw("d.") and ew(".u"): return uPct
  if sw("mem.") or sw("swap.used") or sw("swap.total") or sw("zram.") or name == "arc.size": return uMib
  if sw("g") and (ew(".mem") or ew(".memt")): return uMib
  if sw("g") and (ew(".pw") or ew(".pl")): return uWatts
  if sw("g") and ew(".t"): return uCelsius
  if sw("g") and (ew(".sm") or ew(".mclk")): return uMhz
  if name == "load1" or name == "load5" or name == "load15": return uLoad
  if sw("cpu") or sw("c.") or sw("psi.") or name == "arc.hit" or ew(".u") or ew(".mu") or name == "batt": return uPct
  uCount

proc unitSuffix*(u: Unit): string =
  case u
  of uPct: "%"
  of uMib: "MiB"
  of uKibps: "KiB/s"
  of uWatts: "W"
  of uCelsius: "C"
  of uMhz: "MHz"
  of uMbytes: "MB"
  of uRpm: "rpm"
  else: ""

proc defaultThreshold*(name: string, outp: var float64): bool =
  ## Default "% time at or above" threshold for summary.
  outp = 0
  if name == "cpu": outp = 90
  elif name == "t.cpu": outp = 85
  elif name.startsWith("g") and name.endsWith(".t"): outp = 80
  elif name.startsWith("g") and name.endsWith(".u"): outp = 90
  elif name.startsWith("psi.mem"): outp = 10
  elif name.startsWith("psi.io"): outp = 20
  elif name.startsWith("d.") and name.endsWith(".u"): outp = 90
  else: return false
  true
