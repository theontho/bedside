// `vitals import-host-telemetry DIR`: import the archives of the older Python
// host-telemetry collector (DIR = its state directory with raw/, 1m/ and 15m/
// holding YYYY-MM-DD.htz (xz) and .csv files). Same rules as import.zig:
// raw rows become raw chunks (within raw retention) and rollups; days without
// raw files merge 1m/15m archives; hours vitals already has are skipped.
package vitals

import "core:c"
import "core:compress/lzma"
import "core:crypto/sha2"
import "core:hash"
import "core:mem"
import "core:slice"
import "core:strings"
import vmem "core:mem/virtual"

Segment :: struct {
	specs: []string,
	cols:  [][dynamic]i64,
}

@(private = "file")
seg_rows :: proc(s: ^Segment) -> int {
	return len(s.cols) > 0 ? len(s.cols[0]) : 0
}

Table :: struct {
	host:     string,
	segments: [dynamic]Segment,
}

@(private = "file")
spec_name :: proc(spec: string) -> string {
	i := strings.index_byte(spec, '/')
	return i < 0 ? spec : spec[:i]
}

@(private = "file")
spec_scale :: proc(spec: string) -> u32 {
	i := strings.index_byte(spec, '/')
	if i < 0 do return 1
	v, ok := parse_uint(spec[i + 1:])
	if !ok || v > u64(max(u32)) do return 1
	// "x/0" would write chunks with scale 0
	return max(u32(v), 1)
}

// Comma-separated fields as Zig's splitScalar yields them: "a," is two
// fields, the second empty ("" is one). strings.split_iterator drops a
// trailing empty field, so a row or column ending in a missing value was
// one short and the file Corrupt.
@(private = "file")
Field_Iter :: struct {
	rest: string,
	done: bool,
}

@(private = "file")
next_field :: proc(it: ^Field_Iter) -> (string, bool) {
	if it.done do return "", false
	i := strings.index_byte(it.rest, ',')
	if i < 0 {
		it.done = true
		return it.rest, true
	}
	f := it.rest[:i]
	it.rest = it.rest[i + 1:]
	return f, true
}

// Parse decompressed .htz text or live .csv text (allocations in a).
parse_table :: proc(a: mem.Allocator, text: string, archive: bool) -> (t: Table, err: string) {
	err = "Corrupt"
	t.segments = make([dynamic]Segment, a)
	lines := strings.split(text, "\n", a)
	li := 0
	next_line :: proc(lines: []string, li: ^int) -> (string, bool) {
		if li^ >= len(lines) do return "", false
		li^ += 1
		return lines[li^ - 1], true
	}
	cur := -1
	for li < len(lines) {
		line := lines[li]
		li += 1
		if len(line) == 0 do continue
		if line[0] == '#' {
			if strings.has_prefix(line, "#ht1") {
				for w in strings.split(line, " ", a) do if strings.has_prefix(w, "host=") do t.host = w[5:]
			} else if strings.has_prefix(line, "#cols ") {
				specs := strings.split(line[6:], ",", a)
				cols := make([][dynamic]i64, len(specs), a)
				for &col in cols do col = make([dynamic]i64, a)
				append(&t.segments, Segment{specs = specs, cols = cols})
				cur = len(t.segments) - 1
				if archive {
					rl, okl := next_line(lines, &li)
					if !okl || !strings.has_prefix(rl, "#rows ") do return
					nrows64, ne := zig_int(strings.trim(rl[6:], " \r"), 0, max(i64))
					if ne != "" do return t, ne
					// Zig allocates the column; this many rows cannot fit
					if nrows64 > 1 << 28 do return
					nrows := int(nrows64)
					for &col in t.segments[cur].cols {
						cl, okc := next_line(lines, &li)
						if !okc do return
						resize(&col, nrows)
						prev: i64 = 0
						k := 0
						if nrows > 0 {
							it := Field_Iter{rest = cl}
							for field in next_field(&it) {
								if k >= nrows do return
								if len(field) == 0 {
									col[k] = MISSING
								} else {
									delta, de := zig_int(field, min(i64), max(i64))
									if de != "" do return t, de
									// overflow-checked: a corrupt delta column must
									// be rejected, not wrap (Zig: std.math.add)
									sum, of := intrinsics_add_overflow(prev, delta)
									if of do return
									prev = sum
									col[k] = prev
								}
								k += 1
							}
						}
						if k != nrows do return
					}
				}
			}
			continue
		}
		if archive do continue
		if cur < 0 do continue
		seg := &t.segments[cur]
		vals: [512]i64
		n := 0
		good := true
		it := Field_Iter{rest = line}
		for field in next_field(&it) {
			if n >= len(vals) {
				good = false
				break
			}
			if len(field) == 0 {
				vals[n] = MISSING
			} else {
				v, ve := zig_int(field, min(i64), max(i64))
				if ve != "" {
					good = false
					break
				}
				vals[n] = v
			}
			n += 1
		}
		if !good || n != len(seg.specs) || vals[0] == MISSING do continue
		for &col, i in seg.cols do append(&col, vals[i])
	}
	// Timestamps an archive may hold: 1970 to about 2514. Others cannot be
	// real, and the hour and bucket loops over them would overflow or not end.
	MAX_IMPORT_TIME :: i64(1) << 34
	for sg in t.segments {
		if len(sg.cols) == 0 do continue
		for ts in sg.cols[0] do if ts < 0 || ts >= MAX_IMPORT_TIME do return t, "Corrupt"
	}
	return t, ""
}

