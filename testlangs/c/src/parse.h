/* Allocation-free parsers for /proc and /sys text (port of parse.zig) plus the
 * small pure helpers of the Linux collector and fs.c, so they are unit-tested
 * on every platform. Text arguments are (pointer, length), not NUL-terminated. */
#ifndef VITALS_PARSE_H
#define VITALS_PARSE_H

#include "util.h"

/* Whole token must be a decimal number (optional '+'); false on overflow. */
bool parse_u64(const char *s, size_t n, uint64_t *out);
/* Trims " \n\t" first; optional sign. */
bool parse_i64(const char *s, size_t n, int64_t *out);
/* strtod over the whole token. */
bool parse_f64(const char *s, size_t n, double *out);

/* Round to `digits` significant figures (0 for v <= 0 or NaN). */
double sig(double v, int digits);

/* Line and field iteration over a (p, n) buffer. */
typedef struct {
    const char *p, *end;
    bool done;
} lines_t;
static inline lines_t lines_init(const char *p, size_t n) {
    lines_t l = {p, p + n, false};
    return l;
}
/* Splits on '\n' (a trailing newline yields a final empty line, as Zig). */
bool lines_next(lines_t *l, str_t *line);

typedef struct {
    const char *p, *end;
} fields_t;
static inline fields_t fields_init(const char *p, size_t n) {
    fields_t f = {p, p + n};
    return f;
}
/* Tokens separated by any run of ' ' or '\t'. */
bool fields_next(fields_t *f, str_t *tok);

/* ---------------------------------------------------------------- /proc/stat */

typedef uint64_t cpu_ticks_t[8]; /* user nice system idle iowait irq softirq steal */

typedef struct {
    cpu_ticks_t total;
    size_t ncores;
    uint64_t procs_running, procs_blocked, forks;
} proc_stat_t;

/* Per-core ticks go into cores[0..cap). */
void parse_stat(const char *text, size_t n, cpu_ticks_t *cores, size_t cap, proc_stat_t *st);

typedef struct {
    double busy, usr, sys, iow, nice, steal;
} cpu_split_t;
bool cpu_split(const uint64_t *prev, const uint64_t *cur, cpu_split_t *out);

/* ---------------------------------------------------------------- meminfo */

typedef struct {
    uint64_t total, free, available, buffers, cached, sreclaimable, swap_total, swap_free, sunreclaim, kernel_stack,
        page_tables, percpu;
} meminfo_t;
void parse_meminfo(const char *text, size_t n, meminfo_t *m); /* kB */
uint64_t meminfo_wired(const meminfo_t *m);

typedef struct {
    uint64_t pswpin, pswpout, pgmajfault;
} vmstat_t;
void parse_vmstat(const char *text, size_t n, vmstat_t *v);

typedef struct {
    bool has_some, has_full, has_avg10;
    uint64_t some_us, full_us;
    double some_avg10;
} pressure_t;
void parse_pressure(const char *text, size_t n, pressure_t *p);

/* ---------------------------------------------------------------- diskstats / net */

typedef struct {
    str_t name;
    uint64_t rd_sectors, wr_sectors, io_ms;
} disk_line_t;
bool diskstats_next(lines_t *it, disk_line_t *d);

typedef struct {
    str_t name;
    uint64_t rx, tx;
} net_line_t;
bool netdev_next(lines_t *it, net_line_t *d);

/* ---------------------------------------------------------------- misc */

typedef struct {
    uint64_t size, hits, misses;
} arc_t;
void parse_arcstats(const char *text, size_t n, arc_t *a);
bool parse_mm_stat(const char *text, size_t n, uint64_t out[3]);
bool parse_load(const char *text, size_t n, double out[3]);
bool parse_btime(const char *text, size_t n, int64_t *out);
bool parse_cpuinfo_mhz(const char *text, size_t n, double *out);
bool core_label(const char *label, uint32_t *out); /* "Core 7" -> 7 */

typedef struct {
    bool has_socket, has_gfx;
    double socket, cpu, soc, gfx; /* watts */
} apu_split_t;
bool parse_gpu_metrics_v2(const uint8_t *b, size_t n, apu_split_t *out);

typedef struct {
    uint64_t usage_us, user_us, system_us;
} cg_cpu_stat_t;
void parse_cpu_stat(const char *text, size_t n, cg_cpu_stat_t *c);
void parse_io_stat(const char *text, size_t n, uint64_t out[2]); /* rbytes, wbytes */
bool cgroup_v2_path(const char *text, size_t n, str_t *out);

/* ---------------------------------------------------------------- collector helpers */

/* 0 claude, 1 codex, 2 node, -1 other (from /proc/PID/comm). */
int agent_kind(const char *comm);
/* "AMD Ryzen 5 5600X 6-Core Processor" -> "Ryzen 5 5600X 6-Core" (out >= 1 byte). */
void clean_cpu_name(const char *raw, char *out, size_t cap);

/* ---------------------------------------------------------------- fs helpers */

/* "/" -> "root", else the last `parts` path components joined with '-'
 * (at most 80 bytes), sanitised. */
void fs_label_for(const char *mount, size_t parts, char *out, size_t cap);
/* [A-Za-z0-9_-] kept, others -> '_'; empty -> "fs". */
void fs_sanitize(const char *s, char *out, size_t cap);
/* Undo the octal escapes of /proc/self/mounts (\040 etc.). */
/* false (out cut) when the path does not fit in cap - 1 bytes */
bool unescape_mount(const char *s, size_t n, char *out, size_t cap);

#endif
