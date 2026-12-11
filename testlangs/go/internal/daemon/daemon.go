// Package daemon samples every interval, appends to the store and serves the
// read-only API on a Unix socket and optional TCP listeners.
//
// Unlike the single-threaded Zig daemon, each client has its own reader and
// writer goroutines. One mutex guards the registry, the open chunk and the
// job tracker; a read-write lock keeps a query's file scan and open-chunk
// snapshot consistent with an hourly seal.
package daemon

import (
	"encoding/binary"
	"errors"
	"fmt"
	"math"
	"net"
	"os"
	"os/signal"
	"runtime"
	"runtime/debug"
	"slices"
	"strings"
	"sync"
	"sync/atomic"
	"syscall"
	"time"

	"vitals/internal/codec"
	"vitals/internal/collect"
	"vitals/internal/config"
	"vitals/internal/jobs"
	"vitals/internal/plug"
	"vitals/internal/procs"
	"vitals/internal/proto"
	"vitals/internal/series"
	"vitals/internal/store"
	"vitals/internal/sys"
)

const (
	Version    = "0.1.0"
	maxClients = 64
	// requests are not answered while more than maxOut of a client's output
	// is unread; one answer (at most proto.MaxFrame) may go beyond it
	maxOut = 8 << 20
	// a client whose unread output passes this is dropped (a stalled
	// subscriber is dropped at maxOut)
	maxOutHard = maxOut + proto.MaxFrame + 1<<20
	// largest request frame (type + payload)
	maxReq = proto.MaxRequest
	// a client that has not subscribed and has neither sent a request nor
	// taken output for this long is closed
	idleNs = 30e9
	// the writer hands the socket at most this much at a time, so progress
	// (and the backlog) is seen while a big answer drains
	writeChunk = 256 << 10
)

var (
	ErrAlreadyRunning = errors.New("AlreadyRunning")
	errBadRange       = proto.ErrBadRange
	errTooLarge       = proto.ErrTooLarge
	errUnknown        = errors.New("UnknownRequest")
	errNoJobs         = errors.New("NoJobs")
)

type client struct {
	c          net.Conn
	tcp        bool
	mu         sync.Mutex
	cond       *sync.Cond // pending fell or the client died
	out        []byte     // queued for the writer
	pend       int        // unread output: queued plus being written
	wake       chan struct{}
	subscribed atomic.Bool
	dirGen     uint32
	dead       atomic.Bool
	// last accept, complete request or successful write (MonoNs)
	active atomic.Uint64
}

func newClient(c net.Conn, tcp bool, now uint64) *client {
	cl := &client{c: c, tcp: tcp, wake: make(chan struct{}, 1), dirGen: math.MaxUint32}
	cl.cond = sync.NewCond(&cl.mu)
	cl.active.Store(now)
	return cl
}

func (cl *client) pending() int {
	cl.mu.Lock()
	defer cl.mu.Unlock()
	return cl.pend
}

// queue appends an answer for the writer. A single answer (up to the
// 16 MiB frame limit) always goes out whole; only a client past the hard
// cap is dropped.
func (cl *client) queue(b []byte) {
	cl.mu.Lock()
	cl.out = append(cl.out, b...)
	cl.pend += len(b)
	over := cl.pend > maxOutHard
	cl.mu.Unlock()
	if over {
		cl.kill()
		return
	}
	cl.signal()
}

// queueResult encodes a query answer straight into the client's output
// buffer, grown once to the answer's size (as queue, a single answer always
// goes out whole).
func (cl *client) queueResult(res *store.Result) {
	n := proto.ResultSize(res)
	cl.mu.Lock()
	b := codec.Buf{B: slices.Grow(cl.out, n)}
	proto.EncodeResult(&b, res)
	cl.pend += len(b.B) - len(cl.out)
	cl.out = b.B
	over := cl.pend > maxOutHard
	cl.mu.Unlock()
	if over {
		cl.kill()
		return
	}
	cl.signal()
}

