## Local sampling for the TUI when no daemon runs: a thin adapter over the
## platform Collector (collect.nim). It is wired in automatically once the
## platform collector module exists; build with -d:tuiNoLocal to leave it out.

import std/[os, math]
import sys, series, procs, panelstate

const collectorFile = currentSourcePath.parentDir /
  (when defined(linux): "collect_linux.nim"
   elif defined(windows): "collect_windows.nim"
   else: "collect_macos.nim")
const haveLocal* = fileExists(collectorFile) and not defined(tuiNoLocal)

when haveLocal:
  import collect

  type LocalSrc* = ref object
    reg*: Registry
    col: Collector
    sample*: Sample
    procs*: Scanner
    procsW: PowerMean   ## CPU package power since the last process scan (energy split)

  proc newLocal*(): LocalSrc =
    ## A collector for this machine; nil when it cannot be set up.
    try:
      let reg = newRegistry()
      result = LocalSrc(reg: reg, col: newCollector(reg), procs: newScanner())
    except CatchableError:
      result = nil

  proc refreshPanels*(l: LocalSrc, pv: var PanelState, cpuW: float64) =
    if pv.wantProcs: l.procsW.add(cpuW, not cpuW.isNaN)
    pv.localRefresh(l.procs, l.procsW, l.col, l.sample, cpuW)

  proc sampleNow*(l: LocalSrc): bool =
    l.sample.reset(l.reg.count, nowS())
    try:
      l.col.sample(l.sample)
      true
    except CatchableError:
      false

  proc infoText*(l: LocalSrc): string =
    try: l.col.info(result)
    except CatchableError: discard

  proc close*(l: LocalSrc) =
    try: l.col.close()
    except CatchableError: discard
    l.procs.close()
else:
  type LocalSrc* = ref object
    reg*: Registry
    sample*: Sample
    procs*: Scanner

  proc refreshPanels*(l: LocalSrc, pv: var PanelState, cpuW: float64) = discard

  proc newLocal*(): LocalSrc = nil
  proc sampleNow*(l: LocalSrc): bool = false
  proc infoText*(l: LocalSrc): string = ""
  proc close*(l: LocalSrc) = discard