@(private = "file")
intrinsics_add_overflow :: proc(a, b: i64) -> (i64, bool) {
	s := a + b
	return s, (b > 0 && s < a) || (b < 0 && s > a)
}

@(private = "file")
Target :: struct {
	name:  string,
	scale: u32,
	mul:   f64,
}

// host-telemetry metric -> vitals series (ok=false: drop).
@(private = "file")
map_name :: proc(a: mem.Allocator, name: string) -> (Target, bool) {
	Fixed :: struct {
		from, to: string,
		scale:    u32,
	}
	fixed := [?]Fixed {
		{"cpu", "cpu", 10},
		{"usr", "cpu.usr", 1},
		{"sys", "cpu.sys", 1},
		{"iow", "cpu.iow", 1},
		{"nic", "cpu.nice", 1},
		{"load1", "load1", 100},
		{"run", "procs.run", 1},
		{"blk", "procs.blk", 1},
		{"forks", "forks", 1},
		{"mused", "mem.used", 1},
		{"mavail", "mem.avail", 1},
		{"mcache", "mem.cache", 1},
		{"swap", "swap.used", 1},
		{"zorig", "zram.orig", 1},
		{"zmem", "zram.mem", 1},
		{"arc", "arc.size", 1},
		{"therm", "thermal", 1},
		{"batt", "batt", 1},
		{"ac", "ac", 1},
		{"procs", "procs", 1},
	}
	for f in fixed do if name == f.from do return {f.to, f.scale, 1}, true
	sw :: strings.has_prefix
	if sw(name, "st.") {
		rest := name[3:]
		full := strings.has_suffix(rest, "f")
		base := full ? rest[:len(rest) - 1] : rest
		return {strings.concatenate({"psi.", base, full ? ".f" : ""}, a), 1, 0.1}, true
	}
	if sw(name, "psi.") do return {}, false
	if sw(name, "ag.") do return {name, 1, 1}, true
	if sw(name, "t.") do return {name, 1, 1}, true
	if (sw(name, "d.") && !strings.has_suffix(name, ".io")) || sw(name, "n.") do return {name, 1, 1}, true
	if name == "p.in" || name == "p.batt" do return {strings.concatenate({"ht.", name}, a), 10, 1}, true
	if sw(name, "p.") do return {name, 10, 1}, true
	if len(name) > 3 && name[0] == 'g' && name[1] >= '0' && name[1] <= '9' {
		return {name, strings.has_suffix(name, ".pw") ? 10 : 1, 1}, true
	}
	return {strings.concatenate({"ht.", name}, a), 0, 1}, true // 0 = keep source scale
}

