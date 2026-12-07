package collect

import (
	"vitals/internal/codec"
	"vitals/internal/series"
)

// Fs reports filesystem space (fs.zig). STUB: replaced by the fs port.
type Fs struct{}

// Sample refreshes the mount table when due (every 30 s) and writes the
// cached fs.<label>.used/size values into s.
func (f *Fs) Sample(reg *series.Registry, s *series.Sample, nowNs uint64) {}

// Info appends fs.<label>=<mount> and fs.<label>.dev=<devs> lines.
func (f *Fs) Info(b *codec.Buf) {}
