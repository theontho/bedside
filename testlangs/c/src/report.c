#include "report.h"

#include <math.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

#include "daemon.h"
#include "jobs.h"
#include "json.h"
#include "series.h"
#include "zigfmt.h"

/* Max buckets per series fetched for statistics. */
#define MAX_BUCKETS 50000

/* ------------------------------------------------------------ source */

static void add_name(source_t *s, const char *p, size_t n) {
    s->names = xrealloc(s->names, (s->nnames + 1) * sizeof *s->names);
    s->name_lens = xrealloc(s->name_lens, (s->nnames + 1) * sizeof *s->name_lens);
    s->names[s->nnames] = xstrndup(p, n);
    s->name_lens[s->nnames] = n;
    s->nnames++;
}

/* Series names from the newest raw chunks (no daemon running). */
static void local_names(source_t *s, const char *root) {
    char *dir = tier_dir(root, "raw");
    size_t n;
    int64_t *starts = list_chunks(dir, &n);
    buf_t data = {0};
    for (size_t seen = 0, i = n; i > 0 && seen < 3; seen++) {
        i--;
        if (read_chunk(dir, starts[i], &data)) continue;
        chunk_reader_t cr;
        if (cr_open(&cr, data.p, data.len)) continue;
        entry_t e;
        while (cr_next(&cr, &e) == 1) {
            bool dup = false;
            for (size_t k = 0; k < s->nnames && !dup; k++)
                dup = s->name_lens[k] == e.name.n && memcmp(s->names[k], e.name.p, e.name.n) == 0;
            if (!dup) add_name(s, e.name.p, e.name.n);
        }
    }
    buf_free(&data);
    free(starts);
    free(dir);
}

int source_open(source_t *s, config_t *cfg, const char *host_arg) {
    memset(s, 0, sizeof *s);
    s->cfg = cfg;
    s->conn.fd = -1;
    const char *addr = cfg->socket;
    if (host_arg) {
        addr = host_arg;
        for (size_t i = 0; i < cfg->nhosts; i++)
            if (!strcmp(cfg->hosts[i].name, host_arg)) addr = cfg->hosts[i].addr;
    }
    vsock_t fd = proto_connect(addr);
    if (fd != VSOCK_INVALID) {
        conn_t c;
        conn_init(&c, fd);
        buf_t b = {0}, info = {0}, dir = {0};
        frame_end(&b, frame_begin(&b, 'i'));
        frame_end(&b, frame_begin(&b, 's'));
        int ok = conn_send(&c, b.p, b.len) == 0 && conn_await(&c, 'I', 5000, &info) == 0 &&
                 conn_await(&c, 'D', 5000, &dir) == 0;
        conn_close(&c);
        buf_free(&b);
        if (ok) fd = proto_connect(addr);
        if (!ok || fd == VSOCK_INVALID) {
            buf_free(&info);
            buf_free(&dir);
            eprint("vitals: cannot talk to %s\n", addr);
            return -1;
        }
        conn_init(&s->conn, fd);
        s->has_conn = true;
        buf_byte(&info, 0);
        s->info = (char *)info.p;
        rd_t r = rd_init(dir.p, dir.len);
        uint32_t gen;
        uint16_t n;
        if (rd_u32(&r, &gen) == 0 && rd_u16(&r, &n) == 0) {
            for (uint16_t i = 0; i < n; i++) {
                str_t nm;
                uint32_t scale;
                if (rd_str16(&r, &nm) || rd_u32(&r, &scale)) break;
                add_name(s, nm.p, nm.n);
            }
        }
        buf_free(&dir);
        double iv;
        /* clamp: Zig's @intFromFloat panics on an out-of-range remote value */
        s->interval = source_num(s, "interval", &iv) && iv >= 1 ? (iv > 86400 ? 86400 : (uint32_t)iv) : 1;
        const char *h = source_get(s, "host");
        s->label = xstrdup(h ? h : addr);
    } else {
        if (host_arg) {
            eprint("vitals: cannot connect to %s\n", addr);
            return -1;
        }
        local_names(s, cfg->data_dir);
        s->interval = cfg->interval ? cfg->interval : 1;
        char hb[256], t1[64], t2[64];
        s->label = xasprintf("%s (files; open hour not included)", hostname_short(hb, sizeof hb));
        buf_t ib = {0};
        buf_printf(&ib, "baseline_watts=%s\npsu_efficiency=%s\ncurrency=%s\n", zfmt(t1, sizeof t1, cfg->baseline_watts, -1),
                   zfmt(t2, sizeof t2, cfg->psu_efficiency, -1), cfg->currency);
        if (cfg->has_price) buf_printf(&ib, "price_per_kwh=%s\n", zfmt(t1, sizeof t1, cfg->price_per_kwh, -1));
        buf_byte(&ib, 0);
        s->info = (char *)ib.p;
    }
    return 0;
}

