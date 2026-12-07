## Click targets of the TUI's last frame and the footer hint line (port of
## tui.zig's Hits, Hint and hintLine).

import term

type
  Nav* = enum navUp, navDown, navPageUp, navPageDown, navHome, navEnd
    ## Scrolling that keys, the wheel, swipes and the "more" counts share.

  ActKind* = enum akKey, akHost, akNav, akProcs

  Act* = object
    ## What a click does. Every target is something on screen with a key
    ## equivalent: a key, a host (its number key or tab), or scrolling. The
    ## process list: the wheel scrolls it; a click does nothing.
    case kind*: ActKind
    of akKey: key*: char
    of akHost: host*: int
    of akNav: nav*: Nav
    of akProcs: discard

  Hit* = object
    x*, y*, w*, h*: int
    act*: Act

  Hits* = object
    ## The clickable areas of the last frame. A page taller than the window
    ## is drawn with `dy` rows scrolled away and `clipH` rows shown: areas
    ## are moved and cut to what is on screen.
    items*: seq[Hit]
    dy*: int
    clipH*: int

  Hint* = object
    ## A footer hint ("b classic"); with an action it is clickable. `join`:
    ## no " · " before it ("+/- zoom" is "+", "/", "-", " zoom").
    t*: string
    act*: Act
    hasAct*: bool
    join*: bool
    st*: Style

const maxHits = 320

proc keyAct*(k: char): Act = Act(kind: akKey, key: k)
proc hostAct*(i: int): Act = Act(kind: akHost, host: i)
proc navAct*(n: Nav): Act = Act(kind: akNav, nav: n)
proc procsAct*(): Act = Act(kind: akProcs)

proc `==`*(a, b: Act): bool =
  if a.kind != b.kind: return false
  case a.kind
  of akKey: a.key == b.key
  of akHost: a.host == b.host
  of akNav: a.nav == b.nav
  of akProcs: true

proc initHits*(): Hits = Hits(clipH: high(int))

proc clear*(h: var Hits) =
  h.items.setLen(0)
  h.dy = 0
  h.clipH = high(int)

proc add*(h: var Hits, x, y, w, hh: int, act: Act): bool {.discardable.} =
  ## Whether any of it is on screen.
  if w <= 0 or hh <= 0 or h.items.len == maxHits: return false
  let top = max(y, h.dy)
  let bot = min(y + hh, (if h.clipH > high(int) - h.dy: high(int) else: h.dy + h.clipH))
  if bot <= top: return false
  h.items.add Hit(x: x, y: top - h.dy, w: w, h: bot - top, act: act)
  true

proc at*(h: Hits, x, y: int, act: var Act): bool =
  ## The topmost area at (x, y): later areas (tags in a border) are on top
  ## of earlier ones (the box).
  var i = h.items.len
  while i > 0:
    dec i
    let t = h.items[i]
    if x >= t.x and x < t.x + t.w and y >= t.y and y < t.y + t.h:
      act = t.act
      return true
  false

proc has*(h: Hits, act: Act): bool =
  for t in h.items:
    if t.act == act: return true
  false

proc hint*(t: string, st = stDim): Hint = Hint(t: t, st: st)
proc hint*(t: string, act: Act, join = false): Hint = Hint(t: t, act: act, hasAct: true, join: join, st: stDim)
proc hintJ*(t: string): Hint = Hint(t: t, join: true, st: stDim)

proc hintLine*(s: Screen, y, w: int, segs: openArray[Hint], pin: int, hits: ptr Hits) =
  ## Hints joined by " · " on row y. Hints from `pin` on (scroll counts) are
  ## kept in view: when the line is too long they are right-aligned and the
  ## others are cut before them.
  if y >= s.h or w <= 0: return
  const sep = " · "
  var total, pinned = 0
  var any = false
  for i, sg in segs:
    if sg.t.len == 0: continue
    total += ulen(sg.t) + (if any and not sg.join: 3 else: 0)
    if i >= pin: pinned += ulen(sg.t) + 3
    any = true
  let split = total > w and pinned > 0 and pinned < w
  var x = 0
  var first = true
  # out of room: nothing more before the pinned part (no hint after a gap,
  # no "→" without its "←")
  var full = false
  for i, sg in segs:
    if sg.t.len == 0: continue
    if split and i >= pin and x < w - pinned + 3:
      # the pinned part starts at its right-aligned place
      x = w - pinned + 3
      first = true
      full = false
    if full: continue
    let lim = if split and i < pin: w - pinned else: w
    if not first and not sg.join:
      # no separator without some of the hint after it
      if x + 3 >= lim:
        full = true
        continue
      x += s.text(x, y, sep, stDim, lim - x)
    first = false
    if x >= lim:
      full = true
      continue
    let n = s.text(x, y, sg.t, sg.st, lim - x)
    if sg.hasAct and hits != nil and n == ulen(sg.t): hits[].add(x, y, n, 1, sg.act)
    x += n
    if n < ulen(sg.t): full = true
