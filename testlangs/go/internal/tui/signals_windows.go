//go:build windows

package tui

import (
	"os"
	"os/signal"
	"syscall"
	"unsafe"
)

var procK32GetProcessMemoryInfo = modTuiKernel32.NewProc("K32GetProcessMemoryInfo")

type processMemoryCounters struct {
	Cb                         uint32
	PageFaultCount             uint32
	PeakWorkingSetSize         uintptr
	WorkingSetSize             uintptr
	QuotaPeakPagedPoolUsage    uintptr
	QuotaPagedPoolUsage        uintptr
	QuotaPeakNonPagedPoolUsage uintptr
	QuotaNonPagedPoolUsage     uintptr
	PagefileUsage              uintptr
	PeakPagefileUsage          uintptr
}

func (a *App) setupSignals() (sigCh, tstp chan os.Signal, cleanup func()) {
	sigCh = make(chan os.Signal, 8)
	signal.Notify(sigCh, syscall.SIGTERM, syscall.SIGINT)
	return sigCh, nil, func() {
		signal.Stop(sigCh)
	}
}

func (a *App) onSignal(sg os.Signal) {
	a.quit = true
}

func (a *App) suspend(tstp chan os.Signal) {}

func processStats() (cpuUs, maxRSSKiB int64) {
	h, err := syscall.GetCurrentProcess()
	if err != nil {
		return 0, 0
	}
	var ct, et, kt, ut syscall.Filetime
	if syscall.GetProcessTimes(h, &ct, &et, &kt, &ut) == nil {
		k100 := (uint64(kt.HighDateTime) << 32) | uint64(kt.LowDateTime)
		u100 := (uint64(ut.HighDateTime) << 32) | uint64(ut.LowDateTime)
		cpuUs = int64((k100 + u100) / 10)
	}
	var pmc processMemoryCounters
	pmc.Cb = uint32(unsafe.Sizeof(pmc))
	if r1, _, _ := procK32GetProcessMemoryInfo.Call(uintptr(h), uintptr(unsafe.Pointer(&pmc)), uintptr(pmc.Cb)); r1 != 0 {
		maxRSSKiB = int64(pmc.PeakWorkingSetSize / 1024)
	}
	return cpuUs, maxRSSKiB
}
