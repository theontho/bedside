// vitals-go: compact system stats daemon and TUI (Go port of vitals).
package main

import (
	"errors"
	"os"
	"os/signal"
	"strconv"
	"strings"
	"syscall"
	"unsafe"

	"vitals/internal/config"
	"vitals/internal/daemon"
	"vitals/internal/report"
	"vitals/internal/sys"
	"vitals/internal/tui"
)

// usage is Zig's text byte for byte. --listen (see README) is still accepted
// but not listed, as in the other ports.
const usage = `vitals: compact system stats daemon and TUI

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

type args struct{ list []string }

// opt is the value of --name (or --name=value) anywhere in the arguments.
func (a *args) opt(name string) (string, bool) {
	for i, x := range a.list {
		if x == name && i+1 < len(a.list) {
			return a.list[i+1], true
		}
		if strings.HasPrefix(x, name) && len(x) > len(name) && x[len(name)] == '=' {
			return x[len(name)+1:], true
		}
	}
	return "", false
}

func (a *args) optS(name string) string { v, _ := a.opt(name); return v }

func (a *args) flag(name string) bool {
	for _, x := range a.list {
		if x == name {
			return true
		}
	}
	return false
}

var (
	withValue = []string{"--by", "--config", "--data", "--dump", "--dump-ansi", "--host", "--interval", "--keys", "--listen", "--metrics", "--since", "--sleep-ms", "--socket", "--step", "--style", "--privacy", "--scroll", "--until", "--zoom", "-n", "--from", "--out", "--seed"}
	flagOpts  = []string{"--jobs", "--json", "--wall", "--csv", "--fleet", "--no-mouse"}
)

// splitArgs returns the positional words of list (command, then its
// arguments), skipping options and their values, and the index of the first
// unknown option (-1 if none).
func splitArgs(list []string) ([]string, int) {
	var pos []string
	for i := 0; i < len(list); i++ {
		x := list[i]
		if len(x) < 2 || x[0] != '-' {
			if len(pos) < 8 {
				pos = append(pos, x)
			}
			continue
		}
		name := x
		if e := strings.IndexByte(x, '='); e >= 0 {
			name = x[:e]
		}
		known := false
		for _, o := range withValue {
			if o == name {
				known = true
				if len(name) == len(x) {
					i++ // skip its value
				}
			}
		}
		for _, o := range flagOpts {
			if o == x {
				known = true
			}
		}
		if !known {
			return nil, i
		}
	}
	return pos, -1
}

func fail(err error) {
	if !errors.Is(err, report.ErrBadArgs) && !errors.Is(err, report.ErrConnect) {
		sys.Eprintf("vitals: %s\n", errName(err))
	}
	os.Exit(1)
}

// errName maps Go errors onto the names Zig prints.
func errName(err error) string {
	switch {
	case errors.Is(err, os.ErrNotExist):
		return "FileNotFound"
	case errors.Is(err, os.ErrPermission):
		return "AccessDenied"
	}
	return err.Error()
}

func isatty(fd int) bool {
	var t [256]byte        // large enough for struct termios on darwin and linux
	req := uintptr(0x5401) // TCGETS
	if sys.IsMacOS {
		req = 0x40487413 // TIOCGETA
	}
	_, _, e := syscall.Syscall(syscall.SYS_IOCTL, uintptr(fd), req, uintptr(unsafe.Pointer(&t[0])))
	return e == 0
}

func main() {
	// a closed pipe or socket is a failed write, not a killed process
	signal.Ignore(syscall.SIGPIPE)
	argv := os.Args
	a := &args{list: argv[1:]}
	if a.flag("-h") || a.flag("--help") {
		os.Stdout.WriteString(usage)
		return
	}
	if a.flag("-V") || a.flag("--version") {
		os.Stdout.WriteString("vitals " + daemon.Version + " (go)\n")
		return
	}
	// reject unknown options rather than ignoring them; the command and its
	// arguments are the words that are not options or option values,
	// wherever they are (`vitals --data D daemon`)
	pos, bad := splitArgs(a.list)
	if bad >= 0 {
		sys.Eprintf("vitals: unknown option %s\n\n%s", a.list[bad], usage)
		os.Exit(2)
	}
	cfg, err := config.Load(a.optS("--config"))
	if err != nil {
		sys.Eprintf("vitals: config: %s\n", errName(err))
		os.Exit(2)
	}
	if d, ok := a.opt("--data"); ok {
		cfg.DataDir = d
	}
	if s, ok := a.opt("--socket"); ok {
		cfg.Socket = s
	}
	if l, ok := a.opt("--listen"); ok {
		cfg.Listen = nil
		if l != "none" {
			for _, x := range strings.Split(l, ",") {
				if x != "" {
					cfg.Listen = append(cfg.Listen, x)
				}
			}
		}
	}
	if s, ok := a.opt("--interval"); ok {
		// 0 would divide by zero (slots per chunk); as in config.toml, 1..3600
		if v, err := strconv.ParseUint(s, 10, 32); err == nil {
			cfg.Interval = uint32(v)
		}
		cfg.Interval = min(max(cfg.Interval, 1), 3600)
		cfg.Tiers.Raw.Interval = cfg.Interval
	}
	cmd := "tui"
	if len(pos) > 0 {
		cmd = pos[0]
	}
	switch cmd {
	case "tui":
		_, dump := a.opt("--dump")
		_, dumpAnsi := a.opt("--dump-ansi")
		if !dump && !dumpAnsi && (!isatty(0) || !isatty(1)) {
			sys.Eprintf("vitals: the TUI needs a terminal (use --dump WxH for text output)\n")
			os.Exit(2)
		}
		o := tui.Options{DumpAnsi: dumpAnsi, Jobs: a.flag("--jobs"), Fleet: a.flag("--fleet"), NoMouse: a.flag("--no-mouse")}
		if v, ok := a.opt("--dump"); ok {
			o.DumpSpec = v
		} else if v, ok := a.opt("--dump-ansi"); ok {
			o.DumpSpec = v
		}
		if (dump || dumpAnsi) && !tui.ValidDumpSize(o.DumpSpec) {
			sys.Eprintf("vitals: bad --dump size '%s' (want WxH)\n", o.DumpSpec)
			os.Exit(2)
		}
		o.Keys, o.HasKeys = a.opt("--keys")
		if sc, ok := a.opt("--scroll"); ok {
			v, err := strconv.ParseUint(sc, 10, 63)
			if err != nil {
				sys.Eprintf("vitals: --scroll takes a number of rows\n")
				os.Exit(2)
			}
			o.Scroll = int(v)
		}
		if z, ok := a.opt("--zoom"); ok {
			if v, err := strconv.ParseUint(z, 10, 8); err == nil {
				o.Zoom = int(v)
			}
			if o.Zoom > 4 {
				sys.Eprintf("vitals: --zoom takes 0 to 4\n")
				os.Exit(2)
			}
		}
		o.Style = a.optS("--style")
		if pv, ok := a.opt("--privacy"); ok {
			v, err := strconv.ParseUint(pv, 10, 8)
			if err != nil {
				v = 1
			}
			o.Privacy = int(min(2, v))
		}
		if err := tui.Main(cfg, a.optS("--host"), o); err != nil {
			// Zig returns TUI errors from main, which prints "error: Name"
			if !errors.Is(err, report.ErrBadArgs) && !errors.Is(err, report.ErrConnect) {
				sys.Eprintf("error: %s\n", errName(err))
			}
			os.Exit(1)
		}
	case "daemon":
		if err := daemon.Main(cfg); err != nil {
			os.Exit(1)
		}
	case "summary":
		if err := report.Summary(cfg, a.optS("--host"), a.optS("--since"), a.flag("--json")); err != nil {
			fail(err)
		}
	case "jobs":
		if err := report.Jobs(cfg, a.optS("--host"), a.optS("--since"), a.optS("--by"), a.flag("--json")); err != nil {
			fail(err)
		}
	case "export":
		if err := report.Export(cfg, a.optS("--host"), a.optS("--since"), a.optS("--until"), a.optS("--step"), a.optS("--metrics"), a.flag("--wall")); err != nil {
			fail(err)
		}
	case "import-host-telemetry":
		if len(pos) < 2 {
			sys.Eprintf("usage: vitals import-host-telemetry DIR [--data DIR]\n")
			os.Exit(2)
		}
		if err := report.Import(cfg, pos[1]); err != nil {
			fail(err)
		}
	case "status":
		if err := report.Status(cfg); err != nil {
			fail(err)
		}
	case "fsck":
		if report.Fsck(cfg) > 0 {
			os.Exit(1)
		}
	case "chunk-stats", "recode", "rebuild-rollups", "fuzz-chunks", "fuzz-wal", "bench-sample", "bench-jobs":
		if err := devCommand(cmd, pos, a, cfg); err != nil {
			fail(err)
		}
	default:
		sys.Eprintf("vitals: unknown command '%s'\n\n%s", cmd, usage)
		os.Exit(2)
	}
}
