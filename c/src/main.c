/* vitals-c: entry point and command-line parsing (same CLI as vitals). */
#include <signal.h>
#include <stdlib.h>
#include <string.h>
#include <sys/resource.h>
#include <unistd.h>

#include "collect.h"
#include "config.h"
#include "daemon.h"
#include "dev.h"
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
    "       vitals daemon [--data DIR] [--socket PATH]        collector + read-only API\n"
    "              [--listen ADDR[,ADDR]]                   TCP listeners (replaces [api] listen)\n"
    "       vitals status                                     daemon and storage status\n"
    "       vitals summary --since 7d [--json]                metric statistics, power and cost\n"
    "       vitals jobs [--since 7d] [--by label] [--json]    agent-coord job efficiency\n"
    "       vitals export --since 2h [--until T] [--step S] [--metrics a,b] --csv\n"
    "       vitals fsck                                       verify stored chunks\n"
    "\n";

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
    /* reject unknown options rather than ignoring them */
    static const char *with_value[] = {"--by", "--config", "--data", "--dump", "--dump-ansi", "--host", "--interval",
                                       "--listen", "--metrics", "--since", "--sleep-ms", "--socket", "--step", "--style",
                                       "--privacy", "--until", "--zoom", "-n", "--out", "--seed", "--from"};
    static const char *flags[] = {"--jobs", "--json", "--wall", "--csv", "--fleet"};
    for (int i = 0; i < args.n; i++) {
        const char *x = args.list[i];
        if (strlen(x) < 2 || x[0] != '-') continue;
        const char *eq = strchr(x, '=');
        size_t nl = eq ? (size_t)(eq - x) : strlen(x);
        bool known = false;
        for (size_t k = 0; k < ARRAY_LEN(with_value); k++)
            if (strlen(with_value[k]) == nl && !strncmp(with_value[k], x, nl)) {
                known = true;
                if (!eq) i++;
            }
        for (size_t k = 0; k < ARRAY_LEN(flags); k++)
            if (!strcmp(flags[k], x)) known = true;
        if (!known) {
            eprint("vitals: unknown option %s\n\n%s", x, usage);
            return 2;
        }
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
    const char *cmd = argc > 1 && argv[1][0] != '-' ? argv[1] : "tui";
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
        rc = cmd_chunk_stats(argc > 2 ? argv[2] : "");
    } else if (!strcmp(cmd, "recode")) {
        rc = argc > 3 ? dev_recode(argv[2], argv[3]) : 2;
    } else if (!strcmp(cmd, "rebuild-rollups")) {
        rc = argc > 3 ? dev_rebuild_rollups(&cfg, argv[2], argv[3]) : 2;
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
        eprint("vitals: import-host-telemetry is not implemented in vitals-c (use vitals-zig)\n");
        rc = 2;
    } else {
        eprint("vitals: unknown command '%s'\n\n%s", cmd, usage);
        rc = 2;
    }
    config_free(&cfg);
    return rc;
}
