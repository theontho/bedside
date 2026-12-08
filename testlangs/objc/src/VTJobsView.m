// TUI jobs view (jobsview.zig).
#import "VTJobsView.h"

#import "VTJSON.h"
#import "VTJobs.h"
#import "VTTuiApp.h"

#include <time.h>

@implementation VTJobsViewRow
@end

// A JSON number (not a boolean, which NSJSONSerialization also boxes in
// NSNumber); vnil() otherwise.
static double jnum(id x) {
    if (![x isKindOfClass:[NSNumber class]]) return vnil();
    const char *t = [(NSNumber *)x objCType];
    if (t[0] == 'c' || t[0] == 'B') return vnil();
    return [(NSNumber *)x doubleValue];
}
static double jnum0(id x) { return or_else(jnum(x), 0); }
static NSString *jstr(id x) { return [x isKindOfClass:[NSString class]] ? x : @""; }

static NSMutableArray<VTJobsViewRow *> *fill(id arr) {
    NSMutableArray *rows = [NSMutableArray array];
    if (![arr isKindOfClass:[NSArray class]]) return rows;
    for (id o in (NSArray *)arr) {
        if (![o isKindOfClass:[NSDictionary class]] || rows.count == JOBS_MAX_ROWS) continue;
        NSDictionary *m = o;
        VTJobsViewRow *r = [VTJobsViewRow new];
        r.lease = jstr(m[@"lease"]);
        r.label = jstr(m[@"label"]);
        r.as = jstr(m[@"as"]);
        r.locks = jstr(m[@"locks"]);
        r->wall = jnum0(m[@"wall"]);
        r->res_cores = jnum0(m[@"res_cores"]);
        r->res_mem = jnum0(m[@"res_mem"]);
        r->cores_avg = jnum0(m[@"cores_avg"]);
        r->cores_p95 = jnum0(m[@"cores_p95"]);
        r->mem_peak = jnum0(m[@"mem_peak"]);
        r->vram_peak = jnum0(m[@"vram_peak"]);
        r->sm_avg = jnum0(m[@"sm_avg"]);
        r->e_wh = jnum0(m[@"e_wh"]);
        r->end = jnum0(m[@"end"]);
        r->cores_now = r->mem_now = r->vram = r->sm = r->watts = vnil();
        id nw = m[@"now"];
        if ([nw isKindOfClass:[NSDictionary class]]) {
            r->cores_now = jnum(nw[@"cpu"]);
            r->mem_now = jnum(nw[@"mem"]);
            r->vram = jnum(nw[@"vram"]);
            r->sm = jnum(nw[@"sm"]);
            r->watts = jnum(nw[@"w"]);
        }
        for (size_t i = 0; i < 60; i++) r->spark[i] = NAN;
        id sp = m[@"spark"];
        if ([sp isKindOfClass:[NSArray class]]) {
            NSArray *a = sp;
            for (NSUInteger i = 0; i < a.count && i < 60; i++) {
                double f = jnum(a[i]);
                r->spark[i] = has(f) ? (float)f : NAN;
            }
        }
        [rows addObject:r];
    }
    return rows;
}

// stable insertion sort, descending by key
static void sort_desc(NSMutableArray<VTJobsViewRow *> *rows, double (*key)(VTJobsViewRow *)) {
    for (NSUInteger i = 1; i < rows.count; i++) {
        VTJobsViewRow *x = rows[i];
        NSUInteger j = i;
        while (j > 0 && key(x) > key(rows[j - 1])) {
            rows[j] = rows[j - 1];
            j--;
        }
        rows[j] = x;
    }
}
static double end_key(VTJobsViewRow *r) { return r->end; }
static double watts_key(VTJobsViewRow *r) { return or_else(r->watts, 0); }

static const char *dur(char *buf, size_t cap, double s_in) {
    double c = fmax(s_in, 0);
    // Zig: @intFromFloat (panics on huge values); saturated here
    uint64_t s = c >= 1.8e19 ? UINT64_MAX : (uint64_t)c;
    if (s < 3600) return fmtb(buf, cap, "%llum%02llus", (unsigned long long)(s / 60), (unsigned long long)(s % 60));
    if (s < 86400)
        return fmtb(buf, cap, "%lluh%02llum", (unsigned long long)(s / 3600), (unsigned long long)(s % 3600 / 60));
    return fmtb(buf, cap, "%llud%02lluh", (unsigned long long)(s / 86400), (unsigned long long)(s % 86400 / 3600));
}

static const char *row_name(VTJobsViewRow *r) { return r.label.length ? r.label.UTF8String : r.lease.UTF8String; }

@implementation VTJobsView {
    NSArray<VTJobsViewRow *> *_live, *_done;
    NSData *_raw;
}

- (instancetype)init {
    if ((self = [super init])) {
        _live = @[];
        _done = @[];
        price = vnil();
        _currency = @"$";
    }
    return self;
}

