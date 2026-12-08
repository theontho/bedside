package tui

import (
	"fmt"
	"os"
	"strings"
	"testing"

	"vitals/internal/config"
	"vitals/internal/procs"
)

// fakePanels gives a fake app the process and sensors boxes: the info keys
// a new daemon sends and one answer of each (btop.zig fakePanels).
func fakePanels(a *App) {
	a.info.set([]byte(a.info.text + "procs=cpu,mem,disk,energy\nsensors=1\n"))
	var b strings.Builder
	b.WriteString("sort=cpu\nkeys=cpu,mem,disk,energy\nenergy=est\nprocs=412\nunreadable=37\nwindow=2.00\n\n")
	for i := 0; i < 60; i++ {
		fmt.Fprintf(&b, "%d\tsecretuser\t%d.5\t%d\t%d\t%d\t-\t-\t%d.25\tsshd-session\t/usr/sbin/sshd-session --token=hunter2 -D\n", 1000+i, 99-i, (60-i)*1048576, i*4096, i*512, i%7)
	}
	a.pv.onProcs([]byte(b.String()))
	a.pv.onSensors([]byte("t=1\n\ncpu\tk10temp Tctl\tC\t71.50\t95\ncpu\tk10temp Tccd1\tC\t68.00\ngpu\tRTX 3090 temperature\tC\t55\ndrives\tnvme0 Composite\tC\t41.85\t84.85\n" +
		"board\tgigabyte_wmi temp1\tC\t38\nfans\tnct6798 fan2\trpm\t1203\t2400\nvoltage\tnct6798 in0\tV\t1.218\npower\tCPU package\tW\t45.20\n" +
		"battery\tCharge\t%\t80\t100\nbattery\tState\t\tcharging\nbattery\tTime to full\tmin\t75\nother\tacpitz temp1\tC\t16.80\n"))
}

func rowText(s *Screen, y int) string {
	var b strings.Builder
	for x := 0; x < s.W; x++ {
		b.WriteRune(s.Back[y*s.W+x].Ch)
	}
	return b.String()
}

func hitOf(a *App, act Act) (Hit, bool) {
	for _, h := range a.hits.items {
		if h.act == act {
			return h, true
		}
	}
	return Hit{}, false
}

func click(a *App, x, y int) bool {
	c := a.onKeys([]byte(fmt.Sprintf("\x1b[<0;%d;%dM", x+1, y+1)))
	c = a.onKeys([]byte(fmt.Sprintf("\x1b[<0;%d;%dm", x+1, y+1))) || c
	a.draw()
	return c
}

func TestParseKeys(t *testing.T) {
	if k, n := parseKey([]byte("\x1bOQq")); k.kind != kSs3 || k.b != 'Q' || n != 3 {
		t.Fatal(k, n)
	}
	if k, n := parseKey([]byte("\x1b[1;2Cx")); n != 6 || k.params != "1;2" || k.final != 'C' {
		t.Fatal(k, n)
	}
	if _, n := parseKey([]byte("\x1b[15~")); n != 5 {
		t.Fatal(n)
	}
	for _, x := range []string{"\x1b[1;", "\x1bO", "\x1b[<0;12", "\x1b[M", "\x1b[M "} {
		if k, _ := parseKey([]byte(x)); k.kind != kIncomplete {
			t.Fatalf("%q", x)
		}
	}
	if _, n := parseKey([]byte("\x1bq")); n != 2 {
		t.Fatal()
	}
	if _, n := parseKey([]byte("\x1b\x1b[C")); n != 1 {
		t.Fatal()
	}
	m := func(s string) Mouse { k, _ := parseKey([]byte(s)); return k.mouse }
	if k, n := parseKey([]byte("\x1b[<0;12;5Mq")); n != 10 || k.mouse != (Mouse{evPress, 0, 11, 4}) {
		t.Fatal(k, n)
	}
	if m("\x1b[<0;12;5m") != (Mouse{evRelease, 0, 11, 4}) || m("\x1b[<64;1;1M").ev != evWheelUp || m("\x1b[<65;1;1M").ev != evWheelDown ||
		m("\x1b[<69;1;1M").ev != evWheelDown || m("\x1b[<32;3;8M") != (Mouse{evDrag, 0, 2, 7}) || m("\x1b[<2;3;8m").ev != evRelease ||
		m("\x1b[<0;300;250M") != (Mouse{evPress, 0, 299, 249}) {
		t.Fatal("sgr")
	}
	for _, b := range []string{"\x1b[<0;1M", "\x1b[<0;1;2;3M", "\x1b[<;1;1M", "\x1b[<99999999999;1;1M"} {
		if k, n := parseKey([]byte(b)); k.kind != kIgnored || n != len(b) {
			t.Fatalf("%q", b)
		}
	}
	if k, n := parseKey([]byte("\x1b[M" + string([]byte{32, 42, 37}) + "z")); n != 6 || k.mouse != (Mouse{evPress, 0, 9, 4}) {
		t.Fatal(k)
	}
	if m("\x1b[M"+string([]byte{35, 33, 33})).ev != evRelease || m("\x1b[M"+string([]byte{97, 33, 33})).ev != evWheelDown {
		t.Fatal("legacy")
	}
}

