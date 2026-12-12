#+build windows
// Native Windows VT console raw mode, size query, and writes.
package vitals

import win "core:sys/windows"

Term :: struct {
	fd_in:        FD,
	fd_out:       FD,
	in_mode:      win.DWORD,
	out_mode:     win.DWORD,
	have_in:      bool,
	have_out:     bool,
	mouse:        bool,
	mouse_active: bool,
	active:       bool,
}

@(private = "file")
term_in_handle :: proc "contextless" (fd: FD) -> win.HANDLE {
	if fd == 0 do return win.GetStdHandle(win.STD_INPUT_HANDLE)
	return win.HANDLE(uintptr(fd))
}

@(private = "file")
term_out_handle :: proc "contextless" (fd: FD) -> win.HANDLE {
	if fd == FD_STDOUT do return win.GetStdHandle(win.STD_OUTPUT_HANDLE)
	if fd == FD_STDERR do return win.GetStdHandle(win.STD_ERROR_HANDLE)
	return win.HANDLE(uintptr(fd))
}

term_enter :: proc(t: ^Term) {
	win.SetConsoleOutputCP(.UTF8)
	hin := term_in_handle(t.fd_in)
	if hin != nil && hin != win.INVALID_HANDLE_VALUE {
		mode: win.DWORD
		if win.GetConsoleMode(hin, &mode) {
			t.in_mode = mode
			t.have_in = true
		}
	}
	hout := term_out_handle(t.fd_out)
	out_tty := false
	if hout != nil && hout != win.INVALID_HANDLE_VALUE {
		mode: win.DWORD
		if win.GetConsoleMode(hout, &mode) {
			t.out_mode = mode
			t.have_out = true
			out_tty = true
		}
	}
	term_enter_tty(t, out_tty)
}

term_enter_tty :: proc "contextless" (t: ^Term, out_tty: bool) {
	if t.have_in {
		hin := term_in_handle(t.fd_in)
		raw := (t.in_mode & ~(win.ENABLE_LINE_INPUT | win.ENABLE_ECHO_INPUT | win.ENABLE_PROCESSED_INPUT)) | win.ENABLE_VIRTUAL_TERMINAL_INPUT
		win.SetConsoleMode(hin, raw)
	}
	if t.have_out {
		hout := term_out_handle(t.fd_out)
		vt := t.out_mode | win.ENABLE_VIRTUAL_TERMINAL_PROCESSING | win.DISABLE_NEWLINE_AUTO_RETURN
		win.SetConsoleMode(hout, vt)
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
	if t.have_in {
		win.SetConsoleMode(term_in_handle(t.fd_in), t.in_mode)
	}
	if t.have_out {
		win.SetConsoleMode(term_out_handle(t.fd_out), t.out_mode)
	}
}

raw_write_all :: proc "contextless" (fd: FD, data: []u8) {
	h := term_out_handle(fd)
	if h == nil || h == win.INVALID_HANDLE_VALUE do return
	d := data
	for len(d) > 0 {
		n: win.DWORD = 0
		if !win.WriteFile(h, raw_data(d), win.DWORD(len(d)), &n, nil) do return
		if n == 0 do return
		d = d[n:]
	}
}

term_size :: proc(t: ^Term) -> (int, int) {
	h := term_out_handle(t.fd_out)
	if h != nil && h != win.INVALID_HANDLE_VALUE {
		csbi: win.CONSOLE_SCREEN_BUFFER_INFO
		if win.GetConsoleScreenBufferInfo(h, &csbi) {
			w := int(csbi.srWindow.Right - csbi.srWindow.Left + 1)
			rows := int(csbi.srWindow.Bottom - csbi.srWindow.Top + 1)
			if w > 0 && rows > 0 do return w, rows
		}
	}
	return 80, 24
}
