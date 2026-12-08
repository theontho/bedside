#import "VTCommon.h"

#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <math.h>
#include <pthread.h>
#include <signal.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>

// ------------------------------------------------------------ integers

int64_t vt_f2i(double x) {
    if (isnan(x)) return 0;
    x = round(x);
    if (x >= 9223372036854775807.0) return INT64_MAX;
    if (x <= -9223372036854775808.0) return INT64_MIN;
    return (int64_t)x;
}

static uint32_t crc_table[256];

static void crc_init(void) {
    for (uint32_t i = 0; i < 256; i++) {
        uint32_t c = i;
        for (int k = 0; k < 8; k++) c = (c & 1) ? 0xEDB88320u ^ (c >> 1) : c >> 1;
        crc_table[i] = c;
    }
}

uint32_t vt_crc32(const void *data, size_t n) {
    static pthread_once_t once = PTHREAD_ONCE_INIT;
    pthread_once(&once, crc_init);
    const uint8_t *p = data;
    uint32_t c = 0xFFFFFFFFu;
    for (size_t i = 0; i < n; i++) c = crc_table[(c ^ p[i]) & 0xff] ^ (c >> 8);
    return c ^ 0xFFFFFFFFu;
}

// ------------------------------------------------------------ cursor

BOOL vt_byte(VTCursor *r, uint8_t *out) {
    if (r->pos >= r->len) return NO;
    *out = r->p[r->pos++];
    return YES;
}

BOOL vt_take(VTCursor *r, size_t n, const uint8_t **out) {
    if (n > vt_rest(r)) return NO;
    *out = r->p + r->pos;
    r->pos += n;
    return YES;
}

BOOL vt_varint(VTCursor *r, uint64_t *out) {
    uint64_t v = 0;
    unsigned shift = 0;
    for (;;) {
        uint8_t b;
        if (!vt_byte(r, &b)) return NO;
        if (shift == 63 && b > 1) return NO;
        v |= (uint64_t)(b & 0x7f) << shift;
        if (!(b & 0x80)) {
            *out = v;
            return YES;
        }
        shift += 7;
        if (shift > 63) return NO;
    }
}

BOOL vt_svarint(VTCursor *r, int64_t *out) {
    uint64_t u;
    if (!vt_varint(r, &u)) return NO;
    *out = vt_unzigzag(u);
    return YES;
}

BOOL vt_u16(VTCursor *r, uint16_t *out) {
    const uint8_t *p;
    if (!vt_take(r, 2, &p)) return NO;
    *out = vt_le16(p);
    return YES;
}

BOOL vt_u32(VTCursor *r, uint32_t *out) {
    const uint8_t *p;
    if (!vt_take(r, 4, &p)) return NO;
    *out = vt_le32(p);
    return YES;
}

BOOL vt_u64(VTCursor *r, uint64_t *out) {
    const uint8_t *p;
    if (!vt_take(r, 8, &p)) return NO;
    *out = vt_le64(p);
    return YES;
}

BOOL vt_i64(VTCursor *r, int64_t *out) {
    uint64_t u;
    if (!vt_u64(r, &u)) return NO;
    *out = (int64_t)u;
    return YES;
}

BOOL vt_str(VTCursor *r, const uint8_t **p, size_t *n) {
    uint64_t len;
    if (!vt_varint(r, &len) || len > vt_rest(r)) return NO;
    *n = (size_t)len;
    return vt_take(r, (size_t)len, p);
}

BOOL vt_str16(VTCursor *r, const uint8_t **p, size_t *n) {
    uint16_t len;
    if (!vt_u16(r, &len)) return NO;
    *n = len;
    return vt_take(r, len, p);
}

// ------------------------------------------------------------ encoders

@implementation NSMutableData (VTEncoding)

- (void)vt_byte:(uint8_t)v {
    [self appendBytes:&v length:1];
}

