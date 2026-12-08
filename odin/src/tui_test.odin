// Tests for keys, mouse, clicks, scrolling and the process/sensors boxes
// (ported from tui.zig, btop.zig, fleet.zig, term.zig and panels.zig).
package vitals

import "base:runtime"
import "core:strings"
import "core:sync"
import "core:sys/posix"
import "core:testing"

// The test runner runs tests on several threads; these tests read and set
// the TUI's globals (privacy, quit), so they take turns.
@(private = "file")
tui_globals: sync.Mutex

// A host view with data (no connection): the Zig tests' fakeApp.
@(private = "file")
fake_app :: proc(mac: bool) -> ^App {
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
	pv_init(&app.pv)
	append(&app.hosts, Host{name = "local", addr = "/nonexistent"})
	names := make([dynamic]string, context.temp_allocator)
	fixed := [?]string{"cpu", "load1", "load5", "load15", "cpu.mhz", "t.cpu", "mem.total", "mem.used", "mem.avail", "mem.cache", "mem.free", "mem.app", "mem.wired", "mem.comp", "swap.total", "swap.used", "g0.u", "g0.mem", "g0.memt", "g0.t", "g0.pw", "p.pkg", "d.nvme0n1.u", "d.nvme0n1.r", "d.nvme0n1.w", "d.sda.u", "d.sda.r", "d.sda.w", "fs.root.used", "fs.root.size", "fs.models.used", "fs.models.size", "n.eno1.rx", "n.eno1.tx", "n.eno1.rxtot", "n.eno1.txtot"}
	append(&names, ..fixed[:])
	ncores := mac ? 10 : 12
	for i in 0 ..< ncores do append(&names, tprintf("c.%d", i))
	dir_reset(app.dir, len(names))
	for nm, i in names {
		dir_set(app.dir, i, nm, 1)
		app.dir.vals[i] = i64(10 + (i * 37) % 90)
	}
	tracks_sync(app.tracks, app.dir.names)
	tinfo_set(&app.info, mac ? "host=mac\nos=macos\njobs=1\ncpu=Apple M1 Pro\ncores=10\ncores.e=2\nboot=1700000000\ngpu.m0=Apple M1 Pro GPU\nif.eno1=ether\naddr.eno1=192.168.1.5\n" : "host=gpu-box\nos=linux\njobs=1\ncpu=Ryzen 5 5600X 6-Core\ncores=12\nboot=1700000000\ngpu.g0=RTX 3090\nif.eno1=ether\naddr.eno1=192.168.1.5\nfs.root.dev=nvme0n1\nfs.models.dev=sda\n")
	for i in 0 ..< 700 {
		hist_push(&app.h_cpu, f64(i % 100))
		hist_push(&app.h_rx, f64((i * 7919) % 5_000_000))
		hist_push(&app.h_tx, f64((i * 104729) % 800_000))
		tracks_push(app.tracks, app_look(app))
	}
	app.style = .Btop
	app.have_data = true
	return app
}

// The info keys a new daemon sends and one answer of each.
@(private = "file")
fake_panels :: proc(app: ^App) {
	tinfo_set(&app.info, tprintf("%sprocs=cpu,mem,disk,energy\nsensors=1\n", tinfo_text(&app.info)))
	b := strings.builder_make(context.temp_allocator)
	strings.write_string(&b, "sort=cpu\nkeys=cpu,mem,disk,energy\nenergy=est\nprocs=412\nunreadable=37\nwindow=2.00\n\n")
	for i in 0 ..< 60 {
		strings.write_string(&b, tprintf("%d\tsecretuser\t%d.5\t%d\t%d\t%d\t-\t-\t%d.25\tsshd-session\t/usr/sbin/sshd-session --token=hunter2 -D\n", 1000 + i, 99 - i, (60 - i) * 1048576, i * 4096, i * 512, i % 7))
	}
	pv_on_procs(&app.pv, transmute([]u8)strings.to_string(b))
	sens := "t=1\n\ncpu\tk10temp Tctl\tC\t71.50\t95\ncpu\tk10temp Tccd1\tC\t68.00\ngpu\tRTX 3090 temperature\tC\t55\ndrives\tnvme0 Composite\tC\t41.85\t84.85\n" + "board\tgigabyte_wmi temp1\tC\t38\nfans\tnct6798 fan2\trpm\t1203\t2400\nvoltage\tnct6798 in0\tV\t1.218\npower\tCPU package\tW\t45.20\n" + "battery\tCharge\t%\t80\t100\nbattery\tState\t\tcharging\nbattery\tTime to full\tmin\t75\nother\tacpitz temp1\tC\t16.80\n"
	pv_on_sensors(&app.pv, transmute([]u8)string(sens))
}

@(private = "file")
keys :: proc(app: ^App, s: string) -> bool {
	return on_keys(app, transmute([]u8)s)
}

@(private = "file")
screen_row :: proc(s: ^Screen, y: int) -> string {
	b := strings.builder_make(context.temp_allocator)
	for c in s.back[y * s.w:][:s.w] do strings.write_rune(&b, c.ch)
	return strings.to_string(b)
}

@(private = "file")
screen_has :: proc(s: ^Screen, needle: string) -> bool {
	for y in 0 ..< s.h do if strings.contains(screen_row(s, y), needle) do return true
	return false
}

@(private = "file")
hit_of :: proc(app: ^App, a: Act) -> (Hit, bool) {
	for h in app.hits.items[:app.hits.n] do if h.act == a do return h, true
	return {}, false
}

@(private = "file")
click :: proc(app: ^App, x, y: int) -> bool {
	changed := keys(app, tprintf("\x1b[<0;%d;%dM", x + 1, y + 1))
	changed = keys(app, tprintf("\x1b[<0;%d;%dm", x + 1, y + 1)) || changed
	app_draw(app)
	return changed
}

