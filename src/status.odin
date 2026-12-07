// `vitals status`, `vitals fsck` and `chunk-stats`.
package vitals

import "core:strings"

@(private = "file")
TierUse :: struct {
	files:      int,
	bytes:      u64,
	oldest:     i64,
	newest:     i64,
	full_bytes: u64,
	full_files: int,
}

@(private = "file")
tier_use :: proc(root: string, tier: Tier, now: i64) -> TierUse {
	dir := strings.clone(tier_dir(root, tier.name), context.temp_allocator)
	starts := list_chunks(dir)
	defer delete(starts)
	u := TierUse{files = len(starts)}
	for s, i in starts {
		size, _ := file_size(tprintf("%s/%d.vch", dir, s))
		u.bytes += size
		if i == 0 do u.oldest = s
		u.newest = s
		if s + i64(tier.chunk_secs) <= now && i > 0 {
			u.full_bytes += size
			u.full_files += 1
		}
	}
	return u
}

cmd_status :: proc(cfg: ^Config) {
	out := out_make()
	defer out_destroy(&out)
	now := now()
	if fd, ok := proto_connect(cfg.socket); ok {
		cn := Conn{fd = fd}
		defer conn_destroy(&cn)
		b := buf_make(context.temp_allocator)
		at := frame_begin(&b, REQ_INFO)
		frame_end(&b, at)
		conn_send(&cn, buf_items(&b))
		info, err := conn_await(&cn, context.temp_allocator, RESP_INFO, 3000)
		if err != .None do info = nil
		out_printf(&out, "daemon     running (%s)\n", cfg.socket)
		for line in strings.split(string(info), "\n", context.temp_allocator) {
			if len(line) > 0 do out_printf(&out, "  %s\n", line)
		}
	} else {
		out_printf(&out, "daemon     not running (no answer on %s)\n", cfg.socket)
	}
	out_printf(&out, "data       %s\n", cfg.data_dir)
	if w, ok := file_size(tprintf("%s/wal", cfg.data_dir)); ok do out_printf(&out, "wal        %s\n", human_bytes(f64(w)))
	tiers := [3]Tier{cfg.tiers.raw, cfg.tiers.m1, cfg.tiers.m15}
	projected: f64 = 0
	out_printf(&out, "%-6s %6s %11s %12s %17s  %s\n", "tier", "files", "size", "per day", "oldest", "retention")
	for t in tiers {
		u := tier_use(cfg.data_dir, t, now)
		per_day: f64 = u.full_files > 0 ? f64(u.full_bytes) / f64(u.full_files) * 86400.0 / f64(t.chunk_secs) : 0
		projected += per_day * f64(div_floor(t.retention, 86400))
		out_printf(
			&out,
			"%-6s %6d %11s %12s %17s  %dd\n",
			t.name,
			u.files,
			human_bytes(f64(u.bytes)),
			u.full_files > 0 ? human_bytes(per_day) : "-",
			u.files > 0 ? fmt_local(u.oldest) : "-",
			div_floor(t.retention, 86400),
		)
	}
	out_printf(&out, "full-retention projection: %s (from complete chunks so far)\n", human_bytes(projected))
	jdir := tprintf("%s/jobs", cfg.data_dir)
	jbytes: u64 = 0
	jfiles := 0
	if names, ok := list_dir(jdir, context.temp_allocator); ok {
		for name in names {
			sz, _ := file_size(tprintf("%s/%s", jdir, name))
			jbytes += sz
			jfiles += 1
		}
	}
	if jfiles > 0 do out_printf(&out, "jobs       %d files, %s\n", jfiles, human_bytes(f64(jbytes)))
}

// Verify every chunk file: CRC, header and every column decodes. Returns bad count.
cmd_fsck :: proc(cfg: ^Config) -> int {
	out := out_make()
	defer out_destroy(&out)
	tiers := [3]Tier{cfg.tiers.raw, cfg.tiers.m1, cfg.tiers.m15}
	bad := 0
	total := 0
	u: [dynamic]u64
	defer delete(u)
	cols: [dynamic]i64
	defer delete(cols)
	for t in tiers {
		dir := strings.clone(tier_dir(cfg.data_dir, t.name), context.temp_allocator)
		starts := list_chunks(dir)
		defer delete(starts)
		nseries := 0
		for s in starts {
			total += 1
			data, err := read_chunk(dir, s)
			if err != .None {
				out_printf(&out, "%s/%d.vch: unreadable\n", dir, s)
				bad += 1
				continue
			}
			defer delete(data)
			ok := fsck_chunk(&out, data, dir, s, t, &cols, &u, &nseries)
			if !ok {
				out_printf(&out, "%s/%d.vch: CORRUPT\n", dir, s)
				bad += 1
			}
		}
		out_printf(&out, "%-4s %d chunks, %d series columns checked\n", t.name, len(starts), nseries)
		free_all(context.temp_allocator)
	}
	out_printf(&out, "%d of %d chunk files OK\n", total - bad, total)
	return bad
}

