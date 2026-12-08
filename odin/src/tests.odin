// Unit tests (`odin test src`). Ported from the Zig tests, plus WAL records
// with valid CRCs and wild deltas, and float formatting against Zig output.
package vitals

import "base:runtime"
import "core:math/rand"
import "core:mem"
import "core:sys/posix"
import "core:strings"
import "core:testing"
import vmem "core:mem/virtual"

@(private = "file")
round_trip :: proc(t: ^testing.T, slots: []i64) -> int {
	s: Scratch
	defer scratch_destroy(&s)
	out := buf_make()
	defer buf_destroy(&out)
	testing.expect(t, encode_column(&s, &out, slots))
	back := make([]i64, len(slots))
	defer delete(back)
	u: [dynamic]u64
	defer delete(u)
	r := Reader{data = buf_items(&out)}
	testing.expect(t, decode_column(&r, back, &u))
	testing.expect_value(t, r.pos, buf_len(&out))
	for v, i in slots {
		if back[i] != v {
			testing.expectf(t, false, "slot %d: %d != %d", i, back[i], v)
			break
		}
	}
	return buf_len(&out)
}

@(test)
test_zigzag :: proc(t: ^testing.T) {
	cases := [?]i64{0, 1, -1, 2, -2, max(i64), min(i64) + 1, min(i64)}
	for c in cases do testing.expect_value(t, unzigzag(zigzag(c)), c)
	testing.expect_value(t, zigzag(-1), u64(1))
	testing.expect_value(t, zigzag(1), u64(2))
}

@(test)
test_varint :: proc(t: ^testing.T) {
	b := buf_make()
	defer buf_destroy(&b)
	cases := [?]u64{0, 1, 127, 128, 300, 1 << 35, max(u64)}
	for c in cases do buf_varint(&b, c)
	r := Reader{data = buf_items(&b)}
	for c in cases {
		v, ok := rd_varint(&r)
		testing.expect(t, ok)
		testing.expect_value(t, v, c)
	}
	_, ok := rd_varint(&r)
	testing.expect(t, !ok)
}

@(test)
test_simple8b :: proc(t: ^testing.T) {
	b := buf_make()
	defer buf_destroy(&b)
	vals: [1000]u64
	r := rand.create(1)
	gen := rand.default_random_generator(&r)
	for &v, i in vals {
		if i % 97 < 50 do v = 0
		else do v = rand.uint64(gen) >> uint(4 + rand.uint32_max(60, gen))
	}
	n := simple8b_encode(&b, vals[:])
	out: [1000]u64
	rd := Reader{data = buf_items(&b)}
	testing.expect(t, simple8b_decode(&rd, n, out[:]))
	testing.expect(t, vals == out)
}

@(test)
test_column_modes :: proc(t: ^testing.T) {
	c := make([]i64, 3600)
	defer delete(c)
	for &v in c do v = 42
	testing.expect(t, round_trip(t, c) < 10)
	for &v in c do v = MISSING
	testing.expect(t, round_trip(t, c) < 6)
	for &v, i in c do v = i64(i) * 7 + 1000
	testing.expect(t, round_trip(t, c) < 150)
	for &v, i in c do v = i % 600 < 30 ? MISSING : i64(i % 17)
	round_trip(t, c)
	round_trip(t, {5})
	round_trip(t, {5, -9})
	round_trip(t, {MISSING, 3})
	round_trip(t, {i64(max(i32)), i64(min(i32)), 0, i64(max(i32))})
}

@(test)
test_column_fuzz :: proc(t: ^testing.T) {
	st := rand.create(0xC0FFEE)
	g := rand.default_random_generator(&st)
	buf := make([]i64, 4000)
	defer delete(buf)
	for _ in 0 ..< 400 {
		n := 1 + int(rand.uint32_max(u32(len(buf)), g))
		slots := buf[:n]
		style := rand.uint32_max(5, g)
		amp := i64(1) << uint(rand.uint32_max(40, g))
		x := rand.int64_range(-amp, amp + 1, g)
		for &v in slots {
			switch style {
			case 0:
				x = rand.int64_range(-amp, amp + 1, g)
			case 1:
				x += rand.int64_range(-3, 4, g)
			case 2:
				x += 5
			case 3:
				x = rand.uint32_max(2, g) == 0 ? 0 : amp
			case:
				x = rand.int64_range(i64(min(i32)), i64(max(i32)) + 1, g)
			}
			v = rand.uint32_max(100, g) < 3 ? MISSING : x
		}
		round_trip(t, slots)
	}
}

@(test)
test_decode_garbage :: proc(t: ^testing.T) {
	st := rand.create(7)
	g := rand.default_random_generator(&st)
	bytes: [256]u8
	out: [500]i64
	u: [dynamic]u64
	defer delete(u)
	for _ in 0 ..< 20000 {
		n := int(rand.uint32_max(len(bytes), g))
		for &b in bytes[:n] do b = u8(rand.uint32(g))
		m := 1 + int(rand.uint32_max(len(out), g))
		r := Reader{data = bytes[:n]}
		decode_column(&r, out[:m], &u)
	}
}

@(test)
test_chunk_round_trip :: proc(t: ^testing.T) {
	s: Scratch
	defer scratch_destroy(&s)
	w := chunk_writer_init(&s, .Raw, 3600, 1, 3600)
	defer chunk_writer_destroy(&w)
	a := make([]i64, 3600)
	defer delete(a)
	b := make([]i64, 3600)
	defer delete(b)
	for &v, i in a do v = i64(i % 100)
	for &v in b do v = MISSING
	b[5] = -7
	ca := [1][]i64{a}
	cb := [1][]i64{b}
	chunk_writer_add(&w, "cpu", 10, ca[:])
	chunk_writer_add(&w, "n.eth0.rx", 1, cb[:])
	data := chunk_writer_finish(&w)
	cr, ok := chunk_open(data)
	testing.expect(t, ok)
	testing.expect_value(t, cr.nseries, u32(2))
	out := make([]i64, 3600)
	defer delete(out)
	outs := [1][]i64{out}
	u: [dynamic]u64
	defer delete(u)
	e1, more1, ok1 := chunk_next(&cr)
	testing.expect(t, ok1 && more1)
	testing.expect_value(t, e1.name, "cpu")
	testing.expect_value(t, e1.scale, u32(10))
	testing.expect(t, decode_entry(e1, outs[:], &u))
	testing.expect(t, slice_eq(out, a))
	e2, _, _ := chunk_next(&cr)
	testing.expect(t, decode_entry(e2, outs[:], &u))
	testing.expect(t, slice_eq(out, b))
	_, more3, ok3 := chunk_next(&cr)
	testing.expect(t, ok3 && !more3)
	copy_ := make([]u8, len(data))
	defer delete(copy_)
	copy(copy_, data)
	copy_[40] ~= 0x10
	_, okc := chunk_open(copy_)
	testing.expect(t, !okc)
}

