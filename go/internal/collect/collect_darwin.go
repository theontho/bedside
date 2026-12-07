//go:build darwin

package collect

// macOS sampler (Apple Silicon and Intel), no sudo, no subprocesses.
//
//   - CPU: host_processor_info ticks per core; E/P cluster averages.
//   - Memory: host_statistics64 (Activity Monitor's "used" = app + wired +
//     compressed), vm.swapusage, swap in/out and page-in rates.
//   - Network: sysctl NET_RT_IFLIST2 64-bit counters; Wi-Fi vs Ethernet from
//     SystemConfiguration, Tailscale = utun with a 100.64/10 address.
//   - Disk: IOBlockStorageDriver "Statistics" (bytes and busy time).
//   - Power and GPU: IOReport "Energy Model" and "GPU Stats" residency;
//     whole-machine power from the SMC (PSTR), else the battery controller.
//   - Temperatures: IOHIDEventSystem sensors, every 10 s.
//   - Thermal pressure via notify(3); battery percent and AC state.

/*
#cgo LDFLAGS: -framework IOKit -framework CoreFoundation
#include <stdlib.h>
#include "macos_darwin.h"
*/
import "C"

import (
	"encoding/binary"
	"math"
	"net"
	"strings"
	"syscall"
	"unsafe"

	"vitals/internal/codec"
	"vitals/internal/series"
	"vitals/internal/sys"
)

const (
	macMaxCores = 64
	macMaxNets  = 8
	macMaxDisks = 4
	macIorEvery = 3900_000_000
	macNameCap  = 32
	nsPerS      = 1_000_000_000
)

var macProfNames = []string{"scan", "cpu", "mem", "net", "disk", "ioreport", "battery", "temps", "thermal", "procs"}

type macNet struct {
	name, kind       string
	index            uint32
	rx, tx, rxt, txt uint32
	prev             [2]uint64
	hasPrev          bool
	seen             bool
}

type macDisk struct {
	obj     C.uint32_t
	name    string
	r, w, u uint32
	prev    [3]uint64
	hasPrev bool
}

type macIds struct {
	cpu, usr, sys, nice, cpuE, cpuP, load1, load5, load15     uint32
	mtotal, mavail, mused, mcache, mapp, mwired, mcomp, mfree uint32
	swtotal, swused, swin, swout, majflt, procs               uint32
	ag                                                        [3]uint32
	pCpu, pGpu, pAne, pDram, pSys, pDisp, gmem, gmemt, gpuU   uint32
	t                                                         [4]uint32
	batt, ac, thermal                                         uint32
}

// Mac is the macOS collector.
type Mac struct {
	reg        *series.Registry
	shared     Shared
	page       uint64
	ncores     int
	nE         int
	cpuName    string
	fs         Fs
	smc        C.uint32_t
	hasSmc     bool
	smcSys     [2]C.uint32_t
	hasSys     bool
	dispKey    uint32
	smcDisp    [2]C.uint32_t
	hasDisp    bool
	agx        C.uint32_t
	prev       [macMaxCores][4]uint32
	havePrev   bool
	prevVM     C.vg_vm
	hasVM      bool
	prevNs     uint64
	memTotal   uint64
	nets       []macNet
	disks      []macDisk
	rtbuf      []byte
	lastScan   uint64
	sysFromSmc bool
	lastSlow   uint64
	lastProcs  uint64
	ior        unsafe.Pointer
	iorPrev    unsafe.Pointer
	iorPrevNs  uint64
	powerLast  [5]float64
	powerHas   [5]bool
	powerIDs   [5]uint32
	hid        unsafe.Pointer
	tempLast   [4]float64
	tempHas    [4]bool
	batt       C.uint32_t
	thermal    C.int
	hasTherm   bool
	id         macIds
	coreIDs    []uint32
	profNs     [10]uint64
	// fans (SMC F<n>Ac) and battery power, every 10 s
	fans    []macFan
	battW   uint32
	hasBW   bool
	battWv  float64
	battWok bool
	// sensors panel: every SMC temperature, power, voltage and current key
	smcList       []smcKey
	smcEnumerated bool
	smcTempsNs    uint64
	smcTcur       int
	smcRcur       int
}

