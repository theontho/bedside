package tui

import (
	"encoding/binary"
	"fmt"
	"math"
	"math/rand"
	"strings"
	"testing"

	"vitals/internal/codec"
	"vitals/internal/config"
	"vitals/internal/proto"
	"vitals/internal/series"
)

func TestBraille(t *testing.T) {
	cases := []struct {
		l, r int
		d    gdir
		want rune
	}{{0, 0, dirUp, 0x2800}, {4, 4, dirUp, 0x28FF}, {4, 4, dirDown, 0x28FF}, {1, 0, dirUp, 0x2840},
		{0, 1, dirUp, 0x2880}, {1, 1, dirUp, 0x28C0}, {1, 1, dirDown, 0x2809}, {4, 0, dirUp, 0x2847}, {2, 3, dirUp, 0x28F4}}
	for _, c := range cases {
		if got := cell(c.l, c.r, c.d); got != c.want {
			t.Errorf("cell(%d,%d)=%x want %x", c.l, c.r, got, c.want)
		}
	}
	if level(0, false, 100, 2) != 0 || level(0, true, 100, 2) != 0 || level(0.1, true, 100, 2) != 1 ||
		level(50, true, 100, 2) != 4 || level(250, true, 100, 2) != 8 {
		t.Error("level")
	}
	for _, c := range [][2]float64{{0, 1}, {1, 1}, {1001, 2000}, {3.3e6, 5e6}, {0.31, 0.5}} {
		if niceTop(c[0]) != c[1] {
			t.Errorf("niceTop(%v)=%v", c[0], niceTop(c[0]))
		}
	}
	if gradient(0) != InkRGB(0x77, 0xca, 0x9b) || gradient(0.5) != InkRGB(0xcb, 0xc0, 0x6c) ||
		gradient(-3) != gradient(0) || gradient(7) != gradient(1) || gradient(0.5001) != gradient(0.5) {
		t.Error("gradient")
	}
}

func TestGraphDraw(t *testing.T) {
	var s Screen
	s.Resize(10, 6)
	s.Clear()
	vals := Slice{0, 25, 50, 100, float32(math.NaN()), 75}
	gdraw(&s, 2, 1, 3, 2, vals, gopt())
	o := gopt()
	o.dir, o.color = dirDown, byValue
	gdraw(&s, 2, 3, 3, 2, vals, o)
	if s.Clipped != 0 {
		t.Fatal("clipped")
	}
	if s.Back[2*10+2].Ch != cell(0, 2, dirUp) || s.Back[1*10+2].Ch != ' ' || s.Back[2*10+3].Ch != cell(4, 4, dirUp) ||
		s.Back[1*10+3].Ch != cell(0, 4, dirUp) || s.Back[3*10+2].Ch != cell(0, 2, dirDown) {
		t.Error("graph cells")
	}
}

func TestSgr(t *testing.T) {
	if to256(0, 0, 0) != 16 || to256(255, 255, 255) != 231 || to256(255, 0, 0) != 196 || to256(0, 255, 0) != 46 || to256(128, 128, 128) != 244 {
		t.Error("to256")
	}
	saved := colorMode
	defer func() { colorMode = saved }()
	colorMode = modeTruecolor
	if got := string(sgr(nil, Style{Fg: InkRGB(1, 2, 3), Bg: InkIdx(236), Bold: true})); got != "\x1b[0;1;38;2;1;2;3;48;5;236m" {
		t.Errorf("sgr %q", got)
	}
	colorMode = modeX256
	if got := string(sgr(nil, Style{Fg: InkRGB(255, 0, 0)})); got != "\x1b[0;38;5;196m" {
		t.Errorf("sgr %q", got)
	}
	if got := string(sgr(nil, fgc(ColRed))); got != "\x1b[0;31m" {
		t.Errorf("sgr %q", got)
	}
	var s Screen
	s.Resize(10, 2)
	s.Clear()
	s.Text(0, 0, "hello", bold, 10)
	if len(s.Render()) < 20 {
		t.Error("first frame")
	}
	s.Clear()
	s.Text(0, 0, "hello", bold, 10)
	if len(s.Render()) != 0 {
		t.Error("unchanged frame wrote")
	}
}

