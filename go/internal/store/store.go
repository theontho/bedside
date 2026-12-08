// Package store implements chunk files, rollup tiers, retention, range
// queries and the live database with its write-ahead log. See
// docs/FORMAT.md.
package store

import (
	"encoding/binary"
	"hash/crc32"
	"math"
	"os"
	"slices"
	"strconv"
	"strings"

	"vitals/internal/codec"
	"vitals/internal/sys"
)

const (
	Magic      = "VTLC"
	Version    = 1
	KindRaw    = 0
	KindRollup = 1
	HeaderLen  = 28

	ColN   = 0
	ColMin = 1
	ColAvg = 2
	ColMax = 3

	// MaxSlots bounds the slot count a chunk header may claim.
	MaxSlots = 1 << 20
	// SaneTime bounds chunk start times so start + slots*interval cannot
	// overflow (Zig panics on a CRC-valid chunk with an absurd start).
	SaneTime = int64(1) << 62
)

const Missing = codec.Missing

type Tier struct {
	Name      string
	Interval  uint32 // seconds per slot
	ChunkSecs uint32
	Retention int64 // seconds
}

func (t Tier) Slots() uint32 { return t.ChunkSecs / t.Interval }

// ChunkStart is ts rounded down to the tier's chunk length (floor modulo).
func (t Tier) ChunkStart(ts int64) int64 {
	cs := int64(t.ChunkSecs)
	m := ts % cs
	if m < 0 {
		m += cs
	}
	return ts - m
}

type Tiers struct{ Raw, M1, M15 Tier }

func DefaultTiers() Tiers {
	return Tiers{
		Raw: Tier{"raw", 1, 3600, 30 * 86400},
		M1:  Tier{"1m", 60, 86400, 2 * 365 * 86400},
		M15: Tier{"15m", 900, 7 * 86400, 10 * 365 * 86400},
	}
}

func (t *Tiers) All() [3]Tier     { return [3]Tier{t.Raw, t.M1, t.M15} }
func (t *Tiers) Rollups() [2]Tier { return [2]Tier{t.M1, t.M15} }

// FloorDiv is floor division (Zig @divFloor).
func FloorDiv(a, b int64) int64 {
	q := a / b
	if (a%b != 0) && ((a < 0) != (b < 0)) {
		q--
	}
	return q
}

// FloorMod is floor modulo (Zig @mod).
func FloorMod(a, b int64) int64 {
	m := a % b
	if m != 0 && (m < 0) != (b < 0) {
		m += b
	}
	return m
}

// ---------------------------------------------------------------- writer

type ChunkWriter struct {
	out     codec.Buf
	body    codec.Buf
	scratch *codec.Scratch
	nseries uint32
	ncols   int
}

func NewChunkWriter(scratch *codec.Scratch, kind byte, start int64, interval, slots uint32) *ChunkWriter {
	w := &ChunkWriter{scratch: scratch, ncols: 1}
	if kind != KindRaw {
		w.ncols = 4
	}
	w.out.String(Magic)
	w.out.U16(Version)
	w.out.Byte(kind)
	w.out.Byte(0)
	w.out.I64(start)
	w.out.U32(interval)
	w.out.U32(slots)
	w.out.U32(0)
	return w
}

func (w *ChunkWriter) AddSeries(name string, scale uint32, cols ...[]int64) error {
	w.body.Clear()
	for _, c := range cols {
		if err := w.scratch.EncodeColumn(&w.body, c); err != nil {
			return err
		}
	}
	w.out.Str(name)
	w.out.Varint(uint64(scale))
	w.out.Byte(byte(w.ncols))
	w.out.Varint(uint64(w.body.Len()))
	w.out.Bytes(w.body.B)
	w.nseries++
	return nil
}

// Finish patches the series count and appends the CRC.
func (w *ChunkWriter) Finish() []byte {
	binary.LittleEndian.PutUint32(w.out.B[24:28], w.nseries)
	w.out.U32(crc32.ChecksumIEEE(w.out.B))
	return w.out.B
}

// ---------------------------------------------------------------- reader

type Entry struct {
	Name  []byte
	Scale uint32
	Ncols int
	Body  []byte
}

type ChunkReader struct {
	Kind     byte
	Start    int64
	Interval uint32
	Slots    uint32
	Nseries  uint32
	Seen     uint32
	r        *codec.Reader
}

