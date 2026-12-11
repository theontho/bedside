//go:build linux

package collect

// Linux sampler (collect_linux.zig): /proc and /sys through files kept open
// and re-read with pread, NVML through dlopen, RAPL through the vitals-rapl
// helper. No process is spawned per sample.

import (
	"errors"
	"fmt"
	"io"
	"math"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"time"
	"unsafe"

	"vitals/internal/codec"
	"vitals/internal/sensors"
	"vitals/internal/series"
	"vitals/internal/sys"
)

const (
	maxItems  = 32
	rescanNs  = 60 * uint64(time.Second)
	slowNs    = 30 * uint64(time.Second)
	mediumNs  = 5 * uint64(time.Second)
	slowDevNs = 10 * uint64(time.Second)
	userHz    = 100
)

func isEOF(err error) bool { return errors.Is(err, io.EOF) }

// due reports whether a periodic job is due; last == 0 means never run.
func due(last, now, period uint64) bool { return last == 0 || now-last >= period }

type diskState struct {
	name    string
	r, w, u uint32
	prev    [3]uint64
	hasPrev bool
	seen    bool
}

type netState struct {
	name, kind       string
	rx, tx, rxt, txt uint32
	prev             [2]uint64
	hasPrev          bool
	seen             bool
}

type tempState struct {
	name    string
	f       *os.File
	id      uint32
	last    int64
	hasLast bool
}

type amdState struct {
	apu                                   bool
	busy, vram, gtt, power, metrics, temp *os.File
	vramTotal, gttTotal                   uint64
	ids                                   [10]uint32 // u vram vramt gtt gttt pw cpu soc gfx t
	gpuPw                                 uint32     // a<i>.pw on an APU (ids[5] is p.apu there)
}

type nvSlow struct {
	limit, fan, pstate          float64
	hasLimit, hasFan, hasPstate bool
}

type coreTemp struct {
	f       *os.File
	last    int64
	hasLast bool
}

// Linux is the Linux collector.
type Linux struct {
	reg       *series.Registry
	buf       []byte
	coresPrev []CpuTicks
	coresCur  []CpuTicks
	ncores    int
	totalPrev CpuTicks
	hasTotal  bool
	forksPrev uint64
	hasForks  bool
	prevNs    uint64

	fStat, fLoad, fMem, fVm, fDisk, fNet, fArc *os.File
	fPsi                                       [3]*os.File
	psiPrev                                    [3][2]uint64
	psiHas                                     [3][2]bool
	vmPrev                                     VmStat
	hasVm                                      bool
	arcPrev                                    Arc
	hasArc                                     bool
	zram                                       []*os.File

	disks []*diskState
	nets  []*netState
	temps []*tempState
	amd   []*amdState

	// every hwmon reading: the sensors panel (on demand), t.board and fan.N
	hw       *sensors.Hwmon
	boardID  uint32
	hasBoard bool
	fanIDs   []uint32
	fanItems []int
	battID   uint32
	hasBatt  bool

	nv      *Nvml
	nvIDs   [][12]uint32
	nvSlow  []nvSlow
	nvPaged uint64

	rapl        Rapl
	lastScan    uint64
	lastSlow    uint64
	lastSlowDev uint64
	lastMedium  uint64
	fs          Fs
	cpuName     string
	bootTime    int64
	hasBoot     bool

	freq     []*os.File
	fCpuinfo *os.File
	mhzLast  float64
	hasMhz   bool
	hasMhzID bool

	coreTemps []coreTemp
	ctOfCpu   []int // per logical CPU: index into coreTemps, -1 none
	ctIDs     []uint32
	ctScanned bool

	shared   Shared
	coreIDs  []uint32
	disksBuf []Disk
	netsBuf  []Net

	id struct {
		cpu, usr, sys, iow, nice, load1, load5, load15, mhz, run, blk, forks uint32
		psi                                                                  [6]uint32
		mtotal, mavail, mused, mcache, mfree, mwired, mapp                   uint32
		swused, swtotal, swin, swout, majflt, zorig, zmem, arc, archit       uint32
		pkg, core, procs                                                     uint32
		ag                                                                   [3]uint32
	}
	prof [9]uint64
}

// ProfileEnabled turns on per-phase timing for bench-sample.
var ProfileEnabled bool

var profNames = []string{"temps", "rapl", "nvml", "amd", "procs", "stat", "psi", "mem", "disk+net"}

// Profile implements Profiler.
func (l *Linux) Profile() ([]string, []uint64) { return profNames, l.prof[:] }

func (l *Linux) mark(slot int, t0 *uint64) {
	if !ProfileEnabled {
		return
	}
	t := sys.MonoNs()
	l.prof[slot] += t - *t0
	*t0 = t
}

func openOpt(path string) *os.File {
	f, err := sys.OpenRead(path)
	if err != nil {
		return nil
	}
	return f
}

