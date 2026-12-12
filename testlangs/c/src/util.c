#include "util.h"

#include "crc32.h"
#include "zigfmt.h"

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
#ifdef _WIN32
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <direct.h>
#include <io.h>
#else
#include <sys/file.h>
#endif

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

uint32_t crc32(const void *data, size_t n) { return crc32_s8(data, n); }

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

#ifdef _WIN32
void *vitals_memmem(const void *hay, size_t hlen, const void *needle, size_t nlen) {
    if (nlen == 0) return (void *)hay;
    if (hlen < nlen) return NULL;
    const uint8_t *h = (const uint8_t *)hay, *nd = (const uint8_t *)needle;
    size_t lim = hlen - nlen + 1;
    for (size_t i = 0; i < lim; i++) {
        if (h[i] == nd[0] && (nlen == 1 || memcmp(h + i + 1, nd + 1, nlen - 1) == 0)) return (void *)(h + i);
    }
    return NULL;
}
#endif

int read_file(const char *path, size_t max, buf_t *out) {
    int fd = open(path, O_RDONLY | O_CLOEXEC | O_BIN);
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
    int fd = open(path, O_RDONLY | O_CLOEXEC | O_BIN);
    if (fd < 0) return NULL;
    size_t n = 0;
    while (n + 1 < cap) {
#ifdef _WIN32
        ssize_t r = read(fd, buf + n, (unsigned)(cap - 1 - n));
#else
        ssize_t r = pread(fd, buf + n, cap - 1 - n, (off_t)n);
#endif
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
#ifdef _WIN32
        unsigned chunk = n > 0x40000000u ? 0x40000000u : (unsigned)n;
        ssize_t r = write(fd, b, chunk);
#else
        ssize_t r = write(fd, b, n);
#endif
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
#ifdef _WIN32
    return _commit(fd);
#elif defined(__APPLE__)
    if (fcntl(fd, F_FULLFSYNC) == 0) return 0;
    return fsync(fd);
#else
    return fsync(fd);
#endif
}

void fsync_dir(const char *dir) {
#ifdef _WIN32
    (void)dir;
#else
    int fd = open(dir, O_RDONLY | O_CLOEXEC | O_DIRECTORY);
    if (fd < 0) return;
    fsync_full(fd);
    close(fd);
#endif
}

int rename_atomic(const char *src, const char *dst) {
#ifdef _WIN32
    wchar_t ws[1024], wd[1024];
    int ls = MultiByteToWideChar(CP_UTF8, 0, src, -1, ws, (int)ARRAY_LEN(ws));
    int ld = MultiByteToWideChar(CP_UTF8, 0, dst, -1, wd, (int)ARRAY_LEN(wd));
    if (ls <= 0 || ld <= 0) return -ENAMETOOLONG;
    if (MoveFileExW(ws, wd, MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH)) return 0;
    DWORD e = GetLastError();
    if (e == ERROR_FILE_NOT_FOUND || e == ERROR_PATH_NOT_FOUND) return -ENOENT;
    if (e == ERROR_ACCESS_DENIED || e == ERROR_SHARING_VIOLATION) return -EACCES;
    return -EIO;
#else
    return rename(src, dst) == 0 ? 0 : -errno;
#endif
}

int lock_file_nb(int fd) {
#ifdef _WIN32
    HANDLE h = (HANDLE)_get_osfhandle(fd);
    if (h == INVALID_HANDLE_VALUE) return -1;
    OVERLAPPED ov;
    memset(&ov, 0, sizeof ov);
    return LockFileEx(h, LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY, 0, 1, 0, &ov) ? 0 : -1;
#else
    return flock(fd, LOCK_EX | LOCK_NB) == 0 ? 0 : -1;
#endif
}

int write_atomic(const char *dir, const char *name, const void *p, size_t n) {
    char tmp[1024], fin[1024];
    if ((size_t)snprintf(tmp, sizeof tmp, "%s/.tmp-%s", dir, name) >= sizeof tmp) return -ENAMETOOLONG;
    if ((size_t)snprintf(fin, sizeof fin, "%s/%s", dir, name) >= sizeof fin) return -ENAMETOOLONG;
    int fd = open(tmp, O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC | O_BIN, 0600);
    if (fd < 0) return -errno;
    int rc = write_all(fd, p, n);
    if (rc == 0 && fsync_full(fd) != 0) rc = -errno;
    close(fd);
    if (rc == 0) rc = rename_atomic(tmp, fin);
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
#ifdef _WIN32
        if (i == n || path[i] == '/' || path[i] == '\\') {
            if (i == 2 && path[1] == ':') continue;
            if (i == 1 && (path[0] == '/' || path[0] == '\\')) continue;
            memcpy(buf, path, i);
            buf[i] = 0;
            if (_mkdir(buf) != 0 && errno != EEXIST) return -errno;
        }
#else
        if (i == n || path[i] == '/') {
            memcpy(buf, path, i);
            buf[i] = 0;
            if (mkdir(buf, 0700) != 0 && errno != EEXIST) return -errno;
        }
#endif
    }
    return 0;
}

