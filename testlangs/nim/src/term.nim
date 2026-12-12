## Terminal output: a cell grid with front/back buffers; each frame writes
## only changed cells (cursor moves + SGR + UTF-8) in one write(). Buffers are
## sized on resize only, so steady-state rendering does not allocate.

import sys
when isWindows:
  import winapi
else:
  import std/[posix, termios]

type
  Color* = enum
    cDefault = 0, cRed, cGreen, cYellow, cBlue, cMagenta, cCyan, cWhite

  InkKind* = enum
    ikDefault, ikAnsi, ikX256, ikRgb

  Ink* = object
    ## The terminal default, one of the 8 ANSI colours, a 256-colour palette
    ## index or 24-bit RGB.
    kind*: InkKind
    v*: uint32

  Style* = object
    fg*, bg*: Ink
    bold*, dim*: bool

  Cell* = object
    ch*: uint32
    st*: Style

  ColorMode* = enum
    cmTruecolor, cmX256

const
  inkNone* = Ink()
  stPlain* = Style()
  stDim* = Style(dim: true)
  stBold* = Style(bold: true)
  blankCell* = Cell(ch: 32)
  maxSgr* = 48  ## longest SGR: "\e[0;1;2;38;2;255;255;255;48;2;255;255;255m"

var colorMode*: ColorMode = cmX256

proc ansi*(col: Color): Ink =
  if col == cDefault: Ink() else: Ink(kind: ikAnsi, v: uint32(ord(col)))

proc idx*(i: uint8): Ink = Ink(kind: ikX256, v: uint32(i))

proc rgb*(r, g, b: uint8): Ink =
  Ink(kind: ikRgb, v: (uint32(r) shl 16) or (uint32(g) shl 8) or uint32(b))

proc rgbHex*(v: uint32): Ink = Ink(kind: ikRgb, v: v and 0xffffff)

proc r8*(k: Ink): uint8 {.inline.} = uint8((k.v shr 16) and 0xff)
proc g8*(k: Ink): uint8 {.inline.} = uint8((k.v shr 8) and 0xff)
proc b8*(k: Ink): uint8 {.inline.} = uint8(k.v and 0xff)

proc fgc*(col: Color): Style = Style(fg: ansi(col))
proc ink*(k: Ink): Style = Style(fg: k)

proc detectColorMode*(): ColorMode =
  let ct = getenvOr("COLORTERM", "")
  if ct == "truecolor" or ct == "24bit": cmTruecolor else: cmX256

proc to256*(r, g, b: uint8): uint8 =
  ## Nearest xterm-256 index for an RGB colour (6x6x6 cube or grey ramp).
  proc q(x: uint8): int =
    if x < 48: 0
    elif x < 115: 1
    else: (int(x) - 35) div 40
  proc lvl(i: int): int = (if i == 0: 0 else: 55 + i * 40)
  let qr = q(r)
  let qg = q(g)
  let qb = q(b)
  let cube = 16 + 36 * qr + 6 * qg + qb
  let avg = (int(r) + int(g) + int(b)) div 3
  let gi = if avg > 238: 23 else: max(0, floorDiv64(int64(avg - 3), 10).int)
  let gv = 8 + gi * 10
  proc d(ar, ag, ab, br, bg, bb: int): int =
    (ar - br) * (ar - br) + (ag - bg) * (ag - bg) + (ab - bb) * (ab - bb)
  let dc = d(int(r), int(g), int(b), lvl(qr), lvl(qg), lvl(qb))
  let dg = d(int(r), int(g), int(b), gv, gv, gv)
  if dg < dc: uint8(232 + gi) else: uint8(cube)

# ---------------------------------------------------------------- UTF-8

proc seqLen(c: uint8): int {.inline.} =
  if c < 0x80: 1
  elif (c and 0xE0) == 0xC0: 2
  elif (c and 0xF0) == 0xE0: 3
  elif (c and 0xF8) == 0xF0: 4
  else: 0

