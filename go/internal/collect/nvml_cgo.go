//go:build linux && cgo

package collect

/*
#cgo LDFLAGS: -ldl
#include <dlfcn.h>
#include <string.h>

typedef int (*f_void)(void);
typedef int (*f_uintp)(unsigned *);
typedef int (*f_handle)(unsigned, void **);
typedef int (*f_name)(void *, char *, unsigned);
typedef struct { unsigned gpu, memory; } nv_util;
typedef struct { unsigned long long total, free, used; } nv_mem;
typedef struct { unsigned pid; unsigned long long used; unsigned gi, ci; } nv_proc;
typedef struct { unsigned pid; unsigned long long ts; unsigned sm, mem, enc, dec; } nv_putil;
typedef int (*f_util)(void *, nv_util *);
typedef int (*f_mem)(void *, nv_mem *);
typedef int (*f_devuint)(void *, unsigned *);
typedef int (*f_devintuint)(void *, int, unsigned *);
typedef int (*f_devull)(void *, unsigned long long *);
typedef int (*f_devint)(void *, int *);
typedef int (*f_procs)(void *, unsigned *, nv_proc *);
typedef int (*f_putil)(void *, nv_putil *, unsigned *, unsigned long long);

static void *nv_lib;
static f_void nv_shutdown_fn;
static struct {
	f_void init; f_uintp count; f_handle handle; f_name name;
	f_util util; f_mem mem; f_devuint power, limit, fan; f_devintuint temp, clock;
	f_devull reasons; f_devint pstate; f_procs compute, graphics; f_putil putil;
} nv;

static void *sym(void *lib, const char *a, const char *b) {
	void *p = dlsym(lib, a);
	if (!p && b) p = dlsym(lib, b);
	return p;
}

// 0 on success; 1: loaded and initialised; -1: not loaded (unloaded again)
static int nv_load(void) {
	void *lib = dlopen("libnvidia-ml.so.1", RTLD_LAZY);
	if (!lib) return -1;
	nv_lib = lib;
	nv.init = (f_void)sym(lib, "nvmlInit_v2", 0);
	nv.count = (f_uintp)sym(lib, "nvmlDeviceGetCount_v2", 0);
	nv.handle = (f_handle)sym(lib, "nvmlDeviceGetHandleByIndex_v2", 0);
	nv_shutdown_fn = (f_void)sym(lib, "nvmlShutdown", 0);
	if (!nv.init || !nv.count || !nv.handle) { dlclose(lib); nv_lib = 0; return -1; }
	nv.name = (f_name)sym(lib, "nvmlDeviceGetName", 0);
	nv.util = (f_util)sym(lib, "nvmlDeviceGetUtilizationRates", 0);
	nv.mem = (f_mem)sym(lib, "nvmlDeviceGetMemoryInfo", 0);
	nv.power = (f_devuint)sym(lib, "nvmlDeviceGetPowerUsage", 0);
	nv.limit = (f_devuint)sym(lib, "nvmlDeviceGetEnforcedPowerLimit", 0);
	nv.temp = (f_devintuint)sym(lib, "nvmlDeviceGetTemperature", 0);
	nv.clock = (f_devintuint)sym(lib, "nvmlDeviceGetClockInfo", 0);
	nv.reasons = (f_devull)sym(lib, "nvmlDeviceGetCurrentClocksEventReasons", "nvmlDeviceGetCurrentClocksThrottleReasons");
	nv.fan = (f_devuint)sym(lib, "nvmlDeviceGetFanSpeed", 0);
	nv.pstate = (f_devint)sym(lib, "nvmlDeviceGetPerformanceState", 0);
	nv.compute = (f_procs)sym(lib, "nvmlDeviceGetComputeRunningProcesses_v3", "nvmlDeviceGetComputeRunningProcesses_v2");
	nv.graphics = (f_procs)sym(lib, "nvmlDeviceGetGraphicsRunningProcesses_v3", "nvmlDeviceGetGraphicsRunningProcesses_v2");
	nv.putil = (f_putil)sym(lib, "nvmlDeviceGetProcessUtilization", 0);
	if (nv.init() != 0) { dlclose(lib); nv_lib = 0; return -1; }
	return 0;
}

// after a successful init that found no usable device
static void nv_unload(void) {
	if (nv_shutdown_fn) nv_shutdown_fn();
	if (nv_lib) dlclose(nv_lib);
	nv_lib = 0;
}

static int nv_count(unsigned *n) { return nv.count(n); }
static int nv_handle(unsigned i, void **h) { return nv.handle(i, h); }
static int nv_name(void *h, char *buf, unsigned n) { return nv.name ? nv.name(h, buf, n) : -1; }

typedef struct {
	int has_util, has_mem, has_power, has_limit, has_temp, has_sm, has_mclk, has_reasons, has_fan, has_pstate;
	unsigned util, mem_util, power_mw, limit_mw, temp, sm, mclk, fan;
	unsigned long long mem_used, mem_total, reasons;
	int pstate;
} nv_stats;

static void nv_read(void *h, int slow, nv_stats *s) {
	memset(s, 0, sizeof *s);
	if (nv.util) { nv_util u; if (nv.util(h, &u) == 0) { s->has_util = 1; s->util = u.gpu; s->mem_util = u.memory; } }
	if (nv.mem) { nv_mem m; if (nv.mem(h, &m) == 0) { s->has_mem = 1; s->mem_used = m.used; s->mem_total = m.total; } }
	unsigned x = 0;
	if (nv.power && nv.power(h, &x) == 0) { s->has_power = 1; s->power_mw = x; }
	if (slow && nv.limit && nv.limit(h, &x) == 0) { s->has_limit = 1; s->limit_mw = x; }
	if (nv.temp && nv.temp(h, 0, &x) == 0) { s->has_temp = 1; s->temp = x; }
	if (nv.clock) {
		if (nv.clock(h, 1, &x) == 0) { s->has_sm = 1; s->sm = x; }
		if (nv.clock(h, 2, &x) == 0) { s->has_mclk = 1; s->mclk = x; }
	}
	if (nv.reasons) { unsigned long long r = 0; if (nv.reasons(h, &r) == 0) { s->has_reasons = 1; s->reasons = r; } }
	if (slow) {
		if (nv.fan && nv.fan(h, &x) == 0) { s->has_fan = 1; s->fan = x; }
		if (nv.pstate) { int p = 0; if (nv.pstate(h, &p) == 0) { s->has_pstate = 1; s->pstate = p; } }
	}
}

// compute + graphics processes into out[0..cap); returns the count written
static unsigned nv_procs(void *h, nv_proc *out, unsigned cap) {
	unsigned n = 0;
	f_procs fs[2] = { nv.compute, nv.graphics };
	for (int k = 0; k < 2; k++) {
		if (!fs[k] || n >= cap) continue;
		unsigned cnt = cap - n;
		// NVML may report a count larger than the buffer: never trust it past cap
		if (fs[k](h, &cnt, out + n) == 0) n += cnt < cap - n ? cnt : cap - n;
	}
	return n;
}

static unsigned nv_putils(void *h, nv_putil *out, unsigned cap, unsigned long long since) {
	if (!nv.putil) return 0;
	unsigned cnt = cap;
	if (nv.putil(h, out, &cnt, since) != 0) return 0;
	return cnt < cap ? cnt : cap;
}
*/
import "C"