@(test)
test_escape_sequences_parsed_whole :: proc(t: ^testing.T) {
	pk :: proc(s: string) -> Parsed_Key {return parse_key(transmute([]u8)s)}
	k := pk("\x1bOQ")
	testing.expect(t, k.kind == .Ss3 && k.final == 'Q')
	testing.expect_value(t, pk("\x1bOQq").len, 3)
	sr := pk("\x1b[1;2Cx")
	testing.expect_value(t, sr.len, 6)
	testing.expect_value(t, sr.params, "1;2")
	testing.expect_value(t, sr.final, u8('C'))
	testing.expect_value(t, pk("\x1b[15~").len, 5)
	testing.expect_value(t, pk("\x1b[1;").kind, Key_Kind.Incomplete)
	testing.expect_value(t, pk("\x1bO").kind, Key_Kind.Incomplete)
	testing.expect_value(t, pk("\x1bq").len, 2) // alt+q: not q
	testing.expect_value(t, pk("\x1b\x1b[C").len, 1)
	testing.expect_value(t, pk("q").b, u8('q'))
}

// Regression: F1 (ESC O P) cycled privacy, F2 (ESC O Q) quit and shift+right
// (ESC [ 1 ; 2 C) switched to host 2.
@(test)
test_f_keys_and_modified_arrows_not_bytes :: proc(t: ^testing.T) {
	context.allocator = runtime.heap_allocator()
	sync.mutex_lock(&tui_globals)
	defer sync.mutex_unlock(&tui_globals)
	app := fake_app(false)
	append(&app.hosts, Host{name = "two", addr = "/nonexistent-2"}, Host{name = "five", addr = "/nonexistent-5"})
	priv0 := tui_privacy
	defer tui_privacy = priv0
	defer tui_quit = false
	for seq in ([?]string{"\x1bOP", "\x1bOQ", "\x1bOS", "\x1b[1;2C", "\x1b[1;5C", "\x1b[15~", "\x1b[2~", "\x1b[1;2D"}) {
		keys(app, seq)
		testing.expect_value(t, tui_privacy, priv0)
		testing.expect(t, !tui_quit)
		testing.expect_value(t, app.host_i, 0)
		testing.expect_value(t, app.mode, Tui_Mode.Live)
		testing.expect(t, !app.net_sync)
	}
	// a sequence split across two reads is still one key
	keys(app, "\x1b[1;")
	keys(app, "2Q")
	testing.expect(t, !tui_quit)
	// plain arrows still work (left scrolls back), also in application mode
	keys(app, "\x1b[D")
	testing.expect_value(t, app.mode, Tui_Mode.H1)
	app.mode = .Live
	keys(app, "\x1bOD")
	testing.expect_value(t, app.mode, Tui_Mode.H1)
	keys(app, "q")
	testing.expect(t, tui_quit)
}

// Regression: h / left moved the window back without bound.
@(test)
test_scroll_back_stops_at_retention :: proc(t: ^testing.T) {
	context.allocator = runtime.heap_allocator()
	sync.mutex_lock(&tui_globals)
	defer sync.mutex_unlock(&tui_globals)
	app := fake_app(false)
	app.mode = Tui_Mode(len(Tui_Mode) - 1)
	for _ in 0 ..< 1000 do keys(app, "h")
	testing.expect_value(t, app.offset, app.cfg.tiers.m15.retention)
	keys(app, "l")
	testing.expect(t, app.offset < app.cfg.tiers.m15.retention)
	for _ in 0 ..< 1000 do keys(app, "l")
	testing.expect_value(t, app.offset, i64(0))
}

// Regression: the status line was cleared on reconnect, so a stalled daemon
// showed a plain "loading…".
@(test)
test_reconnect_status_until_data :: proc(t: ^testing.T) {
	context.allocator = runtime.heap_allocator()
	sync.mutex_lock(&tui_globals)
	defer sync.mutex_unlock(&tui_globals)
	app := fake_app(false)
	dir := clone_str(test_dir("stall"))
	defer rm_tree(dir)
	path := tprintf("%s/sock", dir)
	lfd := posix.socket(.UNIX, .STREAM)
	defer posix.close(lfd)
	sa: posix.sockaddr_un
	sa.sun_family = .UNIX
	copy(sa.sun_path[:], path)
	testing.expect(t, posix.bind(lfd, (^posix.sockaddr)(&sa), size_of(sa)) == .OK)
	testing.expect(t, posix.listen(lfd, 4) == .OK)
	app.hosts[0].addr = strings.clone(path)
	app.loaded = 0
	app.have_data = true
	conn_lost(app, "went silent")
	app_connect_host(app)
	testing.expect(t, app.conn != nil)
	testing.expect(t, strings.contains(app_status(app), "waiting for data"), app_status(app))
	// the first live frame clears it
	lb: [10]u8
	put_u32(lb[0:4], 1_800_000_000)
	app_on_live(app, lb[:])
	testing.expect_value(t, app.status_len, 0)
	// a host switch (not a retry) starts with an empty status line
	app_set_status(app, "x")
	app.loaded = 1
	app_connect_host(app)
	testing.expect_value(t, app.status_len, 0)
	if app.conn != nil do conn_destroy(app.conn)
}

