// Chunk files, rollup tiers, retention and range queries (docs/FORMAT.md).
// Interface shared by the daemon, the CLI reports and the job tracker.
#pragma once

#include <string>
#include <string_view>
#include <vector>

#include "codec.hpp"
#include "util.hpp"

namespace vitals {

inline constexpr std::string_view kChunkMagic = "VTLC";
inline constexpr uint8_t kChunkVersion = 1;
inline constexpr size_t kChunkHeaderLen = 28;
enum class ChunkKind : uint8_t { Raw = 0, Rollup = 1 };
enum Col : size_t { kColN = 0, kColMin = 1, kColAvg = 2, kColMax = 3 };

struct Tier {
    std::string_view name;  // "raw", "1m", "15m" (static storage)
    uint32_t interval = 1;  // seconds per slot
    uint32_t chunk_secs = 3600;
    int64_t retention = 0;  // seconds
    [[nodiscard]] uint32_t slots() const { return chunk_secs / interval; }
    [[nodiscard]] int64_t chunk_start(int64_t ts) const { return ts - mod_floor(ts, chunk_secs); }
};

struct Tiers {
    Tier raw, m1, m15;
};
Tiers tiers_default();

// ------------------------------------------------------------------ writer

class ChunkWriter {
public:
    ChunkWriter(Scratch& s, ChunkKind kind, int64_t start, uint32_t interval, uint32_t slots);
    // cols: ncols (1 raw, 4 rollup) spans of `slots` values (kMissing = absent).
    Result<> add(std::string_view name, uint32_t scale, std::span<const std::span<const int64_t>> cols);
    // Patch the series count, append the CRC and return the file bytes.
    std::string finish();
    [[nodiscard]] uint32_t count() const { return nseries_; }

private:
    Scratch& scratch_;
    std::string out_, body_;
    uint32_t nseries_ = 0;
    uint32_t slots_ = 0;
    uint8_t ncols_ = 1;
};

// ------------------------------------------------------------------ reader

struct ChunkEntry {
    std::string_view name;
    uint32_t scale = 1;
    uint8_t ncols = 1;
    std::string_view body;
};

// Iterates the series of a chunk held in memory (CRC and header verified
// by open()). Views point into the caller's buffer.
class ChunkReader {
public:
    static Result<ChunkReader> open(std::string_view data);
    // Entry, nullopt at the end; sets corrupt() on a malformed entry.
    std::optional<ChunkEntry> next();
    [[nodiscard]] bool corrupt() const { return corrupt_; }
    ChunkKind kind = ChunkKind::Raw;
    int64_t start = 0;
    uint32_t interval = 1, slots = 0, nseries = 0;

private:
    Reader r_;
    uint32_t seen_ = 0;
    bool corrupt_ = false;
};

// Decode all columns of e into outs[k] (each `slots` long).
Result<> decode_entry(const ChunkEntry& e, std::span<const std::span<int64_t>> outs, Scratch& s);

// ------------------------------------------------------------------ files

std::string tier_dir(const std::string& root, std::string_view tier);
std::optional<int64_t> parse_chunk_name(std::string_view name);
std::vector<int64_t> list_chunks(const std::string& dir);  // sorted starts
Result<std::string> read_chunk(const std::string& dir, int64_t start);
void preserve_corrupt(const std::string& dir, int64_t start);
size_t apply_retention(const std::string& root, const Tier& t, int64_t now);
int64_t rescale(int64_t v, uint32_t from, uint32_t to);

// ------------------------------------------------------------------ batch

// Deferred durable writes, for import-host-telemetry (docs/FORMAT.md,
// "Durability of import-host-telemetry"; store.zig Batch). A chunk written
// through a batch goes to its temp file .tmp-<name> with no sync and is not
// renamed; reads of it through the batch (path) see the temp file. flush()
// full-syncs every pending temp file once, then renames the rollup-tier
// files and full-syncs their directories, then renames the raw chunks and
// full-syncs the raw directory. Destroying a batch without a flush deletes
// the pending temp files.
class Batch {
public:
    // Import flushes, at a whole raw hour or a whole source file, once this
    // many files are pending: about ten days of raw hours with their rollups.
    static constexpr size_t kLimit = 256;
    explicit Batch(std::string root) : root_(std::move(root)) {}
    ~Batch();
    Batch(const Batch&) = delete;
    Batch& operator=(const Batch&) = delete;
    size_t pending() const { return pending_.size(); }
    // The file to read for dir/name: its pending temp file, or itself.
    std::string path(const std::string& dir, const std::string& name) const;
    Result<> write(const std::string& dir, const std::string& name, std::string_view data);
    Result<> flush();

private:
    bool find(const std::string& dir, const std::string& name) const;
    std::string root_;
    std::vector<std::pair<std::string, std::string>> pending_;
};

// ------------------------------------------------------------------ rollups

struct RawSeries {
    std::string_view name;
    uint32_t scale = 1;
    std::span<const int64_t> vals;  // kMissing = absent
};

// Merge the buckets of a raw window into the rollup chunk of `tier` that
// contains raw_start (read-modify-write of that chunk file).
// Writes through `batch` when not null.
Result<> rollup_into(Scratch& s, const std::string& root, const Tier& tier, int64_t raw_start, uint32_t raw_interval,
                     std::span<const RawSeries> raw, Batch* batch = nullptr);

// Pre-aggregated buckets for one series (imported rollups): n, min, avg,
// max at `interval` seconds per bucket from `start`; buckets with n <= 0 are
// absent.
struct BucketSeries {
    std::string name;
    uint32_t scale = 1;
    int64_t start = 0;
    uint32_t interval = 60;
    std::vector<int64_t> n, min, avg, max;
};

// Merge pre-aggregated buckets into the `tier` chunks they fall in (Zig
// mergeBuckets): input buckets are combined into tier buckets (n summed,
// n-weighted avg, min of mins, max of maxes); tier buckets that receive
// input are replaced, others kept. `interval` must divide tier.interval.
Result<> merge_buckets(Scratch& s, const std::string& root, const Tier& tier, std::span<const BucketSeries> in,
                       Batch* batch = nullptr);

// ------------------------------------------------------------------ queries

struct Agg {
    int64_t n = 0;
    int64_t min = std::numeric_limits<int64_t>::max();
    int64_t max = std::numeric_limits<int64_t>::min();
    double sum = 0;
    void add_raw(int64_t v);
    void add_rollup(int64_t n, int64_t lo, int64_t mean, int64_t hi);
};

struct SeriesResult {
    std::string name;
    uint32_t scale = 0;  // 0 until the first chunk (or the open hour) supplies it
    std::vector<Agg> aggs;  // one per bucket
};

// Bucketed aggregates of a set of series over [start, end).
struct QueryResult {
    int64_t start = 0;
    uint32_t step = 1;
    size_t nb = 0;
    std::vector<SeriesResult> series;
    std::string_view tier;  // static storage

    QueryResult() = default;
    QueryResult(std::span<const std::string_view> names, int64_t start, int64_t end, uint32_t step, std::string_view tier);
    SeriesResult* find(std::string_view name);
    // Add raw i32 slots (kNone32 = absent) of series si starting at `start`.
    void add_raw32(size_t si, int64_t start, uint32_t interval, std::span<const int32_t> vals, uint32_t scale);
    // Same for i64 slots (kMissing or kNone32 = absent).
    void add_raw64(size_t si, int64_t start, uint32_t interval, std::span<const int64_t> vals, uint32_t scale);
};

Tier pick_tier(const Tiers& tiers, int64_t start, uint32_t step, int64_t now);
void query_files(const std::string& root, const Tier& tier, QueryResult& res);

}  // namespace vitals
