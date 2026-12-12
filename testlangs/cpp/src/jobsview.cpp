// TUI jobs view (jobsview.zig).
#include "jobsview.hpp"

#include <algorithm>
#include <cmath>
#include <ctime>

#include "jobs.hpp"
#include "json.hpp"
#include "tui_app.hpp"

namespace vitals {

void JobsView::maybe_request(Conn& cn) {
    uint64_t now = mono_ns();
    if (now - last_req_ns < 2000000000ull && last_req_ns != 0) return;
    last_req_ns = now;
    std::string b;
    {
        FrameBuilder f(b, 'j');
        put_i64(b, now_s() - 86400);
    }
    (void)cn.send(b);
}

namespace {

std::string jstr(const Json* x) { return x != nullptr && x->type == Json::Type::Str ? x->str : std::string(); }
OptD jnum(const Json* x) {
    if (x == nullptr || x->type != Json::Type::Num) return std::nullopt;
    return x->num;
}
double jnum0(const Json* x) { return jnum(x).value_or(0); }

std::vector<JRow> fill(const Json* arr) {
    std::vector<JRow> rows;
    if (arr == nullptr || arr->type != Json::Type::Arr) return rows;
    for (const Json& o : arr->items) {
        if (o.type != Json::Type::Obj || rows.size() == JobsView::kMaxRows) continue;
        JRow r;
        r.lease = jstr(o.get("lease"));
        r.label = jstr(o.get("label"));
        r.as = jstr(o.get("as"));
        r.locks = jstr(o.get("locks"));
        r.wall = jnum0(o.get("wall"));
        r.res_cores = jnum0(o.get("res_cores"));
        r.res_mem = jnum0(o.get("res_mem"));
        r.cores_avg = jnum0(o.get("cores_avg"));
        r.cores_p95 = jnum0(o.get("cores_p95"));
        r.mem_peak = jnum0(o.get("mem_peak"));
        r.vram_peak = jnum0(o.get("vram_peak"));
        r.sm_avg = jnum0(o.get("sm_avg"));
        r.e_wh = jnum0(o.get("e_wh"));
        r.end = jnum0(o.get("end"));
        if (const Json* nw = o.get("now"); nw != nullptr && nw->type == Json::Type::Obj) {
            r.cores_now = jnum(nw->get("cpu"));
            r.mem_now = jnum(nw->get("mem"));
            r.vram = jnum(nw->get("vram"));
            r.sm = jnum(nw->get("sm"));
            r.watts = jnum(nw->get("w"));
        }
        r.spark.fill(NAN);
        if (const Json* sp = o.get("spark"); sp != nullptr && sp->type == Json::Type::Arr)
            for (size_t i = 0; i < sp->items.size() && i < r.spark.size(); i++) r.spark[i] = opt_f(jnum(&sp->items[i]));
        rows.push_back(std::move(r));
    }
    return rows;
}

std::string dur(double s_in) {
    double c = std::fmax(s_in, 0);
    // Zig: @intFromFloat panics on huge values
    uint64_t s = c >= 1.8e19 ? UINT64_MAX : static_cast<uint64_t>(c);
    if (s < 3600) return std::format("{}m{:02}s", s / 60, s % 60);
    if (s < 86400) return std::format("{}h{:02}m", s / 3600, s % 3600 / 60);
    return std::format("{}d{:02}h", s / 86400, s % 86400 / 3600);
}

std::string_view row_name(const JRow& r) { return r.label.empty() ? r.lease : r.label; }

constexpr uint32_t kBlocks[] = {' ', 0x2581, 0x2582, 0x2583, 0x2584, 0x2585, 0x2586, 0x2587, 0x2588};

}  // namespace

void JobsView::parse(std::string_view payload) {
    auto val = Json::parse(payload);
    if (!val || val->type != Json::Type::Obj) return;
    const Json* ac = val->get("agent_coord");
    no_agent_coord = ac && ac->type == Json::Type::Bool && !ac->b;
    live = fill(val->get("live"));
    done = fill(val->get("done"));
    // most recent first; the busiest live job first
    std::stable_sort(done.begin(), done.end(), [](const JRow& a, const JRow& b) { return a.end > b.end; });
    std::stable_sort(live.begin(), live.end(),
                     [](const JRow& a, const JRow& b) { return a.watts.value_or(0) > b.watts.value_or(0); });
    have = true;
}

void JobsView::on_jobs(std::string_view payload) {
    raw.assign(payload);
    cached_at = 0;
    parse(raw);
}

void JobsView::restore(std::string_view payload, int64_t saved) {
    std::string copy(payload);  // payload may be raw itself
    raw = std::move(copy);
    parse(raw);
    cached_at = have ? saved : 0;
}

void JobsView::reset() {
    have = false;
    live.clear();
    done.clear();
    cached_at = 0;
    raw.clear();
    last_req_ns = 0;
}

void JobsView::draw(Screen& s, std::string_view host, bool connected, int tracked) const {
    auto cost_str = [&](double wh) -> std::string {
        if (!price) return "";
        return fmtc(32, " {}{}", currency, zd(wh / 1000 * *price, 2));
    };
    size_t y = 0;
    s.text(0, y, host, Style::strong(), s.w);
    size_t hl = ulen(host);  // columns (Zig 627a5cd; it used bytes before)
    size_t tx = hl + s.text(hl, y, " · jobs", Style::dimmed(), subz(s.w, hl));
    if (cached_at != 0 && have) {
        int64_t age = std::max<int64_t>(0, now_s() - cached_at);
        s.text(tx, y, fmtc(48, " · cached {}s ago", age), Style::dimmed(), subz(s.w, tx));
    }
    y++;
    if (!connected) {
        s.text(0, y + 1, "jobs need a daemon (vitals daemon)", Style::dimmed(), s.w);
        return;
    }
    if (tracked < 0) {
        s.text(0, y + 1, "loading…", Style::dimmed(), s.w);
        return;
    }
    if (tracked == 0) {
        s.text(0, y + 1, off ? kJobsMsgOff : kJobsMsgOld, Style::dimmed(), s.w);
        return;
    }
    if (!have) {
        s.text(0, y + 1, "loading…", Style::dimmed(), s.w);
        return;
    }
    size_t w = s.w;
    s.repeat(0, y, 0x2500, w, Style::dimmed());
    s.text(2, y, std::format(" running {} ", live.size()), Style::strong(), w);
    y++;
    if (live.empty()) {
        s.text(0, y, no_agent_coord ? kJobsMsgNoAgentCoord : "no agent-coord jobs running", Style::dimmed(), w);
        y++;
    }
    size_t name_w = std::min<size_t>(28, w / 4);
    for (const JRow& r : live) {
        if (y + 2 >= s.h) break;
        s.text(0, y, row_name(r), Style::strong(), name_w);
        size_t x = name_w + 1;
        s.text(x, y, fmt_cut(256, "{} {}", r.as, r.lease), Style::dimmed(), subz(w, x));
        std::string wall = dur(r.wall);
        if (w > wall.size()) s.text(w - wall.size(), y, wall, Style::dimmed(), wall.size());
        y++;
        double cn = r.cores_now.value_or(0);
        OptD pct = r.res_cores > 0 ? OptD(cn / r.res_cores * 100) : std::nullopt;
        std::string head = fmtc(256, "CPU {}/{}", zdw(cn, 2, 5, '>'), zdw(r.res_cores, 1, 4, '<'));
        x = s.text(0, y, head, pct_color(pct), w);
        x += 1;
        size_t sw = std::min<size_t>(30, w / 4);
        auto top = static_cast<float>(std::fmax(r.res_cores, 1));
        for (float p : r.spark)
            if (!std::isnan(p) && p > top) top = p;
        for (size_t i = 0; i < sw; i++) {
            float val = r.spark[r.spark.size() - sw + i];
            if (std::isnan(val)) continue;
            float q = std::round(val / top * 8);
            // Zig: @intFromFloat panics on a negative remote value
            size_t lvl = !(q > 0) ? 0 : q >= 8 ? 8 : static_cast<size_t>(q);
            Style sty = r.res_cores > 0 && val > r.res_cores * 1.05 ? Style::fgc(kRed) : Style::fgc(kCyan);
            s.put(x + i, y, kBlocks[lvl], sty);
        }
        x += sw + 2;
        std::string mem = fmtc(256, "mem {} pk {}/{}", human(r.mem_now.value_or(0) * 1024 * 1024), human(r.mem_peak),
                               r.res_mem > 0 ? human(r.res_mem) : std::string("-"));
        x += s.text(x, y, mem, Style::plain(), subz(w, x)) + 2;
        if (r.vram || r.vram_peak > 0) {
            std::string g = fmtc(256, "GPU {}% {}", zd(r.sm.value_or(0), 0), human(r.vram.value_or(0) * 1024 * 1024));
            x += s.text(x, y, g, pct_color(r.sm), subz(w, x)) + 2;
        }
        std::string pw = fmtc(256, "{} {}Wh{}", r.watts ? watts_str(*r.watts) : std::string("n/a"), zd(r.e_wh, 1), cost_str(r.e_wh));
        size_t pl = pw.size();
        if (w > x + pl) s.text(w - pl, y, pw, Style::fgc(kYellow), pl);
        else s.text(x, y, pw, Style::fgc(kYellow), subz(w, x));
        y++;
    }
    if (y + 2 < s.h) {
        s.repeat(0, y, 0x2500, w, Style::dimmed());
        s.text(2, y, std::format(" ended in 24h: {} ", done.size()), Style::strong(), w);
        y++;
    }
    for (const JRow& r : done) {
        if (y + 1 >= s.h) break;
        s.text(0, y, row_name(r), Style::plain(), name_w);
        // sys.localTm since Zig 627a5cd: years 0..9999 only (before, a huge
        // remote end panicked @intFromFloat)
        auto tt = static_cast<time_t>(clamp_i64(f2i(std::trunc(r.end)), -62167219200 + 86400, 253402300799 - 86400));
        std::tm tm{};
#if VITALS_WINDOWS
        localtime_s(&tm, &tt);
#else
        localtime_r(&tt, &tm);
#endif
        std::string d = dur(r.wall);
        std::string line = fmtc(256, "{:02}:{:02} {:>7} cores {}/{} p95 {}  pk {}  {}Wh{}", tm.tm_hour, tm.tm_min, d,
                                zd(r.cores_avg, 1), zd(r.res_cores, 1), zd(r.cores_p95, 1), human(r.mem_peak),
                                zd(r.e_wh, 1), cost_str(r.e_wh));
        bool over = r.res_cores > 0 && r.cores_p95 > r.res_cores * 1.1;
        s.text(name_w + 1, y, line, over ? Style::fgc(kYellow) : Style::dimmed(), subz(w, name_w + 1));
        y++;
    }
    s.text(0, s.h - 1,
           macos ? "j back · q quits · cores used/reserved · energy measured per process · pressure, GPU n/a"
                 : "j back · q quits · cores used/reserved · energy apportioned by CPU share and GPU SM",
           Style::dimmed(), w);
}

}  // namespace vitals