void source_close(source_t *s) {
    if (s->has_conn) conn_close(&s->conn);
    for (size_t i = 0; i < s->nnames; i++) free(s->names[i]);
    free(s->names);
    free(s->name_lens);
    free(s->info);
    free(s->label);
    memset(s, 0, sizeof *s);
}

const char *source_get(const source_t *s, const char *key) {
    static char val[1024];
    size_t kl = strlen(key);
    for (const char *p = s->info; p && *p;) {
        const char *nl = strchr(p, '\n');
        size_t len = nl ? (size_t)(nl - p) : strlen(p);
        const char *eq = memchr(p, '=', len);
        if (eq && (size_t)(eq - p) == kl && !memcmp(p, key, kl)) {
            size_t vl = len - kl - 1;
            if (vl >= sizeof val) vl = sizeof val - 1;
            memcpy(val, eq + 1, vl);
            val[vl] = 0;
            return val;
        }
        p = nl ? nl + 1 : NULL;
    }
    return NULL;
}

bool source_num(const source_t *s, const char *key, double *out) {
    const char *v = source_get(s, key);
    if (!v || !*v) return false;
    char *e;
    double d = strtod(v, &e);
    if (*e) return false;
    *out = d;
    return true;
}

eparams_t source_params(const source_t *s) {
    eparams_t p = {30, 0.9};
    source_num(s, "baseline_watts", &p.baseline_watts);
    source_num(s, "psu_efficiency", &p.psu_efficiency);
    return p;
}

int source_query(source_t *s, const str_t *names, size_t n, int64_t start, int64_t end, uint32_t step, rframe_t *f, buf_t *own) {
    s->err = NULL;
    if (s->has_conn) {
        buf_t b = {0};
        encode_query(&b, start, end, step, names, n);
        int rc = conn_send(&s->conn, b.p, b.len);
        buf_free(&b);
        if (rc || conn_await(&s->conn, 'R', 60000, own)) return -1;
        if (decode_result(own->p, own->len, f)) return -1;
        /* callers index series by position: a daemon must answer every name */
        if (f->ns != n) {
            rframe_free(f);
            return -1;
        }
        return 0;
    }
    /* the daemon's limits: a huge --since must not allocate gigabytes */
    if ((s->err = check_query(start, end, step, names, n))) return -1;
    tier_t tier = pick_tier(&s->cfg->tiers, start, step, now_s());
    result_t res;
    result_init(&res, names, n, start, end, step, tier.name);
    query_files(s->cfg->data_dir, &tier, &res);
    result_to_frame(&res, f, own);
    result_free(&res);
    return 0;
}

static double real(int32_t v, uint32_t scale) { return (double)v / (double)(scale ? scale : 1); }

bool frame_look(void *ctx, const char *name, double *out) {
    frame_look_t *l = ctx;
    rseries_t *s = rframe_find(l->f, name);
    if (!s) return false;
    const bucket_t *b = &s->b[l->i];
    if (b->n <= 0) return false;
    *out = real(b->avg, s->scale);
    return true;
}

uint32_t pick_step(uint32_t interval, int64_t span, size_t cap) {
    if (interval == 0) interval = 1;
    int64_t per = div_floor(sat_add(span, (int64_t)cap) - 1, (int64_t)cap);
    /* at most a year per bucket (a span of thousands of years is not data) */
    int64_t st = per > interval ? per : interval;
    if (st > 365 * 86400) st = 365 * 86400;
    uint32_t step = (uint32_t)st;
    if (step > 60) step = (uint32_t)(((uint64_t)step + 59) / 60 * 60);
    else step = (step + interval - 1) / interval * interval;
    return step;
}

static void fmt_time(char *buf, size_t cap, int64_t t) { fmt_local(buf, cap, t); }

static int parse_since(const char *arg, const char *dflt, int64_t *out) {
    const char *txt = arg ? arg : dflt;
    if (parse_time(txt, now_s(), out)) return 0;
    eprint("vitals: bad --since '%s' (use 7d, 12h, 30m or YYYY-MM-DD[ HH:MM])\n", txt);
    return -1;
}

static void json_num_out(bool have, double x) {
    char t[64];
    if (have && isfinite(x)) out_str(zfmt(t, sizeof t, x, 3));
    else out_str("null");
}

static void json_str_out(const char *s) {
    buf_t b = {0};
    json_escape(&b, s, strlen(s));
    out_write(b.p, b.len);
    buf_free(&b);
}

