/* Per-job tracking for agent-coord leases (port of jobs.zig).
 *
 * Linux (cgroup v2), every 2 s: discover agent-coord job cgroups under the
 * user manager (agent-coord-<lease>-<pid>.scope and the leases'
 * run_unit/unit services), map them to lease id, label and requester from
 * agent-coord's state.json (read-only), and sample cpu.stat,
 * memory.current/peak, io.stat, pressure and NVML per-process VRAM/SM.
 *
 * macOS (no cgroups), every 2 s: read state.json when it changed, take one
 * process table snapshot (sysctl KERN_PROC_ALL) and walk each lease's process
 * tree from its pid (jobs_tree.c), summing proc_pid_rusage: CPU time (own
 * plus reaped children), phys_footprint, disk bytes and ri_energy_nj.
 * Pressure and GPU fields are unavailable there (null in the JSON).
 *
 * Series go to jobs/<day>.vjs in 5-minute blocks; a summary line goes to
 * jobs/<YYYY-MM>.jsonl when the job ends. See docs/FORMAT.md ("Job files"). */
#if defined(__linux__) || defined(__APPLE__)
#include <errno.h>
#include <fcntl.h>
#include <math.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>

#ifdef __linux__
#include "collect_linux.h"
#else
/* mach's host_t would clash with config.h's */
#define host_t vt_mach_host_t
#include <libproc.h>
#include <mach/mach_time.h>
#include <sys/resource.h>
#include <sys/sysctl.h>
#undef host_t
#include "nvml.h"
#endif
#include "jobs.h"
#include "json.h"
#include "parse.h"

#define INTERVAL JOBS_INTERVAL
#define SLOTS JOBS_BLOCK_SLOTS
#define GPU_EVERY 10
#define MAX_JOBS 64
#define NS JOBS_NSERIES
#define NSPARK 60

#define series_names jobs_series_names
#define series_scales jobs_series_scales
enum { S_CPU, S_CPU_SYS, S_MEM, S_IO_R, S_IO_W, S_PSI_CPU, S_PSI_MEM, S_PSI_IO, S_VRAM, S_SM, S_W };

typedef struct {
    char *id, *agent, *label, *repo, *run_unit, *unit, *locks;
    double cores, mem, granted;
    int64_t pid; /* macOS: root of the job's process tree (0: none) */
    bool gpu_lock;
} lease_t;

typedef struct {
    lease_t lease;
    char *unit;
    int fds[8]; /* cpu.stat memory.current memory.peak io.stat cpu/mem/io.pressure cgroup.procs */
    int64_t start, seen_start, last_seen;
    bool has_prev_cpu, has_prev_io, has_prev_psi[3];
    cg_cpu_stat_t prev_cpu;
    uint64_t prev_io[2], prev_psi[3];
    uint64_t prev_ns;
    /* last absolute readings (kept after the cgroup disappears) */
    cg_cpu_stat_t cpu;
    uint64_t io[2], psi_us[3];
    bool has_cpu_base, has_io_base, has_psi_base[3];
    cg_cpu_stat_t cpu_base;
    uint64_t io_base[2], psi_base[3];
    uint64_t mem_peak;
    double mem_sum;
    uint64_t mem_n;
    double cores_max;
    uint32_t hist[256]; /* cores in 0.25 steps */
    uint64_t vram_peak;
    double sm_sum;
    uint64_t sm_n;
    double gpu_active_s, e_cpu_j, e_gpu_j;
    /* GPU readings of the current tick */
    uint64_t vram_now;
    double sm_now;
    bool sm_seen;
    double cpu_delta_us;
    /* current block */
    int64_t block_start;
    int32_t block[NS][SLOTS];
    bool block_used;
    int64_t last[NS]; /* last values for the live view */
    float spark[NSPARK]; /* cores, last 2 minutes */
    size_t spark_head;
    bool alive;
    /* macOS: the lease's process tree */
    proc_tree_t *tree;
    int32_t tree_root;
    uint64_t tree_start;   /* the root's start time (µs), 0 until seen */
    uint64_t life_base[2]; /* tree CPU (ns) from before the grant */
    bool has_prev_e;
    uint64_t prev_e; /* energy counter (nJ) at the previous tick (measured) */
} job_t;

struct tracker {
    config_t *cfg;
    job_t **jobs;
    size_t njobs, cap;
    lease_t *leases;
    size_t nleases;
    int64_t state_mtime_ns;
    bool has_state_mtime;
    uint64_t state_checked_ns;
    /* accumulated machine energy since the last job tick */
    double acc_busy_us, acc_pkg_j;
    bool acc_pkg_known;
    double acc_gpu_j[NVML_MAX_DEVS];
    int64_t last_gpu_query, last_persist, last_retention;
    char *jobs_dir;
    scratch_t scratch;
#ifdef __linux__
    nvml_proc_t procs_buf[256];
    nvml_putil_t putil_buf[256];
#else
    /* macOS process table snapshot (sorted by ppid) and rusage reader */
    unsigned char *raw;
    size_t raw_cap;
    proc_entry_t *procs;
    size_t nprocs, procs_cap;
    uint64_t tb_num, tb_den;
    bool v6_ok;
#endif
};

/* Per-phase thread CPU time for `vitals bench-jobs`. */
static uint64_t prof_ns[8];
static const char *prof_names[8] = {"leases", "discover", "cgroups", "nvml", "files", "other", "nv.procs", "nv.util"};

static uint64_t cpu_ns(void) {
    struct timespec ts;
    clock_gettime(CLOCK_THREAD_CPUTIME_ID, &ts);
    return (uint64_t)ts.tv_sec * 1000000000ULL + (uint64_t)ts.tv_nsec;
}
static void mark(int slot, uint64_t *t) {
    uint64_t n = cpu_ns();
    prof_ns[slot] += n - *t;
    *t = n;
}

static uint64_t subs(uint64_t a, uint64_t b) { return a > b ? a - b : 0; }

/* jobs.Str: lease text is kept to 255 bytes (NAME_MAX), cut on a UTF-8
 * boundary so the JSON stays valid */
static char *str_cut(const char *v) {
    size_t n = utf8_prefix(v, strlen(v), 255);
    char *r = xmalloc(n + 1);
    memcpy(r, v, n);
    r[n] = 0;
    return r;
}

static void lease_free(lease_t *l) {
    free(l->id);
    free(l->agent);
    free(l->label);
    free(l->repo);
    free(l->run_unit);
    free(l->unit);
    free(l->locks);
    memset(l, 0, sizeof *l);
}

static void lease_copy(lease_t *dst, const lease_t *src) {
    *dst = *src;
    dst->id = xstrdup(src->id ? src->id : "");
    dst->agent = xstrdup(src->agent ? src->agent : "");
    dst->label = xstrdup(src->label ? src->label : "");
    dst->repo = xstrdup(src->repo ? src->repo : "");
    dst->run_unit = xstrdup(src->run_unit ? src->run_unit : "");
    dst->unit = xstrdup(src->unit ? src->unit : "");
    dst->locks = xstrdup(src->locks ? src->locks : "");
}

