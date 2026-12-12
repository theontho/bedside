// Package proto is the daemon wire protocol (read-only). See docs/PROTOCOL.md.
//
// Frame: u32 LE length N, then N bytes: u8 type, payload. Strings are u16
// length + bytes.
package proto

import (
	"encoding/binary"
	"errors"
	"fmt"
	"math"
	"net"
	"os"
	"strings"
	"syscall"
	"time"

	"vitals/internal/codec"
	"vitals/internal/store"
	"vitals/internal/sys"
)

const (
	MaxFrame    = 16 << 20
	MaxRequest  = 1 << 20
	Version     = 1
	PortDefault = "7777"
	None        = math.MinInt32
)

// Requests.
const (
	ReqInfo      = 'i'
	ReqSubscribe = 's'
	ReqQuery     = 'q'
	ReqJobs      = 'j'
	ReqJobSeries = 'k'
	ReqProcs     = 'p'
	ReqSensors   = 'n'
)

// Responses.
const (
	RespInfo      = 'I'
	RespDirectory = 'D'
	RespLive      = 'L'
	RespResult    = 'R'
	RespJobs      = 'J'
	RespProcs     = 'P'
	RespSensors   = 'N'
	RespErr       = 'E'
)

var (
	ErrCorrupt     = codec.ErrCorrupt
	ErrTimeout     = errors.New("Timeout")
	ErrClosed      = errors.New("Closed")
	ErrServerError = errors.New("ServerError")
	ErrConnect     = errors.New("Connect")
	ErrBadRange    = errors.New("BadRange")
	ErrTooLarge    = errors.New("TooLarge")
)

// MaxBuckets is the most buckets one query may ask for.
const MaxBuckets = 200_000

// CheckQuery validates a query before any arithmetic on it (Zig's
// proto.checkQuery): extreme times must not overflow, and the answer must
// fit in one frame. The daemon applies it to clients' queries, the CLI to
// --since/--until when it reads the data files itself.
func CheckQuery(start, stop int64, step uint32, names []string) error {
	sane := func(t int64) bool { return t > -sys.SaneTime && t < sys.SaneTime }
	if !sane(start) || !sane(stop) || stop <= start {
		return ErrBadRange
	}
	span := uint64(stop - start)
	st := uint64(max(step, 1))
	if span/st > MaxBuckets {
		return ErrBadRange
	}
	nb := (span + st - 1) / st
	// 'R' frame: type, start, step, nb, tier, count, then per series its
	// name, scale and 16 bytes per bucket
	size := uint64(1 + 8 + 4 + 4 + 2 + 3 + 2)
	for _, nm := range names {
		size += 2 + uint64(len(nm)) + 4 + nb*16
	}
	if size > MaxFrame {
		return ErrTooLarge
	}
	return nil
}

// Begin starts a frame of type ty in b; returns the offset for End.
func Begin(b *codec.Buf, ty byte) int {
	at := b.Len()
	b.U32(0)
	b.Byte(ty)
	return at
}

func End(b *codec.Buf, at int) {
	binary.LittleEndian.PutUint32(b.B[at:], uint32(b.Len()-at-4))
}

// Frame builds a whole frame.
func Frame(ty byte, payload []byte) []byte {
	var b codec.Buf
	at := Begin(&b, ty)
	b.Bytes(payload)
	End(&b, at)
	return b.B
}

func Str16(b *codec.Buf, s string) {
	n := min(len(s), 65535)
	b.U16(uint16(n))
	b.String(s[:n])
}

func ReadStr16(r *codec.Reader) ([]byte, error) {
	n, err := r.U16()
	if err != nil {
		return nil, err
	}
	return r.Take(uint64(n))
}

// Clamp32 clamps a stored value to the wire's i32 range (NONE excluded).
func Clamp32(v int64) int32 { return int32(max(math.MinInt32+1, min(math.MaxInt32, v))) }

