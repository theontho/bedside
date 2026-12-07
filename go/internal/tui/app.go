package tui

import (
	"errors"
	"fmt"
	"math"
	"os"
	"os/signal"
	"strconv"
	"strings"
	"syscall"
	"time"

	"vitals/internal/codec"
	"vitals/internal/collect"
	"vitals/internal/config"
	"vitals/internal/proto"
	"vitals/internal/series"
	"vitals/internal/sys"
)

type styleKind int

const (
	styleClassic styleKind = iota
	styleBtop
)

type zmode int

const (
	modeLive zmode = iota
	modeH1
	modeD1
	modeW1
	modeMo1
)

var modeSpan = [...]int64{0, 3600, 86400, 7 * 86400, 30 * 86400}
var modeName = [...]string{"live", "1h", "1d", "1w", "1mo"}

const zmax_ = 2048
const maxCached = 10

type local struct {
	reg    *series.Registry
	col    collect.Collector
	sample series.Sample
}

type zoomData struct {
	n               int
	cpu, watts, ram []float32
	rx, tx          []float32
	gpu             [maxGpus][]float32
	kwh             float64
	start, end      int64
	tier            string
}

type hostCache struct {
	saved     int64
	lastT     int64
	intervalS uint32
	dir       *Dir
	info      Info
	tracks    *Tracks
	hCpu      Hist
	hGpu      [maxGpus]Hist
	hWatts    Hist
	hRam      Hist
	hRx, hTx  Hist
	jobs      []byte
}

// App is the TUI state.
type App struct {
	cfg           *config.Config
	scr           Screen
	t             Term
	dir           *Dir
	info          Info
	local         *local
	conn          *fconn
	hosts         []config.Host
	hostI         int
	hCpu          Hist
	hGpu          [maxGpus]Hist
	hWatts        Hist
	hRam          Hist
	hRx           Hist
	hTx           Hist
	mode          zmode
	offset        int64
	z             zoomData
	zDirty        bool
	zLastNs       uint64
	zWidth        int
	lastT         int64
	status        string
	showJobs      bool
	memSplit      bool
	jobs          *JobsView
	intervalS     uint32
	frames        uint64
	bytesOut      uint64
	layout        Layout
	style         styleKind
	tracks        *Tracks
	netSync       bool
	narrow        bool
	cache         [maxCached]*hostCache
	loaded        int // -1: none
	cacheTTL      int64
	haveData      bool
	cachedAt      int64
	connecting    bool
	connectNs     uint64
	reconnectAtNs uint64
	backoffMs     uint64
	lastFrameNs   uint64
	tty           bool
	slowPainted   bool
	pendLive      []byte
	fleet         *Fleet
	showFleet     bool
	quit          bool
	dumpAnsi      bool
}

func newApp(cfg *config.Config) *App {
	return &App{cfg: cfg, dir: newDir(), jobs: newJobsView(), tracks: newTracks(), intervalS: 1,
		zDirty: true, style: styleBtop, loaded: -1, cacheTTL: 900,
		t: Term{in: os.Stdin, out: os.Stdout}}
}

// setStatus mirrors Zig's 128-byte status buffer (too long: empty).
func (a *App) setStatus(f string, args ...any) {
	s := fmt.Sprintf(f, args...)
	if len(s) > 128 {
		s = ""
	}
	a.status = s
}

func (a *App) saveHost() {
	i := a.loaded
	if i < 0 {
		return
	}
	a.loaded = -1
	if i >= maxCached || len(a.dir.names) == 0 {
		return
	}
	a.cache[i] = &hostCache{
		saved: sys.Now(), lastT: a.lastT, intervalS: a.intervalS, dir: a.dir, info: a.info,
		tracks: a.tracks, hCpu: a.hCpu, hGpu: a.hGpu, hWatts: a.hWatts, hRam: a.hRam, hRx: a.hRx, hTx: a.hTx,
		jobs: a.jobs.raw,
	}
	a.jobs.raw = nil
	a.dir = newDir()
	a.tracks = newTracks()
}

func (a *App) restoreHost(i int) (int64, bool) {
	if i >= maxCached {
		return 0, false
	}
	hc := a.cache[i]
	if hc == nil {
		return 0, false
	}
	if satSub(sys.Now(), hc.saved) > a.cacheTTL {
		a.cache[i] = nil
		return 0, false
	}
	a.dir = hc.dir
	a.tracks = hc.tracks
	a.info = hc.info
	a.lastT = hc.lastT
	a.intervalS = hc.intervalS
	a.hCpu, a.hGpu, a.hWatts, a.hRam, a.hRx, a.hTx = hc.hCpu, hc.hGpu, hc.hWatts, hc.hRam, hc.hRx, hc.hTx
	if len(hc.jobs) > 0 {
		a.jobs.restore(hc.jobs, hc.saved)
	}
	a.cache[i] = nil
	return hc.saved, true
}