static void clear_block(job_t *j, int64_t start) {
    j->block_start = start;
    for (int s = 0; s < NS; s++)
        for (int i = 0; i < SLOTS; i++) j->block[s][i] = INT32_MIN;
    j->block_used = false;
}

/* ------------------------------------------------------------ agent-coord state */

static int64_t mtime_ns(const char *path, bool *ok) {
    struct stat st;
    *ok = stat(path, &st) == 0;
    if (!*ok) return 0;
#ifdef __APPLE__
    return (int64_t)st.st_mtimespec.tv_sec * 1000000000LL + st.st_mtimespec.tv_nsec;
#else
    return (int64_t)st.st_mtim.tv_sec * 1000000000LL + st.st_mtim.tv_nsec;
#endif
}

/* Re-read the leases from state.json if it changed (rate-limited). */
static void refresh_leases(tracker_t *t, bool force) {
    uint64_t now = mono_ns();
    if (!force && now - t->state_checked_ns < 60ULL * 1000000000ULL) return;
    t->state_checked_ns = now;
    char *path = xasprintf("%s/state.json", t->cfg->agent_coord_dir);
    bool ok;
    int64_t mt = mtime_ns(path, &ok);
    if (!ok || (t->has_state_mtime && mt == t->state_mtime_ns)) {
        free(path);
        return;
    }
    buf_t data = {0};
    int rc = read_file(path, (size_t)64 << 20, &data);
    free(path);
    str_t sl;
    jval_t v;
    if (rc || !jobs_leases_slice((const char *)data.p, data.len, &sl) || json_parse(sl.p, sl.n, &v)) {
        buf_free(&data);
        return;
    }
    buf_free(&data);
    if (v.type != J_ARR) {
        json_free(&v);
        return;
    }
    for (size_t i = 0; i < t->nleases; i++) lease_free(&t->leases[i]);
    free(t->leases);
    t->leases = xcalloc(v.n ? v.n : 1, sizeof *t->leases);
    t->nleases = 0;
    for (size_t i = 0; i < v.n; i++) {
        const jval_t *o = &v.items[i];
        if (o->type != J_OBJ) continue;
        lease_t l = {0};
        l.id = str_cut(json_str(json_get(o, "id")));
        l.agent = str_cut(json_str(json_get(o, "agent")));
        l.label = str_cut(json_str(json_get(o, "label")));
        l.repo = str_cut(json_str(json_get(o, "repo")));
        l.run_unit = str_cut(json_str(json_get(o, "run_unit")));
        l.unit = str_cut(json_str(json_get(o, "unit")));
        l.cores = json_num(json_get(o, "cores"));
        l.mem = json_num(json_get(o, "mem"));
        l.granted = json_num(json_get(o, "granted"));
        double pid = json_num(json_get(o, "pid"));
        l.pid = pid >= 1 && pid <= INT32_MAX ? (int64_t)pid : 0;
        buf_t lb = {0};
        const jval_t *lk = json_get(o, "locks");
        if (lk && lk->type == J_ARR) {
            for (size_t k = 0; k < lk->n; k++) {
                if (lk->items[k].type != J_STR) continue;
                if (!strcmp(lk->items[k].str, "gpu")) l.gpu_lock = true;
                if (lb.len) buf_byte(&lb, ',');
                buf_cstr(&lb, lk->items[k].str);
            }
        }
        buf_byte(&lb, 0);
        l.locks = str_cut((const char *)lb.p);
        buf_free(&lb);
        if (l.id[0]) t->leases[t->nleases++] = l;
        else lease_free(&l);
    }
    json_free(&v);
    t->state_mtime_ns = mt;
    t->has_state_mtime = true;
}

static void restore(tracker_t *t, job_t *j);

static void close_job(job_t *j) {
    for (int i = 0; i < 8; i++)
        if (j->fds[i] >= 0) {
            close(j->fds[i]);
            j->fds[i] = -1;
        }
}

#ifdef __linux__
static const lease_t *find_lease(tracker_t *t, const char *id) {
    for (size_t i = 0; i < t->nleases; i++)
        if (!strcmp(t->leases[i].id, id)) return &t->leases[i];
    return NULL;
}

static const lease_t *find_lease_by_unit(tracker_t *t, const char *unit) {
    for (size_t i = 0; i < t->nleases; i++) {
        const lease_t *l = &t->leases[i];
        if ((l->run_unit[0] && !strcmp(l->run_unit, unit)) || (l->unit[0] && !strcmp(l->unit, unit))) return l;
    }
    return NULL;
}

/* ------------------------------------------------------------ discovery */

static job_t *find_job(tracker_t *t, const char *unit) {
    for (size_t i = 0; i < t->njobs; i++)
        if (!strcmp(t->jobs[i]->unit, unit)) return t->jobs[i];
    return NULL;
}

static void open_fds(job_t *j, const char *cdir) {
    static const char *files[8] = {"cpu.stat",     "memory.current",  "memory.peak", "io.stat",
                                   "cpu.pressure", "memory.pressure", "io.pressure", "cgroup.procs"};
    for (int i = 0; i < 8; i++) {
        char p[2048];
        snprintf(p, sizeof p, "%s/%s", cdir, files[i]);
        j->fds[i] = open(p, O_RDONLY | O_CLOEXEC);
    }
}

static void add_job(tracker_t *t, const lease_t *lease, const char *unit, const char *cdir, int64_t now) {
    /* a restarted managed unit keeps its lease: reuse the finished entry */
    for (size_t i = 0; i < t->njobs; i++) {
        job_t *j = t->jobs[i];
        if (lease->id[0] && !strcmp(j->lease.id, lease->id)) {
            close_job(j);
            free(j->unit);
            j->unit = xstrdup(unit);
            j->alive = true;
            j->has_prev_cpu = j->has_prev_io = false;
            j->has_cpu_base = j->has_io_base = false;
            for (int k = 0; k < 3; k++) j->has_prev_psi[k] = j->has_psi_base[k] = false;
            open_fds(j, cdir);
            return;
        }
    }
    job_t *j = xcalloc(1, sizeof *j);
    lease_copy(&j->lease, lease);
    /* granted comes from another program's file: only a sane time is used */
    double g = lease->granted;
    j->start = (g > 0 && g < 4e18 && SANE_TIME((int64_t)g)) ? (int64_t)g : now;
    j->seen_start = now;
    j->last_seen = now;
    j->unit = xstrdup(unit);
    for (int i = 0; i < 8; i++) j->fds[i] = -1;
    for (int s = 0; s < NS; s++) j->last[s] = MISSING;
    for (int i = 0; i < NSPARK; i++) j->spark[i] = NAN;
    j->alive = true;
    clear_block(j, now - mod_floor(now, INTERVAL));
    open_fds(j, cdir);
    if (t->njobs == t->cap) {
        t->cap = t->cap ? t->cap * 2 : 8;
        t->jobs = xrealloc(t->jobs, t->cap * sizeof *t->jobs);
    }
    t->jobs[t->njobs++] = j;
    restore(t, j);
}

