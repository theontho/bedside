// Package energy computes whole-machine ("wall") power from recorded series,
// shared by the TUI cost line, summary and export. Rules, in order:
//  1. p.wall (smart plug)
//  2. p.sys (macOS battery controller / SMC)
//  3. measured parts, wall = (parts + baseline_watts) / psu_efficiency, with
//     parts = p.apu, or p.cpu + p.gpu + p.ane + p.dram, or p.pkg + every
//     gN.pw / aN.pw.
package energy

import "strings"

type Method int

const (
	Plug Method = iota
	System
	Estimate
)

func (m Method) Name() string {
	return [...]string{"plug", "system", "estimate"}[m]
}

type Wall struct {
	W      float64
	Method Method
}

type Params struct {
	BaselineWatts float64
	PsuEfficiency float64
}

func DefaultParams() Params { return Params{30, 0.9} }

// Look returns the real value of a series, if present.
type Look func(name string) (float64, bool)

// WallPower applies the rules above; names lists the series present.
func WallPower(look Look, names []string, p Params) (Wall, bool) {
	if w, ok := look("p.wall"); ok {
		return Wall{w, Plug}, true
	}
	if w, ok := look("p.sys"); ok {
		return Wall{w, System}, true
	}
	var parts float64
	have := false
	if w, ok := look("p.apu"); ok {
		parts, have = w, true
	} else if w, ok := look("p.cpu"); ok {
		parts, have = w, true
		for _, n := range [...]string{"p.gpu", "p.ane", "p.dram"} {
			if x, ok := look(n); ok {
				parts += x
			}
		}
	} else {
		if w, ok := look("p.pkg"); ok {
			parts, have = w, true
		}
		for _, n := range names {
			if !IsGpuPower(n) {
				continue
			}
			if w, ok := look(n); ok {
				parts += w
				have = true
			}
		}
	}
	if !have {
		return Wall{}, false
	}
	return Wall{(parts + p.BaselineWatts) / max(p.PsuEfficiency, 0.1), Estimate}, true
}

// IsGpuPower matches gN.pw (NVIDIA) and aN.pw (discrete AMD).
func IsGpuPower(n string) bool {
	if len(n) < 5 || !(n[0] == 'g' || n[0] == 'a') || n[1] < '0' || n[1] > '9' {
		return false
	}
	return strings.HasSuffix(n, ".pw")
}

// Inputs lists the series WallPower may read.
func Inputs(names []string) []string {
	var out []string
	for _, n := range names {
		want := IsGpuPower(n)
		switch n {
		case "p.wall", "p.sys", "p.apu", "p.cpu", "p.gpu", "p.ane", "p.dram", "p.pkg":
			want = true
		}
		if want {
			out = append(out, n)
		}
	}
	return out
}

func MethodText(m Method) string {
	switch m {
	case Plug:
		return "measured at the wall (smart plug)"
	case System:
		return "whole machine (battery controller)"
	}
	return "estimated: (measured parts + baseline) / PSU efficiency"
}
