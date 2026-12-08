package config

import (
	"math"
	"testing"
)

func TestParse(t *testing.T) {
	c := Default()
	err := c.Apply("interval = 5\n[retention]\nraw = 14d\n1m = 400\n[hosts]\ngpu-box = \"100.1.2.3\"\nnas = \"nas:7777\"\n[plug]\ntype = \"shelly\"\n")
	if err != nil || c.Interval != 5 || c.Tiers.Raw.Retention != 14*86400 || c.Tiers.M1.Retention != 400*86400 || len(c.Hosts) != 2 || c.Hosts[1].Name != "nas" || c.Plug.Kind != "shelly" {
		t.Fatalf("%v %+v", err, c)
	}
}

// Zig main's "config numbers out of range saturate"
func TestNumbersSaturate(t *testing.T) {
	c := Default()
	if err := c.Apply("interval = 1e30\nfsync_seconds = nan\n[retention]\nraw = 999999999y\n1m = -106751991167300\n[plug]\nchannel = -3\ninterval = inf\n"); err != nil {
		t.Fatal(err)
	}
	if c.Interval != 3600 || c.FsyncSeconds != 1 || c.Plug.Channel != 0 || c.Plug.Interval != math.MaxUint32 || c.Tiers.M1.Retention != 0 {
		t.Fatalf("%+v", c)
	}
	if c.Apply("[retention]\nraw = 999999999999999999") == nil {
		t.Fatal("overflowing retention accepted")
	}
	if err := c.Apply("interval = 2.5\nfsync_seconds = 1e10"); err != nil || c.Interval != 2 || c.FsyncSeconds != math.MaxUint32 {
		t.Fatal("2.5 / 1e10")
	}
}