func sysctlU64(name string) (uint64, bool) {
	cs := C.CString(name)
	defer C.free(unsafe.Pointer(cs))
	var v C.uint64_t
	if C.vg_sysctl_u64(cs, &v) != 0 {
		return 0, false
	}
	return uint64(v), true
}

func sysctlStr(name string) (string, bool) {
	cs := C.CString(name)
	defer C.free(unsafe.Pointer(cs))
	var buf [256]C.char
	if C.vg_sysctl_str(cs, &buf[0], C.int(len(buf))) != 0 {
		return "", false
	}
	return C.GoString(&buf[0]), true
}

// New returns the macOS collector.
func New(reg *series.Registry) (Collector, error) {
	m := &Mac{reg: reg, page: 16384, rtbuf: make([]byte, 64*1024)}
	if v, ok := sysctlU64("hw.pagesize"); ok {
		m.page = v
	}
	m.memTotal, _ = sysctlU64("hw.memsize")
	m.ncores = 1
	if v, ok := sysctlU64("hw.ncpu"); ok {
		m.ncores = int(min(v, macMaxCores))
	}
	// On Apple Silicon the efficiency cores come first.
	if v, ok := sysctlU64("hw.nperflevels"); ok && v > 1 {
		if e, ok := sysctlU64("hw.perflevel1.logicalcpu"); ok {
			// clamped: more E cores than cores would underflow P-core maths
			m.nE = int(min(e, uint64(m.ncores)))
		}
	}
	m.cpuName = "Mac"
	if s, ok := sysctlStr("machdep.cpu.brand_string"); ok {
		// Zig keeps names in 32-byte buffers, cut at a character boundary
		m.cpuName = macUtf8Prefix(s, macNameCap)
	}
	a := func(n string, sc uint32) uint32 { return reg.Add(n, sc) }
	m.id = macIds{
		cpu: a("cpu", 10), usr: a("cpu.usr", 1), sys: a("cpu.sys", 1), nice: a("cpu.nice", 1),
		cpuE: a("cpu.e", 1), cpuP: a("cpu.p", 1),
		load1: a("load1", 100), load5: a("load5", 100), load15: a("load15", 100),
		mtotal: a("mem.total", 1), mavail: a("mem.avail", 1), mused: a("mem.used", 1), mcache: a("mem.cache", 1),
		mapp: a("mem.app", 1), mwired: a("mem.wired", 1), mcomp: a("mem.comp", 1), mfree: a("mem.free", 1),
		swtotal: a("swap.total", 1), swused: a("swap.used", 1), swin: a("swap.in", 1), swout: a("swap.out", 1),
		majflt: a("majflt", 1), procs: a("procs", 1),
		ag:   [3]uint32{a("ag.claude", 1), a("ag.codex", 1), a("ag.node", 1)},
		pCpu: a("p.cpu", 10), pGpu: a("p.gpu", 10), pAne: a("p.ane", 10), pDram: a("p.dram", 10),
		pSys: a("p.sys", 10), pDisp: a("p.display", 10),
		gmem: a("m0.mem", 1), gmemt: a("m0.memt", 1), gpuU: a("m0.u", 1),
		t:    [4]uint32{a("t.cpu", 1), a("m0.t", 1), a("t.ssd", 1), a("t.batt", 1)},
		batt: a("batt", 1), ac: a("ac", 1), thermal: a("thermal", 1),
	}
	for i := 0; i < m.ncores; i++ {
		m.coreIDs = append(m.coreIDs, reg.Addf(1, "c.%d", i))
	}
	m.powerIDs = [5]uint32{m.id.pCpu, m.id.pGpu, m.id.pAne, m.id.pDram, m.id.gpuU}
	m.ior = C.vg_ior_open()
	var nt C.int
	m.hid = C.vg_hid_open(&nt)
	m.batt = svc("AppleSmartBattery")
	m.initSmc()
	if m.batt != 0 {
		m.battW, m.hasBW = reg.Add("batt.w", 10), true
	}
	m.initFans()
	m.agx = svc("AGXAccelerator")
	var tok C.int
	if C.vg_thermal_open(&tok) == 0 {
		m.thermal, m.hasTherm = tok, true
	}
	m.scan()
	// init just scanned: the first sample need not scan again
	m.lastScan = sys.MonoNs()
	return m, nil
}

