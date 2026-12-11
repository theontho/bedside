// Package procs is the process panel's data: the `P` text format (see
// docs/PROTOCOL.md, `p` / `P`), the Linux /proc and macOS parsers, and the
// top-N ranking. The scanner that reads the processes is in collect.
package procs

import (
	"bytes"
	"encoding/binary"
	"math"
	"sort"
	"strconv"
	"strings"
	"unsafe"

	"vitals/internal/codec"
	"vitals/internal/sys"
)

// Sort keys.
const (
	KeyCPU = iota
	KeyMem
	KeyDisk
	KeyNet
	KeyEnergy
	NKeys
)

var KeyNames = [NKeys]string{"cpu", "mem", "disk", "net", "energy"}

func KeyName(k int) string {
	if k >= 0 && k < NKeys {
		return KeyNames[k]
	}
	return "cpu"
}

func KeyFromName(s string) (int, bool) {
	for i, n := range KeyNames {
		if n == s {
			return i, true
		}
	}
	return 0, false
}

// Opt is an optional value (Zig's ?T).
type Opt struct {
	V  float64
	Ok bool
}

func Some(v float64) Opt { return Opt{v, true} }

// Proc is one process in a scan. Rates are unset when unknown (first scan,
// or not readable for this process). Zig keeps cpu and watts as f32.
type Proc struct {
	Pid    int32
	CPU    Opt // % of one core (f32 precision)
	Mem    Opt // bytes
	Rd, Wr Opt // disk bytes/s
	Rx, Tx Opt // network bytes/s
	Watts  Opt // f32 precision
	Name   string
}

// SetName keeps at most 32 bytes, cut on a UTF-8 boundary.
func (p *Proc) SetName(s string) { p.Name = utf8Prefix(s, 32) }

func either(a, b Opt) float64 {
	if !a.Ok && !b.Ok {
		return -1
	}
	return a.V + b.V
}

func or1(o Opt) float64 {
	if o.Ok {
		return o.V
	}
	return -1
}

// Rank is the value a sort key ranks by (higher first); -1 when unknown.
func (p *Proc) Rank(k int) float64 {
	switch k {
	case KeyMem:
		return or1(p.Mem)
	case KeyDisk:
		return either(p.Rd, p.Wr)
	case KeyNet:
		return either(p.Rx, p.Tx)
	case KeyEnergy:
		return or1(p.Watts)
	}
	return or1(p.CPU)
}

// TopN returns the indices of the n highest-ranked processes for k (ties:
// lower pid first).
func TopN(list []Proc, k, n int) []int {
	idx := make([]int, len(list))
	for i := range idx {
		idx[i] = i
	}
	sort.SliceStable(idx, func(a, b int) bool {
		ra, rb := list[idx[a]].Rank(k), list[idx[b]].Rank(k)
		if ra != rb {
			return ra > rb
		}
		return list[idx[a]].Pid < list[idx[b]].Pid
	})
	return idx[:min(n, len(idx))]
}

// ---------------------------------------------------------------- Linux parsers

// StatFields are the fields of /proc/<pid>/stat the scanner uses.
type StatFields struct {
	Comm     string
	State    byte
	Ppid     int32
	Ticks    uint64 // utime + stime
	Threads  uint32
	Start    uint64 // starttime, clock ticks after boot
	RssPages uint64
}

func pu(s string) uint64 {
	v, err := strconv.ParseUint(s, 10, 64)
	if err != nil {
		return 0
	}
	return v
}

