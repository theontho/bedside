package store

import (
	"math"
	"math/rand/v2"
	"os"
	"slices"
	"testing"

	"vitals/internal/codec"
	"vitals/internal/series"
	"vitals/internal/sys"
)

func TestChunkRoundTripAndCRC(t *testing.T) {
	var s codec.Scratch
	w := NewChunkWriter(&s, KindRaw, 3600, 1, 3600)
	a := make([]int64, 3600)
	for i := range a {
		a[i] = int64(i % 100)
	}
	b := make([]int64, 3600)
	for i := range b {
		b[i] = Missing
	}
	b[5] = -7
	w.AddSeries("cpu", 10, a)
	w.AddSeries("n.eth0.rx", 1, b)
	data := w.Finish()
	cr, err := OpenChunk(data)
	if err != nil || cr.Nseries != 2 {
		t.Fatal(err)
	}
	out := make([]int64, 3600)
	e, _ := cr.Next()
	if string(e.Name) != "cpu" || e.Scale != 10 {
		t.Fatal("entry 1")
	}
	DecodeEntry(e, [][]int64{out}, nil)
	if !slices.Equal(a, out) {
		t.Fatal("col 1")
	}
	e, _ = cr.Next()
	DecodeEntry(e, [][]int64{out}, nil)
	if !slices.Equal(b, out) {
		t.Fatal("col 2")
	}
	if e, _ := cr.Next(); e != nil {
		t.Fatal("extra entry")
	}
	cp := slices.Clone(data)
	cp[40] ^= 0x10
	if _, err := OpenChunk(cp); err == nil {
		t.Fatal("CRC missed a flip")
	}
}

func TestRollupsAndQueries(t *testing.T) {
	root := t.TempDir()
	var s codec.Scratch
	tiers := DefaultTiers()
	day := int64(1_796_515_200)
	vals := make([]int64, 3600)
	for i := range vals {
		vals[i] = int64(i)
	}
	RollupInto(&s, root, tiers.M1, day, 1, []RawSeries{{"x", 1, vals}}, nil)
	RollupInto(&s, root, tiers.M15, day, 1, []RawSeries{{"x", 1, vals}}, nil)
	for i := range vals {
		if i < 600 {
			vals[i] = Missing
		} else {
			vals[i] = 50
		}
	}
	RollupInto(&s, root, tiers.M1, day+3600, 1, []RawSeries{{"x", 1, vals}, {"y", 10, vals}}, nil)
	res := NewResult([]string{"x", "y", "z"}, day, day+7200, 60, "1m")
	QueryFiles(root, tiers.M1, res)
	x := res.Find("x")
	if x.Aggs[0].N != 60 || x.Aggs[0].Min != 0 || x.Aggs[0].Max != 59 {
		t.Fatal("bucket 0", x.Aggs[0])
	}
	if avg, _ := x.Aggs[0].Avg(); math.Abs(avg-29.5) > 0.51 {
		t.Fatal("avg", avg)
	}
	if x.Aggs[60].N != 0 || x.Aggs[70].Min != 50 {
		t.Fatal("hour 1")
	}
	y := res.Find("y")
	if y.Scale != 10 || y.Aggs[0].N != 0 || y.Aggs[100].N != 60 {
		t.Fatal("y")
	}
	if res.Find("z").Aggs[0].N != 0 {
		t.Fatal("z")
	}
	r2 := NewResult([]string{"x"}, day, day+3600, 3600, "15m")
	QueryFiles(root, tiers.M15, r2)
	a := r2.Series[0].Aggs[0]
	if avg, _ := a.Avg(); a.N != 3600 || a.Max != 3599 || math.Abs(avg-1799.5) > 0.6 {
		t.Fatal("15m", a)
	}
	t2 := tiers.M1
	t2.Retention = 86400
	if ApplyRetention(root, t2, day+86400+100) != 0 || ApplyRetention(root, t2, day+2*86400+100) != 1 {
		t.Fatal("retention")
	}
}

func TestPickTier(t *testing.T) {
	tiers := DefaultTiers()
	now := int64(1_800_000_000)
	for _, c := range []struct {
		start int64
		step  uint32
		want  string
	}{{now - 3600, 1, "raw"}, {now - 86400, 120, "1m"}, {now - 40*86400, 1, "1m"}, {now - 30*86400, 3600, "15m"}} {
		if got := PickTier(&tiers, c.start, c.step, now).Name; got != c.want {
			t.Errorf("%v: %s", c, got)
		}
	}
}

