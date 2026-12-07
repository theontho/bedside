// Fleet view (fleet.zig).
#import "VTFleet.h"

#import "VTBtheme.h"

#include <errno.h>
#include <fcntl.h>
#include <netdb.h>
#include <sys/socket.h>
#include <unistd.h>

#define PREFILL_SAMPLES 300
static const char *const prefill_names[] = {"cpu",    "mem.used",  "mem.total", "p.sys",     "p.cpu",     "p.gpu",     "p.ane",
                                            "p.dram", "p.display", "p.apu",     "p.apu.cpu", "p.apu.soc", "p.apu.gfx", "p.pkg"};

@implementation VTFleetHost
@end

// ------------------------------------------------------------ connections

static void schedule(VTFleetHost *h) {
    h->backoff_ms = h->backoff_ms == 0 ? 1000 : (h->backoff_ms * 2 < 10000 ? h->backoff_ms * 2 : 10000);
    h->reconnect_at_ns = VTMonoNs() + h->backoff_ms * 1000000ull;
    h->state = FS_DOWN;
}

static void failed(VTFleetHost *h) {
    if (h->pend_fd >= 0) close(h->pend_fd);
    h->pend_fd = -1;
    schedule(h);
}

static void lost(VTFleetHost *h) {
    [h->conn close];
    h->conn = nil;
    schedule(h);
}

static void established(VTFleetHost *h, int fd) {
    h->conn = [[VTConnection alloc] initWithFD:fd];
    NSMutableData *b = [NSMutableData data];
    [b appendData:VTFrame('i', nil)];
    [b appendData:VTFrame('s', nil)];
    if (![h->conn send:b]) {
        lost(h);
        return;
    }
    h->state = FS_LIVE;
    h->prefilled = false;
    h->filled = false;
    h->backoff_ms = 0;
    h->reconnect_at_ns = 0;
    h->last_frame_ns = VTMonoNs();
}

static void start_connect(VTFleetHost *h) {
    h->state = FS_CONNECTING;
    NSString *addr = h.addr;
    NSString *path = [addr hasPrefix:@"unix:"] ? [addr substringFromIndex:5] : addr;
    if ([path hasPrefix:@"/"] || [path hasPrefix:@"."]) {
        int fd = VTConnectFD(addr);
        if (fd < 0) failed(h);
        else established(h, fd);
        return;
    }
    char host[256], port[16] = "7777";
    const char *a = addr.UTF8String;
    const char *colon = strrchr(a, ':');
    size_t hl = colon ? (size_t)(colon - a) : strlen(a);
    if (hl >= sizeof host || (colon && strlen(colon + 1) >= sizeof port)) {
        failed(h);
        return;
    }
    memcpy(host, a, hl);
    host[hl] = 0;
    if (colon) snprintf(port, sizeof port, "%s", colon + 1);
    char *hp = host;
    while (*hp == '[' || *hp == ']') hp++;
    size_t n = strlen(hp);
    while (n > 0 && (hp[n - 1] == ']' || hp[n - 1] == '[')) hp[--n] = 0;
    struct addrinfo hints, *res = NULL;
    memset(&hints, 0, sizeof hints);
    hints.ai_socktype = SOCK_STREAM;
    if (getaddrinfo(hp, port, &hints, &res) != 0 || !res) {
        failed(h);
        return;
    }
    int fd = socket(res->ai_family, SOCK_STREAM, 0);
    if (fd < 0) {
        freeaddrinfo(res);
        failed(h);
        return;
    }
    fcntl(fd, F_SETFD, FD_CLOEXEC);
#ifdef SO_NOSIGPIPE
    int one = 1;
    setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &one, sizeof one);
#endif
    int fl = fcntl(fd, F_GETFL);
    fcntl(fd, F_SETFL, fl | O_NONBLOCK);
    int cr = connect(fd, res->ai_addr, res->ai_addrlen);
    int err = errno;
    freeaddrinfo(res);
    if (cr == 0) {
        fcntl(fd, F_SETFL, fl);
        established(h, fd);
        return;
    }
    if (err != EINPROGRESS) {
        close(fd);
        failed(h);
        return;
    }
    h->pend_fd = fd;
    h->pend_until_ns = VTMonoNs() + 3000000000ull;
}

// ------------------------------------------------------------ frames

static double ram_pct(const VTLook *l) {
    double u = look_get(l, "mem.used"), t = look_get(l, "mem.total");
    if (is_nil(u) || is_nil(t)) return vnil();
    return t > 0 ? 100 * u / t : vnil();
}

void fleet_push_hist(VTFleetHost *h) {
    VTLook l = look_dir(h->dir);
    hist_push(&h->h_cpu, dir_get(h->dir, "cpu"));
    VTGpuDesc gd[MAX_GPUS];
    size_t ng = gpus_of(h->info, gd, MAX_GPUS);
    for (size_t i = 0; i < FLEET_GPU_ROWS; i++) {
        char kb[32];
        hist_push(&h->h_gpu[i], i < ng ? dir_get(h->dir, fmtb(kb, sizeof kb, "%s.u", gd[i].prefix)) : vnil());
    }
    hist_push(&h->h_ram, ram_pct(&l));
    hist_push(&h->h_watts, power_of(h->info, &l).total);
}