static void json_strn_out(const char *s, size_t n) {
    buf_t b = {0};
    json_escape(&b, s, n);
    out_write(b.p, b.len);
    buf_free(&b);
}

/* ------------------------------------------------------------ summary */

typedef struct {
    const char *name;
    size_t name_len;
    const char *unit;
    double avg, p5, p50, p95, max;
    bool has_thr;
    double thr, above;
} stats_t;

static int cmp_double(const void *a, const void *b) {
    double x = *(const double *)a, y = *(const double *)b;
    return (x > y) - (x < y);
}

static double quantile(const double *v, size_t n, double p) {
    size_t idx = (size_t)f2i(p * (double)(n - 1));
    return v[idx];
}

static bool compute_stats(const rseries_t *s, size_t nb, const char *name, stats_t *st) {
    double *vals = xmalloc(sizeof(double));
    size_t nv = 0, cap = 1;
    double sum = 0, n = 0, mx = -INFINITY, above = 0, thr = 0;
    bool has_thr = default_threshold(name, &thr);
    for (size_t i = 0; i < nb; i++) {
        const bucket_t *bk = &s->b[i];
        if (bk->n <= 0) continue;
        double v = real(bk->avg, s->scale), w = (double)bk->n;
        if (nv == cap) {
            cap *= 2;
            vals = xrealloc(vals, cap * sizeof *vals);
        }
        vals[nv++] = v;
        sum += v * w;
        n += w;
        double m = real(bk->max, s->scale);
        if (m > mx) mx = m;
        if (has_thr && v > thr) above += w;
    }
    if (nv == 0) {
        free(vals);
        return false;
    }
    qsort(vals, nv, sizeof *vals, cmp_double);
    st->unit = unit_suffix(unit_of(name));
    st->avg = sum / n;
    st->p5 = quantile(vals, nv, 0.05);
    st->p50 = quantile(vals, nv, 0.5);
    st->p95 = quantile(vals, nv, 0.95);
    st->max = mx;
    st->has_thr = has_thr;
    st->thr = thr;
    st->above = has_thr ? 100 * above / n : 0;
    free(vals);
    return true;
}

static bool summary_wanted(const char *name) { return !starts_with(name, "c."); }

typedef struct {
    double kwh, covered_s, avg_w, idle_w;
    bool has_idle, has_method;
    method_t method;
} energy_stats_t;

static void compute_energy(source_t *src, int64_t start, int64_t end, uint32_t step, energy_stats_t *es) {
    memset(es, 0, sizeof *es);
    const char **inputs = xmalloc((src->nnames + 1) * sizeof *inputs);
    size_t ni = energy_inputs(src->names, src->nnames, inputs);
    if (ni == 0) {
        free(inputs);
        return;
    }
    str_t *names = xmalloc(ni * sizeof *names);
    for (size_t i = 0; i < ni; i++) names[i] = str_c(inputs[i]);
    rframe_t f;
    buf_t own = {0};
    if (source_query(src, names, ni, start, end, step, &f, &own)) {
        free(names);
        free(inputs);
        buf_free(&own);
        return;
    }
    eparams_t p = source_params(src);
    double j = 0;
    double *ws = xmalloc(((size_t)f.nb + 1) * sizeof *ws);
    size_t nws = 0;
    for (size_t i = 0; i < f.nb; i++) {
        int32_t n = 0;
        for (size_t k = 0; k < f.ns; k++)
            if (f.series[k].b[i].n > n) n = f.series[k].b[i].n;
        if (n <= 0) continue;
        frame_look_t look = {&f, i};
        double w;
        method_t m;
        if (!energy_wall(frame_look, &look, src->names, src->nnames, p, &w, &m)) continue;
        es->method = m;
        es->has_method = true;
        double secs = (double)n * (double)src->interval;
        double covered = secs < (double)step ? secs : (double)step;
        j += w * covered;
        es->covered_s += covered;
        ws[nws++] = w;
    }
    es->kwh = j / 3.6e6;
    if (es->covered_s > 0) es->avg_w = j / es->covered_s;
    if (nws > 0) {
        qsort(ws, nws, sizeof *ws, cmp_double);
        es->idle_w = ws[(size_t)f2i(0.05 * (double)(nws - 1))];
        es->has_idle = true;
    }
    free(ws);
    rframe_free(&f);
    buf_free(&own);
    free(names);
    free(inputs);
}

