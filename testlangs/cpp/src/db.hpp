// Live time-series database: the open raw chunk in memory, an append-only
// WAL for crash safety (docs/FORMAT.md, "WAL"), hourly sealing into chunk
// files, rollups and retention. The WAL is compatible with the Zig daemon in
// both directions (one data dir can be handed from one to the other).
#pragma once

#include <string>
#include <vector>

#include "series.hpp"
#include "store.hpp"

namespace vitals {

class Db {
public:
    Db(std::string root, Tiers tiers, Registry& reg);
    Db(const Db&) = delete;
    Db& operator=(const Db&) = delete;

    // Recover the open chunk from the WAL (sealing it when its hour is
    // over), then start a fresh WAL holding the recovered samples.
    Result<> recover(int64_t now);
    // Append a sample (values indexed by registry id) at unix time t.
    Result<> append(int64_t t, std::span<const int64_t> vals);
    Result<> seal();
    void sync();
    void retention(int64_t now);
    [[nodiscard]] int64_t value_at(uint32_t id, int64_t t) const;
    // Range query over the chosen tier's files plus the open chunk.
    QueryResult query(std::span<const std::string_view> names, int64_t start, int64_t end, uint32_t step);

    [[nodiscard]] int64_t open_start() const { return open_start_; }
    [[nodiscard]] int64_t last_t() const { return last_t_; }
    [[nodiscard]] uint64_t sealed() const { return sealed_; }
    [[nodiscard]] uint64_t wal_bytes() const { return wal_bytes_; }

    uint64_t sync_every_ns = 5'000'000'000ULL;
    bool quiet = false;

private:
    struct Replay {
        bool ok = false, torn = false;
        size_t samples = 0;
    };
    std::vector<int32_t>& col(uint32_t id);
    void put(uint32_t id, uint32_t slot, int64_t v) { col(id)[slot] = clamp32(v); }
    void clear_open();
    void wal_record(std::string_view payload);
    void wal_header();
    void wal_sample(uint32_t slot, std::span<const int64_t> vals);
    Result<> wal_reset();
    Replay replay(std::string_view data);
    void rewrite_wal();

    std::string root_;
    Tiers tiers_;
    Registry& reg_;
    uint32_t interval_, slots_;
    int64_t open_start_ = 0;
    std::vector<std::vector<int32_t>> cols_;  // per registry id; empty = no data this hour
    Scratch scratch_;
    Fd wal_fd_;
    std::string wal_buf_, rec_;
    size_t wal_defined_ = 0;
    std::vector<int64_t> wal_prev_;
    uint64_t last_sync_ns_ = 0, wal_bytes_ = 0, sealed_ = 0;
    int64_t last_t_ = 0;
};

}  // namespace vitals
