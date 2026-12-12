// Package config reads ~/.config/vitals-go/config.toml, a small TOML subset:
// [section], key = value with numbers, "strings", true/false and
// ["string", ...] arrays, and # comments.
package config

import (
	"errors"
	"fmt"
	"math"
	"os"
	"strconv"
	"strings"

	"vitals/internal/store"
	"vitals/internal/sys"
)

type Host struct{ Name, Addr string }

type Plug struct {
	Kind     string
	URL      string
	Channel  uint32
	Interval uint32
}

type Config struct {
	DataDir       string
	Socket        string
	Interval      uint32
	FsyncSeconds  uint32
	PricePerKwh   *float64
	Currency      string
	BaselineWatts float64
	PsuEfficiency float64
	Tiers         store.Tiers
	JobsRetention int64
	Listen        []string
	Hosts         []Host
	Plug          Plug
	AgentCoordDir string
	CgroupRoot    string
	Jobs          bool
	Mouse         bool   // TUI mouse reporting
	ProcArgs      string // [api] proc_args: local, all or none
	Style         string
	MemGraphs     string
	BtopTheme     string
	CacheTTL      int64
}

var ErrBadConfig = errors.New("BadConfig")

func Default() *Config {
	iv := uint32(1)
	if sys.IsMacOS {
		iv = 2
	}
	c := &Config{
		Interval:      iv,
		FsyncSeconds:  5,
		Currency:      "$",
		BaselineWatts: 30,
		PsuEfficiency: 0.9,
		Tiers:         store.DefaultTiers(),
		JobsRetention: 180 * 86400,
		Plug:          Plug{Interval: 10},
		Jobs:          true,
		Mouse:         true,
		ProcArgs:      "local",
		Style:         "btop",
		MemGraphs:     "merged",
		CacheTTL:      900,
	}
	c.Tiers.Raw.Interval = iv
	return c
}

func home() string {
	if h, ok := sys.Getenv("HOME"); ok && h != "" {
		return h
	}
	if h, ok := sys.Getenv("USERPROFILE"); ok && h != "" {
		return h
	}
	if h, err := os.UserHomeDir(); err == nil && h != "" {
		return h
	}
	return os.TempDir()
}

func HomePath(rel string) string { return home() + "/" + rel }

func expand(p string) string {
	if strings.HasPrefix(p, "~/") {
		return HomePath(p[2:])
	}
	return p
}

// Load reads the config from path (or the default location); a missing
// default file means defaults.
func Load(path string) (*Config, error) {
	c := Default()
	p := path
	if p == "" {
		if x, ok := sys.Getenv("XDG_CONFIG_HOME"); ok {
			p = x + "/vitals-go/config.toml"
		} else {
			p = HomePath(".config/vitals-go/config.toml")
		}
	}
	text, err := sys.ReadFileMax(p, 1<<20)
	if err != nil {
		if sys.IsNotExist(err) {
			if path != "" {
				return nil, errors.New("NotFound") // Zig sys maps ENOENT to NotFound
			}
			text = nil
		} else {
			return nil, err
		}
	}
	if err := c.Apply(string(text)); err != nil {
		return nil, err
	}
	if c.DataDir == "" {
		if x, ok := sys.Getenv("XDG_STATE_HOME"); ok {
			c.DataDir = x + "/vitals-go"
		} else {
			c.DataDir = HomePath(".local/state/vitals-go")
		}
	}
	if c.Socket == "" {
		c.Socket = DefaultSocket(c.DataDir)
	}
	if c.AgentCoordDir == "" {
		c.AgentCoordDir = HomePath(".local/state/agent-coord")
	}
	if c.CgroupRoot == "" {
		uid := os.Getuid()
		c.CgroupRoot = fmt.Sprintf("/sys/fs/cgroup/user.slice/user-%d.slice/user@%d.service", uid, uid)
	}
	c.Tiers.Raw.Interval = c.Interval
	return c, nil
}

func DefaultSocket(dataDir string) string {
	if x, ok := sys.Getenv("XDG_RUNTIME_DIR"); ok {
		return x + "/vitals-go.sock"
	}
	return dataDir + "/sock"
}

func unquote(v string) string {
	if len(v) >= 2 && (v[0] == '"' || v[0] == '\'') && v[len(v)-1] == v[0] {
		return v[1 : len(v)-1]
	}
	return v
}

func stripComment(line string) string {
	var inStr byte
	for i := 0; i < len(line); i++ {
		ch := line[i]
		if inStr != 0 {
			if ch == inStr {
				inStr = 0
			}
		} else if ch == '"' || ch == '\'' {
			inStr = ch
		} else if ch == '#' {
			return line[:i]
		}
	}
	return line
}