// New returns the Linux collector.
func New(reg *series.Registry) (Collector, error) {
	l := &Linux{reg: reg, buf: make([]byte, 0, 256*1024)}
	l.fStat = openOpt("/proc/stat")
	l.fLoad = openOpt("/proc/loadavg")
	l.fMem = openOpt("/proc/meminfo")
	l.fVm = openOpt("/proc/vmstat")
	l.fDisk = openOpt("/proc/diskstats")
	l.fNet = openOpt("/proc/net/dev")
	l.fPsi[0] = openOpt("/proc/pressure/cpu")
	l.fPsi[1] = openOpt("/proc/pressure/memory")
	l.fPsi[2] = openOpt("/proc/pressure/io")
	l.fArc = openOpt("/proc/spl/kstat/zfs/arcstats")
	l.registerFixed()
	l.readCpuName()
	l.openFreq()
	l.nv = loadNvml()
	if l.nv != nil {
		l.nv.Read(0, true)
		l.nvPaged = pageOutNvmlInit()
		names := [12]string{"u", "mu", "mem", "memt", "pw", "pl", "t", "sm", "mclk", "thr", "fan", "ps"}
		l.nvIDs = make([][12]uint32, l.nv.N())
		l.nvSlow = make([]nvSlow, l.nv.N())
		for i := 0; i < l.nv.N(); i++ {
			for k, n := range names {
				sc := uint32(1)
				if k == 4 {
					sc = 10
				}
				l.nvIDs[i][k] = reg.Addf(sc, "g%d.%s", i, n)
			}
		}
	}
	l.rapl.init()
	if l.rapl.mode != raplNone {
		l.id.pkg = reg.Add("p.pkg", 10)
		l.id.core = reg.Add("p.core", 10)
	}
	l.rescan()
	l.lastScan = sys.MonoNs()
	return l, nil
}

// Close releases files and stops the RAPL helper.
func (l *Linux) Close() {
	l.rapl.close()
	for _, f := range []*os.File{l.fStat, l.fLoad, l.fMem, l.fVm, l.fDisk, l.fNet, l.fArc, l.fPsi[0], l.fPsi[1], l.fPsi[2], l.fCpuinfo} {
		if f != nil {
			f.Close()
		}
	}
}

func (l *Linux) Shared() *Shared { return &l.shared }

// NV is the NVML handle (nil without NVIDIA GPUs), for the job tracker.
func (l *Linux) NV() *Nvml { return l.nv }

func (l *Linux) registerFixed() {
	r := l.reg
	l.id.cpu = r.Add("cpu", 10)
	l.id.usr = r.Add("cpu.usr", 1)
	l.id.sys = r.Add("cpu.sys", 1)
	l.id.iow = r.Add("cpu.iow", 1)
	l.id.nice = r.Add("cpu.nice", 1)
	l.id.load1 = r.Add("load1", 100)
	l.id.load5 = r.Add("load5", 100)
	l.id.load15 = r.Add("load15", 100)
	l.id.run = r.Add("procs.run", 1)
	l.id.blk = r.Add("procs.blk", 1)
	l.id.forks = r.Add("forks", 1)
	for i, n := range [6]string{"psi.cpu", "psi.cpu.f", "psi.mem", "psi.mem.f", "psi.io", "psi.io.f"} {
		l.id.psi[i] = r.Add(n, 1)
	}
	l.id.mtotal = r.Add("mem.total", 1)
	l.id.mavail = r.Add("mem.avail", 1)
	l.id.mused = r.Add("mem.used", 1)
	l.id.mcache = r.Add("mem.cache", 1)
	l.id.mfree = r.Add("mem.free", 1)
	l.id.mwired = r.Add("mem.wired", 1)
	l.id.mapp = r.Add("mem.app", 1)
	l.id.swused = r.Add("swap.used", 1)
	l.id.swtotal = r.Add("swap.total", 1)
	l.id.swin = r.Add("swap.in", 1)
	l.id.swout = r.Add("swap.out", 1)
	l.id.majflt = r.Add("majflt", 1)
	l.id.procs = r.Add("procs", 1)
	l.id.ag[0] = r.Add("ag.claude", 1)
	l.id.ag[1] = r.Add("ag.codex", 1)
	l.id.ag[2] = r.Add("ag.node", 1)
	if l.fArc != nil {
		l.id.arc = r.Add("arc.size", 1)
		l.id.archit = r.Add("arc.hit", 1)
	}
}

// readFile rereads a whole /proc or /sys file into the shared buffer (no
// fixed size: the buffer grows). The result aliases l.buf.
func (l *Linux) readFile(f *os.File) (string, bool) {
	if f == nil {
		return "", false
	}
	b, ok := preadAll(f, l.buf)
	l.buf = b[:0]
	if !ok {
		return "", false
	}
	return unsafe.String(unsafe.SliceData(b), len(b)), true
}

// preadAll reads f from offset 0 to EOF into buf (grown as needed).
func preadAll(f *os.File, buf []byte) ([]byte, bool) {
	b := buf[:cap(buf)]
	if len(b) == 0 {
		b = make([]byte, 4096)
	}
	n := 0
	for {
		if n == len(b) {
			nb := make([]byte, 2*len(b))
			copy(nb, b)
			b = nb
		}
		k, err := f.ReadAt(b[n:], int64(n))
		n += k
		if err != nil {
			if isEOF(err) {
				break
			}
			return b[:0], false
		}
		if k == 0 {
			break
		}
	}
	return b[:n], true
}

func readNum(f *os.File) (uint64, bool) {
	if f == nil {
		return 0, false
	}
	var b [64]byte
	n, err := f.ReadAt(b[:], 0)
	if err != nil && !isEOF(err) {
		return 0, false
	}
	return ParseU64(strings.Trim(string(b[:n]), " \n"))
}

func readSigned(f *os.File) (int64, bool) {
	if f == nil {
		return 0, false
	}
	var b [64]byte
	n, err := f.ReadAt(b[:], 0)
	if err != nil && !isEOF(err) {
		return 0, false
	}
	return ParseI64(string(b[:n]))
}

