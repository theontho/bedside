#include <stdlib.h>
#include <unistd.h>

#include "config.h"
#include "db.h"
#include "energy.h"
#include "jobs.h"
#include "json.h"
#include "proto.h"
#include "store.h"
#include "test.h"
#include "daemon.h"

TEST(chunk_round_trip_and_crc) {
    scratch_t s = {0};
    chunk_writer_t w;
    cw_init(&w, &s, KIND_RAW, 3600, 1, 3600);
    static int64_t a[3600], b[3600], out[3600];
    static uint64_t u[3600];
    for (int i = 0; i < 3600; i++) {
        a[i] = i % 100;
        b[i] = MISSING;
    }
    b[5] = -7;
    const int64_t *ca[1] = {a}, *cb[1] = {b};
    cw_add(&w, "cpu", 3, 10, ca, 3600);
    cw_add(&w, "n.eth0.rx", 9, 1, cb, 3600);
    cw_finish(&w);
    chunk_reader_t cr;
    CHECK_EQ(cr_open(&cr, w.out.p, w.out.len), 0);
    CHECK_EQ(cr.nseries, 2);
    entry_t e;
    int64_t *outs[1] = {out};
    CHECK_EQ(cr_next(&cr, &e), 1);
    CHECK(str_eqc(e.name, "cpu"));
    CHECK_EQ(e.scale, 10);
    CHECK_EQ(decode_entry(&e, outs, 3600, u), 0);
    CHECK(memcmp(a, out, sizeof a) == 0);
    CHECK_EQ(cr_next(&cr, &e), 1);
    CHECK_EQ(decode_entry(&e, outs, 3600, u), 0);
    CHECK(memcmp(b, out, sizeof b) == 0);
    CHECK_EQ(cr_next(&cr, &e), 0);
    w.out.p[40] ^= 0x10;
    CHECK_EQ(cr_open(&cr, w.out.p, w.out.len), -1);
    cw_free(&w);
    scratch_free(&s);
}

TEST(batch_changes_nothing_until_flush) {
    char *root = test_tmpdir("batch");
    char *ref = test_tmpdir("batchref");
    scratch_t s = {0};
    tiers_t tiers = tiers_default();
    int64_t day = 1796515200;
    static int64_t vals[3600];
    for (int i = 0; i < 3600; i++) vals[i] = i;
    raw_series_t x = {"x", 1, 1, vals};
    for (int k = 0; k < 2; k++) {
        rollup_into(&s, ref, &tiers.m1, day + k * 3600, 1, &x, 1, 3600, NULL);
        rollup_into(&s, ref, &tiers.m15, day + k * 3600, 1, &x, 1, 3600, NULL);
    }
    char fin[1024], tmp[1024];
    snprintf(fin, sizeof fin, "%s/1m/%lld.vch", root, (long long)day);
    snprintf(tmp, sizeof tmp, "%s/1m/.tmp-%lld.vch", root, (long long)day);
    batch_t b;
    /* dropped without a flush: no chunk, no temp file left */
    batch_init(&b, root);
    CHECK_EQ(rollup_into(&s, root, &tiers.m1, day, 1, &x, 1, 3600, &b), 0);
    CHECK(!path_exists(fin));
    CHECK(path_exists(tmp));
    batch_free(&b);
    CHECK(!path_exists(tmp));
    batch_init(&b, root);
    for (int k = 0; k < 2; k++) {
        CHECK_EQ(rollup_into(&s, root, &tiers.m1, day + k * 3600, 1, &x, 1, 3600, &b), 0);
        CHECK_EQ(rollup_into(&s, root, &tiers.m15, day + k * 3600, 1, &x, 1, 3600, &b), 0);
    }
    CHECK_EQ(b.n, 2); /* one file per tier, rewritten */
    CHECK(!path_exists(fin));
    CHECK_EQ(batch_flush(&b), 0);
    CHECK_EQ(b.n, 0);
    batch_free(&b);
    const char *tn[2] = {"1m", "15m"};
    int64_t cs[2] = {day, tier_chunk_start(&tiers.m15, day)};
    for (int k = 0; k < 2; k++) {
        char *d1 = tier_dir(root, tn[k]), *d2 = tier_dir(ref, tn[k]);
        buf_t got = {0}, want = {0};
        CHECK_EQ(read_chunk(d1, cs[k], &got), 0);
        CHECK_EQ(read_chunk(d2, cs[k], &want), 0);
        CHECK(got.len == want.len && memcmp(got.p, want.p, got.len) == 0);
        buf_free(&got);
        buf_free(&want);
        free(d1);
        free(d2);
    }
    scratch_free(&s);
    test_rmtree(root);
    test_rmtree(ref);
    free(root);
    free(ref);
}

