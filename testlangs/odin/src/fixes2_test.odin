// The Zig fix-up round 2 (parity/REPORT.md, "Fixes on branch zig-fixes2"),
// copied: the Zig twin's tests.
package vitals

import "base:runtime"
import "core:strings"
import "core:sys/posix"
import "core:testing"
import vmem "core:mem/virtual"

@(test)
test_fmt_cut :: proc(t: ^testing.T) {
	b: [10]u8
	testing.expect_value(t, fmt_cut(b[:], "abc 12"), "abc 12")
	testing.expect_value(t, fmt_cut(b[:], "0123456789"), "0123456789") // exactly full
	testing.expect_value(t, fmt_cut(b[:], "0123456789a"), "0123456…")
	// never inside a character: "é" (2 bytes) would straddle byte 7
	testing.expect_value(t, fmt_cut(b[:], "abcdefééé"), "abcdef…")
	testing.expect_value(t, fmt_cut(b[:], "€€€€"), "€€…")
	s: [2]u8
	testing.expect_value(t, fmt_cut(s[:], "abc"), "a")
}

@(test)
test_status_message_cut_with_ellipsis :: proc(t: ^testing.T) {
	// regression: the status was copied into 160 bytes, cut anywhere (Zig
	// emptied it past 128 bytes, Z6/RC2)
	app := new(App, runtime.heap_allocator())
	addr := tprintf("/private/var/folders/xy/%s/T/vitals-parity/host-unknown/vitals.sock", strings.repeat("d", 120, context.temp_allocator))
	app_set_status(app, "cannot connect to %s (%s); retrying in %ds (r now)", "nope", addr, 1)
	msg := app_status(app)
	testing.expect(t, strings.has_prefix(msg, "cannot connect to nope (/private"))
	testing.expect(t, strings.has_suffix(msg, "retrying in 1s (r now)")) // 191 bytes: fits
	app_set_status(app, "cannot connect to %s", strings.repeat("€", 300, context.temp_allocator))
	m2 := app_status(app)
	testing.expect(t, len(m2) <= STATUS_MAX && len(m2) > STATUS_MAX - 6)
	testing.expect(t, strings.has_suffix(m2, "€…"))
	free(app, runtime.heap_allocator())
	free_all(context.temp_allocator)
}

@(test)
test_fleet_top_name_cut_to_32_bytes :: proc(t: ^testing.T) {
	context.allocator = runtime.heap_allocator()
	hosts := []Host{{name = "local", addr = "/x"}}
	f := fleet_new(hosts)
	h := &f.hosts[0]
	r :: proc(s: string, n: int) -> string {return strings.repeat(s, n, context.temp_allocator)}
	cases := [][2]string {
		{r("Ä", 20), r("Ä", 16)}, // 2-byte: 32 bytes exactly
		{r("€", 20), r("€", 10)}, // 3-byte: 30, not 33
		{r("\U0001f600", 9), r("\U0001f600", 8)}, // 4-byte: 32
		{r("a", 40), r("a", 32)},
		{tprintf("%sÄ", r("x", 31)), r("x", 31)}, // a character straddling byte 32
		{"short Ä", "short Ä"},
	}
	for cs in cases {
		p := tprintf("sort=cpu\n\n1\troot\t50\t\t\t\t\t\t\t%s\t\n", cs[0])
		on_top(h, transmute([]u8)p)
		testing.expect_value(t, string(h.top_name[:h.top_len]), cs[1])
	}
	free_all(context.temp_allocator)
}

@(test)
test_fleet_duplicates_independent_of_arrival_order :: proc(t: ^testing.T) {
	// regression (RC3): the later entry's info arriving first left both
	// shown; a hidden host also drops its reconnect
	context.allocator = runtime.heap_allocator()
	hosts := []Host{{name = "local", addr = "/x"}, {name = "mac", addr = "/y"}, {name = "other", addr = "/z"}}
	names := [3]string{"host=MacBookPro\n", "host=MacBookPro\n", "host=gpu-box\n"}
	for order in ([][3]int{{0, 1, 2}, {1, 0, 2}, {2, 1, 0}, {1, 2, 0}}) {
		f := fleet_new(hosts)
		peers: [3]posix.FD
		for &h, i in f.hosts {
			fds: [2]posix.FD
			testing.expect(t, posix.socketpair(.UNIX, .STREAM, {}, &fds) == .OK)
			established(&h, fds[0])
			peers[i] = fds[1]
		}
		f.hosts[1].reconnect_at_ns = 1
		for i in order {
			tinfo_set(&f.hosts[i].info, names[i])
			mark_dups(f)
		}
		testing.expect(t, !f.hosts[0].dup && f.hosts[1].dup && !f.hosts[2].dup)
		testing.expect(t, f.hosts[1].conn == nil && f.hosts[1].reconnect_at_ns == 0)
		testing.expect(t, f.hosts[0].conn != nil && f.hosts[2].conn != nil)
		fleet_close(f)
		for p in peers do posix.close(p)
	}
	free_all(context.temp_allocator)
}