func floorDiv(a, b int64) int64 {
	q := a / b
	if a%b != 0 && (a < 0) != (b < 0) {
		q--
	}
	return q
}

func milliC(v int64) int64 {
	if v > math.MaxInt64-500 {
		v = math.MaxInt64 - 500
	}
	return floorDiv(v+500, 1000)
}

// nameFits: a directory entry name kept whole (NAME_MAX), as Zig's Name.
func nameFits(s string) bool { return len(s) <= 255 }

func (l *Linux) openFreq() {
	for i := 0; ; i++ {
		f := openOpt(fmt.Sprintf("/sys/devices/system/cpu/cpu%d/cpufreq/scaling_cur_freq", i))
		if f == nil {
			break
		}
		l.freq = append(l.freq, f)
	}
	if len(l.freq) == 0 {
		l.fCpuinfo = openOpt("/proc/cpuinfo")
		if l.fCpuinfo == nil {
			return
		}
	}
	l.id.mhz = l.reg.Add("cpu.mhz", 1)
	l.hasMhzID = true
}

func (l *Linux) readMhz() (float64, bool) {
	if len(l.freq) > 0 {
		sum, n := 0.0, 0
		for _, f := range l.freq {
			v, ok := readNum(f)
			if !ok {
				continue
			}
			sum += float64(v)
			n++
		}
		if n == 0 {
			return 0, false
		}
		return sum / float64(n) / 1000, true
	}
	text, ok := l.readFile(l.fCpuinfo)
	if !ok {
		return 0, false
	}
	return ParseCpuinfoMhz(text)
}

// scanCoreTemps maps coretemp "Core K" inputs of package P to the logical
// CPUs whose topology says (package P, core K).
func (l *Linux) scanCoreTemps(hw string) {
	pkg := uint64(0)
	if target, err := os.Readlink("/sys/class/hwmon/" + hw + "/device"); err == nil {
		base := filepath.Base(target)
		if dot := strings.LastIndexByte(base, '.'); dot >= 0 {
			pkg, _ = ParseU64(base[dot+1:])
		}
	}
	for k := 1; k < 256; k++ {
		label, ok := sys.ReadSmall(fmt.Sprintf("/sys/class/hwmon/%s/temp%d_label", hw, k))
		if !ok {
			if k > 2 {
				break
			}
			continue
		}
		core, ok := CoreLabel(label)
		if !ok {
			continue
		}
		f := openOpt(fmt.Sprintf("/sys/class/hwmon/%s/temp%d_input", hw, k))
		if f == nil {
			continue
		}
		slot := len(l.coreTemps)
		l.coreTemps = append(l.coreTemps, coreTemp{f: f})
		for cpu := 0; ; cpu++ {
			topo, ok := ReadCpuTopo("/sys/devices/system/cpu", cpu)
			if !ok {
				break
			}
			if topo.Core != uint64(core) || topo.Pkg != pkg {
				continue
			}
			for len(l.ctOfCpu) <= cpu {
				l.ctOfCpu = append(l.ctOfCpu, -1)
				l.ctIDs = append(l.ctIDs, 0)
			}
			l.ctOfCpu[cpu] = slot
			l.ctIDs[cpu] = l.reg.Addf(1, "t.c.%d", cpu)
		}
	}
}

func (l *Linux) readCpuName() {
	if f := openOpt("/proc/stat"); f != nil {
		if b, ok := preadAll(f, nil); ok {
			l.bootTime, l.hasBoot = ParseBtime(string(b))
		}
		f.Close()
	}
	l.cpuName = "CPU"
	b, err := os.ReadFile("/proc/cpuinfo")
	if err != nil {
		l.cpuName = ""
		return
	}
	it := lineIter{s: string(b)}
	for line, ok := it.next(); ok; line, ok = it.next() {
		if !strings.HasPrefix(line, "model name") {
			continue
		}
		colon := strings.IndexByte(line, ':')
		if colon < 0 {
			continue
		}
		l.cpuName = CleanCpuName(strings.Trim(line[colon+1:], " "))
		return
	}
}

// ------------------------------------------------------------ discovery

func (l *Linux) rescan() {
	l.scanDisks()
	l.scanNets()
	l.scanTemps()
	l.ctScanned = true
	l.scanZram()
	l.scanAmd()
	l.scanSensors()
}

// scanSensors: board temperatures and chassis fans become series (t.board,
// fan.N); a battery gives batt.w. The rest of hwmon is read only for the
// sensors panel.
func (l *Linux) scanSensors() {
	if l.hw == nil {
		l.hw = sensors.NewHwmon()
	}
	l.hw.Scan()
	l.hw.ScanNs = sys.MonoNs()
	l.fanIDs, l.fanItems = l.fanIDs[:0], l.fanItems[:0]
	for i, it := range l.hw.Items {
		if it.Board && !l.hasBoard {
			l.boardID, l.hasBoard = l.reg.Add("t.board", 1), true
		}
		if it.Kind == sensors.KindFan && it.Group == "fans" && len(l.fanIDs) < 16 {
			l.fanIDs = append(l.fanIDs, l.reg.Addf(1, "fan.%d", len(l.fanIDs)))
			l.fanItems = append(l.fanItems, i)
		}
	}
	if !l.hasBatt {
		if _, ok := sensors.LinuxBattery(); ok {
			l.battID, l.hasBatt = l.reg.Add("batt.w", 10), true
		}
	}
}

