#include "report.hpp"

#include <algorithm>
#include <cmath>
#include <ctime>

#include "jobs.hpp"
#include "daemon.hpp"
#include "json.hpp"
#include "series.hpp"
#include "status.hpp"

namespace vitals {

namespace {

// Max buckets per series fetched for statistics (percentiles use bucket
// averages, so they are exact while one bucket holds one sample).
constexpr size_t kMaxBuckets = 50000;

// Series names from the newest raw chunks (no daemon running).
std::vector<std::string> local_names(const std::string& root) {
    std::vector<std::string> names;
    const std::string dir = tier_dir(root, "raw");
    const auto starts = list_chunks(dir);
    size_t i = starts.size();
    for (size_t seen = 0; i > 0 && seen < 3; seen++) {
        i--;
        auto data = read_chunk(dir, starts[i]);
        if (!data) continue;
        auto cr = ChunkReader::open(*data);
        if (!cr) continue;
        while (auto e = cr->next())
            if (std::ranges::find(names, e->name) == names.end()) names.emplace_back(e->name);
    }
    return names;
}

double real(int32_t v, uint32_t scale) { return static_cast<double>(v) / static_cast<double>(std::max<uint32_t>(scale, 1)); }

// Zig's error for a failed await: the 'E' text is printed, the error is ServerError.
Error await_error(const Error& e) {
    if (e.code == 0 && e.msg != "Timeout" && e.msg != "EndOfStream" && e.msg != "Corrupt") {
        eprint("vitals: server error: {}\n", e.msg);
        return Error{0, "ServerError"};
    }
    return Error{e.code, e.msg == "Timeout" || e.msg == "EndOfStream" ? "Closed" : e.msg};
}

int report_fail(const Error& e) {
    if (e.msg != "BadArgs" && e.msg != "Connect") eprint("vitals: {}\n", e.msg);
    return 1;
}

// Report e and fail (the caller only needs to know it failed).
std::unexpected<Error> reported(const Error& e) {
    report_fail(e);
    return fail("Reported");
}

std::optional<int64_t> parse_since(const std::optional<std::string>& arg, std::string_view dflt) {
    const std::string_view txt = arg ? std::string_view(*arg) : dflt;
    if (auto t = parse_time(txt, now_s())) return t;
    eprint("vitals: bad --since '{}' (use 7d, 12h, 30m or YYYY-MM-DD[ HH:MM])\n", txt);
    return std::nullopt;
}

void json_num_out(bool have, double x) { out_write(have && std::isfinite(x) ? zfmt(x, 3) : std::string("null")); }

void json_str_out(std::string_view s) {
    std::string b;
    json_quote(b, s);
    out_write(b);
}

bool summary_wanted(std::string_view name) { return !name.starts_with("c."); }

std::string fmt_time(int64_t t) { return fmt_local(printable_time(t)); }

}  // namespace

// ------------------------------------------------------------------ source

Result<Source> Source::open(Config& cfg, const std::optional<std::string>& host) {
    Source s;
    s.cfg = &cfg;
    std::string addr = cfg.socket;
    if (host) {
        addr = *host;
        for (const auto& h : cfg.hosts)
            if (h.name == *host) addr = h.addr;
    }
    if (auto fd = proto_connect(addr)) {
        Conn c(std::move(*fd));
        std::string b;
        { FrameBuilder f(b, 'i'); }
        { FrameBuilder f(b, 's'); }
        if (auto rc = c.send(b); !rc) return reported(rc.error());
        auto info = c.await('I', 5000);
        if (!info) return reported(await_error(info.error()));
        auto dir = c.await('D', 5000);
        if (!dir) return reported(await_error(dir.error()));
        c.close();
        // reconnect without the live subscription
        auto fd2 = proto_connect(addr);
        if (!fd2) return reported(Error{0, "Connect"});
        s.conn_ = Conn(std::move(*fd2));
        s.info = std::move(*info);
        Reader r(*dir);
        auto gen = r.u32();
        auto n = gen ? r.u16() : std::nullopt;
        if (!n) return reported(Error{0, "EndOfStream"});
        for (uint16_t i = 0; i < *n; i++) {
            auto nm = r.str16();
            auto scale = nm ? r.u32() : std::nullopt;
            if (!scale) return reported(Error{0, "EndOfStream"});
            s.names.emplace_back(*nm);
        }
        // clamp: a remote interval of 0 or 1e30 crashed Zig before 783f5bc
        const double iv = s.num("interval").value_or(1);
        s.interval = std::isnan(iv) || iv < 1 ? 1 : iv >= 86400 ? 86400 : static_cast<uint32_t>(iv);
        s.label = std::string(s.get("host").value_or(addr));
    } else {
        if (host) {
            eprint("vitals: cannot connect to {}\n", addr);
            return fail("Connect");
        }
        s.names = local_names(cfg.data_dir);
        s.interval = cfg.interval ? cfg.interval : 1;
        s.label = std::format("{} (files; open hour not included)", hostname_short());
        s.info = std::format("baseline_watts={}\npsu_efficiency={}\ncurrency={}\n", zfmt(cfg.baseline_watts), zfmt(cfg.psu_efficiency),
                             cfg.currency);
        if (cfg.price_per_kwh) s.info += std::format("price_per_kwh={}\n", zfmt(*cfg.price_per_kwh));
    }
    return s;
}

std::optional<std::string_view> Source::get(std::string_view key) const {
    Lines ls(info);
    while (auto line = ls.next()) {
        const size_t eq = line->find('=');
        if (eq == std::string_view::npos) continue;
        if (line->substr(0, eq) == key) return line->substr(eq + 1);
    }
    return std::nullopt;
}

std::optional<double> Source::num(std::string_view key) const {
    auto v = get(key);
    if (!v || v->empty()) return std::nullopt;
    return parse_f64(*v);
}

EnergyParams Source::params() const { return {num("baseline_watts").value_or(30), num("psu_efficiency").value_or(0.9)}; }

Result<RFrame> Source::query(std::span<const std::string_view> qnames, int64_t start, int64_t end, uint32_t step) {
    if (conn_.open()) {
        std::string b;
        encode_query(b, start, end, step, qnames);
        if (auto rc = conn_.send(b); !rc) return std::unexpected(rc.error());
        auto payload = conn_.await('R', 60000);
        if (!payload) return std::unexpected(await_error(payload.error()));
        auto f = RFrame::decode(*payload);
        if (!f) return fail("EndOfStream");
        // callers index series by position: a daemon must answer every name
        if (f->series.size() != qnames.size()) return fail("Corrupt");
        return std::move(*f);
    }
    // the daemon's limits: a huge --since must not allocate gigabytes
    if (const char* e = check_query(start, end, step, qnames)) return fail(e);
    const Tier tier = pick_tier(cfg->tiers, start, step, now_s());
    QueryResult res(qnames, start, end, step, tier.name);
    query_files(cfg->data_dir, tier, res);
    return RFrame::from_result(res);
}

Result<std::string> Source::jobs_json(int64_t since) {
    if (conn_.open()) {
        std::string b;
        {
            FrameBuilder f(b, 'j');
            put_i64(b, since);
        }
        if (auto rc = conn_.send(b); !rc) return std::unexpected(rc.error());
        auto r = conn_.await('J', 30000);
        if (!r) return std::unexpected(await_error(r.error()));
        return r;
    }
    std::string text = "{\"live\":[],\"done\":[";
    append_summaries(cfg->data_dir + "/jobs", since, text);
    text += "]}";
    return text;
}

LookFn frame_look(const RFrame& f, size_t i) {
    return [&f, i](std::string_view name) -> std::optional<double> {
        const RSeries* s = f.find(name);
        if (!s || i >= s->b.size()) return std::nullopt;
        const Bucket& b = s->b[i];
        if (b.n <= 0) return std::nullopt;
        return real(b.avg, s->scale);
    };
}

uint32_t pick_step(uint32_t interval, int64_t span, size_t cap) {
    if (interval == 0) interval = 1;
    const int64_t per = div_floor(sat_add(span, static_cast<int64_t>(cap) - 1), static_cast<int64_t>(cap));
    // at most a year per bucket (a span of thousands of years is not data)
    auto step = static_cast<uint32_t>(std::clamp<int64_t>(per, interval, std::max<int64_t>(interval, 365 * 86400)));
    if (step > 60) step = (step + 59) / 60 * 60;
    else step = (step + interval - 1) / interval * interval;
    return step;
}

// ------------------------------------------------------------------ summary

namespace {

struct Stats {
    std::string name;
    std::string_view unit;
    double avg = 0, p5 = 0, p50 = 0, p95 = 0, max = 0;
    std::optional<double> thr;
    double above = 0;
};

double quantile(const std::vector<double>& v, double p) { return v[static_cast<size_t>(f2i(p * static_cast<double>(v.size() - 1)))]; }

std::optional<Stats> compute_stats(const RSeries& s, std::string_view name) {
    std::vector<double> vals;
    double sum = 0, n = 0, mx = -INFINITY, above = 0;
    const auto thr = default_threshold(name);
    for (const Bucket& bk : s.b) {
        if (bk.n <= 0) continue;
        const double v = real(bk.avg, s.scale), w = bk.n;
        vals.push_back(v);
        sum += v * w;
        n += w;
        mx = std::max(mx, real(bk.max, s.scale));
        if (thr && v > *thr) above += w;
    }
    if (vals.empty()) return std::nullopt;
    std::ranges::sort(vals);
    Stats st;
    st.name = std::string(name);
    st.unit = unit_suffix(unit_of(name));
    st.avg = sum / n;
    st.p5 = quantile(vals, 0.05);
    st.p50 = quantile(vals, 0.5);
    st.p95 = quantile(vals, 0.95);
    st.max = mx;
    st.thr = thr;
    st.above = thr ? 100 * above / n : 0;
    return st;
}

struct EnergyStats {
    double kwh = 0, covered_s = 0, avg_w = 0;
    std::optional<double> idle_w;
    std::optional<Method> method;
};

EnergyStats compute_energy(Source& src, int64_t start, int64_t end, uint32_t step) {
    EnergyStats es;
    const auto inputs = energy_inputs(src.names);
    if (inputs.empty()) return es;
    std::vector<std::string_view> qn(inputs.begin(), inputs.end());
    auto f = src.query(qn, start, end, step);
    if (!f) return es;
    const EnergyParams p = src.params();
    double j = 0;
    std::vector<double> ws;
    for (size_t i = 0; i < f->nb; i++) {
        int32_t n = 0;
        for (const auto& s : f->series) n = std::max(n, s.b[i].n);
        if (n <= 0) continue;
        auto w = energy_wall(frame_look(*f, i), src.names, p);
        if (!w) continue;
        es.method = w->method;
        const double secs = static_cast<double>(n) * static_cast<double>(src.interval);
        const double covered = std::min(secs, static_cast<double>(step));
        j += w->watts * covered;
        es.covered_s += covered;
        ws.push_back(w->watts);
    }
    es.kwh = j / 3.6e6;
    if (es.covered_s > 0) es.avg_w = j / es.covered_s;
    if (!ws.empty()) {
        std::ranges::sort(ws);
        es.idle_w = ws[static_cast<size_t>(f2i(0.05 * static_cast<double>(ws.size() - 1)))];
    }
    return es;
}

}  // namespace

int cmd_summary(Config& cfg, const std::optional<std::string>& host, const std::optional<std::string>& since_arg, bool as_json) {
    auto src = Source::open(cfg, host);
    if (!src) return 1;
    const int64_t now = now_s();
    auto start_raw = parse_since(since_arg, "7d");
    if (!start_raw) return 1;
    const int64_t span = now - *start_raw;
    const uint32_t step = pick_step(src->interval, span, kMaxBuckets);
    const int64_t start = *start_raw - mod_floor(*start_raw, step);
    std::vector<Stats> stats;
    std::string tier;
    double coverage = 0;
    for (const auto& name : src->names) {
        if (!summary_wanted(name)) continue;
        const std::string_view nm[1] = {name};
        auto f = src->query(nm, start, now, step);
        if (!f) return report_fail(f.error());
        tier = f->tier;
        if (name == "cpu" && !f->series.empty()) {
            double n = 0;
            for (const Bucket& b : f->series[0].b)
                if (b.n > 0) n += b.n;
            const double per_bucket = static_cast<double>(step) / static_cast<double>(src->interval);
            coverage = 100 * n / (per_bucket * static_cast<double>(f->nb));
        }
        if (!f->series.empty())
            if (auto st = compute_stats(f->series[0], name)) stats.push_back(std::move(*st));
    }
    const EnergyStats es = compute_energy(*src, start, now, step);
    const auto price = src->num("price_per_kwh");
    const std::string cur(src->get("currency").value_or("$"));
    if (as_json) {
        out_write("{\"host\":");
        json_str_out(src->label);
        out(",\"start\":{},\"end\":{},\"step\":{},\"tier\":", start, now, step);
        json_str_out(tier);
        out_write(",\"coverage_pct\":");
        json_num_out(true, coverage);
        out_write(",\"series\":[");
        for (size_t i = 0; i < stats.size(); i++) {
            const Stats& s = stats[i];
            if (i > 0) out_write(",");
            out_write("{\"name\":");
            json_str_out(s.name);
            out_write(",\"unit\":");
            json_str_out(s.unit);
            out_write(",\"avg\":");
            json_num_out(true, s.avg);
            out_write(",\"p5\":");
            json_num_out(true, s.p5);
            out_write(",\"p50\":");
            json_num_out(true, s.p50);
            out_write(",\"p95\":");
            json_num_out(true, s.p95);
            out_write(",\"max\":");
            json_num_out(true, s.max);
            out_write(",\"threshold\":");
            json_num_out(s.thr.has_value(), s.thr.value_or(0));
            out_write(",\"above_pct\":");
            json_num_out(s.thr.has_value(), s.above);
            out_write("}");
        }
        out_write("],\"energy\":{\"kwh\":");
        json_num_out(true, es.kwh);
        out_write(",\"avg_w\":");
        json_num_out(true, es.avg_w);
        out_write(",\"covered_s\":");
        json_num_out(true, es.covered_s);
        out_write(",\"cost\":");
        json_num_out(price.has_value(), es.kwh * price.value_or(0));
        out_write(",\"currency\":");
        json_str_out(cur);
        out_write(",\"idle_w\":");
        json_num_out(es.idle_w.has_value(), es.idle_w.value_or(0));
        out_write(",\"idle_kwh_year\":");
        json_num_out(es.idle_w.has_value(), es.idle_w.value_or(0) * 8.766);
        out_write(",\"idle_cost_year\":");
        json_num_out(es.idle_w && price, es.idle_w.value_or(0) * 8.766 * price.value_or(0));
        out_write(",\"method\":");
        json_str_out(es.method ? method_tag(*es.method) : "none");
        out_write("}}\n");
    } else {
        out("{}  ·  {} → {}  ·  coverage {}%  ·  {} tier, {}s buckets\n\n", src->label, fmt_time(start), fmt_time(now), zfmt(coverage, 1), tier,
            step);
        out("{} {} {} {} {} {} {}  {}\n", padl("series", 18), padr("unit", 6), padr("avg", 9), padr("p5", 9), padr("p50", 9), padr("p95", 9),
            padr("max", 9), "time above");
        for (const Stats& s : stats) {
            std::string above;
            if (s.thr) above = std::format("{}% >{}", padr(zfmt(s.above, 1), 5), zfmt(*s.thr));
            out("{} {} {} {} {} {} {}  {}\n", padl(s.name, 18), padr(s.unit, 6), padr(zfmt(s.avg, 1), 9), padr(zfmt(s.p5, 1), 9),
                padr(zfmt(s.p50, 1), 9), padr(zfmt(s.p95, 1), 9), padr(zfmt(s.max, 1), 9), above);
        }
        out_write("\n");
        if (es.method) {
            out("energy   {} kWh over {} h  ·  avg {} W  ·  {}\n", zfmt(es.kwh, 2), zfmt(es.covered_s / 3600, 1), zfmt(es.avg_w, 0),
                method_text(*es.method));
            if (price) out("cost     {}{} at {}{}/kWh\n", cur, zfmt(es.kwh * *price, 2), cur, zfmt(*price));
            if (es.idle_w) {
                out("idle     floor (p5) {} W  ·  {} kWh/year", zfmt(*es.idle_w, 0), zfmt(*es.idle_w * 8.766, 0));
                if (price) out("  ·  {}{}/year", cur, zfmt(*es.idle_w * 8.766 * *price, 0));
                out_write("\n");
            }
        } else {
            out_write("energy   no power series recorded\n");
        }
    }
    out_flush();
    return 0;
}

// ------------------------------------------------------------------ jobs

namespace {

struct JobRow {
    std::string key;
    size_t count = 0, live = 0;
    double wall = 0, res_core_s = 0, used_core_s = 0, p95_max = 0, mem_peak = 0, res_mem = 0, vram_peak = 0, gpu_s = 0, wh = 0,
           last_end = 0;
};

std::string dur(double s_in) {
    // wall times come from the daemon's JSON: NaN, inf or 1e300 saturate
    const uint64_t s = !(s_in > 0) ? 0 : s_in >= 0x1p63 ? uint64_t{INT64_MAX} : static_cast<uint64_t>(s_in);
    if (s < 3600) return std::format("{}m{:02}s", s / 60, s % 60);
    if (s < 86400 * 2) return std::format("{}h{:02}m", s / 3600, s % 3600 / 60);
    return std::format("{}d{:02}h", s / 86400, s % 86400 / 3600);
}

std::string bytes_h(double n) { return human_bytes(std::max(n, 0.0)); }

double jnum(const Json& o, std::string_view k) {
    const Json* v = o.get(k);
    return v ? v->as_num() : 0;
}

std::string_view jstr(const Json& o, std::string_view k) {
    const Json* v = o.get(k);
    return v ? v->as_str() : std::string_view();
}

// Zig truncates the key to 30 bytes before padding ({s:<30} of key[0..@min(30, len)]).
// At most 30 bytes, cut on a UTF-8 boundary (Zig sys.utf8Prefix).
std::string key30(std::string_view k) {
    if (k.size() <= 30) return std::string(k);
    size_t n = 30;
    while (n > 0 && (static_cast<unsigned char>(k[n]) & 0xC0) == 0x80) n--;
    return std::string(k.substr(0, n));
}

}  // namespace

int cmd_jobs(Config& cfg, const std::optional<std::string>& host, const std::optional<std::string>& since_arg,
             const std::optional<std::string>& by, bool as_json) {
    auto src = Source::open(cfg, host);
    if (!src) return 1;
    auto since = parse_since(since_arg, "7d");
    if (!since) return 1;
    auto text = src->jobs_json(*since);
    if (!text) return report_fail(text.error());
    if (as_json && !by) {
        out_write(*text);
        out_write("\n");
        out_flush();
        return 0;
    }
    std::optional<std::string> key_field;
    if (by) {
        if (*by == "label" || *by == "as" || *by == "repo") key_field = *by;
        else if (*by == "agent" || *by == "requester") key_field = "as";
        else {
            eprint("vitals: --by takes label, as (requester) or repo\n");
            return 1;
        }
    }
    // the reply comes from the socket or the network: anything but an
    // object is Corrupt
    auto v = Json::parse(*text);
    if (!v || v->type != Json::Type::Obj) {
        eprint("vitals: Corrupt\n");
        return 1;
    }
    std::vector<JobRow> rows;
    const int64_t now = now_s();
    for (int pi = 0; pi < 2; pi++) {
        const Json* arr = v->get(pi == 0 ? "live" : "done");
        if (!arr || arr->type != Json::Type::Arr) continue;
        for (const Json& o : arr->items) {
            if (o.type != Json::Type::Obj) continue;
            const std::string_view key = key_field ? jstr(o, *key_field) : jstr(o, "lease");
            JobRow* r = nullptr;
            if (key_field)
                for (auto& row : rows)
                    if (row.key == key) r = &row;
            if (!r) {
                r = &rows.emplace_back();
                const std::string_view label = jstr(o, "label");
                r->key = std::string(!key_field && !label.empty() ? label : key);
            }
            const double wall = jnum(o, "wall");
            r->count++;
            if (pi == 0) r->live++;
            r->wall += wall;
            r->res_core_s += jnum(o, "res_cores") * wall;
            r->used_core_s += jnum(o, "cores_avg") * wall;
            r->p95_max = std::max(r->p95_max, jnum(o, "cores_p95"));
            r->mem_peak = std::max(r->mem_peak, jnum(o, "mem_peak"));
            r->res_mem = std::max(r->res_mem, jnum(o, "res_mem"));
            r->vram_peak = std::max(r->vram_peak, jnum(o, "vram_peak"));
            r->gpu_s += jnum(o, "gpu_active_s");
            r->wh += jnum(o, "e_wh");
            r->last_end = std::max(r->last_end, o.get("end") ? jnum(o, "end") : static_cast<double>(now));
        }
    }
    // stable sort by energy, descending
    std::ranges::stable_sort(rows, [](const JobRow& a, const JobRow& b) { return a.wh > b.wh; });
    const auto price = src->num("price_per_kwh");
    const std::string cur(src->get("currency").value_or("$"));
    if (as_json) {
        out_write("[");
        for (size_t i = 0; i < rows.size(); i++) {
            const JobRow& r = rows[i];
            if (i > 0) out_write(",");
            out_write("{\"key\":");
            json_str_out(r.key);
            out(",\"jobs\":{},\"live\":{},\"wall_s\":{},\"reserved_core_h\":{},\"used_core_h\":{},\"cores_p95_max\":{},"
                "\"mem_peak\":{},\"res_mem\":{},\"vram_peak\":{},\"gpu_active_s\":{},\"wh\":{},\"cost\":",
                r.count, r.live, zfmt(r.wall, 0), zfmt(r.res_core_s / 3600, 2), zfmt(r.used_core_s / 3600, 2), zfmt(r.p95_max, 2),
                zfmt(r.mem_peak, 0), zfmt(r.res_mem, 0), zfmt(r.vram_peak, 0), zfmt(r.gpu_s, 0), zfmt(r.wh, 2));
            json_num_out(price.has_value(), r.wh / 1000 * price.value_or(0));
            out_write("}");
        }
        out_write("]\n");
    } else {
        out("{}  ·  jobs since {}{}\n\n", src->label, fmt_time(*since), src->remote() ? "" : " (finished jobs only)");
        out("{} {} {} {} {} {} {} {} {} {}\n", padl(key_field ? *key_field : "job", 30), padr("n", 4), padr("wall", 8),
            padr("core-h used/res", 13), padr("p95", 5), padr("mem peak/res", 15), padr("vram", 7), padr("gpu-h", 6), padr("energy", 9),
            padr("cost", 8));
        for (const JobRow& r : rows) {
            const std::string k = key30(r.key.empty() ? std::string_view("(none)") : std::string_view(r.key));
            const std::string cb = std::format("{}/{}", zfmt(r.used_core_s / 3600, 1), zfmt(r.res_core_s / 3600, 1));
            const std::string mb = std::format("{}/{}", bytes_h(r.mem_peak), r.res_mem > 0 ? bytes_h(r.res_mem) : "-");
            const std::string vb = r.vram_peak > 0 ? bytes_h(r.vram_peak) : "-";
            const std::string eb = std::format("{}Wh", zfmt(r.wh, 1));
            const std::string kb = price ? std::format("{}{}", cur, zfmt(r.wh / 1000 * *price, 2)) : "-";
            out("{} {:>4} {} {} {} {} {} {} {} {}{}\n", padl(k, 30), r.count, padr(dur(r.wall), 8), padr(cb, 13), padr(zfmt(r.p95_max, 1), 5),
                padr(mb, 15), padr(vb, 7), padr(zfmt(r.gpu_s / 3600, 1), 6), padr(eb, 9), padr(kb, 8), r.live > 0 ? "  (running)" : "");
        }
        if (rows.empty()) {
            // why nothing is listed: tracking off (info jobs=0), agent-coord not
            // installed (the answer's agent_coord is false), or no jobs
            auto ji = src->get("jobs");
            const Json* ac = v->get("agent_coord");
            const char* note = ji && *ji == "0"                                       ? kJobsMsgOff
                               : ac && ac->type == Json::Type::Bool && !ac->b ? kJobsMsgNoAgentCoord
                                                                                : "no agent-coord jobs in this period";
            out("{}\n", note);
        }
    }
    out_flush();
    return 0;
}

// ------------------------------------------------------------------ export

int cmd_export(Config& cfg, const std::optional<std::string>& host, const std::optional<std::string>& since_arg,
               const std::optional<std::string>& until_arg, const std::optional<std::string>& step_arg,
               const std::optional<std::string>& metrics, bool with_wall) {
    auto src = Source::open(cfg, host);
    if (!src) return 1;
    auto start_raw = parse_since(since_arg, "1d");
    if (!start_raw) return 1;
    int64_t end = now_s();
    if (until_arg) {
        auto u = parse_time(*until_arg, now_s());
        if (!u) return 1;
        end = *u;
    }
    if (end <= *start_raw) return 1;
    const int64_t span = sat_sub(end, *start_raw);
    // the store cannot hold times outside +-2^62 s; refusing them here keeps
    // the bucket arithmetic below from overflowing
    if (!sane_time(*start_raw) || !sane_time(end)) return 1;
    uint32_t step = 0;
    if (step_arg) {
        auto d = parse_duration(*step_arg);
        if (!d || *d < 0 || *d > UINT32_MAX) return 1;  // BadArgs
        step = static_cast<uint32_t>(*d);
    } else {
        step = pick_step(src->interval, span, 200000);
    }
    step = std::max(step, src->interval);
    if (div_floor(span, step) > 200000) step = pick_step(src->interval, span, 200000);
    const int64_t start = *start_raw - mod_floor(*start_raw, step);
    // before the columns are allocated (daemon or not)
    if (const char* e = check_query(start, end, step, {})) return report_fail(fail(e).error());
    std::vector<std::string_view> names;
    if (metrics) {
        Split it(*metrics, ',');
        while (auto n = it.next())
            if (!n->empty()) names.push_back(*n);
    } else {
        for (const auto& n : src->names)
            if (summary_wanted(n)) names.push_back(n);
    }
    // one column at a time keeps frames small
    const auto nb = static_cast<size_t>(div_floor(end - start + step - 1, step));
    std::vector<std::vector<double>> cols;
    cols.reserve(names.size());
    for (auto n : names) {
        auto& col = cols.emplace_back(nb, NAN);
        const std::string_view one[1] = {n};
        auto f = src->query(one, start, end, step);
        if (!f) return report_fail(f.error());
        if (f->series.empty()) continue;
        const RSeries& s = f->series[0];
        for (size_t i = 0; i < s.b.size() && i < nb; i++)
            if (s.b[i].n > 0) col[i] = real(s.b[i].avg, s.scale);
    }
    std::optional<std::vector<double>> wall_col;
    if (with_wall) {
        const auto inputs = energy_inputs(src->names);
        if (!inputs.empty()) {
            std::vector<std::string_view> qn(inputs.begin(), inputs.end());
            auto f = src->query(qn, start, end, step);
            if (!f) return report_fail(f.error());
            auto& wc = wall_col.emplace(nb, NAN);
            const EnergyParams p = src->params();
            for (size_t i = 0; i < nb && i < f->nb; i++)
                if (auto w = energy_wall(frame_look(*f, i), src->names, p)) wc[i] = w->watts;
        }
    }
    std::string line = "time,unix";
    for (auto n : names) {
        line += ',';
        line += n;
    }
    if (wall_col) line += ",wall_w";
    line += '\n';
    out_write(line);
    for (size_t i = 0; i < nb; i++) {
        bool any = false;
        for (const auto& c : cols) any = any || !std::isnan(c[i]);
        if (!any) continue;
        const int64_t ts = start + static_cast<int64_t>(i) * step;
        const auto tt = static_cast<time_t>(printable_time(ts));
        std::tm tm{};
#if VITALS_WINDOWS
        localtime_s(&tm, &tt);
#else
        localtime_r(&tt, &tm);
#endif
        line = std::format("{:04}-{:02}-{:02}T{:02}:{:02}:{:02},{}", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min,
                           tm.tm_sec, ts);
        for (const auto& c : cols) {
            line += ',';
            if (!std::isnan(c[i])) zfmt_to(line, c[i]);
        }
        if (wall_col) {
            line += ',';
            if (!std::isnan((*wall_col)[i])) zfmt_to(line, (*wall_col)[i], 1);
        }
        line += '\n';
        out_write(line);
    }
    out_flush();
    return 0;
}

}  // namespace vitals