static void prefill(VTFleetHost *h) {
    h->prefilled = true;
    if (!h->conn) return;
    NSMutableArray<NSData *> *names = [NSMutableArray array];
    for (size_t i = 0; i < VT_ARRAY_LEN(prefill_names); i++)
        [names addObject:[NSData dataWithBytes:prefill_names[i] length:strlen(prefill_names[i])]];
    VTGpuDesc gd[MAX_GPUS];
    size_t ng = gpus_of(h->info, gd, MAX_GPUS);
    for (size_t i = 0; i < ng; i++) {
        if (names.count + 2 > 24) break;
        char kb[16];
        fmtb(kb, 16, "%s.u", gd[i].prefix);
        [names addObject:[NSData dataWithBytes:kb length:strlen(kb)]];
        fmtb(kb, 16, "%s.pw", gd[i].prefix);
        [names addObject:[NSData dataWithBytes:kb length:strlen(kb)]];
    }
    uint32_t step = h->interval_s;
    int64_t end = VTNowS();
    NSMutableData *b = [NSMutableData data];
    VTEncodeQuery(b, end - (int64_t)PREFILL_SAMPLES * step, end, step, names);
    [h->conn send:b];
}

static void on_result(VTFleetHost *h, const uint8_t *payload, size_t len) {
    VTRFrame *f = [VTRFrame decode:payload length:len];
    if (!f) return;
    VTFrameIndex *fx = [[VTFrameIndex alloc] initWithFrame:f];
    VTGpuDesc gd[MAX_GPUS];
    size_t ng = gpus_of(h->info, gd, MAX_GPUS);
    hist_clear(&h->h_cpu);
    hist_clear(&h->h_ram);
    hist_clear(&h->h_watts);
    for (size_t g = 0; g < FLEET_GPU_ROWS; g++) hist_clear(&h->h_gpu[g]);
    size_t first = f.nb > HIST_N ? f.nb - HIST_N : 0; // the rings keep HIST_N
    for (size_t i = first; i < f.nb; i++) {
        VTLook lk = look_frame(fx, i);
        hist_push(&h->h_cpu, look_get(&lk, "cpu"));
        for (size_t gi = 0; gi < FLEET_GPU_ROWS; gi++) {
            char kb[16];
            hist_push(&h->h_gpu[gi], gi < ng ? look_get(&lk, fmtb(kb, sizeof kb, "%s.u", gd[gi].prefix)) : vnil());
        }
        hist_push(&h->h_ram, ram_pct(&lk));
        hist_push(&h->h_watts, power_of(h->info, &lk).total);
    }
    if (h->have) fleet_push_hist(h);
    h->filled = true;
}

static void on_directory(VTFleetHost *h, const uint8_t *p, size_t len) {
    VTCursor r = vt_cursor(p, len);
    uint32_t gen;
    uint16_t n;
    if (!vt_u32(&r, &gen) || !vt_u16(&r, &n)) return;
    VTDir *d = h->dir;
    [d reset:n];
    for (size_t i = 0; i < n; i++) {
        const uint8_t *name;
        size_t nl;
        uint32_t scale;
        if (!vt_str16(&r, &name, &nl) || !vt_u32(&r, &scale)) {
            [d keep:i]; // truncated: keep the entries that decoded whole (Zig Dir.keep)
            break;
        }
        [d set:i name:name length:nl scale:scale];
    }
    [d index];
}

static void on_live(VTFleetHost *h, const uint8_t *p, size_t len) {
    VTCursor r = vt_cursor(p, len);
    int64_t t;
    uint16_t n;
    if (!vt_i64(&r, &t) || !vt_u16(&r, &n)) return;
    for (size_t i = 0; i < n; i++) {
        uint32_t v;
        if (!vt_u32(&r, &v)) return;
        if (i < h->dir->n) h->dir->vals[i] = (int32_t)v == VT_PROTO_NONE ? VT_MISSING : (int32_t)v;
    }
    h->last_t = t;
    h->have = true;
    fleet_push_hist(h);
}

// ------------------------------------------------------------ drawing helpers

#define T (&vt_theme)
static VTStyle st(VTInk k) { return st_ink(k); }
static VTStyle title_st(void) { return (VTStyle){T->title, 0, true, false}; }
static VTStyle hi_st(void) { return (VTStyle){T->hi_fg, 0, true, false}; }
static VTStyle gtext(void) { return st(T->graph_text); }
static VTStyle warn_st(void) { return st(T->available.e); }
static VTStyle pct_style(double p) {
    if (is_nil(p)) return st(T->inactive_fg);
    return st(grad_at(T->cpu, p / 100));
}
static const VTStyle boldst = {0, 0, true, false};
static const VTStyle plain = {0, 0, false, false};

