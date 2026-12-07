// Colours and options for the btop-style view, read from the user's btop
// setup: btop.conf names a theme (color_theme), theme files hold
// theme[key]="#rrggbb" lines. "Default" is btop's built-in palette.
package vitals

import "core:strconv"
import "core:strings"

Bt_Theme :: struct {
	main_bg, main_fg, title, hi_fg, inactive_fg, graph_text, meter_bg, div_line: Ink,
	cpu_box, mem_box, net_box, proc_box:                                         Ink,
	temp, cpu, free, cached, available, used, download, upload, process:         Grad,
}

@(private = "file")
hx :: proc "contextless" (v: u32) -> Ink {return Ink{v, .Rgb}}
@(private = "file")
g3 :: proc "contextless" (a, b, c: u32) -> Grad {return Grad{hx(a), hx(b), hx(c)}}

bt_default_theme :: proc "contextless" () -> Bt_Theme {
	return Bt_Theme {
		main_bg = hx(0x000000),
		main_fg = hx(0xcccccc),
		title = hx(0xeeeeee),
		hi_fg = hx(0xb54040),
		inactive_fg = hx(0x404040),
		graph_text = hx(0x606060),
		meter_bg = hx(0x404040),
		div_line = hx(0x303030),
		cpu_box = hx(0x556d59),
		mem_box = hx(0x6c6c4b),
		net_box = hx(0x5c588d),
		proc_box = hx(0x805252),
		temp = g3(0x4897d4, 0x5474e8, 0xff40b6),
		cpu = g3(0x77ca9b, 0xcbc06c, 0xdc4c4c),
		free = g3(0x384f21, 0xb5e685, 0xdcff85),
		cached = g3(0x163350, 0x74e6fc, 0x26c5ff),
		available = g3(0x4e3f0e, 0xffd77a, 0xffb814),
		used = g3(0x592b26, 0xd9626d, 0xff4769),
		download = g3(0x291f75, 0x4f43a3, 0xb0a9de),
		upload = g3(0x620665, 0x7d4180, 0xdcafde),
		process = g3(0x80d0a3, 0xdcd179, 0xd45454),
	}
}

// btop.conf options this view follows.
Bt_Opts :: struct {
	background:    bool,
	rounded:       bool,
	single_graph:  bool,
	invert_lower:  bool,
	coretemp:      bool,
	cpu_freq:      bool,
	battery:       bool,
	battery_watts: bool,
	net_sync:      bool,
	swap_disk:     bool,
	io_stat:       bool,
	uptime:        bool,
	update_ms:     u32,
}

BT_OPTS_DEFAULT :: Bt_Opts {
	background    = true,
	rounded       = true,
	invert_lower  = true,
	coretemp      = true,
	cpu_freq      = true,
	battery       = true,
	battery_watts = true,
	net_sync      = true,
	swap_disk     = true,
	io_stat       = true,
	uptime        = true,
	update_ms     = 2000,
}

bt_cur: Bt_Theme = bt_default_theme()
bt_opts: Bt_Opts = BT_OPTS_DEFAULT
bt_source_buf: [512]u8
bt_source: string = "Default"

// "#rrggbb", "#gg" (grey) or "r g b" (decimal); false otherwise (incl. "").
bt_parse_color :: proc(v: string) -> (Ink, bool) {
	t := strings.trim(v, " \t")
	if len(t) == 7 && t[0] == '#' {
		x, ok := strconv.parse_u64_of_base(t[1:], 16)
		if !ok do return {}, false
		return hx(u32(x)), true
	}
	if len(t) == 3 && t[0] == '#' {
		x, ok := strconv.parse_u64_of_base(t[1:], 16)
		if !ok do return {}, false
		return ink_rgb(u8(x), u8(x), u8(x)), true
	}
	parts: [3]u8
	k := 0
	rest := t
	for tok in strings.fields_iterator(&rest) {
		if k == 3 do return {}, false
		x, ok := strconv.parse_u64_of_base(tok, 10)
		if !ok || x > 255 do return {}, false
		parts[k] = u8(x)
		k += 1
	}
	if k != 3 do return {}, false
	return ink_rgb(parts[0], parts[1], parts[2]), true
}

