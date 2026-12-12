/* Shared helpers: growable buffers, bounds-checked readers, CRC32, libc
 * wrappers for files, time and formatting. */
#ifndef VITALS_UTIL_H
#define VITALS_UTIL_H

#include <stdarg.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>

#if defined(__linux__)
#define IS_LINUX 1
#define IS_MACOS 0
#define IS_WINDOWS 0
#elif defined(__APPLE__)
#define IS_LINUX 0
#define IS_MACOS 1
#define IS_WINDOWS 0
#elif defined(_WIN32)
#define IS_LINUX 0
#define IS_MACOS 0
#define IS_WINDOWS 1
#else
#error "vitals supports Linux, macOS and Windows"
#endif

#ifdef _WIN32
#ifndef O_CLOEXEC
#define O_CLOEXEC 0x0080 /* _O_NOINHERIT */
#endif
#define O_BIN 0x8000 /* _O_BINARY */
void *vitals_memmem(const void *hay, size_t hlen, const void *needle, size_t nlen);
#define memmem vitals_memmem
#ifndef strtok_r
#define strtok_r strtok_s
#endif
#else
#define O_BIN 0
#endif

#define VITALS_VERSION "0.1.0"
#define MISSING INT64_MIN
#define NONE32 INT32_MIN
#define ARRAY_LEN(a) (sizeof(a) / sizeof((a)[0]))

#if defined(__GNUC__)
#define PRINTF(a, b) __attribute__((format(printf, a, b)))
#else
#define PRINTF(a, b)
#endif

/* ------------------------------------------------------------ memory */

void *xmalloc(size_t n);
void *xcalloc(size_t n, size_t sz);
void *xrealloc(void *p, size_t n);
char *xstrdup(const char *s);
char *xstrndup(const char *s, size_t n);
char *xasprintf(const char *fmt, ...) PRINTF(1, 2);

/* A length-delimited byte string (names from files may contain any byte). */
typedef struct {
    const char *p;
    size_t n;
} str_t;

static inline str_t str_c(const char *s) {
    str_t r = {s, 0};
    while (s[r.n]) r.n++;
    return r;
}
bool str_eq(str_t a, str_t b);
bool str_eqc(str_t a, const char *b);
bool starts_with(const char *s, const char *prefix);
bool ends_with(const char *s, const char *suffix);

/* ------------------------------------------------------------ buffers */

typedef struct {
    uint8_t *p;
    size_t len, cap;
} buf_t;

void buf_reserve(buf_t *b, size_t extra);
void buf_free(buf_t *b);
static inline void buf_clear(buf_t *b) { b->len = 0; }
void buf_byte(buf_t *b, uint8_t v);
void buf_bytes(buf_t *b, const void *p, size_t n);
void buf_cstr(buf_t *b, const char *s);
void buf_varint(buf_t *b, uint64_t v);
void buf_svarint(buf_t *b, int64_t v);
void buf_u16(buf_t *b, uint16_t v);
void buf_u32(buf_t *b, uint32_t v);
void buf_u64(buf_t *b, uint64_t v);
static inline void buf_i32(buf_t *b, int32_t v) { buf_u32(b, (uint32_t)v); }
static inline void buf_i64(buf_t *b, int64_t v) { buf_u64(b, (uint64_t)v); }
void buf_str(buf_t *b, const void *s, size_t n); /* varint length + bytes */
void buf_printf(buf_t *b, const char *fmt, ...) PRINTF(2, 3);
void buf_vprintf(buf_t *b, const char *fmt, va_list ap);
void buf_swap(buf_t *a, buf_t *b);

static inline uint16_t rd_le16(const uint8_t *p) { return (uint16_t)(p[0] | (p[1] << 8)); }
static inline uint32_t rd_le32(const uint8_t *p) {
    return (uint32_t)p[0] | ((uint32_t)p[1] << 8) | ((uint32_t)p[2] << 16) | ((uint32_t)p[3] << 24);
}
static inline uint64_t rd_le64(const uint8_t *p) { return (uint64_t)rd_le32(p) | ((uint64_t)rd_le32(p + 4) << 32); }
static inline void wr_le32(uint8_t *p, uint32_t v) {
    p[0] = (uint8_t)v;
    p[1] = (uint8_t)(v >> 8);
    p[2] = (uint8_t)(v >> 16);
    p[3] = (uint8_t)(v >> 24);
}
static inline void wr_le64(uint8_t *p, uint64_t v) {
    wr_le32(p, (uint32_t)v);
    wr_le32(p + 4, (uint32_t)(v >> 32));
}

/* Bounds-checked reader. Every function returns 0 on success, -1 when the
 * input is short or malformed (and then leaves *out unspecified). */
typedef struct {
    const uint8_t *p;
    size_t len, pos;
} rd_t;

static inline rd_t rd_init(const void *p, size_t len) {
    rd_t r = {(const uint8_t *)p, len, 0};
    return r;
}
static inline size_t rd_rest(const rd_t *r) { return r->len - r->pos; }
int rd_byte(rd_t *r, uint8_t *out);
int rd_take(rd_t *r, size_t n, const uint8_t **out);
int rd_varint(rd_t *r, uint64_t *out);
int rd_svarint(rd_t *r, int64_t *out);
int rd_u16(rd_t *r, uint16_t *out);
int rd_u32(rd_t *r, uint32_t *out);
int rd_u64(rd_t *r, uint64_t *out);
int rd_i32(rd_t *r, int32_t *out);
int rd_i64(rd_t *r, int64_t *out);
int rd_str(rd_t *r, str_t *out); /* varint length + bytes */
int rd_str16(rd_t *r, str_t *out); /* u16 length + bytes */