func TestSequencesAreNotKeys(t *testing.T) {
	a := fakeApp(false)
	a.hosts = append(a.hosts, config.Host{Name: "two", Addr: "/nonexistent-2"}, config.Host{Name: "five", Addr: "/nonexistent-5"})
	p0 := privacy
	defer func() { privacy = p0 }()
	for _, seq := range []string{"\x1bOP", "\x1bOQ", "\x1bOS", "\x1b[1;2C", "\x1b[1;5C", "\x1b[15~", "\x1b[2~", "\x1b[1;2D"} {
		a.onKeys([]byte(seq))
		if privacy != p0 || a.quit || a.hostI != 0 || a.mode != modeLive || a.netSync {
			t.Fatalf("%q", seq)
		}
	}
	a.onKeys([]byte("\x1b[1;"))
	a.onKeys([]byte("2Q"))
	if a.quit || privacy != p0 {
		t.Fatal("split")
	}
	a.onKeys([]byte("\x1b[D"))
	if a.mode != modeH1 {
		t.Fatal("left")
	}
	a.mode = modeLive
	a.onKeys([]byte("\x1bOD"))
	if a.mode != modeH1 {
		t.Fatal("ss3 left")
	}
	a.onKeys([]byte("q"))
	if !a.quit {
		t.Fatal("q")
	}
}

func TestStatusCut(t *testing.T) {
	a := fakeApp(false)
	addr := "/private/var/folders/xy/" + strings.Repeat("d", 120) + "/T/vitals-parity/host-unknown/vitals.sock"
	a.setStatus("cannot connect to %s (%s); retrying in %ds (r now)", "nope", addr, 1)
	if !strings.HasSuffix(a.status, "retrying in 1s (r now)") {
		t.Fatal(a.status)
	}
	a.setStatus("cannot connect to %s", strings.Repeat("€", 300))
	if len(a.status) > statusMax || len(a.status) <= statusMax-6 || !strings.HasSuffix(a.status, "€…") {
		t.Fatal(len(a.status))
	}
}

func TestScrollBackBound(t *testing.T) {
	a := fakeApp(false)
	a.mode = modeMo1
	for i := 0; i < 1000; i++ {
		a.scroll(1)
	}
	if a.offset != a.cfg.Tiers.M15.Retention {
		t.Fatal(a.offset)
	}
	for i := 0; i < 1000; i++ {
		a.scroll(-1)
	}
	if a.offset != 0 {
		t.Fatal(a.offset)
	}
}

