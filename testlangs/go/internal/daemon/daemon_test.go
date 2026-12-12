package daemon

import (
	"encoding/binary"
	"math"
	"net"
	"os"
	"strings"
	"testing"
	"time"

	"vitals/internal/codec"
	"vitals/internal/collect"
	"vitals/internal/config"
	"vitals/internal/procs"
	"vitals/internal/proto"
	"vitals/internal/series"
	"vitals/internal/store"
)

type fakeCol struct {
	reg *series.Registry
	n   int64
	sh  collect.Shared
}

func (f *fakeCol) Sample(s *series.Sample) error {
	f.n++
	s.Set(f.reg.Add("cpu", 10), 100+f.n)
	if f.n > 3 {
		s.Set(f.reg.Add("late", 1), f.n) // the directory grows
	}
	return nil
}
func (f *fakeCol) Info(b *codec.Buf)       { b.String("os=test\n") }
func (f *fakeCol) Shared() *collect.Shared { return &f.sh }
func (f *fakeCol) SensorList(b *codec.Buf, s *series.Sample) {
	b.String("cpu\tfake\tC\t50.00\n")
}
func (f *fakeCol) Close() {}

func newTestDaemon(t *testing.T) (*Daemon, string) {
	dir := t.TempDir()
	cfg := config.Default()
	cfg.DataDir = dir
	cfg.Socket = dir + "/sock"
	cfg.Jobs = false
	cfg.Interval = 1
	cfg.Tiers.Raw.Interval = 1
	reg := series.NewRegistry()
	db, err := store.NewDb(dir, cfg.Tiers, reg)
	if err != nil {
		t.Fatal(err)
	}
	d := &Daemon{cfg: cfg, host: "test", clients: map[*client]bool{}, stop: make(chan struct{}), reg: reg, db: db, col: &fakeCol{reg: reg}, procs: collect.NewProcScanner()}
	if err := d.db.Recover(time.Now().Unix()); err != nil {
		t.Fatal(err)
	}
	if err := d.listenUnix(cfg.Socket); err != nil {
		t.Fatal(err)
	}
	d.sample.Reset(0, time.Now().Unix())
	d.col.Sample(&d.sample)
	d.buildInfo()
	t.Cleanup(func() {
		for _, l := range d.listeners {
			l.Close()
		}
		d.db.Close()
	})
	return d, cfg.Socket
}

func dial(t *testing.T, sock string) *proto.Conn {
	c, err := proto.Dial(sock)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { c.Close() })
	return proto.NewConn(c)
}

func query(start, stop int64, step uint32, names ...string) []byte {
	var b codec.Buf
	proto.EncodeQuery(&b, start, stop, step, names)
	return b.B
}

func TestProtocol(t *testing.T) {
	d, sock := newTestDaemon(t)
	cn := dial(t, sock)
	cn.Send(proto.SimpleReq(proto.ReqInfo))
	info, err := cn.Await(proto.RespInfo, 2*time.Second)
	if err != nil || string(info[:10]) != "host=test\n" {
		t.Fatal(string(info), err)
	}
	// hostile ranges: Zig overflows on stop - start
	for _, q := range [][]byte{query(math.MinInt64, math.MaxInt64, 1, "cpu"), query(10, 5, 1, "cpu"), query(0, 1<<40, 1, "cpu")} {
		cn.Send(q)
		if _, err := cn.Await(proto.RespResult, 2*time.Second); err != proto.ErrServerError {
			t.Fatal("hostile range answered", err)
		}
	}
	// a response that would exceed the frame limit
	names := make([]string, 200)
	for i := range names {
		names[i] = "cpu"
	}
	cn.Send(query(0, 199_000, 1, names...))
	if _, err := cn.Await(proto.RespResult, 2*time.Second); err != proto.ErrServerError {
		t.Fatal("too large answered")
	}
	cn.Send(proto.SimpleReq('z'))
	if _, err := cn.Await(proto.RespResult, 2*time.Second); err != proto.ErrServerError {
		t.Fatal("unknown answered")
	}
	// truncated query payload
	cn.Send(proto.Frame(proto.ReqQuery, []byte{1, 2, 3}))
	if _, err := cn.Await(proto.RespResult, 2*time.Second); err != proto.ErrServerError {
		t.Fatal("truncated answered")
	}
	// live stream and a growing directory
	sub := dial(t, sock)
	sub.Send(proto.SimpleReq(proto.ReqSubscribe))
	if _, err := sub.Await(proto.RespDirectory, 2*time.Second); err != nil {
		t.Fatal(err)
	}
	now := time.Now().Unix()
	for i := int64(0); i < 5; i++ {
		d.tick(now + i)
	}
	dir, err := sub.Await(proto.RespDirectory, 2*time.Second)
	if err != nil || binary.LittleEndian.Uint16(dir[4:]) != 2 {
		t.Fatal("no new directory", err)
	}
	live, err := sub.Await(proto.RespLive, 2*time.Second)
	if err != nil || len(live) < 10 {
		t.Fatal(err)
	}
	// a query sees the open hour
	cn.Send(query(now-10, now+10, 1, "cpu", "nope"))
	p, err := cn.Await(proto.RespResult, 2*time.Second)
	if err != nil {
		t.Fatal(err)
	}
	f, err := proto.DecodeResult(p)
	if err != nil || f.Find("cpu").Scale != 10 || f.Find("cpu").B[10].N != 1 || f.Find("nope").B[0].N != 0 {
		t.Fatal("query result", err)
	}
	// a malformed frame disconnects the client
	bad := dial(t, sock)
	bad.Send([]byte{0, 0, 0, 0, 'i'})
	if _, err := bad.Await(proto.RespInfo, 2*time.Second); err == nil {
		t.Fatal("zero-length frame accepted")
	}
}

