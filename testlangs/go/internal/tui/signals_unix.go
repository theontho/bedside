//go:build !windows

package tui

import (
	"os"
	"os/signal"
	"syscall"

	"vitals/internal/sys"
)

func (a *App) setupSignals() (sigCh, tstp chan os.Signal, cleanup func()) {
	sigCh = make(chan os.Signal, 8)
	signal.Notify(sigCh, syscall.SIGWINCH, syscall.SIGTERM, syscall.SIGINT, syscall.SIGHUP, syscall.SIGQUIT, syscall.SIGCONT)
	// ^Z: give the terminal back (mouse reporting off, main screen, the
	// saved mode), stop as the default action would, and take it again on
	// fg. When the stop is discarded (an orphaned process group) the
	// terminal is taken back at once.
	tstp = make(chan os.Signal, 1)
	signal.Notify(tstp, syscall.SIGTSTP)
	// a crash signal sent from outside: restore the terminal, then die of
	// the same signal (faults in Go code are panics: the deferred Leave
	// restores it on the way out)
	crash := make(chan os.Signal, 1)
	crashSigs := []os.Signal{syscall.SIGSEGV, syscall.SIGBUS, syscall.SIGILL, syscall.SIGFPE, syscall.SIGABRT}
	signal.Notify(crash, crashSigs...)
	go func() {
		sg, ok := <-crash
		if !ok {
			return
		}
		a.t.Leave()
		signal.Reset(sg)
		_ = syscall.Kill(os.Getpid(), sg.(syscall.Signal))
	}()
	return sigCh, tstp, func() {
		signal.Stop(crash)
		signal.Stop(tstp)
		signal.Stop(sigCh)
	}
}

func (a *App) onSignal(sg os.Signal) {
	switch sg {
	case syscall.SIGWINCH:
	case syscall.SIGCONT:
		a.retake()
	default: // TERM, INT, HUP, QUIT
		a.quit = true
	}
}

// suspend is ^Z: the terminal back, stop, and take it again after fg.
func (a *App) suspend(tstp chan os.Signal) {
	a.t.Leave()
	signal.Reset(syscall.SIGTSTP)
	_ = syscall.Kill(os.Getpid(), syscall.SIGTSTP) // stops here until fg
	signal.Notify(tstp, syscall.SIGTSTP)
	a.retake()
}

func processStats() (cpuUs, maxRSSKiB int64) {
	var ru syscall.Rusage
	_ = syscall.Getrusage(0, &ru)
	cpuUs = (int64(ru.Utime.Sec)+int64(ru.Stime.Sec))*1000000 + int64(ru.Utime.Usec) + int64(ru.Stime.Usec)
	maxRSSKiB = int64(ru.Maxrss)
	if sys.IsMacOS {
		maxRSSKiB /= 1024
	}
	return cpuUs, maxRSSKiB
}