func TestMouseNeverKeys(t *testing.T) {
	a := fakeApp(false)
	a.hosts = append(a.hosts, config.Host{Name: "two", Addr: "/nonexistent-2"})
	p0 := privacy
	defer func() { privacy = p0 }()
	a.scr.Resize(120, 40)
	a.draw()
	// a fake clock: the reads below arrive together unless the test moves
	// it (with the real one a slow run, or a test binary younger than the
	// 100 ms the test used to subtract, decided whether the ESC was held)
	now := uint64(1_000_000_000)
	a.keyClock = func() uint64 { return now }
	rep := "\x1b[<65;21;13M"
	for cut := 1; cut < len(rep); cut++ {
		a.onKeys([]byte(rep[:cut]))
		a.onKeys([]byte(rep[cut:]))
		if len(a.keyPend) != 0 {
			t.Fatal(cut)
		}
	}
	leg := "\x1b[M" + "q2p"
	for cut := 1; cut < len(leg); cut++ {
		a.onKeys([]byte(leg[:cut]))
		a.onKeys([]byte(leg[cut:]))
	}
	burst := make([]byte, readMax)
	n := 0
	for ; n+len(rep) <= len(burst); n += len(rep) {
		copy(burst[n:], rep)
	}
	for i := n; i < len(burst); i++ {
		burst[i] = 'x'
	}
	burst[len(burst)-1] = 0x1b
	a.onKeys(burst)
	if len(a.keyPend) != 1 {
		t.Fatal("pend")
	}
	a.onKeys([]byte(rep[1:]))
	if len(a.keyPend) != 0 || a.quit || privacy != p0 || a.hostI != 0 {
		t.Fatal("burst typed")
	}
	a.onKeys([]byte("\x1b"))
	now += 2 * escJoinNs
	a.onKeys([]byte("p"))
	if privacy != (p0+1)%3 {
		t.Fatal("esc then p")
	}
}

func TestClicks(t *testing.T) {
	a := fakeApp(true)
	fakePanels(a)
	p0 := privacy
	defer func() { privacy = p0 }()
	a.scr.Resize(200, 55)
	a.draw()
	m, ok := hitOf(a, Act{actKey, 'm'})
	if !ok || m.y >= a.scr.H-1 {
		t.Fatal("no sort tag")
	}
	if !click(a, m.x+1, m.y) || a.pv.key != procs.KeyMem {
		t.Fatal("sort click")
	}
	ph, ok := hitOf(a, Act{actKey, 'p'})
	if !ok || ph.y != a.scr.H-1 || !click(a, ph.x, ph.y) || privacy != (p0+1)%3 {
		t.Fatal("privacy click")
	}
	bh, _ := hitOf(a, Act{actKey, 'b'})
	a.onKeys([]byte(fmt.Sprintf("\x1b[<0;%d;%dM\x1b[<32;%d;%dM\x1b[<0;%d;%dm", bh.x+1, bh.y+1, bh.x+1, bh.y, bh.x+1, bh.y+1)))
	if a.style != styleBtop {
		t.Fatal("drag clicked")
	}
	a.onKeys([]byte(fmt.Sprintf("\x1b[<0;%d;%dM\x1b[<0;%d;%dm", bh.x+1, bh.y+1, ph.x+1, ph.y+1)))
	if a.style != styleBtop {
		t.Fatal("two targets")
	}
	if !click(a, bh.x, bh.y) || a.style != styleClassic {
		t.Fatal("b click")
	}
	if click(a, 0, a.scr.H-1) || a.quit || click(a, a.scr.W/2, a.scr.H/2) {
		t.Fatal("non targets")
	}
}

