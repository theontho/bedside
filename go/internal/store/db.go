package store

import (
	"encoding/binary"
	"fmt"
	"hash/crc32"
	"math"
	"os"

	"vitals/internal/codec"
	"vitals/internal/series"
	"vitals/internal/sys"
)

// None32 marks a missing slot in the open chunk's int32 columns.
const None32 = math.MinInt32

// Db is the live time-series database: the open raw chunk in memory, an
// append-only WAL for crash safety, hourly sealing, rollups and retention.
type Db struct {
	Root      string
	Tiers     Tiers
	Reg       *series.Registry
	Interval  uint32
	OpenStart int64
	SlotsN    uint32
	cols      [][]int32 // per registry id; nil until used
	scratch   codec.Scratch

	walFile     *os.File
	walBuf      codec.Buf
	walDefined  int
	walPrev     []int64
	lastSyncNs  uint64
	SyncEveryNs uint64
	WalBytes    uint64
	LastT       int64
	Sealed      uint64
	Log         func(string)
}

func NewDb(root string, tiers Tiers, reg *series.Registry) (*Db, error) {
	if err := sys.Mkdirp(TierDir(root, "raw")); err != nil {
		return nil, err
	}
	return &Db{
		Root: root, Tiers: tiers, Reg: reg,
		Interval: tiers.Raw.Interval, SlotsN: tiers.Raw.Slots(),
		SyncEveryNs: 5e9,
		Log:         func(m string) { sys.Eprintf("vitals: %s\n", m) },
	}, nil
}

func (db *Db) walPath() string { return db.Root + "/wal" }

func (db *Db) colAlloc(id uint32) []int32 {
	for int(id) >= len(db.cols) {
		db.cols = append(db.cols, nil)
	}
	if db.cols[id] == nil {
		c := make([]int32, db.SlotsN)
		for i := range c {
			c[i] = None32
		}
		db.cols[id] = c
	}
	return db.cols[id]
}

func (db *Db) clearOpen() {
	for i := range db.cols {
		db.cols[i] = nil
	}
}

func clampStored(v int64) int32 {
	return int32(max(math.MinInt32+1, min(math.MaxInt32, v)))
}

func (db *Db) put(id uint32, slot uint32, v int64) {
	db.colAlloc(id)[slot] = clampStored(v)
}

// Col returns the open column of id (nil when none).
func (db *Db) Col(id uint32) []int32 {
	if int(id) < len(db.cols) {
		return db.cols[id]
	}
	return nil
}

// ValueAt is the value of series id at the slot for time t, or Missing.
func (db *Db) ValueAt(id uint32, t int64) int64 {
	c := db.Col(id)
	if c == nil || t < db.OpenStart {
		return Missing
	}
	slot := FloorDiv(t-db.OpenStart, int64(db.Interval))
	if slot >= int64(db.SlotsN) {
		return Missing
	}
	if v := c[slot]; v != None32 {
		return int64(v)
	}
	return Missing
}

// ------------------------------------------------------------ WAL

func walRecord(b *codec.Buf, payload []byte) {
	b.U32(uint32(len(payload)))
	b.U32(crc32.ChecksumIEEE(payload))
	b.Bytes(payload)
}

func (db *Db) walHeader() {
	var p codec.Buf
	p.Byte('H')
	p.I64(db.OpenStart)
	p.U32(db.Interval)
	walRecord(&db.walBuf, p.B)
	db.walDefined = 0
	db.walPrev = db.walPrev[:0]
}

func (db *Db) walSample(slot uint32, vals []int64) {
	var p codec.Buf
	for db.walDefined < len(vals) {
		id := db.walDefined
		s := db.Reg.Get(uint32(id))
		p.Clear()
		p.Byte('D')
		p.Varint(uint64(id))
		p.Varint(uint64(s.Scale))
		p.Str(s.Name)
		walRecord(&db.walBuf, p.B)
		db.walDefined++
		db.walPrev = append(db.walPrev, 0)
	}
	p.Clear()
	p.Byte('S')
	p.Varint(uint64(slot))
	p.Varint(uint64(len(vals)))
	for i, v := range vals {
		if v == Missing {
			p.Varint(0)
		} else {
			cv := int64(clampStored(v))
			p.Varint(codec.Zigzag(cv-db.walPrev[i]) + 1)
			db.walPrev[i] = cv
		}
	}
	walRecord(&db.walBuf, p.B)
}

