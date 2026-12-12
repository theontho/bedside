// Development commands: chunk re-encoding and rollup rebuilds (byte-identity
// checks against Zig), fuzzers for every decoder of untrusted input, and the
// collector benchmark.
#include "dev.hpp"

#include "util.hpp"

#if VITALS_WINDOWS
#include <direct.h>
#include <io.h>
#include <process.h>
#include <windows.h>
#else
#include <sys/resource.h>
#include <unistd.h>
#endif

#include "collect.hpp"
#include "import.hpp"
#include "xz.hpp"
#include "db.hpp"
#include "json.hpp"
#include "proto.hpp"
#include "store.hpp"

namespace vitals {

namespace {

std::pair<std::string, std::string> split_path(const std::string& p) {
    const size_t slash = p.rfind('/');
    if (slash == std::string::npos) return {".", p};
    return {slash == 0 ? "/" : p.substr(0, slash), p.substr(slash + 1)};
}

// splitmix64
struct Rng {
    uint64_t state;
    uint64_t next() {
        uint64_t z = (state += 0x9E3779B97F4A7C15ULL);
        z = (z ^ (z >> 30)) * 0xBF58476D1CE4E5B9ULL;
        z = (z ^ (z >> 27)) * 0x94D049BB133111EBULL;
        return z ^ (z >> 31);
    }
    size_t below(size_t n) { return n ? static_cast<size_t>(next() % n) : 0; }
};

// 1..8 random edits: bit flips, random/boundary bytes, insertions,
// deletions and runs of bytes >= 0x80 (long varints, huge counts).
void mutate(Rng& rng, std::string& b, size_t keep_prefix) {
    const size_t edits = 1 + rng.below(8);
    for (size_t k = 0; k < edits; k++) {
        if (b.size() <= keep_prefix + 1) break;
        const size_t pos = keep_prefix + rng.below(b.size() - keep_prefix);
        switch (rng.below(6)) {
        case 0: b[pos] = static_cast<char>(b[pos] ^ (1 << rng.below(8))); break;
        case 1: b[pos] = static_cast<char>(rng.next()); break;
        case 2: {
            static constexpr uint8_t kEdge[] = {0, 1, 0x7f, 0x80, 0xff, 0xfe};
            b[pos] = static_cast<char>(kEdge[rng.below(sizeof kEdge)]);
            break;
        }
        case 3: {
            std::string ins(1 + rng.below(8), '\0');
            for (auto& c : ins) c = static_cast<char>(rng.next());
            b.insert(pos, ins);
            break;
        }
        case 4: b.erase(pos, 1 + rng.below(8)); break;
        default: {
            const size_t n = 1 + rng.below(10);
            for (size_t i = 0; i < n && pos + i < b.size(); i++) b[pos + i] = static_cast<char>(0x80 | rng.next());
        }
        }
    }
}

void remove_tree_files(const std::string& root) {
    for (const char* sub : {"raw", "1m", "15m"}) {
        const std::string d = tier_dir(root, sub);
        for (const auto& n : list_dir(d).value_or(std::vector<std::string>{}))
#if VITALS_WINDOWS
            ::_unlink((d + "/" + n).c_str());
        ::_rmdir(d.c_str());
#else
            ::unlink((d + "/" + n).c_str());
        ::rmdir(d.c_str());
#endif
    }
    for (const auto& n : list_dir(root).value_or(std::vector<std::string>{}))
#if VITALS_WINDOWS
        ::_unlink((root + "/" + n).c_str());
    ::_rmdir(root.c_str());
#else
        ::unlink((root + "/" + n).c_str());
    ::rmdir(root.c_str());
#endif
}

// Decode every series of a chunk; false when anything is malformed.
bool decode_all(std::string_view data, Scratch& s, std::vector<int64_t>& cols) {
    auto cr = ChunkReader::open(data);
    if (!cr) return false;
    while (auto e = cr->next()) {
        cols.resize(size_t{cr->slots} * e->ncols);
        std::span<int64_t> outs[4];
        for (size_t k = 0; k < e->ncols; k++) outs[k] = std::span<int64_t>(cols).subspan(k * cr->slots, cr->slots);
        if (!decode_entry(*e, std::span(outs, e->ncols), s)) return false;
    }
    return !cr->corrupt();
}

}  // namespace

// decode IN and re-encode it to OUT; report whether the bytes are identical
int dev_recode(const std::string& in, const std::string& outp) {
    auto data = read_file(in, size_t{256} << 20);
    if (!data) {
        eprint("vitals: cannot read {}\n", in);
        return 1;
    }
    auto cr = ChunkReader::open(*data);
    if (!cr) {
        eprint("vitals: {}: Corrupt\n", in);
        return 1;
    }
    Scratch s;
    ChunkWriter w(s, cr->kind, cr->start, cr->interval, cr->slots);
    std::vector<int64_t> cols(size_t{cr->slots} * 4);
    std::span<int64_t> outs[4];
    std::array<std::span<const int64_t>, 4> couts;
    for (size_t k = 0; k < 4; k++) couts[k] = outs[k] = std::span<int64_t>(cols).subspan(k * cr->slots, cr->slots);
    bool ok = true;
    while (auto e = cr->next()) {
        if (!decode_entry(*e, std::span(outs, e->ncols), s) || !w.add(e->name, e->scale, std::span(couts.data(), e->ncols))) {
            ok = false;
            break;
        }
    }
    if (!ok || cr->corrupt()) {
        eprint("vitals: {}: Corrupt\n", in);
        return 1;
    }
    const std::string bytes = w.finish();
    auto [dir, name] = split_path(outp);
    if (auto rc = write_atomic(dir, name, bytes); !rc) {
        eprint("vitals: {}\n", rc.error().msg);
        return 1;
    }
    const bool same = bytes == *data;
    out("{}: {} -> {} bytes, {}\n", in, data->size(), bytes.size(), same ? "identical" : "DIFFERENT");
    out_flush();
    return same ? 0 : 3;
}

// Re-derive the 1m and 15m tiers of SRC from its raw chunks into DST.
int dev_rebuild_rollups(Config& cfg, const std::string& src, const std::string& dst) {
    const std::string rdir = tier_dir(src, "raw");
    Scratch s;
    size_t done = 0;
    for (int64_t start : list_chunks(rdir)) {
        auto data = read_chunk(rdir, start);
        if (!data) continue;
        auto cr = ChunkReader::open(*data);
        if (!cr || cr->kind != ChunkKind::Raw || !sane_time(cr->start)) continue;
        std::vector<std::vector<int64_t>> vals;
        std::vector<RawSeries> raws;
        std::vector<std::string_view> names;
        std::vector<uint32_t> scales;
        while (auto e = cr->next()) {
            std::vector<int64_t> v(cr->slots);
            const std::span<int64_t> one[1] = {v};
            if (!decode_entry(*e, one, s)) continue;
            vals.push_back(std::move(v));
            names.push_back(e->name);
            scales.push_back(e->scale);
        }
        for (size_t i = 0; i < vals.size(); i++) raws.push_back({names[i], scales[i], vals[i]});
        (void)rollup_into(s, dst, cfg.tiers.m1, cr->start, cr->interval, raws);
        (void)rollup_into(s, dst, cfg.tiers.m15, cr->start, cr->interval, raws);
        done++;
    }
    out("rolled up {} raw chunks into {}\n", done, dst);
    out_flush();
    return 0;
}

// ------------------------------------------------------------------ fuzzing

int dev_fuzz_chunks(const std::optional<std::string>& from, const std::optional<std::string>& outdir, uint64_t iters, uint64_t seed) {
    if (!from) {
        eprint("usage: vitals fuzz-chunks --from DATA [--out DIR] [-n N] [--seed S]\n");
        return 2;
    }
    Rng rng{seed};
    struct Seed {
        std::string data;
        std::string_view tier;
    };
    std::vector<Seed> seeds;
    static constexpr std::string_view kTiers[3] = {"raw", "1m", "15m"};
    for (auto t : kTiers) {
        const std::string dir = tier_dir(*from, t);
        const auto starts = list_chunks(dir);
        for (size_t i = starts.size() > 4 ? starts.size() - 4 : 0; i < starts.size(); i++)
            if (auto d = read_chunk(dir, starts[i])) seeds.push_back({std::move(*d), t});
    }
    if (seeds.empty()) {
        eprint("vitals: no chunks under {}\n", *from);
        return 1;
    }
    if (outdir)
        for (auto t : kTiers) (void)mkdirp(tier_dir(*outdir, t));
    size_t decoded = 0, rejected = 0;
    Scratch s;
    std::vector<int64_t> cols;
    std::string b;
    for (uint64_t it = 0; it < iters; it++) {
        const Seed& sd = seeds[rng.below(seeds.size())];
        b = sd.data;
        if (b.size() < 8) continue;
        b.resize(b.size() - 4);
        mutate(rng, b, rng.below(4) == 0 ? 0 : 4);
        put_u32(b, crc32(b));
        if (decode_all(b, s, cols)) decoded++;
        else rejected++;
        if (outdir) {
            // unique names near the seed data's time, so range queries that
            // filter by file name still reach the (header-timed) slots
            (void)write_atomic(tier_dir(*outdir, sd.tier), std::format("{}.vch", 1796000000ULL + it * 60ULL), b);
        }
    }
    out("{} mutations: {} decoded, {} rejected, 0 crashes\n", iters, decoded, rejected);
    if (outdir) {
        // query every tier of the corpus in-process too
        const Tiers tt = tiers_default();
        const std::string_view names[3] = {"cpu", "mem.used", "load1"};
        for (const Tier* t : {&tt.raw, &tt.m1, &tt.m15}) {
            QueryResult res(names, 1796000000, 1796000000 + static_cast<int64_t>(iters) * 60 + 30 * 86400, 600, t->name);
            query_files(*outdir, *t, res);
        }
        out_write("queried the corpus: ok\n");
    }
    out_flush();
    return 0;
}

namespace {

void wal_rec(std::string& w, std::string_view p) {
    put_u32(w, static_cast<uint32_t>(p.size()));
    put_u32(w, crc32(p));
    w.append(p);
}

}  // namespace

// WAL replay with CRC-valid mutated records (wild deltas, bad ids, huge counts).
int dev_fuzz_wal(uint64_t iters, uint64_t seed) {
    Rng rng{seed};
#if VITALS_WINDOWS
    const std::string root = std::format("{}/vitals-cpp-fuzzwal-{}", getenv_or("TEMP", "."), ::_getpid());
#else
    const std::string root = std::format("{}/vitals-cpp-fuzzwal-{}", getenv_or("TMPDIR", "/tmp"), ::getpid());
#endif
    size_t recovered = 0;
    const int64_t hour = 1796594400;
    for (uint64_t it = 0; it < iters; it++) {
        (void)mkdirp(root);
        std::string w, p;
        put_u8(p, 'H');
        put_i64(p, hour);
        put_u32(p, 1);
        wal_rec(w, p);
        const size_t nser = 1 + rng.below(6);
        for (size_t i = 0; i < nser; i++) {
            p.clear();
            put_u8(p, 'D');
            put_varint(p, i);
            put_varint(p, 1 + rng.below(100));
            put_str(p, std::format("s{}", i));
            wal_rec(w, p);
        }
        const size_t nsamp = 1 + rng.below(20);
        for (size_t k = 0; k < nsamp; k++) {
            p.clear();
            put_u8(p, 'S');
            put_varint(p, rng.below(4000));
            put_varint(p, nser);
            for (size_t i = 0; i < nser; i++) {
                switch (rng.below(4)) {
                case 0: put_varint(p, 0); break;
                case 1: put_varint(p, 1 + rng.below(100)); break;
                default: put_varint(p, rng.next());  // wild deltas
                }
            }
            // sometimes mutate the payload itself (the CRC is computed after)
            if (rng.below(3) == 0) mutate(rng, p, 1);
            wal_rec(w, p);
        }
        if (rng.below(4) == 0) {
            put_u32(w, 50);  // a torn tail
            put_u8(w, 1);
        }
        (void)write_atomic(root, "wal", w);
        {
            Registry reg;
            Db db(root, tiers_default(), reg);
            db.quiet = true;
            if (db.recover(hour + 4 * 3600)) recovered++;
            // the recovered hour was sealed: query it back through every tier
            const std::string_view names[2] = {"s0", "s1"};
            (void)db.query(names, hour, hour + 3600, 60);
        }
        remove_tree_files(root);
    }
    out("{} WAL replays: {} recovered, 0 crashes\n", iters, recovered);
    out_flush();
    return 0;
}

int dev_fuzz_parsers(uint64_t iters, uint64_t seed) {
    Rng rng{seed};
    // seeds: a real-looking 'R' payload, a config file, a jobs JSON document
    std::string frame;
    {
        const std::string_view names[2] = {"cpu", "mem.used"};
        QueryResult res(names, 1000, 1600, 60, "raw");
        res.series[0].scale = 10;
        res.series[0].aggs[0].add_raw(55);
        res.series[1].aggs[3].add_raw(-7);
        encode_result(frame, res);
        frame.erase(0, 5);  // payload only
    }
    const std::string cfg_text =
        "# vitals config\nprice_per_kwh = 0.55   # USD\nbaseline_watts = 25\nstyle = \"btop\"\n[retention]\nraw = \"14d\"\n1m = 365\n"
        "[cache]\nttl = \"10m\"\n[api]\nlisten = [\"100.64.0.1:7777\", \"127.0.0.1:7778\"]\n[hosts]\ngpu-box = \"100.64.0.1:7777\"\n"
        "[plug]\ntype = \"shelly\"\nurl = \"http://192.0.2.10\"\nchannel = 1\ninterval = 5\n";
    const std::string json_text =
        R"({"live":[{"lease":"a1","label":"build \"x\"","as":"agent","wall":12.5,"res_cores":4,"cores_avg":1.5e0,"end":null}],)"
        R"("done":[{"lease":"b2","label":"tést😀","e_wh":-3.25,"mem_peak":1e9,"nested":[[[{}]]],"ok":true}]})";
    size_t ok[3] = {0, 0, 0};
    std::string b;
    for (uint64_t it = 0; it < iters; it++) {
        const size_t which = it % 3;
        b = which == 0 ? frame : which == 1 ? cfg_text : json_text;
        mutate(rng, b, 0);
        if (which == 0) {
            if (auto f = RFrame::decode(b)) {
                ok[0]++;
                for (const auto& s : f->series) (void)f->find(s.name);
            }
        } else if (which == 1) {
            Config c;
            if (c.apply(b)) ok[1]++;
            c.finish();
        } else if (auto j = Json::parse(b)) {
            ok[2]++;
            std::string esc;
            json_escape(esc, j->get("live") ? j->get("live")->as_str() : b);
        }
    }
    out("{} parser inputs: {} frames, {} configs, {} JSON documents accepted, 0 crashes\n", iters, ok[0], ok[1], ok[2]);
    out_flush();
    return 0;
}