// macUtf8Prefix is sys.utf8Prefix in Zig: at most max bytes of s, never
// cut inside a UTF-8 character.
func macUtf8Prefix(s string, max int) string {
	if len(s) <= max {
		return s
	}
	n := max
	for n > 0 && s[n]&0xC0 == 0x80 {
		n--
	}
	return s[:n]
}

func svc(cls string) C.uint32_t {
	cs := C.CString(cls)
	defer C.free(unsafe.Pointer(cs))
	return C.vg_service(cs)
}

func fourcc(k string) uint32 {
	return uint32(k[0])<<24 | uint32(k[1])<<16 | uint32(k[2])<<8 | uint32(k[3])
}

// initSmc finds the SMC power keys (as macmon reads them): PSTR = whole-
// system power, PDBR (M1-M4) or PBwo (M5) = built-in display backlight.
func (m *Mac) initSmc() {
	var conn C.uint32_t
	if C.vg_smc_open(&conn) != 0 {
		return
	}
	var sz, ty C.uint32_t
	if C.vg_smc_keyinfo(conn, C.uint32_t(fourcc("PSTR")), &sz, &ty) == 0 {
		m.smcSys, m.hasSys = [2]C.uint32_t{sz, ty}, true
	}
	for _, k := range []string{"PDBR", "PBwo"} {
		if C.vg_smc_keyinfo(conn, C.uint32_t(fourcc(k)), &sz, &ty) == 0 {
			m.dispKey = fourcc(k)
			m.smcDisp, m.hasDisp = [2]C.uint32_t{sz, ty}, true
			break
		}
	}
	// kept open even without power keys: fans and the sensors panel use it
	m.smc, m.hasSmc = conn, true
}

// Close releases every OS object the collector holds.
func (m *Mac) Close() {
	for _, d := range m.disks {
		C.vg_obj_release(d.obj)
	}
	m.disks = nil
	C.vg_obj_release(m.batt)
	C.vg_obj_release(m.agx)
	m.batt, m.agx = 0, 0
	if m.hasSmc {
		C.vg_smc_close(m.smc)
		m.hasSmc = false
	}
	if m.iorPrev != nil {
		C.vg_cf_release(m.iorPrev)
		m.iorPrev = nil
	}
	if m.ior != nil {
		C.vg_ior_close(m.ior)
		m.ior = nil
	}
	if m.hid != nil {
		C.vg_hid_close(m.hid)
		m.hid = nil
	}
	if m.hasTherm {
		C.vg_thermal_close(m.thermal)
		m.hasTherm = false
	}
}

func (m *Mac) Shared() *Shared { return &m.shared }

func (m *Mac) Profile() ([]string, []uint64) { return macProfNames, m.profNs[:] }

// ------------------------------------------------------------ discovery

// scan discovers interfaces and disks (startup and every 60 s).
func (m *Mac) scan() {
	m.scanNets()
	if len(m.disks) == 0 {
		m.scanDisks()
	}
}

