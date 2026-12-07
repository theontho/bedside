/* vitals-c: entry point and command-line parsing (same CLI as vitals). */
#include <signal.h>
#include <stdlib.h>
#include <string.h>
#include <sys/resource.h>
#include <unistd.h>

#include "cli.h"
#include "collect.h"
#include "config.h"
#include "daemon.h"
#include "dev.h"
#include "import.h"
#include "jobs.h"
#include "report.h"
#include "status.h"
#include "tui.h"

static const char usage[] =
    "vitals: compact system stats daemon and TUI\n"
    "\n"
    "usage: vitals [--host NAME|ADDR] [--config PATH]         TUI (default)\n"
    "       vitals --version | --help\n"
    "              [--style btop|classic]                   TUI look (b toggles it; config: style)\n"
    "              [--privacy 1|2]                          for screenshots: 1 hides host names and\n"
    "                                                       IPs, 2 also CPU/GPU, disk and NIC names (p)\n"
    "              [--fleet]                                every host at once (f toggles it)\n"
    "              [--no-mouse]                             no clicks/wheel; the terminal keeps its\n"
    "                                                       own selection (config: mouse = false)\n"
    "       vitals daemon [--data DIR] [--socket PATH]        collector + read-only API\n"
    "       vitals status                                     daemon and storage status\n"
    "       vitals summary --since 7d [--json]                metric statistics, power and cost\n"
    "       vitals jobs [--since 7d] [--by label] [--json]    agent-coord job efficiency\n"
    "       vitals export --since 2h [--until T] [--step S] [--metrics a,b] --csv\n"
    "       vitals fsck                                       verify stored chunks\n"
    "       vitals import-host-telemetry DIR                  import host-telemetry archives\n";

typedef struct {
    char **list;
    int n;
} args_t;

/* Value of --name (or --name=value) anywhere in the arguments. */
static const char *opt(const args_t *a, const char *name) {
    size_t nl = strlen(name);
    for (int i = 0; i < a->n; i++) {
        const char *x = a->list[i];
        if (!strcmp(x, name) && i + 1 < a->n) return a->list[i + 1];
        if (!strncmp(x, name, nl) && x[nl] == '=') return x + nl + 1;
    }
    return NULL;
}

/* std.fmt.parseInt for an unsigned type: optional '+', decimal digits with
 * single underscores between them; -1 when malformed or above max. */
static long long parse_uint(const char *s, unsigned long long max) {
    if (*s == '+') s++;
    if (!*s || *s == '_') return -1;
    unsigned long long v = 0;
    for (; *s; s++) {
        if (*s == '_') {
            if (!s[1] || s[1] == '_') return -1;
            continue;
        }
        if (*s < '0' || *s > '9') return -1;
        v = v * 10 + (unsigned)(*s - '0');
        if (v > max) return -1;
    }
    return (long long)v;
}

static bool flag(const args_t *a, const char *name) {
    for (int i = 0; i < a->n; i++)
        if (!strcmp(a->list[i], name)) return true;
    return false;
}

