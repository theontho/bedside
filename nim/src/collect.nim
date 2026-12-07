## Platform collector selection. Each platform module provides:
##
##   type Shared* = object      dtS*, busyUs*: float64; pkgW*: float64 (NaN = none);
##                              gpuW*: array[8, float64] (NaN = none)   (job energy)
##   type Collector* = ref object  with a `shared*: Shared` field
##   proc newCollector*(reg: Registry): Collector
##   proc sample*(c: Collector, s: var Sample)   fill s (indexed by registry id)
##   proc info*(c: Collector, outp: var string)  host description key=value lines
##   proc close*(c: Collector)                   release OS resources
##   proc profileReport*(c: Collector, n: int): string   bench-sample phases
##   var profileEnabled*: bool

import sys
when not defined(stubCollector) and isLinux:
  import collect_linux
  export collect_linux
elif not defined(stubCollector):
  import collect_macos
  export collect_macos
else:
  # placeholder until the platform collector lands (development only)
  import series
  type
    Shared* = object
      dtS*, busyUs*, pkgW*: float64
      gpuW*: array[8, float64]
    Collector* = ref object
      shared*: Shared
  var profileEnabled*: bool
  proc newCollector*(reg: Registry): Collector = Collector()
  proc sample*(c: Collector, s: var Sample) = discard
  proc info*(c: Collector, outp: var string) = discard
  proc close*(c: Collector) = discard
  proc profileReport*(c: Collector, n: int): string = ""