// ParseStat parses /proc/<pid>/stat. The command name may hold spaces and
// parentheses, so the fields start after the last ')'. The fields are found
// in place (no copy, no slice of strings): the daemon parses every process's
// stat on each scan, and splitting allocated about 0.5 kB per process.
func ParseStat(text []byte) (StatFields, bool) {
	open := bytes.IndexByte(text, '(')
	cl := bytes.LastIndexByte(text, ')')
	if open < 0 || cl < 0 || cl < open || cl+2 > len(text) {
		return StatFields{}, false
	}
	// fields 0 (state) to 21 (rss) after the name, separated by runs of ' '
	// or '\n'
	var f [22][]byte
	n := 0
	rest := text[cl+1:]
	for i := 0; i < len(rest) && n < len(f); {
		for i < len(rest) && (rest[i] == ' ' || rest[i] == '\n') {
			i++
		}
		j := i
		for j < len(rest) && rest[j] != ' ' && rest[j] != '\n' {
			j++
		}
		if j > i {
			f[n] = rest[i:j]
			n++
		}
		i = j
	}
	if n < len(f) {
		return StatFields{}, false
	}
	st := StatFields{Comm: string(text[open+1 : cl]), State: f[0][0]}
	if v, err := strconv.ParseInt(bstr(f[1]), 10, 32); err == nil {
		st.Ppid = int32(v)
	}
	a, b := pu(bstr(f[11])), pu(bstr(f[12]))
	st.Ticks = a + b
	if st.Ticks < a {
		st.Ticks = math.MaxUint64
	}
	st.Threads = uint32(min(pu(bstr(f[17])), math.MaxUint32))
	st.Start = pu(bstr(f[19]))
	st.RssPages = pu(bstr(f[21]))
	return st, true
}

// bstr views b as a string without copying (only for parsing; not kept).
func bstr(b []byte) string { return unsafe.String(unsafe.SliceData(b), len(b)) }

// nextLine returns the text up to the next '\n' and the rest after it, as
// strings.Split(text, "\n") would yield them one by one.
func nextLine(text []byte) (line, rest []byte, more bool) {
	if k := bytes.IndexByte(text, '\n'); k >= 0 {
		return text[:k], text[k+1:], true
	}
	return text, nil, false
}

// ParseIo reads read_bytes and write_bytes from /proc/<pid>/io.
func ParseIo(text []byte) (uint64, uint64, bool) {
	var out [2]uint64
	var ok [2]bool
	for rest, more := text, true; more; {
		var line []byte
		line, rest, more = nextLine(rest)
		for i, k := range [2]string{"read_bytes:", "write_bytes:"} {
			if bytes.HasPrefix(line, []byte(k)) {
				v, err := strconv.ParseUint(strings.Trim(bstr(line[len(k):]), " \t"), 10, 64)
				out[i], ok[i] = v, err == nil
			}
		}
	}
	return out[0], out[1], ok[0] && ok[1]
}

// ParseStatusUID is the real uid from /proc/<pid>/status.
func ParseStatusUID(text []byte) (uint32, bool) {
	for rest, more := text, true; more; {
		var line []byte
		line, rest, more = nextLine(rest)
		if !bytes.HasPrefix(line, []byte("Uid:")) {
			continue
		}
		f := strings.TrimLeft(bstr(line[4:]), " \t")
		if len(f) == 0 {
			return 0, false
		}
		if k := strings.IndexAny(f, " \t"); k >= 0 {
			f = f[:k]
		}
		v, err := strconv.ParseUint(f, 10, 32)
		return uint32(v), err == nil
	}
	return 0, false
}

// Cmdline turns /proc/<pid>/cmdline (NUL-separated) into one line of at
// most max bytes, control characters replaced by spaces.
func Cmdline(raw []byte, max int) string {
	s := raw
	for len(s) > 0 && s[len(s)-1] == 0 {
		s = s[:len(s)-1]
	}
	n := min(len(s), max)
	b := make([]byte, n)
	for i, ch := range s[:n] {
		if ch < 0x20 || ch == 0x7f {
			ch = ' '
		}
		b[i] = ch
	}
	return utf8Prefix(string(b), n)
}

