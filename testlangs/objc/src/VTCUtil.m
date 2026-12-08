// Plain-C helpers shared with vitals-c's module shapes (see VTCUtil.h).
#import "VTCUtil.h"

#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <unistd.h>

static void oom(void) {
    fputs("vitals: out of memory\n", stderr);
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

void buf_u16(buf_t *b, uint16_t v) {
    uint8_t t[2] = {(uint8_t)v, (uint8_t)(v >> 8)};
    buf_bytes(b, t, 2);
}

void buf_u32(buf_t *b, uint32_t v) {
    uint8_t t[4];
    vt_put_le32(t, v);
    buf_bytes(b, t, 4);
}

void buf_u64(buf_t *b, uint64_t v) {
    buf_u32(b, (uint32_t)v);
    buf_u32(b, (uint32_t)(v >> 32));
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

NSData *buf_data(const buf_t *b) { return b->len ? [NSData dataWithBytes:b->p length:b->len] : [NSData data]; }

bool parse_u64(const char *s, size_t n, uint64_t *out) {
    size_t i = 0;
    if (n > 0 && s[0] == '+') i = 1;
    if (i == n) return false;
    uint64_t v = 0;
    for (; i < n; i++) {
        if (s[i] < '0' || s[i] > '9') return false;
        if (v > (UINT64_MAX - (uint64_t)(s[i] - '0')) / 10) return false;
        v = v * 10 + (uint64_t)(s[i] - '0');
    }
    *out = v;
    return true;
}

bool parse_f64(const char *s, size_t n, double *out) {
    char tmp[64];
    if (n == 0 || n >= sizeof tmp) return false;
    memcpy(tmp, s, n);
    tmp[n] = 0;
    if (tmp[0] == ' ' || tmp[0] == '\t' || tmp[0] == '\n' || tmp[0] == '\r' || tmp[0] == '\v' || tmp[0] == '\f') return false;
    char *e;
    double v = strtod(tmp, &e);
    if (*e) return false;
    *out = v;
    return true;
}

bool lines_next(lines_t *l, str_t *line) {
    if (l->done) return false;
    const char *nl = memchr(l->p, '\n', (size_t)(l->end - l->p));
    if (!nl) {
        line->p = l->p;
        line->n = (size_t)(l->end - l->p);
        l->done = true;
        return true;
    }
    line->p = l->p;
    line->n = (size_t)(nl - l->p);
    l->p = nl + 1;
    return true;
}

bool fields_next(fields_t *f, str_t *tok) {
    while (f->p < f->end && (*f->p == ' ' || *f->p == '\t')) f->p++;
    if (f->p >= f->end) return false;
    const char *s = f->p;
    while (f->p < f->end && *f->p != ' ' && *f->p != '\t') f->p++;
    tok->p = s;
    tok->n = (size_t)(f->p - s);
    return true;
}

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

void strv_push(strv_t *s, const char *x) {
    if (s->n == s->cap) {
        s->cap = s->cap ? s->cap * 2 : 16;
        s->v = xrealloc(s->v, s->cap * sizeof *s->v);
    }
    s->v[s->n++] = xstrdup(x);
}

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

size_t utf8_prefix(const char *s, size_t len, size_t max) {
    if (len <= max) return len;
    size_t n = max;
    while (n > 0 && ((uint8_t)s[n] & 0xC0) == 0x80) n--;
    return n;
}