@(private = "file")
fsck_chunk :: proc(out: ^Out, data: []u8, dir: string, s: i64, t: Tier, cols: ^[dynamic]i64, u: ^[dynamic]u64, nseries: ^int) -> bool {
	cr, ok1 := chunk_open(data)
	if !ok1 do return false
	if cr.start != s || cr.interval != t.interval || cr.slots != tier_slots(t) {
		out_printf(out, "%s/%d.vch: header does not match tier (interval %d, slots %d)\n", dir, s, cr.interval, cr.slots)
	}
	for {
		e, more, ok2 := chunk_next(&cr)
		if !ok2 do return false
		if !more do break
		slots := int(cr.slots)
		resize(cols, slots * int(e.ncols))
		outs: [4][]i64
		for k in 0 ..< int(e.ncols) do outs[k] = cols[k * slots:(k + 1) * slots]
		if !decode_entry(e, outs[:e.ncols], u) do return false
		nseries^ += 1
	}
	return cr.seen == cr.nseries
}

// Development: per-series encoded size of one chunk file.
cmd_chunk_stats :: proc(path: string) -> bool {
	data, err := read_file(path, 256 << 20)
	if err != .None do return false
	defer delete(data)
	cr, ok := chunk_open(data)
	if !ok do return false
	out := out_make()
	defer out_destroy(&out)
	u: [dynamic]u64
	defer delete(u)
	col := make([]i64, int(cr.slots) * 4)
	defer delete(col)
	total := 0
	for {
		e, more, ok2 := chunk_next(&cr)
		if !ok2 do return false
		if !more do break
		outs: [4][]i64
		slots := int(cr.slots)
		for k in 0 ..< int(e.ncols) do outs[k] = col[k * slots:(k + 1) * slots]
		if !decode_entry(e, outs[:e.ncols], &u) do return false
		present := 0
		distinct_runs := 0
		prev := MISSING
		for v in outs[0] {
			if v != MISSING do present += 1
			if v != prev do distinct_runs += 1
			prev = v
		}
		mode := len(e.body) > 0 ? e.body[0] : 0
		out_printf(&out, "%-20s %6d B  %5d present  %5d changes  %s bits/value  mode %d\n", e.name, len(e.body), present, distinct_runs, fmt_float(f64(len(e.body) * 8) / f64(max(present, 1)), 2), mode)
		total += len(e.body)
	}
	out_printf(&out, "total %d B of %d (header+names %d)\n", total, len(data), len(data) - total)
	return true
}

// Development: decode and re-encode a chunk; report whether the bytes are identical.
cmd_recode :: proc(in_path: string, out_path: string) -> bool {
	data, err := read_file(in_path, 256 << 20)
	if err != .None {
		eprintf("vitals: cannot read %s\n", in_path)
		return false
	}
	defer delete(data)
	cr, ok := chunk_open(data)
	if !ok {
		eprintf("vitals: %s: corrupt\n", in_path)
		return false
	}
	sc: Scratch
	defer scratch_destroy(&sc)
	w := chunk_writer_init(&sc, cr.kind, cr.start, cr.interval, cr.slots)
	defer chunk_writer_destroy(&w)
	u: [dynamic]u64
	defer delete(u)
	slots := int(cr.slots)
	col := make([]i64, slots * 4)
	defer delete(col)
	for {
		e, more, ok2 := chunk_next(&cr)
		if !ok2 do return false
		if !more do break
		outs: [4][]i64
		for k in 0 ..< int(e.ncols) do outs[k] = col[k * slots:(k + 1) * slots]
		if !decode_entry(e, outs[:e.ncols], &u) do return false
		chunk_writer_add(&w, e.name, e.scale, outs[:e.ncols])
	}
	res := chunk_writer_finish(&w)
	same := len(res) == len(data)
	if same {
		for b, i in res do if b != data[i] {
			same = false
			break
		}
	}
	if len(out_path) > 0 {
		fd, e2 := open_flags(out_path, {.WRONLY, .CREAT, .TRUNC}, {.IRUSR, .IWUSR})
		if e2 == .None {
			write_all(fd, res)
			fd_close(fd)
		}
	}
	write_str(1, tprintf("%s: %s (%d bytes in, %d out)\n", in_path, same ? "identical" : "DIFFERENT", len(data), len(res)))
	return same
}
