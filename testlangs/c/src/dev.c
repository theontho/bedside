/* Development commands: recode, rebuild-rollups, fuzz-chunks, fuzz-wal,
 * bench-sample. Not in the usage text. */
#include "dev.h"

#include <stdlib.h>
#include <string.h>
#ifdef _WIN32
#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#include <windows.h>
#else
#include <sys/resource.h>
#endif
#include <unistd.h>

#include "collect.h"
#include "db.h"
#include "store.h"

/* decode IN and re-encode it to OUT; report whether the bytes are identical */
int dev_recode(const char *in, const char *out) {
    buf_t data = {0};
    if (read_file(in, (size_t)256 << 20, &data)) {
        eprint("vitals: cannot read %s\n", in);
        return 1;
    }
    chunk_reader_t cr;
    if (cr_open(&cr, data.p, data.len)) {
        eprint("vitals: %s: Corrupt\n", in);
        buf_free(&data);
        return 1;
    }
    scratch_t s = {0};
    chunk_writer_t w;
    cw_init(&w, &s, cr.kind, cr.start, cr.interval, cr.slots);
    int64_t *cols = xmalloc((size_t)cr.slots * 4 * sizeof *cols);
    uint64_t *u = xmalloc((size_t)cr.slots * sizeof *u);
    entry_t e;
    int r, rc = 0;
    while ((r = cr_next(&cr, &e)) == 1) {
        int64_t *outs[4] = {cols, cols + cr.slots, cols + 2 * (size_t)cr.slots, cols + 3 * (size_t)cr.slots};
        if (decode_entry(&e, outs, cr.slots, u) || cw_add(&w, e.name.p, e.name.n, e.scale, (const int64_t *const *)outs, cr.slots)) {
            r = -1;
            break;
        }
    }
    if (r < 0) {
        eprint("vitals: %s: Corrupt\n", in);
        rc = 1;
    } else {
        cw_finish(&w);
        char dir[1024];
        snprintf(dir, sizeof dir, "%s", out);
        char *slash = strrchr(dir, '/');
        const char *name = out;
        if (slash) {
            *slash = 0;
            name = slash + 1;
        } else {
            snprintf(dir, sizeof dir, ".");
        }
        write_atomic(dir, name, w.out.p, w.out.len);
        bool same = w.out.len == data.len && memcmp(w.out.p, data.p, data.len) == 0;
        out_printf("%s: %zu -> %zu bytes, %s\n", in, data.len, w.out.len, same ? "identical" : "DIFFERENT");
        out_flush();
        if (!same) rc = 3;
    }
    free(cols);
    free(u);
    cw_free(&w);
    scratch_free(&s);
    buf_free(&data);
    return rc;
}

/* Re-derive the 1m and 15m tiers of SRC from its raw chunks into DST. */
int dev_rebuild_rollups(config_t *cfg, const char *src, const char *dst) {
    char *rdir = tier_dir(src, "raw");
    size_t n;
    int64_t *starts = list_chunks(rdir, &n);
    scratch_t s = {0};
    buf_t data = {0};
    size_t done = 0;
    for (size_t i = 0; i < n; i++) {
        if (read_chunk(rdir, starts[i], &data)) continue;
        chunk_reader_t cr;
        if (cr_open(&cr, data.p, data.len) || cr.kind != KIND_RAW) continue;
        raw_series_t *raws = NULL;
        size_t nraw = 0;
        entry_t e;
        uint64_t *u = xmalloc((size_t)cr.slots * sizeof *u);
        while (cr_next(&cr, &e) == 1) {
            int64_t *v = xmalloc((size_t)cr.slots * sizeof *v);
            int64_t *outs[1] = {v};
            if (decode_entry(&e, outs, cr.slots, u)) {
                free(v);
                continue;
            }
            raws = xrealloc(raws, (nraw + 1) * sizeof *raws);
            raws[nraw++] = (raw_series_t){e.name.p, e.name.n, e.scale, v};
        }
        free(u);
        tier_t t1 = cfg->tiers.m1, t15 = cfg->tiers.m15;
        rollup_into(&s, dst, &t1, cr.start, cr.interval, raws, nraw, cr.slots, NULL);
        rollup_into(&s, dst, &t15, cr.start, cr.interval, raws, nraw, cr.slots, NULL);
        for (size_t k = 0; k < nraw; k++) free((void *)raws[k].vals);
        free(raws);
        done++;
    }
    out_printf("rolled up %zu raw chunks into %s\n", done, dst);
    out_flush();
    buf_free(&data);
    scratch_free(&s);
    free(starts);
    free(rdir);
    return 0;
}

