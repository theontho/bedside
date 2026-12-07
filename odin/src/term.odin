// Terminal screen: a back buffer drawn each frame, diffed against the front
// buffer so only changed cells are written; raw mode and the alternate screen.
package vitals

import "core:c"
import "core:strings"
import "core:sys/posix"
import "core:unicode/utf8"

Color :: enum u8 {
	Default = 0,
	Red,
	Green,
	Yellow,
	Blue,
	Magenta,
	Cyan,
	White,
}

Ink_Kind :: enum u8 {
	Default,
	Ansi,
	X256,
	Rgb,
}

Ink :: struct {
	v:    u32,
	kind: Ink_Kind,
}

ink_ansi :: proc(col: Color) -> Ink {
	return col == .Default ? Ink{} : Ink{kind = .Ansi, v = u32(col)}
}
ink_rgb :: proc(r, g, b: u8) -> Ink {
	return Ink{kind = .Rgb, v = u32(r) << 16 | u32(g) << 8 | u32(b)}
}
ink_hex :: proc(v: u32) -> Ink {
	return Ink{kind = .Rgb, v = v & 0xffffff}
}
ink_r :: proc(k: Ink) -> u8 {return u8(k.v >> 16)}
ink_g :: proc(k: Ink) -> u8 {return u8(k.v >> 8)}
ink_b :: proc(k: Ink) -> u8 {return u8(k.v)}

Style :: struct {
	fg:   Ink,
	bg:   Ink,
	bold: bool,
	dim:  bool,
}

ST_PLAIN :: Style{}
ST_DIM :: Style{dim = true}
ST_BOLD :: Style{bold = true}

st_fgc :: proc(col: Color) -> Style {return Style{fg = ink_ansi(col)}}
st_ink :: proc(k: Ink) -> Style {return Style{fg = k}}

Color_Mode :: enum {
	Truecolor,
	X256,
}
term_color_mode: Color_Mode = .X256

term_detect_color_mode :: proc() -> Color_Mode {
	ct, ok := getenv("COLORTERM")
	if !ok do return .X256
	if ct == "truecolor" || ct == "24bit" do return .Truecolor
	return .X256
}

// Nearest xterm-256 colour: the 6x6x6 cube or the grey ramp.
term_to256 :: proc(r, g, b: u8) -> u8 {
	q :: proc(x: u8) -> i32 {
		if x < 48 do return 0
		if x < 115 do return 1
		return (i32(x) - 35) / 40
	}
	lvl :: proc(i: i32) -> i32 {return i == 0 ? 0 : 55 + i * 40}
	d :: proc(ar, ag, ab, br, bg, bb: i32) -> i32 {
		return (ar - br) * (ar - br) + (ag - bg) * (ag - bg) + (ab - bb) * (ab - bb)
	}
	qr, qg, qb := q(r), q(g), q(b)
	cube := 16 + 36 * qr + 6 * qg + qb
	avg := (i32(r) + i32(g) + i32(b)) / 3
	gi: i32 = avg > 238 ? 23 : max(0, floor_div(avg - 3, 10))
	gv := 8 + gi * 10
	dc := d(i32(r), i32(g), i32(b), lvl(qr), lvl(qg), lvl(qb))
	dg := d(i32(r), i32(g), i32(b), gv, gv, gv)
	return dg < dc ? u8(232 + gi) : u8(cube)
}

@(private = "file")
floor_div :: proc(a, b: i32) -> i32 {
	q := a / b
	if (a % b != 0) && ((a < 0) != (b < 0)) do q -= 1
	return q
}

Cell :: struct {
	ch: rune,
	st: Style,
}

Screen :: struct {
	w, h:    int,
	back:    []Cell,
	front:   []Cell,
	out:     [dynamic]u8,
	full:    bool,
	clipped: int,
}

scr_resize :: proc(s: ^Screen, w, h: int) {
	if w == s.w && h == s.h && s.back != nil do return
	delete(s.back)
	delete(s.front)
	s.back = make([]Cell, w * h)
	s.front = make([]Cell, w * h)
	s.w = w
	s.h = h
	s.full = true
	scr_clear(s)
}

