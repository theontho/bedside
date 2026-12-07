#include "util.h"

#include <ctype.h>
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <math.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>

/* ------------------------------------------------------------ memory */

static void oom(void) {
    static const char msg[] = "vitals: out of memory\n";
    (void)!write(2, msg, sizeof msg - 1);
    abort();
}

void *xmalloc(size_t n) {
    void *p = malloc(n ? n : 1);
    if (!p) oom();
    return p;
}

void *xcalloc(size_t n, size_t sz) {
    void *p = calloc(n ? n : 1, sz ? sz : 1);
    if (!p) oom();
    return p;
}

void *xrealloc(void *p, size_t n) {
    void *q = realloc(p, n ? n : 1);
    if (!q) oom();
    return q;
}

char *xstrdup(const char *s) { return xstrndup(s, strlen(s)); }

char *xstrndup(const char *s, size_t n) {
    char *p = xmalloc(n + 1);
    memcpy(p, s, n);
    p[n] = 0;
    return p;
}

char *xasprintf(const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    buf_t b = {0};
    buf_vprintf(&b, fmt, ap);
    va_end(ap);
    buf_byte(&b, 0);
    return (char *)b.p;
}

bool str_eq(str_t a, str_t b) { return a.n == b.n && (a.n == 0 || memcmp(a.p, b.p, a.n) == 0); }
bool str_eqc(str_t a, const char *b) { return str_eq(a, str_c(b)); }
bool starts_with(const char *s, const char *prefix) { return strncmp(s, prefix, strlen(prefix)) == 0; }
bool ends_with(const char *s, const char *suffix) {
    size_t a = strlen(s), b = strlen(suffix);
    return a >= b && memcmp(s + a - b, suffix, b) == 0;
}

/* ------------------------------------------------------------ buffers */

void buf_reserve(buf_t *b, size_t extra) {
    if (b->cap - b->len >= extra) return;
    size_t want = b->len + extra;
    if (want < b->len) oom();
    size_t cap = b->cap ? b->cap : 64;
    while (cap < want) cap = cap > SIZE_MAX / 2 ? want : cap * 2;
    b->p = xrealloc(b->p, cap);
    b->cap = cap;
}

void buf_free(buf_t *b) {
    free(b->p);
    b->p = NULL;
    b->len = b->cap = 0;
}

void buf_byte(buf_t *b, uint8_t v) {
    buf_reserve(b, 1);
    b->p[b->len++] = v;
}

void buf_bytes(buf_t *b, const void *p, size_t n) {
    if (!n) return;
    buf_reserve(b, n);
    memcpy(b->p + b->len, p, n);
    b->len += n;
}

void buf_cstr(buf_t *b, const char *s) { buf_bytes(b, s, strlen(s)); }

void buf_varint(buf_t *b, uint64_t v) {
    buf_reserve(b, 10);
    while (v >= 0x80) {
        b->p[b->len++] = (uint8_t)(v | 0x80);
        v >>= 7;
    }
    b->p[b->len++] = (uint8_t)v;
}

void buf_svarint(buf_t *b, int64_t v) { buf_varint(b, zigzag(v)); }

void buf_u16(buf_t *b, uint16_t v) {
    uint8_t t[2] = {(uint8_t)v, (uint8_t)(v >> 8)};
    buf_bytes(b, t, 2);
}

void buf_u32(buf_t *b, uint32_t v) {
    uint8_t t[4];
    wr_le32(t, v);
    buf_bytes(b, t, 4);
}

void buf_u64(buf_t *b, uint64_t v) {
    uint8_t t[8];
    wr_le64(t, v);
    buf_bytes(b, t, 8);
}

void buf_str(buf_t *b, const void *s, size_t n) {
    buf_varint(b, n);
    buf_bytes(b, s, n);
}

void buf_vprintf(buf_t *b, const char *fmt, va_list ap) {
    va_list ap2;
    va_copy(ap2, ap);
    int n = vsnprintf(NULL, 0, fmt, ap2);
    va_end(ap2);
    if (n < 0) return;
    buf_reserve(b, (size_t)n + 1);
    vsnprintf((char *)b->p + b->len, (size_t)n + 1, fmt, ap);
    b->len += (size_t)n;
}

