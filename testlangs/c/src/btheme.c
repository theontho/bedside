/* btop theme and btop.conf reader (btheme.zig). */
#include "btheme.h"

#include <ctype.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <strings.h>
#include <unistd.h>

#include "util.h"

#define RGB(v) ((3u << 24) | (uint32_t)(v))
#define G3(a, b, c) {RGB(a), RGB(b), RGB(c)}

#define DEFAULT_THEME_INIT { \
    .main_bg = RGB(0x000000), \
    .main_fg = RGB(0xcccccc), \
    .title = RGB(0xeeeeee), \
    .hi_fg = RGB(0xb54040), \
    .inactive_fg = RGB(0x404040), \
    .graph_text = RGB(0x606060), \
    .meter_bg = RGB(0x404040), \
    .div_line = RGB(0x303030), \
    .cpu_box = RGB(0x556d59), \
    .mem_box = RGB(0x6c6c4b), \
    .net_box = RGB(0x5c588d), \
    .proc_box = RGB(0x805252), \
    .temp = G3(0x4897d4, 0x5474e8, 0xff40b6), \
    .cpu = G3(0x77ca9b, 0xcbc06c, 0xdc4c4c), \
    .free = G3(0x384f21, 0xb5e685, 0xdcff85), \
    .cached = G3(0x163350, 0x74e6fc, 0x26c5ff), \
    .available = G3(0x4e3f0e, 0xffd77a, 0xffb814), \
    .used = G3(0x592b26, 0xd9626d, 0xff4769), \
    .download = G3(0x291f75, 0x4f43a3, 0xb0a9de), \
    .upload = G3(0x620665, 0x7d4180, 0xdcafde), \
    .process = G3(0x80d0a3, 0xdcd179, 0xd45454), \
}

const theme_t default_theme = DEFAULT_THEME_INIT;

theme_t btheme_cur = DEFAULT_THEME_INIT;
#define BOPTS_INIT {.background = true, \
                 .rounded = true, \
                 .single_graph = false, \
                 .invert_lower = true, \
                 .coretemp = true, \
                 .cpu_freq = true, \
                 .battery = true, \
                 .battery_watts = true, \
                 .net_sync = true, \
                 .swap_disk = true, \
                 .io_stat = true, \
                 .uptime = true, \
                 .update_ms = 2000}
bopts_t btheme_opts = BOPTS_INIT;
char btheme_source[512] = "Default";

/* Zig: bufPrint(&source_buf, "{s}", ...) catch "" */
static void set_source(const char *s) {
    size_t n = strlen(s);
    if (n >= sizeof btheme_source) n = 0;
    memcpy(btheme_source, s, n);
    btheme_source[n] = 0;
}

bopts_t bopts_default(void) {
    bopts_t o = BOPTS_INIT;
    return o;
}

/* trim the characters in `set` from both ends of s[0..*n] */
static const char *trim(const char *s, size_t *n, const char *set) {
    while (*n > 0 && strchr(set, s[0]) && s[0]) {
        s++;
        (*n)--;
    }
    while (*n > 0 && strchr(set, s[*n - 1]) && s[*n - 1]) (*n)--;
    return s;
}

static bool parse_hex(const char *s, size_t n, uint32_t *out) {
    if (n == 0) return false;
    uint32_t v = 0;
    for (size_t i = 0; i < n; i++) {
        int c = (unsigned char)s[i], d;
        if (c >= '0' && c <= '9') d = c - '0';
        else if (c >= 'a' && c <= 'f') d = c - 'a' + 10;
        else if (c >= 'A' && c <= 'F') d = c - 'A' + 10;
        else return false;
        v = v * 16 + (uint32_t)d;
    }
    *out = v;
    return true;
}

static bool parse_u8(const char *s, size_t n, uint8_t *out) {
    if (n == 0 || n > 3) return false;
    unsigned v = 0;
    for (size_t i = 0; i < n; i++) {
        if (s[i] < '0' || s[i] > '9') return false;
        v = v * 10 + (unsigned)(s[i] - '0');
    }
    if (v > 255) return false;
    *out = (uint8_t)v;
    return true;
}

