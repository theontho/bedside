// Terminal output: diffed cell grid, SGR encoding and raw mode (term.zig).
#include "term.hpp"

#include "util.hpp"

#if VITALS_WINDOWS
#include <io.h>
#include <windows.h>
#else
#include <sys/ioctl.h>
#include <unistd.h>
#endif

#include <algorithm>
#include <cerrno>
#include <cstdlib>
#include <cstring>
#include <format>

namespace vitals {

ColorMode color_mode = ColorMode::X256;

ColorMode detect_color_mode() {
    const char* ct = std::getenv("COLORTERM");
    if (ct == nullptr) return ColorMode::X256;
    std::string_view v(ct);
    return v == "truecolor" || v == "24bit" ? ColorMode::Truecolor : ColorMode::X256;
}

namespace {

uint8_t q6(uint8_t x) {
    if (x < 48) return 0;
    if (x < 115) return 1;
    return static_cast<uint8_t>((unsigned{x} - 35) / 40);
}
int lvl6(uint8_t i) { return i == 0 ? 0 : 55 + int{i} * 40; }
int dist3(int ar, int ag, int ab, int br, int bg, int bb) {
    return (ar - br) * (ar - br) + (ag - bg) * (ag - bg) + (ab - bb) * (ab - bb);
}

size_t seq_len(uint8_t c) {
    if (c < 0x80) return 1;
    if ((c & 0xE0) == 0xC0) return 2;
    if ((c & 0xF0) == 0xE0) return 3;
    if ((c & 0xF8) == 0xF0) return 4;
    return 0;
}

}  // namespace

// Nearest xterm-256 index for an RGB colour (6x6x6 cube or the grey ramp).
uint8_t to256(uint8_t r, uint8_t g, uint8_t b) {
    uint8_t qr = q6(r), qg = q6(g), qb = q6(b);
    auto cube = static_cast<uint8_t>(16 + 36 * qr + 6 * qg + qb);
    int avg = (int{r} + g + b) / 3;
    int gi = avg > 238 ? 23 : (avg - 3 < 0 ? 0 : static_cast<int>(div_floor(avg - 3, 10)));
    int gv = 8 + gi * 10;
    int dc = dist3(r, g, b, lvl6(qr), lvl6(qg), lvl6(qb));
    int dg = dist3(r, g, b, gv, gv, gv);
    return dg < dc ? static_cast<uint8_t>(232 + gi) : cube;
}

// ------------------------------------------------------------ UTF-8

// Strict decode of one sequence of length k at p (std.unicode.utf8Decode):
// bad continuation bytes, overlong forms, surrogates and values past
// U+10FFFF are errors.
std::optional<uint32_t> utf8_decode(const uint8_t* p, size_t k) {
    uint32_t cp = k == 1 ? p[0] : k == 2 ? (p[0] & 0x1Fu) : k == 3 ? (p[0] & 0x0Fu) : (p[0] & 0x07u);
    for (size_t j = 1; j < k; j++) {
        if ((p[j] & 0xC0) != 0x80) return std::nullopt;
        cp = (cp << 6) | (p[j] & 0x3Fu);
    }
    if ((k == 2 && cp < 0x80) || (k == 3 && cp < 0x800) || (k == 4 && cp < 0x10000)) return std::nullopt;
    if (cp >= 0xD800 && cp <= 0xDFFF) return std::nullopt;
    if (cp > 0x10FFFF) return std::nullopt;
    return cp;
}

// Next codepoint of text from anywhere (Zig Screen.text since 627a5cd): a
// byte that does not start a valid, complete sequence is one U+FFFD.
uint32_t utf8_next(std::string_view s, size_t& i) {
    auto p = reinterpret_cast<const uint8_t*>(s.data()) + i;
    size_t left = s.size() - i;
    size_t k = seq_len(p[0]);
    if (k != 0 && k <= left)
        if (auto cp = utf8_decode(p, k)) {
            i += k;
            return *cp;
        }
    i += 1;
    return 0xFFFD;
}

// Codepoints, or the byte length when s is not valid UTF-8
// (utf8CountCodepoints catch s.len).
size_t ulen(std::string_view s) {
    size_t i = 0, cnt = 0, n = s.size();
    auto b = reinterpret_cast<const uint8_t*>(s.data());
    while (i < n) {
        size_t k = seq_len(b[i]);
        if (k == 0 || k > n - i || !utf8_decode(b + i, k)) return n;
        i += k;
        cnt++;
    }
    return cnt;
}

// The first n codepoints of s, never ending inside a sequence (tui.ucut).
std::string_view ucut(std::string_view s, size_t n) {
    size_t i = 0, k = 0;
    auto b = reinterpret_cast<const uint8_t*>(s.data());
    while (i < s.size() && k < n) {
        size_t l = seq_len(b[i]);
        if (l == 0) l = 1;
        if (i + l > s.size()) break;
        i += l;
        k++;
    }
    return s.substr(0, i);
}

void utf8_put(std::string& o, uint32_t cp) {
    if (cp < 0x80) {
        o.push_back(static_cast<char>(cp));
    } else if (cp < 0x800) {
        o.push_back(static_cast<char>(0xC0 | (cp >> 6)));
        o.push_back(static_cast<char>(0x80 | (cp & 0x3F)));
    } else if (cp >= 0xD800 && cp < 0xE000) {
        o.push_back('?');
    } else if (cp < 0x10000) {
        o.push_back(static_cast<char>(0xE0 | (cp >> 12)));
        o.push_back(static_cast<char>(0x80 | ((cp >> 6) & 0x3F)));
        o.push_back(static_cast<char>(0x80 | (cp & 0x3F)));
    } else if (cp > 0x10FFFF) {
        o.push_back('?');
    } else {
        o.push_back(static_cast<char>(0xF0 | (cp >> 18)));
        o.push_back(static_cast<char>(0x80 | ((cp >> 12) & 0x3F)));
        o.push_back(static_cast<char>(0x80 | ((cp >> 6) & 0x3F)));
        o.push_back(static_cast<char>(0x80 | (cp & 0x3F)));
    }
}

// ------------------------------------------------------------ screen

void Screen::resize(size_t nw, size_t nh) {
    if (nw == w && nh == h && !back.empty()) return;
    size_t n = nw * nh;
    if (n == 0) n = 1;
    back.assign(n, Cell{});
    front.assign(n, Cell{});
    out_.clear();
    out_.reserve(nw * nh * 24 + 64);
    w = nw;
    h = nh;
    full = true;
    clear();
}

void Screen::resize_grid(size_t nw, size_t nh) {
    if (nw == w && nh == h && !back.empty()) return;
    back.assign(std::max<size_t>(nw * nh, 1), Cell{});
    w = nw;
    h = nh;
}

void Screen::clear() {
    for (size_t i = 0; i < w * h; i++) back[i] = Cell{};
}

void Screen::put(size_t x, size_t y, uint32_t ch, Style st) {
    if (x >= w || y >= h) {
        clipped++;
        return;
    }
    back[y * w + x] = Cell{ch, st};
}

size_t Screen::text(size_t x, size_t y, std::string_view s, Style st, size_t maxw) {
    size_t n = 0, i = 0;
    while (i < s.size()) {
        if (n >= maxw) break;
        uint32_t cp = utf8_next(s, i);
        put(x + n, y, cp, st);
        n++;
    }
    return n;
}

void Screen::repeat(size_t x, size_t y, uint32_t ch, size_t n, Style st) {
    for (size_t i = 0; i < n; i++) put(x + i, y, ch, st);
}

namespace {

void ink_sgr(std::string& t, Ink ink, bool bg) {
    static constexpr std::string_view fgs[] = {"", ";31", ";32", ";33", ";34", ";35", ";36", ";37"};
    static constexpr std::string_view bgs[] = {"", ";41", ";42", ";43", ";44", ";45", ";46", ";47"};
    switch (ink_kind(ink)) {
    case kInkDefault: break;
    case kInkAnsi: t += (bg ? bgs : fgs)[ink & 7]; break;
    case kInkX256: std::format_to(std::back_inserter(t), ";{};5;{}", bg ? 48 : 38, ink & 0xff); break;
    default:
        if (color_mode == ColorMode::Truecolor)
            std::format_to(std::back_inserter(t), ";{};2;{};{};{}", bg ? 48 : 38, ink_r(ink), ink_g(ink), ink_b(ink));
        else
            std::format_to(std::back_inserter(t), ";{};5;{}", bg ? 48 : 38, to256(ink_r(ink), ink_g(ink), ink_b(ink)));
    }
}

}  // namespace

void Screen::sgr(std::string& out, Style st) {
    out += "\x1b[0";
    if (st.bold) out += ";1";
    if (st.dim) out += ";2";
    ink_sgr(out, st.fg, false);
    ink_sgr(out, st.bg, true);
    out += 'm';
}

size_t Screen::flush(int fd) {
    std::string& o = out_;
    o.clear();
    if (full) o += "\x1b[0m\x1b[2J";
    bool have_st = false;
    uint64_t cur = 0;
    size_t cx = SIZE_MAX, cy = SIZE_MAX;
    for (size_t y = 0; y < h; y++) {
        for (size_t x = 0; x < w; x++) {
            size_t i = y * w + x;
            const Cell& b = back[i];
            uint64_t bits = b.st.bits();
            if (!full && b.ch == front[i].ch && bits == front[i].st.bits()) continue;
            if (cy != y || cx != x) std::format_to(std::back_inserter(o), "\x1b[{};{}H", y + 1, x + 1);
            if (!have_st || cur != bits) {
                sgr(o, b.st);
                cur = bits;
                have_st = true;
            }
            utf8_put(o, b.ch);
            cx = x + 1;
            cy = y;
        }
    }
    size_t p = o.size();
    if (p > 0) {
        o += "\x1b[0m";
        p = o.size();
        (void)write_all(fd, o);
    }
    front = back;
    full = false;
    return p;
}

// ------------------------------------------------------------ terminal mode

namespace {
// write(2) until done; async-signal-safe.
void write_raw(int fd, const char* p, size_t n) {
    while (n > 0) {
#if VITALS_WINDOWS
        const ssize_t r = ::_write(fd, p, static_cast<unsigned>(std::min<size_t>(n, size_t{INT_MAX})));
#else
        const ssize_t r = ::write(fd, p, n);
#endif
        if (r < 0 && errno == EINTR) continue;
        if (r <= 0) return;
        p += r;
        n -= static_cast<size_t>(r);
    }
}
}  // namespace

void RawTerm::enter() {
#if VITALS_WINDOWS
    HANDLE hi = ::GetStdHandle(STD_INPUT_HANDLE);
    HANDLE ho = ::GetStdHandle(STD_OUTPUT_HANDLE);
    DWORD m = 0;
    if (!saved_ok_ && ::GetConsoleMode(hi, &m)) {
        saved_in_mode_ = m;
        saved_ok_ = true;
    }
    if (!saved_out_ok_ && ::GetConsoleMode(ho, &m)) {
        saved_out_mode_ = m;
        saved_out_ok_ = true;
        UINT cp = ::GetConsoleOutputCP();
        if (cp != CP_UTF8) {
            saved_cp_ = cp;
            ::SetConsoleOutputCP(CP_UTF8);
        }
    }
    enter_tty(saved_out_ok_ || ::_isatty(out_) != 0);
#else
    if (!saved_ok_ && isatty(in_)) {
        struct termios tio{};
        if (tcgetattr(in_, &tio) == 0) {
            saved_ = tio;
            saved_ok_ = true;
        }
    }
    enter_tty(isatty(out_) != 0);
#endif
}

void RawTerm::enter_tty(bool out_tty) {
#if VITALS_WINDOWS
    if (saved_ok_) {
        DWORD raw = ENABLE_VIRTUAL_TERMINAL_INPUT | ENABLE_WINDOW_INPUT | ENABLE_PROCESSED_INPUT | ENABLE_EXTENDED_FLAGS;
        ::SetConsoleMode(::GetStdHandle(STD_INPUT_HANDLE), raw);
    }
    if (saved_out_ok_) {
        DWORD om = saved_out_mode_ | ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING | DISABLE_NEWLINE_AUTO_RETURN;
        ::SetConsoleMode(::GetStdHandle(STD_OUTPUT_HANDLE), om);
    }
#else
    if (saved_ok_) {
        struct termios tio = saved_;
        tio.c_lflag &= ~static_cast<tcflag_t>(ICANON | ECHO);
        tio.c_cc[VMIN] = 1;
        tio.c_cc[VTIME] = 0;
        tcsetattr(in_, TCSAFLUSH, &tio);
    }
#endif
    char b[64];
    size_t n = 0;
    std::memcpy(b, kScreenOn.data(), kScreenOn.size());
    n = kScreenOn.size();
    mouse_active_ = mouse_ && out_tty;
    if (mouse_active_) {
        std::memcpy(b + n, kMouseOn.data(), kMouseOn.size());
        n += kMouseOn.size();
    }
    active_ = 1;
    write_raw(out_, b, n);
}

void RawTerm::leave() {
    if (!active_) return;
    char b[64];
    size_t n = 0;
    if (mouse_active_) {
        std::memcpy(b, kMouseOff.data(), kMouseOff.size());
        n = kMouseOff.size();
    }
    std::memcpy(b + n, kScreenOff.data(), kScreenOff.size());
    n += kScreenOff.size();
    write_raw(out_, b, n);
    mouse_active_ = 0;
    active_ = 0;
#if VITALS_WINDOWS
    if (saved_ok_) ::SetConsoleMode(::GetStdHandle(STD_INPUT_HANDLE), saved_in_mode_);
    if (saved_out_ok_) ::SetConsoleMode(::GetStdHandle(STD_OUTPUT_HANDLE), saved_out_mode_);
    if (saved_cp_ != 0) {
        ::SetConsoleOutputCP(saved_cp_);
        saved_cp_ = 0;
    }
#else
    if (saved_ok_) tcsetattr(in_, TCSAFLUSH, &saved_);
#endif
}

void term_size(int fd, size_t& w, size_t& h) {
#if VITALS_WINDOWS
    (void)fd;
    CONSOLE_SCREEN_BUFFER_INFO info{};
    if (::GetConsoleScreenBufferInfo(::GetStdHandle(STD_OUTPUT_HANDLE), &info)) {
        const int cw = info.srWindow.Right - info.srWindow.Left + 1;
        const int ch = info.srWindow.Bottom - info.srWindow.Top + 1;
        if (cw > 0 && ch > 0) {
            w = static_cast<size_t>(cw);
            h = static_cast<size_t>(ch);
            return;
        }
    }
    w = 80;
    h = 24;
#else
    struct winsize ws{};
    if (ioctl(fd, TIOCGWINSZ, &ws) == 0 && ws.ws_col > 0 && ws.ws_row > 0) {
        w = ws.ws_col;
        h = ws.ws_row;
        return;
    }
    w = 80;
    h = 24;
#endif
}

}  // namespace vitals
