//go:build !windows

package main

import (
	"os"
	"os/signal"
	"syscall"
	"time"
	"unsafe"

	"vitals/internal/sys"
)

func initPlatform() {
	// a closed pipe or socket is a failed write, not a killed process
	signal.Ignore(syscall.SIGPIPE)
}

func isatty(f *os.File) bool {
	var t [256]byte        // large enough for struct termios on darwin and linux
	req := uintptr(0x5401) // TCGETS
	if sys.IsMacOS {
		req = 0x40487413 // TIOCGETA
	}
	_, _, e := syscall.Syscall(syscall.SYS_IOCTL, f.Fd(), req, uintptr(unsafe.Pointer(&t[0])))
	return e == 0
}

func cpuTime() time.Duration {
	var ru syscall.Rusage
	syscall.Getrusage(syscall.RUSAGE_SELF, &ru)
	return time.Duration(ru.Utime.Nano() + ru.Stime.Nano())
}
