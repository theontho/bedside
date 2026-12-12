// Terminal output (term.zig): a cell grid with front/back buffers; each frame
// writes only the changed cells (cursor moves + SGR + UTF-8) in one write().
// Buffers are sized on resize only, so steady-state rendering does not
// allocate. RawTerm puts the terminal in raw mode and restores it (RAII).
#pragma once

#if !defined(_WIN32)
#include <termios.h>
#endif

#include <csignal>

#include <cstdint>
#include <optional>
#include <string>
#include <string_view>
#include <vector>

namespace vitals {

// Zig's ?f64.
using OptD = std::optional<double>;

// ------------------------------------------------------------ colours

enum Ansi : int { kDefault = 0, kRed, kGreen, kYellow, kBlue, kMagenta, kCyan, kWhite };
enum InkKind : unsigned { kInkDefault = 0, kInkAnsi = 1, kInkX256 = 2, kInkRgb = 3 };

// Kind in bits 24..25, value in 0..23 (26 bits, as Zig's packed Ink).
using Ink = uint32_t;
constexpr unsigned ink_kind(Ink k) { return (k >> 24) & 3; }
constexpr Ink ink_ansi(int c) { return c == kDefault ? 0 : (uint32_t{kInkAnsi} << 24) | static_cast<uint32_t>(c); }
constexpr Ink ink_idx(uint8_t i) { return (uint32_t{kInkX256} << 24) | i; }
constexpr Ink ink_rgb(uint8_t r, uint8_t g, uint8_t b) {
    return (uint32_t{kInkRgb} << 24) | (uint32_t{r} << 16) | (uint32_t{g} << 8) | b;
}
constexpr Ink ink_hex(uint32_t rgb) { return (uint32_t{kInkRgb} << 24) | (rgb & 0xffffff); }
constexpr uint8_t ink_r(Ink k) { return static_cast<uint8_t>(k >> 16); }
constexpr uint8_t ink_g(Ink k) { return static_cast<uint8_t>(k >> 8); }
constexpr uint8_t ink_b(Ink k) { return static_cast<uint8_t>(k); }

struct Style {
    Ink fg = 0, bg = 0;
    bool bold = false, dim = false;

    [[nodiscard]] constexpr uint64_t bits() const {
        return uint64_t{fg} | (uint64_t{bg} << 26) | (uint64_t{bold} << 52) | (uint64_t{dim} << 53);
    }
    static constexpr Style plain() { return {}; }
    static constexpr Style dimmed() { return {0, 0, false, true}; }
    static constexpr Style strong() { return {0, 0, true, false}; }
    static constexpr Style fgc(int c) { return {ink_ansi(c), 0, false, false}; }
    static constexpr Style ink(Ink k) { return {k, 0, false, false}; }
};

enum class ColorMode { Truecolor, X256 };
extern ColorMode color_mode;
ColorMode detect_color_mode();
uint8_t to256(uint8_t r, uint8_t g, uint8_t b);

// ------------------------------------------------------------ UTF-8

// Code points in s (its byte length when it is not valid UTF-8).
size_t ulen(std::string_view s);
// The first n codepoints of s, cut on sequence boundaries.
std::string_view ucut(std::string_view s, size_t n);
// Decode one code point at s[i]; invalid input yields U+FFFD and advances 1.
uint32_t utf8_next(std::string_view s, size_t& i);
void utf8_put(std::string& out, uint32_t cp);

// ------------------------------------------------------------ screen

struct Cell {
    uint32_t ch = ' ';
    Style st;
};

class Screen {
public:
    size_t w = 0, h = 0;
    std::vector<Cell> back, front;
    bool full = true;
    size_t clipped = 0;  // writes that fell outside the screen; layout tests expect 0

    void resize(size_t nw, size_t nh);
    // A grid drawn into but never flushed (the host view's page taller than
    // the window): no front buffer.
    void resize_grid(size_t nw, size_t nh);
    void clear();
    void put(size_t x, size_t y, uint32_t ch, Style st);
    // Text at (x, y), clipped at maxw cells; returns the cells used.
    size_t text(size_t x, size_t y, std::string_view s, Style st, size_t maxw);
    void repeat(size_t x, size_t y, uint32_t ch, size_t n, Style st);
    [[nodiscard]] const Cell& at(size_t x, size_t y) const { return back[y * w + x]; }
    // Emit changed cells and swap; returns bytes written.
    size_t flush(int fd);

    static void sgr(std::string& out, Style st);

private:
    std::string out_;
};

// ------------------------------------------------------------ terminal mode

// Mouse reporting: presses and releases (1000), motion while a button is
// held (1002, touch drags), SGR coordinates (1006). Wheel and swipes arrive
// as buttons 64/65.
inline constexpr std::string_view kMouseOn = "\x1b[?1000h\x1b[?1002h\x1b[?1006h";
inline constexpr std::string_view kMouseOff = "\x1b[?1006l\x1b[?1002l\x1b[?1000l";
inline constexpr std::string_view kScreenOn = "\x1b[?1049h\x1b[?25l";
inline constexpr std::string_view kScreenOff = "\x1b[0m\x1b[?25h\x1b[?1049l";

// The TUI's terminal: raw mode (no echo, no line buffering), the alternate
// screen with the cursor hidden and, on a terminal when wanted, mouse
// reporting. enter_tty and leave are async-signal-safe (write and tcsetattr
// only), so the signal and crash paths use them too; leave is idempotent.
class RawTerm {
public:
    RawTerm(int fd_in, int fd_out, bool mouse) : in_(fd_in), out_(fd_out), mouse_(mouse) {}
    ~RawTerm() { leave(); }
    RawTerm(const RawTerm&) = delete;
    RawTerm& operator=(const RawTerm&) = delete;

    // Save the terminal's mode (once), then enter_tty.
    void enter();
    // Raw mode, alternate screen, cursor hidden, mouse reporting when wanted
    // and out_tty. Also used on SIGCONT (the saved mode stays the first one).
    void enter_tty(bool out_tty);
    // Undo enter_tty: mouse reporting off first, then the main screen, the
    // cursor and the saved mode. Nothing when not active.
    void leave();
    [[nodiscard]] bool active() const { return active_ != 0; }
    [[nodiscard]] bool mouse_active() const { return mouse_active_ != 0; }
    [[nodiscard]] int fd_out() const { return out_; }

private:
    [[maybe_unused]] int in_;
    int out_;
    bool mouse_;
    bool saved_ok_ = false;
#if defined(_WIN32)
    uint32_t saved_in_mode_ = 0;
    uint32_t saved_out_mode_ = 0;
    uint32_t saved_cp_ = 0;
    bool saved_out_ok_ = false;
#else
    struct termios saved_{};
#endif
    volatile sig_atomic_t active_ = 0, mouse_active_ = 0;
};

// Window size of fd (80x24 when unknown).
void term_size(int fd, size_t& w, size_t& h);

}  // namespace vitals
