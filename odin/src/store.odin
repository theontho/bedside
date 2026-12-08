// Chunk files, rollup tiers, retention and range queries. See docs/FORMAT.md.
package vitals

import "core:slice"
import "core:sys/posix"
import "core:strings"

CHUNK_MAGIC :: "VTLC"
CHUNK_VERSION :: u16(1)
HEADER_LEN :: 28

Kind :: enum u8 {
	Raw    = 0,
	Rollup = 1,
}

COL_N :: 0
COL_MIN :: 1
COL_AVG :: 2
COL_MAX :: 3

Tier :: struct {
	name:       string,
	interval:   u32, // seconds per slot (raw tier: sampling interval)
	chunk_secs: u32,
	retention:  i64, // seconds
}

tier_slots :: #force_inline proc(t: Tier) -> u32 {
	return t.chunk_secs / t.interval
}

tier_chunk_start :: #force_inline proc(t: Tier, ts: i64) -> i64 {
	return ts - (ts %% i64(t.chunk_secs))
}

Tiers :: struct {
	raw: Tier,
	m1:  Tier,
	m15: Tier,
}

tiers_default :: proc() -> Tiers {
	return Tiers {
		raw = {name = "raw", interval = 1, chunk_secs = 3600, retention = 30 * 86400},
		m1 = {name = "1m", interval = 60, chunk_secs = 86400, retention = 2 * 365 * 86400},
		m15 = {name = "15m", interval = 900, chunk_secs = 7 * 86400, retention = 10 * 365 * 86400},
	}
}

div_floor :: #force_inline proc(a, b: i64) -> i64 {
	q := a / b
	if (a % b != 0) && ((a < 0) != (b < 0)) do q -= 1
	return q
}

div_floor128 :: #force_inline proc(a, b: i128) -> i128 {
	q := a / b
	if (a % b != 0) && ((a < 0) != (b < 0)) do q -= 1
	return q
}

// ---------------------------------------------------------------- writer

ChunkWriter :: struct {
	out:     Buf,
	body:    Buf,
	scratch: ^Scratch,
	nseries: u32,
	ncols:   u8,
}

chunk_writer_init :: proc(scratch: ^Scratch, kind: Kind, start: i64, interval: u32, slots: u32) -> ChunkWriter {
	w := ChunkWriter {
		out     = buf_make(),
		body    = buf_make(),
		scratch = scratch,
		ncols   = kind == .Raw ? 1 : 4,
	}
	buf_string(&w.out, CHUNK_MAGIC)
	buf_u16(&w.out, CHUNK_VERSION)
	buf_byte(&w.out, u8(kind))
	buf_byte(&w.out, 0)
	buf_i64(&w.out, start)
	buf_u32(&w.out, interval)
	buf_u32(&w.out, slots)
	buf_u32(&w.out, 0) // nseries, patched in finish
	return w
}

chunk_writer_destroy :: proc(w: ^ChunkWriter) {
	buf_destroy(&w.out)
	buf_destroy(&w.body)
}

chunk_writer_add :: proc(w: ^ChunkWriter, name: string, scale: u32, cols: [][]i64) -> bool {
	assert(len(cols) == int(w.ncols))
	buf_clear(&w.body)
	for col in cols do if !encode_column(w.scratch, &w.body, col) do return false
	buf_str(&w.out, name)
	buf_varint(&w.out, u64(scale))
	buf_byte(&w.out, w.ncols)
	buf_varint(&w.out, u64(buf_len(&w.body)))
	buf_bytes(&w.out, buf_items(&w.body))
	w.nseries += 1
	return true
}

// Patch the series count, append the CRC; returns the encoded file.
chunk_writer_finish :: proc(w: ^ChunkWriter) -> []u8 {
	put_u32(w.out.list[24:28], w.nseries)
	buf_u32(&w.out, crc32(buf_items(&w.out)))
	return buf_items(&w.out)
}