func TestBatchChangesNothingUntilFlush(t *testing.T) {
	root, ref := t.TempDir(), t.TempDir()
	var s codec.Scratch
	tiers := DefaultTiers()
	day := int64(1_796_515_200)
	vals := make([]int64, 3600)
	for i := range vals {
		vals[i] = int64(i)
	}
	raw := []RawSeries{{"x", 1, vals}}
	for k := int64(0); k < 2; k++ {
		RollupInto(&s, ref, tiers.M1, day+k*3600, 1, raw, nil)
		RollupInto(&s, ref, tiers.M15, day+k*3600, 1, raw, nil)
	}
	m1 := TierDir(root, "1m")
	final, tmp := ChunkPath(m1, day), m1+"/.tmp-"+ChunkName(day)
	// dropped without a flush: no chunk, no temp file left
	b := NewBatch(root)
	if err := RollupInto(&s, root, tiers.M1, day, 1, raw, b); err != nil {
		t.Fatal(err)
	}
	if sys.Exists(final) || !sys.Exists(tmp) {
		t.Fatal("written before a flush")
	}
	b.Discard()
	if sys.Exists(tmp) {
		t.Fatal("temp file left")
	}
	b = NewBatch(root)
	for k := int64(0); k < 2; k++ {
		if err := RollupInto(&s, root, tiers.M1, day+k*3600, 1, raw, b); err != nil {
			t.Fatal(err)
		}
		if err := RollupInto(&s, root, tiers.M15, day+k*3600, 1, raw, b); err != nil {
			t.Fatal(err)
		}
	}
	if len(b.Pending) != 2 || sys.Exists(final) { // one file per tier, rewritten
		t.Fatal("pending", b.Pending)
	}
	if err := b.Flush(); err != nil || len(b.Pending) != 0 {
		t.Fatal("flush", err)
	}
	for _, tier := range []Tier{tiers.M1, tiers.M15} {
		cs := tier.ChunkStart(day)
		got, e1 := ReadChunk(TierDir(root, tier.Name), cs)
		want, e2 := ReadChunk(TierDir(ref, tier.Name), cs)
		if e1 != nil || e2 != nil || string(got) != string(want) {
			t.Fatal("flushed chunk differs", tier.Name)
		}
	}
}

func TestMergeBuckets(t *testing.T) {
	root := t.TempDir()
	var s codec.Scratch
	tiers := DefaultTiers()
	start := int64(1_796_601_600)
	n, mn, av, mx := make([]int64, 30), make([]int64, 30), make([]int64, 30), make([]int64, 30)
	for i := range n {
		n[i], mn[i], av[i], mx[i] = 60, int64(i), int64(10+i), int64(100+i)
	}
	n[5] = 0
	MergeBuckets(&s, root, tiers.M15, []BucketSeries{{"cpu", 10, start, 60, n, mn, av, mx}}, nil)
	res := NewResult([]string{"cpu"}, start, start+1800, 900, "15m")
	QueryFiles(root, tiers.M15, res)
	a := res.Find("cpu").Aggs
	if a[0].N != 14*60 || a[0].Min != 0 || a[0].Max != 114 || a[1].N != 15*60 || a[1].Max != 129 {
		t.Fatal(a[0], a[1])
	}
	if want := float64(255-15) / 14; math.Abs(a[0].Sum/float64(a[0].N)-want) > 0.5 {
		t.Fatal("avg")
	}
}

func TestInt128Avg(t *testing.T) {
	var s int128
	for _, v := range []int64{math.MaxInt64, math.MaxInt64, math.MaxInt64 - 2} {
		s.add(v)
	}
	if got := s.avgHalfUp(3); got != math.MaxInt64-1 {
		t.Fatal(got)
	}
	var m int128
	for _, v := range []int64{-3, -4} {
		m.add(v)
	}
	if got := m.avgHalfUp(2); got != -3 { // floor((-14+2)/4) = -3
		t.Fatal(got)
	}
	var z int128
	z.add(math.MinInt64)
	z.add(math.MinInt64)
	if got := z.avgHalfUp(2); got != math.MinInt64 {
		t.Fatal(got)
	}
}

func TestRescaleSaturates(t *testing.T) {
	// as Zig main: a corrupt scale saturates, 0 * inf is 0
	if Rescale(5, 0, 10) != math.MaxInt64 || Rescale(-5, 0, 10) != math.MinInt64 || Rescale(0, 0, 10) != 0 || Rescale(math.MaxInt64, 1, 1000) != math.MaxInt64 {
		t.Fatal("rescale")
	}
}

func TestNewResultSaturates(t *testing.T) {
	if r := NewResult([]string{"x"}, math.MaxInt64-10, math.MinInt64, 1, "raw"); r.Nb != 0 {
		t.Fatal(r.Nb)
	}
	if r := NewResult([]string{"x"}, math.MaxInt64-10, math.MaxInt64, math.MaxUint32, "raw"); r.Nb != 1 {
		t.Fatal(r.Nb)
	}
}