- (void)vt_varint:(uint64_t)v {
    uint8_t t[10];
    size_t n = 0;
    while (v >= 0x80) {
        t[n++] = (uint8_t)(v | 0x80);
        v >>= 7;
    }
    t[n++] = (uint8_t)v;
    [self appendBytes:t length:n];
}

- (void)vt_svarint:(int64_t)v {
    [self vt_varint:vt_zigzag(v)];
}

- (void)vt_u16:(uint16_t)v {
    uint8_t t[2] = {(uint8_t)v, (uint8_t)(v >> 8)};
    [self appendBytes:t length:2];
}

- (void)vt_u32:(uint32_t)v {
    uint8_t t[4];
    vt_put_le32(t, v);
    [self appendBytes:t length:4];
}

- (void)vt_u64:(uint64_t)v {
    uint8_t t[8];
    vt_put_le32(t, (uint32_t)v);
    vt_put_le32(t + 4, (uint32_t)(v >> 32));
    [self appendBytes:t length:8];
}

- (void)vt_i32:(int32_t)v {
    [self vt_u32:(uint32_t)v];
}

- (void)vt_i64:(int64_t)v {
    [self vt_u64:(uint64_t)v];
}

- (void)vt_cstr:(const char *)s {
    [self appendBytes:s length:strlen(s)];
}

- (void)vt_string:(NSString *)s {
    [self appendData:VTBytes(s)];
}

- (void)vt_str:(const void *)p length:(size_t)n {
    [self vt_varint:n];
    if (n) [self appendBytes:p length:n];
}

- (void)vt_str16:(const void *)p length:(size_t)n {
    if (n > 65535) n = 65535;
    [self vt_u16:(uint16_t)n];
    if (n) [self appendBytes:p length:n];
}

- (void)vt_format:(NSString *)fmt, ... {
    va_list ap;
    va_start(ap, fmt);
    NSString *s = [[NSString alloc] initWithFormat:fmt arguments:ap];
    va_end(ap);
    [self vt_string:s];
}

@end

NSData *VTBytes(NSString *s) {
    NSData *d = [s dataUsingEncoding:NSUTF8StringEncoding];
    if (!d) d = [s dataUsingEncoding:NSISOLatin1StringEncoding allowLossyConversion:YES];
    return d ?: [NSData data];
}

NSString *VTString(const void *p, size_t n) {
    if (n == 0) return @"";
    NSString *s = [[NSString alloc] initWithBytes:p length:n encoding:NSUTF8StringEncoding];
    if (!s) s = [[NSString alloc] initWithBytes:p length:n encoding:NSISOLatin1StringEncoding];
    return s ?: @"";
}

NSString *VTStringFromData(NSData *d) { return VTString(d.bytes, d.length); }

// ------------------------------------------------------------ files

NSMutableData *VTReadFile(NSString *path, size_t max, int *err) {
    int fd = open(path.fileSystemRepresentation, O_RDONLY | O_CLOEXEC);
    if (fd < 0) {
        if (err) *err = errno;
        return nil;
    }
    NSMutableData *out = [NSMutableData data];
    size_t len = 0;
    for (;;) {
        if (out.length - len < 65536) out.length = len + 65536;
        ssize_t r = read(fd, (uint8_t *)out.mutableBytes + len, out.length - len);
        if (r < 0) {
            if (errno == EINTR) continue;
            if (err) *err = errno;
            close(fd);
            return nil;
        }
        if (r == 0) break;
        len += (size_t)r;
        if (len > max) {
            if (err) *err = EFBIG;
            close(fd);
            return nil;
        }
    }
    close(fd);
    out.length = len;
    return out;
}

NSString *VTReadSmall(NSString *path) {
    NSData *d = VTReadFile(path, 1 << 20, NULL);
    if (!d) return nil;
    NSString *s = VTStringFromData(d);
    return [s stringByTrimmingCharactersInSet:[NSCharacterSet characterSetWithCharactersInString:@" \t\r\n"]];
}