typedef struct {
    size_t x, y, w, h;
} frect_t;
typedef struct {
    __unsafe_unretained VTScreen *s;
    frect_t r;
} freg_t;

static void g_put(freg_t g, size_t x, size_t y, uint32_t ch, VTStyle sty) {
    if (x >= g.r.w || y >= g.r.h) {
        g.s->clipped++;
        return;
    }
    scr_put(g.s, g.r.x + x, g.r.y + y, ch, sty);
}
static size_t g_textn(freg_t g, size_t x, size_t y, const char *str, size_t n, VTStyle sty) {
    if (n == 0) return 0;
    if (x >= g.r.w || y >= g.r.h) {
        g.s->clipped++;
        return 0;
    }
    return scr_textn(g.s, g.r.x + x, g.r.y + y, str, n, sty, g.r.w - x);
}
static size_t g_text(freg_t g, size_t x, size_t y, const char *str, VTStyle sty) {
    return g_textn(g, x, y, str, strlen(str), sty);
}
static void g_text_r(freg_t g, size_t end, size_t y, const char *str, VTStyle sty) {
    size_t n = ulen(str);
    if (n == 0 || n > end) return;
    g_text(g, end - n, y, str, sty);
}
static freg_t g_sub(freg_t g, size_t x, size_t y, size_t w, size_t h) {
    size_t cx = minz(x, g.r.w), cy = minz(y, g.r.h);
    return (freg_t){g.s, {g.r.x + cx, g.r.y + cy, minz(w, g.r.w - cx), minz(h, g.r.h - cy)}};
}
static void g_graph(freg_t g, size_t x, size_t y, size_t w, size_t h, const VTSrc *src, const VTGOpts *o) {
    if (w == 0 || h == 0) return;
    if (x + w > g.r.w || y + h > g.r.h) {
        g.s->clipped++;
        return;
    }
    graph_draw(g.s, g.r.x + x, g.r.y + y, w, h, src, o);
}
static void g_meter(freg_t g, size_t x, size_t w, double pct, VTGrad grad) {
    if (w == 0) return;
    if (x + w > g.r.w || g.r.h == 0) {
        g.s->clipped++;
        return;
    }
    VTMOpts o = {grad, T->meter_bg, false};
    graph_meter(g.s, g.r.x + x, g.r.y, w, pct, &o);
}

static void frame(VTScreen *s, frect_t r, VTInk col) {
    freg_t g = {s, r};
    if (r.w < 2 || r.h < 2) return;
    VTStyle b = st(col);
    bool rd = vt_bopts.rounded;
    g_put(g, 0, 0, rd ? 0x256D : 0x250C, b);
    g_put(g, r.w - 1, 0, rd ? 0x256E : 0x2510, b);
    g_put(g, 0, r.h - 1, rd ? 0x2570 : 0x2514, b);
    g_put(g, r.w - 1, r.h - 1, rd ? 0x256F : 0x2518, b);
    for (size_t x = 1; x < r.w - 1; x++) {
        g_put(g, x, 0, 0x2500, b);
        g_put(g, x, r.h - 1, 0x2500, b);
    }
    for (size_t y = 1; y < r.h - 1; y++) {
        g_put(g, 0, y, 0x2502, b);
        g_put(g, r.w - 1, y, 0x2502, b);
    }
}

typedef struct {
    const char *t;
    size_t n;
    VTStyle st;
} fseg_t;
#define SEG(s, sty) ((fseg_t){(s), strlen(s), (sty)})

static size_t tag_width(const fseg_t *segs, size_t ns) {
    size_t n = 2;
    for (size_t i = 0; i < ns; i++) n += ulenn(segs[i].t, segs[i].n);
    return n;
}

static size_t tag(VTScreen *s, frect_t r, size_t x, size_t y, VTInk col, const fseg_t *segs, size_t ns) {
    size_t w = tag_width(segs, ns);
    if (x < 1 || x + w + 1 > r.w || w == 2) return 0;
    freg_t g = {s, r};
    bool bottom = y > 0;
    g_put(g, x, y, bottom ? 0x2518 : 0x2510, st(col));
    size_t cx = x + 1;
    for (size_t i = 0; i < ns; i++) cx += g_textn(g, cx, y, segs[i].t, segs[i].n, segs[i].st);
    g_put(g, cx, y, bottom ? 0x2514 : 0x250C, st(col));
    return w;
}

static size_t tag_r(VTScreen *s, frect_t r, size_t end, size_t y, VTInk col, const fseg_t *segs, size_t ns) {
    size_t w = tag_width(segs, ns);
    if (end < w + 1) return 0;
    return tag(s, r, end - w, y, col, segs, ns);
}

static void paint_theme(VTScreen *s) {
    VTInk fg = T->main_fg, bgk = T->main_bg;
    for (size_t i = 0; i < s->w * s->h; i++) {
        VTCell *c = &s->back[i];
        if (ink_kind(c->st.fg) == INK_DEFAULT) c->st.fg = fg;
        if (vt_bopts.background && ink_kind(c->st.bg) == INK_DEFAULT) c->st.bg = bgk;
    }
}

