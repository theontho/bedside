package tui

import (
	"os"
	"strconv"
	"syscall"
	"unicode/utf8"
	"unsafe"

	"vitals/internal/sys"
)

// Color is one of the 8 ANSI colours (0 = terminal default).
type Color uint8

const (
	ColDefault Color = iota
	ColRed
	ColGreen
	ColYellow
	ColBlue
	ColMagenta
	ColCyan
	ColWhite
)

// Ink kinds.
const (
	kDefault = 0
	kAnsi    = 1
	kX256    = 2
	kRGB     = 3
)

// Ink is a colour: kind<<24 | value (RGB packed 0xRRGGBB).
type Ink uint32

func (k Ink) Kind() uint32 { return uint32(k) >> 24 }
func (k Ink) V() uint32    { return uint32(k) & 0xffffff }
func (k Ink) R8() uint8    { return uint8(k.V() >> 16) }
func (k Ink) G8() uint8    { return uint8(k.V() >> 8) }
func (k Ink) B8() uint8    { return uint8(k.V()) }

func InkAnsi(c Color) Ink {
	if c == ColDefault {
		return 0
	}
	return Ink(kAnsi<<24 | uint32(c))
}
func InkIdx(i uint8) Ink { return Ink(kX256<<24 | uint32(i)) }
func InkRGB(r, g, b uint8) Ink {
	return Ink(kRGB<<24 | uint32(r)<<16 | uint32(g)<<8 | uint32(b))
}

// Style of a cell.
type Style struct {
	Fg, Bg    Ink
	Bold, Dim bool
}

var (
	plain = Style{}
	dimSt = Style{Dim: true}
	bold  = Style{Bold: true}
)

func fgc(c Color) Style { return Style{Fg: InkAnsi(c)} }
func st(k Ink) Style    { return Style{Fg: k} }

// colour modes
const (
	modeTruecolor = 0
	modeX256      = 1
)

var colorMode = modeX256

func detectColorMode() int {
	ct, ok := sys.Getenv("COLORTERM")
	if !ok {
		return modeX256
	}
	if ct == "truecolor" || ct == "24bit" {
		return modeTruecolor
	}
	return modeX256
}

// to256 is the nearest xterm-256 index (6x6x6 cube or grey ramp).
func to256(r, g, b uint8) uint8 {
	q := func(x uint8) int {
		if x < 48 {
			return 0
		}
		if x < 115 {
			return 1
		}
		return (int(x) - 35) / 40
	}
	lvl := func(i int) int {
		if i == 0 {
			return 0
		}
		return 55 + i*40
	}
	qr, qg, qb := q(r), q(g), q(b)
	cube := 16 + 36*qr + 6*qg + qb
	avg := (int(r) + int(g) + int(b)) / 3
	gi := 23
	if avg <= 238 {
		gi = max(0, floorDiv(avg-3, 10))
	}
	gv := 8 + gi*10
	d := func(ar, ag, ab, br, bg, bb int) int {
		return (ar-br)*(ar-br) + (ag-bg)*(ag-bg) + (ab-bb)*(ab-bb)
	}
	dc := d(int(r), int(g), int(b), lvl(qr), lvl(qg), lvl(qb))
	dg := d(int(r), int(g), int(b), gv, gv, gv)
	if dg < dc {
		return uint8(232 + gi)
	}
	return uint8(cube)
}

func floorDiv(a, b int) int {
	q := a / b
	if (a%b != 0) && ((a < 0) != (b < 0)) {
		q--
	}
	return q
}

// Cell is one screen cell.
type Cell struct {
	Ch rune
	St Style
}

var blank = Cell{Ch: ' '}

// Screen is a cell grid with front/back buffers.
type Screen struct {
	W, H    int
	Back    []Cell
	Front   []Cell
	out     []byte
	Full    bool
	Clipped int
}

func (s *Screen) Resize(w, h int) {
	if w == s.W && h == s.H && s.Back != nil {
		return
	}
	s.Back = make([]Cell, w*h)
	s.Front = make([]Cell, w*h)
	s.W, s.H = w, h
	s.Full = true
}