func TestTheme(t *testing.T) {
	if c, _ := parseColor("#2d353b"); c != InkRGB(0x2d, 0x35, 0x3b) {
		t.Error("hex")
	}
	if c, _ := parseColor("#60"); c != InkRGB(0x60, 0x60, 0x60) {
		t.Error("grey")
	}
	if c, _ := parseColor("10 20 30"); c != InkRGB(10, 20, 30) {
		t.Error("dec")
	}
	if _, ok := parseColor(""); ok {
		t.Error("empty")
	}
	th := defaultTheme
	parseTheme(&th, "# c\ntheme[main_bg]=\"#2d353b\"\ntheme[cpu_box]=\"#d699b6\"\ntheme[cpu_start]=\"#83c092\"\ntheme[cpu_mid]=\"#7fbbb3\"\ntheme[cpu_end]=\"#d699b6\"\ntheme[temp_start]=\"#000000\"\ntheme[temp_mid]=\"\"\ntheme[temp_end]=\"#ffffff\"\ntheme[used_start]=\"#a7c080\"\ntheme[used_mid]=\"\"\ntheme[used_end]=\"\"")
	if th.MainBg != InkRGB(0x2d, 0x35, 0x3b) || th.Cpu.M != InkRGB(0x7f, 0xbb, 0xb3) || th.Temp.M != InkRGB(0x80, 0x80, 0x80) ||
		th.Used.S != th.Used.E || th.NetBox != defaultTheme.NetBox {
		t.Error("parseTheme")
	}
	o := defaultBOpts()
	name, _ := parseConf(&o, "color_theme = \"current\"\ntheme_background = false\nshow_coretemp = false\nupdate_ms = 1500")
	if name != "current" || o.Background || !o.Rounded || o.Coretemp || o.UpdateMs != 1500 {
		t.Error("parseConf")
	}
}

func TestPlanTiles(t *testing.T) {
	for _, sz := range [][2]int{{200, 55}, {160, 50}, {120, 40}, {80, 30}, {40, 60}, {60, 40}, {40, 24}} {
		for _, hp := range [][2]bool{{true, true}, {false, true}, {false, false}} {
			p := bplanFor(sz[0], sz[1], hp[0], hp[1])
			cover := make([]int, 200*60)
			for _, r := range []Rect{p.cpu, p.mem, p.disks, p.net, p.gpu, p.pwr} {
				if r.h == 0 {
					continue
				}
				if r.w < 4 || r.h < 3 || r.x+r.w > sz[0] || r.y+r.h > p.footerY {
					t.Fatalf("rect %v at %v", r, sz)
				}
				for y := r.y; y < r.y+r.h; y++ {
					for x := r.x; x < r.x+r.w; x++ {
						cover[y*200+x]++
					}
				}
			}
			for y := 0; y < p.footerY; y++ {
				for x := 0; x < sz[0]; x++ {
					if cover[y*200+x] != 1 {
						t.Fatalf("cover %v %v at %d,%d", sz, hp, x, y)
					}
				}
			}
		}
	}
	if bplanFor(200, 55, true, true).kind != kWide || bplanFor(120, 40, true, true).kind != kMedium || bplanFor(80, 30, true, true).kind != kNarrow {
		t.Error("kinds")
	}
}

func TestFormatting(t *testing.T) {
	eq := func(a, b string) {
		t.Helper()
		if a != b {
			t.Errorf("%q != %q", a, b)
		}
	}
	eq(rateStr(1.21*1048576), "1.21 MiB/s")
	eq(rateStr(512), "512 B/s")
	eq(mbps(1.25e6), "10.0 Mbps")
	eq(uptimeStr(7*86400+15*3600+28*60+5), "up 7d 15:28")
	eq(uptimeStr(300), "up 00:05")
	eq(rateStr(niceRate(9.54*1048576)), "10.0 MiB/s")
	eq(rateStr(niceRate(0)), "1.00 KiB/s")
	eq(rateStr(niceRate(300*1024)), "500 KiB/s")
	eq(rateStr(niceRate(650*1024)), "1.00 MiB/s")
	eq(human(660, ""), "660B")
	eq(human(7.1*1024*1024*1024, ""), "7.1G")
	eq(wattsStr(9.95), "10.0W")
	z := Src{kind: srcZoom, z: []float32{1, 2, 3, 4, 5, 6, 7, 8}}
	if v, _ := z.At(4, 0); v != 2 {
		t.Error("zoom 4,0")
	}
	if v, _ := z.At(16, 15); v != 8 {
		t.Error("zoom 16,15")
	}
}