@(test)
test_mouse_reports_parsed :: proc(t: ^testing.T) {
	pk :: proc(s: string) -> Parsed_Key {return parse_key(transmute([]u8)s)}
	p := pk("\x1b[<0;12;5Mq")
	testing.expect_value(t, p.len, 10)
	testing.expect_value(t, p.mouse, Mouse{ev = .Press, x = 11, y = 4})
	testing.expect_value(t, pk("\x1b[<0;12;5m").mouse, Mouse{ev = .Release, x = 11, y = 4})
	testing.expect_value(t, pk("\x1b[<64;1;1M").mouse.ev, Mouse_Ev.Wheel_Up)
	testing.expect_value(t, pk("\x1b[<65;1;1M").mouse.ev, Mouse_Ev.Wheel_Down)
	testing.expect_value(t, pk("\x1b[<69;1;1M").mouse.ev, Mouse_Ev.Wheel_Down) // with shift
	testing.expect_value(t, pk("\x1b[<32;3;8M").mouse, Mouse{ev = .Drag, x = 2, y = 7})
	testing.expect_value(t, pk("\x1b[<2;3;8m").mouse.ev, Mouse_Ev.Release) // right button
	testing.expect_value(t, pk("\x1b[<0;300;250M").mouse, Mouse{ev = .Press, x = 299, y = 249})
	// malformed reports are dropped whole, never typed
	for b in ([?]string{"\x1b[<0;1M", "\x1b[<0;1;2;3M", "\x1b[<;1;1M", "\x1b[<99999999999;1;1M"}) {
		r := pk(b)
		testing.expect_value(t, r.kind, Key_Kind.Ignored)
		testing.expect_value(t, r.len, len(b))
	}
	testing.expect_value(t, pk("\x1b[<0;12").kind, Key_Kind.Incomplete)
	// legacy (X10): ESC [ M and three bytes + 32; release is button 3
	x := pk("\x1b[M\x20\x2a\x25z")
	testing.expect_value(t, x.len, 6)
	testing.expect_value(t, x.mouse, Mouse{ev = .Press, x = 9, y = 4})
	testing.expect_value(t, pk("\x1b[M\x23\x21\x21").mouse.ev, Mouse_Ev.Release)
	testing.expect_value(t, pk("\x1b[M\x61\x21\x21").mouse.ev, Mouse_Ev.Wheel_Down)
	testing.expect_value(t, pk("\x1b[M\x20").kind, Key_Kind.Incomplete)
	testing.expect_value(t, pk("\x1b[M").kind, Key_Kind.Incomplete)
}

// Coordinates are digits ('1'-'9' open hosts), 'q', 'p', ...: a report cut
// by a read or a whole burst of them must not type any of it.
@(test)
test_mouse_reports_never_keys :: proc(t: ^testing.T) {
	context.allocator = runtime.heap_allocator()
	sync.mutex_lock(&tui_globals)
	defer sync.mutex_unlock(&tui_globals)
	app := fake_app(false)
	append(&app.hosts, Host{name = "two", addr = "/nonexistent-2"})
	priv0 := tui_privacy
	defer tui_privacy = priv0
	defer tui_quit = false
	scr_resize(&app.scr, 120, 40)
	app_draw(app)
	rep := "\x1b[<65;21;13M"
	for cut in 1 ..< len(rep) {
		keys(app, rep[:cut])
		keys(app, rep[cut:])
		testing.expect_value(t, app.key_pend_len, 0)
	}
	leg := "\x1b[Mq2p"
	for cut in 1 ..< len(leg) {
		keys(app, leg[:cut])
		keys(app, leg[cut:])
	}
	// a burst cut by a full read right after an ESC
	burst: [READ_MAX]u8
	n := 0
	for n + len(rep) <= len(burst) {
		copy(burst[n:], rep)
		n += len(rep)
	}
	for i in n ..< len(burst) do burst[i] = 'x' // filler that does nothing
	burst[len(burst) - 1] = 0x1b
	on_keys(app, burst[:])
	testing.expect_value(t, app.key_pend_len, 1)
	keys(app, rep[1:])
	testing.expect_value(t, app.key_pend_len, 0)
	testing.expect(t, !tui_quit)
	testing.expect_value(t, tui_privacy, priv0)
	testing.expect_value(t, app.host_i, 0)
	// a typed ESC is dropped when the next key comes later: that key works
	keys(app, "\x1b")
	testing.expect_value(t, app.key_pend_len, 1)
	app.key_pend_ns = sat_sub_u64(app.key_pend_ns, 2 * ESC_JOIN_NS)
	keys(app, "p")
	testing.expect_value(t, tui_privacy, (priv0 + 1) % 3)
}

@(test)
test_hint_line :: proc(t: ^testing.T) {
	s: Screen
	defer scr_destroy(&s)
	scr_resize(&s, 30, 1)
	h: Hits
	hits_clear(&h)
	segs := [?]Hint{{t = "q quits"}, {t = "b classic", act = {.Key, 'b'}}, {t = "p privacy", act = {.Key, 'p'}}, {t = "▼ 5 more", act = {.Nav, int(Nav.Page_Down)}}}
	hint_line(&s, 0, 30, segs[:], 3, &h)
	line := screen_row(&s, 0)
	// too long: "p privacy" is cut, "▼ 5 more" stays at the right edge
	testing.expect(t, strings.has_suffix(line, "▼ 5 more"), line)
	testing.expect(t, strings.has_prefix(line, "q quits · b classic   ▼"), line)
	testing.expect(t, !hits_has(&h, {.Key, 'p'}))
	testing.expect_value(t, hits_at(&h, 10, 0), Act{.Key, 'b'})
	testing.expect_value(t, hits_at(&h, 29, 0), Act{.Nav, int(Nav.Page_Down)})
	testing.expect_value(t, hits_at(&h, 0, 0).kind, Act_Kind.None) // q quits: not a click target
	// areas moved and cut to the window of a scrolled page
	h2: Hits
	hits_clear(&h2)
	h2.dy = 10
	h2.clip_h = 5
	testing.expect(t, hits_add(&h2, 0, 8, 10, 4, {kind = .Procs}))
	testing.expect(t, !hits_add(&h2, 0, 20, 10, 4, {.Key, 'c'}))
	testing.expect_value(t, h2.n, 1)
	testing.expect_value(t, hits_at(&h2, 3, 1).kind, Act_Kind.Procs)
	testing.expect_value(t, hits_at(&h2, 3, 2).kind, Act_Kind.None)
	free_all(context.temp_allocator)
}

