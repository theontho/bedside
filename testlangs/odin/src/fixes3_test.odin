// The Zig fix-up round 3 (parity/REPORT.md, "Fixes on branch zig-fixes3"),
// copied: the Zig twin's tests.
package vitals

import "core:math"
import "core:sys/posix"
import "core:strings"
import "core:testing"
import vmem "core:mem/virtual"

@(test)
test_scan_period_and_power_mean :: proc(t: ^testing.T) {
	S :: PROCS_PERIOD_SMALL
	L :: PROCS_PERIOD_LARGE
	testing.expect_value(t, procs_next_period(S, 0), S)
	testing.expect_value(t, procs_next_period(S, 1100), S)
	testing.expect_value(t, procs_next_period(S, 1101), L)
	testing.expect_value(t, procs_next_period(L, 1101), L)
	testing.expect_value(t, procs_next_period(L, 1000), L) // between: no flapping
	testing.expect_value(t, procs_next_period(L, 900), L)
	testing.expect_value(t, procs_next_period(L, 899), S)
	testing.expect_value(t, procs_next_period(S, 1000), S)
	m: Power_Mean
	testing.expect(t, power_mean_take(&m, 7) == 7)
	testing.expect(t, power_mean_take(&m, nil) == nil)
	power_mean_add(&m, 10)
	power_mean_add(&m, nil)
	power_mean_add(&m, math.nan_f64())
	power_mean_add(&m, 20)
	testing.expect(t, power_mean_take(&m, 99) == 15)
	testing.expect(t, power_mean_take(&m, 99) == 99) // cleared
}

when IS_LINUX {
	// written in place (same inode): the scanner keeps stat files open
	@(private = "file")
	fake_write :: proc(dir, name, text: string) {
		mkdirp(dir)
		fd, err := open_flags(tprintf("%s/%s", dir, name), {.WRONLY, .CREAT, .TRUNC}, {.IRUSR, .IWUSR})
		if err != .None do return
		defer posix.close(fd)
		write_all(fd, transmute([]u8)text)
	}

	@(private = "file")
	fake_proc :: proc(root: string, pid: int, ticks, start, rd: u64) {
		dir := tprintf("%s/%d", root, pid)
		fake_write(dir, "stat", tprintf("%d (x y) S 1 1 1 0 -1 0 0 0 0 0 %d 0 0 0 20 0 1 0 %d 100 25 0\n", pid, ticks, start))
		fake_write(dir, "io", tprintf("rchar: 1\nread_bytes: %d\nwrite_bytes: 0\n", rd))
	}

	@(private = "file")
	fake_stat_only :: proc(root: string, pid: int) {
		fake_write(tprintf("%s/%d", root, pid), "stat", tprintf("%d (idle) S 1 1 1 0 -1 0 0 0 0 0 5 0 0 0 20 0 1 0 %d 100 25 0\n", pid, pid))
	}

	@(private = "file")
	find_proc :: proc(s: ^Proc_Scanner, pid: i32) -> (Proc_Info, bool) {
		for p in s.list do if p.pid == pid do return p, true
		return {}, false
	}

	@(test)
	test_linux_fake_proc_period_follows_count_rates_over_elapsed_time :: proc(t: ^testing.T) {
		root := clone_str(test_dir("fakeproc-period"))
		defer delete(root)
		defer rm_tree(root)
		fake_proc(root, 100, 1000, 77, 0)
		fake_proc(root, 200, 500, 88, 0)
		// 1,148 idle processes: 1,150 in all
		for i in 0 ..< 1148 do fake_stat_only(root, 1000 + i)
		free_all(context.temp_allocator)
		croot := strings.clone_to_cstring(root)
		defer delete(croot)
		s: Proc_Scanner
		procs_init_at(&s, croot)
		defer procs_destroy(&s)
		ms :: u64(1_000_000)
		testing.expect_value(t, s.period_ns, PROCS_PERIOD_SMALL)
		procs_scan(&s, 1000 * ms, 10)
		testing.expect_value(t, len(s.list), 1150)
		// above 1,100: 4 s, but the scan after a first reading comes at 2 s
		testing.expect_value(t, s.period_ns, PROCS_PERIOD_LARGE)
		testing.expect_value(t, procs_period_now(&s), PROCS_PERIOD_SMALL)
		testing.expect(t, !procs_due(&s, 2900 * ms, 0) && procs_due(&s, 3000 * ms, 0))
		procs_scan(&s, 3000 * ms, 10)
		testing.expect_value(t, procs_period_now(&s), PROCS_PERIOD_LARGE)
		testing.expect(t, !procs_due(&s, 6900 * ms, 0) && procs_due(&s, 6900 * ms, 100 * ms) && procs_due(&s, 7000 * ms, 0))
		{
			b := buf_make()
			defer buf_destroy(&b)
			procs_write(&s, &b, {key = .Cpu, n = 1, args = false})
			hdr: Procs_Header
			rows: [1]Proc_Row
			procs_parse(string(buf_items(&b)), &hdr, rows[:])
			testing.expect_value(t, hdr.interval, 4)
			testing.expect_value(t, hdr.procs, 1150)
		}
		// 100 runs 200 ticks and reads 8192 bytes in 4 s; 200 runs 200 ticks
		// too; package power over the window is 12 W: rates are per second of
		// the 4 s, not of 2 s
		fake_proc(root, 100, 1200, 77, 8192)
		fake_proc(root, 200, 700, 88, 0)
		procs_scan(&s, 7000 * ms, 12)
		testing.expect(t, abs(s.window_s - 4) < 1e-9)
		p, ok := find_proc(&s, 100)
		testing.expect(t, ok)
		cpu, _ := p.cpu.?
		testing.expect(t, abs(cpu - 50) < 0.001)
		rd, _ := p.rd.?
		testing.expect_value(t, rd, 2048)
		w, _ := p.watts.?
		testing.expect(t, abs(w - 6) < 0.001) // half the ticks
		p2, _ := find_proc(&s, 200)
		w2, _ := p2.watts.?
		testing.expect(t, abs(w2 - 6) < 0.001)
		p3, _ := find_proc(&s, 1000)
		c3, has3 := p3.cpu.?
		testing.expect(t, has3 && c3 == 0)
		// down to 950 (between the thresholds): stays at 4 s
		for i in 948 ..< 1148 do rm_tree(tprintf("%s/%d", root, 1000 + i))
		procs_scan(&s, 11000 * ms, 10)
		testing.expect_value(t, len(s.list), 950)
		testing.expect_value(t, s.period_ns, PROCS_PERIOD_LARGE)
		// below 900: back to 2 s
		for i in 848 ..< 948 do rm_tree(tprintf("%s/%d", root, 1000 + i))
		procs_scan(&s, 15000 * ms, 10)
		testing.expect_value(t, len(s.list), 850)
		testing.expect_value(t, s.period_ns, PROCS_PERIOD_SMALL)
		// up to 1,050 (between): stays at 2 s
		for i in 848 ..< 1048 do fake_stat_only(root, 1000 + i)
		procs_scan(&s, 17000 * ms, 10)
		testing.expect_value(t, len(s.list), 1050)
		testing.expect_value(t, s.period_ns, PROCS_PERIOD_SMALL)
		// a pause keeps the period (it follows the host) but needs a new window
		procs_reset(&s)
		testing.expect(t, procs_due(&s, 17001 * ms, 0))
		testing.expect_value(t, procs_period_now(&s), PROCS_PERIOD_SMALL)
		free_all(context.temp_allocator)
	}
}

