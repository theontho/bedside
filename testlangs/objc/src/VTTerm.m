// Terminal output: diffed cell grid, SGR encoding and raw mode (term.zig).
#import "VTTerm.h"

#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/ioctl.h>
#include <unistd.h>

VTColorMode VTTermColorMode = VTColor256;

VTColorMode VTDetectColorMode(void) {
    const char *ct = getenv("COLORTERM");
    if (!ct) return VTColor256;
    if (!strcmp(ct, "truecolor") || !strcmp(ct, "24bit")) return VTColorTrue;
    return VTColor256;
}

static uint8_t q6(uint8_t x) {
    if (x < 48) return 0;
    if (x < 115) return 1;
    return (uint8_t)(((unsigned)x - 35) / 40);
}
static int lvl6(uint8_t i) { return i == 0 ? 0 : 55 + (int)i * 40; }
static int dist3(int ar, int ag, int ab, int br, int bg, int bb) {
    return (ar - br) * (ar - br) + (ag - bg) * (ag - bg) + (ab - bb) * (ab - bb);
}

// Nearest xterm-256 index for an RGB colour (6x6x6 cube or the grey ramp).
uint8_t vt_to256(uint8_t r, uint8_t g, uint8_t b) {
    uint8_t qr = q6(r), qg = q6(g), qb = q6(b);
    uint8_t cube = (uint8_t)(16 + 36 * qr + 6 * qg + qb);
    int avg = ((int)r + g + b) / 3;
    int gi = avg > 238 ? 23 : (avg - 3 < 0 ? 0 : (avg - 3) / 10);
    int gv = 8 + gi * 10;
    int dc = dist3(r, g, b, lvl6(qr), lvl6(qg), lvl6(qb));
    int dg = dist3(r, g, b, gv, gv, gv);
    return dg < dc ? (uint8_t)(232 + gi) : cube;
}

// ------------------------------------------------------------ UTF-8

static size_t seq_len(uint8_t c) {
    if (c < 0x80) return 1;
    if ((c & 0xE0) == 0xC0) return 2;
    if ((c & 0xF0) == 0xE0) return 3;
    if ((c & 0xF8) == 0xF0) return 4;
    return 0;
}

uint32_t utf8_next(const char *s, size_t n, size_t *i) {
    const uint8_t *p = (const uint8_t *)s + *i;
    size_t left = n - *i;
    size_t k = seq_len(p[0]);
    if (k == 0 || k > left) {
        *i += 1;
        return 0xFFFD;
    }
    uint32_t cp = k == 1 ? p[0] : k == 2 ? (p[0] & 0x1Fu) : k == 3 ? (p[0] & 0x0Fu) : (p[0] & 0x07u);
    for (size_t j = 1; j < k; j++) {
        if ((p[j] & 0xC0) != 0x80) {
            *i += 1;
            return 0xFFFD;
        }
        cp = (cp << 6) | (p[j] & 0x3Fu);
    }
    *i += k;
    return cp;
}

size_t ulenn(const char *s, size_t n) {
    size_t i = 0, cnt = 0;
    while (i < n) {
        const uint8_t *p = (const uint8_t *)s + i;
        size_t k = seq_len(p[0]);
        if (k == 0 || k > n - i) return n;
        for (size_t j = 1; j < k; j++)
            if ((p[j] & 0xC0) != 0x80) return n;
        i += k;
        cnt++;
    }
    return cnt;
}

size_t ulen(const char *s) { return ulenn(s, strlen(s)); }

size_t utf8_put(char *o, uint32_t cp) {
    if (cp < 0x80) {
        o[0] = (char)cp;
        return 1;
    }
    if (cp < 0x800) {
        o[0] = (char)(0xC0 | (cp >> 6));
        o[1] = (char)(0x80 | (cp & 0x3F));
        return 2;
    }
    if (cp >= 0xD800 && cp < 0xE000) {
        o[0] = '?';
        return 1;
    }
    if (cp < 0x10000) {
        o[0] = (char)(0xE0 | (cp >> 12));
        o[1] = (char)(0x80 | ((cp >> 6) & 0x3F));
        o[2] = (char)(0x80 | (cp & 0x3F));
        return 3;
    }
    if (cp > 0x10FFFF) {
        o[0] = '?';
        return 1;
    }
    o[0] = (char)(0xF0 | (cp >> 18));
    o[1] = (char)(0x80 | ((cp >> 12) & 0x3F));
    o[2] = (char)(0x80 | ((cp >> 6) & 0x3F));
    o[3] = (char)(0x80 | (cp & 0x3F));
    return 4;
}

// ------------------------------------------------------------ screen