@(private = "file")
slice_eq :: proc(a, b: []i64) -> bool {
	if len(a) != len(b) do return false
	for v, i in a do if v != b[i] do return false
	return true
}

test_dir :: proc(tag: string) -> string {
	base, ok := getenv("TMPDIR")
	if !ok do base = "/tmp"
	for len(base) > 1 && base[len(base) - 1] == '/' do base = base[:len(base) - 1]
	p := tprintf("%s/vitals-odin-test-%s-%d-%d", base, tag, posix.getpid(), mono_ns())
	mkdirp(p)
	return p
}

rm_tree :: proc(path: string) {
	names, ok := list_dir(path, context.temp_allocator)
	if !ok do return
	for n in names {
		p := tprintf("%s/%s", path, n)
		if posix.unlink(cz(p)) != .OK do rm_tree(p)
	}
	posix.rmdir(cz(path))
}

@(test)
test_rollups_and_queries :: proc(t: ^testing.T) {
	root := clone_str(test_dir("rollup"))
	defer delete(root)
	defer rm_tree(root)
	s: Scratch
	defer scratch_destroy(&s)
	tiers := tiers_default()
	day: i64 = 1_796_515_200
	vals := make([]i64, 3600)
	defer delete(vals)
	for &v, i in vals do v = i64(i)
	rollup_into(&s, root, tiers.m1, day, 1, {{name = "x", scale = 1, vals = vals}})
	rollup_into(&s, root, tiers.m15, day, 1, {{name = "x", scale = 1, vals = vals}})
	for &v, i in vals do v = i < 600 ? MISSING : 50
	rollup_into(&s, root, tiers.m1, day + 3600, 1, {{name = "x", scale = 1, vals = vals}, {name = "y", scale = 10, vals = vals}})
	res := new_result({"x", "y", "z"}, day, day + 7200, 60, "1m")
	defer result_destroy(&res)
	query_files(root, tiers.m1, &res)
	x := result_find(&res, "x")
	testing.expect_value(t, x.aggs[0].n, i64(60))
	testing.expect_value(t, x.aggs[0].min, i64(0))
	testing.expect_value(t, x.aggs[0].max, i64(59))
	avg, _ := agg_avg(x.aggs[0])
	testing.expect(t, abs(avg - 29.5) <= 0.51)
	testing.expect_value(t, x.aggs[60].n, i64(0))
	testing.expect_value(t, x.aggs[70].min, i64(50))
	y := result_find(&res, "y")
	testing.expect_value(t, y.scale, u32(10))
	testing.expect_value(t, y.aggs[0].n, i64(0))
	testing.expect_value(t, y.aggs[100].n, i64(60))
	testing.expect_value(t, result_find(&res, "z").aggs[0].n, i64(0))

	r2 := new_result({"x"}, day, day + 3600, 3600, "15m")
	defer result_destroy(&r2)
	query_files(root, tiers.m15, &r2)
	testing.expect_value(t, r2.series[0].aggs[0].n, i64(3600))
	testing.expect_value(t, r2.series[0].aggs[0].max, i64(3599))

	t2 := tiers.m1
	t2.retention = 86400
	testing.expect_value(t, apply_retention(root, t2, day + 86400 + 100), 0)
	testing.expect_value(t, apply_retention(root, t2, day + 2 * 86400 + 100), 1)
}

clone_str :: proc(s: string) -> string {
	out := make([]u8, len(s))
	copy(out, s)
	return string(out)
}

@(test)
test_pick_tier :: proc(t: ^testing.T) {
	ts := tiers_default()
	now: i64 = 1_800_000_000
	testing.expect_value(t, pick_tier(&ts, now - 3600, 1, now).name, "raw")
	testing.expect_value(t, pick_tier(&ts, now - 86400, 120, now).name, "1m")
	testing.expect_value(t, pick_tier(&ts, now - 40 * 86400, 1, now).name, "1m")
	testing.expect_value(t, pick_tier(&ts, now - 30 * 86400, 3600, now).name, "15m")
}

@(test)
test_batch_changes_nothing_until_flush :: proc(t: ^testing.T) {
	root := clone_str(test_dir("batch"))
	defer delete(root)
	defer rm_tree(root)
	ref := clone_str(test_dir("batchref"))
	defer delete(ref)
	defer rm_tree(ref)
	s: Scratch
	defer scratch_destroy(&s)
	tiers := tiers_default()
	day: i64 = 1_796_515_200
	vals := make([]i64, 3600)
	defer delete(vals)
	for &v, i in vals do v = i64(i)
	raw := []RawSeries{{name = "x", scale = 1, vals = vals}}
	for k in i64(0) ..< 2 {
		rollup_into(&s, ref, tiers.m1, day + k * 3600, 1, raw)
		rollup_into(&s, ref, tiers.m15, day + k * 3600, 1, raw)
	}
	final := clone_str(tprintf("%s/1m/%d.vch", root, day))
	defer delete(final)
	tmp := clone_str(tprintf("%s/1m/.tmp-%d.vch", root, day))
	defer delete(tmp)
	{
		// dropped without a flush: no chunk, no temp file left
		b := batch_init(root)
		testing.expect_value(t, rollup_into(&s, root, tiers.m1, day, 1, raw, &b), Error.None)
		testing.expect(t, !exists(final))
		testing.expect(t, exists(tmp))
		batch_destroy(&b)
	}
	testing.expect(t, !exists(tmp))
	b := batch_init(root)
	defer batch_destroy(&b)
	for k in i64(0) ..< 2 {
		testing.expect_value(t, rollup_into(&s, root, tiers.m1, day + k * 3600, 1, raw, &b), Error.None)
		testing.expect_value(t, rollup_into(&s, root, tiers.m15, day + k * 3600, 1, raw, &b), Error.None)
	}
	testing.expect_value(t, len(b.pending), 2) // one file per tier, rewritten
	testing.expect(t, !exists(final))
	testing.expect_value(t, batch_flush(&b), Error.None)
	testing.expect_value(t, len(b.pending), 0)
	for tier in ([2]Tier{tiers.m1, tiers.m15}) {
		cs := tier_chunk_start(tier, day)
		got, e1 := read_chunk(tier_dir(root, tier.name), cs)
		defer delete(got)
		want, e2 := read_chunk(tier_dir(ref, tier.name), cs)
		defer delete(want)
		testing.expect(t, e1 == .None && e2 == .None && string(got) == string(want))
	}
}

