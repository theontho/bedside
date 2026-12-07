// Package jobs tracks agent-coord jobs per cgroup (Linux, cgroup v2) and
// reads the job files on any OS (jobs.zig).
//
// Every 2 s the tracker discovers agent-coord job cgroups under the user
// manager (agent-coord-<lease>-<pid>.scope and the leases' run_unit/unit
// services), maps them to lease id, label and requester from agent-coord's
// state.json (read-only), and samples cpu.stat, memory.current/peak,
// io.stat, pressure and NVML per-process VRAM/SM. Series go to
// jobs/<day>.vjs in 5-minute blocks; a summary line goes to
// jobs/<YYYY-MM>.jsonl when the job ends. See docs/FORMAT.md ("Job files").
package jobs

import (
	"bytes"
	"encoding/binary"
	"fmt"
	"hash/crc32"
	"math"
	"os"
	"sort"
	"strconv"
	"strings"
	"time"

	"vitals/internal/codec"
	"vitals/internal/collect"
	"vitals/internal/store"
	"vitals/internal/sys"
)

const (
	Interval   = 2
	BlockSlots = 150 // 5 minutes per block
)

var (
	SeriesNames  = []string{"cpu", "cpu.sys", "mem", "io.r", "io.w", "psi.cpu", "psi.mem", "psi.io", "vram", "sm", "w"}
	SeriesScales = []uint32{100, 100, 1, 1, 1, 1, 1, 1, 1, 1, 10}
)

const (
	sCpu = iota
	sCpuSys
	sMem
	sIoR
	sIoW
	sPsiCpu
	sPsiMem
	sPsiIo
	sVram
	sSm
	sW
	ns
)

// sane bounds for block start times read from files: Zig computed
// start + 300 on any i64 and overflowed near the maximum.
const (
	minStart = 0
	maxStart = 1 << 40
	// times from disk outside ±2^62 s cannot be real (Zig sys.saneTime)
	saneLimit    = int64(1) << 62
	maxMonthTime = 253_402_300_799 // end of year 9999
	strMax       = 255             // NAME_MAX: job strings are cut here (Zig Str)
)

func saneTime(t int64) bool { return t > -saneLimit && t < saneLimit }

// strFits: a unit name longer than this is skipped, not cut.
func strFits(s string) bool { return len(s) <= strMax }

// strCut cuts lease text to strMax bytes on a UTF-8 boundary.
func strCut(s string) string { return collect.Utf8Prefix(s, strMax) }

// grantTime is the Unix time of a lease grant (a float from state.json),
// or now when missing or implausible.
func grantTime(granted float64, now int64) int64 {
	if !(granted > 0) {
		return now
	}
	t := sys.SatI64(granted)
	if !saneTime(t) {
		return now
	}
	return t
}

func satSubI(a, b int64) int64 {
	r := a - b
	if (b > 0 && r > a) || (b < 0 && r < a) {
		if b > 0 {
			return math.MinInt64
		}
		return math.MaxInt64
	}
	return r
}

// JSONStr appends s as a JSON string literal, escaped exactly as Zig does.
func JSONStr(b *codec.Buf, s string) {
	b.Byte('"')
	for i := 0; i < len(s); i++ {
		ch := s[i]
		switch ch {
		case '"':
			b.String(`\"`)
		case '\\':
			b.String(`\\`)
		case '\n':
			b.String(`\n`)
		case '\r':
			b.String(`\r`)
		case '\t':
			b.String(`\t`)
		default:
			if ch < 0x20 {
				fmt.Fprintf(bufW{b}, `\u%04x`, ch)
			} else {
				b.Byte(ch)
			}
		}
	}
	b.Byte('"')
}

type bufW struct{ b *codec.Buf }

func (w bufW) Write(p []byte) (int, error) { w.b.Bytes(p); return len(p), nil }

// monthName is the UTC "YYYY-MM" of ts (negative times clamp to 1970).
func monthName(ts int64) string {
	t := time.Unix(min(max(ts, 0), maxMonthTime), 0).UTC()
	return fmt.Sprintf("%04d-%02d", t.Year(), int(t.Month()))
}

// monthStart is the Unix time of the first second of y-m (days from civil).
func monthStart(y, m int64) int64 {
	yy := y
	if m <= 2 {
		yy--
	}
	era := store.FloorDiv(yy, 400)
	yoe := yy - era*400
	mp := (m + 9) % 12
	doy := (153*mp + 2) / 5
	doe := yoe*365 + yoe/4 - yoe/100 + doy
	return (era*146097 + doe - 719468) * 86400
}

