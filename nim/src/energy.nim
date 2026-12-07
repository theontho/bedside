## Whole-machine ("wall") power from the recorded series, shared by the TUI
## cost line, `summary` and `export`. Rules, in order:
##   1. p.wall (smart plug)                    -> measured at the wall
##   2. p.sys  (macOS battery controller)      -> whole machine, DC side
##   3. measured parts, estimated wall = (parts + baseline_watts) / psu_efficiency
##      parts = p.apu, or p.cpu + p.gpu + p.ane + p.dram, or p.pkg + every gN.pw / aN.pw.

import std/strutils

type
  Method* = enum
    mPlug = "plug", mSystem = "system", mEstimate = "estimate"

  Wall* = object
    w*: float64
    meth*: Method

  Params* = object
    baselineWatts*: float64
    psuEfficiency*: float64

proc defaultParams*(): Params = Params(baselineWatts: 30, psuEfficiency: 0.9)

proc isGpuPower*(n: string): bool =
  ## gN.pw (NVIDIA) and aN.pw (discrete AMD).
  if n.len < 5 or not (n[0] == 'g' or n[0] == 'a') or n[1] notin {'0'..'9'}: return false
  n.endsWith(".pw")

proc wall*(look: proc (name: string, v: var float64): bool, names: openArray[string], p: Params,
           outp: var Wall): bool =
  ## `look(name, v)` gives the real value of a series; `names` lists the
  ## series present (to find GPU power series).
  var w: float64
  if look("p.wall", w):
    outp = Wall(w: w, meth: mPlug)
    return true
  if look("p.sys", w):
    outp = Wall(w: w, meth: mSystem)
    return true
  var parts = 0.0
  var have = false
  if look("p.apu", w):
    parts = w
    have = true
  elif look("p.cpu", w):
    parts = w
    have = true
    for n in ["p.gpu", "p.ane", "p.dram"]:
      var x: float64
      if look(n, x): parts += x
  else:
    if look("p.pkg", w):
      parts = w
      have = true
    for n in names:
      if not isGpuPower(n): continue
      var x: float64
      if look(n, x):
        parts = (if have: parts else: 0.0) + x
        have = true
  if not have: return false
  outp = Wall(w: (parts + p.baselineWatts) / max(p.psuEfficiency, 0.1), meth: mEstimate)
  true

proc inputs*(names: openArray[string]): seq[string] =
  ## The series `wall` may read, for a query.
  const fixed = ["p.wall", "p.sys", "p.apu", "p.cpu", "p.gpu", "p.ane", "p.dram", "p.pkg"]
  for n in names:
    if isGpuPower(n) or n in fixed: result.add n

proc methodText*(m: Method): string =
  case m
  of mPlug: "measured at the wall (smart plug)"
  of mSystem: "whole machine (battery controller)"
  of mEstimate: "estimated: (measured parts + baseline) / PSU efficiency"