@(test)
test_merge_buckets :: proc(t: ^testing.T) {
	root := clone_str(test_dir("merge"))
	defer delete(root)
	defer rm_tree(root)
	s: Scratch
	defer scratch_destroy(&s)
	tiers := tiers_default()
	start: i64 = 1_796_601_600
	n, mn, av, mx: [30]i64
	for i in 0 ..< 30 {
		n[i] = 60
		mn[i] = i64(i)
		av[i] = i64(10 + i)
		mx[i] = i64(100 + i)
	}
	n[5] = 0
	bs := [1]BucketSeries{{name = "cpu", scale = 10, start = start, interval = 60, n = n[:], min = mn[:], avg = av[:], max = mx[:]}}
	merge_buckets(&s, root, tiers.m15, bs[:])
	res := new_result({"cpu"}, start, start + 1800, 900, "15m")
	defer result_destroy(&res)
	query_files(root, tiers.m15, &res)
	sr := result_find(&res, "cpu")
	testing.expect_value(t, sr.aggs[0].n, i64(14 * 60))
	testing.expect_value(t, sr.aggs[0].min, i64(0))
	testing.expect_value(t, sr.aggs[0].max, i64(114))
	testing.expect_value(t, sr.aggs[1].n, i64(15 * 60))
	testing.expect_value(t, sr.aggs[1].max, i64(129))
}

@(test)
test_db_recover_torn_tail_and_seal :: proc(t: ^testing.T) {
	root := clone_str(test_dir("db"))
	defer delete(root)
	defer rm_tree(root)
	hour: i64 = 1_796_594_400
	{
		reg: Registry
		defer reg_destroy(&reg)
		db, _ := db_init(root, tiers_default(), &reg)
		defer db_destroy(&db)
		db_recover(&db, hour + 10)
		reg_add(&reg, "cpu", 10)
		reg_add(&reg, "mem.used", 1)
		for ts := hour + 10; ts < hour + 110; ts += 1 {
			v := [2]i64{(ts % 7) * 10, 1000 + ts % 3}
			db_append(&db, ts, v[:])
		}
		db_sync(&db)
		fd, _ := open_flags(tprintf("%s/wal", root), {.WRONLY, .APPEND})
		junk := [6]u8{50, 0, 0, 0, 1, 2}
		write_all(fd, junk[:])
		fd_close(fd)
	}
	{
		reg: Registry
		defer reg_destroy(&reg)
		reg_add(&reg, "mem.used", 1)
		db, _ := db_init(root, tiers_default(), &reg)
		defer db_destroy(&db)
		db.quiet = true
		db_recover(&db, hour + 200)
		cpu, _ := reg_find(&reg, "cpu")
		mem_, _ := reg_find(&reg, "mem.used")
		testing.expect_value(t, db_value_at(&db, cpu, hour + 50), ((hour + 50) % 7) * 10)
		testing.expect_value(t, db_value_at(&db, mem_, hour + 109), 1000 + (hour + 109) % 3)
		testing.expect_value(t, db_value_at(&db, mem_, hour + 110), MISSING)
		vals := [2]i64{5, MISSING}
		vals[mem_] = 7
		vals[cpu] = 3
		db_append(&db, hour + 200, vals[:])
		db_append(&db, hour + 3600 + 5, vals[:])
		q := db_query(&db, {"cpu", "mem.used"}, hour, hour + 7200, 60)
		defer result_destroy(&q)
		testing.expect_value(t, q.tier, "1m")
		testing.expect_value(t, result_find(&q, "cpu").aggs[1].n, i64(50))
		testing.expect_value(t, result_find(&q, "cpu").aggs[60].n, i64(1))
		r := db_query(&db, {"cpu"}, hour, hour + 7200, 1)
		defer result_destroy(&r)
		testing.expect_value(t, r.tier, "raw")
		testing.expect_value(t, r.series[0].aggs[200].min, i64(3))
		db_close(&db)
	}
	{
		reg: Registry
		defer reg_destroy(&reg)
		db, _ := db_init(root, tiers_default(), &reg)
		defer db_destroy(&db)
		db_recover(&db, hour + 3700)
		cpu, _ := reg_find(&reg, "cpu")
		testing.expect_value(t, db_value_at(&db, cpu, hour + 3605), 3)
		db_sync(&db)
	}
	{
		reg: Registry
		defer reg_destroy(&reg)
		db, _ := db_init(root, tiers_default(), &reg)
		defer db_destroy(&db)
		db_recover(&db, hour + 4 * 3600)
		starts := list_chunks(tier_dir(root, "raw"))
		defer delete(starts)
		testing.expect_value(t, len(starts), 2)
		if len(starts) == 2 {
			testing.expect_value(t, starts[0], hour)
			testing.expect_value(t, starts[1], hour + 3600)
		}
	}
}