/* ------------------------------------------------------------ fuzzing */

static uint64_t rng_state;
static uint64_t rnd(void) {
    uint64_t z = (rng_state += 0x9E3779B97F4A7C15ULL);
    z = (z ^ (z >> 30)) * 0xBF58476D1CE4E5B9ULL;
    z = (z ^ (z >> 27)) * 0x94D049BB133111EBULL;
    return z ^ (z >> 31);
}
static size_t rnd_below(size_t n) { return n ? (size_t)(rnd() % n) : 0; }

/* 1..8 random edits: bit flips, random/boundary bytes, insertions,
 * deletions and runs of bytes >= 0x80 (long varints, huge counts). */
static void mutate(buf_t *b, size_t keep_prefix) {
    int edits = 1 + (int)rnd_below(8);
    for (int k = 0; k < edits; k++) {
        if (b->len <= keep_prefix + 1) break;
        size_t pos = keep_prefix + rnd_below(b->len - keep_prefix);
        switch (rnd_below(6)) {
        case 0: b->p[pos] ^= (uint8_t)(1u << rnd_below(8)); break;
        case 1: b->p[pos] = (uint8_t)rnd(); break;
        case 2: {
            static const uint8_t edge[] = {0, 1, 0x7f, 0x80, 0xff, 0xfe};
            b->p[pos] = edge[rnd_below(sizeof edge)];
            break;
        }
        case 3: {
            size_t n = 1 + rnd_below(8);
            buf_reserve(b, n);
            memmove(b->p + pos + n, b->p + pos, b->len - pos);
            for (size_t i = 0; i < n; i++) b->p[pos + i] = (uint8_t)rnd();
            b->len += n;
            break;
        }
        case 4: {
            size_t n = 1 + rnd_below(8);
            if (pos + n > b->len) n = b->len - pos;
            memmove(b->p + pos, b->p + pos + n, b->len - pos - n);
            b->len -= n;
            break;
        }
        default: {
            size_t n = 1 + rnd_below(10);
            for (size_t i = 0; i < n && pos + i < b->len; i++) b->p[pos + i] = (uint8_t)(0x80 | rnd());
        }
        }
    }
}

typedef struct {
    buf_t data;
    const char *tier;
} seed_t;