static VTInk box_ink(size_t i) {
    switch (i % 4) {
    case 0: return T->cpu_box;
    case 1: return T->mem_box;
    case 2: return T->net_box;
    default: return T->proc_box;
    }
}

static const char *const superscript[] = {"¹", "²", "³", "⁴", "⁵", "⁶", "⁷", "⁸", "⁹"};

static const char *host_label(VTFleetHost *h) {
    const char *n = info_get(h->info, "host");
    return masked(h->pbuf, sizeof h->pbuf, 1, "host ", h->idx + 1, n ? n : h.name.UTF8String);
}

static const char *state_label(VTFleetHost *h, char *buf, size_t cap, bool *warn) {
    uint64_t now = VTMonoNs();
    *warn = false;
    switch (h->state) {
    case FS_LIVE:
        if (h->have) {
            uint64_t age = subz(now, h->last_frame_ns) / 1000000000ull;
            if (age > 2ull * h->interval_s) {
                *warn = true;
                return fmtb(buf, cap, "%llus ago", (unsigned long long)age);
            }
            return "live";
        }
        return "loading…";
    case FS_CONNECTING: return "connecting…";
    case FS_IDLE: return h->have ? "paused" : "";
    default: {
        uint64_t secs = (subz(h->reconnect_at_ns, now) + 1000000000ull - 1) / 1000000000ull;
        if (secs < 1) secs = 1;
        *warn = true;
        return h->have ? fmtb(buf, cap, "lost · retrying in %llus", (unsigned long long)secs)
                       : fmtb(buf, cap, "unreachable, retrying in %llus", (unsigned long long)secs);
    }
    }
}

// "LBL ■■■■■■ 42% ⣀⣤⣶ right"
static void meter_row(freg_t g, const char *label, double pct, const VTHist *hist, const char *right_in, VTGrad grad) {
    size_t w = g.r.w;
    size_t lw = maxz(ulen(label), 3) + 1;
    char pb[16];
    if (w < lw + 5) {
        g_text(g, 0, 0, label, boldst);
        g_text_r(g, w, 0, has(pct) ? fmtb(pb, sizeof pb, "%s%%", zd(pct, 0)) : "n/a", pct_style(pct));
        return;
    }
    const char *right = right_in;
    if (w < lw + 5 + 4 + ulen(right) + 1) right = "";
    size_t rw = right[0] ? ulen(right) + 1 : 0;
    size_t room = w - lw - 5 - rw;
    size_t spark = room >= 24 ? room / 3 : 0;
    size_t mw = subz(room, spark > 0 ? spark + 1 : 0);
    g_text(g, 0, 0, label, boldst);
    if (mw > 0) g_meter(g, lw, mw, pct, grad);
    g_text_r(g, lw + mw + 5, 0, has(pct) ? fmtb(pb, sizeof pb, "%s%%", zd(pct, 0)) : "n/a", pct_style(pct));
    if (spark > 0) {
        VTSrc s = src_hist(hist);
        VTGOpts o = gopts();
        o.top = 100;
        o.by_value = true;
        o.grad = grad;
        o.has_baseline = true;
        o.baseline = T->inactive_fg;
        g_graph(g, lw + mw + 6, 0, spark, 1, &s, &o);
    }
    if (right[0]) g_text_r(g, w, 0, right, plain);
}

static void ram_row(freg_t g, VTDir *d) {
    double total = dir_get(d, "mem.total");
    if (is_nil(total)) return;
    const char *comp_name = dir_has(d, "mem.comp") ? "mem.comp" : dir_has(d, "zram.mem") ? "zram.mem" : NULL;
    double v[4] = {or_else(dir_get(d, "mem.app"), 0), or_else(dir_get(d, "mem.wired"), 0),
                   comp_name ? or_else(dir_get(d, comp_name), 0) : 0, 0};
    if (v[0] == 0 && v[1] == 0) v[0] = or_else(dir_get(d, "mem.used"), 0);
    double fr = or_else(dir_get(d, "mem.free"), 0);
    double rest = fmax(0, total - v[0] - v[1] - v[2] - fr);
    v[3] = fmin(or_else(dir_get(d, "mem.cache"), rest), rest);
    double used = v[0] + v[1] + v[2];
    double pct = 100 * used / fmax(total, 1);
    size_t w = g.r.w;
    char b1[16], b2[16], tb[40];
    const char *right =
        fmtb(tb, sizeof tb, "%s/%s", human(b1, sizeof b1, used * 1048576, ""), human(b2, sizeof b2, total * 1048576, ""));
    if (w < 4 + 5 + 4 + ulen(right) + 1) right = "";
    size_t rw = right[0] ? ulen(right) + 1 : 0;
    g_text(g, 0, 0, "RAM", boldst);
    size_t bw = subz(w, 4 + 5 + rw);
    VTInk u = T->used.e, c = T->cached.e;
    VTInk inks[4] = {u, T->available.e,
                     ink_rgb((uint8_t)(((unsigned)ink_r(u) + ink_r(c)) / 2), (uint8_t)(((unsigned)ink_g(u) + ink_g(c)) / 2),
                             (uint8_t)(((unsigned)ink_b(u) + ink_b(c)) / 2)),
                     T->cached.m};
    if (bw > 0) {
        double acc = 0;
        size_t drawn = 0;
        for (size_t k = 0; k < 4; k++) {
            acc += v[k];
            size_t upto = (size_t)round(fmax(0, fmin(acc / total, 1)) * (double)bw);
            for (; drawn < upto; drawn++) g_put(g, 4 + drawn, 0, 0x25A0, st(inks[k]));
        }
        for (; drawn < bw; drawn++) g_put(g, 4 + drawn, 0, 0x25A0, st(T->meter_bg));
    }
    char pb[16];
    if (w >= 4 + bw + 5) g_text_r(g, 4 + bw + 5, 0, fmtb(pb, sizeof pb, "%s%%", zd(pct, 0)), pct_style(pct));
    if (right[0]) g_text_r(g, w, 0, right, plain);
}