int vt_write_all(int fd, const void *p, size_t n) {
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

int VTFsyncFull(int fd) {
#ifdef __APPLE__
    if (fcntl(fd, F_FULLFSYNC) == 0) return 0;
#endif
    return fsync(fd);
}

void VTFsyncDir(NSString *dir) {
    int fd = open(dir.fileSystemRepresentation, O_RDONLY | O_CLOEXEC | O_DIRECTORY);
    if (fd < 0) return;
    VTFsyncFull(fd);
    close(fd);
}

int VTWriteAtomic(NSString *dir, NSString *name, NSData *data) {
    NSString *tmp = [dir stringByAppendingFormat:@"/.tmp-%@", name];
    NSString *fin = [dir stringByAppendingFormat:@"/%@", name];
    int fd = open(tmp.fileSystemRepresentation, O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC, 0600);
    if (fd < 0) return -errno;
    int rc = vt_write_all(fd, data.bytes, data.length);
    if (rc == 0 && VTFsyncFull(fd) != 0) rc = -errno;
    close(fd);
    if (rc == 0 && rename(tmp.fileSystemRepresentation, fin.fileSystemRepresentation) != 0) rc = -errno;
    if (rc != 0) {
        unlink(tmp.fileSystemRepresentation);
        return rc;
    }
    VTFsyncDir(dir);
    return 0;
}

int VTMkdirP(NSString *path) {
    const char *p = path.fileSystemRepresentation;
    size_t n = strlen(p);
    char *buf = malloc(n + 1);
    if (!buf) return -ENOMEM;
    for (size_t i = 1; i <= n; i++) {
        if (i == n || p[i] == '/') {
            memcpy(buf, p, i);
            buf[i] = 0;
            if (mkdir(buf, 0700) != 0 && errno != EEXIST) {
                int e = errno;
                free(buf);
                return -e;
            }
        }
    }
    free(buf);
    return 0;
}

BOOL VTPathExists(NSString *path) { return access(path.fileSystemRepresentation, F_OK) == 0; }

int64_t VTFileSize(NSString *path) {
    struct stat st;
    if (stat(path.fileSystemRepresentation, &st) != 0) return -1;
    return (int64_t)st.st_size;
}

NSArray<NSString *> *VTListDir(NSString *path) {
    DIR *d = opendir(path.fileSystemRepresentation);
    if (!d) return nil;
    NSMutableArray *out = [NSMutableArray array];
    struct dirent *e;
    while ((e = readdir(d))) {
        if (!strcmp(e->d_name, ".") || !strcmp(e->d_name, "..")) continue;
        [out addObject:VTString(e->d_name, strlen(e->d_name))];
    }
    closedir(d);
    return out;
}

// ------------------------------------------------------------ time

int64_t VTNowS(void) {
    struct timespec ts;
    clock_gettime(CLOCK_REALTIME, &ts);
    return (int64_t)ts.tv_sec;
}

int64_t VTNowNs(void) {
    struct timespec ts;
    clock_gettime(CLOCK_REALTIME, &ts);
    return (int64_t)ts.tv_sec * 1000000000LL + ts.tv_nsec;
}

uint64_t VTMonoNs(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000000000ULL + (uint64_t)ts.tv_nsec;
}

void VTSleepMs(uint64_t ms) {
    struct timespec ts = {(time_t)(ms / 1000), (long)((ms % 1000) * 1000000)};
    while (nanosleep(&ts, &ts) != 0 && errno == EINTR) {
    }
}

static int64_t parse_duration_c(const char *s) {
    size_t i = 0;
    while (s[i] >= '0' && s[i] <= '9') i++;
    if (i == 0 || i > 18) return -1;
    int64_t n = 0;
    for (size_t k = 0; k < i; k++) n = n * 10 + (s[k] - '0');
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

int64_t VTParseDuration(NSString *s) { return parse_duration_c(s.UTF8String ?: ""); }

static BOOL num_field(const char *s, int n, int *out) {
    int v = 0;
    for (int i = 0; i < n; i++) {
        if (s[i] < '0' || s[i] > '9') return NO;
        v = v * 10 + (s[i] - '0');
    }
    *out = v;
    return YES;
}

BOOL VTParseTime(NSString *str, int64_t now, int64_t *out) {
    const char *s = str.UTF8String ?: "";
    int64_t d = parse_duration_c(s);
    if (d >= 0) {
        if (!strpbrk(s, "smhdwy") && d > 1000000000) *out = d;
        else *out = now - d;
        return YES;
    }
    size_t len = strlen(s);
    if (len < 10 || s[4] != '-' || s[7] != '-') return NO;
    struct tm tm;
    memset(&tm, 0, sizeof tm);
    int y, m, dd;
    if (!num_field(s, 4, &y) || !num_field(s + 5, 2, &m) || !num_field(s + 8, 2, &dd)) return NO;
    tm.tm_year = y - 1900;
    tm.tm_mon = m - 1;
    tm.tm_mday = dd;
    tm.tm_isdst = -1;
    if (len >= 16 && (s[10] == 'T' || s[10] == ' ')) {
        if (!num_field(s + 11, 2, &tm.tm_hour) || !num_field(s + 14, 2, &tm.tm_min)) return NO;
        if (len >= 19 && !num_field(s + 17, 2, &tm.tm_sec)) tm.tm_sec = 0;
    }
    *out = (int64_t)mktime(&tm);
    return YES;
}

NSString *VTFormatLocal(int64_t t) {
    time_t tt = (time_t)t;
    struct tm tm;
    localtime_r(&tt, &tm);
    return [NSString stringWithFormat:@"%04d-%02d-%02d %02d:%02d", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min];
}

NSString *VTHostnameShort(void) {
    char buf[256];
    if (gethostname(buf, sizeof buf) != 0) return @"localhost";
    buf[sizeof buf - 1] = 0;
    char *dot = strchr(buf, '.');
    if (dot) *dot = 0;
    return VTString(buf, strlen(buf));
}

NSString *VTEnv(const char *name, NSString *dflt) {
    const char *v = getenv(name);
    if (v) return VTString(v, strlen(v));
    return dflt ?: @"";
}

NSString *VTHomePath(NSString *rel) { return [NSString stringWithFormat:@"%@/%@", VTEnv("HOME", @"/tmp"), rel]; }

// ------------------------------------------------------------ formatting

// Shortest decimal digits that round-trip (what Ryu gives Zig).
static void shortest(double v, uint64_t *mant, int *exp10) {
    char tmp[40];
    for (int p = 0; p < 17; p++) {
        snprintf(tmp, sizeof tmp, "%.*e", p, v);
        if (strtod(tmp, NULL) == v || p == 16) break;
    }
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

static BOOL pow10ish(uint64_t n) {
    while (n != 0) {
        if (n % 10 != 0) return NO;
        n /= 10;
    }
    return YES;
}

// A tiny fixed-capacity appender for vt_zfmt (output is at most ~330 chars).
typedef struct {
    char *p;
    size_t len, cap;
} zbuf_t;

static void zput(zbuf_t *b, const char *s, size_t n) {
    for (size_t i = 0; i < n; i++) {
        if (b->len + 1 < b->cap) b->p[b->len] = s[i];
        b->len++;
    }
}

static void zch(zbuf_t *b, char c) { zput(b, &c, 1); }

char *vt_zfmt(char *buf, size_t cap, double v, int prec) {
    if (isnan(v)) {
        snprintf(buf, cap, "%snan", signbit(v) ? "-" : "");
        return buf;
    }
    if (isinf(v)) {
        snprintf(buf, cap, "%sinf", v < 0 ? "-" : "");
        return buf;
    }
    BOOL neg = signbit(v) != 0;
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
            }
        }
        olen = dec_len(m);
    }
    char digits[32];
    snprintf(digits, sizeof digits, "%llu", (unsigned long long)m);
    char tmp[400];
    zbuf_t b = {tmp, 0, sizeof tmp};
    if (neg) zch(&b, '-');
    int dp = e + (int)olen;
    if (dp <= 0) {
        zput(&b, "0.", 2);
        size_t dpi = b.len;
        for (int i = 0; i < -dp; i++) zch(&b, '0');
        zput(&b, digits, olen);
        if (prec >= 0) {
            size_t written = b.len - dpi;
            for (size_t i = written; i < (size_t)prec; i++) zch(&b, '0');
            b.len = dpi + (size_t)prec - (prec == 0);
        }
    } else if ((unsigned)dp >= olen) {
        zput(&b, digits, olen);
        for (unsigned i = olen; i < (unsigned)dp; i++) zch(&b, '0');
        if (prec > 0) {
            zch(&b, '.');
            for (int i = 0; i < prec; i++) zch(&b, '0');
        }
    } else {
        zput(&b, digits, (size_t)dp);
        zch(&b, '.');
        size_t dpi = b.len;
        zput(&b, digits + dp, olen - (unsigned)dp);
        if (prec >= 0) {
            size_t written = olen - (unsigned)dp;
            for (size_t i = written; i < (size_t)prec; i++) zch(&b, '0');
            b.len = dpi + (size_t)prec - (prec == 0);
        }
    }
    if (b.len >= sizeof tmp) b.len = sizeof tmp - 1;
    size_t n = b.len < cap - 1 ? b.len : cap - 1;
    memcpy(buf, tmp, n);
    buf[n] = 0;
    return buf;
}

