// Development fuzzers: mutated chunks and WALs with valid CRCs, so that the
// decoders (not the checksums) have to cope.
//
//   fuzz-chunks --from DATA [--out DIR] [-n N] [--seed S]
//   fuzz-wal    --from DATA [-n N] [--seed S]
package vitals

import "core:math/rand"
import "core:strings"
import "core:sys/posix"

@(private = "file")
fz_rng: rand.Default_Random_State

@(private = "file")
fz_below :: proc(n: int) -> int {
	if n <= 0 do return 0
	return int(rand.uint64(rand.default_random_generator(&fz_rng)) % u64(n))
}

@(private = "file")
fz_byte :: proc() -> u8 {
	return u8(rand.uint64(rand.default_random_generator(&fz_rng)))
}

// Apply 1-8 random edits to data[lo:len-tail] (bit flips, random or boundary
// bytes, deletions, insertions, runs of bytes >= 0x80).
fz_mutate :: proc(data: ^[dynamic]u8, lo: int, tail: int) {
	edits := 1 + fz_below(8)
	for _ in 0 ..< edits {
		if len(data) < lo + tail + 1 do break
		at := lo + fz_below(len(data) - lo - tail)
		switch fz_below(6) {
		case 0:
			data[at] ~= 1 << uint(fz_below(8))
		case 1:
			data[at] = fz_byte()
		case 2:
			bnd := [5]u8{0, 0xff, 0x7f, 0x80, 1}
			data[at] = bnd[fz_below(5)]
		case 3:
			ordered_remove(data, at)
		case 4:
			inject_at(data, at, fz_byte())
		case:
			ln := min(1 + fz_below(12), len(data) - tail - at)
			b := fz_byte() | 0x80
			for k in 0 ..< ln do data[at + k] = b
		}
	}
}

@(private = "file")
fz_fix_chunk_crc :: proc(data: ^[dynamic]u8) {
	if len(data) < 4 do return
	n := len(data) - 4
	put_u32(data[n:], crc32(data[:n]))
}

// Decode every entry; returns whether the chunk was fully valid.
@(private = "file")
fz_check_chunk :: proc(data: []u8, cols: ^[dynamic]i64, u: ^[dynamic]u64) -> bool {
	cr, ok := chunk_open(data)
	if !ok do return false
	for {
		e, more, ok2 := chunk_next(&cr)
		if !ok2 do return false
		if !more do break
		slots := int(cr.slots)
		resize(cols, slots * int(e.ncols))
		outs: [4][]i64
		for k in 0 ..< int(e.ncols) do outs[k] = cols[k * slots:(k + 1) * slots]
		if !decode_entry(e, outs[:e.ncols], u) do return false
	}
	return cr.seen == cr.nseries
}

@(private = "file")
fz_args :: proc(args: ^Args) -> (from: string, n: int, seed: u64) {
	from = args_opt(args, "--from").? or_else "."
	n = 1000
	if s, ok := args_opt(args, "-n").?; ok do if v, ok2 := parse_uint(s); ok2 do n = int(v)
	seed = 1
	if s, ok := args_opt(args, "--seed").?; ok do if v, ok2 := parse_uint(s); ok2 do seed = max(v, 1)
	fz_rng = rand.create(seed)
	return
}

fuzz_chunks_cmd :: proc(args: ^Args) {
	from, n, _ := fz_args(args)
	out_dir, has_out := args_opt(args, "--out").?
	Src :: struct {
		tier: Tier,
		data: []u8,
	}
	tiers := tiers_default()
	all := [3]Tier{tiers.raw, tiers.m1, tiers.m15}
	corpus: [dynamic]Src
	for t in all {
		dir := strings.clone(tier_dir(from, t.name), context.temp_allocator)
		starts := list_chunks(dir)
		taken := 0
		for i := len(starts) - 1; i >= 0 && taken < 4; i -= 1 {
			if d, err := read_chunk(dir, starts[i]); err == .None {
				append(&corpus, Src{t, d})
				taken += 1
			}
		}
		delete(starts)
	}
	if len(corpus) == 0 {
		eprintf("vitals: no chunks under %s\n", from)
		return
	}
	ok_n, corrupt := 0, 0
	cols: [dynamic]i64
	u: [dynamic]u64
	d: [dynamic]u8
	for i in 0 ..< n {
		src := corpus[fz_below(len(corpus))]
		clear(&d)
		append(&d, ..src.data)
		fz_mutate(&d, 4, 4)
		fz_fix_chunk_crc(&d)
		if fz_check_chunk(d[:], &cols, &u) do ok_n += 1
		else do corrupt += 1
		if has_out {
			dir := tier_dir(out_dir, src.tier.name)
			mkdirp(dir)
			src_start: i64 = 1_000_000_000
			if cr, okc := chunk_open(src.data); okc do src_start = cr.start
			start := src_start + i64(i + 1) * i64(src.tier.chunk_secs)
			write_atomic(dir, chunk_name(start), d[:])
		}
		free_all(context.temp_allocator)
	}
	if has_out {
		// the query path (summary/export/TUI history) over the whole corpus
		for t in all {
			dir := strings.clone(tier_dir(out_dir, t.name), context.temp_allocator)
			starts := list_chunks(dir)
			for s in starts {
				res := new_result({"cpu", "mem.used", "p.sys", "c.0"}, s, s + i64(t.chunk_secs), t.interval, t.name)
				query_files(out_dir, t, &res)
				result_destroy(&res)
			}
			delete(starts)
			free_all(context.temp_allocator)
		}
	}
	write_str(1, tprintf("%d mutated chunks: %d decoded, %d rejected as corrupt, 0 crashes\n", n, ok_n, corrupt))
}

