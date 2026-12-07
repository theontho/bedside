// Terminal output (term.zig): a cell grid with front/back buffers; each frame
// writes only changed cells (cursor moves + SGR + UTF-8) in one write().
// Buffers are sized on resize only, so steady-state rendering does not
// allocate. The cells are plain C arrays inside VTScreen; the drawing helpers
// are inline C functions over its public ivars (no message send per cell).
#import <Foundation/Foundation.h>

#include <math.h>
#include <stdbool.h>
#include <stdint.h>
#include <string.h>
#include <termios.h>

NS_ASSUME_NONNULL_BEGIN

// ------------------------------------------------------------ optional doubles
// Zig's ?f64 as a double: a NaN with a private payload is "absent"; any other
// value (including a computed NaN) is present.
#define VT_NIL_BITS UINT64_C(0x7ff80000000badbe)
static inline double vnil(void) {
    double d;
    uint64_t b = VT_NIL_BITS;
    memcpy(&d, &b, sizeof d);
    return d;
}
static inline bool is_nil(double x) {
    uint64_t b;
    memcpy(&b, &x, sizeof b);
    return b == VT_NIL_BITS;
}
static inline bool has(double x) { return !is_nil(x); }
static inline double or_else(double x, double d) { return is_nil(x) ? d : x; }

// ------------------------------------------------------------ colours
enum { C_DEFAULT = 0, C_RED, C_GREEN, C_YELLOW, C_BLUE, C_MAGENTA, C_CYAN, C_WHITE };
enum { INK_DEFAULT = 0, INK_ANSI = 1, INK_X256 = 2, INK_RGB = 3 };

// kind in bits 24..25, value in 0..23 (26 bits, as Zig's packed Ink)
typedef uint32_t VTInk;
static inline unsigned ink_kind(VTInk k) { return (k >> 24) & 3; }
static inline VTInk ink_ansi(int c) { return c == C_DEFAULT ? 0 : ((uint32_t)INK_ANSI << 24) | (uint32_t)c; }
static inline VTInk ink_idx(uint8_t i) { return ((uint32_t)INK_X256 << 24) | i; }
static inline VTInk ink_rgb(uint8_t r, uint8_t g, uint8_t b) {
    return ((uint32_t)INK_RGB << 24) | ((uint32_t)r << 16) | ((uint32_t)g << 8) | b;
}
static inline uint8_t ink_r(VTInk k) { return (uint8_t)(k >> 16); }
static inline uint8_t ink_g(VTInk k) { return (uint8_t)(k >> 8); }
static inline uint8_t ink_b(VTInk k) { return (uint8_t)k; }

typedef struct {
    VTInk fg, bg;
    bool bold, dim;
} VTStyle;
static inline uint64_t st_bits(VTStyle s) {
    return (uint64_t)s.fg | ((uint64_t)s.bg << 26) | ((uint64_t)s.bold << 52) | ((uint64_t)s.dim << 53);
}
static inline VTStyle st_plain(void) { return (VTStyle){0, 0, false, false}; }
static inline VTStyle st_dim(void) { return (VTStyle){0, 0, false, true}; }
static inline VTStyle st_bold(void) { return (VTStyle){0, 0, true, false}; }
static inline VTStyle st_fgc(int c) { return (VTStyle){ink_ansi(c), 0, false, false}; }
static inline VTStyle st_ink(VTInk k) { return (VTStyle){k, 0, false, false}; }

typedef NS_ENUM(int, VTColorMode) { VTColorTrue, VTColor256 };
extern VTColorMode VTTermColorMode;
VTColorMode VTDetectColorMode(void);
uint8_t vt_to256(uint8_t r, uint8_t g, uint8_t b);

// ------------------------------------------------------------ UTF-8
// Code points in s (its byte length when it is not valid UTF-8).
size_t ulen(const char *s);
size_t ulenn(const char *s, size_t n);
// Decode one code point at s[*i] (n bytes); invalid input yields U+FFFD.
uint32_t utf8_next(const char *s, size_t n, size_t *i);
size_t utf8_put(char *out, uint32_t cp);

// ------------------------------------------------------------ screen
typedef struct {
    uint32_t ch;
    VTStyle st;
} VTCell;

#define VT_MAX_SGR 48

@interface VTScreen : NSObject {
  @public
    size_t w, h;
    VTCell *back, *front;
    char *out;
    size_t outcap;
    bool full;
    size_t clipped; // writes that fell outside the screen; layout tests expect 0
}
- (void)resizeWidth:(size_t)w height:(size_t)h;
// Back buffer only: a grid drawn into but never flushed.
- (void)resizeGridWidth:(size_t)w height:(size_t)h;
- (void)clear;
// Emit changed cells to fd and swap; returns the bytes written.
- (size_t)flushTo:(int)fd;
// Row y as UTF-8 text (tests and dumps).
- (NSString *)rowText:(size_t)y;
- (BOOL)contains:(NSString *)needle;
@end

static inline void scr_put(VTScreen *s, size_t x, size_t y, uint32_t ch, VTStyle st) {
    if (x >= s->w || y >= s->h) {
        s->clipped++;
        return;
    }
    s->back[y * s->w + x] = (VTCell){ch, st};
}
// Text at (x, y), clipped at maxw cells; returns the cells used.
size_t scr_textn(VTScreen *s, size_t x, size_t y, const char *str, size_t n, VTStyle st, size_t maxw);
static inline size_t scr_text(VTScreen *s, size_t x, size_t y, const char *str, VTStyle st, size_t maxw) {
    return scr_textn(s, x, y, str, strlen(str), st, maxw);
}
static inline void scr_repeat(VTScreen *s, size_t x, size_t y, uint32_t ch, size_t n, VTStyle st) {
    for (size_t i = 0; i < n; i++) scr_put(s, x + i, y, ch, st);
}
// Append the SGR sequence for st at buf[*pos] (at most VT_MAX_SGR bytes).
void scr_sgr(char *buf, size_t *pos, VTStyle st);

// ------------------------------------------------------------ terminal mode
// Mouse reporting: presses and releases (1000), motion while a button is
// held (1002, touch drags), SGR coordinates (1006). Wheel and swipe arrive
// as buttons 64/65.
#define VT_MOUSE_ON "\x1b[?1000h\x1b[?1002h\x1b[?1006h"
#define VT_MOUSE_OFF "\x1b[?1006l\x1b[?1002l\x1b[?1000l"
#define VT_SCREEN_ON "\x1b[?1049h\x1b[?25l"
#define VT_SCREEN_OFF "\x1b[0m\x1b[?25h\x1b[?1049l"

@interface VTTerminal : NSObject
@property(nonatomic) int fdIn, fdOut;
@property(nonatomic) BOOL mouse; // mouse reporting wanted (before enter)
// Raw mode, alternate screen, hidden cursor and (on a terminal, when
// wanted) mouse reporting.
- (void)enter;
// Undo enter: mouse reporting off first, then the main screen, the cursor
// and the saved mode. A second call writes nothing.
- (void)leave;
// enter without touching the input's mode: the alternate screen and, when
// outTty and wanted, mouse reporting (tests; SIGCONT uses the C form)
- (void)enterTty:(BOOL)outTty;
- (void)getWidth:(size_t *)w height:(size_t *)h;
@end

// The terminal mode as plain C, for signal handlers: VTTermLeaveNow is
// async-signal-safe; VTTermEnterTty takes the terminal back (SIGCONT).
void VTTermLeaveNow(void);
void VTTermEnterTty(bool outTty);
bool VTTermActive(void);
bool VTTermMouseActive(void);

NS_ASSUME_NONNULL_END