func TestFleetScrollAndClick(t *testing.T) {
	a := fakeApp(false)
	for i := 1; i < 30; i++ {
		a.hosts = append(a.hosts, config.Host{Name: fmt.Sprintf("h%d", i), Addr: "/nonexistent-h"})
	}
	f := newFleet(a.hosts)
	a.fleet = f
	a.showFleet = true
	defer a.closeConn()
	a.scr.Resize(80, 24)
	a.draw()
	if !f.grid.scrolls() || f.scroll != 0 {
		t.Fatal("grid")
	}
	a.onKeys([]byte("\x1b[<65;10;10M"))
	if f.scroll != 1 {
		t.Fatal(f.scroll)
	}
	a.onKeys([]byte("\x1b[B"))
	if f.scroll != 2 {
		t.Fatal(f.scroll)
	}
	a.onKeys([]byte("\x1b[6~"))
	if f.scroll != 2+f.grid.vis-1 {
		t.Fatal(f.scroll)
	}
	a.onKeys([]byte("\x1b[F"))
	if f.scroll != f.grid.maxFirst() || a.onKeys([]byte("\x1b[<65;10;10M")) {
		t.Fatal("end")
	}
	a.onKeys([]byte("\x1b[H"))
	rh := f.grid.rowH(0)
	a.onKeys([]byte(fmt.Sprintf("\x1b[<0;5;%dM\x1b[<32;5;%dM\x1b[<0;5;%dm", rh+2, 2, 2)))
	if f.scroll != 1 || !a.showFleet {
		t.Fatal("drag", f.scroll)
	}
	a.draw()
	more, ok := hitOf(a, Act{actNav, navPageDown})
	if !ok || !click(a, more.x, more.y) || f.scroll != f.grid.vis {
		t.Fatal("more")
	}
	a.onKeys([]byte("\x1b[F"))
	a.draw()
	last := len(a.hosts) - 1
	card, ok := hitOf(a, Act{actHost, last})
	if !ok || !click(a, card.x+2, card.y+1) || a.showFleet || a.hostI != last {
		t.Fatal("card")
	}
}

func TestHostViewPage(t *testing.T) {
	a := fakeApp(true)
	fakePanels(a)
	for _, sz := range [][2]int{{40, 80}, {50, 100}, {200, 55}, {120, 40}, {100, 30}} {
		a.scr.Resize(sz[0], sz[1])
		a.draw()
		if a.vmax != 0 || a.onKeys([]byte("\x1b[H")) || a.onKeys([]byte("\x1b[1;2B")) {
			t.Fatal(sz)
		}
	}
	a.scr.Resize(60, 40)
	a.vscroll = 0
	a.draw()
	if a.vmax == 0 || a.vpage != 39 {
		t.Fatal(a.vmax, a.vpage)
	}
	if f := rowText(&a.scr, 39); !strings.Contains(f, "▼") || strings.Contains(f, "▲") {
		t.Fatal(f)
	}
	if !a.onKeys([]byte("\x1b[<65;5;3M")) || a.vscroll != 3 || !a.onKeys([]byte("\x1b[<64;5;3M")) || a.vscroll != 0 || a.onKeys([]byte("\x1b[<64;5;3M")) {
		t.Fatal("wheel")
	}
	a.onKeys([]byte("\x1b[F"))
	a.draw()
	if f := rowText(&a.scr, 39); a.vscroll != a.vmax || !strings.Contains(f, "▲") || strings.Contains(f, "▼") {
		t.Fatal("end")
	}
	a.onKeys([]byte("\x1b[H\x1b[1;2B"))
	if a.vscroll != 1 {
		t.Fatal(a.vscroll)
	}
	a.onKeys([]byte("\x1b[6;2~"))
	if a.vscroll != min(39, a.vmax) {
		t.Fatal(a.vscroll)
	}
	a.onKeys([]byte("\x1b[H"))
	a.draw()
	a.onKeys([]byte("\x1b[B"))
	if a.procsOnScreen || a.vscroll != 1 || a.pv.scroll != 0 {
		t.Fatal("page down")
	}
	a.onKeys([]byte("\x1b[F"))
	a.draw()
	pr, ok := hitOf(a, Act{kind: actProcs})
	if !a.procsOnScreen || !ok {
		t.Fatal("procs")
	}
	if !a.onKeys([]byte(fmt.Sprintf("\x1b[<65;%d;%dM", pr.x+3, pr.y+2))) || a.pv.scroll != 3 || a.vscroll != a.vmax {
		t.Fatal("list wheel", a.pv.scroll)
	}
	a.onKeys([]byte("\x1b[B"))
	if a.pv.scroll != 4 {
		t.Fatal()
	}
	a.onKeys([]byte("\x1b[A\x1b[A\x1b[A\x1b[A"))
	if a.pv.scroll != 0 || a.vscroll != a.vmax {
		t.Fatal()
	}
	a.onKeys([]byte("\x1b[A"))
	if a.vscroll != a.vmax-1 {
		t.Fatal()
	}
	a.onKeys([]byte("\x1b[H"))
	a.draw()
	if _, ok := hitOf(a, Act{actKey, 'm'}); ok {
		t.Fatal("hidden sort tag clickable")
	}
}