@(test)
test_clicks_sort_tags_footer_keys :: proc(t: ^testing.T) {
	context.allocator = runtime.heap_allocator()
	sync.mutex_lock(&tui_globals)
	defer sync.mutex_unlock(&tui_globals)
	app := fake_app(true)
	fake_panels(app)
	priv0 := tui_privacy
	defer tui_privacy = priv0
	defer tui_quit = false
	scr_resize(&app.scr, 200, 55)
	app_draw(app)
	m, okm := hit_of(app, {.Key, 'm'})
	testing.expect(t, okm, "no sort tag")
	testing.expect(t, m.y < app.scr.h - 1)
	testing.expect(t, click(app, m.x + 1, m.y))
	testing.expect_value(t, app.pv.key, Proc_Key.Mem)
	ph, okp := hit_of(app, {.Key, 'p'})
	testing.expect(t, okp, "no privacy hint")
	testing.expect_value(t, ph.y, app.scr.h - 1)
	testing.expect(t, click(app, ph.x, ph.y))
	testing.expect_value(t, tui_privacy, (priv0 + 1) % 3)
	// a drag that starts on a hint is not a click
	bh, okb := hit_of(app, {.Key, 'b'})
	testing.expect(t, okb, "no style hint")
	keys(app, "\x1b[<0;1;1M")
	keys(app, tprintf("\x1b[<0;%d;%dM\x1b[<32;%d;%dM\x1b[<0;%d;%dm", bh.x + 1, bh.y + 1, bh.x + 1, bh.y, bh.x + 1, bh.y + 1))
	testing.expect_value(t, app.style, Tui_Style.Btop)
	// pressed on one hint, released on another: nothing
	keys(app, tprintf("\x1b[<0;%d;%dM\x1b[<0;%d;%dm", bh.x + 1, bh.y + 1, ph.x + 1, ph.y + 1))
	testing.expect_value(t, app.style, Tui_Style.Btop)
	testing.expect(t, click(app, bh.x, bh.y))
	testing.expect_value(t, app.style, Tui_Style.Classic)
	// "q quits" and plain text are not click targets; right clicks do nothing
	testing.expect(t, !click(app, 0, app.scr.h - 1))
	testing.expect(t, !tui_quit)
	testing.expect(t, !click(app, app.scr.w / 2, app.scr.h / 2))
	bh2, _ := hit_of(app, {.Key, 'b'})
	keys(app, tprintf("\x1b[<2;%d;%dM\x1b[<2;%d;%dm", bh2.x + 1, bh2.y + 1, bh2.x + 1, bh2.y + 1))
	testing.expect_value(t, app.style, Tui_Style.Classic)
}

@(test)
test_fleet_click_and_scroll :: proc(t: ^testing.T) {
	context.allocator = runtime.heap_allocator()
	sync.mutex_lock(&tui_globals)
	defer sync.mutex_unlock(&tui_globals)
	app := fake_app(false)
	for i in 1 ..< 30 do append(&app.hosts, Host{name = tprintf("h%d", i), addr = "/nonexistent-h"})
	for &h in app.hosts do h.name = strings.clone(h.name)
	f := fleet_new(app.hosts[:])
	app.fleet = f
	app.show_fleet = true
	scr_resize(&app.scr, 80, 24)
	app_draw(app)
	testing.expect(t, grid_scrolls(f.grid))
	testing.expect_value(t, f.scroll, 0)
	keys(app, "\x1b[<65;10;10M")
	testing.expect_value(t, f.scroll, 1)
	keys(app, "\x1b[B")
	testing.expect_value(t, f.scroll, 2)
	keys(app, "\x1b[6~")
	testing.expect_value(t, f.scroll, 2 + f.grid.vis - 1)
	keys(app, "\x1b[F")
	testing.expect_value(t, f.scroll, grid_max_first(f.grid))
	testing.expect(t, !keys(app, "\x1b[<65;10;10M")) // at the end: nothing moves
	keys(app, "\x1b[H")
	testing.expect_value(t, f.scroll, 0)
	// a drag up of a card row's height scrolls one row (a finger swipe)
	rh := grid_row_h(f.grid, 0)
	keys(app, tprintf("\x1b[<0;5;%dM\x1b[<32;5;%dM\x1b[<0;5;%dm", rh + 2, 2, 2))
	testing.expect_value(t, f.scroll, 1)
	testing.expect(t, app.show_fleet) // the drag did not open a card
	app_draw(app)
	more, okm := hit_of(app, {.Nav, int(Nav.Page_Down)})
	testing.expect(t, okm, "no more count")
	testing.expect(t, click(app, more.x, more.y))
	testing.expect_value(t, f.scroll, 1 + f.grid.vis - 1)
	// a click on the last card opens that host (past 9: no number key)
	keys(app, "\x1b[F")
	app_draw(app)
	last := len(app.hosts) - 1
	card, okc := hit_of(app, {.Host, last})
	testing.expect(t, okc, "no card")
	testing.expect(t, click(app, card.x + 2, card.y + 1))
	testing.expect(t, !app.show_fleet)
	testing.expect_value(t, app.host_i, last)
	if app.conn != nil do conn_destroy(app.conn)
}