func (m *Mac) scanNets() {
	var wifi, ether []string
	var buf [4096]C.char
	if n := C.vg_sc_ifaces(&buf[0], C.int(len(buf))); n > 0 {
		for _, line := range strings.Split(C.GoStringN(&buf[0], n), "\n") {
			kind, name, ok := strings.Cut(line, ":")
			if !ok {
				continue
			}
			if kind == "wifi" && len(wifi) < 8 {
				wifi = append(wifi, name)
			} else if kind == "ether" && len(ether) < 8 {
				ether = append(ether, name)
			}
		}
	}
	// Tailscale: utun with an IPv4 address in 100.64.0.0/10
	tsName := ""
	if ifs, err := net.Interfaces(); err == nil {
		for _, ifc := range ifs {
			if !strings.HasPrefix(ifc.Name, "utun") {
				continue
			}
			addrs, _ := ifc.Addrs()
			for _, ad := range addrs {
				if ipn, ok := ad.(*net.IPNet); ok {
					if v4 := ipn.IP.To4(); v4 != nil && v4[0] == 100 && v4[1]&0xc0 == 64 {
						tsName = ifc.Name
					}
				}
			}
		}
	}
	for i := range m.nets {
		m.nets[i].seen = false
	}
	for _, e := range m.rtEntries() {
		var nb [32]C.char
		if C.vg_ifname(C.uint32_t(e.index), &nb[0]) != 0 {
			continue
		}
		name := C.GoString(&nb[0])
		kind := ""
		switch {
		case tsName != "" && name == tsName:
			kind = "tailscale"
		case contains(wifi, name):
			kind = "wifi"
		case contains(ether, name):
			kind = "ether"
		default:
			continue
		}
		// only interfaces that are up and have carried traffic
		if e.flags&1 == 0 || (e.ibytes == 0 && e.obytes == 0) {
			continue
		}
		found := false
		for i := range m.nets {
			if m.nets[i].name == name {
				m.nets[i].seen = true
				m.nets[i].index = e.index
				found = true
			}
		}
		if found || len(m.nets) == macMaxNets {
			continue
		}
		m.nets = append(m.nets, macNet{
			name: name, kind: kind, index: e.index, seen: true,
			rx:  m.reg.Add("n."+name+".rx", 1),
			tx:  m.reg.Add("n."+name+".tx", 1),
			rxt: m.reg.Add("n."+name+".rxtot", 1),
			txt: m.reg.Add("n."+name+".txtot", 1),
		})
	}
}

func contains(l []string, s string) bool {
	for _, x := range l {
		if x == s {
			return true
		}
	}
	return false
}

func (m *Mac) scanDisks() {
	var objs [macMaxDisks]C.uint32_t
	var names [macMaxDisks * macNameCap]C.char
	n := int(C.vg_disk_scan(&objs[0], &names[0], macNameCap, macMaxDisks))
	for i := 0; i < n; i++ {
		nm := C.GoString(&names[i*macNameCap])
		m.disks = append(m.disks, macDisk{
			obj: objs[i], name: nm,
			r: m.reg.Add("d."+nm+".r", 1),
			w: m.reg.Add("d."+nm+".w", 1),
			u: m.reg.Add("d."+nm+".u", 1),
		})
	}
}

type rtEntry struct {
	index, flags   uint32
	ibytes, obytes uint64
}

// rtEntries walks sysctl NET_RT_IFLIST2 RTM_IFINFO2 messages (struct
// if_msghdr2 with struct if_data64 at offset 32: ibytes at +64, obytes at
// +72), with the buffer grown to what sysctl says it needs.
func (m *Mac) rtEntries() []rtEntry {
	var need C.long
	n := C.vg_iflist2(unsafe.Pointer(&m.rtbuf[0]), C.long(len(m.rtbuf)), &need)
	if n < 0 && int(need) > len(m.rtbuf) {
		m.rtbuf = make([]byte, int(need)+int(need)/4)
		n = C.vg_iflist2(unsafe.Pointer(&m.rtbuf[0]), C.long(len(m.rtbuf)), &need)
	} else if int(need) > len(m.rtbuf) {
		m.rtbuf = make([]byte, int(need)+int(need)/4)
	}
	if n < 0 {
		return nil
	}
	return parseIflist2(m.rtbuf[:n])
}

func parseIflist2(buf []byte) []rtEntry {
	var out []rtEntry
	pos := 0
	for pos+4 <= len(buf) {
		msg := buf[pos:]
		mlen := int(binary.LittleEndian.Uint16(msg))
		if mlen < 4 || mlen > len(msg) {
			break
		}
		pos += mlen
		if msg[3] != 0x12 || mlen < 32+80 { // RTM_IFINFO2
			continue
		}
		out = append(out, rtEntry{
			flags:  binary.LittleEndian.Uint32(msg[8:]),
			index:  uint32(binary.LittleEndian.Uint16(msg[12:])),
			ibytes: binary.LittleEndian.Uint64(msg[32+64:]),
			obytes: binary.LittleEndian.Uint64(msg[32+72:]),
		})
	}
	return out
}

