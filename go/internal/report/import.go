package report

// `vitals import-host-telemetry DIR`: import the archives of the older
// Python host-telemetry collector (DIR holds raw/, 1m/ and 15m/ with
// YYYY-MM-DD.htz (xz) and .csv files). See import.zig for the rules: raw
// rows become raw chunks and rollups; days without raw files merge their 1m
// (and 15m) buckets; hours vitals already has are skipped.

import (
	"encoding/binary"
	"errors"
	"hash/crc32"
	"math"
	"os"
	"sort"
	"strconv"
	"strings"
	"syscall"

	"vitals/internal/codec"
	"vitals/internal/config"
	"vitals/internal/store"
	"vitals/internal/sys"
	"vitals/internal/xz"
)

const missing = codec.Missing

var (
	errCorrupt          = errors.New("Corrupt")
	errInvalidCharacter = errors.New("InvalidCharacter")
	errOverflow         = errors.New("Overflow")
)

type segment struct {
	specs []string
	cols  [][]int64
}

func (s *segment) rows() int {
	if len(s.cols) > 0 {
		return len(s.cols[0])
	}
	return 0
}

type table struct {
	host     string
	segments []*segment
}

func specName(spec string) string {
	if i := strings.IndexByte(spec, '/'); i >= 0 {
		return spec[:i]
	}
	return spec
}

func specScale(spec string) uint32 {
	i := strings.IndexByte(spec, '/')
	if i < 0 {
		return 1
	}
	v, err := strconv.ParseUint(spec[i+1:], 10, 32)
	if err != nil {
		return 1
	}
	return max(1, uint32(v)) // "x/0" would write chunks with scale 0
}

// zigInt parses like Zig's std.fmt.parseInt(i64, s, 10), with its error names.
func zigInt(s string) (int64, error) {
	v, err := strconv.ParseInt(s, 10, 64)
	if err != nil {
		if errors.Is(err, strconv.ErrRange) {
			return 0, errOverflow
		}
		return 0, errInvalidCharacter
	}
	return v, nil
}

// parseTable parses decompressed .htz text or live .csv text.
func parseTable(text string, archive bool) (*table, error) {
	t := &table{}
	lines := strings.Split(text, "\n")
	var cur *segment
	li := 0
	next := func() (string, bool) {
		if li >= len(lines) {
			return "", false
		}
		li++
		return lines[li-1], true
	}
	for {
		line, ok := next()
		if !ok {
			break
		}
		if line == "" {
			continue
		}
		if line[0] == '#' {
			if strings.HasPrefix(line, "#ht1") {
				for _, w := range strings.Split(line, " ") {
					if strings.HasPrefix(w, "host=") {
						t.host = w[5:]
					}
				}
			} else if strings.HasPrefix(line, "#cols ") {
				specs := strings.Split(line[6:], ",")
				cur = &segment{specs: specs, cols: make([][]int64, len(specs))}
				t.segments = append(t.segments, cur)
				if archive {
					rl, ok := next()
					if !ok || !strings.HasPrefix(rl, "#rows ") {
						return nil, errCorrupt
					}
					nr, err := strconv.ParseUint(strings.Trim(rl[6:], " \r"), 10, 64)
					if err != nil {
						if errors.Is(err, strconv.ErrRange) {
							return nil, errOverflow
						}
						return nil, errInvalidCharacter
					}
					// each row needs at least one byte in the text
					if nr > uint64(len(text)) {
						return nil, errCorrupt
					}
					nrows := int(nr)
					for c := range cur.cols {
						cl, ok := next()
						if !ok {
							return nil, errCorrupt
						}
						col := make([]int64, 0, nrows)
						var prev int64
						if nrows > 0 {
							for _, field := range strings.Split(cl, ",") {
								if len(col) >= nrows {
									return nil, errCorrupt
								}
								if field == "" {
									col = append(col, missing)
									continue
								}
								delta, err := zigInt(field)
								if err != nil {
									return nil, err
								}
								s := prev + delta
								if (delta > 0 && s < prev) || (delta < 0 && s > prev) {
									return nil, errCorrupt
								}
								prev = s
								col = append(col, prev)
							}
						}
						if len(col) != nrows {
							return nil, errCorrupt
						}
						cur.cols[c] = col
					}
				}
			}
			continue
		}
		if archive || cur == nil {
			continue
		}
		// live CSV row; a torn last line has the wrong field count
		fields := strings.Split(line, ",")
		if len(fields) > 512 || len(fields) != len(cur.specs) {
			continue
		}
		vals := make([]int64, len(fields))
		bad := false
		for i, f := range fields {
			if f == "" {
				vals[i] = missing
				continue
			}
			v, err := strconv.ParseInt(f, 10, 64)
			if err != nil {
				bad = true
				break
			}
			vals[i] = v
		}
		if bad || vals[0] == missing {
			continue
		}
		for i := range cur.cols {
			cur.cols[i] = append(cur.cols[i], vals[i])
		}
	}
	for _, sg := range t.segments {
		if len(sg.cols) > 0 {
			for _, ts := range sg.cols[0] {
				if ts < 0 || ts >= maxImportTime {
					return nil, errCorrupt
				}
			}
		}
	}
	return t, nil
}