bool btheme_parse_color(const char *v, size_t n, ink_t *out) {
    const char *t = trim(v, &n, " \t");
    uint32_t x;
    if (n == 7 && t[0] == '#') {
        if (!parse_hex(t + 1, 6, &x)) return false;
        *out = ink_rgb((uint8_t)(x >> 16), (uint8_t)(x >> 8), (uint8_t)x);
        return true;
    }
    if (n == 3 && t[0] == '#') {
        if (!parse_hex(t + 1, 2, &x)) return false;
        *out = ink_rgb((uint8_t)x, (uint8_t)x, (uint8_t)x);
        return true;
    }
    uint8_t c[3];
    size_t i = 0;
    for (int k = 0; k < 3; k++) {
        while (i < n && (t[i] == ' ' || t[i] == '\t')) i++;
        size_t st = i;
        while (i < n && t[i] != ' ' && t[i] != '\t') i++;
        if (!parse_u8(t + st, i - st, &c[k])) return false;
    }
    while (i < n && (t[i] == ' ' || t[i] == '\t')) i++;
    if (i < n) return false;
    *out = ink_rgb(c[0], c[1], c[2]);
    return true;
}

static uint8_t avg8(uint8_t a, uint8_t b) { return (uint8_t)(((unsigned)a + b + 1) / 2); }

static bool keq(const char *k, size_t kn, const char *lit) { return strlen(lit) == kn && !memcmp(k, lit, kn); }

void btheme_parse_theme(theme_t *t, const char *text, size_t len) {
    static const char *grads[] = {"temp", "cpu", "free", "cached", "available", "used", "download", "upload", "process"};
    grad_t *gp[] = {&t->temp, &t->cpu, &t->free, &t->cached, &t->available, &t->used, &t->download, &t->upload, &t->process};
    static const char *cols[] = {"main_bg", "main_fg", "title", "hi_fg", "inactive_fg", "graph_text",
                                 "meter_bg", "div_line", "cpu_box", "mem_box", "net_box", "proc_box"};
    ink_t *cp[] = {&t->main_bg, &t->main_fg, &t->title, &t->hi_fg, &t->inactive_fg, &t->graph_text,
                   &t->meter_bg, &t->div_line, &t->cpu_box, &t->mem_box, &t->net_box, &t->proc_box};
    bool have[9][3] = {{0}};
    ink_t stops[9][3] = {{0}};
    bool seen[9] = {0};
    size_t pos = 0;
    while (pos <= len) {
        const char *nl = memchr(text + pos, '\n', len - pos);
        size_t ln = nl ? (size_t)(nl - (text + pos)) : len - pos;
        size_t n = ln;
        const char *line = trim(text + pos, &n, " \t\r");
        pos += ln + 1;
        if (n < 6 || memcmp(line, "theme[", 6) != 0) continue;
        const char *close = memchr(line, ']', n);
        if (!close) continue;
        const char *key = line + 6;
        size_t kn = (size_t)(close - key);
        size_t ci = (size_t)(close - line);
        const char *eq = memchr(line + ci, '=', n - ci);
        if (!eq) continue;
        size_t vn = n - (size_t)(eq + 1 - line);
        const char *val = trim(eq + 1, &vn, " \t\"'");
        ink_t col = 0;
        bool ok = btheme_parse_color(val, vn, &col);
        for (size_t f = 0; f < ARRAY_LEN(cols); f++)
            if (keq(key, kn, cols[f]) && ok) *cp[f] = col;
        for (size_t gi = 0; gi < 9; gi++) {
            size_t gl = strlen(grads[gi]);
            if (kn <= gl || memcmp(key, grads[gi], gl) != 0 || key[gl] != '_') continue;
            const char *part = key + gl + 1;
            size_t pn = kn - gl - 1;
            int k = keq(part, pn, "start") ? 0 : keq(part, pn, "mid") ? 1 : keq(part, pn, "end") ? 2 : -1;
            if (k < 0) continue;
            have[gi][k] = ok;
            stops[gi][k] = col;
            seen[gi] = true;
        }
    }
    for (size_t gi = 0; gi < 9; gi++) {
        if (!seen[gi] || !have[gi][0]) continue;
        ink_t s0 = stops[gi][0];
        ink_t e = have[gi][2] ? stops[gi][2] : s0;
        ink_t m = have[gi][1] ? stops[gi][1]
                              : ink_rgb(avg8(ink_r(s0), ink_r(e)), avg8(ink_g(s0), ink_g(e)), avg8(ink_b(s0), ink_b(e)));
        *gp[gi] = (grad_t){s0, m, e};
    }
}

