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
	"vitals/internal/proto"
	"vitals/internal/series"
	"vitals/internal/store"
	"vitals/internal/sys"
)

const (
	Version    = "0.1.0"
	maxClients = 64
	maxOut     = 8 << 20
	maxBuckets = 200_000
)

var (
	ErrAlreadyRunning = errors.New("AlreadyRunning")
	errBadRange       = errors.New("BadRange")
	errTooLarge       = errors.New("TooLarge")
	errUnknown        = errors.New("UnknownRequest")
	errNoJobs         = errors.New("NoJobs")
)

type client struct {
	c          net.Conn
	mu         sync.Mutex
	out        []byte
	wake       chan struct{}
	subscribed bool
	dirGen     uint32
	dead       atomic.Bool
}

// queue appends frame bytes for the writer. As in Zig, a single answer (up
// to the 16 MiB frame limit) is streamed out; a client is dropped when more
// than 8 MiB is waiting behind output it has not read yet.
func (cl *client) queue(b []byte) {
	cl.mu.Lock()
	over := len(cl.out) > 0 && len(cl.out)+len(b) > maxOut
	if !over {
		cl.out = append(cl.out, b...)
	}
	cl.mu.Unlock()
	if over {
		cl.kill()
		return
	}
	select {
	case cl.wake <- struct{}{}:
	default:
	}
}

func (cl *client) kill() {
	if !cl.dead.Swap(true) {
		cl.c.Close()
		select {
		case cl.wake <- struct{}{}:
		default:
		}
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
			cl.out = nil
			cl.mu.Unlock()
			if len(buf) == 0 {
				break
			}
			if _, err := cl.c.Write(buf); err != nil {
				cl.kill()
				return
			}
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

	clientsMu sync.Mutex
	clients   map[*client]bool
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
	d := &Daemon{cfg: cfg, host: sys.Hostname(), clients: map[*client]bool{}, stop: make(chan struct{})}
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
	if sys.IsLinux && cfg.Jobs {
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
	go d.acceptLoop(l)
	return nil
}

func (d *Daemon) listenTCP(addr string) error {
	host, port := proto.SplitHostPort(addr)
	l, err := net.Listen("tcp", net.JoinHostPort(host, port))
	if err != nil {
		return err
	}
	d.listeners = append(d.listeners, l)
	go d.acceptLoop(l)
	return nil
}

func (d *Daemon) acceptLoop(l net.Listener) {
	for {
		c, err := l.Accept()
		if err != nil {
			if errors.Is(err, net.ErrClosed) {
				return
			}
			time.Sleep(50 * time.Millisecond)
			continue
		}
		d.clientsMu.Lock()
		if len(d.clients) >= maxClients {
			d.clientsMu.Unlock()
			c.Close()
			continue
		}
		cl := &client{c: c, wake: make(chan struct{}, 1), dirGen: math.MaxUint32}
		d.clients[cl] = true
		d.clientsMu.Unlock()
		go cl.writer()
		go d.readClient(cl)
	}
}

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
		n, err := cl.c.Read(buf)
		in = append(in, buf[:n]...)
		if len(in) > 1<<20+4 {
			return
		}
		start := 0
		for len(in)-start >= 4 {
			ln := binary.LittleEndian.Uint32(in[start:])
			if ln == 0 || ln > proto.MaxRequest {
				return
			}
			if uint64(len(in)-start) < 4+uint64(ln) {
				break
			}
			ty := in[start+4]
			payload := in[start+5 : start+4+int(ln)]
			if err := d.handle(cl, ty, payload); err != nil {
				cl.queue(proto.Frame(proto.RespErr, []byte(errName(err))))
			}
			start += 4 + int(ln)
		}
		in = append(in[:0], in[start:]...)
		if err != nil || cl.dead.Load() {
			return
		}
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
		cl.subscribed = true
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
		res := d.query(names, start, stop, step)
		proto.EncodeResult(&b, res)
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
		proto.EncodeResult(&b, res)
	default:
		return errUnknown
	}
	cl.queue(b.B)
	return nil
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
		if !cl.subscribed || cl.dead.Load() {
			continue
		}
		if cl.dirGen != gen {
			if dir.Len() == 0 {
				d.writeDirectory(&dir)
			}
			cl.dirGen = gen
			cl.queue(append(append([]byte(nil), dir.B...), live.B...))
		} else {
			cl.queue(live.B)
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

// checkQuery validates a client's query before any arithmetic on it (Zig's
// daemon.checkQuery): extreme times must not overflow, and the answer must
// fit in one frame.
func checkQuery(start, stop int64, step uint32, names []string) error {
	sane := func(t int64) bool { return t > -sys.SaneTime && t < sys.SaneTime }
	if !sane(start) || !sane(stop) || stop <= start {
		return errBadRange
	}
	span := uint64(stop - start)
	st := uint64(max(step, 1))
	if span/st > maxBuckets {
		return errBadRange
	}
	nb := (span + st - 1) / st
	// 'R' frame: type, start, step, nb, tier, count, then per series its
	// name, scale and 16 bytes per bucket
	size := uint64(1 + 8 + 4 + 4 + 2 + 3 + 2)
	for _, nm := range names {
		size += 2 + uint64(len(nm)) + 4 + nb*16
	}
	if size > proto.MaxFrame {
		return errTooLarge
	}
	return nil
}