// sval is a sample value in real units.
func (l *Linux) sval(s *series.Sample, id uint32) sensors.Opt {
	if int(id) >= l.reg.Count() {
		return sensors.Opt{}
	}
	v := s.Get(id)
	if v == codec.Missing {
		return sensors.Opt{}
	}
	return sensors.Some(float64(v) / float64(l.reg.Get(id).Scale))
}

// SensorList is the sensors panel (see docs/PROTOCOL.md, N).
func (l *Linux) SensorList(out *codec.Buf, s *series.Sample) {
	if l.hw == nil {
		l.hw = sensors.NewHwmon()
	}
	l.hw.RefreshAll(sys.MonoNs())
	l.hw.Write(out)
	if l.rapl.mode != raplNone {
		sensors.WriteRow(out, "cpu", "CPU package", "W", l.sval(s, l.id.pkg), sensors.Opt{})
		sensors.WriteRow(out, "cpu", "CPU cores", "W", l.sval(s, l.id.core), sensors.Opt{})
	}
	if l.nv != nil {
		for i := 0; i < l.nv.N(); i++ {
			ids := l.nvIDs[i]
			name := l.nv.DevName(i)
			lb := func(what, def string) string {
				// Zig formats into 96 bytes
				if t := name + " " + what; len(t) <= 96 {
					return t
				}
				return def
			}
			sensors.WriteRow(out, "gpu", lb("temperature", "GPU temperature"), "C", l.sval(s, ids[6]), sensors.Opt{})
			sensors.WriteRow(out, "gpu", lb("fan", "GPU fan"), "%", l.sval(s, ids[10]), sensors.Some(100))
			sensors.WriteRow(out, "gpu", lb("power", "GPU power"), "W", l.sval(s, ids[4]), l.sval(s, ids[5]))
		}
	}
	for _, a := range l.amd {
		if a.apu {
			sensors.WriteRow(out, "power", "APU package", "W", l.sval(s, a.ids[5]), sensors.Opt{})
			sensors.WriteRow(out, "power", "APU CPU", "W", l.sval(s, a.ids[6]), sensors.Opt{})
			sensors.WriteRow(out, "power", "APU SoC", "W", l.sval(s, a.ids[7]), sensors.Opt{})
			sensors.WriteRow(out, "power", "APU GFX", "W", l.sval(s, a.ids[8]), sensors.Opt{})
		}
	}
	if b, ok := sensors.LinuxBattery(); ok {
		b.Write(out)
	}
}

func (l *Linux) scanDisks() {
	names := sys.ListDir("/sys/block")
	if names == nil {
		return
	}
	for _, d := range l.disks {
		d.seen = false
	}
	skip := [...]string{"loop", "ram", "zram", "dm-", "md", "sr", "fd", "nbd"}
outer:
	for _, name := range names {
		if !nameFits(name) {
			continue
		}
		for _, p := range skip {
			if strings.HasPrefix(name, p) {
				continue outer
			}
		}
		if !sys.Exists("/sys/block/" + name + "/device") {
			continue
		}
		d := l.findDisk(name)
		if d == nil {
			if len(l.disks) == maxItems {
				continue
			}
			d = &diskState{name: name}
			d.r = l.reg.Addf(1, "d.%s.r", name)
			d.w = l.reg.Addf(1, "d.%s.w", name)
			d.u = l.reg.Addf(1, "d.%s.u", name)
			l.disks = append(l.disks, d)
		}
		d.seen = true
	}
}

func (l *Linux) findDisk(name string) *diskState {
	for _, d := range l.disks {
		if d.name == name {
			return d
		}
	}
	return nil
}

func (l *Linux) scanNets() {
	names := sys.ListDir("/sys/class/net")
	if names == nil {
		return
	}
	for _, n := range l.nets {
		n.seen = false
	}
	for _, name := range names {
		if !nameFits(name) {
			continue
		}
		var kind string
		base := "/sys/class/net/" + name
		switch {
		case strings.HasPrefix(name, "tailscale"):
			kind = "tailscale"
		case strings.HasPrefix(name, "wg"):
			kind = "vpn"
		case sys.Exists(base + "/device"):
			kind = "ether"
			if sys.Exists(base+"/wireless") || sys.Exists(base+"/phy80211") {
				kind = "wifi"
			}
		default:
			continue
		}
		n := l.findNet(name)
		if n == nil {
			if len(l.nets) == maxItems {
				continue
			}
			n = &netState{name: name, kind: kind}
			n.rx = l.reg.Addf(1, "n.%s.rx", name)
			n.tx = l.reg.Addf(1, "n.%s.tx", name)
			n.rxt = l.reg.Addf(1, "n.%s.rxtot", name)
			n.txt = l.reg.Addf(1, "n.%s.txtot", name)
			l.nets = append(l.nets, n)
		}
		n.seen = true
	}
}

func (l *Linux) findNet(name string) *netState {
	for _, n := range l.nets {
		if n.name == name {
			return n
		}
	}
	return nil
}

func (l *Linux) addTemp(name, path string) {
	if !nameFits(name) {
		return
	}
	for _, t := range l.temps {
		if t.name == name {
			return
		}
	}
	if len(l.temps) == maxItems {
		return
	}
	f := openOpt(path)
	if f == nil {
		return
	}
	l.temps = append(l.temps, &tempState{name: name, f: f, id: l.reg.Addf(1, "t.%s", name)})
}