func TestPlanWithPanels(t *testing.T) {
	for _, sz := range testSizes {
		for _, o0 := range []boxOptsT{{hasPower: true, procs: true, sensors: true}, {procs: true}, {hasPower: true, sensors: true}} {
			for _, flip := range []bool{false, true} {
				o := o0
				o.flip = flip
				p := planWith(sz[0], sz[1], o)
				if p.kind == kTicker {
					continue
				}
				cover := make([]int, sz[0]*max(p.footerY, 1))
				for _, r := range []Rect{p.cpu, p.mem, p.disks, p.net, p.gpu, p.pwr, p.procs, p.sensors} {
					if r.h == 0 || r.w == 0 {
						continue
					}
					if r.w < 4 || r.h < 3 || r.x+r.w > sz[0] || r.y+r.h > p.footerY {
						t.Fatal(sz, o, r)
					}
					for y := r.y; y < r.y+r.h; y++ {
						for x := r.x; x < r.x+r.w; x++ {
							cover[y*sz[0]+x]++
						}
					}
				}
				for i := 0; i < sz[0]*p.footerY; i++ {
					if cover[i] != 1 {
						t.Fatal("cover", sz, o)
					}
				}
				on := p.procs.h > 0 || p.sensors.h > 0
				switch p.kind {
				case kWide:
					if on == flip {
						t.Fatal("wide", sz)
					}
				case kMedium:
					if on != flip {
						t.Fatal("medium", sz)
					}
				default:
					if flip && on {
						t.Fatal("flip", sz)
					}
				}
			}
		}
	}
	if planWith(60, 40, boxOptsT{hasPower: true, procs: true, sensors: true}).procs.h < 6 {
		t.Fatal("narrow procs")
	}
	if sp := planWith(200, 14, boxOptsT{hasPower: true, procs: true, sensors: true}); sp.procs.h == 0 || sp.sensors.h == 0 {
		t.Fatal("strip")
	}
}

func TestBtopPanelsInsideBoxes(t *testing.T) {
	for _, mac := range []bool{false, true} {
		for pmode := 0; pmode < 3; pmode++ {
			a := fakeApp(mac)
			if pmode > 0 {
				fakePanels(a)
			}
			a.panelsFlip = pmode == 2
			for _, sz := range testSizes {
				a.scr.Resize(sz[0], sz[1])
				a.vscroll = 0
				seenP, seenS := false, false
				for {
					a.scr.Clear()
					a.scr.Clipped = 0
					btopDraw(a)
					if a.scr.Clipped != 0 {
						t.Fatalf("clipped at %v mac=%v panels=%d scroll=%d: %d", sz, mac, pmode, a.vscroll, a.scr.Clipped)
					}
					if sz[1] >= 6 && sz[0] >= bareBelow && a.scr.Back[(sz[1]-1)*sz[0]].Ch == ' ' {
						t.Errorf("last row empty at %v", sz)
					}
					seenP = seenP || screenHas(&a.scr, "sshd-session")
					seenS = seenS || screenHas(&a.scr, "cpu")
					if a.vscroll >= a.vmax {
						break
					}
					a.vscroll = min(a.vscroll+3, a.vmax)
				}
				p := planWith(sz[0], sz[1], a.boxOpts(true))
				if p.procs.h >= 4 && p.procs.w >= 30 && !seenP {
					t.Fatalf("no process rows at %v mac=%v panels=%d", sz, mac, pmode)
				}
				if p.sensors.h >= 3 && p.sensors.w >= 24 && !seenS {
					t.Fatalf("no sensors at %v", sz)
				}
			}
		}
	}
}