// OpenChunk validates magic, CRC and header.
func OpenChunk(data []byte) (*ChunkReader, error) {
	if len(data) < HeaderLen+4 || string(data[:4]) != Magic {
		return nil, codec.ErrCorrupt
	}
	body := data[:len(data)-4]
	if crc32.ChecksumIEEE(body) != binary.LittleEndian.Uint32(data[len(data)-4:]) {
		return nil, codec.ErrCorrupt
	}
	r := codec.NewReader(body)
	r.Pos = 4
	ver, _ := r.U16()
	if ver != Version {
		return nil, codec.ErrCorrupt
	}
	kind, _ := r.Byte()
	if kind > KindRollup {
		return nil, codec.ErrCorrupt
	}
	r.Byte()
	start, _ := r.I64()
	interval, _ := r.U32()
	slots, _ := r.U32()
	nseries, _ := r.U32()
	if interval == 0 || slots == 0 || slots > MaxSlots {
		return nil, codec.ErrCorrupt
	}
	return &ChunkReader{Kind: kind, Start: start, Interval: interval, Slots: slots, Nseries: nseries, r: r}, nil
}

// Sane reports whether the chunk's time span cannot overflow int64 maths.
func (cr *ChunkReader) Sane() bool { return cr.Start > -SaneTime && cr.Start < SaneTime }

// Next returns the next entry, nil at the end.
func (cr *ChunkReader) Next() (*Entry, error) {
	if cr.Seen >= cr.Nseries {
		return nil, nil
	}
	name, err := cr.r.Str()
	if err != nil {
		return nil, err
	}
	scale, err := cr.r.Varint()
	if err != nil {
		return nil, err
	}
	ncols, err := cr.r.Byte()
	if err != nil {
		return nil, err
	}
	blen, err := cr.r.Varint()
	if err != nil {
		return nil, err
	}
	body, err := cr.r.Take(blen)
	if err != nil {
		return nil, err
	}
	cr.Seen++
	want := byte(1)
	if cr.Kind != KindRaw {
		want = 4
	}
	if ncols != want {
		return nil, codec.ErrCorrupt
	}
	return &Entry{Name: name, Scale: uint32(min(scale, math.MaxUint32)), Ncols: int(ncols), Body: body}, nil
}

func (cr *ChunkReader) End() int64 { return cr.Start + int64(cr.Slots)*int64(cr.Interval) }

// DecodeEntry decodes all columns of e into outs (len = e.Ncols, slot length each).
func DecodeEntry(e *Entry, outs [][]int64, u []uint64) ([]uint64, error) {
	r := codec.NewReader(e.Body)
	var err error
	for _, o := range outs {
		if u, err = codec.DecodeColumn(r, o, u); err != nil {
			return u, err
		}
	}
	return u, nil
}

// ---------------------------------------------------------------- paths

func TierDir(root, tier string) string { return root + "/" + tier }

func ChunkName(start int64) string { return strconv.FormatInt(start, 10) + ".vch" }

// ParseChunkName parses "<start>.vch".
func ParseChunkName(name string) (int64, bool) {
	if !strings.HasSuffix(name, ".vch") {
		return 0, false
	}
	v, err := strconv.ParseInt(name[:len(name)-4], 10, 64)
	return v, err == nil
}

// ListChunks returns sorted chunk start times in a tier directory.
func ListChunks(dir string) []int64 {
	var out []int64
	for _, n := range sys.ListDir(dir) {
		if s, ok := ParseChunkName(n); ok {
			out = append(out, s)
		}
	}
	slices.Sort(out)
	return out
}

func ChunkPath(dir string, start int64) string { return dir + "/" + ChunkName(start) }

func ReadChunk(dir string, start int64) ([]byte, error) {
	return sys.ReadFileMax(ChunkPath(dir, start), 256<<20)
}

// PreserveCorrupt moves an unreadable chunk aside (name.bad).
func PreserveCorrupt(dir string, start int64) {
	p := ChunkPath(dir, start)
	_ = os.Rename(p, p+".bad")
}

// ---------------------------------------------------------------- rollups

// RawSeries is one raw series as input to rollups.
type RawSeries struct {
	Name  string
	Scale uint32
	Vals  []int64
}

func cols4(slots uint32) [4][]int64 {
	buf := make([]int64, 4*int(slots))
	s := int(slots)
	return [4][]int64{buf[:s], buf[s : 2*s], buf[2*s : 3*s], buf[3*s:]}
}

func openOld(dir string, cstart int64, tier Tier, batch *Batch) *ChunkReader {
	data, err := readChunkIn(batch, dir, cstart)
	if err != nil {
		return nil
	}
	cr, err := OpenChunk(data)
	if err != nil {
		PreserveCorrupt(dir, cstart)
		return nil
	}
	if cr.Slots != tier.Slots() || cr.Interval != tier.Interval || cr.Start != cstart || cr.Kind != KindRollup {
		PreserveCorrupt(dir, cstart)
		return nil
	}
	return cr
}

