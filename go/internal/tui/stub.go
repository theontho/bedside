// Package tui is the terminal UI. STUB: replaced by the TUI port.
package tui

import (
	"errors"

	"vitals/internal/config"
)

// Options are the TUI command-line options (main.zig globals in Zig).
type Options struct {
	DumpSpec string // --dump / --dump-ansi WxH ("" = interactive)
	DumpAnsi bool   // --dump-ansi
	Zoom     int    // --zoom N (0 = live)
	Jobs     bool   // --jobs
	Style    string // --style ("" = from config)
	Privacy  int    // --privacy (0 = off)
	Fleet    bool   // --fleet
}

// Main runs the TUI (or one --dump) against host ("" = local daemon).
func Main(cfg *config.Config, host string, o Options) error { return errors.New("stub") }
