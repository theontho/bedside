## Terminal input: keys, CSI/SS3 sequences and mouse reports (SGR and
## legacy X10), one at a time (port of tui.zig's parseKey and Mouse).

const
  keyPendMax* = 32         ## an escape sequence cut by a read is kept up to this long
  readMax* = 1024          ## bytes per read of the terminal (a wheel burst is ~16 each)
  wheelLines* = 3          ## lines a wheel step (or a phone swipe's step) scrolls the host view
  escJoinNs* = 50_000_000'u64  ## a lone ESC and the read after it are one sequence within this time

type
  MouseEv* = enum mePress, meRelease, meDrag, meMove, meWheelUp, meWheelDown, meOther

  Mouse* = object
    ## A mouse report. Coordinates are 0-based cells; wheel events (and the
    ## swipes of phone terminals, which arrive as wheel events) have no release.
    ev*: MouseEv
    button*: int   ## 0 left, 1 middle, 2 right (press, release, drag)
    x*, y*: int

  KeyKind* = enum
    kByte        ## a plain byte
    kCsi         ## ESC [ params final
    kSs3         ## ESC O final (F1-F4, application-mode arrows); final 0 with modifiers
    kMouse       ## a mouse report
    kIgnored     ## alt+key, a lone ESC, a malformed sequence: skipped
    kIncomplete  ## ESC [ or ESC O whose end is not in this read

  TermKey* = object
    kind*: KeyKind
    b*: char
    params*: string
    final*: char
    mouse*: Mouse

proc decode*(cb: uint32, x1, y1: int, released: bool): Mouse =
  ## From the button byte (`cb`, already minus 32 in legacy reports),
  ## 1-based coordinates and, for SGR, whether the final was 'm'.
  let x = max(0, x1 - 1)
  let y = max(0, y1 - 1)
  let btn = int(cb and 3)
  if (cb and 64) != 0 and (cb and 128) == 0:
    let ev = case btn
      of 0: meWheelUp
      of 1: meWheelDown
      else: meOther   # horizontal wheel
    return Mouse(ev: ev, x: x, y: y)
  if (cb and 128) != 0: return Mouse(ev: meOther, x: x, y: y)   # buttons 8-11
  if (cb and 32) != 0: return Mouse(ev: (if btn == 3: meMove else: meDrag), button: btn, x: x, y: y)
  if released: return Mouse(ev: meRelease, button: btn, x: x, y: y)
  # legacy reports say "released" with button 3, not which one
  if btn == 3: return Mouse(ev: meRelease, button: 0, x: x, y: y)
  Mouse(ev: mePress, button: btn, x: x, y: y)

proc parseU32(s: openArray[char], v: var uint32): bool =
  ## Zig's std.fmt.parseInt(u32, s, 10): an optional '+', digits, and
  ## underscores between digits.
  var i = 0
  if s.len > 0 and s[0] == '+': i = 1
  if i >= s.len or s[i] == '_' or s[^1] == '_': return false
  var x: uint64 = 0
  while i < s.len:
    let c = s[i]
    inc i
    if c == '_': continue
    if c notin {'0'..'9'}: return false
    x = x * 10 + uint64(ord(c) - ord('0'))
    if x > uint64(high(uint32)): return false
  v = uint32(x)
  true

proc parseSgrMouse(params: openArray[char], final: char, m: var Mouse): bool =
  ## "<b;x;y" with final M (press, drag, wheel) or m (release).
  if params.len < 2 or params[0] != '<': return false
  var v: array[3, uint32]
  var start = 1
  var k = 0
  for i in 1 .. params.len:
    if i == params.len or params[i] == ';':
      if k == 3: return false
      if not parseU32(params.toOpenArray(start, i - 1), v[k]): return false
      inc k
      start = i + 1
  if k != 3: return false
  m = decode(v[0], int(v[1]), int(v[2]), final == 'm')
  true

proc parseKey*(b: openArray[char], n: var int): TermKey =
  ## The next key in `b` (non-empty) and its length in bytes. Complete CSI
  ## and SS3 sequences are one key, so F2 (ESC O Q) is not ESC, O, Q; mouse
  ## reports are one key, so their coordinates are never read as keys.
  if b[0] != '\e':
    n = 1
    return TermKey(kind: kByte, b: b[0])
  if b.len == 1:
    n = 1
    return TermKey(kind: kIgnored)
  case b[1]
  of '[':
    # legacy (X10) mouse: ESC [ M and three bytes, each value + 32
    if b.len >= 3 and b[2] == 'M':
      if b.len < 6:
        n = b.len
        return TermKey(kind: kIncomplete)
      n = 6
      if ord(b[3]) < 32 or ord(b[4]) <= 32 or ord(b[5]) <= 32: return TermKey(kind: kIgnored)
      return TermKey(kind: kMouse, mouse: decode(uint32(ord(b[3]) - 32), ord(b[4]) - 32, ord(b[5]) - 32, false))
    var i = 2
    while i < b.len and ord(b[i]) in 0x30..0x3f: inc i   # parameters
    let pend = i
    while i < b.len and ord(b[i]) in 0x20..0x2f: inc i   # intermediates
    if i == b.len:
      n = b.len
      return TermKey(kind: kIncomplete)
    if ord(b[i]) in 0x40..0x7e:
      n = i + 1
      if pend > 2 and b[2] == '<' and b[i] in {'M', 'm'}:
        # a malformed report is dropped whole, never typed
        var m: Mouse
        if parseSgrMouse(b.toOpenArray(2, pend - 1), b[i], m): return TermKey(kind: kMouse, mouse: m)
        return TermKey(kind: kIgnored)
      var p = newString(pend - 2)
      for j in 2 ..< pend: p[j - 2] = b[j]
      return TermKey(kind: kCsi, params: p, final: b[i])
    n = i   # broken: drop what was read
    TermKey(kind: kIgnored)
  of 'O':
    var i = 2
    while i < b.len and (b[i] in {'0'..'9'} or b[i] == ';'): inc i   # modifiers
    if i == b.len:
      n = b.len
      return TermKey(kind: kIncomplete)
    if ord(b[i]) in 0x40..0x7e:
      n = i + 1
      return TermKey(kind: kSs3, final: (if i == 2: b[i] else: '\0'))
    n = i
    TermKey(kind: kIgnored)
  of '\e':
    # ESC ESC [ C (alt+arrow): the second ESC starts the sequence
    n = 1
    TermKey(kind: kIgnored)
  else:
    n = 2   # alt+key
    TermKey(kind: kIgnored)