// switchState swaps the shown state to hostI.
func (a *App) switchState() (int64, bool) {
	a.saveHost()
	a.jobs.reset()
	since, ok := a.restoreHost(a.hostI)
	a.cachedAt = 0
	if ok {
		a.cachedAt = since
	} else {
		a.hCpu.clear()
		for i := range a.hGpu {
			a.hGpu[i].clear()
		}
		a.hWatts.clear()
		a.hRx.clear()
		a.hTx.clear()
		a.hRam.clear()
		a.tracks.clear()
		a.dir.reset(0)
		a.info.set(nil)
		a.lastT = 0
	}
	a.loaded = a.hostI
	a.zDirty = true
	a.haveData = ok
	a.connectNs = sys.MonoNs()
	a.slowPainted = false
	a.status = ""
	return since, ok
}

func (a *App) closeConn() {
	if a.conn != nil {
		a.conn.close()
		a.conn = nil
	}
}

func (a *App) connectHost() {
	a.closeConn()
	since, haveSince := a.switchState()
	a.connecting = true
	a.paintNow()
	defer func() { a.connecting = false }()
	h := a.hosts[a.hostI]
	c, err := dial(h.Addr, make(chan chunk, 64))
	if err != nil {
		wait := a.scheduleReconnect()
		if a.hostI == 0 {
			_ = a.startLocal()
			where := h.Addr
			if privacy >= 1 {
				where = "this host"
			}
			a.setStatus("no daemon on %s: sampling locally, retrying in %ds", where, wait)
		} else {
			if privacy >= 1 {
				a.setStatus("cannot connect to %s; retrying in %ds (r now)", a.hostName(), wait)
			} else {
				a.setStatus("cannot connect to %s (%s); retrying in %ds (r now)", h.Name, h.Addr, wait)
			}
			if !a.haveData {
				a.info.set(nil)
				a.dir.reset(0)
			}
		}
		return
	}
	a.reconnectAtNs = 0
	a.backoffMs = 0
	a.lastFrameNs = sys.MonoNs()
	a.stopLocal()
	a.conn = c
	_ = c.send(append(proto.SimpleReq(proto.ReqInfo), proto.SimpleReq(proto.ReqSubscribe)...))
	a.status = ""
	a.pendLive = a.pendLive[:0]
	a.connecting = false
	a.paintNow()
	a.prefill(since, haveSince)
	if len(a.pendLive) > 0 {
		_ = a.onLive(a.pendLive)
		a.pendLive = a.pendLive[:0]
	}
}

func (a *App) scheduleReconnect() uint64 {
	if a.backoffMs == 0 {
		a.backoffMs = 1000
	} else {
		a.backoffMs = min(a.backoffMs*2, 10_000)
	}
	a.reconnectAtNs = sys.MonoNs() + a.backoffMs*1_000_000
	return a.backoffMs / 1000
}

func (a *App) connLost(why string) {
	a.closeConn()
	wait := a.scheduleReconnect()
	a.setStatus("daemon connection %s; reconnecting in %ds (r now)", why, wait)
}

func (a *App) startLocal() error {
	if a.local != nil {
		return nil
	}
	reg := series.NewRegistry()
	col, err := collect.New(reg)
	if err != nil {
		return err
	}
	l := &local{reg: reg, col: col}
	a.intervalS = a.cfg.Interval
	var ib codec.Buf
	ib.String("host=" + sys.Hostname() + "\nsource=local\n")
	l.sample.Reset(reg.Count(), sys.Now())
	if err := col.Sample(&l.sample); err != nil {
		col.Close()
		return err
	}
	a.local = l
	col.Info(&ib)
	if a.cfg.PricePerKwh != nil {
		ib.String("price_per_kwh=" + sys.ZF(*a.cfg.PricePerKwh, -1) + "\ncurrency=" + a.cfg.Currency + "\n")
	}
	ib.String("baseline_watts=" + sys.ZF(a.cfg.BaselineWatts, -1) + "\npsu_efficiency=" + sys.ZF(a.cfg.PsuEfficiency, -1) + "\n")
	a.info.set(ib.B)
	return nil
}

func (a *App) stopLocal() {
	if a.local == nil {
		return
	}
	a.local.col.Close()
	a.local = nil
}

func (a *App) localSample() {
	l := a.local
	if l == nil {
		return
	}
	l.sample.Reset(l.reg.Count(), sys.Now())
	if l.col.Sample(&l.sample) != nil {
		return
	}
	if len(a.dir.names) != l.reg.Count() {
		a.dir.reset(l.reg.Count())
		for i, s := range l.reg.List {
			a.dir.set(i, s.Name, s.Scale)
		}
		a.tracks.sync(a.dir.names)
	}
	for i, v := range l.sample.Vals {
		if i < len(a.dir.vals) {
			a.dir.vals[i] = v
		}
	}
	a.haveData = true
	a.lastT = l.sample.T
	a.pushHist()
}

// rlook reads one bucket of a result frame.
type rlook struct {
	f    *proto.RFrame
	i    int
	zero bool // scale 0 counts as 1
}

func (l rlook) get(name string) opt {
	s := l.f.Find(name)
	if s == nil {
		return none
	}
	bk := s.B[l.i]
	if bk.N == 0 {
		return none
	}
	sc := float64(s.Scale)
	if l.zero && s.Scale == 0 {
		sc = 1
	}
	return some(float64(bk.Avg) / sc)
}

