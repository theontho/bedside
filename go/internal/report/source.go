// Package report implements the CLI reports: status, fsck, summary, jobs,
// export and the developer chunk tools.
//
// Data comes from the daemon (local socket, or --host name/address), which
// includes the open hour; without a daemon the local chunk files are read
// directly (the last, unsealed hour is then missing).
package report

import (
	"encoding/binary"
	"errors"
	"math"
	"strconv"
	"strings"
	"time"

	"vitals/internal/codec"
	"vitals/internal/config"
	"vitals/internal/energy"
	"vitals/internal/jobs"
	"vitals/internal/proto"
	"vitals/internal/store"
	"vitals/internal/sys"
)

// Errors with the names Zig prints ("vitals: <name>").
var (
	ErrBadArgs = errors.New("BadArgs")
	ErrConnect = errors.New("Connect")
)

// Source is a daemon connection or, without one, the local chunk files.
type Source struct {
	cfg      *config.Config
	conn     *proto.Conn
	addr     string
	InfoText string
	Names    []string
	Interval uint32
	Label    string
}

// Open connects to the daemon at --host (or the local socket).
func Open(cfg *config.Config, host string) (*Source, error) {
	s := &Source{cfg: cfg}
	addr := cfg.Socket
	if host != "" {
		addr = host
		for _, h := range cfg.Hosts {
			if h.Name == host {
				addr = h.Addr
			}
		}
	}
	s.addr = addr
	c, err := proto.Dial(addr)
	if err != nil {
		if host != "" {
			sys.Eprintf("vitals: cannot connect to %s\n", addr)
			return nil, ErrConnect
		}
		s.Names = localNames(cfg.DataDir)
		s.Interval = cfg.Interval
		s.Label = sys.Hostname() + " (files; open hour not included)"
		var b strings.Builder
		b.WriteString("baseline_watts=" + sys.ZF(cfg.BaselineWatts, -1) + "\npsu_efficiency=" + sys.ZF(cfg.PsuEfficiency, -1) + "\ncurrency=" + cfg.Currency + "\n")
		if cfg.PricePerKwh != nil {
			b.WriteString("price_per_kwh=" + sys.ZF(*cfg.PricePerKwh, -1) + "\n")
		}
		s.InfoText = b.String()
		return s, nil
	}
	cn := proto.NewConn(c)
	req := append(proto.SimpleReq(proto.ReqInfo), proto.SimpleReq(proto.ReqSubscribe)...)
	if err := cn.Send(req); err != nil {
		cn.Close()
		return nil, err
	}
	info, err := cn.Await(proto.RespInfo, 5*time.Second)
	if err != nil {
		cn.Close()
		return nil, err
	}
	dir, err := cn.Await(proto.RespDirectory, 5*time.Second)
	cn.Close()
	if err != nil {
		return nil, err
	}
	s.InfoText = string(info)
	// reconnect without the live subscription
	c2, err := proto.Dial(addr)
	if err != nil {
		return nil, err
	}
	s.conn = proto.NewConn(c2)
	r := codec.NewReader(dir)
	if _, err := r.U32(); err != nil {
		return nil, err
	}
	n, err := r.U16()
	if err != nil {
		return nil, err
	}
	for i := 0; i < int(n); i++ {
		nm, err := proto.ReadStr16(r)
		if err != nil {
			return nil, err
		}
		if _, err := r.U32(); err != nil {
			return nil, err
		}
		s.Names = append(s.Names, string(nm))
	}
	iv, ok := s.Num("interval")
	if !ok {
		iv = 1
	}
	s.Interval = uint32(max(1, sys.ClampInt(iv, 86400)))
	if h, ok := s.Get("host"); ok {
		s.Label = h
	} else {
		s.Label = addr
	}
	return s, nil
}

func (s *Source) Close() {
	if s.conn != nil {
		s.conn.Close()
	}
}

// Connected reports whether a daemon answers.
func (s *Source) Connected() bool { return s.conn != nil }

func (s *Source) Get(key string) (string, bool) {
	for _, line := range strings.Split(s.InfoText, "\n") {
		if eq := strings.IndexByte(line, '='); eq >= 0 && line[:eq] == key {
			return line[eq+1:], true
		}
	}
	return "", false
}

func (s *Source) Num(key string) (float64, bool) {
	v, ok := s.Get(key)
	if !ok {
		return 0, false
	}
	f, err := strconv.ParseFloat(v, 64)
	return f, err == nil
}

func (s *Source) Params() energy.Params {
	p := energy.DefaultParams()
	if v, ok := s.Num("baseline_watts"); ok {
		p.BaselineWatts = v
	}
	if v, ok := s.Num("psu_efficiency"); ok {
		p.PsuEfficiency = v
	}
	return p
}

