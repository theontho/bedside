// ~/.config/vitals-odin/config.toml: a small TOML subset. Supports [section],
// key = value with numbers, "strings", true/false and ["string", ...] arrays,
// and # comments.
package vitals

import "base:intrinsics"
import "core:fmt"
import "core:mem"
import "core:strings"

Host :: struct {
	name: string,
	addr: string,
}

Plug_Config :: struct {
	kind:     string,
	url:      string,
	channel:  u32,
	interval: u32,
}

Config :: struct {
	arena:           mem.Dynamic_Arena,
	data_dir:        string,
	socket:          string,
	interval:        u32,
	fsync_seconds:   u32,
	price_per_kwh:   Maybe(f64),
	currency:        string,
	baseline_watts:  f64,
	psu_efficiency:  f64,
	tiers:           Tiers,
	jobs_retention:  i64,
	listen:          []string,
	hosts:           []Host,
	plug:            Plug_Config,
	agent_coord_dir: string,
	cgroup_root:     string,
	jobs:            bool,
	style:           string,
	mem_graphs:      string,
	btop_theme:      string,
	cache_ttl:       i64,
	// TUI: mouse reporting (clicks, wheel, swipes). Off keeps the terminal's
	// own text selection without holding Shift.
	mouse:           bool,
	// [api] proc_args: who gets process command lines: "local" (the Unix
	// socket only; TCP clients get names), "all" or "none"
	proc_args:       string,
}

config_defaults :: proc(cfg: ^Config) {
	cfg.interval = IS_MACOS ? 2 : 1
	cfg.fsync_seconds = 5
	cfg.currency = "$"
	cfg.baseline_watts = 30
	cfg.psu_efficiency = 0.9
	cfg.tiers = tiers_default()
	cfg.jobs_retention = 180 * 86400
	cfg.plug = {interval = 10}
	cfg.jobs = true
	cfg.style = "btop"
	cfg.mem_graphs = "merged"
	cfg.cache_ttl = 900
	cfg.mouse = true
	cfg.proc_args = "local"
}

home_path :: proc(rel: string, allocator := context.allocator) -> string {
	when IS_WINDOWS {
		if home, ok := getenv("USERPROFILE"); ok do return fmt.aprintf("%s/%s", home, rel, allocator = allocator)
		if home, ok := getenv("HOME"); ok do return fmt.aprintf("%s/%s", home, rel, allocator = allocator)
		if tmp, ok := getenv("TEMP"); ok do return fmt.aprintf("%s/%s", tmp, rel, allocator = allocator)
		return fmt.aprintf("C:/Temp/%s", rel, allocator = allocator)
	} else {
		home, ok := getenv("HOME")
		if !ok do home = "/tmp"
		return fmt.aprintf("%s/%s", home, rel, allocator = allocator)
	}
}

@(private = "file")
expand :: proc(p: string, a: mem.Allocator) -> string {
	if strings.has_prefix(p, "~/") do return home_path(p[2:], a)
	return strings.clone(p, a)
}

Config_Error :: enum {
	None,
	Not_Found,
	Access,
	Read,
	Bad_Config,
}

// The name Zig prints for the same error ("vitals: config: NotFound").
config_error_name :: proc(e: Config_Error) -> string {
	switch e {
	case .None:
		return ""
	case .Not_Found:
		return "NotFound"
	case .Access:
		return "Access"
	case .Read:
		return "Sys"
	case .Bad_Config:
		return "BadConfig"
	}
	return "Sys"
}

