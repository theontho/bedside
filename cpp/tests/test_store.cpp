#include <fcntl.h>
#include <unistd.h>

#include "daemon.hpp"
#include "db.hpp"
#include "proto.hpp"
#include "store.hpp"
#include "test.hpp"

using namespace vitals;

namespace {

std::string tmp_root(std::string_view tag) {
    std::string r = std::format("{}/vitals-cpp-test-{}-{}", getenv_or("TMPDIR", "/tmp"), tag, ::getpid());
    (void)mkdirp(r);
    return r;
}

void rm_tree(const std::string& root) {
    for (const char* sub : {"raw", "1m", "15m", "jobs"}) {
        const std::string d = root + "/" + sub;
        for (const auto& n : list_dir(d).value_or(std::vector<std::string>{})) ::unlink((d + "/" + n).c_str());
        ::rmdir(d.c_str());
    }
    for (const auto& n : list_dir(root).value_or(std::vector<std::string>{})) ::unlink((root + "/" + n).c_str());
    ::rmdir(root.c_str());
}

constexpr int64_t kHour = 1796594400;  // 2026-12-06 22:00 UTC

}  // namespace

TEST(store_chunk_roundtrip) {
    Scratch s;
    ChunkWriter w(s, ChunkKind::Raw, kHour, 1, 3600);
    std::vector<int64_t> a(3600, kMissing), b(3600, kMissing);
    for (size_t i = 0; i < 3600; i += 2) a[i] = static_cast<int64_t>(i % 100);
    b[5] = -3;
    const std::span<const int64_t> ca[1] = {a}, cb[1] = {b};
    CHECK(w.add("cpu", 10, ca).has_value());
    CHECK(w.add("mem.used", 1, cb).has_value());
    const std::string bytes = w.finish();
    auto cr = ChunkReader::open(bytes);
    CHECK(cr.has_value());
    if (!cr) return;
    CHECK_EQ(cr->nseries, 2u);
    CHECK_EQ(cr->start, kHour);
    std::vector<int64_t> out(3600);
    const std::span<int64_t> outs[1] = {out};
    auto e = cr->next();
    CHECK(e && e->name == "cpu" && e->scale == 10);
    CHECK(decode_entry(*e, outs, s).has_value());
    CHECK(out == a);
    e = cr->next();
    CHECK(e && e->name == "mem.used");
    CHECK(decode_entry(*e, outs, s).has_value());
    CHECK(out == b);
    CHECK(!cr->next());
    CHECK(!cr->corrupt());
    // any flipped byte fails the CRC
    std::string bad = bytes;
    bad[40] ^= 1;
    CHECK(!ChunkReader::open(bad));
    CHECK(!ChunkReader::open(bytes.substr(0, 20)));
}

TEST(store_chunk_names) {
    CHECK_EQ(parse_chunk_name("1796594400.vch").value_or(0), kHour);
    CHECK_EQ(parse_chunk_name("-5.vch").value_or(0), -5);
    CHECK(!parse_chunk_name("x.vch"));
    CHECK(!parse_chunk_name(".vch"));
    CHECK(!parse_chunk_name("123.vch.bad"));
    CHECK(!parse_chunk_name("99999999999999999999.vch"));
    CHECK_EQ(parse_chunk_name("-9223372036854775808.vch").value_or(0), INT64_MIN);
}

TEST(store_rescale_and_pick_tier) {
    CHECK_EQ(rescale(55, 10, 10), 55);
    CHECK_EQ(rescale(55, 10, 100), 550);
    CHECK_EQ(rescale(55, 0, 10), INT64_MAX);  // corrupt scale 0 saturates, no UB
    const Tiers t = tiers_default();
    const int64_t now = kHour;
    CHECK_EQ(pick_tier(t, now - 3600, 1, now).name, std::string_view("raw"));
    CHECK_EQ(pick_tier(t, now - 86400, 60, now).name, std::string_view("1m"));
    CHECK_EQ(pick_tier(t, now - 86400, 900, now).name, std::string_view("15m"));
    CHECK_EQ(pick_tier(t, now - 40 * 86400, 1, now).name, std::string_view("1m"));
}