// Mutate WAL records of a real WAL (one record at a time, recomputing its
// CRC), then replay each mutated WAL into a fresh database.
fuzz_wal_cmd :: proc(args: ^Args) {
	from, n, _ := fz_args(args)
	wal, err := read_file(tprintf("%s/wal", from), 1 << 30)
	if err != .None {
		eprintf("vitals: cannot read %s/wal\n", from)
		return
	}
	defer delete(wal)
	// record offsets
	offs: [dynamic]int
	defer delete(offs)
	r := Reader{data = wal}
	for rd_rest(&r) >= 8 {
		at := r.pos
		ln, _ := rd_u32(&r)
		rd_u32(&r)
		if u64(ln) > u64(rd_rest(&r)) do break
		rd_take(&r, int(ln))
		append(&offs, at)
	}
	if len(offs) == 0 {
		eprintf("vitals: empty WAL\n")
		return
	}
	base, _ := getenv("TMPDIR")
	if len(base) == 0 do base = "/tmp"
	root := strings.clone(tprintf("%s/vitals-odin-fuzzwal-%d", strings.trim_right(base, "/"), mono_ns()))
	defer delete(root)
	d: [dynamic]u8
	defer delete(d)
	hour := i64(0)
	if len(wal) >= 17 do hour = i64(get_u64(wal[9:17]))
	recovered, torn := 0, 0
	for _ in 0 ..< n {
		clear(&d)
		append(&d, ..wal)
		// mutate the payload of 1-3 records and fix their CRCs; later
		// records shift if lengths change, which is fine (the length is fixed up)
		k := 1 + fz_below(3)
		for _ in 0 ..< k {
			ri := fz_below(len(offs))
			at := offs[ri]
			if at + 8 > len(d) do continue
			ln := int(get_u32(d[at:at + 4]))
			if at + 8 + ln > len(d) do continue
			payload := make([dynamic]u8, 0, ln + 16, context.temp_allocator)
			append(&payload, ..d[at + 8:at + 8 + ln])
			fz_mutate(&payload, 1, 0)
			rec := make([dynamic]u8, 0, len(payload) + 8, context.temp_allocator)
			hdr: [8]u8
			put_u32(hdr[0:4], u32(len(payload)))
			put_u32(hdr[4:8], crc32(payload[:]))
			append(&rec, ..hdr[:])
			append(&rec, ..payload[:])
			// splice
			tail := make([]u8, len(d) - (at + 8 + ln), context.temp_allocator)
			copy(tail, d[at + 8 + ln:])
			resize(&d, at)
			append(&d, ..rec[:])
			append(&d, ..tail)
		}
		mkdirp(root)
		write_atomic(root, "wal", d[:])
		reg: Registry
		tiers := tiers_default()
		tiers.raw.interval = wal_interval(wal)
		db, e := db_init(root, tiers, &reg)
		if e == .None {
			db.quiet = true
			// replay within the WAL's hour so nothing is sealed
			if db_recover(&db, hour + 1) == .None do recovered += 1
			else do torn += 1
			db_destroy(&db)
		}
		reg_destroy(&reg)
		free_all(context.temp_allocator)
	}
	fz_rm_tree(root)
	write_str(1, tprintf("%d mutated WALs (%d records): %d replayed, %d failed, 0 crashes\n", n, len(offs), recovered, torn))
}

@(private = "file")
fz_rm_tree :: proc(path: string) {
	names, ok := list_dir(path, context.temp_allocator)
	if !ok do return
	for n in names {
		p := tprintf("%s/%s", path, n)
		if posix.unlink(cz(p)) != .OK do fz_rm_tree(p)
	}
	posix.rmdir(cz(path))
}

@(private = "file")
wal_interval :: proc(wal: []u8) -> u32 {
	if len(wal) >= 21 && wal[8] == 'H' do return max(get_u32(wal[17:21]), 1)
	return 1
}