static void info_row(freg_t g, VTFleetHost *h) {
    VTDir *d = h->dir;
    char bufs[4][48];
    const char *parts[4];
    size_t np = 0;
    double rx = 0, tx = 0, disk = vnil(), tmax = vnil();
    bool any_net = false;
    for (size_t k = 0; k < d->n; k++) {
        const char *name = d->names[k];
        size_t nl = strlen(name);
        if (starts_with(name, "n.")) {
            bool is_rx = ends_with(name, ".rx");
            if (!is_rx && !ends_with(name, ".tx")) continue;
            if (nl < 5) continue; // Zig slices name[2 .. len-3] unchecked
            char kb[64];
            if (!*fmtb(kb, sizeof kb, "if.%.*s", (int)(nl - 5), name + 2)) continue;
            const char *kind = info_get(h->info, kb);
            if (!kind) kind = "";
            if (strcmp(kind, "ether") != 0 && strcmp(kind, "wifi") != 0) continue;
            double v = dir_get(d, name);
            if (is_nil(v)) continue;
            any_net = true;
            if (is_rx) rx += v * 1024;
            else tx += v * 1024;
        } else if (starts_with(name, "d.") && ends_with(name, ".u")) {
            double u = dir_get(d, name);
            if (has(u)) disk = fmax(or_else(disk, 0), u);
        } else if (starts_with(name, "t.") || (nl > 3 && name[1] >= '0' && name[1] <= '9' && ends_with(name, ".t"))) {
            double t = dir_get(d, name);
            if (has(t) && t > 0 && t < 150) tmax = fmax(or_else(tmax, 0), t);
        }
    }
    if (any_net) {
        char b1[16], b2[16];
        parts[np] = fmtb(bufs[np], 48, "▼%s ▲%s", human(b1, sizeof b1, rx, "/s"), human(b2, sizeof b2, tx, "/s"));
        np++;
    }
    if (has(disk)) {
        parts[np] = fmtb(bufs[np], 48, "disk %s%%", zd(disk, 0));
        np++;
    }
    if (has(tmax)) {
        parts[np] = fmtb(bufs[np], 48, "max %s°C", zd(tmax, 0));
        np++;
    }
    double l = dir_get(d, "load1");
    if (has(l)) {
        parts[np] = fmtb(bufs[np], 48, "load %s", zd(l, 1));
        np++;
    }
    size_t x = 0;
    for (size_t i = 0; i < np; i++) {
        size_t sep = i > 0 ? 3 : 0;
        if (x + sep + ulen(parts[i]) > g.r.w) continue;
        if (i > 0 && x > 0) x += g_text(g, x, 0, " · ", gtext());
        x += g_text(g, x, 0, parts[i], plain);
    }
}