// CRC-valid WAL records whose deltas overflow i64: Zig panics here
// (db.zig "prev += unzigzag"); Odin's integer arithmetic wraps.
@(test)
test_wal_wild_deltas :: proc(t: ^testing.T) {
	root := clone_str(test_dir("walwild"))
	defer delete(root)
	defer rm_tree(root)
	hour: i64 = 1_796_594_400
	w := buf_make()
	defer buf_destroy(&w)
	rec :: proc(w: ^Buf, p: []u8) {
		buf_u32(w, u32(len(p)))
		buf_u32(w, crc32(p))
		buf_bytes(w, p)
	}
	p := buf_make()
	defer buf_destroy(&p)
	buf_byte(&p, 'H')
	buf_i64(&p, hour)
	buf_u32(&p, 1)
	rec(&w, buf_items(&p))
	buf_clear(&p)
	buf_byte(&p, 'D')
	buf_varint(&p, 0)
	buf_varint(&p, 1)
	buf_str(&p, "x")
	rec(&w, buf_items(&p))
	for slot in 0 ..< 4 {
		buf_clear(&p)
		buf_byte(&p, 'S')
		buf_varint(&p, u64(slot))
		buf_varint(&p, 1)
		buf_varint(&p, max(u64)) // unzigzag(max-1) = huge
		rec(&w, buf_items(&p))
	}
	write_atomic(root, "wal", buf_items(&w))
	reg: Registry
	defer reg_destroy(&reg)
	db, _ := db_init(root, tiers_default(), &reg)
	defer db_destroy(&db)
	db.quiet = true
	testing.expect_value(t, db_recover(&db, hour + 10), Error.None)
}

@(test)
test_wal_garbage :: proc(t: ^testing.T) {
	root := clone_str(test_dir("walfuzz"))
	defer delete(root)
	defer rm_tree(root)
	st := rand.create(99)
	g := rand.default_random_generator(&st)
	for _ in 0 ..< 200 {
		reg: Registry
		db, _ := db_init(root, tiers_default(), &reg)
		db.quiet = true
		junk: [300]u8
		for &b in junk do b = u8(rand.uint32(g))
		write_atomic(root, "wal", junk[:int(rand.uint32_max(len(junk), g))])
		db_recover(&db, 1_796_594_400 + 5)
		db_destroy(&db)
		reg_destroy(&reg)
		free_all(context.temp_allocator)
	}
}

@(test)
test_result_frame :: proc(t: ^testing.T) {
	res := new_result({"cpu", "mem.used"}, 1000, 1060, 10, "raw")
	defer result_destroy(&res)
	res.series[0].scale = 10
	agg_add_raw(&res.series[0].aggs[0], 55)
	agg_add_raw(&res.series[0].aggs[0], 65)
	b := buf_make()
	defer buf_destroy(&b)
	encode_result(&b, &res)
	testing.expect_value(t, int(get_u32(b.list[0:4])) + 4, buf_len(&b))
	testing.expect_value(t, b.list[4], u8('R'))
	arena: mem.Dynamic_Arena
	mem.dynamic_arena_init(&arena)
	defer mem.dynamic_arena_destroy(&arena)
	f, ok := decode_result(mem.dynamic_arena_allocator(&arena), b.list[5:])
	testing.expect(t, ok)
	testing.expect_value(t, f.nb, u32(6))
	testing.expect_value(t, f.tier, "raw")
	cpu := rframe_find(&f, "cpu")
	testing.expect_value(t, cpu.scale, u32(10))
	testing.expect_value(t, cpu.b[0].n, i32(2))
	testing.expect_value(t, cpu.b[0].avg, i32(60))
	testing.expect_value(t, cpu.b[1].avg, NONE)
}

// Regression (flags config-missing): Odin printed its enum ("Not_Found",
// "Read"); Zig prints NotFound, Access or Sys.
@(test)
test_config_errors_use_zig_names :: proc(t: ^testing.T) {
	{
		cfg: Config
		defer config_destroy(&cfg)
		e := config_load(&cfg, "/nonexistent/vitals/config.toml")
		testing.expect_value(t, config_error_name(e), "NotFound")
	}
	{
		cfg: Config
		defer config_destroy(&cfg)
		e := config_load(&cfg, "/")
		testing.expect_value(t, config_error_name(e), "Sys")
	}
}

@(test)
test_config_parse :: proc(t: ^testing.T) {
	cfg: Config
	mem.dynamic_arena_init(&cfg.arena)
	defer config_destroy(&cfg)
	config_defaults(&cfg)
	ok := config_apply(&cfg, `# vitals config
price_per_kwh = 0.55   # USD
baseline_watts = 25
style = "btop"
mem_graphs = "split"
[retention]
raw = "14d"
1m = 365
[cache]
ttl = "10m"
[api]
listen = ["100.64.0.1:7777", "127.0.0.1:7778"]
[hosts]
gpu-box = "100.64.0.1:7777"
nas = "nas.example:7777"
[plug]
type = "shelly"
url = "http://192.0.2.10"
`)
	testing.expect(t, ok)
	testing.expect_value(t, cfg.price_per_kwh.?, 0.55)
	testing.expect_value(t, cfg.baseline_watts, 25)
	testing.expect_value(t, cfg.mem_graphs, "split")
	testing.expect_value(t, cfg.cache_ttl, i64(600))
	testing.expect_value(t, cfg.tiers.raw.retention, i64(14 * 86400))
	testing.expect_value(t, cfg.tiers.m1.retention, i64(365 * 86400))
	testing.expect_value(t, len(cfg.listen), 2)
	testing.expect_value(t, cfg.listen[1], "127.0.0.1:7778")
	testing.expect_value(t, len(cfg.hosts), 2)
	testing.expect_value(t, cfg.hosts[1].name, "nas")
	testing.expect_value(t, cfg.plug.kind, "shelly")
}

// Expected strings are Zig 0.17 `{d:.N}` / `{d}` output.
@(test)
test_fmt_float_like_zig :: proc(t: ^testing.T) {
	Case :: struct {
		v:    f64,
		p:    int,
		want: string,
	}
	cases := [?]Case {
		{0.5, 0, "1"},
		{2.5, 0, "3"},
		{0.125, 2, "0.13"},
		{2.675, 2, "2.68"},
		{12.25, 1, "12.3"},
		{1.05, 1, "1.1"},
		{0.375, 1, "0.4"},
		{45.7, -1, "45.7"},
		{3, -1, "3"},
		{1e-5, -1, "0.00001"},
		{123456789, -1, "123456789"},
		{1e21, -1, "1000000000000000000000"},
		{-0.0, 1, "-0.0"},
		{0.3333333333333333, -1, "0.3333333333333333"},
		{9.96, 1, "10.0"},
		{0.04, 1, "0.0"},
		{999.95, 1, "1000.0"},
	}
	for c in cases {
		got := fmt_float(c.v, c.p)
		testing.expectf(t, got == c.want, "fmt_float(%v, %d) = %s, want %s", c.v, c.p, got, c.want)
	}
}

