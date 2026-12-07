package tui

import (
	"io"
	"os"
	"strings"
)

// Theme is a btop colour theme.
type Theme struct {
	MainBg, MainFg, Title, HiFg, InactiveFg, GraphText, MeterBg, DivLine Ink
	CpuBox, MemBox, NetBox, ProcBox                                      Ink
	Temp, Cpu, Free, Cached, Available, Used, Download, Upload, Process  Grad
}

func hexInk(s string) Ink {
	v, _ := zParseUint(s, 16, 24)
	return InkRGB(uint8(v>>16), uint8(v>>8), uint8(v))
}
func g3(a, b, c string) Grad { return Grad{hexInk(a), hexInk(b), hexInk(c)} }

var defaultTheme = Theme{
	MainBg: hexInk("000000"), MainFg: hexInk("cccccc"), Title: hexInk("eeeeee"), HiFg: hexInk("b54040"),
	InactiveFg: hexInk("404040"), GraphText: hexInk("606060"), MeterBg: hexInk("404040"), DivLine: hexInk("303030"),
	CpuBox: hexInk("556d59"), MemBox: hexInk("6c6c4b"), NetBox: hexInk("5c588d"), ProcBox: hexInk("805252"),
	Temp:      g3("4897d4", "5474e8", "ff40b6"),
	Cpu:       g3("77ca9b", "cbc06c", "dc4c4c"),
	Free:      g3("384f21", "b5e685", "dcff85"),
	Cached:    g3("163350", "74e6fc", "26c5ff"),
	Available: g3("4e3f0e", "ffd77a", "ffb814"),
	Used:      g3("592b26", "d9626d", "ff4769"),
	Download:  g3("291f75", "4f43a3", "b0a9de"),
	Upload:    g3("620665", "7d4180", "dcafde"),
	Process:   g3("80d0a3", "dcd179", "d45454"),
}

// BOpts are the btop.conf options this view follows.
type BOpts struct {
	Background, Rounded, SingleGraph, InvertLower, Coretemp, CpuFreq bool
	Battery, BatteryWatts, NetSync, SwapDisk, IoStat, Uptime         bool
	UpdateMs                                                         uint32
}

func defaultBOpts() BOpts {
	return BOpts{Background: true, Rounded: true, InvertLower: true, Coretemp: true, CpuFreq: true,
		Battery: true, BatteryWatts: true, NetSync: true, SwapDisk: true, IoStat: true, Uptime: true, UpdateMs: 2000}
}

var (
	cur         = defaultTheme
	bopts       = defaultBOpts()
	themeSource = "Default"
)

// zParseUint is Zig's std.fmt.parseInt for an unsigned type of `bits`
// bits: optional '+', digits and '_' separators (not first or last).
func zParseUint(s string, base uint64, bits uint) (uint64, bool) {
	if strings.HasPrefix(s, "+") {
		s = s[1:]
	}
	if s == "" || s[0] == '_' || s[len(s)-1] == '_' {
		return 0, false
	}
	var v uint64
	lim := uint64(1)<<bits - 1
	for i := 0; i < len(s); i++ {
		c := s[i]
		if c == '_' {
			continue
		}
		var d uint64
		switch {
		case c >= '0' && c <= '9':
			d = uint64(c - '0')
		case c >= 'a' && c <= 'z':
			d = uint64(c-'a') + 10
		case c >= 'A' && c <= 'Z':
			d = uint64(c-'A') + 10
		default:
			return 0, false
		}
		if d >= base {
			return 0, false
		}
		v = v*base + d
		if v > lim {
			return 0, false
		}
	}
	return v, true
}

// parseColor: "#rrggbb", "#gg" (grey) or "r g b".
func parseColor(v string) (Ink, bool) {
	t := strings.Trim(v, " \t")
	if len(t) == 7 && t[0] == '#' {
		x, ok := zParseUint(t[1:], 16, 24)
		if !ok {
			return 0, false
		}
		return InkRGB(uint8(x>>16), uint8(x>>8), uint8(x)), true
	}
	if len(t) == 3 && t[0] == '#' {
		x, ok := zParseUint(t[1:], 16, 8)
		if !ok {
			return 0, false
		}
		return InkRGB(uint8(x), uint8(x), uint8(x)), true
	}
	f := strings.FieldsFunc(t, func(r rune) bool { return r == ' ' || r == '\t' })
	if len(f) != 3 {
		return 0, false
	}
	var c [3]uint8
	for i := range c {
		x, ok := zParseUint(f[i], 10, 8)
		if !ok {
			return 0, false
		}
		c[i] = uint8(x)
	}
	return InkRGB(c[0], c[1], c[2]), true
}

func (t *Theme) inkField(key string) *Ink {
	switch key {
	case "main_bg":
		return &t.MainBg
	case "main_fg":
		return &t.MainFg
	case "title":
		return &t.Title
	case "hi_fg":
		return &t.HiFg
	case "inactive_fg":
		return &t.InactiveFg
	case "graph_text":
		return &t.GraphText
	case "meter_bg":
		return &t.MeterBg
	case "div_line":
		return &t.DivLine
	case "cpu_box":
		return &t.CpuBox
	case "mem_box":
		return &t.MemBox
	case "net_box":
		return &t.NetBox
	case "proc_box":
		return &t.ProcBox
	}
	return nil
}

var gradNames = [...]string{"temp", "cpu", "free", "cached", "available", "used", "download", "upload", "process"}