// EncodeResult appends an 'R' frame.
func EncodeResult(b *codec.Buf, res *store.Result) {
	at := Begin(b, RespResult)
	b.I64(res.Start)
	b.U32(res.Step)
	b.U32(uint32(res.Nb))
	Str16(b, res.Tier)
	b.U16(uint16(len(res.Series)))
	for _, s := range res.Series {
		Str16(b, s.Name)
		sc := s.Scale
		if sc == 0 {
			sc = 1
		}
		b.U32(sc)
		for i := range s.Aggs {
			a := &s.Aggs[i]
			if a.N == 0 {
				b.I32(0)
				b.I32(None)
				b.I32(None)
				b.I32(None)
			} else {
				avg, _ := a.Avg()
				b.I32(int32(min(a.N, math.MaxInt32)))
				b.I32(Clamp32(a.Min))
				b.I32(Clamp32(sys.RoundI64(avg)))
				b.I32(Clamp32(a.Max))
			}
		}
	}
	End(b, at)
}

// ResultSize is the size of the 'R' frame EncodeResult writes for res.
func ResultSize(res *store.Result) int {
	n := 4 + 1 + 8 + 4 + 4 + 2 + min(len(res.Tier), 65535) + 2
	for i := range res.Series {
		s := &res.Series[i]
		n += 2 + min(len(s.Name), 65535) + 4 + 16*len(s.Aggs)
	}
	return n
}

// ResultBytes is the size of the 'R' frame EncodeResult would write.
func ResultBytes(names []string, nb int, tier string) int64 {
	n := int64(4 + 1 + 8 + 4 + 4 + 2 + len(tier) + 2)
	for _, s := range names {
		n += int64(2+min(len(s), 65535)+4) + 16*int64(nb)
	}
	return n
}

type Bucket struct{ N, Min, Avg, Max int32 }

type RSeries struct {
	Name  string
	Scale uint32
	B     []Bucket
}

type RFrame struct {
	Start  int64
	Step   uint32
	Nb     uint32
	Tier   string
	Series []RSeries
}

func (f *RFrame) Find(name string) *RSeries {
	for i := range f.Series {
		if f.Series[i].Name == name {
			return &f.Series[i]
		}
	}
	return nil
}

// DecodeResult decodes an 'R' payload (after the type byte).
func DecodeResult(payload []byte) (*RFrame, error) {
	r := codec.NewReader(payload)
	f := &RFrame{}
	var err error
	if f.Start, err = r.I64(); err != nil {
		return nil, err
	}
	if f.Step, err = r.U32(); err != nil {
		return nil, err
	}
	if f.Nb, err = r.U32(); err != nil {
		return nil, err
	}
	tier, err := ReadStr16(r)
	if err != nil {
		return nil, err
	}
	f.Tier = string(tier)
	ns, err := r.U16()
	if err != nil {
		return nil, err
	}
	f.Series = make([]RSeries, ns)
	for i := range f.Series {
		s := &f.Series[i]
		name, err := ReadStr16(r)
		if err != nil {
			return nil, err
		}
		s.Name = string(name)
		if s.Scale, err = r.U32(); err != nil {
			return nil, err
		}
		if uint64(f.Nb)*16 > uint64(r.Rest()) {
			return nil, ErrCorrupt
		}
		s.B = make([]Bucket, f.Nb)
		raw, _ := r.Take(uint64(f.Nb) * 16)
		for k := range s.B {
			o := k * 16
			s.B[k] = Bucket{
				N:   int32(binary.LittleEndian.Uint32(raw[o:])),
				Min: int32(binary.LittleEndian.Uint32(raw[o+4:])),
				Avg: int32(binary.LittleEndian.Uint32(raw[o+8:])),
				Max: int32(binary.LittleEndian.Uint32(raw[o+12:])),
			}
		}
	}
	return f, nil
}

// EncodeQuery appends a 'q' frame.
func EncodeQuery(b *codec.Buf, start, stop int64, step uint32, names []string) {
	at := Begin(b, ReqQuery)
	b.I64(start)
	b.I64(stop)
	b.U32(step)
	b.U16(uint16(len(names)))
	for _, n := range names {
		Str16(b, n)
	}
	End(b, at)
}

// ---------------------------------------------------------------- connections

// SplitHostPort splits "host:port" at the last colon (default port 7777)
// and strips IPv6 brackets.
func SplitHostPort(addr string) (string, string) {
	host, port := addr, PortDefault
	if i := strings.LastIndexByte(addr, ':'); i >= 0 {
		host, port = addr[:i], addr[i+1:]
	}
	return strings.Trim(host, "[]"), port
}