static void discover(tracker_t *t, int64_t now) {
    strv_t slices = {0};
    if (list_dir(t->cfg->cgroup_root, &slices)) return;
    for (size_t si = 0; si < slices.n; si++) {
        const char *slice = slices.v[si];
        if (!ends_with(slice, ".slice")) continue;
        char *sdir = xasprintf("%s/%s", t->cfg->cgroup_root, slice);
        strv_t units = {0};
        if (list_dir(sdir, &units)) {
            free(sdir);
            continue;
        }
        for (size_t ui = 0; ui < units.n; ui++) {
            const char *unit = units.v[ui];
            bool is_scope = starts_with(unit, "agent-coord-L") && ends_with(unit, ".scope");
            bool is_service = ends_with(unit, ".service") && strcmp(unit, "agent-coord.service") != 0;
            if (!is_scope && !is_service) continue;
            job_t *j = find_job(t, unit);
            if (j) {
                j->last_seen = now;
                continue;
            }
            lease_t fallback = {0};
            const lease_t *lease = NULL;
            char id[512];
            if (is_scope) {
                const char *rest = unit + strlen("agent-coord-");
                const char *dash = strchr(rest, '-');
                size_t idl = dash ? (size_t)(dash - rest) : strlen(rest);
                snprintf(id, sizeof id, "%.*s", (int)idl, rest);
                lease = find_lease(t, id);
                if (!lease) {
                    refresh_leases(t, true);
                    lease = find_lease(t, id);
                }
                if (!lease) {
                    fallback.id = id;
                    lease = &fallback;
                }
            } else {
                lease = find_lease_by_unit(t, unit);
                if (!lease) continue;
            }
            if (t->njobs >= MAX_JOBS) {
                strv_free(&units);
                free(sdir);
                strv_free(&slices);
                return;
            }
            char *cdir = xasprintf("%s/%s", sdir, unit);
            add_job(t, lease, unit, cdir, now);
            free(cdir);
        }
        strv_free(&units);
        free(sdir);
    }
    strv_free(&slices);
}

/* ------------------------------------------------------------ files */
#endif

static int append_file(const char *path, const void *data, size_t n) {
    int fd = open(path, O_WRONLY | O_CREAT | O_APPEND | O_CLOEXEC, 0600);
    if (fd < 0) return -1;
    int rc = write_all(fd, data, n);
    fsync_full(fd);
    close(fd);
    return rc;
}

/* Append the job's current block to jobs/<day>.vjs (framed, CRC-checked). */
static void flush_block(tracker_t *t, job_t *j) {
    if (!j->block_used) return;
    buf_t p = {0}, frame = {0};
    jobs_encode_block(&p, &t->scratch, j->lease.id, j->unit, j->block_start, j->block);
    buf_u32(&frame, (uint32_t)p.len);
    buf_u32(&frame, crc32(p.p, p.len));
    buf_bytes(&frame, p.p, p.len);
    char path[1100];
    snprintf(path, sizeof path, "%s/%lld.vjs", t->jobs_dir, (long long)(j->block_start - mod_floor(j->block_start, 86400)));
    if (append_file(path, frame.p, frame.len) == 0) j->block_used = false;
    buf_free(&p);
    buf_free(&frame);
}

static void record(tracker_t *t, job_t *j, int64_t now, int s, int64_t v) {
    if (now >= j->block_start + (int64_t)SLOTS * INTERVAL) {
        flush_block(t, j);
        clear_block(j, now - mod_floor(now, INTERVAL));
    }
    if (now < j->block_start) return;
    int64_t slot = (now - j->block_start) / INTERVAL;
    if (slot >= SLOTS) return;
    j->block[s][slot] = clamp32(v);
    j->block_used = true;
    j->last[s] = v;
}

/* ------------------------------------------------------------ JSON */

static void jstr(buf_t *b, const char *s) { json_escape(b, s, strlen(s)); }

static void kv_i(buf_t *b, const char *key, int64_t v) { buf_printf(b, ",\"%s\":%lld", key, (long long)v); }
static void kv_u(buf_t *b, const char *key, uint64_t v) { buf_printf(b, ",\"%s\":%llu", key, (unsigned long long)v); }
static void kv_f(buf_t *b, const char *key, int prec, double v) {
    char tmp[128];
    buf_printf(b, ",\"%s\":%s", key, zfmt(tmp, sizeof tmp, v, prec));
}

static double cores_p95(const job_t *j) {
    uint64_t n = 0, acc = 0;
    for (int i = 0; i < 256; i++) n += j->hist[i];
    if (n == 0) return 0;
    uint64_t target = (n * 95 + 99) / 100;
    for (int i = 0; i < 256; i++) {
        acc += j->hist[i];
        if (acc >= target) return (double)i / 4;
    }
    return j->cores_max;
}

static void common_json(buf_t *b, const job_t *j, int64_t now) {
    buf_cstr(b, "{\"v\":1,\"lease\":");
    jstr(b, j->lease.id);
    buf_cstr(b, ",\"unit\":");
    jstr(b, j->unit);
    buf_cstr(b, ",\"label\":");
    jstr(b, j->lease.label);
    buf_cstr(b, ",\"as\":");
    jstr(b, j->lease.agent);
    buf_cstr(b, ",\"repo\":");
    jstr(b, j->lease.repo);
    buf_cstr(b, ",\"locks\":");
    jstr(b, j->lease.locks);
    kv_i(b, "start", j->start);
    kv_i(b, "wall", now - j->start);
    kv_f(b, "res_cores", 2, j->lease.cores);
    kv_f(b, "res_mem", 0, j->lease.mem);
    const cg_cpu_stat_t *base = j->has_cpu_base ? &j->cpu_base : &j->cpu;
    double user_s = (double)subs(j->cpu.user_us, base->user_us) / 1e6;
    double sys_s = (double)subs(j->cpu.system_us, base->system_us) / 1e6;
    /* CPU time since the cgroup was created when we saw it from the start */
    double total_user = (double)j->cpu.user_us / 1e6, total_sys = (double)j->cpu.system_us / 1e6;
    kv_f(b, "cpu_user_s", 1, total_user);
    kv_f(b, "cpu_sys_s", 1, total_sys);
    kv_f(b, "cpu_seen_s", 1, user_s + sys_s);
    double wall = (double)(now - j->start > 1 ? now - j->start : 1);
    /* without a grant time the cgroup may predate what we saw: use observed CPU only */
    double seen = (double)(now - j->seen_start > 1 ? now - j->seen_start : 1);
    double avg = j->lease.granted > 0 ? (total_user + total_sys) / wall : (user_s + sys_s) / seen;
    kv_f(b, "cores_avg", 2, avg);
    kv_f(b, "cores_p95", 2, cores_p95(j));
    kv_f(b, "cores_max", 2, j->cores_max);
    kv_u(b, "mem_peak", j->mem_peak);
    kv_f(b, "mem_avg", 0, j->mem_n > 0 ? j->mem_sum / (double)j->mem_n : 0);
    kv_u(b, "io_r", j->io[0]);
    kv_u(b, "io_w", j->io[1]);
    if (j->tree) {
        /* macOS process trees: no pressure, no per-process GPU */
        buf_cstr(b, ",\"psi_cpu_s\":null,\"psi_mem_s\":null,\"psi_io_s\":null,\"vram_peak\":null,\"sm_avg\":null,"
                    "\"gpu_active_s\":null");
    } else {
        kv_f(b, "psi_cpu_s", 1, (double)j->psi_us[0] / 1e6);
        kv_f(b, "psi_mem_s", 1, (double)j->psi_us[1] / 1e6);
        kv_f(b, "psi_io_s", 1, (double)j->psi_us[2] / 1e6);
        kv_u(b, "vram_peak", j->vram_peak);
        kv_f(b, "sm_avg", 1, j->sm_n > 0 ? j->sm_sum / (double)j->sm_n : 0);
        kv_f(b, "gpu_active_s", 0, j->gpu_active_s);
    }
    kv_f(b, "e_cpu_wh", 3, j->e_cpu_j / 3600);
    kv_f(b, "e_gpu_wh", 3, j->e_gpu_j / 3600);
    kv_f(b, "e_wh", 3, (j->e_cpu_j + j->e_gpu_j) / 3600);
}