func (t *Theme) gradField(i int) *Grad {
	return [...]*Grad{&t.Temp, &t.Cpu, &t.Free, &t.Cached, &t.Available, &t.Used, &t.Download, &t.Upload, &t.Process}[i]
}

func avg8(a, b uint8) uint8 { return uint8((uint16(a) + uint16(b) + 1) / 2) }

// parseTheme applies a theme file over t.
func parseTheme(t *Theme, text string) {
	type stop struct {
		v  Ink
		ok bool
	}
	var stops [len(gradNames)][3]stop
	var seen [len(gradNames)]bool
	for _, raw := range strings.Split(text, "\n") {
		line := strings.Trim(raw, " \t\r")
		if !strings.HasPrefix(line, "theme[") {
			continue
		}
		cl := strings.IndexByte(line, ']')
		if cl < 0 {
			continue
		}
		key := line[6:cl]
		eq := strings.IndexByte(line[cl:], '=')
		if eq < 0 {
			continue
		}
		val := strings.Trim(line[cl+eq+1:], " \t\"'")
		col, ok := parseColor(val)
		if p := t.inkField(key); p != nil && ok {
			*p = col
		}
		for gi, g := range gradNames {
			if !strings.HasPrefix(key, g) || len(key) <= len(g) || key[len(g)] != '_' {
				continue
			}
			k := -1
			switch key[len(g)+1:] {
			case "start":
				k = 0
			case "mid":
				k = 1
			case "end":
				k = 2
			}
			if k < 0 {
				continue
			}
			stops[gi][k] = stop{col, ok}
			seen[gi] = true
		}
	}
	for gi := range gradNames {
		if !seen[gi] || !stops[gi][0].ok {
			continue
		}
		s0 := stops[gi][0].v
		e := s0
		if stops[gi][2].ok {
			e = stops[gi][2].v
		}
		m := InkRGB(avg8(s0.R8(), e.R8()), avg8(s0.G8(), e.G8()), avg8(s0.B8(), e.B8()))
		if stops[gi][1].ok {
			m = stops[gi][1].v
		}
		*t.gradField(gi) = Grad{s0, m, e}
	}
}

// parseConf reads btop.conf: returns color_theme and fills the options.
func parseConf(o *BOpts, text string) (string, bool) {
	theme, have := "", false
	for _, raw := range strings.Split(text, "\n") {
		line := strings.Trim(raw, " \t\r")
		if line == "" || line[0] == '#' {
			continue
		}
		eq := strings.IndexByte(line, '=')
		if eq < 0 {
			continue
		}
		key := strings.Trim(line[:eq], " \t")
		val := strings.Trim(line[eq+1:], " \t\"")
		yes := val == "true" || val == "True"
		switch key {
		case "color_theme":
			theme, have = val, true
		case "theme_background":
			o.Background = yes
		case "rounded_corners":
			o.Rounded = yes
		case "cpu_single_graph":
			o.SingleGraph = yes
		case "cpu_invert_lower":
			o.InvertLower = yes
		case "show_coretemp":
			o.Coretemp = yes
		case "show_cpu_freq":
			o.CpuFreq = yes
		case "show_battery":
			o.Battery = yes
		case "show_battery_watts":
			o.BatteryWatts = yes
		case "net_sync":
			o.NetSync = yes
		case "swap_disk":
			o.SwapDisk = yes
		case "show_io_stat":
			o.IoStat = yes
		case "show_uptime":
			o.Uptime = yes
		case "update_ms":
			if v, ok := zParseUint(val, 10, 32); ok {
				o.UpdateMs = uint32(v)
			}
		}
	}
	return theme, have
}

// readCapped reads at most n bytes of a file (Zig's fixed buffers).
func readCapped(path string, n int64) (string, bool) {
	f, err := os.Open(path)
	if err != nil {
		return "", false
	}
	defer f.Close()
	b, _ := io.ReadAll(io.LimitReader(f, n))
	return string(b), true
}

func btopConfigDir() string {
	if x, ok := os.LookupEnv("XDG_CONFIG_HOME"); ok && x != "" {
		return x + "/btop"
	}
	h, ok := os.LookupEnv("HOME")
	if !ok {
		return ""
	}
	return h + "/.config/btop"
}

// loadTheme loads btop.conf options and the theme it names; override
// (config btop_theme) wins.
func loadTheme(override string) {
	cur = defaultTheme
	bopts = defaultBOpts()
	themeSource = "Default"
	dir := btopConfigDir()
	name := "Default"
	if dir != "" {
		if text, ok := readCapped(dir+"/btop.conf", 64*1024); ok {
			if n, ok := parseConf(&bopts, text); ok {
				if len(n) > 512 {
					n = n[:512]
				}
				name = n
			}
		}
	}
	if override != "" {
		name = override
	}
	if name == "" || strings.EqualFold(name, "Default") || strings.EqualFold(name, "TTY") {
		return
	}
	var text string
	if strings.IndexByte(name, '/') >= 0 {
		t, ok := readCapped(name, 64*1024)
		if !ok {
			return
		}
		themeSource = name
		text = t
	} else {
		found := false
		for _, d := range []string{dir, "/usr/share/btop", "/usr/local/share/btop", "/opt/homebrew/share/btop"} {
			if d == "" {
				continue
			}
			p := d + "/themes/" + name + ".theme"
			if t, ok := readCapped(p, 64*1024); ok {
				themeSource = p
				text = t
				found = true
				break
			}
		}
		if !found {
			return
		}
	}
	parseTheme(&cur, text)
}
