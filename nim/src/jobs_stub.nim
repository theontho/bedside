## Development placeholder for jobs.nim (built with -d:stubJobs only).
import config, collect, store
type Tracker* = ref object
proc newTracker*(cfg: Config, col: Collector): Tracker = nil
proc tick*(t: Tracker, now: int64, col: Collector) = discard
proc writeJson*(t: Tracker, outp: var string, since: int64) = discard
proc series*(t: Tracker, key: string, res: var QResult): bool = false
proc appendSummaries*(dir: string, since: int64, outp: var string) = discard
proc jsonStr*(b: var string, s: string) =
  b.add '"'
  for ch in s:
    case ch
    of '"': b.add "\\\""
    of '\\': b.add "\\\\"
    of '\n': b.add "\\n"
    of '\r': b.add "\\r"
    of '\t': b.add "\\t"
    of '\0'..'\x08', '\x0b', '\x0c', '\x0e'..'\x1f':
      const hex = "0123456789abcdef"
      b.add "\\u00"
      b.add hex[ord(ch) shr 4]
      b.add hex[ord(ch) and 15]
    else: b.add ch
  b.add '"'
proc benchJobs*(cfg: Config, n: int) = discard