func TestCheckQuery(t *testing.T) {
	names := []string{"cpu", "mem.used"}
	ok := func(start, stop int64, step uint32, n []string) error { return checkQuery(start, stop, step, n) }
	if ok(1_800_000_000, 1_800_003_600, 1, names) != nil || ok(0, 200_000, 1, names[:1]) != nil {
		t.Fatal("valid query rejected")
	}
	for _, c := range [][3]int64{{math.MinInt64, math.MaxInt64, 1}, {math.MinInt64, 0, math.MaxUint32}, {0, math.MaxInt64, math.MaxUint32}, {5, 5, 1}, {0, 200_001, 1}} {
		if ok(c[0], c[1], uint32(c[2]), names) != errBadRange {
			t.Fatal("not BadRange", c)
		}
	}
	many := make([]string, 80)
	for i := range many {
		many[i] = "x"
	}
	if ok(0, 200_000, 1, many) != errTooLarge || ok(0, 3600, 1, many) != nil {
		t.Fatal("TooLarge")
	}
}

func TestIdleClientsClosedAndEvicted(t *testing.T) {
	// Zig regression: 64 idle connections locked every other client out
	d := &Daemon{clients: map[*client]bool{}}
	var cls []*client
	for i := 0; i < maxClients; i++ {
		a, b := net.Pipe()
		t.Cleanup(func() { a.Close(); b.Close() })
		cl := newClient(a, true, uint64(1000+i))
		if !d.addClient(cl) {
			t.Fatal("refused below the limit")
		}
		cls = append(cls, cl)
	}
	// the TUI keeps its subscription however long it is quiet
	cls[0].subscribed.Store(true)
	a, b := net.Pipe()
	t.Cleanup(func() { a.Close(); b.Close() })
	newest := newClient(a, true, 5000)
	if !d.addClient(newest) || len(d.clients) != maxClients || !cls[1].dead.Load() || cls[0].dead.Load() {
		t.Fatal("the oldest idle client was not evicted")
	}
	// every slot subscribed: the newcomer is refused, nobody is evicted
	for cl := range d.clients {
		cl.subscribed.Store(true)
	}
	a2, b2 := net.Pipe()
	t.Cleanup(func() { a2.Close(); b2.Close() })
	if d.addClient(newClient(a2, true, 6000)) || len(d.clients) != maxClients {
		t.Fatal("a newcomer displaced a subscriber")
	}
	for cl := range d.clients {
		if cl != cls[0] {
			cl.subscribed.Store(false)
		}
	}
	d.sweepIdle(5000 + idleNs - 1)
	if len(d.clients) != 2 || !d.clients[newest] || !d.clients[cls[0]] {
		t.Fatal("idle sweep", len(d.clients))
	}
	d.sweepIdle(5000 + idleNs)
	if len(d.clients) != 1 || !d.clients[cls[0]] {
		t.Fatal("idle sweep at 30 s", len(d.clients))
	}
	d.sweepIdle(math.MaxUint64)
	if len(d.clients) != 1 {
		t.Fatal("a subscriber was swept")
	}
}

