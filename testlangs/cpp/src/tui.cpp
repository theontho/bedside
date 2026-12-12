// vitals TUI (tui.zig): data model, daemon connection with reconnect and a
// per-host cache, zoom queries, local sampling, the event loop and --dump.
// Views: btop.cpp (default), tui_classic.cpp, fleet.cpp, jobsview.cpp.
#include "util.hpp"

#if VITALS_WINDOWS
#include <io.h>
#include <winsock2.h>
#include <windows.h>
#include <psapi.h>
#include "win_ipc.hpp"
#else
#include <arpa/inet.h>
#include <fcntl.h>
#include <ifaddrs.h>
#include <netinet/in.h>
#include <poll.h>
#include <sys/resource.h>
#include <unistd.h>
#endif

#include <algorithm>
#include <csignal>
#include <cmath>
#include <ctime>

#include "btheme.hpp"
#include "cli.hpp"
#include "collect.hpp"
#include "fleet.hpp"
#include "parse.hpp"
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

std::string cut_text(std::string s, size_t cap) {
    if (s.size() <= cap) return s;
    constexpr std::string_view ell = "\u2026";
    if (cap < ell.size()) return std::string(utf8_prefix(std::string_view(s).substr(0, cap), cap > 0 ? cap - 1 : 0));
    std::string out(utf8_prefix(s, cap - ell.size()));
    out += ell;
    return out;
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
#if VITALS_WINDOWS
    localtime_s(&tm, &tt);
#else
    localtime_r(&tt, &tm);
#endif
    return std::format("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec);
}

const char* vpn_label() { return g_privacy >= 2 ? "vpn" : "tailscale"; }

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
    procs::Scanner procs;
    procs::PowerMean procs_w;  // CPU package power since the last process scan (energy split)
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
#if !VITALS_WINDOWS
int g_wake_fd = -1;
#endif
bool g_no_mouse = false;
// the terminal set up by run (restored by the signal and crash paths)
RawTerm* volatile g_active_term = nullptr;
// set on SIGCONT: repaint every cell
volatile sig_atomic_t g_redraw_all = 0;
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
    app.pv.reset();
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
    if (app.await_live) {
        app.await_live = false;
        app.status_msg.clear();
    }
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
        case 'P': app.pv.on_procs(fr->payload); break;
        case 'N': app.pv.on_sensors(fr->payload); break;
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
    ib += std::format("procs={}\n", l->procs.keys_text());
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
    app.local_panels();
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
    // a retry after a lost or failed connection (the status line says so):
    // keep saying it until data arrives, not a plain "loading…"
    const bool retry = !app.status_msg.empty() && app.loaded == static_cast<long>(app.host_i);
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
    app.await_live = retry;
    if (retry) app.set_status(std::format("reconnected; waiting for data from {}…", app.host_name()));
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
    // a page taller than the window: rows above and below, kept in view
    const std::string up = vscroll > 0 ? std::format("▲ {} rows", vscroll) : std::string();
    const std::string down = vscroll < vmax ? std::format("▼ {} rows", vmax - vscroll) : std::string();
    if (!status_msg.empty()) {
        const std::array<Hint, 3> segs = {{
            {status_msg, std::nullopt, false, Style::fgc(kYellow)},
            {up, Act::n(Nav::PageUp)},
            {down, Act::n(Nav::PageDown)},
        }};
        hint_line(s, y, w, segs, 1, &hits);
        return;
    }
    std::string_view m = kModeName[mode];
    const std::string mode_t = offset > 0 ? fmtc(32, "{} -{}h", m, div_floor(offset, 3600)) : std::string(m);
    const std::string iv = fmtc(16, "{}s", interval_s);
    const bool btop_ = style == StyleKind::Btop;
    std::string_view o_hint;
    if (btop_ && panels_avail()) o_hint = pv.want_procs || pv.want_sensors ? "o hide procs" : "o procs";
    const std::array<Hint, 18> segs = {{
        {"q quits"},
        {mode_t.empty() ? m : std::string_view(mode_t)},
        {"+", Act::k('+')},
        {"/", std::nullopt, true},
        {"-", Act::k('-'), true},
        {" zoom", std::nullopt, true},
        {"←", Act::k('h')},
        {"→", Act::k('l'), true},
        {" scroll", std::nullopt, true},
        {btop_ ? "b classic" : "b btop", Act::k('b')},
        {!btop_ ? "" : net_sync ? "s unsync" : "s sync", Act::k('s')},
        {o_hint, Act::k('o')},
        {hosts.size() > 1 ? "tab host" : "", Act::k('\t')},
        {"j jobs", Act::k('j')},
        {g_privacy == 0 ? "p privacy" : g_privacy == 1 ? "p privacy:names" : "p privacy:all", Act::k('p')},
        {iv},
        {up, Act::n(Nav::PageUp)},
        {down, Act::n(Nav::PageDown)},
    }};
    hint_line(s, y, w, segs, segs.size() - 2, &hits);
}

// ------------------------------------------------------------ drawing