NSString *VTZig(double v, int prec) {
    char t[400];
    vt_zfmt(t, sizeof t, v, prec);
    return @(t);
}

NSString *VTHumanBytes(double n) {
    static const char *units[] = {"B", "KiB", "MiB", "GiB", "TiB"};
    double v = n;
    size_t i = 0;
    while (fabs(v) >= 1024 && i + 1 < VT_ARRAY_LEN(units)) {
        v /= 1024;
        i++;
    }
    if (i == 0) return [NSString stringWithFormat:@"%@ B", VTZig(v, 0)];
    return [NSString stringWithFormat:@"%@ %s", VTZig(v, 1), units[i]];
}

void VTIgnoreSigpipe(void) {
    struct sigaction ign;
    memset(&ign, 0, sizeof ign);
    ign.sa_handler = SIG_IGN;
    sigaction(SIGPIPE, &ign, NULL);
}

// ------------------------------------------------------------ stdout

static char obuf[8192];
static size_t olen;

void VTOutFlush(void) {
    vt_write_all(1, obuf, olen);
    olen = 0;
}

// libobjc2 2.2 keeps its weak-reference table in a function-local static, so
// its C++ destructor is registered (__cxa_atexit) when the first __weak
// reference is made. GNUstep registers its own clean-up (handleExit) earlier,
// at +[NSString initialize]. Exit handlers run in reverse order, so the table
// is destroyed first, and then handleExit releases objects that have weak
// references (NSUserDefaults, whose notification observer is weak) and
// objc_delete_weak_refs looks them up in the destroyed table: a use after
// free that segfaults now and then (about 1 exit in 60 to 300, depending on
// the heap). Any failed NSJSONSerialization parse creates NSUserDefaults (its
// error message is localized), so a corrupt jobs frame from a daemon made
// `--dump --jobs` crash on exit (parity hostile-daemon bitflip). Nothing of
// ours needs the atexit handlers, so skip them: flush and _exit.
_Noreturn void VTExitProcess(int rc) {
    VTOutFlush();
    fflush(NULL);
#ifdef GNUSTEP
    _exit(rc);
#else
    exit(rc);
#endif
}