func (a *App) prefill(since int64, haveSince bool) {
	if a.conn == nil {
		return
	}
	info, err := a.awaitFrame(proto.RespInfo, 3000)
	if err != nil {
		return
	}
	a.info.set(info)
	a.intervalS = uint32(sys.ClampInt(a.info.num("interval").or(1), 3600))
	if a.intervalS == 0 {
		a.intervalS = 1
	}
	if len(a.dir.names) == 0 {
		d, err := a.awaitFrame(proto.RespDirectory, 3000)
		if err != nil {
			return
		}
		if a.onDirectory(d) != nil {
			return
		}
	}
	names := a.graphNames()
	now := sys.Now()
	iv := int64(a.intervalS)
	start := now - histN*iv
	if haveSince {
		if now-since < iv {
			return
		}
		start = max(start, since)
	}
	var b codec.Buf
	proto.EncodeQuery(&b, start, now, uint32(iv), names)
	if a.conn.send(b.B) != nil {
		return
	}
	payload, err := a.awaitFrame(proto.RespResult, 5000)
	if err != nil {
		return
	}
	f, err := proto.DecodeResult(payload)
	if err != nil {
		return
	}
	// only the last histN buckets can stay in the rings
	from := 0
	if int(f.Nb) > histN {
		from = int(f.Nb) - histN
	}
	for i := from; i < int(f.Nb); i++ {
		look := rlook{f: f, i: i}
		a.pushDerived(a.derive(look))
		a.tracks.push(look)
	}
	for di, name := range a.dir.names {
		if a.dir.vals[di] != series.Missing {
			continue
		}
		sr := f.Find(name)
		if sr == nil {
			continue
		}
		for k := int(f.Nb) - 1; k >= 0; k-- {
			bk := sr.B[k]
			if bk.N == 0 {
				continue
			}
			v := float64(bk.Avg) / float64(sr.Scale)
			a.dir.vals[di] = sys.SatI64(math.Round(v * float64(a.dir.scales[di])))
			a.haveData = true
			break
		}
	}
}

// awaitFrame waits for one frame of type want; directory, info and jobs
// frames received meanwhile are applied, live ones kept for later.
func (a *App) awaitFrame(want byte, timeoutMs int) ([]byte, error) {
	cn := a.conn
	if cn == nil {
		return nil, proto.ErrClosed
	}
	for {
		for {
			fr, err := cn.poll()
			if err != nil {
				return nil, err
			}
			if fr == nil {
				break
			}
			if fr.ty == want {
				return append([]byte(nil), fr.payload...), nil
			}
			switch fr.ty {
			case 'D':
				_ = a.onDirectory(fr.payload)
			case 'I':
				a.info.set(fr.payload)
			case 'J':
				a.jobs.onJobs(fr.payload)
			case 'L':
				a.pendLive = append(a.pendLive[:0], fr.payload...)
			case 'E':
				return nil, proto.ErrServerError
			}
		}
		ok, err := cn.fill(time.Duration(timeoutMs) * time.Millisecond)
		if err != nil {
			return nil, err
		}
		if !ok {
			return nil, proto.ErrClosed
		}
	}
}

func (a *App) drainFrames() {
	cn := a.conn
	if cn == nil {
		return
	}
	for {
		fr, err := cn.poll()
		if err != nil || fr == nil {
			return
		}
		switch fr.ty {
		case 'D':
			_ = a.onDirectory(fr.payload)
		case 'L':
			_ = a.onLive(fr.payload)
		case 'I':
			a.info.set(fr.payload)
		case 'J':
			a.jobs.onJobs(fr.payload)
		case 'R':
			a.onResult(fr.payload)
		}
	}
}

// parseDirectory decodes a 'D' payload. hdr is false when even the count
// is missing (nothing changes); otherwise names/scales hold the whole entries
// read, and err reports a frame cut short (Zig resets the directory to the
// full count and keeps only those entries).
func parseDirectory(p []byte) (names []string, scales []uint32, n int, hdr bool, err error) {
	r := codec.NewReader(p)
	if _, err = r.U32(); err != nil {
		return
	}
	n16, err := r.U16()
	if err != nil {
		return
	}
	n, hdr = int(n16), true
	for i := 0; i < n; i++ {
		nm, e := proto.ReadStr16(r)
		if e != nil {
			return names, scales, n, hdr, e
		}
		sc, e := r.U32()
		if e != nil {
			return names, scales, n, hdr, e
		}
		names = append(names, string(nm))
		scales = append(scales, sc)
	}
	return
}

// setDirectory installs a parsed directory: reset to the full count, then
// keep only the entries that were read.
func setDirectory(d *Dir, names []string, scales []uint32, n int) {
	d.reset(n)
	for i := range names {
		d.set(i, names[i], scales[i])
	}
	d.keep(len(names))
}