proc utf8Next*(s: openArray[char], i: var int): uint32 =
  ## Decode the code point at s[i] and advance; invalid or truncated
  ## sequences give U+FFFD and advance one byte (never past the end).
  let c0 = uint8(s[i])
  let k = seqLen(c0)
  if k == 0 or k > s.len - i:
    inc i
    return 0xFFFD
  var cp: uint32 =
    case k
    of 1: uint32(c0)
    of 2: uint32(c0 and 0x1F)
    of 3: uint32(c0 and 0x0F)
    else: uint32(c0 and 0x07)
  for j in 1 ..< k:
    let b = uint8(s[i + j])
    if (b and 0xC0) != 0x80:
      inc i
      return 0xFFFD
    cp = (cp shl 6) or uint32(b and 0x3F)
  # overlong forms, surrogates and values past U+10FFFF are invalid too
  if (k == 2 and cp < 0x80) or (k == 3 and (cp < 0x800 or cp in 0xD800'u32..0xDFFF'u32)) or
     (k == 4 and (cp < 0x10000 or cp > 0x10FFFF)):
    inc i
    return 0xFFFD
  i += k
  cp

proc ulen*(s: openArray[char]): int =
  ## Code points in s (its byte length when it is not valid UTF-8).
  var i = 0
  while i < s.len:
    let k = seqLen(uint8(s[i]))
    if k == 0 or k > s.len - i: return s.len
    for j in 1 ..< k:
      if (uint8(s[i + j]) and 0xC0) != 0x80: return s.len
    i += k
    inc result

proc ucut*(s: string, n: int): string =
  ## The first n code points of s (labels cut to a column width without
  ## splitting a UTF-8 sequence; a sequence cut short at the end is dropped;
  ## an invalid lead byte counts as one).
  var k = 0
  var i = 0
  while i < s.len and k < n:
    var l = seqLen(uint8(s[i]))
    if l == 0: l = 1
    if i + l > s.len: break
    i += l
    inc k
  s[0 ..< i]

proc cutBytes*(s: string, n: int): string =
  ## The first n bytes of s (Zig's s[0..n]), backed off to a UTF-8 boundary
  ## so a multi-byte character is never split.
  if n >= s.len: return s
  if n <= 0: return ""
  var k = n
  while k > 0 and (uint8(s[k]) and 0xC0) == 0x80: dec k
  s[0 ..< k]

proc utf8Put*(o: var string, cp: uint32): bool {.discardable.} =
  ## Append cp as UTF-8; false (nothing written) for surrogates and values
  ## above U+10FFFF.
  if cp < 0x80:
    o.add char(cp)
  elif cp < 0x800:
    o.add char(0xC0 or (cp shr 6))
    o.add char(0x80 or (cp and 0x3F))
  elif cp >= 0xD800 and cp < 0xE000:
    return false
  elif cp < 0x10000:
    o.add char(0xE0 or (cp shr 12))
    o.add char(0x80 or ((cp shr 6) and 0x3F))
    o.add char(0x80 or (cp and 0x3F))
  elif cp > 0x10FFFF:
    return false
  else:
    o.add char(0xF0 or (cp shr 18))
    o.add char(0x80 or ((cp shr 12) and 0x3F))
    o.add char(0x80 or ((cp shr 6) and 0x3F))
    o.add char(0x80 or (cp and 0x3F))
  true

# ---------------------------------------------------------------- screen

type
  Screen* = ref object
    w*, h*: int
    back*, front*: seq[Cell]
    outp: string
    full*: bool
    clipped*: int  ## writes that fell outside the screen (layout tests expect 0)

proc newScreen*(): Screen = Screen(full: true)

proc resize*(s: Screen, w, h: int) =
  if w == s.w and h == s.h: return
  s.back = newSeq[Cell](w * h)
  s.front = newSeq[Cell](w * h)
  s.w = w
  s.h = h
  s.full = true

proc resizeGrid*(s: Screen, w, h: int) =
  ## A grid drawn into but never flushed (the host view's page taller than
  ## the window): no front buffer.
  if w == s.w and h == s.h: return
  s.back = newSeq[Cell](w * h)
  s.w = w
  s.h = h

proc clear*(s: Screen) =
  for c in s.back.mitems: c = blankCell

proc put*(s: Screen, x, y: int, ch: uint32, st: Style) {.inline.} =
  if x < 0 or y < 0 or x >= s.w or y >= s.h:
    inc s.clipped
    return
  s.back[y * s.w + x] = Cell(ch: ch, st: st)