func TestDbRecoverTornTailSeal(t *testing.T) {
	root := t.TempDir()
	hour := int64(1_796_594_400)
	quiet := func(string) {}
	{
		reg := series.NewRegistry()
		db, _ := NewDb(root, DefaultTiers(), reg)
		db.Recover(hour + 10)
		reg.Add("cpu", 10)
		reg.Add("mem.used", 1)
		for tt := hour + 10; tt < hour+110; tt++ {
			db.Append(tt, []int64{(tt % 7) * 10, 1000 + tt%3})
		}
		db.Sync()
		db.Close()
		f, _ := os.OpenFile(root+"/wal", os.O_WRONLY|os.O_APPEND, 0)
		f.Write([]byte{50, 0, 0, 0, 1, 2})
		f.Close()
	}
	{
		reg := series.NewRegistry()
		reg.Add("mem.used", 1)
		db, _ := NewDb(root, DefaultTiers(), reg)
		defer db.Close()
		db.Log = quiet
		db.Recover(hour + 200)
		cpu, _ := reg.Find("cpu")
		mem, _ := reg.Find("mem.used")
		if db.ValueAt(cpu, hour+50) != ((hour+50)%7)*10 || db.ValueAt(mem, hour+109) != 1000+(hour+109)%3 || db.ValueAt(mem, hour+110) != Missing {
			t.Fatal("recovered values")
		}
		vals := []int64{5, Missing}
		vals[mem] = 7
		vals[cpu] = 3
		db.Append(hour+200, vals)
		db.Append(hour+3600+5, vals)
		q := db.Query([]string{"cpu", "mem.used"}, hour, hour+7200, 60)
		if q.Tier != "1m" || q.Find("cpu").Aggs[1].N != 50 || q.Find("cpu").Aggs[60].N != 1 {
			t.Fatal("query", q.Tier)
		}
		r := db.Query([]string{"cpu"}, hour, hour+7200, 1)
		if r.Tier != "raw" || r.Series[0].Aggs[200].Min != 3 {
			t.Fatal("raw query")
		}
		db.Close()
	}
	{
		reg := series.NewRegistry()
		db, _ := NewDb(root, DefaultTiers(), reg)
		db.Recover(hour + 3700)
		cpu, _ := reg.Find("cpu")
		if db.ValueAt(cpu, hour+3605) != 3 {
			t.Fatal("new hour")
		}
		db.Close()
	}
	{
		reg := series.NewRegistry()
		db, _ := NewDb(root, DefaultTiers(), reg)
		db.Recover(hour + 4*3600)
		if got := ListChunks(TierDir(root, "raw")); !slices.Equal(got, []int64{hour, hour + 3600}) {
			t.Fatal(got)
		}
		db.Close()
	}
}

func TestWalGarbage(t *testing.T) {
	root := t.TempDir()
	r := rand.New(rand.NewPCG(99, 0))
	for iter := 0; iter < 300; iter++ {
		reg := series.NewRegistry()
		db, _ := NewDb(root, DefaultTiers(), reg)
		db.Log = func(string) {}
		junk := make([]byte, r.IntN(300))
		for i := range junk {
			junk[i] = byte(r.IntN(256))
		}
		os.WriteFile(root+"/wal", junk, 0o600)
		db.Recover(1_796_594_400 + 5)
		db.Close()
	}
}

func TestWalOverflowingDeltas(t *testing.T) {
	root := t.TempDir()
	reg := series.NewRegistry()
	db, _ := NewDb(root, DefaultTiers(), reg)
	db.Log = func(string) {}
	now := int64(1_796_594_400 + 5)
	var wal, p codec.Buf
	p.Byte('H')
	p.I64(db.Tiers.Raw.ChunkStart(now))
	p.U32(db.Interval)
	wal.Bytes(WalRecordBytes(p.B))
	p.Clear()
	p.Byte('D')
	p.Varint(0)
	p.Varint(1)
	p.Str("x")
	wal.Bytes(WalRecordBytes(p.B))
	for slot := 0; slot < 3; slot++ {
		p.Clear()
		p.Byte('S')
		p.Varint(uint64(slot))
		p.Varint(1)
		p.Varint(math.MaxUint64 - 1)
		wal.Bytes(WalRecordBytes(p.B))
	}
	os.WriteFile(root+"/wal", wal.B, 0o600)
	if err := db.Recover(now); err != nil {
		t.Fatal(err)
	}
	// an absurd header start is rejected, not used for slot arithmetic
	p.Clear()
	p.Byte('H')
	p.I64(math.MaxInt64 - 100)
	p.U32(db.Interval)
	os.WriteFile(root+"/wal", WalRecordBytes(p.B), 0o600)
	if err := db.Recover(now); err != nil {
		t.Fatal(err)
	}
	db.Close()
}