func (a *App) onDirectory(p []byte) error {
	names, scales, n, hdr, err := parseDirectory(p)
	if !hdr {
		return err
	}
	if err == nil && len(names) == len(a.dir.names) && len(names) > 0 {
		same := true
		for i := range names {
			sc := scales[i]
			if sc == 0 {
				sc = 1
			}
			if names[i] != a.dir.names[i] || sc != a.dir.scales[i] {
				same = false
				break
			}
		}
		if same {
			a.tracks.sync(a.dir.names)
			return nil
		}
	}
	setDirectory(a.dir, names, scales, n)
	if err != nil {
		return err
	}
	a.tracks.sync(a.dir.names)
	return nil
}

func (a *App) onLive(p []byte) error {
	r := codec.NewReader(p)
	t, err := r.I64()
	if err != nil {
		return err
	}
	n, err := r.U16()
	if err != nil {
		return err
	}
	for i := 0; i < int(n); i++ {
		v, err := r.I32()
		if err != nil {
			return err
		}
		if i < len(a.dir.vals) {
			if v == proto.None {
				a.dir.vals[i] = series.Missing
			} else {
				a.dir.vals[i] = int64(v)
			}
		}
	}
	a.lastT = t
	a.haveData = true
	a.cachedAt = 0
	a.pushHist()
	return nil
}

func (a *App) pushHist() {
	a.pushDerived(a.derive(a.dir))
	a.tracks.push(a.dir)
}

func (a *App) pushDerived(d Derived) {
	a.hCpu.push(d.cpu)
	for i := range a.hGpu {
		a.hGpu[i].push(d.gpu[i])
	}
	a.hWatts.push(d.watts)
	a.hRam.push(d.ram)
	a.hRx.push(d.rx)
	a.hTx.push(d.tx)
}

func (a *App) gpus() []GpuDesc { return gpusOf(&a.info) }

func (a *App) ifaceKind(name string) string {
	if len(name)+3 > 64 {
		return "" // Zig formats the key into 64 bytes
	}
	return a.info.getOr("if."+name, "")
}

func (a *App) graphNames() []string {
	names := []string{"cpu", "mem.used", "mem.total", "p.pkg", "p.core", "p.apu", "p.apu.cpu", "p.apu.soc", "p.apu.gfx", "p.sys", "p.cpu", "p.gpu", "p.ane", "p.dram", "p.display", "p.wall"}
	const capN = 512
	for _, name := range a.dir.names {
		if len(names)+1 >= capN {
			break
		}
		isGpu := len(name) > 2 && (name[0] == 'g' || name[0] == 'a' || name[0] == 'm') && isDigit(name[1]) &&
			(strings.HasSuffix(name, ".u") || strings.HasSuffix(name, ".pw"))
		isNet := strings.HasPrefix(name, "n.") && (strings.HasSuffix(name, ".rx") || strings.HasSuffix(name, ".tx"))
		if isGpu || isNet {
			names = append(names, name)
		}
	}
	for _, name := range a.tracks.names {
		if len(names) >= capN {
			break
		}
		names = append(names, name)
	}
	return names
}

// netIfname is name[2:len-3] for "n.<if>.rx"/".tx" (Zig panics on "n.rx").
func netIfname(name string) (string, bool) {
	if len(name) < 5 {
		return "", false
	}
	return name[2 : len(name)-3], true
}

func (a *App) derive(look looker) Derived {
	d := Derived{cpu: look.get("cpu")}
	if u := look.get("mem.used"); u.ok {
		if t := look.get("mem.total"); t.ok && t.v > 0 {
			d.ram = some(100 * u.v / t.v)
		}
	}
	for i, g := range a.gpus() {
		d.gpu[i] = look.get(g.prefix + ".u")
	}
	d.watts = powerOf(&a.info, look).total
	rx, tx := 0.0, 0.0
	any := false
	for _, name := range a.dir.names {
		if !strings.HasPrefix(name, "n.") {
			continue
		}
		isRx := strings.HasSuffix(name, ".rx")
		if !isRx && !strings.HasSuffix(name, ".tx") {
			continue
		}
		ifn, ok := netIfname(name)
		if !ok {
			continue
		}
		kind := a.ifaceKind(ifn)
		if kind != "ether" && kind != "wifi" {
			continue
		}
		v := look.get(name)
		if !v.ok {
			continue
		}
		any = true
		if isRx {
			rx += v.v * 1024
		} else {
			tx += v.v * 1024
		}
	}
	if any {
		d.rx = some(rx)
		d.tx = some(tx)
	}
	return d
}

func (a *App) power(look looker) Power { return powerOf(&a.info, look) }

// ---------------------------------------------------------------- zoom

func (a *App) refreshZoom(width int) {
	a.zDirty = false
	a.zLastNs = sys.MonoNs()
	a.zWidth = width
	if a.conn == nil {
		a.z.n = 0
		a.setStatus("history needs the daemon (vitals daemon)")
		return
	}
	span := modeSpan[a.mode]
	end := satSub(sys.Now(), a.offset)
	start := satSub(end, span)
	want := width
	if a.style == styleBtop {
		want = 2 * a.scr.W
	}
	nb := max(min(want, zmax_), 8)
	step := uint32(max(floorDiv64(span, int64(nb)), 1))
	var b codec.Buf
	proto.EncodeQuery(&b, start, end, step, a.graphNames())
	_ = a.conn.send(b.B)
}