int cmd_summary(config_t *cfg, const char *host, const char *since_arg, bool as_json) {
    source_t src;
    if (source_open(&src, cfg, host)) return 1;
    int64_t now = now_s(), start_raw;
    if (parse_since(since_arg, "7d", &start_raw)) {
        source_close(&src);
        return 1;
    }
    int64_t span = now - start_raw;
    uint32_t step = pick_step(src.interval, span, MAX_BUCKETS);
    int64_t start = start_raw - mod_floor(start_raw, step);
    stats_t *stats = xcalloc(src.nnames + 1, sizeof *stats);
    size_t nst = 0;
    char tier[32] = "";
    double coverage = 0;
    int rc = 0;
    for (size_t i = 0; i < src.nnames; i++) {
        const char *name = src.names[i];
        if (!summary_wanted(name)) continue;
        str_t nm = {name, src.name_lens[i]};
        rframe_t f;
        buf_t own = {0};
        if (source_query(&src, &nm, 1, start, now, step, &f, &own)) {
            buf_free(&own);
            eprint("vitals: %s\n", src.err ? src.err : "query failed");
            rc = 1;
            break;
        }
        snprintf(tier, sizeof tier, "%.*s", (int)f.tier.n, f.tier.p);
        if (!strcmp(name, "cpu") && f.ns > 0) {
            double n = 0;
            for (size_t k = 0; k < f.nb; k++)
                if (f.series[0].b[k].n > 0) n += f.series[0].b[k].n;
            double per_bucket = (double)step / (double)src.interval;
            coverage = 100 * n / (per_bucket * (double)f.nb);
        }
        if (f.ns > 0) {
            stats_t st = {0};
            if (compute_stats(&f.series[0], f.nb, name, &st)) {
                st.name = name;
                st.name_len = nm.n;
                stats[nst++] = st;
            }
        }
        rframe_free(&f);
        buf_free(&own);
    }
    if (rc) {
        free(stats);
        source_close(&src);
        return rc;
    }
    energy_stats_t es;
    compute_energy(&src, start, now, step, &es);
    double price = 0;
    bool has_price = source_num(&src, "price_per_kwh", &price);
    const char *curp = source_get(&src, "currency");
    char cur[64];
    snprintf(cur, sizeof cur, "%s", curp ? curp : "$");
    char t1[64], t2[64], n1[64], n2[64], n3[64], n4[64], n5[64];
    if (as_json) {
        out_str("{\"host\":");
        json_str_out(src.label);
        out_printf(",\"start\":%lld,\"end\":%lld,\"step\":%u,\"tier\":", (long long)start, (long long)now, step);
        json_str_out(tier);
        out_str(",\"coverage_pct\":");
        json_num_out(true, coverage);
        out_str(",\"series\":[");
        for (size_t i = 0; i < nst; i++) {
            stats_t *s = &stats[i];
            if (i > 0) out_str(",");
            out_str("{\"name\":");
            json_strn_out(s->name, s->name_len);
            out_str(",\"unit\":");
            json_str_out(s->unit);
            out_str(",\"avg\":");
            json_num_out(true, s->avg);
            out_str(",\"p5\":");
            json_num_out(true, s->p5);
            out_str(",\"p50\":");
            json_num_out(true, s->p50);
            out_str(",\"p95\":");
            json_num_out(true, s->p95);
            out_str(",\"max\":");
            json_num_out(true, s->max);
            out_str(",\"threshold\":");
            json_num_out(s->has_thr, s->thr);
            out_str(",\"above_pct\":");
            json_num_out(s->has_thr, s->above);
            out_str("}");
        }
        out_str("],\"energy\":{\"kwh\":");
        json_num_out(true, es.kwh);
        out_str(",\"avg_w\":");
        json_num_out(true, es.avg_w);
        out_str(",\"covered_s\":");
        json_num_out(true, es.covered_s);
        out_str(",\"cost\":");
        json_num_out(has_price, es.kwh * price);
        out_str(",\"currency\":");
        json_str_out(cur);
        out_str(",\"idle_w\":");
        json_num_out(es.has_idle, es.idle_w);
        out_str(",\"idle_kwh_year\":");
        json_num_out(es.has_idle, es.idle_w * 8.766);
        out_str(",\"idle_cost_year\":");
        json_num_out(es.has_idle && has_price, es.idle_w * 8.766 * price);
        out_str(",\"method\":");
        json_str_out(es.has_method ? method_tag(es.method) : "none");
        out_str("}}\n");
    } else {
        fmt_time(t1, sizeof t1, start);
        fmt_time(t2, sizeof t2, now);
        out_printf("%s  ·  %s → %s  ·  coverage %s%%  ·  %s tier, %us buckets\n\n", src.label, t1, t2,
                   zfmt(n1, sizeof n1, coverage, 1), tier, step);
        out_printf("%-18s %6s %9s %9s %9s %9s %9s  %s\n", "series", "unit", "avg", "p5", "p50", "p95", "max", "time above");
        for (size_t i = 0; i < nst; i++) {
            stats_t *s = &stats[i];
            char above[96] = "";
            if (s->has_thr) {
                char a[64];
                snprintf(a, sizeof a, "%s", zfmt(n1, sizeof n1, s->above, 1));
                snprintf(above, sizeof above, "%5s%% >%s", a, zfmt(n2, sizeof n2, s->thr, -1));
            }
            out_write(s->name, s->name_len);
            for (size_t k = s->name_len; k < 18; k++) out_write(" ", 1);
            out_printf(" %6s %9s %9s %9s %9s %9s  %s\n", s->unit, zfmt(n1, sizeof n1, s->avg, 1), zfmt(n2, sizeof n2, s->p5, 1),
                       zfmt(n3, sizeof n3, s->p50, 1), zfmt(n4, sizeof n4, s->p95, 1), zfmt(n5, sizeof n5, s->max, 1), above);
        }
        out_str("\n");
        if (es.has_method) {
            out_printf("energy   %s kWh over %s h  ·  avg %s W  ·  %s\n", zfmt(n1, sizeof n1, es.kwh, 2),
                       zfmt(n2, sizeof n2, es.covered_s / 3600, 1), zfmt(n3, sizeof n3, es.avg_w, 0), method_text(es.method));
            if (has_price)
                out_printf("cost     %s%s at %s%s/kWh\n", cur, zfmt(n1, sizeof n1, es.kwh * price, 2), cur,
                           zfmt(n2, sizeof n2, price, -1));
            if (es.has_idle) {
                out_printf("idle     floor (p5) %s W  ·  %s kWh/year", zfmt(n1, sizeof n1, es.idle_w, 0),
                           zfmt(n2, sizeof n2, es.idle_w * 8.766, 0));
                if (has_price) out_printf("  ·  %s%s/year", cur, zfmt(n1, sizeof n1, es.idle_w * 8.766 * price, 0));
                out_str("\n");
            }
        } else {
            out_str("energy   no power series recorded\n");
        }
    }
    out_flush();
    free(stats);
    source_close(&src);
    return 0;
}