func dayStart(ts int64) int64 { return store.FloorDiv(ts, 86400) * 86400 }

// AppendSummaries appends the JSON objects of jobs that ended at or after
// since, read from dir's YYYY-MM.jsonl files in month order, comma-separated.
// (Zig walked the files in readdir order.)
func AppendSummaries(dir string, since int64, out *codec.Buf) error {
	var names []string
	for _, n := range sys.ListDir(dir) {
		if len(n) == 13 && strings.HasSuffix(n, ".jsonl") {
			names = append(names, n)
		}
	}
	sort.Strings(names)
	sinceMonth := monthName(since)
	first := true
	for _, name := range names {
		if name[:7] < sinceMonth {
			continue
		}
		data, err := sys.ReadFileMax(dir+"/"+name, 256<<20)
		if err != nil {
			continue
		}
		for _, line := range bytes.Split(data, []byte{'\n'}) {
			if len(line) < 2 || line[0] != '{' || line[len(line)-1] != '}' {
				continue
			}
			e := bytes.Index(line, []byte(`"end":`))
			if e < 0 {
				continue
			}
			k := e + 6
			for k < len(line) && (line[k] >= '0' && line[k] <= '9' || line[k] == '-') {
				k++
			}
			end, err := strconv.ParseInt(string(line[e+6:k]), 10, 64)
			if err != nil || end < since {
				continue
			}
			if !first {
				out.Byte(',')
			}
			first = false
			out.Bytes(line)
		}
	}
	return nil
}

// FrameIter walks `u32 len, u32 crc32, payload` frames, stopping at a torn
// or corrupt frame.
type FrameIter struct {
	Data []byte
	Pos  int
}

func (f *FrameIter) Next() ([]byte, bool) {
	rest := f.Data[f.Pos:]
	if len(rest) < 8 {
		return nil, false
	}
	n := binary.LittleEndian.Uint32(rest)
	crc := binary.LittleEndian.Uint32(rest[4:])
	if uint64(n) > uint64(len(rest)-8) {
		return nil, false
	}
	p := rest[8 : 8+n]
	if crc32.ChecksumIEEE(p) != crc {
		return nil, false
	}
	f.Pos += 8 + int(n)
	return p, true
}

// encodeBlock writes one job block payload.
func encodeBlock(p *codec.Buf, scratch *codec.Scratch, lease, unit string, start int64, block *[ns][BlockSlots]int32) {
	p.Str(lease)
	p.Str(unit)
	p.I64(start)
	p.U32(Interval)
	p.U32(BlockSlots)
	p.Varint(ns)
	var v64 [BlockSlots]int64
	for s := 0; s < ns; s++ {
		p.Str(SeriesNames[s])
		p.Varint(uint64(SeriesScales[s]))
		for i, x := range block[s] {
			if x == math.MinInt32 {
				v64[i] = codec.Missing
			} else {
				v64[i] = int64(x)
			}
		}
		scratch.EncodeColumn(p, v64[:])
	}
}

func frame(p []byte) []byte {
	f := make([]byte, 8, 8+len(p))
	binary.LittleEndian.PutUint32(f, uint32(len(p)))
	binary.LittleEndian.PutUint32(f[4:], crc32.ChecksumIEEE(p))
	return append(f, p...)
}

func to32(vals []int64, out []int32) {
	for i, v := range vals {
		switch {
		case v == codec.Missing:
			out[i] = math.MinInt32
		case v <= math.MinInt32:
			out[i] = math.MinInt32 + 1
		case v > math.MaxInt32:
			out[i] = math.MaxInt32
		default:
			out[i] = int32(v)
		}
	}
}