proc text*(s: Screen, x, y: int, str: openArray[char], st: Style, maxw: int): int =
  ## Write text at (x, y), clipped at `maxw` cells; returns cells used.
  var i = 0
  while i < str.len:
    if result >= maxw: break
    let cp = utf8Next(str, i)
    s.put(x + result, y, cp, st)
    inc result

proc repeat*(s: Screen, x, y: int, ch: uint32, n: int, st: Style) =
  for i in 0 ..< n: s.put(x + i, y, ch, st)

proc inkSgr(t: var string, k: Ink, bg: bool) =
  case k.kind
  of ikDefault: discard
  of ikAnsi:
    if (k.v and 7) != 0:
      t.add ';'
      t.add (if bg: '4' else: '3')
      t.add char(ord('0') + int(k.v and 7))
  of ikX256:
    t.add (if bg: ";48;5;" else: ";38;5;")
    t.add $(k.v and 0xff)
  of ikRgb:
    if colorMode == cmTruecolor:
      t.add (if bg: ";48;2;" else: ";38;2;")
      t.add $k.r8
      t.add ';'
      t.add $k.g8
      t.add ';'
      t.add $k.b8
    else:
      t.add (if bg: ";48;5;" else: ";38;5;")
      t.add $to256(k.r8, k.g8, k.b8)

proc sgr*(buf: var string, st: Style) =
  buf.add "\e[0"
  if st.bold: buf.add ";1"
  if st.dim: buf.add ";2"
  inkSgr(buf, st.fg, false)
  inkSgr(buf, st.bg, true)
  buf.add 'm'

proc flush*(s: Screen, fd: cint): int =
  ## Emit changed cells and swap. Returns bytes written.
  s.outp.setLen(0)
  template o: untyped = s.outp
  if s.full: o.add "\e[0m\e[2J"
  var haveSt = false
  var curSt: Style
  var cx = -1
  var cy = -1
  for y in 0 ..< s.h:
    for x in 0 ..< s.w:
      let i = y * s.w + x
      let b = s.back[i]
      if not s.full and b == s.front[i]: continue
      if cy != y or cx != x:
        o.add "\e["
        o.addInt(y + 1)   # digits straight into the frame, no string
        o.add ';'
        o.addInt(x + 1)
        o.add 'H'
      if not haveSt or curSt != b.st:
        sgr(o, b.st)
        curSt = b.st
        haveSt = true
      if not utf8Put(o, b.ch): o.add '?'
      cx = x + 1
      cy = y
  if o.len > 0:
    o.add "\e[0m"
    discard writeAllFd(fd, o)
  for i in 0 ..< s.back.len: s.front[i] = s.back[i]
  s.full = false
  o.len

# ---------------------------------------------------------------- terminal mode

const
  mouseOn* = "\e[?1000h\e[?1002h\e[?1006h"
    ## Mouse reporting: presses and releases (1000), motion while a button is
    ## held (1002, touch drags), SGR coordinates (1006: no 223-column limit,
    ## releases say which button). Wheel and swipe arrive as buttons 64/65.
  mouseOff* = "\e[?1006l\e[?1002l\e[?1000l"
  screenOn* = "\e[?1049h\e[?25l"
  screenOff* = "\e[0m\e[?25h\e[?1049l"

type
  Term* = object
    fdIn*, fdOut*: cint
    when isWindows:
      savedIn, savedOut, savedCp: DWORD
      haveSavedIn, haveSavedOut: bool
    else:
      saved: Termios
      haveSaved: bool
    mouse*: bool        ## mouse reporting wanted (unless --no-mouse / mouse = false)
    mouseActive*: bool  ## mouse reporting is on now (leave turns it off)
    active*: bool       ## in the alternate screen with the raw mode set

proc initTerm*(): Term = Term(fdIn: 0, fdOut: 1)

proc rawWrite(fd: cint, s: static string) =
  ## Constant bytes, no allocation: usable from signal handlers.
  when isWindows:
    discard writeAllFd(fd, s)
  else:
    var off = 0
    while off < s.len:
      let r = posix.write(fd, cast[pointer](cast[uint](cstring(s)) + uint(off)), s.len - off)
      if r <= 0:
        if r < 0 and errno == EINTR: continue
        return
      off += r

