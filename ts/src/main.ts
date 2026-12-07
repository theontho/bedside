// vitals-ts entry point. Mirrors src/main.zig.
import * as config from "./config.ts";
import * as sys from "./sys.ts";
import { SysError, errName } from "./sys.ts";

export const VERSION = "0.1.0";

const USAGE = `vitals: compact system stats daemon and TUI

usage: vitals [--host NAME|ADDR] [--config PATH]         TUI (default)
       vitals --version | --help
              [--style btop|classic]                   TUI look (b toggles it; config: style)
              [--privacy 1|2]                          for screenshots: 1 hides host names and
                                                       IPs, 2 also CPU/GPU, disk and NIC names (p)
              [--fleet]                                every host at once (f toggles it)
       vitals daemon [--data DIR] [--socket PATH]        collector + read-only API
       vitals status                                     daemon and storage status
       vitals summary --since 7d [--json]                metric statistics, power and cost
       vitals jobs [--since 7d] [--by label] [--json]    agent-coord job efficiency
       vitals export --since 2h [--until T] [--step S] [--metrics a,b] --csv
       vitals fsck                                       verify stored chunks
       vitals import-host-telemetry DIR                  import host-telemetry archives
`;

export class Args {
  constructor(public list: string[]) {}
  /** Value of --name (or --name=value) anywhere in the arguments. */
  opt(name: string): string | null {
    const l = this.list;
    for (let i = 0; i < l.length; i++) {
      const x = l[i]!;
      if (x === name && i + 1 < l.length) return l[i + 1]!;
      if (x.startsWith(name) && x.length > name.length && x[name.length] === "=") return x.slice(name.length + 1);
    }
    return null;
  }
  flag(name: string): boolean {
    return this.list.includes(name);
  }
}

function exit(code: number): never {
  process.exit(code);
}

function fail(e: unknown): never {
  const n = errName(e);
  if (n !== "BadArgs" && n !== "Connect") sys.eprint(`vitals: ${n}\n`);
  if (!(e instanceof SysError) && !(e instanceof Error && /^[A-Z][A-Za-z]+$/.test(e.message)) && process.env.VITALS_DEBUG) console.error(e);
  exit(1);
}

export async function main(argv: string[]): Promise<void> {
  const args = new Args(argv);
  if (args.flag("-h") || args.flag("--help")) {
    sys.writeAllFd(1, Buffer.from(USAGE));
    return;
  }
  if (args.flag("-V") || args.flag("--version")) {
    sys.writeAllFd(1, Buffer.from(`vitals ${VERSION}\n`));
    return;
  }
  {
    const withValue = ["--by", "--config", "--data", "--dump", "--dump-ansi", "--host", "--interval", "--metrics", "--since", "--sleep-ms", "--socket", "--step", "--style", "--privacy", "--until", "--zoom", "-n"];
    const flags = ["--jobs", "--json", "--wall", "--csv", "--fleet"];
    for (let i = 0; i < argv.length; i++) {
      const x = argv[i]!;
      if (x.length < 2 || x[0] !== "-") continue;
      const eq = x.indexOf("=");
      const name = eq >= 0 ? x.slice(0, eq) : x;
      let known = false;
      if (withValue.includes(name)) {
        known = true;
        if (name.length === x.length) i++;
      }
      if (flags.includes(x)) known = true;
      if (!known) {
        sys.eprint(`vitals: unknown option ${x}\n\n${USAGE}`);
        exit(2);
      }
    }
  }
  let cfg: config.Config;
  try {
    cfg = config.load(args.opt("--config"));
  } catch (e) {
    sys.eprint(`vitals: config: ${errName(e)}\n`);
    exit(2);
  }
  const d = args.opt("--data");
  if (d !== null) cfg.data_dir = d;
  const so = args.opt("--socket");
  if (so !== null) cfg.socket = so;
  const iv = args.opt("--interval");
  if (iv !== null) {
    cfg.interval = sys.clamp(sys.parseU32(iv) ?? cfg.interval, 1, 3600);
    cfg.tiers.raw.interval = cfg.interval;
  }
  const cmd = argv.length > 0 && argv[0]![0] !== "-" ? argv[0]! : "tui";
  try {
    switch (cmd) {
      case "tui": {
        const tui = await import("./tui.ts");
        const dumpSpec = args.opt("--dump") ?? args.opt("--dump-ansi");
        if (dumpSpec === null && (!process.stdin.isTTY || !process.stdout.isTTY)) {
          sys.eprint("vitals: the TUI needs a terminal (use --dump WxH for text output)\n");
          exit(2);
        }
        const opts: import("./tui.ts").TuiOptions = {
          dumpAnsi: args.opt("--dump-ansi") !== null,
          dumpSpec,
          dumpZoom: 0,
          dumpJobs: args.flag("--jobs"),
          styleOverride: args.opt("--style"),
          privacy: 0,
          fleetStart: args.flag("--fleet"),
        };
        const z = args.opt("--zoom");
        if (z !== null) {
          opts.dumpZoom = sys.parseU8(z) ?? 0;
          if (opts.dumpZoom > tui.MODE_SPAN.length - 1) {
            sys.eprint(`vitals: --zoom takes 0 to ${tui.MODE_SPAN.length - 1}\n`);
            exit(2);
          }
        }
        const pv = args.opt("--privacy");
        if (pv !== null) opts.privacy = Math.min(2, sys.parseU8(pv) ?? 1);
        await tui.main(cfg, args.opt("--host"), opts);
        break;
      }
      case "daemon": {
        const daemon = await import("./daemon.ts");
        try {
          await daemon.main(cfg);
        } catch {
          exit(1);
        }
        break;
      }
      case "summary":
        await (await import("./report.ts")).summary(cfg, args.opt("--host"), args.opt("--since"), args.flag("--json"));
        break;
      case "jobs":
        await (await import("./report.ts")).jobs(cfg, args.opt("--host"), args.opt("--since"), args.opt("--by"), args.flag("--json"));
        break;
      case "export":
        await (await import("./report.ts")).exportCsv(cfg, args.opt("--host"), args.opt("--since"), args.opt("--until"), args.opt("--step"), args.opt("--metrics"), args.flag("--wall"));
        break;
      case "import-host-telemetry":
        if (argv.length < 2 || argv[1]![0] === "-") {
          sys.eprint("usage: vitals import-host-telemetry DIR [--data DIR]\n");
          exit(2);
        }
        await (await import("./import.ts")).run(cfg, argv[1]!);
        break;
      case "chunk-stats":
        (await import("./status.ts")).chunkStats(argv.length > 1 ? argv[1]! : "");
        break;
      case "recode":
        (await import("./devtools.ts")).recode(argv[1] ?? "", argv[2] ?? "");
        break;
      case "fuzz-chunks":
        (await import("./devtools.ts")).fuzzChunks(args);
        break;
      case "bench-sample":
        await (await import("./devtools.ts")).benchSample(args);
        break;
      case "bench-jobs":
        await (await import("./devtools.ts")).benchJobs(cfg, args);
        break;
      case "status":
        await (await import("./status.ts")).status(cfg);
        break;
      case "fsck": {
        const bad = (await import("./status.ts")).fsck(cfg);
        if (bad > 0) exit(1);
        break;
      }
      default:
        sys.eprint(`vitals: unknown command '${cmd}'\n\n${USAGE}`);
        exit(2);
    }
  } catch (e) {
    fail(e);
  }
}

await main(process.argv.slice(2));
process.exit(0);