void VTOutBytes(const void *p, size_t n) {
    if (n > sizeof obuf - olen) VTOutFlush();
    if (n > sizeof obuf) {
        vt_write_all(1, p, n);
        return;
    }
    memcpy(obuf + olen, p, n);
    olen += n;
}

void VTOutC(const char *s) { VTOutBytes(s, strlen(s)); }

void VTOut(NSString *s) {
    NSData *d = VTBytes(s);
    VTOutBytes(d.bytes, d.length);
}

void VTOutData(NSData *d) { VTOutBytes(d.bytes, d.length); }

void VTOutF(NSString *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    NSString *s = [[NSString alloc] initWithFormat:fmt arguments:ap];
    va_end(ap);
    VTOut(s);
}

void VTOutPad(NSString *s, int width, char align) {
    NSData *d = VTBytes(s);
    int n = (int)d.length;
    if (align == '>')
        for (int i = n; i < width; i++) VTOutBytes(" ", 1);
    VTOutData(d);
    if (align == '<')
        for (int i = n; i < width; i++) VTOutBytes(" ", 1);
}

void VTErr(NSString *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    NSString *s = [[NSString alloc] initWithFormat:fmt arguments:ap];
    va_end(ap);
    NSData *d = VTBytes(s);
    vt_write_all(2, d.bytes, d.length);
}