// queueLive appends a live frame; a subscriber that stopped reading (over
// 8 MiB unread) is dropped instead.
func (cl *client) queueLive(b []byte) {
	cl.mu.Lock()
	over := cl.pend > maxOut
	if !over {
		cl.out = append(cl.out, b...)
		cl.pend += len(b)
	}
	cl.mu.Unlock()
	if over {
		cl.kill()
		return
	}
	cl.signal()
}

func (cl *client) signal() {
	select {
	case cl.wake <- struct{}{}:
	default:
	}
}

// waitRoom blocks until the client's unread output is at most maxOut
// (back-pressure: its next request is not read or answered before).
func (cl *client) waitRoom() bool {
	cl.mu.Lock()
	defer cl.mu.Unlock()
	for cl.pend > maxOut && !cl.dead.Load() {
		cl.cond.Wait()
	}
	return !cl.dead.Load()
}

func (cl *client) kill() {
	if !cl.dead.Swap(true) {
		cl.c.Close()
		cl.signal()
		cl.mu.Lock()
		cl.cond.Broadcast()
		cl.mu.Unlock()
	}
}

func (cl *client) writer() {
	for range cl.wake {
		if cl.dead.Load() {
			return
		}
		for {
			cl.mu.Lock()
			buf := cl.out
			if len(buf) == 0 {
				cl.mu.Unlock()
				break
			}
			cl.out = nil
			cl.mu.Unlock()
			all := buf
			for len(buf) > 0 {
				k := min(len(buf), writeChunk)
				n, err := cl.c.Write(buf[:k])
				if n > 0 {
					cl.active.Store(sys.MonoNs())
					cl.mu.Lock()
					cl.pend -= n
					cl.cond.Broadcast()
					cl.mu.Unlock()
				}
				if err != nil {
					cl.kill()
					return
				}
				buf = buf[k:]
			}
			// keep the drained buffer's capacity for the next answers (as
			// Zig's out list), unless new output arrived meanwhile
			cl.mu.Lock()
			if cl.out == nil {
				cl.out = all[:0]
			}
			cl.mu.Unlock()
		}
	}
}

type Daemon struct {
	cfg    *config.Config
	host   string
	mu     sync.Mutex // reg, db, sample, info, jobs, plug
	fileMu sync.RWMutex
	reg    *series.Registry
	db     *store.Db
	col    collect.Collector
	sample series.Sample
	info   []byte
	jobs   *jobs.Tracker
	plug   *plug.Plug
	lock   *os.File
	// process panel: scanned every tick while a client asked within 10 s
	procs      *collect.ProcScanner
	procsUntil uint64
	// CPU package power over the current scan window (energy split)
	procsW procs.PowerMean

	clientsMu sync.Mutex
	clients   map[*client]bool
	clientIn  chan struct{} // a client was added (wakes the idle sweeper)
	listeners []net.Listener
	sockPath  string
	pending   []string

	ticks     uint64
	sampleNs  uint64
	lastInfo  uint64
	lastRetry uint64
	stop      chan struct{}
}

// SetGC applies the daemon's GC settings unless GOGC/GOMEMLIMIT are set in
// the environment: collect at 50% heap growth and aim to stay under 24 MiB.
func SetGC() {
	if _, ok := os.LookupEnv("GOGC"); !ok {
		debug.SetGCPercent(50)
	}
	if _, ok := os.LookupEnv("GOMEMLIMIT"); !ok {
		debug.SetMemoryLimit(24 << 20)
	}
}

func New(cfg *config.Config) (*Daemon, error) {
	d := &Daemon{cfg: cfg, host: sys.Hostname(), clients: map[*client]bool{}, clientIn: make(chan struct{}, 1), stop: make(chan struct{}), procs: collect.NewProcScanner()}
	if err := sys.Mkdirp(cfg.DataDir); err != nil {
		return nil, err
	}
	lf, err := os.OpenFile(cfg.DataDir+"/lock", os.O_RDWR|os.O_CREATE, 0o600)
	if err != nil {
		return nil, err
	}
	if err := syscall.Flock(int(lf.Fd()), syscall.LOCK_EX|syscall.LOCK_NB); err != nil {
		lf.Close()
		return nil, ErrAlreadyRunning
	}
	d.lock = lf
	d.reg = series.NewRegistry()
	d.db, err = store.NewDb(cfg.DataDir, cfg.Tiers, d.reg)
	if err != nil {
		return nil, err
	}
	d.db.SyncEveryNs = uint64(cfg.FsyncSeconds) * 1e9
	d.col, err = collect.New(d.reg)
	if err != nil {
		return nil, err
	}
	if cfg.Plug.URL != "" {
		if p, err := plug.New(cfg.Plug, d.reg); err == nil {
			d.plug = p
		}
	}
	if cfg.Jobs {
		t, err := jobs.NewTracker(cfg, d.col)
		if err != nil {
			return nil, err
		}
		d.jobs = t
	}
	return d, nil
}