void buf_printf(buf_t *b, const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    buf_vprintf(b, fmt, ap);
    va_end(ap);
}

void buf_swap(buf_t *a, buf_t *b) {
    buf_t t = *a;
    *a = *b;
    *b = t;
}

/* ------------------------------------------------------------ reader */

int rd_byte(rd_t *r, uint8_t *out) {
    if (r->pos >= r->len) return -1;
    *out = r->p[r->pos++];
    return 0;
}

int rd_take(rd_t *r, size_t n, const uint8_t **out) {
    if (n > rd_rest(r)) return -1;
    *out = r->p + r->pos;
    r->pos += n;
    return 0;
}

int rd_varint(rd_t *r, uint64_t *out) {
    uint64_t v = 0;
    unsigned shift = 0;
    for (;;) {
        uint8_t b;
        if (rd_byte(r, &b)) return -1;
        if (shift == 63 && b > 1) return -1;
        v |= (uint64_t)(b & 0x7f) << shift;
        if (!(b & 0x80)) {
            *out = v;
            return 0;
        }
        shift += 7;
        if (shift > 63) return -1;
    }
}

int rd_svarint(rd_t *r, int64_t *out) {
    uint64_t u;
    if (rd_varint(r, &u)) return -1;
    *out = unzigzag(u);
    return 0;
}

int rd_u16(rd_t *r, uint16_t *out) {
    const uint8_t *p;
    if (rd_take(r, 2, &p)) return -1;
    *out = rd_le16(p);
    return 0;
}

int rd_u32(rd_t *r, uint32_t *out) {
    const uint8_t *p;
    if (rd_take(r, 4, &p)) return -1;
    *out = rd_le32(p);
    return 0;
}

int rd_u64(rd_t *r, uint64_t *out) {
    const uint8_t *p;
    if (rd_take(r, 8, &p)) return -1;
    *out = rd_le64(p);
    return 0;
}

int rd_i32(rd_t *r, int32_t *out) {
    uint32_t u;
    if (rd_u32(r, &u)) return -1;
    *out = (int32_t)u;
    return 0;
}

int rd_i64(rd_t *r, int64_t *out) {
    uint64_t u;
    if (rd_u64(r, &u)) return -1;
    *out = (int64_t)u;
    return 0;
}

int rd_str(rd_t *r, str_t *out) {
    uint64_t n;
    const uint8_t *p;
    if (rd_varint(r, &n) || n > rd_rest(r) || rd_take(r, (size_t)n, &p)) return -1;
    out->p = (const char *)p;
    out->n = (size_t)n;
    return 0;
}

int rd_str16(rd_t *r, str_t *out) {
    uint16_t n;
    const uint8_t *p;
    if (rd_u16(r, &n) || rd_take(r, n, &p)) return -1;
    out->p = (const char *)p;
    out->n = n;
    return 0;
}

/* ------------------------------------------------------------ crc32 */

static uint32_t crc_table[256];
static bool crc_ready;

static void crc_init(void) {
    for (uint32_t i = 0; i < 256; i++) {
        uint32_t c = i;
        for (int k = 0; k < 8; k++) c = (c & 1) ? 0xEDB88320u ^ (c >> 1) : c >> 1;
        crc_table[i] = c;
    }
    crc_ready = true;
}

uint32_t crc32(const void *data, size_t n) {
    if (!crc_ready) crc_init();
    const uint8_t *p = data;
    uint32_t c = 0xFFFFFFFFu;
    for (size_t i = 0; i < n; i++) c = crc_table[(c ^ p[i]) & 0xff] ^ (c >> 8);
    return c ^ 0xFFFFFFFFu;
}

size_t utf8_prefix(const char *s, size_t len, size_t max) {
    if (len <= max) return len;
    size_t n = max;
    while (n > 0 && ((uint8_t)s[n] & 0xC0) == 0x80) n--;
    return n;
}