/* Zig formats the f32 spark values from their shortest f32 digits. */
static void f32_fmt(char *out, size_t cap, float x, int prec) {
    char s[48];
    for (int p = 1; p <= 9; p++) {
        snprintf(s, sizeof s, "%.*g", p, (double)x);
        if (strtof(s, NULL) == x) break;
    }
    zfmt(out, cap, strtod(s, NULL), prec);
}

static void live_json(buf_t *b, const job_t *j, int64_t now) {
    common_json(b, j, now);
    buf_cstr(b, ",\"now\":{");
    bool first = true;
    for (int s = 0; s < NS; s++) {
        if (j->last[s] == MISSING) continue;
        if (!first) buf_byte(b, ',');
        first = false;
        char tmp[64];
        jstr(b, series_names[s]);
        buf_printf(b, ":%s", zfmt(tmp, sizeof tmp, (double)j->last[s] / (double)series_scales[s], -1));
    }
    buf_cstr(b, "},\"spark\":[");
    for (int i = 0; i < NSPARK; i++) {
        if (i > 0) buf_byte(b, ',');
        float x = j->spark[(j->spark_head + (size_t)i) % NSPARK];
        char tmp[64];
        if (isnan(x)) {
            buf_cstr(b, "null");
        } else {
            f32_fmt(tmp, sizeof tmp, x, 2);
            buf_cstr(b, tmp);
        }
    }
    buf_cstr(b, "]}");
}

static void finish(tracker_t *t, job_t *j, int64_t now) {
    flush_block(t, j);
    close_job(j);
    buf_t b = {0};
    common_json(&b, j, now);
    kv_i(&b, "end", now);
    buf_cstr(&b, "}\n");
    char month[8], path[1100];
    month_name(now, month);
    snprintf(path, sizeof path, "%s/%s.jsonl", t->jobs_dir, month);
    append_file(path, b.p, b.len);
    buf_free(&b);
}

/* Persist live accumulators so a daemon restart keeps job energy and peaks. */
static void persist(tracker_t *t) {
    buf_t b = {0};
    for (size_t i = 0; i < t->njobs; i++) {
        const job_t *j = t->jobs[i];
        if (!j->alive) continue;
        char a[64], c2[64], d[64], e[64], g[64];
        buf_printf(&b, "%s %lld %s %s %s %llu %llu %s %llu %s\n", j->unit, (long long)j->start,
                   zfmt(a, sizeof a, j->e_cpu_j, 3), zfmt(c2, sizeof c2, j->e_gpu_j, 3),
                   zfmt(d, sizeof d, j->cores_max, 3), (unsigned long long)j->mem_peak,
                   (unsigned long long)j->vram_peak, zfmt(e, sizeof e, j->sm_sum, 1), (unsigned long long)j->sm_n,
                   zfmt(g, sizeof g, j->gpu_active_s, 1));
    }
    write_atomic(t->jobs_dir, "live.state", b.p ? (const void *)b.p : "", b.len);
    buf_free(&b);
}

static double tok_f(fields_t *f, double dflt) {
    str_t s;
    double v;
    if (!fields_next(f, &s)) return dflt;
    return parse_f64(s.p, s.n, &v) ? v : dflt;
}

static uint64_t tok_u(fields_t *f) {
    str_t s;
    uint64_t v;
    return fields_next(f, &s) && parse_u64(s.p, s.n, &v) ? v : 0;
}

static void restore(tracker_t *t, job_t *j) {
    char path[1100];
    snprintf(path, sizeof path, "%s/live.state", t->jobs_dir);
    buf_t data = {0};
    if (read_file(path, (size_t)1 << 20, &data)) {
        buf_free(&data);
        return;
    }
    lines_t it = lines_init((const char *)data.p, data.len);
    str_t line;
    while (lines_next(&it, &line)) {
        /* Zig tokenizes on ' ' only */
        fields_t f = fields_init(line.p, line.n);
        str_t unit, st;
        if (!fields_next(&f, &unit) || !str_eqc(unit, j->unit)) continue;
        int64_t start;
        if (fields_next(&f, &st) && parse_i64(st.p, st.n, &start) && SANE_TIME(start)) j->start = start;
        j->e_cpu_j = tok_f(&f, 0);
        j->e_gpu_j = tok_f(&f, 0);
        j->cores_max = tok_f(&f, 0);
        j->mem_peak = tok_u(&f);
        j->vram_peak = tok_u(&f);
        j->sm_sum = tok_f(&f, 0);
        j->sm_n = tok_u(&f);
        j->gpu_active_s = tok_f(&f, 0);
        break;
    }
    buf_free(&data);
}

