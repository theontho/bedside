#+build linux, darwin
// Unix terminal raw mode, winsize, and signal-safe writes.
package vitals

import "core:c"
import "core:sys/posix"

Term :: struct {
	fd_in:        FD,
	fd_out:       FD,
	saved:        posix.termios,
	have:         bool,
	mouse:        bool,
	mouse_active: bool,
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

raw_write_all :: proc "contextless" (fd: FD, data: []u8) {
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