// Apply a theme file over t. An unset mid makes a two-stop gradient, an
// unset end a flat colour.
bt_parse_theme :: proc(t: ^Bt_Theme, text: string) {
	grads := [9]string{"temp", "cpu", "free", "cached", "available", "used", "download", "upload", "process"}
	gptr := [9]^Grad{&t.temp, &t.cpu, &t.free, &t.cached, &t.available, &t.used, &t.download, &t.upload, &t.process}
	keys := [12]string{"main_bg", "main_fg", "title", "hi_fg", "inactive_fg", "graph_text", "meter_bg", "div_line", "cpu_box", "mem_box", "net_box", "proc_box"}
	kptr := [12]^Ink{&t.main_bg, &t.main_fg, &t.title, &t.hi_fg, &t.inactive_fg, &t.graph_text, &t.meter_bg, &t.div_line, &t.cpu_box, &t.mem_box, &t.net_box, &t.proc_box}
	stops: [9][3]Maybe(Ink)
	seen: [9]bool
	rest := text
	for raw in strings.split_lines_iterator(&rest) {
		line := strings.trim(raw, " \t\r")
		if !strings.has_prefix(line, "theme[") do continue
		close := strings.index_byte(line, ']')
		if close < 0 do continue
		key := line[6:close]
		eq := strings.index_byte(line[close:], '=')
		if eq < 0 do continue
		val := strings.trim(line[close + eq + 1:], " \t\"'")
		col, cok := bt_parse_color(val)
		for k, i in keys do if key == k && cok do kptr[i]^ = col
		for g, gi in grads {
			if !strings.has_prefix(key, g) || len(key) <= len(g) || key[len(g)] != '_' do continue
			part := key[len(g) + 1:]
			idx := part == "start" ? 0 : part == "mid" ? 1 : part == "end" ? 2 : -1
			if idx < 0 do continue
			stops[gi][idx] = cok ? col : nil
			seen[gi] = true
		}
	}
	avg :: proc(a, b: u8) -> u8 {return u8((u16(a) + u16(b) + 1) / 2)}
	for gi in 0 ..< 9 {
		if !seen[gi] do continue
		s0, ok := stops[gi][0].?
		if !ok do continue
		e := stops[gi][2].? or_else s0
		m, mok := stops[gi][1].?
		if !mok do m = ink_rgb(avg(ink_r(s0), ink_r(e)), avg(ink_g(s0), ink_g(e)), avg(ink_b(s0), ink_b(e)))
		gptr[gi]^ = Grad{s0, m, e}
	}
}

// Read btop.conf: returns color_theme and fills the options.
bt_parse_conf :: proc(o: ^Bt_Opts, text: string) -> (theme: string, have: bool) {
	rest := text
	for raw in strings.split_lines_iterator(&rest) {
		line := strings.trim(raw, " \t\r")
		if len(line) == 0 || line[0] == '#' do continue
		eq := strings.index_byte(line, '=')
		if eq < 0 do continue
		key := strings.trim(line[:eq], " \t")
		val := strings.trim(line[eq + 1:], " \t\"")
		yes := val == "true" || val == "True"
		switch key {
		case "color_theme":
			theme = val
			have = true
		case "theme_background":
			o.background = yes
		case "rounded_corners":
			o.rounded = yes
		case "cpu_single_graph":
			o.single_graph = yes
		case "cpu_invert_lower":
			o.invert_lower = yes
		case "show_coretemp":
			o.coretemp = yes
		case "show_cpu_freq":
			o.cpu_freq = yes
		case "show_battery":
			o.battery = yes
		case "show_battery_watts":
			o.battery_watts = yes
		case "net_sync":
			o.net_sync = yes
		case "swap_disk":
			o.swap_disk = yes
		case "show_io_stat":
			o.io_stat = yes
		case "show_uptime":
			o.uptime = yes
		case "update_ms":
			if v, ok := strconv.parse_u64_of_base(val, 10); ok && v <= u64(max(u32)) do o.update_ms = u32(v)
		}
	}
	return
}

@(private = "file")
bt_config_dir :: proc() -> string {
	if x, ok := getenv("XDG_CONFIG_HOME"); ok && len(x) > 0 do return strings.concatenate({x, "/btop"}, context.temp_allocator)
	home, ok := getenv("HOME")
	if !ok do return ""
	return strings.concatenate({home, "/.config/btop"}, context.temp_allocator)
}

// Load btop.conf options and the theme it names; override (vitals config
// btop_theme) is a theme name or path that wins over btop.conf.
bt_load :: proc(override: string) {
	bt_cur = bt_default_theme()
	bt_opts = BT_OPTS_DEFAULT
	bt_source = "Default"
	dir := bt_config_dir()
	cb := make([]u8, 64 * 1024, context.temp_allocator)
	name := "Default"
	if len(dir) > 0 {
		if text, ok := read_small(strings.concatenate({dir, "/btop.conf"}, context.temp_allocator), cb); ok {
			if n, have := bt_parse_conf(&bt_opts, text); have do name = n
		}
	}
	if len(override) > 0 do name = override
	if len(name) == 0 || strings.equal_fold(name, "Default") || strings.equal_fold(name, "TTY") do return
	tb := make([]u8, 64 * 1024, context.temp_allocator)
	text: string
	found := false
	if strings.index_byte(name, '/') >= 0 {
		t, ok := read_small(name, tb)
		if !ok do return
		text = t
		bt_source = bt_keep(name)
		found = true
	} else {
		dirs := [4]string{dir, "/usr/share/btop", "/usr/local/share/btop", "/opt/homebrew/share/btop"}
		for d in dirs {
			if len(d) == 0 do continue
			p := strings.concatenate({d, "/themes/", name, ".theme"}, context.temp_allocator)
			if t, ok := read_small(p, tb); ok {
				text = t
				bt_source = bt_keep(p)
				found = true
				break
			}
		}
	}
	if found do bt_parse_theme(&bt_cur, text)
}

@(private = "file")
bt_keep :: proc(s: string) -> string {
	n := copy(bt_source_buf[:], s)
	return string(bt_source_buf[:n])
}