// ------------------------------------------------------------ sampling

func threadCPUNs() uint64 {
	var ru syscall.Rusage
	// RUSAGE_SELF is coarser than the thread clock Zig uses, but enough
	// for bench-sample's per-phase split
	_ = syscall.Getrusage(syscall.RUSAGE_SELF, &ru)
	return uint64(ru.Utime.Nano() + ru.Stime.Nano())
}

func (m *Mac) mark(slot int, t *uint64) {
	n := threadCPUNs()
	m.profNs[slot] += n - *t
	*t = n
}

// macSig rounds to digits significant figures (parse.sig in Zig).
func macSig(v float64, digits int) float64 {
	if !(v > 0) {
		return 0
	}
	mag := math.Floor(math.Log10(v)) + 1
	p := math.Pow(10, mag-float64(digits))
	if p <= 1 {
		return math.Round(v)
	}
	return math.Round(v/p) * p
}

func subSat(a, b uint64) uint64 {
	if b > a {
		return 0
	}
	return a - b
}

func (m *Mac) Sample(s *series.Sample) error {
	nowNs := sys.MonoNs()
	dt := 0.0
	if m.prevNs > 0 {
		dt = float64(nowNs-m.prevNs) / 1e9
	}
	m.prevNs = nowNs
	m.shared = Shared{DtS: dt}
	pt := threadCPUNs()
	if nowNs-m.lastScan > 60*nsPerS {
		m.lastScan = nowNs
		m.scan()
	}
	m.mark(0, &pt)
	m.sampleCPU(s)
	var la [3]C.double
	if C.vg_loadavg(&la[0]) == 0 {
		s.SetF(m.id.load1, 100, float64(la[0]))
		s.SetF(m.id.load5, 100, float64(la[1]))
		s.SetF(m.id.load15, 100, float64(la[2]))
	}
	m.mark(1, &pt)
	m.sampleMem(s, dt)
	m.mark(2, &pt)
	m.sampleNet(s, dt)
	m.mark(3, &pt)
	m.sampleDisk(s, dt)
	m.fs.Sample(m.reg, s, nowNs)
	m.mark(4, &pt)
	// IOReport sampling costs ~4.5 ms of CPU, so it runs every 4 s;
	// counters are cumulative, so energy stays exact and the held power is
	// the 4 s average.
	if m.iorPrevNs == 0 || nowNs-m.iorPrevNs >= macIorEvery {
		m.samplePower(nowNs)
	}
	for i := range m.powerLast {
		if m.powerHas[i] {
			sc := uint32(10)
			if i == 4 {
				sc = 1
			}
			s.SetF(m.powerIDs[i], sc, m.powerLast[i])
		}
	}
	m.shared.PkgW, m.shared.HasPkg = m.powerLast[0], m.powerHas[0]
	m.shared.GpuW[0], m.shared.HasGpu[0] = m.powerLast[1], m.powerHas[1]
	m.mark(5, &pt)
	// SMC first: the battery's SystemLoad is the fallback when PSTR is
	// missing or fails to read this sample
	m.sampleSmc(s)
	m.sampleBattery(s)
	m.sampleGpuMem(s)
	m.mark(6, &pt)
	if nowNs-m.lastSlow >= 10*nsPerS || m.lastSlow == 0 {
		m.lastSlow = nowNs
		m.readTemps()
		m.readFans()
		m.battWv, m.battWok = m.batteryWatts()
	}
	for k := range m.fans {
		if m.fans[k].lastOk {
			s.SetF(m.fans[k].id, 1, m.fans[k].last)
		}
	}
	if m.hasBW && m.battWok {
		s.SetF(m.battW, 10, m.battWv)
	}
	for i := range m.tempLast {
		if m.tempHas[i] {
			s.SetF(m.id.t[i], 1, m.tempLast[i])
		}
	}
	m.mark(7, &pt)
	if m.hasTherm {
		var st C.uint64_t
		if C.vg_thermal_state(m.thermal, &st) == 0 {
			s.Set(m.id.thermal, int64(min(uint64(st), 100)))
		}
	}
	m.mark(8, &pt)
	if nowNs-m.lastProcs >= 30*nsPerS || m.lastProcs == 0 {
		m.lastProcs = nowNs
		m.scanProcs(s)
	}
	m.mark(9, &pt)
	return nil
}

