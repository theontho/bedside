package main

import (
	"bytes"
	"encoding/binary"
	"errors"
	"fmt"
	"hash/crc32"
	"math/rand/v2"
	"os"
	"strconv"
	"syscall"
	"time"

	"vitals/internal/codec"
	"vitals/internal/collect"
	"vitals/internal/config"
	"vitals/internal/jobs"
	"vitals/internal/report"
	"vitals/internal/series"
	"vitals/internal/store"
	"vitals/internal/sys"
)

func numOpt(a *args, name string, def uint64) uint64 {
	if v, ok := a.opt(name); ok {
		if n, err := strconv.ParseUint(v, 10, 64); err == nil {
			return n
		}
	}
	return def
}

func devCommand(cmd string, argv []string, a *args, cfg *config.Config) error {
	// argv: the positional words, the command first
	arg := func(i int) string {
		if len(argv) > i-1 {
			return argv[i-1]
		}
		return ""
	}
	switch cmd {
	case "chunk-stats":
		return report.ChunkStats(arg(2))
	case "recode":
		return recode(arg(2), arg(3))
	case "rebuild-rollups":
		return rebuildRollups(arg(2), arg(3))
	case "fuzz-chunks":
		return fuzzChunks(a.optS("--from"), a.optS("--out"), numOpt(a, "-n", 10000), numOpt(a, "--seed", 7))
	case "fuzz-wal":
		return fuzzWal(numOpt(a, "-n", 2000), numOpt(a, "--seed", 7))
	case "bench-sample":
		return benchSample(int(numOpt(a, "-n", 20)), int(numOpt(a, "--sleep-ms", 100)))
	case "bench-jobs":
		return benchJobs(cfg, int(numOpt(a, "-n", 20)))
	}
	return nil
}

// recode decodes a chunk, re-encodes it and says whether the bytes match.
func recode(in, out string) error {
	data, err := sys.ReadFileMax(in, 256<<20)
	if err != nil {
		return err
	}
	cr, err := store.OpenChunk(data)
	if err != nil {
		return err
	}
	var scratch codec.Scratch
	w := store.NewChunkWriter(&scratch, cr.Kind, cr.Start, cr.Interval, cr.Slots)
	var u []uint64
	for {
		e, err := cr.Next()
		if err != nil {
			return err
		}
		if e == nil {
			break
		}
		cols := make([][]int64, e.Ncols)
		for k := range cols {
			cols[k] = make([]int64, cr.Slots)
		}
		if u, err = store.DecodeEntry(e, cols, u); err != nil {
			return err
		}
		if err := w.AddSeries(string(e.Name), e.Scale, cols...); err != nil {
			return err
		}
	}
	enc := w.Finish()
	if out != "" {
		if err := os.WriteFile(out, enc, 0o600); err != nil {
			return err
		}
	}
	if bytes.Equal(enc, data) {
		fmt.Printf("%s: identical (%d bytes)\n", in, len(enc))
		return nil
	}
	fmt.Printf("%s: DIFFERENT (%d bytes in, %d out)\n", in, len(data), len(enc))
	os.Exit(1)
	return nil
}

// rebuildRollups recomputes the 1m and 15m tiers of DST from SRC's raw chunks.
func rebuildRollups(src, dst string) error {
	if src == "" || dst == "" {
		sys.Eprintf("usage: vitals rebuild-rollups SRC DST\n")
		os.Exit(2)
	}
	tiers := store.DefaultTiers()
	var scratch codec.Scratch
	dir := store.TierDir(src, "raw")
	var u []uint64
	n := 0
	for _, s := range store.ListChunks(dir) {
		data, err := store.ReadChunk(dir, s)
		if err != nil {
			continue
		}
		cr, err := store.OpenChunk(data)
		if err != nil || cr.Kind != store.KindRaw || !cr.Sane() {
			continue
		}
		var raws []store.RawSeries
		for {
			e, err := cr.Next()
			if e == nil || err != nil {
				break
			}
			v := make([]int64, cr.Slots)
			if u, err = store.DecodeEntry(e, [][]int64{v}, u); err != nil {
				continue
			}
			raws = append(raws, store.RawSeries{Name: string(e.Name), Scale: e.Scale, Vals: v})
		}
		for _, t := range tiers.Rollups() {
			if err := store.RollupInto(&scratch, dst, t, cr.Start, cr.Interval, raws, nil); err != nil {
				return err
			}
		}
		n++
	}
	fmt.Printf("rebuilt rollups from %d raw chunks\n", n)
	return nil
}