func (l *Linux) scanTemps() {
	hws := sys.ListDir("/sys/class/hwmon")
	nvmeN := 0
	for _, hw := range hws {
		dir := "/sys/class/hwmon/" + hw
		name, ok := sys.ReadSmall(dir + "/name")
		if !ok {
			continue
		}
		switch name {
		case "k10temp", "zenpower":
			l.addTemp("cpu", dir+"/temp1_input")
		case "coretemp":
			l.addTemp("cpu", dir+"/temp1_input")
			if !l.ctScanned {
				l.scanCoreTemps(hw)
			}
		case "nvme":
			devName := ""
			if target, err := os.Readlink(dir + "/device"); err == nil {
				devName = target[strings.LastIndexByte(target, '/')+1:]
			}
			key := devName
			if !strings.HasPrefix(devName, "nvme") {
				key = fmt.Sprintf("nvme%d", nvmeN)
			}
			nvmeN++
			l.addTemp(key, dir+"/temp1_input")
		case "drivetemp":
			blocks := sys.ListDir(dir + "/device/block")
			if len(blocks) == 0 {
				continue
			}
			l.addTemp(blocks[0], dir+"/temp1_input")
		}
	}
}

func (l *Linux) scanZram() {
	if len(l.zram) > 0 {
		return
	}
	for _, name := range sys.ListDir("/sys/block") {
		if !strings.HasPrefix(name, "zram") || len(l.zram) == 8 {
			continue
		}
		if f := openOpt("/sys/block/" + name + "/mm_stat"); f != nil {
			l.zram = append(l.zram, f)
		}
	}
	if len(l.zram) > 0 {
		l.id.zorig = l.reg.Add("zram.orig", 1)
		l.id.zmem = l.reg.Add("zram.mem", 1)
	}
}

func (l *Linux) scanAmd() {
	if len(l.amd) > 0 {
		return
	}
	for _, card := range sys.ListDir("/sys/class/drm") {
		if !strings.HasPrefix(card, "card") || strings.IndexByte(card, '-') >= 0 {
			continue
		}
		if len(l.amd) == 4 {
			break
		}
		dev := "/sys/class/drm/" + card + "/device"
		vendor, ok := sys.ReadSmall(dev + "/vendor")
		if !ok || vendor != "0x1002" {
			continue
		}
		a := &amdState{}
		a.busy = openOpt(dev + "/gpu_busy_percent")
		a.vram = openOpt(dev + "/mem_info_vram_used")
		a.gtt = openOpt(dev + "/mem_info_gtt_used")
		a.metrics = openOpt(dev + "/gpu_metrics")
		if s, ok := sys.ReadSmall(dev + "/mem_info_vram_total"); ok {
			a.vramTotal, _ = ParseU64(s)
		}
		if s, ok := sys.ReadSmall(dev + "/mem_info_gtt_total"); ok {
			a.gttTotal, _ = ParseU64(s)
		}
		a.apu = a.vramTotal <= 2<<30
		hdir := dev + "/hwmon"
		if hs := sys.ListDir(hdir); len(hs) > 0 {
			h := hdir + "/" + hs[0]
			a.power = openOpt(h + "/power1_average")
			if a.power == nil {
				a.power = openOpt(h + "/power1_input")
			}
			a.temp = openOpt(h + "/temp1_input")
		}
		i := len(l.amd)
		for k, n := range [10]string{"u", "vram", "vramt", "gtt", "gttt", "pw", "", "", "", "t"} {
			if n == "" {
				continue
			}
			sc := uint32(1)
			if k == 5 {
				sc = 10
			}
			a.ids[k] = l.reg.Addf(sc, "a%d.%s", i, n)
		}
		if a.apu {
			// the APU's package power goes to p.apu; a<i>.pw carries the
			// graphics share from gpu_metrics (Zig left it always empty)
			a.gpuPw = a.ids[5]
			a.ids[5] = l.reg.Add("p.apu", 10)
			a.ids[6] = l.reg.Add("p.apu.cpu", 10)
			a.ids[7] = l.reg.Add("p.apu.soc", 10)
			a.ids[8] = l.reg.Add("p.apu.gfx", 10)
		}
		l.amd = append(l.amd, a)
	}
}

// ------------------------------------------------------------ sampling

func u64sub(a, b uint64) uint64 {
	if a < b {
		return 0
	}
	return a - b
}