@(test)
test_narrow_host_page_scrolls :: proc(t: ^testing.T) {
	context.allocator = runtime.heap_allocator()
	sync.mutex_lock(&tui_globals)
	defer sync.mutex_unlock(&tui_globals)
	app := fake_app(true)
	fake_panels(app)
	// everything fits: the page does not scroll, keys behave as before
	for sz in ([?][2]int{{40, 80}, {50, 100}, {200, 55}, {120, 40}, {100, 30}}) {
		scr_resize(&app.scr, sz[0], sz[1])
		app_draw(app)
		testing.expect_value(t, app.vmax, 0)
		testing.expect(t, !keys(app, "\x1b[H"))
		testing.expect(t, !keys(app, "\x1b[1;2B"))
	}
	scr_resize(&app.scr, 60, 40)
	app.vscroll = 0
	app_draw(app)
	testing.expect(t, app.vmax > 0)
	testing.expect_value(t, app.vpage, 39)
	foot := screen_row(&app.scr, 39)
	testing.expect(t, strings.contains(foot, "▼") && !strings.contains(foot, "▲"), foot)
	// the wheel outside the process box scrolls the page by 3 rows
	testing.expect(t, keys(app, "\x1b[<65;5;3M"))
	testing.expect_value(t, app.vscroll, 3)
	testing.expect(t, keys(app, "\x1b[<64;5;3M"))
	testing.expect_value(t, app.vscroll, 0)
	testing.expect(t, !keys(app, "\x1b[<64;5;3M"))
	keys(app, "\x1b[F")
	testing.expect_value(t, app.vscroll, app.vmax)
	app_draw(app)
	foot2 := screen_row(&app.scr, 39)
	testing.expect(t, strings.contains(foot2, "▲") && !strings.contains(foot2, "▼"), foot2)
	keys(app, "\x1b[H")
	testing.expect_value(t, app.vscroll, 0)
	keys(app, "\x1b[1;2B")
	testing.expect_value(t, app.vscroll, 1)
	keys(app, "\x1b[6;2~")
	testing.expect_value(t, app.vscroll, min(1 + 38, app.vmax))
	keys(app, "\x1b[H")
	app_draw(app)
	// the process box is off screen: ↓ scrolls the page
	testing.expect(t, !app.procs_on_screen)
	keys(app, "\x1b[B")
	testing.expect_value(t, app.vscroll, 1)
	testing.expect_value(t, app.pv.scroll, 0)
	// scrolled to it: the wheel over the box scrolls the list, ↓ too
	keys(app, "\x1b[F")
	app_draw(app)
	testing.expect(t, app.procs_on_screen)
	pr, okp := hit_of(app, {kind = .Procs})
	testing.expect(t, okp)
	testing.expect(t, keys(app, tprintf("\x1b[<65;%d;%dM", pr.x + 3, pr.y + 2)))
	testing.expect_value(t, app.pv.scroll, 3)
	testing.expect_value(t, app.vscroll, app.vmax)
	keys(app, "\x1b[B")
	testing.expect_value(t, app.pv.scroll, 4)
	// at the top of the list, ↑ goes on to the page
	keys(app, "\x1b[A\x1b[A\x1b[A\x1b[A")
	testing.expect_value(t, app.pv.scroll, 0)
	testing.expect_value(t, app.vscroll, app.vmax)
	keys(app, "\x1b[A")
	testing.expect_value(t, app.vscroll, app.vmax - 1)
	// sort tags scrolled out of view are not clickable
	keys(app, "\x1b[H")
	app_draw(app)
	_, okm := hit_of(app, {.Key, 'm'})
	testing.expect(t, !okm)
}

@(test)
test_terminal_mouse_modes :: proc(t: ^testing.T) {
	fds: [2]posix.FD
	testing.expect(t, posix.pipe(&fds) == .OK)
	defer posix.close(fds[0])
	defer posix.close(fds[1])
	buf: [256]u8
	rd :: proc(fd: posix.FD, buf: []u8) -> string {
		n := posix.read(fd, raw_data(buf), len(buf))
		return string(buf[:max(n, 0)])
	}
	tm := Term{fd_in = -1, fd_out = fds[1], mouse = true}
	term_enter_tty(&tm, true)
	testing.expect_value(t, rd(fds[0], buf[:]), SCREEN_ON + MOUSE_ON)
	term_leave(&tm)
	testing.expect_value(t, rd(fds[0], buf[:]), MOUSE_OFF + SCREEN_OFF)
	// a second leave (signal path, then the normal exit) writes nothing
	term_leave(&tm)
	term_enter_tty(&tm, true) // SIGCONT: the same sequences again
	testing.expect_value(t, rd(fds[0], buf[:]), SCREEN_ON + MOUSE_ON)
	term_leave(&tm)
	testing.expect_value(t, rd(fds[0], buf[:]), MOUSE_OFF + SCREEN_OFF)
	// not a terminal, or --no-mouse: never enabled, so not disabled either
	term_enter_tty(&tm, false)
	term_leave(&tm)
	testing.expect_value(t, rd(fds[0], buf[:]), SCREEN_ON + SCREEN_OFF)
	tm.mouse = false
	term_enter_tty(&tm, true)
	testing.expect(t, !tm.mouse_active)
	term_leave(&tm)
	testing.expect_value(t, rd(fds[0], buf[:]), SCREEN_ON + SCREEN_OFF)
}

@(test)
test_plan_with_panels_tiles :: proc(t: ^testing.T) {
	sizes := [?][2]int{{200, 55}, {160, 50}, {120, 40}, {80, 30}, {40, 60}, {60, 40}, {100, 24}, {150, 24}, {200, 10}, {160, 12}, {120, 16}, {100, 8}, {60, 20}, {24, 50}, {34, 40}, {16, 30}, {30, 12}}
	opts := [?]Box_Opts{{has_power = true, procs = true, sensors = true}, {procs = true}, {has_power = true, sensors = true}}
	cover := make([]u8, 200 * 60)
	defer delete(cover)
	for sz in sizes {
		for o0 in opts {
			for flip in ([2]bool{false, true}) {
				o := o0
				o.flip = flip
				p := bt_plan_with(sz[0], sz[1], o)
				for &c in cover do c = 0
				for r in ([?]Rect{p.cpu, p.mem, p.disks, p.net, p.gpu, p.power, p.procs, p.sensors}) {
					if r.h == 0 || r.w == 0 do continue
					testing.expectf(t, r.w >= 4 && r.h >= 3, "%v %v", sz, r)
					testing.expect(t, r.x + r.w <= sz[0] && r.y + r.h <= p.footer_y)
					for y in r.y ..< r.y + r.h do for x in r.x ..< r.x + r.w do cover[y * 200 + x] += 1
				}
				for y in 0 ..< p.footer_y do for x in 0 ..< sz[0] do if cover[y * 200 + x] != 1 {
					testing.expectf(t, false, "%v %v: cell %d,%d covered %d times", sz, o, x, y, cover[y * 200 + x])
				}
				on := p.procs.h > 0 || p.sensors.h > 0
				#partial switch p.kind {
				case .Wide:
					testing.expect_value(t, on, !flip)
				case .Medium:
					testing.expect_value(t, on, flip)
				case:
					if flip do testing.expect(t, !on)
				}
			}
		}
	}
	testing.expect(t, bt_plan_with(60, 40, {has_power = true, procs = true, sensors = true}).procs.h >= 6)
	sp := bt_plan_with(200, 14, {has_power = true, procs = true, sensors = true})
	testing.expect(t, sp.procs.h > 0 && sp.sensors.h > 0)
}

