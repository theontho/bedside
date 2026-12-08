// Package series holds the series registry, samples and the naming
// conventions (units, display, thresholds).
package series

import (
	"fmt"
	"math"
	"strings"

	"vitals/internal/codec"
)

const Missing = codec.Missing

type Series struct {
	Name  string
	Scale uint32
}

// Registry maps series names to dense ids. Generation changes whenever a
// series is added (clients then get a new directory).
type Registry struct {
	List       []Series
	index      map[string]uint32
	Generation uint32
}

func NewRegistry() *Registry { return &Registry{index: map[string]uint32{}} }

func (r *Registry) Count() int { return len(r.List) }

func (r *Registry) Find(name string) (uint32, bool) {
	id, ok := r.index[name]
	return id, ok
}

// Add returns the id for name, adding it when new.
func (r *Registry) Add(name string, scale uint32) uint32 {
	if id, ok := r.index[name]; ok {
		return id
	}
	r.List = append(r.List, Series{Name: name, Scale: scale})
	id := uint32(len(r.List) - 1)
	r.index[name] = id
	r.Generation++
	return id
}

// Addf adds a series whose name is formatted.
func (r *Registry) Addf(scale uint32, format string, a ...any) uint32 {
	return r.Add(fmt.Sprintf(format, a...), scale)
}

func (r *Registry) Get(id uint32) Series { return r.List[id] }

// Sample is one value per registry id (Missing when not measured).
type Sample struct {
	T    int64
	Vals []int64
}

func (s *Sample) Reset(n int, t int64) {
	if cap(s.Vals) < n {
		s.Vals = make([]int64, n)
	}
	s.Vals = s.Vals[:n]
	for i := range s.Vals {
		s.Vals[i] = Missing
	}
	s.T = t
}

func (s *Sample) Set(id uint32, v int64) {
	for int(id) >= len(s.Vals) {
		s.Vals = append(s.Vals, Missing)
	}
	s.Vals[id] = v
}

// SetF stores a real value: stored = round(v * scale), clamped to ±2e9.
func (s *Sample) SetF(id uint32, scale uint32, v float64) {
	if math.IsNaN(v) || math.IsInf(v, 0) {
		return
	}
	x := v * float64(scale)
	x = max(-2e9, min(2e9, x))
	s.Set(id, int64(math.Round(x)))
}

func (s *Sample) Get(id uint32) int64 {
	if int(id) < len(s.Vals) {
		return s.Vals[id]
	}
	return Missing
}

type Unit int

const (
	Pct Unit = iota
	Mib
	Kibps
	Watts
	Celsius
	Count
	Mhz
	Load
	Ratio
	Mbytes
	Rpm
	None
)

// UnitOf infers a display unit from a series name.
func UnitOf(name string) Unit {
	sw := strings.HasPrefix
	ew := strings.HasSuffix
	switch {
	case sw(name, "p.") || name == "batt.w":
		return Watts
	case sw(name, "fan."):
		return Rpm
	case sw(name, "t.") || ew(name, ".temp"):
		return Celsius
	case sw(name, "n.") && (ew(name, ".rxtot") || ew(name, ".txtot")):
		return Mib
	case name == "cpu.mhz":
		return Mhz
	case sw(name, "n.") || (sw(name, "d.") && (ew(name, ".r") || ew(name, ".w"))):
		return Kibps
	case sw(name, "d.") && ew(name, ".u"):
		return Pct
	case sw(name, "mem.") || sw(name, "swap.used") || sw(name, "swap.total") || sw(name, "zram.") || name == "arc.size":
		return Mib
	case sw(name, "g") && (ew(name, ".mem") || ew(name, ".memt")):
		return Mib
	case sw(name, "g") && (ew(name, ".pw") || ew(name, ".pl")):
		return Watts
	case sw(name, "g") && ew(name, ".t"):
		return Celsius
	case sw(name, "g") && (ew(name, ".sm") || ew(name, ".mclk")):
		return Mhz
	case name == "load1" || name == "load5" || name == "load15":
		return Load
	case sw(name, "cpu") || sw(name, "c.") || sw(name, "psi.") || name == "arc.hit" || ew(name, ".u") || ew(name, ".mu") || name == "batt":
		return Pct
	}
	return Count
}

func UnitSuffix(u Unit) string {
	switch u {
	case Pct:
		return "%"
	case Mib:
		return "MiB"
	case Kibps:
		return "KiB/s"
	case Watts:
		return "W"
	case Celsius:
		return "C"
	case Mhz:
		return "MHz"
	case Mbytes:
		return "MB"
	case Rpm:
		return "rpm"
	}
	return ""
}

// DefaultThreshold is the "% time at or above" threshold used by summary.
func DefaultThreshold(name string) (float64, bool) {
	sw := strings.HasPrefix
	ew := strings.HasSuffix
	switch {
	case name == "cpu":
		return 90, true
	case name == "t.cpu":
		return 85, true
	case sw(name, "g") && ew(name, ".t"):
		return 80, true
	case sw(name, "g") && ew(name, ".u"):
		return 90, true
	case sw(name, "psi.mem"):
		return 10, true
	case sw(name, "psi.io"):
		return 20, true
	case sw(name, "d.") && ew(name, ".u"):
		return 90, true
	}
	return 0, false
}
