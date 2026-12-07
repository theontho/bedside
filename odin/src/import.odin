// `vitals import-host-telemetry DIR`: import the archives of the older Python
// host-telemetry collector (DIR = its state directory with raw/, 1m/ and 15m/
// holding YYYY-MM-DD.htz (xz) and .csv files). Same rules as import.zig:
// raw rows become raw chunks (within raw retention) and rollups; days without
// raw files merge 1m/15m archives; hours vitals already has are skipped.
package vitals

import "core:c"
import "core:compress/xz"
import "core:mem"
import "core:slice"
import "core:strings"
import vmem "core:mem/virtual"

@(private = "file")
Segment :: struct {
	specs: []string,
	cols:  [][dynamic]i64,
}

@(private = "file")
seg_rows :: proc(s: ^Segment) -> int {
	return len(s.cols) > 0 ? len(s.cols[0]) : 0
}

@(private = "file")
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

// Parse decompressed .htz text or live .csv text (allocations in a).
@(private = "file")
parse_table :: proc(a: mem.Allocator, text: string, archive: bool) -> (t: Table, ok: bool) {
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
					rl := next_line(lines, &li) or_return
					if !strings.has_prefix(rl, "#rows ") do return
					nrows64 := parse_uint(strings.trim(rl[6:], " \r")) or_return
					if nrows64 > 1 << 28 do return
					nrows := int(nrows64)
					for &col in t.segments[cur].cols {
						cl := next_line(lines, &li) or_return
						resize(&col, nrows)
						prev: i64 = 0
						k := 0
						if nrows > 0 {
							it := cl
							for field in strings.split_iterator(&it, ",") {
								if k >= nrows do return
								if len(field) == 0 {
									col[k] = MISSING
								} else {
									delta := parse_int(field) or_return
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
		it := line
		for field in strings.split_iterator(&it, ",") {
			if n >= len(vals) {
				good = false
				break
			}
			if len(field) == 0 {
				vals[n] = MISSING
			} else {
				v, okv := parse_int(field)
				if !okv {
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
		for ts in sg.cols[0] do if ts < 0 || ts >= MAX_IMPORT_TIME do return t, false
	}
	return t, true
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
				dec := make([dynamic]u8, a)
				if xe := xz.decompress(&dec, blob, allocator = a); xe != nil {
					out_printf(&out, "%s: %v\n", path, xe)
					continue
				}
				text = string(dec[:])
			}
			table, okt := parse_table(a, text, archive)
			if !okt {
				out_printf(&out, "%s: Corrupt\n", path)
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
				if !import_raw(a, cfg, &scratch, &table, now, &st) {
					out_printf(&out, "%s: write failed\n", path)
					return false
				}
			} else {
				if tier_name == "1m" do append(&m1_days, day)
				targets := tier_name == "1m" ? []Tier{cfg.tiers.m1, cfg.tiers.m15} : []Tier{cfg.tiers.m15}
				import_buckets(a, cfg, &scratch, &table, targets, now, &st)
			}
			out_printf(&out, "%s/%s: %d rows\n", tier_name, name, nrows)
			free_all(context.temp_allocator)
		}
	}
	out_printf(&out, "imported %d rows: %d raw hours (%d raw chunks written, %d hours skipped because vitals already has them), %d rollup-only files\n", st.rows, st.hours, st.raw_chunks, st.skipped, st.buckets_files)
	return true
}

@(private = "file")
import_raw :: proc(a: mem.Allocator, cfg: ^Config, scratch: ^Scratch, t: ^Table, now: i64, st: ^ImportStats) -> bool {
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
		exists_ := exists(tprintf("%s/%s", raw_dir, chunk_name(h)))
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
			if write_atomic(raw_dir, chunk_name(h), chunk_writer_finish(&w)) != .None do return false
			st.raw_chunks += 1
		}
		for tier in ([2]Tier{cfg.tiers.m1, cfg.tiers.m15}) {
			if h + 3600 <= now - tier.retention do continue
			if rollup_into(scratch, cfg.data_dir, tier, h, u32(iv), raws[:]) != .None do return false
		}
	}
	return true
}

@(private = "file")
import_buckets :: proc(a: mem.Allocator, cfg: ^Config, scratch: ^Scratch, t: ^Table, targets: []Tier, now: i64, st: ^ImportStats) {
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
		merge_buckets(scratch, cfg.data_dir, tier, list[:])
	}
	st.buckets_files += 1
}