@(private = "file")
unhex3 :: proc(h: string) -> []u8 {
	out := make([]u8, len(h) / 2, context.temp_allocator)
	for i in 0 ..< len(out) {
		hv :: proc(c: u8) -> u8 {return c <= '9' ? c - '0' : c - 'a' + 10}
		out[i] = hv(h[2 * i]) << 4 | hv(h[2 * i + 1])
	}
	return out
}

@(test)
test_xz_lzma_chunk_range_coder_must_end_at_code_0 :: proc(t: ^testing.T) {
	// the Zig twin's regression: std's LZMA decoder accepted a chunk whose
	// last bytes were damaged when the decoded bytes came out the same (the
	// block check then matches too); liblzma, xz and Python reject it, and
	// so does core:compress/lzma (it checks code == 0 at each chunk's end),
	// so xz_text names it ReadFailed as Zig does
	arena: vmem.Arena
	_ = vmem.arena_init_growing(&arena)
	defer vmem.arena_destroy(&arena)
	a := vmem.arena_allocator(&arena)
	context.allocator = a
	text := "#ht1 host=t\n#cols t,cpu/10\n#rows 4\n1796600000,1\n1,2\n1,2\n1,2\n"
	// python lzma.compress(text, check=CHECK_CRC32, preset=0): one LZMA
	// chunk, its data at bytes 30..85
	good := unhex3("fd377a585a0000016922de36020021010c0000008f98419ce0003b00365d00119a0a8310454aa1c6894a9ec32ca1cf9deaf00d6fde5965c17fa6277bb7a101c430f4502c8490f15652b9a918490d41e0041d682000000000f115ef7e00014e3c27ab13619042990d010000000001595a")
	out, e := xz_text(a, good)
	testing.expect_value(t, e, "")
	testing.expect_value(t, string(out), text)
	// the last data byte 0x00 -> 0x01: same text, but code != 0 at the end
	bad := make([]u8, len(good), a)
	copy(bad, good)
	bad[84] ~= 0x01
	_, eb := xz_text(a, bad)
	testing.expect_value(t, eb, "ReadFailed")
	// python rejects every one of the 440 single-bit flips of the LZMA data;
	// so does xz_text (Zig's std accepted 20 of them with the right text)
	y := make([]u8, len(good), a)
	for i in 30 ..< 85 {
		for bit in 0 ..< 8 {
			copy(y, good)
			y[i] ~= u8(1) << uint(bit)
			_, ey := xz_text(a, y)
			testing.expectf(t, ey != "", "flip %d.%d decoded", i, bit)
		}
	}
	free_all(context.temp_allocator)
}