func (m *Mac) sampleCPU(s *series.Sample) {
	var cur [macMaxCores * 4]C.uint32_t
	n := int(C.vg_cpu_ticks(&cur[0], C.int(m.ncores)))
	if n < 0 {
		return
	}
	if m.havePrev {
		var tot [4]uint64
		var grp [2][2]float64 // [e/p][busy,total]
		for i := 0; i < n; i++ {
			var dl [4]uint64
			var all uint64
			for k := 0; k < 4; k++ {
				dl[k] = uint64(uint32(cur[i*4+k]) - m.prev[i][k]) // u32 counters wrap
				tot[k] += dl[k]
				all += dl[k]
			}
			if all == 0 {
				continue
			}
			busy := all - dl[2]
			s.SetF(m.coreIDs[i], 1, 100*float64(busy)/float64(all))
			g := 1
			if i < m.nE {
				g = 0
			}
			grp[g][0] += float64(busy)
			grp[g][1] += float64(all)
		}
		all := tot[0] + tot[1] + tot[2] + tot[3]
		if all > 0 {
			f := 100 / float64(all)
			s.SetF(m.id.cpu, 10, float64(all-tot[2])*f)
			s.SetF(m.id.usr, 1, float64(tot[0])*f)
			s.SetF(m.id.sys, 1, float64(tot[1])*f)
			s.SetF(m.id.nice, 1, float64(tot[3])*f)
			// ticks are 1/100 s
			m.shared.BusyUs = float64(all-tot[2]) * 10000
		}
		if m.nE > 0 && grp[0][1] > 0 {
			s.SetF(m.id.cpuE, 1, 100*grp[0][0]/grp[0][1])
		}
		if m.nE > 0 && grp[1][1] > 0 {
			s.SetF(m.id.cpuP, 1, 100*grp[1][0]/grp[1][1])
		}
	}
	for i := 0; i < n; i++ {
		for k := 0; k < 4; k++ {
			m.prev[i][k] = uint32(cur[i*4+k])
		}
	}
	m.havePrev = true
}

func (m *Mac) sampleMem(s *series.Sample, dt float64) {
	var vm C.vg_vm
	if C.vg_vm_stats(&vm) == 0 {
		pg := m.page
		app := subSat(uint64(vm.internal), uint64(vm.purgeable)) * pg
		wired := uint64(vm.wire) * pg
		compressed := uint64(vm.compressor) * pg
		used := app + wired + compressed
		cache := (uint64(vm.external) + uint64(vm.purgeable)) * pg
		s.Set(m.id.mtotal, int64(m.memTotal>>20))
		s.Set(m.id.mused, int64(used>>20))
		s.Set(m.id.mavail, int64(subSat(m.memTotal, used)>>20))
		s.Set(m.id.mcache, int64(cache>>20))
		s.Set(m.id.mapp, int64(app>>20))
		s.Set(m.id.mwired, int64(wired>>20))
		s.Set(m.id.mcomp, int64(compressed>>20))
		s.Set(m.id.mfree, int64((uint64(vm.free_)+uint64(vm.speculative))*pg>>20))
		if m.hasVM && dt > 0 {
			p := &m.prevVM
			s.SetF(m.id.swin, 1, macSig(float64(subSat(uint64(vm.swapins), uint64(p.swapins)))/dt, 2))
			s.SetF(m.id.swout, 1, macSig(float64(subSat(uint64(vm.swapouts), uint64(p.swapouts)))/dt, 2))
			s.SetF(m.id.majflt, 1, macSig(float64(subSat(uint64(vm.pageins), uint64(p.pageins)))/dt, 2))
		}
		m.prevVM, m.hasVM = vm, true
	}
	var total, used C.uint64_t
	if C.vg_swap(&total, &used) == 0 {
		s.Set(m.id.swtotal, int64(uint64(total)>>20))
		s.Set(m.id.swused, int64(uint64(used)>>20))
	}
}