// mutate applies 1..8 random edits: bit flips, random or boundary bytes,
// insertions, deletions and runs of bytes >= 0x80 (long varints, huge counts).
func mutate(r *rand.Rand, b []byte, protect int) []byte {
	edits := 1 + r.IntN(8)
	for e := 0; e < edits; e++ {
		if len(b) <= protect {
			b = append(b, byte(r.IntN(256)))
			continue
		}
		pos := protect + r.IntN(len(b)-protect)
		switch r.IntN(6) {
		case 0:
			b[pos] ^= 1 << r.IntN(8)
		case 1:
			b[pos] = byte(r.IntN(256))
		case 2:
			b[pos] = [...]byte{0, 1, 0x7f, 0x80, 0xff}[r.IntN(5)]
		case 3:
			n := 1 + r.IntN(8)
			ins := make([]byte, n)
			for i := range ins {
				ins[i] = byte(r.IntN(256))
			}
			b = append(b[:pos], append(ins, b[pos:]...)...)
		case 4:
			n := min(1+r.IntN(8), len(b)-pos)
			b = append(b[:pos], b[pos+n:]...)
		case 5:
			n := min(1+r.IntN(10), len(b)-pos)
			for i := 0; i < n; i++ {
				b[pos+i] = 0x80 | byte(r.IntN(128))
			}
		}
	}
	return b
}

type seedChunk struct {
	tier string
	data []byte
}

func fuzzChunks(from, out string, iters, seed uint64) error {
	if from == "" {
		sys.Eprintf("usage: vitals fuzz-chunks --from DATA [--out DIR] [-n N] [--seed S]\n")
		os.Exit(2)
	}
	r := rand.New(rand.NewPCG(seed, 0x5eed))
	var seeds []seedChunk
	for _, t := range []string{"raw", "1m", "15m"} {
		dir := store.TierDir(from, t)
		starts := store.ListChunks(dir)
		for i := max(len(starts)-4, 0); i < len(starts); i++ {
			if d, err := store.ReadChunk(dir, starts[i]); err == nil {
				seeds = append(seeds, seedChunk{t, d})
			}
		}
	}
	if len(seeds) == 0 {
		sys.Eprintf("vitals: no chunks under %s\n", from)
		os.Exit(1)
	}
	if out != "" {
		for _, t := range []string{"raw", "1m", "15m"} {
			sys.Mkdirp(store.TierDir(out, t))
		}
	}
	decoded, rejected := 0, 0
	var cols []int64
	var u []uint64
	for it := uint64(0); it < iters; it++ {
		sd := seeds[r.IntN(len(seeds))]
		b := append([]byte(nil), sd.data[:len(sd.data)-4]...)
		protect := 4
		if r.IntN(4) == 0 {
			protect = 0
		}
		b = mutate(r, b, protect)
		b = binary.LittleEndian.AppendUint32(b, crc32.ChecksumIEEE(b))
		ok := false
		if cr, err := store.OpenChunk(b); err == nil {
			ok = true
			for {
				e, err := cr.Next()
				if err != nil {
					ok = false
					break
				}
				if e == nil {
					break
				}
				need := int(cr.Slots) * e.Ncols
				if cap(cols) < need {
					cols = make([]int64, need)
				}
				outs := make([][]int64, e.Ncols)
				for k := range outs {
					outs[k] = cols[k*int(cr.Slots) : (k+1)*int(cr.Slots)]
				}
				if u, err = store.DecodeEntry(e, outs, u); err != nil {
					ok = false
					break
				}
			}
		}
		if ok {
			decoded++
		} else {
			rejected++
		}
		if out != "" {
			sys.WriteAtomic(store.TierDir(out, sd.tier), strconv.FormatUint(1796000000+it*60, 10)+".vch", b)
		}
	}
	fmt.Printf("%d mutations: %d decoded, %d rejected, 0 crashes\n", iters, decoded, rejected)
	if out != "" {
		tiers := store.DefaultTiers()
		for _, t := range tiers.All() {
			res := store.NewResult([]string{"cpu", "mem.used", "load1"}, 1796000000, 1796000000+int64(iters)*60+30*86400, 600, t.Name)
			store.QueryFiles(out, t, res)
		}
		fmt.Printf("queried the corpus in every tier: 0 crashes\n")
	}
	return nil
}