func TestLayoutSticky(t *testing.T) {
	frame := 0
	measure := func(gh int, out []int) int {
		a := []int{10, 10, 5, 5}
		b := []int{10, 9, 5, 5}
		src := a
		if frame%2 == 1 {
			src = b
		}
		for i, x := range src {
			out[i] = x + gh
		}
		return len(src)
	}
	var l Layout
	var h [16]int
	key := LayoutKey{w: 160, h: 50, np: 4}
	l.plan(key, 50, 2, measure, h[:])
	side0, gh0 := l.side, l.gh
	frame = 1
	var fresh Layout
	fresh.plan(key, 50, 2, measure, h[:])
	if fresh.side == side0 {
		t.Fatal("precondition")
	}
	for i := 0; i < 20; i++ {
		frame = i
		l.plan(key, 50, 2, measure, h[:])
		if l.side != side0 || l.gh != gh0 {
			t.Fatal("moved")
		}
	}
	l.plan(key, 2+15+2*gh0-2, 2, measure, h[:])
	if l.side != side0 || l.gh >= gh0 {
		t.Fatal("shrink")
	}
}

// fakeApp mirrors btop.zig's test app.
func fakeApp(mac bool) *App {
	a := newApp(config.Default())
	a.hosts = []config.Host{{Name: "local", Addr: "/nonexistent"}}
	names := []string{"cpu", "load1", "load5", "load15", "cpu.mhz", "t.cpu", "mem.total", "mem.used", "mem.avail", "mem.cache", "mem.free", "mem.app", "mem.wired", "mem.comp", "swap.total", "swap.used", "g0.u", "g0.mem", "g0.memt", "g0.t", "g0.pw", "p.pkg", "d.nvme0n1.u", "d.nvme0n1.r", "d.nvme0n1.w", "d.sda.u", "d.sda.r", "d.sda.w", "fs.root.used", "fs.root.size", "fs.models.used", "fs.models.size", "n.eno1.rx", "n.eno1.tx", "n.eno1.rxtot", "n.eno1.txtot"}
	nc := 12
	if mac {
		nc = 10
	}
	for i := 0; i < nc; i++ {
		names = append(names, fmt.Sprintf("c.%d", i))
	}
	a.dir.reset(len(names))
	for i, n := range names {
		a.dir.set(i, n, 1)
		a.dir.vals[i] = int64(10 + (i*37)%90)
	}
	a.tracks.sync(a.dir.names)
	if mac {
		a.info.set([]byte("host=mac\nos=macos\njobs=1\ncpu=Apple M1 Pro\ncores=10\ncores.e=2\nboot=1700000000\ngpu.m0=Apple M1 Pro GPU\nif.eno1=ether\naddr.eno1=192.168.1.5\n"))
	} else {
		a.info.set([]byte("host=gpu-box\nos=linux\njobs=1\ncpu=Ryzen 5 5600X 6-Core\ncores=12\nboot=1700000000\ngpu.g0=RTX 3090\nif.eno1=ether\naddr.eno1=192.168.1.5\nfs.root.dev=nvme0n1\nfs.models.dev=sda\n"))
	}
	for i := 0; i < 700; i++ {
		a.hCpu.push(some(float64(i % 100)))
		a.hRx.push(some(float64((i * 7919) % 5_000_000)))
		a.hTx.push(some(float64((i * 104729) % 800_000)))
		a.tracks.push(a.dir)
	}
	a.style = styleBtop
	a.haveData = true
	return a
}

var testSizes = [][2]int{{200, 55}, {160, 50}, {120, 40}, {80, 30}, {40, 60}, {60, 40}, {100, 24}, {150, 24},
	{200, 10}, {160, 12}, {120, 16}, {100, 8}, {60, 20}, {48, 6}, {24, 50}, {34, 40}, {16, 30}, {30, 12}, {120, 4}, {80, 3}, {20, 2}}

func TestBtopInsideBoxes(t *testing.T) {
	for _, mac := range []bool{false, true} {
		a := fakeApp(mac)
		for _, sz := range testSizes {
			a.scr.Resize(sz[0], sz[1])
			a.scr.Clear()
			a.scr.Clipped = 0
			btopDraw(a)
			if a.scr.Clipped != 0 {
				t.Errorf("clipped at %v mac=%v: %d", sz, mac, a.scr.Clipped)
			}
			want := rune(0x256D)
			if sz[0] < bareBelow && sz[1] >= 6 && bplanFor(sz[0], sz[1], false, true).kind == kNarrow {
				want = 0x2500
			}
			if sz[1] >= 6 && a.scr.Back[0].Ch != want {
				t.Errorf("corner at %v: %x", sz, a.scr.Back[0].Ch)
			}
			if sz[1] >= 6 && sz[0] >= bareBelow && a.scr.Back[(sz[1]-1)*sz[0]].Ch == ' ' {
				t.Errorf("last row empty at %v", sz)
			}
		}
	}
}