int64_t f2i(double x) {
    if (isnan(x)) return 0;
    x = round(x);
    if (x >= 9223372036854775807.0) return INT64_MAX;
    if (x <= -9223372036854775808.0) return INT64_MIN;
    return (int64_t)x;
}

/* ------------------------------------------------------------ files */

int read_file(const char *path, size_t max, buf_t *out) {
    int fd = open(path, O_RDONLY | O_CLOEXEC);
    if (fd < 0) return -errno;
    out->len = 0;
    for (;;) {
        buf_reserve(out, 65536);
        ssize_t r = read(fd, out->p + out->len, out->cap - out->len);
        if (r < 0) {
            if (errno == EINTR) continue;
            int e = errno;
            close(fd);
            return -e;
        }
        if (r == 0) break;
        out->len += (size_t)r;
        if (out->len > max) {
            close(fd);
            return -EFBIG;
        }
    }
    close(fd);
    return 0;
}

char *read_small(const char *path, char *buf, size_t cap) {
    int fd = open(path, O_RDONLY | O_CLOEXEC);
    if (fd < 0) return NULL;
    size_t n = 0;
    while (n + 1 < cap) {
        ssize_t r = pread(fd, buf + n, cap - 1 - n, (off_t)n);
        if (r < 0) {
            if (errno == EINTR) continue;
            close(fd);
            return NULL;
        }
        if (r == 0) break;
        n += (size_t)r;
    }
    close(fd);
    buf[n] = 0;
    while (n > 0 && strchr(" \t\r\n", buf[n - 1])) buf[--n] = 0;
    char *s = buf;
    while (*s && strchr(" \t\r\n", *s)) s++;
    return s;
}

int write_all(int fd, const void *p, size_t n) {
    const uint8_t *b = p;
    while (n > 0) {
        ssize_t r = write(fd, b, n);
        if (r < 0) {
            if (errno == EINTR) continue;
            return -errno;
        }
        b += r;
        n -= (size_t)r;
    }
    return 0;
}

int fsync_full(int fd) {
#ifdef __APPLE__
    if (fcntl(fd, F_FULLFSYNC) == 0) return 0;
#endif
    return fsync(fd);
}

void fsync_dir(const char *dir) {
    int fd = open(dir, O_RDONLY | O_CLOEXEC | O_DIRECTORY);
    if (fd < 0) return;
    fsync_full(fd);
    close(fd);
}

int write_atomic(const char *dir, const char *name, const void *p, size_t n) {
    char tmp[1024], fin[1024];
    if ((size_t)snprintf(tmp, sizeof tmp, "%s/.tmp-%s", dir, name) >= sizeof tmp) return -ENAMETOOLONG;
    if ((size_t)snprintf(fin, sizeof fin, "%s/%s", dir, name) >= sizeof fin) return -ENAMETOOLONG;
    int fd = open(tmp, O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC, 0600);
    if (fd < 0) return -errno;
    int rc = write_all(fd, p, n);
    if (rc == 0 && fsync_full(fd) != 0) rc = -errno;
    close(fd);
    if (rc == 0 && rename(tmp, fin) != 0) rc = -errno;
    if (rc != 0) {
        unlink(tmp);
        return rc;
    }
    fsync_dir(dir);
    return 0;
}

int mkdirp(const char *path) {
    char buf[1024];
    size_t n = strlen(path);
    if (n >= sizeof buf) return -ENAMETOOLONG;
    for (size_t i = 1; i <= n; i++) {
        if (i == n || path[i] == '/') {
            memcpy(buf, path, i);
            buf[i] = 0;
            if (mkdir(buf, 0700) != 0 && errno != EEXIST) return -errno;
        }
    }
    return 0;
}

bool path_exists(const char *path) { return access(path, F_OK) == 0; }

int64_t file_size(const char *path) {
    struct stat st;
    if (stat(path, &st) != 0) return -1;
    return (int64_t)st.st_size;
}