@(test)
test_leaving_btop_stops_process_and_sensor_requests :: proc(t: ^testing.T) {
	context.allocator = runtime.heap_allocator()
	sync_tui_lock()
	defer sync_tui_unlock()
	app := fake_app_for_tests(false)
	fake_panels_for_tests(app)
	scr_resize(&app.scr, 200, 55)
	app_draw(app)
	testing.expect(t, app.pv.want_procs && app.pv.want_sensors)
	app.style = .Classic
	app_draw(app)
	testing.expect(t, !app.pv.want_procs && !app.pv.want_sensors)
	// the sort keys do nothing in the classic view
	key := app.pv.key
	on_keys(app, transmute([]u8)string("m"))
	testing.expect_value(t, app.pv.key, key)
	app.style = .Btop
	app_draw(app)
	testing.expect(t, app.pv.want_procs)
	app.show_jobs = true
	app_draw(app)
	testing.expect(t, !app.pv.want_procs && !app.pv.want_sensors)
	app.show_jobs = false
	// `o` hides the boxes
	app.panels_flip = true
	app_draw(app)
	testing.expect(t, !app.pv.want_procs && !app.pv.want_sensors)
	app.panels_flip = false
	app_draw(app)
	testing.expect(t, app.pv.want_procs)
	// too small to draw anything
	scr_resize(&app.scr, 10, 1)
	app_draw(app)
	testing.expect(t, !app.pv.want_procs && !app.pv.want_sensors)
	free_all(context.temp_allocator)
}

@(test)
test_process_header_below_35_columns_lines_up :: proc(t: ^testing.T) {
	// regression (Zig, copied here): without the pid column the header drew
	// its titles from x = 0 and then wrote "Program" over them
	context.allocator = runtime.heap_allocator()
	sync_tui_lock()
	defer sync_tui_unlock()
	app := fake_app_for_tests(false)
	fake_panels_for_tests(app)
	for w in ([]int{22, 28, 30, 34, 36, 40, 60}) {
		scr_resize(&app.scr, w, 12)
		scr_clear(&app.scr)
		proc_box(app, Rect{x = 0, y = 0, w = w, h = 12})
		row :: proc(s: ^Screen, y: int) -> string {
			b := strings.builder_make(context.temp_allocator)
			for c in s.back[y * s.w:][:s.w] do strings.write_byte(&b, c.ch < 128 ? u8(c.ch) : '?')
			return strings.to_string(b)
		}
		head, first := row(&app.scr, 1), row(&app.scr, 2)
		// the fake first row: cpu 99.5, name sshd-session
		hc := strings.index(head, "Cpu%")
		testing.expectf(t, hc >= 0 && hc == strings.index(first, "99.5"), "width %d: %q / %q", w, head, first)
		hp := strings.index(head, "Program")
		testing.expectf(t, hp >= 0 && hp == strings.index(first, "sshd-session"), "width %d: %q / %q", w, head, first)
	}
	free_all(context.temp_allocator)
}

@(private = "file")
unhex :: proc(h: string) -> []u8 {
	out := make([]u8, len(h) / 2, context.temp_allocator)
	for i in 0 ..< len(out) {
		hv :: proc(c: u8) -> u8 {return c <= '9' ? c - '0' : c - 'a' + 10}
		out[i] = hv(h[2 * i]) << 4 | hv(h[2 * i + 1])
	}
	return out
}