// Sync writes buffered WAL records and fsyncs.
func (db *Db) Sync() {
	if db.walBuf.Len() == 0 || db.walFile == nil {
		return
	}
	if _, err := db.walFile.Write(db.walBuf.B); err != nil {
		sys.Eprintf("vitals: WAL write failed: %v\n", err)
		return
	}
	db.WalBytes += uint64(db.walBuf.Len())
	_ = db.walFile.Sync()
	db.walBuf.Clear()
}

func (db *Db) walReset() error {
	if db.walFile != nil {
		db.walFile.Close()
	}
	f, err := os.OpenFile(db.walPath(), os.O_WRONLY|os.O_CREATE|os.O_TRUNC|os.O_APPEND, 0o600)
	if err != nil {
		db.walFile = nil
		return err
	}
	db.walFile = f
	db.walBuf.Clear()
	db.WalBytes = 0
	db.walHeader()
	return nil
}

// Recover restores the open chunk from the WAL (tolerating a torn tail),
// then starts a fresh WAL. A stale chunk is sealed right away.
func (db *Db) Recover(now int64) error {
	data, err := sys.ReadFileMax(db.walPath(), 1<<30)
	if err != nil {
		if sys.IsNotExist(err) {
			db.OpenStart = db.Tiers.Raw.ChunkStart(now)
			return db.walReset()
		}
		return err
	}
	res := db.replay(data)
	if res.ok {
		if sys.Exists(ChunkPath(TierDir(db.Root, "raw"), db.OpenStart)) {
			// sealed but not truncated before a crash
			db.clearOpen()
			db.OpenStart = db.Tiers.Raw.ChunkStart(now)
		} else if db.OpenStart+int64(db.Tiers.Raw.ChunkSecs) <= now {
			if err := db.SealOpen(); err != nil {
				return err
			}
			db.OpenStart = db.Tiers.Raw.ChunkStart(now)
		}
		if res.torn {
			db.Log(fmt.Sprintf("WAL: dropped torn tail after %d samples", res.samples))
		}
	} else {
		db.clearOpen()
		db.OpenStart = db.Tiers.Raw.ChunkStart(now)
	}
	if err := db.walReset(); err != nil {
		return err
	}
	db.rewriteWal()
	db.Sync()
	return nil
}

type replayResult struct {
	ok, torn bool
	samples  int
}

func (db *Db) replay(data []byte) replayResult {
	r := codec.NewReader(data)
	var idmap []uint32
	var prev []int64
	haveHeader := false
	samples := 0
	for r.Rest() > 0 {
		if r.Rest() < 8 {
			return replayResult{haveHeader, true, samples}
		}
		ln, _ := r.U32()
		crc, _ := r.U32()
		if uint64(ln) > uint64(r.Rest()) {
			return replayResult{haveHeader, true, samples}
		}
		payload, _ := r.Take(uint64(ln))
		if len(payload) == 0 || crc32.ChecksumIEEE(payload) != crc {
			return replayResult{haveHeader, true, samples}
		}
		pr := codec.NewReader(payload)
		ty, _ := pr.Byte()
		switch ty {
		case 'H':
			st, err := pr.I64()
			if err != nil {
				return replayResult{false, true, 0}
			}
			iv, err := pr.U32()
			if err != nil {
				return replayResult{false, true, 0}
			}
			if iv != db.Interval {
				return replayResult{false, false, 0}
			}
			// a start far outside any real clock would overflow slot
			// arithmetic later; treat the WAL as unusable
			if st <= -SaneTime || st >= SaneTime {
				return replayResult{false, false, 0}
			}
			db.OpenStart = st
			haveHeader = true
		case 'D':
			id, err := pr.Varint()
			if err != nil {
				goto done
			}
			scale, err := pr.Varint()
			if err != nil {
				goto done
			}
			name, err := pr.Str()
			if err != nil {
				goto done
			}
			if id != uint64(len(idmap)) {
				goto done
			}
			idmap = append(idmap, db.Reg.Add(string(name), uint32(min(max(scale, 1), 1<<30))))
			prev = append(prev, 0)
		case 'S':
			if !haveHeader {
				goto done
			}
			slot, err := pr.Varint()
			if err != nil {
				goto done
			}
			n, err := pr.Varint()
			if err != nil {
				goto done
			}
			if slot >= uint64(db.SlotsN) || n > uint64(len(idmap)) {
				goto done
			}
			for i := 0; i < int(n); i++ {
				x, err := pr.Varint()
				if err != nil {
					break
				}
				if x == 0 {
					continue
				}
				// wrapping: a CRC-valid record with wild deltas must not
				// stop the daemon from starting
				prev[i] += codec.Unzigzag(x - 1)
				db.put(idmap[i], uint32(slot), prev[i])
			}
			samples++
			db.LastT = db.OpenStart + int64(slot)*int64(db.Interval)
		default:
			goto done
		}
	}
done:
	return replayResult{haveHeader, false, samples}
}