void strv_pushn(strv_t *s, const char *x, size_t n) {
    if (s->n == s->cap) {
        s->cap = s->cap ? s->cap * 2 : 16;
        s->v = xrealloc(s->v, s->cap * sizeof *s->v);
    }
    s->v[s->n++] = xstrndup(x, n);
}

void strv_push(strv_t *s, const char *x) { strv_pushn(s, x, strlen(x)); }

void strv_free(strv_t *s) {
    for (size_t i = 0; i < s->n; i++) free(s->v[i]);
    free(s->v);
    s->v = NULL;
    s->n = s->cap = 0;
}

int list_dir(const char *path, strv_t *out) {
    DIR *d = opendir(path);
    if (!d) return -1;
    struct dirent *e;
    while ((e = readdir(d))) {
        if (!strcmp(e->d_name, ".") || !strcmp(e->d_name, "..")) continue;
        strv_push(out, e->d_name);
    }
    closedir(d);
    return 0;
}

/* ------------------------------------------------------------ time */

int64_t now_s(void) {
    struct timespec ts;
    clock_gettime(CLOCK_REALTIME, &ts);
    return (int64_t)ts.tv_sec;
}

int64_t now_ns(void) {
    struct timespec ts;
    clock_gettime(CLOCK_REALTIME, &ts);
    return (int64_t)ts.tv_sec * 1000000000LL + ts.tv_nsec;
}

uint64_t mono_ns(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000000000ULL + (uint64_t)ts.tv_nsec;
}

void sleep_ms(uint64_t ms) {
    struct timespec ts = {(time_t)(ms / 1000), (long)((ms % 1000) * 1000000)};
    while (nanosleep(&ts, &ts) != 0 && errno == EINTR) {
    }
}

int64_t parse_duration(const char *s) {
    size_t i = 0;
    while (s[i] >= '0' && s[i] <= '9') i++;
    if (i == 0) return -1;
    int64_t n = 0;
    for (size_t k = 0; k < i; k++) {
        if (n > (INT64_MAX - (s[k] - '0')) / 10) return -1;
        n = n * 10 + (s[k] - '0');
    }
    const char *u = s + i;
    int64_t mult;
    if (!*u || !strcmp(u, "s")) mult = 1;
    else if (!strcmp(u, "m") || !strcmp(u, "min")) mult = 60;
    else if (!strcmp(u, "h")) mult = 3600;
    else if (!strcmp(u, "d")) mult = 86400;
    else if (!strcmp(u, "w")) mult = 7 * 86400;
    else if (!strcmp(u, "mo")) mult = 30 * 86400;
    else if (!strcmp(u, "y")) mult = 365 * 86400;
    else return -1;
    if (n > INT64_MAX / mult) return -1;
    return n * mult;
}

static bool num_field(const char *s, int n, int *out) {
    int v = 0;
    for (int i = 0; i < n; i++) {
        if (s[i] < '0' || s[i] > '9') return false;
        v = v * 10 + (s[i] - '0');
    }
    *out = v;
    return true;
}

bool parse_time(const char *s, int64_t now, int64_t *out) {
    int64_t d = parse_duration(s);
    if (d >= 0) {
        if (!strpbrk(s, "smhdwy") && d > 1000000000) *out = d;
        else *out = now - d;
        return true;
    }
    size_t len = strlen(s);
    if (len < 10 || s[4] != '-' || s[7] != '-') return false;
    struct tm tm;
    memset(&tm, 0, sizeof tm);
    int y, m, dd;
    if (!num_field(s, 4, &y) || !num_field(s + 5, 2, &m) || !num_field(s + 8, 2, &dd)) return false;
    tm.tm_year = y - 1900;
    tm.tm_mon = m - 1;
    tm.tm_mday = dd;
    tm.tm_isdst = -1;
    if (len >= 16 && (s[10] == 'T' || s[10] == ' ')) {
        if (!num_field(s + 11, 2, &tm.tm_hour) || !num_field(s + 14, 2, &tm.tm_min)) return false;
        if (len >= 19 && !num_field(s + 17, 2, &tm.tm_sec)) tm.tm_sec = 0;
    }
    *out = (int64_t)mktime(&tm);
    return true;
}