int main(int argc, char **argv) {
    /* A peer that closes first (a daemon restarting, or at its client cap)
     * must not kill the TUI or a CLI command with SIGPIPE: writes fail with
     * EPIPE and the connection counts as lost (process-wide, as Rust and
     * Nim do). */
    signal(SIGPIPE, SIG_IGN);
    args_t args = {argv + 1, argc - 1};
    if (flag(&args, "-h") || flag(&args, "--help")) {
        out_str(usage);
        out_flush();
        return 0;
    }
    if (flag(&args, "-V") || flag(&args, "--version")) {
        out_str("vitals " VITALS_VERSION " (vitals-c)\n");
        out_flush();
        return 0;
    }
    /* reject unknown options rather than ignoring them (an unknown flag used
     * to fall through to the TUI, which then ran without a terminal); the
     * command and its arguments are the words that are not options or
     * option values, wherever they are (`vitals --data D daemon`) */
    const char *pos[8];
    int bad = -1;
    int npos = split_args(args.list, args.n, pos, 8, &bad);
    if (npos < 0) {
        eprint("vitals: unknown option %s\n\n%s", args.list[bad], usage);
        return 2;
    }
    config_t cfg;
    if (config_load(&cfg, opt(&args, "--config"))) return 2;
    const char *v;
    if ((v = opt(&args, "--data"))) {
        free(cfg.data_dir);
        cfg.data_dir = xstrdup(v);
    }
    if ((v = opt(&args, "--socket"))) {
        free(cfg.socket);
        cfg.socket = xstrdup(v);
    }
    if ((v = opt(&args, "--listen"))) {
        /* vitals-c extension: lets a second daemon use its own port without
         * touching the shared config */
        strv_free(&cfg.listen);
        char *copy = xstrdup(v), *save = NULL;
        for (char *t = strtok_r(copy, ",", &save); t; t = strtok_r(NULL, ",", &save))
            if (*t && strcmp(t, "none") != 0) strv_push(&cfg.listen, t);
        free(copy);
    }
    if ((v = opt(&args, "--interval"))) {
        /* 0 would divide by zero (slots per chunk); as in config.toml, 1..3600 */
        long long iv = parse_uint(v, UINT32_MAX);
        if (iv < 0) iv = cfg.interval;
        cfg.interval = iv < 1 ? 1 : iv > 3600 ? 3600 : (uint32_t)iv;
        cfg.tiers.raw.interval = cfg.interval;
    }
    const char *cmd = npos > 0 ? pos[0] : "tui";
    int rc = 0;
    if (!strcmp(cmd, "tui")) {
        tui_opts_t o = {0};
        o.dump = opt(&args, "--dump");
        if (!o.dump && (o.dump = opt(&args, "--dump-ansi"))) o.dump_ansi = true;
        if (!o.dump && (!isatty(0) || !isatty(1))) {
            eprint("vitals: the TUI needs a terminal (use --dump WxH for text output)\n");
            rc = 2;
        } else {
            if ((v = opt(&args, "--zoom"))) {
                long long z = parse_uint(v, 255);
                o.zoom = z < 0 ? 0 : (int)z;
                if (o.zoom > 4) {
                    eprint("vitals: --zoom takes 0 to 4\n");
                    config_free(&cfg);
                    return 2;
                }
            }
            if ((v = opt(&args, "--privacy"))) {
                long long pv = parse_uint(v, 255);
                o.privacy = pv < 0 ? 1 : pv > 2 ? 2 : (int)pv;
            }
            o.jobs = flag(&args, "--jobs");
            o.style = opt(&args, "--style");
            o.fleet = flag(&args, "--fleet");
            o.no_mouse = flag(&args, "--no-mouse");
            o.keys = opt(&args, "--keys");
            if ((v = opt(&args, "--scroll"))) {
                long long sc = parse_uint(v, 1000000000);
                if (sc < 0) {
                    eprint("vitals: --scroll takes a number of rows\n");
                    config_free(&cfg);
                    return 2;
                }
                o.scroll = (size_t)sc;
            }
            rc = tui_main(&cfg, opt(&args, "--host"), &o);
        }
    } else if (!strcmp(cmd, "daemon")) {
        rc = daemon_main(&cfg);
    } else if (!strcmp(cmd, "summary")) {
        rc = cmd_summary(&cfg, opt(&args, "--host"), opt(&args, "--since"), flag(&args, "--json"));
    } else if (!strcmp(cmd, "jobs")) {
        rc = cmd_jobs(&cfg, opt(&args, "--host"), opt(&args, "--since"), opt(&args, "--by"), flag(&args, "--json"));
    } else if (!strcmp(cmd, "export")) {
        rc = cmd_export(&cfg, opt(&args, "--host"), opt(&args, "--since"), opt(&args, "--until"), opt(&args, "--step"),
                        opt(&args, "--metrics"), flag(&args, "--wall"));
    } else if (!strcmp(cmd, "status")) {
        rc = cmd_status(&cfg);
    } else if (!strcmp(cmd, "fsck")) {
        rc = cmd_fsck(&cfg) > 0 ? 1 : 0;
    } else if (!strcmp(cmd, "chunk-stats")) {
        rc = cmd_chunk_stats(npos > 1 ? pos[1] : "");
    } else if (!strcmp(cmd, "recode")) {
        rc = npos > 2 ? dev_recode(pos[1], pos[2]) : 2;
    } else if (!strcmp(cmd, "rebuild-rollups")) {
        rc = npos > 2 ? dev_rebuild_rollups(&cfg, pos[1], pos[2]) : 2;
    } else if (!strcmp(cmd, "fuzz-chunks")) {
        const char *n = opt(&args, "-n"), *seed = opt(&args, "--seed");
        rc = dev_fuzz_chunks(opt(&args, "--from"), opt(&args, "--out"), n ? strtoull(n, NULL, 10) : 10000,
                             seed ? strtoull(seed, NULL, 10) : 7);
    } else if (!strcmp(cmd, "fuzz-wal")) {
        const char *n = opt(&args, "-n"), *seed = opt(&args, "--seed");
        rc = dev_fuzz_wal(n ? strtoull(n, NULL, 10) : 2000, seed ? strtoull(seed, NULL, 10) : 7);
    } else if (!strcmp(cmd, "bench-sample")) {
        const char *n = opt(&args, "-n"), *ms = opt(&args, "--sleep-ms");
        rc = dev_bench_sample(n ? (size_t)atoi(n) : 20, ms ? (unsigned)atoi(ms) : 100);
    } else if (!strcmp(cmd, "bench-jobs")) {
        const char *n = opt(&args, "-n");
        tracker_bench(&cfg, n ? atoi(n) : 20);
    } else if (!strcmp(cmd, "import-host-telemetry")) {
        if (npos < 2) {
            eprint("usage: vitals import-host-telemetry DIR [--data DIR]\n");
            rc = 2;
        } else {
            rc = cmd_import_host_telemetry(&cfg, pos[1]);
        }
    } else {
        eprint("vitals: unknown command '%s'\n\n%s", cmd, usage);
        rc = 2;
    }
    config_free(&cfg);
    return rc;
}