func (db *Db) rewriteWal() {
	nreg := db.Reg.Count()
	vals := make([]int64, nreg)
	for slot := uint32(0); slot < db.SlotsN; slot++ {
		any := false
		for id := range vals {
			vals[id] = Missing
			if id < len(db.cols) && db.cols[id] != nil && db.cols[id][slot] != None32 {
				vals[id] = int64(db.cols[id][slot])
				any = true
			}
		}
		if any {
			db.walSample(slot, vals)
		}
	}
}

// ------------------------------------------------------------ append / seal

// Append adds a sample (values indexed by registry id) at unix time t.
func (db *Db) Append(t int64, vals []int64) error {
	if db.walFile == nil {
		if err := db.Recover(t); err != nil {
			return err
		}
	}
	if t < db.OpenStart {
		return nil // clock went backwards
	}
	if t >= db.OpenStart+int64(db.Tiers.Raw.ChunkSecs) {
		if err := db.SealOpen(); err != nil {
			return err
		}
		db.OpenStart = db.Tiers.Raw.ChunkStart(t)
		if err := db.walReset(); err != nil {
			return err
		}
	}
	slot := uint32(FloorDiv(t-db.OpenStart, int64(db.Interval)))
	for id, v := range vals {
		if v != Missing {
			db.put(uint32(id), slot, v)
		}
	}
	db.walSample(slot, vals)
	db.LastT = t
	if mono := sys.MonoNs(); mono-db.lastSyncNs >= db.SyncEveryNs {
		db.Sync()
		db.lastSyncNs = mono
	}
	return nil
}

// SealOpen encodes the open chunk to raw/<start>.vch, updates rollups and
// applies retention.
func (db *Db) SealOpen() error {
	any := false
	for _, c := range db.cols {
		if c != nil {
			any = true
			break
		}
	}
	if !any {
		return nil
	}
	w := NewChunkWriter(&db.scratch, KindRaw, db.OpenStart, db.Interval, db.SlotsN)
	var raws []RawSeries
	for id, c := range db.cols {
		if c == nil {
			continue
		}
		v64 := make([]int64, db.SlotsN)
		for i, x := range c {
			if x == None32 {
				v64[i] = Missing
			} else {
				v64[i] = int64(x)
			}
		}
		s := db.Reg.Get(uint32(id))
		raws = append(raws, RawSeries{Name: s.Name, Scale: s.Scale, Vals: v64})
		if err := w.AddSeries(s.Name, s.Scale, v64); err != nil {
			return err
		}
	}
	if err := sys.WriteAtomic(TierDir(db.Root, "raw"), ChunkName(db.OpenStart), w.Finish()); err != nil {
		return err
	}
	for _, tier := range db.Tiers.Rollups() {
		if err := RollupInto(&db.scratch, db.Root, tier, db.OpenStart, db.Interval, raws, nil); err != nil {
			sys.Eprintf("vitals: rollup %s failed: %v\n", tier.Name, err)
		}
	}
	db.clearOpen()
	db.Sealed++
	db.Retention(sys.Now())
	return nil
}

func (db *Db) Retention(now int64) {
	for _, t := range db.Tiers.All() {
		ApplyRetention(db.Root, t, now)
	}
}

// Close flushes the WAL (the open chunk stays in it for the next start).
func (db *Db) Close() {
	db.Sync()
	if db.walFile != nil {
		db.walFile.Close()
		db.walFile = nil
	}
}

// Query reads the chosen tier's files plus the open chunk.
func (db *Db) Query(names []string, start, end int64, step uint32) *Result {
	tier := PickTier(&db.Tiers, start, step, sys.Now())
	res := NewResult(names, start, end, step, tier.Name)
	QueryFiles(db.Root, tier, res)
	for si := range res.Series {
		id, ok := db.Reg.Find(res.Series[si].Name)
		if !ok {
			continue
		}
		c := db.Col(id)
		if c == nil {
			continue
		}
		res.AddRawSlots(si, db.OpenStart, db.Interval, c, db.Reg.Get(id).Scale)
	}
	return res
}

// WalRecordBytes builds one WAL record (for tests and fuzzers).
func WalRecordBytes(payload []byte) []byte {
	var b codec.Buf
	walRecord(&b, payload)
	return b.B
}

var _ = binary.LittleEndian
