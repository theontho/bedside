#include "db.h"

#include <errno.h>
#include <fcntl.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

void db_init(db_t *db, const char *root, tiers_t tiers, registry_t *reg) {
    memset(db, 0, sizeof *db);
    db->root = xstrdup(root);
    db->tiers = tiers;
    db->reg = reg;
    db->interval = tiers.raw.interval;
    db->slots = tier_slots(&tiers.raw);
    db->wal_fd = -1;
    db->sync_every_ns = 5000000000ULL;
    mkdirp(root);
    char *raw = tier_dir(root, "raw");
    mkdirp(raw);
    free(raw);
}

static void clear_open(db_t *db) {
    for (size_t i = 0; i < db->ncols; i++) {
        free(db->cols[i]);
        db->cols[i] = NULL;
    }
}

void db_free(db_t *db) {
    clear_open(db);
    free(db->cols);
    scratch_free(&db->scratch);
    buf_free(&db->wal_buf);
    free(db->wal_prev);
    if (db->wal_fd >= 0) close(db->wal_fd);
    free(db->root);
    memset(db, 0, sizeof *db);
    db->wal_fd = -1;
}

static int32_t *col_alloc(db_t *db, uint32_t id) {
    if (id >= db->ncols) {
        size_t n = (size_t)id + 1;
        db->cols = xrealloc(db->cols, n * sizeof *db->cols);
        for (size_t i = db->ncols; i < n; i++) db->cols[i] = NULL;
        db->ncols = n;
    }
    if (!db->cols[id]) {
        db->cols[id] = xmalloc(db->slots * sizeof(int32_t));
        for (uint32_t i = 0; i < db->slots; i++) db->cols[id][i] = NONE32;
    }
    return db->cols[id];
}

static void put(db_t *db, uint32_t id, uint32_t slot, int64_t v) { col_alloc(db, id)[slot] = clamp32(v); }

int64_t db_value_at(const db_t *db, uint32_t id, int64_t t) {
    if (id >= db->ncols || !db->cols[id] || t < db->open_start) return MISSING;
    int64_t slot = div_floor(t - db->open_start, db->interval);
    if (slot >= db->slots) return MISSING;
    int32_t v = db->cols[id][slot];
    return v == NONE32 ? MISSING : v;
}

/* ------------------------------------------------------------ WAL */

static void wal_record(db_t *db, const buf_t *p) {
    buf_u32(&db->wal_buf, (uint32_t)p->len);
    buf_u32(&db->wal_buf, crc32(p->p, p->len));
    buf_bytes(&db->wal_buf, p->p, p->len);
}

static void wal_header(db_t *db) {
    buf_t p = {0};
    buf_byte(&p, 'H');
    buf_i64(&p, db->open_start);
    buf_u32(&p, db->interval);
    wal_record(db, &p);
    buf_free(&p);
    db->wal_defined = 0;
}

static void wal_sample(db_t *db, uint32_t slot, const int64_t *vals, size_t n) {
    buf_t p = {0};
    if (n > db->wal_prev_cap) {
        db->wal_prev_cap = n + 64;
        db->wal_prev = xrealloc(db->wal_prev, db->wal_prev_cap * sizeof *db->wal_prev);
    }
    while (db->wal_defined < n) {
        uint32_t id = (uint32_t)db->wal_defined;
        const series_t *s = &db->reg->list[id];
        buf_clear(&p);
        buf_byte(&p, 'D');
        buf_varint(&p, id);
        buf_varint(&p, s->scale);
        buf_str(&p, s->name, s->len);
        wal_record(db, &p);
        db->wal_prev[db->wal_defined++] = 0;
    }
    buf_clear(&p);
    buf_byte(&p, 'S');
    buf_varint(&p, slot);
    buf_varint(&p, n);
    for (size_t i = 0; i < n; i++) {
        if (vals[i] == MISSING) {
            buf_varint(&p, 0);
        } else {
            int64_t cv = clamp32(vals[i]);
            buf_varint(&p, zigzag(cv - db->wal_prev[i]) + 1);
            db->wal_prev[i] = cv;
        }
    }
    wal_record(db, &p);
    buf_free(&p);
}

void db_sync(db_t *db) {
    if (db->wal_buf.len == 0 || db->wal_fd < 0) return;
    int rc = write_all(db->wal_fd, db->wal_buf.p, db->wal_buf.len);
    if (rc) {
        eprint("vitals: WAL write failed: %s\n", strerror(-rc));
        return;
    }
    db->wal_bytes += db->wal_buf.len;
    fsync_full(db->wal_fd);
    buf_clear(&db->wal_buf);
}

