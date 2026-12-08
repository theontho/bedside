package collect

// Allocation-light parsers for /proc and /sys text (parse.zig). They are
// OS-neutral so they can be unit-tested anywhere; the job tracker uses the
// cgroup ones.

import (
	"encoding/binary"
	"math"
	"os"
	"strconv"
	"strings"
)

// ParseU64 parses a decimal unsigned integer.
func ParseU64(s string) (uint64, bool) {
	v, err := strconv.ParseUint(s, 10, 64)
	return v, err == nil
}

// ParseI64 parses a decimal integer after trimming spaces and newlines.
func ParseI64(s string) (int64, bool) {
	v, err := strconv.ParseInt(strings.Trim(s, " \n\t"), 10, 64)
	return v, err == nil
}

// Sig rounds v to `digits` significant figures (0 for v <= 0 or NaN).
func Sig(v float64, digits int) float64 {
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

// Fields splits on spaces and tabs (Zig tokenizeAny " \t").
func Fields(line string) []string {
	return strings.FieldsFunc(line, func(r rune) bool { return r == ' ' || r == '\t' })
}

// fieldIter walks space/tab separated fields without allocating.
type fieldIter struct{ s string }

func (f *fieldIter) next() (string, bool) {
	s := f.s
	i := 0
	for i < len(s) && (s[i] == ' ' || s[i] == '\t') {
		i++
	}
	if i == len(s) {
		f.s = ""
		return "", false
	}
	j := i
	for j < len(s) && s[j] != ' ' && s[j] != '\t' {
		j++
	}
	f.s = s[j:]
	return s[i:j], true
}

// lineIter splits on '\n' like Zig's splitScalar (a trailing empty line included).
type lineIter struct {
	s    string
	done bool
}

func (l *lineIter) next() (string, bool) {
	if l.done {
		return "", false
	}
	if i := strings.IndexByte(l.s, '\n'); i >= 0 {
		line := l.s[:i]
		l.s = l.s[i+1:]
		return line, true
	}
	l.done = true
	return l.s, true
}

// ---------------------------------------------------------------- /proc/stat

// CpuTicks: user nice system idle iowait irq softirq steal.
type CpuTicks [8]uint64

type Stat struct {
	Total        CpuTicks
	Ncores       int
	ProcsRunning uint64
	ProcsBlocked uint64
	Forks        uint64
}

// ParseStat parses /proc/stat; per-core ticks are appended to *cores
// (which is reset first), with no limit on the core count.
func ParseStat(text string, cores *[]CpuTicks) Stat {
	var st Stat
	*cores = (*cores)[:0]
	it := lineIter{s: text}
	for line, ok := it.next(); ok; line, ok = it.next() {
		switch {
		case strings.HasPrefix(line, "cpu"):
			f := fieldIter{s: line}
			name, ok := f.next()
			if !ok {
				continue
			}
			var t CpuTicks
			for i := range t {
				x, _ := f.next()
				t[i], _ = ParseU64(orStr(x, "0"))
			}
			if len(name) == 3 {
				st.Total = t
			} else {
				*cores = append(*cores, t)
				st.Ncores++
			}
		case strings.HasPrefix(line, "procs_running "):
			st.ProcsRunning, _ = ParseU64(line[14:])
		case strings.HasPrefix(line, "procs_blocked "):
			st.ProcsBlocked, _ = ParseU64(line[14:])
		case strings.HasPrefix(line, "processes "):
			st.Forks, _ = ParseU64(line[10:])
		}
	}
	return st
}

func orStr(s, d string) string {
	if s == "" {
		return d
	}
	return s
}

type CpuSplit struct{ Busy, Usr, Sys, Iow, Nice, Steal float64 }

// CpuSplitOf computes percentages between two tick snapshots.
func CpuSplitOf(prev, cur CpuTicks) (CpuSplit, bool) {
	var d [8]float64
	total := 0.0
	for i := range d {
		if cur[i] >= prev[i] {
			d[i] = float64(cur[i] - prev[i])
		}
		total += d[i]
	}
	if total <= 0 {
		return CpuSplit{}, false
	}
	k := 100 / total
	return CpuSplit{
		Busy:  (total - d[3] - d[4]) * k,
		Usr:   d[0] * k,
		Sys:   (d[2] + d[5] + d[6]) * k,
		Iow:   d[4] * k,
		Nice:  d[1] * k,
		Steal: d[7] * k,
	}, true
}

// ---------------------------------------------------------------- meminfo

// MemInfo values are kB.
type MemInfo struct {
	Total, Free, Available, Buffers, Cached, SReclaimable            uint64
	SwapTotal, SwapFree, SUnreclaim, KernelStack, PageTables, Percpu uint64
}

// Wired is kernel memory that cannot be reclaimed (kB).
func (m MemInfo) Wired() uint64 {
	return SatAdd(SatAdd(SatAdd(m.SUnreclaim, m.KernelStack), m.PageTables), m.Percpu)
}

// SatAdd is a + b, saturating at the u64 maximum.
func SatAdd(a, b uint64) uint64 {
	if a+b < a {
		return math.MaxUint64
	}
	return a + b
}

// ToI64 converts a counter to int64, saturating.
func ToI64(v uint64) int64 { return int64(min(v, math.MaxInt64)) }

// WrapDelta is the increase of a counter that wraps at max (RAPL
// energy_uj): a counter that went down wrapped once, unless the range is
// unknown or the previous value lies above the stated maximum (then the
// delta is unknown: 0).
func WrapDelta(cur, prev, max uint64) uint64 {
	if cur >= prev {
		return cur - prev
	}
	if max == 0 || prev > max {
		return 0
	}
	return SatAdd(cur, max-prev)
}

// Topo is a logical CPU's core_id and physical_package_id.
type Topo struct{ Core, Pkg uint64 }

// ReadCpuTopo reads the topology of logical CPU cpu under root (normally
// /sys/devices/system/cpu); false past the last CPU (no core_id). The
// package is 0 when absent; an unparsable core_id is 999999 as in Zig.
func ReadCpuTopo(root string, cpu int) (Topo, bool) {
	dir := root + "/cpu" + strconv.Itoa(cpu) + "/topology/"
	cid, err := os.ReadFile(dir + "core_id")
	if err != nil {
		return Topo{}, false
	}
	t := Topo{Core: 999999}
	if v, ok := ParseU64(strings.Trim(string(cid), " \t\r\n")); ok {
		t.Core = v
	}
	if pid, err := os.ReadFile(dir + "physical_package_id"); err == nil {
		t.Pkg, _ = ParseU64(strings.Trim(string(pid), " \t\r\n"))
	}
	return t, true
}

// Utf8Prefix is the longest prefix of s of at most max bytes that does not
// end inside a UTF-8 sequence (Zig sys.utf8Prefix).
func Utf8Prefix(s string, max int) string {
	if len(s) <= max {
		return s
	}
	n := max
	for n > 0 && s[n]&0xC0 == 0x80 {
		n--
	}
	return s[:n]
}

func ParseMeminfo(text string) MemInfo {
	var m MemInfo
	it := lineIter{s: text}
	for line, ok := it.next(); ok; line, ok = it.next() {
		colon := strings.IndexByte(line, ':')
		if colon < 0 {
			continue
		}
		f := fieldIter{s: line[colon+1:]}
		x, ok := f.next()
		if !ok {
			continue
		}
		v, ok := ParseU64(x)
		if !ok {
			continue
		}
		switch line[:colon] {
		case "MemTotal":
			m.Total = v
		case "MemFree":
			m.Free = v
		case "MemAvailable":
			m.Available = v
		case "Buffers":
			m.Buffers = v
		case "Cached":
			m.Cached = v
		case "SReclaimable":
			m.SReclaimable = v
		case "SwapTotal":
			m.SwapTotal = v
		case "SwapFree":
			m.SwapFree = v
		case "SUnreclaim":
			m.SUnreclaim = v
		case "KernelStack":
			m.KernelStack = v
		case "PageTables":
			m.PageTables = v
		case "Percpu":
			m.Percpu = v
		}
	}
	return m
}

// ---------------------------------------------------------------- vmstat

type VmStat struct{ Pswpin, Pswpout, Pgmajfault uint64 }

func ParseVmstat(text string) VmStat {
	var v VmStat
	it := lineIter{s: text}
	for line, ok := it.next(); ok; line, ok = it.next() {
		f := fieldIter{s: line}
		k, ok := f.next()
		if !ok {
			continue
		}
		x, ok := f.next()
		if !ok {
			continue
		}
		n, ok := ParseU64(x)
		if !ok {
			continue
		}
		switch k {
		case "pswpin":
			v.Pswpin = n
		case "pswpout":
			v.Pswpout = n
		case "pgmajfault":
			v.Pgmajfault = n
		}
	}
	return v
}

// ---------------------------------------------------------------- pressure

type Pressure struct {
	SomeUs, FullUs   uint64
	HasSome, HasFull bool
	SomeAvg10        float64
	HasAvg10         bool
}

// ParsePressure parses /proc/pressure/* or a cgroup's *.pressure.
func ParsePressure(text string) Pressure {
	var p Pressure
	it := lineIter{s: text}
	for line, ok := it.next(); ok; line, ok = it.next() {
		f := fieldIter{s: line}
		kind, ok := f.next()
		if !ok {
			continue
		}
		var total uint64
		hasTotal := false
		var avg10 float64
		hasAvg := false
		for kv, ok := f.next(); ok; kv, ok = f.next() {
			if strings.HasPrefix(kv, "total=") {
				total, hasTotal = ParseU64(kv[6:])
			}
			if strings.HasPrefix(kv, "avg10=") {
				x, err := strconv.ParseFloat(kv[6:], 64)
				avg10, hasAvg = x, err == nil
			}
		}
		switch kind {
		case "some":
			p.SomeUs, p.HasSome = total, hasTotal
			p.SomeAvg10, p.HasAvg10 = avg10, hasAvg
		case "full":
			p.FullUs, p.HasFull = total, hasTotal
		}
	}
	return p
}

// ---------------------------------------------------------------- diskstats / net

type Disk struct {
	Name                       string
	RdSectors, WrSectors, IoMs uint64
}

// Diskstats parses /proc/diskstats (lines with fewer than 14 fields skipped).
func Diskstats(text string, out []Disk) []Disk {
	out = out[:0]
	it := lineIter{s: text}
	for line, ok := it.next(); ok; line, ok = it.next() {
		f := fieldIter{s: line}
		var cols [14]string
		n := 0
		for n < 14 {
			x, ok := f.next()
			if !ok {
				break
			}
			cols[n] = x
			n++
		}
		if n < 14 {
			continue
		}
		r, _ := ParseU64(cols[5])
		w, _ := ParseU64(cols[9])
		io, _ := ParseU64(cols[12])
		out = append(out, Disk{Name: cols[2], RdSectors: r, WrSectors: w, IoMs: io})
	}
	return out
}

type Net struct {
	Name   string
	Rx, Tx uint64
}

// Netdev parses /proc/net/dev.
func Netdev(text string, out []Net) []Net {
	out = out[:0]
	it := lineIter{s: text}
	for line, ok := it.next(); ok; line, ok = it.next() {
		colon := strings.IndexByte(line, ':')
		if colon < 0 {
			continue
		}
		name := strings.Trim(line[:colon], " ")
		f := fieldIter{s: line[colon+1:]}
		var cols [9]uint64
		n := 0
		for n < 9 {
			x, ok := f.next()
			if !ok {
				break
			}
			cols[n], _ = ParseU64(x)
			n++
		}
		if n < 9 {
			continue
		}
		out = append(out, Net{Name: name, Rx: cols[0], Tx: cols[8]})
	}
	return out
}

// ---------------------------------------------------------------- zfs / zram / misc

type Arc struct{ Size, Hits, Misses uint64 }

func ParseArcstats(text string) Arc {
	var a Arc
	it := lineIter{s: text}
	for line, ok := it.next(); ok; line, ok = it.next() {
		f := fieldIter{s: line}
		k, ok1 := f.next()
		_, ok2 := f.next()
		x, ok3 := f.next()
		if !ok1 || !ok2 || !ok3 {
			continue
		}
		v, ok := ParseU64(x)
		if !ok {
			continue
		}
		switch k {
		case "size":
			a.Size = v
		case "hits":
			a.Hits = v
		case "misses":
			a.Misses = v
		}
	}
	return a
}

// ParseMmStat: zram mm_stat (orig_data_size, compr_data_size, mem_used_total) bytes.
func ParseMmStat(text string) ([3]uint64, bool) {
	var out [3]uint64
	f := fieldIter{s: text}
	for i := range out {
		x, ok := f.next()
		if !ok {
			return out, false
		}
		v, ok := ParseU64(x)
		if !ok {
			return out, false
		}
		out[i] = v
	}
	return out, true
}

// ParseLoad: 1, 5 and 15-minute load averages from /proc/loadavg.
func ParseLoad(text string) ([3]float64, bool) {
	var out [3]float64
	f := fieldIter{s: text}
	for i := range out {
		x, ok := f.next()
		if !ok {
			return out, false
		}
		v, err := strconv.ParseFloat(x, 64)
		if err != nil {
			return out, false
		}
		out[i] = v
	}
	return out, true
}

// ParseBtime: "btime N" from /proc/stat.
func ParseBtime(text string) (int64, bool) {
	it := lineIter{s: text}
	for line, ok := it.next(); ok; line, ok = it.next() {
		if strings.HasPrefix(line, "btime ") {
			return ParseI64(line[6:])
		}
	}
	return 0, false
}

// ParseCpuinfoMhz averages "cpu MHz" over /proc/cpuinfo processors.
func ParseCpuinfoMhz(text string) (float64, bool) {
	sum, n := 0.0, 0
	it := lineIter{s: text}
	for line, ok := it.next(); ok; line, ok = it.next() {
		if !strings.HasPrefix(line, "cpu MHz") {
			continue
		}
		colon := strings.IndexByte(line, ':')
		if colon < 0 {
			continue
		}
		v, err := strconv.ParseFloat(strings.Trim(line[colon+1:], " \t"), 64)
		if err != nil {
			continue
		}
		sum += v
		n++
	}
	if n == 0 {
		return 0, false
	}
	return sum / float64(n), true
}

// CoreLabel: coretemp label "Core 7" -> 7.
func CoreLabel(label string) (uint32, bool) {
	l := strings.Trim(label, " \n")
	if !strings.HasPrefix(l, "Core ") {
		return 0, false
	}
	v, err := strconv.ParseUint(l[5:], 10, 32)
	return uint32(v), err == nil
}

// ApuSplit is the APU power split from gpu_metrics v2.x (watts).
type ApuSplit struct {
	Socket    float64
	HasSocket bool
	Cpu, Soc  float64
	Gfx       float64
	HasGfx    bool
}

func ParseGpuMetricsV2(b []byte) (ApuSplit, bool) {
	if len(b) < 64 || b[2] != 2 {
		return ApuSplit{}, false
	}
	rd := func(off int) uint16 { return binary.LittleEndian.Uint16(b[off:]) }
	sock, cpu, soc, gfx := rd(40), rd(42), rd(44), rd(46)
	if cpu == 0xFFFF || soc == 0xFFFF {
		return ApuSplit{}, false
	}
	var s ApuSplit
	if sock > 0 && sock < 1000 {
		s.Socket, s.HasSocket = float64(sock), true
	}
	s.Cpu = float64(cpu) / 1000
	s.Soc = float64(soc) / 1000
	if s.HasSocket && s.Cpu > s.Socket*1.5+5 {
		return ApuSplit{}, false
	}
	if gfx != 0xFFFF {
		s.Gfx, s.HasGfx = float64(gfx)/1000, true
	}
	return s, true
}

// CpuStat is a cgroup's cpu.stat (usec).
type CpuStat struct{ UsageUs, UserUs, SystemUs uint64 }

func ParseCpuStat(text string) CpuStat {
	var c CpuStat
	it := lineIter{s: text}
	for line, ok := it.next(); ok; line, ok = it.next() {
		f := fieldIter{s: line}
		k, ok1 := f.next()
		x, ok2 := f.next()
		if !ok1 || !ok2 {
			continue
		}
		v, ok := ParseU64(x)
		if !ok {
			continue
		}
		switch k {
		case "usage_usec":
			c.UsageUs = v
		case "user_usec":
			c.UserUs = v
		case "system_usec":
			c.SystemUs = v
		}
	}
	return c
}

// ParseIoStat sums a cgroup's io.stat over devices: rbytes, wbytes
// (saturating, where Zig's += can overflow).
func ParseIoStat(text string) [2]uint64 {
	var out [2]uint64
	add := func(i int, s string) {
		v, _ := ParseU64(s)
		out[i] = SatAdd(out[i], v)
	}
	it := lineIter{s: text}
	for line, ok := it.next(); ok; line, ok = it.next() {
		f := fieldIter{s: line}
		if _, ok := f.next(); !ok {
			continue
		}
		for kv, ok := f.next(); ok; kv, ok = f.next() {
			if strings.HasPrefix(kv, "rbytes=") {
				add(0, kv[7:])
			}
			if strings.HasPrefix(kv, "wbytes=") {
				add(1, kv[7:])
			}
		}
	}
	return out
}

// CgroupV2Path returns the unified cgroup path from /proc/PID/cgroup ("0::/path").
func CgroupV2Path(text string) (string, bool) {
	it := lineIter{s: text}
	for line, ok := it.next(); ok; line, ok = it.next() {
		if strings.HasPrefix(line, "0::") {
			return line[3:], true
		}
	}
	return "", false
}

// AgentKind classifies a process comm: 0 claude, 1 codex, 2 node, -1 none.
func AgentKind(comm string) int {
	if comm == "claude" {
		return 0
	}
	// Claude Code's native binary is named after its version (e.g. 2.1.3)
	dots := 0
	ok := comm != ""
	for i := 0; i < len(comm); i++ {
		ch := comm[i]
		if ch == '.' {
			dots++
		} else if ch < '0' || ch > '9' {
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

// CleanCpuName: "AMD Ryzen 5 5600X 6-Core Processor" -> "Ryzen 5 5600X 6-Core".
func CleanCpuName(raw string) string {
	junk := [...]string{"AMD ", "Intel(R) ", "Core(TM) ", "(R)", "(TM)", " Processor", " CPU", " with Radeon Graphics"}
	var tmp []byte
	i := 0
outer:
	for i < len(raw) {
		for _, j := range junk {
			if strings.HasPrefix(raw[i:], j) {
				i += len(j)
				continue outer
			}
		}
		tmp = append(tmp, raw[i])
		i++
	}
	words := strings.FieldsFunc(string(tmp), func(r rune) bool { return r == ' ' })
	if len(words) > 4 {
		words = words[:4]
	}
	return strings.Join(words, " ")
}
