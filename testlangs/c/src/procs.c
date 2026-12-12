/* Per-process statistics for the process panel (port of procs.zig). */
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <math.h>
#include <stdlib.h>
#include <string.h>
#include <sys/types.h>
#include <unistd.h>
#ifndef _WIN32
#include <poll.h>
#include <pwd.h>
#include <signal.h>
#include <sys/resource.h>
#include <sys/wait.h>
#else
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#endif
#ifdef __APPLE__
#include <libproc.h>
#include <mach/mach_time.h>
#include <sys/sysctl.h>
#endif

#include "parse.h"
#include "procs.h"

const char *const pkey_names[PK_COUNT] = {"cpu", "mem", "disk", "net", "energy"};

const char *pkey_name(int k) { return k >= 0 && k < PK_COUNT ? pkey_names[k] : "cpu"; }

int pkey_from_name(const char *s, size_t n) {
    for (int i = 0; i < PK_COUNT; i++)
        if (strlen(pkey_names[i]) == n && !memcmp(pkey_names[i], s, n)) return i;
    return -1;
}

double proc_rank(const proc_t *p, int k) {
    switch (k) {
    case PK_MEM: return p->has_mem ? (double)p->mem : -1;
    case PK_DISK: return !p->has_rd && !p->has_wr ? -1 : (p->has_rd ? p->rd : 0) + (p->has_wr ? p->wr : 0);
    case PK_NET: return !p->has_rx && !p->has_tx ? -1 : (p->has_rx ? p->rx : 0) + (p->has_tx ? p->tx : 0);
    case PK_ENERGY: return p->has_watts ? p->watts : -1;
    default: return p->has_cpu ? p->cpu : -1;
    }
}

static const proc_t *sort_list;
static int sort_key;
static int top_cmp(const void *a, const void *b) {
    const proc_t *pa = &sort_list[*(const uint32_t *)a], *pb = &sort_list[*(const uint32_t *)b];
    double ra = proc_rank(pa, sort_key), rb = proc_rank(pb, sort_key);
    if (ra != rb) return ra > rb ? -1 : 1;
    return pa->pid < pb->pid ? -1 : pa->pid > pb->pid;
}

size_t procs_top_n(const proc_t *list, size_t len, int k, size_t n, uint32_t **out) {
    uint32_t *idx = xmalloc((len ? len : 1) * sizeof *idx);
    for (size_t i = 0; i < len; i++) idx[i] = (uint32_t)i;
    sort_list = list;
    sort_key = k;
    if (len > 1) qsort(idx, len, sizeof *idx, top_cmp);
    *out = idx;
    return n < len ? n : len;
}

static void proc_set_name(proc_t *p, const char *s, size_t n) {
    size_t k = utf8_prefix(s, n, sizeof p->name);
    memcpy(p->name, s, k);
    p->name_len = (uint8_t)k;
}

/* ------------------------------------------------------------ parsers */

static bool parse_i32(const char *s, size_t n, int32_t *out) {
    bool neg = n > 0 && s[0] == '-';
    size_t i = (n > 0 && (s[0] == '-' || s[0] == '+')) ? 1 : 0;
    uint64_t u;
    if (i == n || !parse_u64(s + i, n - i, &u) || (i == 1 && s[1] == '+')) return false;
    if (neg ? u > 2147483648ULL : u > 2147483647ULL) return false;
    *out = neg ? (int32_t)(-(int64_t)u) : (int32_t)u;
    return true;
}

static uint64_t u_or0(str_t s) {
    uint64_t v;
    return parse_u64(s.p, s.n, &v) ? v : 0;
}

bool procs_parse_stat(const char *text, size_t len, stat_fields_t *out) {
    const char *open = memchr(text, '(', len);
    const char *close = NULL;
    for (size_t i = len; i > 0; i--)
        if (text[i - 1] == ')') {
            close = text + i - 1;
            break;
        }
    if (!open || !close || close < open || (size_t)(close - text) + 2 > len) return false;
    str_t f[22];
    size_t n = 0;
    const char *p = close + 1, *end = text + len;
    while (n < 22) {
        while (p < end && (*p == ' ' || *p == '\n')) p++;
        if (p == end) break;
        const char *s = p;
        while (p < end && *p != ' ' && *p != '\n') p++;
        f[n].p = s;
        f[n].n = (size_t)(p - s);
        n++;
    }
    if (n < 22) return false;
    out->comm.p = open + 1;
    out->comm.n = (size_t)(close - open - 1);
    out->state = f[0].n > 0 ? f[0].p[0] : '?';
    if (!parse_i32(f[1].p, f[1].n, &out->ppid)) out->ppid = 0;
    uint64_t a = u_or0(f[11]), b = u_or0(f[12]);
    out->ticks = a + b < a ? UINT64_MAX : a + b;
    uint64_t th = u_or0(f[17]);
    out->threads = th > UINT32_MAX ? UINT32_MAX : (uint32_t)th;
    out->start = u_or0(f[19]);
    out->rss_pages = u_or0(f[21]);
    return true;
}

bool procs_parse_io(const char *text, size_t len, uint64_t out[2]) {
    static const char *keys[2] = {"read_bytes:", "write_bytes:"};
    bool has[2] = {false, false};
    lines_t it = lines_init(text, len);
    str_t line;
    while (lines_next(&it, &line)) {
        for (int i = 0; i < 2; i++) {
            size_t kl = strlen(keys[i]);
            if (line.n < kl || memcmp(line.p, keys[i], kl) != 0) continue;
            const char *s = line.p + kl;
            size_t n = line.n - kl;
            while (n > 0 && (*s == ' ' || *s == '\t')) s++, n--;
            while (n > 0 && (s[n - 1] == ' ' || s[n - 1] == '\t')) n--;
            has[i] = parse_u64(s, n, &out[i]) && (n == 0 || s[0] != '+');
        }
    }
    return has[0] && has[1];
}

