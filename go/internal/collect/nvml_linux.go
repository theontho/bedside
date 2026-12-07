//go:build linux

package collect

import (
	"bytes"
	"os"
	"strconv"
	"syscall"
)

// NvStats is one NVML device reading; HasX marks fields that were read.
type NvStats struct {
	Util, MemUtil     int64
	HasUtil           bool
	MemUsed, MemTotal uint64
	HasMem            bool
	PowerW            float64
	HasPower          bool
	LimitW            float64
	HasLimit          bool
	Temp              int64
	HasTemp           bool
	SmMhz, MemMhz     int64
	HasSm, HasMclk    bool
	Reasons           uint64
	HasReasons        bool
	Fan               int64
	HasFan            bool
	Pstate            int64
	HasPstate         bool
}

// NvProc is a process using a GPU (VRAM in bytes).
type NvProc struct {
	Pid     uint32
	UsedMem uint64
}

// NvPutil is a per-process SM utilisation sample.
type NvPutil struct {
	Pid       uint32
	Timestamp uint64
	Sm        uint32
}

// pageOutNvmlInit asks the kernel to page out the anonymous mappings that
// follow libnvidia-ml / libcuda (nvmlInit touches ~18 MiB of .bss once):
// MADV_PAGEOUT (21, Linux 5.4+). Returns the bytes advised.
func pageOutNvmlInit() uint64 {
	maps, err := os.ReadFile("/proc/self/maps") // whole file, no fixed buffer
	if err != nil {
		return 0
	}
	var total uint64
	prevNv := false
	for _, l := range bytes.Split(maps, []byte{'\n'}) {
		f := bytes.Fields(l)
		if len(f) == 0 {
			continue
		}
		path := mapsPath(l)
		dash := bytes.IndexByte(f[0], '-')
		if dash < 0 {
			continue
		}
		lo, err1 := strconv.ParseUint(string(f[0][:dash]), 16, 64)
		hi, err2 := strconv.ParseUint(string(f[0][dash+1:]), 16, 64)
		if err1 != nil || err2 != nil || hi < lo {
			continue
		}
		if len(path) == 0 && prevNv && hi-lo >= 1<<20 {
			if _, _, e := syscall.Syscall(syscall.SYS_MADVISE, uintptr(lo), uintptr(hi-lo), 21); e == 0 {
				total += hi - lo
			}
		}
		prevNv = bytes.Contains(path, []byte("libnvidia-ml")) || bytes.Contains(path, []byte("libcuda"))
	}
	return total
}

// mapsPath is the path of a /proc/self/maps line: everything after the five
// fields (address, perms, offset, dev, inode), spaces included.
func mapsPath(line []byte) []byte {
	i := 0
	for k := 0; k < 5; k++ {
		for i < len(line) && line[i] == ' ' {
			i++
		}
		for i < len(line) && line[i] != ' ' {
			i++
		}
	}
	for i < len(line) && line[i] == ' ' {
		i++
	}
	return line[i:]
}

// nvidiaDriverLoaded: the NVIDIA kernel driver is present.
func nvidiaDriverLoaded() bool {
	_, err := os.Stat("/proc/driver/nvidia/version")
	return err == nil
}