// ---------------------------------------------------------------- reader

Entry :: struct {
	name:  string,
	scale: u32,
	ncols: u8,
	body:  []u8,
}

ChunkReader :: struct {
	data:     []u8,
	kind:     Kind,
	start:    i64,
	interval: u32,
	slots:    u32,
	nseries:  u32,
	r:        Reader,
	seen:     u32,
}

chunk_open :: proc(data: []u8) -> (cr: ChunkReader, ok: bool) {
	if len(data) < HEADER_LEN + 4 do return
	if string(data[0:4]) != CHUNK_MAGIC do return
	body := data[:len(data) - 4]
	crc := get_u32(data[len(data) - 4:])
	if crc32(body) != crc do return
	r := Reader{data = body}
	rd_take(&r, 4) or_return
	ver := rd_u16(&r) or_return
	if ver != CHUNK_VERSION do return
	kb := rd_byte(&r) or_return
	if kb > 1 do return
	rd_byte(&r) or_return
	start := rd_i64(&r) or_return
	interval := rd_u32(&r) or_return
	slots := rd_u32(&r) or_return
	nseries := rd_u32(&r) or_return
	if interval == 0 || slots == 0 || slots > 1 << 20 do return
	return ChunkReader{data = data, kind = Kind(kb), start = start, interval = interval, slots = slots, nseries = nseries, r = r}, true
}

// Next entry; done=true at the end, ok=false on corruption.
chunk_next :: proc(cr: ^ChunkReader) -> (e: Entry, more: bool, ok: bool) {
	if cr.seen >= cr.nseries do return {}, false, true
	name := rd_str(&cr.r) or_return
	scale := rd_varint(&cr.r) or_return
	ncols := rd_byte(&cr.r) or_return
	blen := rd_varint(&cr.r) or_return
	if blen > u64(rd_rest(&cr.r)) do return
	body := rd_take(&cr.r, int(blen)) or_return
	cr.seen += 1
	if ncols != (cr.kind == .Raw ? 1 : 4) do return
	return Entry{name = name, scale = u32(min(scale, u64(max(u32)))), ncols = ncols, body = body}, true, true
}

chunk_end :: proc(cr: ^ChunkReader) -> i64 {
	return cr.start + i64(cr.slots) * i64(cr.interval)
}

// Decode all columns of an entry. len(outs) must equal e.ncols, each of slot length.
decode_entry :: proc(e: Entry, outs: [][]i64, u: ^[dynamic]u64) -> bool {
	r := Reader{data = e.body}
	for o in outs do if !decode_column(&r, o, u) do return false
	return true
}

// ---------------------------------------------------------------- paths

tier_dir :: proc(root: string, tier: string) -> string {
	return tprintf("%s/%s", root, tier)
}

chunk_name :: proc(start: i64) -> string {
	return tprintf("%d.vch", start)
}

// Parse "<start>.vch".
parse_chunk_name :: proc(name: string) -> (i64, bool) {
	if !strings.has_suffix(name, ".vch") do return 0, false
	return parse_int(name[:len(name) - 4])
}

// Sorted chunk start times in a tier directory.
list_chunks :: proc(dir: string, allocator := context.allocator) -> []i64 {
	list := make([dynamic]i64, allocator)
	names, ok := list_dir(dir, context.temp_allocator)
	if !ok do return list[:]
	for name in names {
		if s, ok2 := parse_chunk_name(name); ok2 do append(&list, s)
	}
	slice.sort(list[:])
	return list[:]
}

read_chunk :: proc(dir: string, start: i64, allocator := context.allocator) -> ([]u8, Error) {
	return read_file(tprintf("%s/%d.vch", dir, start), 256 << 20, allocator)
}

// ---------------------------------------------------------------- batch

