/* Terminal output: diffed cell grid, SGR encoding and raw mode (term.zig). */
#include "term.h"

#include <errno.h>

#include <stdio.h>
#include <stdlib.h>
#include <sys/ioctl.h>
#include <unistd.h>

#include "util.h"

color_mode_t color_mode = CM_X256;

color_mode_t detect_color_mode(void) {
    const char *ct = getenv("COLORTERM");
    if (!ct) return CM_X256;
    if (!strcmp(ct, "truecolor") || !strcmp(ct, "24bit")) return CM_TRUECOLOR;
    return CM_X256;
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

/* Nearest xterm-256 index for an RGB colour (6x6x6 cube or the grey ramp). */
uint8_t to256(uint8_t r, uint8_t g, uint8_t b) {
    uint8_t qr = q6(r), qg = q6(g), qb = q6(b);
    uint8_t cube = (uint8_t)(16 + 36 * qr + 6 * qg + qb);
    int avg = ((int)r + g + b) / 3; /* non-negative: floor */
    int gi = avg > 238 ? 23 : (avg - 3 < 0 ? 0 : (int)div_floor(avg - 3, 10));
    int gv = 8 + gi * 10;
    int dc = dist3(r, g, b, lvl6(qr), lvl6(qg), lvl6(qb));
    int dg = dist3(r, g, b, gv, gv, gv);
    return dg < dc ? (uint8_t)(232 + gi) : cube;
}

/* ------------------------------------------------------------ UTF-8 */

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

size_t ucut(const char *s, size_t len, size_t n) {
    size_t i = 0;
    for (size_t k = 0; i < len && k < n; k++) {
        size_t l = seq_len((uint8_t)s[i]);
        if (l == 0) l = 1;
        if (i + l > len) break;
        i += l;
    }
    return i;
}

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

/* ------------------------------------------------------------ screen */

void scr_resize(screen_t *s, size_t w, size_t h) {
    if (w == s->w && h == s->h && s->back) return;
    free(s->back);
    free(s->front);
    free(s->out);
    size_t n = w * h;
    if (n == 0) n = 1;
    s->back = xcalloc(n, sizeof(cell_t));
    s->front = xcalloc(n, sizeof(cell_t));
    /* worst case per cell: cursor move (12) + SGR + 4 bytes UTF-8 */
    s->outcap = w * h * (12 + MAX_SGR + 4) + 64;
    s->out = xmalloc(s->outcap);
    s->w = w;
    s->h = h;
    s->full = true;
    scr_clear(s);
}

/* A grid that is drawn into but never flushed (the host view's page taller
 * than the window): no front buffer, no output buffer. */
void scr_resize_grid(screen_t *s, size_t w, size_t h) {
    if (w == s->w && h == s->h && s->back) return;
    free(s->back);
    s->back = xcalloc(w * h != 0 ? w * h : 1, sizeof(cell_t));
    s->w = w;
    s->h = h;
}

void scr_free(screen_t *s) {
    free(s->back);
    free(s->front);
    free(s->out);
    memset(s, 0, sizeof *s);
}

void scr_clear(screen_t *s) {
    for (size_t i = 0; i < s->w * s->h; i++) s->back[i] = (cell_t){' ', {0, 0, false, false}};
}

void scr_put(screen_t *s, size_t x, size_t y, uint32_t ch, style_t st) {
    if (x >= s->w || y >= s->h) {
        s->clipped++;
        return;
    }
    s->back[y * s->w + x] = (cell_t){ch, st};
}

size_t scr_textn(screen_t *s, size_t x, size_t y, const char *str, size_t len, style_t st, size_t maxw) {
    size_t n = 0, i = 0;
    while (i < len) {
        if (n >= maxw) break;
        uint32_t cp = utf8_next(str, len, &i);
        scr_put(s, x + n, y, cp, st);
        n++;
    }
    return n;
}

size_t scr_text(screen_t *s, size_t x, size_t y, const char *str, style_t st, size_t maxw) {
    return scr_textn(s, x, y, str, strlen(str), st, maxw);
}

void scr_repeat(screen_t *s, size_t x, size_t y, uint32_t ch, size_t n, style_t st) {
    for (size_t i = 0; i < n; i++) scr_put(s, x + i, y, ch, st);
}

static void add(char *t, size_t *k, const char *v) {
    size_t n = strlen(v);
    memcpy(t + *k, v, n);
    *k += n;
}

static void ink_sgr(char *t, size_t *k, ink_t ink, bool bg) {
    static const char *fgs[] = {"", ";31", ";32", ";33", ";34", ";35", ";36", ";37"};
    static const char *bgs[] = {"", ";41", ";42", ";43", ";44", ";45", ";46", ";47"};
    switch (ink_kind(ink)) {
    case INK_DEFAULT: break;
    case INK_ANSI: add(t, k, (bg ? bgs : fgs)[ink & 7]); break;
    case INK_X256: *k += (size_t)snprintf(t + *k, 24, ";%d;5;%u", bg ? 48 : 38, ink & 0xff); break;
    default:
        if (color_mode == CM_TRUECOLOR)
            *k += (size_t)snprintf(t + *k, 24, ";%d;2;%u;%u;%u", bg ? 48 : 38, ink_r(ink), ink_g(ink), ink_b(ink));
        else
            *k += (size_t)snprintf(t + *k, 24, ";%d;5;%u", bg ? 48 : 38, to256(ink_r(ink), ink_g(ink), ink_b(ink)));
    }
}

void scr_sgr(char *buf, size_t *pos, style_t st) {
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

size_t scr_flush(screen_t *s, int fd) {
    size_t p = 0;
    char *o = s->out;
    if (s->full) {
        add(o, &p, "\x1b[0m\x1b[2J");
    }
    bool have_st = false;
    uint64_t cur = 0;
    size_t cx = SIZE_MAX, cy = SIZE_MAX;
    for (size_t y = 0; y < s->h; y++) {
        for (size_t x = 0; x < s->w; x++) {
            size_t i = y * s->w + x;
            cell_t b = s->back[i];
            uint64_t bits = st_bits(b.st);
            if (!s->full && b.ch == s->front[i].ch && bits == st_bits(s->front[i].st)) continue;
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
    memcpy(s->front, s->back, s->w * s->h * sizeof(cell_t));
    s->full = false;
    return p;
}

/* ------------------------------------------------------------ terminal mode */

void term_enter(term_t *t) {
    if (isatty(t->fd_in)) {
        struct termios tio;
        if (tcgetattr(t->fd_in, &tio) == 0) {
            t->saved = tio;
            t->saved_ok = true;
        }
    }
    term_enter_tty(t, isatty(t->fd_out));
}

/* write(2) only: also called from signal handlers */
static void raw_write(int fd, const char *p, size_t n) {
    while (n > 0) {
        ssize_t w = write(fd, p, n);
        if (w < 0 && errno == EINTR) continue;
        if (w <= 0) return;
        p += w;
        n -= (size_t)w;
    }
}

void term_enter_tty(term_t *t, bool out_tty) {
    if (t->saved_ok) {
        struct termios tio = t->saved;
        tio.c_lflag &= ~(tcflag_t)(ICANON | ECHO);
        tio.c_cc[VMIN] = 1;
        tio.c_cc[VTIME] = 0;
        tcsetattr(t->fd_in, TCSAFLUSH, &tio);
    }
    char b[64];
    size_t n = sizeof SCREEN_ON - 1;
    memcpy(b, SCREEN_ON, n);
    t->mouse_active = t->mouse && out_tty;
    if (t->mouse_active) {
        memcpy(b + n, MOUSE_ON, sizeof MOUSE_ON - 1);
        n += sizeof MOUSE_ON - 1;
    }
    t->active = true;
    raw_write(t->fd_out, b, n);
}

void term_leave(term_t *t) {
    if (!t->active) return;
    char b[64];
    size_t n = 0;
    if (t->mouse_active) {
        memcpy(b, MOUSE_OFF, sizeof MOUSE_OFF - 1);
        n = sizeof MOUSE_OFF - 1;
    }
    memcpy(b + n, SCREEN_OFF, sizeof SCREEN_OFF - 1);
    n += sizeof SCREEN_OFF - 1;
    raw_write(t->fd_out, b, n);
    t->mouse_active = false;
    t->active = false;
    if (t->saved_ok) tcsetattr(t->fd_in, TCSAFLUSH, &t->saved);
}

void term_size(term_t *t, size_t *w, size_t *h) {
    struct winsize ws;
    if (ioctl(t->fd_out, TIOCGWINSZ, &ws) == 0 && ws.ws_col > 0 && ws.ws_row > 0) {
        *w = ws.ws_col;
        *h = ws.ws_row;
        return;
    }
    *w = 80;
    *h = 24;
}
