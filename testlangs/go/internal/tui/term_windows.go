//go:build windows

package tui

import (
	"os"
	"syscall"
	"unsafe"
)

var (
	modTuiKernel32                   = syscall.NewLazyDLL("kernel32.dll")
	procGetConsoleMode               = modTuiKernel32.NewProc("GetConsoleMode")
	procSetConsoleMode               = modTuiKernel32.NewProc("SetConsoleMode")
	procGetConsoleScreenBufferInfo   = modTuiKernel32.NewProc("GetConsoleScreenBufferInfo")
	procGetConsoleOutputCP           = modTuiKernel32.NewProc("GetConsoleOutputCP")
	procSetConsoleOutputCP           = modTuiKernel32.NewProc("SetConsoleOutputCP")
)

const (
	enableProcessedInput      = 0x0001
	enableLineInput           = 0x0002
	enableEchoInput           = 0x0004
	enableWindowInput         = 0x0008
	enableQuickEditMode       = 0x0040
	enableExtendedFlags       = 0x0080
	enableVirtualTermInput    = 0x0200
	enableProcessedOutput     = 0x0001
	enableVirtualTermProcess  = 0x0004
	disableNewlineAutoReturn  = 0x0008
	cpUTF8                    = 65001
)

type winCoord struct {
	X, Y int16
}

type winSmallRect struct {
	Left, Top, Right, Bottom int16
}

type consoleScreenBufferInfo struct {
	Size              winCoord
	CursorPosition    winCoord
	Attributes        uint16
	Window            winSmallRect
	MaximumWindowSize winCoord
}

// Term is the raw-mode Windows VT console terminal.
type Term struct {
	in, out     *os.File
	savedIn     uint32
	savedOut    uint32
	savedCP     uint32
	hasSavedIn  bool
	hasSavedOut bool
	hasSavedCP  bool
	// Mouse: reporting wanted (on unless --no-mouse or mouse = false)
	Mouse       bool
	mouseActive bool
	active      bool
}

func getConsoleMode(h uintptr) (uint32, bool) {
	var mode uint32
	r1, _, _ := procGetConsoleMode.Call(h, uintptr(unsafe.Pointer(&mode)))
	return mode, r1 != 0
}

func setConsoleMode(h uintptr, mode uint32) bool {
	r1, _, _ := procSetConsoleMode.Call(h, uintptr(mode))
	return r1 != 0
}

func isatty(f *os.File) bool {
	if f == nil {
		return false
	}
	_, ok := getConsoleMode(f.Fd())
	return ok
}

func (t *Term) Enter() {
	if t.in != nil {
		if m, ok := getConsoleMode(t.in.Fd()); ok {
			t.savedIn = m
			t.hasSavedIn = true
		}
	}
	if t.out != nil {
		if m, ok := getConsoleMode(t.out.Fd()); ok {
			t.savedOut = m
			t.hasSavedOut = true
		}
		r1, _, _ := procGetConsoleOutputCP.Call()
		if r1 != 0 {
			t.savedCP = uint32(r1)
			t.hasSavedCP = true
			procSetConsoleOutputCP.Call(cpUTF8)
		}
	}
	t.enterTty(isatty(t.out))
}

func (t *Term) enterTty(outTty bool) {
	if t.hasSavedIn {
		m := t.savedIn
		m &^= enableLineInput | enableEchoInput | enableProcessedInput | enableQuickEditMode
		m |= enableVirtualTermInput | enableWindowInput | enableExtendedFlags
		setConsoleMode(t.in.Fd(), m)
	}
	if t.hasSavedOut {
		m := t.savedOut | enableProcessedOutput | enableVirtualTermProcess | disableNewlineAutoReturn
		setConsoleMode(t.out.Fd(), m)
	}
	b := []byte(screenOn)
	t.mouseActive = t.Mouse && outTty
	if t.mouseActive {
		b = append(b, mouseOn...)
	}
	t.active = true
	writeAll(t.out, b)
}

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
	if t.hasSavedIn {
		setConsoleMode(t.in.Fd(), t.savedIn)
	}
	if t.hasSavedOut {
		setConsoleMode(t.out.Fd(), t.savedOut)
	}
	if t.hasSavedCP {
		procSetConsoleOutputCP.Call(uintptr(t.savedCP))
	}
}

func (t *Term) Size() (int, int) {
	if t.out != nil {
		var csbi consoleScreenBufferInfo
		r1, _, _ := procGetConsoleScreenBufferInfo.Call(t.out.Fd(), uintptr(unsafe.Pointer(&csbi)))
		if r1 != 0 {
			w := int(csbi.Window.Right-csbi.Window.Left) + 1
			h := int(csbi.Window.Bottom-csbi.Window.Top) + 1
			if w > 0 && h > 0 {
				return w, h
			}
		}
	}
	return 80, 24
}
