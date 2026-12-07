package plug

import (
	"net"
	"testing"
	"time"

	"vitals/internal/config"
	"vitals/internal/series"
)

func TestParsePower(t *testing.T) {
	cases := []struct {
		k    Kind
		body string
		want float64
		ok   bool
	}{
		{Shelly, `{"id":0,"source":"init","output":true,"apower":12.3,"voltage":230.1}`, 12.3, true},
		{Shelly1, `{"power":101.5,"overpower":0.00,"is_valid":true}`, 101.5, true},
		{Tasmota, `{"StatusSNS":{"Time":"x","ENERGY":{"Total":1.2,"Power":87,"Voltage":231}}}`, 87, true},
		{Shelly, `{"power":5}`, 0, false},
		{Shelly, `{"apower":-1}`, 0, false},
		{Shelly, `{"apower":1e300}`, 0, false},
	}
	for _, c := range cases {
		v, ok := ParsePower(c.k, []byte(c.body))
		if ok != c.ok || v != c.want {
			t.Errorf("%q: got %v %v", c.body, v, ok)
		}
	}
}

// A fake Shelly Gen2 on localhost: the poller must publish its reading.
func TestPollFakePlug(t *testing.T) {
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	defer ln.Close()
	go func() {
		for {
			c, err := ln.Accept()
			if err != nil {
				return
			}
			buf := make([]byte, 1024)
			c.Read(buf)
			c.Write([]byte("HTTP/1.0 200 OK\r\nContent-Type: application/json\r\n\r\n{\"apower\":42.5}"))
			c.Close()
		}
	}()
	reg := series.NewRegistry()
	p, err := New(config.Plug{Kind: "shelly", URL: "http://" + ln.Addr().String() + "/", Interval: 1}, reg)
	if err != nil {
		t.Fatal(err)
	}
	defer p.Close()
	var s series.Sample
	deadline := time.Now().Add(3 * time.Second)
	for time.Now().Before(deadline) {
		s.Reset(reg.Count(), 0)
		p.Sample(&s)
		if s.Get(0) == 425 {
			return
		}
		time.Sleep(50 * time.Millisecond)
	}
	t.Fatalf("no reading: %v", s.Vals)
}