@(test)
test_xz_checks_index_footer_and_every_cut :: proc(t: ^testing.T) {
	// regression: core:compress/xz read every stream after the first, took
	// filters other than LZMA2 and named errors its own way; Zig's xzText
	// reads the first stream only and names errors as std
	arena: vmem.Arena
	_ = vmem.arena_init_growing(&arena)
	defer vmem.arena_destroy(&arena)
	a := vmem.arena_allocator(&arena)
	context.allocator = a
	text := "#ht1 host=t\n#cols t,cpu/10\n#rows 2\n1796600000,1\n1,2\n"
	// python lzma (preset 0: one stored LZMA2 chunk, so a flipped data byte
	// still decodes) and `xz -0 --block-size=20` (three blocks with sizes)
	crc32 := unhex("fd377a585a0000016922de36020021010c0000008f98419c0100332368743120686f73743d740a23636f6c7320742c6370752f31300a23726f777320320a313739363630303030302c310a312c320a00c5ce86fe00014834938492399042990d010000000001595a")
	crc64 := unhex("fd377a585a000004e6d6b446020021010c0000008f98419c0100332368743120686f73743d740a23636f6c7320742c6370752f31300a23726f777320320a313739363630303030302c310a312c320a0024ee4bd575fd57cf00014c349741fe5d1fb6f37d010000000004595a")
	sha := unhex("fd377a585a00000ae1fb0ca1020021010c0000008f98419c0100332368743120686f73743d740a23636f6c7320742c6370752f31300a23726f777320320a313739363630303030302c310a312c320a00e3255f241603f5ab22c31c19e6df8378469f924aa5d522ca8636ab701fd3238e000164343defa300189b4b9a01000000000a595a")
	none := unhex("fd377a585a000000ff12d941020021010c0000008f98419c0100332368743120686f73743d740a23636f6c7320742c6370752f31300a23726f777320320a313739363630303030302c310a312c320a00000144349fcb279506729e7a010000000000595a")
	multi := unhex("fd377a585a0000016922de3602c0181421010c004b1b06240100132368743120686f73743d740a23636f6c7320742c009265731d02c0181421010c004b1b06240100136370752f31300a23726f777320320a3137393636001d99075002c0100c21010c006545c59801000b30303030302c310a312c320a008ea8777d000328142814200c1997cec83e300d8b020000000001595a")
	all := [][]u8{crc32, crc64, sha, none, multi}
	for x in all {
		out, e := xz_text(a, x)
		testing.expect_value(t, e, "")
		testing.expect_value(t, string(out), text)
		// bytes after the footer are ignored, a second stream included
		tail := make([dynamic]u8, a)
		append(&tail, ..x)
		append(&tail, ..transmute([]u8)string("\x00\x00\x00\x00junk"))
		out2, e2 := xz_text(a, tail[:])
		testing.expect(t, e2 == "" && string(out2) == text)
		twice := make([dynamic]u8, a)
		append(&twice, ..x)
		append(&twice, ..x)
		out3, e3 := xz_text(a, twice[:])
		testing.expect(t, e3 == "" && string(out3) == text)
		// every cut is an error
		for n in 0 ..< len(x) {
			_, ec := xz_text(a, x[:n])
			testing.expectf(t, ec != "", "cut at %d of %d decoded", n, len(x))
		}
	}
	// the single-block CRC32 archive cut in its check field
	_, ecut := xz_text(a, crc32[:12 + 12 + 3 + 52 + 1 + 2])
	testing.expect_value(t, ecut, "ReadFailed")
	// a data byte changed ("1,2" -> "1,3"): the check rejects it
	for x in ([][]u8{crc32, crc64, sha, multi}) {
		bad := make([]u8, len(x), a)
		copy(bad, x)
		at := strings.last_index(string(bad), "1,2\n")
		bad[at + 2] = '3'
		_, eb := xz_text(a, bad)
		testing.expect_value(t, eb, "ReadFailed")
	}
	for x, xi in all {
		for i in 12 ..< len(x) {
			// a flipped bit anywhere after the stream header is caught (a block
			// with check none relies on the index's sizes and CRC)
			bad := make([]u8, len(x), a)
			copy(bad, x)
			bad[i] ~= 0x10
			got, ef := xz_text(a, bad)
			if ef == "" && string(got) != text && xi != 3 do testing.expectf(t, false, "flip at %d decoded wrong text", i)
		}
	}
	// the stream header keeps Zig's error names
	_, en := xz_text(a, transmute([]u8)string("not xz at all"))
	testing.expect_value(t, en, "NotXzStream")
	_, ee := xz_text(a, crc32[:8])
	testing.expect_value(t, ee, "EndOfStream")
	hb := make([]u8, len(crc32), a)
	copy(hb, crc32)
	hb[7] = 4
	_, ew := xz_text(a, hb)
	testing.expect_value(t, ew, "WrongChecksum")
}