bool procs_parse_status_uid(const char *text, size_t len, uint32_t *uid) {
    lines_t it = lines_init(text, len);
    str_t line;
    while (lines_next(&it, &line)) {
        if (line.n < 4 || memcmp(line.p, "Uid:", 4) != 0) continue;
        const char *p = line.p + 4, *end = line.p + line.n;
        while (p < end && (*p == ' ' || *p == '\t')) p++;
        const char *s = p;
        while (p < end && *p != ' ' && *p != '\t') p++;
        uint64_t v;
        if (p == s || !parse_u64(s, (size_t)(p - s), &v) || s[0] == '+' || v > UINT32_MAX) return false;
        *uid = (uint32_t)v;
        return true;
    }
    return false;
}

size_t procs_cmdline(const char *raw, size_t len, char *buf, size_t cap) {
    while (len > 0 && raw[len - 1] == 0) len--;
    size_t n = len < cap ? len : cap;
    for (size_t i = 0; i < n; i++) {
        uint8_t ch = (uint8_t)raw[i];
        buf[i] = (char)(ch < 0x20 || ch == 0x7f ? ' ' : ch);
    }
    return utf8_prefix(buf, n, n);
}

size_t procs_args2(const uint8_t *raw, size_t len, char *buf, size_t cap) {
    if (len < 4) return 0;
    int32_t argc = (int32_t)((uint32_t)raw[0] | (uint32_t)raw[1] << 8 | (uint32_t)raw[2] << 16 | (uint32_t)raw[3] << 24);
    size_t i = 4, o = 0;
    while (i < len && raw[i] != 0) i++;
    while (i < len && raw[i] == 0) i++;
    for (int32_t k = 0; k < argc && i < len && o < cap; k++) {
        if (k > 0) buf[o++] = ' ';
        for (; i < len && raw[i] != 0 && o < cap; i++) buf[o++] = (char)(raw[i] < 0x20 || raw[i] == 0x7f ? ' ' : raw[i]);
        i++;
    }
    return utf8_prefix(buf, o, o);
}

bool procs_parse_nettop_line(const char *line, size_t len, int32_t *pid, uint64_t *rx, uint64_t *tx) {
    const char *end = line + len;
    const char *c1 = memchr(line, ',', len);
    if (!c1) c1 = end;
    const char *dot = NULL;
    for (const char *q = c1; q > line; q--)
        if (q[-1] == '.') {
            dot = q - 1;
            break;
        }
    if (!dot || !parse_i32(dot + 1, (size_t)(c1 - dot - 1), pid)) return false;
    if (c1 == end) return false;
    const char *s2 = c1 + 1;
    const char *c2 = memchr(s2, ',', (size_t)(end - s2));
    if (!c2) c2 = end;
    if (!parse_u64(s2, (size_t)(c2 - s2), rx) || (c2 > s2 && s2[0] == '+')) return false;
    if (c2 == end) return false;
    const char *s3 = c2 + 1;
    const char *c3 = memchr(s3, ',', (size_t)(end - s3));
    if (!c3) c3 = end;
    return parse_u64(s3, (size_t)(c3 - s3), tx) && !(c3 > s3 && s3[0] == '+');
}

/* ------------------------------------------------------------ wire format */

static bool opt_num(str_t s, double *out) {
    if (s.n == 0 || (s.n == 1 && s.p[0] == '-')) return false;
    double v;
    if (!parse_f64(s.p, s.n, &v) || !isfinite(v)) return false;
    *out = v;
    return true;
}

static bool next_tab(const char **p, const char *end, str_t *out) {
    if (!*p) return false;
    const char *t = memchr(*p, '\t', (size_t)(end - *p));
    out->p = *p;
    out->n = (size_t)((t ? t : end) - *p);
    *p = t ? t + 1 : NULL;
    return true;
}

size_t procs_parse(const char *text, size_t len, phdr_t *hdr, prow_t *rows, size_t cap) {
    memset(hdr, 0, sizeof *hdr);
    lines_t it = lines_init(text, len);
    str_t line;
    while (lines_next(&it, &line)) {
        if (line.n == 0) break;
        const char *eq = memchr(line.p, '=', line.n);
        if (!eq) continue;
        str_t k = {line.p, (size_t)(eq - line.p)}, v = {eq + 1, line.n - k.n - 1};
        uint64_t u;
        if (str_eqc(k, "sort")) {
            int kk = pkey_from_name(v.p, v.n);
            hdr->sort = kk < 0 ? PK_CPU : kk;
        } else if (str_eqc(k, "keys")) {
            const char *p = v.p, *end = v.p + v.n;
            while (true) {
                const char *c = memchr(p, ',', (size_t)(end - p));
                const char *e = c ? c : end;
                int kk = pkey_from_name(p, (size_t)(e - p));
                if (kk >= 0) hdr->keys[kk] = true;
                if (!c) break;
                p = c + 1;
            }
        } else if (str_eqc(k, "energy")) {
            hdr->energy_est = str_eqc(v, "est");
        } else if (str_eqc(k, "procs")) {
            hdr->procs = parse_u64(v.p, v.n, &u) ? (size_t)u : 0;
        } else if (str_eqc(k, "unreadable")) {
            hdr->unreadable = parse_u64(v.p, v.n, &u) ? (size_t)u : 0;
        } else if (str_eqc(k, "window")) {
            if (!opt_num(v, &hdr->window)) hdr->window = 0;
        } else if (str_eqc(k, "interval")) {
            if (!opt_num(v, &hdr->interval)) hdr->interval = 0;
        }
    }
    size_t n = 0;
    while (lines_next(&it, &line)) {
        if (n == cap) break;
        if (line.n == 0) continue;
        const char *p = line.p, *end = line.p + line.n;
        prow_t r;
        memset(&r, 0, sizeof r);
        str_t f;
        next_tab(&p, end, &f);
        if (!parse_i32(f.p, f.n, &r.pid)) continue;
        str_t empty = {"", 0};
        r.user = next_tab(&p, end, &f) ? f : empty;
        bool *has[7] = {&r.has_cpu, &r.has_mem, &r.has_rd, &r.has_wr, &r.has_rx, &r.has_tx, &r.has_watts};
        double *val[7] = {&r.cpu, &r.mem, &r.rd, &r.wr, &r.rx, &r.tx, &r.watts};
        for (int i = 0; i < 7; i++) *has[i] = next_tab(&p, end, &f) && opt_num(f, val[i]);
        r.name = next_tab(&p, end, &f) ? f : empty;
        r.args = next_tab(&p, end, &f) ? f : empty;
        rows[n++] = r;
    }
    return n;
}

