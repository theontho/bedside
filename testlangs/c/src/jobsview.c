/* TUI jobs view (jobsview.zig). */
#include "jobsview.h"
#include "jobs.h"

#include <math.h>
#include <stdlib.h>
#include <time.h>

#include "tui_app.h"

void jobs_init(jobsview_t *v) {
    memset(v, 0, sizeof *v);
    v->price = nil();
    v->currency = "$";
}

void jobs_free(jobsview_t *v) {
    if (v->have_root) json_free(&v->root);
    v->have_root = false;
    buf_free(&v->raw);
}

void jobs_maybe_request(jobsview_t *v, conn_t *cn) {
    uint64_t now = mono_ns();
    if (now - v->last_req_ns < 2000000000ull && v->last_req_ns != 0) return;
    v->last_req_ns = now;
    uint8_t b[13];
    wr_le32(b, 9);
    b[4] = 'j';
    wr_le64(b + 5, (uint64_t)(now_s() - 86400));
    conn_send(cn, b, sizeof b);
}

static const char *jstr(const jval_t *x) { return x && x->type == J_STR ? x->str : ""; }
static double jnum(const jval_t *x) { return x && x->type == J_NUM ? x->num : nil(); }
static double jnum0(const jval_t *x) { return or_else(jnum(x), 0); }

static size_t fill(jrow_t *rows, const jval_t *arr) {
    if (!arr || arr->type != J_ARR) return 0;
    size_t n = 0;
    for (size_t k = 0; k < arr->n; k++) {
        const jval_t *o = &arr->items[k];
        if (o->type != J_OBJ || n == JOBS_MAX_ROWS) continue;
        jrow_t r;
        memset(&r, 0, sizeof r);
        r.lease = jstr(json_get(o, "lease"));
        r.label = jstr(json_get(o, "label"));
        r.as = jstr(json_get(o, "as"));
        r.locks = jstr(json_get(o, "locks"));
        r.wall = jnum0(json_get(o, "wall"));
        r.res_cores = jnum0(json_get(o, "res_cores"));
        r.res_mem = jnum0(json_get(o, "res_mem"));
        r.cores_avg = jnum0(json_get(o, "cores_avg"));
        r.cores_p95 = jnum0(json_get(o, "cores_p95"));
        r.mem_peak = jnum0(json_get(o, "mem_peak"));
        r.vram_peak = jnum0(json_get(o, "vram_peak"));
        r.sm_avg = jnum0(json_get(o, "sm_avg"));
        r.e_wh = jnum0(json_get(o, "e_wh"));
        r.end = jnum0(json_get(o, "end"));
        r.cores_now = r.mem_now = r.vram = r.sm = r.watts = nil();
        const jval_t *nw = json_get(o, "now");
        if (nw && nw->type == J_OBJ) {
            r.cores_now = jnum(json_get(nw, "cpu"));
            r.mem_now = jnum(json_get(nw, "mem"));
            r.vram = jnum(json_get(nw, "vram"));
            r.sm = jnum(json_get(nw, "sm"));
            r.watts = jnum(json_get(nw, "w"));
        }
        for (size_t i = 0; i < 60; i++) r.spark[i] = NAN;
        const jval_t *sp = json_get(o, "spark");
        if (sp && sp->type == J_ARR)
            for (size_t i = 0; i < sp->n && i < 60; i++) {
                double f = jnum(&sp->items[i]);
                r.spark[i] = has(f) ? (float)f : NAN;
            }
        rows[n++] = r;
    }
    return n;
}

/* stable insertion sort, descending by key */
static void sort_desc(jrow_t *rows, size_t n, double (*key)(const jrow_t *)) {
    for (size_t i = 1; i < n; i++) {
        jrow_t x = rows[i];
        size_t j = i;
        while (j > 0 && key(&x) > key(&rows[j - 1])) {
            rows[j] = rows[j - 1];
            j--;
        }
        rows[j] = x;
    }
}
static double end_key(const jrow_t *r) { return r->end; }
static double watts_key(const jrow_t *r) { return or_else(r->watts, 0); }