// maxImportTime: timestamps an archive may hold, 1970 to about 2514.
const maxImportTime = int64(1) << 34

type target struct {
	name  string
	scale uint32 // 0 = keep the source scale
	mul   float64
}

// mapName maps a host-telemetry metric to a vitals series (false = drop).
func mapName(name string) (target, bool) {
	fixed := [][3]string{
		{"cpu", "cpu", "10"}, {"usr", "cpu.usr", "1"}, {"sys", "cpu.sys", "1"},
		{"iow", "cpu.iow", "1"}, {"nic", "cpu.nice", "1"}, {"load1", "load1", "100"},
		{"run", "procs.run", "1"}, {"blk", "procs.blk", "1"}, {"forks", "forks", "1"},
		{"mused", "mem.used", "1"}, {"mavail", "mem.avail", "1"}, {"mcache", "mem.cache", "1"},
		{"swap", "swap.used", "1"}, {"zorig", "zram.orig", "1"}, {"zmem", "zram.mem", "1"},
		{"arc", "arc.size", "1"}, {"therm", "thermal", "1"}, {"batt", "batt", "1"},
		{"ac", "ac", "1"}, {"procs", "procs", "1"},
	}
	for _, f := range fixed {
		if name == f[0] {
			sc, _ := strconv.Atoi(f[2])
			return target{f[1], uint32(sc), 1}, true
		}
	}
	sw := strings.HasPrefix
	switch {
	case sw(name, "st."):
		rest := name[3:]
		full := strings.HasSuffix(rest, "f")
		base := rest
		suf := ""
		if full {
			base = rest[:len(rest)-1]
			suf = ".f"
		}
		return target{"psi." + base + suf, 1, 0.1}, true
	case sw(name, "psi."):
		return target{}, false
	case sw(name, "ag."), sw(name, "t."):
		return target{name, 1, 1}, true
	case (sw(name, "d.") && !strings.HasSuffix(name, ".io")) || sw(name, "n."):
		return target{name, 1, 1}, true
	case name == "p.in" || name == "p.batt":
		return target{"ht." + name, 10, 1}, true
	case sw(name, "p."):
		return target{name, 10, 1}, true
	case len(name) > 3 && name[0] == 'g' && name[1] >= '0' && name[1] <= '9':
		if strings.HasSuffix(name, ".pw") {
			return target{name, 10, 1}, true
		}
		return target{name, 1, 1}, true
	}
	return target{"ht." + name, 0, 1}, true
}

// convert rescales a value; Zig panics when the result does not fit
// (@intFromFloat), Go saturates.
func convert(v int64, fromScale uint32, tgt target) int64 {
	scale := tgt.scale
	if scale == 0 {
		scale = fromScale
	}
	if scale == fromScale && tgt.mul == 1 {
		return v
	}
	real := float64(v) / float64(max(fromScale, 1)) * tgt.mul
	return sys.RoundI64(real * float64(scale))
}

type importStats struct{ hours, skipped, rawChunks, bucketFiles, rows int }

type mapped struct {
	tgt       target
	fromScale uint32
	ok        bool
}