@(private = "file")
convert :: proc(v: i64, from_scale: u32, tgt: Target) -> i64 {
	scale := tgt.scale == 0 ? from_scale : tgt.scale
	if scale == from_scale && tgt.mul == 1 do return v
	real := f64(v) / f64(max(from_scale, 1)) * tgt.mul
	// saturating (Zig's @intFromFloat panics on out-of-range values)
	return round_i64(real * f64(scale))
}

@(private = "file")
ImportStats :: struct {
	hours, skipped, raw_chunks, buckets_files, rows: int,
}

@(private = "file")
Mapped :: struct {
	tgt:        Target,
	from_scale: u32,
	ok:         bool,
}

@(private = "file")
map_segment :: proc(a: mem.Allocator, sg: ^Segment) -> []Mapped {
	m := make([]Mapped, len(sg.specs), a)
	for sp, i in sg.specs {
		name := spec_name(sp)
		if i == 0 || name == "n" || strings.has_suffix(name, "~max") do continue
		tgt, ok := map_name(a, name)
		if !ok do continue
		m[i] = {tgt, spec_scale(sp), true}
	}
	return m
}

import_run :: proc(cfg: ^Config, src_dir: string) -> bool {
	mkdirp(cfg.data_dir)
	lock_fd, err := open_flags(tprintf("%s/lock", cfg.data_dir), {.RDWR, .CREAT}, {.IRUSR, .IWUSR})
	if err != .None {
		eprintf("vitals: cannot open %s/lock\n", cfg.data_dir)
		return false
	}
	defer fd_close(lock_fd)
	if c_flock(c.int(lock_fd), 2 | 4) != 0 {
		eprintf("vitals: the daemon is using %s; stop it first (or import into another --data directory)\n", cfg.data_dir)
		return false
	}
	scratch: Scratch
	defer scratch_destroy(&scratch)
	// Files are written without syncs and made durable together (see
	// Batch); on an error the unflushed ones are dropped.
	batch := batch_init(cfg.data_dir)
	defer batch_destroy(&batch)
	st: ImportStats
	out := out_make()
	defer out_destroy(&out)
	raw_days: [dynamic]string
	defer delete(raw_days)
	m1_days: [dynamic]string
	defer delete(m1_days)
	now := now()
	hb: [256]u8
	me := hostname(hb[:])
	keep: vmem.Arena
	_ = vmem.arena_init_growing(&keep)
	defer vmem.arena_destroy(&keep)
	ka := vmem.arena_allocator(&keep)
	for tier_name in ([3]string{"raw", "1m", "15m"}) {
		dir := strings.clone(tprintf("%s/%s", src_dir, tier_name), ka)
		names, ok := list_dir(dir, ka)
		files := make([dynamic]string, ka)
		if ok {
			for name in names {
				if len(name) != 14 || !(strings.has_suffix(name, ".htz") || strings.has_suffix(name, ".csv")) do continue
				append(&files, name)
			}
		}
		slice.sort(files[:])
		for name in files {
			day := name[:10]
			if tier_name != "raw" {
				covered := false
				for d in raw_days do covered = covered || d == day
				if tier_name == "15m" do for d in m1_days do covered = covered || d == day
				if covered do continue
			}
			arena: vmem.Arena
			_ = vmem.arena_init_growing(&arena)
			defer vmem.arena_destroy(&arena)
			a := vmem.arena_allocator(&arena)
			path := strings.clone(tprintf("%s/%s", dir, name), a)
			blob, rerr := read_file(path, 1 << 30, a)
			if rerr != .None {
				out_printf(&out, "%s: %v\n", path, rerr)
				continue
			}
			archive := strings.has_suffix(name, ".htz")
			text := string(blob)
			if archive {
				dec, xe := xz_text(a, blob)
				if xe != "" {
					out_printf(&out, "%s: %s\n", path, xe)
					continue
				}
				text = string(dec)
			}
			table, terr := parse_table(a, text, archive)
			if terr != "" {
				out_printf(&out, "%s: %s\n", path, terr)
				continue
			}
			if len(table.host) > 0 && table.host != me {
				out_printf(&out, "note: %s was recorded on host '%s', importing into this host's data\n", name, table.host)
			}
			nrows := 0
			for &sg in table.segments do nrows += seg_rows(&sg)
			st.rows += nrows
			if tier_name == "raw" {
				append(&raw_days, day)
				if !import_raw(a, cfg, &scratch, &table, now, &st, &batch) {
					out_printf(&out, "%s: write failed\n", path)
					return false
				}
			} else {
				if tier_name == "1m" do append(&m1_days, day)
				targets := tier_name == "1m" ? []Tier{cfg.tiers.m1, cfg.tiers.m15} : []Tier{cfg.tiers.m15}
				import_buckets(a, cfg, &scratch, &table, targets, now, &st, &batch)
			}
			if len(batch.pending) >= BATCH_LIMIT {
				if e := batch_flush(&batch); e != .None {
					eprintf("vitals: %v\n", e)
					return false
				}
			}
			out_printf(&out, "%s/%s: %d rows\n", tier_name, name, nrows)
			free_all(context.temp_allocator)
		}
	}
	if e := batch_flush(&batch); e != .None {
		eprintf("vitals: %v\n", e)
		return false
	}
	out_printf(&out, "imported %d rows: %d raw hours (%d raw chunks written, %d hours skipped because vitals already has them), %d rollup-only files\n", st.rows, st.hours, st.raw_chunks, st.skipped, st.buckets_files)
	return true
}

