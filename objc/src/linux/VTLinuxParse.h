// Allocation-free parsers for /proc and /sys text (port of parse.zig / the C
// port's parse.c) plus small pure helpers of the Linux collector. Text is
// (pointer, length), never NUL-terminated; every parser accepts any bytes.
// Plain C on purpose: these run every second over kernel text.
#import "VTCommon.h"

NS_ASSUME_NONNULL_BEGIN

typedef struct {
    const char *p;
    size_t n;
} VTText;

static inline VTText vt_text(const char *p, size_t n) { return (VTText){p, n}; }
BOOL vt_text_eq(VTText t, const char *s);
BOOL vt_text_starts(VTText t, const char *prefix);

// Whole token must be a decimal number (optional '+'); NO on overflow.
BOOL vt_parse_u64(const char *s, size_t n, uint64_t *out);
// Trims " \n\t" first; optional sign.
BOOL vt_parse_i64(const char *s, size_t n, int64_t *out);
// strtod over the whole token (no leading space, at most 63 bytes).
BOOL vt_parse_f64(const char *s, size_t n, double *out);
// Round to `digits` significant figures (0 for v <= 0 or NaN).
double vt_sig(double v, int digits);

// Lines split on '\n' (a trailing newline yields a final empty line, as Zig).
typedef struct {
    const char *p, *end;
    BOOL done;
} VTLines;
static inline VTLines vt_lines(const char *p, size_t n) { return (VTLines){p, p + n, NO}; }
BOOL vt_lines_next(VTLines *l, VTText *line);

// Tokens separated by runs of ' ' or '\t'.
typedef struct {
    const char *p, *end;
} VTFields;
static inline VTFields vt_fields(const char *p, size_t n) { return (VTFields){p, p + n}; }
BOOL vt_fields_next(VTFields *f, VTText *tok);

// ------------------------------------------------------------ /proc/stat

typedef uint64_t VTCpuTicks[8]; // user nice system idle iowait irq softirq steal

typedef struct {
    VTCpuTicks total;
    size_t ncores;
    uint64_t procsRunning, procsBlocked, forks;
} VTProcStat;

// Per-core ticks go into cores[0..cap).
void vt_parse_stat(const char *text, size_t n, VTCpuTicks *_Nullable cores, size_t cap, VTProcStat *st);

typedef struct {
    double busy, usr, sys, iow, nice, steal;
} VTCpuSplit;
BOOL vt_cpu_split(const uint64_t *prev, const uint64_t *cur, VTCpuSplit *out);

// ------------------------------------------------------------ memory

typedef struct {
    uint64_t total, free, available, buffers, cached, sreclaimable, swapTotal, swapFree, sunreclaim, kernelStack,
        pageTables, percpu;
} VTMemInfo; // kB
void vt_parse_meminfo(const char *text, size_t n, VTMemInfo *m);
uint64_t vt_meminfo_wired(const VTMemInfo *m);

typedef struct {
    uint64_t pswpin, pswpout, pgmajfault;
} VTVmStat;
void vt_parse_vmstat(const char *text, size_t n, VTVmStat *v);

typedef struct {
    BOOL hasSome, hasFull, hasAvg10;
    uint64_t someUs, fullUs;
    double someAvg10;
} VTPressure;
void vt_parse_pressure(const char *text, size_t n, VTPressure *p);

// ------------------------------------------------------------ diskstats / net

typedef struct {
    VTText name;
    uint64_t rdSectors, wrSectors, ioMs;
} VTDiskLine;
BOOL vt_diskstats_next(VTLines *it, VTDiskLine *d);

typedef struct {
    VTText name;
    uint64_t rx, tx;
} VTNetLine;
BOOL vt_netdev_next(VTLines *it, VTNetLine *d);

// ------------------------------------------------------------ misc

typedef struct {
    uint64_t size, hits, misses;
} VTArc;
void vt_parse_arcstats(const char *text, size_t n, VTArc *a);
BOOL vt_parse_mm_stat(const char *text, size_t n, uint64_t out[_Nonnull 3]);
BOOL vt_parse_load(const char *text, size_t n, double out[_Nonnull 3]);
BOOL vt_parse_btime(const char *text, size_t n, int64_t *out);
BOOL vt_parse_cpuinfo_mhz(const char *text, size_t n, double *out);
BOOL vt_core_label(const char *label, size_t n, uint32_t *out); // "Core 7" -> 7

typedef struct {
    BOOL hasSocket, hasGfx;
    double socket, cpu, soc, gfx; // watts
} VTApuSplit;
BOOL vt_parse_gpu_metrics_v2(const uint8_t *b, size_t n, VTApuSplit *out);

typedef struct {
    uint64_t usageUs, userUs, systemUs;
} VTCgCpuStat;
void vt_parse_cpu_stat(const char *text, size_t n, VTCgCpuStat *c);
void vt_parse_io_stat(const char *text, size_t n, uint64_t out[_Nonnull 2]); // rbytes, wbytes
BOOL vt_cgroup_v2_path(const char *text, size_t n, VTText *out);

// Increase of a counter that wraps at `max` (RAPL energy_uj); 0 when the
// range is unknown or the previous value lies above it (Zig main wrapDelta).
uint64_t vt_wrap_delta(uint64_t cur, uint64_t prev, uint64_t max);
// Length of the longest prefix of s[0..n) of at most max bytes that does not
// end inside a UTF-8 sequence (Zig main sys.utf8Prefix).
size_t vt_utf8_prefix(const char *s, size_t n, size_t max);

// ------------------------------------------------------------ collector helpers

// 0 claude, 1 codex, 2 node, -1 other (from /proc/PID/comm, trimmed).
int vt_agent_kind(const char *comm, size_t n);
// "AMD Ryzen 5 5600X 6-Core Processor" -> "Ryzen 5 5600X 6-Core": the first
// four words after removing vendor noise, at most 48 bytes (cut on a UTF-8
// character boundary, unlike Zig).
NSString *VTCleanCpuName(const char *raw, size_t n);

NS_ASSUME_NONNULL_END