// fuzzWal replays CRC-valid mutated WALs (and WALs with wild deltas).
func fuzzWal(iters, seed uint64) error {
	r := rand.New(rand.NewPCG(seed, 0xa11))
	root, err := os.MkdirTemp("", "vitals-go-fuzzwal-")
	if err != nil {
		return err
	}
	defer os.RemoveAll(root)
	now := int64(1796594400 + 5)
	// a valid WAL to start from
	base := func() []byte {
		reg := series.NewRegistry()
		db, _ := store.NewDb(root, store.DefaultTiers(), reg)
		db.Log = func(string) {}
		os.Remove(root + "/wal")
		db.Recover(now)
		reg.Add("cpu", 10)
		reg.Add("mem.used", 1)
		reg.Add("n.eth0.rx", 1)
		for t := now; t < now+200; t++ {
			db.Append(t, []int64{t % 1000, 50000 + t%7, codec.Missing})
		}
		db.Close()
		d, _ := os.ReadFile(root + "/wal")
		return d
	}()
	// split into records
	var recs [][]byte
	for p := 0; p+8 <= len(base); {
		n := int(binary.LittleEndian.Uint32(base[p:]))
		recs = append(recs, append([]byte(nil), base[p+8:p+8+n]...))
		p += 8 + n
	}
	recovered := 0
	for it := uint64(0); it < iters; it++ {
		var wal []byte
		for _, rec := range recs {
			p := append([]byte(nil), rec...)
			if r.IntN(10) == 0 {
				p = mutate(r, p, 0)
			}
			if r.IntN(50) == 0 {
				// a sample with deltas that overflow int64
				p = []byte{'S', byte(r.IntN(100)), 3}
				for k := 0; k < 3; k++ {
					p = binary.AppendUvarint(p, ^uint64(0)-uint64(r.IntN(3)))
				}
			}
			if len(p) == 0 {
				continue
			}
			wal = append(wal, store.WalRecordBytes(p)...)
		}
		if r.IntN(5) == 0 && len(wal) > 0 {
			wal = wal[:r.IntN(len(wal))] // torn tail
		}
		os.WriteFile(root+"/wal", wal, 0o600)
		reg := series.NewRegistry()
		db, err := store.NewDb(root, store.DefaultTiers(), reg)
		if err != nil {
			return err
		}
		db.Log = func(string) {}
		if err := db.Recover(now + int64(r.IntN(2))*3600); err == nil {
			recovered++
		}
		db.Close()
		os.RemoveAll(store.TierDir(root, "raw"))
		os.RemoveAll(store.TierDir(root, "1m"))
		os.RemoveAll(store.TierDir(root, "15m"))
	}
	fmt.Printf("%d mutated WALs: %d recovered, 0 crashes\n", iters, recovered)
	return nil
}

func cpuTime() time.Duration {
	var ru syscall.Rusage
	syscall.Getrusage(syscall.RUSAGE_SELF, &ru)
	return time.Duration(ru.Utime.Nano() + ru.Stime.Nano())
}

func benchSample(n, pause int) error {
	reg := series.NewRegistry()
	col, err := collect.New(reg)
	if err != nil {
		return err
	}
	defer col.Close()
	var s series.Sample
	s.Reset(reg.Count(), sys.Now())
	if err := col.Sample(&s); err != nil {
		return err
	}
	t0 := time.Now()
	c0 := cpuTime()
	for i := 0; i < n; i++ {
		time.Sleep(time.Duration(pause) * time.Millisecond)
		s.Reset(reg.Count(), sys.Now())
		if err := col.Sample(&s); err != nil {
			return err
		}
	}
	el := time.Since(t0) - time.Duration(n*pause)*time.Millisecond
	cpu := cpuTime() - c0
	out := sys.NewOut()
	defer out.Flush()
	out.Printf("%d series, %d samples, avg %d us/sample wall, %d us/sample CPU\n", reg.Count(), n, el.Microseconds()/int64(max(n, 1)), cpu.Microseconds()/int64(max(n, 1)))
	if p, ok := col.(collect.Profiler); ok {
		names, ns := p.Profile()
		for i := range names {
			out.Printf("  %s: %d us\n", names[i], ns[i]/uint64(n+1)/1000)
		}
	}
	for i, sr := range reg.List {
		v := s.Get(uint32(i))
		if v == series.Missing {
			out.Printf("%s=-  ", sr.Name)
		} else {
			out.Printf("%s=%d/%d  ", sr.Name, v, sr.Scale)
		}
	}
	out.Printf("\n")
	return nil
}

func benchJobs(cfg *config.Config, n int) error {
	reg := series.NewRegistry()
	col, err := collect.New(reg)
	if err != nil {
		return err
	}
	defer col.Close()
	tr, err := jobs.NewTracker(cfg, col)
	if err != nil {
		return err
	}
	defer tr.Close()
	var s series.Sample
	t := sys.Now()
	t -= t % 2
	c0 := cpuTime()
	for i := 0; i < n+2; i++ {
		if i == 2 {
			c0 = cpuTime()
		}
		time.Sleep(2 * time.Second)
		s.Reset(reg.Count(), sys.Now())
		if err := col.Sample(&s); err != nil {
			return err
		}
		if err := tr.Tick(t, col); err != nil {
			return err
		}
		t += 2
	}
	fmt.Printf("total: %d us/tick (sampler + tracker CPU)\n", (cpuTime()-c0).Microseconds()/int64(max(n, 1)))
	return nil
}

var _ = errors.New