@(test)
test_integers_and_errors_read_as_zig :: proc(t: ^testing.T) {
	e :: proc(s: string) -> string {
		v, err := zig_int(s, min(i64), max(i64))
		return err != "" ? err : tprintf("%d", v)
	}
	testing.expect_value(t, e("12"), "12")
	testing.expect_value(t, e("+1_000"), "1000")
	testing.expect_value(t, e("-9223372036854775808"), "-9223372036854775808")
	testing.expect_value(t, e("9223372036854775808"), "Overflow")
	testing.expect_value(t, e("99999999999999999999x"), "Overflow")
	testing.expect_value(t, e("1x"), "InvalidCharacter")
	testing.expect_value(t, e("_1"), "InvalidCharacter")
	testing.expect_value(t, e(""), "InvalidCharacter")
	testing.expect_value(t, e("-"), "InvalidCharacter")
	arena: vmem.Arena
	_ = vmem.arena_init_growing(&arena)
	defer vmem.arena_destroy(&arena)
	a := vmem.arena_allocator(&arena)
	pe :: proc(a: runtime.Allocator, s: string) -> string {
		_, err := parse_table(a, s, true)
		return err
	}
	testing.expect_value(t, pe(a, "#cols t,x\n#rows 1\n1\n1x\n"), "InvalidCharacter")
	testing.expect_value(t, pe(a, "#cols t,x\n#rows 1a\n"), "InvalidCharacter")
	testing.expect_value(t, pe(a, "#cols t,x\n#rows -1\n"), "Overflow")
	testing.expect_value(t, pe(a, "#cols t,x\nrows 1\n"), "Corrupt")
	free_all(context.temp_allocator)
}

@(test)
test_csv_rows_memory_linear :: proc(t: ^testing.T) {
	arena: vmem.Arena
	_ = vmem.arena_init_growing(&arena)
	defer vmem.arena_destroy(&arena)
	a := vmem.arena_allocator(&arena)
	for rows in ([]int{500, 1000, 2000}) {
		b := strings.builder_make(a)
		strings.write_string(&b, "#ht1 host=t\n#cols t,cpu/10,load1/100,mused,mfree,t.cpu/10\n")
		for i in 0 ..< rows do strings.write_string(&b, tprintf("%d,%d,%d,%d,%d,%d\n", 1796600000 + i, i % 1000, i % 300, i, i * 2, 400 + i % 90))
		tb, err := parse_table(a, strings.to_string(b), false)
		testing.expect_value(t, err, "")
		sg := &tb.segments[0]
		testing.expect_value(t, len(sg.cols[0]), rows)
		testing.expect_value(t, sg.cols[0][rows - 1], i64(1796600000 + rows - 1))
		testing.expect_value(t, sg.cols[3][rows - 1], i64(rows - 1))
		capacity := 0
		for c in sg.cols do capacity += cap(c)
		testing.expect(t, capacity <= 6 * rows * 2)
		free_all(context.temp_allocator)
	}
}

@(test)
test_trailing_empty_fields_count :: proc(t: ^testing.T) {
	// regression (compare-import.py): strings.split_iterator dropped a
	// trailing empty field, so a column or row ending in a missing value
	// made the archive Corrupt or skipped the CSV row
	arena: vmem.Arena
	_ = vmem.arena_init_growing(&arena)
	defer vmem.arena_destroy(&arena)
	a := vmem.arena_allocator(&arena)
	tb, err := parse_table(a, "#cols t,x\n#rows 2\n1796600000,1\n5,\n", true)
	testing.expect_value(t, err, "")
	testing.expect_value(t, tb.segments[0].cols[1][1], MISSING)
	tc, err2 := parse_table(a, "#cols t,x\n1796600000,\n1796600001,4\n", false)
	testing.expect_value(t, err2, "")
	testing.expect_value(t, len(tc.segments[0].cols[0]), 2)
}