void local_tm(int64_t t, struct tm *tm) {
    /* years 0..9999 only: times can come from another host or from disk */
    const int64_t lo = INT64_C(-62167219200) + 86400, hi = INT64_C(253402300799) - 86400;
    time_t tt = (time_t)(t < lo ? lo : t > hi ? hi : t);
    memset(tm, 0, sizeof *tm);
    localtime_r(&tt, tm);
}

void fmt_local(char *buf, size_t cap, int64_t t) {
    struct tm tm;
    local_tm(t, &tm);
    snprintf(buf, cap, "%04d-%02d-%02d %02d:%02d", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min);
}

const char *hostname_short(char *buf, size_t cap) {
    if (gethostname(buf, cap) != 0) return "localhost";
    buf[cap - 1] = 0;
    char *dot = strchr(buf, '.');
    if (dot) *dot = 0;
    return buf;
}

const char *getenv_or(const char *name, const char *dflt) {
    const char *v = getenv(name);
    return v ? v : dflt;
}

char *home_path(const char *rel) { return xasprintf("%s/%s", getenv_or("HOME", "/tmp"), rel); }

/* ------------------------------------------------------------ formatting */

/* Shortest decimal digits that round-trip (what Ryu gives Zig). */
static void shortest(double v, uint64_t *mant, int *exp10) {
    char tmp[40];
    for (int p = 0; p < 17; p++) {
        snprintf(tmp, sizeof tmp, "%.*e", p, v);
        if (strtod(tmp, NULL) == v || p == 16) break;
    }
    /* tmp is d.ddddde[+-]XX */
    uint64_t m = 0;
    int nd = 0;
    char *s = tmp;
    for (; *s && *s != 'e'; s++) {
        if (*s >= '0' && *s <= '9') {
            m = m * 10 + (uint64_t)(*s - '0');
            nd++;
        }
    }
    int e = atoi(s + 1);
    /* drop trailing zeros */
    while (m != 0 && m % 10 == 0) {
        m /= 10;
        nd--;
    }
    if (m == 0) {
        *mant = 0;
        *exp10 = 0;
        return;
    }
    *mant = m;
    *exp10 = e - (nd - 1);
}

static unsigned dec_len(uint64_t v) {
    unsigned n = 1;
    while (v >= 10) {
        v /= 10;
        n++;
    }
    return n;
}

static bool pow10ish(uint64_t n) {
    while (n != 0) {
        if (n % 10 != 0) return false;
        n /= 10;
    }
    return true;
}