void App::draw() {
    Screen& s = scr;
    s.clear();
    hits.clear();
    // only the btop host view has a page taller than the window
    vmax = 0;
    vpage = 0;
    procs_on_screen = false;
    // the boxes drawn below ask again: none shown (classic, jobs, fleet,
    // `o`, too small) means no process or sensor requests
    pv.want_procs = false;
    pv.want_sensors = false;
    bool tiny = style == StyleKind::Btop && !show_jobs ? (s.w < 16 || s.h < 2) : (s.w < 20 || s.h < 5);
    if (tiny) {
        s.text(0, 0, "vitals: too small", Style::dimmed(), s.w);
        return;
    }
    if (show_fleet && fleet) {
        fleet->draw(s, status_msg, &hits);
        return;
    }
    if (show_jobs) {
        jobs.price = info.num("price_per_kwh");
        jobs.currency = std::string(info.get("currency").value_or("$"));
        jobs.macos = info.get("os") == std::optional<std::string_view>("macos");
        auto lm = loading_msg();
        if (lm && connecting) {
            s.text(0, 0, host_name(), Style::strong(), s.w);
            s.text(0, 2, *lm, Style::dimmed(), s.w);
            return;
        }
        // jobs=1: tracked; jobs=0: off in its config
        auto jv = info.get("jobs");
        jobs.off = jv && *jv == "0";
        int tracked = !info.get("host") ? -1 : jv && *jv == "1" ? 1 : 0;
        jobs.draw(s, host_name(), conn.has_value(), tracked);
        // its footer, when drawn, starts with "j back"
        if (s.w >= 6) {
            static constexpr std::string_view jb = "j back";
            bool ok = true;
            for (size_t i = 0; i < jb.size(); i++) ok = ok && s.back[(s.h - 1) * s.w + i].ch == static_cast<uint32_t>(jb[i]);
            if (ok) hits.add(0, s.h - 1, 6, 1, Act::k('j'));
        }
        return;
    }
    if (style == StyleKind::Btop && btop_fits(s.w, s.h)) {
        btop_draw(*this);
        return;
    }
    classic_draw(*this);
}

BoxOpts App::box_opts(bool has_power) const {
    BoxOpts o;
    o.has_power = has_power;
    o.procs = supports_procs(info);
    o.sensors = supports_sensors(info);
    o.flip = panels_flip;
    return o;
}

bool App::panels_avail() const {
    if (!supports_procs(info) && !supports_sensors(info)) return false;
    return btop_kind_of(scr.w, scr.h) != BKind::Ticker;
}

void App::local_panels() {
    LocalSrc* l = local.get();
    if (l == nullptr) return;
    if (!pv.want_procs && !pv.want_sensors) return;
    OptD cpu_w = dir.get("p.pkg");
    if (!cpu_w) cpu_w = dir.get("p.apu.cpu");
    if (pv.want_procs) l->procs_w.add(cpu_w);
    pv.local_refresh(l->procs, l->procs_w, *l->col, l->sample, cpu_w);
}

// ------------------------------------------------------------ clicks and keys

bool Hits::add(size_t x, size_t y, size_t w, size_t hh, Act act) {
    if (w == 0 || hh == 0 || items.size() == kMax) return false;
    const size_t top = std::max(y, dy);
    const size_t clip_end = clip_h > SIZE_MAX - dy ? SIZE_MAX : dy + clip_h;
    const size_t bot = std::min(y + hh, clip_end);
    if (bot <= top) return false;
    items.push_back(Hit{x, top - dy, w, bot - top, act});
    return true;
}

std::optional<Act> Hits::at(size_t x, size_t y) const {
    for (size_t i = items.size(); i > 0; i--) {
        const Hit& t = items[i - 1];
        if (x >= t.x && x < t.x + t.w && y >= t.y && y < t.y + t.h) return t.act;
    }
    return std::nullopt;
}

bool Hits::has(const Act& a) const {
    for (const Hit& t : items)
        if (t.act == a) return true;
    return false;
}

void hint_line(Screen& s, size_t y, size_t w, std::span<const Hint> segs, size_t pin, Hits* hits) {
    if (y >= s.h || w == 0) return;
    constexpr std::string_view sep = " · ";
    size_t total = 0, pinned = 0;
    bool any = false;
    for (size_t i = 0; i < segs.size(); i++) {
        const Hint& sg = segs[i];
        if (sg.t.empty()) continue;
        total += ulen(sg.t) + (any && !sg.join ? 3 : 0);
        if (i >= pin) pinned += ulen(sg.t) + 3;
        any = true;
    }
    const bool split = total > w && pinned > 0 && pinned < w;
    size_t x = 0;
    bool first = true;
    // out of room: nothing more before the pinned part (no hint after a gap,
    // no "→" without its "←")
    bool full = false;
    for (size_t i = 0; i < segs.size(); i++) {
        const Hint& sg = segs[i];
        if (sg.t.empty()) continue;
        if (split && i >= pin && x < w - pinned + 3) {
            // the pinned part starts at its right-aligned place
            x = w - pinned + 3;
            first = true;
            full = false;
        }
        if (full) continue;
        const size_t lim = split && i < pin ? w - pinned : w;
        if (!first && !sg.join) {
            // no separator without some of the hint after it
            if (x + 3 >= lim) {
                full = true;
                continue;
            }
            x += s.text(x, y, sep, Style::dimmed(), lim - x);
        }
        first = false;
        if (x >= lim) {
            full = true;
            continue;
        }
        const size_t n = s.text(x, y, sg.t, sg.st, lim - x);
        if (sg.act && hits != nullptr && n == ulen(sg.t)) hits->add(x, y, n, 1, *sg.act);
        x += n;
        if (n < ulen(sg.t)) full = true;
    }
}

