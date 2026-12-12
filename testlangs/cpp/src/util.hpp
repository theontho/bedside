// Shared helpers: byte buffers, a bounds-checked reader, CRC32, RAII file
// descriptors, files, time, text parsing and Zig-compatible number formatting.
//
// Error handling (see README "Error handling"): functions that can fail for
// reasons the caller must handle return std::expected<T, Error> (alias
// Result<T>) or std::optional<T> when there is nothing to say beyond "absent
// or malformed". vitals code never throws; the only exception that can escape
// is std::bad_alloc from the standard library, which terminates the program
// (as Zig's OutOfMemory -> panic would).
#pragma once

#include <array>
#include <cerrno>
#include <cstdint>
#include <cstring>
#include <expected>
#include <format>
#include <limits>
#include <optional>
#include <span>
#include <string>
#include <string_view>
#include <sys/types.h>
#include <utility>
#include <vector>

#if defined(__linux__)
#define VITALS_LINUX 1
#define VITALS_MACOS 0
#define VITALS_WINDOWS 0
#elif defined(__APPLE__)
#define VITALS_LINUX 0
#define VITALS_MACOS 1
#define VITALS_WINDOWS 0
#elif defined(_WIN32)
#define VITALS_LINUX 0
#define VITALS_MACOS 0
#define VITALS_WINDOWS 1
#else
#error "vitals supports Linux, macOS and Windows"
#endif

namespace vitals {

inline constexpr bool kLinux = VITALS_LINUX;
inline constexpr bool kMacos = VITALS_MACOS;
inline constexpr bool kWindows = VITALS_WINDOWS;
inline constexpr std::string_view kVersion = "0.1.0";
inline constexpr int64_t kMissing = std::numeric_limits<int64_t>::min();
inline constexpr int32_t kNone32 = std::numeric_limits<int32_t>::min();

// ------------------------------------------------------------------ errors

struct Error {
    int code = 0;     // errno value, or 0 when not an OS error
    std::string msg;  // human-readable, already includes context
};

template <class T = void>
using Result = std::expected<T, Error>;

inline std::unexpected<Error> fail(std::string msg, int code = 0) { return std::unexpected(Error{code, std::move(msg)}); }
// "what: strerror(errno)" with the current errno.
std::unexpected<Error> fail_errno(std::string_view what);
std::unexpected<Error> fail_errno(std::string_view what, int err);

// ------------------------------------------------------------------ RAII fd

// Owns a file descriptor; closes it on destruction. Move-only.
class Fd {
public:
    Fd() = default;
    explicit Fd(int fd) noexcept : fd_(fd) {}
    ~Fd() { reset(); }
    Fd(Fd&& o) noexcept : fd_(o.release()) {}
    Fd& operator=(Fd&& o) noexcept {
        if (this != &o) reset(o.release());
        return *this;
    }
    Fd(const Fd&) = delete;
    Fd& operator=(const Fd&) = delete;

    [[nodiscard]] int get() const noexcept { return fd_; }
    [[nodiscard]] bool valid() const noexcept { return fd_ >= 0; }
    explicit operator bool() const noexcept { return fd_ >= 0; }
    int release() noexcept { return std::exchange(fd_, -1); }
    void reset(int fd = -1) noexcept;

private:
    int fd_ = -1;
};

// open(2) with O_CLOEXEC added; an invalid Fd (errno set) on failure.
Fd open_fd(const std::string& path, int flags, mode_t mode = 0);
// Non-blocking exclusive lock on fd (flock on Unix, LockFileEx on Windows).
bool lock_file_nb(int fd);

#if VITALS_WINDOWS
using RawSock = uintptr_t;
inline constexpr RawSock kInvalidSock = ~uintptr_t{0};

// Owns a Winsock2 SOCKET; closes it on destruction. Move-only.
class SockFd {
public:
    SockFd() = default;
    explicit SockFd(RawSock s) noexcept : s_(s) {}
    ~SockFd() { reset(); }
    SockFd(SockFd&& o) noexcept : s_(o.release()) {}
    SockFd& operator=(SockFd&& o) noexcept {
        if (this != &o) reset(o.release());
        return *this;
    }
    SockFd(const SockFd&) = delete;
    SockFd& operator=(const SockFd&) = delete;