import (
	"strings"
	"unsafe"
)

// Nvml is the NVIDIA Management Library through dlopen("libnvidia-ml.so.1").
type Nvml struct {
	devs      []unsafe.Pointer
	names     []string
	lastPutil []uint64
	procs     []C.nv_proc
	putils    []C.nv_putil
}

const maxNvDevs = MaxGpus

// loadNvml loads NVML and lists its devices. Without the NVIDIA kernel
// driver it is not loaded at all (nvmlInit would fail, and it loads libcuda
// first, which stays mapped); without a usable device it is shut down and
// unloaded again (its init leaves ~18 MiB resident).
func loadNvml() *Nvml {
	if !nvidiaDriverLoaded() {
		return nil
	}
	if C.nv_load() != 0 {
		return nil
	}
	var count C.unsigned
	if C.nv_count(&count) != 0 {
		C.nv_unload()
		return nil
	}
	nv := &Nvml{}
	for i := C.unsigned(0); i < count && len(nv.devs) < maxNvDevs; i++ {
		var h unsafe.Pointer
		if C.nv_handle(i, &h) != 0 {
			continue
		}
		name := "NVIDIA GPU"
		var buf [96]C.char
		if C.nv_name(h, &buf[0], 96) == 0 {
			name = C.GoString(&buf[0])
		}
		name = strings.TrimPrefix(name, "NVIDIA ")
		name = strings.TrimPrefix(name, "GeForce ")
		name = Utf8Prefix(name, 63)
		nv.devs = append(nv.devs, h)
		nv.names = append(nv.names, name)
	}
	if len(nv.devs) == 0 {
		C.nv_unload()
		return nil
	}
	nv.lastPutil = make([]uint64, len(nv.devs))
	nv.procs = make([]C.nv_proc, 256)
	nv.putils = make([]C.nv_putil, 256)
	return nv
}

