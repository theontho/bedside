// Shared helpers for vitals-objc: integer arithmetic that never invokes UB,
// a bounds-checked byte cursor, NSMutableData encoders, CRC32, files, time,
// Zig-compatible number formatting and buffered stdout.
//
// Hot byte-level code (codecs, frames, the WAL) uses the plain C cursor below:
// it is the idiomatic Objective-C choice for tight loops (no message sends),
// while ownership of the bytes stays with NSData objects under ARC.
#import <Foundation/Foundation.h>

#include <stdbool.h>
#include <stdint.h>

#if defined(__linux__)
#define VT_LINUX 1
#define VT_MACOS 0
#elif defined(__APPLE__)
#define VT_LINUX 0
#define VT_MACOS 1
#else
#error "vitals supports Linux and macOS"
#endif

#define VT_VERSION "0.1.0"
#define VT_MISSING INT64_MIN
#define VT_NONE32 INT32_MIN
#define VT_ARRAY_LEN(a) (sizeof(a) / sizeof((a)[0]))

NS_ASSUME_NONNULL_BEGIN

// ------------------------------------------------------------ integers

static inline int64_t vt_clamp64(int64_t v, int64_t lo, int64_t hi) { return v < lo ? lo : v > hi ? hi : v; }
static inline int32_t vt_clamp32(int64_t v) { return (int32_t)vt_clamp64(v, (int64_t)INT32_MIN + 1, INT32_MAX); }
// Floor division and modulo (Zig @divFloor / @mod) for b > 0.
static inline int64_t vt_div_floor(int64_t a, int64_t b) {
    int64_t q = a / b;
    if ((a % b != 0) && ((a < 0) != (b < 0))) q--;
    return q;
}
static inline int64_t vt_mod_floor(int64_t a, int64_t b) { return a - vt_div_floor(a, b) * b; }
static inline int64_t vt_sat_add(int64_t a, int64_t b) {
    int64_t r;
    if (__builtin_add_overflow(a, b, &r)) return b > 0 ? INT64_MAX : INT64_MIN;
    return r;
}
static inline int64_t vt_wadd(int64_t a, int64_t b) { return (int64_t)((uint64_t)a + (uint64_t)b); }
static inline int64_t vt_wsub(int64_t a, int64_t b) { return (int64_t)((uint64_t)a - (uint64_t)b); }
// Untrusted times beyond +-2^62 s are rejected before any arithmetic.
#define VT_SANE_TIME(t) ((t) > -(INT64_C(1) << 62) && (t) < (INT64_C(1) << 62))
#define VT_SANE_LIMIT (INT64_C(1) << 62)
static inline uint64_t vt_zigzag(int64_t v) { return ((uint64_t)v << 1) ^ (uint64_t)(v >> 63); }
static inline int64_t vt_unzigzag(uint64_t u) { return (int64_t)(u >> 1) ^ -(int64_t)(u & 1); }
// round(x) to i64, saturating (NaN -> 0); never UB unlike a C cast.
int64_t vt_f2i(double x);

static inline uint16_t vt_le16(const uint8_t *p) { return (uint16_t)(p[0] | (p[1] << 8)); }
static inline uint32_t vt_le32(const uint8_t *p) {
    return (uint32_t)p[0] | ((uint32_t)p[1] << 8) | ((uint32_t)p[2] << 16) | ((uint32_t)p[3] << 24);
}
static inline uint64_t vt_le64(const uint8_t *p) { return (uint64_t)vt_le32(p) | ((uint64_t)vt_le32(p + 4) << 32); }
static inline void vt_put_le32(uint8_t *p, uint32_t v) {
    p[0] = (uint8_t)v;
    p[1] = (uint8_t)(v >> 8);
    p[2] = (uint8_t)(v >> 16);
    p[3] = (uint8_t)(v >> 24);
}

uint32_t vt_crc32(const void *data, size_t n);

// ------------------------------------------------------------ cursor

// Bounds-checked reader over borrowed bytes. Every function returns NO when
// the input is short or malformed (and then leaves *out unspecified).
typedef struct {
    const uint8_t *p;
    size_t len, pos;
} VTCursor;

static inline VTCursor vt_cursor(const void *p, size_t len) { return (VTCursor){(const uint8_t *)p, len, 0}; }
static inline VTCursor vt_cursor_data(NSData *d) { return vt_cursor(d.bytes, d.length); }
static inline size_t vt_rest(const VTCursor *r) { return r->len - r->pos; }
BOOL vt_byte(VTCursor *r, uint8_t *out);
BOOL vt_take(VTCursor *r, size_t n, const uint8_t *_Nullable *_Nonnull out);
BOOL vt_varint(VTCursor *r, uint64_t *out);
BOOL vt_svarint(VTCursor *r, int64_t *out);
BOOL vt_u16(VTCursor *r, uint16_t *out);
BOOL vt_u32(VTCursor *r, uint32_t *out);
BOOL vt_u64(VTCursor *r, uint64_t *out);
BOOL vt_i64(VTCursor *r, int64_t *out);
// varint length + bytes / u16 length + bytes; *p points into the cursor's bytes.
BOOL vt_str(VTCursor *r, const uint8_t *_Nullable *_Nonnull p, size_t *n);
BOOL vt_str16(VTCursor *r, const uint8_t *_Nullable *_Nonnull p, size_t *n);