// A grid that is drawn into but never flushed (the host view's page taller
// than the window): no front buffer, no output buffer.
scr_resize_grid :: proc(s: ^Screen, w, h: int) {
	if w == s.w && h == s.h && s.back != nil do return
	delete(s.back)
	s.back = make([]Cell, w * h)
	s.w = w
	s.h = h
}

scr_destroy :: proc(s: ^Screen) {
	delete(s.back)
	delete(s.front)
	delete(s.out)
}

scr_clear :: proc(s: ^Screen) {
	for &c in s.back do c = Cell{' ', {}}
}

scr_put :: proc(s: ^Screen, x, y: int, ch: rune, st: Style) {
	if x < 0 || y < 0 || x >= s.w || y >= s.h {
		s.clipped += 1
		return
	}
	s.back[y * s.w + x] = Cell{ch, st}
}

// Text at (x, y), at most maxw cells; returns the cells written.
scr_text :: proc(s: ^Screen, x, y: int, str: string, st: Style, maxw: int) -> int {
	n := 0
	for cp in str {
		if n >= maxw do break
		scr_put(s, x + n, y, cp, st)
		n += 1
	}
	return n
}

scr_repeat :: proc(s: ^Screen, x, y: int, ch: rune, n: int, st: Style) {
	for i in 0 ..< n do scr_put(s, x + i, y, ch, st)
}

@(private = "file")
ink_sgr :: proc(b: ^strings.Builder, ink: Ink, bg: bool) {
	switch ink.kind {
	case .Default:
	case .Ansi:
		strings.write_string(b, bg ? ";4" : ";3")
		strings.write_byte(b, '0' + u8(ink.v & 7))
	case .X256:
		strings.write_string(b, bg ? ";48;5;" : ";38;5;")
		strings.write_uint(b, uint(ink.v & 0xff))
	case .Rgb:
		if term_color_mode == .Truecolor {
			strings.write_string(b, bg ? ";48;2;" : ";38;2;")
			strings.write_uint(b, uint(ink_r(ink)))
			strings.write_byte(b, ';')
			strings.write_uint(b, uint(ink_g(ink)))
			strings.write_byte(b, ';')
			strings.write_uint(b, uint(ink_b(ink)))
		} else {
			strings.write_string(b, bg ? ";48;5;" : ";38;5;")
			strings.write_uint(b, uint(term_to256(ink_r(ink), ink_g(ink), ink_b(ink))))
		}
	}
}

term_sgr :: proc(b: ^strings.Builder, st: Style) {
	strings.write_string(b, "\x1b[0")
	if st.bold do strings.write_string(b, ";1")
	if st.dim do strings.write_string(b, ";2")
	ink_sgr(b, st.fg, false)
	ink_sgr(b, st.bg, true)
	strings.write_byte(b, 'm')
}

// Write the changed cells (all of them after a resize); returns bytes written.
scr_flush :: proc(s: ^Screen, fd: posix.FD) -> int {
	clear(&s.out)
	b := strings.Builder{buf = s.out}
	if s.full do strings.write_string(&b, "\x1b[0m\x1b[2J")
	have_st := false
	cur_st: Style
	cx, cy := -1, -1
	for y in 0 ..< s.h {
		for x in 0 ..< s.w {
			i := y * s.w + x
			bc := s.back[i]
			if !s.full && bc == s.front[i] do continue
			if cy != y || cx != x {
				strings.write_string(&b, "\x1b[")
				strings.write_int(&b, y + 1)
				strings.write_byte(&b, ';')
				strings.write_int(&b, x + 1)
				strings.write_byte(&b, 'H')
			}
			if !have_st || cur_st != bc.st {
				term_sgr(&b, bc.st)
				cur_st = bc.st
				have_st = true
			}
			enc, n := utf8.encode_rune(bc.ch)
			strings.write_bytes(&b, enc[:n])
			cx = x + 1
			cy = y
		}
	}
	p := len(b.buf)
	if p > 0 {
		strings.write_string(&b, "\x1b[0m")
		p = len(b.buf)
		write_all(fd, b.buf[:])
	}
	s.out = b.buf
	copy(s.front, s.back)
	s.full = false
	return p
}