TEST(rollups_merge_hours_and_queries_read_them) {
    char *root = test_tmpdir("rollup");
    scratch_t s = {0};
    tiers_t tiers = tiers_default();
    int64_t day = 1796515200;
    static int64_t vals[3600];
    for (int i = 0; i < 3600; i++) vals[i] = i;
    raw_series_t x = {"x", 1, 1, vals};
    rollup_into(&s, root, &tiers.m1, day, 1, &x, 1, 3600, NULL);
    rollup_into(&s, root, &tiers.m15, day, 1, &x, 1, 3600, NULL);
    for (int i = 0; i < 3600; i++) vals[i] = i < 600 ? MISSING : 50;
    raw_series_t xy[2] = {{"x", 1, 1, vals}, {"y", 1, 10, vals}};
    rollup_into(&s, root, &tiers.m1, day + 3600, 1, xy, 2, 3600, NULL);

    str_t names[3] = {str_c("x"), str_c("y"), str_c("z")};
    result_t res;
    result_init(&res, names, 3, day, day + 7200, 60, "1m");
    query_files(root, &tiers.m1, &res);
    series_result_t *rx = result_find(&res, "x");
    CHECK_EQ(rx->aggs[0].n, 60);
    CHECK_EQ(rx->aggs[0].min, 0);
    CHECK_EQ(rx->aggs[0].max, 59);
    CHECK(rx->aggs[0].sum / rx->aggs[0].n > 29 && rx->aggs[0].sum / rx->aggs[0].n < 30.1);
    CHECK_EQ(rx->aggs[60].n, 0);
    CHECK_EQ(rx->aggs[70].min, 50);
    series_result_t *ry = result_find(&res, "y");
    CHECK_EQ(ry->scale, 10);
    CHECK_EQ(ry->aggs[0].n, 0);
    CHECK_EQ(ry->aggs[100].n, 60);
    CHECK_EQ(result_find(&res, "z")->aggs[0].n, 0);
    result_free(&res);

    str_t nx = str_c("x");
    result_init(&res, &nx, 1, day, day + 3600, 3600, "15m");
    query_files(root, &tiers.m15, &res);
    CHECK_EQ(res.series[0].aggs[0].n, 3600);
    CHECK_EQ(res.series[0].aggs[0].max, 3599);
    result_free(&res);

    tier_t t2 = tiers.m1;
    t2.retention = 86400;
    CHECK_EQ(apply_retention(root, &t2, day + 86400 + 100), 0);
    CHECK_EQ(apply_retention(root, &t2, day + 2 * 86400 + 100), 1);
    scratch_free(&s);
    test_rmtree(root);
    free(root);
}

TEST(pick_tier) {
    tiers_t t = tiers_default();
    int64_t now = 1800000000;
    CHECK_STR(pick_tier(&t, now - 3600, 1, now).name, "raw");
    CHECK_STR(pick_tier(&t, now - 86400, 120, now).name, "1m");
    CHECK_STR(pick_tier(&t, now - 40 * 86400, 1, now).name, "1m");
    CHECK_STR(pick_tier(&t, now - 30 * 86400, 3600, now).name, "15m");
}

static void db_open(db_t *db, registry_t *reg, const char *root) {
    db_init(db, root, tiers_default(), reg);
    db->quiet = true;
}

