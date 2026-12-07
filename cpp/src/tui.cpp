// vitals TUI (tui.zig): data model, daemon connection with reconnect and a
// per-host cache, zoom queries, local sampling, the event loop and --dump.
// Views: btop.cpp (default), tui_classic.cpp, fleet.cpp, jobsview.cpp.
#include <arpa/inet.h>
#include <fcntl.h>
#include <ifaddrs.h>
#include <netinet/in.h>
#include <poll.h>
#include <sys/resource.h>
#include <unistd.h>

#include <algorithm>
#include <csignal>
#include <cmath>
#include <ctime>

#include "btheme.hpp"
#include "collect.hpp"
#include "fleet.hpp"
#include "tui_app.hpp"

namespace vitals {

int g_privacy = 0;

// ------------------------------------------------------------ formatting

std::string zdw(double v, int prec, size_t width, char align) {
    std::string t = zfmt(v, prec);
    if (t.size() >= width) return t;
    std::string pad(width - t.size(), ' ');
    return align == '<' ? t + pad : pad + t;
}

std::string human(double n, std::string_view suffix) {
    static constexpr std::string_view units[] = {"B", "K", "M", "G", "T"};
    for (size_t i = 0; i < 5; i++) {
        if (std::fabs(n) < 1000 || i == 4) {
            if (i == 0) return fmtc(16, "{}B{}", zd(n, 0), suffix);
            if (std::fabs(n) < 100) return fmtc(16, "{}{}{}", zd(n, 1), units[i], suffix);
            return fmtc(16, "{}{}{}", zd(n, 0), units[i], suffix);
        }
        n /= 1024;
    }
    return "?";
}

std::string watts_str(double w) {
    if (w < 10) return fmtc(16, "{}W", zd(w, 1));
    return fmtc(16, "{}W", zd(w, 0));
}

Style pct_color(OptD p) {
    if (!p) return Style::dimmed();
    if (*p >= 85) return Style::fgc(kRed);
    if (*p >= 60) return Style::fgc(kYellow);
    return Style::fgc(kGreen);
}

std::string local_hms(int64_t t) {
    auto tt = static_cast<time_t>(t);
    std::tm tm{};
    localtime_r(&tt, &tm);
    return std::format("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec);
}

std::string masked(int level, std::string_view prefix, size_t n, std::string_view real) {
    if (g_privacy < level) return std::string(real);
    return std::format("{}{}", prefix, n);
}

// ------------------------------------------------------------ directory

void Dir::reset(size_t n) {
    names.assign(n, std::string());
    scales.assign(n, 1);
    vals.assign(n, kMissing);
    map_.clear();
}

void Dir::set(size_t i, std::string_view name, uint32_t scale) {
    names[i].assign(name);
    scales[i] = scale == 0 ? 1 : scale;
}

void Dir::truncate(size_t n) {
    names.resize(n);
    scales.resize(n);
    vals.resize(n);
    index();
}

void Dir::index() {
    map_.clear();
    map_.reserve(names.size());
    for (size_t i = 0; i < names.size(); i++) map_.try_emplace(names[i], static_cast<uint32_t>(i));
}

int Dir::find(std::string_view name) const {
    auto it = map_.find(name);
    return it == map_.end() ? -1 : static_cast<int>(it->second);
}

OptD Dir::get(std::string_view name) const {
    int i = find(name);
    if (i < 0) return std::nullopt;
    int64_t v = vals[static_cast<size_t>(i)];
    if (v == kMissing) return std::nullopt;
    return static_cast<double>(v) / static_cast<double>(scales[static_cast<size_t>(i)]);
}

// ------------------------------------------------------------ info

std::optional<std::string_view> Info::get(std::string_view key) const {
    Split it(buf_, '\n');
    while (auto line = it.next()) {
        size_t eq = line->find('=');
        if (eq == std::string_view::npos) continue;
        if (line->substr(0, eq) == key) return line->substr(eq + 1);
    }
    return std::nullopt;
}

OptD Info::num(std::string_view key) const {
    auto v = get(key);
    if (!v) return std::nullopt;
    auto x = parse_f64(*v);
    if (!x || !std::isfinite(*x)) return std::nullopt;
    return x;
}

// ------------------------------------------------------------ lookups

FrameIndex::FrameIndex(const RFrame& fr) : f(fr) {
    map_.reserve(fr.series.size());
    for (size_t i = 0; i < fr.series.size(); i++) map_.try_emplace(fr.series[i].name, static_cast<uint32_t>(i));
}

const RSeries* FrameIndex::find(std::string_view name) const {
    auto it = map_.find(name);
    return it == map_.end() ? nullptr : &f.series[it->second];
}

namespace {
OptD bucket_avg(const RSeries& s, size_t i) {
    if (i >= s.b.size()) return std::nullopt;
    const Bucket& bk = s.b[i];
    if (bk.n == 0) return std::nullopt;
    return static_cast<double>(bk.avg) / static_cast<double>(s.scale == 0 ? 1 : s.scale);
}
}  // namespace

OptD Look::get(std::string_view name) const {
    if (d != nullptr) return d->get(name);
    const RSeries* s = fx->find(name);
    if (s == nullptr) return std::nullopt;
    return bucket_avg(*s, i);
}

// ------------------------------------------------------------ tracks

namespace {
bool isdig(char c) { return c >= '0' && c <= '9'; }
}  // namespace

bool Tracks::wanted(std::string_view name) {
    size_t n = name.size();
    if (name.starts_with("c.") && n > 2 && isdig(name[2])) return true;
    if (name.starts_with("d.") && name.ends_with(".u")) return true;
    if (name.starts_with("t.c.") || name == "t.cpu") return true;
    if (n > 2 && (name[0] == 'g' || name[0] == 'm') && isdig(name[1]) && name.ends_with(".t")) return true;
    if (n > 2 && (name[0] == 'g' || name[0] == 'a' || name[0] == 'm') && isdig(name[1]) &&
        (name.ends_with(".mem") || name.ends_with(".vram") || name.ends_with(".gtt")))
        return true;
    static constexpr std::string_view fixed[] = {"mem.used", "mem.avail", "mem.cache", "mem.free", "mem.app",
                                                 "mem.wired", "mem.comp", "zram.mem", "swap.used"};
    return std::ranges::find(fixed, name) != std::end(fixed);
}

void Tracks::clear() {
    v.clear();
    map_.clear();
}

int Tracks::find(std::string_view name) const {
    auto it = map_.find(name);
    return it == map_.end() ? -1 : static_cast<int>(it->second);
}

void Tracks::sync(const Dir& d) {
    for (const std::string& name : d.names) {
        if (!wanted(name) || find(name) >= 0) continue;
        map_.try_emplace(name, static_cast<uint32_t>(v.size()));
        v.push_back(Track{name, Hist{}, {}});
    }
}

void Tracks::push(const Look& l) {
    for (Track& t : v) t.hist.push(l.get(t.name));
}

// ------------------------------------------------------------ derivations

std::vector<GpuDesc> gpus_of(const Info& info, size_t cap) {
    std::vector<GpuDesc> out;
    Split it(info.text(), '\n');
    while (auto l = it.next()) {
        if (!l->starts_with("gpu.")) continue;
        size_t eq = l->find('=');
        if (eq == std::string_view::npos) continue;
        if (out.size() == cap) break;
        if (eq <= 4) continue;  // "gpu.=x": no prefix (Zig 627a5cd skips it)
        std::string_view pre = l->substr(4, eq - 4);
        GpuDesc g;
        // Zig indexes pre[0] unchecked: "gpu.=x" from a peer panics it
        g.kind = !pre.empty() && pre[0] == 'g' ? GpuKind::Nvidia
                 : !pre.empty() && pre[0] == 'a' ? GpuKind::Amd
                                                 : GpuKind::Apple;
        g.name = std::string(l->substr(eq + 1));
        g.prefix = std::string(pre.substr(0, 8));
        out.push_back(std::move(g));
    }
    return out;
}

std::string_view App::iface_kind(std::string_view name) const {
    std::string kb = fmtc(64, "if.{}", name);
    if (kb.empty()) return "";
    return info.get(kb).value_or("");
}

Power power_of(const Info& info, const Look& l) {
    Power p;
    if (OptD sysw = l.get("p.sys")) {
        p.add("CPU", l.get("p.cpu"));
        p.add("GPU", l.get("p.gpu"));
        if (OptD a = l.get("p.ane"); a && *a > 0.05) p.add("ANE", a);
        if (OptD a = l.get("p.dram")) p.add("DRAM", a);
        if (OptD a = l.get("p.display"); a && *a > 0.05) p.add("Display", a);
        double known = 0;
        for (const PPart& x : p.parts) known += x.w.value_or(0);
        if (*sysw - known > 0.05) p.add("Other", *sysw - known);
        p.total = sysw;
        p.label = "whole Mac";
        return p;
    }
    if (OptD apu = l.get("p.apu")) {
        OptD gfx = l.get("p.apu.gfx");
        p.add("CPU", l.get("p.apu.cpu"));
        if (gfx) {
            p.add("GPU", gfx);
            p.add("SoC", l.get("p.apu.soc"));
        } else {
            p.add("GPU+SoC", l.get("p.apu.soc"));
        }
        p.total = apu;
        p.label = "chip";
        return p;
    }
    if (OptD cpuw = l.get("p.cpu")) {
        p.add("CPU", cpuw);
        p.add("GPU", l.get("p.gpu"));
        p.total = *cpuw + l.get("p.gpu").value_or(0) + l.get("p.ane").value_or(0);
        p.label = "chip";
        return p;
    }
    OptD pkg = l.get("p.pkg");
    p.add("CPU", pkg);
    double gsum = 0;
    size_t ng = 0;
    for (const GpuDesc& g : gpus_of(info)) {
        OptD w = l.get(fmtc(32, "{}.pw", g.prefix));
        OptD lim = l.get(fmtc(32, "{}.pl", g.prefix));
        p.add("GPU", w, lim);
        if (w) {
            gsum += *w;
            ng++;
        }
    }
    if (pkg && ng > 0) {
        p.total = *pkg + gsum;
        p.label = "CPU+GPU";
    } else if (ng > 0) {
        p.total = gsum;
        p.label = "GPU only";
        p.note = std::string(info.get("note.rapl").value_or("CPU power: RAPL is root-only (install vitals-rapl)"));
    } else if (pkg) {
        p.total = pkg;
        p.label = "CPU";
    }
    return p;
}

Derived App::derive(const Look& l) const {
    Derived d;
    d.cpu = l.get("cpu");
    OptD u = l.get("mem.used"), t = l.get("mem.total");
    if (u && t && *t > 0) d.ram = 100 * *u / *t;
    auto gd = gpus();
    for (size_t i = 0; i < gd.size(); i++) d.gpu[i] = l.get(fmtc(32, "{}.u", gd[i].prefix));
    d.watts = power_of(info, l).total;
    double rx = 0, tx = 0;
    bool any = false;
    for (const std::string& name : dir.names) {
        if (!name.starts_with("n.")) continue;
        bool is_rx = name.ends_with(".rx");
        if (!is_rx && !name.ends_with(".tx")) continue;
        // Zig slices name[2 .. len-3] unchecked and panics on "n.rx"
        auto ifn = mid(name, 2, 3);
        if (!ifn) continue;
        std::string_view kind = iface_kind(*ifn);
        if (kind != "ether" && kind != "wifi") continue;
        OptD v = l.get(name);
        if (!v) continue;
        any = true;
        (is_rx ? rx : tx) += *v * 1024;
    }
    if (any) {
        d.rx = rx;
        d.tx = tx;
    }
    return d;
}

// ------------------------------------------------------------ app state

struct LocalSrc {
    Registry reg;
    std::unique_ptr<Collector> col;
    Sample sample;
};

struct HostCache {
    int64_t saved = 0, last_t = 0;
    uint32_t interval_s = 1;
    Dir dir;
    Info info;
    Tracks tracks;
    Hist h_cpu, h_watts, h_ram, h_rx, h_tx;
    std::array<Hist, kMaxGpus> h_gpu;
    std::string jobs;
};

namespace {
volatile sig_atomic_t g_quit = 0;
int g_wake_fd = -1;
}  // namespace

App::App(Config& c) : cfg(&c) {}
App::~App() = default;

namespace {

// Move the loaded host's state into the cache, leaving the app empty.
void save_host(App& app) {
    if (app.loaded < 0) return;
    auto i = static_cast<size_t>(app.loaded);
    app.loaded = -1;
    if (i >= kMaxCached || app.dir.size() == 0) return;
    auto hc = std::make_unique<HostCache>();
    hc->saved = now_s();
    hc->last_t = app.last_t;
    hc->interval_s = app.interval_s;
    hc->dir = std::move(app.dir);
    hc->info = app.info;
    hc->tracks = std::move(app.tracks);
    hc->h_cpu = app.h_cpu;
    hc->h_gpu = app.h_gpu;
    hc->h_watts = app.h_watts;
    hc->h_ram = app.h_ram;
    hc->h_rx = app.h_rx;
    hc->h_tx = app.h_tx;
    hc->jobs = std::move(app.jobs.raw);
    app.jobs.raw.clear();
    app.dir = Dir{};
    app.tracks = Tracks{};
    app.cache[i] = std::move(hc);
}

// Restore host i from the cache if younger than the TTL; returns when it was saved.
std::optional<int64_t> restore_host(App& app, size_t i) {
    if (i >= kMaxCached || !app.cache[i]) return std::nullopt;
    std::unique_ptr<HostCache> hc = std::move(app.cache[i]);
    if (now_s() - hc->saved > app.cache_ttl) return std::nullopt;
    app.dir = std::move(hc->dir);
    app.tracks = std::move(hc->tracks);
    app.info = hc->info;
    app.last_t = hc->last_t;
    app.interval_s = hc->interval_s;
    app.h_cpu = hc->h_cpu;
    app.h_gpu = hc->h_gpu;
    app.h_watts = hc->h_watts;
    app.h_ram = hc->h_ram;
    app.h_rx = hc->h_rx;
    app.h_tx = hc->h_tx;
    if (!hc->jobs.empty()) app.jobs.restore(hc->jobs, hc->saved);
    return hc->saved;
}

// Swap the shown state to host_i (save the old host's, restore the new
// one's from the cache or start empty). Returns when a cached snapshot was saved.
std::optional<int64_t> switch_state(App& app) {
    save_host(app);
    app.jobs.reset();
    auto got = restore_host(app, app.host_i);
    app.cached_at = got.value_or(0);
    if (!got) {
        app.h_cpu.clear();
        for (Hist& h : app.h_gpu) h.clear();
        app.h_watts.clear();
        app.h_rx.clear();
        app.h_tx.clear();
        app.h_ram.clear();
        app.tracks.clear();
        app.dir.reset(0);
        app.info.set("");
        app.last_t = 0;
    }
    app.loaded = static_cast<long>(app.host_i);
    app.z_dirty = true;
    app.have_data = got.has_value();
    app.connect_ns = mono_ns();
    app.slow_painted = false;
    app.status_msg.clear();
    return got;
}

// ------------------------------------------------------------ frames

void push_derived(App& app, const Derived& d) {
    app.h_cpu.push(d.cpu);
    for (size_t i = 0; i < kMaxGpus; i++) app.h_gpu[i].push(d.gpu[i]);
    app.h_watts.push(d.watts);
    app.h_ram.push(d.ram);
    app.h_rx.push(d.rx);
    app.h_tx.push(d.tx);
}

void push_hist(App& app) {
    Look l = Look::dir(app.dir);
    push_derived(app, app.derive(l));
    app.tracks.push(l);
}

void on_directory(App& app, std::string_view p) {
    Reader r(p);
    if (!r.u32()) return;
    auto n = r.u16();
    if (!n) return;
    // the same directory again (resubscribe, restored host): keep values
    if (*n == app.dir.size() && *n > 0) {
        Reader r2 = r;
        bool same = true;
        for (size_t i = 0; i < *n && same; i++) {
            auto name = r2.str16();
            auto scale = name ? r2.u32() : std::nullopt;
            if (!name || !scale) same = false;
            else if (*name != app.dir.names[i] || (*scale == 0 ? 1 : *scale) != app.dir.scales[i]) same = false;
        }
        if (same) {
            app.tracks.sync(app.dir);
            return;
        }
    }
    app.dir.reset(*n);
    for (size_t i = 0; i < *n; i++) {
        auto name = r.str16();
        auto scale = name ? r.u32() : std::nullopt;
        if (!name || !scale) {
            // truncated: keep what arrived (Zig leaves the rest undefined)
            app.dir.truncate(i);
            break;
        }
        app.dir.set(i, *name, *scale);
    }
    app.dir.index();
    app.tracks.sync(app.dir);
}

void on_live(App& app, std::string_view p) {
    Reader r(p);
    auto t = r.i64();
    auto n = t ? r.u16() : std::nullopt;
    if (!n) return;
    for (size_t i = 0; i < *n; i++) {
        auto v = r.i32();
        if (!v) return;
        if (i < app.dir.size()) app.dir.vals[i] = *v == kNone32 ? kMissing : *v;
    }
    app.last_t = *t;
    app.have_data = true;
    app.cached_at = 0;
    push_hist(app);
}

void on_result(App& app, std::string_view payload) {
    auto f = RFrame::decode(payload);
    if (!f) return;
    FrameIndex fx(*f);
    size_t n = std::min<size_t>(f->nb, kZCap);
    app.z.n = n;
    app.z.start = f->start;
    app.z.end = sat_add(f->start, sat_mul(int64_t{f->nb}, int64_t{f->step}));
    app.z.tier = f->tier.substr(0, 8);
    double kwh = 0;
    for (size_t i = 0; i < n; i++) {
        Look l{nullptr, &fx, i};
        Derived d = app.derive(l);
        app.z.cpu[i] = opt_f(d.cpu);
        for (size_t g = 0; g < kMaxGpus; g++) app.z.gpu[g][i] = opt_f(d.gpu[g]);
        app.z.watts[i] = opt_f(d.watts);
        app.z.rx[i] = opt_f(d.rx);
        app.z.tx[i] = opt_f(d.tx);
        app.z.ram[i] = opt_f(d.ram);
        if (d.watts) kwh += *d.watts * static_cast<double>(f->step) / 3.6e6;
    }
    app.z.kwh = kwh;
    for (Track& t : app.tracks.v) {
        t.z.clear();
        const RSeries* sr = fx.find(t.name);
        if (sr == nullptr) continue;
        t.z.resize(n);
        for (size_t i = 0; i < n; i++) t.z[i] = opt_f(bucket_avg(*sr, i));
    }
}

void on_info(App& app, std::string_view p) { app.info.set(p); }

// Wait for one frame of type want and copy its payload; directory, info and
// jobs frames meanwhile are applied, live frames kept for later.
std::optional<std::string> await_frame(App& app, char want, int timeout_ms) {
    if (!app.conn) return std::nullopt;
    Conn& cn = *app.conn;
    for (;;) {
        while (auto fr = cn.poll()) {
            if (fr->type == want) return std::string(fr->payload);
            switch (fr->type) {
            case 'D': on_directory(app, fr->payload); break;
            case 'I': on_info(app, fr->payload); break;
            case 'J': app.jobs.on_jobs(fr->payload); break;
            case 'L': app.pend_live.assign(fr->payload); break;
            case 'E': return std::nullopt;
            default: break;
            }
        }
        if (cn.corrupt()) return std::nullopt;
        if (cn.fill(timeout_ms) != Fill::Data) return std::nullopt;
    }
}

void drain_frames(App& app) {
    if (!app.conn) return;
    while (auto fr = app.conn->poll()) {
        switch (fr->type) {
        case 'D': on_directory(app, fr->payload); break;
        case 'L': on_live(app, fr->payload); break;
        case 'I': on_info(app, fr->payload); break;
        case 'J': app.jobs.on_jobs(fr->payload); break;
        case 'R': on_result(app, fr->payload); break;
        default: break;
        }
    }
}

// Names of the series needed for graphs (history queries).
std::vector<std::string_view> graph_names(const App& app) {
    static constexpr std::string_view fixed[] = {"cpu",   "mem.used", "mem.total", "p.pkg", "p.core",    "p.apu",
                                                 "p.apu.cpu", "p.apu.soc", "p.apu.gfx", "p.sys", "p.cpu", "p.gpu",
                                                 "p.ane", "p.dram",   "p.display", "p.wall"};
    constexpr size_t cap = 512;
    std::vector<std::string_view> buf(std::begin(fixed), std::end(fixed));
    for (const std::string& name : app.dir.names) {
        if (buf.size() + 1 >= cap) break;
        size_t l = name.size();
        bool is_gpu = l > 2 && (name[0] == 'g' || name[0] == 'a' || name[0] == 'm') && isdig(name[1]) &&
                      (name.ends_with(".u") || name.ends_with(".pw"));
        bool is_net = name.starts_with("n.") && (name.ends_with(".rx") || name.ends_with(".tx"));
        if (is_gpu || is_net) buf.push_back(name);
    }
    for (const Track& t : app.tracks.v) {
        if (buf.size() >= cap) break;
        buf.push_back(t.name);
    }
    return buf;
}

// Fill the live rings from the daemon's recent raw history (the whole ring,
// or only the gap since `since` for a host restored from the cache), then
// seed values still missing from the newest bucket.
void prefill(App& app, std::optional<int64_t> since) {
    if (!app.conn) return;
    auto info = await_frame(app, 'I', 3000);
    if (!info) return;
    app.info.set(*info);
    {
        // remote value: clamped (Zig 4b59f09 panicked on huge or NaN values)
        double iv = app.info.num("interval").value_or(1);
        app.interval_s = !(iv > 0) ? 0 : iv >= 3600 ? 3600 : static_cast<uint32_t>(iv);
        if (app.interval_s == 0) app.interval_s = 1;
    }
    if (app.dir.size() == 0) {
        auto d = await_frame(app, 'D', 3000);
        if (!d) return;
        on_directory(app, *d);
    }
    {
        auto names = graph_names(app);
        int64_t now = now_s();
        int64_t iv = app.interval_s;
        int64_t start = now - static_cast<int64_t>(Hist::N) * iv;
        if (since) {
            if (now - *since < iv) return;
            if (*since > start) start = *since;
        }
        std::string b;
        encode_query(b, start, now, static_cast<uint32_t>(iv), names);
        if (!app.conn->send(b)) return;
    }
    auto pl = await_frame(app, 'R', 5000);
    if (!pl) return;
    auto f = RFrame::decode(*pl);
    if (!f) return;
    FrameIndex fx(*f);
    // only the last Hist::N buckets can stay in the rings
    size_t first = f->nb > Hist::N ? f->nb - Hist::N : 0;
    for (size_t i = first; i < f->nb; i++) {
        Look l{nullptr, &fx, i};
        push_derived(app, app.derive(l));
        app.tracks.push(l);
    }
    for (size_t di = 0; di < app.dir.size(); di++) {
        if (app.dir.vals[di] != kMissing) continue;
        const RSeries* sr = fx.find(app.dir.names[di]);
        if (sr == nullptr) continue;
        for (size_t k = std::min<size_t>(f->nb, sr->b.size()); k > 0; k--) {
            OptD v = bucket_avg(*sr, k - 1);
            if (!v) continue;
            app.dir.vals[di] = f2i(std::round(*v * static_cast<double>(app.dir.scales[di])));
            app.have_data = true;
            break;
        }
    }
}

// ------------------------------------------------------------ local sampling

void start_local(App& app) {
    if (app.local) return;
    auto l = std::make_unique<LocalSrc>();
    auto col = make_collector(l->reg);
    if (!col) return;
    l->col = std::move(*col);
    app.interval_s = app.cfg->interval;
    std::string ib = fmtc(256, "host={}\nsource=local\n", hostname_short());
    l->sample.reset(l->reg.size(), now_s());
    (void)l->col->sample(l->sample);
    l->col->info(ib);
    if (app.cfg->price_per_kwh)
        ib += fmtc(256, "price_per_kwh={}\ncurrency={}\n", zd(*app.cfg->price_per_kwh), app.cfg->currency);
    ib += fmtc(256, "baseline_watts={}\npsu_efficiency={}\n", zd(app.cfg->baseline_watts), zd(app.cfg->psu_efficiency));
    app.info.set(ib);
    app.local = std::move(l);
}

void stop_local(App& app) { app.local.reset(); }

void local_sample(App& app) {
    LocalSrc* l = app.local.get();
    if (l == nullptr) return;
    l->sample.reset(l->reg.size(), now_s());
    if (!l->col->sample(l->sample)) return;
    if (app.dir.size() != l->reg.size()) {
        app.dir.reset(l->reg.size());
        for (size_t i = 0; i < l->reg.size(); i++) app.dir.set(i, l->reg[i].name, l->reg[i].scale);
        app.dir.index();
        app.tracks.sync(app.dir);
    }
    for (size_t i = 0; i < l->sample.vals.size() && i < app.dir.size(); i++) app.dir.vals[i] = l->sample.vals[i];
    app.have_data = true;
    app.last_t = l->sample.t;
    push_hist(app);
}

// ------------------------------------------------------------ connection

void paint_now(App& app) {
    if (!app.tty) return;
    size_t w = 0, h = 0;
    term_size(1, w, h);
    if (w != app.scr.w || h != app.scr.h) app.scr.resize(w, h);
    app.draw();
    app.bytes_out += app.scr.flush(1);
}

uint64_t schedule_reconnect(App& app) {
    app.backoff_ms = app.backoff_ms == 0 ? 1000 : std::min<uint64_t>(app.backoff_ms * 2, 10000);
    app.reconnect_at_ns = mono_ns() + app.backoff_ms * 1000000ull;
    return app.backoff_ms / 1000;
}

void conn_lost(App& app, std::string_view why) {
    app.conn.reset();
    uint64_t wait = schedule_reconnect(app);
    app.set_status(std::format("daemon connection {}; reconnecting in {}s (r now)", why, wait));
}

void connect_host(App& app) {
    app.conn.reset();
    auto since = switch_state(app);
    app.connecting = true;
    paint_now(app);
    const HostCfg h = app.hosts[app.host_i];
    auto fd = proto_connect(h.addr);
    if (!fd) {
        uint64_t wait = schedule_reconnect(app);
        if (app.host_i == 0) {
            start_local(app);
            app.set_status(std::format("no daemon on {}: sampling locally, retrying in {}s",
                                       g_privacy >= 1 ? std::string_view("this host") : std::string_view(h.addr), wait));
        } else {
            if (g_privacy >= 1)
                app.set_status(std::format("cannot connect to {}; retrying in {}s (r now)", app.host_name(), wait));
            else
                app.set_status(std::format("cannot connect to {} ({}); retrying in {}s (r now)", h.name, h.addr, wait));
            if (!app.have_data) {
                app.info.set("");
                app.dir.reset(0);
            }
        }
        app.connecting = false;
        return;
    }
    app.reconnect_at_ns = 0;
    app.backoff_ms = 0;
    app.last_frame_ns = mono_ns();
    stop_local(app);
    app.conn.emplace(std::move(*fd));
    std::string b;
    { FrameBuilder f(b, 'i'); }
    { FrameBuilder f(b, 's'); }
    (void)app.conn->send(b);
    app.status_msg.clear();
    app.pend_live.clear();
    app.connecting = false;
    paint_now(app);
    prefill(app, since);
    if (!app.pend_live.empty()) {
        std::string pl = std::move(app.pend_live);
        app.pend_live.clear();
        on_live(app, pl);
    }
    app.connecting = false;
}

// ------------------------------------------------------------ zoom

size_t graph_width(const App& app) {
    size_t cols = app.scr.w;
    if (cols < 84) return std::min<size_t>(cols, 72);
    return (cols - 3) / 2;
}

void refresh_zoom(App& app, size_t width) {
    app.z_dirty = false;
    app.z_last_ns = mono_ns();
    app.z_width = width;
    if (!app.conn) {
        app.z.n = 0;
        app.set_status("history needs the daemon (vitals daemon)");
        return;
    }
    int64_t span = kModeSpan[app.mode];
    int64_t end = now_s() - app.offset;
    int64_t start = end - span;
    size_t want = app.style == StyleKind::Btop ? 2 * app.scr.w : width;
    size_t nb = std::max<size_t>(std::min(want, kZCap), 8);
    int64_t stp = div_floor(span, static_cast<int64_t>(nb));
    auto step = static_cast<uint32_t>(stp < 1 ? 1 : stp);
    auto names = graph_names(app);
    std::string b;
    encode_query(b, start, end, step, names);
    (void)app.conn->send(b);
}

}  // namespace

OptD last_z(std::span<const float> v) {
    for (size_t n = v.size(); n > 0; n--)
        if (!std::isnan(v[n - 1])) return v[n - 1];
    return std::nullopt;
}

// ------------------------------------------------------------ labels

std::string App::cached_label() const {
    if (cached_at == 0) return "";
    int64_t age = now_s() - cached_at;
    return fmtc(48, " · cached {}s ago", age < 0 ? 0 : age);
}

std::string App::host_name() const {
    return masked(1, "host ", host_i + 1, info.get("host").value_or(hosts[host_i].name));
}

std::string_view App::cpu_model() const {
    if (g_privacy >= 2) return "CPU";
    return info.get("cpu").value_or("CPU");
}

std::optional<std::string> App::loading_msg() const {
    if (have_data || local) return std::nullopt;
    std::string host = masked(1, "host ", host_i + 1, hosts[host_i].name);
    if (connecting) {
        std::string m = fmtc(96, "connecting to {}…", host);
        return m.empty() ? "connecting…" : m;
    }
    if (!conn) return std::nullopt;
    uint64_t now = mono_ns();
    if (now > connect_ns && now - connect_ns > 10000000000ull) {
        std::string m = fmtc(96, "still waiting for data from {}…", host);
        return m.empty() ? "still waiting…" : m;
    }
    return "loading…";
}

void App::footer(size_t y, size_t w) {
    Screen& s = scr;
    if (y >= s.h) return;
    if (!status_msg.empty()) {
        s.text(0, y, status_msg, Style::fgc(kYellow), w);
        return;
    }
    std::string ob = offset > 0 ? fmtc(32, " -{}h", div_floor(offset, 3600)) : std::string();
    std::string_view hosts_hint = hosts.size() > 1 ? " · tab host" : "";
    std::string_view sty = style == StyleKind::Btop ? "b classic" : "b btop";
    std::string_view sync_hint = style == StyleKind::Btop ? (net_sync ? " · s unsync" : " · s sync") : "";
    std::string_view priv = g_privacy == 0 ? " · p privacy" : g_privacy == 1 ? " · p privacy:names" : " · p privacy:all";
    std::string b = fmtc(256, "q quits · {}{} · +/- zoom · ←→ scroll · {}{} · j jobs{}{} · {}s", kModeName[mode], ob, sty,
                         sync_hint, hosts_hint, priv, interval_s);
    s.text(0, y, b, Style::dimmed(), w);
}

// ------------------------------------------------------------ drawing

void App::draw() {
    Screen& s = scr;
    s.clear();
    bool tiny = style == StyleKind::Btop && !show_jobs ? (s.w < 16 || s.h < 2) : (s.w < 20 || s.h < 5);
    if (tiny) {
        s.text(0, 0, "vitals: too small", Style::dimmed(), s.w);
        return;
    }
    if (show_fleet && fleet) {
        fleet->draw(s, status_msg);
        return;
    }
    if (show_jobs) {
        jobs.price = info.num("price_per_kwh");
        jobs.currency = std::string(info.get("currency").value_or("$"));
        auto lm = loading_msg();
        if (lm && connecting) {
            s.text(0, 0, host_name(), Style::strong(), s.w);
            s.text(0, 2, *lm, Style::dimmed(), s.w);
            return;
        }
        int tracked = !info.get("host") ? -1 : info.get("jobs") ? 1 : 0;
        jobs.draw(s, host_name(), conn.has_value(), tracked);
        return;
    }
    if (style == StyleKind::Btop && btop_fits(s.w, s.h)) {
        btop_draw(*this);
        return;
    }
    classic_draw(*this);
}

// ------------------------------------------------------------ keys

namespace {

void toggle_fleet(App& app) {
    if (app.show_fleet) {
        app.show_fleet = false;
        if (app.fleet) app.fleet->close();
        app.layout.valid = false;
        return;
    }
    if (!app.fleet) app.fleet = std::make_unique<Fleet>(app.hosts);
    app.fleet->open();
    app.show_fleet = true;
}

void next_host(App& app) {
    if (app.hosts.size() < 2) return;
    app.host_i = (app.host_i + 1) % app.hosts.size();
    connect_host(app);
}

void prev_host(App& app) {
    if (app.hosts.size() < 2) return;
    app.host_i = (app.host_i + app.hosts.size() - 1) % app.hosts.size();
    connect_host(app);
}

void zoom(App& app, int dir) {
    int m = std::clamp(static_cast<int>(app.mode) + dir, 0, 4);
    app.mode = static_cast<Mode>(m);
    if (app.mode == kLive) app.offset = 0;
    app.z_dirty = true;
}

void scroll(App& app, int dir) {
    if (app.mode == kLive) {
        if (dir > 0) {
            app.mode = kH1;
            app.offset = 0;
            app.z_dirty = true;
        }
        return;
    }
    int64_t span = kModeSpan[app.mode];
    int64_t o = app.offset + div_floor(span, 2) * dir;
    app.offset = o < 0 ? 0 : o;
    app.z_dirty = true;
}

// Returns true when the screen needs a redraw.
bool on_keys(App& app, std::string_view keys) {
    bool changed = false;
    size_t n = keys.size();
    for (size_t i = 0; i < n; i++) {
        auto k = static_cast<uint8_t>(keys[i]);
        if (k == 0x1b && i + 2 < n && keys[i + 1] == '[') {
            char a = keys[i + 2];
            i += 2;
            if (a == 'D') scroll(app, 1);
            else if (a == 'C') scroll(app, -1);
            else if (a == 'Z') prev_host(app);
            else continue;
            changed = true;
            continue;
        }
        switch (k) {
        case 'q':
        case 'Q':
        case 3: g_quit = 1; break;
        case '\t': next_host(app); break;
        case '+':
        case '=':
        case 'z': zoom(app, -1); break;
        case '-':
        case '_':
        case 'Z': zoom(app, 1); break;
        case 'h': scroll(app, 1); break;
        case 'l': scroll(app, -1); break;
        case 'L':
        case 'g':
            app.mode = kLive;
            app.offset = 0;
            break;
        case 'j':
        case 'J':
            app.show_jobs = !app.show_jobs;
            app.jobs.last_req_ns = 0;
            break;
        case 'r':
            app.backoff_ms = 0;
            app.reconnect_at_ns = 0;
            connect_host(app);
            break;
        case 'b':
        case 'B':
            app.style = app.style == StyleKind::Classic ? StyleKind::Btop : StyleKind::Classic;
            app.layout.valid = false;
            if (app.mode != kLive) app.z_dirty = true;
            break;
        case 's':
        case 'S': app.net_sync = !app.net_sync; break;
        case 'f':
        case 'F': toggle_fleet(app); break;
        case 'p':
        case 'P':
            g_privacy = (g_privacy + 1) % 3;
            app.layout.valid = false;
            break;
        default:
            if (k >= '1' && k <= '9') {
                size_t idx = k - '1';
                // in the fleet view a number opens that host
                if (app.show_fleet && idx < app.hosts.size()) toggle_fleet(app);
                if (idx < app.hosts.size() && idx != app.host_i) {
                    app.host_i = idx;
                    connect_host(app);
                }
                break;
            }
            continue;
        }
        changed = true;
    }
    return changed;
}

// ------------------------------------------------------------ main loop

extern "C" void on_signal(int sig) {
    if (sig == SIGTERM || sig == SIGINT) g_quit = 1;
    if (g_wake_fd >= 0) {
        int e = errno;
        ssize_t r = ::write(g_wake_fd, "x", 1);
        (void)r;
        errno = e;
    }
}

int poll_ms(uint64_t until, uint64_t now) {
    if (until <= now) return 0;
    uint64_t ms = (until - now) / 1000000ull + 1;
    return ms > 1000000 ? 1000000 : static_cast<int>(ms);
}

void run(App& app) {
    RawTerm term(0, 1);
    app.tty = true;
    int wp[2] = {-1, -1};
    if (::pipe(wp) == 0) {
        app.wake_r.reset(wp[0]);
        app.wake_w.reset(wp[1]);
        g_wake_fd = wp[1];
        struct sigaction act{};
        act.sa_handler = on_signal;
        sigaction(SIGWINCH, &act, nullptr);
        sigaction(SIGTERM, &act, nullptr);
        // Ctrl-C with ISIG on: quit cleanly (the Zig TUI dies on SIGINT and
        // leaves the terminal in the alternate screen)
        sigaction(SIGINT, &act, nullptr);
        fcntl(wp[1], F_SETFL, fcntl(wp[1], F_GETFL) | O_NONBLOCK);
        fcntl(wp[0], F_SETFD, FD_CLOEXEC);
        fcntl(wp[1], F_SETFD, FD_CLOEXEC);
    }
    ScopeExit unhook([] { g_wake_fd = -1; });
    connect_host(app);
    uint64_t next_local_ns = mono_ns() + 300000000ull;
    bool dirty = true;
    int64_t last_age_s = 0;
    std::array<pollfd, 3 + Fleet::kMaxHosts> pfds{};
    while (g_quit == 0) {
        size_t w = 0, h = 0;
        term_size(1, w, h);
        if (w != app.scr.w || h != app.scr.h) {
            app.scr.resize(w, h);
            dirty = true;
            if (app.mode != kLive) app.z_dirty = true;
        }
        if (app.mode != kLive && (app.z_dirty || mono_ns() - app.z_last_ns > 30000000000ull))
            refresh_zoom(app, graph_width(app));
        if (!app.have_data && app.conn && !app.slow_painted && mono_ns() > app.connect_ns &&
            mono_ns() - app.connect_ns > 10000000000ull) {
            app.slow_painted = true;
            dirty = true;
        }
        if ((app.cached_at != 0 || app.jobs.cached_at != 0 || app.show_fleet) && now_s() != last_age_s) {
            last_age_s = now_s();
            dirty = true;
        }
        if (dirty) {
            app.draw();
            app.bytes_out += app.scr.flush(1);
            app.frames++;
            dirty = false;
        }
        size_t np = 0;
        pfds[np++] = pollfd{0, POLLIN, 0};
        pfds[np++] = pollfd{app.wake_r.get(), POLLIN, 0};
        pfds[np++] = pollfd{app.conn ? app.conn->fd() : -1, POLLIN, 0};
        if (app.fleet) np += app.fleet->fds(std::span(pfds).subspan(3));
        int timeout = 1000;
        if (app.fleet) timeout = std::min(timeout, app.fleet->timeout_ms());
        if (app.local) timeout = poll_ms(next_local_ns, mono_ns());
        if (app.reconnect_at_ns != 0) timeout = std::min(timeout, poll_ms(app.reconnect_at_ns, mono_ns()));
        for (size_t i = 0; i < np; i++) pfds[i].revents = 0;
        ::poll(pfds.data(), static_cast<nfds_t>(np), timeout);
        // the terminal went away: leave instead of spinning
        if ((pfds[0].revents & (POLLHUP | POLLERR | POLLNVAL)) && !(pfds[0].revents & POLLIN)) break;
        if (pfds[0].revents & POLLIN) {
            char kb[64];
            ssize_t n = ::read(0, kb, sizeof kb);
            if (n <= 0) break;
            if (on_keys(app, std::string_view(kb, static_cast<size_t>(n)))) dirty = true;
        }
        if (pfds[1].revents & POLLIN) {
            char wb[64];
            ssize_t r = ::read(app.wake_r.get(), wb, sizeof wb);
            (void)r;
            dirty = true;
        }
        if (app.fleet) {
            if (app.fleet->handle(std::span(pfds).subspan(3, np - 3)) && app.show_fleet) dirty = true;
            if (app.fleet->tick() && app.show_fleet) dirty = true;
        }
        if (app.conn && (pfds[2].revents & (POLLIN | POLLHUP | POLLERR))) {
            Fill r = app.conn->fill(0);
            if (r == Fill::Eof) {
                conn_lost(app, "closed");
            } else if (r == Fill::Data) {
                app.last_frame_ns = mono_ns();
                drain_frames(app);
                if (app.conn && app.conn->corrupt()) conn_lost(app, "closed");
            } else if (r == Fill::Error || (pfds[2].revents & (POLLHUP | POLLERR))) {
                // Zig treats a failed read as "interrupted" and retries; a
                // hung-up socket then never closes: count it as closed
                conn_lost(app, "closed");
            }
            dirty = true;
        }
        if (app.conn) {
            uint64_t quiet = std::max<uint64_t>(3ull * app.interval_s * 1000000000ull, 10000000000ull);
            uint64_t now = mono_ns();
            if (now > app.last_frame_ns && now - app.last_frame_ns > quiet) {
                conn_lost(app, "went silent");
                dirty = true;
            }
        }
        if (app.reconnect_at_ns != 0 && mono_ns() >= app.reconnect_at_ns) {
            app.reconnect_at_ns = 0;
            connect_host(app);
            dirty = true;
        }
        if (app.local && mono_ns() >= next_local_ns) {
            local_sample(app);
            next_local_ns = mono_ns() + uint64_t{app.interval_s} * 1000000000ull;
            dirty = true;
        }
        if (app.show_jobs && app.conn) app.jobs.maybe_request(*app.conn);
    }
}

// ------------------------------------------------------------ dump

// std.fmt.parseInt(usize, s, 10): optional sign, '_' between digits; the
// error names are what Zig prints when tui.main returns them.
std::expected<uint64_t, std::string_view> zig_parse_usize(std::string_view s) {
    bool neg = false;
    if (!s.empty() && (s[0] == '+' || s[0] == '-')) {
        neg = s[0] == '-';
        s.remove_prefix(1);
    }
    if (s.empty() || s.front() == '_' || s.back() == '_') return std::unexpected("InvalidCharacter");
    uint64_t x = 0;
    for (char c : s) {
        if (c == '_') continue;
        if (c < '0' || c > '9') return std::unexpected("InvalidCharacter");
        auto dg = static_cast<uint64_t>(c - '0');
        if (neg) {
            if (dg != 0 || x != 0) return std::unexpected("Overflow");
            continue;
        }
        if (x > (UINT64_MAX - dg) / 10) return std::unexpected("Overflow");
        x = x * 10 + dg;
    }
    return x;
}

// "WxH" as Zig's dump reads it; at most 900x1000 (Zig 627a5cd).
std::expected<std::pair<size_t, size_t>, std::string_view> parse_size(std::string_view spec) {
    size_t x = spec.find('x');
    if (x == std::string_view::npos) return std::unexpected("BadSize");
    auto w = zig_parse_usize(spec.substr(0, x));
    if (!w) return std::unexpected(w.error());
    auto h = zig_parse_usize(spec.substr(x + 1));
    if (!h) return std::unexpected(h.error());
    if (*w > 900 || *h > 1000) return std::unexpected("BadSize");
    return std::pair<size_t, size_t>{*w, *h};
}

int dump(App& app, std::string_view spec, bool ansi) {
    auto sz = parse_size(spec);
    if (!sz) {
        eprint("error: {}\n", sz.error());  // as Zig's main returning the error
        return 1;
    }
    auto [w, h] = *sz;
    app.scr.resize(w, h);
    if (!app.show_fleet) connect_host(app);
    // fleet: one live frame from every host, at most 3 s
    if (app.show_fleet && app.fleet) app.fleet->gather(3000);
    // gather ~2 samples
    uint64_t until = mono_ns() + 2500000000ull;
    while (!app.show_fleet && mono_ns() < until) {
        if (app.local) {
            local_sample(app);
            sleep_ms(uint64_t{app.interval_s} * 1000);
        } else if (app.conn) {
            if (app.show_jobs) app.jobs.maybe_request(*app.conn);
            Fill r = app.conn->fill(200);
            drain_frames(app);
            if (r == Fill::Eof || r == Fill::Error) sleep_ms(50);
        } else {
            sleep_ms(50);  // Zig busy-spins here
        }
    }
    if (app.mode != kLive) {
        refresh_zoom(app, graph_width(app));
        if (app.conn) {
            uint64_t t_end = mono_ns() + 3000000000ull;
            while (app.z.n == 0 && mono_ns() < t_end) {
                Fill r = app.conn->fill(200);
                drain_frames(app);
                if (r == Fill::Eof || r == Fill::Error) sleep_ms(50);
            }
        }
    }
    app.draw();
    std::string line;
    for (size_t y = 0; y < h; y++) {
        line.clear();
        bool have = false;
        uint64_t cur = 0;
        for (size_t xx = 0; xx < w; xx++) {
            const Cell& c = app.scr.back[y * w + xx];
            if (ansi && (!have || cur != c.st.bits())) {
                Screen::sgr(line, c.st);
                cur = c.st.bits();
                have = true;
            }
            utf8_put(line, c.ch);
        }
        if (ansi) line += "\x1b[0m";
        else
            while (!line.empty() && line.back() == ' ') line.pop_back();
        out_write(line);
        out_write("\n");
    }
    out_write("----\n");
    out_flush();
    return 0;
}

// ------------------------------------------------------------ entry

// A hosts entry for this machine (one of its IPv4 addresses or localhost).
bool is_local_addr(std::string_view addr) {
    size_t colon = addr.rfind(':');
    std::string_view host = colon == std::string_view::npos ? addr : addr.substr(0, colon);
    if (host == "localhost" || host.starts_with("127.")) return true;
    struct ifaddrs* ifa = nullptr;
    if (getifaddrs(&ifa) != 0) return false;
    ScopeExit free_ifa([&] { freeifaddrs(ifa); });
    for (struct ifaddrs* it = ifa; it != nullptr; it = it->ifa_next) {
        if (it->ifa_addr == nullptr || it->ifa_addr->sa_family != AF_INET) continue;
        char t[INET_ADDRSTRLEN];
        sockaddr_in sin{};
        std::memcpy(&sin, it->ifa_addr, sizeof sin);
        if (inet_ntop(AF_INET, &sin.sin_addr, t, sizeof t) != nullptr && host == t) return true;
    }
    return false;
}

}  // namespace

int tui_main(Config& cfg, const std::optional<std::string>& host_arg, const TuiOpts& opts) {
    // a daemon that hangs up mid-write must not kill the TUI (Zig's runtime
    // ignores SIGPIPE by default)
    ::signal(SIGPIPE, SIG_IGN);
    // main.zig (627a5cd): --zoom must name a mode
    if (opts.zoom < 0 || opts.zoom > 4) {
        eprint("vitals: --zoom takes 0 to 4\n");
        return 2;
    }
    color_mode = opts.dump_ansi ? ColorMode::Truecolor : detect_color_mode();
    g_privacy = std::clamp(opts.privacy, 0, 2);
    auto app = std::make_unique<App>(cfg);
    app->style = cfg.style == "classic" ? StyleKind::Classic : StyleKind::Btop;
    app->mem_split = cfg.mem_graphs == "split";
    app->cache_ttl = cfg.cache_ttl;
    btheme::load(cfg.btop_theme);
    app->net_sync = btheme::opts.net_sync;
    if (opts.style) app->style = *opts.style == "classic" ? StyleKind::Classic : StyleKind::Btop;
    app->hosts.push_back(HostCfg{"local", cfg.socket});
    // a hosts entry for this machine (its tailnet address) would be a second
    // tab of the same host: the local socket already is it
    std::optional<std::string> self_name;
    for (const HostCfg& h : cfg.hosts) {
        if (is_local_addr(h.addr)) {
            self_name = h.name;
            continue;
        }
        app->hosts.push_back(h);
    }
    if (host_arg) {
        bool found = self_name && *self_name == *host_arg;
        for (size_t i = 0; i < app->hosts.size(); i++)
            if (app->hosts[i].name == *host_arg) {
                app->host_i = i;
                found = true;
            }
        if (!found) {
            app->hosts.push_back(HostCfg{*host_arg, *host_arg});
            app->host_i = app->hosts.size() - 1;
        }
    }
    if (opts.fleet) toggle_fleet(*app);
    int rc = 0;
    if (opts.dump) {
        // Zig: @enumFromInt(--zoom) panics above 4
        if (opts.zoom > 0) app->mode = static_cast<Mode>(opts.zoom);
        if (opts.jobs) app->show_jobs = true;
        rc = dump(*app, *opts.dump, opts.dump_ansi);
    } else {
        if (opts.jobs) app->show_jobs = true;
        uint64_t t0 = mono_ns();
        run(*app);
        if (std::getenv("VITALS_STATS") != nullptr) {
            struct rusage ru{};
            getrusage(RUSAGE_SELF, &ru);
            int64_t cpu_us = (int64_t{ru.ru_utime.tv_sec} + ru.ru_stime.tv_sec) * 1000000 + ru.ru_utime.tv_usec +
                             ru.ru_stime.tv_usec;
            double wall_s = static_cast<double>(mono_ns() - t0) / 1e9;
            long rss_kib = kMacos ? ru.ru_maxrss / 1024 : ru.ru_maxrss;
            eprint("tui: {}s wall, {} ms CPU ({}% of a core), max RSS {} KiB, {} frames, {} bytes out\n", zd(wall_s, 1),
                   cpu_us / 1000, zd(static_cast<double>(cpu_us) / 1e4 / wall_s, 3), rss_kib, app->frames,
                   app->bytes_out);
        }
    }
    return rc;
}

}  // namespace vitals