Mouse Mouse::decode(uint32_t cb, size_t x1, size_t y1, bool released) {
    const size_t x = x1 > 0 ? x1 - 1 : 0;
    const size_t y = y1 > 0 ? y1 - 1 : 0;
    const auto btn = static_cast<uint8_t>(cb & 3);
    if ((cb & 64) != 0 && (cb & 128) == 0) {
        const Ev ev = btn == 0 ? Ev::WheelUp : btn == 1 ? Ev::WheelDown : Ev::Other;  // horizontal wheel
        return Mouse{ev, 0, x, y};
    }
    if ((cb & 128) != 0) return Mouse{Ev::Other, 0, x, y};  // buttons 8-11
    if ((cb & 32) != 0) return Mouse{btn == 3 ? Ev::Move : Ev::Drag, btn, x, y};
    if (released) return Mouse{Ev::Release, btn, x, y};
    // legacy reports say "released" with button 3, not which one
    if (btn == 3) return Mouse{Ev::Release, 0, x, y};
    return Mouse{Ev::Press, btn, x, y};
}

namespace {

// "<b;x;y" with final M (press, drag, wheel) or m (release).
std::optional<Mouse> parse_sgr_mouse(std::string_view params, char fin) {
    if (params.size() < 2 || params[0] != '<') return std::nullopt;
    Split it(params.substr(1), ';');
    uint32_t v[3];
    for (uint32_t& x : v) {
        auto p = it.next();
        if (!p || p->empty() || p->size() > 10) return std::nullopt;
        uint64_t acc = 0;
        for (char ch : *p) {
            if (ch < '0' || ch > '9') return std::nullopt;
            acc = acc * 10 + static_cast<uint64_t>(ch - '0');
        }
        if (acc > UINT32_MAX) return std::nullopt;
        x = static_cast<uint32_t>(acc);
    }
    if (it.next()) return std::nullopt;
    return Mouse::decode(v[0], v[1], v[2], fin == 'm');
}

bool is_digit(char c) { return c >= '0' && c <= '9'; }

}  // namespace

ParsedKey parse_key(std::string_view b) {
    const auto mk = [](Key::Kind kind, uint8_t byte = 0, std::string_view params = {}) {
        Key k;
        k.kind = kind;
        k.byte = byte;
        k.params = params;
        return k;
    };
    const auto u = [&](size_t i) { return static_cast<uint8_t>(b[i]); };
    if (u(0) != 0x1b) return {mk(Key::Kind::Byte, u(0)), 1};
    if (b.size() == 1) return {mk(Key::Kind::Ignored), 1};
    switch (b[1]) {
    case '[': {
        // legacy (X10) mouse: ESC [ M and three bytes, each value + 32
        if (b.size() >= 3 && b[2] == 'M') {
            if (b.size() < 6) return {mk(Key::Kind::Incomplete), b.size()};
            if (u(3) < 32 || u(4) <= 32 || u(5) <= 32) return {mk(Key::Kind::Ignored), 6};
            Key k = mk(Key::Kind::MouseRep);
            k.mouse = Mouse::decode(u(3) - 32u, u(4) - 32u, u(5) - 32u, false);
            return {k, 6};
        }
        size_t i = 2;
        while (i < b.size() && u(i) >= 0x30 && u(i) <= 0x3f) i++;  // parameters
        const size_t pend = i;
        while (i < b.size() && u(i) >= 0x20 && u(i) <= 0x2f) i++;  // intermediates
        if (i == b.size()) return {mk(Key::Kind::Incomplete), b.size()};
        if (u(i) >= 0x40 && u(i) <= 0x7e) {
            const std::string_view params = b.substr(2, pend - 2);
            if (!params.empty() && params[0] == '<' && (b[i] == 'M' || b[i] == 'm')) {
                // a malformed report is dropped whole, never typed
                if (auto m = parse_sgr_mouse(params, b[i])) {
                    Key k = mk(Key::Kind::MouseRep);
                    k.mouse = *m;
                    return {k, i + 1};
                }
                return {mk(Key::Kind::Ignored), i + 1};
            }
            return {mk(Key::Kind::Csi, u(i), params), i + 1};
        }
        return {mk(Key::Kind::Ignored), i};  // broken: drop what was read
    }
    case 'O': {
        size_t i = 2;
        while (i < b.size() && (is_digit(b[i]) || b[i] == ';')) i++;  // modifiers
        if (i == b.size()) return {mk(Key::Kind::Incomplete), b.size()};
        if (u(i) >= 0x40 && u(i) <= 0x7e) return {mk(Key::Kind::Ss3, i == 2 ? u(i) : uint8_t{0}), i + 1};
        return {mk(Key::Kind::Ignored), i};
    }
    // ESC ESC [ C (alt+arrow): the second ESC starts the sequence
    case 0x1b: return {mk(Key::Kind::Ignored), 1};
    default: return {mk(Key::Kind::Ignored), 2};  // alt+key
    }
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
    // no further back than the longest retention (the 15m tier: 10 years by
    // default): beyond it there is never data
    const Tiers& t = app.cfg->tiers;
    const int64_t oldest = std::max({t.m15.retention, t.m1.retention, t.raw.retention, int64_t{0}});
    const int64_t step = div_floor(span, 2) * dir;
    int64_t o = 0;
    if (__builtin_add_overflow(app.offset, step, &o)) o = step > 0 ? INT64_MAX : INT64_MIN;
    app.offset = std::clamp<int64_t>(o, 0, oldest);
    app.z_dirty = true;
}

}  // namespace