TEST(db_append_recover_torn_tail_seal) {
    char *root = test_tmpdir("db");
    int64_t hour = 1796594400;
    {
        registry_t reg = {0};
        db_t db;
        db_open(&db, &reg, root);
        CHECK_EQ(db_recover(&db, hour + 10), 0);
        reg_add(&reg, "cpu", 10);
        reg_add(&reg, "mem.used", 1);
        for (int64_t t = hour + 10; t < hour + 110; t++) {
            int64_t v[2] = {(t % 7) * 10, 1000 + t % 3};
            db_append(&db, t, v, 2);
        }
        db_sync(&db);
        char *wp = xasprintf("%s/wal", root);
        FILE *f = fopen(wp, "ab");
        uint8_t torn[6] = {50, 0, 0, 0, 1, 2};
        fwrite(torn, 1, 6, f);
        fclose(f);
        free(wp);
        db_free(&db); /* crash: no close */
        reg_free(&reg);
    }
    {
        registry_t reg = {0};
        reg_add(&reg, "mem.used", 1); /* a different registration order */
        db_t db;
        db_open(&db, &reg, root);
        CHECK_EQ(db_recover(&db, hour + 200), 0);
        int cpu = reg_find(&reg, "cpu"), mem = reg_find(&reg, "mem.used");
        CHECK(cpu >= 0 && mem >= 0);
        CHECK_EQ(db_value_at(&db, (uint32_t)cpu, hour + 50), ((hour + 50) % 7) * 10);
        CHECK_EQ(db_value_at(&db, (uint32_t)mem, hour + 109), 1000 + (hour + 109) % 3);
        CHECK(db_value_at(&db, (uint32_t)mem, hour + 110) == MISSING);
        int64_t v[2];
        v[mem] = 7;
        v[cpu] = 3;
        db_append(&db, hour + 200, v, 2);
        db_append(&db, hour + 3600 + 5, v, 2);
        str_t names[2] = {str_c("cpu"), str_c("mem.used")};
        result_t q;
        db_query(&db, names, 2, hour, hour + 7200, 60, &q);
        CHECK_STR(q.tier, "1m");
        CHECK_EQ(result_find(&q, "cpu")->aggs[1].n, 50);
        CHECK_EQ(result_find(&q, "cpu")->aggs[60].n, 1);
        result_free(&q);
        db_query(&db, names, 1, hour, hour + 7200, 1, &q);
        CHECK_STR(q.tier, "raw");
        CHECK_EQ(q.series[0].aggs[200].min, 3);
        result_free(&q);
        db_sync(&db);
        db_free(&db);
        reg_free(&reg);
    }
    {
        registry_t reg = {0};
        db_t db;
        db_open(&db, &reg, root);
        CHECK_EQ(db_recover(&db, hour + 3700), 0);
        CHECK_EQ(db_value_at(&db, (uint32_t)reg_find(&reg, "cpu"), hour + 3605), 3);
        db_sync(&db);
        db_free(&db);
        reg_free(&reg);
    }
    {
        registry_t reg = {0};
        db_t db;
        db_open(&db, &reg, root);
        CHECK_EQ(db_recover(&db, hour + 4 * 3600), 0);
        char *dir = tier_dir(root, "raw");
        size_t n;
        int64_t *starts = list_chunks(dir, &n);
        CHECK_EQ(n, 2);
        if (n == 2) {
            CHECK_EQ(starts[0], hour);
            CHECK_EQ(starts[1], hour + 3600);
        }
        free(starts);
        free(dir);
        db_free(&db);
        reg_free(&reg);
    }
    test_rmtree(root);
    free(root);
}

static uint64_t seed = 99;
static uint64_t rnd(void) {
    uint64_t z = (seed += 0x9E3779B97F4A7C15ULL);
    z = (z ^ (z >> 30)) * 0xBF58476D1CE4E5B9ULL;
    z = (z ^ (z >> 27)) * 0x94D049BB133111EBULL;
    return z ^ (z >> 31);
}

static void wal_rec(buf_t *w, const buf_t *p) {
    buf_u32(w, (uint32_t)p->len);
    buf_u32(w, crc32(p->p, p->len));
    buf_bytes(w, p->p, p->len);
}