func floorDiv64(a, b int64) int64 {
	q := a / b
	if (a%b != 0) && ((a < 0) != (b < 0)) {
		q--
	}
	return q
}

func (a *App) onResult(payload []byte) {
	f, err := proto.DecodeResult(payload)
	if err != nil {
		return
	}
	n := min(int(f.Nb), zmax_)
	z := &a.z
	z.n = n
	z.start = f.Start
	z.end = satAdd(f.Start, int64(f.Nb)*int64(f.Step))
	z.tier = f.Tier
	if len(z.tier) > 8 {
		z.tier = z.tier[:8]
	}
	alloc := func(p *[]float32) {
		if cap(*p) < n {
			*p = make([]float32, n)
		}
		*p = (*p)[:n]
	}
	alloc(&z.cpu)
	alloc(&z.watts)
	alloc(&z.ram)
	alloc(&z.rx)
	alloc(&z.tx)
	for g := range z.gpu {
		alloc(&z.gpu[g])
	}
	nan := float32(math.NaN())
	of := func(o opt) float32 {
		if o.ok {
			return float32(o.v)
		}
		return nan
	}
	kwh := 0.0
	for i := 0; i < n; i++ {
		d := a.derive(rlook{f: f, i: i})
		z.cpu[i] = of(d.cpu)
		for g := 0; g < maxGpus; g++ {
			z.gpu[g][i] = of(d.gpu[g])
		}
		z.watts[i] = of(d.watts)
		z.rx[i] = of(d.rx)
		z.tx[i] = of(d.tx)
		z.ram[i] = of(d.ram)
		if d.watts.ok {
			kwh += d.watts.v * float64(f.Step) / 3.6e6
		}
	}
	z.kwh = kwh
	for ti, name := range a.tracks.names {
		a.tracks.z[ti] = nil
		sr := f.Find(name)
		if sr == nil {
			continue
		}
		out := make([]float32, n)
		sc := float64(sr.Scale)
		if sr.Scale == 0 {
			sc = 1
		}
		for i := range out {
			bk := sr.B[i]
			if bk.N == 0 {
				out[i] = nan
			} else {
				out[i] = float32(float64(bk.Avg) / sc)
			}
		}
		a.tracks.z[ti] = out
	}
}

func (a *App) zoomed() bool { return a.mode != modeLive && a.z.n > 0 }

// ---------------------------------------------------------------- loop

func (a *App) paintNow() {
	if !a.tty {
		return
	}
	w, h := a.t.Size()
	if w != a.scr.W || h != a.scr.H {
		a.scr.Resize(w, h)
	}
	a.draw()
	a.bytesOut += uint64(a.scr.Flush(a.t.out))
}

func (a *App) loadingMsg() (string, bool) {
	if a.haveData || a.local != nil {
		return "", false
	}
	host := masked(1, "host ", a.hostI+1, a.hosts[a.hostI].Name)
	if a.connecting {
		return "connecting to " + host + "…", true
	}
	if a.conn == nil {
		return "", false
	}
	if now := sysMono(); now-min(now, a.connectNs) > 10_000_000_000 {
		return "still waiting for data from " + host + "…", true
	}
	return "loading…", true
}

func msUntil(at, now uint64) time.Duration {
	if at <= now {
		return 0
	}
	return time.Duration((at-now)/1_000_000+1) * time.Millisecond
}