static void parse(jobsview_t *v, const uint8_t *payload, size_t n) {
    jval_t val;
    if (json_parse((const char *)payload, n, &val) != 0) return;
    if (val.type != J_OBJ) {
        json_free(&val);
        return;
    }
    if (v->have_root) json_free(&v->root);
    v->root = val;
    v->have_root = true;
    const jval_t *ac = json_get(&v->root, "agent_coord");
    v->no_agent_coord = ac && ac->type == J_BOOL && !ac->b;
    v->n_live = fill(v->live, json_get(&v->root, "live"));
    v->n_done = fill(v->done, json_get(&v->root, "done"));
    sort_desc(v->done, v->n_done, end_key);
    sort_desc(v->live, v->n_live, watts_key);
    v->have = true;
}

void jobs_on_jobs(jobsview_t *v, const uint8_t *payload, size_t n) {
    buf_clear(&v->raw);
    buf_bytes(&v->raw, payload, n);
    v->cached_at = 0;
    parse(v, v->raw.p, v->raw.len);
}

void jobs_restore(jobsview_t *v, const uint8_t *payload, size_t n, int64_t saved) {
    buf_t copy = {0};
    buf_bytes(&copy, payload, n); /* payload may be v->raw itself */
    buf_free(&v->raw);
    v->raw = copy;
    parse(v, v->raw.p, v->raw.len);
    v->cached_at = v->have ? saved : 0;
}

void jobs_reset(jobsview_t *v) {
    v->have = false;
    v->n_live = 0;
    v->n_done = 0;
    v->cached_at = 0;
    buf_clear(&v->raw);
    v->last_req_ns = 0;
}

static const char *dur(char *buf, size_t cap, double s_in) {
    double c = fmax(s_in, 0);
    uint64_t s = c >= 1.8e19 ? UINT64_MAX : (uint64_t)c; /* Zig: @intFromFloat (panics on huge) */
    if (s < 3600) return fmtb(buf, cap, "%llum%02llus", (unsigned long long)(s / 60), (unsigned long long)(s % 60));
    if (s < 86400)
        return fmtb(buf, cap, "%lluh%02llum", (unsigned long long)(s / 3600), (unsigned long long)(s % 3600 / 60));
    return fmtb(buf, cap, "%llud%02lluh", (unsigned long long)(s / 86400), (unsigned long long)(s % 86400 / 3600));
}

static const char *row_name(const jrow_t *r) { return r->label[0] ? r->label : r->lease; }

static const char *cost_str(jobsview_t *v, double wh) {
    static char buf[32];
    if (is_nil(v->price)) return "";
    return fmtb(buf, sizeof buf, " %s%s", v->currency, zd(wh / 1000 * v->price, 2));
}