@(test)
test_parse_duration :: proc(t: ^testing.T) {
	v, ok := parse_duration("7d")
	testing.expect(t, ok && v == 7 * 86400)
	v, ok = parse_duration("90")
	testing.expect(t, ok && v == 90)
	v, ok = parse_duration("30m")
	testing.expect(t, ok && v == 1800)
	_, ok = parse_duration("x")
	testing.expect(t, !ok)
}

@(test)
test_agent_kind_cpu_name :: proc(t: ^testing.T) {
	k, ok := agent_kind("2.1.30")
	testing.expect(t, ok && k == 0)
	k, ok = agent_kind("node-MainThread")
	testing.expect(t, ok && k == 2)
	_, ok = agent_kind("bash")
	testing.expect(t, !ok)
	testing.expect_value(t, clean_cpu_name("AMD Ryzen 5 5600X 6-Core Processor"), "Ryzen 5 5600X 6-Core")
}

// Compare against a corpus of Zig output lines "{e}|{d}|{d:.0}|{d:.1}|{d:.2}|{d:.3}"
// (set VITALS_FMT_CORPUS to its path).
@(test)
test_fmt_float_corpus :: proc(t: ^testing.T) {
	path, ok := getenv("VITALS_FMT_CORPUS")
	if !ok do return
	data, err := read_file(path, 1 << 24)
	if err != .None do return
	defer delete(data)
	it := string(data)
	n := 0
	bad := 0
	for line in strings.split_lines_iterator(&it) {
		f := strings.split(line, "|", context.temp_allocator)
		if len(f) != 6 do continue
		v, okv := parse_float(f[0])
		if !okv do continue
		n += 1
		precs := [5]int{-1, 0, 1, 2, 3}
		for p, i in precs {
			got := fmt_float(v, p)
			if got != f[i + 1] {
				bad += 1
				if bad < 10 do testing.expectf(t, false, "%s p=%d: got %s want %s", f[0], p, got, f[i + 1])
			}
		}
	}
	testing.expectf(t, bad == 0, "%d mismatches in %d values", bad, n)
	testing.expect(t, n > 0)
}

// Without a daemon the TUI samples this machine (host 0) and says so; once
// the daemon's socket accepts again it drops the local sampler.
@(test)
tui_local_fallback_without_daemon :: proc(t: ^testing.T) {
	// the app outlives the test (as in run_tui): keep it off the leak tracker
	context.allocator = runtime.heap_allocator()
	cfg := new(Config)
	config_defaults(cfg)
	dir := tprintf("/tmp/vitals-odin-local-%d", posix.getpid())
	posix.mkdir(strings.clone_to_cstring(dir, context.temp_allocator), {.IRUSR, .IWUSR, .IXUSR})
	sock := tprintf("%s/sock", dir)
	app := new(App)
	app.cfg = cfg
	app.loaded = -1
	app.interval_s = 1
	app.wake = {-1, -1}
	app.dir = dir_new()
	dir_reset(app.dir, 0)
	app.tracks = tracks_new()
	jobs_init(&app.jobs)
	append(&app.hosts, Host{name = "local", addr = sock})
	app_connect_host(app)
	testing.expect(t, app.local != nil, "no local sampler without a daemon")
	testing.expect(t, strings.contains(app_status(app), "sampling locally"), app_status(app))
	_, loading := app_loading_msg(app)
	testing.expect(t, !loading, "panels say loading while sampling locally")
	src, _ := tinfo_get(&app.info, "source")
	testing.expect_value(t, src, "local")
	local_sample(app)
	testing.expect(t, app.have_data)
	testing.expect(t, dir_get(app.dir, "cpu") != nil || dir_has(app.dir, "cpu"), "no cpu series")
	// a daemon appears (a listener that never answers is enough to connect)
	fd := posix.socket(.UNIX, .STREAM)
	sa: posix.sockaddr_un
	sa.sun_family = .UNIX
	copy(sa.sun_path[:], sock)
	testing.expect(t, posix.bind(fd, (^posix.sockaddr)(&sa), size_of(sa)) == .OK)
	testing.expect(t, posix.listen(fd, 4) == .OK)
	app_connect_host(app)
	testing.expect(t, app.local == nil, "still sampling locally with a daemon")
	testing.expect(t, app.conn != nil)
	posix.close(fd)
	posix.unlink(strings.clone_to_cstring(sock, context.temp_allocator))
	posix.rmdir(strings.clone_to_cstring(dir, context.temp_allocator))
}

// ---------------------------------------------------------------- hardening (Zig 77bf9e6, 627a5cd)

@(private = "file")
test_daemon_client :: proc(d: ^Daemon) -> posix.FD {
	fds: [2]posix.FD
	posix.socketpair(.UNIX, .STREAM, {}, &fds)
	set_nonblock(fds[1])
	cl := new(Client)
	cl^ = Client{fd = fds[1], out = buf_make(), dir_gen = max(u32)}
	append(&d.server.clients, cl)
	return fds[0]
}