TEST(wal_garbage_is_tolerated) {
    char *root = test_tmpdir("walfuzz");
    for (int iter = 0; iter < 200; iter++) {
        uint8_t junk[300];
        for (size_t i = 0; i < sizeof junk; i++) junk[i] = (uint8_t)rnd();
        write_atomic(root, "wal", junk, rnd() % sizeof junk);
        registry_t reg = {0};
        db_t db;
        db_open(&db, &reg, root);
        CHECK_EQ(db_recover(&db, 1796594400 + 5), 0);
        db_free(&db);
        reg_free(&reg);
    }
    test_rmtree(root);
    free(root);
}

/* Zig bug #1 from vitals-rs: a CRC-valid S record with wild deltas overflows
 * `prev += unzigzag(x - 1)` and panics the Zig daemon at start. */
TEST(wal_wild_deltas_wrap) {
    char *root = test_tmpdir("walwild");
    buf_t w = {0}, p = {0};
    int64_t hour = 1796594400;
    buf_byte(&p, 'H');
    buf_i64(&p, hour);
    buf_u32(&p, 1);
    wal_rec(&w, &p);
    buf_clear(&p);
    buf_byte(&p, 'D');
    buf_varint(&p, 0);
    buf_varint(&p, 1);
    buf_str(&p, "x", 1);
    wal_rec(&w, &p);
    for (int k = 0; k < 3; k++) {
        buf_clear(&p);
        buf_byte(&p, 'S');
        buf_varint(&p, (uint64_t)k);
        buf_varint(&p, 1);
        buf_varint(&p, UINT64_MAX - 1); /* zigzag of a huge delta */
        wal_rec(&w, &p);
    }
    write_atomic(root, "wal", w.p, w.len);
    registry_t reg = {0};
    db_t db;
    db_open(&db, &reg, root);
    CHECK_EQ(db_recover(&db, hour + 5), 0);
    int id = reg_find(&reg, "x");
    CHECK(id >= 0);
    CHECK(db_value_at(&db, (uint32_t)id, hour) != MISSING);
    db_free(&db);
    reg_free(&reg);
    buf_free(&w);
    buf_free(&p);
    test_rmtree(root);
    free(root);
}

TEST(result_frame_round_trip) {
    str_t names[2] = {str_c("cpu"), str_c("mem.used")};
    result_t res;
    result_init(&res, names, 2, 1000, 1060, 10, "raw");
    res.series[0].scale = 10;
    agg_raw(&res.series[0].aggs[0], 55);
    agg_raw(&res.series[0].aggs[0], 65);
    buf_t b = {0};
    encode_result(&b, &res);
    CHECK_EQ(rd_le32(b.p) + 4, b.len);
    CHECK_EQ(b.p[4], 'R');
    rframe_t f;
    CHECK_EQ(decode_result(b.p + 5, b.len - 5, &f), 0);
    CHECK_EQ(f.nb, 6);
    CHECK(str_eqc(f.tier, "raw"));
    rseries_t *cpu = rframe_find(&f, "cpu");
    CHECK(cpu != NULL);
    if (cpu) {
        CHECK_EQ(cpu->scale, 10);
        CHECK_EQ(cpu->b[0].n, 2);
        CHECK_EQ(cpu->b[0].avg, 60);
        CHECK_EQ(cpu->b[1].avg, PROTO_NONE);
    }
    /* truncated payloads are rejected, never over-read */
    for (size_t cut = 0; cut < b.len - 5; cut++) {
        rframe_t g;
        if (decode_result(b.p + 5, cut, &g) == 0) rframe_free(&g);
    }
    rframe_free(&f);
    buf_free(&b);
    result_free(&res);
}