- (void)maybeRequest:(VTConnection *)cn {
    uint64_t now = VTMonoNs();
    if (now - last_req_ns < 2000000000ull && last_req_ns != 0) return;
    last_req_ns = now;
    uint8_t b[13];
    vt_put_le32(b, 9);
    b[4] = 'j';
    uint64_t since = (uint64_t)(VTNowS() - 86400);
    vt_put_le32(b + 5, (uint32_t)since);
    vt_put_le32(b + 9, (uint32_t)(since >> 32));
    [cn send:[NSData dataWithBytes:b length:sizeof b]];
}

- (void)parse:(NSData *)payload {
    id val = payload.length && VTJSONDepthOK(payload) ? [NSJSONSerialization JSONObjectWithData:payload options:0 error:NULL] : nil;
    if (![val isKindOfClass:[NSDictionary class]]) return;
    id ac = val[@"agent_coord"];
    noAgentCoord = [ac isKindOfClass:[NSNumber class]] && ![ac boolValue];
    NSMutableArray *live = fill(val[@"live"]), *done = fill(val[@"done"]);
    sort_desc(done, end_key);
    sort_desc(live, watts_key);
    _live = live;
    _done = done;
    _have = YES;
}

- (void)onJobs:(const uint8_t *)payload length:(size_t)n {
    _raw = [NSData dataWithBytes:payload length:n];
    cached_at = 0;
    [self parse:_raw];
}

- (void)restore:(NSData *)payload saved:(int64_t)saved {
    _raw = [payload copy];
    [self parse:_raw];
    cached_at = _have ? saved : 0;
}

- (void)reset {
    _have = NO;
    _live = @[];
    _done = @[];
    cached_at = 0;
    _raw = nil;
    last_req_ns = 0;
}

- (NSData *)takeRaw {
    NSData *r = _raw;
    _raw = nil;
    return r;
}

- (const char *)cost:(double)wh buf:(char *)buf cap:(size_t)cap {
    if (is_nil(price)) return "";
    return fmtb(buf, cap, " %s%s", _currency.UTF8String, zd(wh / 1000 * price, 2));
}