// Deferred durable writes, for import-host-telemetry (docs/FORMAT.md,
// "Durability of import-host-telemetry"; store.zig Batch). A chunk written
// through a batch goes to its temp file .tmp-<name> with no sync and is not
// renamed; reads of it through the batch (batch_path) see the temp file.
// batch_flush full-syncs every pending temp file once, then renames the
// rollup-tier files and full-syncs their directories, then renames the raw
// chunks and full-syncs the raw directory. batch_destroy without a flush
// deletes the pending temp files.
Batch :: struct {
	root:    string,
	pending: [dynamic]Batch_File,
}

Batch_File :: struct {
	dir, name: string,
}

// Import flushes, at a whole raw hour or a whole source file, once this many
// files are pending: about ten days of raw hours with their rollups.
BATCH_LIMIT :: 256

batch_init :: proc(root: string) -> Batch {
	return Batch{root = strings.clone(root)}
}

@(private = "file")
batch_clear :: proc(b: ^Batch) {
	for f in b.pending {
		delete(f.dir)
		delete(f.name)
	}
	clear(&b.pending)
}

batch_destroy :: proc(b: ^Batch) {
	for f in b.pending do posix.unlink(cz(tprintf("%s/.tmp-%s", f.dir, f.name)))
	batch_clear(b)
	delete(b.pending)
	delete(b.root)
}

@(private = "file")
batch_find :: proc(b: ^Batch, dir, name: string) -> bool {
	for f in b.pending do if f.dir == dir && f.name == name do return true
	return false
}

// The file to read for dir/name: its pending temp file, or itself (temp allocator).
batch_path :: proc(b: ^Batch, dir, name: string) -> string {
	if batch_find(b, dir, name) do return tprintf("%s/.tmp-%s", dir, name)
	return tprintf("%s/%s", dir, name)
}

batch_write :: proc(b: ^Batch, dir, name: string, data: []u8) -> Error {
	if !batch_find(b, dir, name) do append(&b.pending, Batch_File{dir = strings.clone(dir), name = strings.clone(name)})
	fd, err := open_flags(tprintf("%s/.tmp-%s", dir, name), {.WRONLY, .CREAT, .TRUNC}, {.IRUSR, .IWUSR})
	if err != .None do return err
	werr := write_all(fd, data)
	posix.close(fd)
	return werr
}

batch_flush :: proc(b: ^Batch) -> Error {
	if len(b.pending) == 0 do return .None
	raw_dir := tier_dir(b.root, "raw")
	for f in b.pending {
		fd, err := open_flags(tprintf("%s/.tmp-%s", f.dir, f.name), {})
		if err != .None do return err
		serr: Error = fsync_full(fd) == .OK ? .None : errno_err()
		posix.close(fd)
		if serr != .None do return serr
	}
	fsync_dir(b.root) // tier directories this import created
	for raw in ([2]bool{false, true}) {
		for f in b.pending {
			if (f.dir == raw_dir) != raw do continue
			if posix.rename(cz(tprintf("%s/.tmp-%s", f.dir, f.name)), cz(tprintf("%s/%s", f.dir, f.name))) != 0 do return errno_err()
		}
		for f, i in b.pending {
			if (f.dir == raw_dir) != raw do continue
			seen := false
			for q in b.pending[:i] do seen = seen || q.dir == f.dir
			if !seen do fsync_dir(f.dir)
		}
	}
	batch_clear(b)
	return .None
}

@(private = "file")
write_chunk :: proc(batch: ^Batch, dir, name: string, data: []u8) -> Error {
	if batch != nil do return batch_write(batch, dir, name, data)
	return write_atomic(dir, name, data)
}

// ---------------------------------------------------------------- rollups

// One raw series as input to rollups (slots at raw interval).
RawSeries :: struct {
	name:  string,
	scale: u32,
	vals:  []i64,
}

