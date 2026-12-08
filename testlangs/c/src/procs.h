/* Per-process statistics for the process panel (port of procs.zig): live
 * only, never stored. The daemon scans processes only while a client asks
 * (a `p` request in the last 10 s). Wire format: docs/PROTOCOL.md (`p`/`P`).
 *
 * Linux: /proc/<pid>/stat for every process (CPU, RSS), /proc/<pid>/io for
 * the daemon's user (disk), energy estimated from the CPU package power.
 * macOS: proc_pid_rusage for the daemon's user (CPU, footprint, disk,
 * measured energy), network from one nettop run every 5 s while sorted by
 * network. */
#ifndef VITALS_PROCS_H
#define VITALS_PROCS_H

#include "util.h"

typedef enum { PK_CPU = 0, PK_MEM = 1, PK_DISK = 2, PK_NET = 3, PK_ENERGY = 4 } pkey_t;
#define PK_COUNT 5
extern const char *const pkey_names[PK_COUNT];
const char *pkey_name(int k); /* "cpu" for unknown keys */
int pkey_from_name(const char *s, size_t n); /* -1 when unknown */

/* One process of a scan; has_* false when unknown. */
typedef struct {
    int32_t pid;
    bool has_cpu, has_mem, has_rd, has_wr, has_rx, has_tx, has_watts;
    float cpu; /* % of one core */
    uint64_t mem;
    double rd, wr, rx, tx;
    float watts;
    char name[32];
    uint8_t name_len;
} proc_t;

double proc_rank(const proc_t *p, int k);
/* Indices of the n highest-ranked processes for key k (ties: lower pid);
 * returns the count (<= n), *out malloc'd. */
size_t procs_top_n(const proc_t *list, size_t len, int k, size_t n, uint32_t **out);

/* ------------------------------------------------------------ parsers */
typedef struct {
    str_t comm;
    char state;
    int32_t ppid;
    uint64_t ticks; /* utime + stime */
    uint32_t threads;
    uint64_t start;
    uint64_t rss_pages;
} stat_fields_t;
bool procs_parse_stat(const char *text, size_t len, stat_fields_t *out);
bool procs_parse_io(const char *text, size_t len, uint64_t out[2]);
bool procs_parse_status_uid(const char *text, size_t len, uint32_t *uid);
/* NUL-separated command line as one line into buf (returns its length) */
size_t procs_cmdline(const char *raw, size_t len, char *buf, size_t cap);
size_t procs_args2(const uint8_t *raw, size_t len, char *buf, size_t cap);
bool procs_parse_nettop_line(const char *line, size_t len, int32_t *pid, uint64_t *rx, uint64_t *tx);

/* ------------------------------------------------------------ wire format */
typedef struct {
    int sort;
    bool keys[PK_COUNT];
    bool energy_est;
    size_t procs, unreadable;
    double window;
    double interval; /* seconds between the daemon's scans (0: not sent, an older daemon) */
} phdr_t;

typedef struct {
    int32_t pid;
    str_t user, name, args;
    bool has_cpu, has_mem, has_rd, has_wr, has_rx, has_tx, has_watts;
    double cpu, mem, rd, wr, rx, tx, watts;
} prow_t;

/* Parse a P payload: rows point into text. Returns the row count. */
size_t procs_parse(const char *text, size_t len, phdr_t *hdr, prow_t *rows, size_t cap);
void procs_write_row(buf_t *out, const proc_t *p, const char *user, const char *args, size_t args_len);

/* ------------------------------------------------------------ scan period
 * How often to scan while a client wants process data. A scan costs about
 * the same per process (mostly the kernel generating /proc/<pid>/stat), so
 * a host with many processes scans half as often: every 2 s up to about
 * 1,000 processes, every 4 s above. The choice is made from the last scan's
 * count (processes seen, unreadable ones included) with hysteresis so it
 * does not flap: 2 s -> 4 s above PROCS_LARGE_ABOVE, 4 s -> 2 s below
 * PROCS_SMALL_BELOW. Rates are always over the actual time between the two
 * scans, so they stay right at either period. */
#define PROCS_PERIOD_SMALL_NS 2000000000ULL
#define PROCS_PERIOD_LARGE_NS 4000000000ULL
#define PROCS_LARGE_ABOVE 1100
#define PROCS_SMALL_BELOW 900
/* The period after a scan that saw `procs` processes, from the current one. */
uint64_t procs_next_period(uint64_t cur, size_t procs);

/* The mean CPU package power over a scan window, for the Linux energy
 * split: add each sample taken since the last scan, take the mean at the
 * next one, so a 4 s window splits 4 s of power, not the last second's. */
typedef struct {
    double sum;
    uint32_t n;
} power_mean_t;
void power_mean_add(power_mean_t *m, bool has, double w);
/* The mean since the last take (the fallback when nothing was added);
 * clears. Returns false when there is neither. */
bool power_mean_take(power_mean_t *m, bool has_fallback, double fallback, double *out);

/* ------------------------------------------------------------ scanner */
typedef struct pscanner pscanner_t;
pscanner_t *pscanner_new(void);
/* A scanner reading processes under root (Linux; tests use a fake one). */
pscanner_t *pscanner_new_at(const char *root);
void pscanner_free(pscanner_t *s);
/* Forget previous readings (and the kept /proc fds). The period is kept:
 * it follows the host's process count, not the client. */
void pscanner_reset(pscanner_t *s);
void pscanner_keys(const pscanner_t *s, bool out[PK_COUNT]);
void pscanner_keys_text(const pscanner_t *s, char *buf, size_t cap);
/* Read every process; has_cpu_w: the CPU package power for the Linux
 * energy estimate. */
void pscanner_scan(pscanner_t *s, uint64_t now_ns, bool has_cpu_w, double cpu_w);
void pscanner_want_net(pscanner_t *s, uint64_t now_ns);
uint64_t pscanner_last_ns(const pscanner_t *s);
/* The scan period chosen from the last scan's count (procs_next_period). */
uint64_t pscanner_period_ns(const pscanner_t *s);
/* Seconds the last scan's rates were averaged over (0: no rates). */
double pscanner_window(const pscanner_t *s);
/* Time from the last scan to the next one: the short period after a scan
 * without rates (the first after a pause), else the chosen period. */
uint64_t pscanner_period_now(const pscanner_t *s);
/* A scan is due at now (slack: how early a periodic caller may be). */
bool pscanner_due(const pscanner_t *s, uint64_t now_ns, uint64_t slack_ns);
/* Header and the top n rows for key k (args: send command lines). */
void pscanner_write(pscanner_t *s, buf_t *out, int key, size_t n, bool args);
/* test hooks */
size_t pscanner_count(const pscanner_t *s);
const proc_t *pscanner_list(const pscanner_t *s);
size_t pscanner_open_fds(const pscanner_t *s);

#endif
