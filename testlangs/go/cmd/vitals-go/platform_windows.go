//go:build windows

package main

import (
	"os"
	"syscall"
	"time"
	"unsafe"
)

var (
	modMainKernel32        = syscall.NewLazyDLL("kernel32.dll")
	procMainGetConsoleMode = modMainKernel32.NewProc("GetConsoleMode")
)

func initPlatform() {}

func isatty(f *os.File) bool {
	if f == nil {
		return false
	}
	var mode uint32
	r1, _, _ := procMainGetConsoleMode.Call(f.Fd(), uintptr(unsafe.Pointer(&mode)))
	return r1 != 0
}

func cpuTime() time.Duration {
	h, err := syscall.GetCurrentProcess()
	if err != nil {
		return 0
	}
	var ct, et, kt, ut syscall.Filetime
	if syscall.GetProcessTimes(h, &ct, &et, &kt, &ut) != nil {
		return 0
	}
	k100 := (uint64(kt.HighDateTime) << 32) | uint64(kt.LowDateTime)
	u100 := (uint64(ut.HighDateTime) << 32) | uint64(ut.LowDateTime)
	return time.Duration((k100 + u100) * 100)
}