func (d *Daemon) Close() {
	d.mu.Lock()
	d.db.Close()
	if d.jobs != nil {
		d.jobs.Close()
	}
	if d.plug != nil {
		d.plug.Close()
	}
	d.mu.Unlock()
	for _, l := range d.listeners {
		l.Close()
	}
	d.clientsMu.Lock()
	for cl := range d.clients {
		cl.kill()
	}
	d.clientsMu.Unlock()
	if d.sockPath != "" {
		os.Remove(d.sockPath)
	}
	d.col.Close()
	d.lock.Close()
}

func (d *Daemon) buildInfo() {
	var b codec.Buf
	b.String(fmt.Sprintf("host=%s\nversion=%s\nproto=%d\ninterval=%d\nsource=daemon\n", d.host, Version, proto.Version, d.cfg.Interval))
	d.col.Info(&b)
	if d.cfg.PricePerKwh != nil {
		b.String("price_per_kwh=" + sys.ZF(*d.cfg.PricePerKwh, -1) + "\ncurrency=" + d.cfg.Currency + "\n")
	}
	b.String("baseline_watts=" + sys.ZF(d.cfg.BaselineWatts, -1) + "\npsu_efficiency=" + sys.ZF(d.cfg.PsuEfficiency, -1) + "\n")
	if d.jobs != nil {
		b.String("jobs=1\n")
	} else {
		b.String("jobs=0\n")
	}
	if d.procs != nil {
		b.String("procs=" + d.procs.KeysText() + "\n")
	}
	d.info = b.B
}

func (d *Daemon) listenUnix(path string) error {
	if c, err := proto.Dial("unix:" + path); err == nil {
		c.Close()
		return ErrAlreadyRunning
	}
	os.Remove(path)
	if i := strings.LastIndexByte(path, '/'); i > 0 {
		sys.Mkdirp(path[:i])
	}
	l, err := net.Listen("unix", path)
	if err != nil {
		return err
	}
	l.(*net.UnixListener).SetUnlinkOnClose(false)
	os.Chmod(path, 0o600)
	d.listeners = append(d.listeners, l)
	d.sockPath = path
	go d.acceptLoop(l, false)
	return nil
}

func (d *Daemon) listenTCP(addr string) error {
	host, port := proto.SplitHostPort(addr)
	l, err := net.Listen("tcp", net.JoinHostPort(host, port))
	if err != nil {
		return err
	}
	d.listeners = append(d.listeners, l)
	go d.acceptLoop(l, true)
	return nil
}

func (d *Daemon) acceptLoop(l net.Listener, tcp bool) {
	for {
		c, err := l.Accept()
		if err != nil {
			if errors.Is(err, net.ErrClosed) {
				return
			}
			time.Sleep(50 * time.Millisecond)
			continue
		}
		cl := newClient(c, tcp, sys.MonoNs())
		if !d.addClient(cl) {
			c.Close()
			continue
		}
		go cl.writer()
		go d.readClient(cl)
	}
}

// addClient registers a new connection. When all slots are taken, the
// client that has been idle longest (not subscribed) makes room; if every
// client is subscribed, the new one is refused.
func (d *Daemon) addClient(cl *client) bool {
	d.clientsMu.Lock()
	defer d.clientsMu.Unlock()
	for c := range d.clients {
		if c.dead.Load() {
			delete(d.clients, c)
		}
	}
	if len(d.clients) >= maxClients {
		var victim *client
		for c := range d.clients {
			if c.subscribed.Load() {
				continue
			}
			if victim == nil || c.active.Load() < victim.active.Load() {
				victim = c
			}
		}
		if victim == nil {
			return false
		}
		victim.kill()
		delete(d.clients, victim)
	}
	d.clients[cl] = true
	select {
	case d.clientIn <- struct{}{}:
	default:
	}
	return true
}