proc enterTty*(t: var Term, outTty: bool) =
  ## Raw mode, alternate screen, hidden cursor and (on a terminal, when
  ## wanted) mouse reporting. Also used on SIGCONT: the saved mode stays the
  ## one from before the first enter.
  when isWindows:
    if t.haveSavedIn:
      let hi = GetStdHandle(STD_INPUT_HANDLE)
      let raw = ENABLE_VIRTUAL_TERMINAL_INPUT or ENABLE_WINDOW_INPUT or ENABLE_PROCESSED_INPUT or ENABLE_EXTENDED_FLAGS
      discard SetConsoleMode(hi, raw)
    if t.haveSavedOut:
      let ho = GetStdHandle(STD_OUTPUT_HANDLE)
      discard SetConsoleMode(ho, t.savedOut or ENABLE_PROCESSED_OUTPUT or ENABLE_VIRTUAL_TERMINAL_PROCESSING or DISABLE_NEWLINE_AUTO_RETURN)
      if t.savedCp != 0: discard SetConsoleOutputCP(CP_UTF8)
  else:
    if t.haveSaved:
      var tio = t.saved
      tio.c_lflag = tio.c_lflag and not Cflag(ICANON or ECHO)
      tio.c_cc[VMIN] = char(1)
      tio.c_cc[VTIME] = char(0)
      discard tcSetAttr(t.fdIn, TCSAFLUSH, addr tio)
  t.mouseActive = t.mouse and outTty
  t.active = true
  if t.mouseActive: rawWrite(t.fdOut, screenOn & mouseOn)
  else: rawWrite(t.fdOut, screenOn)

proc enter*(t: var Term) =
  when isWindows:
    let hi = GetStdHandle(STD_INPUT_HANDLE)
    let ho = GetStdHandle(STD_OUTPUT_HANDLE)
    var m: DWORD = 0
    if GetConsoleMode(hi, addr m) != 0:
      t.savedIn = m
      t.haveSavedIn = true
    if GetConsoleMode(ho, addr m) != 0:
      t.savedOut = m
      t.haveSavedOut = true
      let cp = GetConsoleOutputCP()
      if cp != CP_UTF8: t.savedCp = cp
    t.enterTty(t.haveSavedOut)
  else:
    if isatty(t.fdIn) != 0:
      var tio: Termios
      if tcGetAttr(t.fdIn, addr tio) == 0:
        t.saved = tio
        t.haveSaved = true
    t.enterTty(isatty(t.fdOut) != 0)

proc leave*(t: var Term) =
  ## Undo enter: mouse reporting off first (a terminal never stays in mouse
  ## mode), then the main screen, the cursor and the saved mode. Idempotent
  ## and async-signal-safe (write and tcsetattr only): also used from the
  ## signal and crash paths.
  if not t.active: return
  if t.mouseActive: rawWrite(t.fdOut, mouseOff & screenOff)
  else: rawWrite(t.fdOut, screenOff)
  t.mouseActive = false
  t.active = false
  when isWindows:
    if t.haveSavedIn: discard SetConsoleMode(GetStdHandle(STD_INPUT_HANDLE), t.savedIn)
    if t.haveSavedOut: discard SetConsoleMode(GetStdHandle(STD_OUTPUT_HANDLE), t.savedOut)
    if t.savedCp != 0: discard SetConsoleOutputCP(t.savedCp)
  else:
    if t.haveSaved: discard tcSetAttr(t.fdIn, TCSAFLUSH, addr t.saved)

proc size*(t: Term): (int, int) =
  when isWindows:
    var csbi: CONSOLE_SCREEN_BUFFER_INFO
    if GetConsoleScreenBufferInfo(GetStdHandle(STD_OUTPUT_HANDLE), addr csbi) != 0:
      let w = int(csbi.srWindow.Right - csbi.srWindow.Left + 1)
      let h = int(csbi.srWindow.Bottom - csbi.srWindow.Top + 1)
      if w > 0 and h > 0: return (w, h)
    (80, 24)
  else:
    var ws: IOctl_WinSize
    if ioctl(t.fdOut, TIOCGWINSZ, addr ws) == 0 and ws.ws_col > 0'u16 and ws.ws_row > 0'u16:
      return (int(ws.ws_col), int(ws.ws_row))
    (80, 24)