// Regression: `q` with start = min(i64), end = max(i64) wrapped `stop - start`
// and indexed the buckets out of bounds (hostile-client q-i64-full, O1).
@(test)
test_daemon_extreme_query_times :: proc(t: ^testing.T) {
	root := clone_str(test_dir("dq"))
	defer delete(root)
	defer rm_tree(root)
	cfg: Config
	config_defaults(&cfg)
	cfg.data_dir = root
	cfg.interval = 1
	cfg.tiers.raw.interval = 1
	cfg.jobs = false
	d := new(Daemon)
	defer free(d)
	testing.expect_value(t, daemon_init(d, &cfg), Daemon_Error.None)
	defer daemon_destroy(d)
	db_recover(&d.db, now())
	cfd := test_daemon_client(d)
	defer posix.close(cfd)
	Case :: struct {
		a, b: i64,
		step: u32,
	}
	cases := [?]Case{{min(i64), max(i64), 1}, {min(i64), max(i64), max(u32)}, {min(i64), min(i64) + 60, 1}, {max(i64) - 60, max(i64), 1}}
	for cs in cases {
		q := buf_make()
		defer buf_destroy(&q)
		encode_query(&q, cs.a, cs.b, cs.step, {"cpu"})
		posix.write(cfd, raw_data(q.list), uint(buf_len(&q)))
		read_client(d, d.server.clients[0])
		testing.expect(t, !d.server.clients[0].dead)
		got: [64]u8
		n := posix.read(cfd, &got[0], len(got))
		testing.expectf(t, n > 4 && string(got[4:n]) == "EBadRange", "%d %d %d: %v", cs.a, cs.b, cs.step, got[:max(n, 0)])
	}
	testing.expect_value(t, check_query(1_800_000_000, 1_800_003_600, 1, {"cpu", "mem.used"}), "")
	testing.expect_value(t, check_query(0, 200_001, 1, {"cpu"}), "BadRange")
	testing.expect_value(t, check_query(5, 5, 1, {"cpu"}), "BadRange")
	testing.expect_value(t, check_query(0, 200_000, 1, {"cpu"}), "")
	many: [80]string
	for &m in many do m = "x"
	testing.expect_value(t, check_query(0, 200_000, 1, many[:]), "TooLarge")
	testing.expect_value(t, check_query(0, 3600, 1, many[:]), "")
}

@(private = "file")
test_pair :: proc() -> (a, b: posix.FD) {
	fds: [2]posix.FD
	posix.socketpair(.UNIX, .STREAM, {}, &fds)
	return fds[0], fds[1]
}

// Regression (Z2): 64 idle connections locked every other client out.
@(test)
test_daemon_idle_clients_closed_and_evicted :: proc(t: ^testing.T) {
	s: Server
	defer server_destroy(&s)
	peers: [MAX_CLIENTS + 2]posix.FD
	defer for p in peers do posix.close(p)
	for i in 0 ..< MAX_CLIENTS {
		a, b := test_pair()
		peers[i] = b
		testing.expect(t, server_add_client(&s, a, true, 1000 + u64(i)))
	}
	// the TUI keeps its subscription however long it is quiet
	s.clients[0].subscribed = true
	sub_fd := s.clients[0].fd
	oldest_idle_fd := s.clients[1].fd
	{
		a, b := test_pair()
		peers[MAX_CLIENTS] = b
		testing.expect(t, server_add_client(&s, a, true, 5000))
	}
	testing.expect_value(t, len(s.clients), MAX_CLIENTS)
	have_sub := false
	for cl in s.clients {
		testing.expect(t, cl.fd != oldest_idle_fd)
		if cl.fd == sub_fd do have_sub = true
	}
	testing.expect(t, have_sub)
	// every slot subscribed: the newcomer is refused, nobody is evicted
	for cl in s.clients do cl.subscribed = true
	{
		a, b := test_pair()
		peers[MAX_CLIENTS + 1] = b
		testing.expect(t, !server_add_client(&s, a, true, 6000))
	}
	testing.expect_value(t, len(s.clients), MAX_CLIENTS)
	// idle sweep: only clients without a subscription
	for cl in s.clients do if cl.fd != sub_fd do cl.subscribed = false
	server_sweep_idle(&s, 5000 + IDLE_NS - 1)
	server_reap(&s)
	testing.expect_value(t, len(s.clients), 2)
	server_sweep_idle(&s, 5000 + IDLE_NS)
	server_reap(&s)
	testing.expect_value(t, len(s.clients), 1)
	testing.expect_value(t, s.clients[0].fd, sub_fd)
	server_sweep_idle(&s, max(u64))
	server_reap(&s)
	testing.expect_value(t, len(s.clients), 1)
}

// Regression (Z3): the buffered frame, header included, was compared to 1 MiB.
@(test)
test_daemon_request_of_1MiB_served :: proc(t: ^testing.T) {
	s: Server
	defer server_destroy(&s)
	for ln in ([2]u32{MAX_REQ, MAX_REQ + 1}) {
		a, b := test_pair()
		defer posix.close(b)
		set_nonblock(b)
		server_add_client(&s, a, false, 0)
		cl := s.clients[len(s.clients) - 1]
		frame := make([]u8, 4 + int(ln))
		defer delete(frame)
		put_u32(frame[0:4], ln)
		frame[4] = 'i'
		sent := 0
		got := false
		ty: u8
		payload: []u8
		size: int
		for !cl.dead && !got {
			if sent < len(frame) {
				rem := len(frame) - sent
				n := posix.write(b, &frame[sent], uint(rem))
				if n > 0 do sent += int(n)
			}
			read_input(cl)
			ty, payload, size, got = next_frame(cl)
		}
		if ln == MAX_REQ {
			testing.expect(t, !cl.dead)
			testing.expect_value(t, ty, u8('i'))
			testing.expect_value(t, len(payload), MAX_REQ - 1)
			consume(cl, size)
			testing.expect_value(t, len(cl.input), 0)
		} else {
			testing.expect(t, cl.dead)
		}
	}
}

// Regression (Z4, and O3 before it): an 8-16 MiB answer the socket could not
// take at once dropped the client; now requests wait until it drains.
@(test)
test_daemon_backpressure :: proc(t: ^testing.T) {
	s: Server
	defer server_destroy(&s)
	a, b := test_pair()
	defer posix.close(b)
	server_add_client(&s, a, false, 0)
	cl := s.clients[0]
	many := make([]string, 65535)
	defer delete(many)
	for &m in many do m = "x"
	testing.expect_value(t, check_query(0, 10, 1, many), "")
	answer_len := 11 << 20
	for _ in 0 ..< answer_len do append(&cl.out.list, 'R')
	testing.expect_value(t, posix.write(b, raw_data(string("\x01\x00\x00\x00i")), 5), 5)
	read_input(cl)
	flush_client(cl)
	testing.expect(t, !cl.dead)
	testing.expect(t, client_pending(cl) > MAX_OUT)
	_, _, _, ok := next_frame(cl)
	testing.expect(t, !ok)
	set_nonblock(b)
	buf: [65536]u8
	got := 0
	for got < answer_len {
		n := posix.read(b, &buf[0], len(buf))
		if n > 0 do got += int(n)
		flush_client(cl)
		testing.expect(t, !cl.dead)
		if cl.dead do return
	}
	read_input(cl)
	ty, _, _, ok2 := next_frame(cl)
	testing.expect(t, ok2 && ty == 'i')
	for _ in 0 ..< MAX_OUT_HARD + (4 << 20) do append(&cl.out.list, 'L')
	flush_client(cl)
	testing.expect(t, cl.dead)
}