static inline uint64_t zigzag(int64_t v) { return ((uint64_t)v << 1) ^ (uint64_t)(v >> 63); }
static inline int64_t unzigzag(uint64_t u) { return (int64_t)(u >> 1) ^ -(int64_t)(u & 1); }

uint32_t crc32(const void *data, size_t n);

/* ------------------------------------------------------------ integers */

static inline int64_t clamp_i64(int64_t v, int64_t lo, int64_t hi) { return v < lo ? lo : v > hi ? hi : v; }
static inline int32_t clamp32(int64_t v) { return (int32_t)clamp_i64(v, (int64_t)INT32_MIN + 1, INT32_MAX); }
/* Floor division and modulo (Zig @divFloor / @mod) for b > 0. */
static inline int64_t div_floor(int64_t a, int64_t b) {
    int64_t q = a / b;
    if ((a % b != 0) && ((a < 0) != (b < 0))) q--;
    return q;
}
static inline int64_t sat_add(int64_t a, int64_t b) {
    int64_t r;
    if (__builtin_add_overflow(a, b, &r)) return b > 0 ? INT64_MAX : INT64_MIN;
    return r;
}
/* Untrusted times beyond +-2^62 s are rejected before any arithmetic. */
#define SANE_TIME(t) ((t) > -(INT64_C(1) << 62) && (t) < (INT64_C(1) << 62))
/* Bytes in the longest prefix of s[0..len] of at most max bytes that does
 * not end in the middle of a UTF-8 sequence (sys.utf8Prefix). */
size_t utf8_prefix(const char *s, size_t len, size_t max);
static inline int64_t mod_floor(int64_t a, int64_t b) { return a - div_floor(a, b) * b; }
/* round(x) to i64, saturating (NaN -> 0); never UB unlike a C cast. */
int64_t f2i(double x);

/* ------------------------------------------------------------ files */

int read_file(const char *path, size_t max, buf_t *out); /* 0, or -errno */
char *read_small(const char *path, char *buf, size_t cap); /* trimmed or NULL */
int write_all(int fd, const void *p, size_t n);
int rename_atomic(const char *src, const char *dst); /* 0, or -errno */
int write_atomic(const char *dir, const char *name, const void *p, size_t n);
int lock_file_nb(int fd); /* exclusive non-blocking lock: 0 ok, -1 busy/err */
int mkdirp(const char *path);
bool path_exists(const char *path);
int64_t file_size(const char *path); /* -1 when missing */
const char *tmp_dir(void);
/* Make a file's data and metadata durable: fcntl(F_FULLFSYNC) on macOS
 * (plain fsync() leaves the data in the drive's write cache there), falling
 * back to fsync() where the file system refuses it; fsync() elsewhere. */
int fsync_full(int fd);
void fsync_dir(const char *dir);

/* Directory entry names (without . and ..), caller frees with strv_free. */
typedef struct {
    char **v;
    size_t n, cap;
} strv_t;
void strv_push(strv_t *s, const char *x);
void strv_pushn(strv_t *s, const char *x, size_t n);
void strv_free(strv_t *s);
int list_dir(const char *path, strv_t *out); /* -1 when it cannot be opened */

/* ------------------------------------------------------------ time */

int64_t now_s(void);
int64_t now_ns(void);  /* realtime */
uint64_t mono_ns(void);
void sleep_ms(uint64_t ms);
/* 30s 15m 12h 7d 2w 3mo 1y (bare number = seconds) -> seconds, or -1. */
int64_t parse_duration(const char *s);
/* Epoch seconds, a duration back from now, or local YYYY-MM-DD[ HH:MM[:SS]]. */
bool parse_time(const char *s, int64_t now, int64_t *out);
/* localtime_r with t clamped to years 0..9999 (sys.localTm) */
struct tm;
void local_tm(int64_t t, struct tm *tm);
void fmt_local(char *buf, size_t cap, int64_t t); /* 2026-12-06 14:05 */

const char *hostname_short(char *buf, size_t cap);
const char *getenv_or(const char *name, const char *dflt);
char *home_path(const char *rel);

/* ------------------------------------------------------------ formatting */

/* Format a double the way Zig's "{d}" and "{d:.N}" do: shortest round-trip
 * digits in plain decimal notation; with prec >= 0 those digits are rounded
 * half up to prec decimals. Returns buf. */
char *zfmt(char *buf, size_t cap, double v, int prec);
void human_bytes(char *buf, size_t cap, double n);

/* std.fmt.parseInt(uN, s, 10): optional sign ("-" only for zero), digits
 * with underscores anywhere but first or last; -1 when malformed or above max. */
long long zparse_uint(const char *s, size_t n, unsigned long long max);

/* Buffered stdout. */
void out_write(const void *p, size_t n);
void out_str(const char *s);
void out_printf(const char *fmt, ...) PRINTF(1, 2);
void out_flush(void);
/* n (at most 64 KiB) bytes of room at the end of the stdout buffer, flushing
 * first when it has less; out_commit(k) keeps the first k of them. */
char *out_room(size_t n);
void out_commit(size_t k);
/* Pad to width: align '<' left, '>' right. */
void out_pad(const char *s, int width, char align);
void eprint(const char *fmt, ...) PRINTF(1, 2);

#endif