func (nv *Nvml) N() int               { return len(nv.devs) }
func (nv *Nvml) DevName(i int) string { return nv.names[i] }

// Read device i; slow also reads limit, fan and pstate.
func (nv *Nvml) Read(i int, slow bool) NvStats {
	var cs C.nv_stats
	sl := C.int(0)
	if slow {
		sl = 1
	}
	C.nv_read(nv.devs[i], sl, &cs)
	var s NvStats
	if cs.has_util != 0 {
		s.Util, s.MemUtil, s.HasUtil = int64(cs.util), int64(cs.mem_util), true
	}
	if cs.has_mem != 0 {
		s.MemUsed, s.MemTotal, s.HasMem = uint64(cs.mem_used), uint64(cs.mem_total), true
	}
	if cs.has_power != 0 {
		s.PowerW, s.HasPower = float64(cs.power_mw)/1000, true
	}
	if cs.has_limit != 0 {
		s.LimitW, s.HasLimit = float64(cs.limit_mw)/1000, true
	}
	if cs.has_temp != 0 {
		s.Temp, s.HasTemp = int64(cs.temp), true
	}
	if cs.has_sm != 0 {
		s.SmMhz, s.HasSm = int64(cs.sm), true
	}
	if cs.has_mclk != 0 {
		s.MemMhz, s.HasMclk = int64(cs.mclk), true
	}
	if cs.has_reasons != 0 {
		s.Reasons, s.HasReasons = uint64(cs.reasons), true
	}
	if cs.has_fan != 0 {
		s.Fan, s.HasFan = int64(cs.fan), true
	}
	if cs.has_pstate != 0 {
		s.Pstate, s.HasPstate = int64(cs.pstate), true
	}
	return s
}

// Processes using device i (compute and graphics), VRAM in bytes.
func (nv *Nvml) Processes(i int) []NvProc {
	n := C.nv_procs(nv.devs[i], &nv.procs[0], C.unsigned(len(nv.procs)))
	out := make([]NvProc, int(n))
	for k := range out {
		out[k] = NvProc{Pid: uint32(nv.procs[k].pid), UsedMem: uint64(nv.procs[k].used)}
	}
	return out
}

// ProcessUtil returns per-process SM utilisation samples since the previous call.
func (nv *Nvml) ProcessUtil(i int) []NvPutil {
	n := C.nv_putils(nv.devs[i], &nv.putils[0], C.unsigned(len(nv.putils)), C.ulonglong(nv.lastPutil[i]))
	out := make([]NvPutil, int(n))
	newest := nv.lastPutil[i]
	for k := range out {
		p := nv.putils[k]
		out[k] = NvPutil{Pid: uint32(p.pid), Timestamp: uint64(p.ts), Sm: uint32(p.sm)}
		newest = max(newest, uint64(p.ts))
	}
	nv.lastPutil[i] = newest
	return out
}
