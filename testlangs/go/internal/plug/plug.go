// Package plug reads whole-machine power at the wall from a smart plug and
// records it as p.wall (plug.zig).
//
// A goroutine polls the plug's local HTTP API every interval seconds and
// publishes the last reading atomically; readings older than 3 intervals
// are dropped. Endpoints: Shelly Gen2+ GET /rpc/Switch.GetStatus?id=N
// ("apower"), Shelly Gen1 GET /meter/N ("power"), Tasmota
// GET /cm?cmnd=Status%208 ("Power" in StatusSNS.ENERGY).
package plug

import (
	"bytes"
	"errors"
	"fmt"
	"math"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"vitals/internal/config"
	"vitals/internal/proto"
	"vitals/internal/series"
	"vitals/internal/sys"
)

// Kind is the plug's API flavour.
type Kind int32

const (
	Shelly Kind = iota
	Shelly1
	Tasmota
)

type Plug struct {
	hostPort  string
	hostname  string
	kind      atomic.Int32
	channel   uint32
	intervalS uint32
	wattsBits atomic.Uint64
	stampNs   atomic.Uint64
	stop      atomic.Bool
	id        uint32
	started   bool
	wg        sync.WaitGroup
}

// New parses the plug config and registers p.wall.
func New(cfg config.Plug, reg *series.Registry) (*Plug, error) {
	url := cfg.URL
	url = strings.TrimPrefix(url, "http://")
	if strings.HasPrefix(url, "https://") {
		return nil, errors.New("HttpsUnsupported")
	}
	if i := strings.IndexByte(url, '/'); i >= 0 {
		url = url[:i]
	}
	if url == "" || len(url) > 200 {
		return nil, errors.New("BadUrl")
	}
	p := &Plug{channel: cfg.Channel, intervalS: max(cfg.Interval, 1)}
	colon := strings.LastIndexByte(url, ':')
	hasPort := colon >= 0 && url[0] != '['
	if hasPort {
		p.hostPort, p.hostname = url, url[:colon]
	} else {
		p.hostPort, p.hostname = url+":80", url
	}
	switch cfg.Kind {
	case "tasmota":
		p.kind.Store(int32(Tasmota))
	case "shelly1":
		p.kind.Store(int32(Shelly1))
	default:
		p.kind.Store(int32(Shelly))
	}
	p.id = reg.Add("p.wall", 10)
	return p, nil
}

// Close stops the poller and waits for it.
func (p *Plug) Close() {
	p.stop.Store(true)
	p.wg.Wait()
}

// Sample starts the poller on first use and writes the latest fresh reading.
func (p *Plug) Sample(s *series.Sample) {
	if !p.started {
		p.started = true
		p.wg.Add(1)
		go p.poll()
	}
	stamp := p.stampNs.Load()
	if stamp == 0 || sys.MonoNs()-stamp > 3*uint64(p.intervalS)*uint64(time.Second) {
		return
	}
	s.SetF(p.id, 10, math.Float64frombits(p.wattsBits.Load()))
}

func (p *Plug) poll() {
	defer p.wg.Done()
	buf := make([]byte, 16*1024)
	fails := uint64(0)
	for !p.stop.Load() {
		t0 := sys.MonoNs()
		if w, ok := p.readOnce(buf); ok {
			p.wattsBits.Store(math.Float64bits(w))
			p.stampNs.Store(sys.MonoNs())
			fails = 0
		} else {
			fails++
			// Shelly Gen1 has no RPC endpoint: switch after a few failures
			if Kind(p.kind.Load()) == Shelly && fails >= 3 {
				p.kind.Store(int32(Shelly1))
			}
		}
		// sleep in small steps so shutdown is quick; back off when failing
		periodMs := uint64(p.intervalS) * 1000 * min(fails+1, 15)
		for !p.stop.Load() && (sys.MonoNs()-t0)/1e6 < periodMs {
			time.Sleep(100 * time.Millisecond)
		}
	}
}

func (p *Plug) readOnce(buf []byte) (float64, bool) {
	kind := Kind(p.kind.Load())
	var path string
	switch kind {
	case Shelly:
		path = fmt.Sprintf("/rpc/Switch.GetStatus?id=%d", p.channel)
	case Shelly1:
		path = fmt.Sprintf("/meter/%d", p.channel)
	default:
		path = "/cm?cmnd=Status%208"
	}
	body, ok := httpGet(p.hostPort, p.hostname, path, buf)
	if !ok {
		return 0, false
	}
	return ParsePower(kind, body)
}

// httpGet is a minimal HTTP/1.0 GET with 3 s timeouts; returns the body.
func httpGet(hostPort, hostname, path string, buf []byte) ([]byte, bool) {
	c, err := proto.Dial(hostPort)
	if err != nil {
		return nil, false
	}
	defer c.Close()
	c.SetDeadline(time.Now().Add(3 * time.Second))
	req := "GET " + path + " HTTP/1.0\r\nHost: " + hostname + "\r\nUser-Agent: vitals\r\nConnection: close\r\n\r\n"
	if _, err := c.Write([]byte(req)); err != nil {
		return nil, false
	}
	n := 0
	for n < len(buf) {
		k, err := c.Read(buf[n:])
		n += k
		if err != nil || k == 0 {
			break
		}
	}
	resp := buf[:n]
	if !bytes.HasPrefix(resp, []byte("HTTP/1.")) || len(resp) < 12 || resp[9] != '2' {
		return nil, false
	}
	end := bytes.Index(resp, []byte("\r\n\r\n"))
	if end < 0 {
		return nil, false
	}
	return resp[end+4:], true
}

// ParsePower finds the number after the kind's key in the plug's JSON.
func ParsePower(kind Kind, body []byte) (float64, bool) {
	key := `"apower"`
	switch kind {
	case Shelly1:
		key = `"power"`
	case Tasmota:
		key = `"Power"`
	}
	at := bytes.Index(body, []byte(key))
	if at < 0 {
		return 0, false
	}
	i := at + len(key)
	for i < len(body) && (body[i] == ' ' || body[i] == ':') {
		i++
	}
	j := i
	for j < len(body) && (body[j] >= '0' && body[j] <= '9' || bytes.IndexByte([]byte(".-eE+"), body[j]) >= 0) {
		j++
	}
	v, err := strconv.ParseFloat(string(body[i:j]), 64)
	if err != nil || math.IsNaN(v) || math.IsInf(v, 0) || v < 0 || v > 100_000 {
		return 0, false
	}
	return v, true
}