func (m *Mac) sampleNet(s *series.Sample, dt float64) {
	if len(m.nets) == 0 {
		return
	}
	for _, e := range m.rtEntries() {
		for i := range m.nets {
			n := &m.nets[i]
			if n.index != e.index || !n.seen {
				continue
			}
			if n.hasPrev && dt > 0 && e.ibytes >= n.prev[0] && e.obytes >= n.prev[1] {
				s.SetF(n.rx, 1, macSig(float64(e.ibytes-n.prev[0])/1024/dt, 2))
				s.SetF(n.tx, 1, macSig(float64(e.obytes-n.prev[1])/1024/dt, 2))
			}
			n.prev, n.hasPrev = [2]uint64{e.ibytes, e.obytes}, true
			s.Set(n.rxt, int64(e.ibytes>>20))
			s.Set(n.txt, int64(e.obytes>>20))
		}
	}
}

func (m *Mac) sampleDisk(s *series.Sample, dt float64) {
	for i := range m.disks {
		d := &m.disks[i]
		var c [3]C.uint64_t
		if C.vg_disk_stats(d.obj, &c[0]) != 0 {
			continue
		}
		cur := [3]uint64{uint64(c[0]), uint64(c[1]), uint64(c[2])}
		if d.hasPrev && dt > 0 {
			p := d.prev
			s.SetF(d.r, 1, macSig(float64(subSat(cur[0], p[0]))/1024/dt, 2))
			s.SetF(d.w, 1, macSig(float64(subSat(cur[1], p[1]))/1024/dt, 2))
			s.SetF(d.u, 1, min(100, float64(subSat(cur[2], p[2]))/1e7/dt))
		}
		d.prev, d.hasPrev = cur, true
	}
}

func (m *Mac) samplePower(nowNs uint64) {
	if m.ior == nil {
		return
	}
	cur := C.vg_ior_sample(m.ior)
	if cur == nil {
		return
	}
	prev, prevNs := m.iorPrev, m.iorPrevNs
	m.iorPrev, m.iorPrevNs = cur, nowNs
	if prev == nil {
		return
	}
	defer C.vg_cf_release(prev)
	dt := float64(nowNs-prevNs) / 1e9
	if dt <= 0 {
		return
	}
	var o [6]C.double
	if C.vg_ior_delta(m.ior, prev, cur, &o[0]) != 0 {
		return
	}
	for i := 0; i < 4; i++ {
		m.powerLast[i], m.powerHas[i] = float64(o[i])/dt, true
	}
	if o[5] > 0 {
		m.powerLast[4], m.powerHas[4] = 100*float64(o[4])/float64(o[5]), true
	} else {
		m.powerHas[4] = false
	}
}

func (m *Mac) sampleSmc(s *series.Sample) {
	m.sysFromSmc = false
	if !m.hasSmc {
		return
	}
	var w C.float
	if m.hasSys && C.vg_smc_float(m.smc, C.uint32_t(fourcc("PSTR")), m.smcSys[0], m.smcSys[1], &w) == 0 && w > 0 {
		s.SetF(m.id.pSys, 10, float64(float32(w)))
		m.sysFromSmc = true
	}
	if m.hasDisp && C.vg_smc_float(m.smc, C.uint32_t(m.dispKey), m.smcDisp[0], m.smcDisp[1], &w) == 0 && w >= 0 {
		s.SetF(m.id.pDisp, 10, float64(float32(w)))
	}
}