int dev_fuzz_chunks(const char *from, const char *out, uint64_t iters, uint64_t seed) {
    if (!from) {
        eprint("usage: vitals fuzz-chunks --from DATA [--out DIR] [-n N] [--seed S]\n");
        return 2;
    }
    rng_state = seed;
    seed_t seeds[64];
    size_t ns = 0;
    static const char *tiers[3] = {"raw", "1m", "15m"};
    for (int t = 0; t < 3; t++) {
        char *dir = tier_dir(from, tiers[t]);
        size_t n;
        int64_t *starts = list_chunks(dir, &n);
        for (size_t i = n > 4 ? n - 4 : 0; i < n && ns < ARRAY_LEN(seeds); i++) {
            memset(&seeds[ns], 0, sizeof seeds[ns]);
            if (read_chunk(dir, starts[i], &seeds[ns].data) == 0) seeds[ns++].tier = tiers[t];
            else buf_free(&seeds[ns].data);
        }
        free(starts);
        free(dir);
    }
    if (ns == 0) {
        eprint("vitals: no chunks under %s\n", from);
        return 1;
    }
    if (out)
        for (int t = 0; t < 3; t++) {
            char *d = tier_dir(out, tiers[t]);
            mkdirp(d);
            free(d);
        }
    size_t decoded = 0, rejected = 0;
    buf_t b = {0};
    int64_t *cols = NULL;
    uint64_t *u = NULL;
    size_t cap = 0;
    for (uint64_t it = 0; it < iters; it++) {
        seed_t *sd = &seeds[rnd_below(ns)];
        buf_clear(&b);
        buf_bytes(&b, sd->data.p, sd->data.len);
        if (b.len < 8) continue;
        b.len -= 4;
        mutate(&b, rnd_below(4) == 0 ? 0 : 4);
        buf_u32(&b, crc32(b.p, b.len));
        chunk_reader_t cr;
        bool ok = false;
        if (cr_open(&cr, b.p, b.len) == 0) {
            ok = true;
            entry_t e;
            int r;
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
            }
            if (r < 0) ok = false;
        }
        if (ok) decoded++;
        else rejected++;
        if (out) {
            /* unique names near the seed data's time, so range queries that
             * filter by file name still reach the (header-timed) slots */
            char *dir = tier_dir(out, sd->tier);
            char name[64];
            snprintf(name, sizeof name, "%llu.vch", (unsigned long long)(1796000000ULL + it * 60ULL));
            write_atomic(dir, name, b.p, b.len);
            free(dir);
        }
    }
    out_printf("%llu mutations: %zu decoded, %zu rejected, 0 crashes\n", (unsigned long long)iters, decoded, rejected);
    if (out) {
        /* query every tier of the corpus in-process too */
        config_t cfg;
        config_defaults(&cfg);
        tiers_t tt = tiers_default();
        const tier_t *all[3] = {&tt.raw, &tt.m1, &tt.m15};
        str_t names[3] = {str_c("cpu"), str_c("mem.used"), str_c("load1")};
        for (int t = 0; t < 3; t++) {
            result_t res;
            result_init(&res, names, 3, 1796000000, 1796000000 + (int64_t)iters * 60 + 30 * 86400, 600, all[t]->name);
            query_files(out, all[t], &res);
            result_free(&res);
        }
        config_free(&cfg);
        out_str("queried the corpus: ok\n");
    }
    out_flush();
    free(cols);
    free(u);
    buf_free(&b);
    for (size_t i = 0; i < ns; i++) buf_free(&seeds[i].data);
    return 0;
}

static void wal_rec(buf_t *w, const buf_t *p) {
    buf_u32(w, (uint32_t)p->len);
    buf_u32(w, crc32(p->p, p->len));
    buf_bytes(w, p->p, p->len);
}

/* WAL replay with CRC-valid mutated records (wild deltas, bad ids, huge counts). */
int dev_fuzz_wal(uint64_t iters, uint64_t seed) {
    rng_state = seed;
    char root[512];
    snprintf(root, sizeof root, "%s/vitals-c-fuzzwal-%d", tmp_dir(), (int)getpid());
    size_t recovered = 0;
    for (uint64_t it = 0; it < iters; it++) {
        mkdirp(root);
        buf_t w = {0}, p = {0};
        int64_t hour = 1796594400;
        buf_byte(&p, 'H');
        buf_i64(&p, hour);
        buf_u32(&p, 1);
        wal_rec(&w, &p);
        int nser = 1 + (int)rnd_below(6);
        for (int i = 0; i < nser; i++) {
            buf_clear(&p);
            buf_byte(&p, 'D');
            buf_varint(&p, (uint64_t)i);
            buf_varint(&p, 1 + rnd_below(100));
            char nm[16];
            snprintf(nm, sizeof nm, "s%d", i);
            buf_str(&p, nm, strlen(nm));
            wal_rec(&w, &p);
        }
        int nsamp = 1 + (int)rnd_below(20);
        for (int k = 0; k < nsamp; k++) {
            buf_clear(&p);
            buf_byte(&p, 'S');
            buf_varint(&p, rnd_below(4000));
            buf_varint(&p, (uint64_t)nser);
            for (int i = 0; i < nser; i++) {
                switch (rnd_below(4)) {
                case 0: buf_varint(&p, 0); break;
                case 1: buf_varint(&p, 1 + rnd_below(100)); break;
                default: buf_varint(&p, rnd()); /* wild deltas */
                }
            }
            /* sometimes mutate the payload itself (CRC recomputed below) */
            if (rnd_below(3) == 0) mutate(&p, 1);
            wal_rec(&w, &p);
        }
        if (rnd_below(4) == 0) {
            /* a torn tail */
            buf_u32(&w, 50);
            buf_byte(&w, 1);
        }
        write_atomic(root, "wal", w.p, w.len);
        registry_t reg = {0};
        db_t db;
        tiers_t tt = tiers_default();
        db_init(&db, root, tt, &reg);
        db.quiet = true;
        if (db_recover(&db, hour + 4 * 3600) == 0) recovered++;
        db_free(&db);
        reg_free(&reg);
        buf_free(&w);
        buf_free(&p);
        /* clean the temp data dir */
        static const char *sub[3] = {"raw", "1m", "15m"};
        for (int t = 0; t < 3; t++) {
            char *d = tier_dir(root, sub[t]);
            strv_t names = {0};
            list_dir(d, &names);
            for (size_t i = 0; i < names.n; i++) {
                char f[1200];
                snprintf(f, sizeof f, "%s/%s", d, names.v[i]);
                unlink(f);
            }
            strv_free(&names);
            rmdir(d);
            free(d);
        }
        char f[600];
        snprintf(f, sizeof f, "%s/wal", root);
        unlink(f);
        rmdir(root);
    }
    out_printf("%llu WAL replays: %zu recovered, 0 crashes\n", (unsigned long long)iters, recovered);
    out_flush();
    return 0;
}

