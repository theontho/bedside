#include "db.hpp"

#include <fcntl.h>
#if !VITALS_WINDOWS
#include <unistd.h>
#endif

#include <algorithm>

namespace vitals {

Db::Db(std::string root, Tiers tiers, Registry& reg)
    : root_(std::move(root)), tiers_(tiers), reg_(reg), interval_(tiers.raw.interval ? tiers.raw.interval : 1),
      slots_(tiers.raw.slots() ? tiers.raw.slots() : 1) {
    tiers_.raw.interval = interval_;
    (void)mkdirp(root_);
    (void)mkdirp(tier_dir(root_, "raw"));
}

std::vector<int32_t>& Db::col(uint32_t id) {
    if (id >= cols_.size()) cols_.resize(size_t{id} + 1);
    auto& c = cols_[id];
    if (c.empty()) c.assign(slots_, kNone32);
    return c;
}

void Db::clear_open() {
    for (auto& c : cols_) {
        c.clear();
        c.shrink_to_fit();
    }
}

int64_t Db::value_at(uint32_t id, int64_t t) const {
    if (id >= cols_.size() || cols_[id].empty() || t < open_start_) return kMissing;
    const int64_t slot = div_floor(t - open_start_, interval_);
    if (slot >= slots_) return kMissing;
    const int32_t v = cols_[id][static_cast<size_t>(slot)];
    return v == kNone32 ? kMissing : v;
}

// ------------------------------------------------------------------ WAL

void Db::wal_record(std::string_view payload) {
    put_u32(wal_buf_, static_cast<uint32_t>(payload.size()));
    put_u32(wal_buf_, crc32(payload));
    wal_buf_.append(payload);
}

void Db::wal_header() {
    rec_.clear();
    put_u8(rec_, 'H');
    put_i64(rec_, open_start_);
    put_u32(rec_, interval_);
    wal_record(rec_);
    wal_defined_ = 0;
}

void Db::wal_sample(uint32_t slot, std::span<const int64_t> vals) {
    const size_t n = vals.size();
    if (wal_prev_.size() < n) wal_prev_.resize(n, 0);
    while (wal_defined_ < n && wal_defined_ < reg_.size()) {
        const auto id = static_cast<uint32_t>(wal_defined_);
        const SeriesDef& s = reg_[id];
        rec_.clear();
        put_u8(rec_, 'D');
        put_varint(rec_, id);
        put_varint(rec_, s.scale);
        put_str(rec_, s.name);
        wal_record(rec_);
        wal_prev_[wal_defined_++] = 0;
    }
    const size_t m = std::min(n, wal_defined_);
    rec_.clear();
    put_u8(rec_, 'S');
    put_varint(rec_, slot);
    put_varint(rec_, m);
    for (size_t i = 0; i < m; i++) {
        if (vals[i] == kMissing) {
            put_varint(rec_, 0);
        } else {
            const int64_t cv = clamp32(vals[i]);
            put_varint(rec_, zigzag(cv - wal_prev_[i]) + 1);
            wal_prev_[i] = cv;
        }
    }
    wal_record(rec_);
}

void Db::sync() {
    if (wal_buf_.empty() || !wal_fd_) return;
    if (auto rc = write_all(wal_fd_.get(), wal_buf_); !rc) {
        eprint("vitals: WAL write failed: {}\n", rc.error().msg);
        return;
    }
    wal_bytes_ += wal_buf_.size();
    fsync_full(wal_fd_.get());
    wal_buf_.clear();
}

Result<> Db::wal_reset() {
    std::string p = root_ + "/wal";
    wal_fd_ = open_fd(p, O_WRONLY | O_CREAT | O_TRUNC | O_APPEND, 0600);
    if (!wal_fd_) return fail_errno(p);
    wal_buf_.clear();
    wal_bytes_ = 0;
    wal_header();
    return {};
}

Db::Replay Db::replay(std::string_view data) {
    Reader r(data);
    std::vector<uint32_t> map;  // WAL id -> registry id
    std::vector<int64_t> prev;
    bool have_header = false;
    Replay res;
    while (!r.done()) {
        auto plen = r.u32();
        auto crc = plen ? r.u32() : std::nullopt;
        auto payload = crc && *plen <= r.rest() ? r.take(*plen) : std::nullopt;
        if (!payload || payload->empty() || crc32(*payload) != *crc) {
            res.torn = true;
            break;
        }
        Reader pr(payload->substr(1));
        const char ty = (*payload)[0];
        if (ty == 'H') {
            auto start = pr.i64();
            auto iv = pr.u32();
            if (!start || !iv) return Replay{false, true, 0};
            // a CRC-valid header with an absurd start would overflow slot
            // times (start + slot * interval) and the seal check
            if (*iv != interval_ || !sane_time(*start)) return Replay{};
            open_start_ = *start;
            have_header = true;
        } else if (ty == 'D') {
            auto id = pr.varint();
            auto scale = id ? pr.varint() : std::nullopt;
            auto name = scale ? pr.str() : std::nullopt;
            if (!name || *id != map.size()) break;
            map.push_back(reg_.add(*name, static_cast<uint32_t>(std::clamp<uint64_t>(*scale, 1, 1u << 30))));
            prev.push_back(0);
        } else if (ty == 'S') {
            if (!have_header) break;
            auto slot = pr.varint();
            auto n = slot ? pr.varint() : std::nullopt;
            if (!n || *slot >= slots_ || *n > map.size()) break;
            for (uint64_t i = 0; i < *n; i++) {
                auto x = pr.varint();
                if (!x) break;
                if (*x == 0) continue;
                // wrapping: a CRC-valid record with wild deltas must not stop the daemon
                prev[i] = wrap_add(prev[i], unzigzag(*x - 1));
                put(map[i], static_cast<uint32_t>(*slot), prev[i]);
            }
            res.samples++;
            last_t_ = open_start_ + static_cast<int64_t>(*slot) * interval_;
        } else {
            break;
        }
    }
    res.ok = have_header;
    return res;
}

void Db::rewrite_wal() {
    const size_t nreg = reg_.size();
    std::vector<int64_t> vals(nreg);
    for (uint32_t slot = 0; slot < slots_; slot++) {
        bool any = false;
        for (size_t id = 0; id < nreg; id++) {
            vals[id] = kMissing;
            if (id < cols_.size() && !cols_[id].empty() && cols_[id][slot] != kNone32) {
                vals[id] = cols_[id][slot];
                any = true;
            }
        }
        if (any) wal_sample(slot, vals);
    }
}

Result<> Db::recover(int64_t now) {
    const std::string p = root_ + "/wal";
    auto data = read_file(p, size_t{1} << 30);
    if (!data && data.error().code == ENOENT) {
        open_start_ = tiers_.raw.chunk_start(now);
        return wal_reset();
    }
    if (!data) return std::unexpected(data.error());
    Replay res = replay(*data);
    data->clear();
    if (res.ok) {
        if (path_exists(std::format("{}/{}.vch", tier_dir(root_, "raw"), open_start_))) {
            // sealed but not truncated before a crash: the chunk file is complete
            clear_open();
            open_start_ = tiers_.raw.chunk_start(now);
        } else if (sat_add(open_start_, tiers_.raw.chunk_secs) <= now) {
            (void)seal();
            open_start_ = tiers_.raw.chunk_start(now);
        }
        if (res.torn && !quiet) eprint("vitals: WAL: dropped torn tail after {} samples\n", res.samples);
    } else {
        clear_open();
        open_start_ = tiers_.raw.chunk_start(now);
    }
    if (auto rc = wal_reset(); !rc) return rc;
    rewrite_wal();
    sync();
    return {};
}

// ------------------------------------------------------------------ append / seal

Result<> Db::append(int64_t t, std::span<const int64_t> vals) {
    if (!wal_fd_)
        if (auto rc = recover(t); !rc) return rc;
    if (t < open_start_) return {};  // clock went backwards; drop
    if (t >= sat_add(open_start_, tiers_.raw.chunk_secs)) {
        (void)seal();
        open_start_ = tiers_.raw.chunk_start(t);
        if (auto rc = wal_reset(); !rc) return rc;
    }
    const auto slot = static_cast<uint32_t>(div_floor(t - open_start_, interval_));
    for (size_t id = 0; id < vals.size(); id++)
        if (vals[id] != kMissing) put(static_cast<uint32_t>(id), slot, vals[id]);
    wal_sample(slot, vals);
    last_t_ = t;
    const uint64_t mono = mono_ns();
    if (mono - last_sync_ns_ >= sync_every_ns) {
        sync();
        last_sync_ns_ = mono;
    }
    return {};
}

Result<> Db::seal() {
    bool any = false;
    for (auto& c : cols_) any = any || !c.empty();
    if (!any) return {};
    ChunkWriter w(scratch_, ChunkKind::Raw, open_start_, interval_, slots_);
    std::vector<std::vector<int64_t>> v64s;
    std::vector<RawSeries> raws;
    v64s.reserve(cols_.size());
    for (size_t id = 0; id < cols_.size() && id < reg_.size(); id++) {
        const auto& c = cols_[id];
        if (c.empty()) continue;
        auto& v = v64s.emplace_back(slots_);
        for (size_t i = 0; i < slots_; i++) v[i] = c[i] == kNone32 ? kMissing : c[i];
        const SeriesDef& s = reg_[id];
        raws.push_back({s.name, s.scale, v});
        const std::span<const int64_t> one[1] = {v};
        (void)w.add(s.name, s.scale, one);
    }
    std::string bytes = w.finish();
    if (auto rc = write_atomic(tier_dir(root_, "raw"), std::format("{}.vch", open_start_), bytes); !rc) {
        eprint("vitals: sealing raw chunk failed: {}\n", rc.error().msg);
        return rc;
    }
    for (const Tier* t : {&tiers_.m1, &tiers_.m15})
        if (auto rc = rollup_into(scratch_, root_, *t, open_start_, interval_, raws); !rc)
            eprint("vitals: rollup {} failed: {}\n", t->name, rc.error().msg);
    clear_open();
    sealed_++;
    retention(now_s());
    return {};
}

void Db::retention(int64_t now) {
    apply_retention(root_, tiers_.raw, now);
    apply_retention(root_, tiers_.m1, now);
    apply_retention(root_, tiers_.m15, now);
}

QueryResult Db::query(std::span<const std::string_view> names, int64_t start, int64_t end, uint32_t step) {
    const Tier tier = pick_tier(tiers_, start, step, now_s());
    QueryResult res(names, start, end, step, tier.name);
    query_files(root_, tier, res);
    // rollup tiers lack the open hour; raw tier files lack it too
    for (size_t si = 0; si < res.series.size(); si++) {
        auto id = reg_.find(res.series[si].name);
        if (!id || *id >= cols_.size() || cols_[*id].empty()) continue;
        res.add_raw32(si, open_start_, interval_, cols_[*id], reg_[*id].scale);
    }
    return res;
}

}  // namespace vitals