// O3 still holds: pipelined big queries never read are answered only while
// the unread output is under the cap, so memory stays bounded.
@(test)
test_daemon_unread_output_capped :: proc(t: ^testing.T) {
	root := clone_str(test_dir("dcap"))
	defer delete(root)
	defer rm_tree(root)
	cfg: Config
	config_defaults(&cfg)
	cfg.data_dir = root
	cfg.interval = 1
	cfg.tiers.raw.interval = 1
	cfg.jobs = false
	d := new(Daemon)
	defer free(d)
	testing.expect_value(t, daemon_init(d, &cfg), Daemon_Error.None)
	defer daemon_destroy(d)
	db_recover(&d.db, now())
	cfd := test_daemon_client(d)
	defer posix.close(cfd)
	q := buf_make()
	defer buf_destroy(&q)
	ts := now()
	for _ in 0 ..< 20 do encode_query(&q, ts - 200_000, ts, 1, {"cpu"})
	posix.write(cfd, raw_data(q.list), uint(buf_len(&q)))
	read_client(d, d.server.clients[0])
	cl := d.server.clients[0]
	testing.expect(t, !cl.dead)
	testing.expectf(t, client_pending(cl) <= MAX_OUT + int(MAX_FRAME), "%d bytes buffered", client_pending(cl))
	testing.expect(t, len(cl.input) > 0)
}

@(test)
test_queries_survive_bad_chunks :: proc(t: ^testing.T) {
	root := clone_str(test_dir("badchunks"))
	defer delete(root)
	defer rm_tree(root)
	s: Scratch
	defer scratch_destroy(&s)
	tiers := tiers_default()
	hour: i64 = 1_796_594_400
	dir := clone_str(tier_dir(root, "raw"))
	defer delete(dir)
	mkdirp(dir)
	vals := make([]i64, 3600)
	defer delete(vals)
	for &v in vals do v = 50
	Ch :: struct {
		name_start, hdr_start: i64,
		scale:                 u32,
	}
	chunks := [?]Ch{{hour, hour, 10}, {hour + 3600, hour + 3600, 0}, {hour + 7200, hour + 7200, 10}, {hour + 10800, max(i64) - 100, 10}, {hour + 14400, min(i64) + 100, 10}}
	for ch in chunks {
		w := chunk_writer_init(&s, .Raw, ch.hdr_start, 1, 3600)
		defer chunk_writer_destroy(&w)
		cols := [1][]i64{vals}
		chunk_writer_add(&w, "x", ch.scale, cols[:])
		write_atomic(dir, chunk_name(ch.name_start), chunk_writer_finish(&w))
	}
	write_atomic(dir, chunk_name(max(i64) - 5), transmute([]u8)string("junk"))
	for step in ([?]u32{1, 2, 3600}) {
		res := new_result({"x"}, hour, hour + 5 * 3600, step, "raw")
		defer result_destroy(&res)
		query_files(root, tiers.raw, &res)
		x := result_find(&res, "x")
		testing.expect_value(t, x.scale, u32(10))
		testing.expect_value(t, x.aggs[0].min, i64(50))
		testing.expect(t, x.aggs[(3600 + 5) / int(step)].n > 0)
	}
	testing.expect_value(t, apply_retention(root, tiers.raw, hour), 0)
	r1 := new_result({"x"}, max(i64) - 10, min(i64), 1, "raw")
	defer result_destroy(&r1)
	testing.expect_value(t, r1.nb, 0)
	r2 := new_result({"x"}, max(i64) - 10, max(i64), max(u32), "raw")
	defer result_destroy(&r2)
	testing.expect_value(t, r2.nb, 1)
	r3 := new_result({"x"}, min(i64) + 10, min(i64) + 20, 1, "raw")
	defer result_destroy(&r3)
	v32 := [3]i32{1, 2, 3}
	result_add_raw_i32(&r3, 0, max(i64) - 5, 1, v32[:], 1)
	testing.expect_value(t, r3.series[0].aggs[0].n, i64(0))
	testing.expect(t, sane_time(0) && !sane_time(SANE_TIME) && !sane_time(min(i64)))
	_, ok := parse_duration("999999999999999999y")
	testing.expect(t, !ok)
	testing.expect_value(t, utf8_prefix("a\u00e9", 2), "a")
	testing.expect_value(t, utf8_prefix("\u20ac", 2), "")
}

// Regression: a CRC-valid WAL header with an absurd start overflowed slot times.
@(test)
test_wal_absurd_header_start :: proc(t: ^testing.T) {
	now_t: i64 = 1_796_594_400 + 5
	for start in ([?]i64{max(i64) - 100, min(i64) + 7, 1_796_594_400}) {
		root := clone_str(test_dir("walstart"))
		defer delete(root)
		defer rm_tree(root)
		w := buf_make()
		defer buf_destroy(&w)
		rec :: proc(w: ^Buf, p: []u8) {
			buf_u32(w, u32(len(p)))
			buf_u32(w, crc32(p))
			buf_bytes(w, p)
		}
		p := buf_make()
		defer buf_destroy(&p)
		buf_byte(&p, 'H')
		buf_i64(&p, start)
		buf_u32(&p, 1)
		rec(&w, buf_items(&p))
		buf_clear(&p)
		buf_byte(&p, 'D')
		buf_varint(&p, 0)
		buf_varint(&p, 0)
		buf_str(&p, "x")
		rec(&w, buf_items(&p))
		buf_clear(&p)
		buf_byte(&p, 'S')
		buf_varint(&p, 3599)
		buf_varint(&p, 1)
		buf_varint(&p, 5)
		rec(&w, buf_items(&p))
		write_atomic(root, "wal", buf_items(&w))
		reg: Registry
		defer reg_destroy(&reg)
		db, _ := db_init(root, tiers_default(), &reg)
		defer db_destroy(&db)
		db.quiet = true
		testing.expect_value(t, db_recover(&db, now_t), Error.None)
		testing.expect_value(t, db.open_start, tier_chunk_start(db.tiers.raw, now_t))
	}
}