@(private = "file")
open_rollup_chunk :: proc(dir: string, cstart: i64, tier: Tier, batch: ^Batch) -> (data: []u8, cr: ChunkReader, ok: bool) {
	d: []u8
	err: Error
	if batch != nil {
		d, err = read_file(batch_path(batch, dir, chunk_name(cstart)), 256 << 20)
	} else {
		d, err = read_chunk(dir, cstart)
	}
	if err != .None do return nil, {}, false
	data = d
	c, okc := chunk_open(d)
	if !okc {
		preserve_corrupt(dir, cstart)
		return data, {}, false
	}
	if c.slots != tier_slots(tier) || c.interval != tier.interval || c.start != cstart || c.kind != .Rollup {
		preserve_corrupt(dir, cstart)
		return data, {}, false
	}
	return data, c, true
}

// Merge buckets computed from a raw window into the rollup chunk for tier.
// Rewrites the tier chunk atomically. Streams one series at a time.
// Writes through batch when not nil.
rollup_into :: proc(scratch: ^Scratch, root: string, tier: Tier, raw_start: i64, raw_interval: u32, raw: []RawSeries, batch: ^Batch = nil) -> Error {
	dir := strings.clone(tier_dir(root, tier.name), context.temp_allocator)
	if e := mkdirp(dir); e != .None do return e
	cstart := tier_chunk_start(tier, raw_start)
	slots := int(tier_slots(tier))
	old_data, old, have_old := open_rollup_chunk(dir, cstart, tier, batch)
	defer delete(old_data)

	w := chunk_writer_init(scratch, .Rollup, cstart, tier.interval, u32(slots))
	defer chunk_writer_destroy(&w)
	colbuf := make([]i64, 4 * slots)
	defer delete(colbuf)
	cols := [4][]i64{colbuf[0:slots], colbuf[slots:2 * slots], colbuf[2 * slots:3 * slots], colbuf[3 * slots:]}
	u: [dynamic]u64
	defer delete(u)
	used := make([]bool, len(raw))
	defer delete(used)

	if have_old {
		for {
			e, more, ok := chunk_next(&old)
			if !ok || !more do break
			if !decode_entry(e, cols[:], &u) do continue
			scale := e.scale
			for rs, i in raw {
				if !used[i] && rs.name == e.name {
					used[i] = true
					bucketize(&cols, cstart, tier.interval, rs.vals, raw_start, raw_interval, e.scale, rs.scale)
					scale = e.scale
					break
				}
			}
			chunk_writer_add(&w, e.name, scale, cols[:])
		}
	}
	for rs, i in raw {
		if used[i] do continue
		all_missing := true
		for v in rs.vals {
			if v != MISSING {
				all_missing = false
				break
			}
		}
		if all_missing do continue
		for col in cols do for &x in col do x = MISSING
		bucketize(&cols, cstart, tier.interval, rs.vals, raw_start, raw_interval, rs.scale, rs.scale)
		chunk_writer_add(&w, rs.name, rs.scale, cols[:])
	}
	return write_chunk(batch, dir, chunk_name(cstart), chunk_writer_finish(&w))
}

// Pre-aggregated buckets for one series (e.g. imported rollups).
BucketSeries :: struct {
	name:     string,
	scale:    u32,
	start:    i64,
	interval: u32,
	n:        []i64,
	min:      []i64,
	avg:      []i64,
	max:      []i64,
}