func TestRequestOfExactly1MiB(t *testing.T) {
	// Zig regression: the buffered frame, header included, was compared to 1 MiB
	_, sock := newTestDaemon(t)
	for _, ln := range []int{maxReq, maxReq + 1} {
		cn := dial(t, sock)
		frame := make([]byte, 4+ln)
		binary.LittleEndian.PutUint32(frame, uint32(ln))
		frame[4] = proto.ReqInfo
		go cn.Send(frame)
		_, err := cn.Await(proto.RespInfo, 5*time.Second)
		if (err == nil) != (ln == maxReq) {
			t.Fatal(ln, err)
		}
	}
}

func TestBigAnswerThenPipelinedRequest(t *testing.T) {
	// an 11 MB answer (65 535 one-letter names over 10 buckets) is delivered
	// whole although the client reads it late; the next request waits
	_, sock := newTestDaemon(t)
	names := make([]string, 65535)
	for i := range names {
		names[i] = "x"
	}
	if checkQuery(0, 10, 1, names) != nil {
		t.Fatal("checkQuery")
	}
	cn := dial(t, sock)
	cn.Send(append(query(0, 10, 1, names...), proto.SimpleReq(proto.ReqInfo)...))
	time.Sleep(300 * time.Millisecond) // the daemon is now over its backlog
	p, err := cn.Await(proto.RespResult, 10*time.Second)
	if err != nil || len(p) < 10<<20 {
		t.Fatal("big answer", err, len(p))
	}
	if _, err := cn.Await(proto.RespInfo, 5*time.Second); err != nil {
		t.Fatal("request after the big answer", err)
	}
}

func TestStalledSubscriberDropped(t *testing.T) {
	a, b := net.Pipe()
	defer b.Close()
	cl := newClient(a, false, 0)
	cl.queue(make([]byte, maxOut+1)) // an answer may pass the backlog
	if cl.dead.Load() {
		t.Fatal("answer dropped the client")
	}
	cl.queueLive([]byte{1})
	if !cl.dead.Load() {
		t.Fatal("stalled subscriber kept")
	}
	c2 := newClient(a, false, 0)
	c2.queue(make([]byte, maxOutHard+1))
	if !c2.dead.Load() {
		t.Fatal("past the hard cap")
	}
}

func TestProcsAndSensors(t *testing.T) {
	_, sock := newTestDaemon(t)
	cn := dial(t, sock)
	cn.Send(proto.SimpleReq(proto.ReqInfo))
	info, err := cn.Await(proto.RespInfo, 2*time.Second)
	if err != nil || !strings.Contains(string(info), "\nprocs=cpu,mem,disk,") {
		t.Fatal(string(info), err)
	}
	for k := byte(0); k < 6; k++ {
		cn.Send(proto.Frame(proto.ReqProcs, []byte{k, 5, 0}))
		p, err := cn.Await(proto.RespProcs, 5*time.Second)
		if err != nil {
			t.Fatal(err)
		}
		h, rows := procs.Parse(string(p), 50)
		if len(rows) == 0 || len(rows) > 5 || h.Procs == 0 || rows[0].Name == "" {
			t.Fatal(k, string(p))
		}
		// unknown keys fall back to cpu; net only where supported
		if (k == 5 || (k == procs.KeyNet && !h.Keys[procs.KeyNet])) != (h.Sort == procs.KeyCPU && k != procs.KeyCPU) {
			t.Fatal("sort", k, h.Sort)
		}
		// command lines go to Unix-socket clients
		if k == 1 && rows[0].Args == "" && rows[0].Pid == int32(os.Getpid()) {
			t.Fatal("no args over the socket")
		}
	}
	cn.Send(proto.SimpleReq(proto.ReqSensors))
	p, err := cn.Await(proto.RespSensors, 2*time.Second)
	if err != nil || !strings.HasPrefix(string(p), "t=") || !strings.Contains(string(p), "\n\ncpu\tfake") {
		t.Fatal(string(p), err)
	}
}