/* ------------------------------------------------------------ jobs */

typedef struct {
    const char *key;
    size_t count, live;
    double wall, res_core_s, used_core_s, p95_max, mem_peak, res_mem, vram_peak, gpu_s, wh, last_end;
} job_row_t;

static void dur(char *buf, size_t cap, double s_in) {
    /* sys.satI64(@max(s_in, 0)): NaN, inf or 1e300 saturate at 2^63 - 1 */
    uint64_t s = s_in > 0 ? (uint64_t)f2i(trunc(s_in)) : 0;
    if (s < 3600) snprintf(buf, cap, "%llum%02llus", (unsigned long long)(s / 60), (unsigned long long)(s % 60));
    else if (s < 86400 * 2) snprintf(buf, cap, "%lluh%02llum", (unsigned long long)(s / 3600), (unsigned long long)(s % 3600 / 60));
    else snprintf(buf, cap, "%llud%02lluh", (unsigned long long)(s / 86400), (unsigned long long)(s % 86400 / 3600));
}

static void bytes_h(char *buf, size_t cap, double n) { human_bytes(buf, cap, n > 0 ? n : 0); }

/* Why `vitals jobs` lists nothing: tracking off (info jobs=0), agent-coord not
 * installed (the answer's agent_coord is false), or no jobs. */
static const char *no_jobs_note(const jval_t *v, const char *jobs_info) {
    if (jobs_info && !strcmp(jobs_info, "0")) return JOBS_MSG_OFF;
    const jval_t *ac = json_get(v, "agent_coord");
    if (ac && ac->type == J_BOOL && !ac->b) return JOBS_MSG_NO_AGENT_COORD;
    return "no agent-coord jobs in this period";
}