func (s *Screen) Clear() {
	for i := range s.Back {
		s.Back[i] = blank
	}
}

func (s *Screen) Put(x, y int, ch rune, sty Style) {
	if x < 0 || y < 0 || x >= s.W || y >= s.H {
		s.Clipped++
		return
	}
	s.Back[y*s.W+x] = Cell{ch, sty}
}

// Text writes str at (x, y) clipped at maxw cells; returns cells used.
func (s *Screen) Text(x, y int, str string, sty Style, maxw int) int {
	n := 0
	for _, cp := range str {
		if n >= maxw {
			break
		}
		s.Put(x+n, y, cp, sty)
		n++
	}
	return n
}

func (s *Screen) Repeat(x, y int, ch rune, n int, sty Style) {
	for i := 0; i < n; i++ {
		s.Put(x+i, y, ch, sty)
	}
}

func inkSgr(t []byte, ink Ink, bg bool) []byte {
	switch ink.Kind() {
	case kAnsi:
		fgs := [...]string{"", ";31", ";32", ";33", ";34", ";35", ";36", ";37"}
		bgs := [...]string{"", ";41", ";42", ";43", ";44", ";45", ";46", ";47"}
		if bg {
			return append(t, bgs[ink.V()&7]...)
		}
		return append(t, fgs[ink.V()&7]...)
	case kX256:
		t = append(t, ';')
		if bg {
			t = append(t, "48;5;"...)
		} else {
			t = append(t, "38;5;"...)
		}
		return strconv.AppendUint(t, uint64(ink.V()&0xff), 10)
	case kRGB:
		t = append(t, ';')
		if bg {
			t = append(t, "48"...)
		} else {
			t = append(t, "38"...)
		}
		if colorMode == modeTruecolor {
			t = append(t, ";2;"...)
			t = strconv.AppendUint(t, uint64(ink.R8()), 10)
			t = append(t, ';')
			t = strconv.AppendUint(t, uint64(ink.G8()), 10)
			t = append(t, ';')
			return strconv.AppendUint(t, uint64(ink.B8()), 10)
		}
		t = append(t, ";5;"...)
		return strconv.AppendUint(t, uint64(to256(ink.R8(), ink.G8(), ink.B8())), 10)
	}
	return t
}

// sgr appends the SGR sequence for a style.
func sgr(t []byte, sty Style) []byte {
	t = append(t, "\x1b[0"...)
	if sty.Bold {
		t = append(t, ";1"...)
	}
	if sty.Dim {
		t = append(t, ";2"...)
	}
	t = inkSgr(t, sty.Fg, false)
	t = inkSgr(t, sty.Bg, true)
	return append(t, 'm')
}

func appendRune(o []byte, ch rune) []byte {
	if ch < 0 || ch > utf8.MaxRune || (ch >= 0xD800 && ch <= 0xDFFF) {
		return append(o, '?')
	}
	return utf8.AppendRune(o, ch)
}

// Render returns the bytes that bring the terminal from Front to Back and
// swaps (Zig Screen.flush without the write).
func (s *Screen) Render() []byte {
	o := s.out[:0]
	if s.Full {
		o = append(o, "\x1b[0m\x1b[2J"...)
	}
	var cur Style
	haveCur := false
	cx, cy := -1, -1
	for y := 0; y < s.H; y++ {
		for x := 0; x < s.W; x++ {
			i := y*s.W + x
			b := s.Back[i]
			if !s.Full && b == s.Front[i] {
				continue
			}
			if cy != y || cx != x {
				o = append(o, "\x1b["...)
				o = strconv.AppendInt(o, int64(y+1), 10)
				o = append(o, ';')
				o = strconv.AppendInt(o, int64(x+1), 10)
				o = append(o, 'H')
			}
			if !haveCur || cur != b.St {
				o = sgr(o, b.St)
				cur = b.St
				haveCur = true
			}
			o = appendRune(o, b.Ch)
			cx = x + 1
			cy = y
		}
	}
	if len(o) > 0 {
		o = append(o, "\x1b[0m"...)
	}
	s.out = o
	copy(s.Front, s.Back)
	s.Full = false
	return o
}