char *zfmt(char *buf, size_t cap, double v, int prec) {
    if (isnan(v)) {
        snprintf(buf, cap, "%snan", signbit(v) ? "-" : "");
        return buf;
    }
    if (isinf(v)) {
        snprintf(buf, cap, "%sinf", v < 0 ? "-" : "");
        return buf;
    }
    bool neg = signbit(v);
    uint64_t m;
    int e;
    shortest(fabs(v), &m, &e);
    unsigned olen = dec_len(m);
    if (prec >= 0) {
        size_t round_digit = 0;
        if (e > 0) {
            round_digit = (olen - 1) + (size_t)prec + (size_t)e;
        } else {
            size_t min_exp = (size_t)(-e);
            if ((size_t)prec + olen > min_exp) round_digit = (size_t)prec + olen - min_exp;
        }
        if (round_digit < olen) {
            for (size_t i = round_digit + 1; i < olen; i++) {
                m /= 10;
                e++;
            }
            if (m % 10 >= 5) {
                m = m / 10 + 1;
                e++;
                if (pow10ish(m)) {
                    m /= 10;
                    e++;
                }
            } else {
                /* Zig keeps the rounding digit when not rounding up */
            }
        }
        olen = dec_len(m);
    }
    char digits[32];
    snprintf(digits, sizeof digits, "%llu", (unsigned long long)m);
    /* Zig writes exactly olen digits of the (possibly rounded) mantissa */
    buf_t b = {0};
    if (neg) buf_byte(&b, '-');
    int dp = e + (int)olen;
    if (dp <= 0) {
        buf_cstr(&b, "0.");
        size_t dpi = b.len;
        for (int i = 0; i < -dp; i++) buf_byte(&b, '0');
        buf_bytes(&b, digits, olen);
        if (prec >= 0) {
            size_t written = b.len - dpi;
            for (size_t i = written; i < (size_t)prec; i++) buf_byte(&b, '0');
            b.len = dpi + (size_t)prec - (prec == 0);
        }
    } else if ((unsigned)dp >= olen) {
        buf_bytes(&b, digits, olen);
        for (unsigned i = olen; i < (unsigned)dp; i++) buf_byte(&b, '0');
        if (prec > 0) {
            buf_byte(&b, '.');
            for (int i = 0; i < prec; i++) buf_byte(&b, '0');
        }
    } else {
        buf_bytes(&b, digits, (size_t)dp);
        buf_byte(&b, '.');
        size_t dpi = b.len;
        buf_bytes(&b, digits + dp, olen - (unsigned)dp);
        if (prec >= 0) {
            size_t written = olen - (unsigned)dp;
            for (size_t i = written; i < (size_t)prec; i++) buf_byte(&b, '0');
            b.len = dpi + (size_t)prec - (prec == 0);
        }
    }
    size_t n = b.len < cap - 1 ? b.len : cap - 1;
    memcpy(buf, b.p, n);
    buf[n] = 0;
    buf_free(&b);
    return buf;
}

void human_bytes(char *buf, size_t cap, double n) {
    static const char *units[] = {"B", "KiB", "MiB", "GiB", "TiB"};
    double v = n;
    size_t i = 0;
    while (fabs(v) >= 1024 && i + 1 < ARRAY_LEN(units)) {
        v /= 1024;
        i++;
    }
    char t[64];
    if (i == 0) snprintf(buf, cap, "%s B", zfmt(t, sizeof t, v, 0));
    else snprintf(buf, cap, "%s %s", zfmt(t, sizeof t, v, 1), units[i]);
}

/* ------------------------------------------------------------ stdout */

static char obuf[8192];
static size_t olen;

void out_flush(void) {
    write_all(1, obuf, olen);
    olen = 0;
}

void out_write(const void *p, size_t n) {
    if (n > sizeof obuf - olen) out_flush();
    if (n > sizeof obuf) {
        write_all(1, p, n);
        return;
    }
    memcpy(obuf + olen, p, n);
    olen += n;
}

void out_str(const char *s) { out_write(s, strlen(s)); }

void out_printf(const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    buf_t b = {0};
    buf_vprintf(&b, fmt, ap);
    va_end(ap);
    out_write(b.p, b.len);
    buf_free(&b);
}

void out_pad(const char *s, int width, char align) {
    int n = (int)strlen(s);
    if (align == '>')
        for (int i = n; i < width; i++) out_write(" ", 1);
    out_write(s, (size_t)n);
    if (align == '<')
        for (int i = n; i < width; i++) out_write(" ", 1);
}

void eprint(const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    buf_t b = {0};
    buf_vprintf(&b, fmt, ap);
    va_end(ap);
    write_all(2, b.p, b.len);
    buf_free(&b);
}

long long zparse_uint(const char *s, size_t n, unsigned long long max) {
    bool neg = false;
    if (n > 0 && (s[0] == '+' || s[0] == '-')) {
        neg = s[0] == '-';
        s++;
        n--;
    }
    if (n == 0 || s[0] == '_' || s[n - 1] == '_') return -1;
    unsigned long long v = 0;
    for (size_t i = 0; i < n; i++) {
        if (s[i] == '_') continue;
        if (s[i] < '0' || s[i] > '9') return -1;
        unsigned d = (unsigned)(s[i] - '0');
        if (v > (max - d) / 10 || d > max) return -1;
        v = v * 10 + d;
    }
    if (neg && v != 0) return -1;
    return (long long)v;
}