func parseArray(v string) []string {
	inner := strings.Trim(v, " []")
	var out []string
	for _, item := range strings.Split(inner, ",") {
		if item == "" {
			continue
		}
		t := unquote(strings.Trim(item, " "))
		if t != "" {
			out = append(out, t)
		}
	}
	return out
}

func duration(v string) (int64, error) {
	var d int64
	if n, err := strconv.ParseInt(v, 10, 64); err == nil {
		if n > math.MaxInt64/86400 || n < math.MinInt64/86400 {
			return 0, ErrBadConfig
		}
		d = n * 86400
	} else if x, ok := sys.ParseDuration(v); ok {
		d = x
	} else {
		return 0, ErrBadConfig
	}
	// now - retention must not overflow
	return min(max(d, 0), sys.SaneTime), nil
}

func num(v string) (float64, error) {
	f, err := strconv.ParseFloat(v, 64)
	if err != nil {
		return 0, ErrBadConfig
	}
	return f, nil
}

// u32 converts a config number to a u32 in [lo, hi]: NaN is lo and huge
// values saturate (Zig's toU32).
func u32(f float64, lo, hi uint32) uint32 {
	if !(f >= float64(lo)) {
		return lo
	}
	if f >= float64(hi) {
		return hi
	}
	return uint32(f)
}

// Apply parses config text into c.
func (c *Config) Apply(text string) error {
	section := ""
	var hosts []Host
	for lineno, raw := range strings.Split(text, "\n") {
		line := strings.Trim(stripComment(raw), " \t\r")
		if line == "" {
			continue
		}
		if line[0] == '[' {
			section = strings.Trim(line, " []")
			continue
		}
		eq := strings.IndexByte(line, '=')
		if eq < 0 {
			sys.Eprintf("vitals: config line %d: expected key = value\n", lineno+1)
			return ErrBadConfig
		}
		key := unquote(strings.Trim(line[:eq], " \t"))
		valRaw := strings.Trim(line[eq+1:], " \t")
		val := unquote(valRaw)
		var err error
		f := func() float64 {
			var x float64
			if err == nil {
				x, err = num(val)
			}
			return x
		}
		switch {
		case section == "" || section == "power":
			switch key {
			case "data_dir", "dir":
				c.DataDir = expand(val)
			case "interval":
				c.Interval = u32(f(), 1, 3600)
			case "fsync_seconds":
				c.FsyncSeconds = u32(f(), 1, math.MaxUint32)
			case "price_per_kwh":
				p := f()
				c.PricePerKwh = &p
			case "currency":
				c.Currency = val
			case "baseline_watts":
				c.BaselineWatts = f()
			case "psu_efficiency":
				c.PsuEfficiency = f()
			case "agent_coord_dir":
				c.AgentCoordDir = expand(val)
			case "cgroup_root":
				c.CgroupRoot = val
			case "jobs":
				c.Jobs = val != "false"
			case "style":
				c.Style = val
			case "mouse":
				c.Mouse = val != "false"
			case "mem_graphs":
				c.MemGraphs = val
			case "btop_theme":
				c.BtopTheme = expand(val)
			}
		case section == "retention":
			d, derr := duration(val)
			if derr != nil {
				return derr
			}
			switch key {
			case "raw":
				c.Tiers.Raw.Retention = d
			case "1m":
				c.Tiers.M1.Retention = d
			case "15m":
				c.Tiers.M15.Retention = d
			case "jobs":
				c.JobsRetention = d
			}
		case section == "cache":
			if key == "ttl" {
				d, ok := sys.ParseDuration(val)
				if !ok {
					return ErrBadConfig
				}
				c.CacheTTL = d
			}
		case section == "api":
			switch key {
			case "socket":
				c.Socket = expand(val)
			case "listen":
				c.Listen = parseArray(valRaw)
			case "proc_args":
				c.ProcArgs = val
			}
		case section == "hosts":
			hosts = append(hosts, Host{Name: key, Addr: val})
		case section == "plug" || section == "power.plug":
			switch key {
			case "type":
				c.Plug.Kind = val
			case "url":
				c.Plug.URL = val
			case "channel":
				c.Plug.Channel = u32(f(), 0, math.MaxUint32)
			case "interval":
				c.Plug.Interval = u32(f(), 1, math.MaxUint32)
			}
		}
		if err != nil {
			return err
		}
	}
	if len(hosts) > 0 {
		c.Hosts = hosts
	}
	return nil
}