TEST(store_rollup_and_query) {
    const std::string root = tmp_root("rollup");
    Scratch s;
    std::vector<int64_t> v(3600, kMissing);
    for (size_t i = 0; i < 3600; i++) v[i] = static_cast<int64_t>(i % 60);  // each minute: 0..59, avg 29.5 -> 30
    const RawSeries raws[1] = {{"cpu", 10, v}};
    const Tiers t = tiers_default();
    CHECK(rollup_into(s, root, t.m1, kHour, 1, raws).has_value());
    QueryResult res(std::array<std::string_view, 1>{"cpu"}, kHour, kHour + 3600, 600, "1m");
    query_files(root, t.m1, res);
    CHECK_EQ(res.nb, 6u);
    CHECK_EQ(res.series[0].scale, 10u);
    CHECK_EQ(res.series[0].aggs[0].n, 600);
    CHECK_EQ(res.series[0].aggs[0].min, 0);
    CHECK_EQ(res.series[0].aggs[0].max, 59);
    // merge again into the same chunk: buckets are overwritten, not doubled
    CHECK(rollup_into(s, root, t.m1, kHour, 1, raws).has_value());
    QueryResult res2(std::array<std::string_view, 1>{"cpu"}, kHour, kHour + 3600, 3600, "1m");
    query_files(root, t.m1, res2);
    CHECK_EQ(res2.series[0].aggs[0].n, 3600);
    // retention removes chunks that ended before now - retention
    CHECK_EQ(apply_retention(root, t.m1, kHour + 3 * 365 * 86400LL), 1u);
    rm_tree(root);
}

TEST(store_batch_changes_nothing_until_flush) {
    const std::string root = tmp_root("batch");
    const std::string ref = tmp_root("batchref");
    Scratch s;
    std::vector<int64_t> v(3600);
    for (size_t i = 0; i < 3600; i++) v[i] = static_cast<int64_t>(i);
    const RawSeries raws[1] = {{"x", 1, v}};
    const Tiers t = tiers_default();
    for (int64_t k = 0; k < 2; k++) {
        CHECK(rollup_into(s, ref, t.m1, kHour + k * 3600, 1, raws).has_value());
        CHECK(rollup_into(s, ref, t.m15, kHour + k * 3600, 1, raws).has_value());
    }
    const std::string name = std::format("{}.vch", t.m1.chunk_start(kHour));
    const std::string m1 = tier_dir(root, "1m");
    {
        // dropped without a flush: no chunk, no temp file left
        Batch b(root);
        CHECK(rollup_into(s, root, t.m1, kHour, 1, raws, &b).has_value());
        CHECK(!path_exists(m1 + "/" + name));
        CHECK(path_exists(m1 + "/.tmp-" + name));
    }
    CHECK(!path_exists(m1 + "/.tmp-" + name));
    Batch b(root);
    for (int64_t k = 0; k < 2; k++) {
        CHECK(rollup_into(s, root, t.m1, kHour + k * 3600, 1, raws, &b).has_value());
        CHECK(rollup_into(s, root, t.m15, kHour + k * 3600, 1, raws, &b).has_value());
    }
    CHECK_EQ(b.pending(), size_t{2});  // one file per tier, rewritten
    CHECK(!path_exists(m1 + "/" + name));
    CHECK(b.flush().has_value());
    CHECK_EQ(b.pending(), size_t{0});
    for (const Tier* tier : {&t.m1, &t.m15}) {
        auto got = read_chunk(tier_dir(root, tier->name), tier->chunk_start(kHour));
        auto want = read_chunk(tier_dir(ref, tier->name), tier->chunk_start(kHour));
        CHECK(got.has_value() && want.has_value() && *got == *want);
    }
    rm_tree(root);
    rm_tree(ref);
}