@(private = "file")
import_raw :: proc(a: mem.Allocator, cfg: ^Config, scratch: ^Scratch, t: ^Table, now: i64, st: ^ImportStats, batch: ^Batch) -> bool {
	iv := i64(cfg.tiers.raw.interval)
	slots := int(tier_slots(cfg.tiers.raw))
	lo := max(i64)
	hi := min(i64)
	for &sg in t.segments {
		if seg_rows(&sg) > 0 {
			lo = min(lo, sg.cols[0][0])
			hi = max(hi, sg.cols[0][seg_rows(&sg) - 1])
		}
	}
	if lo > hi do return true
	maps := make([][]Mapped, len(t.segments), a)
	for &sg, i in t.segments do maps[i] = map_segment(a, &sg)
	cursor := make([]int, len(t.segments), a)
	raw_dir := strings.clone(tier_dir(cfg.data_dir, "raw"), a)
	mkdirp(raw_dir)
	for h := lo - (lo %% 3600); h <= hi; h += 3600 {
		if h + 3600 > now - (now %% 3600) do break // never the current hour
		exists_ := exists(batch_path(batch, raw_dir, chunk_name(h)))
		hour_arena: vmem.Arena
		_ = vmem.arena_init_growing(&hour_arena)
		defer vmem.arena_destroy(&hour_arena)
		ha := vmem.arena_allocator(&hour_arena)
		raws := make([dynamic]RawSeries, ha)
		any := false
		for &sg, si in t.segments {
			times := sg.cols[0][:]
			r := cursor[si]
			for r < len(times) && times[r] < h do r += 1
			first := r
			for r < len(times) && times[r] < h + 3600 do r += 1
			cursor[si] = r
			if r == first || exists_ do continue
			for mp, ci in maps[si] {
				if !mp.ok do continue
				scale := mp.tgt.scale == 0 ? mp.from_scale : mp.tgt.scale
				slot_vals: []i64 = nil
				for rs in raws do if rs.name == mp.tgt.name do slot_vals = rs.vals
				if slot_vals == nil {
					v := make([]i64, slots, ha)
					for &x in v do x = MISSING
					append(&raws, RawSeries{name = mp.tgt.name, scale = scale, vals = v})
					slot_vals = v
				}
				for row in first ..< r {
					v := sg.cols[ci][row]
					if v == MISSING do continue
					slot := div_floor(times[row] - h, iv)
					if slot < 0 || slot >= i64(slots) do continue
					slot_vals[slot] = convert(v, mp.from_scale, mp.tgt)
					any = true
				}
			}
		}
		if exists_ {
			st.skipped += 1
			continue
		}
		if !any do continue
		st.hours += 1
		if h + 3600 > now - cfg.tiers.raw.retention {
			w := chunk_writer_init(scratch, .Raw, h, u32(iv), u32(slots))
			defer chunk_writer_destroy(&w)
			for rs in raws {
				cols := [1][]i64{rs.vals}
				chunk_writer_add(&w, rs.name, rs.scale, cols[:])
			}
			if batch_write(batch, raw_dir, chunk_name(h), chunk_writer_finish(&w)) != .None do return false
			st.raw_chunks += 1
		}
		for tier in ([2]Tier{cfg.tiers.m1, cfg.tiers.m15}) {
			if h + 3600 <= now - tier.retention do continue
			if rollup_into(scratch, cfg.data_dir, tier, h, u32(iv), raws[:], batch) != .None do return false
		}
		if len(batch.pending) >= BATCH_LIMIT && batch_flush(batch) != .None do return false
	}
	return true
}