func TestBoxesDoNotMove(t *testing.T) {
	a := fakeApp(false)
	a.scr.Resize(160, 50)
	first := make([]bool, 160*50)
	for fr := 0; fr < 12; fr++ {
		for i := range a.dir.vals {
			if (i+fr)%5 == 0 {
				a.dir.vals[i] = series.Missing
			} else {
				a.dir.vals[i] = int64(5 + (i*13+fr*29)%95)
			}
		}
		a.scr.Clear()
		a.scr.Clipped = 0
		btopDraw(a)
		if a.scr.Clipped != 0 {
			t.Fatal("clipped")
		}
		for i, c := range a.scr.Back {
			corner := c.Ch == 0x256D || c.Ch == 0x256F
			if fr == 0 {
				first[i] = corner
			} else if first[i] != corner {
				t.Fatalf("frame %d moved", fr)
			}
		}
	}
}

func screenHas(s *Screen, needle string) bool {
	for y := 0; y < s.H; y++ {
		var b strings.Builder
		for x := 0; x < s.W; x++ {
			b.WriteRune(s.Back[y*s.W+x].Ch)
		}
		if strings.Contains(b.String(), needle) {
			return true
		}
	}
	return false
}

func TestLoadingMessages(t *testing.T) {
	a := fakeApp(false)
	a.scr.Resize(120, 40)
	a.haveData = false
	dummy := &fconn{eof: true, done: make(chan struct{})}
	for _, sty := range []styleKind{styleBtop, styleClassic} {
		for _, jobs := range []bool{false, true} {
			for _, conning := range []bool{true, false} {
				a.style, a.showJobs, a.connecting = sty, jobs, conning
				a.conn = nil
				if !conning {
					a.conn = dummy
				}
				a.jobs.have = false
				a.connectNs = sysMono()
				a.scr.Clipped = 0
				a.draw()
				if a.scr.Clipped != 0 {
					t.Error("clipped")
				}
				want := "loading…"
				if conning {
					want = "connecting to local"
				}
				if !screenHas(&a.scr, want) || screenHas(&a.scr, "no agent-coord jobs running") || screenHas(&a.scr, "n/a") {
					t.Errorf("style %v jobs %v conning %v", sty, jobs, conning)
				}
			}
		}
	}
	a.conn = dummy
	a.connecting, a.showJobs = false, false
	a.connectNs = sysMono()
	real := sysMono
	sysMono = func() uint64 { return real() + 11_000_000_000 }
	a.draw()
	sysMono = real
	if !screenHas(&a.scr, "still waiting for data from local") {
		t.Error("slow")
	}
	a.conn = nil
}

func TestHostSwitchCache(t *testing.T) {
	a := fakeApp(false)
	a.hosts = append(a.hosts, config.Host{Name: "nas", Addr: "/nonexistent"})
	a.scr.Resize(160, 50)
	a.loaded = 0
	a.jobs.onJobs([]byte(`{"live":[{"label":"train-on-A","lease":"L1"}],"done":[]}`))
	a.conn = &fconn{eof: true, done: make(chan struct{})}
	defer func() { a.conn = nil }()
	for _, sty := range []styleKind{styleBtop, styleClassic} {
		for _, jobs := range []bool{false, true} {
			a.style, a.showJobs = sty, jobs
			a.hostI = 1
			if _, ok := a.switchState(); ok {
				t.Fatal("B restored")
			}
			a.draw()
			if screenHas(&a.scr, "gpu-box") || screenHas(&a.scr, "train-on-A") || screenHas(&a.scr, "Ryzen") || !screenHas(&a.scr, "loading…") || !screenHas(&a.scr, "nas") {
				t.Fatalf("B shows A (%v %v)", sty, jobs)
			}
			a.hostI = 0
			if _, ok := a.switchState(); !ok {
				t.Fatal("A not restored")
			}
			a.draw()
			if !screenHas(&a.scr, "gpu-box") || !screenHas(&a.scr, "cached 0s ago") {
				t.Fatal("A cached")
			}
			if jobs && !screenHas(&a.scr, "train-on-A") {
				t.Fatal("A jobs")
			}
			var b codec.Buf
			b.I64(1)
			b.U16(uint16(len(a.dir.vals)))
			for _, v := range a.dir.vals {
				b.I32(int32(v))
			}
			if err := a.onLive(b.B); err != nil {
				t.Fatal(err)
			}
			a.jobs.onJobs(append([]byte(nil), a.jobs.raw...))
			a.draw()
			if screenHas(&a.scr, "cached") {
				t.Fatal("still cached")
			}
		}
	}
}