// sampleGpuMem: unified memory the GPU has in use / has allocated.
func (m *Mac) sampleGpuMem(s *series.Sample) {
	if m.agx == 0 {
		return
	}
	var used, alloc C.int64_t
	if C.vg_agx_mem(m.agx, &used, &alloc) != 0 || used < 0 || alloc <= 0 {
		return
	}
	s.Set(m.id.gmem, int64(used)>>20)
	s.Set(m.id.gmemt, int64(alloc)>>20)
}

func (m *Mac) sampleBattery(s *series.Sample) {
	if m.batt == 0 {
		return
	}
	var load, cur, mx, ext C.int64_t
	f := C.vg_battery(m.batt, &load, &cur, &mx, &ext)
	if f&1 != 0 && !m.sysFromSmc && load > 0 {
		s.SetF(m.id.pSys, 10, float64(load)/1000)
	}
	if f&2 != 0 && mx > 0 {
		s.SetF(m.id.batt, 1, 100*float64(cur)/float64(mx))
	}
	if f&4 != 0 {
		s.Set(m.id.ac, int64(ext))
	}
}

func (m *Mac) readTemps() {
	if m.hid == nil {
		return
	}
	var o [4]C.double
	C.vg_hid_read(m.hid, &o[0])
	for k := range o {
		v := float64(o[k])
		m.tempLast[k], m.tempHas[k] = v, !math.IsNaN(v)
	}
}

// macAgentKind classifies a process name: 0 claude, 1 codex, 2 node
// (agentKind in collect_linux.zig).
func macAgentKind(comm string) int {
	if comm == "claude" {
		return 0
	}
	// Claude Code's native binary is named after its version (e.g. 2.1.3)
	dots := 0
	ok := comm != ""
	for i := 0; i < len(comm); i++ {
		if comm[i] == '.' {
			dots++
		} else if comm[i] < '0' || comm[i] > '9' {
			ok = false
		}
	}
	if ok && dots == 2 {
		return 0
	}
	if comm == "codex" {
		return 1
	}
	if comm == "node" || strings.HasPrefix(comm, "node-") {
		return 2
	}
	return -1
}

func (m *Mac) scanProcs(s *series.Sample) {
	var names *C.char
	var ln C.int
	n := C.vg_procs(&names, &ln)
	if n <= 0 {
		return
	}
	text := C.GoStringN(names, ln)
	C.vg_free(unsafe.Pointer(names))
	var ag [3]int64
	for _, nm := range strings.Split(text, "\x00") {
		if k := macAgentKind(nm); k >= 0 && nm != "" {
			ag[k]++
		}
	}
	s.Set(m.id.procs, int64(n))
	for k := range ag {
		s.Set(m.id.ag[k], ag[k])
	}
}

// Info is the host description for clients (see docs/PROTOCOL.md).
func (m *Mac) Info(b *codec.Buf) {
	b.String("os=macos\n")
	m.fs.Info(b)
	b.String("cpu=" + m.cpuName + "\ncores=" + sys.Itoa(int64(m.ncores)) + "\n")
	if m.nE > 0 {
		b.String("cores.e=" + sys.Itoa(int64(m.nE)) + "\n")
	}
	if bt := int64(C.vg_boottime()); bt > 0 {
		b.String("boot=" + sys.Itoa(bt) + "\n")
	}
	if m.ior != nil {
		b.String("gpu.m0=" + m.cpuName + " GPU\n")
	}
	for _, n := range m.nets {
		b.String("if." + n.name + "=" + n.kind + "\n")
		if a, ok := sys.IPv4Of(n.name); ok {
			b.String("addr." + n.name + "=" + a + "\n")
		}
	}
	if m.ior == nil {
		b.String("note.power=IOReport unavailable\n")
	}
	for k, f := range m.fans {
		b.String("fan." + sys.Itoa(int64(k)) + "=Fan " + sys.Itoa(int64(k+1)) + "\n")
		if f.maxOk {
			b.String("fan." + sys.Itoa(int64(k)) + ".max=" + sys.ZF(f.max, 0) + "\n")
		}
	}
	if m.hasSmc || m.batt != 0 {
		b.String("sensors=1\n")
	}
}