size_t scr_textn(VTScreen *s, size_t x, size_t y, const char *str, size_t len, VTStyle st, size_t maxw) {
    size_t n = 0, i = 0;
    while (i < len) {
        if (n >= maxw) break;
        uint32_t cp = utf8_next(str, len, &i);
        scr_put(s, x + n, y, cp, st);
        n++;
    }
    return n;
}

static void add(char *t, size_t *k, const char *v) {
    size_t n = strlen(v);
    memcpy(t + *k, v, n);
    *k += n;
}

static void ink_sgr(char *t, size_t *k, VTInk ink, bool bg) {
    static const char *fgs[] = {"", ";31", ";32", ";33", ";34", ";35", ";36", ";37"};
    static const char *bgs[] = {"", ";41", ";42", ";43", ";44", ";45", ";46", ";47"};
    switch (ink_kind(ink)) {
    case INK_DEFAULT: break;
    case INK_ANSI: add(t, k, (bg ? bgs : fgs)[ink & 7]); break;
    case INK_X256: *k += (size_t)snprintf(t + *k, 24, ";%d;5;%u", bg ? 48 : 38, ink & 0xff); break;
    default:
        if (VTTermColorMode == VTColorTrue)
            *k += (size_t)snprintf(t + *k, 24, ";%d;2;%u;%u;%u", bg ? 48 : 38, ink_r(ink), ink_g(ink), ink_b(ink));
        else
            *k += (size_t)snprintf(t + *k, 24, ";%d;5;%u", bg ? 48 : 38, vt_to256(ink_r(ink), ink_g(ink), ink_b(ink)));
    }
}

void scr_sgr(char *buf, size_t *pos, VTStyle st) {
    char tmp[64];
    size_t n = 0;
    add(tmp, &n, "\x1b[0");
    if (st.bold) add(tmp, &n, ";1");
    if (st.dim) add(tmp, &n, ";2");
    ink_sgr(tmp, &n, st.fg, false);
    ink_sgr(tmp, &n, st.bg, true);
    add(tmp, &n, "m");
    memcpy(buf + *pos, tmp, n);
    *pos += n;
}

static void write_all(int fd, const char *p, size_t n) {
    while (n > 0) {
        ssize_t r = write(fd, p, n);
        if (r < 0) {
            if (errno == EINTR) continue;
            return;
        }
        p += r;
        n -= (size_t)r;
    }
}

@implementation VTScreen

- (void)dealloc {
    free(back);
    free(front);
    free(out);
}

- (void)resizeWidth:(size_t)nw height:(size_t)nh {
    if (nw == w && nh == h && back) return;
    free(back);
    free(front);
    free(out);
    size_t n = nw * nh;
    if (n == 0) n = 1;
    back = calloc(n, sizeof(VTCell));
    front = calloc(n, sizeof(VTCell));
    // worst case per cell: cursor move (12) + SGR + 4 bytes UTF-8
    outcap = nw * nh * (12 + VT_MAX_SGR + 4) + 64;
    out = malloc(outcap);
    if (!back || !front || !out) abort();
    w = nw;
    h = nh;
    full = true;
    [self clear];
}

// A grid that is drawn into but never flushed (the host view's page taller
// than the window): no front buffer, no output buffer.
- (void)resizeGridWidth:(size_t)nw height:(size_t)nh {
    if (nw == w && nh == h && back) return;
    free(back);
    back = calloc(nw * nh ? nw * nh : 1, sizeof(VTCell));
    if (!back) abort();
    w = nw;
    h = nh;
}

- (void)clear {
    for (size_t i = 0; i < w * h; i++) back[i] = (VTCell){' ', {0, 0, false, false}};
}

- (size_t)flushTo:(int)fd {
    size_t p = 0;
    char *o = out;
    if (full) add(o, &p, "\x1b[0m\x1b[2J");
    bool have_st = false;
    uint64_t cur = 0;
    size_t cx = SIZE_MAX, cy = SIZE_MAX;
    for (size_t y = 0; y < h; y++) {
        for (size_t x = 0; x < w; x++) {
            size_t i = y * w + x;
            VTCell b = back[i];
            uint64_t bits = st_bits(b.st);
            if (!full && b.ch == front[i].ch && bits == st_bits(front[i].st)) continue;
            if (cy != y || cx != x) p += (size_t)snprintf(o + p, 24, "\x1b[%zu;%zuH", y + 1, x + 1);
            if (!have_st || cur != bits) {
                scr_sgr(o, &p, b.st);
                cur = bits;
                have_st = true;
            }
            p += utf8_put(o + p, b.ch);
            cx = x + 1;
            cy = y;
        }
    }
    if (p > 0) {
        add(o, &p, "\x1b[0m");
        write_all(fd, o, p);
    }
    if (w * h > 0) memcpy(front, back, w * h * sizeof(VTCell));
    full = false;
    return p;
}