// ------------------------------------------------------------ arguments

// Zig's parseInt(usize, s, 10): digits with an optional '+' and '_'
// separators between digits.
BOOL VTParseUsize(NSString *s, uint64_t *out) {
    const char *p = s.UTF8String;
    if (*p == '+') p++;
    if (!*p || *p == '_') return NO;
    uint64_t v = 0;
    bool lastUnderscore = false;
    for (; *p; p++) {
        if (*p == '_') { // as Zig's parseInt: not first or last, repeats allowed
            lastUnderscore = true;
            continue;
        }
        lastUnderscore = false;
        if (*p < '0' || *p > '9') return NO;
        if (__builtin_mul_overflow(v, 10, &v) || __builtin_add_overflow(v, (uint64_t)(*p - '0'), &v)) return NO;
    }
    if (lastUnderscore) return NO;
    *out = v;
    return YES;
}

static NSArray<NSString *> *withValueOpts(void) {
    return @[
        @"--by", @"--config", @"--data", @"--dump", @"--dump-ansi", @"--host", @"--interval", @"--keys", @"--listen", @"--metrics",
        @"--since", @"--sleep-ms", @"--socket", @"--step", @"--style", @"--privacy", @"--scroll", @"--until", @"--zoom", @"-n",
        @"--out", @"--seed", @"--from"
    ];
}

NSArray<NSString *> *VTSplitArgs(NSArray<NSString *> *list, NSString *_Nullable *_Nullable bad) {
    NSSet *withValue = [NSSet setWithArray:withValueOpts()];
    NSSet *flags = [NSSet setWithArray:@[ @"--jobs", @"--json", @"--wall", @"--csv", @"--fleet", @"--no-mouse" ]];
    NSMutableArray<NSString *> *pos = [NSMutableArray array];
    for (NSUInteger i = 0; i < list.count; i++) {
        NSString *x = list[i];
        if (x.length < 2 || [x characterAtIndex:0] != '-') {
            if (pos.count < 8) [pos addObject:x];
            continue;
        }
        NSRange eq = [x rangeOfString:@"="];
        NSString *name = eq.location == NSNotFound ? x : [x substringToIndex:eq.location];
        BOOL known = NO;
        if ([withValue containsObject:name]) {
            known = YES;
            if (eq.location == NSNotFound) i++; // skip its value
        }
        if ([flags containsObject:x]) known = YES;
        if (!known) {
            if (bad) *bad = x;
            return nil;
        }
    }
    return pos;
}