// Merge pre-aggregated buckets into the tier chunk(s) they fall in.
merge_buckets :: proc(scratch: ^Scratch, root: string, tier: Tier, input: []BucketSeries, batch: ^Batch = nil) -> Error {
	if len(input) == 0 do return .None
	dir := strings.clone(tier_dir(root, tier.name), context.temp_allocator)
	if e := mkdirp(dir); e != .None do return e
	lo := max(i64)
	hi := min(i64)
	for bs in input {
		if len(bs.n) == 0 || !sane_time(bs.start) do continue
		lo = min(lo, tier_chunk_start(tier, bs.start))
		hi = max(hi, tier_chunk_start(tier, sat_add(bs.start, sat_mul(i64(len(bs.n) - 1), i64(bs.interval)))))
	}
	if lo > hi do return .None
	slots := int(tier_slots(tier))
	colbuf := make([]i64, 4 * slots)
	defer delete(colbuf)
	cols := [4][]i64{colbuf[0:slots], colbuf[slots:2 * slots], colbuf[2 * slots:3 * slots], colbuf[3 * slots:]}
	sums := make([]f64, slots)
	defer delete(sums)
	hit := make([]bool, slots)
	defer delete(hit)
	u: [dynamic]u64
	defer delete(u)
	used := make([]bool, len(input))
	defer delete(used)
	for cstart := lo; cstart <= hi; cstart += i64(tier.chunk_secs) {
		old_data, old, have_old := open_rollup_chunk(dir, cstart, tier, batch)
		defer delete(old_data)
		w := chunk_writer_init(scratch, .Rollup, cstart, tier.interval, u32(slots))
		defer chunk_writer_destroy(&w)
		for &x in used do x = false
		any := false
		if have_old {
			for {
				e, more, ok := chunk_next(&old)
				if !ok || !more do break
				if !decode_entry(e, cols[:], &u) do continue
				for bs, i in input {
					if !used[i] && bs.name == e.name {
						used[i] = true
						combine(&cols, sums, hit, cstart, tier.interval, bs, e.scale)
					}
				}
				chunk_writer_add(&w, e.name, e.scale, cols[:])
				any = true
			}
		}
		for bs, i in input {
			if used[i] do continue
			for col in cols do for &x in col do x = MISSING
			if !combine(&cols, sums, hit, cstart, tier.interval, bs, bs.scale) do continue
			chunk_writer_add(&w, bs.name, bs.scale, cols[:])
			any = true
		}
		if !any do continue
		if e := write_chunk(batch, dir, chunk_name(cstart), chunk_writer_finish(&w)); e != .None do return e
	}
	return .None
}

@(private = "file")
combine :: proc(cols: ^[4][]i64, sums: []f64, hit: []bool, cstart: i64, interval: u32, bs: BucketSeries, to_scale: u32) -> bool {
	slots := len(cols[0])
	cend := cstart + i64(slots) * i64(interval)
	for &x in sums do x = 0
	for &x in hit do x = false
	touched := false
	if !sane_time(bs.start) do return false
	for n, i in bs.n {
		if n <= 0 do continue
		t := bs.start + i64(i) * i64(bs.interval)
		if t < cstart || t >= cend do continue
		b := int(div_floor(t - cstart, i64(interval)))
		if !hit[b] {
			hit[b] = true
			cols[COL_N][b] = 0
			cols[COL_MIN][b] = max(i64)
			cols[COL_MAX][b] = min(i64)
		}
		cols[COL_N][b] = sat_add(cols[COL_N][b], n)
		cols[COL_MIN][b] = min(cols[COL_MIN][b], rescale(bs.min[i], bs.scale, to_scale))
		cols[COL_MAX][b] = max(cols[COL_MAX][b], rescale(bs.max[i], bs.scale, to_scale))
		sums[b] += f64(rescale(bs.avg[i], bs.scale, to_scale)) * f64(n)
		touched = true
	}
	for b in 0 ..< slots {
		if hit[b] do cols[COL_AVG][b] = round_i64(sums[b] / f64(cols[COL_N][b]))
	}
	return touched
}

rescale :: proc(v: i64, from: u32, to: u32) -> i64 {
	if from == to do return v
	f := f64(v) * f64(to) / f64(from)
	return round_i64(f)
}