func mapSegment(sg *segment) []mapped {
	m := make([]mapped, len(sg.specs))
	for i, sp := range sg.specs {
		name := specName(sp)
		if i == 0 || name == "n" || strings.HasSuffix(name, "~max") {
			continue
		}
		if tgt, ok := mapName(name); ok {
			m[i] = mapped{tgt, specScale(sp), true}
		}
	}
	return m
}

// Import runs `import-host-telemetry DIR`.
func Import(cfg *config.Config, srcDir string) error {
	if err := sys.Mkdirp(cfg.DataDir); err != nil {
		return err
	}
	lf, err := os.OpenFile(cfg.DataDir+"/lock", os.O_RDWR|os.O_CREATE, 0o600)
	if err != nil {
		return err
	}
	defer lf.Close()
	if syscall.Flock(int(lf.Fd()), syscall.LOCK_EX|syscall.LOCK_NB) != nil {
		sys.Eprintf("vitals: the daemon is using %s; stop it first (or import into another --data directory)\n", cfg.DataDir)
		return ErrBadArgs
	}
	var scratch codec.Scratch
	// Files are written without syncs and made durable together (see
	// store.Batch); on an error the unflushed ones are dropped.
	batch := store.NewBatch(cfg.DataDir)
	defer batch.Discard()
	var st importStats
	out := sys.NewOut()
	defer out.Flush()
	var rawDays, m1Days []string
	now := sys.Now()
	me := sys.Hostname()
	for _, tierName := range []string{"raw", "1m", "15m"} {
		dir := srcDir + "/" + tierName
		var files []string
		for _, name := range sys.ListDir(dir) {
			if len(name) == 14 && (strings.HasSuffix(name, ".htz") || strings.HasSuffix(name, ".csv")) {
				files = append(files, name)
			}
		}
		sort.Strings(files)
		for _, name := range files {
			day := name[:10]
			if tierName != "raw" {
				covered := false
				for _, d := range rawDays {
					covered = covered || d == day
				}
				if tierName == "15m" {
					for _, d := range m1Days {
						covered = covered || d == day
					}
				}
				if covered {
					continue
				}
			}
			path := dir + "/" + name
			blob, err := sys.ReadFileMax(path, 1<<30)
			if err != nil {
				out.Printf("%s: %s\n", path, errName(err))
				continue
			}
			archive := strings.HasSuffix(name, ".htz")
			text := blob
			if archive {
				if text, err = xzText(blob); err != nil {
					out.Printf("%s: %s\n", path, err)
					continue
				}
			}
			tb, err := parseTable(string(text), archive)
			if err != nil {
				out.Printf("%s: %s\n", path, errName(err))
				continue
			}
			if tb.host != "" && tb.host != me {
				out.Printf("note: %s was recorded on host '%s', importing into this host's data\n", name, tb.host)
			}
			nrows := 0
			for _, sg := range tb.segments {
				nrows += sg.rows()
			}
			st.rows += nrows
			if tierName == "raw" {
				rawDays = append(rawDays, day)
				if err := importRaw(cfg, &scratch, tb, now, &st, batch); err != nil {
					return err
				}
			} else {
				targets := []store.Tier{cfg.Tiers.M15}
				if tierName == "1m" {
					m1Days = append(m1Days, day)
					targets = []store.Tier{cfg.Tiers.M1, cfg.Tiers.M15}
				}
				if err := importBuckets(cfg, &scratch, tb, targets, now, &st, batch); err != nil {
					return err
				}
			}
			if len(batch.Pending) >= store.BatchLimit {
				if err := batch.Flush(); err != nil {
					return err
				}
			}
			out.Printf("%s/%s: %d rows\n", tierName, name, nrows)
		}
	}
	if err := batch.Flush(); err != nil {
		return err
	}
	out.Printf("imported %d rows: %d raw hours (%d raw chunks written, %d hours skipped because vitals already has them), %d rollup-only files\n", st.rows, st.hours, st.rawChunks, st.skipped, st.bucketFiles)
	return nil
}