func TestPrivacy(t *testing.T) {
	a := fakeApp(false)
	defer func() { privacy = 0 }()
	for _, sty := range []styleKind{styleBtop, styleClassic} {
		a.style = sty
		for _, sz := range [][2]int{{200, 55}, {120, 40}, {60, 40}, {160, 12}} {
			a.scr.Resize(sz[0], sz[1])
			for lvl := 0; lvl < 3; lvl++ {
				privacy = lvl
				a.draw()
				if lvl == 0 && sty == styleBtop && sz[0] == 200 && (!screenHas(&a.scr, "gpu-box") || !screenHas(&a.scr, "Ryzen")) {
					t.Error("names missing")
				}
				if lvl >= 1 && (screenHas(&a.scr, "gpu-box") || screenHas(&a.scr, "192.168")) {
					t.Errorf("level 1 leak %v %v", sty, sz)
				}
				if lvl >= 2 && (screenHas(&a.scr, "Ryzen") || screenHas(&a.scr, "RTX") || screenHas(&a.scr, "models") || screenHas(&a.scr, "nvme")) {
					t.Errorf("level 2 leak %v %v", sty, sz)
				}
			}
		}
	}
}

func TestFleetLayout(t *testing.T) {
	hosts := []config.Host{{Name: "local", Addr: "/nonexistent"}, {Name: "gpu-box", Addr: "127.0.0.1:1"}, {Name: "nas", Addr: "127.0.0.1:2"}, {Name: "away", Addr: "127.0.0.1:3"}}
	f := newFleet(hosts)
	fake := func(h *FHost, kind byte) {
		if kind == 'x' {
			h.state = fsDown
			h.reconnectAtNs = sysMono() + 4_000_000_000
			return
		}
		names := []string{"cpu", "load1", "t.cpu", "mem.total", "mem.used", "mem.free", "mem.app", "mem.wired", "mem.comp", "mem.cache", "g0.u", "g0.mem", "g0.memt", "g0.t", "g0.pw", "g0.pl", "p.pkg", "d.nvme0n1.u", "n.eno1.rx", "n.eno1.tx"}
		h.dir.reset(len(names))
		for k, n := range names {
			h.dir.set(k, n, 1)
			h.dir.vals[k] = int64(5 + (k*37)%90)
		}
		h.dir.vals[3] = 64000
		if kind == 'g' {
			h.info.set([]byte("host=gpu-box\ncpu=Ryzen 5 5600X 6-Core\ngpu.g0=RTX 3090\nif.eno1=ether\ninterval=1\n"))
		} else {
			h.info.set([]byte("host=nas\ncpu=Ryzen 3 PRO 5350GE\nif.eno1=ether\n"))
		}
		h.have = true
		h.liveSeen = true
		h.state = fsLive
		h.lastFrameNs = sysMono()
		for i := 0; i < 300; i++ {
			pushFHist(h)
		}
	}
	fake(f.hosts[0], 'g')
	fake(f.hosts[1], 'g')
	f.hosts[1].info.set([]byte("host=gpu-box2\ngpu.g0=RTX 3090\n"))
	fake(f.hosts[2], 'n')
	fake(f.hosts[3], 'x')
	var s Screen
	for _, sz := range [][2]int{{200, 55}, {120, 40}, {80, 24}, {40, 60}, {60, 40}, {30, 20}, {20, 5}, {160, 12}, {100, 10}} {
		s.Resize(sz[0], sz[1])
		s.Clear()
		s.Clipped = 0
		f.draw(&s, "", nil)
		if s.Clipped != 0 {
			t.Errorf("fleet clipped at %v: %d", sz, s.Clipped)
		}
	}
	g := newFleet([]config.Host{{Name: "local", Addr: "/x"}, {Name: "mac", Addr: "/y"}})
	g.hosts[0].info.set([]byte("host=MacBookPro\n"))
	g.hosts[1].info.set([]byte("host=MacBookPro\n"))
	g.markDups()
	if g.hosts[0].dup || !g.hosts[1].dup {
		t.Error("dup")
	}
}