    [[nodiscard]] RawSock get() const noexcept { return s_; }
    [[nodiscard]] bool valid() const noexcept { return s_ != kInvalidSock; }
    explicit operator bool() const noexcept { return s_ != kInvalidSock; }
    RawSock release() noexcept { return std::exchange(s_, kInvalidSock); }
    void reset(RawSock s = kInvalidSock) noexcept;

private:
    RawSock s_ = kInvalidSock;
};
#else
using RawSock = int;
inline constexpr RawSock kInvalidSock = -1;
using SockFd = Fd;
#endif

// Ensure Winsock2 is initialized (no-op on Unix).
void sock_init();
ssize_t sock_read(RawSock s, void* buf, size_t len);
ssize_t sock_write(RawSock s, const void* buf, size_t len);
bool sock_would_block();
Result<> sock_write_all(RawSock s, std::string_view data);
ssize_t sock_read_append(RawSock s, std::string& out, size_t min_room = 65536);
void sock_set_nonblock(RawSock s, bool nb = true);
// Connected socket pair (socketpair on Unix, loopback TCP pair on Windows).
std::optional<std::pair<SockFd, SockFd>> sock_pair();

// Runs a callable at scope exit (for C APIs without a dedicated RAII type).
template <class F>
class ScopeExit {
public:
    explicit ScopeExit(F f) : f_(std::move(f)) {}
    ~ScopeExit() {
        if (armed_) f_();
    }
    ScopeExit(const ScopeExit&) = delete;
    ScopeExit& operator=(const ScopeExit&) = delete;
    void dismiss() { armed_ = false; }

private:
    F f_;
    bool armed_ = true;
};

// ------------------------------------------------------------------ bytes
//
// Byte buffers are std::string (bytes may be anything, including NUL).

inline void put_u8(std::string& b, uint8_t v) { b.push_back(static_cast<char>(v)); }
inline void put_bytes(std::string& b, std::string_view s) { b.append(s); }
void put_u16(std::string& b, uint16_t v);
void put_u32(std::string& b, uint32_t v);
void put_u64(std::string& b, uint64_t v);
inline void put_i32(std::string& b, int32_t v) { put_u32(b, static_cast<uint32_t>(v)); }
inline void put_i64(std::string& b, int64_t v) { put_u64(b, static_cast<uint64_t>(v)); }
void put_varint(std::string& b, uint64_t v);
void put_svarint(std::string& b, int64_t v);
void put_str(std::string& b, std::string_view s);    // varint length + bytes
void put_str16(std::string& b, std::string_view s);  // u16 length + bytes (truncated at 65535)

inline uint16_t le16(const void* p) {
    auto* b = static_cast<const uint8_t*>(p);
    return static_cast<uint16_t>(b[0] | (b[1] << 8));
}
inline uint32_t le32(const void* p) {
    auto* b = static_cast<const uint8_t*>(p);
    return uint32_t{b[0]} | (uint32_t{b[1]} << 8) | (uint32_t{b[2]} << 16) | (uint32_t{b[3]} << 24);
}
inline uint64_t le64(const void* p) {
    auto* b = static_cast<const uint8_t*>(p);
    return uint64_t{le32(b)} | (uint64_t{le32(b + 4)} << 32);
}
inline void wr_le32(void* p, uint32_t v) {
    auto* b = static_cast<uint8_t*>(p);
    for (int i = 0; i < 4; i++) b[i] = static_cast<uint8_t>(v >> (8 * i));
}
inline void wr_le64(void* p, uint64_t v) {
    wr_le32(p, static_cast<uint32_t>(v));
    wr_le32(static_cast<uint8_t*>(p) + 4, static_cast<uint32_t>(v >> 32));
}

constexpr uint64_t zigzag(int64_t v) { return (static_cast<uint64_t>(v) << 1) ^ static_cast<uint64_t>(v >> 63); }
constexpr int64_t unzigzag(uint64_t u) { return static_cast<int64_t>(u >> 1) ^ -static_cast<int64_t>(u & 1); }

// Bounds-checked cursor over untrusted bytes. Every read returns nullopt
// (and may leave the position anywhere) when the input is short or the
// encoding is malformed; nothing ever reads past the end.
class Reader {
public:
    Reader() = default;
    explicit Reader(std::string_view d) : d_(d) {}
    Reader(const void* p, size_t n) : d_(static_cast<const char*>(p), n) {}