// xzText is the first xz stream of blob, decompressed and verified. Errors
// are named as Zig's are: EndOfStream, NotXzStream or WrongChecksum for the
// 12-byte stream header, ReadFailed for anything after it.
func xzText(blob []byte) ([]byte, error) {
	if len(blob) < 6 {
		return nil, errors.New("EndOfStream")
	}
	if string(blob[:6]) != "\xFD7zXZ\x00" {
		return nil, errors.New("NotXzStream")
	}
	if len(blob) < 12 {
		return nil, errors.New("EndOfStream")
	}
	if crc32.ChecksumIEEE(blob[6:8]) != binary.LittleEndian.Uint32(blob[8:12]) {
		return nil, errors.New("WrongChecksum")
	}
	text, err := xz.DecodeFirst(blob, 1<<30)
	if err != nil {
		return nil, errors.New("ReadFailed")
	}
	return text, nil
}

// errName gives Zig-like error names for per-file import messages.
func errName(err error) string {
	switch {
	case errors.Is(err, os.ErrNotExist):
		return "FileNotFound"
	case errors.Is(err, os.ErrPermission):
		return "AccessDenied"
	}
	return err.Error()
}

func importRaw(cfg *config.Config, scratch *codec.Scratch, t *table, now int64, st *importStats, batch *store.Batch) error {
	iv := int64(cfg.Tiers.Raw.Interval)
	slots := int(cfg.Tiers.Raw.Slots())
	lo, hi := int64(math.MaxInt64), int64(math.MinInt64)
	for _, sg := range t.segments {
		if sg.rows() > 0 {
			lo = min(lo, sg.cols[0][0])
			hi = max(hi, sg.cols[0][sg.rows()-1])
		}
	}
	if lo > hi || lo <= -store.SaneTime || hi >= store.SaneTime {
		return nil
	}
	maps := make([][]mapped, len(t.segments))
	for i, sg := range t.segments {
		maps[i] = mapSegment(sg)
	}
	cursor := make([]int, len(t.segments))
	rawDir := store.TierDir(cfg.DataDir, "raw")
	if err := sys.Mkdirp(rawDir); err != nil {
		return err
	}
	nowHour := now - store.FloorMod(now, 3600)
	existing := append(store.ListChunks(rawDir), batch.PendingChunks(rawDir)...)
	h := lo - store.FloorMod(lo, 3600)
	for h <= hi {
		if h+3600 > nowHour {
			break // never the current hour
		}
		// an hour no segment has rows in: jump to the next row's hour,
		// counting the existing raw chunks in between as skipped (Zig walks
		// every hour, which never ends for absurd time ranges)
		nextRow := int64(math.MaxInt64)
		for si, sg := range t.segments {
			times := sg.cols[0]
			r := cursor[si]
			for r < len(times) && times[r] < h {
				r++
			}
			cursor[si] = r
			if r < len(times) {
				nextRow = min(nextRow, times[r])
			}
		}
		if nextRow >= h+3600 {
			nh := nextRow - store.FloorMod(nextRow, 3600)
			if nextRow == math.MaxInt64 || nh > hi {
				nh = hi - store.FloorMod(hi, 3600) + 3600
			}
			end := min(nh, nowHour)
			for _, s := range existing {
				if s >= h && s < end && store.FloorMod(s, 3600) == 0 && s+3600 <= nowHour {
					st.skipped++
				}
			}
			h = nh
			continue
		}
		exists := sys.Exists(batch.Path(rawDir, store.ChunkName(h)))
		var raws []store.RawSeries
		any := false
		for si, sg := range t.segments {
			times := sg.cols[0]
			r := cursor[si]
			first := r
			for r < len(times) && times[r] < h+3600 {
				r++
			}
			cursor[si] = r
			if r == first || exists {
				continue
			}
			for ci, mp := range maps[si] {
				if !mp.ok {
					continue
				}
				scale := mp.tgt.scale
				if scale == 0 {
					scale = mp.fromScale
				}
				var vals []int64
				for k := range raws {
					if raws[k].Name == mp.tgt.name {
						vals = raws[k].Vals
					}
				}
				if vals == nil {
					vals = make([]int64, slots)
					for k := range vals {
						vals[k] = missing
					}
					raws = append(raws, store.RawSeries{Name: mp.tgt.name, Scale: scale, Vals: vals})
				}
				for row := first; row < r; row++ {
					v := sg.cols[ci][row]
					if v == missing {
						continue
					}
					slot := store.FloorDiv(times[row]-h, iv)
					if slot < 0 || slot >= int64(slots) {
						continue
					}
					vals[slot] = convert(v, mp.fromScale, mp.tgt)
					any = true
				}
			}
		}
		if exists {
			st.skipped++
			h += 3600
			continue
		}
		if !any {
			h += 3600
			continue
		}
		st.hours++
		if h+3600 > now-cfg.Tiers.Raw.Retention {
			w := store.NewChunkWriter(scratch, store.KindRaw, h, uint32(iv), uint32(slots))
			for _, rs := range raws {
				if err := w.AddSeries(rs.Name, rs.Scale, rs.Vals); err != nil {
					return err
				}
			}
			if err := batch.Write(rawDir, store.ChunkName(h), w.Finish()); err != nil {
				return err
			}
			st.rawChunks++
		}
		for _, tier := range cfg.Tiers.Rollups() {
			if h+3600 <= now-tier.Retention {
				continue
			}
			if err := store.RollupInto(scratch, cfg.DataDir, tier, h, uint32(iv), raws, batch); err != nil {
				return err
			}
		}
		if len(batch.Pending) >= store.BatchLimit {
			if err := batch.Flush(); err != nil {
				return err
			}
		}
		h += 3600
	}
	return nil
}