static void field(buf_t *out, const char *s, size_t n) {
    for (size_t i = 0; i < n; i++) buf_byte(out, (uint8_t)(s[i] == '\t' || s[i] == '\n' || s[i] == '\r' ? ' ' : s[i]));
}

static void num(buf_t *out, bool has, double v, int prec) {
    if (!has || !isfinite(v)) {
        buf_byte(out, '-');
        return;
    }
    char b[64];
    buf_cstr(out, zfmt(b, sizeof b, v, prec));
}

void procs_write_row(buf_t *out, const proc_t *p, const char *user, const char *args, size_t args_len) {
    buf_printf(out, "%d\t", (int)p->pid);
    field(out, user, strlen(user));
    buf_byte(out, '\t');
    num(out, p->has_cpu, (double)p->cpu, 1);
    buf_byte(out, '\t');
    num(out, p->has_mem, (double)p->mem, 0);
    buf_byte(out, '\t');
    num(out, p->has_rd, p->rd, 0);
    buf_byte(out, '\t');
    num(out, p->has_wr, p->wr, 0);
    buf_byte(out, '\t');
    num(out, p->has_rx, p->rx, 0);
    buf_byte(out, '\t');
    num(out, p->has_tx, p->tx, 0);
    buf_byte(out, '\t');
    num(out, p->has_watts, (double)p->watts, 3);
    buf_byte(out, '\t');
    field(out, p->name, p->name_len);
    buf_byte(out, '\t');
    field(out, args, args_len);
    buf_byte(out, '\n');
}

/* ------------------------------------------------------------ pid maps */

typedef struct {
    uint64_t start, cpu, rd, wr, energy;
    bool has_rd, has_wr, has_energy, io_denied;
    int stat_fd, io_fd; /* kept /proc/<pid>/stat and io fds (Linux), else -1 */
} prev_t;

typedef struct {
    int32_t pid;
    bool used;
    prev_t v;
} slot_t;

typedef struct {
    slot_t *s;
    size_t cap, count;
} pmap_t;

static size_t pm_hash(int32_t pid, size_t cap) { return ((uint32_t)pid * 2654435761u) & (cap - 1); }

static prev_t *pm_get(pmap_t *m, int32_t pid) {
    if (!m->cap) return NULL;
    for (size_t i = pm_hash(pid, m->cap);; i = (i + 1) & (m->cap - 1)) {
        if (!m->s[i].used) return NULL;
        if (m->s[i].pid == pid) return &m->s[i].v;
    }
}

static void pm_put(pmap_t *m, int32_t pid, prev_t v);
static void pm_grow(pmap_t *m) {
    pmap_t n = {xcalloc(m->cap ? m->cap * 2 : 1024, sizeof(slot_t)), m->cap ? m->cap * 2 : 1024, 0};
    for (size_t i = 0; i < m->cap; i++)
        if (m->s[i].used) pm_put(&n, m->s[i].pid, m->s[i].v);
    free(m->s);
    *m = n;
}

static void pm_put(pmap_t *m, int32_t pid, prev_t v) {
    if ((m->count + 1) * 4 > m->cap * 3) pm_grow(m);
    for (size_t i = pm_hash(pid, m->cap);; i = (i + 1) & (m->cap - 1)) {
        if (!m->s[i].used) {
            m->s[i].used = true;
            m->s[i].pid = pid;
            m->s[i].v = v;
            m->count++;
            return;
        }
        if (m->s[i].pid == pid) {
            m->s[i].v = v;
            return;
        }
    }
}

static void pm_clear(pmap_t *m) {
    if (m->cap) memset(m->s, 0, m->cap * sizeof(slot_t));
    m->count = 0;
}

/* pid -> two f64 or u64 values (nettop) */
typedef struct {
    int32_t pid;
    bool used;
    double v[2];
    uint64_t u[2];
} nslot_t;
typedef struct {
    nslot_t *s;
    size_t cap, count;
} nmap_t;

#if !IS_WINDOWS
static inline nslot_t *nm_get(nmap_t *m, int32_t pid) {
    if (!m->cap) return NULL;
    for (size_t i = pm_hash(pid, m->cap);; i = (i + 1) & (m->cap - 1)) {
        if (!m->s[i].used) return NULL;
        if (m->s[i].pid == pid) return &m->s[i];
    }
}

static inline nslot_t *nm_put(nmap_t *m, int32_t pid) {
    if ((m->count + 1) * 4 > m->cap * 3) {
        nmap_t n = {xcalloc(m->cap ? m->cap * 2 : 256, sizeof(nslot_t)), m->cap ? m->cap * 2 : 256, 0};
        for (size_t i = 0; i < m->cap; i++)
            if (m->s[i].used) *nm_put(&n, m->s[i].pid) = m->s[i];
        free(m->s);
        *m = n;
    }
    for (size_t i = pm_hash(pid, m->cap);; i = (i + 1) & (m->cap - 1)) {
        if (!m->s[i].used) {
            memset(&m->s[i], 0, sizeof m->s[i]);
            m->s[i].used = true;
            m->s[i].pid = pid;
            m->count++;
            return &m->s[i];
        }
        if (m->s[i].pid == pid) return &m->s[i];
    }
}

static inline void nm_clear(nmap_t *m) {
    if (m->cap) memset(m->s, 0, m->cap * sizeof(nslot_t));
    m->count = 0;
}
#endif

/* ------------------------------------------------------------ users */

typedef struct {
    uint32_t uid;
    char name[24];
} user_t;