TEST(config_parse) {
    config_t c;
    config_defaults(&c);
    CHECK_EQ(config_apply(&c, "# vitals config\n"
                              "price_per_kwh = 0.55   # USD\n"
                              "baseline_watts = 25\n"
                              "style = \"btop\"\n"
                              "mem_graphs = \"split\"\n"
                              "[retention]\n"
                              "raw = \"14d\"\n"
                              "1m = 365\n"
                              "[cache]\n"
                              "ttl = \"10m\"\n"
                              "[api]\n"
                              "listen = [\"100.64.0.1:7777\", \"127.0.0.1:7778\"]\n"
                              "[hosts]\n"
                              "gpu-box = \"100.64.0.1:7777\"\n"
                              "nas = \"nas.example:7777\"\n"
                              "[plug]\n"
                              "type = \"shelly\"\n"
                              "url = \"http://192.0.2.10\"\n"),
             0);
    CHECK(c.has_price && c.price_per_kwh == 0.55);
    CHECK(c.baseline_watts == 25);
    CHECK_STR(c.style, "btop");
    CHECK_STR(c.mem_graphs, "split");
    CHECK_EQ(c.cache_ttl, 600);
    CHECK_EQ(c.tiers.raw.retention, 14 * 86400);
    CHECK_EQ(c.tiers.m1.retention, 365 * 86400);
    CHECK_EQ(c.listen.n, 2);
    if (c.listen.n == 2) CHECK_STR(c.listen.v[1], "127.0.0.1:7778");
    CHECK_EQ(c.nhosts, 2);
    if (c.nhosts == 2) CHECK_STR(c.hosts[1].name, "nas");
    CHECK_STR(c.plug.kind, "shelly");
    CHECK_EQ(config_apply(&c, "no equals sign\n"), -1);
    config_free(&c);
}

typedef struct {
    const char *k[4];
    double v[4];
} kv_t;
static bool kv_look(void *ctx, const char *name, double *out) {
    kv_t *l = ctx;
    for (int i = 0; i < 4 && l->k[i]; i++)
        if (!strcmp(l->k[i], name)) {
            *out = l->v[i];
            return true;
        }
    return false;
}

TEST(energy_wall_rules) {
    char *names[4] = {"p.pkg", "g0.pw", "g0.pl", "cpu"};
    kv_t a = {{"p.pkg", "g0.pw"}, {70, 200}};
    double w;
    method_t m;
    CHECK(energy_wall(kv_look, &a, names, 4, (eparams_t){30, 0.75}, &w, &m));
    CHECK(w > 399.999 && w < 400.001);
    CHECK_EQ(m, M_ESTIMATE);
    kv_t b = {{"p.sys", "p.cpu"}, {20, 5}};
    CHECK(energy_wall(kv_look, &b, names, 4, (eparams_t){30, 0.9}, &w, &m));
    CHECK_EQ(m, M_SYSTEM);
    kv_t none = {{0}, {0}};
    CHECK(!energy_wall(kv_look, &none, names, 4, (eparams_t){30, 0.9}, &w, &m));
    CHECK(!is_gpu_power("g0.pl") && is_gpu_power("a1.pw"));
}

TEST(durations_times_months) {
    CHECK_EQ(parse_duration("7d"), 7 * 86400);
    CHECK_EQ(parse_duration("90"), 90);
    CHECK_EQ(parse_duration("30m"), 1800);
    CHECK_EQ(parse_duration("x"), -1);
    CHECK_EQ(parse_duration("99999999999999999999d"), -1);
    int64_t t;
    CHECK(parse_time("1796600000", 0, &t) && t == 1796600000);
    CHECK(parse_time("1h", 10000, &t) && t == 6400);
    CHECK(!parse_time("yesterday", 0, &t));
    char m[8];
    month_name(1796600000, m);
    CHECK_STR(m, "2026-12");
}

