/* Terminal output: a cell grid with front/back buffers; each frame writes
 * only changed cells (cursor moves + SGR + UTF-8) in one write(). Buffers
 * are sized on resize only, so steady-state rendering does not allocate. */
#ifndef VITALS_TERM_H
#define VITALS_TERM_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <string.h>
#ifndef _WIN32
#include <termios.h>
#endif

/* ------------------------------------------------------------ optional doubles
 * Zig's ?f64 as a double: a NaN with a private payload is "null"; any other
 * value (including a computed NaN) is present. */
#define NIL_BITS UINT64_C(0x7ff80000000badbe)
static inline double nil(void) {
    double d;
    uint64_t b = NIL_BITS;
    memcpy(&d, &b, sizeof d);
    return d;
}
static inline bool is_nil(double x) {
    uint64_t b;
    memcpy(&b, &x, sizeof b);
    return b == NIL_BITS;
}
static inline bool has(double x) { return !is_nil(x); }
static inline double or_else(double x, double d) { return is_nil(x) ? d : x; }

/* ------------------------------------------------------------ colours */
enum { C_DEFAULT = 0, C_RED, C_GREEN, C_YELLOW, C_BLUE, C_MAGENTA, C_CYAN, C_WHITE };
enum { INK_DEFAULT = 0, INK_ANSI = 1, INK_X256 = 2, INK_RGB = 3 };

/* kind in bits 24..25, value in 0..23 (26 bits, as Zig's packed Ink) */
typedef uint32_t ink_t;
static inline unsigned ink_kind(ink_t k) { return (k >> 24) & 3; }
static inline ink_t ink_ansi(int c) { return c == C_DEFAULT ? 0 : ((uint32_t)INK_ANSI << 24) | (uint32_t)c; }
static inline ink_t ink_idx(uint8_t i) { return ((uint32_t)INK_X256 << 24) | i; }
static inline ink_t ink_rgb(uint8_t r, uint8_t g, uint8_t b) {
    return ((uint32_t)INK_RGB << 24) | ((uint32_t)r << 16) | ((uint32_t)g << 8) | b;
}
static inline uint8_t ink_r(ink_t k) { return (uint8_t)(k >> 16); }
static inline uint8_t ink_g(ink_t k) { return (uint8_t)(k >> 8); }
static inline uint8_t ink_b(ink_t k) { return (uint8_t)k; }

typedef struct {
    ink_t fg, bg;
    bool bold, dim;
} style_t;
static inline uint64_t st_bits(style_t s) {
    return (uint64_t)s.fg | ((uint64_t)s.bg << 26) | ((uint64_t)s.bold << 52) | ((uint64_t)s.dim << 53);
}
static inline style_t st_plain(void) { return (style_t){0, 0, false, false}; }
static inline style_t st_dim(void) { return (style_t){0, 0, false, true}; }
static inline style_t st_bold(void) { return (style_t){0, 0, true, false}; }
static inline style_t st_fgc(int c) { return (style_t){ink_ansi(c), 0, false, false}; }
static inline style_t st_ink(ink_t k) { return (style_t){k, 0, false, false}; }

typedef enum { CM_TRUECOLOR, CM_X256 } color_mode_t;
extern color_mode_t color_mode;
color_mode_t detect_color_mode(void);
uint8_t to256(uint8_t r, uint8_t g, uint8_t b);

/* ------------------------------------------------------------ UTF-8 */
/* Code points in s (its byte length when it is not valid UTF-8). */
size_t ulen(const char *s);
size_t ulenn(const char *s, size_t n);
/* Bytes in the first n code points of s[0..len] (tui.ucut: labels cut to a
 * column width never split a UTF-8 sequence; a lead byte without its
 * sequence counts as one). */
size_t ucut(const char *s, size_t len, size_t n);
/* Decode one code point at s[*i] (n bytes); invalid input yields U+FFFD. */
uint32_t utf8_next(const char *s, size_t n, size_t *i);
size_t utf8_put(char *out, uint32_t cp);

/* ------------------------------------------------------------ screen */
typedef struct {
    uint32_t ch;
    style_t st;
} cell_t;

typedef struct {
    size_t w, h;
    cell_t *back, *front;
    char *out;
    size_t outcap;
    bool full;
    size_t clipped; /* writes that fell outside the screen; layout tests expect 0 */
} screen_t;

#define MAX_SGR 48

void scr_resize(screen_t *s, size_t w, size_t h);
void scr_resize_grid(screen_t *s, size_t w, size_t h);
void scr_free(screen_t *s);
void scr_clear(screen_t *s);
void scr_put(screen_t *s, size_t x, size_t y, uint32_t ch, style_t st);
/* Text at (x, y), clipped at maxw cells; returns the cells used. */
size_t scr_text(screen_t *s, size_t x, size_t y, const char *str, style_t st, size_t maxw);
size_t scr_textn(screen_t *s, size_t x, size_t y, const char *str, size_t n, style_t st, size_t maxw);
void scr_repeat(screen_t *s, size_t x, size_t y, uint32_t ch, size_t n, style_t st);
void scr_sgr(char *buf, size_t *pos, style_t st);
/* Emit changed cells and swap; returns bytes written. */
size_t scr_flush(screen_t *s, int fd);

/* ------------------------------------------------------------ terminal mode */
/* Mouse reporting: presses and releases (1000), motion while a button is
 * held (1002, touch drags), SGR coordinates (1006). Wheel and swipe arrive
 * as buttons 64/65. */
#define MOUSE_ON "\x1b[?1000h\x1b[?1002h\x1b[?1006h"
#define MOUSE_OFF "\x1b[?1006l\x1b[?1002l\x1b[?1000l"
#define SCREEN_ON "\x1b[?1049h\x1b[?25l"
#define SCREEN_OFF "\x1b[0m\x1b[?25h\x1b[?1049l"

typedef struct {
    int fd_in, fd_out;
    bool saved_ok;
#ifdef _WIN32
    uint32_t saved_in;
    uint32_t saved_out;
    uint32_t saved_cp;
    bool saved_in_ok;
    bool saved_out_ok;
#else
    struct termios saved; /* the mode before enter (restored by leave) */
#endif
    bool mouse;           /* mouse reporting wanted */
    volatile bool mouse_active; /* mouse reporting is on now */
    volatile bool active;       /* in the alternate screen with raw mode set */
} term_t;

bool term_is_tty(int fd);
#ifdef _WIN32
void term_spawn_reader(intptr_t keys_write_sock, intptr_t wake_write_sock);
#endif

void term_enter(term_t *t);
/* Raw mode, alternate screen, hidden cursor and (on a terminal, when wanted)
 * mouse reporting; also used on SIGCONT. */
void term_enter_tty(term_t *t, bool out_tty);
/* Undo enter: mouse reporting off first, then the main screen, the cursor
 * and the saved mode. Async-signal-safe; a second call writes nothing. */
void term_leave(term_t *t);
void term_size(term_t *t, size_t *w, size_t *h);

#endif