// ProcArgs2 reads a macOS KERN_PROCARGS2 buffer (i32 argc, exec path,
// NULs, argc strings) into the arguments joined by spaces, at most max bytes.
func ProcArgs2(raw []byte, max int) string {
	if len(raw) < 4 {
		return ""
	}
	argc := int32(binary.LittleEndian.Uint32(raw))
	i := 4
	for i < len(raw) && raw[i] != 0 {
		i++
	}
	for i < len(raw) && raw[i] == 0 {
		i++
	}
	var b []byte
	for k := int32(0); k < argc && i < len(raw) && len(b) < max; k++ {
		if k > 0 {
			b = append(b, ' ')
		}
		for i < len(raw) && raw[i] != 0 && len(b) < max {
			ch := raw[i]
			if ch < 0x20 || ch == 0x7f {
				ch = ' '
			}
			b = append(b, ch)
			i++
		}
		i++
	}
	return utf8Prefix(string(b), len(b))
}

// NettopLine parses "name.pid,in,out," from nettop -x -J bytes_in,bytes_out.
func NettopLine(line string) (pid int32, rx, tx uint64, ok bool) {
	f := strings.Split(line, ",")
	if len(f) < 3 {
		return
	}
	dot := strings.LastIndexByte(f[0], '.')
	if dot < 0 {
		return
	}
	p, err := strconv.ParseInt(f[0][dot+1:], 10, 32)
	if err != nil {
		return
	}
	r, err1 := strconv.ParseUint(f[1], 10, 64)
	t, err2 := strconv.ParseUint(f[2], 10, 64)
	if err1 != nil || err2 != nil {
		return
	}
	return int32(p), r, t, true
}

// ---------------------------------------------------------------- wire format

// Header holds the header fields of a P answer.
type Header struct {
	Sort       int
	Keys       [NKeys]bool
	EnergyEst  bool
	Procs      int
	Unreadable int
	Window     float64
	// Interval is the seconds between the daemon's scans (0: not sent, an
	// older daemon)
	Interval float64
}

// Row is one parsed row.
type Row struct {
	Pid                             int32
	User                            string
	CPU, Mem, Rd, Wr, Rx, Tx, Watts Opt
	Name, Args                      string
}

// Rank is the value a sort key ranks by (higher first); -1 when unknown.
func (r *Row) Rank(k int) float64 {
	p := Proc{CPU: r.CPU, Mem: r.Mem, Rd: r.Rd, Wr: r.Wr, Rx: r.Rx, Tx: r.Tx, Watts: r.Watts}
	return p.Rank(k)
}

func optNum(s string) Opt {
	if s == "" || s == "-" {
		return Opt{}
	}
	v, err := strconv.ParseFloat(s, 64)
	if err != nil || math.IsInf(v, 0) || math.IsNaN(v) {
		return Opt{}
	}
	return Some(v)
}

func atoiU(s string) int {
	v, err := strconv.ParseUint(s, 10, 63)
	if err != nil {
		return 0
	}
	return int(v)
}

// Parse reads a P payload: header lines (key=value) up to an empty line,
// then one tab-separated row per process (at most max). Unknown header
// keys and extra columns are ignored.
func Parse(text string, max int) (Header, []Row) {
	var h Header
	lines := strings.Split(text, "\n")
	i := 0
	for ; i < len(lines); i++ {
		line := lines[i]
		if line == "" {
			i++
			break
		}
		eq := strings.IndexByte(line, '=')
		if eq < 0 {
			continue
		}
		k, v := line[:eq], line[eq+1:]
		switch k {
		case "sort":
			h.Sort, _ = KeyFromName(v)
		case "keys":
			for _, n := range strings.Split(v, ",") {
				if kk, ok := KeyFromName(n); ok {
					h.Keys[kk] = true
				}
			}
		case "energy":
			h.EnergyEst = v == "est"
		case "procs":
			h.Procs = atoiU(v)
		case "unreadable":
			h.Unreadable = atoiU(v)
		case "window":
			h.Window = optNum(v).V
		case "interval":
			h.Interval = optNum(v).V
		}
	}
	var rows []Row
	for ; i < len(lines) && len(rows) < max; i++ {
		line := lines[i]
		if line == "" {
			continue
		}
		f := strings.Split(line, "\t")
		next := func() string {
			if len(f) == 0 {
				return ""
			}
			x := f[0]
			f = f[1:]
			return x
		}
		pid, err := strconv.ParseInt(next(), 10, 32)
		if err != nil {
			continue
		}
		r := Row{Pid: int32(pid)}
		r.User = next()
		r.CPU = optNum(next())
		r.Mem = optNum(next())
		r.Rd = optNum(next())
		r.Wr = optNum(next())
		r.Rx = optNum(next())
		r.Tx = optNum(next())
		r.Watts = optNum(next())
		r.Name = next()
		r.Args = next()
		rows = append(rows, r)
	}
	return h, rows
}