static void retention(tracker_t *t, int64_t now) {
    strv_t names = {0};
    if (list_dir(t->jobs_dir, &names)) return;
    int64_t cutoff = now - t->cfg->jobs_retention;
    for (size_t i = 0; i < names.n; i++) {
        const char *name = names.v[i];
        size_t n = strlen(name);
        bool old = false;
        int64_t s;
        if (ends_with(name, ".vjs")) {
            if (!parse_i64(name, n - 4, &s) || !SANE_TIME(s)) continue;
            old = s + 86400 < cutoff;
        } else if (ends_with(name, ".jsonl") && n == 13) {
            /* YYYY-MM.jsonl: drop when the whole month is past the cutoff */
            int64_t y, m;
            if (!parse_i64(name, 4, &y) || !parse_i64(name + 5, 2, &m)) continue;
            old = jobs_month_start(m == 12 ? y + 1 : y, m == 12 ? 1 : m + 1) < cutoff;
        }
        if (old && n < 64) {
            char p[1100];
            snprintf(p, sizeof p, "%s/%s", t->jobs_dir, name);
            unlink(p);
        }
    }
    strv_free(&names);
}

/* ------------------------------------------------------------ sampling */

static int64_t round_i(double v) { return f2i(v); }

/* Cumulative CPU of a job: the cpu and cpu.sys series, peaks, sparkline. */
static void record_cpu(tracker_t *t, job_t *j, int64_t now, double dt, cg_cpu_stat_t cs) {
    if (!j->has_cpu_base) {
        j->cpu_base = cs;
        j->has_cpu_base = true;
    }
    if (j->has_prev_cpu && dt > 0) {
        double d = (double)subs(cs.usage_us, j->prev_cpu.usage_us);
        j->cpu_delta_us = d;
        double cores = d / 1e6 / dt;
        record(t, j, now, S_CPU, round_i(cores * 100));
        record(t, j, now, S_CPU_SYS, round_i((double)subs(cs.system_us, j->prev_cpu.system_us) / 1e6 / dt * 100));
        if (cores > j->cores_max) j->cores_max = cores;
        double bk = round(cores * 4);
        j->hist[bk < 255 ? (size_t)bk : 255]++;
        j->spark[j->spark_head] = (float)cores;
        j->spark_head = (j->spark_head + 1) % NSPARK;
    }
    j->prev_cpu = cs;
    j->has_prev_cpu = true;
    j->cpu = cs;
}

/* Memory in use now (bytes): the mem series, average and peak. */
static void record_mem(tracker_t *t, job_t *j, int64_t now, uint64_t v) {
    record(t, j, now, S_MEM, (int64_t)(v >> 20));
    j->mem_sum += (double)v;
    j->mem_n++;
    if (v > j->mem_peak) j->mem_peak = v;
}

/* Cumulative disk bytes read and written: the io.r and io.w series. */
static void record_io(tracker_t *t, job_t *j, int64_t now, double dt, const uint64_t io[2]) {
    if (!j->has_io_base) {
        memcpy(j->io_base, io, sizeof j->io_base);
        j->has_io_base = true;
    }
    if (j->has_prev_io && dt > 0) {
        record(t, j, now, S_IO_R, round_i(sig((double)subs(io[0], j->prev_io[0]) / 1024 / dt, 2)));
        record(t, j, now, S_IO_W, round_i(sig((double)subs(io[1], j->prev_io[1]) / 1024 / dt, 2)));
    }
    memcpy(j->prev_io, io, sizeof j->prev_io);
    j->has_prev_io = true;
    memcpy(j->io, io, sizeof j->io);
}

#ifdef __linux__
static const char *read_fd(int fd, char *buf, size_t cap, size_t *n) {
    long r = pread_small(fd, buf, cap);
    if (r < 0) return NULL;
    *n = (size_t)r;
    return buf;
}

static void sample_job(tracker_t *t, job_t *j, uint64_t now_ns) {
    char buf[4096];
    size_t n;
    double dt = j->prev_ns > 0 ? (double)(now_ns - j->prev_ns) / 1e9 : 0;
    j->cpu_delta_us = 0;
    int64_t now = now_s();
    const char *text = read_fd(j->fds[0], buf, sizeof buf, &n);
    if (!text) {
        j->alive = false;
        return;
    }
    j->last_seen = now;
    cg_cpu_stat_t cs;
    parse_cpu_stat(text, n, &cs);
    record_cpu(t, j, now, dt, cs);
    uint64_t v;
    if ((text = read_fd(j->fds[1], buf, sizeof buf, &n))) {
        str_t s = {text, n};
        while (s.n && (s.p[s.n - 1] == '\n' || s.p[s.n - 1] == ' ')) s.n--;
        if (parse_u64(s.p, s.n, &v)) record_mem(t, j, now, v);
    }
    if ((text = read_fd(j->fds[2], buf, sizeof buf, &n))) {
        str_t s = {text, n};
        while (s.n && (s.p[s.n - 1] == '\n' || s.p[s.n - 1] == ' ')) s.n--;
        if (parse_u64(s.p, s.n, &v) && v > j->mem_peak) j->mem_peak = v;
    }
    if ((text = read_fd(j->fds[3], buf, sizeof buf, &n))) {
        uint64_t io[2];
        parse_io_stat(text, n, io);
        record_io(t, j, now, dt, io);
    }
    for (int k = 0; k < 3; k++) {
        if (!(text = read_fd(j->fds[4 + k], buf, sizeof buf, &n))) continue;
        pressure_t ps;
        parse_pressure(text, n, &ps);
        if (!ps.has_some) continue;
        uint64_t pv = ps.some_us;
        if (!j->has_psi_base[k]) {
            j->psi_base[k] = pv;
            j->has_psi_base[k] = true;
        }
        if (j->has_prev_psi[k] && dt > 0) {
            double x = (double)subs(pv, j->prev_psi[k]) / (dt * 1e4);
            record(t, j, now, S_PSI_CPU + k, round_i(x < 100 ? x : 100));
        }
        j->prev_psi[k] = pv;
        j->has_prev_psi[k] = true;
        j->psi_us[k] = pv;
    }
    j->prev_ns = now_ns;
}

static long job_of_pid(tracker_t *t, unsigned pid) {
    char p[64], b[1024];
    snprintf(p, sizeof p, "/proc/%u/cgroup", pid);
    const char *text = read_small(p, b, sizeof b);
    str_t cg;
    if (!text || !cgroup_v2_path(text, strlen(text), &cg)) return -1;
    for (size_t i = 0; i < t->njobs; i++) {
        const job_t *j = t->jobs[i];
        if (j->alive && memmem(cg.p, cg.n, j->unit, strlen(j->unit))) return (long)i;
    }
    return -1;
}

/* Map NVML per-process VRAM and SM util to jobs via /proc/PID/cgroup. NVML
 * per-process queries cost ~1.5 ms each, so they run every 10 s and the
 * values are held in between (also skipped when no job is running). */