// RollupInto merges buckets computed from a raw window into the rollup
// chunk for tier, rewriting it atomically (through batch when not nil).
func RollupInto(scratch *codec.Scratch, root string, tier Tier, rawStart int64, rawInterval uint32, raw []RawSeries, batch *Batch) error {
	dir := TierDir(root, tier.Name)
	if err := sys.Mkdirp(dir); err != nil {
		return err
	}
	cstart := tier.ChunkStart(rawStart)
	slots := tier.Slots()
	old := openOld(dir, cstart, tier, batch)
	w := NewChunkWriter(scratch, KindRollup, cstart, tier.Interval, slots)
	cols := cols4(slots)
	var u []uint64
	used := make([]bool, len(raw))
	if old != nil {
		for {
			e, err := old.Next()
			if e == nil || err != nil {
				break
			}
			if u, err = DecodeEntry(e, cols[:], u); err != nil {
				continue
			}
			for i, rs := range raw {
				if !used[i] && rs.Name == string(e.Name) {
					used[i] = true
					bucketize(&cols, cstart, tier.Interval, rs.Vals, rawStart, rawInterval, e.Scale, rs.Scale)
					break
				}
			}
			if err := w.AddSeries(string(e.Name), e.Scale, cols[:]...); err != nil {
				return err
			}
		}
	}
	for i, rs := range raw {
		if used[i] {
			continue
		}
		if !slices.ContainsFunc(rs.Vals, func(v int64) bool { return v != Missing }) {
			continue
		}
		for _, c := range cols {
			for k := range c {
				c[k] = Missing
			}
		}
		bucketize(&cols, cstart, tier.Interval, rs.Vals, rawStart, rawInterval, rs.Scale, rs.Scale)
		if err := w.AddSeries(rs.Name, rs.Scale, cols[:]...); err != nil {
			return err
		}
	}
	return writeChunk(batch, dir, ChunkName(cstart), w.Finish())
}

// BucketSeries is pre-aggregated buckets for one series (e.g. imported
// rollups); buckets with n <= 0 are absent.
type BucketSeries struct {
	Name             string
	Scale            uint32
	Start            int64
	Interval         uint32
	N, Min, Avg, Max []int64
}

// MergeBuckets folds pre-aggregated buckets into the tier chunk(s) they fall
// in, replacing tier buckets that receive input.
func MergeBuckets(scratch *codec.Scratch, root string, tier Tier, in []BucketSeries, batch *Batch) error {
	if len(in) == 0 {
		return nil
	}
	dir := TierDir(root, tier.Name)
	if err := sys.Mkdirp(dir); err != nil {
		return err
	}
	lo, hi := int64(math.MaxInt64), int64(math.MinInt64)
	for _, bs := range in {
		if len(bs.N) == 0 || !saneT(bs.Start) {
			continue
		}
		lo = min(lo, tier.ChunkStart(bs.Start))
		hi = max(hi, tier.ChunkStart(satAdd(bs.Start, satMul(int64(len(bs.N)-1), int64(bs.Interval)))))
	}
	if lo > hi {
		return nil
	}
	slots := tier.Slots()
	cols := cols4(slots)
	sums := make([]float64, slots)
	hit := make([]bool, slots)
	var u []uint64
	used := make([]bool, len(in))
	for cstart := lo; cstart <= hi; cstart += int64(tier.ChunkSecs) {
		old := openOld(dir, cstart, tier, batch)
		w := NewChunkWriter(scratch, KindRollup, cstart, tier.Interval, slots)
		clear(used)
		any := false
		if old != nil {
			for {
				e, err := old.Next()
				if e == nil || err != nil {
					break
				}
				if u, err = DecodeEntry(e, cols[:], u); err != nil {
					continue
				}
				for i, bs := range in {
					if !used[i] && bs.Name == string(e.Name) {
						used[i] = true
						combine(&cols, sums, hit, cstart, tier.Interval, &bs, e.Scale)
					}
				}
				if err := w.AddSeries(string(e.Name), e.Scale, cols[:]...); err != nil {
					return err
				}
				any = true
			}
		}
		for i := range in {
			if used[i] {
				continue
			}
			for _, c := range cols {
				for k := range c {
					c[k] = Missing
				}
			}
			if !combine(&cols, sums, hit, cstart, tier.Interval, &in[i], in[i].Scale) {
				continue
			}
			if err := w.AddSeries(in[i].Name, in[i].Scale, cols[:]...); err != nil {
				return err
			}
			any = true
		}
		if !any {
			continue
		}
		if err := writeChunk(batch, dir, ChunkName(cstart), w.Finish()); err != nil {
			return err
		}
	}
	return nil
}