func (a *App) run() error {
	a.t.Enter()
	a.tty = true
	defer a.t.Leave()
	sigCh := make(chan os.Signal, 8)
	signal.Notify(sigCh, syscall.SIGWINCH, syscall.SIGTERM)
	defer signal.Stop(sigCh)
	keyCh := make(chan []byte, 16)
	go func() {
		for {
			b := make([]byte, 64)
			n, err := os.Stdin.Read(b)
			if n > 0 {
				keyCh <- b[:n]
			}
			if err != nil || n == 0 {
				keyCh <- nil
				return
			}
		}
	}()
	a.connectHost()
	nextLocalNs := sys.MonoNs() + 300_000_000
	dirty := true
	lastAge := int64(0)
	timer := time.NewTimer(time.Hour)
	for !a.quit {
		w, h := a.t.Size()
		if w != a.scr.W || h != a.scr.H {
			a.scr.Resize(w, h)
			dirty = true
			if a.mode != modeLive {
				a.zDirty = true
			}
		}
		if a.mode != modeLive && (a.zDirty || sys.MonoNs()-a.zLastNs > 30_000_000_000) {
			a.refreshZoom(a.graphWidth())
		}
		if !a.haveData && a.conn != nil && !a.slowPainted && sys.MonoNs()-min(sys.MonoNs(), a.connectNs) > 10_000_000_000 {
			a.slowPainted = true
			dirty = true
		}
		if (a.cachedAt != 0 || a.jobs.cachedAt != 0 || a.showFleet) && sys.Now() != lastAge {
			lastAge = sys.Now()
			dirty = true
		}
		if dirty {
			a.draw()
			a.bytesOut += uint64(a.scr.Flush(a.t.out))
			a.frames++
			dirty = false
		}
		timeout := time.Second
		if a.fleet != nil {
			timeout = min(timeout, a.fleet.timeout())
		}
		now := sys.MonoNs()
		if a.local != nil {
			timeout = msUntil(nextLocalNs, now)
		}
		if a.reconnectAtNs != 0 {
			timeout = min(timeout, msUntil(a.reconnectAtNs, now))
		}
		var connCh chan chunk
		if a.conn != nil {
			connCh = a.conn.out
		}
		var fdata chan chunk
		var fdial chan dialRes
		if a.fleet != nil {
			fdata, fdial = a.fleet.data, a.fleet.dials
		}
		timer.Reset(timeout)
		var keys []byte
		gotKeys, woke, gotConn := false, false, false
		var ck chunk
		var fch *chunk
		var fdr *dialRes
		select {
		case keys = <-keyCh:
			gotKeys = true
		case sg := <-sigCh:
			if sg == syscall.SIGTERM {
				a.quit = true
			}
			woke = true
		case ck = <-connCh:
			gotConn = true
		case k := <-fdata:
			fch = &k
		case r := <-fdial:
			fdr = &r
		case <-timer.C:
		}
		if !timer.Stop() {
			select {
			case <-timer.C:
			default:
			}
		}
		// like poll(): everything else that is ready is handled in the
		// same pass (one redraw for all of it)
		if !gotKeys {
			select {
			case keys = <-keyCh:
				gotKeys = true
			default:
			}
		}
		for more := true; more; {
			select {
			case sg := <-sigCh:
				if sg == syscall.SIGTERM {
					a.quit = true
				}
				woke = true
			default:
				more = false
			}
		}
		if gotKeys {
			if keys == nil {
				break
			}
			if a.onKeys(keys) {
				dirty = true
			}
		}
		if woke {
			dirty = true
		}
		if a.fleet != nil {
			changed := a.fleet.handle(fch, fdr)
			for more := true; more; {
				select {
				case k := <-a.fleet.data:
					changed = a.fleet.handle(&k, nil) || changed
				case r := <-a.fleet.dials:
					changed = a.fleet.handle(nil, &r) || changed
				default:
					more = false
				}
			}
			if changed && a.showFleet {
				dirty = true
			}
			if a.fleet.tick() && a.showFleet {
				dirty = true
			}
		}
		if a.conn != nil && (gotConn || len(a.conn.out) > 0) {
			alive := true
			got := false
			if gotConn && ck.c == a.conn {
				alive = a.conn.add(ck)
				got = alive
			}
			if alive {
				var g2 bool
				g2, alive = a.conn.drainReady()
				got = got || g2
			}
			if got {
				a.lastFrameNs = sys.MonoNs()
				a.drainFrames()
			}
			if !alive {
				a.connLost("closed")
			}
			dirty = true
		}
		if a.conn != nil {
			quiet := max(3*uint64(a.intervalS)*1_000_000_000, 10_000_000_000)
			if sys.MonoNs()-min(sys.MonoNs(), a.lastFrameNs) > quiet {
				a.connLost("went silent")
				dirty = true
			}
		}
		if a.reconnectAtNs != 0 && sys.MonoNs() >= a.reconnectAtNs {
			a.reconnectAtNs = 0
			a.connectHost()
			dirty = true
		}
		if a.local != nil && sys.MonoNs() >= nextLocalNs {
			a.localSample()
			nextLocalNs = sys.MonoNs() + uint64(a.intervalS)*1_000_000_000
			dirty = true
		}
		if a.showJobs && a.conn != nil {
			if b := a.jobs.request(); b != nil {
				_ = a.conn.send(b)
			}
		}
	}
	return nil
}

func (a *App) graphWidth() int {
	cols := a.scr.W
	if cols < 84 {
		return min(cols, 72)
	}
	return (cols - 3) / 2
}

func (a *App) onKeys(keys []byte) bool {
	changed := false
	for i := 0; i < len(keys); i++ {
		k := keys[i]
		if k == 0x1b && i+2 < len(keys) && keys[i+1] == '[' {
			c := keys[i+2]
			i += 2
			switch c {
			case 'D':
				a.scroll(1)
			case 'C':
				a.scroll(-1)
			case 'Z':
				a.prevHost()
			default:
				continue
			}
			changed = true
			continue
		}
		switch {
		case k == 'q' || k == 'Q' || k == 3:
			a.quit = true
		case k == '\t':
			a.nextHost()
		case k == '+' || k == '=' || k == 'z':
			a.zoom(-1)
		case k == '-' || k == '_' || k == 'Z':
			a.zoom(1)
		case k == 'h':
			a.scroll(1)
		case k == 'l':
			a.scroll(-1)
		case k == 'L' || k == 'g':
			a.mode = modeLive
			a.offset = 0
		case k == 'j' || k == 'J':
			a.showJobs = !a.showJobs
			a.jobs.lastReqNs = 0
		case k == 'r':
			a.backoffMs = 0
			a.reconnectAtNs = 0
			a.connectHost()
		case k == 'b' || k == 'B':
			if a.style == styleClassic {
				a.style = styleBtop
			} else {
				a.style = styleClassic
			}
			a.layout.valid = false
			if a.mode != modeLive {
				a.zDirty = true
			}
		case k == 's' || k == 'S':
			a.netSync = !a.netSync
		case k == 'f' || k == 'F':
			a.toggleFleet()
		case k == 'p' || k == 'P':
			privacy = (privacy + 1) % 3
			a.layout.valid = false
		case k >= '1' && k <= '9':
			idx := int(k - '1')
			if a.showFleet && idx < len(a.hosts) {
				a.toggleFleet()
			}
			if idx < len(a.hosts) && idx != a.hostI {
				a.hostI = idx
				a.connectHost()
			}
		default:
			continue
		}
		changed = true
	}
	return changed
}