// Load config from path (or the default location); missing file = defaults.
config_load :: proc(cfg: ^Config, path: Maybe(string)) -> Config_Error {
	mem.dynamic_arena_init(&cfg.arena)
	a := mem.dynamic_arena_allocator(&cfg.arena)
	config_defaults(cfg)
	p: string
	if pp, ok := path.?; ok {
		p = strings.clone(pp, a)
	} else if x, ok2 := getenv("XDG_CONFIG_HOME"); ok2 {
		p = fmt.aprintf("%s/vitals-odin/config.toml", x, allocator = a)
	} else {
		p = home_path(".config/vitals-odin/config.toml", a)
	}
	text: string
	data, err := read_file(p, 1 << 20, a)
	if err == .Not_Found {
		if path != nil do return .Not_Found
	} else if err == .Access {
		return .Access
	} else if err != .None {
		return .Read
	} else {
		text = string(data)
	}
	if !config_apply(cfg, text) do return .Bad_Config
	if len(cfg.data_dir) == 0 {
		if x, ok := getenv("XDG_STATE_HOME"); ok {
			cfg.data_dir = fmt.aprintf("%s/vitals-odin", x, allocator = a)
		} else {
			when IS_WINDOWS {
				if la, ok2 := getenv("LOCALAPPDATA"); ok2 {
					cfg.data_dir = fmt.aprintf("%s/vitals-odin", la, allocator = a)
				} else {
					cfg.data_dir = home_path(".local/state/vitals-odin", a)
				}
			} else {
				cfg.data_dir = home_path(".local/state/vitals-odin", a)
			}
		}
	}
	if len(cfg.socket) == 0 do cfg.socket = default_socket(cfg.data_dir, a)
	if len(cfg.agent_coord_dir) == 0 do cfg.agent_coord_dir = home_path(".local/state/agent-coord", a)
	if len(cfg.cgroup_root) == 0 {
		uid := get_uid()
		cfg.cgroup_root = fmt.aprintf("/sys/fs/cgroup/user.slice/user-%d.slice/user@%d.service", uid, uid, allocator = a)
	}
	cfg.tiers.raw.interval = cfg.interval
	return .None
}

config_allocator :: proc(cfg: ^Config) -> mem.Allocator {
	return mem.dynamic_arena_allocator(&cfg.arena)
}

config_destroy :: proc(cfg: ^Config) {
	mem.dynamic_arena_destroy(&cfg.arena)
}

default_socket :: proc(data_dir: string, a: mem.Allocator) -> string {
	when IS_WINDOWS {
		who, ok := getenv("USERNAME")
		if !ok || len(who) == 0 do who = "default"
		return fmt.aprintf("\\\\.\\pipe\\vitals-odin-%s", who, allocator = a)
	} else {
		if x, ok := getenv("XDG_RUNTIME_DIR"); ok do return fmt.aprintf("%s/vitals-odin.sock", x, allocator = a)
		return fmt.aprintf("%s/sock", data_dir, allocator = a)
	}
}

@(private = "file")
unquote :: proc(v: string) -> string {
	if len(v) >= 2 && (v[0] == '"' || v[0] == '\'') && v[len(v) - 1] == v[0] do return v[1:len(v) - 1]
	return v
}

@(private = "file")
strip_comment :: proc(line: string) -> string {
	in_str: u8 = 0
	for i in 0 ..< len(line) {
		ch := line[i]
		if in_str != 0 {
			if ch == in_str do in_str = 0
		} else if ch == '"' || ch == '\'' {
			in_str = ch
		} else if ch == '#' {
			return line[:i]
		}
	}
	return line
}

@(private = "file")
parse_array :: proc(v: string, a: mem.Allocator) -> []string {
	list := make([dynamic]string, a)
	inner := strings.trim(v, " []")
	for item in strings.split(inner, ",", context.temp_allocator) {
		t := unquote(strings.trim(item, " "))
		if len(t) > 0 do append(&list, strings.clone(t, a))
	}
	return list[:]
}

@(private = "file")
cfg_duration :: proc(v: string) -> (i64, bool) {
	// a bare number in the retention section means days
	d: i64
	if n, ok := parse_int(v); ok {
		r, o := intrinsics.overflow_mul(n, 86400)
		if o do return 0, false
		d = r
	} else {
		ok: bool
		d, ok = parse_duration(v)
		if !ok do return 0, false
	}
	// `now - retention` must not overflow
	return clamp(d, 0, SANE_TIME), true
}