@(private = "file")
import_buckets :: proc(a: mem.Allocator, cfg: ^Config, scratch: ^Scratch, t: ^Table, targets: []Tier, now: i64, st: ^ImportStats, batch: ^Batch) {
	list := make([dynamic]BucketSeries, a)
	for &sg in t.segments {
		rows := seg_rows(&sg)
		if rows == 0 do continue
		times := sg.cols[0][:]
		width: i64 = 0
		for r in 1 ..< rows {
			d := times[r] - times[r - 1]
			if d > 0 && (width == 0 || d < width) do width = d
		}
		if width <= 0 do width = (times[0] %% 900) == 0 ? 900 : 60
		// buckets wider than the 15m tier's chunk cannot be merged anywhere
		if width > 7 * 86400 do continue
		start := times[0]
		span64 := div_floor(times[rows - 1] - start, width) + 1
		if span64 <= 0 || span64 > 1 << 24 do continue
		span := int(span64)
		n_col: []i64 = nil
		for sp, i in sg.specs do if spec_name(sp) == "n" do n_col = sg.cols[i][:]
		m := map_segment(a, &sg)
		for mp, ci in m {
			if !mp.ok do continue
			max_col: []i64 = nil
			base := spec_name(sg.specs[ci])
			for sp, k in sg.specs {
				nm := spec_name(sp)
				if len(nm) == len(base) + 4 && strings.has_prefix(nm, base) && strings.has_suffix(nm, "~max") do max_col = sg.cols[k][:]
			}
			n := make([]i64, span, a)
			avg := make([]i64, span, a)
			mx := make([]i64, span, a)
			any := false
			for r in 0 ..< rows {
				v := sg.cols[ci][r]
				if v == MISSING do continue
				b := div_floor(times[r] - start, width)
				if b < 0 || b >= i64(span) do continue
				cnt: i64 = 1
				if n_col != nil && n_col[r] != MISSING do cnt = n_col[r]
				n[b] = max(cnt, 1)
				avg[b] = convert(v, mp.from_scale, mp.tgt)
				mv := v
				if max_col != nil && max_col[r] != MISSING do mv = max_col[r]
				mx[b] = convert(mv, mp.from_scale, mp.tgt)
				any = true
			}
			if !any do continue
			scale := mp.tgt.scale == 0 ? mp.from_scale : mp.tgt.scale
			append(&list, BucketSeries{name = mp.tgt.name, scale = scale, start = start, interval = u32(clamp(width, 1, i64(max(u32)))), n = n, min = avg, avg = avg, max = mx})
		}
	}
	for tier in targets {
		if len(list) == 0 do break
		if list[0].start + 86400 <= now - tier.retention do continue
		if i64(tier.interval) %% i64(list[0].interval) != 0 do continue
		merge_buckets(scratch, cfg.data_dir, tier, list[:], batch)
	}
	st.buckets_files += 1
}

// An integer as Zig's std.fmt.parseInt(T, s, 10) reads it, with its error
// names (shown by `import-host-telemetry`): an optional sign, digits, and
// underscores between digits; the first digit out of [lo, hi] is an
// Overflow, before any later invalid character.
zig_int :: proc(s: string, lo, hi: i64) -> (v: i64, err: string) {
	d := s
	neg := false
	if len(d) > 0 && (d[0] == '-' || d[0] == '+') {
		neg = d[0] == '-'
		d = d[1:]
	}
	if len(d) == 0 || d[0] == '_' || d[len(d) - 1] == '_' do return 0, "InvalidCharacter"
	for ch in transmute([]u8)d {
		if ch == '_' do continue
		if ch < '0' || ch > '9' do return 0, "InvalidCharacter"
		k := i64(ch - '0')
		// v stays within [lo, hi], so v * 10 ± 9 fits in i128
		r := i128(v) * 10 + (neg ? -i128(k) : i128(k))
		if r < i128(lo) || r > i128(hi) do return 0, "Overflow"
		v = i64(r)
	}
	return v, ""
}