// Mouse reporting: button presses and releases (1000), motion while a button
// is held (1002, touch drags), SGR coordinates (1006: no 223-column limit,
// releases say which button). Wheel and swipe arrive as buttons 64/65.
MOUSE_ON :: "\x1b[?1000h\x1b[?1002h\x1b[?1006h"
MOUSE_OFF :: "\x1b[?1006l\x1b[?1002l\x1b[?1000l"
SCREEN_ON :: "\x1b[?1049h\x1b[?25l"
SCREEN_OFF :: "\x1b[0m\x1b[?25h\x1b[?1049l"

Term :: struct {
	fd_in:        posix.FD,
	fd_out:       posix.FD,
	// the terminal's mode before enter (restored by leave)
	saved:        posix.termios,
	have:         bool,
	// mouse reporting wanted (the TUI: on unless --no-mouse or mouse = false)
	mouse:        bool,
	// mouse reporting is on now (leave turns it off)
	mouse_active: bool,
	// in the alternate screen with the raw mode set
	active:       bool,
}

term_enter :: proc(t: ^Term) {
	if posix.isatty(t.fd_in) {
		tio: posix.termios
		if posix.tcgetattr(t.fd_in, &tio) == .OK {
			t.saved = tio
			t.have = true
		}
	}
	term_enter_tty(t, bool(posix.isatty(t.fd_out)))
}

// Raw mode, alternate screen, hidden cursor and (on a terminal, when wanted)
// mouse reporting. Also used on SIGCONT: the saved mode stays the one from
// before the first enter.
term_enter_tty :: proc "contextless" (t: ^Term, out_tty: bool) {
	if t.have {
		tio := t.saved
		tio.c_lflag -= {.ICANON, .ECHO}
		tio.c_cc[.VMIN] = 1
		tio.c_cc[.VTIME] = 0
		posix.tcsetattr(t.fd_in, .TCSAFLUSH, &tio)
	}
	b: [64]u8
	n := copy(b[:], SCREEN_ON)
	t.mouse_active = t.mouse && out_tty
	if t.mouse_active do n += copy(b[n:], MOUSE_ON)
	t.active = true
	raw_write_all(t.fd_out, b[:n])
}

// Undo enter: mouse reporting off first (so a terminal never stays in mouse
// mode), then the main screen, the cursor and the saved mode.
// Async-signal-safe (write and tcsetattr only): also used from the signal
// and panic paths.
term_leave :: proc "contextless" (t: ^Term) {
	if !t.active do return
	b: [64]u8
	n := 0
	if t.mouse_active do n = copy(b[:], MOUSE_OFF)
	n += copy(b[n:], SCREEN_OFF)
	raw_write_all(t.fd_out, b[:n])
	t.mouse_active = false
	t.active = false
	if t.have do posix.tcsetattr(t.fd_in, .TCSAFLUSH, &t.saved)
}

// write(2) until done or an error; no allocation, signal-safe.
raw_write_all :: proc "contextless" (fd: posix.FD, data: []u8) {
	d := data
	for len(d) > 0 {
		n := posix.write(fd, raw_data(d), c.size_t(len(d)))
		if n < 0 {
			if posix.errno() == .EINTR do continue
			return
		}
		if n == 0 do return
		d = d[n:]
	}
}

@(private = "file")
Winsize :: struct {
	row, col, xpixel, ypixel: u16,
}

foreign import libc_term "system:c"
@(private = "file", default_calling_convention = "c")
foreign libc_term {
	ioctl :: proc(fd: c.int, req: c.ulong, #c_vararg args: ..any) -> c.int ---
}

@(private = "file")
TIOCGWINSZ :: c.ulong(0x40087468) when ODIN_OS == .Darwin else c.ulong(0x5413)

term_size :: proc(t: ^Term) -> (int, int) {
	ws: Winsize
	if ioctl(c.int(t.fd_out), TIOCGWINSZ, &ws) == 0 && ws.col > 0 && ws.row > 0 {
		return int(ws.col), int(ws.row)
	}
	return 80, 24
}