func (d *Daemon) clientCount() int {
	d.clientsMu.Lock()
	defer d.clientsMu.Unlock()
	return len(d.clients)
}

// sweepIdle closes clients that have not subscribed and have been idle for
// idleNs (no request, no output taken): idle or half-open connections must
// not hold the 64 slots.
func (d *Daemon) sweepIdle(now uint64) {
	d.clientsMu.Lock()
	defer d.clientsMu.Unlock()
	for cl := range d.clients {
		if !cl.subscribed.Load() && now-min(now, cl.active.Load()) >= idleNs {
			cl.kill()
			delete(d.clients, cl)
		}
	}
}

// readClient reads and answers one client's requests in order. While more
// than maxOut of its output is unread it reads nothing (back-pressure);
// pipelined requests wait in the socket.
func (d *Daemon) readClient(cl *client) {
	defer func() {
		cl.kill()
		d.clientsMu.Lock()
		delete(d.clients, cl)
		d.clientsMu.Unlock()
	}()
	var in []byte
	buf := make([]byte, 16384)
	for {
		// whole frames first
		for len(in) >= 4 {
			ln := binary.LittleEndian.Uint32(in)
			if ln == 0 || ln > maxReq {
				return
			}
			if uint64(len(in)) < 4+uint64(ln) {
				break
			}
			if !cl.waitRoom() {
				return
			}
			if err := d.handle(cl, in[4], in[5:4+int(ln)]); err != nil {
				cl.queue(proto.Frame(proto.RespErr, []byte(errName(err))))
			}
			cl.active.Store(sys.MonoNs())
			in = append(in[:0], in[4+int(ln):]...)
		}
		if cl.dead.Load() || !cl.waitRoom() {
			return
		}
		// at most one full request frame buffered
		room := min(len(buf), 4+maxReq-len(in))
		n, err := cl.c.Read(buf[:room])
		in = append(in, buf[:n]...)
		if len(in) >= 4 {
			if ln := binary.LittleEndian.Uint32(in); ln == 0 || ln > maxReq {
				return
			}
		}
		if err != nil {
			// answer what arrived whole before the peer closed
			for len(in) >= 4 {
				ln := binary.LittleEndian.Uint32(in)
				if uint64(len(in)) < 4+uint64(ln) {
					break
				}
				if !cl.waitRoom() {
					return
				}
				if herr := d.handle(cl, in[4], in[5:4+int(ln)]); herr != nil {
					cl.queue(proto.Frame(proto.RespErr, []byte(errName(herr))))
				}
				in = in[4+int(ln):]
			}
			d.drain(cl)
			return
		}
	}
}

// drain waits (briefly) for the writer to hand over what is queued, so a
// client that half-closed after its requests still gets its answers.
func (d *Daemon) drain(cl *client) {
	until := sys.MonoNs() + 5e9
	for !cl.dead.Load() && cl.pending() > 0 && sys.MonoNs() < until {
		time.Sleep(5 * time.Millisecond)
	}
}

func errName(err error) string {
	if errors.Is(err, codec.ErrCorrupt) {
		return "Corrupt"
	}
	return err.Error()
}

func (d *Daemon) writeDirectory(b *codec.Buf) {
	at := proto.Begin(b, proto.RespDirectory)
	b.U32(d.reg.Generation)
	b.U16(uint16(d.reg.Count()))
	for _, s := range d.reg.List {
		proto.Str16(b, s.Name)
		b.U32(s.Scale)
	}
	proto.End(b, at)
}

func (d *Daemon) writeLive(b *codec.Buf) {
	at := proto.Begin(b, proto.RespLive)
	b.I64(d.sample.T)
	b.U16(uint16(len(d.sample.Vals)))
	for _, v := range d.sample.Vals {
		if v == codec.Missing {
			b.I32(proto.None)
		} else {
			b.I32(proto.Clamp32(v))
		}
	}
	proto.End(b, at)
}

