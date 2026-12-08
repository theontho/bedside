//go:build linux

package jobs

import (
	"vitals/internal/collect"
	"vitals/internal/config"
)

// nvGpus adapts the Linux collector's NVML handle.
type nvGpus struct{ nv *collect.Nvml }

func (g nvGpus) n() int { return g.nv.N() }

func (g nvGpus) procs(d int) []gpuProc {
	ps := g.nv.Processes(d)
	out := make([]gpuProc, len(ps))
	for i, p := range ps {
		out[i] = gpuProc{pid: p.Pid, used: p.UsedMem}
	}
	return out
}

func (g nvGpus) utils(d int) []gpuUtil {
	ps := g.nv.ProcessUtil(d)
	out := make([]gpuUtil, len(ps))
	for i, p := range ps {
		out[i] = gpuUtil{pid: p.Pid, sm: p.Sm}
	}
	return out
}

// NewTracker creates the job tracker; NVML comes from the Linux collector.
func NewTracker(cfg *config.Config, col collect.Collector) (*Tracker, error) {
	var g gpus
	if l, ok := col.(interface{ NV() *collect.Nvml }); ok {
		if nv := l.NV(); nv != nil {
			g = nvGpus{nv}
		}
	}
	return newTracker(cfg, g)
}