int dev_fuzz_xz(const std::optional<std::string>& from, uint64_t iters, uint64_t seed) {
    Rng rng{seed};
    // seeds: small archives with each check (python lzma, xz) plus the .htz
    // files of --from DIR (a host-telemetry tier directory)
    std::vector<std::string> seeds;
    seeds.emplace_back(
        "\xfd\x37\x7a\x58\x5a\x00\x00\x01\x69\x22\xde\x36\x02\x00\x21\x01\x16\x00\x00\x00\x74\x2f\xe5\xa3\xe0\x01\x49\x00\x69\x5d\x00\x11\x9a\x0a\x83\x10\x45\x4a\xa1\xc6\x89\x4a\x95\x11\x3d\x85\x39\xaa\xa2\x27\x52\x3e\x3b\x15\x07\x0d\x22\x45\xcd\x16\x8a\x9b\x31\x09\x4e\x18\x1c\x9b\xe3\x0c\xa6\xb6\xf3\x2c\x84\x31\xce\xaf\xf0\x81\xcb\x95\x98\x6c\xc1\x86\x32\x0b\x42\x72\xdd\x91\x3e\x54\x16\xb8\x3b\xb6\x99\xa0"
        "\xa0\x16\xea\x44\x0e\x47\x75\x1c\x83\x17\xd7\x1c\x61\x17\x37\x66\xac\x5d\x71\x1d\x25\xfb\xf8\x37\x31\x02\x99\x7a\x8e\x97\xfb\xe9\x0c\x62\xc0\x00\x00\x00\x00\x00\x18\x89\x1b\xca\x00\x01\x81\x01\xca\x02\x00\x00\x1c\xe0\xad\x31\x3e\x30\x0d\x8b\x02\x00\x00\x00\x00\x01\x59\x5a",
        168);
    // CRC64, SHA-256 and a three-block archive (the Zig reference's xz test)
    for (std::string_view h : {
             "fd377a585a000004e6d6b446020021010c0000008f98419c0100332368743120686f73743d740a23636f6c7320742c6370752f31300a23726f777320320a313739363630303030302c310a312c320a0024ee4bd575fd57cf00014c349741fe5d1fb6f37d010000000004595a",
             "fd377a585a00000ae1fb0ca1020021010c0000008f98419c0100332368743120686f73743d740a23636f6c7320742c6370752f31300a23726f777320320a313739363630303030302c310a312c320a00e3255f241603f5ab22c31c19e6df8378469f924aa5d522ca8636ab701fd3238e000164343defa300189b4b9a01000000000a595a",
             "fd377a585a0000016922de3602c0181421010c004b1b06240100132368743120686f73743d740a23636f6c7320742c009265731d02c0181421010c004b1b06240100136370752f31300a23726f777320320a3137393636001d99075002c0100c21010c006545c59801000b30303030302c310a312c320a008ea8777d000328142814200c1997cec83e300d8b020000000001595a",
         }) {
        std::string x;
        for (size_t i = 0; i + 1 < h.size(); i += 2) {
            auto nib = [](char c) { return c <= '9' ? c - '0' : c - 'a' + 10; };
            x += static_cast<char>(nib(h[i]) * 16 + nib(h[i + 1]));
        }
        seeds.push_back(std::move(x));
    }
    if (from)
        if (auto names = list_dir(*from))
            for (const std::string& n : *names)
                if (n.ends_with(".htz"))
                    if (auto d = read_file(*from + "/" + n, size_t{4} << 20)) seeds.push_back(std::move(*d));
    size_t ok = 0, tables = 0;
    std::string b;
    for (uint64_t it = 0; it < iters; it++) {
        b = seeds[it % seeds.size()];
        // half the inputs keep the stream and block headers (24 bytes) so
        // the LZMA2 data and the index are what gets exercised
        mutate(rng, b, rng.below(2) == 0 ? 24 : 0);
        if (rng.below(8) == 0) b.resize(rng.below(b.size() + 1));
        auto x = xz_decode(b);
        if (!x) continue;
        ok++;
        if (import_ht::parse_table(*x, true)) tables++;
    }
    out("{} xz inputs from {} seeds: {} decoded, {} parsed as archives, 0 crashes\n", iters, seeds.size(), ok, tables);
    out_flush();
    return 0;
}