TEST(store_query_result_bounds) {
    // hostile ranges never overflow
    QueryResult r(std::array<std::string_view, 1>{"x"}, 0, -5, 0, "raw");
    CHECK_EQ(r.nb, 0u);
    CHECK_EQ(r.step, 1u);
    const int32_t vals[3] = {1, kNone32, 3};
    QueryResult r2(std::array<std::string_view, 1>{"x"}, 10, 13, 1, "raw");
    r2.add_raw32(0, 9, 1, vals, 1);
    CHECK_EQ(r2.series[0].aggs[0].n, 0);  // t=10 is the absent slot
    CHECK_EQ(r2.series[0].aggs[1].n, 1);
    r2.add_raw32(5, 9, 1, vals, 1);  // out-of-range series index ignored
    // Zig main "newResult saturates extreme ranges"
    QueryResult r3(std::array<std::string_view, 1>{"x"}, INT64_MAX - 10, INT64_MIN, 1, "raw");
    CHECK_EQ(r3.nb, 0u);
    QueryResult r4(std::array<std::string_view, 1>{"x"}, INT64_MAX - 10, INT64_MAX, UINT32_MAX, "raw");
    CHECK_EQ(r4.nb, 1u);
    r4.add_raw32(0, INT64_MAX - 5, UINT32_MAX, vals, 1);  // saturating slot times
    // rescale saturates and maps NaN (0 * inf) to 0
    CHECK_EQ(rescale(5, 0, 10), INT64_MAX);
    CHECK_EQ(rescale(-5, 0, 10), INT64_MIN);
    CHECK_EQ(rescale(0, 0, 10), int64_t{0});
    CHECK_EQ(rescale(INT64_MAX, 1, 1000), INT64_MAX);
    // rollup n from disk saturates
    Agg a;
    a.add_rollup(INT64_MAX, 1, 1, 1);
    a.add_rollup(INT64_MAX, 1, 1, 1);
    CHECK_EQ(a.n, INT64_MAX);
}

TEST(daemon_check_query) {
    const std::array<std::string_view, 2> names{"cpu", "mem.used"};
    CHECK(check_query(1800000000, 1800003600, 1, names) == nullptr);
    CHECK_EQ(std::string(check_query(INT64_MIN, INT64_MAX, 1, names)), std::string("BadRange"));
    CHECK_EQ(std::string(check_query(INT64_MIN, 0, UINT32_MAX, names)), std::string("BadRange"));
    CHECK_EQ(std::string(check_query(0, INT64_MAX, UINT32_MAX, names)), std::string("BadRange"));
    CHECK_EQ(std::string(check_query(5, 5, 1, names)), std::string("BadRange"));
    CHECK_EQ(std::string(check_query(0, 200001, 1, names)), std::string("BadRange"));
    CHECK(check_query(0, 200000, 1, std::span(names).first(1)) == nullptr);
    std::array<std::string_view, 80> many;
    many.fill("x");
    CHECK_EQ(std::string(check_query(0, 200000, 1, many)), std::string("TooLarge"));
    CHECK(check_query(0, 3600, 1, many) == nullptr);
}

TEST(db_append_recover_seal) {
    const std::string root = tmp_root("db");
    {
        Registry reg;
        Db db(root, tiers_default(), reg);
        db.quiet = true;
        CHECK(db.recover(kHour + 10).has_value());
        reg.add("cpu", 10);
        reg.add("mem.used", 1);
        for (int64_t t = kHour + 10; t < kHour + 110; t++) {
            const int64_t v[2] = {(t % 7) * 10, 1000 + t % 3};
            CHECK(db.append(t, v).has_value());
        }
        db.sync();
        // a torn write at the end of the WAL
        Fd fd = open_fd(root + "/wal", O_WRONLY | O_APPEND);
        CHECK((write_all(fd.get(), std::string_view("\x32\x00\x00\x00\x01\x02", 6))).has_value());
    }
    {
        Registry reg;
        Db db(root, tiers_default(), reg);
        db.quiet = true;
        CHECK(db.recover(kHour + 200).has_value());
        CHECK_EQ(reg.size(), 2u);
        CHECK_EQ(db.value_at(0, kHour + 15), (15 + kHour) % 7 * 10);
        CHECK_EQ(db.value_at(1, kHour + 109), 1000 + (kHour + 109) % 3);
        CHECK_EQ(db.value_at(1, kHour + 110), kMissing);
        const std::string_view names[2] = {"cpu", "mem.used"};
        auto res = db.query(names, kHour, kHour + 3600, 60);
        CHECK_EQ(res.series[1].aggs[0].n, 50);
        // the next hour seals the open chunk and writes rollups
        const int64_t v[2] = {5, 6};
        CHECK(db.append(kHour + 3600, v).has_value());
        CHECK_EQ(db.sealed(), 1u);
        CHECK(path_exists(std::format("{}/raw/{}.vch", root, kHour)));
        CHECK(path_exists(std::format("{}/1m/{}.vch", root, tiers_default().m1.chunk_start(kHour))));
    }
    rm_tree(root);
}