// ------------------------------------------------------------ encoders

@interface NSMutableData (VTEncoding)
- (void)vt_byte:(uint8_t)v;
- (void)vt_varint:(uint64_t)v;
- (void)vt_svarint:(int64_t)v;
- (void)vt_u16:(uint16_t)v;
- (void)vt_u32:(uint32_t)v;
- (void)vt_u64:(uint64_t)v;
- (void)vt_i32:(int32_t)v;
- (void)vt_i64:(int64_t)v;
- (void)vt_cstr:(const char *)s;
- (void)vt_string:(NSString *)s;               // UTF-8 bytes, no length
- (void)vt_str:(const void *)p length:(size_t)n; // varint length + bytes
- (void)vt_str16:(const void *)p length:(size_t)n;
- (void)vt_format:(NSString *)fmt, ... NS_FORMAT_FUNCTION(1, 2);
@end

// UTF-8 bytes of s (never nil); and a string from arbitrary bytes (invalid
// UTF-8 is decoded as Latin-1 so no input is ever dropped).
NSData *VTBytes(NSString *s);
NSString *VTString(const void *p, size_t n);
NSString *VTStringFromData(NSData *d);

// ------------------------------------------------------------ files

// Whole file (up to max bytes) read with read(2): works for /proc and /sys.
// nil on error, with *err set to errno when err is non-NULL.
NSMutableData *_Nullable VTReadFile(NSString *path, size_t max, int *_Nullable err);
// Small text file, trimmed of surrounding whitespace; nil when unreadable.
NSString *_Nullable VTReadSmall(NSString *path);
int vt_write_all(int fd, const void *p, size_t n); // 0 or -errno
// Process-wide, as Zig main: a peer that closes first (a daemon restarting or
// at its client cap, a closed stdout pipe) makes writes fail with EPIPE
// instead of killing the TUI or a CLI command with SIGPIPE.
void VTIgnoreSigpipe(void);
// Write dir/name via dir/.tmp-name, fsync, rename, fsync dir. 0 or -errno.
int VTWriteAtomic(NSString *dir, NSString *name, NSData *data);
int VTMkdirP(NSString *path);
BOOL VTPathExists(NSString *path);
int64_t VTFileSize(NSString *path); // -1 when missing
// Make a file's data and metadata durable: fcntl(F_FULLFSYNC) on macOS
// (plain fsync() leaves the data in the drive's write cache there), falling
// back to fsync() where the file system refuses it; fsync() elsewhere.
int VTFsyncFull(int fd);
void VTFsyncDir(NSString *dir);
// Entry names without . and ..; nil when the directory cannot be opened.
NSArray<NSString *> *_Nullable VTListDir(NSString *path);

// ------------------------------------------------------------ time

int64_t VTNowS(void);
int64_t VTNowNs(void); // realtime
uint64_t VTMonoNs(void);
void VTSleepMs(uint64_t ms);
// 30s 15m 12h 7d 2w 3mo 1y (bare number = seconds) -> seconds, or -1.
int64_t VTParseDuration(NSString *s);
// Epoch seconds, a duration back from now, or local YYYY-MM-DD[ HH:MM[:SS]].
BOOL VTParseTime(NSString *s, int64_t now, int64_t *out);
NSString *VTFormatLocal(int64_t t); // 2026-12-06 14:05

NSString *VTHostnameShort(void);
NSString *VTEnv(const char *name, NSString *_Nullable dflt);
NSString *VTHomePath(NSString *rel);

// ------------------------------------------------------------ formatting

// A double the way Zig's "{d}" (prec < 0) and "{d:.N}" do: shortest round-trip
// digits in plain decimal; with prec >= 0 those digits rounded half up.
NSString *VTZig(double v, int prec);
// C-buffer variant for hot paths; returns buf.
char *vt_zfmt(char *buf, size_t cap, double v, int prec);
NSString *VTHumanBytes(double n);

// Buffered stdout / stderr.
void VTOutBytes(const void *p, size_t n);
void VTOut(NSString *s);
void VTOutData(NSData *d);
void VTOutF(NSString *fmt, ...) NS_FORMAT_FUNCTION(1, 2);
void VTOutC(const char *s);
void VTOutFlush(void);
// End the process with rc after flushing stdout. With GNUstep it skips the
// atexit handlers (see VTCommon.m): GNUstep's exit clean-up can crash.
_Noreturn void VTExitProcess(int rc);
// Pad to width: align '<' left, '>' right (width counts bytes, like Zig).
void VTOutPad(NSString *s, int width, char align);
void VTErr(NSString *fmt, ...) NS_FORMAT_FUNCTION(1, 2);

// ------------------------------------------------------------ arguments

// Zig's std.fmt.parseInt(usize, s, 10): an optional '+', digits with single
// '_' separators between them; NO on anything else or overflow.
BOOL VTParseUsize(NSString *s, uint64_t *out);
// The positional words of the arguments (command, then its arguments),
// skipping options and their values; nil for an unknown option (*bad set).
NSArray<NSString *> *_Nullable VTSplitArgs(NSArray<NSString *> *list, NSString *_Nullable *_Nullable bad);

NS_ASSUME_NONNULL_END
