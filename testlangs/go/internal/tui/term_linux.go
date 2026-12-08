package tui

import "syscall"

const (
	ioGet      = syscall.TCGETS
	ioSetFlush = syscall.TCSETS + 2 // TCSETSF
)
