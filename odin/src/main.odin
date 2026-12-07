// vitals-odin: compact system stats daemon and TUI (an Odin port of vitals).
package vitals

import "core:os"
import "core:strings"
import "core:sys/posix"

VERSION :: "0.1.0"

USAGE :: `vitals: compact system stats daemon and TUI

usage: vitals [--host NAME|ADDR] [--config PATH]         TUI (default)
       vitals --version | --help
              [--style btop|classic]                   TUI look (b toggles it; config: style)
              [--privacy 1|2]                          for screenshots: 1 hides host names and
                                                       IPs, 2 also CPU/GPU, disk and NIC names (p)
              [--fleet]                                every host at once (f toggles it)
              [--no-mouse]                             no clicks/wheel; the terminal keeps its
                                                       own selection (config: mouse = false)
       vitals daemon [--data DIR] [--socket PATH]        collector + read-only API
       vitals status                                     daemon and storage status
       vitals summary --since 7d [--json]                metric statistics, power and cost
       vitals jobs [--since 7d] [--by label] [--json]    agent-coord job efficiency
       vitals export --since 2h [--until T] [--step S] [--metrics a,b] --csv
       vitals fsck                                       verify stored chunks
       vitals import-host-telemetry DIR                  import host-telemetry archives
`

Args :: struct {
	list: []string,
}

// Value of --name (or --name=value) anywhere in the arguments.
args_opt :: proc(a: ^Args, name: string) -> Maybe(string) {
	for x, i in a.list {
		if x == name && i + 1 < len(a.list) do return a.list[i + 1]
		if strings.has_prefix(x, name) && len(x) > len(name) && x[len(name)] == '=' do return x[len(name) + 1:]
	}
	return nil
}

OPTS_WITH_VALUE := [?]string{"--by", "--config", "--data", "--dump", "--dump-ansi", "--host", "--interval", "--keys", "--listen", "--metrics", "--privacy", "--scroll", "--since", "--sleep-ms", "--socket", "--step", "--style", "--until", "--zoom", "-n", "--seed", "--from", "--out"}
OPTS_FLAGS := [?]string{"--jobs", "--json", "--wall", "--csv", "--fleet", "--no-mouse"}

// The positional words of list (command, then its arguments), skipping
// options and their values; bad is the index of an unknown option or -1.
// Extra positionals past out are dropped.
split_args :: proc(list: []string, out: []string) -> (pos: []string, bad: int) {
	n := 0
	i := 0
	for i < len(list) {
		x := list[i]
		i += 1
		if len(x) < 2 || x[0] != '-' {
			if n < len(out) {
				out[n] = x
				n += 1
			}
			continue
		}
		name := x
		if e := strings.index_byte(x, '='); e >= 0 do name = x[:e]
		known := false
		for o in OPTS_WITH_VALUE {
			if o == name {
				known = true
				if len(name) == len(x) do i += 1 // skip its value
			}
		}
		for o in OPTS_FLAGS do if o == x do known = true
		if !known do return out[:n], i - 1
	}
	return out[:n], -1
}

args_flag :: proc(a: ^Args, name: string) -> bool {
	for x in a.list do if x == name do return true
	return false
}

main :: proc() {
	// A peer that closes first (a daemon restarting, or at its client cap)
	// must not kill the TUI or CLI with SIGPIPE: writes fail with EPIPE and
	// the connection counts as lost.
	posix.signal(.SIGPIPE, auto_cast posix.SIG_IGN)
	argv := os.args
	args := Args{list = argv[1:]}
	if args_flag(&args, "-h") || args_flag(&args, "--help") {
		write_str(1, USAGE)
		return
	}
	if args_flag(&args, "-V") || args_flag(&args, "--version") {
		write_str(1, "vitals " + VERSION + " (odin)\n")
		return
	}
	// reject unknown options rather than ignoring them; the command and its
	// arguments are the words that are not options or option values,
	// wherever they are (`vitals --data D daemon`)
	pos_buf: [8]string
	pos, bad := split_args(args.list, pos_buf[:])
	if bad >= 0 {
		eprintf("vitals: unknown option %s\n\n%s", args.list[bad], USAGE)
		os.exit(2)
	}
	cfg: Config
	if e := config_load(&cfg, args_opt(&args, "--config")); e != .None {
		eprintf("vitals: config: %s\n", config_error_name(e))
		os.exit(2)
	}
	ca := config_allocator(&cfg)
	if d, ok := args_opt(&args, "--data").?; ok do cfg.data_dir = d
	if s, ok := args_opt(&args, "--socket").?; ok do cfg.socket = s
	if s, ok := args_opt(&args, "--interval").?; ok {
		// 0 would divide by zero (slots per chunk); as in config.toml, 1..3600
		if v, ok2 := parse_uint(s); ok2 && v <= u64(max(u32)) do cfg.interval = u32(v)
		cfg.interval = clamp(cfg.interval, 1, 3600)
		cfg.tiers.raw.interval = cfg.interval
	}
	if l, ok := args_opt(&args, "--listen").?; ok {
		list := make([dynamic]string, ca)
		for x in strings.split(l, ",", ca) do if len(x) > 0 && x != "none" do append(&list, x)
		cfg.listen = list[:]
	}
	cmd := len(pos) > 0 ? pos[0] : "tui"
	switch cmd {
	case "tui":
		run_tui(&cfg, &args)
	case "daemon":
		if !daemon_main(&cfg) do os.exit(1)
	case "summary":
		report_exit(cmd_summary(&cfg, args_opt(&args, "--host"), args_opt(&args, "--since"), args_flag(&args, "--json")))
	case "jobs":
		report_exit(cmd_jobs(&cfg, args_opt(&args, "--host"), args_opt(&args, "--since"), args_opt(&args, "--by"), args_flag(&args, "--json")))
	case "export":
		report_exit(cmd_export(&cfg, args_opt(&args, "--host"), args_opt(&args, "--since"), args_opt(&args, "--until"), args_opt(&args, "--step"), args_opt(&args, "--metrics"), args_flag(&args, "--wall")))
	case "import-host-telemetry":
		if len(pos) < 2 {
			eprintf("usage: vitals import-host-telemetry DIR [--data DIR]\n")
			os.exit(2)
		}
		if !import_run(&cfg, pos[1]) do os.exit(1)
	case "chunk-stats":
		if !cmd_chunk_stats(len(pos) > 1 ? pos[1] : "") do os.exit(1)
	case "recode":
		if len(pos) < 2 {
			eprintf("usage: vitals recode IN [OUT]\n")
			os.exit(2)
		}
		if !cmd_recode(pos[1], len(pos) > 2 ? pos[2] : "") do os.exit(1)
	case "fuzz-chunks":
		fuzz_chunks_cmd(&args)
	case "fuzz-wal":
		fuzz_wal_cmd(&args)
	case "bench-sample":
		bench_sample(&args)
	case "status":
		cmd_status(&cfg)
	case "fsck":
		if cmd_fsck(&cfg) > 0 do os.exit(1)
	case:
		eprintf("vitals: unknown command '%s'\n\n%s", cmd, USAGE)
		os.exit(2)
	}
}

report_exit :: proc(e: Report_Error) {
	if e == .None do return
	if e != .Bad_Args && e != .Connect do eprintf("vitals: %s\n", report_error_name(e))
	os.exit(1)
}