static void body(freg_t in, VTFleetHost *h) {
    VTDir *d = h->dir;
    VTGpuDesc gd[MAX_GPUS];
    size_t ng_all = gpus_of(h->info, gd, MAX_GPUS);
    size_t H = in.r.h;
    bool has_ram = dir_has(d, "mem.total");
    size_t want_gpu = minz(ng_all, FLEET_GPU_ROWS);
    size_t left = subz(H, 1);
    bool ram_on = has_ram && left > 0;
    if (ram_on) left--;
    bool info_on = left > 0;
    if (info_on) left--;
    want_gpu = minz(want_gpu, left);
    left -= want_gpu;
    size_t y = 0;
    if (left >= 2) {
        size_t gh = left, w = in.r.w;
        bool mirror = want_gpu > 0 && gh >= 4;
        size_t up_h = mirror ? gh - gh / 2 : gh;
        VTSrc sc = src_hist(&h->h_cpu);
        VTGOpts o = gopts();
        o.grad = T->cpu;
        g_graph(in, 0, 0, w, up_h, &sc, &o);
        if (mirror) {
            VTSrc sg = src_hist(&h->h_gpu[0]);
            VTGOpts o2 = o;
            o2.down = true;
            g_graph(in, 0, up_h, w, gh - up_h, &sg, &o2);
        }
        g_text(in, 0, 0, "cpu", gtext());
        if (mirror) g_text(in, 0, gh - 1, "gpu", gtext());
        y = gh;
    }
    {
        char tb[24] = "";
        double t = dir_get(d, "t.cpu");
        if (has(t)) fmtb(tb, sizeof tb, "%s°C", zd(t, 0));
        meter_row(g_sub(in, 0, y, in.r.w, 1), "CPU", dir_get(d, "cpu"), &h->h_cpu, tb, T->cpu);
        y++;
    }
    for (size_t gi = 0; gi < want_gpu; gi++) {
        const char *pre = gd[gi].prefix;
        char k[3][32];
        bool amd = gd[gi].kind == GK_AMD;
        double used = dir_get(d, fmtb(k[0], 32, "%s.%s", pre, amd ? "vram" : "mem"));
        double total = dir_get(d, fmtb(k[1], 32, "%s.%s", pre, amd ? "vramt" : "memt"));
        char rb[40] = "", b1[16], b2[16];
        if (has(used) && has(total) && total > 0)
            fmtb(rb, sizeof rb, "%s/%s", human(b1, sizeof b1, used * 1048576, ""), human(b2, sizeof b2, total * 1048576, ""));
        char lb[8];
        const char *label = ng_all > 1 ? fmtb(lb, sizeof lb, "GPU%zu", gi) : "GPU";
        meter_row(g_sub(in, 0, y, in.r.w, 1), label, dir_get(d, fmtb(k[2], 32, "%s.u", pre)), &h->h_gpu[gi], rb, T->cpu);
        y++;
    }
    if (ram_on) {
        ram_row(g_sub(in, 0, y, in.r.w, 1), d);
        y++;
    }
    if (info_on) info_row(g_sub(in, 0, y, in.r.w, 1), h);
}

static void host_box(VTScreen *s, frect_t r, VTFleetHost *h, size_t i) {
    if (r.w < 4 || r.h < 2) return;
    VTInk col = box_ink(i);
    frame(s, r, col);
    const char *num = h->idx < 9 ? superscript[h->idx] : "";
    const char *name = host_label(h);
    size_t nl = ucut(name, subz(r.w, 6));
    size_t x = 2;
    fseg_t ts[2] = {SEG(num, hi_st()), {name, nl, title_st()}};
    x += tag(s, r, x, 0, col, ts, 2);
    char sb[64];
    bool warn;
    const char *sl = state_label(h, sb, sizeof sb, &warn);
    double pw = vnil();
    if (h->have) {
        VTLook l = look_dir(h->dir);
        pw = power_of(h->info, &l).total;
    }
    size_t end = r.w - 1;
    if (has(pw)) {
        char pb[24], wb[16];
        const char *t = fmtb(pb, sizeof pb, "↯%s", watts_str(wb, sizeof wb, pw));
        fseg_t ps = SEG(t, st(T->available.e));
        if (end > x + ulen(t) + 4) end = subz(end, tag_r(s, r, end, 0, col, &ps, 1));
    }
    double bp = h->have ? dir_get(h->dir, "batt") : vnil();
    if (has(bp)) {
        bool charging = or_else(dir_get(h->dir, "ac"), 0) > 0;
        const char *sym = bp >= 99.5 && charging ? "■" : charging ? "▲" : "▼";
        char bb[24];
        const char *bt = fmtb(bb, sizeof bb, "BAT%s %s%%", sym, zd(bp, 0));
        VTStyle bst = bp < 20 && !charging ? warn_st() : title_st();
        size_t mw = 8;
        fseg_t bs = SEG(bt, bst);
        if (end > x + ulen(bt) + mw + 3 + 12) {
            size_t w = ulen(bt) + 1 + mw + 2;
            size_t bx = end - w;
            tag(s, r, bx, 0, col, &bs, 1);
            size_t mx = bx + 1 + ulen(bt);
            scr_put(s, r.x + mx, r.y, ' ', plain);
            VTMOpts mo = {T->cpu, T->meter_bg, true};
            graph_meter(s, r.x + mx + 1, r.y, mw, bp, &mo);
            scr_put(s, r.x + mx + 1 + mw, r.y, 0x250C, st(col));
            end = bx;
        } else if (end > x + ulen(bt) + 4 + 12) end = subz(end, tag_r(s, r, end, 0, col, &bs, 1));
    }
    fseg_t ss = SEG(sl, warn ? warn_st() : gtext());
    if (sl[0] && end > x + ulen(sl) + 3) tag_r(s, r, end, 0, col, &ss, 1);
    const char *model = info_get(h->info, "cpu");
    if (model && r.h > 2 && vt_privacy < 2) {
        size_t ml = ucut(model, subz(r.w, 8));
        fseg_t ms = {model, ml, gtext()};
        if (ulenn(model, ml) > 4) tag(s, r, 2, r.h - 1, col, &ms, 1);
    }
    freg_t in = g_sub((freg_t){s, r}, 1, 1, r.w - 2, r.h - 2);
    if (in.r.w == 0 || in.r.h == 0) return;
    if (!h->have) {
        const char *msg = sl[0] ? sl : "waiting…";
        size_t mn = ucut(msg, in.r.w);
        g_textn(in, subz(in.r.w, ulenn(msg, mn)) / 2, in.r.h / 2, msg, mn, warn ? warn_st() : gtext());
        return;
    }
    body(in, h);
}

