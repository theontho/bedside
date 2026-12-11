#include "util.hpp"

#include <algorithm>
#include <charconv>
#include <cmath>
#include <cstdlib>
#include <cstring>
#include <ctime>
#include <dirent.h>
#include <fcntl.h>
#include <sys/stat.h>
#include <unistd.h>

namespace vitals {

std::unexpected<Error> fail_errno(std::string_view what, int err) {
    return std::unexpected(Error{err, std::format("{}: {}", what, std::strerror(err))});
}
std::unexpected<Error> fail_errno(std::string_view what) { return fail_errno(what, errno); }

void Fd::reset(int fd) noexcept {
    if (fd_ >= 0 && fd_ != fd) ::close(fd_);
    fd_ = fd;
}

Fd open_fd(const std::string& path, int flags, mode_t mode) { return Fd(::open(path.c_str(), flags | O_CLOEXEC, mode)); }

// ------------------------------------------------------------------ bytes

void put_u16(std::string& b, uint16_t v) {
    char t[2] = {static_cast<char>(v), static_cast<char>(v >> 8)};
    b.append(t, 2);
}
void put_u32(std::string& b, uint32_t v) {
    char t[4];
    wr_le32(t, v);
    b.append(t, 4);
}
void put_u64(std::string& b, uint64_t v) {
    char t[8];
    wr_le64(t, v);
    b.append(t, 8);
}
void put_varint(std::string& b, uint64_t v) {
    while (v >= 0x80) {
        b.push_back(static_cast<char>((v & 0x7f) | 0x80));
        v >>= 7;
    }
    b.push_back(static_cast<char>(v));
}
void put_svarint(std::string& b, int64_t v) { put_varint(b, zigzag(v)); }
void put_str(std::string& b, std::string_view s) {
    put_varint(b, s.size());
    b.append(s);
}
void put_str16(std::string& b, std::string_view s) {
    if (s.size() > 0xffff) s = s.substr(0, 0xffff);
    put_u16(b, static_cast<uint16_t>(s.size()));
    b.append(s);
}

// ------------------------------------------------------------------ reader

std::optional<uint8_t> Reader::u8() {
    if (pos_ >= d_.size()) return std::nullopt;
    return static_cast<uint8_t>(d_[pos_++]);
}

std::optional<std::string_view> Reader::take(size_t n) {
    if (n > rest()) return std::nullopt;
    auto s = d_.substr(pos_, n);
    pos_ += n;
    return s;
}

std::optional<uint64_t> Reader::varint() {
    uint64_t v = 0;
    unsigned shift = 0;
    for (;;) {
        auto b = u8();
        if (!b) return std::nullopt;
        if (shift == 63 && *b > 1) return std::nullopt;
        v |= uint64_t{*b & 0x7fu} << shift;
        if (!(*b & 0x80)) return v;
        shift += 7;
        if (shift > 63) return std::nullopt;
    }
}

std::optional<int64_t> Reader::svarint() {
    auto u = varint();
    if (!u) return std::nullopt;
    return unzigzag(*u);
}

std::optional<uint16_t> Reader::u16() {
    auto p = take(2);
    if (!p) return std::nullopt;
    return le16(p->data());
}
std::optional<uint32_t> Reader::u32() {
    auto p = take(4);
    if (!p) return std::nullopt;
    return le32(p->data());
}
std::optional<uint64_t> Reader::u64() {
    auto p = take(8);
    if (!p) return std::nullopt;
    return le64(p->data());
}
std::optional<int32_t> Reader::i32() {
    auto u = u32();
    if (!u) return std::nullopt;
    return static_cast<int32_t>(*u);
}
std::optional<int64_t> Reader::i64() {
    auto u = u64();
    if (!u) return std::nullopt;
    return static_cast<int64_t>(*u);
}
std::optional<std::string_view> Reader::str() {
    auto n = varint();
    if (!n || *n > rest()) return std::nullopt;
    return take(static_cast<size_t>(*n));
}
std::optional<std::string_view> Reader::str16() {
    auto n = u16();
    if (!n) return std::nullopt;
    return take(*n);
}

// ------------------------------------------------------------------ crc32

// Slicing-by-8: the same hand-written algorithm as the other ports without a
// standard-library CRC (8 KiB of tables, 8 bytes per step, then the plain
// byte-at-a-time table for the tail). Little-endian hosts only.
namespace {
using CrcTables = std::array<std::array<uint32_t, 256>, 8>;
constexpr CrcTables make_crc_tables() {
    CrcTables t{};
    for (uint32_t i = 0; i < 256; i++) {
        uint32_t c = i;
        for (int k = 0; k < 8; k++) c = (c & 1) ? 0xEDB88320u ^ (c >> 1) : c >> 1;
        t[0][i] = c;
    }
    for (uint32_t i = 0; i < 256; i++)
        for (size_t k = 1; k < 8; k++) t[k][i] = (t[k - 1][i] >> 8) ^ t[0][t[k - 1][i] & 0xff];
    return t;
}
constexpr CrcTables kCrc = make_crc_tables();
}  // namespace

uint32_t crc32(std::string_view data) {
    const auto* p = reinterpret_cast<const unsigned char*>(data.data());
    size_t n = data.size();
    uint32_t c = 0xFFFFFFFFu;
    while (n >= 8) {
        uint32_t lo, hi;
        std::memcpy(&lo, p, 4);
        std::memcpy(&hi, p + 4, 4);
        lo ^= c;
        c = kCrc[7][lo & 0xff] ^ kCrc[6][(lo >> 8) & 0xff] ^ kCrc[5][(lo >> 16) & 0xff] ^ kCrc[4][lo >> 24] ^
            kCrc[3][hi & 0xff] ^ kCrc[2][(hi >> 8) & 0xff] ^ kCrc[1][(hi >> 16) & 0xff] ^ kCrc[0][hi >> 24];
        p += 8;
        n -= 8;
    }
    while (n--) c = kCrc[0][(c ^ *p++) & 0xff] ^ (c >> 8);
    return c ^ 0xFFFFFFFFu;
}

int64_t f2i(double x) {
    if (std::isnan(x)) return 0;
    x = std::round(x);
    if (x >= 9223372036854775807.0) return std::numeric_limits<int64_t>::max();
    if (x <= -9223372036854775808.0) return std::numeric_limits<int64_t>::min();
    return static_cast<int64_t>(x);
}

// ------------------------------------------------------------------ files

ssize_t read_append(int fd, std::string& s, size_t min_room) {
    const size_t old = s.size();
    const size_t room = std::max(s.capacity() - old, min_room);
    ssize_t r = 0;
    int err = 0;
    s.resize_and_overwrite(old + room, [&](char* p, size_t) {
        r = ::read(fd, p + old, room);
        if (r < 0) err = errno;
        return old + (r > 0 ? static_cast<size_t>(r) : 0);
    });
    if (r < 0) errno = err;
    return r;
}

Result<std::string> read_file(const std::string& path, size_t max) {
    Fd fd = open_fd(path, O_RDONLY);
    if (!fd) return fail_errno(path);
    std::string out;
    for (;;) {
        ssize_t r = read_append(fd.get(), out);
        if (r < 0) {
            if (errno == EINTR) continue;
            return fail_errno(path);
        }
        if (r == 0) break;
        if (out.size() > max) return fail_errno(path, EFBIG);
    }
    return out;
}

std::optional<std::string> read_small(const std::string& path, size_t cap) {
    Fd fd = open_fd(path, O_RDONLY);
    if (!fd) return std::nullopt;
    std::string buf(cap, '\0');
    size_t n = 0;
    while (n < cap) {
        ssize_t r = ::pread(fd.get(), buf.data() + n, cap - n, static_cast<off_t>(n));
        if (r < 0) {
            if (errno == EINTR) continue;
            return std::nullopt;
        }
        if (r == 0) break;
        n += static_cast<size_t>(r);
    }
    buf.resize(n);
    return std::string(trim(buf));
}

Result<> write_all(int fd, std::string_view data) {
    while (!data.empty()) {
        ssize_t r = ::write(fd, data.data(), data.size());
        if (r < 0) {
            if (errno == EINTR) continue;
            return fail_errno("write");
        }
        data.remove_prefix(static_cast<size_t>(r));
    }
    return {};
}

int fsync_full(int fd) {
#ifdef __APPLE__
    if (::fcntl(fd, F_FULLFSYNC) == 0) return 0;
#endif
    return ::fsync(fd);
}

void fsync_dir(const std::string& dir) {
    Fd fd = open_fd(dir, O_RDONLY | O_DIRECTORY);
    if (fd) fsync_full(fd.get());
}

Result<> write_atomic(const std::string& dir, const std::string& name, std::string_view data) {
    std::string tmp = dir + "/.tmp-" + name;
    std::string fin = dir + "/" + name;
    Result<> rc;
    {
        Fd fd = open_fd(tmp, O_WRONLY | O_CREAT | O_TRUNC, 0600);
        if (!fd) return fail_errno(tmp);
        rc = write_all(fd.get(), data);
        if (rc && fsync_full(fd.get()) != 0) rc = fail_errno("fsync " + tmp);
    }
    if (rc && ::rename(tmp.c_str(), fin.c_str()) != 0) rc = fail_errno("rename " + fin);
    if (!rc) {
        ::unlink(tmp.c_str());
        return rc;
    }
    fsync_dir(dir);
    return {};
}

Result<> mkdirp(const std::string& path) {
    for (size_t i = 1; i <= path.size(); i++) {
        if (i == path.size() || path[i] == '/') {
            std::string part = path.substr(0, i);
            if (::mkdir(part.c_str(), 0700) != 0 && errno != EEXIST) return fail_errno(part);
        }
    }
    return {};
}

bool path_exists(const std::string& path) { return ::access(path.c_str(), F_OK) == 0; }

int64_t file_size(const std::string& path) {
    struct stat st{};
    if (::stat(path.c_str(), &st) != 0) return -1;
    return static_cast<int64_t>(st.st_size);
}

std::optional<std::vector<std::string>> list_dir(const std::string& path) {
    DIR* d = ::opendir(path.c_str());
    if (!d) return std::nullopt;
    ScopeExit close_dir([d] { ::closedir(d); });
    std::vector<std::string> out;
    while (dirent* e = ::readdir(d)) {
        std::string_view n = e->d_name;
        if (n == "." || n == "..") continue;
        out.emplace_back(n);
    }
    return out;
}

// ------------------------------------------------------------------ time

int64_t now_s() {
    timespec ts{};
    clock_gettime(CLOCK_REALTIME, &ts);
    return static_cast<int64_t>(ts.tv_sec);
}

int64_t now_ns() {
    timespec ts{};
    clock_gettime(CLOCK_REALTIME, &ts);
    return static_cast<int64_t>(ts.tv_sec) * 1000000000LL + ts.tv_nsec;
}

uint64_t mono_ns() {
    timespec ts{};
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return static_cast<uint64_t>(ts.tv_sec) * 1000000000ULL + static_cast<uint64_t>(ts.tv_nsec);
}

void sleep_ms(uint64_t ms) {
    timespec ts{static_cast<time_t>(ms / 1000), static_cast<long>((ms % 1000) * 1000000)};
    while (nanosleep(&ts, &ts) != 0 && errno == EINTR) {
    }
}

std::optional<int64_t> parse_duration(std::string_view s) {
    size_t i = 0;
    while (i < s.size() && s[i] >= '0' && s[i] <= '9') i++;
    if (i == 0 || i > 18) return std::nullopt;
    int64_t n = 0;
    for (size_t k = 0; k < i; k++) n = n * 10 + (s[k] - '0');
    std::string_view u = s.substr(i);
    int64_t mult = 0;
    if (u.empty() || u == "s") mult = 1;
    else if (u == "m" || u == "min") mult = 60;
    else if (u == "h") mult = 3600;
    else if (u == "d") mult = 86400;
    else if (u == "w") mult = 7 * 86400;
    else if (u == "mo") mult = 30 * 86400;
    else if (u == "y") mult = 365 * 86400;
    else return std::nullopt;
    if (n > std::numeric_limits<int64_t>::max() / mult) return std::nullopt;
    return n * mult;
}

namespace {
bool num_field(std::string_view s, size_t at, size_t n, int& out) {
    if (at + n > s.size()) return false;
    int v = 0;
    for (size_t i = at; i < at + n; i++) {
        if (s[i] < '0' || s[i] > '9') return false;
        v = v * 10 + (s[i] - '0');
    }
    out = v;
    return true;
}
}  // namespace

std::optional<int64_t> parse_time(std::string_view s, int64_t now) {
    if (auto d = parse_duration(s)) {
        if (s.find_first_of("smhdwy") == std::string_view::npos && *d > 1000000000) return *d;
        return now - *d;
    }
    if (s.size() < 10 || s[4] != '-' || s[7] != '-') return std::nullopt;
    std::tm tm{};
    int y = 0, m = 0, dd = 0;
    if (!num_field(s, 0, 4, y) || !num_field(s, 5, 2, m) || !num_field(s, 8, 2, dd)) return std::nullopt;
    tm.tm_year = y - 1900;
    tm.tm_mon = m - 1;
    tm.tm_mday = dd;
    tm.tm_isdst = -1;
    if (s.size() >= 16 && (s[10] == 'T' || s[10] == ' ')) {
        if (!num_field(s, 11, 2, tm.tm_hour) || !num_field(s, 14, 2, tm.tm_min)) return std::nullopt;
        if (s.size() >= 19 && !num_field(s, 17, 2, tm.tm_sec)) tm.tm_sec = 0;
    }
    return static_cast<int64_t>(std::mktime(&tm));
}

std::string fmt_local(int64_t t) {
    // Years 0..9999 only (as Zig sys.localTm): times can come from another
    // host or from disk.
    time_t tt = static_cast<time_t>(clamp_i64(t, -62'167'219'200 + 86400, 253'402'300'799 - 86400));
    std::tm tm{};
    localtime_r(&tt, &tm);
    return std::format("{:04}-{:02}-{:02} {:02}:{:02}", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min);
}

std::string hostname_short() {
    char buf[256];
    if (::gethostname(buf, sizeof buf) != 0) return "localhost";
    buf[sizeof buf - 1] = 0;
    std::string s = buf;
    if (auto dot = s.find('.'); dot != std::string::npos) s.resize(dot);
    return s;
}

std::string getenv_or(const char* name, std::string_view dflt) {
    const char* v = std::getenv(name);
    return v ? std::string(v) : std::string(dflt);
}

std::string home_path(std::string_view rel) { return getenv_or("HOME", "/tmp") + "/" + std::string(rel); }

// ------------------------------------------------------------------ text

std::optional<uint64_t> parse_u64(std::string_view s) {
    size_t i = 0;
    if (!s.empty() && s[0] == '+') i = 1;
    if (i == s.size()) return std::nullopt;
    uint64_t v = 0;
    for (; i < s.size(); i++) {
        if (s[i] < '0' || s[i] > '9') return std::nullopt;
        uint64_t d = static_cast<uint64_t>(s[i] - '0');
        if (v > (std::numeric_limits<uint64_t>::max() - d) / 10) return std::nullopt;
        v = v * 10 + d;
    }
    return v;
}

std::optional<int64_t> parse_i64(std::string_view s) {
    std::string_view t = trim(s, " \n\t");
    bool neg = false;
    size_t i = 0;
    if (!t.empty() && (t[0] == '-' || t[0] == '+')) {
        neg = t[0] == '-';
        i = 1;
    }
    if (i == 1 && t.size() > 1 && t[1] == '+') return std::nullopt;
    auto u = parse_u64(t.substr(i));
    if (!u) return std::nullopt;
    constexpr uint64_t kMax = static_cast<uint64_t>(std::numeric_limits<int64_t>::max());
    if (neg) {
        if (*u > kMax + 1) return std::nullopt;
        if (*u == kMax + 1) return std::numeric_limits<int64_t>::min();
        return -static_cast<int64_t>(*u);
    }
    if (*u > kMax) return std::nullopt;
    return static_cast<int64_t>(*u);
}

std::optional<double> parse_f64(std::string_view s) {
    char tmp[64];
    if (s.empty() || s.size() >= sizeof tmp) return std::nullopt;
    std::memcpy(tmp, s.data(), s.size());
    tmp[s.size()] = 0;
    if (tmp[0] == ' ' || tmp[0] == '\t' || tmp[0] == '\n' || tmp[0] == '\r' || tmp[0] == '\v' || tmp[0] == '\f')
        return std::nullopt;
    char* e = nullptr;
    double v = std::strtod(tmp, &e);
    if (*e) return std::nullopt;
    return v;
}

std::string_view trim(std::string_view s, std::string_view set) {
    while (!s.empty() && set.find(s.front()) != std::string_view::npos) s.remove_prefix(1);
    while (!s.empty() && set.find(s.back()) != std::string_view::npos) s.remove_suffix(1);
    return s;
}

double sig(double v, int digits) {
    if (!(v > 0)) return 0;
    double mag = std::floor(std::log10(v)) + 1;
    double p = std::pow(10, mag - digits);
    if (p <= 1) return std::round(v);
    return std::round(v / p) * p;
}

std::optional<std::string_view> Lines::next() {
    if (done_) return std::nullopt;
    auto nl = s_.find('\n');
    if (nl == std::string_view::npos) {
        done_ = true;
        return s_;
    }
    auto line = s_.substr(0, nl);
    s_.remove_prefix(nl + 1);
    return line;
}

std::optional<std::string_view> Fields::next() {
    size_t i = 0;
    while (i < s_.size() && (s_[i] == ' ' || s_[i] == '\t')) i++;
    if (i == s_.size()) {
        s_ = {};
        return std::nullopt;
    }
    size_t j = i;
    while (j < s_.size() && s_[j] != ' ' && s_[j] != '\t') j++;
    auto tok = s_.substr(i, j - i);
    s_.remove_prefix(j);
    return tok;
}

std::optional<std::string_view> Split::next() {
    if (done_) return std::nullopt;
    auto at = s_.find(d_);
    if (at == std::string_view::npos) {
        done_ = true;
        return s_;
    }
    auto piece = s_.substr(0, at);
    s_.remove_prefix(at + 1);
    return piece;
}

// ------------------------------------------------------------------ formatting

namespace {
// Shortest round-trip decimal digits of v >= 0 (what Ryu gives Zig):
// mantissa digits and the power-of-ten exponent of the last digit.
void shortest(double v, uint64_t& mant, int& exp10) {
    char tmp[64];
    auto r = std::to_chars(tmp, tmp + sizeof tmp, v, std::chars_format::scientific);
    std::string_view s(tmp, static_cast<size_t>(r.ptr - tmp));
    auto epos = s.find('e');
    uint64_t m = 0;
    int nd = 0;
    for (char c : s.substr(0, epos)) {
        if (c >= '0' && c <= '9') {
            m = m * 10 + static_cast<uint64_t>(c - '0');
            nd++;
        }
    }
    int e = 0;
    std::string_view es = s.substr(epos + 1);
    if (!es.empty() && es[0] == '+') es.remove_prefix(1);
    std::from_chars(es.data(), es.data() + es.size(), e);
    while (m != 0 && m % 10 == 0) {
        m /= 10;
        nd--;
    }
    if (m == 0) {
        mant = 0;
        exp10 = 0;
        return;
    }
    mant = m;
    exp10 = e - (nd - 1);
}

unsigned dec_len(uint64_t v) {
    unsigned n = 1;
    while (v >= 10) {
        v /= 10;
        n++;
    }
    return n;
}

bool pow10ish(uint64_t n) {
    while (n != 0) {
        if (n % 10 != 0) return false;
        n /= 10;
    }
    return true;
}
}  // namespace

void zfmt_to(std::string& b, double v, int prec) {
    if (std::isnan(v)) {
        b += std::signbit(v) ? "-nan" : "nan";
        return;
    }
    if (std::isinf(v)) {
        b += v < 0 ? "-inf" : "inf";
        return;
    }
    bool neg = std::signbit(v);
    uint64_t m = 0;
    int e = 0;
    shortest(std::fabs(v), m, e);
    unsigned olen = dec_len(m);
    if (prec >= 0) {
        size_t round_digit = 0;
        if (e > 0) {
            round_digit = (olen - 1) + static_cast<size_t>(prec) + static_cast<size_t>(e);
        } else {
            size_t min_exp = static_cast<size_t>(-e);
            if (static_cast<size_t>(prec) + olen > min_exp) round_digit = static_cast<size_t>(prec) + olen - min_exp;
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
            // Zig keeps the rounding digit when not rounding up.
        }
        olen = dec_len(m);
    }
    std::string digits = std::to_string(m);
    size_t base = b.size();
    if (neg) b.push_back('-');
    int dp = e + static_cast<int>(olen);
    if (dp <= 0) {
        b += "0.";
        size_t dpi = b.size();
        b.append(static_cast<size_t>(-dp), '0');
        b.append(digits, 0, olen);
        if (prec >= 0) {
            size_t written = b.size() - dpi;
            for (size_t i = written; i < static_cast<size_t>(prec); i++) b.push_back('0');
            b.resize(dpi + static_cast<size_t>(prec) - (prec == 0));
        }
    } else if (static_cast<unsigned>(dp) >= olen) {
        b.append(digits, 0, olen);
        b.append(static_cast<size_t>(dp) - olen, '0');
        if (prec > 0) {
            b.push_back('.');
            b.append(static_cast<size_t>(prec), '0');
        }
    } else {
        b.append(digits, 0, static_cast<size_t>(dp));
        b.push_back('.');
        size_t dpi = b.size();
        b.append(digits, static_cast<size_t>(dp), olen - static_cast<unsigned>(dp));
        if (prec >= 0) {
            size_t written = olen - static_cast<unsigned>(dp);
            for (size_t i = written; i < static_cast<size_t>(prec); i++) b.push_back('0');
            b.resize(dpi + static_cast<size_t>(prec) - (prec == 0));
        }
    }
    (void)base;
}

std::string zfmt(double v, int prec) {
    std::string s;
    zfmt_to(s, v, prec);
    return s;
}

std::string human_bytes(double n) {
    static constexpr std::array<std::string_view, 5> kUnits = {"B", "KiB", "MiB", "GiB", "TiB"};
    double v = n;
    size_t i = 0;
    while (std::fabs(v) >= 1024 && i + 1 < kUnits.size()) {
        v /= 1024;
        i++;
    }
    if (i == 0) return zfmt(v, 0) + " B";
    return zfmt(v, 1) + " " + std::string(kUnits[i]);
}

// ------------------------------------------------------------------ stdout

namespace {
// 64 KiB, as every port: a full buffer is written before an append that would
// overflow it, and a write larger than the buffer goes straight out
constexpr size_t kOutCap = 65536;
std::string& obuf() {
    static std::string b = [] {
        std::string s;
        s.reserve(kOutCap);
        return s;
    }();
    return b;
}
}  // namespace

void out_flush() {
    auto& b = obuf();
    (void)write_all(1, b);
    b.clear();
}

void out_write(std::string_view s) {
    auto& b = obuf();
    if (s.size() > kOutCap - b.size()) out_flush();
    if (s.size() > kOutCap) {
        (void)write_all(1, s);
        return;
    }
    b.append(s);
}

void out_pad(std::string_view s, int width, char align) {
    int n = static_cast<int>(s.size());
    std::string pad(n < width ? static_cast<size_t>(width - n) : 0, ' ');
    if (align == '>') out_write(pad);
    out_write(s);
    if (align == '<') out_write(pad);
}

void eprint_str(std::string_view s) { (void)write_all(2, s); }

}  // namespace vitals