static void sample_gpu(tracker_t *t, collector_t *col, int64_t now) {
    nvml_t *nv = collector_nvml(col);
    if (!nv) return;
    bool any = false;
    for (size_t i = 0; i < t->njobs; i++) any = any || t->jobs[i]->alive;
    if (any && now - t->last_gpu_query >= GPU_EVERY) {
        t->last_gpu_query = now;
        for (size_t i = 0; i < t->njobs; i++) {
            t->jobs[i]->vram_now = 0;
            t->jobs[i]->sm_now = 0;
            t->jobs[i]->sm_seen = false;
        }
        for (size_t d = 0; d < nvml_count(nv); d++) {
            uint64_t pt = cpu_ns();
            size_t np = nvml_processes(nv, d, t->procs_buf, ARRAY_LEN(t->procs_buf));
            mark(6, &pt);
            for (size_t k = 0; k < np; k++) {
                long ji = job_of_pid(t, t->procs_buf[k].pid);
                if (ji < 0) continue;
                if (t->procs_buf[k].used_gpu_memory < (1ULL << 50)) t->jobs[ji]->vram_now += t->procs_buf[k].used_gpu_memory;
            }
            mark(6, &pt);
            size_t nu = nvml_process_util(nv, d, t->putil_buf, ARRAY_LEN(t->putil_buf));
            mark(7, &pt);
            /* several samples per pid are possible: average them per pid */
            const nvml_putil_t *ps = t->putil_buf;
            for (size_t k = 0; k < nu; k++) {
                bool dup = false;
                for (size_t e = 0; e < k; e++) dup = dup || ps[e].pid == ps[k].pid;
                if (dup) continue;
                double sum = 0, cnt = 0;
                for (size_t e = k; e < nu; e++)
                    if (ps[e].pid == ps[k].pid) {
                        sum += ps[e].sm_util;
                        cnt += 1;
                    }
                long ji = job_of_pid(t, ps[k].pid);
                if (ji < 0) continue;
                t->jobs[ji]->sm_now += sum / cnt;
                t->jobs[ji]->sm_seen = true;
            }
        }
        for (size_t i = 0; i < t->njobs; i++)
            if (t->jobs[i]->sm_now > 100) t->jobs[i]->sm_now = 100;
    }
    for (size_t i = 0; i < t->njobs; i++) {
        job_t *j = t->jobs[i];
        if (!j->alive) continue;
        if (j->vram_now > j->vram_peak) j->vram_peak = j->vram_now;
        if (j->sm_seen) {
            j->sm_sum += j->sm_now;
            j->sm_n++;
            if (j->sm_now > 0) j->gpu_active_s += INTERVAL;
        }
    }
}

#endif

/* ------------------------------------------------------------ public */

tracker_t *tracker_new(config_t *cfg, collector_t *col) {
    (void)col;
    char *dir = xasprintf("%s/jobs", cfg->data_dir);
    if (mkdirp(dir)) {
        free(dir);
        return NULL;
    }
    tracker_t *t = xcalloc(1, sizeof *t);
    t->cfg = cfg;
    t->jobs_dir = dir;
#ifdef __APPLE__
    t->tb_num = t->tb_den = 1;
    mach_timebase_info_data_t tb;
    if (mach_timebase_info(&tb) == 0 && tb.denom > 0) {
        t->tb_num = tb.numer;
        t->tb_den = tb.denom;
    }
#endif
    return t;
}

static void job_destroy(job_t *j) {
    close_job(j);
    if (j->tree) {
        proc_tree_free(j->tree);
        free(j->tree);
    }
    lease_free(&j->lease);
    free(j->unit);
    free(j);
}

void tracker_free(tracker_t *t) {
    if (!t) return;
    persist(t);
    for (size_t i = 0; i < t->njobs; i++) {
        flush_block(t, t->jobs[i]);
        job_destroy(t->jobs[i]);
    }
    free(t->jobs);
    for (size_t i = 0; i < t->nleases; i++) lease_free(&t->leases[i]);
    free(t->leases);
    scratch_free(&t->scratch);
    free(t->jobs_dir);
#ifdef __APPLE__
    free(t->raw);
    free(t->procs);
#endif
    free(t);
}

/* Called every daemon tick (1 s); samples jobs every 2 s. */
static void end_tick(tracker_t *t, int64_t now, uint64_t *pt);
#ifdef __APPLE__
static void tick_trees(tracker_t *t, int64_t now, uint64_t *pt);
#endif

void tracker_tick(tracker_t *t, int64_t now, collector_t *col) {
#ifdef __APPLE__
    (void)col;
    if (mod_floor(now, INTERVAL) != 0) return;
    uint64_t pt = cpu_ns();
    tick_trees(t, now, &pt);
    end_tick(t, now, &pt);
#else
    const col_shared_t *sh = collector_shared(col);
    t->acc_busy_us += sh->busy_us;
    if (sh->has_pkg) {
        t->acc_pkg_j += sh->pkg_w * sh->dt_s;
        t->acc_pkg_known = true;
    }
    for (int i = 0; i < NVML_MAX_DEVS; i++)
        if (sh->has_gpu[i]) t->acc_gpu_j[i] += sh->gpu_w[i] * sh->dt_s;
    if (mod_floor(now, INTERVAL) != 0) return;
    uint64_t pt = cpu_ns();
    refresh_leases(t, false);
    mark(0, &pt);
    discover(t, now);
    mark(1, &pt);
    uint64_t now_ns = mono_ns();
    /* per-job cgroup counters */
    double total_job_cpu = 0;
    for (size_t i = 0; i < t->njobs; i++) {
        if (!t->jobs[i]->alive) continue;
        sample_job(t, t->jobs[i], now_ns);
        total_job_cpu += t->jobs[i]->cpu_delta_us;
    }
    mark(2, &pt);
    sample_gpu(t, col, now);
    mark(3, &pt);
    /* energy apportioning */
    double busy = t->acc_busy_us > total_job_cpu ? t->acc_busy_us : total_job_cpu;
    double sm_total = 0;
    size_t lock_holders = 0;
    for (size_t i = 0; i < t->njobs; i++) {
        const job_t *j = t->jobs[i];
        if (!j->alive) continue;
        if (j->sm_seen) sm_total += j->sm_now;
        if (j->lease.gpu_lock) lock_holders++;
    }
    double gpu_j = 0;
    for (int i = 0; i < NVML_MAX_DEVS; i++) gpu_j += t->acc_gpu_j[i];
    for (size_t i = 0; i < t->njobs; i++) {
        job_t *j = t->jobs[i];
        if (!j->alive) continue;
        double ej = 0, eg = 0;
        if (t->acc_pkg_known && busy > 0) ej = t->acc_pkg_j * (j->cpu_delta_us / busy);
        if (sm_total > 0) eg = gpu_j * (j->sm_now / sm_total);
        else if (lock_holders > 0 && j->lease.gpu_lock) eg = gpu_j / (double)lock_holders;
        j->e_cpu_j += ej;
        j->e_gpu_j += eg;
        double w = (ej + eg) / INTERVAL;
        record(t, j, now, S_W, round_i(w * 10));
        if (j->vram_now > 0 || j->sm_seen) {
            record(t, j, now, S_VRAM, (int64_t)(j->vram_now >> 20));
            record(t, j, now, S_SM, round_i(j->sm_now));
        }
    }
    t->acc_busy_us = 0;
    t->acc_pkg_j = 0;
    t->acc_pkg_known = false;
    memset(t->acc_gpu_j, 0, sizeof t->acc_gpu_j);
    end_tick(t, now, &pt);
#endif
}