/* ------------------------------------------------------------ scan period */

uint64_t procs_next_period(uint64_t cur, size_t procs) {
    if (cur == PROCS_PERIOD_LARGE_NS) return procs < PROCS_SMALL_BELOW ? PROCS_PERIOD_SMALL_NS : PROCS_PERIOD_LARGE_NS;
    return procs > PROCS_LARGE_ABOVE ? PROCS_PERIOD_LARGE_NS : PROCS_PERIOD_SMALL_NS;
}

void power_mean_add(power_mean_t *m, bool has, double w) {
    if (!has || !isfinite(w)) return;
    m->sum += w;
    m->n++;
}

bool power_mean_take(power_mean_t *m, bool has_fallback, double fallback, double *out) {
    bool has = m->n > 0 || has_fallback;
    *out = m->n > 0 ? m->sum / (double)m->n : has_fallback ? fallback : 0;
    m->sum = 0;
    m->n = 0;
    return has;
}

/* ------------------------------------------------------------ scanner */

struct pscanner {
    proc_t *list;
    size_t len, cap;
    pmap_t prev, next;
    uint64_t last_ns;
    double window_s;
    size_t unreadable;
    uint64_t period_ns; /* procs_next_period of the last scan's count */
    char *root;         /* "/proc", or a fake one in tests */
    user_t *users;
    size_t nusers;
    bool energy_est;
    int proc_fd;
    uint64_t page;
    size_t open_fds, fd_budget;
    int *pids;
    size_t npids;
    uint64_t tb_num, tb_den;
    uint64_t net_until_ns, net_last_ns;
    nmap_t net_prev, net_rates;
    bool net_ok, v6_ok;
    uint8_t *args_buf;
    size_t args_len;
};

#if !IS_WINDOWS
static const char *user_name(pscanner_t *s, uint32_t uid) {
    for (size_t i = 0; i < s->nusers; i++)
        if (s->users[i].uid == uid) return s->users[i].name;
    s->users = xrealloc(s->users, (s->nusers + 1) * sizeof *s->users);
    user_t *u = &s->users[s->nusers++];
    memset(u, 0, sizeof *u);
    u->uid = uid;
    struct passwd *pw = getpwuid(uid);
    if (pw && pw->pw_name) {
        size_t k = utf8_prefix(pw->pw_name, strlen(pw->pw_name), sizeof u->name - 1);
        memcpy(u->name, pw->pw_name, k);
    } else {
        snprintf(u->name, sizeof u->name, "%u", uid);
    }
    return u->name;
}
#endif

pscanner_t *pscanner_new(void) { return pscanner_new_at("/proc"); }

