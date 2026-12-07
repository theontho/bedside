package daemon

import (
	"encoding/binary"
	"math"
	"net"
	"testing"
	"time"

	"vitals/internal/codec"
	"vitals/internal/collect"
	"vitals/internal/config"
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
func (f *fakeCol) Close()                  {}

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
	d := &Daemon{cfg: cfg, host: "test", clients: map[*client]bool{}, stop: make(chan struct{}), reg: reg, db: db, col: &fakeCol{reg: reg}}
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
	})
	return d, cfg.Socket
}

func dial(t *testing.T, sock string) *proto.Conn {
	c, err := net.Dial("unix", sock)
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
