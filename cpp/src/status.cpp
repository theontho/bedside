// vitals status, fsck and chunk-stats (port of status.zig).
#include "status.hpp"

#include "proto.hpp"

namespace vitals {

std::string padl(std::string_view s, size_t width) {
    std::string r(s);
    if (r.size() < width) r.append(width - r.size(), ' ');
    return r;
}

std::string padr(std::string_view s, size_t width) {
    std::string r;
    if (s.size() < width) r.append(width - s.size(), ' ');
    r.append(s);
    return r;
}

namespace {

struct TierUse {
    size_t files = 0, full_files = 0;
    uint64_t bytes = 0, full_bytes = 0;
    int64_t oldest = 0, newest = 0;
};

TierUse tier_use(const std::string& root, const Tier& t, int64_t now) {
    TierUse u;
    const std::string dir = tier_dir(root, t.name);
    const auto starts = list_chunks(dir);
    u.files = starts.size();
    for (size_t i = 0; i < starts.size(); i++) {
        const int64_t size = std::max<int64_t>(0, file_size(std::format("{}/{}.vch", dir, starts[i])));
        u.bytes += static_cast<uint64_t>(size);
        if (i == 0) u.oldest = starts[i];
        u.newest = starts[i];
        // only complete, fully covered chunks count toward the per-day rate
        if (sat_add(starts[i], t.chunk_secs) <= now && i > 0) {
            u.full_bytes += static_cast<uint64_t>(size);
            u.full_files++;
        }
    }
    return u;
}

}  // namespace

int cmd_status(Config& cfg) {
    const int64_t now = now_s();
    if (auto fd = proto_connect(cfg.socket)) {
        Conn c(std::move(*fd));
        std::string b;
        { FrameBuilder f(b, 'i'); }
        std::string info;
        if (c.send(b)) {
            auto r = c.await('I', 3000);
            if (r) info = std::move(*r);
            else if (r.error().code == 0 && r.error().msg != "Timeout" && r.error().msg != "EndOfStream" && r.error().msg != "Corrupt")
                eprint("vitals: server error: {}\n", r.error().msg);
        }
        out("daemon     running ({})\n", cfg.socket);
        Lines ls(info);
        while (auto l = ls.next())
            if (!l->empty()) out("  {}\n", *l);
    } else {
        out("daemon     not running (no answer on {})\n", cfg.socket);
    }
    out("data       {}\n", cfg.data_dir);
    if (int64_t w = file_size(cfg.data_dir + "/wal"); w >= 0) out("wal        {}\n", human_bytes(static_cast<double>(w)));
    const Tier tiers[3] = {cfg.tiers.raw, cfg.tiers.m1, cfg.tiers.m15};
    double projected = 0;
    out("{} {} {} {} {}  {}\n", padl("tier", 6), padr("files", 6), padr("size", 11), padr("per day", 12), padr("oldest", 17), "retention");
    for (const Tier& t : tiers) {
        const TierUse u = tier_use(cfg.data_dir, t, now);
        const double per_day = u.full_files > 0 ? static_cast<double>(u.full_bytes) / static_cast<double>(u.full_files) * 86400.0 /
                                                      static_cast<double>(t.chunk_secs)
                                                : 0;
        projected += per_day * static_cast<double>(div_floor(t.retention, 86400));
        out("{} {:>6} {} {} {}  {}d\n", padl(t.name, 6), u.files, padr(human_bytes(static_cast<double>(u.bytes)), 11),
            padr(u.full_files > 0 ? human_bytes(per_day) : "-", 12), padr(u.files > 0 ? fmt_local(printable_time(u.oldest)) : "-", 17),
            div_floor(t.retention, 86400));
    }
    out("full-retention projection: {} (from complete chunks so far)\n", human_bytes(projected));
    const std::string jdir = cfg.data_dir + "/jobs";
    if (auto names = list_dir(jdir); names && !names->empty()) {
        uint64_t jbytes = 0;
        for (const auto& n : *names) jbytes += static_cast<uint64_t>(std::max<int64_t>(0, file_size(jdir + "/" + n)));
        out("jobs       {} files, {}\n", names->size(), human_bytes(static_cast<double>(jbytes)));
    }
    out_flush();
    return 0;
}

size_t cmd_fsck(Config& cfg) {
    const Tier tiers[3] = {cfg.tiers.raw, cfg.tiers.m1, cfg.tiers.m15};
    size_t bad = 0, total = 0;
    Scratch scratch;
    std::vector<int64_t> cols;
    for (const Tier& t : tiers) {
        const std::string dir = tier_dir(cfg.data_dir, t.name);
        const auto starts = list_chunks(dir);
        size_t nseries = 0;
        for (int64_t s : starts) {
            total++;
            auto data = read_chunk(dir, s);
            if (!data) {
                out("{}/{}.vch: unreadable\n", dir, s);
                bad++;
                continue;
            }
            bool ok = false;
            if (auto cr = ChunkReader::open(*data)) {
                if (cr->start != s || cr->interval != t.interval || cr->slots != t.slots())
                    out("{}/{}.vch: header does not match tier (interval {}, slots {})\n", dir, s, cr->interval, cr->slots);
                ok = true;
                size_t seen = 0;
                while (auto e = cr->next()) {
                    seen++;
                    cols.resize(size_t{cr->slots} * e->ncols);
                    std::span<int64_t> outs[4];
                    for (size_t k = 0; k < e->ncols; k++) outs[k] = std::span<int64_t>(cols).subspan(k * cr->slots, cr->slots);
                    if (!decode_entry(*e, std::span(outs, e->ncols), scratch)) {
                        ok = false;
                        break;
                    }
                    nseries++;
                }
                if (cr->corrupt()) ok = false;
                if (ok) ok = seen == cr->nseries;
            }
            if (!ok) {
                out("{}/{}.vch: CORRUPT\n", dir, s);
                bad++;
            }
        }
        out("{} {} chunks, {} series columns checked\n", padl(t.name, 4), starts.size(), nseries);
    }
    out("{} of {} chunk files OK\n", total - bad, total);
    out_flush();
    return bad;
}

int cmd_chunk_stats(const std::string& path) {
    auto data = read_file(path, size_t{256} << 20);
    if (!data) {
        eprint("vitals: {}\n", data.error().code == ENOENT ? "FileNotFound" : data.error().msg);
        return 1;
    }
    auto cr = ChunkReader::open(*data);
    if (!cr) {
        eprint("vitals: Corrupt\n");
        return 1;
    }
    Scratch scratch;
    std::vector<int64_t> col(size_t{cr->slots} * 4);
    size_t total = 0;
    int rc = 0;
    while (auto e = cr->next()) {
        std::span<int64_t> outs[4];
        for (size_t k = 0; k < e->ncols; k++) outs[k] = std::span<int64_t>(col).subspan(k * cr->slots, cr->slots);
        if (!decode_entry(*e, std::span(outs, e->ncols), scratch)) {
            rc = 1;
            break;
        }
        size_t present = 0, runs = 0;
        int64_t prev = kMissing;
        for (int64_t v : outs[0]) {
            if (v != kMissing) present++;
            if (v != prev) runs++;
            prev = v;
        }
        const int mode = e->body.empty() ? 0 : static_cast<uint8_t>(e->body[0]);
        out("{} {:>6} B  {:>5} present  {:>5} changes  {} bits/value  mode {}\n", padl(e->name, 20), e->body.size(), present, runs,
            zfmt(static_cast<double>(e->body.size() * 8) / static_cast<double>(std::max<size_t>(present, 1)), 2), mode);
        total += e->body.size();
    }
    if (cr->corrupt()) rc = 1;
    out("total {} B of {} (header+names {})\n", total, data->size(), data->size() - total);
    out_flush();
    if (rc) eprint("vitals: Corrupt\n");
    return rc;
}

}  // namespace vitals