func (d *Daemon) handle(cl *client, ty byte, payload []byte) error {
	var b codec.Buf
	switch ty {
	case proto.ReqInfo:
		d.mu.Lock()
		b.B = proto.Frame(proto.RespInfo, d.info)
		d.mu.Unlock()
	case proto.ReqSubscribe:
		d.mu.Lock()
		cl.subscribed.Store(true)
		d.writeDirectory(&b)
		cl.dirGen = d.reg.Generation
		if d.sample.T != 0 {
			d.writeLive(&b)
		}
		d.mu.Unlock()
	case proto.ReqQuery:
		r := codec.NewReader(payload)
		start, err := r.I64()
		if err != nil {
			return err
		}
		stop, err := r.I64()
		if err != nil {
			return err
		}
		step, err := r.U32()
		if err != nil {
			return err
		}
		step = max(step, 1)
		n, err := r.U16()
		if err != nil {
			return err
		}
		names := make([]string, n)
		for i := range names {
			s, err := proto.ReadStr16(r)
			if err != nil {
				return err
			}
			names[i] = string(s)
		}
		if err := checkQuery(start, stop, step, names); err != nil {
			return err
		}
		cl.queueResult(d.query(names, start, stop, step))
		return nil
	case proto.ReqJobs:
		r := codec.NewReader(payload)
		since, err := r.I64()
		if err != nil {
			since = 0
		}
		at := proto.Begin(&b, proto.RespJobs)
		d.mu.Lock()
		if d.jobs != nil {
			d.jobs.WriteJSON(&b, since)
		} else {
			b.String(`{"live":[],"done":[]}`)
		}
		d.mu.Unlock()
		proto.End(&b, at)
	case proto.ReqProcs:
		d.mu.Lock()
		d.answerProcs(cl, payload, &b)
		d.mu.Unlock()
	case proto.ReqSensors:
		at := proto.Begin(&b, proto.RespSensors)
		d.mu.Lock()
		b.String("t=" + sys.Itoa(d.sample.T) + "\n\n")
		d.col.SensorList(&b, &d.sample)
		d.mu.Unlock()
		proto.End(&b, at)
	case proto.ReqJobSeries:
		r := codec.NewReader(payload)
		key, err := proto.ReadStr16(r)
		if err != nil {
			return err
		}
		if d.jobs == nil {
			return errNoJobs
		}
		d.mu.Lock()
		res, err := d.jobs.Series(string(key))
		d.mu.Unlock()
		if err != nil {
			return err
		}
		cl.queueResult(res)
		return nil
	default:
		return errUnknown
	}
	cl.queue(b.B)
	return nil
}

// cpuWatts is the CPU package power for the Linux per-process energy
// estimate (d.mu held).
func (d *Daemon) cpuWatts() (float64, bool) {
	for _, name := range []string{"p.pkg", "p.apu.cpu"} {
		id, ok := d.reg.Find(name)
		if !ok {
			continue
		}
		v := d.sample.Get(id)
		if v == codec.Missing {
			continue
		}
		return float64(v) / float64(d.reg.Get(id).Scale), true
	}
	return 0, false
}

// answerProcs answers a process request (d.mu held). A cold start (nobody
// asked in the last 10 s) scans once and answers without rates (window=0);
// clients ask again a second later. The daemon never sleeps for a client.
func (d *Daemon) answerProcs(cl *client, payload []byte, b *codec.Buf) {
	r := codec.NewReader(payload)
	kraw, err := r.Byte()
	if err != nil {
		kraw = 0
	}
	n, err := r.U16()
	if err != nil {
		n = 20
	}
	key := int(kraw)
	if key >= procs.NKeys || !d.procs.Keys()[key] {
		key = procs.KeyCPU
	}
	now := sys.MonoNs()
	if key == procs.KeyNet {
		d.procs.WantNet(now)
	}
	if now >= d.procsUntil || d.procs.LastNs == 0 {
		d.procs.Reset()
		d.procsW = procs.PowerMean{}
		w, ok := d.cpuWatts()
		d.procs.Scan(now, w, ok)
	} else if d.procs.Due(now, 0) {
		// a request before the next tick: fresh rates
		w, ok := d.procsW.Take(d.cpuWatts())
		d.procs.Scan(now, w, ok)
	}
	d.procsUntil = sys.MonoNs() + 10e9
	args := !cl.tcp
	switch d.cfg.ProcArgs {
	case "all":
		args = true
	case "none":
		args = false
	}
	at := proto.Begin(b, proto.RespProcs)
	d.procs.Write(b, collect.ProcOpts{Key: key, N: max(int(n), 1), Args: args})
	proto.End(b, at)
}