- (void)draw:(VTScreen *)s host:(const char *)host connected:(BOOL)connected tracked:(int)tracked {
    size_t y = 0;
    scr_text(s, 0, y, host, st_bold(), s->w);
    size_t hl = ulen(host); // columns, not bytes
    size_t tx = hl + scr_text(s, hl, y, " · jobs", st_dim(), s->w > hl ? s->w - hl : 0);
    if (cached_at != 0 && _have) {
        char ab[48];
        int64_t age = VTNowS() - cached_at;
        if (age < 0) age = 0;
        scr_text(s, tx, y, fmtb(ab, sizeof ab, " · cached %llds ago", (long long)age), st_dim(), s->w > tx ? s->w - tx : 0);
    }
    y++;
    if (!connected) {
        scr_text(s, 0, y + 1, "jobs need a daemon (vitals daemon)", st_dim(), s->w);
        return;
    }
    if (tracked < 0) {
        scr_text(s, 0, y + 1, "loading…", st_dim(), s->w);
        return;
    }
    if (tracked == 0) {
        scr_text(s, 0, y + 1, off ? VT_JOBS_MSG_OFF : VT_JOBS_MSG_OLD, st_dim(), s->w);
        return;
    }
    if (!_have) {
        scr_text(s, 0, y + 1, "loading…", st_dim(), s->w);
        return;
    }
    size_t w = s->w;
    scr_repeat(s, 0, y, 0x2500, w, st_dim());
    char hb[64];
    scr_text(s, 2, y, fmtb(hb, sizeof hb, " running %zu ", (size_t)_live.count), st_bold(), w);
    y++;
    if (_live.count == 0) {
        scr_text(s, 0, y, noAgentCoord ? VT_JOBS_MSG_NO_AGENT_COORD : "no agent-coord jobs running", st_dim(), w);
        y++;
    }
    size_t name_w = w / 4 < 28 ? w / 4 : 28;
    static const uint32_t blocks[] = {' ', 0x2581, 0x2582, 0x2583, 0x2584, 0x2585, 0x2586, 0x2587, 0x2588};
    for (VTJobsViewRow *r in _live) {
        if (y + 2 >= s->h) break;
        char lb[257];
        scr_text(s, 0, y, row_name(r), st_bold(), name_w);
        size_t x = name_w + 1;
        fmtcut(lb, 256, "%s %s", r.as.UTF8String, r.lease.UTF8String);
        scr_text(s, x, y, lb, st_dim(), w > x ? w - x : 0);
        char db[32];
        const char *wall = dur(db, sizeof db, r->wall);
        if (w > strlen(wall)) scr_text(s, w - strlen(wall), y, wall, st_dim(), strlen(wall));
        y++;
        double cn = or_else(r->cores_now, 0);
        double pct = r->res_cores > 0 ? cn / r->res_cores * 100 : vnil();
        const char *head = fmtb(lb, sizeof lb, "CPU %s/%s", zdw(cn, 2, 5, '>'), zdw(r->res_cores, 1, 4, '<'));
        x = scr_text(s, 0, y, head, pct_color(pct), w);
        x += 1;
        size_t sw = w / 4 < 30 ? w / 4 : 30;
        float top = (float)fmax(r->res_cores, 1);
        for (size_t i = 0; i < 60; i++)
            if (!isnan(r->spark[i]) && r->spark[i] > top) top = r->spark[i];
        for (size_t i = 0; i < sw; i++) {
            float val = r->spark[60 - sw + i];
            if (isnan(val)) continue;
            float q = roundf(val / top * 8);
            // Zig: @intFromFloat panics on a negative remote value
            size_t lvl = !(q > 0) ? 0 : q >= 8 ? 8 : (size_t)q;
            VTStyle sty = r->res_cores > 0 && val > r->res_cores * 1.05 ? st_fgc(C_RED) : st_fgc(C_CYAN);
            scr_put(s, x + i, y, blocks[lvl], sty);
        }
        x += sw + 2;
        char mb[16], pb[16], rb[16];
        const char *mem = fmtb(lb, sizeof lb, "mem %s pk %s/%s", human(mb, sizeof mb, or_else(r->mem_now, 0) * 1024 * 1024, ""),
                               human(pb, sizeof pb, r->mem_peak, ""), r->res_mem > 0 ? human(rb, sizeof rb, r->res_mem, "") : "-");
        x += scr_text(s, x, y, mem, st_plain(), w > x ? w - x : 0) + 2;
        if (has(r->vram) || r->vram_peak > 0) {
            char vb[16];
            const char *g = fmtb(lb, sizeof lb, "GPU %s%% %s", zd(or_else(r->sm, 0), 0),
                                 human(vb, sizeof vb, or_else(r->vram, 0) * 1024 * 1024, ""));
            x += scr_text(s, x, y, g, pct_color(r->sm), w > x ? w - x : 0) + 2;
        }
        char wb[16], cb[48];
        const char *pw = fmtb(lb, sizeof lb, "%s %sWh%s", is_nil(r->watts) ? "n/a" : watts_str(wb, sizeof wb, r->watts), zd(r->e_wh, 1),
                              [self cost:r->e_wh buf:cb cap:sizeof cb]);
        size_t pl = strlen(pw);
        if (w > x + pl) scr_text(s, w - pl, y, pw, st_fgc(C_YELLOW), pl);
        else scr_text(s, x, y, pw, st_fgc(C_YELLOW), w > x ? w - x : 0);
        y++;
    }
    if (y + 2 < s->h) {
        scr_repeat(s, 0, y, 0x2500, w, st_dim());
        scr_text(s, 2, y, fmtb(hb, sizeof hb, " ended in 24h: %zu ", (size_t)_done.count), st_bold(), w);
        y++;
    }
    for (VTJobsViewRow *r in _done) {
        if (y + 1 >= s->h) break;
        char lb[256];
        scr_text(s, 0, y, row_name(r), st_plain(), name_w);
        char db[32], pb[16], dw[16], cb[48];
        // Zig: @intFromFloat(r.end) panics on a huge remote value
        time_t tt = (time_t)vt_clamp64(vt_f2i(trunc(r->end)), -(INT64_C(1) << 40), INT64_C(1) << 40);
        struct tm tm;
        memset(&tm, 0, sizeof tm);
        localtime_r(&tt, &tm);
        snprintf(dw, sizeof dw, "%7s", dur(db, sizeof db, r->wall));
        const char *line = fmtb(lb, sizeof lb, "%02d:%02d %s cores %s/%s p95 %s  pk %s  %sWh%s", tm.tm_hour, tm.tm_min, dw,
                                zd(r->cores_avg, 1), zd(r->res_cores, 1), zd(r->cores_p95, 1),
                                human(pb, sizeof pb, r->mem_peak, ""), zd(r->e_wh, 1), [self cost:r->e_wh buf:cb cap:sizeof cb]);
        bool over = r->res_cores > 0 && r->cores_p95 > r->res_cores * 1.1;
        scr_text(s, name_w + 1, y, line, over ? st_fgc(C_YELLOW) : st_dim(), w > name_w + 1 ? w - (name_w + 1) : 0);
        y++;
    }
    scr_text(s, 0, s->h - 1,
             macos ? "j back · q quits · cores used/reserved · energy measured per process · pressure, GPU n/a"
                   : "j back · q quits · cores used/reserved · energy apportioned by CPU share and GPU SM",
             st_dim(), w);
}

@end
