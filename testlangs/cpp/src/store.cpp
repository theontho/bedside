// Chunk files, rollup tiers, retention and range queries (docs/FORMAT.md).
#include "store.hpp"

#include <algorithm>
#include <fcntl.h>
#if VITALS_WINDOWS
#include <io.h>
#else
#include <unistd.h>
#endif

namespace vitals {

Tiers tiers_default() {
    return Tiers{
        .raw = {"raw", 1, 3600, 30LL * 86400},
        .m1 = {"1m", 60, 86400, 2LL * 365 * 86400},
        .m15 = {"15m", 900, 7 * 86400, 10LL * 365 * 86400},
    };
}

// ------------------------------------------------------------------ writer

ChunkWriter::ChunkWriter(Scratch& s, ChunkKind kind, int64_t start, uint32_t interval, uint32_t slots)
    : scratch_(s), slots_(slots), ncols_(kind == ChunkKind::Raw ? 1 : 4) {
    out_.append(kChunkMagic);
    put_u16(out_, kChunkVersion);
    put_u8(out_, static_cast<uint8_t>(kind));
    put_u8(out_, 0);
    put_i64(out_, start);
    put_u32(out_, interval);
    put_u32(out_, slots);
    put_u32(out_, 0);  // series count, patched by finish()
}

Result<> ChunkWriter::add(std::string_view name, uint32_t scale, std::span<const std::span<const int64_t>> cols) {
    body_.clear();
    for (size_t k = 0; k < ncols_; k++) {
        if (k >= cols.size() || cols[k].size() != slots_) return fail("BadColumn");
        if (auto e = encode_column(scratch_, body_, cols[k]); !e) return e;
    }
    put_str(out_, name);
    put_varint(out_, scale);
    put_u8(out_, ncols_);
    put_varint(out_, body_.size());
    out_.append(body_);
    nseries_++;
    return {};
}

std::string ChunkWriter::finish() {
    wr_le32(out_.data() + 24, nseries_);
    put_u32(out_, crc32(out_));
    return std::move(out_);
}

// ------------------------------------------------------------------ reader

Result<ChunkReader> ChunkReader::open(std::string_view data) {
    if (data.size() < kChunkHeaderLen + 4 || !data.starts_with(kChunkMagic)) return fail("Corrupt");
    if (crc32(data.substr(0, data.size() - 4)) != le32(data.data() + data.size() - 4)) return fail("Corrupt");
    ChunkReader cr;
    Reader r(data.substr(0, data.size() - 4));
    r.take(4);
    auto ver = r.u16();
    auto kind = r.u8();
    auto res = r.u8();
    auto start = r.i64();
    auto interval = r.u32();
    auto slots = r.u32();
    auto nseries = r.u32();
    if (!ver || *ver != kChunkVersion || !kind || *kind > 1 || !res || !start || !interval || !slots || !nseries)
        return fail("Corrupt");
    if (*interval == 0 || *slots == 0 || *slots > (1u << 20)) return fail("Corrupt");
    cr.kind = static_cast<ChunkKind>(*kind);
    cr.start = *start;
    cr.interval = *interval;
    cr.slots = *slots;
    cr.nseries = *nseries;
    cr.r_ = r;
    return cr;
}

std::optional<ChunkEntry> ChunkReader::next() {
    if (corrupt_ || seen_ >= nseries) return std::nullopt;
    auto name = r_.str();
    auto scale = name ? r_.varint() : std::nullopt;
    auto ncols = scale ? r_.u8() : std::nullopt;
    auto blen = ncols ? r_.varint() : std::nullopt;
    auto body = blen && *blen <= r_.rest() ? r_.take(static_cast<size_t>(*blen)) : std::nullopt;
    if (!body) {
        corrupt_ = true;
        return std::nullopt;
    }
    seen_++;
    if (*ncols != (kind == ChunkKind::Raw ? 1 : 4)) {
        corrupt_ = true;
        return std::nullopt;
    }
    return ChunkEntry{*name, static_cast<uint32_t>(std::min<uint64_t>(*scale, UINT32_MAX)), *ncols, *body};
}

Result<> decode_entry(const ChunkEntry& e, std::span<const std::span<int64_t>> outs, Scratch& s) {
    Reader r(e.body);
    for (size_t k = 0; k < e.ncols; k++) {
        if (k >= outs.size()) return fail("Corrupt");
        if (auto rc = decode_column(r, outs[k], s); !rc) return rc;
    }
    return {};
}

// ------------------------------------------------------------------ files

std::string tier_dir(const std::string& root, std::string_view tier) { return std::format("{}/{}", root, tier); }

std::optional<int64_t> parse_chunk_name(std::string_view name) {
    if (!name.ends_with(".vch")) return std::nullopt;
    name.remove_suffix(4);
    bool neg = false;
    if (!name.empty() && (name[0] == '-' || name[0] == '+')) {
        neg = name[0] == '-';
        name.remove_prefix(1);
    }
    if (name.empty()) return std::nullopt;
    uint64_t v = 0;
    const uint64_t lim = uint64_t{INT64_MAX} + (neg ? 1 : 0);
    for (char c : name) {
        if (c < '0' || c > '9') return std::nullopt;
        if (v > (lim - static_cast<uint64_t>(c - '0')) / 10) return std::nullopt;
        v = v * 10 + static_cast<uint64_t>(c - '0');
    }
    return neg ? static_cast<int64_t>(0 - v) : static_cast<int64_t>(v);
}

std::vector<int64_t> list_chunks(const std::string& dir) {
    std::vector<int64_t> v;
    if (auto names = list_dir(dir))
        for (auto& n : *names)
            if (auto s = parse_chunk_name(n)) v.push_back(*s);
    std::ranges::sort(v);
    return v;
}

static std::string chunk_path(const std::string& dir, int64_t start) { return std::format("{}/{}.vch", dir, start); }

Result<std::string> read_chunk(const std::string& dir, int64_t start) { return read_file(chunk_path(dir, start), size_t{256} << 20); }

void preserve_corrupt(const std::string& dir, int64_t start) {
    std::string a = chunk_path(dir, start);
    std::string b = a + ".bad";
    (void)rename_replace(a, b);
}

size_t apply_retention(const std::string& root, const Tier& t, int64_t now) {
    std::string dir = tier_dir(root, t.name);
    size_t removed = 0;
    for (int64_t s : list_chunks(dir)) {
        if (sat_add(s, t.chunk_secs) <= sat_sub(now, t.retention)) {
#if VITALS_WINDOWS
            ::_unlink(chunk_path(dir, s).c_str());
#else
            ::unlink(chunk_path(dir, s).c_str());
#endif
            removed++;
        }
    }
    return removed;
}

int64_t rescale(int64_t v, uint32_t from, uint32_t to) {
    if (from == to) return v;
    // from == 0 (a corrupt chunk) gives +-inf, which f2i saturates
    return f2i(static_cast<double>(v) * static_cast<double>(to) / static_cast<double>(from));
}

// ------------------------------------------------------------------ rollups

namespace {

__int128 div_floor128(__int128 a, __int128 b) {
    __int128 q = a / b;
    if ((a % b != 0) && (a < 0)) q--;
    return q;
}

// Overwrite the buckets covered by the raw window with n/min/avg/max.
void bucketize(std::span<int64_t> const cols[4], size_t slots, int64_t cstart, uint32_t interval, std::span<const int64_t> vals,
               int64_t raw_start, uint32_t raw_interval, uint32_t to_scale, uint32_t from_scale) {
    size_t i = 0;
    const size_t nvals = vals.size();
    while (i < nvals) {
        const int64_t t = raw_start + static_cast<int64_t>(i) * raw_interval;
        const int64_t bi = div_floor(t - cstart, interval);
        const int64_t bend = cstart + (bi + 1) * interval;
        int64_t n = 0, lo = INT64_MAX, hi = INT64_MIN;
        __int128 sum = 0;
        while (i < nvals && raw_start + static_cast<int64_t>(i) * raw_interval < bend) {
            const int64_t v = vals[i++];
            if (v == kMissing) continue;
            n++;
            lo = std::min(lo, v);
            hi = std::max(hi, v);
            sum += v;
        }
        if (bi < 0 || bi >= static_cast<int64_t>(slots)) continue;
        if (n == 0) continue;  // keep whatever an earlier merge stored
        const auto avg = static_cast<int64_t>(div_floor128(sum * 2 + n, static_cast<__int128>(2) * n));
        const auto b = static_cast<size_t>(bi);
        cols[kColN][b] = n;
        cols[kColMin][b] = rescale(lo, from_scale, to_scale);
        cols[kColAvg][b] = rescale(avg, from_scale, to_scale);
        cols[kColMax][b] = rescale(hi, from_scale, to_scale);
    }
}

}  // namespace

// ------------------------------------------------------------------ batch

Batch::~Batch() {
    for (const auto& [d, n] : pending_) {
#if VITALS_WINDOWS
        ::_unlink((d + "/.tmp-" + n).c_str());
#else
        ::unlink((d + "/.tmp-" + n).c_str());
#endif
    }
}

bool Batch::find(const std::string& dir, const std::string& name) const {
    return std::ranges::find(pending_, std::pair{dir, name}) != pending_.end();
}

std::string Batch::path(const std::string& dir, const std::string& name) const {
    return find(dir, name) ? dir + "/.tmp-" + name : dir + "/" + name;
}

Result<> Batch::write(const std::string& dir, const std::string& name, std::string_view data) {
    if (!find(dir, name)) pending_.emplace_back(dir, name);
    const std::string tmp = dir + "/.tmp-" + name;
    Fd fd = open_fd(tmp, O_WRONLY | O_CREAT | O_TRUNC, 0600);
    if (!fd) return fail_errno(tmp);
    return write_all(fd.get(), data);
}

Result<> Batch::flush() {
    if (pending_.empty()) return {};
    const std::string raw_dir = tier_dir(root_, "raw");
    for (const auto& [d, n] : pending_) {
        const std::string tmp = d + "/.tmp-" + n;
#if VITALS_WINDOWS
        Fd fd = open_fd(tmp, O_RDWR);
#else
        Fd fd = open_fd(tmp, O_RDONLY);
#endif
        if (!fd) return fail_errno(tmp);
        if (fsync_full(fd.get()) != 0) return fail_errno("fsync " + tmp);
    }
    fsync_dir(root_);  // tier directories this import created
    for (bool raw : {false, true}) {
        for (const auto& [d, n] : pending_) {
            if ((d == raw_dir) != raw) continue;
            const std::string fin = d + "/" + n;
            if (auto rc = rename_replace(d + "/.tmp-" + n, fin); !rc) return rc;
        }
        for (size_t i = 0; i < pending_.size(); i++) {
            const std::string& d = pending_[i].first;
            if ((d == raw_dir) != raw) continue;
            bool seen = false;
            for (size_t k = 0; k < i && !seen; k++) seen = pending_[k].first == d;
            if (!seen) fsync_dir(d);
        }
    }
    pending_.clear();
    return {};
}

namespace {

Result<> write_chunk(Batch* batch, const std::string& dir, const std::string& name, std::string_view data) {
    return batch ? batch->write(dir, name, data) : write_atomic(dir, name, data);
}

Result<std::string> read_chunk_in(Batch* batch, const std::string& dir, int64_t start) {
    if (!batch) return read_chunk(dir, start);
    return read_file(batch->path(dir, std::format("{}.vch", start)), size_t{256} << 20);
}

}  // namespace

Result<> rollup_into(Scratch& s, const std::string& root, const Tier& tier, int64_t raw_start, uint32_t raw_interval,
                     std::span<const RawSeries> raw, Batch* batch) {
    if (!sane_time(raw_start) || raw_interval == 0) return fail("BadRange");
    const std::string dir = tier_dir(root, tier.name);
    (void)mkdirp(dir);
    const int64_t cstart = tier.chunk_start(raw_start);
    const uint32_t slots = tier.slots();
    std::string old_data;
    std::optional<ChunkReader> old;
    if (auto d = read_chunk_in(batch, dir, cstart)) {
        old_data = std::move(*d);
        auto cr = ChunkReader::open(old_data);
        if (!cr || cr->slots != slots || cr->interval != tier.interval || cr->start != cstart || cr->kind != ChunkKind::Rollup)
            preserve_corrupt(dir, cstart);
        else
            old = *cr;
    }
    ChunkWriter w(s, ChunkKind::Rollup, cstart, tier.interval, slots);
    std::vector<int64_t> colbuf(4 * size_t{slots}, kMissing);
    std::span<int64_t> cols[4];
    for (size_t k = 0; k < 4; k++) cols[k] = std::span<int64_t>(colbuf).subspan(k * slots, slots);
    std::array<std::span<const int64_t>, 4> ccols;
    for (size_t k = 0; k < 4; k++) ccols[k] = cols[k];
    std::vector<bool> used(raw.size(), false);
    Result<> rc;
    if (old) {
        while (auto e = old->next()) {
            if (!decode_entry(*e, cols, s)) continue;
            for (size_t i = 0; i < raw.size(); i++) {
                if (!used[i] && raw[i].name == e->name) {
                    used[i] = true;
                    bucketize(cols, slots, cstart, tier.interval, raw[i].vals, raw_start, raw_interval, e->scale, raw[i].scale);
                    break;
                }
            }
            if (auto r = w.add(e->name, e->scale, ccols); !r) rc = r;
        }
    }
    for (size_t i = 0; i < raw.size(); i++) {
        if (used[i]) continue;
        if (std::ranges::none_of(raw[i].vals, [](int64_t v) { return v != kMissing; })) continue;
        std::ranges::fill(colbuf, kMissing);
        bucketize(cols, slots, cstart, tier.interval, raw[i].vals, raw_start, raw_interval, raw[i].scale, raw[i].scale);
        if (auto r = w.add(raw[i].name, raw[i].scale, ccols); !r) rc = r;
    }
    std::string bytes = w.finish();
    if (!rc) return rc;
    return write_chunk(batch, dir, std::format("{}.vch", cstart), bytes);
}

namespace {

// Fold bs into the rollup columns of the chunk at cstart, replacing every
// bucket it has data for; whether any bucket received data.
bool combine(std::span<int64_t> const cols[4], std::vector<double>& sums, std::vector<bool>& hit, size_t slots,
             int64_t cstart, uint32_t interval, const BucketSeries& bs, uint32_t to_scale) {
    const int64_t cend = cstart + static_cast<int64_t>(slots) * interval;
    std::fill(sums.begin(), sums.end(), 0.0);
    std::fill(hit.begin(), hit.end(), false);
    bool touched = false;
    if (!sane_time(bs.start)) return false;
    for (size_t i = 0; i < bs.n.size(); i++) {
        const int64_t n = bs.n[i];
        if (n <= 0) continue;
        const int64_t t = bs.start + static_cast<int64_t>(i) * bs.interval;
        if (t < cstart || t >= cend) continue;
        const auto b = static_cast<size_t>(div_floor(t - cstart, interval));
        if (!hit[b]) {
            hit[b] = true;
            cols[kColN][b] = 0;
            cols[kColMin][b] = INT64_MAX;
            cols[kColMax][b] = INT64_MIN;
        }
        cols[kColN][b] = sat_add(cols[kColN][b], n);
        cols[kColMin][b] = std::min(cols[kColMin][b], rescale(bs.min[i], bs.scale, to_scale));
        cols[kColMax][b] = std::max(cols[kColMax][b], rescale(bs.max[i], bs.scale, to_scale));
        sums[b] += static_cast<double>(rescale(bs.avg[i], bs.scale, to_scale)) * static_cast<double>(n);
        touched = true;
    }
    for (size_t b = 0; b < slots; b++)
        if (hit[b]) cols[kColAvg][b] = f2i(sums[b] / static_cast<double>(cols[kColN][b]));
    return touched;
}

}  // namespace

Result<> merge_buckets(Scratch& s, const std::string& root, const Tier& tier, std::span<const BucketSeries> in,
                       Batch* batch) {
    if (in.empty()) return {};
    const std::string dir = tier_dir(root, tier.name);
    if (auto r = mkdirp(dir); !r) return r;
    int64_t lo = INT64_MAX, hi = INT64_MIN;
    for (const BucketSeries& bs : in) {
        if (bs.n.empty() || !sane_time(bs.start)) continue;
        lo = std::min(lo, tier.chunk_start(bs.start));
        hi = std::max(hi, tier.chunk_start(sat_add(bs.start, sat_mul(static_cast<int64_t>(bs.n.size() - 1), bs.interval))));
    }
    if (lo > hi) return {};
    const uint32_t slots = tier.slots();
    std::vector<int64_t> colbuf(4 * size_t{slots}, kMissing);
    std::span<int64_t> cols[4];
    for (size_t k = 0; k < 4; k++) cols[k] = std::span<int64_t>(colbuf).subspan(k * slots, slots);
    std::array<std::span<const int64_t>, 4> ccols;
    for (size_t k = 0; k < 4; k++) ccols[k] = cols[k];
    std::vector<double> sums(slots);
    std::vector<bool> hit(slots), used(in.size());
    for (int64_t cstart = lo; cstart <= hi; cstart += tier.chunk_secs) {
        std::string old_data;
        std::optional<ChunkReader> old;
        if (auto d = read_chunk_in(batch, dir, cstart)) {
            old_data = std::move(*d);
            auto cr = ChunkReader::open(old_data);
            if (!cr || cr->slots != slots || cr->interval != tier.interval || cr->start != cstart || cr->kind != ChunkKind::Rollup)
                preserve_corrupt(dir, cstart);
            else
                old = *cr;
        }
        ChunkWriter w(s, ChunkKind::Rollup, cstart, tier.interval, slots);
        std::fill(used.begin(), used.end(), false);
        bool any = false;
        if (old) {
            while (auto e = old->next()) {
                if (!decode_entry(*e, cols, s)) continue;
                for (size_t i = 0; i < in.size(); i++)
                    if (!used[i] && in[i].name == e->name) {
                        used[i] = true;
                        combine(cols, sums, hit, slots, cstart, tier.interval, in[i], e->scale);
                    }
                if (auto r = w.add(e->name, e->scale, ccols); !r) return r;
                any = true;
            }
        }
        for (size_t i = 0; i < in.size(); i++) {
            if (used[i]) continue;
            std::ranges::fill(colbuf, kMissing);
            if (!combine(cols, sums, hit, slots, cstart, tier.interval, in[i], in[i].scale)) continue;
            if (auto r = w.add(in[i].name, in[i].scale, ccols); !r) return r;
            any = true;
        }
        if (!any) continue;
        if (auto r = write_chunk(batch, dir, std::format("{}.vch", cstart), w.finish()); !r) return r;
    }
    return {};
}

// ------------------------------------------------------------------ queries

void Agg::add_raw(int64_t v) {
    n++;
    min = std::min(min, v);
    max = std::max(max, v);
    sum += static_cast<double>(v);
}

void Agg::add_rollup(int64_t cnt, int64_t lo, int64_t mean, int64_t hi) {
    n = sat_add(n, cnt);  // n comes from disk
    min = std::min(min, lo);
    max = std::max(max, hi);
    sum += static_cast<double>(mean) * static_cast<double>(cnt);
}

QueryResult::QueryResult(std::span<const std::string_view> names, int64_t start_, int64_t end, uint32_t step_, std::string_view tier_)
    : start(start_), step(step_ < 1 ? 1 : step_), tier(tier_) {
    int64_t span = sat_sub(end, start_);
    if (span < 0) span = 0;
    // saturating: start and end may come from a client or the command line
    nb = static_cast<size_t>(span / step + (span % step != 0));
    series.reserve(names.size());
    for (auto n : names) series.push_back(SeriesResult{std::string(n), 0, std::vector<Agg>(nb)});
}

SeriesResult* QueryResult::find(std::string_view name) {
    for (auto& s : series)
        if (s.name == name) return &s;
    return nullptr;
}

void QueryResult::add_raw32(size_t si, int64_t st, uint32_t interval, std::span<const int32_t> vals, uint32_t scale) {
    if (si >= series.size()) return;
    SeriesResult& s = series[si];
    if (s.scale == 0) s.scale = scale;
    for (size_t i = 0; i < vals.size(); i++) {
        if (vals[i] == kNone32) continue;
        const int64_t t = sat_add(st, sat_mul(static_cast<int64_t>(i), interval));
        if (t < start) continue;
        int64_t off = 0;
        if (__builtin_sub_overflow(t, start, &off)) continue;
        const int64_t b = div_floor(off, step);
        if (b >= static_cast<int64_t>(nb)) continue;
        s.aggs[static_cast<size_t>(b)].add_raw(rescale(vals[i], scale, s.scale));
    }
}

void QueryResult::add_raw64(size_t si, int64_t st, uint32_t interval, std::span<const int64_t> vals, uint32_t scale) {
    if (si >= series.size()) return;
    SeriesResult& s = series[si];
    if (s.scale == 0) s.scale = scale;
    for (size_t i = 0; i < vals.size(); i++) {
        if (vals[i] == kMissing || vals[i] == kNone32) continue;
        const int64_t t = sat_add(st, sat_mul(static_cast<int64_t>(i), interval));
        if (t < start) continue;
        int64_t off = 0;
        if (__builtin_sub_overflow(t, start, &off)) continue;
        const int64_t b = div_floor(off, step);
        if (b >= static_cast<int64_t>(nb)) continue;
        s.aggs[static_cast<size_t>(b)].add_raw(rescale(vals[i], scale, s.scale));
    }
}

Tier pick_tier(const Tiers& tiers, int64_t start, uint32_t step, int64_t now) {
    const Tier all[3] = {tiers.raw, tiers.m1, tiers.m15};
    for (int i = 2; i >= 0; i--)
        if (all[i].interval <= step && start >= sat_sub(now, all[i].retention)) return all[i];
    for (const auto& t : all)
        if (start >= sat_sub(now, t.retention)) return t;
    return tiers.m15;
}

void query_files(const std::string& root, const Tier& tier, QueryResult& res) {
    const std::string dir = tier_dir(root, tier.name);
    const int64_t end = sat_add(res.start, sat_mul(static_cast<int64_t>(res.nb), res.step));
    Scratch scratch;
    std::vector<int64_t> cols;
    for (int64_t s : list_chunks(dir)) {
        if (s >= end || sat_add(s, tier.chunk_secs) <= res.start) continue;
        auto data = read_chunk(dir, s);
        if (!data) continue;
        auto cr = ChunkReader::open(*data);
        if (!cr) continue;
        // a header start far from the file name would overflow slot times
        // (Zig panics there); such a chunk cannot hold sane data
        if (!sane_time(cr->start)) continue;
        const size_t slots = cr->slots;
        while (auto e = cr->next()) {
            SeriesResult* sr = res.find(e->name);
            if (!sr) continue;
            if (cols.size() < slots * 4) cols.resize(slots * 4);
            std::span<int64_t> outs[4];
            for (size_t k = 0; k < 4; k++) outs[k] = std::span<int64_t>(cols).subspan(k * slots, slots);
            if (!decode_entry(*e, outs, scratch)) continue;
            if (sr->scale == 0) sr->scale = e->scale;
            for (size_t i = 0; i < slots; i++) {
                const int64_t t = cr->start + static_cast<int64_t>(i) * cr->interval;
                if (t < res.start || t >= end) continue;
                const auto b = static_cast<size_t>(div_floor(t - res.start, res.step));
                if (cr->kind == ChunkKind::Raw) {
                    const int64_t v = outs[0][i];
                    if (v == kMissing) continue;
                    sr->aggs[b].add_raw(rescale(v, e->scale, sr->scale));
                } else {
                    const int64_t n = outs[kColN][i];
                    if (n == kMissing || n <= 0) continue;
                    sr->aggs[b].add_rollup(n, rescale(outs[kColMin][i], e->scale, sr->scale),
                                           rescale(outs[kColAvg][i], e->scale, sr->scale),
                                           rescale(outs[kColMax][i], e->scale, sr->scale));
                }
            }
        }
    }
}

}  // namespace vitals
