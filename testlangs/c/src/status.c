/* vitals status, fsck and chunk-stats. */
#include "status.h"

#include <stdlib.h>
#include <string.h>

#include "proto.h"

typedef struct {
    size_t files, full_files;
    uint64_t bytes, full_bytes;
    int64_t oldest, newest;
} tier_use_t;

static tier_use_t tier_use(const char *root, const tier_t *t, int64_t now) {
    tier_use_t u = {0};
    char *dir = tier_dir(root, t->name);
    size_t n;
    int64_t *starts = list_chunks(dir, &n);
    u.files = n;
    for (size_t i = 0; i < n; i++) {
        char p[1100];
        snprintf(p, sizeof p, "%s/%lld.vch", dir, (long long)starts[i]);
        int64_t size = file_size(p);
        if (size < 0) size = 0;
        u.bytes += (uint64_t)size;
        if (i == 0) u.oldest = starts[i];
        u.newest = starts[i];
        /* only complete, fully covered chunks count toward the per-day rate */
        if (sat_add(starts[i], t->chunk_secs) <= now && i > 0) {
            u.full_bytes += (uint64_t)size;
            u.full_files++;
        }
    }
    free(starts);
    free(dir);
    return u;
}

int cmd_status(config_t *cfg) {
    int64_t now = now_s();
    vsock_t fd = proto_connect(cfg->socket);
    if (fd != VSOCK_INVALID) {
        conn_t c;
        conn_init(&c, fd);
        buf_t b = {0}, info = {0};
        frame_end(&b, frame_begin(&b, 'i'));
        if (conn_send(&c, b.p, b.len) || conn_await(&c, 'I', 3000, &info)) buf_clear(&info);
        out_printf("daemon     running (%s)\n", cfg->socket);
        size_t pos = 0;
        while (pos < info.len) {
            size_t e = pos;
            while (e < info.len && info.p[e] != '\n') e++;
            if (e > pos) out_printf("  %.*s\n", (int)(e - pos), (const char *)info.p + pos);
            pos = e + 1;
        }
        buf_free(&b);
        buf_free(&info);
        conn_close(&c);
    } else {
        out_printf("daemon     not running (no answer on %s)\n", cfg->socket);
    }
    out_printf("data       %s\n", cfg->data_dir);
    char p[1100], hb[64];
    snprintf(p, sizeof p, "%s/wal", cfg->data_dir);
    int64_t w = file_size(p);
    if (w >= 0) {
        human_bytes(hb, sizeof hb, (double)w);
        out_printf("wal        %s\n", hb);
    }
    const tier_t *tiers[3] = {&cfg->tiers.raw, &cfg->tiers.m1, &cfg->tiers.m15};
    double projected = 0;
    out_printf("%-6s %6s %11s %12s %17s  %s\n", "tier", "files", "size", "per day", "oldest", "retention");
    for (int i = 0; i < 3; i++) {
        const tier_t *t = tiers[i];
        tier_use_t u = tier_use(cfg->data_dir, t, now);
        char b1[64], b2[64] = "-", b3[64] = "-";
        double per_day = u.full_files > 0 ? (double)u.full_bytes / (double)u.full_files * 86400.0 / (double)t->chunk_secs : 0;
        projected += per_day * (double)div_floor(t->retention, 86400);
        human_bytes(b1, sizeof b1, (double)u.bytes);
        if (u.full_files > 0) human_bytes(b2, sizeof b2, per_day);
        if (u.files > 0) fmt_local(b3, sizeof b3, u.oldest);
        out_printf("%-6s %6zu %11s %12s %17s  %lldd\n", t->name, u.files, b1, b2, b3, (long long)div_floor(t->retention, 86400));
    }
    human_bytes(hb, sizeof hb, projected);
    out_printf("full-retention projection: %s (from complete chunks so far)\n", hb);
    char *jdir = xasprintf("%s/jobs", cfg->data_dir);
    strv_t names = {0};
    if (list_dir(jdir, &names) == 0 && names.n > 0) {
        uint64_t jbytes = 0;
        for (size_t i = 0; i < names.n; i++) {
            snprintf(p, sizeof p, "%s/%s", jdir, names.v[i]);
            int64_t s = file_size(p);
            if (s > 0) jbytes += (uint64_t)s;
        }
        human_bytes(hb, sizeof hb, (double)jbytes);
        out_printf("jobs       %zu files, %s\n", names.n, hb);
    }
    strv_free(&names);
    free(jdir);
    out_flush();
    return 0;
}