// ------------------------------------------------------------ the fleet

@implementation VTFleet {
    NSArray<VTFleetHost *> *_hosts;
    size_t _fdHost[FLEET_MAX_HOSTS];
    size_t _fdN;
    BOOL _open;
}

- (instancetype)initWithHosts:(NSArray<VTHost *> *)hosts {
    if ((self = [super init])) {
        NSMutableArray *a = [NSMutableArray array];
        for (NSUInteger i = 0; i < hosts.count && i < FLEET_MAX_HOSTS; i++) {
            VTFleetHost *h = [VTFleetHost new];
            h.name = hosts[i].name;
            h.addr = hosts[i].addr;
            h->idx = i;
            h->pend_fd = -1;
            h->interval_s = 1;
            h->dir = [VTDir new];
            h->info = [VTInfo new];
            [a addObject:h];
        }
        _hosts = a;
    }
    return self;
}

- (void)dealloc {
    [self close];
}

- (BOOL)isOpen {
    return _open;
}

- (void)open {
    _open = YES;
    for (VTFleetHost *h in _hosts) {
        h->backoff_ms = 0;
        h->reconnect_at_ns = 0;
        if (!h->conn && h->pend_fd < 0 && !h->dup) start_connect(h);
    }
}

- (void)close {
    _open = NO;
    for (VTFleetHost *h in _hosts) {
        [h->conn close];
        h->conn = nil;
        if (h->pend_fd >= 0) close(h->pend_fd);
        h->pend_fd = -1;
        h->reconnect_at_ns = 0;
        h->state = FS_IDLE;
    }
}

- (size_t)pollFDs:(struct pollfd *)out capacity:(size_t)cap {
    _fdN = 0;
    if (!_open) return 0;
    for (NSUInteger i = 0; i < _hosts.count; i++) {
        if (_fdN == cap || _fdN == FLEET_MAX_HOSTS) break;
        VTFleetHost *h = _hosts[i];
        if (h->conn) out[_fdN] = (struct pollfd){h->conn.fd, POLLIN, 0};
        else if (h->pend_fd >= 0) out[_fdN] = (struct pollfd){h->pend_fd, POLLOUT, 0};
        else continue;
        _fdHost[_fdN] = i;
        _fdN++;
    }
    return _fdN;
}

- (void)drain:(VTFleetHost *)h {
    uint8_t ty;
    const uint8_t *p;
    size_t n;
    while (h->conn && [h->conn poll:&ty payload:&p length:&n] == 1) {
        switch (ty) {
        case 'D':
            on_directory(h, p, n);
            if (!h->prefilled) prefill(h);
            break;
        case 'L': on_live(h, p, n); break;
        case 'R': on_result(h, p, n); break;
        case 'I': {
            [h->info setBytes:p length:n];
            double iv = info_num(h->info, "interval");
            // Zig 4b59f09: @intFromFloat(@max(1, iv)) panics on huge values
            if (has(iv)) h->interval_s = iv >= 3600 ? 3600 : iv < 1 ? 1 : (uint32_t)iv;
            [self markDup:h];
            break;
        }
        default: break;
        }
    }
}

- (BOOL)handle:(const struct pollfd *)pfds count:(size_t)n {
    BOOL changed = NO;
    for (size_t k = 0; k < n && k < _fdN; k++) {
        if (pfds[k].revents == 0) continue;
        VTFleetHost *h = _hosts[_fdHost[k]];
        changed = YES;
        if (h->pend_fd >= 0 && pfds[k].fd == h->pend_fd) {
            int err = 0;
            socklen_t elen = sizeof err;
            getsockopt(h->pend_fd, SOL_SOCKET, SO_ERROR, &err, &elen);
            if (err != 0 || (pfds[k].revents & (POLLERR | POLLHUP | POLLNVAL))) {
                failed(h);
                continue;
            }
            int fd = h->pend_fd;
            h->pend_fd = -1;
            fcntl(fd, F_SETFL, fcntl(fd, F_GETFL) & ~O_NONBLOCK);
            established(h, fd);
            continue;
        }
        if (h->conn) {
            int r = [h->conn fill:0];
            if (r == 0 || (r == -1 && (pfds[k].revents & POLLHUP))) {
                lost(h);
                continue;
            }
            if (r == 1) {
                h->last_frame_ns = VTMonoNs();
                [self drain:h];
            }
        }
    }
    return changed;
}

