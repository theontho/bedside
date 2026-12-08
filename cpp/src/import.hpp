// `vitals import-host-telemetry DIR` (import.zig): import the archives of
// the older Python host-telemetry collector (DIR = its state directory with
// raw/, 1m/ and 15m/ holding YYYY-MM-DD.htz (xz) and .csv files).
#pragma once

#include <cstdint>
#include <expected>
#include <optional>
#include <string>
#include <string_view>
#include <vector>

#include "config.hpp"

namespace vitals::import_ht {

struct Segment {
    std::vector<std::string_view> specs;
    std::vector<std::vector<int64_t>> cols;
    [[nodiscard]] size_t rows() const { return cols.empty() ? 0 : cols[0].size(); }
};

struct Table {
    std::string_view host;
    std::vector<Segment> segments;
};

// Decompressed .htz text or live .csv text; the error is Zig's name for it
// (Corrupt, InvalidCharacter, Overflow). Views point into `text`.
std::expected<Table, std::string_view> parse_table(std::string_view text, bool archive);
// The table points into the text: a temporary would leave it dangling.
std::expected<Table, std::string_view> parse_table(std::string&& text, bool archive) = delete;

struct Target {
    std::string name;
    uint32_t scale = 1;  // 0: keep the source scale
    double mul = 1;
};
// host-telemetry metric -> vitals series (nullopt = drop).
std::optional<Target> map_name(std::string_view name);
int64_t convert(int64_t v, uint32_t from_scale, const Target& t);
uint32_t spec_scale(std::string_view spec);

struct Stats {
    size_t hours = 0, skipped = 0, raw_chunks = 0, buckets_files = 0, rows = 0;
};
// (exposed for the unit tests)
Result<> import_raw(const Config& cfg, Scratch& s, const Table& t, int64_t now, Stats& st, Batch& batch);
Result<> import_buckets(const Config& cfg, Scratch& s, const Table& t, std::span<const Tier> targets, int64_t now, Stats& st,
                        Batch& batch);

// The command: 0, or 1 after printing the error (Zig's exit codes).
int run(const Config& cfg, const std::string& src_dir);

}  // namespace vitals::import_ht