func TestJobsUntracked(t *testing.T) {
	var s Screen
	s.Resize(100, 6)
	v := newJobsView()
	v.have = true
	s.Clear()
	v.draw(&s, "mac", true, 0)
	if !screenHas(&s, "does not track agent-coord jobs (an older version)") || screenHas(&s, "no agent-coord jobs running") {
		t.Error("untracked")
	}
	v.off = true
	s.Clear()
	v.draw(&s, "mac", true, 0)
	if !screenHas(&s, "job tracking is off on this host") {
		t.Error("off")
	}
	v.off = false
	s.Clear()
	v.draw(&s, "mac", true, -1)
	if !screenHas(&s, "loading") {
		t.Error("unknown")
	}
	s.Clear()
	v.draw(&s, "gpu-box", true, 1)
	if !screenHas(&s, "no agent-coord jobs running") {
		t.Error("tracked")
	}
	// no state.json: agent-coord is not installed (an answer without the key: found)
	v.onJobs([]byte(`{"live":[],"done":[],"agent_coord":false}`))
	s.Clear()
	v.draw(&s, "gpu-box", true, 1)
	if !screenHas(&s, "agent-coord not found on this host") || screenHas(&s, "no agent-coord jobs running") {
		t.Error("no agent-coord")
	}
	v.onJobs([]byte(`{"live":[],"done":[]}`))
	s.Clear()
	v.draw(&s, "gpu-box", true, 1)
	if !screenHas(&s, "no agent-coord jobs running") {
		t.Error("older daemon answer")
	}
}

func TestPrivacy2ShowsTailnetTrafficAsVpn(t *testing.T) {
	a := fakeApp(false)
	defer func() { privacy = 0 }()
	// add a tailnet interface beside eno1
	names := append([]string{}, a.dir.names...)
	names = append(names, "n.tailscale0.rx", "n.tailscale0.tx")
	a.dir.reset(len(names))
	for i, n := range names {
		a.dir.set(i, n, 1)
		a.dir.vals[i] = int64(10 + (i*37)%90)
	}
	a.tracks.sync(a.dir.names)
	a.info.set([]byte("host=gpu-box\nos=linux\njobs=1\ncpu=Ryzen 5 5600X 6-Core\ncores=12\nboot=1700000000\ngpu.g0=RTX 3090\nif.eno1=ether\naddr.eno1=192.168.1.5\nfs.root.dev=nvme0n1\nfs.models.dev=sda\nif.tailscale0=tailscale\n"))
	a.scr.Resize(200, 55)
	for _, sty := range []styleKind{styleBtop, styleClassic} {
		a.style = sty
		for lvl := 0; lvl < 3; lvl++ {
			privacy = lvl
			a.scr.Clear()
			a.draw()
			if screenHas(&a.scr, "tailscale") != (lvl < 2) || screenHas(&a.scr, "vpn ▼") != (lvl >= 2) {
				t.Errorf("style %v privacy %d", sty, lvl)
			}
		}
	}
}

// ---------------------------------------------------------------- hostile input

func dirPayload(names ...string) []byte {
	var b codec.Buf
	b.U32(1)
	b.U16(uint16(len(names)))
	for _, n := range names {
		proto.Str16(&b, n)
		b.U32(1)
	}
	return b.B
}

func drawAll(t *testing.T, a *App) {
	t.Helper()
	for _, sty := range []styleKind{styleBtop, styleClassic} {
		for _, z := range []bool{false, true} {
			a.style = sty
			a.mode = modeLive
			if z {
				a.mode = modeD1
			}
			for _, sz := range testSizes {
				a.scr.Resize(sz[0], sz[1])
				a.draw()
			}
		}
	}
	a.showJobs = true
	a.draw()
	a.showJobs = false
	a.mode = modeLive
}

