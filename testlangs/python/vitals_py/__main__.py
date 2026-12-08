"""vitals-py command line (mirrors testlangs/zig/src/main.zig)."""
from __future__ import annotations

import os
import sys

USAGE = """vitals: compact system stats daemon and TUI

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
"""

WITH_VALUE = ("--by", "--config", "--data", "--dump", "--dump-ansi", "--host", "--interval", "--keys", "--listen",
              "--metrics", "--since", "--sleep-ms", "--socket", "--step", "--style", "--privacy", "--scroll", "--until",
              "--zoom", "-n")
FLAGS = ("--jobs", "--json", "--wall", "--csv", "--fleet", "--no-mouse")


class UnknownOption(Exception):
    def __init__(self, index: int) -> None:
        super().__init__(index)
        self.index = index


def split_args(lst: list[str], limit: int = 8) -> list[str]:
    """The positional words of `lst` (command, then its arguments), skipping
    options and their values (main.zig splitArgs). Words past `limit` are
    dropped; an unknown option raises UnknownOption with its index."""
    out: list[str] = []
    i = 0
    while i < len(lst):
        x = lst[i]
        if len(x) < 2 or x[0] != "-":
            if len(out) < limit:
                out.append(x)
            i += 1
            continue
        name = x.split("=", 1)[0]
        known = False
        if name in WITH_VALUE:
            known = True
            if name == x:
                i += 1
        if x in FLAGS:
            known = True
        if not known:
            raise UnknownOption(i)
        i += 1
    return out


class Args:
    def __init__(self, lst: list[str]) -> None:
        self.list = lst

    def opt(self, name: str) -> str | None:
        for i, x in enumerate(self.list):
            if x == name and i + 1 < len(self.list):
                return self.list[i + 1]
            if x.startswith(name) and len(x) > len(name) and x[len(name)] == "=":
                return x[len(name) + 1:]
        return None

    def flag(self, name: str) -> bool:
        return name in self.list


def _parse_uint(s: str, bits: int) -> int | None:
    if not s or not s.isascii() or not s.lstrip("+").isdigit() or s.startswith("+-"):
        return None
    v = int(s)
    return v if 0 <= v < (1 << bits) else None


def main(argv: list[str] | None = None) -> int:
    from . import VERSION, util
    argv = sys.argv if argv is None else argv
    args = Args(argv[1:])
    if args.flag("-h") or args.flag("--help"):
        util.write_all(1, USAGE.encode())
        return 0
    if args.flag("-V") or args.flag("--version"):
        util.write_all(1, f"vitals {VERSION}\n".encode())
        return 0
    try:
        pos = split_args(args.list)
    except UnknownOption as e:
        util.eprint(f"vitals: unknown option {args.list[e.index]}\n\n{USAGE}")
        return 2
    from . import config
    try:
        cfg = config.load(args.opt("--config"))
    except config.BadConfig:
        util.eprint("vitals: config: BadConfig\n")
        return 2
    except FileNotFoundError:
        util.eprint("vitals: config: NotFound\n")
        return 2
    except OSError:
        util.eprint("vitals: config: Sys\n")
        return 2
    d = args.opt("--data")
    if d is not None:
        cfg.data_dir = d
    s = args.opt("--socket")
    if s is not None:
        cfg.socket = s
    lv = args.opt("--listen")
    if lv is not None:
        # vitals-py extra: TCP listeners without editing the shared config.toml
        cfg.listen = [a for a in lv.split(",") if a]
    iv = args.opt("--interval")
    if iv is not None:
        v = _parse_uint(iv, 32)
        cfg.interval = util.clamp(cfg.interval if v is None else v, 1, 3600)
        cfg.tiers.raw.interval = cfg.interval
    cmd = pos[0] if pos else "tui"
    from . import report
    try:
        if cmd == "tui":
            dump = args.opt("--dump")
            dump_ansi = args.opt("--dump-ansi")
            if dump is None and dump_ansi is None and (not os.isatty(0) or not os.isatty(1)):
                util.eprint("vitals: the TUI needs a terminal (use --dump WxH for text output)\n")
                return 2
            from .tui.options import Options
            opts = Options()
            opts.dump_ansi = dump_ansi is not None
            opts.dump_spec = dump if dump is not None else dump_ansi
            if opts.dump_spec is not None:
                from .tui.app import parse_dump_size
                if parse_dump_size(opts.dump_spec) is None:
                    util.eprint(f"vitals: bad --dump size '{opts.dump_spec}' (want WxH)\n")
                    return 2
            z = args.opt("--zoom")
            if z is not None:
                zv = _parse_uint(z, 8)
                opts.dump_zoom = 0 if zv is None else zv
                if opts.dump_zoom > 4:
                    util.eprint("vitals: --zoom takes 0 to 4\n")
                    return 2
            opts.dump_jobs = args.flag("--jobs")
            opts.dump_keys = args.opt("--keys")
            opts.style_override = args.opt("--style")
            pv = args.opt("--privacy")
            if pv is not None:
                pvv = _parse_uint(pv, 8)
                opts.privacy = min(2, 1 if pvv is None else pvv)
            opts.fleet_start = args.flag("--fleet")
            opts.no_mouse = args.flag("--no-mouse")
            sc = args.opt("--scroll")
            if sc is not None:
                scv = _parse_uint(sc, 64)
                if scv is None:
                    util.eprint("vitals: --scroll takes a number of rows\n")
                    return 2
                opts.dump_scroll = scv
            from .tui.app import main as tui_main
            return tui_main(cfg, args.opt("--host"), opts) or 0
        if cmd == "daemon":
            from . import daemon
            return daemon.main(cfg)
        if cmd == "summary":
            report.summary(cfg, args.opt("--host"), args.opt("--since"), args.flag("--json"))
        elif cmd == "jobs":
            report.jobs(cfg, args.opt("--host"), args.opt("--since"), args.opt("--by"), args.flag("--json"))
        elif cmd == "export":
            report.export_csv(cfg, args.opt("--host"), args.opt("--since"), args.opt("--until"), args.opt("--step"),
                              args.opt("--metrics"), args.flag("--wall"))
        elif cmd == "import-host-telemetry":
            if len(pos) < 2:
                util.eprint("usage: vitals import-host-telemetry DIR [--data DIR]\n")
                return 2
            from . import importer
            importer.run(cfg, pos[1])
        elif cmd == "chunk-stats":
            from . import status
            status.chunk_stats(pos[1] if len(pos) > 1 else "")
        elif cmd == "bench-sample":
            from .collect import bench
            n = _parse_uint(args.opt("-n") or "20", 64)
            p = _parse_uint(args.opt("--sleep-ms") or "100", 32)
            bench.bench_sample(20 if n is None else n, 100 if p is None else p)
        elif cmd == "bench-jobs":
            from .collect import bench
            n = _parse_uint(args.opt("-n") or "20", 64)
            bench.bench_jobs(cfg, 20 if n is None else n)
        elif cmd == "status":
            from . import status
            status.status(cfg)
        elif cmd == "fsck":
            from . import status
            if status.fsck(cfg) > 0:
                return 1
        else:
            util.eprint(f"vitals: unknown command '{cmd}'\n\n{USAGE}")
            return 2
    except (report.BadArgs, report.ConnectError):
        return 1
    except BrokenPipeError:
        return 1
    except Exception as e:  # noqa: BLE001 - report the error name like Zig does
        from .proto import ProtoError
        name = str(e) if isinstance(e, ProtoError) and str(e) else type(e).__name__
        util.eprint(f"vitals: {name}\n")
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
