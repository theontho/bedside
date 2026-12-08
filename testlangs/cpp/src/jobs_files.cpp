// Job files shared by the tracker and the reports (port of the file half of
// jobs.zig): agent-coord's lease array, .vjs block encoding and reading.
#include <algorithm>

#include "jobs.hpp"

namespace vitals {

const std::array<std::string_view, kJobsNSeries> kJobsSeriesNames = {"cpu",     "cpu.sys", "mem",  "io.r", "io.w", "psi.cpu",
                                                                     "psi.mem", "psi.io",  "vram", "sm",   "w"};
const std::array<uint32_t, kJobsNSeries> kJobsSeriesScales = {100, 100, 1, 1, 1, 1, 1, 1, 1, 1, 10};

std::optional<std::string_view> jobs_leases_slice(std::string_view data) {
    const size_t at = data.find("\"leases\"");
    if (at == std::string_view::npos) return std::nullopt;
    size_t i = at + 8;
    while (i < data.size() && data[i] != '[') {
        const char ch = data[i];
        if (ch != ' ' && ch != ':' && ch != '\n' && ch != '\t' && ch != '\r') return std::nullopt;
        i++;
    }
    const size_t start = i;
    size_t depth = 0;
    bool in_str = false;
    for (; i < data.size(); i++) {
        const char ch = data[i];
        if (in_str) {
            if (ch == '\\') i++;
            else if (ch == '"') in_str = false;
            continue;
        }
        if (ch == '"') {
            in_str = true;
        } else if (ch == '[' || ch == '{') {
            depth++;
        } else if (ch == ']' || ch == '}') {
            if (depth == 0) return std::nullopt;
            if (--depth == 0) return data.substr(start, i + 1 - start);
        }
    }
    return std::nullopt;
}

void jobs_encode_block(std::string& out, Scratch& s, std::string_view lease, std::string_view unit, int64_t start,
                       const JobBlock& block) {
    put_str(out, lease);
    put_str(out, unit);
    put_i64(out, start);
    put_u32(out, kJobsInterval);
    put_u32(out, kJobsBlockSlots);
    put_varint(out, kJobsNSeries);
    std::array<int64_t, kJobsBlockSlots> v64{};
    for (size_t k = 0; k < kJobsNSeries; k++) {
        put_str(out, kJobsSeriesNames[k]);
        put_varint(out, kJobsSeriesScales[k]);
        for (size_t i = 0; i < kJobsBlockSlots; i++) v64[i] = block[k][i] == kNone32 ? kMissing : block[k][i];
        (void)encode_column(s, out, v64);  // i32 values always fit
    }
}

namespace {

// Next frame (u32 len, u32 crc, payload); stops at the first torn or bad one.
std::optional<std::string_view> frame_next(Reader& r) {
    auto n = r.u32();
    auto crc = n ? r.u32() : std::nullopt;
    if (!crc || *n > r.rest()) return std::nullopt;
    auto p = r.take(*n);
    if (!p || crc32(*p) != *crc) return std::nullopt;
    return p;
}

}  // namespace

void jobs_read_series(const std::string& dir, std::string_view key, int64_t start_hint, QueryResult& res) {
    int64_t lo = INT64_MAX, hi = INT64_MIN;
    std::vector<int64_t> days;
    for (const auto& name : list_dir(dir).value_or(std::vector<std::string>{})) {
        if (!name.ends_with(".vjs")) continue;
        auto d = parse_i64(std::string_view(name).substr(0, name.size() - 4));
        if (!d || !sane_time(*d)) continue;
        if (start_hint > 0 && *d + 86400 < start_hint) continue;
        days.push_back(*d);
    }
    std::ranges::sort(days);
    constexpr int64_t kBlockSecs = int64_t{kJobsBlockSlots} * kJobsInterval;
    std::vector<std::string> blocks;  // matching payloads
    for (int64_t d : days) {
        auto data = read_file(std::format("{}/{}.vjs", dir, d), size_t{1} << 30);
        if (!data) continue;
        Reader fr(*data);
        while (auto payload = frame_next(fr)) {
            Reader r(*payload);
            auto lease = r.str();
            auto unit = lease ? r.str() : std::nullopt;
            if (!unit) continue;
            if (*lease != key && *unit != key) continue;
            auto st = r.i64();
            // a CRC-valid block with an absurd start would overflow below
            if (!st || !sane_time(*st)) continue;
            lo = std::min(lo, *st);
            hi = std::max(hi, *st + kBlockSecs);
            blocks.emplace_back(*payload);
        }
    }
    if (start_hint > 0 && sane_time(start_hint)) {
        lo = std::min(lo, start_hint - mod_floor(start_hint, kJobsInterval));
        hi = std::max(hi, now_s() + int64_t{kJobsInterval});
    }
    if (lo > hi) {
        lo = 0;
        hi = kJobsInterval;
    }
    // keep at most ~4000 buckets
    const int64_t span = hi - lo;
    int64_t step = std::max<int64_t>(div_floor(span + 3999, 4000), kJobsInterval);
    step = std::min<int64_t>(step, int64_t{UINT32_MAX} - kJobsInterval);
    const auto aligned = static_cast<uint32_t>(step + (kJobsInterval - step % kJobsInterval) % kJobsInterval);
    std::array<std::string_view, kJobsNSeries> names{};
    std::ranges::copy(kJobsSeriesNames, names.begin());
    res = QueryResult(names, lo, hi, aligned, "job");
    for (size_t k = 0; k < kJobsNSeries; k++) res.series[k].scale = kJobsSeriesScales[k];
    Scratch scratch;
    std::array<int64_t, kJobsBlockSlots> col{};
    for (const auto& payload : blocks) {
        Reader r(payload);
        auto lease = r.str();
        auto unit = lease ? r.str() : std::nullopt;
        auto st = unit ? r.i64() : std::nullopt;
        auto iv = st ? r.u32() : std::nullopt;
        auto n = iv ? r.u32() : std::nullopt;
        if (!n || *n != kJobsBlockSlots || *iv != kJobsInterval) continue;
        auto ns = r.varint();
        if (!ns) continue;
        for (uint64_t k = 0; k < *ns; k++) {
            auto name = r.str();
            auto scale = name ? r.varint() : std::nullopt;
            if (!scale) break;
            if (!decode_column(r, col, scratch)) break;
            if (*scale == 0 || *scale > UINT32_MAX) continue;
            for (size_t s = 0; s < kJobsNSeries; s++)
                if (*name == kJobsSeriesNames[s]) res.add_raw64(s, *st, *iv, col, static_cast<uint32_t>(*scale));
        }
    }
}

}  // namespace vitals