// ReadJobSeries reads every block of job key (lease id or unit) from
// dir/*.vjs into a Result at 2 s steps (coarser past ~4000 buckets).
func ReadJobSeries(dir, key string, startHint, now int64) *store.Result {
	lo, hi := int64(math.MaxInt64), int64(math.MinInt64)
	var days []int64
	for _, name := range sys.ListDir(dir) {
		if !strings.HasSuffix(name, ".vjs") {
			continue
		}
		d, err := strconv.ParseInt(name[:len(name)-4], 10, 64)
		if err != nil || d < minStart || d > maxStart {
			continue
		}
		if startHint > 0 && saneTime(startHint) && d+86400 < startHint {
			continue
		}
		days = append(days, d)
	}
	sort.Slice(days, func(a, b int) bool { return days[a] < days[b] })
	var blocks [][]byte
	for _, d := range days {
		data, err := sys.ReadFileMax(fmt.Sprintf("%s/%d.vjs", dir, d), 1<<30)
		if err != nil {
			continue
		}
		it := FrameIter{Data: data}
		for p, ok := it.Next(); ok; p, ok = it.Next() {
			r := codec.NewReader(p)
			lease, err1 := r.Str()
			unit, err2 := r.Str()
			if err1 != nil || err2 != nil || (string(lease) != key && string(unit) != key) {
				continue
			}
			st, err := r.I64()
			if err != nil || st < minStart || st > maxStart {
				continue
			}
			lo = min(lo, st)
			hi = max(hi, st+BlockSlots*Interval)
			blocks = append(blocks, p)
		}
	}
	if startHint > 0 && saneTime(startHint) {
		lo = min(lo, store.FloorDiv(startHint, Interval)*Interval)
		hi = max(hi, now+Interval)
	}
	if lo > hi {
		lo, hi = 0, Interval
	}
	span := hi - lo
	step := max(int64(Interval), store.FloorDiv(span+3999, 4000))
	step += (Interval - step%Interval) % Interval
	res := store.NewResult(SeriesNames, lo, hi, uint32(step), "job")
	for i := range res.Series {
		res.Series[i].Scale = SeriesScales[i]
	}
	var col [BlockSlots]int64
	var c32 [BlockSlots]int32
	var u []uint64
	for _, p := range blocks {
		r := codec.NewReader(p)
		r.Str()
		r.Str()
		st, _ := r.I64()
		iv, err1 := r.U32()
		n, err2 := r.U32()
		if err1 != nil || err2 != nil || n != BlockSlots || iv != Interval {
			continue
		}
		nser, err := r.Varint()
		if err != nil {
			continue
		}
		for k := uint64(0); k < nser; k++ {
			name, err := r.Str()
			if err != nil {
				break
			}
			scale, err := r.Varint()
			if err != nil {
				break
			}
			if u, err = codec.DecodeColumn(r, col[:], u); err != nil {
				break
			}
			if scale == 0 || scale > math.MaxUint32 {
				continue
			}
			for si, sn := range SeriesNames {
				if sn == string(name) {
					to32(col[:], c32[:])
					res.AddRawSlots(si, st, iv, c32[:], uint32(scale))
				}
			}
		}
	}
	return res
}

// leasesSlice returns the text of the top-level "leases": [...] array of
// agent-coord's state.json.
func leasesSlice(data []byte) []byte {
	at := bytes.Index(data, []byte(`"leases"`))
	if at < 0 {
		return nil
	}
	i := at + len(`"leases"`)
	for i < len(data) && data[i] != '[' {
		switch data[i] {
		case ' ', ':', '\n', '\t', '\r':
		default:
			return nil
		}
		i++
	}
	start := i
	depth := 0
	inStr := false
	for ; i < len(data); i++ {
		ch := data[i]
		if inStr {
			if ch == '\\' {
				i++
			} else if ch == '"' {
				inStr = false
			}
			continue
		}
		switch ch {
		case '"':
			inStr = true
		case '[', '{':
			depth++
		case ']', '}':
			depth--
			if depth == 0 {
				return data[start : i+1]
			}
			if depth < 0 {
				return nil
			}
		}
	}
	return nil
}

// retentionNames lists files of dir older than cutoff.
func retentionNames(dir string, cutoff int64) []string {
	var old []string
	for _, name := range sys.ListDir(dir) {
		switch {
		case strings.HasSuffix(name, ".vjs"):
			s, err := strconv.ParseInt(name[:len(name)-4], 10, 64)
			if err == nil && satSubI(s, -86400) < cutoff {
				old = append(old, name)
			}
		case strings.HasSuffix(name, ".jsonl") && len(name) == 13:
			y, err1 := strconv.ParseInt(name[0:4], 10, 64)
			m, err2 := strconv.ParseInt(name[5:7], 10, 64)
			if err1 != nil || err2 != nil {
				continue
			}
			if m == 12 {
				y, m = y+1, 1
			} else {
				m++
			}
			if monthStart(y, m) < cutoff {
				old = append(old, name)
			}
		}
	}
	return old
}

func appendFileSync(path string, data []byte) error {
	f, err := os.OpenFile(path, os.O_WRONLY|os.O_CREATE|os.O_APPEND, 0o600)
	if err != nil {
		return err
	}
	_, err = f.Write(data)
	f.Sync()
	if cerr := f.Close(); err == nil {
		err = cerr
	}
	return err
}
