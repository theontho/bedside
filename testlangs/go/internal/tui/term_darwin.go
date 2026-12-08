package tui

import "syscall"

const (
	ioGet      = syscall.TIOCGETA
	ioSetFlush = syscall.TIOCSETAF
)