@(test)
test_btop_boxes_inside_with_panels :: proc(t: ^testing.T) {
	context.allocator = runtime.heap_allocator()
	sync.mutex_lock(&tui_globals)
	defer sync.mutex_unlock(&tui_globals)
	sizes := [?][2]int{{200, 55}, {160, 50}, {120, 40}, {80, 30}, {40, 60}, {60, 40}, {100, 24}, {150, 24}, {200, 10}, {160, 12}, {120, 16}, {100, 8}, {60, 20}, {48, 6}, {24, 50}, {34, 40}, {16, 30}, {30, 12}, {120, 4}, {80, 3}, {20, 2}}
	for mac in ([2]bool{false, true}) {
		for pmode in 0 ..< 3 {
			app := fake_app(mac)
			if pmode > 0 do fake_panels(app)
			app.panels_flip = pmode == 2
			for sz in sizes {
				scr_resize(&app.scr, sz[0], sz[1])
				app.vscroll = 0
				seen_procs, seen_sensors := false, false
				for {
					scr_clear(&app.scr)
					app.scr.clipped = 0
					app_draw(app)
					testing.expectf(t, app.scr.clipped == 0, "clipped at %v mac=%v panels=%d scroll=%d: %d", sz, mac, pmode, app.vscroll, app.scr.clipped)
					seen_procs = seen_procs || screen_has(&app.scr, "sshd-session")
					seen_sensors = seen_sensors || screen_has(&app.scr, "cpu")
					if app.vscroll >= app.vmax do break
					app.vscroll = min(app.vscroll + 3, app.vmax)
				}
				p := bt_plan_with(sz[0], sz[1], app_box_opts(app, true))
				if p.procs.h >= 4 && p.procs.w >= 30 do testing.expectf(t, seen_procs, "no process rows at %v mac=%v panels=%d", sz, mac, pmode)
				if p.sensors.h >= 3 && p.sensors.w >= 24 do testing.expect(t, seen_sensors)
				free_all(context.temp_allocator)
			}
		}
	}
}

@(test)
test_process_box_and_privacy :: proc(t: ^testing.T) {
	context.allocator = runtime.heap_allocator()
	sync.mutex_lock(&tui_globals)
	defer sync.mutex_unlock(&tui_globals)
	app := fake_app(false)
	fake_panels(app)
	defer tui_privacy = 0
	scr_resize(&app.scr, 200, 55)
	app_draw(app)
	testing.expect(t, app.pv.want_procs && app.pv.want_sensors)
	testing.expect(t, screen_has(&app.scr, "c cpu"))
	testing.expect(t, screen_has(&app.scr, "e energy"))
	testing.expect(t, !screen_has(&app.scr, "n net"))
	testing.expect(t, screen_has(&app.scr, "W est"))
	testing.expect(t, screen_has(&app.scr, "37 other users"))
	testing.expect(t, screen_has(&app.scr, "↑↓ 1-"))
	testing.expect(t, screen_has(&app.scr, "secretus") && screen_has(&app.scr, "--token"))
	testing.expect(t, pv_on_key(&app.pv, 'm', &app.info))
	testing.expect(t, !pv_on_key(&app.pv, 'n', &app.info))
	testing.expect_value(t, app.pv.key, Proc_Key.Mem)
	pv_scroll_by(&app.pv, 5)
	testing.expect_value(t, app.pv.scroll, 5)
	pv_scroll_by(&app.pv, -100)
	testing.expect_value(t, app.pv.scroll, 0)
	pv_scroll_by(&app.pv, 10_000)
	testing.expect(t, app.pv.scroll + app.pv.visible <= 412)
	for lvl in 1 ..< 3 {
		tui_privacy = lvl
		app_draw(app)
		testing.expect(t, !screen_has(&app.scr, "secretus") && !screen_has(&app.scr, "--token"))
		if lvl >= 2 do testing.expect(t, !screen_has(&app.scr, "sshd"))
	}
	// classic does not ask for processes or sensors
	tui_privacy = 0
	app.style = .Classic
	app.pv.want_procs = false
	app.pv.want_sensors = false
	app_draw(app)
	testing.expect(t, !app.pv.want_procs && !app.pv.want_sensors)
	free_all(context.temp_allocator)
}

@(test)
test_args_tail :: proc(t: ^testing.T) {
	testing.expect_value(t, args_tail("bun", "/opt/bin/bun --x 1"), "--x 1")
	testing.expect_value(t, args_tail("corespotlightd", "/System/Library/corespotlightd"), "")
	testing.expect_value(t, args_tail("2.1.337", "claude --flag"), "claude --flag")
	testing.expect_value(t, args_tail("MainThread", "/usr/bin/node a.js"), "node a.js")
	testing.expect_value(t, args_tail("identityservice", "/System/x/identityservicesd -l"), "-l")
	testing.expect_value(t, args_tail("Brave Browser", "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser --type=gpu"), "--type=gpu")
}

