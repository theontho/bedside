// Package collect samples the machine. New returns the platform collector
// (collect_linux.go, collect_darwin.go).
package collect

import (
	"vitals/internal/codec"
	"vitals/internal/series"
)

// MaxGpus bounds the per-GPU power readings shared with the job tracker.
const MaxGpus = 8

// Shared holds the latest whole-machine readings for the job tracker.
type Shared struct {
	DtS    float64
	BusyUs float64 // all-CPU busy time during the last interval
	PkgW   float64
	HasPkg bool
	GpuW   [MaxGpus]float64
	HasGpu [MaxGpus]bool
}

// Collector samples one machine into registry series.
type Collector interface {
	// Sample writes one value per series it measures into s.
	Sample(s *series.Sample) error
	// Info appends key=value host description lines (PROTOCOL.md "Info keys").
	Info(b *codec.Buf)
	// SensorList appends the sensors panel rows (docs/PROTOCOL.md, N).
	SensorList(b *codec.Buf, s *series.Sample)
	// Shared returns the readings shared with the job tracker.
	Shared() *Shared
	// Close releases OS resources.
	Close()
}

// Profiler is implemented by collectors that time their phases
// (bench-sample prints it).
type Profiler interface {
	Profile() (names []string, ns []uint64)
}