// Returns true when the screen needs a redraw.
bool App::on_keys(std::string_view keys_in) {
    // a sequence cut by the previous read comes first
    std::string joined;
    std::string_view keys = keys_in;
    // a lone ESC held from a read long ago was typed: drop it, so the next
    // key is not read as alt+key
    if (key_pend.size() == 1 && subz(mono_ns(), key_pend_ns) > kEscJoinNs) key_pend.clear();
    if (!key_pend.empty()) {
        joined = key_pend;
        joined.append(keys_in.substr(0, std::min(keys_in.size(), kKeyPendMax + kReadMax - key_pend.size())));
        keys = joined;
        key_pend.clear();
    }
    size_t i = 0;
    bool changed = false;
    while (i < keys.size()) {
        // a read that ends in ESC may have cut a sequence (a burst of wheel
        // reports): keep the ESC for the next read, which joins it if it
        // comes at once (a typed ESC does nothing either way)
        if (keys[i] == 0x1b && i + 1 == keys.size()) {
            key_pend = "\x1b";
            key_pend_ns = mono_ns();
            break;
        }
        const ParsedKey pk = parse_key(keys.substr(i));
        uint8_t k = 0;
        switch (pk.key.kind) {
        case Key::Kind::Byte: k = pk.key.byte; break;
        case Key::Kind::MouseRep:
            i += pk.len;
            if (on_mouse(pk.key.mouse)) changed = true;
            continue;
        case Key::Kind::Incomplete:
            // wait for the rest (terminals write a sequence at once, so this
            // is a read boundary, not a typed ESC)
            if (pk.len <= kKeyPendMax) key_pend = std::string(keys.substr(i, pk.len));
            i = keys.size();
            continue;
        case Key::Kind::Ignored: i += pk.len; continue;
        case Key::Kind::Csi:
        case Key::Kind::Ss3:
            i += pk.len;
            if (on_sequence(pk.key)) changed = true;
            continue;
        }
        i += pk.len;
        // process box sort keys (only those the host offers, only while shown)
        if (pv.want_procs && !show_jobs && !show_fleet && pv.on_key(k, info)) {
            changed = true;
            continue;
        }
        switch (k) {
        case 'q':
        case 'Q':
        case 3: g_quit = 1; break;
        case '\t': next_host(*this); break;
        case '+':
        case '=':
        case 'z': zoom(*this, -1); break;
        case '-':
        case '_':
        case 'Z': zoom(*this, 1); break;
        case 'h': scroll(*this, 1); break;
        case 'l': scroll(*this, -1); break;
        case 'L':
        case 'g':
            mode = kLive;
            offset = 0;
            break;
        case 'j':
        case 'J':
            show_jobs = !show_jobs;
            jobs.last_req_ns = 0;
            break;
        case 'r':
            backoff_ms = 0;
            reconnect_at_ns = 0;
            connect_host(*this);
            break;
        case 'b':
        case 'B':
            style = style == StyleKind::Classic ? StyleKind::Btop : StyleKind::Classic;
            layout.valid = false;
            if (mode != kLive) z_dirty = true;
            break;
        case 's':
        case 'S': net_sync = !net_sync; break;
        case 'o':
        case 'O':
            if (style != StyleKind::Btop || !panels_avail()) continue;
            panels_flip = !panels_flip;
            pv.scroll = 0;
            break;
        case 'f':
        case 'F': toggle_fleet(*this); break;
        case 'p':
        case 'P':
            g_privacy = (g_privacy + 1) % 3;
            layout.valid = false;
            break;
        default:
            if (k >= '1' && k <= '9') {
                size_t idx = k - '1';
                // in the fleet view a number opens that host
                if (show_fleet && idx < hosts.size()) toggle_fleet(*this);
                if (idx < hosts.size() && idx != host_i) {
                    host_i = idx;
                    connect_host(*this);
                }
                break;
            }
            continue;
        }
        changed = true;
    }
    return changed;
}

bool App::on_sequence(const Key& key) {
    const uint8_t a = key.byte;
    const std::string_view params = key.kind == Key::Kind::Csi ? key.params : std::string_view();
    const bool csi = key.kind == Key::Kind::Csi;
    if (key.kind != Key::Kind::Csi && key.kind != Key::Kind::Ss3) return false;
    if (params.empty()) {
        switch (a) {
        case 'D': scroll(*this, 1); break;
        case 'C': scroll(*this, -1); break;
        case 'Z':
            if (!csi) return false;
            prev_host(*this);
            break;
        case 'A': return nav(Nav::Up, false);
        case 'B': return nav(Nav::Down, false);
        case 'H': return nav(Nav::Home, true);
        case 'F': return nav(Nav::End, true);
        default: return false;
        }
        return true;
    }
    if (!csi) return false;
    // shift+arrows and shift+PgUp/PgDn: the page, never the process list
    if (params == "1;2" && (a == 'A' || a == 'B')) return nav(a == 'A' ? Nav::Up : Nav::Down, true);
    if (a != '~') return false;
    if (params == "5") return nav(Nav::PageUp, false);
    if (params == "6") return nav(Nav::PageDown, false);
    if (params == "5;2") return nav(Nav::PageUp, true);
    if (params == "6;2") return nav(Nav::PageDown, true);
    if (params == "1" || params == "7") return nav(Nav::Home, true);
    if (params == "4" || params == "8") return nav(Nav::End, true);
    return false;
}