// query reads the tier's files without holding the sampler's lock; the open
// chunk is copied under it.
func (d *Daemon) query(names []string, start, stop int64, step uint32) *store.Result {
	d.fileMu.RLock()
	defer d.fileMu.RUnlock()
	type open struct {
		si    int
		col   []int32
		scale uint32
	}
	tier := store.PickTier(&d.cfg.Tiers, start, step, sys.Now())
	res := store.NewResult(names, start, stop, step, tier.Name)
	var opens []open
	// one copy per series, shared by repeated names (a client may ask for
	// the same name 65535 times)
	copies := map[uint32][]int32{}
	d.mu.Lock()
	openStart, iv := d.db.OpenStart, d.db.Interval
	for si := range res.Series {
		id, ok := d.reg.Find(res.Series[si].Name)
		if !ok {
			continue
		}
		col, seen := copies[id]
		if !seen {
			if c := d.db.Col(id); c != nil {
				col = append([]int32(nil), c...)
			}
			copies[id] = col
		}
		if col != nil {
			opens = append(opens, open{si, col, d.reg.Get(id).Scale})
		}
	}
	d.mu.Unlock()
	store.QueryFiles(d.cfg.DataDir, tier, res)
	for _, o := range opens {
		res.AddRawSlots(o.si, openStart, iv, o.col, o.scale)
	}
	return res
}

func (d *Daemon) tick(t int64) {
	t0 := sys.MonoNs()
	d.mu.Lock()
	d.sample.Reset(d.reg.Count(), t)
	if err := d.col.Sample(&d.sample); err != nil {
		sys.Eprintf("vitals: tick failed: %v\n", err)
	}
	if d.plug != nil {
		d.plug.Sample(&d.sample)
	}
	if d.jobs != nil {
		if err := d.jobs.Tick(t, d.col); err != nil {
			sys.Eprintf("vitals: jobs: %v\n", err)
		}
	}
	if d.procs != nil {
		// processes: while asked, every 2 s, or 4 s on hosts with many
		// processes (procs.NextPeriod)
		if sys.MonoNs() < d.procsUntil {
			d.procsW.Add(d.cpuWatts())
			if now := sys.MonoNs(); d.procs.Due(now, 100e6) {
				w, ok := d.procsW.Take(d.cpuWatts())
				d.procs.Scan(now, w, ok)
			}
		}
		// nobody is asking any more: drop the kept /proc fds and old readings
		if sys.MonoNs() >= d.procsUntil && d.procs.LastNs != 0 {
			d.procs.Reset()
			d.procsW = procs.PowerMean{}
		}
	}
	sealing := t >= d.db.OpenStart+int64(d.cfg.Tiers.Raw.ChunkSecs)
	d.mu.Unlock()
	if sealing {
		d.fileMu.Lock()
	}
	d.mu.Lock()
	if err := d.db.Append(t, d.sample.Vals); err != nil {
		sys.Eprintf("vitals: tick failed: %v\n", err)
	}
	if sealing {
		d.fileMu.Unlock()
	}
	d.sampleNs += sys.MonoNs() - t0
	d.ticks++
	if len(d.pending) > 0 && sys.MonoNs()-d.lastRetry >= 30e9 {
		d.lastRetry = sys.MonoNs()
		d.retryListeners()
	}
	if sys.MonoNs()-d.lastInfo > 60e9 {
		d.buildInfo()
		d.lastInfo = sys.MonoNs()
	}
	var dir, live codec.Buf
	gen := d.reg.Generation
	d.writeLive(&live)
	d.clientsMu.Lock()
	for cl := range d.clients {
		if !cl.subscribed.Load() || cl.dead.Load() {
			continue
		}
		if cl.dirGen != gen {
			if dir.Len() == 0 {
				d.writeDirectory(&dir)
			}
			cl.dirGen = gen
			cl.queueLive(append(append([]byte(nil), dir.B...), live.B...))
		} else {
			cl.queueLive(live.B)
		}
	}
	d.clientsMu.Unlock()
	d.mu.Unlock()
}