func TestProcessBox(t *testing.T) {
	a := fakeApp(false)
	fakePanels(a)
	a.scr.Resize(200, 55)
	a.draw()
	if !a.pv.wantProcs || !a.pv.wantSensors {
		t.Fatal("want")
	}
	for _, x := range []string{"c cpu", "e energy", "W est", "37 other users", "↑↓ 1-"} {
		if !screenHas(&a.scr, x) {
			t.Fatal(x)
		}
	}
	if screenHas(&a.scr, "n net") {
		t.Fatal("net offered")
	}
	if !a.pv.onKey('m', &a.info) || a.pv.onKey('n', &a.info) || a.pv.key != procs.KeyMem {
		t.Fatal("keys")
	}
	a.pv.scrollBy(5)
	if a.pv.scroll != 5 {
		t.Fatal()
	}
	a.pv.scrollBy(-100)
	a.pv.scrollBy(10000)
	if a.pv.scroll+a.pv.visible > 412 {
		t.Fatal()
	}
	// leaving the btop view stops the requests
	a.style = styleClassic
	a.draw()
	if a.pv.wantProcs || a.pv.wantSensors {
		t.Fatal("classic")
	}
	if a.onKeys([]byte("c")) && a.pv.key == procs.KeyCPU {
		t.Fatal("sort key in classic")
	}
	a.style = styleBtop
	a.showJobs = true
	a.draw()
	if a.pv.wantProcs {
		t.Fatal("jobs")
	}
	a.showJobs = false
	a.panelsFlip = true
	a.draw()
	if a.pv.wantProcs {
		t.Fatal("o")
	}
	a.panelsFlip = false
	a.scr.Resize(10, 1)
	a.draw()
	if a.pv.wantProcs {
		t.Fatal("tiny")
	}
}

func TestNarrowProcHeader(t *testing.T) {
	a := fakeApp(false)
	fakePanels(a)
	for _, w := range []int{22, 28, 30, 34, 36, 40, 60} {
		a.scr.Resize(w, 12)
		a.scr.Clear()
		procBox(a, Rect{0, 0, w, 12})
		head, row := []rune(rowText(&a.scr, 1)), []rune(rowText(&a.scr, 2))
		idx := func(rs []rune, s string) int { return strings.Index(string(rs), s) }
		if idx(head, "Cpu%") != idx(row, "99.5") || idx(head, "Program") != idx(row, "sshd-session") || idx(head, "Cpu%") < 0 {
			t.Fatal(w, string(head), string(row))
		}
	}
}

func TestArgsTail(t *testing.T) {
	for _, c := range [][3]string{
		{"bun", "/opt/bin/bun --x 1", "--x 1"},
		{"corespotlightd", "/System/Library/corespotlightd", ""},
		{"2.1.337", "claude --flag", "claude --flag"},
		{"MainThread", "/usr/bin/node a.js", "node a.js"},
		{"identityservice", "/System/x/identityservicesd -l", "-l"},
		{"Brave Browser", "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser --type=gpu", "--type=gpu"},
	} {
		if g := argsTail(c[0], c[1]); g != c[2] {
			t.Fatalf("%q: %q", c[1], g)
		}
	}
	var info Info
	info.set([]byte("host=x\nprocs=cpu,mem,disk,energy\n"))
	st := newPv()
	if !st.onKey('m', &info) || st.onKey('n', &info) || st.onKey('x', &info) || st.key != procs.KeyMem {
		t.Fatal()
	}
	info.set([]byte("host=x\n"))
	if st.onKey('c', &info) || supportsProcs(&info) || supportsSensors(&info) {
		t.Fatal()
	}
}

func TestPrivacyPanels(t *testing.T) {
	a := fakeApp(false)
	fakePanels(a)
	p0 := privacy
	defer func() { privacy = p0 }()
	a.scr.Resize(200, 55)
	for lvl := 0; lvl < 3; lvl++ {
		privacy = lvl
		a.draw()
		has := screenHas(&a.scr, "secretus") || screenHas(&a.scr, "--token")
		if (lvl == 0) != has {
			t.Fatal(lvl)
		}
		if lvl >= 2 && screenHas(&a.scr, "sshd") {
			t.Fatal("names")
		}
	}
}