bool App::nav(Nav n, bool page) {
    if (show_jobs) return false;
    const bool back = n == Nav::Up || n == Nav::PageUp || n == Nav::Home;
    if (show_fleet) {
        if (!fleet) return false;
        const Grid g = fleet->grid;
        if (!g.scrolls()) return false;
        const size_t step = n == Nav::Up || n == Nav::Down           ? 1
                            : n == Nav::PageUp || n == Nav::PageDown ? std::max<size_t>(g.vis, 2) - 1
                                                                     : g.rows;
        const size_t old = fleet->scroll;
        fleet->scroll = back ? subz(fleet->scroll, step) : std::min(fleet->scroll + step, g.max_first());
        return fleet->scroll != old;
    }
    if (!page && pv.want_procs && procs_on_screen && n != Nav::Home && n != Nav::End) {
        const size_t before = pv.scroll;
        const long pstep = n == Nav::Up || n == Nav::Down ? 1 : static_cast<long>(std::max<size_t>(pv.visible, 2) - 1);
        pv.scroll_by(back ? -pstep : pstep);
        if (pv.scroll != before || vmax == 0) return true;
    }
    if (vmax == 0) return false;
    const size_t step = n == Nav::Up || n == Nav::Down           ? 1
                        : n == Nav::PageUp || n == Nav::PageDown ? std::max<size_t>(vpage, 2) - 1
                                                                 : vmax;
    const size_t old = vscroll;
    vscroll = back ? subz(vscroll, step) : std::min(vscroll + step, vmax);
    return vscroll != old;
}

bool App::on_mouse(const Mouse& m) {
    switch (m.ev) {
    case Mouse::Ev::WheelUp:
    case Mouse::Ev::WheelDown: {
        const bool up = m.ev == Mouse::Ev::WheelUp;
        if (show_fleet) return nav(up ? Nav::Up : Nav::Down, false);
        const auto over = hits.at(m.x, m.y);
        const bool on_procs = over && *over == Act::procs();
        bool moved = false;
        for (size_t i = 0; i < kWheelLines; i++)
            if (nav(up ? Nav::Up : Nav::Down, !on_procs)) moved = true;
        return moved;
    }
    case Mouse::Ev::Press:
        if (m.button != 0) return false;
        press = Press{m.x, m.y, m.y, false, 0, hits.at(m.x, m.y)};
        return false;
    case Mouse::Ev::Drag: {
        if (!press) return false;
        Press& p = *press;
        if (m.button != 0 || m.y == p.last_y) return false;
        const long d = static_cast<long>(p.last_y) - static_cast<long>(m.y);
        p.last_y = m.y;
        p.moved = true;
        return drag_by(d, p);
    }
    case Mouse::Ev::Release: {
        if (!press) return false;
        const Press p = *press;
        press.reset();
        if (p.moved) return false;
        // a click: pressed and released on the same target
        if (!p.target) return false;
        const auto r = hits.at(m.x, m.y);
        if (!r || !(*r == *p.target)) return false;
        return act(*p.target);
    }
    default: return false;
    }
}

bool App::drag_by(long d, Press& p) {
    if (show_fleet) {
        if (!fleet) return false;
        p.acc += d;
        const auto rh = static_cast<long>(std::max<size_t>(fleet->grid.row_h(0), 1));
        bool moved = false;
        for (; p.acc >= rh; p.acc -= rh) moved = nav(Nav::Down, false) || moved;
        for (; p.acc <= -rh; p.acc += rh) moved = nav(Nav::Up, false) || moved;
        return moved;
    }
    const bool on_procs = p.target && *p.target == Act::procs();
    bool moved = false;
    for (long i = 0; i < std::labs(d); i++) moved = nav(d > 0 ? Nav::Down : Nav::Up, !on_procs) || moved;
    return moved;
}

bool App::act(const Act& a) {
    switch (a.kind) {
    case Act::KKey: {
        const char c = static_cast<char>(a.key);
        return on_keys(std::string_view(&c, 1));
    }
    case Act::KHost:
        if (a.host >= hosts.size()) return false;
        // as its number key does in the fleet view
        if (show_fleet) toggle_fleet(*this);
        if (a.host != host_i) {
            host_i = a.host;
            connect_host(*this);
        }
        return true;
    case Act::KNav: return nav(a.nav, true);
    case Act::KProcs: return false;
    }
    return false;
}

namespace tui_test {
bool quit_requested() { return g_quit != 0; }
void reset_quit() { g_quit = 0; }
void conn_lost(App& app, std::string_view why) { vitals::conn_lost(app, why); }
void connect_host(App& app) { vitals::connect_host(app); }
void on_live(App& app, std::string_view payload) { vitals::on_live(app, payload); }
void scroll(App& app, int dir) { vitals::scroll(app, dir); }
}  // namespace tui_test

// ------------------------------------------------------------ main loop