// Overwrite the buckets covered by the raw window with n/min/avg/max of raw values.
@(private = "file")
bucketize :: proc(cols: ^[4][]i64, cstart: i64, interval: u32, vals: []i64, raw_start: i64, raw_interval: u32, to_scale: u32, from_scale: u32) {
	slots := i64(len(cols[0]))
	i := 0
	for i < len(vals) {
		t := raw_start + i64(i) * i64(raw_interval)
		b_i := div_floor(t - cstart, i64(interval))
		b_end_t := cstart + (b_i + 1) * i64(interval)
		n: i64 = 0
		lo := max(i64)
		hi := min(i64)
		sum: i128 = 0
		for i < len(vals) && raw_start + i64(i) * i64(raw_interval) < b_end_t {
			v := vals[i]
			i += 1
			if v == MISSING do continue
			n += 1
			lo = min(lo, v)
			hi = max(hi, v)
			sum += i128(v)
		}
		if b_i < 0 || b_i >= slots do continue
		if n == 0 do continue // keep whatever an earlier merge stored
		b := int(b_i)
		avg := i64(div_floor128(sum * 2 + i128(n), 2 * i128(n)))
		cols[COL_N][b] = n
		cols[COL_MIN][b] = rescale(lo, from_scale, to_scale)
		cols[COL_AVG][b] = rescale(avg, from_scale, to_scale)
		cols[COL_MAX][b] = rescale(hi, from_scale, to_scale)
	}
}

// Move an unreadable chunk aside (name.bad) instead of overwriting it.
preserve_corrupt :: proc(dir: string, start: i64) {
	from := cz(tprintf("%s/%d.vch", dir, start))
	to := cz(tprintf("%s/%d.vch.bad", dir, start))
	posix_rename(from, to)
}

// ---------------------------------------------------------------- retention

// Delete chunks whose whole span is older than now - retention. Returns count removed.
apply_retention :: proc(root: string, tier: Tier, now: i64) -> int {
	dir := tier_dir(root, tier.name)
	starts := list_chunks(dir)
	defer delete(starts)
	removed := 0
	for s in starts {
		if sat_add(s, i64(tier.chunk_secs)) <= sat_sub(now, tier.retention) {
			unlink(tprintf("%s/%d.vch", dir, s))
			removed += 1
		}
	}
	return removed
}

// ---------------------------------------------------------------- queries

Agg :: struct {
	n:   i64,
	min: i64,
	max: i64,
	sum: f64,
}

AGG_EMPTY :: Agg{n = 0, min = max(i64), max = min(i64), sum = 0}

agg_add_raw :: #force_inline proc(a: ^Agg, v: i64) {
	a.n += 1
	a.min = min(a.min, v)
	a.max = max(a.max, v)
	a.sum += f64(v)
}

agg_add_rollup :: #force_inline proc(a: ^Agg, n: i64, lo: i64, mean: i64, hi: i64) {
	a.n = sat_add(a.n, n) // n comes from disk
	a.min = min(a.min, lo)
	a.max = max(a.max, hi)
	a.sum += f64(mean) * f64(n)
}

agg_avg :: proc(a: Agg) -> (f64, bool) {
	if a.n == 0 do return 0, false
	return a.sum / f64(a.n), true
}

SeriesResult :: struct {
	name:  string,
	scale: u32,
	aggs:  []Agg,
}

Result :: struct {
	start:  i64,
	step:   u32,
	nb:     int,
	series: []SeriesResult,
	tier:   string,
}

result_destroy :: proc(r: ^Result) {
	for s in r.series {
		delete(s.aggs)
		delete(s.name)
	}
	delete(r.series)
}

result_find :: proc(r: ^Result, name: string) -> ^SeriesResult {
	for &s in r.series do if s.name == name do return &s
	return nil
}

// Add raw slots (e.g. from the in-memory open chunk) into the buckets.
result_add_raw_i32 :: proc(r: ^Result, si: int, start: i64, interval: u32, vals: []i32, scale: u32) {
	s := &r.series[si]
	if s.scale == 0 do s.scale = scale
	for v32, i in vals {
		if v32 == min(i32) do continue
		v := i64(v32)
		t := sat_add(start, sat_mul(i64(i), i64(interval)))
		if t < r.start do continue
		off, ok := checked_sub(t, r.start)
		if !ok do continue
		b := div_floor(off, i64(r.step))
		if b >= i64(r.nb) do continue
		agg_add_raw(&s.aggs[b], rescale(v, scale, s.scale))
	}
}

