// Plain-C helpers for the modules that share their code shape with vitals-c
// (the process scanner, sensors, panel parsers, the xz decoder and the
// importer): growable byte buffers, borrowed strings, line and field
// iteration, whole-token number parsers and small file readers. The names
// match vitals-c's util.h/parse.h, so those modules read the same in both
// ports; ownership stays manual (malloc/free) inside them, and they hand
// their results to Objective-C code as NSData at the boundary.
#import "VTCommon.h"

#include <stdarg.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

#ifndef ARRAY_LEN
#define ARRAY_LEN(a) (sizeof(a) / sizeof((a)[0]))
#endif
#define MISSING INT64_MIN
#define IS_LINUX VT_LINUX
#define IS_MACOS VT_MACOS

NS_ASSUME_NONNULL_BEGIN

// Allocation that aborts on failure (as Zig's c_allocator OOM panics).
void *xmalloc(size_t n);
void *xcalloc(size_t n, size_t sz);
void *_Nullable xrealloc(void *_Nullable p, size_t n);
char *xstrdup(const char *s);
char *xstrndup(const char *s, size_t n);

// A borrowed byte string (not NUL-terminated).
typedef struct {
    const char *_Nullable p;
    size_t n;
} str_t;
static inline str_t str_c(const char *s) { return (str_t){s, strlen(s)}; }
static inline str_t str_n(const char *s, size_t n) { return (str_t){s, n}; }
static inline bool str_eq(str_t a, str_t b) { return a.n == b.n && (a.n == 0 || memcmp(a.p, b.p, a.n) == 0); }
static inline bool str_eqc(str_t a, const char *b) { return str_eq(a, str_c(b)); }
#ifndef VT_HAVE_STARTS_WITH
#define VT_HAVE_STARTS_WITH 1
static inline bool starts_with(const char *s, const char *p) { return strncmp(s, p, strlen(p)) == 0; }
static inline bool ends_with(const char *s, const char *suf) {
    size_t n = strlen(s), m = strlen(suf);
    return n >= m && memcmp(s + n - m, suf, m) == 0;
}
#endif

// A growable byte buffer.
typedef struct {
    uint8_t *_Nullable p;
    size_t len, cap;
} buf_t;
void buf_reserve(buf_t *b, size_t extra);
void buf_free(buf_t *b);
static inline void buf_clear(buf_t *b) { b->len = 0; }
void buf_byte(buf_t *b, uint8_t v);
void buf_bytes(buf_t *b, const void *_Nullable p, size_t n);
void buf_cstr(buf_t *b, const char *s);
void buf_u16(buf_t *b, uint16_t v);
void buf_u32(buf_t *b, uint32_t v);
void buf_u64(buf_t *b, uint64_t v);
void buf_printf(buf_t *b, const char *fmt, ...) __attribute__((format(printf, 2, 3)));
void buf_vprintf(buf_t *b, const char *fmt, va_list ap);
// The buffer's bytes as NSData (copied).
NSData *buf_data(const buf_t *b);

// Whole-token numbers: optional '+', digits only, NO on overflow.
bool parse_u64(const char *s, size_t n, uint64_t *out);
// strtod over the whole token (no leading space, at most 63 bytes).
bool parse_f64(const char *s, size_t n, double *out);

// Lines split on '\n' (a trailing newline yields a final empty line, as Zig).
typedef struct {
    const char *p, *end;
    bool done;
} lines_t;
static inline lines_t lines_init(const char *p, size_t n) { return (lines_t){p, p + n, false}; }
bool lines_next(lines_t *l, str_t *line);
// Tokens separated by runs of ' ' or '\t'.
typedef struct {
    const char *p, *end;
} fields_t;
static inline fields_t fields_init(const char *p, size_t n) { return (fields_t){p, p + n}; }
bool fields_next(fields_t *f, str_t *tok);

// Whole file into out (cleared first); 0 or -errno (-EFBIG past max).
int read_file(const char *path, size_t max, buf_t *out);
// Small text file, trimmed of " \t\r\n" around it, into buf; NULL on error.
char *_Nullable read_small(const char *path, char *buf, size_t cap);

typedef struct {
    char *_Nonnull *_Nullable v;
    size_t n, cap;
} strv_t;
void strv_push(strv_t *s, const char *x);
void strv_free(strv_t *s);
int list_dir(const char *path, strv_t *out); // -1 when it cannot be opened

// Bytes of s[0..len) that fit in max bytes without splitting a UTF-8 sequence.
size_t utf8_prefix(const char *s, size_t len, size_t max);
static inline uint64_t mono_ns(void) { return VTMonoNs(); }
static inline char *zfmt(char *buf, size_t cap, double v, int prec) { return vt_zfmt(buf, cap, v, prec); }

NS_ASSUME_NONNULL_END