func TestHostileFrames(t *testing.T) {
	a := fakeApp(false)
	// truncated directory: only its whole entries are kept (as Zig does)
	full := dirPayload("cpu", "n.rx", "d.u", "fs.size", "n..rx", "c.0", "gpu.x")
	if err := a.onDirectory(full[:len(full)-3]); err == nil {
		t.Error("truncated D accepted")
	}
	if len(a.dir.names) != 6 || a.dir.names[0] != "cpu" || a.dir.has("gpu.x") || !a.dir.has("c.0") {
		t.Errorf("cut directory: %q", a.dir.names)
	}
	// a cut header changes nothing
	if err := a.onDirectory(full[:5]); err == nil || len(a.dir.names) != 6 {
		t.Error("cut header")
	}
	// names that index past their ends in Zig
	if err := a.onDirectory(dirPayload("cpu", "n.rx", "n.tx", "d.u", "fs.size", "n..rx", "n.rxtot", "c.0", "t.c.0", "g0.thr", "g0.sm", "batt", "ac", "mem.total", "d..u")); err != nil {
		t.Fatal(err)
	}
	var b codec.Buf
	b.I64(math.MaxInt64)
	b.U16(15)
	for i := 0; i < 15; i++ {
		b.I32(int32(-2147483647 + i))
	}
	if err := a.onLive(b.B); err != nil {
		t.Fatal(err)
	}
	a.info.set([]byte("host=x\ninterval=1e300\nboot=-1e300\ncores.e=1e300\ncores=-5\ngpu.=bad\ngpu.g0=ok\nprice_per_kwh=1e308\nif.rx=ether\n"))
	drawAll(t, a)
	// result frame near the end of time, with zoom
	var r codec.Buf
	r.I64(math.MaxInt64 - 5)
	r.U32(math.MaxUint32)
	r.U32(3)
	proto.Str16(&r, "raw")
	r.U16(1)
	proto.Str16(&r, "cpu")
	r.U32(0)
	for i := 0; i < 3; i++ {
		for k := 0; k < 4; k++ {
			r.I32(int32(-1 - i*k))
		}
	}
	a.onResult(r.B)
	if a.z.n != 3 {
		t.Fatal("result")
	}
	drawAll(t, a)
	// huge bucket count with no series must not hang
	var r2 codec.Buf
	r2.I64(0)
	r2.U32(1)
	r2.U32(math.MaxUint32)
	proto.Str16(&r2, "x")
	r2.U16(0)
	a.onResult(r2.B)
	// jobs with negative and huge values
	a.jobs.onJobs([]byte(`{"live":[{"label":"x","res_cores":-1,"wall":1e300,"spark":[-5,1e308,-1e308,3],"now":{"cpu":-3,"w":1e400}}],"done":[{"end":1e300,"wall":-1,"res_cores":2,"cores_p95":9}]}`))
	if !a.jobs.have {
		t.Fatal("jobs not parsed")
	}
	a.info.set([]byte("host=x\njobs=1\n"))
	a.conn = &fconn{eof: true, done: make(chan struct{})}
	a.showJobs = true
	for _, sz := range testSizes {
		a.scr.Resize(sz[0], sz[1])
		a.draw()
	}
	a.conn = nil
	// garbage frames
	for _, p := range [][]byte{nil, {1}, {1, 2, 3, 4, 5, 6, 7, 8, 9, 10}} {
		_ = a.onLive(p)
		_ = a.onDirectory(p)
		a.onResult(p)
		a.jobs.onJobs(p)
	}
	// corrupt frame length
	c := &fconn{done: make(chan struct{})}
	hdr := make([]byte, 4)
	binary.LittleEndian.PutUint32(hdr, 0)
	c.in = hdr
	if _, err := c.poll(); err == nil {
		t.Error("zero-length frame accepted")
	}
}

func TestZoomOption(t *testing.T) {
	// --zoom past the last mode is ignored (Zig panics on the enum)
	for _, z := range []int{5, 9, 255} {
		o := Options{Zoom: z}
		if o.Zoom > 0 && o.Zoom < len(modeSpan) {
			t.Fatal("accepted")
		}
	}
}

func TestUcut(t *testing.T) {
	for _, c := range []struct {
		s    string
		n    int
		want string
	}{{"abc", 2, "ab"}, {"€€€", 2, "€€"}, {"€", 9, "€"}, {"a\xe2\x82", 3, "a"}, {"\x80\x80x", 2, "\x80\x80"}, {"abc", 0, ""}} {
		if got := ucut(c.s, c.n); got != c.want {
			t.Errorf("ucut(%q, %d) = %q", c.s, c.n, got)
		}
	}
	// invalid UTF-8 shows U+FFFD per bad byte
	var s Screen
	s.Resize(8, 1)
	s.Clear()
	if n := s.Text(0, 0, "a\xe2\x82", plain, 8); n != 3 {
		t.Errorf("cells %d", n)
	}
	if n := s.Text(3, 0, "\x80\xc3\xa9", plain, 8); n != 2 {
		t.Errorf("cells %d", n)
	}
	for i := 1; i < 4; i++ {
		if s.Back[i].Ch != 0xFFFD {
			t.Errorf("cell %d %q", i, s.Back[i].Ch)
		}
	}
	if s.Back[4].Ch != 0xE9 {
		t.Error("é")
	}
	// " · jobs" follows the host name by columns
	v := newJobsView()
	s.Resize(40, 4)
	s.Clear()
	v.draw(&s, "h\u00f6st", true, 1)
	if s.Back[4].Ch != ' ' || s.Back[5].Ch != 0xB7 {
		t.Errorf("jobs title %q %q", s.Back[4].Ch, s.Back[5].Ch)
	}
	if got := clockStr(math.MaxInt64); got != clockStr(253_402_300_799-86400) {
		t.Error("clock clamp")
	}
}