- (BOOL)tick {
    if (!_open) return NO;
    uint64_t now = VTMonoNs();
    BOOL changed = NO;
    for (VTFleetHost *h in _hosts) {
        if (h->dup) continue;
        if (h->pend_fd >= 0 && now >= h->pend_until_ns) {
            failed(h);
            changed = YES;
        }
        if (h->conn) {
            uint64_t quiet = 3ull * h->interval_s * 1000000000ull;
            if (quiet < 10000000000ull) quiet = 10000000000ull;
            if (now > h->last_frame_ns && now - h->last_frame_ns > quiet) {
                lost(h);
                changed = YES;
            }
        }
        if (!h->conn && h->pend_fd < 0 && h->reconnect_at_ns != 0 && now >= h->reconnect_at_ns) {
            h->reconnect_at_ns = 0;
            start_connect(h);
            changed = YES;
        }
    }
    return changed;
}

- (int)timeoutMs {
    if (!_open) return 1000;
    uint64_t now = VTMonoNs();
    uint64_t t = 1000ull * 1000000ull;
    for (VTFleetHost *h in _hosts) {
        if (h->reconnect_at_ns != 0) t = minz(t, subz(h->reconnect_at_ns, now));
        if (h->pend_fd >= 0) t = minz(t, subz(h->pend_until_ns, now));
    }
    return (int)(t / 1000000ull + 1);
}

- (void)gather:(uint64_t)ms {
    uint64_t until = VTMonoNs() + ms * 1000000ull;
    while (VTMonoNs() < until) {
        bool done = true;
        for (VTFleetHost *h in _hosts)
            if (!h->dup && !(h->have && h->filled) && h->state != FS_DOWN) done = false;
        if (done) break;
        struct pollfd pfds[FLEET_MAX_HOSTS];
        size_t n = [self pollFDs:pfds capacity:FLEET_MAX_HOSTS];
        if (n == 0) break;
        poll(pfds, (nfds_t)n, 100);
        [self handle:pfds count:n];
        uint64_t now = VTMonoNs();
        for (VTFleetHost *h in _hosts)
            if (h->pend_fd >= 0 && now >= h->pend_until_ns) failed(h);
    }
}

- (void)markDup:(VTFleetHost *)h {
    const char *name = info_get(h->info, "host");
    if (!name) return;
    for (VTFleetHost *o in _hosts) {
        if (o == h) break;
        if (o->dup) continue;
        const char *on = info_get(o->info, "host");
        if (!on) continue;
        if (!strcmp(on, name)) {
            h->dup = true;
            [h->conn close];
            h->conn = nil;
            h->state = FS_IDLE;
            return;
        }
    }
}

- (void)draw:(VTScreen *)s status:(const char *)status length:(size_t)status_len {
    VTFleetHost *vis[FLEET_MAX_HOSTS];
    size_t nv = 0;
    for (VTFleetHost *h in _hosts)
        if (!h->dup) vis[nv++] = h;
    bool footer = s->h >= 12;
    size_t avail_h = footer ? subz(s->h, 1) : s->h;
    size_t shown = nv;
    size_t cols;
    if (nv == 0) cols = 1;
    else if (s->h < 24) {
        cols = s->w / 32;
        if (cols < 1) cols = 1;
        if (cols > nv) cols = nv;
    } else cols = nv >= 2 && (s->w >= 160 || (s->w >= 100 && avail_h / nv < 6)) ? 2 : 1;
    size_t rows = (shown + cols - 1) / maxz(cols, 1);
    while (rows > 0 && avail_h / rows < 3) {
        shown -= minz(shown, cols);
        rows = (shown + cols - 1) / cols;
    }
    size_t y = 0;
    for (size_t ri = 0; ri < rows; ri++) {
        size_t bh = avail_h / rows + (ri < avail_h % rows ? 1 : 0);
        size_t first = ri * cols;
        size_t in_row = minz(cols, shown - first);
        size_t x = 0;
        for (size_t ci = 0; ci < in_row; ci++) {
            size_t bw = s->w / in_row + (ci < s->w % in_row ? 1 : 0);
            host_box(s, (frect_t){x, y, bw, bh}, vis[first + ci], first + ci);
            x += bw;
        }
        y += bh;
    }
    if (footer) {
        size_t fy = s->h - 1;
        if (status_len > 0) scr_textn(s, 0, fy, status, status_len, st(T->available.e), s->w);
        else {
            char b[160], mb[24] = "";
            if (shown < nv) fmtb(mb, sizeof mb, " · +%zu not shown", nv - shown);
            size_t nh = minz(_hosts.count, 9);
            fmtb(b, sizeof b, "q quits · f host view · 1-%zu open a host · %zu hosts%s", nh < 1 ? 1 : nh, nv, mb);
            scr_text(s, 0, fy, b, st_dim(), s->w);
        }
    }
    paint_theme(s);
}

@end