// field writes text with tabs and line breaks replaced (they delimit the format).
func field(out *codec.Buf, s string) {
	for i := 0; i < len(s); i++ {
		ch := s[i]
		if ch == '\t' || ch == '\n' || ch == '\r' {
			ch = ' '
		}
		out.Byte(ch)
	}
}

func num(out *codec.Buf, v Opt, prec int) {
	if !v.Ok || math.IsInf(v.V, 0) || math.IsNaN(v.V) {
		out.String("-")
		return
	}
	out.String(sys.ZF(v.V, prec))
}

// WriteRow writes one row (see Parse for the column order).
func WriteRow(out *codec.Buf, p *Proc, user, args string) {
	out.String(strconv.Itoa(int(p.Pid)) + "\t")
	field(out, user)
	out.Byte('\t')
	num(out, p.CPU, 1)
	out.Byte('\t')
	num(out, p.Mem, 0)
	out.Byte('\t')
	num(out, p.Rd, 0)
	out.Byte('\t')
	num(out, p.Wr, 0)
	out.Byte('\t')
	num(out, p.Rx, 0)
	out.Byte('\t')
	num(out, p.Tx, 0)
	out.Byte('\t')
	num(out, p.Watts, 3)
	out.Byte('\t')
	field(out, p.Name)
	out.Byte('\t')
	field(out, args)
	out.Byte('\n')
}

// F32 rounds to float32 precision (Zig stores cpu% and watts as f32).
func F32(v float64) float64 { return float64(float32(v)) }

func utf8Prefix(s string, max int) string {
	if len(s) <= max {
		return s
	}
	n := max
	for n > 0 && s[n]&0xC0 == 0x80 {
		n--
	}
	return s[:n]
}

// ---------------------------------------------------------------- scan period

// How often to scan while a client wants process data. A scan costs about
// the same per process (mostly the kernel generating /proc/<pid>/stat), so a
// host with many processes scans half as often: every 2 s up to about 1,000
// processes, every 4 s above. The choice is made from the last scan's count
// (processes seen, unreadable ones included) with hysteresis so it does not
// flap: 2 s -> 4 s above LargeAbove, 4 s -> 2 s below SmallBelow. Rates are
// always over the actual time between the two scans.
const (
	PeriodSmallNs uint64 = 2e9
	PeriodLargeNs uint64 = 4e9
	LargeAbove           = 1100
	SmallBelow           = 900
)

// NextPeriod is the period after a scan that saw n processes, from the
// current one.
func NextPeriod(cur uint64, n int) uint64 {
	if cur == PeriodLargeNs {
		if n < SmallBelow {
			return PeriodSmallNs
		}
		return PeriodLargeNs
	}
	if n > LargeAbove {
		return PeriodLargeNs
	}
	return PeriodSmallNs
}

// PowerMean is the mean CPU package power over a scan window, for the Linux
// energy split: the caller adds each sample taken since the last scan and
// takes the mean at the next one, so a 4 s window splits 4 s of power, not
// the last second's.
type PowerMean struct {
	sum float64
	n   uint32
}

// Add adds one sample (ok false or not finite: ignored).
func (m *PowerMean) Add(w float64, ok bool) {
	if !ok || math.IsNaN(w) || math.IsInf(w, 0) {
		return
	}
	m.sum += w
	m.n++
}

// Take is the mean since the last Take (the fallback when nothing was
// added); it clears.
func (m *PowerMean) Take(fw float64, fok bool) (float64, bool) {
	r, ok := fw, fok
	if m.n > 0 {
		r, ok = m.sum/float64(m.n), true
	}
	*m = PowerMean{}
	return r, ok
}