func importBuckets(cfg *config.Config, scratch *codec.Scratch, t *table, targets []store.Tier, now int64, st *importStats, batch *store.Batch) error {
	var list []store.BucketSeries
	for _, sg := range t.segments {
		rows := sg.rows()
		if rows == 0 {
			continue
		}
		times := sg.cols[0]
		var width int64
		for r := 1; r < rows; r++ {
			d := times[r] - times[r-1]
			if d > 0 && (width == 0 || d < width) {
				width = d
			}
		}
		if width <= 0 {
			if store.FloorMod(times[0], 900) == 0 {
				width = 900
			} else {
				width = 60
			}
		}
		// buckets wider than the 15m tier's chunk cannot be merged anywhere
		if width > 7*86400 {
			continue
		}
		start := times[0]
		spanQ := store.FloorDiv(times[rows-1]-start, width) + 1
		// rows out of order, or a span Zig would allocate gigabytes for
		if spanQ <= 0 || spanQ > 1<<22 {
			return errCorrupt
		}
		span := int(spanQ)
		var nCol []int64
		for i, sp := range sg.specs {
			if specName(sp) == "n" {
				nCol = sg.cols[i]
			}
		}
		for ci, mp := range mapSegment(sg) {
			if !mp.ok {
				continue
			}
			var maxCol []int64
			base := specName(sg.specs[ci])
			for k, sp := range sg.specs {
				nm := specName(sp)
				if len(nm) == len(base)+4 && strings.HasPrefix(nm, base) && strings.HasSuffix(nm, "~max") {
					maxCol = sg.cols[k]
				}
			}
			n := make([]int64, span)
			avg := make([]int64, span)
			mx := make([]int64, span)
			any := false
			for r := 0; r < rows; r++ {
				v := sg.cols[ci][r]
				if v == missing {
					continue
				}
				b := store.FloorDiv(times[r]-start, width)
				if b < 0 || b >= int64(span) {
					continue
				}
				cnt := int64(1)
				if nCol != nil && nCol[r] != missing {
					cnt = nCol[r]
				}
				n[b] = max(cnt, 1)
				avg[b] = convert(v, mp.fromScale, mp.tgt)
				mv := v
				if maxCol != nil && maxCol[r] != missing {
					mv = maxCol[r]
				}
				mx[b] = convert(mv, mp.fromScale, mp.tgt)
				any = true
			}
			if !any {
				continue
			}
			scale := mp.tgt.scale
			if scale == 0 {
				scale = mp.fromScale
			}
			list = append(list, store.BucketSeries{Name: mp.tgt.name, Scale: scale, Start: start, Interval: uint32(width), N: n, Min: avg, Avg: avg, Max: mx})
		}
	}
	for _, tier := range targets {
		if len(list) == 0 {
			break
		}
		if list[0].Start+86400 <= now-tier.Retention {
			continue
		}
		if store.FloorMod(int64(tier.Interval), int64(list[0].Interval)) != 0 {
			continue
		}
		if err := store.MergeBuckets(scratch, cfg.DataDir, tier, list, batch); err != nil {
			return err
		}
	}
	st.bucketFiles++
	return nil
}