func (a *App) toggleFleet() {
	if a.showFleet {
		a.showFleet = false
		if a.fleet != nil {
			a.fleet.close()
		}
		a.layout.valid = false
		return
	}
	if a.fleet == nil {
		a.fleet = newFleet(a.hosts)
	}
	a.fleet.open()
	a.showFleet = true
}

func (a *App) nextHost() {
	if len(a.hosts) < 2 {
		return
	}
	a.hostI = (a.hostI + 1) % len(a.hosts)
	a.connectHost()
}

func (a *App) prevHost() {
	if len(a.hosts) < 2 {
		return
	}
	a.hostI = (a.hostI + len(a.hosts) - 1) % len(a.hosts)
	a.connectHost()
}

func (a *App) zoom(dir int) {
	a.mode = zmode(min(max(int(a.mode)+dir, 0), len(modeSpan)-1))
	if a.mode == modeLive {
		a.offset = 0
	}
	a.zDirty = true
}

func (a *App) scroll(dir int) {
	if a.mode == modeLive {
		if dir > 0 {
			a.mode = modeH1
			a.offset = 0
			a.zDirty = true
		}
		return
	}
	span := modeSpan[a.mode]
	a.offset = max(0, a.offset+span/2*int64(dir))
	a.zDirty = true
}

func (a *App) cachedLabel() string {
	if a.cachedAt == 0 {
		return ""
	}
	return fmt.Sprintf(" · cached %ds ago", max(0, satSub(sys.Now(), a.cachedAt)))
}

func (a *App) hostName() string {
	return masked(1, "host ", a.hostI+1, a.info.getOr("host", a.hosts[a.hostI].Name))
}

func (a *App) cpuModel() string {
	if privacy >= 2 {
		return "CPU"
	}
	return a.info.getOr("cpu", "CPU")
}

// ---------------------------------------------------------------- dump

// parseDumpSize reads WxH (Zig's parseDumpSize): both numbers, at most
// 900x1000 (a row must fit Zig's line buffer).
func parseDumpSize(spec string) (int, int, bool) {
	x := strings.IndexByte(spec, 'x')
	if x < 0 {
		return 0, 0, false
	}
	w, err := zParseUsize(spec[:x])
	if err != nil {
		return 0, 0, false
	}
	h, err := zParseUsize(spec[x+1:])
	if err != nil {
		return 0, 0, false
	}
	if w > 900 || h > 1000 {
		return 0, 0, false
	}
	return w, h, true
}

// ValidDumpSize says whether a --dump size is usable.
func ValidDumpSize(spec string) bool { _, _, ok := parseDumpSize(spec); return ok }

func (a *App) dump(spec string) error {
	w, h, ok := parseDumpSize(spec)
	if !ok {
		return errors.New("BadSize")
	}
	a.scr.Resize(w, h)
	if !a.showFleet {
		a.connectHost()
	}
	out := sys.NewOut()
	defer out.Flush()
	if a.showFleet && a.fleet != nil {
		a.fleet.gather(3000)
	}
	until := sys.MonoNs() + 2_500_000_000
	for !a.showFleet && sys.MonoNs() < until {
		if a.local != nil {
			a.localSample()
			time.Sleep(time.Duration(a.intervalS) * time.Second)
		} else if a.conn != nil {
			if a.showJobs {
				if b := a.jobs.request(); b != nil {
					_ = a.conn.send(b)
				}
			}
			_, _ = a.conn.fill(200 * time.Millisecond)
			a.drainFrames()
		} else {
			// no daemon: wait out the window, do not spin
			time.Sleep(50 * time.Millisecond)
		}
	}
	if a.mode != modeLive {
		a.refreshZoom(a.graphWidth())
		if a.conn != nil {
			tEnd := sys.MonoNs() + 3_000_000_000
			for a.z.n == 0 && sys.MonoNs() < tEnd {
				_, _ = a.conn.fill(200 * time.Millisecond)
				a.drainFrames()
				if a.conn.eof {
					time.Sleep(10 * time.Millisecond)
				}
			}
		}
	}
	a.draw()
	var line []byte
	for y := 0; y < h; y++ {
		line = line[:0]
		var cur Style
		haveCur := false
		for xx := 0; xx < w; xx++ {
			c := a.scr.Back[y*w+xx]
			if a.dumpAnsi && (!haveCur || cur != c.St) {
				line = sgr(line, c.St)
				cur = c.St
				haveCur = true
			}
			line = appendRuneDump(line, c.Ch)
		}
		if a.dumpAnsi {
			line = append(line, "\x1b[0m"...)
			out.WriteBytes(line)
		} else {
			out.Write(strings.TrimRight(string(line), " "))
		}
		out.Write("\n")
	}
	out.Write("----\n")
	return nil
}