// IsUnixAddr reports whether addr names a local socket/pipe path.
func IsUnixAddr(addr string) (string, bool) {
	p := strings.TrimPrefix(addr, "unix:")
	if p == "" {
		return "", false
	}
	if p[0] == '/' || p[0] == '.' || strings.HasPrefix(p, `\\`) {
		return p, true
	}
	if len(p) >= 3 && p[1] == ':' && (p[2] == '\\' || p[2] == '/') &&
		((p[0] >= 'a' && p[0] <= 'z') || (p[0] >= 'A' && p[0] <= 'Z')) {
		return p, true
	}
	return "", false
}

// Dial connects to "unix:/path", "/path", a Windows pipe/path, or "host:port"
// with a 3 s timeout.
func Dial(addr string) (net.Conn, error) {
	if p, ok := IsUnixAddr(addr); ok {
		c, err := DialLocal(p, 3*time.Second)
		if err != nil {
			return nil, ErrConnect
		}
		return c, nil
	}
	host, port := SplitHostPort(addr)
	c, err := net.DialTimeout("tcp", net.JoinHostPort(host, port), 3*time.Second)
	if err != nil {
		return nil, ErrConnect
	}
	return c, nil
}

// Frm is one received frame; Payload is only valid until the next Fill.
type Frm struct {
	Ty      byte
	Payload []byte
}

// Conn is a buffered frame reader for clients.
type Conn struct {
	C     net.Conn
	in    []byte
	start int
}

func NewConn(c net.Conn) *Conn { return &Conn{C: c} }

func (cn *Conn) Close() { cn.C.Close() }

func (cn *Conn) Send(data []byte) error {
	cn.C.SetWriteDeadline(time.Now().Add(10 * time.Second))
	_, err := cn.C.Write(data)
	return err
}

// Poll returns the next complete buffered frame, if any.
func (cn *Conn) Poll() (*Frm, error) {
	avail := cn.in[cn.start:]
	if len(avail) < 4 {
		return nil, nil
	}
	n := binary.LittleEndian.Uint32(avail)
	if n == 0 || n > MaxFrame {
		return nil, ErrCorrupt
	}
	if uint64(len(avail)) < 4+uint64(n) {
		return nil, nil
	}
	cn.start += 4 + int(n)
	return &Frm{Ty: avail[4], Payload: avail[5 : 4+n]}, nil
}

// Fill reads more bytes (call when Poll returned nil). It invalidates
// payloads returned earlier. Returns false at EOF; ErrTimeout when nothing
// arrived within timeout.
func (cn *Conn) Fill(timeout time.Duration) (bool, error) {
	if cn.start > 0 {
		rest := copy(cn.in, cn.in[cn.start:])
		cn.in = cn.in[:rest]
		cn.start = 0
	}
	if cap(cn.in)-len(cn.in) < 65536 {
		nb := make([]byte, len(cn.in), 2*cap(cn.in)+65536)
		copy(nb, cn.in)
		cn.in = nb
	}
	if timeout > 0 {
		cn.C.SetReadDeadline(time.Now().Add(timeout))
	} else {
		cn.C.SetReadDeadline(time.Time{})
	}
	k, err := cn.C.Read(cn.in[len(cn.in):cap(cn.in)])
	cn.in = cn.in[:len(cn.in)+k]
	if k > 0 {
		return true, nil
	}
	if err != nil {
		if errors.Is(err, os.ErrDeadlineExceeded) {
			return false, ErrTimeout
		}
		if errors.Is(err, syscall.EINTR) {
			return false, err
		}
	}
	return false, nil
}

// Await waits for a frame of type want (skipping others), copying its payload.
func (cn *Conn) Await(want byte, timeout time.Duration) ([]byte, error) {
	for {
		for {
			f, err := cn.Poll()
			if err != nil {
				return nil, err
			}
			if f == nil {
				break
			}
			if f.Ty == want {
				return append([]byte(nil), f.Payload...), nil
			}
			if f.Ty == RespErr {
				sys.Eprintf("vitals: server error: %s\n", f.Payload)
				return nil, ErrServerError
			}
		}
		ok, err := cn.Fill(timeout)
		if err != nil {
			return nil, err
		}
		if !ok {
			return nil, ErrClosed
		}
	}
}

// SimpleReq builds a request frame with no payload.
func SimpleReq(ty byte) []byte { return Frame(ty, nil) }

// ErrName gives Zig-style error names for E frames and messages.
func ErrName(err error) string {
	if err == nil {
		return ""
	}
	return fmt.Sprint(err)
}