void jobs_draw(jobsview_t *v, screen_t *s, const char *host, bool connected, int tracked) {
    size_t y = 0;
    scr_text(s, 0, y, host, st_bold(), s->w);
    size_t hl = ulen(host); /* columns, not bytes */
    size_t tx = hl + scr_text(s, hl, y, " · jobs", st_dim(), s->w > hl ? s->w - hl : 0);
    if (v->cached_at != 0 && v->have) {
        char ab[48];
        int64_t age = now_s() - v->cached_at;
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
        scr_text(s, 0, y + 1, v->off ? JOBS_MSG_OFF : JOBS_MSG_OLD, st_dim(), s->w);
        return;
    }
    if (!v->have) {
        scr_text(s, 0, y + 1, "loading…", st_dim(), s->w);
        return;
    }
    size_t w = s->w;
    scr_repeat(s, 0, y, 0x2500, w, st_dim());
    char hb[64];
    scr_text(s, 2, y, fmtb(hb, sizeof hb, " running %zu ", v->n_live), st_bold(), w);
    y++;
    if (v->n_live == 0) {
        scr_text(s, 0, y, v->no_agent_coord ? JOBS_MSG_NO_AGENT_COORD : "no agent-coord jobs running", st_dim(), w);
        y++;
    }
    size_t name_w = w / 4 < 28 ? w / 4 : 28;
    static const uint32_t blocks[] = {' ', 0x2581, 0x2582, 0x2583, 0x2584, 0x2585, 0x2586, 0x2587, 0x2588};
    for (size_t k = 0; k < v->n_live; k++) {
        jrow_t *r = &v->live[k];
        if (y + 2 >= s->h) break;
        char lb[257];
        scr_text(s, 0, y, row_name(r), st_bold(), name_w);
        size_t x = name_w + 1;
        fmt_cut(lb, sizeof lb - 1, "%s %s", r->as, r->lease);
        scr_text(s, x, y, lb, st_dim(), w > x ? w - x : 0);
        char db[32];
        const char *wall = dur(db, sizeof db, r->wall);
        if (w > strlen(wall)) scr_text(s, w - strlen(wall), y, wall, st_dim(), strlen(wall));
        y++;
        double cn = or_else(r->cores_now, 0);
        double pct = r->res_cores > 0 ? cn / r->res_cores * 100 : nil();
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
            /* Zig: @intFromFloat panics on a negative remote value */
            size_t lvl = !(q > 0) ? 0 : q >= 8 ? 8 : (size_t)q;
            style_t sty = r->res_cores > 0 && val > r->res_cores * 1.05 ? st_fgc(C_RED) : st_fgc(C_CYAN);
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
        char wb[16];
        const char *pw = fmtb(lb, sizeof lb, "%s %sWh%s", is_nil(r->watts) ? "n/a" : watts_str(wb, sizeof wb, r->watts), zd(r->e_wh, 1),
                              cost_str(v, r->e_wh));
        size_t pl = strlen(pw);
        if (w > x + pl) scr_text(s, w - pl, y, pw, st_fgc(C_YELLOW), pl);
        else scr_text(s, x, y, pw, st_fgc(C_YELLOW), w > x ? w - x : 0);
        y++;
    }
    if (y + 2 < s->h) {
        scr_repeat(s, 0, y, 0x2500, w, st_dim());
        scr_text(s, 2, y, fmtb(hb, sizeof hb, " ended in 24h: %zu ", v->n_done), st_bold(), w);
        y++;
    }
    for (size_t k = 0; k < v->n_done; k++) {
        jrow_t *r = &v->done[k];
        if (y + 1 >= s->h) break;
        char lb[256];
        scr_text(s, 0, y, row_name(r), st_plain(), name_w);
        char db[32], pb[16], dw[16];
        struct tm tm;
        local_tm(f2i(trunc(r->end)), &tm);
        snprintf(dw, sizeof dw, "%7s", dur(db, sizeof db, r->wall));
        const char *line =
            fmtb(lb, sizeof lb, "%02d:%02d %s cores %s/%s p95 %s  pk %s  %sWh%s", tm.tm_hour, tm.tm_min, dw,
                 zd(r->cores_avg, 1), zd(r->res_cores, 1), zd(r->cores_p95, 1), human(pb, sizeof pb, r->mem_peak, ""),
                 zd(r->e_wh, 1), cost_str(v, r->e_wh));
        bool over = r->res_cores > 0 && r->cores_p95 > r->res_cores * 1.1;
        scr_text(s, name_w + 1, y, line, over ? st_fgc(C_YELLOW) : st_dim(), w > name_w + 1 ? w - (name_w + 1) : 0);
        y++;
    }
    scr_text(s, 0, s->h - 1,
             v->macos ? "j back · q quits · cores used/reserved · energy measured per process · pressure, GPU n/a"
                      : "j back · q quits · cores used/reserved · energy apportioned by CPU share and GPU SM",
             st_dim(), w);
}