// Query returns buckets from the daemon or the local files.
func (s *Source) Query(names []string, start, end int64, step uint32) (*proto.RFrame, error) {
	if s.conn != nil {
		var b codec.Buf
		proto.EncodeQuery(&b, start, end, step, names)
		if err := s.conn.Send(b.B); err != nil {
			return nil, err
		}
		payload, err := s.conn.Await(proto.RespResult, 60*time.Second)
		if err != nil {
			return nil, err
		}
		f, err := proto.DecodeResult(payload)
		if err != nil {
			return nil, err
		}
		// callers index series by position: a daemon must answer every name
		if len(f.Series) != len(names) {
			return nil, codec.ErrCorrupt
		}
		return f, nil
	}
	// the daemon's limits: a huge --since must not allocate gigabytes
	if err := proto.CheckQuery(start, end, step, names); err != nil {
		return nil, err
	}
	tier := store.PickTier(&s.cfg.Tiers, start, step, sys.Now())
	res := store.NewResult(names, start, end, step, tier.Name)
	store.QueryFiles(s.cfg.DataDir, tier, res)
	return ToFrame(res), nil
}

// JobsJSON returns {"live":[...],"done":[...]} from the daemon or files.
func (s *Source) JobsJSON(since int64) ([]byte, error) {
	if s.conn != nil {
		var b [13]byte
		binary.LittleEndian.PutUint32(b[:], 9)
		b[4] = proto.ReqJobs
		binary.LittleEndian.PutUint64(b[5:], uint64(since))
		if err := s.conn.Send(b[:]); err != nil {
			return nil, err
		}
		return s.conn.Await(proto.RespJobs, 30*time.Second)
	}
	var out codec.Buf
	out.String(`{"live":[],"done":[`)
	if err := jobs.AppendSummaries(s.cfg.DataDir+"/jobs", since, &out); err != nil {
		return nil, err
	}
	out.String("]}")
	return out.B, nil
}

// ToFrame converts a local query result to the wire form.
func ToFrame(res *store.Result) *proto.RFrame {
	f := &proto.RFrame{Start: res.Start, Step: res.Step, Nb: uint32(res.Nb), Tier: res.Tier, Series: make([]proto.RSeries, len(res.Series))}
	for i, sr := range res.Series {
		sc := sr.Scale
		if sc == 0 {
			sc = 1
		}
		fs := proto.RSeries{Name: sr.Name, Scale: sc, B: make([]proto.Bucket, res.Nb)}
		for k := range sr.Aggs {
			ag := &sr.Aggs[k]
			if ag.N == 0 {
				fs.B[k] = proto.Bucket{N: 0, Min: proto.None, Avg: proto.None, Max: proto.None}
			} else {
				fs.B[k] = proto.Bucket{N: int32(min(ag.N, 1<<31-1)), Min: proto.Clamp32(ag.Min), Avg: proto.Clamp32(sys.RoundI64(ag.Sum / float64(ag.N))), Max: proto.Clamp32(ag.Max)}
			}
		}
		f.Series[i] = fs
	}
	return f
}

// localNames lists series in the newest raw chunks (no daemon running).
func localNames(root string) []string {
	dir := store.TierDir(root, "raw")
	starts := store.ListChunks(dir)
	var list []string
	seenNames := map[string]bool{}
	for i, seen := len(starts), 0; i > 0 && seen < 3; seen++ {
		i--
		data, err := store.ReadChunk(dir, starts[i])
		if err != nil {
			continue
		}
		cr, err := store.OpenChunk(data)
		if err != nil {
			continue
		}
		for {
			e, err := cr.Next()
			if e == nil || err != nil {
				break
			}
			if n := string(e.Name); !seenNames[n] {
				seenNames[n] = true
				list = append(list, n)
			}
		}
	}
	return list
}

func real(v int32, scale uint32) float64 { return float64(v) / float64(max(scale, 1)) }

func pickStep(interval uint32, span int64, cap int) uint32 {
	sum := span + int64(cap)
	if sum < span {
		sum = math.MaxInt64 // saturate, as Zig's +|
	}
	per := store.FloorDiv(sum-1, int64(cap))
	// at most a year per bucket (a span of thousands of years is not data)
	step := uint32(min(max(per, int64(interval)), 365*86400))
	if step > 60 {
		step = uint32((uint64(step) + 59) / 60 * 60)
	} else {
		step = (step + interval - 1) / interval * interval
	}
	return step
}

func fmtTime(t int64) string { return sys.FmtLocal(t) }

func parseSince(arg, def string) (int64, error) {
	txt := arg
	if txt == "" {
		txt = def
	}
	if t, ok := sys.ParseTime(txt, sys.Now()); ok {
		return t, nil
	}
	if d, ok := sys.ParseDuration(txt); ok {
		return sys.Now() - d, nil
	}
	sys.Eprintf("vitals: bad --since '%s' (use 7d, 12h, 30m or YYYY-MM-DD[ HH:MM])\n", txt)
	return 0, ErrBadArgs
}

func jsonNum(out *sys.Out, v float64, ok bool) {
	if ok && !isInfNaN(v) {
		out.Write(sys.ZF(v, 3))
	} else {
		out.Write("null")
	}
}

func jsonStr(out *sys.Out, s string) {
	var b codec.Buf
	jobs.JSONStr(&b, s)
	out.WriteBytes(b.B)
}