const char *btheme_parse_conf(bopts_t *o, const char *text, size_t len) {
    static char theme[512];
    bool found = false;
    size_t pos = 0;
    while (pos <= len) {
        const char *nl = memchr(text + pos, '\n', len - pos);
        size_t ln = nl ? (size_t)(nl - (text + pos)) : len - pos;
        size_t n = ln;
        const char *line = trim(text + pos, &n, " \t\r");
        pos += ln + 1;
        if (n == 0 || line[0] == '#') continue;
        const char *eq = memchr(line, '=', n);
        if (!eq) continue;
        size_t kn = (size_t)(eq - line);
        const char *key = trim(line, &kn, " \t");
        size_t vn = n - (size_t)(eq + 1 - line);
        const char *val = trim(eq + 1, &vn, " \t\"");
        bool yes = keq(val, vn, "true") || keq(val, vn, "True");
        if (keq(key, kn, "color_theme")) {
            size_t m = vn < sizeof theme - 1 ? vn : sizeof theme - 1;
            memcpy(theme, val, m);
            theme[m] = 0;
            found = true;
        } else if (keq(key, kn, "theme_background")) o->background = yes;
        else if (keq(key, kn, "rounded_corners")) o->rounded = yes;
        else if (keq(key, kn, "cpu_single_graph")) o->single_graph = yes;
        else if (keq(key, kn, "cpu_invert_lower")) o->invert_lower = yes;
        else if (keq(key, kn, "show_coretemp")) o->coretemp = yes;
        else if (keq(key, kn, "show_cpu_freq")) o->cpu_freq = yes;
        else if (keq(key, kn, "show_battery")) o->battery = yes;
        else if (keq(key, kn, "show_battery_watts")) o->battery_watts = yes;
        else if (keq(key, kn, "net_sync")) o->net_sync = yes;
        else if (keq(key, kn, "swap_disk")) o->swap_disk = yes;
        else if (keq(key, kn, "show_io_stat")) o->io_stat = yes;
        else if (keq(key, kn, "show_uptime")) o->uptime = yes;
        else if (keq(key, kn, "update_ms")) {
            uint64_t v = 0;
            bool ok = vn > 0;
            for (size_t i = 0; i < vn && ok; i++) {
                if (val[i] < '0' || val[i] > '9') ok = false;
                else v = v * 10 + (uint64_t)(val[i] - '0');
                if (v > UINT32_MAX) ok = false;
            }
            if (ok) o->update_ms = (uint32_t)v;
        }
    }
    return found ? theme : NULL;
}

/* Up to cap bytes of a file; NULL when it cannot be opened. */
static char *read_small_file(const char *path, size_t cap, size_t *len) {
    int fd = open(path, O_RDONLY | O_CLOEXEC | O_BIN);
    if (fd < 0) return NULL;
    char *buf = xmalloc(cap + 1);
    size_t n = 0;
    while (n < cap) {
        ssize_t r = read(fd, buf + n, cap - n);
        if (r <= 0) break;
        n += (size_t)r;
    }
    close(fd);
    buf[n] = 0;
    *len = n;
    return buf;
}

void btheme_load(const char *override) {
    btheme_cur = default_theme;
    btheme_opts = bopts_default();
    snprintf(btheme_source, sizeof btheme_source, "Default");
    char dir[512] = "";
    const char *x = getenv("XDG_CONFIG_HOME");
    const char *home = getenv("HOME");
#ifdef _WIN32
    if (!home || !*home) home = getenv("USERPROFILE");
#endif
    if (x && *x) snprintf(dir, sizeof dir, "%s/btop", x);
    else if (home) snprintf(dir, sizeof dir, "%s/.config/btop", home);
    char name[512] = "Default";
    if (dir[0]) {
        char p[600];
        snprintf(p, sizeof p, "%s/btop.conf", dir);
        size_t n;
        char *text = read_small_file(p, 64 * 1024, &n);
        if (text) {
            const char *t = btheme_parse_conf(&btheme_opts, text, n);
            if (t) snprintf(name, sizeof name, "%s", t);
            free(text);
        }
    }
    if (override && *override) snprintf(name, sizeof name, "%s", override);
    if (!name[0] || !strcasecmp(name, "Default") || !strcasecmp(name, "TTY")) return;
    size_t n = 0;
    char *text = NULL;
    if (strchr(name, '/')) {
        text = read_small_file(name, 64 * 1024, &n);
        if (!text) return;
        set_source(name);
    } else {
        const char *dirs[] = {dir, "/usr/share/btop", "/usr/local/share/btop", "/opt/homebrew/share/btop"};
        for (size_t i = 0; i < 4 && !text; i++) {
            if (!dirs[i][0]) continue;
            char p[1100];
            snprintf(p, sizeof p, "%s/themes/%s.theme", dirs[i], name);
            text = read_small_file(p, 64 * 1024, &n);
            if (text) set_source(p);
        }
        if (!text) return;
    }
    btheme_parse_theme(&btheme_cur, text, n);
    free(text);
}