TEST(json_parse_and_escape) {
    const char *s = "{\"live\":[{\"lease\":\"L1\",\"wall\":12.5,\"now\":{\"cpu\":1}}],\"done\":[],\"x\":\"a\\u00e9\\n\"}";
    jval_t v;
    CHECK_EQ(json_parse(s, strlen(s), &v), 0);
    const jval_t *live = json_get(&v, "live");
    CHECK(live && live->type == J_ARR && live->n == 1);
    if (live && live->n == 1) {
        CHECK_STR(json_str(json_get(&live->items[0], "lease")), "L1");
        CHECK(json_num(json_get(&live->items[0], "wall")) == 12.5);
    }
    CHECK_STR(json_str(json_get(&v, "x")), "a\xc3\xa9\n");
    json_free(&v);
    const char *bad[] = {"{", "[1,", "{\"a\" 1}", "\"\\u12\"", "[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[1]]]"};
    for (size_t i = 0; i < ARRAY_LEN(bad); i++) CHECK_EQ(json_parse(bad[i], strlen(bad[i]), &v), -1);
    buf_t b = {0};
    json_escape(&b, "a\"b\\\x01", 5);
    CHECK(b.len == 14 && !memcmp(b.p, "\"a\\\"b\\\\\\u0001\"", 14));
    buf_free(&b);
}

TEST(check_query_rejects_extreme_or_oversized_ranges) {
    str_t names[80];
    names[0] = str_c("cpu");
    names[1] = str_c("mem.used");
    CHECK(check_query(1800000000, 1800003600, 1, names, 2) == NULL);
    CHECK_STR(check_query(INT64_MIN, INT64_MAX, 1, names, 2), "BadRange");
    CHECK_STR(check_query(INT64_MIN, 0, UINT32_MAX, names, 2), "BadRange");
    CHECK_STR(check_query(0, INT64_MAX, UINT32_MAX, names, 2), "BadRange");
    CHECK_STR(check_query(5, 5, 1, names, 2), "BadRange");
    CHECK_STR(check_query(0, 200001, 1, names, 2), "BadRange");
    CHECK(check_query(0, 200000, 1, names, 1) == NULL);
    for (size_t i = 0; i < 80; i++) names[i] = str_c("x");
    CHECK_STR(check_query(0, 200000, 1, names, 80), "TooLarge");
    CHECK(check_query(0, 3600, 1, names, 80) == NULL);
}

TEST(hardening_helpers_match_zig) {
    CHECK_EQ(parse_duration("999999999999999999y"), -1);
    CHECK_EQ(parse_duration("9223372036854775807"), INT64_MAX);
    CHECK_EQ(parse_duration("9223372036854775808"), -1);
    CHECK_EQ(utf8_prefix("ab", 2, 5), 2);
    CHECK_EQ(utf8_prefix("a\xc3\xa9", 3, 2), 1);
    CHECK_EQ(utf8_prefix("a\xc3\xa9" "b", 4, 3), 3);
    CHECK_EQ(utf8_prefix("\xe2\x82\xac", 3, 2), 0);
    char m[8];
    month_name(INT64_MIN, m);
    CHECK_STR(m, "1970-01");
    month_name(INT64_MAX, m);
    CHECK_STR(m, "9999-12");
    char b[64];
    fmt_local(b, sizeof b, INT64_MIN);
    CHECK(strlen(b) == 16);
    fmt_local(b, sizeof b, INT64_MAX);
    CHECK(!strncmp(b, "9999-12-", 8));
}

TEST(config_numbers_out_of_range_saturate) {
    config_t c;
    config_defaults(&c);
    CHECK_EQ(config_apply(&c, "interval = 1e30\nfsync_seconds = nan\n[retention]\nraw = 999999999y\n1m = -106751991167300\n"
                             "[plug]\nchannel = -3\ninterval = inf\n"),
             0);
    CHECK_EQ(c.interval, 3600);
    CHECK_EQ(c.fsync_seconds, 1);
    CHECK_EQ(c.plug.channel, 0);
    CHECK_EQ(c.plug.interval, UINT32_MAX);
    CHECK_EQ(c.tiers.m1.retention, 0);
    CHECK(config_apply(&c, "[retention]\nraw = 999999999999999999") != 0);
    CHECK_EQ(config_apply(&c, "interval = 2.5\nfsync_seconds = 1e10\n"), 0);
    CHECK_EQ(c.interval, 2);
    CHECK_EQ(c.fsync_seconds, UINT32_MAX);
    config_free(&c);
}