// `n` bytes from the front of `r`, or false when it is shorter.
@(private = "file")
xz_take :: proc(r: ^[]u8, n: int) -> ([]u8, bool) {
	if n < 0 || len(r^) < n do return nil, false
	b := r[:n]
	r^ = r[n:]
	return b, true
}

// An xz multibyte integer, read as Zig's takeLeb128(u64) (at most 64 bits).
@(private = "file")
xz_varint :: proc(r: ^[]u8) -> (v: u64, ok: bool) {
	for i in 0 ..< 10 {
		b := xz_take(r, 1) or_return
		if i == 9 && b[0] & 0x7e != 0 do return 0, false
		v |= u64(b[0] & 0x7f) << uint(7 * i)
		if b[0] & 0x80 == 0 do return v, true
	}
	return 0, false
}

@(private = "file")
le_u32 :: proc(b: []u8) -> u32 {return u32(b[0]) | u32(b[1]) << 8 | u32(b[2]) << 16 | u32(b[3]) << 24}

// The (packed, unpacked) sizes of an LZMA2 stream from its chunk headers
// alone, or false when a header is invalid or cut, or a chunk breaks a rule
// Zig's decoder checks: properties under 225, a range coder that starts with
// a zero byte (InvalidRangeCode).
@(private = "file")
lzma2_sizes :: proc(b: []u8) -> (packed: int, unpacked: int, ok: bool) {
	i := 0
	for {
		if i >= len(b) do return
		c := b[i]
		switch {
		case c == 0:
			return i + 1, unpacked, true
		case c == 1 || c == 2:
			if i + 3 > len(b) do return
			n := (int(b[i + 1]) << 8 | int(b[i + 2])) + 1
			unpacked += n
			i += 3 + n
		case c >= 0x80:
			if i + 5 > len(b) do return
			unpacked += (int(c & 0x1f) << 16 | int(b[i + 1]) << 8 | int(b[i + 2])) + 1
			pk := (int(b[i + 3]) << 8 | int(b[i + 4])) + 1
			props := (c >> 5) & 3 >= 2
			body := i + 5 + (props ? 1 : 0)
			if body >= len(b) do return
			if props && b[i + 5] >= 225 do return
			if b[body] != 0 do return
			i = body + pk
		case:
			return
		}
	}
}

// The first xz stream of `blob`, decompressed, as Zig's xzText: the container
// is walked here (LZMA2 data through core:compress/lzma) and verified: each
// block header's CRC32, its reserved flag bits and the sizes it declares; each
// block's check (CRC32, CRC64 or SHA-256 of its data); the index (one record
// per block with the unpadded and uncompressed sizes read, zero padding,
// CRC32); the footer (CRC32, backward size, the header's stream flags,
// "YZ"). core:compress/lzma already requires every LZMA chunk's range coder
// to end at code 0 (liblzma's rc_is_finished; Zig added the same check to its
// own LZMA2 loop). Bytes after the footer are ignored (core:compress/xz reads further
// streams and accepts filters other than LZMA2). Errors are named as Zig's:
// EndOfStream, NotXzStream or WrongChecksum for the 12-byte stream header,
// ReadFailed for anything after it.
xz_text :: proc(a: mem.Allocator, blob: []u8) -> (out: []u8, err: string) {
	if len(blob) < 6 do return nil, "EndOfStream"
	if string(blob[:6]) != "\xFD7zXZ\x00" do return nil, "NotXzStream"
	if len(blob) < 12 do return nil, "EndOfStream"
	if hash.crc32(blob[6:8]) != le_u32(blob[8:12]) do return nil, "WrongChecksum"
	o, ok := xz_body(a, blob)
	if !ok do return nil, "ReadFailed"
	return o, ""
}