// Sample implements Collector.
func (l *Linux) Sample(s *series.Sample) error {
	nowNs := sys.MonoNs()
	pt := nowNs
	if nowNs-l.lastScan >= rescanNs {
		l.rescan()
		l.lastScan = nowNs
	}
	dt := 0.0
	if l.prevNs != 0 {
		dt = float64(nowNs-l.prevNs) / 1e9
	}
	l.shared.DtS = dt
	l.shared.BusyUs = 0 // never carry a stale figure past a failed read
	id := &l.id

	// CPU
	if text, ok := l.readFile(l.fStat); ok {
		st := ParseStat(text, &l.coresCur)
		for i := l.ncores; i < st.Ncores; i++ {
			if i >= len(l.coreIDs) {
				l.coreIDs = append(l.coreIDs, l.reg.Addf(1, "c.%d", i))
			}
		}
		if l.hasTotal {
			if sp, ok := CpuSplitOf(l.totalPrev, st.Total); ok {
				s.SetF(id.cpu, 10, sp.Busy)
				s.SetF(id.usr, 1, sp.Usr)
				s.SetF(id.sys, 1, sp.Sys)
				s.SetF(id.iow, 1, sp.Iow)
				s.SetF(id.nice, 1, sp.Nice)
				busy := 0.0
				for k := 0; k < 8; k++ {
					if k == 3 || k == 4 {
						continue
					}
					busy += float64(u64sub(st.Total[k], l.totalPrev[k]))
				}
				l.shared.BusyUs = busy * (1e6 / userHz)
			}
		}
		if st.Ncores == l.ncores {
			for i := 0; i < st.Ncores; i++ {
				if sp, ok := CpuSplitOf(l.coresPrev[i], l.coresCur[i]); ok {
					s.SetF(l.coreIDs[i], 1, sp.Busy)
				}
			}
		}
		l.totalPrev, l.hasTotal = st.Total, true
		l.ncores = st.Ncores
		l.coresPrev, l.coresCur = l.coresCur, l.coresPrev
		s.Set(id.run, ToI64(st.ProcsRunning))
		s.Set(id.blk, ToI64(st.ProcsBlocked))
		if l.hasForks && dt > 0 {
			s.SetF(id.forks, 1, Sig(float64(u64sub(st.Forks, l.forksPrev))/dt, 2))
		}
		l.forksPrev, l.hasForks = st.Forks, true
	}
	if text, ok := l.readFile(l.fLoad); ok {
		if v, ok := ParseLoad(text); ok {
			s.SetF(id.load1, 100, v[0])
			s.SetF(id.load5, 100, v[1])
			s.SetF(id.load15, 100, v[2])
		}
	}
	l.mark(5, &pt)

	// PSI: % of the interval stalled, from the total= counters
	for k := 0; k < 3; k++ {
		text, ok := l.readFile(l.fPsi[k])
		if !ok {
			continue
		}
		p := ParsePressure(text)
		cur := [2]uint64{p.SomeUs, p.FullUs}
		has := [2]bool{p.HasSome, p.HasFull}
		for j := 0; j < 2; j++ {
			if has[j] && l.psiHas[k][j] && dt > 0 {
				s.SetF(id.psi[k*2+j], 1, min(100, float64(u64sub(cur[j], l.psiPrev[k][j]))/(dt*1e4)))
			}
			l.psiPrev[k][j], l.psiHas[k][j] = cur[j], has[j]
		}
	}
	l.mark(6, &pt)

	// memory
	var mi MemInfo
	haveMi := false
	if text, ok := l.readFile(l.fMem); ok {
		mi, haveMi = ParseMeminfo(text), true
		mib := func(kb uint64) int64 { return int64(SatAdd(kb, 512) / 1024) }
		s.Set(id.mtotal, mib(mi.Total))
		s.Set(id.mavail, mib(mi.Available))
		s.Set(id.mused, mib(u64sub(mi.Total, mi.Available)))
		s.Set(id.mcache, mib(SatAdd(SatAdd(mi.Buffers, mi.Cached), mi.SReclaimable)))
		s.Set(id.swtotal, mib(mi.SwapTotal))
		s.Set(id.swused, mib(u64sub(mi.SwapTotal, mi.SwapFree)))
		s.Set(id.mfree, mib(mi.Free))
		s.Set(id.mwired, mib(mi.Wired()))
	}
	if text, ok := l.readFile(l.fVm); ok {
		v := ParseVmstat(text)
		if l.hasVm && dt > 0 {
			p := l.vmPrev
			s.SetF(id.swin, 1, Sig(float64(u64sub(v.Pswpin, p.Pswpin))/dt, 2))
			s.SetF(id.swout, 1, Sig(float64(u64sub(v.Pswpout, p.Pswpout))/dt, 2))
			s.SetF(id.majflt, 1, Sig(float64(u64sub(v.Pgmajfault, p.Pgmajfault))/dt, 2))
		}
		l.vmPrev, l.hasVm = v, true
	}
	var zramKb uint64
	if len(l.zram) > 0 {
		var orig, used uint64
		for _, f := range l.zram {
			text, ok := l.readFile(f)
			if !ok {
				continue
			}
			mm, ok := ParseMmStat(text)
			if !ok {
				continue
			}
			orig = SatAdd(orig, mm[0])
			used = SatAdd(used, mm[2])
		}
		s.Set(id.zorig, int64(orig>>20))
		s.Set(id.zmem, int64(used>>20))
		zramKb = used >> 10
	}
	// app = used - wired - compressed (zram), as macOS splits it
	if haveMi {
		s.Set(id.mapp, int64(SatAdd(u64sub(u64sub(u64sub(mi.Total, mi.Available), mi.Wired()), zramKb), 512)/1024))
	}
	if l.fArc != nil {
		if text, ok := l.readFile(l.fArc); ok {
			a := ParseArcstats(text)
			s.Set(id.arc, int64(a.Size>>20))
			if l.hasArc {
				h := u64sub(a.Hits, l.arcPrev.Hits)
				m := u64sub(a.Misses, l.arcPrev.Misses)
				if SatAdd(h, m) > 0 {
					s.SetF(id.archit, 1, 100*float64(h)/float64(SatAdd(h, m)))
				}
			}
			l.arcPrev, l.hasArc = a, true
		}
	}
	l.mark(7, &pt)

	// disks
	if text, ok := l.readFile(l.fDisk); ok {
		l.disksBuf = Diskstats(text, l.disksBuf)
		for _, d := range l.disksBuf {
			ds := l.findDisk(d.Name)
			if ds == nil || !ds.seen {
				continue
			}
			cur := [3]uint64{d.RdSectors, d.WrSectors, d.IoMs}
			if ds.hasPrev && dt > 0 {
				p := ds.prev
				s.SetF(ds.r, 1, Sig(float64(u64sub(cur[0], p[0]))*0.5/dt, 2))
				s.SetF(ds.w, 1, Sig(float64(u64sub(cur[1], p[1]))*0.5/dt, 2))
				s.SetF(ds.u, 1, min(100, float64(u64sub(cur[2], p[2]))/10/dt))
			}
			ds.prev, ds.hasPrev = cur, true
		}
	}
	// network
	if text, ok := l.readFile(l.fNet); ok {
		l.netsBuf = Netdev(text, l.netsBuf)
		for _, n := range l.netsBuf {
			ns := l.findNet(n.Name)
			if ns == nil || !ns.seen {
				continue
			}
			if ns.hasPrev && dt > 0 && n.Rx >= ns.prev[0] && n.Tx >= ns.prev[1] {
				s.SetF(ns.rx, 1, Sig(float64(n.Rx-ns.prev[0])/1024/dt, 2))
				s.SetF(ns.tx, 1, Sig(float64(n.Tx-ns.prev[1])/1024/dt, 2))
			}
			ns.prev, ns.hasPrev = [2]uint64{n.Rx, n.Tx}, true
			s.Set(ns.rxt, int64(n.Rx>>20))
			s.Set(ns.txt, int64(n.Tx>>20))
		}
	}
	l.mark(8, &pt)

	// temperatures (millidegrees). Only the CPU sensor every sample: NVMe and
	// drive sensors issue device commands, so they refresh every 10 s.
	slowTick := due(l.lastSlowDev, nowNs, slowDevNs)
	for _, t := range l.temps {
		if slowTick || !t.hasLast || t.name == "cpu" {
			if v, ok := readSigned(t.f); ok {
				t.last, t.hasLast = milliC(v), true
			}
		}
		if t.hasLast {
			s.Set(t.id, t.last)
		}
	}
	if due(l.lastMedium, nowNs, mediumNs) {
		l.lastMedium = nowNs
		for k := range l.coreTemps {
			v, ok := readSigned(l.coreTemps[k].f)
			l.coreTemps[k].last, l.coreTemps[k].hasLast = milliC(v), ok
		}
		if len(l.freq) > 0 || l.fCpuinfo != nil {
			l.mhzLast, l.hasMhz = l.readMhz()
		}
	}
	if len(l.coreTemps) > 0 {
		for cpu := 0; cpu < min(l.ncores, len(l.ctOfCpu)); cpu++ {
			slot := l.ctOfCpu[cpu]
			if slot >= 0 && l.coreTemps[slot].hasLast {
				s.Set(l.ctIDs[cpu], l.coreTemps[slot].last)
			}
		}
	}
	if l.hasMhz && l.hasMhzID {
		s.SetF(id.mhz, 1, l.mhzLast)
	}
	if l.hw != nil {
		if slowTick {
			l.hw.RefreshStored()
		}
		if l.hasBoard {
			if v := l.hw.BoardMax(); v.Ok {
				s.Set(l.boardID, int64(math.Round(v.V)))
			}
		}
		for k, it := range l.fanItems {
			if it < len(l.hw.Items) && l.hw.Items[it].Value.Ok {
				s.Set(l.fanIDs[k], int64(math.Round(l.hw.Items[it].Value.V)))
			}
		}
	}
	if l.hasBatt {
		if b, ok := sensors.LinuxBattery(); ok && b.Watts.Ok {
			s.SetF(l.battID, 10, b.Watts.V)
		}
	}
	l.mark(0, &pt)

	// RAPL
	if l.rapl.mode != raplNone {
		w, ok := l.rapl.watts(nowNs)
		if ok[0] {
			s.SetF(id.pkg, 10, w[0])
		}
		if ok[1] {
			s.SetF(id.core, 10, w[1])
		}
		l.shared.PkgW, l.shared.HasPkg = w[0], ok[0]
	} else {
		l.shared.HasPkg = false
	}
	l.mark(1, &pt)

	// NVIDIA
	if l.nv != nil {
		for i := 0; i < l.nv.N(); i++ {
			g := l.nv.Read(i, slowTick)
			ids := l.nvIDs[i]
			// hold the slow fields between refreshes
			if slowTick {
				l.nvSlow[i] = nvSlow{g.LimitW, float64(g.Fan), float64(g.Pstate), g.HasLimit, g.HasFan, g.HasPstate}
			} else {
				sl := l.nvSlow[i]
				g.LimitW, g.HasLimit = sl.limit, sl.hasLimit
				if sl.hasFan {
					g.Fan, g.HasFan = int64(sl.fan), true
				}
				if sl.hasPstate {
					g.Pstate, g.HasPstate = int64(sl.pstate), true
				}
			}
			if g.HasUtil {
				s.Set(ids[0], g.Util)
				s.Set(ids[1], g.MemUtil)
			}
			if g.HasMem {
				s.Set(ids[2], int64(g.MemUsed>>20))
				s.Set(ids[3], int64(g.MemTotal>>20))
			}
			if g.HasPower {
				s.SetF(ids[4], 10, g.PowerW)
			}
			if i < MaxGpus {
				l.shared.GpuW[i], l.shared.HasGpu[i] = g.PowerW, g.HasPower
			}
			if g.HasLimit {
				s.SetF(ids[5], 1, g.LimitW)
			}
			if g.HasTemp {
				s.Set(ids[6], g.Temp)
			}
			if g.HasSm {
				s.Set(ids[7], g.SmMhz)
			}
			if g.HasMclk {
				s.Set(ids[8], g.MemMhz)
			}
			if g.HasReasons {
				s.Set(ids[9], int64(g.Reasons&0x7fffffff))
			}
			if g.HasFan {
				s.Set(ids[10], g.Fan)
			}
			if g.HasPstate {
				s.Set(ids[11], g.Pstate)
			}
		}
	}
	l.mark(2, &pt)

	// AMD
	for _, a := range l.amd {
		if v, ok := readNum(a.busy); ok {
			s.Set(a.ids[0], ToI64(v))
		}
		if v, ok := readNum(a.vram); ok {
			s.Set(a.ids[1], int64(v>>20))
		}
		s.Set(a.ids[2], int64(a.vramTotal>>20))
		if v, ok := readNum(a.gtt); ok {
			s.Set(a.ids[3], int64(v>>20))
		}
		s.Set(a.ids[4], int64(a.gttTotal>>20))
		if v, ok := readSigned(a.temp); ok {
			s.Set(a.ids[9], milliC(v))
		}
		pw, hasPw := 0.0, false
		if v, ok := readNum(a.power); ok {
			pw, hasPw = float64(v)/1e6, true
		}
		if a.apu && a.metrics != nil {
			var mb [512]byte
			n, _ := a.metrics.ReadAt(mb[:], 0)
			if sp, ok := ParseGpuMetricsV2(mb[:max(n, 0)]); ok {
				if sp.HasSocket {
					pw, hasPw = sp.Socket, true
				}
				s.SetF(a.ids[6], 10, sp.Cpu)
				if sp.HasGfx {
					s.SetF(a.ids[8], 10, sp.Gfx)
					s.SetF(a.gpuPw, 10, sp.Gfx)
					s.SetF(a.ids[7], 10, max(0, sp.Soc-sp.Gfx))
				} else {
					s.SetF(a.ids[7], 10, sp.Soc)
				}
			}
		}
		if hasPw {
			s.SetF(a.ids[5], 10, pw)
		}
	}
	l.mark(3, &pt)
	if slowTick {
		l.lastSlowDev = nowNs
	}
	l.fs.Sample(l.reg, s, nowNs)
	// sparse: process and agent counts
	if due(l.lastSlow, nowNs, slowNs) {
		l.lastSlow = nowNs
		l.scanProcs(s)
	}
	l.mark(4, &pt)
	l.prevNs = nowNs
	return nil
}