func TestFleetTopAndDups(t *testing.T) {
	f := newFleet([]config.Host{{Name: "local", Addr: "/x"}})
	h := f.hosts[0]
	for _, c := range [][2]string{
		{strings.Repeat("Ä", 20), strings.Repeat("Ä", 16)},
		{strings.Repeat("€", 20), strings.Repeat("€", 10)},
		{strings.Repeat("😀", 9), strings.Repeat("😀", 8)},
		{strings.Repeat("a", 40), strings.Repeat("a", 32)},
		{strings.Repeat("x", 31) + "Ä", strings.Repeat("x", 31)},
		{"short Ä", "short Ä"},
	} {
		onTop(h, []byte("sort=cpu\n\n1\troot\t50\t\t\t\t\t\t\t"+c[0]+"\t\n"))
		if h.topName != c[1] {
			t.Fatalf("%q", h.topName)
		}
	}
	hosts := []config.Host{{Name: "local", Addr: "/x"}, {Name: "mac", Addr: "/y"}, {Name: "other", Addr: "/z"}}
	names := []string{"host=MacBookPro\n", "host=MacBookPro\n", "host=gpu-box\n"}
	for _, order := range [][3]int{{0, 1, 2}, {1, 0, 2}, {2, 1, 0}, {1, 2, 0}} {
		g := newFleet(hosts)
		for _, i := range order {
			g.hosts[i].info.set([]byte(names[i]))
			g.markDups()
		}
		if g.hosts[0].dup || !g.hosts[1].dup || g.hosts[2].dup {
			t.Fatal(order)
		}
	}
}

func TestFleetGridMath(t *testing.T) {
	sizes := [][2]int{{40, 80}, {80, 24}, {120, 40}, {200, 60}, {50, 100}, {60, 40}, {100, 10}, {30, 5}}
	for _, n := range []int{1, 16, 40, 100} {
		for _, sz := range sizes {
			g := gridFor(sz[0], sz[1], n, 0)
			if g.vis < 1 || g.vis > g.rows || g.rows*g.cols < n || (g.rows-1)*g.cols >= n {
				t.Fatal(n, sz, g)
			}
			sum := 0
			for r := 0; r < g.vis; r++ {
				sum += g.rowH(r)
			}
			if sum != g.avail {
				t.Fatal("sum", n, sz)
			}
			if g.scrolls() {
				if (g.avail >= cardMin && g.rowH(g.vis-1) < cardMin) || !g.footer || g.above() != 0 || g.below(n) == 0 {
					t.Fatal("scroll", n, sz, g)
				}
				e := gridFor(sz[0], sz[1], n, 1<<20)
				if e.first != e.maxFirst() || e.below(n) != 0 {
					t.Fatal("end", n, sz)
				}
			}
		}
	}
}

func TestTermModes(t *testing.T) {
	r, w, err := os.Pipe()
	if err != nil {
		t.Fatal(err)
	}
	defer r.Close()
	defer w.Close()
	read := func() string {
		b := make([]byte, 256)
		n, _ := r.Read(b)
		return string(b[:n])
	}
	tm := Term{in: r, out: w, Mouse: true}
	tm.enterTty(true)
	if g := read(); g != screenOn+mouseOn {
		t.Fatalf("%q", g)
	}
	tm.Leave()
	if g := read(); g != mouseOff+screenOff {
		t.Fatalf("%q", g)
	}
	tm.Leave()
	tm.enterTty(true)
	if g := read(); g != screenOn+mouseOn {
		t.Fatalf("%q", g)
	}
	tm.Leave()
	read()
	tm.enterTty(false)
	tm.Leave()
	if g := read(); g != screenOn+screenOff {
		t.Fatalf("%q", g)
	}
	tm.Mouse = false
	tm.enterTty(true)
	tm.Leave()
	if g := read(); g != screenOn+screenOff {
		t.Fatalf("%q", g)
	}
}