- (NSString *)rowText:(size_t)y {
    if (y >= h) return @"";
    char *line = malloc(w * 4 + 1);
    size_t n = 0;
    for (size_t x = 0; x < w; x++) n += utf8_put(line + n, back[y * w + x].ch);
    NSString *s = [[NSString alloc] initWithBytes:line length:n encoding:NSUTF8StringEncoding];
    free(line);
    return s ?: @"";
}

- (BOOL)contains:(NSString *)needle {
    for (size_t y = 0; y < h; y++)
        if ([[self rowText:y] rangeOfString:needle].location != NSNotFound) return YES;
    return NO;
}

@end

// ------------------------------------------------------------ terminal mode

// The terminal's mode lives in plain C globals so that signal handlers can
// restore it with write(2) and tcsetattr(3) only (no message sends).
static struct {
    int fdIn, fdOut;
    bool savedOK;
    struct termios saved;      // the mode before enter (restored by leave)
    bool mouse;                // mouse reporting wanted
    volatile bool mouseActive; // mouse reporting is on now
    volatile bool active;      // in the alternate screen with raw mode set
} g_term = {0, 1, false, {0}, false, false, false};

// write(2) only: also called from signal handlers
static void raw_write(int fd, const char *p, size_t n) {
    while (n > 0) {
        ssize_t r = write(fd, p, n);
        if (r < 0 && errno == EINTR) continue;
        if (r <= 0) return;
        p += r;
        n -= (size_t)r;
    }
}

void VTTermEnterTty(bool outTty) {
    if (g_term.savedOK) {
        struct termios tio = g_term.saved;
        tio.c_lflag &= ~(tcflag_t)(ICANON | ECHO);
        tio.c_cc[VMIN] = 1;
        tio.c_cc[VTIME] = 0;
        tcsetattr(g_term.fdIn, TCSAFLUSH, &tio);
    }
    char b[64];
    size_t n = sizeof VT_SCREEN_ON - 1;
    memcpy(b, VT_SCREEN_ON, n);
    g_term.mouseActive = g_term.mouse && outTty;
    if (g_term.mouseActive) {
        memcpy(b + n, VT_MOUSE_ON, sizeof VT_MOUSE_ON - 1);
        n += sizeof VT_MOUSE_ON - 1;
    }
    g_term.active = true;
    raw_write(g_term.fdOut, b, n);
}

void VTTermLeaveNow(void) {
    if (!g_term.active) return;
    char b[64];
    size_t n = 0;
    if (g_term.mouseActive) {
        memcpy(b, VT_MOUSE_OFF, sizeof VT_MOUSE_OFF - 1);
        n = sizeof VT_MOUSE_OFF - 1;
    }
    memcpy(b + n, VT_SCREEN_OFF, sizeof VT_SCREEN_OFF - 1);
    n += sizeof VT_SCREEN_OFF - 1;
    raw_write(g_term.fdOut, b, n);
    g_term.mouseActive = false;
    g_term.active = false;
    if (g_term.savedOK) tcsetattr(g_term.fdIn, TCSAFLUSH, &g_term.saved);
}

bool VTTermActive(void) { return g_term.active; }
bool VTTermMouseActive(void) { return g_term.mouseActive; }

@implementation VTTerminal

- (instancetype)init {
    if ((self = [super init])) {
        _fdIn = 0;
        _fdOut = 1;
    }
    return self;
}

- (void)setMouse:(BOOL)m {
    g_term.mouse = m;
}

- (BOOL)mouse {
    return g_term.mouse;
}

- (void)enter {
    g_term.fdIn = _fdIn;
    g_term.fdOut = _fdOut;
    if (isatty(_fdIn)) {
        struct termios tio;
        if (tcgetattr(_fdIn, &tio) == 0) {
            g_term.saved = tio;
            g_term.savedOK = true;
        }
    }
    VTTermEnterTty(isatty(_fdOut));
}

- (void)leave {
    VTTermLeaveNow();
}

- (void)enterTty:(BOOL)outTty {
    g_term.fdIn = _fdIn;
    g_term.fdOut = _fdOut;
    VTTermEnterTty(outTty);
}

- (void)getWidth:(size_t *)w height:(size_t *)h {
    struct winsize ws;
    if (ioctl(_fdOut, TIOCGWINSZ, &ws) == 0 && ws.ws_col > 0 && ws.ws_row > 0) {
        *w = ws.ws_col;
        *h = ws.ws_row;
        return;
    }
    *w = 80;
    *h = 24;
}

@end