int dev_bench_sample(size_t n, unsigned pause_ms) {
    Registry reg;
    auto col = make_collector(reg);
    if (!col) {
        eprint("vitals: {}\n", col.error().msg);
        return 1;
    }
    Sample s;
    s.reset(reg.size(), now_s());
    (void)(*col)->sample(s);
    (*col)->profile(true, 0);
    const uint64_t t0 = mono_ns();
#if VITALS_WINDOWS
    auto proc_cpu_us = []() -> int64_t {
        FILETIME c{}, e{}, k{}, u{};
        ::GetProcessTimes(::GetCurrentProcess(), &c, &e, &k, &u);
        const uint64_t kt = (uint64_t{k.dwHighDateTime} << 32) | k.dwLowDateTime;
        const uint64_t ut = (uint64_t{u.dwHighDateTime} << 32) | u.dwLowDateTime;
        return static_cast<int64_t>((kt + ut) / 10);
    };
    const int64_t cpu0 = proc_cpu_us();
    for (size_t i = 0; i < n; i++) {
        sleep_ms(pause_ms);
        s.reset(reg.size(), now_s());
        (void)(*col)->sample(s);
    }
    const uint64_t el = mono_ns() - t0 - uint64_t{n} * pause_ms * 1000000ULL;
    const int64_t cpu_us = proc_cpu_us() - cpu0;
#else
    rusage r0{}, r1{};
    ::getrusage(RUSAGE_SELF, &r0);
    for (size_t i = 0; i < n; i++) {
        sleep_ms(pause_ms);
        s.reset(reg.size(), now_s());
        (void)(*col)->sample(s);
    }
    const uint64_t el = mono_ns() - t0 - uint64_t{n} * pause_ms * 1000000ULL;
    ::getrusage(RUSAGE_SELF, &r1);
    const int64_t cpu_us = (int64_t{r1.ru_utime.tv_sec} - r0.ru_utime.tv_sec + r1.ru_stime.tv_sec - r0.ru_stime.tv_sec) * 1000000 +
                           (r1.ru_utime.tv_usec - r0.ru_utime.tv_usec) + (r1.ru_stime.tv_usec - r0.ru_stime.tv_usec);
#endif
    out("{} series, {} samples, avg {} us/sample wall, {} us/sample CPU\n", reg.size(), n, n ? el / n / 1000 : 0,
        n ? div_floor(cpu_us, static_cast<int64_t>(n)) : 0);
    (*col)->profile(false, n);
    for (size_t i = 0; i < reg.size(); i++) {
        const int64_t v = s.get(static_cast<uint32_t>(i));
        if (v == kMissing) out("{}=-  ", reg[i].name);
        else out("{}={}/{}  ", reg[i].name, v, reg[i].scale);
    }
    out_write("\n");
    out_flush();
    return 0;
}

}  // namespace vitals