@(test)
test_panel_requests_only_to_new_daemons :: proc(t: ^testing.T) {
	fds: [2]posix.FD
	testing.expect(t, posix.socketpair(.UNIX, .STREAM, {}, &fds) == .OK)
	cn := Conn{fd = fds[0]}
	defer conn_destroy(&cn)
	peer := Conn{fd = fds[1]}
	defer conn_destroy(&peer)
	st: Panel_State
	pv_init(&st)
	defer pv_destroy(&st)
	st.want_procs = true
	st.want_sensors = true
	info: Tui_Info
	tinfo_set(&info, "host=x\nproto=1\n")
	pv_maybe_request(&st, &cn, &info, 1)
	pfd := [1]posix.pollfd{{fd = fds[1], events = {.IN}}}
	testing.expect_value(t, posix.poll(&pfd[0], 1, 50), 0)
	tinfo_set(&info, "host=x\nprocs=cpu,mem,disk,energy\nsensors=1\n")
	pv_on_key(&st, 'm', &info)
	pv_maybe_request(&st, &cn, &info, 1)
	conn_fill(&peer, 500)
	f1, ok1, _ := conn_poll(&peer)
	testing.expect(t, ok1 && f1.ty == 'p')
	if ok1 {
		testing.expect_value(t, f1.payload[0], u8(Proc_Key.Mem))
		testing.expect(t, int(f1.payload[1]) | int(f1.payload[2]) << 8 >= 40)
	}
	f2, ok2, _ := conn_poll(&peer)
	if !ok2 {
		conn_fill(&peer, 500)
		f2, ok2, _ = conn_poll(&peer)
	}
	testing.expect(t, ok2 && f2.ty == 'n')
	// within the interval nothing is asked again
	pv_maybe_request(&st, &cn, &info, 2)
	testing.expect_value(t, posix.poll(&pfd[0], 1, 50), 0)
}

@(test)
test_fleet_grid_math :: proc(t: ^testing.T) {
	sizes := [?][2]int{{40, 80}, {80, 24}, {120, 40}, {200, 60}, {50, 100}, {60, 40}, {100, 10}, {30, 5}}
	for n in ([?]int{1, 16, 40, 100}) {
		for sz in sizes {
			g0 := grid_for(sz[0], sz[1], n, 0)
			testing.expect(t, g0.vis >= 1 && g0.vis <= g0.rows)
			testing.expect(t, g0.rows * g0.cols >= n && (g0.rows - 1) * g0.cols < n)
			sum := 0
			for r in 0 ..< g0.vis do sum += grid_row_h(g0, r)
			testing.expect_value(t, sum, g0.avail)
			if grid_scrolls(g0) {
				if g0.avail >= CARD_MIN do testing.expect(t, grid_row_h(g0, g0.vis - 1) >= CARD_MIN)
				testing.expect(t, g0.footer)
				testing.expect_value(t, grid_above(g0), 0)
				testing.expect(t, grid_below(g0, n) > 0)
				ge := grid_for(sz[0], sz[1], n, 1 << 20)
				testing.expect_value(t, ge.first, ge.rows - ge.vis)
				testing.expect_value(t, grid_below(ge, n), 0)
				testing.expect(t, grid_above(ge) > 0)
				for sc in 0 ..= ge.first {
					g := grid_for(sz[0], sz[1], n, sc)
					shown := min(n, (g.first + g.vis) * g.cols) - g.first * g.cols
					testing.expect_value(t, grid_above(g) + shown + grid_below(g, n), n)
				}
			} else {
				testing.expect_value(t, grid_below(g0, n), 0)
			}
		}
	}
	testing.expect(t, !grid_scrolls(grid_for(80, 24, 1, 0)))
	testing.expect(t, !grid_scrolls(grid_for(200, 60, 16, 0)))
	g := grid_for(80, 24, 100, 0)
	testing.expect_value(t, g.cols, 1)
	testing.expect_value(t, g.vis, 4)
	testing.expect_value(t, grid_for(80, 24, 100, 99).first, 96)
	testing.expect_value(t, grid_for(200, 60, 100, 0).cols, 2)
}

// Regression: hosts past the cap were dropped without a word.
@(test)
test_fleet_footer_counts_extra_hosts :: proc(t: ^testing.T) {
	context.allocator = runtime.heap_allocator()
	sync.mutex_lock(&tui_globals)
	defer sync.mutex_unlock(&tui_globals)
	hosts := make([]Host, FLEET_MAX_HOSTS + 4)
	for &h in hosts do h = Host{name = "h", addr = "/nonexistent"}
	f := fleet_new(hosts)
	testing.expect_value(t, f.extra, 4)
	s: Screen
	scr_resize(&s, 200, 60)
	fleet_draw(f, &s, "", nil)
	testing.expect(t, strings.contains(screen_row(&s, s.h - 1), "+4 not shown"))
	free_all(context.temp_allocator)
}

// Regression: fleet used the first getaddrinfo result only; a name resolving
// to ::1 first failed while the daemon listened on 127.0.0.1.
@(test)
test_fleet_tries_every_address :: proc(t: ^testing.T) {
	context.allocator = runtime.heap_allocator()
	sync.mutex_lock(&tui_globals)
	defer sync.mutex_unlock(&tui_globals)
	lfd := posix.socket(.INET, .STREAM)
	defer posix.close(lfd)
	sa: posix.sockaddr_in
	sa.sin_family = .INET
	sa.sin_addr.s_addr = u32be(0x7f000001)
	testing.expect(t, posix.bind(lfd, (^posix.sockaddr)(&sa), size_of(sa)) == .OK)
	testing.expect(t, posix.listen(lfd, 4) == .OK)
	sl := posix.socklen_t(size_of(sa))
	posix.getsockname(lfd, (^posix.sockaddr)(&sa), &sl)
	sa6: posix.sockaddr_in6
	sa6.sin6_family = .INET6
	sa6.sin6_port = sa.sin_port
	sa6.sin6_addr.s6_addr[15] = 1
	hosts := [1]Host{{name = "x", addr = "localhost:1"}}
	f := fleet_new(hosts[:])
	f.open_ = true
	h := &f.hosts[0]
	h.n_addrs = 2
	copy(([^]u8)(&h.addrs[0])[:size_of(sa6)], ([^]u8)(&sa6)[:size_of(sa6)])
	h.lens[0] = size_of(sa6)
	h.fams[0] = .INET6
	copy(([^]u8)(&h.addrs[1])[:size_of(sa)], ([^]u8)(&sa)[:size_of(sa)])
	h.lens[1] = size_of(sa)
	h.fams[1] = .INET
	h.state = .Connecting
	connect_next(h)
	until := mono_ns() + 3_000_000_000
	for h.conn == nil && h.state != .Down && mono_ns() < until {
		pfds: [FLEET_MAX_HOSTS]posix.pollfd
		n := fleet_fds(f, pfds[:])
		if n == 0 do break
		posix.poll(&pfds[0], posix.nfds_t(n), 100)
		fleet_handle(f, pfds[:n])
	}
	testing.expect(t, h.conn != nil)
	testing.expect_value(t, h.state, Fleet_State.Live)
	testing.expect_value(t, h.addr_i, 1)
	// before its first live frame a reconnected host is not "live"
	h.have = true
	sl1, warn := fleet_state_label(h)
	testing.expect(t, sl1 != "live" && warn)
	fleet_close(f)
	free_all(context.temp_allocator)
}