int cmd_jobs(config_t *cfg, const char *host, const char *since_arg, const char *by, bool as_json) {
    source_t src;
    if (source_open(&src, cfg, host)) return 1;
    int64_t since;
    if (parse_since(since_arg, "7d", &since)) {
        source_close(&src);
        return 1;
    }
    buf_t text = {0};
    if (src.has_conn) {
        uint8_t b[13];
        wr_le32(b, 9);
        b[4] = 'j';
        wr_le64(b + 5, (uint64_t)since);
        if (conn_send(&src.conn, b, sizeof b) || conn_await(&src.conn, 'J', 30000, &text)) {
            buf_free(&text);
            source_close(&src);
            return 1;
        }
    } else {
        buf_cstr(&text, "{\"live\":[],\"done\":[");
        char *jd = xasprintf("%s/jobs", cfg->data_dir);
        append_summaries(jd, since, &text);
        free(jd);
        buf_cstr(&text, "]}");
    }
    if (as_json && !by) {
        out_write(text.p, text.len);
        out_str("\n");
        out_flush();
        buf_free(&text);
        source_close(&src);
        return 0;
    }
    const char *key_field = NULL;
    if (by) {
        if (!strcmp(by, "label") || !strcmp(by, "as") || !strcmp(by, "repo")) key_field = by;
        else if (!strcmp(by, "agent") || !strcmp(by, "requester")) key_field = "as";
        else {
            eprint("vitals: --by takes label, as (requester) or repo\n");
            buf_free(&text);
            source_close(&src);
            return 1;
        }
    }
    /* the reply comes from the socket or the network: anything but a JSON
     * object is Corrupt */
    jval_t v;
    if (json_parse((const char *)text.p, text.len, &v)) {
        eprint("vitals: Corrupt\n");
        buf_free(&text);
        source_close(&src);
        return 1;
    }
    if (v.type != J_OBJ) {
        json_free(&v);
        eprint("vitals: Corrupt\n");
        buf_free(&text);
        source_close(&src);
        return 1;
    }
    job_row_t *rows = NULL;
    size_t nrows = 0;
    static const char *parts[2] = {"live", "done"};
    for (int pi = 0; pi < 2; pi++) {
        const jval_t *arr = json_get(&v, parts[pi]);
        if (!arr || arr->type != J_ARR) continue;
        for (size_t oi = 0; oi < arr->n; oi++) {
            const jval_t *o = &arr->items[oi];
            if (o->type != J_OBJ) continue;
            const char *key = key_field ? json_str(json_get(o, key_field)) : json_str(json_get(o, "lease"));
            job_row_t *r = NULL;
            if (key_field)
                for (size_t k = 0; k < nrows; k++)
                    if (!strcmp(rows[k].key, key)) r = &rows[k];
            if (!r) {
                rows = xrealloc(rows, (nrows + 1) * sizeof *rows);
                r = &rows[nrows++];
                memset(r, 0, sizeof *r);
                const char *label = json_str(json_get(o, "label"));
                r->key = (!key_field && *label) ? label : key;
            }
            double wall = json_num(json_get(o, "wall"));
            r->count++;
            if (pi == 0) r->live++;
            r->wall += wall;
            r->res_core_s += json_num(json_get(o, "res_cores")) * wall;
            r->used_core_s += json_num(json_get(o, "cores_avg")) * wall;
#define MAXF(a, b) ((a) > (b) ? (a) : (b))
            r->p95_max = MAXF(r->p95_max, json_num(json_get(o, "cores_p95")));
            r->mem_peak = MAXF(r->mem_peak, json_num(json_get(o, "mem_peak")));
            r->res_mem = MAXF(r->res_mem, json_num(json_get(o, "res_mem")));
            r->vram_peak = MAXF(r->vram_peak, json_num(json_get(o, "vram_peak")));
            r->gpu_s += json_num(json_get(o, "gpu_active_s"));
            r->wh += json_num(json_get(o, "e_wh"));
            r->last_end = MAXF(r->last_end, json_get(o, "end") ? json_num(json_get(o, "end")) : (double)now_s());
#undef MAXF
        }
    }
    /* stable sort by energy, descending */
    for (size_t i = 1; i < nrows; i++) {
        job_row_t x = rows[i];
        size_t k = i;
        while (k > 0 && rows[k - 1].wh < x.wh) {
            rows[k] = rows[k - 1];
            k--;
        }
        rows[k] = x;
    }
    double price = 0;
    bool has_price = source_num(&src, "price_per_kwh", &price);
    const char *curp = source_get(&src, "currency");
    char cur[64];
    snprintf(cur, sizeof cur, "%s", curp ? curp : "$");
    char n1[64], n2[64], n3[64], n4[64], n5[64], n6[64], n7[64], n8[64], n9[64], n10[64], n11[64];
    if (as_json) {
        out_str("[");
        for (size_t i = 0; i < nrows; i++) {
            job_row_t *r = &rows[i];
            if (i > 0) out_str(",");
            out_str("{\"key\":");
            json_str_out(r->key);
            out_printf(",\"jobs\":%zu,\"live\":%zu,\"wall_s\":%s,\"reserved_core_h\":%s,\"used_core_h\":%s,\"cores_p95_max\":%s,"
                       "\"mem_peak\":%s,\"res_mem\":%s,\"vram_peak\":%s,\"gpu_active_s\":%s,\"wh\":%s,\"cost\":",
                       r->count, r->live, zfmt(n1, 64, r->wall, 0), zfmt(n2, 64, r->res_core_s / 3600, 2),
                       zfmt(n3, 64, r->used_core_s / 3600, 2), zfmt(n4, 64, r->p95_max, 2), zfmt(n5, 64, r->mem_peak, 0),
                       zfmt(n6, 64, r->res_mem, 0), zfmt(n7, 64, r->vram_peak, 0), zfmt(n8, 64, r->gpu_s, 0),
                       zfmt(n9, 64, r->wh, 2));
            json_num_out(has_price, r->wh / 1000 * price);
            out_str("}");
        }
        out_str("]\n");
    } else {
        char t1[64];
        fmt_time(t1, sizeof t1, since);
        out_printf("%s  ·  jobs since %s%s\n\n", src.label, t1, src.has_conn ? "" : " (finished jobs only)");
        out_printf("%-30s %4s %8s %13s %5s %15s %7s %6s %9s %8s\n", key_field ? key_field : "job", "n", "wall",
                   "core-h used/res", "p95", "mem peak/res", "vram", "gpu-h", "energy", "cost");
        for (size_t i = 0; i < nrows; i++) {
            job_row_t *r = &rows[i];
            char key[31], wb[32], cb[160], mb[96], m1[48], m2[48], vb[48], eb[96], kb[96];
            const char *k = *r->key ? r->key : "(none)";
            snprintf(key, sizeof key, "%.*s", (int)utf8_prefix(k, strlen(k), 30), k);
            dur(wb, sizeof wb, r->wall);
            snprintf(cb, sizeof cb, "%s/%s", zfmt(n1, 64, r->used_core_s / 3600, 1), zfmt(n2, 64, r->res_core_s / 3600, 1));
            bytes_h(m1, sizeof m1, r->mem_peak);
            if (r->res_mem > 0) bytes_h(m2, sizeof m2, r->res_mem);
            else snprintf(m2, sizeof m2, "-");
            snprintf(mb, sizeof mb, "%s/%s", m1, m2);
            if (r->vram_peak > 0) bytes_h(vb, sizeof vb, r->vram_peak);
            else snprintf(vb, sizeof vb, "-");
            snprintf(eb, sizeof eb, "%sWh", zfmt(n3, 64, r->wh, 1));
            if (has_price) snprintf(kb, sizeof kb, "%s%s", cur, zfmt(n4, 64, r->wh / 1000 * price, 2));
            else snprintf(kb, sizeof kb, "-");
            out_printf("%-30s %4zu %8s %13s %5s %15s %7s %6s %9s %8s%s\n", key, r->count, wb, cb, zfmt(n10, 64, r->p95_max, 1),
                       mb, vb, zfmt(n11, 64, r->gpu_s / 3600, 1), eb, kb, r->live > 0 ? "  (running)" : "");
        }
        if (nrows == 0) out_printf("%s\n", no_jobs_note(&v, source_get(&src, "jobs")));
    }
    out_flush();
    free(rows);
    json_free(&v);
    buf_free(&text);
    source_close(&src);
    return 0;
}