int dev_bench_sample(size_t n, unsigned pause_ms) {
    registry_t reg = {0};
    collector_t *col = collector_new(&reg);
    sample_t s = {0};
    sample_reset(&s, reg.n, now_s());
    collector_sample(col, &s);
    collector_profile(col, true, 0);
    uint64_t t0 = mono_ns();
#ifdef _WIN32
    FILETIME ct0, et0, kt0, ut0, ct1, et1, kt1, ut1;
    GetProcessTimes(GetCurrentProcess(), &ct0, &et0, &kt0, &ut0);
#else
    struct rusage r0, r1;
    getrusage(RUSAGE_SELF, &r0);
#endif
    for (size_t i = 0; i < n; i++) {
        sleep_ms(pause_ms);
        sample_reset(&s, reg.n, now_s());
        collector_sample(col, &s);
    }
    uint64_t el = mono_ns() - t0 - (uint64_t)n * pause_ms * 1000000ULL;
#ifdef _WIN32
    GetProcessTimes(GetCurrentProcess(), &ct1, &et1, &kt1, &ut1);
    uint64_t k0 = ((uint64_t)kt0.dwHighDateTime << 32) | kt0.dwLowDateTime;
    uint64_t u0 = ((uint64_t)ut0.dwHighDateTime << 32) | ut0.dwLowDateTime;
    uint64_t k1 = ((uint64_t)kt1.dwHighDateTime << 32) | kt1.dwLowDateTime;
    uint64_t u1 = ((uint64_t)ut1.dwHighDateTime << 32) | ut1.dwLowDateTime;
    long long cpu_us = (long long)(((k1 - k0) + (u1 - u0)) / 10);
#else
    getrusage(RUSAGE_SELF, &r1);
    long long cpu_us = (long long)(r1.ru_utime.tv_sec - r0.ru_utime.tv_sec + r1.ru_stime.tv_sec - r0.ru_stime.tv_sec) * 1000000 +
                       (r1.ru_utime.tv_usec - r0.ru_utime.tv_usec) + (r1.ru_stime.tv_usec - r0.ru_stime.tv_usec);
#endif
    out_printf("%zu series, %zu samples, avg %llu us/sample wall, %lld us/sample CPU\n", reg.n, n,
               (unsigned long long)(n ? el / n / 1000 : 0), n ? cpu_us / (long long)n : 0);
    collector_profile(col, false, n);
    for (size_t i = 0; i < reg.n; i++) {
        int64_t v = sample_get(&s, (uint32_t)i);
        if (v == MISSING) out_printf("%s=-  ", reg.list[i].name);
        else out_printf("%s=%lld/%u  ", reg.list[i].name, (long long)v, reg.list[i].scale);
    }
    out_str("\n");
    out_flush();
    sample_free(&s);
    collector_free(col);
    reg_free(&reg);
    return 0;
}
