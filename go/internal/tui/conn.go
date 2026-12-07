package tui

import (
	"encoding/binary"
	"errors"
	"net"
	"sync"
	"time"

	"vitals/internal/proto"
)

var errTimeout = errors.New("Timeout")

// chunk is bytes read from a connection (eof: the stream ended).
type chunk struct {
	c   *fconn
	b   []byte
	eof bool
}

// fconn is a daemon connection read by a goroutine into a channel, so the
// event loop can wait on it next to the keyboard and signals.
type fconn struct {
	nc    net.Conn
	out   chan chunk
	done  chan struct{}
	once  sync.Once
	in    []byte
	start int
	eof   bool
	// broken: a send failed (the main loop treats it as a lost connection)
	broken bool
}

func newFconn(nc net.Conn, out chan chunk) *fconn {
	c := &fconn{nc: nc, out: out, done: make(chan struct{})}
	go c.reader()
	return c
}

func (c *fconn) reader() {
	buf := make([]byte, 32768)
	for {
		n, err := c.nc.Read(buf)
		if n > 0 {
			b := make([]byte, n)
			copy(b, buf[:n])
			select {
			case c.out <- chunk{c: c, b: b}:
			case <-c.done:
				return
			}
		}
		if err != nil {
			select {
			case c.out <- chunk{c: c, eof: true}:
			case <-c.done:
			}
			return
		}
	}
}

func (c *fconn) close() {
	c.once.Do(func() {
		close(c.done)
		c.nc.Close()
	})
}

func (c *fconn) send(b []byte) error {
	c.nc.SetWriteDeadline(time.Now().Add(10 * time.Second))
	_, err := c.nc.Write(b)
	if err != nil {
		c.broken = true
	}
	return err
}

// sendBg sends a request whose failure the main loop notices (broken).
func (c *fconn) sendBg(b []byte) { _ = c.send(b) }

// add appends a received chunk; false at end of stream.
func (c *fconn) add(k chunk) bool {
	if k.eof {
		c.eof = true
		return false
	}
	if c.start > 0 && c.start == len(c.in) {
		c.in = c.in[:0]
		c.start = 0
	} else if c.start > 65536 {
		n := copy(c.in, c.in[c.start:])
		c.in = c.in[:n]
		c.start = 0
	}
	c.in = append(c.in, k.b...)
	return true
}

type frm struct {
	ty      byte
	payload []byte
}

// poll returns the next complete buffered frame, if any.
func (c *fconn) poll() (*frm, error) {
	avail := c.in[c.start:]
	if len(avail) < 4 {
		return nil, nil
	}
	n := binary.LittleEndian.Uint32(avail)
	if n == 0 || n > proto.MaxFrame {
		return nil, proto.ErrCorrupt
	}
	if uint64(len(avail)) < 4+uint64(n) {
		return nil, nil
	}
	c.start += 4 + int(n)
	return &frm{avail[4], avail[5 : 4+n]}, nil
}

// fill waits up to timeout for more bytes from c's own channel; false at
// end of stream.
func (c *fconn) fill(timeout time.Duration) (bool, error) {
	if c.eof {
		return false, nil
	}
	t := time.NewTimer(timeout)
	defer t.Stop()
	for {
		select {
		case k := <-c.out:
			if k.c != c {
				continue
			}
			if !c.add(k) {
				return false, nil
			}
			// take whatever else already arrived
			for {
				select {
				case k2 := <-c.out:
					if k2.c == c && !c.add(k2) {
						return true, nil
					}
				default:
					return true, nil
				}
			}
		case <-t.C:
			return false, errTimeout
		}
	}
}

// drainReady takes chunks that already arrived without waiting; false when
// the stream ended (and nothing new came with it).
func (c *fconn) drainReady() (got bool, alive bool) {
	for {
		select {
		case k := <-c.out:
			if k.c != c {
				continue
			}
			if !c.add(k) {
				return got, false
			}
			got = true
		default:
			return got, true
		}
	}
}

// dial connects with proto.Dial (3 s timeout).
func dial(addr string, out chan chunk) (*fconn, error) {
	nc, err := proto.Dial(addr)
	if err != nil {
		return nil, err
	}
	return newFconn(nc, out), nil
}