size_t cmd_fsck(config_t *cfg) {
    const tier_t *tiers[3] = {&cfg->tiers.raw, &cfg->tiers.m1, &cfg->tiers.m15};
    size_t bad = 0, total = 0;
    buf_t data = {0};
    int64_t *cols = NULL;
    uint64_t *u = NULL;
    size_t cap = 0;
    for (int ti = 0; ti < 3; ti++) {
        const tier_t *t = tiers[ti];
        char *dir = tier_dir(cfg->data_dir, t->name);
        size_t n;
        int64_t *starts = list_chunks(dir, &n);
        size_t nseries = 0;
        for (size_t i = 0; i < n; i++) {
            int64_t s = starts[i];
            total++;
            if (read_chunk(dir, s, &data)) {
                out_printf("%s/%lld.vch: unreadable\n", dir, (long long)s);
                bad++;
                continue;
            }
            bool ok = false;
            chunk_reader_t cr;
            if (cr_open(&cr, data.p, data.len) == 0) {
                if (cr.start != s || cr.interval != t->interval || cr.slots != tier_slots(t))
                    out_printf("%s/%lld.vch: header does not match tier (interval %u, slots %u)\n", dir, (long long)s,
                               cr.interval, cr.slots);
                entry_t e;
                int r;
                ok = true;
                while ((r = cr_next(&cr, &e)) == 1) {
                    size_t need = (size_t)cr.slots * e.ncols;
                    if (need > cap) {
                        cap = need;
                        cols = xrealloc(cols, cap * sizeof *cols);
                        u = xrealloc(u, cap * sizeof *u);
                    }
                    int64_t *outs[4];
                    for (int k = 0; k < e.ncols; k++) outs[k] = cols + (size_t)k * cr.slots;
                    if (decode_entry(&e, outs, cr.slots, u)) {
                        ok = false;
                        break;
                    }
                    nseries++;
                }
                if (r < 0) ok = false;
                if (ok) ok = cr.seen == cr.nseries;
            }
            if (!ok) {
                out_printf("%s/%lld.vch: CORRUPT\n", dir, (long long)s);
                bad++;
            }
        }
        out_printf("%-4s %zu chunks, %zu series columns checked\n", t->name, n, nseries);
        free(starts);
        free(dir);
    }
    out_printf("%zu of %zu chunk files OK\n", total - bad, total);
    out_flush();
    free(cols);
    free(u);
    buf_free(&data);
    return bad;
}

int cmd_chunk_stats(const char *path) {
    buf_t data = {0};
    if (read_file(path, (size_t)256 << 20, &data)) {
        eprint("vitals: cannot read %s\n", path);
        return 1;
    }
    chunk_reader_t cr;
    if (cr_open(&cr, data.p, data.len)) {
        eprint("vitals: Corrupt\n");
        buf_free(&data);
        return 1;
    }
    int64_t *col = xmalloc((size_t)cr.slots * 4 * sizeof *col);
    uint64_t *u = xmalloc((size_t)cr.slots * sizeof *u);
    size_t total = 0;
    entry_t e;
    int r;
    char t[64];
    while ((r = cr_next(&cr, &e)) == 1) {
        int64_t *outs[4];
        for (int k = 0; k < e.ncols; k++) outs[k] = col + (size_t)k * cr.slots;
        if (decode_entry(&e, outs, cr.slots, u)) {
            r = -1;
            break;
        }
        size_t present = 0, runs = 0;
        int64_t prev = MISSING;
        for (size_t i = 0; i < cr.slots; i++) {
            if (outs[0][i] != MISSING) present++;
            if (outs[0][i] != prev) runs++;
            prev = outs[0][i];
        }
        int mode = e.body_len > 0 ? e.body[0] : 0;
        out_write(e.name.p, e.name.n);
        for (size_t k = e.name.n; k < 20; k++) out_write(" ", 1);
        out_printf(" %6zu B  %5zu present  %5zu changes  %s bits/value  mode %d\n", e.body_len, present, runs,
                   zfmt(t, sizeof t, (double)(e.body_len * 8) / (double)(present ? present : 1), 2), mode);
        total += e.body_len;
    }
    out_printf("total %zu B of %zu (header+names %zu)\n", total, data.len, data.len - total);
    out_flush();
    free(col);
    free(u);
    buf_free(&data);
    return r < 0 ? 1 : 0;
}