static int wal_reset(db_t *db) {
    char p[1024];
    snprintf(p, sizeof p, "%s/wal", db->root);
    if (db->wal_fd >= 0) close(db->wal_fd);
    db->wal_fd = open(p, O_WRONLY | O_CREAT | O_TRUNC | O_APPEND | O_CLOEXEC | O_BIN, 0600);
    if (db->wal_fd < 0) return -errno;
    buf_clear(&db->wal_buf);
    db->wal_bytes = 0;
    wal_header(db);
    return 0;
}

typedef struct {
    bool ok, torn;
    size_t samples;
} replay_t;

static replay_t replay(db_t *db, const uint8_t *data, size_t len) {
    rd_t r = rd_init(data, len);
    uint32_t *map = NULL; /* wal id -> registry id */
    int64_t *prev = NULL;
    size_t nmap = 0, cap = 0;
    bool have_header = false;
    replay_t res = {false, false, 0};
    while (rd_rest(&r) > 0) {
        uint32_t plen, crc;
        const uint8_t *payload;
        if (rd_rest(&r) < 8) {
            res.torn = true;
            break;
        }
        rd_u32(&r, &plen);
        rd_u32(&r, &crc);
        if (plen > rd_rest(&r)) {
            res.torn = true;
            break;
        }
        rd_take(&r, plen, &payload);
        if (plen == 0 || crc32(payload, plen) != crc) {
            res.torn = true;
            break;
        }
        rd_t pr = rd_init(payload + 1, plen - 1);
        uint8_t ty = payload[0];
        if (ty == 'H') {
            int64_t start;
            uint32_t iv;
            if (rd_i64(&pr, &start) || rd_u32(&pr, &iv)) {
                free(map);
                free(prev);
                return (replay_t){false, true, 0};
            }
            /* an absurd start would overflow slot times (as Zig since 77bf9e6) */
            if (iv != db->interval || !SANE_TIME(start)) {
                free(map);
                free(prev);
                return (replay_t){false, false, 0};
            }
            db->open_start = start;
            have_header = true;
        } else if (ty == 'D') {
            uint64_t id, scale;
            str_t name;
            if (rd_varint(&pr, &id) || rd_varint(&pr, &scale) || rd_str(&pr, &name)) break;
            if (id != nmap) break;
            if (nmap == cap) {
                cap = cap ? cap * 2 : 64;
                map = xrealloc(map, cap * sizeof *map);
                prev = xrealloc(prev, cap * sizeof *prev);
            }
            /* scale 1..2^30 (0 is invalid too) */
            map[nmap] = reg_addn(db->reg, name.p, name.n, (uint32_t)(scale < 1 ? 1 : scale < (1u << 30) ? scale : (1u << 30)));
            prev[nmap++] = 0;
        } else if (ty == 'S') {
            uint64_t slot, n;
            if (!have_header) break;
            if (rd_varint(&pr, &slot) || rd_varint(&pr, &n)) break;
            if (slot >= db->slots || n > nmap) break;
            for (uint64_t i = 0; i < n; i++) {
                uint64_t x;
                if (rd_varint(&pr, &x)) break;
                if (x == 0) continue;
                /* wrapping: a CRC-valid record with wild deltas panics Zig */
                prev[i] = (int64_t)((uint64_t)prev[i] + (uint64_t)unzigzag(x - 1));
                put(db, map[i], (uint32_t)slot, prev[i]);
            }
            res.samples++;
            db->last_t = db->open_start + (int64_t)slot * db->interval;
        } else {
            break;
        }
    }
    free(map);
    free(prev);
    res.ok = have_header;
    return res;
}

static void rewrite_wal(db_t *db) {
    size_t nreg = db->reg->n;
    int64_t *vals = xmalloc((nreg + 1) * sizeof *vals);
    for (uint32_t slot = 0; slot < db->slots; slot++) {
        bool any = false;
        for (size_t id = 0; id < nreg; id++) {
            vals[id] = MISSING;
            if (id < db->ncols && db->cols[id] && db->cols[id][slot] != NONE32) {
                vals[id] = db->cols[id][slot];
                any = true;
            }
        }
        if (any) wal_sample(db, slot, vals, nreg);
    }
    free(vals);
}