// Regressions (hostile-daemon `extremes`): a 4-byte `n.tx` / `n.rx` sliced
// past its end (O2, every view died), as did `d.u`, `fs.size` and `n.rxtot`;
// `boot=-1e300`, negative job sparks and huge job times must draw too.
@(test)
test_tui_hostile_names_and_info :: proc(t: ^testing.T) {
	context.allocator = runtime.heap_allocator()
	cfg := new(Config)
	config_defaults(cfg)
	app := new(App)
	app.cfg = cfg
	app.loaded = -1
	app.interval_s = 1
	app.wake = {-1, -1}
	app.dir = dir_new()
	app.tracks = tracks_new()
	jobs_init(&app.jobs)
	append(&app.hosts, Host{name = "local", addr = "/nonexistent"})
	names := [?]string{"cpu", "mem.total", "mem.used", "n.rx", "n.tx", "d.u", "fs.size", "n.rxtot", "fs..size", "d..u", "n.eth0.rx", "n.eth0.tx", "batt", "ac"}
	dir_reset(app.dir, len(names))
	for n, i in names do dir_set(app.dir, i, n, 1)
	for &v in app.dir.vals do v = 50
	tracks_sync(app.tracks, app.dir.names)
	tinfo_set(&app.info, "host=x\nos=linux\ncpu=C\nboot=-1e300\ngpu.=x\nif.=ether\nif.n=ether\nif.eth0=ether\n")
	app.have_data = true
	jobs_on_jobs(&app.jobs, transmute([]u8)string(`{"live":[{"label":"a","wall":1e300,"res_cores":2,"spark":[-1,-1e30,1e30,3],"now":{"cpu":1}}],"done":[{"label":"b","end":1e300,"wall":-1e300},{"label":"c","end":-1e300,"wall":1e999}]}`))
	sizes := [?][2]int{{160, 50}, {80, 24}, {40, 12}}
	for style in ([?]Tui_Style{.Btop, .Classic}) {
		app.style = style
		for jobs in ([?]bool{false, true}) {
			app.show_jobs = jobs
			for sz in sizes {
				scr_resize(&app.scr, sz[0], sz[1])
				app_draw(app)
			}
		}
	}
	// the fleet view reads the same names per host
	f := fleet_new(app.hosts[:])
	h := &f.hosts[0]
	h.dir = app.dir
	tinfo_set(&h.info, "host=x\nif.=ether\nboot=-1e300\n")
	h.have = true
	h.state = .Live
	for sz in sizes {
		scr_resize(&app.scr, sz[0], sz[1])
		fleet_draw(f, &app.scr, "", nil)
	}
}

// Regression (Z8): `vitals --data D daemon` started the TUI (the command was
// argv[1] only).
@(test)
test_command_after_options :: proc(t: ^testing.T) {
	buf: [8]string
	p, bad := split_args({"--data", "D", "daemon"}, buf[:])
	testing.expect(t, bad < 0 && len(p) == 1 && p[0] == "daemon")
	p, bad = split_args({"--config=X", "status"}, buf[:])
	testing.expect(t, len(p) == 1 && p[0] == "status")
	p, bad = split_args({"import-host-telemetry", "--data", "D", "DIR"}, buf[:])
	testing.expect(t, len(p) == 2 && p[1] == "DIR")
	p, bad = split_args({"--data", "D", "import-host-telemetry", "DIR"}, buf[:])
	testing.expect(t, len(p) == 2 && p[0] == "import-host-telemetry" && p[1] == "DIR")
	p, bad = split_args({"--dump", "80x24", "--host", "h"}, buf[:])
	testing.expect_value(t, len(p), 0)
	p, bad = split_args({"status", "--nope"}, buf[:])
	testing.expect_value(t, bad, 1)
}

// Regression: an array or scalar J reply was read as no jobs (Zig panicked).
@(test)
test_jobs_reply_not_an_object_is_corrupt :: proc(t: ^testing.T) {
	arena: vmem.Arena
	testing.expect(t, vmem.arena_init_growing(&arena) == nil)
	defer vmem.arena_destroy(&arena)
	a := vmem.arena_allocator(&arena)
	for text in ([?]string{"[1,2]", "3", "\"x\"", "null", "{", ""}) {
		_, e := job_rows(a, text, nil)
		testing.expectf(t, e == .Corrupt, "%q: %v", text, e)
	}
	rows, e := job_rows(a, `{"live":[],"done":[{"lease":"L1","label":"b","wall":10,"e_wh":2},3,[]]}`, nil)
	testing.expect_value(t, e, Report_Error.None)
	testing.expect_value(t, len(rows), 1)
	if len(rows) == 1 do testing.expect_value(t, rows[0].key, "b")
	_, e = job_rows(a, `{"live":5,"done":{}}`, "label")
	testing.expect_value(t, e, Report_Error.None)
}

// Regression: export --since 999999999999d without a daemon allocated
// ~22 GB (2.7e9 one-year buckets per column).
@(test)
test_file_mode_query_refuses_huge_since :: proc(t: ^testing.T) {
	root := clone_str(test_dir("report"))
	defer delete(root)
	defer rm_tree(root)
	cfg: Config
	config_defaults(&cfg)
	cfg.data_dir = root
	src: Source
	src.cfg = &cfg
	arena: vmem.Arena
	testing.expect(t, vmem.arena_init_growing(&arena) == nil)
	defer vmem.arena_destroy(&arena)
	a := vmem.arena_allocator(&arena)
	n := now()
	start_raw := n - 999999999999 * 86400
	step := pick_step(1, n - start_raw, 200_000)
	_, e := source_query(&src, a, {"cpu"}, start_raw - start_raw %% i64(step), n, step)
	testing.expect_value(t, e, Report_Error.Bad_Range)
	f, e2 := source_query(&src, a, {"cpu"}, n - 3600, n, 60)
	testing.expect_value(t, e2, Report_Error.None)
	testing.expect_value(t, f.nb, u32(60))
}