func appendRuneDump(o []byte, ch rune) []byte {
	if ch < 0 || ch > 0x10FFFF || (ch >= 0xD800 && ch <= 0xDFFF) {
		return o // Zig's utf8Encode fails: nothing written
	}
	return append(o, string(ch)...)
}

func zParseUsize(s string) (int, error) {
	v, ok := zParseUint(s, 10, 63)
	if !ok {
		if s == "" {
			return 0, errors.New("InvalidCharacter")
		}
		for i := 0; i < len(s); i++ {
			if !isDigit(s[i]) && s[i] != '_' && !(i == 0 && s[i] == '+') {
				return 0, errors.New("InvalidCharacter")
			}
		}
		return 0, errors.New("Overflow")
	}
	return int(v), nil
}

// ---------------------------------------------------------------- main

// Options are the TUI command-line options.
type Options struct {
	DumpSpec string // --dump / --dump-ansi WxH ("" = interactive)
	DumpAnsi bool   // --dump-ansi
	Zoom     int    // --zoom N (0 = live)
	Jobs     bool   // --jobs
	Style    string // --style ("" = from config)
	Privacy  int    // --privacy (0 = off)
	Fleet    bool   // --fleet
	NoMouse  bool   // --no-mouse
	Keys     string // --keys: keys (and mouse reports) fed to a dump before drawing
	HasKeys  bool
	Scroll   int // --scroll N: rows scrolled down in a dump
}

// Main runs the TUI (or one --dump) against host ("" = local daemon).
func Main(cfg *config.Config, host string, o Options) error {
	if o.DumpAnsi {
		colorMode = modeTruecolor
	} else {
		colorMode = detectColorMode()
	}
	privacy = min(max(o.Privacy, 0), 2)
	a := newApp(cfg)
	a.dumpAnsi = o.DumpAnsi
	if cfg.Style == "classic" {
		a.style = styleClassic
	}
	a.memSplit = cfg.MemGraphs == "split"
	a.cacheTTL = cfg.CacheTTL
	loadTheme(cfg.BtopTheme)
	a.netSync = bopts.NetSync
	if o.Style != "" {
		a.style = styleBtop
		if o.Style == "classic" {
			a.style = styleClassic
		}
	}
	defer func() {
		a.stopLocal()
		a.closeConn()
		if a.fleet != nil {
			a.fleet.close()
		}
	}()
	a.hosts = append(a.hosts, config.Host{Name: "local", Addr: cfg.Socket})
	selfName, haveSelf := "", false
	for _, h := range cfg.Hosts {
		if sys.IsLocalAddr(h.Addr) {
			selfName, haveSelf = h.Name, true
			continue
		}
		a.hosts = append(a.hosts, h)
	}
	if host != "" {
		found := haveSelf && selfName == host
		for i, x := range a.hosts {
			if x.Name == host {
				a.hostI = i
				found = true
			}
		}
		if !found {
			a.hosts = append(a.hosts, config.Host{Name: host, Addr: host})
			a.hostI = len(a.hosts) - 1
		}
	}
	if o.Fleet {
		a.toggleFleet()
	}
	if o.DumpSpec != "" {
		// --zoom past the last mode (Zig: an invalid enum) is ignored
		if o.Zoom > 0 {
			// levels past the last mode (main rejects them) show the last
			a.mode = zmode(min(o.Zoom, len(modeSpan)-1))
		}
		if o.Jobs {
			a.showJobs = true
		}
		return a.dump(o.DumpSpec)
	}
	t0 := sys.MonoNs()
	if err := a.run(); err != nil {
		return err
	}
	if _, ok := sys.Getenv("VITALS_STATS"); ok {
		var ru syscall.Rusage
		_ = syscall.Getrusage(0, &ru)
		cpuUs := (int64(ru.Utime.Sec)+int64(ru.Stime.Sec))*1000000 + int64(ru.Utime.Usec) + int64(ru.Stime.Usec)
		wallS := float64(sys.MonoNs()-t0) / 1e9
		rss := int64(ru.Maxrss)
		if sys.IsMacOS {
			rss /= 1024
		}
		sys.Eprintf("tui: %ss wall, %d ms CPU (%s%% of a core), max RSS %d KiB, %d frames, %d bytes out\n",
			sys.ZF(wallS, 1), cpuUs/1000, sys.ZF(float64(cpuUs)/1e4/wallS, 3), rss, a.frames, a.bytesOut)
	}
	return nil
}

var _ = strconv.Itoa