@(private = "file")
xz_body :: proc(a: mem.Allocator, blob: []u8) -> (res: []u8, ok: bool) {
	// stream flags: a zero byte, then the check type in the low 4 bits
	if blob[6] != 0 || blob[7] & 0xf0 != 0 do return
	check := blob[7]
	check_len: int
	switch check {
	case 0x00: check_len = 0
	case 0x01: check_len = 4
	case 0x04: check_len = 8
	case 0x0a: check_len = 32
	case: return
	}
	r := blob[12:]
	out := make([dynamic]u8, a)
	// per block: unpadded size (header + data + check), uncompressed size
	records := make([dynamic][2]u64, a)
	dec: lzma.LZMA2_Decoder
	lzma.lzma2_decoder_init(&dec, a)
	defer lzma.lzma2_decoder_destroy(&dec)
	for {
		if len(r) == 0 do return
		if r[0] == 0 do break // the index
		hsize := (int(r[0]) + 1) * 4
		hdr := xz_take(&r, hsize) or_return
		if hash.crc32(hdr[:hsize - 4]) != le_u32(hdr[hsize - 4:]) do return
		flags := hdr[1]
		if flags & 0x3c != 0 || flags & 0x03 != 0 do return // reserved bits; one filter only
		hr := hdr[2:hsize - 4]
		packed_size, unpacked_size: Maybe(u64)
		if flags & 0x40 != 0 do packed_size = xz_varint(&hr) or_return
		if flags & 0x80 != 0 do unpacked_size = xz_varint(&hr) or_return
		if (xz_varint(&hr) or_return) != 0x21 do return // LZMA2 only
		if (xz_varint(&hr) or_return) != 1 do return
		xz_take(&hr, 1) or_return // dictionary size (the output grows as needed)
		for b in hr do if b != 0 do return
		// Zig's decoder: exactly the chunks' packed sizes, any distance
		// within the block
		packed_n, unpacked_n := lzma2_sizes(r) or_return
		before := len(out)
		consumed, lerr := lzma.decompress_lzma2_append(&dec, &out, r[:packed_n], max(u32))
		if lerr != nil || consumed != packed_n do return
		data := out[before:]
		if len(data) != unpacked_n do return
		r = r[packed_n:]
		if n, have := packed_size.?; have && n != u64(packed_n) do return
		if n, have := unpacked_size.?; have && n != u64(len(data)) do return
		pad := (4 - (hsize + packed_n) % 4) % 4
		for b in xz_take(&r, pad) or_return do if b != 0 do return
		want := xz_take(&r, check_len) or_return
		switch check {
		case 0x01:
			if hash.crc32(data) != le_u32(want) do return
		case 0x04:
			got := hash.crc64_xz(data)
			for k in 0 ..< 8 do if want[k] != u8(got >> uint(8 * k)) do return
		case 0x0a:
			ctx: sha2.Context_256
			sha2.init_256(&ctx)
			sha2.update(&ctx, data)
			digest: [sha2.DIGEST_SIZE_256]u8
			sha2.final(&ctx, digest[:])
			if string(digest[:]) != string(want) do return
		}
		append(&records, [2]u64{u64(hsize + packed_n + check_len), u64(len(data))})
	}
	// index
	istart := len(blob) - len(r)
	xz_take(&r, 1) or_return
	if (xz_varint(&r) or_return) != u64(len(records)) do return
	for rec in records {
		if (xz_varint(&r) or_return) != rec[0] do return
		if (xz_varint(&r) or_return) != rec[1] do return
	}
	pad := (4 - (len(blob) - len(r) - istart) % 4) % 4
	for b in xz_take(&r, pad) or_return do if b != 0 do return
	iend := len(blob) - len(r)
	if hash.crc32(blob[istart:iend]) != le_u32(xz_take(&r, 4) or_return) do return
	// footer: CRC32 of (backward size, flags), backward size, flags, "YZ"
	foot := xz_take(&r, 12) or_return
	if hash.crc32(foot[4:10]) != le_u32(foot[:4]) do return
	if (u64(le_u32(foot[4:8])) + 1) * 4 != u64(iend - istart + 4) do return
	if foot[8] != blob[6] || foot[9] != blob[7] || foot[10] != 'Y' || foot[11] != 'Z' do return
	return out[:], true
}
