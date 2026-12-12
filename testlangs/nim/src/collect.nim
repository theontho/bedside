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
when isLinux:
  import collect_linux
  export collect_linux
elif isWindows:
  import collect_windows
  export collect_windows
else:
  import collect_macos
  export collect_macos