const char *tmp_dir(void) {
#ifdef _WIN32
    const char *v = getenv("TEMP");
    if (v && *v) return v;
    v = getenv("TMP");
    if (v && *v) return v;
    v = getenv("TMPDIR");
    if (v && *v) return v;
    return ".";
#else
    return getenv_or("TMPDIR", "/tmp");
#endif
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

#ifdef _WIN32
int64_t now_ns(void) {
    FILETIME ft;
    GetSystemTimePreciseAsFileTime(&ft);
    uint64_t t = ((uint64_t)ft.dwHighDateTime << 32) | ft.dwLowDateTime;
    const uint64_t epoch_100ns = 116444736000000000ULL;
    return t >= epoch_100ns ? (int64_t)((t - epoch_100ns) * 100ULL) : 0;
}

int64_t now_s(void) { return now_ns() / 1000000000LL; }

uint64_t mono_ns(void) {
    static LARGE_INTEGER freq;
    if (freq.QuadPart == 0) QueryPerformanceFrequency(&freq);
    LARGE_INTEGER cnt;
    QueryPerformanceCounter(&cnt);
    uint64_t q = (uint64_t)cnt.QuadPart;
    uint64_t f = (uint64_t)freq.QuadPart;
    return (q / f) * 1000000000ULL + ((q % f) * 1000000000ULL) / f;
}

void sleep_ms(uint64_t ms) {
    while (ms > 0) {
        DWORD d = ms > 0x7fffffffULL ? 0x7fffffffU : (DWORD)ms;
        Sleep(d);
        ms -= d;
    }
}
#else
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
#endif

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
    int64_t ct = t < lo ? lo : t > hi ? hi : t;
    memset(tm, 0, sizeof *tm);
#ifdef _WIN32
    /* UCRT localtime_s accepts 1970-01-01 .. 3000-12-31; fall back to UTC
     * civil calendar arithmetic outside that window. */
    if (ct >= 86400 && ct <= INT64_C(32535215999) - 86400) {
        time_t tt = (time_t)ct;
        if (localtime_s(tm, &tt) == 0) return;
    }
    int64_t days = div_floor(ct, 86400);
    int64_t rem = ct - days * 86400;
    int64_t z = days + 719468;
    int64_t era = (z >= 0 ? z : z - 146096) / 146097;
    int64_t doe = z - era * 146097;
    int64_t yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    int64_t y = yoe + era * 400;
    int64_t doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    int64_t mp = (5 * doy + 2) / 153;
    int64_t d = doy - (153 * mp + 2) / 5 + 1;
    int64_t m = mp + (mp < 10 ? 3 : -9);
    y += (m <= 2);
    tm->tm_year = (int)(y - 1900);
    tm->tm_mon = (int)(m - 1);
    tm->tm_mday = (int)d;
    tm->tm_hour = (int)(rem / 3600);
    tm->tm_min = (int)((rem % 3600) / 60);
    tm->tm_sec = (int)(rem % 60);
#else
    time_t tt = (time_t)ct;
    localtime_r(&tt, tm);
#endif
}

void fmt_local(char *buf, size_t cap, int64_t t) {
    struct tm tm;
    local_tm(t, &tm);
    snprintf(buf, cap, "%04d-%02d-%02d %02d:%02d", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min);
}

const char *hostname_short(char *buf, size_t cap) {
#ifdef _WIN32
    DWORD sz = (DWORD)cap;
    if (!GetComputerNameA(buf, &sz)) return "localhost";
    buf[cap - 1] = 0;
#else
    if (gethostname(buf, cap) != 0) return "localhost";
    buf[cap - 1] = 0;
#endif
    char *dot = strchr(buf, '.');
    if (dot) *dot = 0;
    return buf;
}

const char *getenv_or(const char *name, const char *dflt) {
    const char *v = getenv(name);
    return v ? v : dflt;
}

char *home_path(const char *rel) {
#ifdef _WIN32
    const char *h = getenv("USERPROFILE");
    if (!h || !*h) h = getenv("HOME");
    if (!h || !*h) h = tmp_dir();
    return xasprintf("%s/%s", h, rel);
#else
    return xasprintf("%s/%s", getenv_or("HOME", "/tmp"), rel);
#endif
}

/* ------------------------------------------------------------ formatting */

char *zfmt(char *buf, size_t cap, double v, int prec) {
    zig_fmt(buf, cap, v, prec);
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

static char obuf[65536]; /* 64 KiB, as every port */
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

char *out_room(size_t n) {
    if (n > sizeof obuf - olen) out_flush();
    return obuf + olen;
}

void out_commit(size_t k) { olen += k; }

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
