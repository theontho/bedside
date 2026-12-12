// import-host-telemetry (import.zig): see import.hpp.
//
// - raw rows become raw chunks (when within raw retention) and are rolled
//   up into the 1m and 15m tiers exactly as live data would be;
// - for days without raw files, 1m archives are merged into the 1m and 15m
//   tiers, and 15m archives into the 15m tier (min is unknown there and is
//   stored as the average);
// - hours that vitals already has a raw chunk for, and the current hour, are
//   skipped, so existing data always wins. The daemon must not be running
//   (the data directory lock is taken).
#include "import.hpp"

#include <fcntl.h>
#if !VITALS_WINDOWS
#include <sys/file.h>
#endif

#include <algorithm>
#include <array>
#include <cerrno>
#include <cmath>

#include "codec.hpp"
#include "store.hpp"
#include "xz.hpp"

namespace vitals::import_ht {

namespace {

// Zig's std.fmt.parseInt(T, s, 10): optional sign, '_' between digits.
template <class T>
std::expected<T, std::string_view> zig_int(std::string_view s) {
    if (s.empty()) return std::unexpected("InvalidCharacter");
    bool neg = false;
    if (s[0] == '+' || s[0] == '-') {
        neg = s[0] == '-';
        s.remove_prefix(1);
    }
    if (s.empty() || s.front() == '_' || s.back() == '_') return std::unexpected("InvalidCharacter");
    T acc = 0;
    for (char c : s) {
        if (c == '_') continue;
        if (c < '0' || c > '9') return std::unexpected("InvalidCharacter");
        const T d = static_cast<T>(c - '0');
        T m = 0;
        if (__builtin_mul_overflow(acc, T{10}, &m)) return std::unexpected("Overflow");
        if (neg ? __builtin_sub_overflow(m, d, &acc) : __builtin_add_overflow(m, d, &acc)) return std::unexpected("Overflow");
    }
    return acc;
}

std::string_view spec_name(std::string_view spec) { return spec.substr(0, std::min(spec.find('/'), spec.size())); }

// Timestamps an archive may hold: 1970 to about 2514.
constexpr int64_t kMaxImportTime = int64_t{1} << 34;

std::string_view trim_chars(std::string_view s, std::string_view set) {
    while (!s.empty() && set.find(s.front()) != std::string_view::npos) s.remove_prefix(1);
    while (!s.empty() && set.find(s.back()) != std::string_view::npos) s.remove_suffix(1);
    return s;
}

// Zig error names for the file errors the import reports.
std::string_view errno_name(int e) {
    switch (e) {
    case ENOENT: return "FileNotFound";
    case EACCES:
    case EPERM: return "AccessDenied";
    case EISDIR: return "IsDir";
    case EFBIG: return "FileTooBig";
    case ENOMEM: return "SystemResources";
    case ENOTDIR: return "NotDir";
    case ELOOP: return "SymLinkLoop";
    case ENAMETOOLONG: return "NameTooLong";
    default: return "Unexpected";
    }
}

struct Mapped {
    Target tgt;
    uint32_t from_scale = 1;
};

std::vector<std::optional<Mapped>> map_segment(const Segment& sg) {
    std::vector<std::optional<Mapped>> m(sg.specs.size());
    for (size_t i = 0; i < sg.specs.size(); i++) {
        const std::string_view name = spec_name(sg.specs[i]);
        if (i == 0 || name == "n" || name.ends_with("~max")) continue;
        auto tgt = map_name(name);
        if (!tgt) continue;
        m[i] = Mapped{std::move(*tgt), spec_scale(sg.specs[i])};
    }
    return m;
}

}  // namespace

uint32_t spec_scale(std::string_view spec) {
    const size_t i = spec.find('/');
    if (i == std::string_view::npos) return 1;
    // "x/0" would write chunks with scale 0
    auto v = zig_int<uint32_t>(spec.substr(i + 1));
    return std::max<uint32_t>(1, v.value_or(1));
}

std::expected<Table, std::string_view> parse_table(std::string_view text, bool archive) {
    Table t;
    Split lines(text, '\n');
    Segment* cur = nullptr;
    while (auto line_o = lines.next()) {
        const std::string_view line = *line_o;
        if (line.empty()) continue;
        if (line[0] == '#') {
            if (line.starts_with("#ht1")) {
                Split w(line, ' ');
                while (auto word = w.next())
                    if (word->starts_with("host=")) t.host = word->substr(5);
            } else if (line.starts_with("#cols ")) {
                Segment sg;
                Split it(line.substr(6), ',');
                while (auto sp = it.next()) sg.specs.push_back(*sp);
                sg.cols.resize(sg.specs.size());
                t.segments.push_back(std::move(sg));
                cur = &t.segments.back();
                if (archive) {
                    auto rl = lines.next();
                    if (!rl || !rl->starts_with("#rows ")) return std::unexpected("Corrupt");
                    auto nrows = zig_int<uint64_t>(trim_chars(rl->substr(6), " \r"));
                    if (!nrows) return std::unexpected(nrows.error());
                    for (auto& col : cur->cols) {
                        auto cl = lines.next();
                        if (!cl) return std::unexpected("Corrupt");
                        // Zig allocates nrows values first; growing as the
                        // fields come gives the same result without trusting
                        // the count (a line has at most size + 1 fields)
                        col.clear();
                        col.reserve(static_cast<size_t>(std::min<uint64_t>(*nrows, cl->size() + 1)));
                        int64_t prev = 0;
                        if (*nrows > 0) {
                            Split f(*cl, ',');
                            while (auto field = f.next()) {
                                if (col.size() >= *nrows) return std::unexpected("Corrupt");
                                if (field->empty()) {
                                    col.push_back(kMissing);
                                } else {
                                    auto delta = zig_int<int64_t>(*field);
                                    if (!delta) return std::unexpected(delta.error());
                                    if (__builtin_add_overflow(prev, *delta, &prev)) return std::unexpected("Corrupt");
                                    col.push_back(prev);
                                }
                            }
                        }
                        if (col.size() != *nrows) return std::unexpected("Corrupt");
                    }
                }
            }
            continue;
        }
        if (archive) continue;
        // live CSV row; a torn last line has the wrong field count
        if (cur == nullptr) continue;
        std::array<int64_t, 512> vals{};
        size_t n = 0;
        bool ok = true;
        Split f(line, ',');
        while (auto field = f.next()) {
            if (n >= vals.size()) {
                ok = false;
                break;
            }
            if (field->empty()) {
                vals[n] = kMissing;
            } else {
                auto v = zig_int<int64_t>(*field);
                if (!v) {
                    ok = false;
                    break;
                }
                vals[n] = *v;
            }
            n++;
        }
        if (!ok || n != cur->specs.size() || vals[0] == kMissing) continue;
        for (size_t i = 0; i < cur->cols.size(); i++) cur->cols[i].push_back(vals[i]);
    }
    for (const Segment& sg : t.segments)
        if (!sg.cols.empty())
            for (int64_t ts : sg.cols[0])
                if (ts < 0 || ts >= kMaxImportTime) return std::unexpected("Corrupt");
    return t;
}

std::optional<Target> map_name(std::string_view name) {
    struct Fixed {
        std::string_view from, to;
        uint32_t scale;
    };
    static constexpr Fixed fixed[] = {
        {"cpu", "cpu", 10},       {"usr", "cpu.usr", 1},       {"sys", "cpu.sys", 1},       {"iow", "cpu.iow", 1},
        {"nic", "cpu.nice", 1},   {"load1", "load1", 100},     {"run", "procs.run", 1},     {"blk", "procs.blk", 1},
        {"forks", "forks", 1},    {"mused", "mem.used", 1},    {"mavail", "mem.avail", 1},  {"mcache", "mem.cache", 1},
        {"swap", "swap.used", 1}, {"zorig", "zram.orig", 1},   {"zmem", "zram.mem", 1},     {"arc", "arc.size", 1},
        {"therm", "thermal", 1},  {"batt", "batt", 1},         {"ac", "ac", 1},             {"procs", "procs", 1},
    };
    for (const Fixed& f : fixed)
        if (name == f.from) return Target{std::string(f.to), f.scale, 1};
    // exact stall time (ms per s) -> % of time stalled
    if (name.starts_with("st.")) {
        std::string_view rest = name.substr(3);
        const bool full = rest.ends_with("f");
        const std::string_view base = full ? rest.substr(0, rest.size() - 1) : rest;
        return Target{std::format("psi.{}{}", base, full ? ".f" : ""), 1, 0.1};
    }
    if (name.starts_with("psi.")) return std::nullopt;  // avg10 windows: vitals keeps exact totals
    if (name.starts_with("ag.") || name.starts_with("t.")) return Target{std::string(name), 1, 1};
    if ((name.starts_with("d.") && !name.ends_with(".io")) || name.starts_with("n.")) return Target{std::string(name), 1, 1};
    if (name == "p.in" || name == "p.batt") return Target{std::format("ht.{}", name), 10, 1};
    if (name.starts_with("p.")) return Target{std::string(name), 10, 1};
    if (name.size() > 3 && name[0] == 'g' && name[1] >= '0' && name[1] <= '9')
        return Target{std::string(name), name.ends_with(".pw") ? 10u : 1u, 1};
    return Target{std::format("ht.{}", name), 0, 1};  // 0 = keep source scale
}

int64_t convert(int64_t v, uint32_t from_scale, const Target& t) {
    const uint32_t scale = t.scale == 0 ? from_scale : t.scale;
    if (scale == from_scale && t.mul == 1) return v;
    const double real = static_cast<double>(v) / static_cast<double>(std::max<uint32_t>(from_scale, 1)) * t.mul;
    return f2i(real * static_cast<double>(scale));
}

Result<> import_raw(const Config& cfg, Scratch& s, const Table& t, int64_t now, Stats& st, Batch& batch) {
    const int64_t iv = cfg.tiers.raw.interval;
    const size_t slots = cfg.tiers.raw.slots();
    int64_t lo = INT64_MAX, hi = INT64_MIN;
    for (const Segment& sg : t.segments)
        if (sg.rows() > 0) {
            lo = std::min(lo, sg.cols[0].front());
            hi = std::max(hi, sg.cols[0].back());
        }
    if (lo > hi) return {};
    std::vector<std::vector<std::optional<Mapped>>> maps;
    for (const Segment& sg : t.segments) maps.push_back(map_segment(sg));
    std::vector<size_t> cursor(t.segments.size(), 0);
    const std::string raw_dir = tier_dir(cfg.data_dir, "raw");
    if (auto r = mkdirp(raw_dir); !r) return r;
    struct Hour {
        std::string_view name;
        uint32_t scale;
        std::vector<int64_t> vals;
    };
    for (int64_t h = lo - mod_floor(lo, 3600); h <= hi; h += 3600) {
        if (h + 3600 > now - mod_floor(now, 3600)) break;  // never the current hour
        const bool exists = path_exists(batch.path(raw_dir, std::format("{}.vch", h)));
        std::vector<Hour> raws;
        bool any = false;
        for (size_t si = 0; si < t.segments.size(); si++) {
            const Segment& sg = t.segments[si];
            const std::vector<int64_t>& times = sg.cols[0];
            size_t r = cursor[si];
            while (r < times.size() && times[r] < h) r++;
            const size_t first = r;
            while (r < times.size() && times[r] < h + 3600) r++;
            cursor[si] = r;
            if (r == first || exists) continue;
            for (size_t ci = 0; ci < maps[si].size(); ci++) {
                const auto& mp = maps[si][ci];
                if (!mp) continue;
                const uint32_t scale = mp->tgt.scale == 0 ? mp->from_scale : mp->tgt.scale;
                Hour* slot_vals = nullptr;
                for (Hour& rs : raws)
                    if (rs.name == mp->tgt.name) slot_vals = &rs;
                if (slot_vals == nullptr) {
                    raws.push_back(Hour{mp->tgt.name, scale, std::vector<int64_t>(slots, kMissing)});
                    slot_vals = &raws.back();
                }
                for (size_t row = first; row < r; row++) {
                    const int64_t v = sg.cols[ci][row];
                    if (v == kMissing) continue;
                    // rows out of time order can fall before the hour: skipped
                    const int64_t slot_i = div_floor(times[row] - h, iv);
                    if (slot_i < 0 || slot_i >= static_cast<int64_t>(slots)) continue;
                    slot_vals->vals[static_cast<size_t>(slot_i)] = convert(v, mp->from_scale, mp->tgt);
                    any = true;
                }
            }
        }
        if (exists) {
            st.skipped++;
            continue;
        }
        if (!any) continue;
        st.hours++;
        std::vector<RawSeries> rs;
        for (const Hour& x : raws) rs.push_back(RawSeries{x.name, x.scale, x.vals});
        if (h + 3600 > now - cfg.tiers.raw.retention) {
            ChunkWriter w(s, ChunkKind::Raw, h, static_cast<uint32_t>(iv), static_cast<uint32_t>(slots));
            for (const RawSeries& x : rs) {
                const std::array<std::span<const int64_t>, 1> cols = {x.vals};
                if (auto e = w.add(x.name, x.scale, cols); !e) return e;
            }
            if (auto e = batch.write(raw_dir, std::format("{}.vch", h), w.finish()); !e) return e;
            st.raw_chunks++;
        }
        for (const Tier* tier : {&cfg.tiers.m1, &cfg.tiers.m15}) {
            if (h + 3600 <= now - tier->retention) continue;
            if (auto e = rollup_into(s, cfg.data_dir, *tier, h, static_cast<uint32_t>(iv), rs, &batch); !e) return e;
        }
        if (batch.pending() >= Batch::kLimit)
            if (auto e = batch.flush(); !e) return e;
    }
    return {};
}

Result<> import_buckets(const Config& cfg, Scratch& s, const Table& t, std::span<const Tier> targets, int64_t now, Stats& st,
                        Batch& batch) {
    std::vector<BucketSeries> list;
    for (const Segment& sg : t.segments) {
        const size_t rows = sg.rows();
        if (rows == 0) continue;
        const std::vector<int64_t>& times = sg.cols[0];
        // bucket width from the timestamps (60 or 900)
        int64_t width = 0;
        for (size_t r = 1; r < rows; r++) {
            const int64_t d = times[r] - times[r - 1];
            if (d > 0 && (width == 0 || d < width)) width = d;
        }
        if (width <= 0) width = mod_floor(times[0], 900) == 0 ? 900 : 60;
        // buckets wider than the 15m tier's chunk cannot be merged anywhere
        if (width > 7 * 86400) continue;
        const int64_t start = times[0];
        // rows out of time order: those before the first row are skipped, and
        // a segment whose last row is before its first has no span
        const int64_t span_i = div_floor(times[rows - 1] - start, width) + 1;
        if (span_i <= 0) continue;
        const auto span = static_cast<size_t>(span_i);
        const std::vector<int64_t>* n_col = nullptr;
        for (size_t i = 0; i < sg.specs.size(); i++)
            if (spec_name(sg.specs[i]) == "n") n_col = &sg.cols[i];
        const auto m = map_segment(sg);
        for (size_t ci = 0; ci < m.size(); ci++) {
            if (!m[ci]) continue;
            const Mapped& mp = *m[ci];
            // matching ~max column
            const std::vector<int64_t>* max_col = nullptr;
            const std::string_view base = spec_name(sg.specs[ci]);
            for (size_t k = 0; k < sg.specs.size(); k++) {
                const std::string_view nm = spec_name(sg.specs[k]);
                if (nm.size() == base.size() + 4 && nm.starts_with(base) && nm.ends_with("~max")) max_col = &sg.cols[k];
            }
            BucketSeries bs;
            bs.n.assign(span, 0);
            bs.avg.assign(span, 0);
            bs.max.assign(span, 0);
            bool any = false;
            for (size_t r = 0; r < rows; r++) {
                const int64_t v = sg.cols[ci][r];
                if (v == kMissing) continue;
                const int64_t b_i = div_floor(times[r] - start, width);
                if (b_i < 0 || b_i >= span_i) continue;
                const auto b = static_cast<size_t>(b_i);
                const int64_t cnt = n_col != nullptr ? ((*n_col)[r] == kMissing ? 1 : (*n_col)[r]) : 1;
                bs.n[b] = std::max<int64_t>(cnt, 1);
                bs.avg[b] = convert(v, mp.from_scale, mp.tgt);
                const int64_t mv = max_col != nullptr ? ((*max_col)[r] == kMissing ? v : (*max_col)[r]) : v;
                bs.max[b] = convert(mv, mp.from_scale, mp.tgt);
                any = true;
            }
            if (!any) continue;
            bs.name = mp.tgt.name;
            bs.scale = mp.tgt.scale == 0 ? mp.from_scale : mp.tgt.scale;
            bs.start = start;
            bs.interval = static_cast<uint32_t>(width);
            bs.min = bs.avg;  // min is unknown: stored as the average
            list.push_back(std::move(bs));
        }
    }
    for (const Tier& tier : targets) {
        // skip data past this tier's retention
        if (list.empty()) break;
        if (list[0].start + 86400 <= now - tier.retention) continue;
        if (mod_floor(static_cast<int64_t>(tier.interval), static_cast<int64_t>(list[0].interval)) != 0) continue;
        if (auto e = merge_buckets(s, cfg.data_dir, tier, list, &batch); !e) return e;
    }
    st.buckets_files++;
    return {};
}

int run(const Config& cfg, const std::string& src_dir) {
    auto fail_with = [](const Error& e) {
        eprint("vitals: {}\n", e.code != 0 ? std::string(errno_name(e.code)) : e.msg);
        return 1;
    };
    if (auto r = mkdirp(cfg.data_dir); !r) return fail_with(r.error());
    Fd lock = open_fd(cfg.data_dir + "/lock", O_RDWR | O_CREAT, 0600);
    if (!lock) return fail_with(Error{errno, ""});
    if (!lock_file_nb(lock.get())) {
        eprint("vitals: the daemon is using {}; stop it first (or import into another --data directory)\n", cfg.data_dir);
        return 1;
    }
    Scratch scratch;
    // Files are written without syncs and made durable together (see
    // Batch); on an error the unflushed ones are dropped.
    Batch batch(cfg.data_dir);
    Stats st;
    std::vector<std::string> raw_days, m1_days;
    const int64_t now = now_s();
    const std::string me = hostname_short();
    for (std::string_view tier_name : {"raw", "1m", "15m"}) {
        const std::string dir = std::format("{}/{}", src_dir, tier_name);
        std::vector<std::string> files;
        if (auto names = list_dir(dir))
            for (std::string& name : *names)
                if (name.size() == 14 && (name.ends_with(".htz") || name.ends_with(".csv"))) files.push_back(std::move(name));
        std::sort(files.begin(), files.end());
        for (const std::string& name : files) {
            const std::string day = name.substr(0, 10);
            if (tier_name != "raw") {
                bool covered = std::ranges::find(raw_days, day) != raw_days.end();
                if (tier_name == "15m") covered = covered || std::ranges::find(m1_days, day) != m1_days.end();
                if (covered) continue;
            }
            const std::string path = std::format("{}/{}", dir, name);
            auto blob = read_file(path, size_t{1} << 30);
            if (!blob) {
                out_write(std::format("{}: {}\n", path, errno_name(blob.error().code)));
                continue;
            }
            const bool archive = name.ends_with(".htz");
            std::string text;
            if (archive) {
                auto x = xz_decode(*blob);
                if (!x) {
                    out_write(std::format("{}: {}\n", path, x.error()));
                    continue;
                }
                text = std::move(*x);
            } else {
                text = std::move(*blob);
            }
            auto table = parse_table(text, archive);
            if (!table) {
                out_write(std::format("{}: {}\n", path, table.error()));
                continue;
            }
            if (!table->host.empty() && table->host != me)
                out_write(std::format("note: {} was recorded on host '{}', importing into this host's data\n", name, table->host));
            size_t nrows = 0;
            for (const Segment& sg : table->segments) nrows += sg.rows();
            st.rows += nrows;
            Result<> r;
            if (tier_name == "raw") {
                raw_days.push_back(day);
                r = import_raw(cfg, scratch, *table, now, st, batch);
            } else {
                if (tier_name == "1m") m1_days.push_back(day);
                const std::array<Tier, 2> both = {cfg.tiers.m1, cfg.tiers.m15};
                const std::span<const Tier> targets =
                    tier_name == "1m" ? std::span<const Tier>(both) : std::span<const Tier>(both).subspan(1);
                r = import_buckets(cfg, scratch, *table, targets, now, st, batch);
            }
            if (r && batch.pending() >= Batch::kLimit) r = batch.flush();
            if (!r) {
                out_flush();
                return fail_with(r.error());
            }
            out_write(std::format("{}/{}: {} rows\n", tier_name, name, nrows));
        }
    }
    if (auto r = batch.flush(); !r) {
        out_flush();
        return fail_with(r.error());
    }
    out_write(std::format("imported {} rows: {} raw hours ({} raw chunks written, {} hours skipped because vitals already has "
                          "them), {} rollup-only files\n",
                          st.rows, st.hours, st.raw_chunks, st.skipped, st.buckets_files));
    out_flush();
    return 0;
}

}  // namespace vitals::import_ht