// Zig's std.fmt.parseFloat accepts a leading '+', "inf", "nan" and so on.
@(private = "file")
num :: proc(v: string) -> (f64, bool) {
	return parse_float(v)
}

f2u32 :: proc(v: f64) -> u32 {
	if v != v || v <= 0 do return 0
	if v >= f64(max(u32)) do return max(u32)
	return u32(v)
}

config_apply :: proc(cfg: ^Config, text: string) -> bool {
	a := config_allocator(cfg)
	section := ""
	hosts := make([dynamic]Host, a)
	lineno := 0
	it := text
	for raw in strings.split_lines_iterator(&it) {
		lineno += 1
		line := strings.trim(strip_comment(raw), " \t\r")
		if len(line) == 0 do continue
		if line[0] == '[' {
			section = strings.trim(line, " []")
			continue
		}
		eq := strings.index_byte(line, '=')
		if eq < 0 {
			eprintf("vitals: config line %d: expected key = value\n", lineno)
			return false
		}
		key := unquote(strings.trim(line[:eq], " \t"))
		val_raw := strings.trim(line[eq + 1:], " \t")
		val := unquote(val_raw)
		if len(section) == 0 || section == "power" {
			switch key {
			case "data_dir", "dir":
				cfg.data_dir = expand(val, a)
			case "interval":
				n := num(val) or_return
				cfg.interval = clamp(f2u32(n), 1, 3600)
			case "fsync_seconds":
				n := num(val) or_return
				cfg.fsync_seconds = max(f2u32(n), 1)
			case "price_per_kwh":
				n := num(val) or_return
				cfg.price_per_kwh = n
			case "currency":
				cfg.currency = strings.clone(val, a)
			case "baseline_watts":
				cfg.baseline_watts = num(val) or_return
			case "psu_efficiency":
				cfg.psu_efficiency = num(val) or_return
			case "agent_coord_dir":
				cfg.agent_coord_dir = expand(val, a)
			case "cgroup_root":
				cfg.cgroup_root = strings.clone(val, a)
			case "jobs":
				cfg.jobs = val != "false"
			case "style":
				cfg.style = strings.clone(val, a)
			case "mouse":
				cfg.mouse = val != "false"
			case "mem_graphs":
				cfg.mem_graphs = strings.clone(val, a)
			case "btop_theme":
				cfg.btop_theme = expand(val, a)
			}
		} else if section == "retention" {
			d := cfg_duration(val) or_return
			switch key {
			case "raw":
				cfg.tiers.raw.retention = d
			case "1m":
				cfg.tiers.m1.retention = d
			case "15m":
				cfg.tiers.m15.retention = d
			case "jobs":
				cfg.jobs_retention = d
			}
		} else if section == "cache" {
			if key == "ttl" do cfg.cache_ttl = parse_duration(val) or_return
		} else if section == "api" {
			if key == "socket" do cfg.socket = expand(val, a)
			else if key == "listen" do cfg.listen = parse_array(val_raw, a)
			else if key == "proc_args" do cfg.proc_args = strings.clone(val, a)
		} else if section == "hosts" {
			append(&hosts, Host{name = strings.clone(key, a), addr = strings.clone(val, a)})
		} else if section == "plug" || section == "power.plug" {
			switch key {
			case "type":
				cfg.plug.kind = strings.clone(val, a)
			case "url":
				cfg.plug.url = strings.clone(val, a)
			case "channel":
				n := num(val) or_return
				cfg.plug.channel = f2u32(n)
			case "interval":
				n := num(val) or_return
				cfg.plug.interval = max(f2u32(n), 1)
			}
		}
	}
	if len(hosts) > 0 do cfg.hosts = hosts[:]
	return true
}