@(test)
test_fleet_lookups_off_thread :: proc(t: ^testing.T) {
	context.allocator = runtime.heap_allocator()
	sync.mutex_lock(&tui_globals)
	defer sync.mutex_unlock(&tui_globals)
	hosts := [2]Host{{name = "a", addr = "127.0.0.1:1"}, {name = "b", addr = "127.0.0.1:2"}}
	f := fleet_new(hosts[:])
	fleet_open(f)
	until := mono_ns() + 5_000_000_000
	for (f.hosts[0].state != .Down || f.hosts[1].state != .Down) && mono_ns() < until {
		pfds: [FLEET_MAX_HOSTS]posix.pollfd
		n := fleet_fds(f, pfds[:])
		posix.poll(n > 0 ? &pfds[0] : nil, posix.nfds_t(n), 20)
		fleet_handle(f, pfds[:n])
		fleet_tick(f)
	}
	testing.expect_value(t, f.hosts[0].state, Fleet_State.Down)
	testing.expect(t, f.hosts[0].res == nil)
	// closing with a lookup in flight abandons it (freed by its thread)
	f.hosts[1].reconnect_at_ns = 1
	fleet_tick(f)
	fleet_close(f)
	testing.expect(t, f.hosts[1].res == nil)
	free_all(context.temp_allocator)
}

// For the tests in other files (fixes2_test.odin).
fake_app_for_tests :: proc(mac: bool) -> ^App {return fake_app(mac)}
fake_panels_for_tests :: proc(app: ^App) {fake_panels(app)}
sync_tui_lock :: proc() {sync.mutex_lock(&tui_globals)}
sync_tui_unlock :: proc() {sync.mutex_unlock(&tui_globals)}

@(test)
test_privacy_2_shows_the_tailnet_traffic_as_vpn :: proc(t: ^testing.T) {
	context.allocator = runtime.heap_allocator()
	sync.mutex_lock(&tui_globals)
	defer sync.mutex_unlock(&tui_globals)
	app := fake_app(false)
	defer tui_privacy = 0
	// add a tailnet interface beside eno1
	names := make([dynamic]string, context.temp_allocator)
	for n in app.dir.names do append(&names, strings.clone(n, context.temp_allocator))
	append(&names, "n.tailscale0.rx", "n.tailscale0.tx")
	dir_reset(app.dir, len(names))
	for nm, i in names {
		dir_set(app.dir, i, nm, 1)
		app.dir.vals[i] = i64(10 + (i * 37) % 90)
	}
	tracks_sync(app.tracks, app.dir.names)
	tinfo_set(&app.info, tprintf("%sif.tailscale0=tailscale\n", tinfo_text(&app.info)))
	scr_resize(&app.scr, 200, 55)
	for sty in ([2]Tui_Style{.Btop, .Classic}) {
		app.style = sty
		for lvl in 0 ..< 3 {
			tui_privacy = lvl
			scr_clear(&app.scr)
			app_draw(app)
			testing.expect_value(t, screen_has(&app.scr, "tailscale"), lvl < 2)
			testing.expect_value(t, screen_has(&app.scr, "vpn ▼"), lvl >= 2)
		}
	}
}

@(test)
test_jobs_view_says_why_there_are_no_jobs :: proc(t: ^testing.T) {
	context.allocator = runtime.heap_allocator()
	s: Screen
	scr_resize(&s, 100, 6)
	v: Jobs_View
	jobs_init(&v)
	v.have = true
	scr_clear(&s)
	jobs_draw(&v, &s, "mac", true, false)
	testing.expect(t, screen_has(&s, "does not track agent-coord jobs (an older version)"))
	testing.expect(t, !screen_has(&s, "no agent-coord jobs running"))
	v.off = true
	scr_clear(&s)
	jobs_draw(&v, &s, "mac", true, false)
	testing.expect(t, screen_has(&s, "job tracking is off on this host"))
	v.off = false
	scr_clear(&s)
	jobs_draw(&v, &s, "mac", true, nil)
	testing.expect(t, screen_has(&s, "loading"))
	scr_clear(&s)
	jobs_draw(&v, &s, "gpu-box", true, true)
	testing.expect(t, screen_has(&s, "no agent-coord jobs running"))
	// no state.json: agent-coord is not installed (an answer without the key: found)
	na := `{"live":[],"done":[],"agent_coord":false}`
	jobs_on_jobs(&v, transmute([]u8)na)
	scr_clear(&s)
	jobs_draw(&v, &s, "gpu-box", true, true)
	testing.expect(t, screen_has(&s, "agent-coord not found on this host"))
	testing.expect(t, !screen_has(&s, "no agent-coord jobs running"))
	old := `{"live":[],"done":[]}`
	jobs_on_jobs(&v, transmute([]u8)old)
	scr_clear(&s)
	jobs_draw(&v, &s, "gpu-box", true, true)
	testing.expect(t, screen_has(&s, "no agent-coord jobs running"))
}