func combine(cols *[4][]int64, sums []float64, hit []bool, cstart int64, interval uint32, bs *BucketSeries, toScale uint32) bool {
	slots := len(cols[0])
	cend := cstart + int64(slots)*int64(interval)
	clear(sums)
	clear(hit)
	touched := false
	if !saneT(bs.Start) {
		return false
	}
	for i, n := range bs.N {
		if n <= 0 {
			continue
		}
		t := bs.Start + int64(i)*int64(bs.Interval)
		if t < cstart || t >= cend {
			continue
		}
		b := int(FloorDiv(t-cstart, int64(interval)))
		if !hit[b] {
			hit[b] = true
			cols[ColN][b] = 0
			cols[ColMin][b] = math.MaxInt64
			cols[ColMax][b] = math.MinInt64
		}
		cols[ColN][b] = satAdd(cols[ColN][b], n)
		cols[ColMin][b] = min(cols[ColMin][b], Rescale(bs.Min[i], bs.Scale, toScale))
		cols[ColMax][b] = max(cols[ColMax][b], Rescale(bs.Max[i], bs.Scale, toScale))
		sums[b] += float64(Rescale(bs.Avg[i], bs.Scale, toScale)) * float64(n)
		touched = true
	}
	for b := 0; b < slots; b++ {
		if hit[b] {
			cols[ColAvg][b] = sys.RoundI64(sums[b] / float64(cols[ColN][b]))
		}
	}
	return touched
}

// Rescale converts v from one scale to another: round(v * to / from).
// Zig panics when from is 0 (a corrupt chunk); a zero scale counts as 1 here.
func Rescale(v int64, from, to uint32) int64 {
	if from == to {
		return v
	}
	// scales come from disk: a corrupt one (0, or a huge ratio) saturates,
	// and 0 * inf (NaN) is 0, as in Zig
	f := float64(v) * float64(to) / float64(from)
	return sys.RoundI64(f)
}

func bucketize(cols *[4][]int64, cstart int64, interval uint32, vals []int64, rawStart int64, rawInterval uint32, toScale, fromScale uint32) {
	slots := int64(len(cols[0]))
	iv := int64(interval)
	riv := int64(rawInterval)
	i := 0
	for i < len(vals) {
		t := rawStart + int64(i)*riv
		bi := FloorDiv(t-cstart, iv)
		bEnd := cstart + (bi+1)*iv
		var n int64
		lo, hi := int64(math.MaxInt64), int64(math.MinInt64)
		var sum int128
		for i < len(vals) && rawStart+int64(i)*riv < bEnd {
			v := vals[i]
			i++
			if v == Missing {
				continue
			}
			n++
			lo = min(lo, v)
			hi = max(hi, v)
			sum.add(v)
		}
		if bi < 0 || bi >= slots || n == 0 {
			continue
		}
		avg := sum.avgHalfUp(n)
		cols[ColN][bi] = n
		cols[ColMin][bi] = Rescale(lo, fromScale, toScale)
		cols[ColAvg][bi] = Rescale(avg, fromScale, toScale)
		cols[ColMax][bi] = Rescale(hi, fromScale, toScale)
	}
}

// ---------------------------------------------------------------- retention

// ApplyRetention deletes chunks whose whole span is older than now - retention.
func ApplyRetention(root string, tier Tier, now int64) int {
	dir := TierDir(root, tier.Name)
	removed := 0
	cut := satSub(now, tier.Retention)
	for _, s := range ListChunks(dir) {
		if s < SaneTime && s+int64(tier.ChunkSecs) <= cut {
			_ = os.Remove(ChunkPath(dir, s))
			removed++
		}
	}
	return removed
}

func satSub(a, b int64) int64 {
	r := a - b
	if (b > 0 && r > a) || (b < 0 && r < a) {
		if b > 0 {
			return math.MinInt64
		}
		return math.MaxInt64
	}
	return r
}

func saneT(t int64) bool { return t > -SaneTime && t < SaneTime }

// satAdd and satMul are Zig's +| and *| for i64.
func satAdd(a, b int64) int64 {
	s := a + b
	if a > 0 && b > 0 && s < 0 {
		return math.MaxInt64
	}
	if a < 0 && b < 0 && s >= 0 {
		return math.MinInt64
	}
	return s
}

func satMul(a, b int64) int64 {
	if a == 0 || b == 0 {
		return 0
	}
	p := a * b
	if p/b != a || (a == -1 && b == math.MinInt64) || (b == -1 && a == math.MinInt64) {
		if (a < 0) != (b < 0) {
			return math.MinInt64
		}
		return math.MaxInt64
	}
	return p
}