int db_recover(db_t *db, int64_t now) {
    char p[1024];
    snprintf(p, sizeof p, "%s/wal", db->root);
    buf_t data = {0};
    int rc = read_file(p, (size_t)1 << 30, &data);
    if (rc == -ENOENT) {
        buf_free(&data);
        db->open_start = tier_chunk_start(&db->tiers.raw, now);
        return wal_reset(db);
    }
    if (rc) {
        buf_free(&data);
        return rc;
    }
    replay_t res = replay(db, data.p, data.len);
    buf_free(&data);
    if (res.ok) {
        char *dir = tier_dir(db->root, "raw");
        char cp[1100];
        snprintf(cp, sizeof cp, "%s/%lld.vch", dir, (long long)db->open_start);
        free(dir);
        if (path_exists(cp)) {
            /* sealed but not truncated before a crash: the chunk file is complete */
            clear_open(db);
            db->open_start = tier_chunk_start(&db->tiers.raw, now);
        } else if (db->open_start + db->tiers.raw.chunk_secs <= now) {
            db_seal(db);
            db->open_start = tier_chunk_start(&db->tiers.raw, now);
        }
        if (res.torn && !db->quiet) eprint("vitals: WAL: dropped torn tail after %zu samples\n", res.samples);
    } else {
        db->open_start = tier_chunk_start(&db->tiers.raw, now);
    }
    rc = wal_reset(db);
    if (rc) return rc;
    rewrite_wal(db);
    db_sync(db);
    return 0;
}

int db_append(db_t *db, int64_t t, const int64_t *vals, size_t n) {
    if (db->wal_fd < 0) {
        int rc = db_recover(db, t);
        if (rc) return rc;
    }
    if (t < db->open_start) return 0; /* clock went backwards; drop */
    if (t >= db->open_start + db->tiers.raw.chunk_secs) {
        db_seal(db);
        db->open_start = tier_chunk_start(&db->tiers.raw, t);
        int rc = wal_reset(db);
        if (rc) return rc;
    }
    uint32_t slot = (uint32_t)div_floor(t - db->open_start, db->interval);
    for (size_t id = 0; id < n; id++)
        if (vals[id] != MISSING) put(db, (uint32_t)id, slot, vals[id]);
    wal_sample(db, slot, vals, n);
    db->last_t = t;
    uint64_t mono = mono_ns();
    if (mono - db->last_sync_ns >= db->sync_every_ns) {
        db_sync(db);
        db->last_sync_ns = mono;
    }
    return 0;
}

int db_seal(db_t *db) {
    bool any = false;
    for (size_t i = 0; i < db->ncols; i++)
        if (db->cols[i]) any = true;
    if (!any) return 0;
    chunk_writer_t w;
    cw_init(&w, &db->scratch, KIND_RAW, db->open_start, db->interval, db->slots);
    raw_series_t *raws = xcalloc(db->ncols, sizeof *raws);
    size_t nraw = 0;
    for (size_t id = 0; id < db->ncols; id++) {
        int32_t *c = db->cols[id];
        if (!c) continue;
        int64_t *v64 = xmalloc(db->slots * sizeof *v64);
        for (uint32_t i = 0; i < db->slots; i++) v64[i] = c[i] == NONE32 ? MISSING : c[i];
        const series_t *s = &db->reg->list[id];
        raws[nraw++] = (raw_series_t){s->name, s->len, s->scale, v64};
        const int64_t *cols[1] = {v64};
        cw_add(&w, s->name, s->len, s->scale, cols, db->slots);
    }
    cw_finish(&w);
    char *dir = tier_dir(db->root, "raw");
    char name[64];
    snprintf(name, sizeof name, "%lld.vch", (long long)db->open_start);
    int rc = write_atomic(dir, name, w.out.p, w.out.len);
    free(dir);
    cw_free(&w);
    if (rc == 0) {
        const tier_t *ro[2] = {&db->tiers.m1, &db->tiers.m15};
        for (int i = 0; i < 2; i++)
            if (rollup_into(&db->scratch, db->root, ro[i], db->open_start, db->interval, raws, nraw, db->slots, NULL))
                eprint("vitals: rollup %s failed\n", ro[i]->name);
    } else {
        eprint("vitals: sealing raw chunk failed: %s\n", strerror(-rc));
    }
    for (size_t i = 0; i < nraw; i++) free((void *)raws[i].vals);
    free(raws);
    if (rc) return rc;
    clear_open(db);
    db->sealed++;
    db_retention(db, now_s());
    return 0;
}

void db_retention(db_t *db, int64_t now) {
    apply_retention(db->root, &db->tiers.raw, now);
    apply_retention(db->root, &db->tiers.m1, now);
    apply_retention(db->root, &db->tiers.m15, now);
}

void db_query(db_t *db, const str_t *names, size_t n, int64_t start, int64_t end, uint32_t step, result_t *out) {
    tier_t tier = pick_tier(&db->tiers, start, step, now_s());
    const char *tname = tier.name;
    result_init(out, names, n, start, end, step, tname);
    query_files(db->root, &tier, out);
    for (size_t si = 0; si < out->ns; si++) {
        int id = reg_findn(db->reg, out->series[si].name, out->series[si].name_len);
        if (id < 0 || (size_t)id >= db->ncols || !db->cols[id]) continue;
        result_add_raw32(out, si, db->open_start, db->interval, db->cols[id], db->slots, db->reg->list[id].scale);
    }
}