/* ------------------------------------------------------------ export */

int cmd_export(config_t *cfg, const char *host, const char *since_arg, const char *until_arg, const char *step_arg,
               const char *metrics, bool with_wall) {
    source_t src;
    if (source_open(&src, cfg, host)) return 1;
    int rc = 1;
    int64_t start_raw, end = now_s();
    str_t *names = NULL;
    size_t nn = 0, nb = 0;
    double **cols = NULL, *wall_col = NULL;
    char *mcopy = NULL;
    if (parse_since(since_arg, "1d", &start_raw)) goto done;
    if (until_arg && !parse_time(until_arg, now_s(), &end)) goto done;
    if (end <= start_raw) goto done;
    /* the store cannot hold times outside ±2^62 s: refusing them keeps the
     * bucket arithmetic below from overflowing */
    if (!SANE_TIME(start_raw) || !SANE_TIME(end)) goto done;
    int64_t span = end - start_raw;
    uint32_t step;
    if (step_arg) {
        int64_t d = parse_duration(step_arg);
        if (d < 0 || d > UINT32_MAX) goto done;
        step = (uint32_t)d;
    } else {
        step = pick_step(src.interval, span, 200000);
    }
    if (step < src.interval) step = src.interval;
    if (div_floor(span, step) > 200000) step = pick_step(src.interval, span, 200000);
    int64_t start = start_raw - mod_floor(start_raw, step);
    /* before the columns are allocated (daemon or not) */
    const char *bad = check_query(start, end, step, NULL, 0);
    if (bad) {
        eprint("vitals: %s\n", bad);
        goto done;
    }
    if (metrics) {
        mcopy = xstrdup(metrics);
        names = xmalloc((strlen(metrics) / 2 + 2) * sizeof *names);
        for (char *p = mcopy; *p;) {
            char *c = strchr(p, ',');
            size_t len = c ? (size_t)(c - p) : strlen(p);
            if (len > 0) names[nn++] = (str_t){p, len};
            if (!c) break;
            *c = 0;
            p = c + 1;
        }
    } else {
        names = xmalloc((src.nnames + 1) * sizeof *names);
        for (size_t i = 0; i < src.nnames; i++)
            if (summary_wanted(src.names[i])) names[nn++] = (str_t){src.names[i], src.name_lens[i]};
    }
    nb = (size_t)div_floor(end - start + step - 1, step);
    cols = xcalloc(nn + 1, sizeof *cols);
    for (size_t c = 0; c < nn; c++) {
        cols[c] = xmalloc((nb + 1) * sizeof(double));
        for (size_t i = 0; i < nb; i++) cols[c][i] = NAN;
        rframe_t f;
        buf_t own = {0};
        if (source_query(&src, &names[c], 1, start, end, step, &f, &own)) {
            buf_free(&own);
            eprint("vitals: %s\n", src.err ? src.err : "query failed");
            goto done;
        }
        if (f.ns > 0) {
            rseries_t *s = &f.series[0];
            for (size_t i = 0; i < f.nb && i < nb; i++)
                if (s->b[i].n > 0) cols[c][i] = real(s->b[i].avg, s->scale);
        }
        rframe_free(&f);
        buf_free(&own);
    }
    if (with_wall) {
        const char **inputs = xmalloc((src.nnames + 1) * sizeof *inputs);
        size_t ni = energy_inputs(src.names, src.nnames, inputs);
        if (ni > 0) {
            str_t *in = xmalloc(ni * sizeof *in);
            for (size_t i = 0; i < ni; i++) in[i] = str_c(inputs[i]);
            rframe_t f;
            buf_t own = {0};
            if (source_query(&src, in, ni, start, end, step, &f, &own) == 0) {
                wall_col = xmalloc((nb + 1) * sizeof(double));
                for (size_t i = 0; i < nb; i++) wall_col[i] = NAN;
                eparams_t p = source_params(&src);
                for (size_t i = 0; i < nb && i < f.nb; i++) {
                    frame_look_t look = {&f, i};
                    double w;
                    method_t m;
                    if (energy_wall(frame_look, &look, src.names, src.nnames, p, &w, &m)) wall_col[i] = w;
                }
                rframe_free(&f);
            }
            buf_free(&own);
            free(in);
        }
        free(inputs);
    }
    out_str("time,unix");
    for (size_t c = 0; c < nn; c++) {
        out_str(",");
        out_write(names[c].p, names[c].n);
    }
    if (wall_col) out_str(",wall_w");
    out_str("\n");
    char t[65];
    for (size_t i = 0; i < nb; i++) {
        bool any = false;
        for (size_t c = 0; c < nn; c++) any = any || !isnan(cols[c][i]);
        if (!any) continue;
        int64_t ts = start + (int64_t)i * step;
        struct tm tm;
        local_tm(ts, &tm);
        /* the row timestamp is formatted straight into the output buffer */
        char *o = out_room(96);
        int k = snprintf(o, 96, "%04d-%02d-%02dT%02d:%02d:%02d,%lld", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday,
                         tm.tm_hour, tm.tm_min, tm.tm_sec, (long long)ts);
        out_commit(k < 0 ? 0 : k < 96 ? (size_t)k : 95);
        /* the cells go straight into the output buffer: t[0] is the comma */
        t[0] = ',';
        for (size_t c = 0; c < nn; c++) {
            if (isnan(cols[c][i])) out_write(",", 1);
            else out_write(t, 1 + zig_fmt(t + 1, sizeof t - 1, cols[c][i], -1));
        }
        if (wall_col) {
            if (isnan(wall_col[i])) out_write(",", 1);
            else out_write(t, 1 + zig_fmt(t + 1, sizeof t - 1, wall_col[i], 1));
        }
        out_str("\n");
    }
    out_flush();
    rc = 0;
done:
    if (cols)
        for (size_t c = 0; c < nn; c++) free(cols[c]);
    free(cols);
    free(wall_col);
    free(names);
    free(mcopy);
    source_close(&src);
    return rc;
}