TEST(db_wal_wild_deltas_and_absurd_header) {
    const std::string root = tmp_root("walwild");
    auto rec = [](std::string& w, std::string_view p) {
        put_u32(w, static_cast<uint32_t>(p.size()));
        put_u32(w, crc32(p));
        w += p;
    };
    std::string w, p;
    put_u8(p, 'H');
    put_i64(p, kHour);
    put_u32(p, 1);
    rec(w, p);
    p.clear();
    put_u8(p, 'D');
    put_varint(p, 0);
    put_varint(p, 1);
    put_str(p, "x");
    rec(w, p);
    for (uint64_t slot = 0; slot < 3; slot++) {
        p.clear();
        put_u8(p, 'S');
        put_varint(p, slot);
        put_varint(p, 1);
        put_varint(p, UINT64_MAX - 1);  // zigzag(INT64_MAX) + 1
        rec(w, p);
    }
    CHECK(write_atomic(root, "wal", w).has_value());
    {
        Registry reg;
        Db db(root, tiers_default(), reg);
        db.quiet = true;
        CHECK(db.recover(kHour + 5).has_value());
    }
    // a header with an absurd start is ignored, not trusted
    w.clear();
    p.clear();
    put_u8(p, 'H');
    put_i64(p, INT64_MAX - 100);
    put_u32(p, 1);
    rec(w, p);
    CHECK(write_atomic(root, "wal", w).has_value());
    {
        Registry reg;
        Db db(root, tiers_default(), reg);
        db.quiet = true;
        CHECK(db.recover(kHour + 5).has_value());
        CHECK_EQ(db.open_start(), kHour);
    }
    // scale 0 in a 'D' record becomes 1 (Zig main clamps to 1..2^30)
    w.clear();
    p.clear();
    put_u8(p, 'H');
    put_i64(p, kHour);
    put_u32(p, 1);
    rec(w, p);
    p.clear();
    put_u8(p, 'D');
    put_varint(p, 0);
    put_varint(p, 0);
    put_str(p, "y");
    rec(w, p);
    p.clear();
    put_u8(p, 'S');
    put_varint(p, 3599);
    put_varint(p, 1);
    put_varint(p, 5);
    rec(w, p);
    CHECK(write_atomic(root, "wal", w).has_value());
    {
        Registry reg;
        Db db(root, tiers_default(), reg);
        db.quiet = true;
        CHECK(db.recover(kHour + 5).has_value());
        auto id = reg.find("y");
        CHECK(id.has_value());
        if (id) {
            CHECK_EQ(reg[*id].scale, 1u);
            CHECK_EQ(db.value_at(*id, kHour + 3599), int64_t{2});  // unzigzag(5 - 1)
        }
    }
    rm_tree(root);
}

TEST(proto_result_roundtrip) {
    QueryResult res(std::array<std::string_view, 2>{"cpu", "mem.used"}, 1000, 1060, 10, "raw");
    res.series[0].scale = 10;
    res.series[0].aggs[0].add_raw(55);
    res.series[0].aggs[0].add_raw(65);
    std::string b;
    encode_result(b, res);
    CHECK_EQ(le32(b.data()), b.size() - 4);
    CHECK_EQ(b[4], 'R');
    auto f = RFrame::decode(std::string_view(b).substr(5));
    CHECK(f.has_value());
    if (!f) return;
    CHECK_EQ(f->nb, 6u);
    CHECK_EQ(f->tier, std::string("raw"));
    const RSeries* s = f->find("cpu");
    CHECK(s && s->scale == 10 && s->b[0].n == 2 && s->b[0].avg == 60 && s->b[0].min == 55 && s->b[0].max == 65);
    CHECK(f->find("mem.used")->scale == 1);  // unset scale goes out as 1
    CHECK(f->find("mem.used")->b[0].min == kNone32);
    // every truncation is rejected
    for (size_t n = 0; n + 5 < b.size(); n++) CHECK(!RFrame::decode(std::string_view(b).substr(5, n)));
    auto g = RFrame::from_result(res);
    CHECK(g.find("cpu")->b[0].avg == 60);
}

TEST(proto_query_frame) {
    std::string b;
    const std::string_view names[1] = {"cpu"};
    encode_query(b, 10, 20, 2, names);
    Reader r(std::string_view(b).substr(5));
    CHECK_EQ(b[4], 'q');
    CHECK_EQ(r.i64().value_or(0), 10);
    CHECK_EQ(r.i64().value_or(0), 20);
    CHECK_EQ(r.u32().value_or(0), 2u);
    CHECK_EQ(r.u16().value_or(0), 1);
    CHECK(r.str16().value_or("") == "cpu");
}