    [[nodiscard]] size_t pos() const { return pos_; }
    [[nodiscard]] size_t size() const { return d_.size(); }
    [[nodiscard]] size_t rest() const { return d_.size() - pos_; }
    [[nodiscard]] bool done() const { return pos_ >= d_.size(); }
    [[nodiscard]] std::string_view remaining() const { return d_.substr(pos_); }
    [[nodiscard]] std::string_view data() const { return d_; }

    std::optional<uint8_t> u8();
    std::optional<std::string_view> take(size_t n);
    std::optional<uint64_t> varint();
    std::optional<int64_t> svarint();
    std::optional<uint16_t> u16();
    std::optional<uint32_t> u32();
    std::optional<uint64_t> u64();
    std::optional<int32_t> i32();
    std::optional<int64_t> i64();
    std::optional<std::string_view> str();    // varint length + bytes
    std::optional<std::string_view> str16();  // u16 length + bytes

private:
    std::string_view d_;
    size_t pos_ = 0;
};

uint32_t crc32(std::string_view data);
inline uint32_t crc32(const void* p, size_t n) { return crc32(std::string_view(static_cast<const char*>(p), n)); }

// ------------------------------------------------------------------ integers

constexpr int64_t clamp_i64(int64_t v, int64_t lo, int64_t hi) { return v < lo ? lo : v > hi ? hi : v; }
// Clamp into i32 range excluding INT32_MIN (the "absent" marker).
constexpr int32_t clamp32(int64_t v) {
    return static_cast<int32_t>(clamp_i64(v, int64_t{std::numeric_limits<int32_t>::min()} + 1, std::numeric_limits<int32_t>::max()));
}
// Zig @divFloor / @mod for b > 0.
constexpr int64_t div_floor(int64_t a, int64_t b) {
    int64_t q = a / b;
    if ((a % b != 0) && ((a < 0) != (b < 0))) q--;
    return q;
}
constexpr int64_t mod_floor(int64_t a, int64_t b) { return a - div_floor(a, b) * b; }
constexpr int64_t sat_add(int64_t a, int64_t b) {
    int64_t r = 0;
    if (__builtin_add_overflow(a, b, &r)) return b > 0 ? std::numeric_limits<int64_t>::max() : std::numeric_limits<int64_t>::min();
    return r;
}
constexpr int64_t sat_sub(int64_t a, int64_t b) {
    int64_t r = 0;
    if (__builtin_sub_overflow(a, b, &r)) return b < 0 ? std::numeric_limits<int64_t>::max() : std::numeric_limits<int64_t>::min();
    return r;
}
constexpr int64_t sat_mul(int64_t a, int64_t b) {
    int64_t r = 0;
    if (__builtin_mul_overflow(a, b, &r))
        return ((a < 0) != (b < 0)) ? std::numeric_limits<int64_t>::min() : std::numeric_limits<int64_t>::max();
    return r;
}
// Two's-complement wrapping add (the format's delta semantics).
constexpr int64_t wrap_add(int64_t a, int64_t b) { return static_cast<int64_t>(static_cast<uint64_t>(a) + static_cast<uint64_t>(b)); }
constexpr int64_t wrap_sub(int64_t a, int64_t b) { return static_cast<int64_t>(static_cast<uint64_t>(a) - static_cast<uint64_t>(b)); }
// Untrusted times beyond +-2^62 s are rejected before any arithmetic.
constexpr bool sane_time(int64_t t) { return t > -(int64_t{1} << 62) && t < (int64_t{1} << 62); }
// round(x) to i64, saturating, NaN -> 0 (never UB, unlike a cast).
int64_t f2i(double x);

// ------------------------------------------------------------------ files

// Whole file, failing with EFBIG above max bytes.
Result<std::string> read_file(const std::string& path, size_t max = size_t{64} << 20);
// One read(2) into s's spare capacity (at least min_room bytes; growth is
// geometric and the new bytes are never zeroed), appending what was read.
// Returns read's result with errno kept.
ssize_t read_append(int fd, std::string& s, size_t min_room = 65536);
// Small sysfs-style file, whitespace-trimmed; nullopt when unreadable.
std::optional<std::string> read_small(const std::string& path, size_t cap = 4096);
Result<> write_all(int fd, std::string_view data);
// Write dir/.tmp-name, fsync, rename to dir/name, fsync dir.
Result<> write_atomic(const std::string& dir, const std::string& name, std::string_view data);
// Atomic replace rename (MoveFileExW MOVEFILE_REPLACE_EXISTING on Windows).
Result<> rename_replace(const std::string& from, const std::string& to);
Result<> mkdirp(const std::string& path);
bool path_exists(const std::string& path);
int64_t file_size(const std::string& path);  // -1 when missing
// Make a file's data and metadata durable: fcntl(F_FULLFSYNC) on macOS
// (plain fsync() leaves the data in the drive's write cache there), falling
// back to fsync() where the file system refuses it; fsync() elsewhere.
int fsync_full(int fd);
void fsync_dir(const std::string& dir);
// Entry names without . and ..; nullopt when the directory cannot be opened.
std::optional<std::vector<std::string>> list_dir(const std::string& path);

// ------------------------------------------------------------------ time

int64_t now_s();
int64_t now_ns();   // realtime
uint64_t mono_ns();
void sleep_ms(uint64_t ms);
// 30s 15m 12h 7d 2w 3mo 1y (bare number = seconds) -> seconds.
std::optional<int64_t> parse_duration(std::string_view s);
// Epoch seconds, a duration back from now, or local YYYY-MM-DD[ HH:MM[:SS]].
std::optional<int64_t> parse_time(std::string_view s, int64_t now);
std::string fmt_local(int64_t t);  // "2026-12-06 14:05"

std::string hostname_short();
std::string getenv_or(const char* name, std::string_view dflt);
std::string home_path(std::string_view rel);  // $HOME/rel

// ------------------------------------------------------------------ text

// Whole token must be decimal (optional leading '+'); nullopt on overflow.
std::optional<uint64_t> parse_u64(std::string_view s);
// Trims " \n\t" first; optional sign.
std::optional<int64_t> parse_i64(std::string_view s);
// strtod over the whole token (no leading whitespace).
std::optional<double> parse_f64(std::string_view s);
std::string_view trim(std::string_view s, std::string_view set = " \t\r\n");
// Round to `digits` significant figures (0 for v <= 0 or NaN).
double sig(double v, int digits);

// Splits on '\n'; a trailing newline yields a final empty line (as Zig's
// splitScalar). Usage: Lines ls(text); while (auto l = ls.next()) ...
class Lines {
public:
    explicit Lines(std::string_view s) : s_(s) {}
    std::optional<std::string_view> next();

private:
    std::string_view s_;
    bool done_ = false;
};

// Tokens separated by runs of ' ' or '\t' (Zig tokenizeAny " \t").
class Fields {
public:
    explicit Fields(std::string_view s) : s_(s) {}
    std::optional<std::string_view> next();

private:
    std::string_view s_;
};

// Generic split on one delimiter (Zig splitScalar semantics: empty pieces kept).
class Split {
public:
    Split(std::string_view s, char d) : s_(s), d_(d) {}
    std::optional<std::string_view> next();
    [[nodiscard]] std::string_view rest() const { return done_ ? std::string_view{} : s_; }

private:
    std::string_view s_;
    char d_;
    bool done_ = false;
};

// ------------------------------------------------------------------ formatting

// Format a double the way Zig's "{d}" (prec < 0) and "{d:.N}" do: shortest
// round-trip digits in plain decimal notation; with prec >= 0 those digits
// are rounded half up to prec decimals.
std::string zfmt(double v, int prec = -1);
void zfmt_to(std::string& out, double v, int prec = -1);
// "512 B", "1.5 KiB" ... like Zig's humanBytes helper.
std::string human_bytes(double n);

// Buffered stdout (flushed explicitly and at exit by main).
void out_write(std::string_view s);
template <class... A>
void out(std::format_string<A...> f, A&&... a) {
    out_write(std::format(f, std::forward<A>(a)...));
}
void out_flush();
// Pad to width: align '<' left, '>' right.
void out_pad(std::string_view s, int width, char align);

void eprint_str(std::string_view s);
template <class... A>
void eprint(std::format_string<A...> f, A&&... a) {
    eprint_str(std::format(f, std::forward<A>(a)...));
}

}  // namespace vitals