func (d *Daemon) retryListeners() {
	var keep []string
	for _, addr := range d.pending {
		if err := d.listenTCP(addr); err == nil {
			sys.Eprintf("vitals: now listening on %s\n", addr)
		} else {
			keep = append(keep, addr)
		}
	}
	d.pending = keep
}

// Run samples and serves until SIGTERM/SIGINT.
func (d *Daemon) Run() error {
	sigs := make(chan os.Signal, 2)
	signal.Notify(sigs, syscall.SIGTERM, syscall.SIGINT)
	signal.Ignore(syscall.SIGPIPE)
	go func() {
		<-sigs
		close(d.stop)
	}()
	// unsubscribed clients idle past their limit are closed (checked every
	// s); with no client the ticker is stopped, so an idle daemon wakes only
	// to sample
	go func() {
		for {
			select {
			case <-d.stop:
				return
			case <-d.clientIn:
			}
			t := time.NewTicker(time.Second)
			for d.clientCount() > 0 {
				select {
				case <-d.stop:
					t.Stop()
					return
				case <-t.C:
					d.sweepIdle(sys.MonoNs())
				}
			}
			t.Stop()
		}
	}()
	now := sys.Now()
	d.mu.Lock()
	err := d.db.Recover(now)
	d.mu.Unlock()
	if err != nil {
		return err
	}
	if err := d.listenUnix(d.cfg.Socket); err != nil {
		sys.Eprintf("vitals: cannot listen on %s: %s\n", d.cfg.Socket, errName(err))
		if err == ErrAlreadyRunning {
			return err
		}
	}
	for _, addr := range d.cfg.Listen {
		if err := d.listenTCP(addr); err != nil {
			sys.Eprintf("vitals: cannot listen on %s: %v; retrying every 30 s\n", addr, err)
			d.pending = append(d.pending, addr)
		}
	}
	d.lastRetry = sys.MonoNs()
	d.mu.Lock()
	d.sample.Reset(d.reg.Count(), now)
	if err := d.col.Sample(&d.sample); err != nil {
		d.mu.Unlock()
		return err
	}
	d.buildInfo()
	d.lastInfo = sys.MonoNs()
	d.mu.Unlock()
	iv := int64(d.cfg.Interval) * 1e9
	next := time.Now().UnixNano()/iv*iv + iv
	timer := time.NewTimer(0)
	defer timer.Stop()
	for {
		wait := next - time.Now().UnixNano()
		if wait <= 0 {
			d.tick(next / 1e9)
			next += iv
			if behind := time.Now().UnixNano() - next; behind > 0 {
				next += behind/iv*iv + iv
			}
			runtime.Gosched()
			continue
		}
		timer.Reset(time.Duration(wait))
		select {
		case <-d.stop:
			d.mu.Lock()
			d.db.Sync()
			d.mu.Unlock()
			return nil
		case <-timer.C:
		}
	}
}

// Main runs the daemon command.
func Main(cfg *config.Config) error {
	SetGC()
	d, err := New(cfg)
	if err != nil {
		if err == ErrAlreadyRunning {
			sys.Eprintf("vitals: another daemon already uses %s\n", cfg.DataDir)
		}
		return err
	}
	defer d.Close()
	sys.Eprintf("vitals: daemon on %s: %d series, data in %s, socket %s\n", d.host, d.reg.Count(), cfg.DataDir, cfg.Socket)
	if err := d.Run(); err != nil {
		return err
	}
	avg := uint64(0)
	if d.ticks > 0 {
		avg = d.sampleNs / d.ticks / 1000
	}
	sys.Eprintf("vitals: stopping after %d samples (avg %d us/sample)\n", d.ticks, avg)
	return nil
}

var checkQuery = proto.CheckQuery