pscanner_t *pscanner_new_at(const char *root) {
    pscanner_t *s = xcalloc(1, sizeof *s);
    s->root = xstrdup(root);
    s->period_ns = PROCS_PERIOD_SMALL_NS;
    s->proc_fd = -1;
    s->page = 4096;
    s->tb_num = s->tb_den = 1;
    s->energy_est = IS_LINUX;
#if IS_LINUX
    s->proc_fd = open(root, O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    long ps = sysconf(_SC_PAGESIZE);
    if (ps > 0) s->page = (uint64_t)ps;
    struct rlimit rl;
    if (getrlimit(RLIMIT_NOFILE, &rl) == 0) {
        rlim_t want = rl.rlim_max < 16384 ? rl.rlim_max : 16384;
        if (rl.rlim_cur < want) {
            rl.rlim_cur = want;
            setrlimit(RLIMIT_NOFILE, &rl);
            getrlimit(RLIMIT_NOFILE, &rl);
        }
        size_t cur = rl.rlim_cur < 16384 ? (size_t)rl.rlim_cur : 16384;
        s->fd_budget = cur > 512 ? cur - 512 : 0;
    }
#elif IS_MACOS
    mach_timebase_info_data_t tb;
    if (mach_timebase_info(&tb) == 0 && tb.denom > 0) {
        s->tb_num = tb.numer;
        s->tb_den = tb.denom;
    }
    s->net_ok = access("/usr/bin/nettop", X_OK) == 0;
#endif
    return s;
}

static void drop_fd(pscanner_t *s, int *fd) {
    if (*fd < 0) return;
    close(*fd);
    *fd = -1;
    if (s->open_fds) s->open_fds--;
}

static void close_fds(pscanner_t *s, pmap_t *m) {
    for (size_t i = 0; i < m->cap; i++)
        if (m->s[i].used) {
            drop_fd(s, &m->s[i].v.stat_fd);
            drop_fd(s, &m->s[i].v.io_fd);
        }
}

void pscanner_free(pscanner_t *s) {
    if (!s) return;
    close_fds(s, &s->prev);
    close_fds(s, &s->next);
    if (s->proc_fd >= 0) close(s->proc_fd);
    free(s->list);
    free(s->prev.s);
    free(s->next.s);
    free(s->pids);
    free(s->users);
    free(s->net_prev.s);
    free(s->net_rates.s);
    free(s->args_buf);
    free(s->root);
    free(s);
}

void pscanner_reset(pscanner_t *s) {
    close_fds(s, &s->prev);
    pm_clear(&s->prev);
    s->last_ns = 0;
    s->window_s = 0;
}

uint64_t pscanner_period_ns(const pscanner_t *s) { return s->period_ns; }
double pscanner_window(const pscanner_t *s) { return s->window_s; }

uint64_t pscanner_period_now(const pscanner_t *s) { return s->window_s == 0 ? PROCS_PERIOD_SMALL_NS : s->period_ns; }

bool pscanner_due(const pscanner_t *s, uint64_t now_ns, uint64_t slack_ns) {
    uint64_t el = now_ns > s->last_ns ? now_ns - s->last_ns : 0;
    return s->last_ns == 0 || el + slack_ns >= pscanner_period_now(s);
}

void pscanner_keys(const pscanner_t *s, bool out[PK_COUNT]) {
    for (int i = 0; i < PK_COUNT; i++) out[i] = true;
    out[PK_NET] = IS_MACOS && s->net_ok;
    if (IS_WINDOWS) out[PK_ENERGY] = false;
}

void pscanner_keys_text(const pscanner_t *s, char *buf, size_t cap) {
    bool k[PK_COUNT];
    pscanner_keys(s, k);
    size_t n = 0;
    buf[0] = 0;
    for (int i = 0; i < PK_COUNT; i++) {
        if (!k[i]) continue;
        size_t l = strlen(pkey_names[i]);
        if (n + (n > 0) + l + 1 > cap) break;
        if (n > 0) buf[n++] = ',';
        memcpy(buf + n, pkey_names[i], l);
        n += l;
        buf[n] = 0;
    }
}

uint64_t pscanner_last_ns(const pscanner_t *s) { return s->last_ns; }
size_t pscanner_count(const pscanner_t *s) { return s->len; }
const proc_t *pscanner_list(const pscanner_t *s) { return s->list; }
size_t pscanner_open_fds(const pscanner_t *s) { return s->open_fds; }

static proc_t *push(pscanner_t *s) {
    if (s->len == s->cap) {
        s->cap = s->cap ? s->cap * 2 : 512;
        s->list = xrealloc(s->list, s->cap * sizeof *s->list);
    }
    proc_t *p = &s->list[s->len++];
    memset(p, 0, sizeof *p);
    return p;
}

#if IS_LINUX
/* One pread at offset 0, for files the kernel generates whole on each read
 * (/proc/<pid>/{stat,io,status}): it returns everything that fits in buf, so
 * the extra pread that pread_all makes to see end of file would only return
 * 0. Zig's sys.preadOnce. */
static long pread_once(int fd, char *buf, size_t cap) {
    for (;;) {
        ssize_t r = pread(fd, buf, cap, 0);
        if (r >= 0) return (long)r;
        if (errno != EINTR) return -1;
    }
}

static long pread_all(int fd, char *buf, size_t cap) {
    size_t n = 0;
    while (n < cap) {
        ssize_t r = pread(fd, buf + n, cap - n, (off_t)n);
        if (r < 0) {
            if (errno == EINTR) continue;
            return -1;
        }
        if (r == 0) break;
        n += (size_t)r;
    }
    return (long)n;
}

/* A file under /proc: `once` for files generated whole on each read (see
 * pread_once); cmdline is read from the process's memory and reads to EOF. */
static long read_at(int dirfd, const char *path, char *buf, size_t cap, bool once) {
    if (dirfd < 0) return -1;
    int fd = openat(dirfd, path, O_RDONLY | O_CLOEXEC);
    if (fd < 0) return -1;
    long n = once ? pread_once(fd, buf, cap) : pread_all(fd, buf, cap);
    close(fd);
    return n;
}

/* /proc/<pid>/io through the fd kept for the same process (`old`), else a
 * fresh open. The fd is kept in *keep (within the fd budget) only for a
 * process seen before that used CPU, so idle processes do not each pin an
 * open file. A kept fd that fails is retried by a fresh open. As Zig's
 * Scanner.readIo. */
static long read_io(pscanner_t *s, prev_t *old, const char *name, int *keep, char *buf, size_t cap) {
    if (old && old->io_fd >= 0) {
        int fd = old->io_fd;
        old->io_fd = -1;
        long n = pread_once(fd, buf, cap);
        if (n >= 0) {
            *keep = fd;
            return n;
        }
        close(fd);
        if (s->open_fds) s->open_fds--;
    }
    char pb[48];
    if ((size_t)snprintf(pb, sizeof pb, "%s/io", name) >= sizeof pb) return -1;
    int fd = openat(s->proc_fd, pb, O_RDONLY | O_CLOEXEC);
    if (fd < 0) return -1;
    long n = pread_once(fd, buf, cap);
    if (n < 0) {
        close(fd);
        return -1;
    }
    if (old && s->open_fds < s->fd_budget) {
        *keep = fd;
        s->open_fds++;
    } else {
        close(fd);
    }
    return n;
}
#endif

#if IS_LINUX
static void scan_linux(pscanner_t *s, double dt, bool has_w, double cpu_w) {
    if (s->proc_fd < 0) return;
    DIR *dir = opendir(s->root);
    if (!dir) return;
    uint64_t total_dticks = 0;
    char buf[1024];
    struct dirent *de;
    while ((de = readdir(dir))) {
        const char *name = de->d_name;
        if (name[0] < '0' || name[0] > '9') continue;
        int32_t pid;
        if (!parse_i32(name, strlen(name), &pid)) continue;
        char pb[48];
        int fd = -1;
        long tn = -1;
        prev_t *o = pm_get(&s->prev, pid);
        if (o && o->stat_fd >= 0) {
            fd = o->stat_fd;
            o->stat_fd = -1;
            tn = pread_once(fd, buf, sizeof buf);
            if (tn < 0) {
                close(fd);
                if (s->open_fds) s->open_fds--;
                fd = -1;
            }
        }
        if (tn < 0) {
            if ((size_t)snprintf(pb, sizeof pb, "%s/stat", name) >= sizeof pb) continue;
            fd = openat(s->proc_fd, pb, O_RDONLY | O_CLOEXEC);
            if (fd < 0) continue;
            tn = pread_once(fd, buf, sizeof buf);
            if (tn < 0 || s->open_fds >= s->fd_budget) {
                close(fd);
                fd = -1;
            } else {
                s->open_fds++;
            }
        }
        stat_fields_t st;
        if (tn < 0) continue;
        if (!procs_parse_stat(buf, (size_t)tn, &st)) {
            if (fd >= 0) {
                close(fd);
                if (s->open_fds) s->open_fds--;
            }
            continue;
        }
        proc_t p;
        memset(&p, 0, sizeof p);
        p.pid = pid;
        p.has_mem = true;
        p.mem = st.rss_pages * s->page;
        proc_set_name(&p, st.comm.p, st.comm.n);
        prev_t old = {0};
        bool has_old = o != NULL;
        if (o) old = *o;
        bool same = has_old && old.start == st.start;
        prev_t np;
        memset(&np, 0, sizeof np);
        np.start = st.start;
        np.cpu = st.ticks;
        np.stat_fd = fd;
        np.io_fd = -1;
        if (same && dt > 0) {
            uint64_t dtk = st.ticks > old.cpu ? st.ticks - old.cpu : 0;
            total_dticks += dtk;
            p.has_cpu = true;
            p.cpu = (float)((double)dtk / 100.0 / dt * 100);
        }
        bool idle = same && st.ticks == old.cpu && !old.io_denied;
        if (idle) {
            np.has_rd = old.has_rd;
            np.rd = old.rd;
            np.has_wr = old.has_wr;
            np.wr = old.wr;
            np.io_denied = old.io_denied;
            np.io_fd = old.io_fd;
            o->io_fd = -1;
            if (dt > 0 && np.has_rd) {
                p.has_rd = p.has_wr = true;
                p.rd = p.wr = 0;
            }
        } else if (!(same && old.io_denied)) {
            char ib[512];
            long in = read_io(s, same ? o : NULL, name, &np.io_fd, ib, sizeof ib);
            if (in >= 0) {
                uint64_t io[2];
                if (procs_parse_io(ib, (size_t)in, io)) {
                    np.has_rd = np.has_wr = true;
                    np.rd = io[0];
                    np.wr = io[1];
                    if (same && dt > 0 && old.has_rd && old.has_wr) {
                        p.has_rd = p.has_wr = true;
                        p.rd = (double)(io[0] > old.rd ? io[0] - old.rd : 0) / dt;
                        p.wr = (double)(io[1] > old.wr ? io[1] - old.wr : 0) / dt;
                    }
                }
            } else {
                np.io_denied = true;
            }
        } else {
            np.io_denied = true;
        }
        pm_put(&s->next, pid, np);
        *push(s) = p;
    }
    closedir(dir);
    if (has_w && total_dticks > 0 && dt > 0) {
        for (size_t i = 0; i < s->len; i++) {
            proc_t *p = &s->list[i];
            prev_t *old = pm_get(&s->prev, p->pid), *cur = pm_get(&s->next, p->pid);
            if (!old || !cur || old->start != cur->start) continue;
            double share = (double)(cur->cpu > old->cpu ? cur->cpu - old->cpu : 0) / (double)total_dticks;
            p->has_watts = true;
            p->watts = (float)(share * cpu_w);
        }
    }
}
#endif

#if IS_MACOS
typedef struct {
    uint8_t uuid[16];
    uint64_t f[80];
} rusage_v6_t;

static void scan_mac(pscanner_t *s, double dt) {
    for (;;) {
        int need = proc_listallpids(NULL, 0);
        size_t want = (size_t)(need > 64 ? need : 64) + 64;
        if (s->npids < want) {
            s->npids = want + want / 4;
            s->pids = xrealloc(s->pids, s->npids * sizeof(int));
        }
        int n = proc_listallpids(s->pids, (int)(s->npids * sizeof(int)));
        if (n <= 0) return;
        if ((size_t)n < s->npids) {
            want = (size_t)n;
            for (size_t i = 0; i < want; i++) {
                int pid = s->pids[i];
                if (pid <= 0) continue;
                rusage_v6_t ri;
                bool energy_ok = true;
                if (proc_pid_rusage(pid, 6, (rusage_info_t *)&ri) != 0) {
                    energy_ok = false;
                    if (s->v6_ok || proc_pid_rusage(pid, 4, (rusage_info_t *)&ri) != 0) {
                        s->unreadable++;
                        continue;
                    }
                }
                if (energy_ok) s->v6_ok = true;
                uint64_t t = ri.f[0] + ri.f[1];
                if (t < ri.f[0]) t = UINT64_MAX;
                uint64_t cpu_ns = t * s->tb_num / s->tb_den;
                bool has_e = true;
                uint64_t energy = 0;
                if (energy_ok && ri.f[40] > 0) energy = ri.f[40];
                else if (ri.f[31] > 0) energy = ri.f[31];
                else has_e = false;
                proc_t p;
                memset(&p, 0, sizeof p);
                p.pid = pid;
                p.has_mem = true;
                p.mem = ri.f[7];
                prev_t np;
                memset(&np, 0, sizeof np);
                np.start = ri.f[8];
                np.cpu = cpu_ns;
                np.has_rd = np.has_wr = true;
                np.rd = ri.f[16];
                np.wr = ri.f[17];
                np.has_energy = has_e;
                np.energy = energy;
                np.stat_fd = np.io_fd = -1;
                prev_t *old = pm_get(&s->prev, pid);
                if (old && old->start == np.start && dt > 0) {
                    p.has_cpu = p.has_rd = p.has_wr = true;
                    p.cpu = (float)((double)(cpu_ns > old->cpu ? cpu_ns - old->cpu : 0) / 1e9 / dt * 100);
                    uint64_t r0 = old->has_rd ? old->rd : 0, w0 = old->has_wr ? old->wr : 0;
                    p.rd = (double)(np.rd > r0 ? np.rd - r0 : 0) / dt;
                    p.wr = (double)(np.wr > w0 ? np.wr - w0 : 0) / dt;
                    if (has_e && old->has_energy) {
                        p.has_watts = true;
                        p.watts = (float)((double)(energy > old->energy ? energy - old->energy : 0) / 1e9 / dt);
                    }
                }
                pm_put(&s->next, pid, np);
                *push(s) = p;
            }
            return;
        }
        /* full buffer: grow and ask again */
        s->npids = s->npids * 2;
        s->pids = xrealloc(s->pids, s->npids * sizeof(int));
    }
}

/* Run a program (no shell) and collect its stdout, waiting at most ms. */
static bool run_capture(char *const argv[], buf_t *out, uint64_t ms) {
    int p[2];
    if (pipe(p) != 0) return false;
    pid_t pid = fork();
    if (pid < 0) {
        close(p[0]);
        close(p[1]);
        return false;
    }
    if (pid == 0) {
        dup2(p[1], 1);
        int dn = open("/dev/null", O_RDWR);
        if (dn >= 0) {
            dup2(dn, 0);
            dup2(dn, 2);
        }
        char *envp[] = {NULL};
        execve(argv[0], argv, envp);
        _exit(127);
    }
    close(p[1]);
    uint64_t deadline = mono_ns() + ms * 1000000ULL;
    char b[8192];
    for (;;) {
        uint64_t now = mono_ns();
        if (now >= deadline) break;
        struct pollfd pfd = {p[0], POLLIN, 0};
        if (poll(&pfd, 1, (int)((deadline - now) / 1000000ULL + 1)) <= 0) break;
        ssize_t n = read(p[0], b, sizeof b);
        if (n <= 0) break;
        buf_bytes(out, b, (size_t)n);
        if (out->len > (4u << 20)) break;
    }
    close(p[0]);
    int st = 0;
    if (waitpid(pid, &st, WNOHANG) == 0) {
        kill(pid, SIGKILL);
        waitpid(pid, &st, 0);
    }
    return true;
}

static void sample_net(pscanner_t *s, uint64_t now_ns) {
    if (!s->net_ok) return;
    double dt = s->net_last_ns > 0 ? (double)(now_ns - s->net_last_ns) / 1e9 : 0;
    s->net_last_ns = now_ns;
    buf_t out = {0};
    char *argv[] = {"/usr/bin/nettop", "-P", "-L", "1", "-x", "-n", "-J", "bytes_in,bytes_out", NULL};
    if (!run_capture(argv, &out, 1500)) {
        buf_free(&out);
        return;
    }
    nmap_t cur = {0};
    nm_clear(&s->net_rates);
    lines_t it = lines_init((const char *)out.p, out.len);
    str_t line;
    while (lines_next(&it, &line)) {
        int32_t pid;
        uint64_t rx, tx;
        if (!procs_parse_nettop_line(line.p, line.n, &pid, &rx, &tx)) continue;
        nslot_t *c = nm_put(&cur, pid);
        c->u[0] = rx;
        c->u[1] = tx;
        nslot_t *p;
        if (dt > 0 && (p = nm_get(&s->net_prev, pid))) {
            nslot_t *r = nm_put(&s->net_rates, pid);
            r->v[0] = (double)(rx > p->u[0] ? rx - p->u[0] : 0) / dt;
            r->v[1] = (double)(tx > p->u[1] ? tx - p->u[1] : 0) / dt;
        }
    }
    buf_free(&out);
    free(s->net_prev.s);
    s->net_prev = cur;
}
#endif

#if IS_WINDOWS
typedef LONG (WINAPI *p_nt_query_fn)(ULONG, PVOID, ULONG, PULONG);
typedef struct {
    uint16_t length, max_length;
    uint16_t *buffer;
} p_unicode_str_t;
typedef struct {
    uint32_t next_entry_offset, number_of_threads;
    int64_t working_set_private_size;
    uint32_t hard_fault_count, number_of_threads_high_watermark;
    uint64_t cycle_time;
    int64_t create_time, user_time, kernel_time;
    p_unicode_str_t image_name;
    int32_t base_priority;
    uintptr_t unique_process_id, inherited_from_unique_process_id;
    uint32_t handle_count, session_id;
    uintptr_t unique_process_key;
    size_t peak_virtual_size, virtual_size;
    uint32_t page_fault_count;
    size_t peak_working_set_size, working_set_size;
    size_t quota_peak_paged_pool_usage, quota_paged_pool_usage;
    size_t quota_peak_non_paged_pool_usage, quota_non_paged_pool_usage;
    size_t pagefile_usage, peak_pagefile_usage, private_page_count;
    int64_t read_operation_count, write_operation_count, other_operation_count;
    int64_t read_transfer_count, write_transfer_count, other_transfer_count;
} p_win_proc_t;

static void scan_windows(pscanner_t *s, double dt) {
    static p_nt_query_fn ntq;
    static bool loaded;
    if (!loaded) {
        HMODULE h = GetModuleHandleA("ntdll.dll");
        if (h) ntq = (p_nt_query_fn)(void *)GetProcAddress(h, "NtQuerySystemInformation");
        loaded = true;
    }
    if (!ntq) return;
    if (s->args_len < 512 * 1024) {
        s->args_len = 512 * 1024;
        s->args_buf = xrealloc(s->args_buf, s->args_len);
    }
    bool ok = false;
    for (int attempt = 0; attempt < 5; attempt++) {
        ULONG ret = 0;
        LONG st = ntq(5u, s->args_buf, (ULONG)s->args_len, &ret);
        if (st == (LONG)0xC0000004L) {
            size_t want = ret > s->args_len ? (size_t)ret : s->args_len;
            s->args_len = want * 5 / 4 + 4096;
            s->args_buf = xrealloc(s->args_buf, s->args_len);
            continue;
        }
        ok = (st == 0);
        break;
    }
    if (!ok) return;
    size_t off = 0;
    for (;;) {
        if (off + sizeof(p_win_proc_t) > s->args_len) break;
        const p_win_proc_t *e = (const p_win_proc_t *)(const void *)(s->args_buf + off);
        int32_t pid = (int32_t)e->unique_process_id;
        if (pid > 0) {
            proc_t *p = push(s);
            p->pid = pid;
            p->has_mem = true;
            p->mem = e->working_set_private_size > 0 ? (uint64_t)e->working_set_private_size : (uint64_t)e->working_set_size;
            if (e->image_name.buffer && e->image_name.length > 0) {
                char nm[128];
                int nl = WideCharToMultiByte(CP_UTF8, 0, e->image_name.buffer, e->image_name.length / 2, nm,
                                             (int)sizeof nm - 1, NULL, NULL);
                if (nl > 0) proc_set_name(p, nm, (size_t)nl);
            }
            uint64_t start = (uint64_t)e->create_time;
            uint64_t cpu_ns = ((uint64_t)e->user_time + (uint64_t)e->kernel_time) * 100ULL;
            uint64_t rd = (uint64_t)e->read_transfer_count;
            uint64_t wr = (uint64_t)e->write_transfer_count;
            prev_t *old = pm_get(&s->prev, pid);
            if (old && old->start == start && dt > 0) {
                if (cpu_ns >= old->cpu) {
                    p->has_cpu = true;
                    p->cpu = (double)(cpu_ns - old->cpu) / 1e9 / dt * 100.0;
                }
                if (old->has_rd && old->has_wr) {
                    p->has_rd = p->has_wr = true;
                    p->rd = (double)(rd >= old->rd ? rd - old->rd : 0) / dt;
                    p->wr = (double)(wr >= old->wr ? wr - old->wr : 0) / dt;
                }
            }
            prev_t nw = {0};
            nw.start = start;
            nw.cpu = cpu_ns;
            nw.rd = rd;
            nw.wr = wr;
            nw.has_rd = nw.has_wr = true;
            nw.stat_fd = nw.io_fd = -1;
            pm_put(&s->next, pid, nw);
        }
        if (e->next_entry_offset == 0) break;
        off += e->next_entry_offset;
    }
}
#endif

void pscanner_scan(pscanner_t *s, uint64_t now_ns, bool has_cpu_w, double cpu_w) {
    double dt = s->last_ns > 0 && now_ns > s->last_ns ? (double)(now_ns - s->last_ns) / 1e9 : 0;
    s->len = 0;
    pm_clear(&s->next);
    s->unreadable = 0;
#if IS_LINUX
    scan_linux(s, dt, has_cpu_w, cpu_w);
#elif IS_MACOS
    (void)has_cpu_w;
    (void)cpu_w;
    scan_mac(s, dt);
#elif IS_WINDOWS
    (void)has_cpu_w;
    (void)cpu_w;
    scan_windows(s, dt);
#endif
    close_fds(s, &s->prev);
    pmap_t t = s->prev;
    s->prev = s->next;
    s->next = t;
    s->window_s = dt;
    s->last_ns = now_ns;
    s->period_ns = procs_next_period(s->period_ns, s->len + s->unreadable);
#if IS_MACOS
    if (now_ns < s->net_until_ns && now_ns - s->net_last_ns >= 4900ULL * 1000000ULL) sample_net(s, now_ns);
    if (s->net_rates.count > 0 && now_ns < s->net_until_ns) {
        for (size_t i = 0; i < s->len; i++) {
            nslot_t *r = nm_get(&s->net_rates, s->list[i].pid);
            if (!r) continue;
            s->list[i].has_rx = s->list[i].has_tx = true;
            s->list[i].rx = r->v[0];
            s->list[i].tx = r->v[1];
        }
    }
#endif
}

void pscanner_want_net(pscanner_t *s, uint64_t now_ns) {
#if IS_MACOS
    if (!s->net_ok) return;
    bool was = now_ns < s->net_until_ns;
    s->net_until_ns = now_ns + 10ULL * 1000000000ULL;
    if (!was) {
        s->net_last_ns = 0;
        sample_net(s, now_ns);
    }
#else
    (void)s;
    (void)now_ns;
#endif
}

void pscanner_write(pscanner_t *s, buf_t *out, int key, size_t n, bool args) {
    char kb[64], wb[64];
    pscanner_keys_text(s, kb, sizeof kb);
    buf_printf(out, "sort=%s\nkeys=%s\nenergy=%s\nprocs=%zu\nunreadable=%zu\nwindow=%s\ninterval=%llu\n\n",
               pkey_name(key), kb, s->energy_est ? "est" : "measured", s->len + s->unreadable, s->unreadable,
               zfmt(wb, sizeof wb, s->window_s, 2), (unsigned long long)(s->period_ns / 1000000000ULL));
    uint32_t *top;
    size_t k = procs_top_n(s->list, s->len, key, n < 500 ? n : 500, &top);
    char ab[512];
    for (size_t j = 0; j < k; j++) {
        proc_t *p = &s->list[top[j]];
        const char *user = "";
        size_t alen = 0;
#if IS_LINUX
        char pb[48], sb[2048];
        snprintf(pb, sizeof pb, "%d/status", (int)p->pid);
        long tn = read_at(s->proc_fd, pb, sb, sizeof sb, true);
        uint32_t uid;
        if (tn >= 0 && procs_parse_status_uid(sb, (size_t)tn, &uid)) user = user_name(s, uid);
        if (args) {
            char cb[512];
            snprintf(pb, sizeof pb, "%d/cmdline", (int)p->pid);
            long cn = read_at(s->proc_fd, pb, cb, sizeof cb, false);
            if (cn >= 0) alen = procs_cmdline(cb, (size_t)cn, ab, sizeof ab);
        }
#elif IS_MACOS
        char nb[64];
        int kn = proc_name(p->pid, nb, sizeof nb);
        if (kn > 0) proc_set_name(p, nb, (size_t)kn);
        struct proc_bsdshortinfo si;
        if (proc_pidinfo(p->pid, PROC_PIDT_SHORTBSDINFO, 0, &si, sizeof si) == (int)sizeof si) {
            user = user_name(s, si.pbsi_uid);
            if (p->name_len == 0) proc_set_name(p, si.pbsi_comm, strnlen(si.pbsi_comm, sizeof si.pbsi_comm));
        }
        if (args) {
            if (!s->args_buf) {
                s->args_len = 256 * 1024;
                s->args_buf = xmalloc(s->args_len);
            }
            size_t len = s->args_len;
            int mib[3] = {CTL_KERN, KERN_PROCARGS2, p->pid};
            if (sysctl(mib, 3, s->args_buf, &len, NULL, 0) == 0) alen = procs_args2(s->args_buf, len, ab, sizeof ab);
        }
#else
        (void)args;
#endif
        procs_write_row(out, p, user, ab, alen);
    }
    free(top);
}