func (l *Linux) scanProcs(s *series.Sample) {
	names := sys.ListDir("/proc")
	if names == nil {
		return
	}
	var total int64
	var ag [3]int64
	var cb [64]byte
	for _, name := range names {
		if name == "" || name[0] < '0' || name[0] > '9' {
			continue
		}
		total++
		// one read of comm with plain system calls (os.Open costs four more
		// per process, see sys.OpenRead)
		comm, ok := sys.ReadOnce("/proc/"+name+"/comm", cb[:])
		if !ok {
			continue
		}
		if k := AgentKind(strings.Trim(unsafe.String(unsafe.SliceData(comm), len(comm)), " \t\r\n")); k >= 0 {
			ag[k]++
		}
	}
	s.Set(l.id.procs, total)
	for k := 0; k < 3; k++ {
		s.Set(l.id.ag[k], ag[k])
	}
}

// Info implements Collector: the host description (PROTOCOL.md "Info keys").
func (l *Linux) Info(b *codec.Buf) {
	b.String("os=linux\n")
	l.fs.Info(b)
	fmt.Fprintf(bufW{b}, "cpu=%s\ncores=%d\n", l.cpuName, l.ncores)
	if l.hasBoot {
		fmt.Fprintf(bufW{b}, "boot=%d\n", l.bootTime)
	}
	if l.nv != nil {
		for i := 0; i < l.nv.N(); i++ {
			fmt.Fprintf(bufW{b}, "gpu.g%d=%s\n", i, l.nv.DevName(i))
		}
	}
	for i, a := range l.amd {
		kind := "Radeon"
		if a.apu {
			kind = "Radeon (integrated)"
		}
		fmt.Fprintf(bufW{b}, "gpu.a%d=%s\n", i, kind)
	}
	for _, n := range l.nets {
		fmt.Fprintf(bufW{b}, "if.%s=%s\n", n.name, n.kind)
		if a, ok := sys.IPv4Of(n.name); ok {
			fmt.Fprintf(bufW{b}, "addr.%s=%s\n", n.name, a)
		}
	}
	if l.rapl.problem != "" && l.rapl.mode == raplNone {
		fmt.Fprintf(bufW{b}, "note.rapl=%s\n", l.rapl.problem)
	}
	switch l.rapl.mode {
	case raplHelper:
		if l.rapl.legacy {
			b.String("rapl=helper-legacy\n")
		} else {
			b.String("rapl=helper\n")
		}
	case raplDirect:
		b.String("rapl=direct\n")
	}
	if l.hw != nil {
		for k, it := range l.fanItems {
			fmt.Fprintf(bufW{b}, "fan.%d=%s\n", k, l.hw.Items[it].Label)
			if mx := l.hw.Items[it].Max; mx.Ok {
				b.String("fan." + strconv.Itoa(k) + ".max=" + sys.ZF(mx.V, 0) + "\n")
			}
		}
	}
	b.String("sensors=1\n")
	if l.nvPaged > 0 {
		fmt.Fprintf(bufW{b}, "nvml_paged_kib=%d\n", l.nvPaged/1024)
	}
}

// bufW adapts codec.Buf to io.Writer.
type bufW struct{ b *codec.Buf }

func (w bufW) Write(p []byte) (int, error) { w.b.Bytes(p); return len(p), nil }