/* Drop finished jobs (summary line), persist and apply retention. */
static void end_tick(tracker_t *t, int64_t now, uint64_t *pt) {
    /* finished jobs: cgroup (or process tree) gone (swap-remove, as Zig, so
     * the order matches) */
    size_t i = 0;
    while (i < t->njobs) {
        job_t *j = t->jobs[i];
        if (!j->alive && now - j->last_seen > 10) {
            finish(t, j, now);
            t->jobs[i] = t->jobs[t->njobs - 1];
            t->njobs--;
            job_destroy(j);
        } else {
            i++;
        }
    }
    mark(5, pt);
    if (now - t->last_persist >= 60) {
        persist(t);
        t->last_persist = now;
    }
    if (now - t->last_retention >= 86400) {
        retention(t, now);
        t->last_retention = now;
    }
    mark(4, pt);
}

#ifdef __APPLE__
/* ------------------------------------------------------------ macOS trees */

/* The process table: one KERN_PROC_ALL snapshot, sorted by ppid. struct
 * kinfo_proc (LP64, arm64 and x86_64) is 648 bytes; kp_proc.p_starttime
 * (timeval) at 0, p_pid at 40, kp_eproc.e_ppid at 560. */
#define KP_SIZE 648
static bool table_load(tracker_t *t) {
    t->nprocs = 0;
    int mib[3] = {CTL_KERN, KERN_PROC, KERN_PROC_ALL};
    for (int tries = 0; tries < 4; tries++) {
        size_t need = 0;
        if (t->raw_cap < 64 * KP_SIZE) {
            if (sysctl(mib, 3, NULL, &need, NULL, 0) != 0) return false;
            t->raw_cap = need + need / 4 + 16 * KP_SIZE;
            free(t->raw);
            t->raw = xmalloc(t->raw_cap);
        }
        size_t len = t->raw_cap;
        if (sysctl(mib, 3, t->raw, &len, NULL, 0) != 0) {
            /* ENOMEM: the table grew past the buffer */
            need = 0;
            if (sysctl(mib, 3, NULL, &need, NULL, 0) != 0) return false;
            size_t cap = need + need / 4 > t->raw_cap * 2 ? need + need / 4 : t->raw_cap * 2;
            free(t->raw);
            t->raw = xmalloc(cap);
            t->raw_cap = cap;
            continue;
        }
        size_t n = len / KP_SIZE;
        if (n > t->procs_cap) {
            t->procs_cap = n + n / 4;
            t->procs = xrealloc(t->procs, t->procs_cap * sizeof *t->procs);
        }
        for (size_t i = 0; i < n; i++) {
            const unsigned char *r = t->raw + i * KP_SIZE;
            int64_t sec;
            int32_t usec, pid, ppid;
            memcpy(&sec, r, 8);
            memcpy(&usec, r + 8, 4);
            memcpy(&pid, r + 40, 4);
            memcpy(&ppid, r + 560, 4);
            proc_entry_t *e = &t->procs[t->nprocs++];
            e->pid = pid;
            e->ppid = ppid;
            e->start_us = (uint64_t)(sec > 0 ? sec : 0) * 1000000u + (uint64_t)(usec > 0 ? usec : 0);
        }
        proc_entries_sort(t->procs, t->nprocs);
        return true;
    }
    return false;
}

static bool table_has(const tracker_t *t, int32_t pid) {
    for (size_t i = 0; i < t->nprocs; i++)
        if (t->procs[i].pid == pid) return true;
    return false;
}

/* proc_pid_rusage reader: v6 for energy, v4 before macOS 14. The buffer is
 * sized past every SDK's v6. */
static bool rusage_read(void *ctx, int32_t pid, proc_usage_t *out) {
    tracker_t *t = ctx;
    uint64_t ri[2 + 80];
    bool v6 = true;
    if (proc_pid_rusage(pid, 6, (rusage_info_t *)ri) != 0) {
        v6 = false;
        if (t->v6_ok || proc_pid_rusage(pid, 4, (rusage_info_t *)ri) != 0) return false;
    }
    if (v6) t->v6_ok = true;
    const uint64_t *f = ri + 2; /* after the 16-byte UUID */
#define NS_OF(x) ((x) > UINT64_MAX / t->tb_num ? UINT64_MAX : (x) * t->tb_num) / t->tb_den
    out->u = NS_OF(f[0]);
    out->s = NS_OF(f[1]);
    out->cu = NS_OF(f[10]);
    out->cs = NS_OF(f[11]);
#undef NS_OF
    out->rd = f[16];
    out->wr = f[17];
    out->e = v6 ? f[40] : 0;
    out->mem = f[7];
    out->has_e = v6;
    return true;
}

static job_t *job_of_lease(tracker_t *t, const char *id) {
    for (size_t i = 0; i < t->njobs; i++)
        if (!strcmp(t->jobs[i]->lease.id, id)) return t->jobs[i];
    return NULL;
}

static char *tree_unit(const lease_t *l) {
    if (l->run_unit[0]) return xstrdup(l->run_unit);
    if (l->unit[0]) return xstrdup(l->unit);
    return xasprintf("pid-%lld", (long long)l->pid);
}

static void add_tree_job(tracker_t *t, const lease_t *lease, int64_t now) {
    job_t *j = xcalloc(1, sizeof *j);
    lease_copy(&j->lease, lease);
    double g = lease->granted;
    j->start = (g > 0 && g < 4e18 && SANE_TIME((int64_t)g)) ? (int64_t)g : now;
    j->seen_start = now;
    j->last_seen = now;
    j->unit = tree_unit(lease);
    for (int i = 0; i < 8; i++) j->fds[i] = -1;
    for (int s = 0; s < NS; s++) j->last[s] = MISSING;
    for (int i = 0; i < NSPARK; i++) j->spark[i] = NAN;
    j->alive = true;
    j->tree = xcalloc(1, sizeof *j->tree);
    j->tree_root = (int32_t)lease->pid;
    clear_block(j, now - mod_floor(now, INTERVAL));
    if (t->njobs == t->cap) {
        t->cap = t->cap ? t->cap * 2 : 8;
        t->jobs = xrealloc(t->jobs, t->cap * sizeof *t->jobs);
    }
    t->jobs[t->njobs++] = j;
    restore(t, j);
}

/* The lease's pid changed (a restarted unit or pidfile): follow the new
 * tree; the job's totals keep counting. */
static void restart_tree(job_t *j, const lease_t *l) {
    j->tree_root = (int32_t)l->pid;
    j->tree_start = 0;
    j->tree->nmembers = 0;
    char *u = tree_unit(l);
    free(j->unit);
    j->unit = str_cut(u);
    free(u);
}