new_result :: proc(names: []string, start: i64, end: i64, step_in: u32, tier: string) -> Result {
	step := max(step_in, 1)
	// saturating: start and end may come from a client or the command line
	span := max(sat_sub(end, start), 0)
	nb := int(span / i64(step) + (span % i64(step) != 0 ? 1 : 0))
	series := make([]SeriesResult, len(names))
	for n, i in names {
		series[i] = SeriesResult{name = strings.clone(n), scale = 0, aggs = make([]Agg, nb)}
		for &a in series[i].aggs do a = AGG_EMPTY
	}
	return Result{start = start, step = step, nb = nb, series = series, tier = tier}
}

// Choose the coarsest tier with slot interval <= step that still retains start.
pick_tier :: proc(tiers: ^Tiers, start: i64, step: u32, now: i64) -> Tier {
	all := [3]Tier{tiers.raw, tiers.m1, tiers.m15}
	for i := len(all) - 1; i >= 0; i -= 1 {
		t := all[i]
		if t.interval <= step && start >= now - t.retention do return t
	}
	for t in all do if start >= now - t.retention do return t
	return tiers.m15
}

// Fill res from chunk files of tier under root.
query_files :: proc(root: string, tier: Tier, res: ^Result) {
	dir := strings.clone(tier_dir(root, tier.name), context.temp_allocator)
	starts := list_chunks(dir)
	defer delete(starts)
	end := sat_add(res.start, sat_mul(i64(res.nb), i64(res.step)))
	cols_buf: [dynamic]i64
	defer delete(cols_buf)
	u: [dynamic]u64
	defer delete(u)
	for s in starts {
		if s >= end || sat_add(s, i64(tier.chunk_secs)) <= res.start do continue
		data, err := read_chunk(dir, s)
		if err != .None do continue
		defer delete(data)
		cr, ok := chunk_open(data)
		if !ok do continue
		// A CRC-valid header with an absurd start (far from the file name)
		// would overflow the slot times below; it cannot hold real data.
		if !sane_time(cr.start) do continue
		for {
			e, more, ok2 := chunk_next(&cr)
			if !ok2 || !more do break
			si := -1
			for rs, i in res.series {
				if rs.name == e.name {
					si = i
					break
				}
			}
			if si < 0 do continue
			slots := int(cr.slots)
			resize(&cols_buf, slots * int(e.ncols))
			outs: [4][]i64
			for k in 0 ..< int(e.ncols) do outs[k] = cols_buf[k * slots:(k + 1) * slots]
			if !decode_entry(e, outs[:e.ncols], &u) do continue
			sr := &res.series[si]
			if sr.scale == 0 do sr.scale = e.scale
			for i in 0 ..< slots {
				t := cr.start + i64(i) * i64(cr.interval)
				if t < res.start || t >= end do continue
				off, okb := checked_sub(t, res.start)
				if !okb do continue
				b := int(div_floor(off, i64(res.step)))
				if b >= res.nb do continue
				if cr.kind == .Raw {
					v := outs[0][i]
					if v == MISSING do continue
					agg_add_raw(&sr.aggs[b], rescale(v, e.scale, sr.scale))
				} else {
					n := outs[COL_N][i]
					if n == MISSING || n <= 0 do continue
					agg_add_rollup(&sr.aggs[b], n, rescale(outs[COL_MIN][i], e.scale, sr.scale), rescale(outs[COL_AVG][i], e.scale, sr.scale), rescale(outs[COL_MAX][i], e.scale, sr.scale))
				}
			}
		}
	}
}