namespace {

#if VITALS_WINDOWS
BOOL WINAPI on_ctrl_event(DWORD type) {
    if (type == CTRL_C_EVENT || type == CTRL_BREAK_EVENT || type == CTRL_CLOSE_EVENT || type == CTRL_SHUTDOWN_EVENT) {
        g_quit = 1;
        return TRUE;
    }
    return FALSE;
}

void install_tui_signals() { SetConsoleCtrlHandler(on_ctrl_event, TRUE); }

// Non-blocking read of pending VT console input bytes on Windows.
// Returns > 0 if bytes were read into buf, 0 if none pending, -1 if input closed.
ssize_t read_console_nb(char* buf, size_t cap, bool& resized) {
    HANDLE h_in = GetStdHandle(STD_INPUT_HANDLE);
    if (h_in == nullptr || h_in == INVALID_HANDLE_VALUE) return -1;
    DWORD mode = 0;
    if (!GetConsoleMode(h_in, &mode)) {
        DWORD avail = 0;
        if (!PeekNamedPipe(h_in, nullptr, 0, nullptr, &avail, nullptr)) return 0;
        if (avail == 0) return 0;
        DWORD n = 0;
        if (!ReadFile(h_in, buf, static_cast<DWORD>(std::min<size_t>(cap, avail)), &n, nullptr)) return -1;
        return static_cast<ssize_t>(n);
    }
    for (;;) {
        DWORD n_ev = 0;
        if (!GetNumberOfConsoleInputEvents(h_in, &n_ev) || n_ev == 0) return 0;
        INPUT_RECORD rec{};
        DWORD peeked = 0;
        if (!PeekConsoleInputA(h_in, &rec, 1, &peeked) || peeked == 0) return 0;
        if (rec.EventType == KEY_EVENT) {
            DWORD n = 0;
            if (!ReadFile(h_in, buf, static_cast<DWORD>(cap), &n, nullptr)) return -1;
            return static_cast<ssize_t>(n);
        }
        // Consume non-key event (resize, focus, mouse record) so it doesn't block
        DWORD consumed = 0;
        ReadConsoleInputA(h_in, &rec, 1, &consumed);
        if (rec.EventType == WINDOW_BUFFER_SIZE_EVENT) resized = true;
    }
}
#else
extern "C" void on_signal(int sig) {
    if (sig != SIGWINCH) g_quit = 1;  // TERM, INT, HUP, QUIT
    if (g_wake_fd >= 0) {
        int e = errno;
        ssize_t r = ::write(g_wake_fd, "x", 1);
        (void)r;
        errno = e;
    }
}

void retake() {
    if (RawTerm* t = g_active_term; t != nullptr && !t->active()) t->enter_tty(isatty(t->fd_out()) != 0);
    g_redraw_all = 1;
    if (g_wake_fd >= 0) {
        ssize_t r = ::write(g_wake_fd, "x", 1);
        (void)r;
    }
}

// ^Z: give the terminal back (mouse reporting off, main screen, the saved
// mode), stop as the default action would, and take it again on fg. When
// the stop is discarded (an orphaned process group) the terminal is taken
// back at once.
extern "C" void on_tstp(int) {
    const int e = errno;
    if (RawTerm* t = g_active_term) t->leave();
    struct sigaction act{};
    act.sa_handler = SIG_DFL;
    sigaction(SIGTSTP, &act, nullptr);
    sigset_t set;
    sigemptyset(&set);
    sigaddset(&set, SIGTSTP);
    sigprocmask(SIG_UNBLOCK, &set, nullptr);
    raise(SIGTSTP);  // stops here until fg
    act.sa_handler = on_tstp;
    sigaction(SIGTSTP, &act, nullptr);
    retake();
    errno = e;
}

// fg (also a SIGCONT after an outside SIGSTOP): repaint, and take the
// terminal again if it was given back.
extern "C" void on_cont(int) {
    const int e = errno;
    retake();
    errno = e;
}

// A crash: restore the terminal, then die of the same signal.
extern "C" void on_crash(int sig) {
    if (RawTerm* t = g_active_term) t->leave();
    struct sigaction dfl{};
    dfl.sa_handler = SIG_DFL;
    sigaction(sig, &dfl, nullptr);
    raise(sig);
}

void install_tui_signals() {
    struct sigaction act{};
    act.sa_handler = on_signal;
    for (int sg : {SIGWINCH, SIGTERM, SIGINT, SIGHUP, SIGQUIT}) sigaction(sg, &act, nullptr);
    act.sa_handler = on_tstp;
    sigaction(SIGTSTP, &act, nullptr);
    act.sa_handler = on_cont;
    sigaction(SIGCONT, &act, nullptr);
    act.sa_handler = on_crash;
    for (int sg : {SIGSEGV, SIGBUS, SIGILL, SIGFPE, SIGABRT}) sigaction(sg, &act, nullptr);
}
#endif

int poll_ms(uint64_t until, uint64_t now) {
    if (until <= now) return 0;
    uint64_t ms = (until - now) / 1000000ull + 1;
    return ms > 1000000 ? 1000000 : static_cast<int>(ms);
}

void run(App& app) {
    RawTerm term(0, 1, app.cfg->mouse && !g_no_mouse);
    term.enter();
    app.tty = true;
    g_active_term = &term;
    ScopeExit unterm([&] {
        g_active_term = nullptr;
        term.leave();
    });
#if !VITALS_WINDOWS
    int wp[2] = {-1, -1};
    if (::pipe(wp) == 0) {
        app.wake_r.reset(wp[0]);
        app.wake_w.reset(wp[1]);
        g_wake_fd = wp[1];
        fcntl(wp[1], F_SETFL, fcntl(wp[1], F_GETFL) | O_NONBLOCK);
        fcntl(wp[0], F_SETFD, FD_CLOEXEC);
        fcntl(wp[1], F_SETFD, FD_CLOEXEC);
    }
    install_tui_signals();
    ScopeExit unhook([] { g_wake_fd = -1; });
#else
    install_tui_signals();
    ScopeExit unhook([] { SetConsoleCtrlHandler(on_ctrl_event, FALSE); });
#endif
    connect_host(app);
    uint64_t next_local_ns = mono_ns() + 300000000ull;
    bool dirty = true;
    int64_t last_age_s = 0;
#if VITALS_WINDOWS
    std::array<PollFd, 1 + Fleet::kMaxHosts> pfds{};
#else
    std::array<pollfd, 3 + Fleet::kMaxHosts> pfds{};
#endif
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
        if (g_redraw_all != 0) {
            // back from ^Z: the terminal was in another state meanwhile
            g_redraw_all = 0;
            app.scr.full = true;
            dirty = true;
        }
        if (dirty) {
            app.draw();
            app.bytes_out += app.scr.flush(1);
            app.frames++;
            dirty = false;
        }
        // ask for what the frame just drawn shows (the drawing decides
        // which boxes are on screen) before waiting: right after connecting
        // the daemon's cached process scan and sensors then arrive at once
        // instead of after the next live sample, up to a second later
        if (app.show_jobs && app.conn) app.jobs.maybe_request(*app.conn);
        if (!app.show_jobs && !app.show_fleet && app.conn) app.pv.maybe_request(*app.conn, app.info, app.interval_s);
        int timeout = 1000;
        if (app.fleet) timeout = std::min(timeout, app.fleet->timeout_ms());
        if (app.local) timeout = poll_ms(next_local_ns, mono_ns());
        if (app.reconnect_at_ns != 0) timeout = std::min(timeout, poll_ms(app.reconnect_at_ns, mono_ns()));
#if VITALS_WINDOWS
        size_t np = 0;
        constexpr size_t kNoSlot = static_cast<size_t>(-1);
        size_t conn_idx = kNoSlot;
        if (app.conn && app.conn->fd() != kInvalidSock) {
            conn_idx = np;
            pfds[np++] = PollFd{app.conn->fd(), POLLIN, 0};
        }
        size_t fleet_base = np;
        size_t fleet_n = 0;
        if (app.fleet) {
            fleet_n = app.fleet->fds(std::span(pfds).subspan(fleet_base));
            np += fleet_n;
        }
        int win_to = std::min(timeout, 50);
        if (np > 0) {
            for (size_t i = 0; i < np; i++) pfds[i].revents = 0;
            ::WSAPoll(pfds.data(), static_cast<ULONG>(np), win_to);
        } else if (win_to > 0) {
            sleep_ms(static_cast<uint64_t>(win_to));
        }
        char kb[kReadMax];
        bool resized = false;
        ssize_t kn = read_console_nb(kb, sizeof kb, resized);
        if (resized) dirty = true;
        if (kn < 0) break;
        if (kn > 0 && app.on_keys(std::string_view(kb, static_cast<size_t>(kn)))) dirty = true;
        if (app.fleet) {
            if (app.fleet->handle(std::span(pfds).subspan(fleet_base, fleet_n)) && app.show_fleet) dirty = true;
            if (app.fleet->tick() && app.show_fleet) dirty = true;
        }
        if (app.conn && app.conn->broken()) {
            conn_lost(app, "closed");
            dirty = true;
        }
        if (app.conn && conn_idx != kNoSlot && (pfds[conn_idx].revents & (POLLIN | POLLHUP | POLLERR))) {
            Fill r = app.conn->fill(0);
            if (r == Fill::Eof) {
                conn_lost(app, "closed");
            } else if (r == Fill::Data) {
                app.last_frame_ns = mono_ns();
                drain_frames(app);
                if (app.conn && app.conn->corrupt()) conn_lost(app, "closed");
            } else if (r == Fill::Error || (pfds[conn_idx].revents & (POLLHUP | POLLERR))) {
                conn_lost(app, "closed");
            }
            dirty = true;
        }
#else
        size_t np = 0;
        pfds[np++] = pollfd{0, POLLIN, 0};
        pfds[np++] = pollfd{app.wake_r.get(), POLLIN, 0};
        pfds[np++] = pollfd{app.conn ? app.conn->fd() : -1, POLLIN, 0};
        if (app.fleet) np += app.fleet->fds(std::span(pfds).subspan(3));
        for (size_t i = 0; i < np; i++) pfds[i].revents = 0;
        ::poll(pfds.data(), static_cast<nfds_t>(np), timeout);
        // the terminal went away: leave instead of spinning
        if ((pfds[0].revents & (POLLHUP | POLLERR | POLLNVAL)) && !(pfds[0].revents & POLLIN)) break;
        if (pfds[0].revents & POLLIN) {
            char kb[kReadMax];
            ssize_t n = ::read(0, kb, sizeof kb);
            if (n < 0 && errno == EINTR) continue;  // ^Z and back, a resize
            if (n <= 0) break;
            if (app.on_keys(std::string_view(kb, static_cast<size_t>(n)))) dirty = true;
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
        if (app.conn && app.conn->broken()) {
            conn_lost(app, "closed");
            dirty = true;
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
#endif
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
    }
}

// ------------------------------------------------------------ dump

int dump(App& app, std::string_view spec, bool ansi, const TuiOpts& opts) {
    auto sz = parse_dump_size(spec);
    if (!sz) return 2;  // checked by main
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
    // --scroll N: card rows (fleet) or page rows (host view) scrolled
    if (opts.scroll > 0) {
        if (app.show_fleet) {
            if (app.fleet) app.fleet->scroll = opts.scroll;
        } else {
            app.vscroll = opts.scroll;
        }
        app.draw();
    }
    // --keys: keys pressed before the screenshot (o, sort keys, arrows, mouse
    // reports such as "\e[<65;10;5M" for a wheel step down)
    if (opts.keys) {
        const std::string_view ks = *opts.keys;
        size_t i = 0;
        while (i < ks.size()) {
            const size_t n = parse_key(ks.substr(i)).len;
            app.on_keys(ks.substr(i, n));
            app.draw();
            i += n;
        }
    }
    // the process and sensors boxes ask once they are on screen
    if (!app.show_fleet && !app.show_jobs && (app.pv.want_procs || app.pv.want_sensors)) {
        if (app.local) {
            app.local_panels();
            if (app.pv.want_procs) {
                sleep_ms(1000);  // a second scan: rates
                app.local_panels();
            }
        } else if (app.conn) {
            app.pv.maybe_request(*app.conn, app.info, app.interval_s);
            const uint64_t t_end = mono_ns() + 4000000000ull;
            const auto waiting = [&] {
                return (app.pv.want_procs && supports_procs(app.info) && (!app.pv.have_procs || app.pv.hdr.window == 0)) ||
                       (app.pv.want_sensors && supports_sensors(app.info) && !app.pv.have_sensors);
            };
            while (app.conn && mono_ns() < t_end && waiting()) {
                const Fill r = app.conn->fill(200);
                if (r == Fill::Eof || r == Fill::Error) break;
                drain_frames(app);
                if (app.conn) app.pv.maybe_request(*app.conn, app.info, app.interval_s);  // rates: a second answer
            }
        }
        app.draw();
    }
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
#if VITALS_WINDOWS
    return win_is_local_addr(addr);
#else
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
#endif
}

}  // namespace

int tui_main(Config& cfg, const std::optional<std::string>& host_arg, const TuiOpts& opts) {
    // a daemon that hangs up mid-write must not kill the TUI (Zig's runtime
    // ignores SIGPIPE by default)
#if !VITALS_WINDOWS
    ::signal(SIGPIPE, SIG_IGN);
#else
    sock_init();
#endif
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
    g_no_mouse = opts.no_mouse;
    if (opts.fleet) toggle_fleet(*app);
    int rc = 0;
    if (opts.dump) {
        // Zig: @enumFromInt(--zoom) panics above 4
        if (opts.zoom > 0) app->mode = static_cast<Mode>(opts.zoom);
        if (opts.jobs) app->show_jobs = true;
        rc = dump(*app, *opts.dump, opts.dump_ansi, opts);
    } else {
        if (opts.jobs) app->show_jobs = true;
        uint64_t t0 = mono_ns();
        run(*app);
        if (std::getenv("VITALS_STATS") != nullptr) {
            int64_t cpu_us = 0;
            long rss_kib = 0;
#if VITALS_WINDOWS
            FILETIME ct{}, et{}, kt{}, ut{};
            if (GetProcessTimes(GetCurrentProcess(), &ct, &et, &kt, &ut)) {
                auto ft = [](FILETIME f) -> uint64_t {
                    return (uint64_t{f.dwHighDateTime} << 32) | uint64_t{f.dwLowDateTime};
                };
                cpu_us = static_cast<int64_t>((ft(kt) + ft(ut)) / 10);
            }
            PROCESS_MEMORY_COUNTERS pmc{};
            if (GetProcessMemoryInfo(GetCurrentProcess(), &pmc, sizeof pmc)) {
                rss_kib = static_cast<long>(pmc.PeakWorkingSetSize / 1024);
            }
#else
            struct rusage ru{};
            getrusage(RUSAGE_SELF, &ru);
            cpu_us = (int64_t{ru.ru_utime.tv_sec} + ru.ru_stime.tv_sec) * 1000000 + ru.ru_utime.tv_usec +
                     ru.ru_stime.tv_usec;
            rss_kib = kMacos ? ru.ru_maxrss / 1024 : ru.ru_maxrss;
#endif
            double wall_s = static_cast<double>(mono_ns() - t0) / 1e9;
            eprint("tui: {}s wall, {} ms CPU ({}% of a core), max RSS {} KiB, {} frames, {} bytes out\n", zd(wall_s, 1),
                   cpu_us / 1000, zd(static_cast<double>(cpu_us) / 1e4 / wall_s, 3), rss_kib, app->frames,
                   app->bytes_out);
        }
    }
    return rc;
}

}  // namespace vitals
