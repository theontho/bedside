//go:build !windows

package daemon

import (
	"os"
	"os/signal"
	"syscall"
)

func notifyStopSignals() <-chan os.Signal {
	sigs := make(chan os.Signal, 2)
	signal.Notify(sigs, syscall.SIGTERM, syscall.SIGINT)
	signal.Ignore(syscall.SIGPIPE)
	return sigs
}
