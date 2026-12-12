//go:build !windows

package tui

import (
	"os"
	"syscall"
	"unsafe"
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