// Flush writes the changes to f and returns the bytes written.
func (s *Screen) Flush(f *os.File) int {
	o := s.Render()
	if len(o) > 0 {
		writeAll(f, o)
	}
	return len(o)
}

func writeAll(f *os.File, b []byte) {
	for len(b) > 0 {
		n, err := f.Write(b)
		if err != nil {
			if err == syscall.EINTR || err == syscall.EAGAIN {
				continue
			}
			return
		}
		b = b[n:]
	}
}

// ---------------------------------------------------------------- terminal

// Mouse reporting: button presses and releases (1000), motion while a
// button is held (1002, touch drags), SGR coordinates (1006: no 223-column
// limit, releases say which button). Wheel and swipe arrive as buttons 64/65.
const (
	mouseOn   = "\x1b[?1000h\x1b[?1002h\x1b[?1006h"
	mouseOff  = "\x1b[?1006l\x1b[?1002l\x1b[?1000l"
	screenOn  = "\x1b[?1049h\x1b[?25l"
	screenOff = "\x1b[0m\x1b[?25h\x1b[?1049l"
)

// Term is the raw-mode terminal.
type Term struct {
	in, out *os.File
	saved   *syscall.Termios // the mode before Enter (restored by Leave)
	// Mouse: reporting wanted (on unless --no-mouse or mouse = false)
	Mouse       bool
	mouseActive bool
	active      bool // in the alternate screen with the raw mode set
}

func ioctl(fd uintptr, req uintptr, arg unsafe.Pointer) bool {
	_, _, e := syscall.Syscall(syscall.SYS_IOCTL, fd, req, uintptr(arg))
	return e == 0
}

func isatty(f *os.File) bool {
	var t syscall.Termios
	return ioctl(f.Fd(), ioGet, unsafe.Pointer(&t))
}

func (t *Term) Enter() {
	var tio syscall.Termios
	if ioctl(t.in.Fd(), ioGet, unsafe.Pointer(&tio)) {
		saved := tio
		t.saved = &saved
	}
	t.enterTty(isatty(t.out))
}

// enterTty sets raw mode, the alternate screen, a hidden cursor and (on a
// terminal, when wanted) mouse reporting. Also used on SIGCONT: the saved
// mode stays the one from before the first Enter.
func (t *Term) enterTty(outTty bool) {
	if t.saved != nil {
		tio := *t.saved
		tio.Lflag &^= syscall.ICANON | syscall.ECHO
		tio.Cc[syscall.VMIN] = 1
		tio.Cc[syscall.VTIME] = 0
		ioctl(t.in.Fd(), ioSetFlush, unsafe.Pointer(&tio))
	}
	b := []byte(screenOn)
	t.mouseActive = t.Mouse && outTty
	if t.mouseActive {
		b = append(b, mouseOn...)
	}
	t.active = true
	writeAll(t.out, b)
}

// Leave undoes Enter: mouse reporting off first (so a terminal never stays
// in mouse mode), then the main screen, the cursor and the saved mode. A
// second call writes nothing.
func (t *Term) Leave() {
	if !t.active {
		return
	}
	var b []byte
	if t.mouseActive {
		b = append(b, mouseOff...)
	}
	b = append(b, screenOff...)
	writeAll(t.out, b)
	t.mouseActive, t.active = false, false
	if t.saved != nil {
		ioctl(t.in.Fd(), ioSetFlush, unsafe.Pointer(t.saved))
	}
}

type winsize struct{ Row, Col, X, Y uint16 }

func (t *Term) Size() (int, int) {
	var ws winsize
	if ioctl(t.out.Fd(), syscall.TIOCGWINSZ, unsafe.Pointer(&ws)) && ws.Col > 0 && ws.Row > 0 {
		return int(ws.Col), int(ws.Row)
	}
	return 80, 24
}

// resizeGrid sizes a grid that is drawn into but never flushed (the host
// view's page taller than the window).
func (s *Screen) resizeGrid(w, h int) {
	if w == s.W && h == s.H && s.Back != nil {
		return
	}
	s.Back = make([]Cell, w*h)
	s.W, s.H = w, h
}