// Zig's "TUI survives truncated and mutated frames (fuzz)".
func TestFuzzFrames(t *testing.T) {
	a := fakeApp(false)
	hostile := []string{"cpu", "mem.used", "mem.total", "n.rx", "n.tx", "n.rxtot", "n.txtot", "d.u", "d.r", "d.w",
		"fs.size", "fs.used", "fs..size", "g0.thr", "g0.u", "g0.pw", "g0.t", "c.", "c.0", "c.99999999999",
		"", "n.", "d.", "p.sys", "p.cpu", "load1", "swap.total", "swap.used", "t.cpu", "\xc3",
		"cpu.mhz", "n.e\xc3\xa9.rx", "d.\xe2\x82.u", "fs.\xc3.size", "a0.u", "m0.u", "mem.avail"}
	var l codec.Buf
	l.I64(1_800_000_000)
	l.U16(uint16(len(a.dir.vals)))
	for _, v := range a.dir.vals {
		l.I32(int32(max(min(v, math.MaxInt32), math.MinInt32)))
	}
	var r codec.Buf
	r.I64(1_800_000_000)
	r.U32(60)
	r.U32(16)
	proto.Str16(&r, "raw")
	r.U16(12)
	for _, n := range a.dir.names[:12] {
		proto.Str16(&r, n)
		r.U32(1)
		for i := 0; i < 16; i++ {
			for _, x := range []int32{1, 50, 50, 50} {
				r.I32(x)
			}
		}
	}
	type fr struct {
		ty byte
		p  []byte
	}
	base := []fr{{'D', dirPayload(a.dir.names...)}, {'D', dirPayload(hostile...)}, {'L', l.B}, {'R', r.B},
		{'I', []byte("host=gpu-box\nos=linux\njobs=1\ncpu=Ryzen\ncores=12\ncores.e=2\nboot=1700000000\ninterval=1\ngpu.g0=RTX\nif.eno1=ether\n")},
		{'I', []byte("host=h\xc3\xa9\xc3\xa9\xc3\nos=linux\njobs=1\ninterval=1e300\nboot=-1e300\ncores=12\ncores.e=99\ngpu.=x\ngpu.g0=\xe2\x82\xac\xe2\x82\ncpu=\xe2\x82\xac\nif.=ether\nif.e\xc3\xa9=ether\n")},
		{'J', []byte(`{"live":[{"label":"a","lease":"L","wall":100,"res_cores":4,"spark":[1,2,3],"now":{"cpu":2,"mem":100,"w":50}}],"done":[{"label":"c","end":1800000000,"wall":60}]}`)},
		{'J', []byte(`{"live":[{"label":"a","wall":1e300,"res_cores":-5,"spark":[-1,-1e30,1e30,0,5,-0.5],"now":{"cpu":-1e300,"mem":1e300}}],"done":[{"label":"c","end":1e300,"wall":1e300},{"end":-9.3e18},{"end":1e999}]}`)},
	}
	rnd := rand.New(rand.NewSource(0x5eed))
	sizes := [][2]int{{160, 50}, {100, 30}, {60, 20}, {30, 10}}
	modes := []zmode{modeLive, modeH1, modeD1}
	ext := []uint64{0, math.MaxUint64, 1 << 63, 1<<63 - 1, 0x80000000, 0x7fffffff, 0xffff}
	for it := 0; it < 2500; it++ {
		f := base[rnd.Intn(len(base))]
		p := append([]byte(nil), f.p...)
		switch rnd.Intn(4) {
		case 0:
			p = p[:rnd.Intn(len(p)+1)]
		case 1:
			for k := 0; k < 1+rnd.Intn(8) && len(p) > 0; k++ {
				p[rnd.Intn(len(p))] ^= 1 << rnd.Intn(8)
			}
		case 2:
			if len(p) >= 8 {
				binary.LittleEndian.PutUint64(p[rnd.Intn(len(p)-7):], ext[rnd.Intn(len(ext))])
			}
		default:
			for k := 0; k < 1+rnd.Intn(4) && len(p) > 0; k++ {
				p[rnd.Intn(len(p))] = byte(rnd.Intn(256))
			}
		}
		switch f.ty {
		case 'D':
			_ = a.onDirectory(p)
		case 'L':
			_ = a.onLive(p)
		case 'I':
			a.info.set(p)
		case 'J':
			a.jobs.onJobs(p)
		case 'R':
			a.onResult(p)
		}
		if it%5 == 0 {
			sz := sizes[rnd.Intn(len(sizes))]
			a.scr.Resize(sz[0], sz[1])
			a.style = styleBtop
			if rnd.Intn(2) == 0 {
				a.style = styleClassic
			}
			a.showJobs = rnd.Intn(4) == 0
			a.mode = modes[rnd.Intn(len(modes))]
			a.scr.Clear()
			a.draw()
		}
	}
	a.mode = modeLive
}