static void sample_tree(tracker_t *t, job_t *j, int64_t now, uint64_t now_ns) {
    proc_tree_t *tr = j->tree;
    if (j->tree_start == 0) {
        for (size_t i = 0; i < t->nprocs; i++)
            if (t->procs[i].pid == j->tree_root) j->tree_start = t->procs[i].start_us;
        if (j->tree_start == 0) {
            j->alive = false;
            return;
        }
    }
    if (!proc_tree_sample(tr, t->procs, t->nprocs, j->tree_root, j->tree_start, rusage_read, t)) {
        j->alive = false;
        return;
    }
    j->last_seen = now;
    double dt = j->prev_ns > 0 ? (double)(now_ns - j->prev_ns) / 1e9 : 0;
    j->cpu_delta_us = 0;
    /* a root older than the grant (hold --pid of a shell): its earlier CPU
     * time is not the job's */
    if (!j->has_cpu_base) {
        double root_s = (double)j->tree_start / 1e6;
        if (j->lease.granted > 0 && root_s < j->lease.granted - 2) {
            j->life_base[0] = tr->u;
            j->life_base[1] = tr->s;
        }
    }
    cg_cpu_stat_t cs;
    cs.user_us = subs(tr->u, j->life_base[0]) / 1000;
    cs.system_us = subs(tr->s, j->life_base[1]) / 1000;
    cs.usage_us = cs.user_us + cs.system_us;
    record_cpu(t, j, now, dt, cs);
    record_mem(t, j, now, tr->mem);
    uint64_t io[2] = {tr->rd, tr->wr};
    record_io(t, j, now, dt, io);
    if (tr->has_e) {
        if (j->has_prev_e && dt > 0) {
            double ej = (double)subs(tr->e, j->prev_e) / 1e9;
            j->e_cpu_j += ej;
            record(t, j, now, S_W, round_i(ej / dt * 10));
        }
        j->prev_e = tr->e;
        j->has_prev_e = true;
    }
    j->prev_ns = now_ns;
}

/* Leases with a pid become jobs; each job's process tree is walked in one
 * process table snapshot. */
static void tick_trees(tracker_t *t, int64_t now, uint64_t *pt) {
    refresh_leases(t, true);
    mark(0, pt);
    for (size_t i = 0; i < t->njobs; i++) t->jobs[i]->alive = false;
    bool want_new = false;
    for (size_t i = 0; i < t->nleases; i++) {
        const lease_t *l = &t->leases[i];
        if (l->pid <= 0) continue;
        job_t *j = job_of_lease(t, l->id);
        if (!j) {
            want_new = true;
            continue;
        }
        if (j->tree_root != l->pid) restart_tree(j, l);
        j->alive = true;
    }
    bool any = want_new;
    for (size_t i = 0; i < t->njobs; i++) any = any || t->jobs[i]->alive;
    if (!any) return;
    if (!table_load(t)) return;
    mark(1, pt);
    /* a lease becomes a job once its process is seen (a lease whose process
     * has ended is not tracked again) */
    if (want_new)
        for (size_t i = 0; i < t->nleases; i++) {
            const lease_t *l = &t->leases[i];
            if (l->pid <= 0 || job_of_lease(t, l->id)) continue;
            if (t->njobs >= MAX_JOBS) break;
            if (!table_has(t, (int32_t)l->pid)) continue;
            add_tree_job(t, l, now);
        }
    uint64_t now_ns = mono_ns();
    for (size_t i = 0; i < t->njobs; i++)
        if (t->jobs[i]->alive) sample_tree(t, t->jobs[i], now, now_ns);
    mark(2, pt);
}
#endif

void tracker_json(tracker_t *t, buf_t *out, int64_t since) {
    int64_t now = now_s();
    buf_cstr(out, "{\"live\":[");
    bool first = true;
    for (size_t i = 0; i < t->njobs; i++) {
        if (!t->jobs[i]->alive) continue;
        if (!first) buf_byte(out, ',');
        first = false;
        live_json(out, t->jobs[i], now);
    }
    buf_cstr(out, "],\"done\":[");
    if (since > 0) append_summaries(t->jobs_dir, since, out);
    /* agent-coord is optional: say whether its state file exists */
    char *path = xasprintf("%s/state.json", t->cfg->agent_coord_dir);
    struct stat st;
    bool found = stat(path, &st) == 0;
    free(path);
    buf_cstr(out, found ? "],\"agent_coord\":true}" : "],\"agent_coord\":false}");
}

/* ------------------------------------------------------------ job series */

int tracker_series(tracker_t *t, str_t key, result_t *res) {
    job_t *live = NULL;
    for (size_t i = 0; i < t->njobs; i++)
        if (str_eqc(key, t->jobs[i]->lease.id) || str_eqc(key, t->jobs[i]->unit)) live = t->jobs[i];
    jobs_read_series(t->jobs_dir, key, live ? live->start : 0, res);
    if (live && live->block_used) {
        for (int s = 0; s < NS; s++) {
            int64_t v64[SLOTS];
            for (int i = 0; i < SLOTS; i++) v64[i] = live->block[s][i] == INT32_MIN ? MISSING : live->block[s][i];
            jobs_add_raw64(res, (size_t)s, live->block_start, INTERVAL, v64, SLOTS, series_scales[s]);
        }
    }
    return 0;
}

/* Development: CPU per job-tracker tick, by phase (uses --data for job files). */
void tracker_bench(config_t *cfg, int n) {
    if (n < 1) n = 1;
    registry_t reg = {0};
    collector_t *col = collector_new(&reg);
    sample_t s = {0};
    tracker_t *t = tracker_new(cfg, col);
    if (!t) {
        eprint("vitals: cannot create %s/jobs\n", cfg->data_dir);
        collector_free(col);
        reg_free(&reg);
        return;
    }
    int64_t now = now_s();
    now -= mod_floor(now, 2);
    for (int i = 0; i < 2; i++) {
        sample_reset(&s, reg.n, now_s());
        collector_sample(col, &s);
        tracker_tick(t, now, col);
        now += 2;
        sleep_ms(1000);
    }
    memset(prof_ns, 0, sizeof prof_ns);
    for (int i = 0; i < n; i++) {
        sleep_ms(2000);
        sample_reset(&s, reg.n, now_s());
        collector_sample(col, &s);
        tracker_tick(t, now, col);
        now += 2;
    }
    uint64_t total = 0;
    for (int i = 0; i < 8; i++) {
        out_printf("%s: %llu us/tick\n", prof_names[i], (unsigned long long)(prof_ns[i] / (uint64_t)n / 1000));
        total += prof_ns[i];
    }
    out_printf("total: %llu us/tick (%zu jobs)\n", (unsigned long long)(total / (uint64_t)n / 1000), t->njobs);
    out_flush();
    tracker_free(t);
    sample_free(&s);
    collector_free(col);
    reg_free(&reg);
}

#endif
