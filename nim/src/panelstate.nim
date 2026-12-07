## The btop view's process and sensors boxes: request state (answers to the
## daemon's `p` / `n` requests, or the local collector), key handling.
## Requests go out only while a box is on screen and only to daemons that
## advertise them (`procs=` / `sensors=1` info keys), so older daemons never
## see an unknown request. Drawing is in btop.nim (port of panels.zig).

import std/[strutils, math]
import sys, proto, procs, sensors, tuidata

const
  maxRows* = 500
  maxSensors* = 1024
  sortKeys* = ['c', 'm', 'd', 'n', 'e']   ## hotkeys of the sort keys, in procs key order

type
  PanelState* = object
    key*: int
    scroll*: int
    hdr*: Header
    rows*: seq[Row]
    haveProcs*: bool
    ents*: seq[Entry]
    haveSensors*: bool
    pReqNs*, sReqNs*: uint64
    wantProcs*, wantSensors*: bool   ## set while drawing: the boxes are on screen
    visible*: int                    ## process rows that fit (paging, request size)

proc satSubU64(a, b: uint64): uint64 {.inline.} = (if a > b: a - b else: 0)

proc initPanelState*(): PanelState = PanelState(visible: 20)

proc reset*(p: var PanelState) =
  ## Another host: nothing of the previous one stays.
  p.rows.setLen(0)
  p.ents.setLen(0)
  p.haveProcs = false
  p.haveSensors = false
  p.pReqNs = 0
  p.sReqNs = 0
  p.scroll = 0
  p.hdr = Header()

proc onProcs*(p: var PanelState, payload: openArray[char]) =
  var t = newString(payload.len)
  for i, c in payload: t[i] = c
  parse(t, p.hdr, p.rows, maxRows)
  p.haveProcs = true

proc onSensors*(p: var PanelState, payload: openArray[char]) =
  var t = newString(payload.len)
  for i, c in payload: t[i] = c
  parse(t, p.ents, maxSensors)
  p.haveSensors = true

proc wantRows(p: PanelState): int = min(maxRows, max(40, p.scroll + p.visible + 20))

proc supportsProcs*(info: Info): bool = info.getOr("procs", "").len > 0
proc supportsSensors*(info: Info): bool = info.has("sensors")

proc hasKey*(info: Info, k: int): bool =
  for name in info.getOr("procs", "").split(','):
    if name == keyName(k) and k >= 0 and k < sortKeys.len: return true
  false

proc maybeRequest*(p: var PanelState, cn: var Conn, info: Info, intervalS: uint32) =
  ## Ask for what the visible boxes show: processes every sampling interval,
  ## at least 2 s and at least the daemon's scan interval (`interval=` in the
  ## P header: 4 s on hosts with many processes), sensors every 5 s. The
  ## first answer after a pause has no rates (window=0): ask again in 1 s.
  let now = monoNs()
  let scanS = if p.hdr.interval >= 1 and p.hdr.interval <= 60: uint64(p.hdr.interval) else: 0'u64
  let every = if p.haveProcs and p.hdr.window == 0: 1_000_000_000'u64
              else: max(max(uint64(intervalS), 2'u64), scanS) * 1_000_000_000'u64
  if p.wantProcs and supportsProcs(info) and (p.pReqNs == 0 or satSubU64(now, p.pReqNs) >= every):
    p.pReqNs = now
    let n = p.wantRows()
    var b = "\x04\x00\x00\x00p"
    b.add char(p.key)
    b.add char(n and 0xff)
    b.add char(n shr 8)
    discard cn.send(b)
  if p.wantSensors and supportsSensors(info) and (p.sReqNs == 0 or satSubU64(now, p.sReqNs) >= 5_000_000_000'u64):
    p.sReqNs = now
    discard cn.send("\x01\x00\x00\x00n")

proc onKey*(p: var PanelState, k: char, info: Info): bool =
  ## A sort key; true when handled. Keys the host does not offer do nothing
  ## (they are not shown either).
  for i, sk in sortKeys:
    if k == sk:
      if not hasKey(info, i): return false
      p.key = i
      p.scroll = 0
      p.pReqNs = 0
      return true
  false

proc maxScroll*(p: PanelState): int =
  let total = max(max(0, p.hdr.procs - p.hdr.unreadable), p.rows.len)
  max(0, min(total, maxRows) - p.visible)

proc scrollBy*(p: var PanelState, n: int) =
  ## Scroll the process list by `n` rows (negative: up).
  p.scroll = clamp(p.scroll + n, 0, p.maxScroll())
  p.pReqNs = 0

proc localRefresh*[C](p: var PanelState, sc: Scanner, pw: var PowerMean, col: C, sample: auto, cpuW: float64) =
  ## Standalone TUI: the same answers from an in-process scanner and collector.
  if p.wantProcs:
    if p.key == keyNet: sc.wantNet(monoNs())
    # every refresh on small hosts (as before); at the long period on hosts
    # with many processes, re-sorting the last scan in between when the key
    # or the scroll position changed
    let now0 = monoNs()
    let scan = sc.periodNs <= periodSmallNs or sc.windowS == 0 or sc.due(now0, 100_000_000'u64)
    if scan:
      var w = 0.0
      let has = pw.take(cpuW, not cpuW.isNaN, w)
      sc.scan(now0, w, has)
    if scan or p.pReqNs == 0:
      p.pReqNs = now0
      var b = ""
      sc.write(b, p.key, p.wantRows(), true)
      p.onProcs(b)
  let now = monoNs()
  if p.wantSensors and (p.sReqNs == 0 or satSubU64(now, p.sReqNs) >= 5_000_000_000'u64):
    p.sReqNs = now
    var b = "t=0\n\n"
    col.sensorList(b, sample)
    p.onSensors(b)
