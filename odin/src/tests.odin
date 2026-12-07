// Unit tests (`odin test src`). Ported from the Zig tests, plus WAL records
// with valid CRCs and wild deltas, and float formatting against Zig output.
package vitals

import "base:runtime"
import "core:math/rand"
import "core:mem"
import "core:sys/posix"
import "core:strings"
import "core:testing"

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

@(private = "file")
test_dir :: proc(tag: string) -> string {
	base, ok := getenv("TMPDIR")
	if !ok do base = "/tmp"
	for len(base) > 1 && base[len(base) - 1] == '/' do base = base[:len(base) - 1]
	p := tprintf("%s/vitals-odin-test-%s-%d-%d", base, tag, posix.getpid(), mono_ns())
	mkdirp(p)
	return p
}

@(private = "file")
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
