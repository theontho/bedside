// TUI internals shared by tui.cpp, tui_classic.cpp, btop.cpp, fleet.cpp and
// jobsview.cpp (the App of tui.zig and its helpers).
#pragma once

#include <array>
#include <format>
#include <functional>
#include <memory>
#include <optional>
#include <span>
#include <string>
#include <string_view>
#include <unordered_map>
#include <vector>

#include "config.hpp"
#include "graph.hpp"
#include "jobsview.hpp"
#include "proto.hpp"
#include "term.hpp"
#include "tui.hpp"
#include "util.hpp"

namespace vitals {

inline constexpr size_t kMaxGpus = 4;
inline constexpr size_t kInfoCap = 8192;
inline constexpr size_t kZCap = 2048;
inline constexpr size_t kMaxCached = 10;

// ------------------------------------------------------------ formatting

inline std::string zd(double v, int prec = -1) { return zfmt(v, prec); }
// zd padded to width (align '<' left, '>' right), as Zig "{d:>3.0}".
std::string zdw(double v, int prec, size_t width, char align);
// std::format, or "" when the text needs cap bytes or more (the fixed
// buffers of the Zig reference, whose bufPrint "catch \"\"" drops it).
template <class... A>
std::string fmtc(size_t cap, std::format_string<A...> f, A&&... a) {
    std::string s = std::format(f, std::forward<A>(a)...);
    if (s.size() >= cap) s.clear();
    return s;
}
// Compact binary size: 7.1G, 512M, 660B.
std::string human(double n, std::string_view suffix = "");
std::string watts_str(double w);
Style pct_color(OptD p);
std::string local_hms(int64_t t);  // HH:MM:SS
inline std::string mib(double v) { return human(v * 1048576); }
// Bytes [a, b) of s, clamped (never throws).
inline std::string_view sub(std::string_view s, size_t a, size_t b = std::string_view::npos) {
    if (a > s.size()) a = s.size();
    if (b > s.size()) b = s.size();
    if (b < a) b = a;
    return s.substr(a, b - a);
}
// s[pre .. len-suf], nullopt when too short (the Zig reference slices unchecked).
inline std::optional<std::string_view> mid(std::string_view s, size_t pre, size_t suf) {
    if (s.size() < pre + suf) return std::nullopt;
    return s.substr(pre, s.size() - pre - suf);
}
inline size_t subz(size_t a, size_t b) { return a > b ? a - b : 0; }

// Screenshot privacy (p cycles, --privacy N): 0 off; 1 hides host names and
// IP addresses; 2 also CPU/GPU models, interface, disk and volume names.
extern int g_privacy;
// `real`, or "prefix N" when privacy is at least `level`.
std::string masked(int level, std::string_view prefix, size_t n, std::string_view real);

// ------------------------------------------------------------ name index

struct SvHash {
    using is_transparent = void;
    size_t operator()(std::string_view s) const noexcept { return std::hash<std::string_view>{}(s); }
};
using NameMap = std::unordered_map<std::string, uint32_t, SvHash, std::equal_to<>>;

// Name -> index for the current series directory.
class Dir {
public:
    std::vector<std::string> names;
    std::vector<uint32_t> scales;
    std::vector<int64_t> vals;

    [[nodiscard]] size_t size() const { return names.size(); }
    void reset(size_t n);
    void set(size_t i, std::string_view name, uint32_t scale);
    void truncate(size_t n);  // after a short (truncated) directory frame
    void index();             // after the last set
    [[nodiscard]] int find(std::string_view name) const;
    [[nodiscard]] bool has(std::string_view name) const { return find(name) >= 0; }
    [[nodiscard]] OptD get(std::string_view name) const;

private:
    NameMap map_;
};

// Info text (key=value lines).
class Info {
public:
    void set(std::string_view text) { buf_.assign(text.substr(0, std::min(text.size(), kInfoCap))); }
    [[nodiscard]] std::optional<std::string_view> get(std::string_view key) const;
    // Remote text: non-finite values are treated as absent.
    [[nodiscard]] OptD num(std::string_view key) const;
    [[nodiscard]] std::string_view text() const { return buf_; }

private:
    std::string buf_;
};

// Name index of a result frame.
class FrameIndex {
public:
    explicit FrameIndex(const RFrame& f);
    [[nodiscard]] const RSeries* find(std::string_view name) const;
    const RFrame& f;

private:
    NameMap map_;
};

// A value lookup: the directory's current values, or one result bucket.
struct Look {
    const Dir* d = nullptr;
    const FrameIndex* fx = nullptr;
    size_t i = 0;
    [[nodiscard]] OptD get(std::string_view name) const;
    static Look dir(const Dir& d) { return {&d, nullptr, 0}; }
};

// ------------------------------------------------------------ tracks
//
// Per-series history for the btop view (cores, memory parts, disk busy,
// temperatures): a live ring and zoom buckets per wanted directory name.
struct Track {
    std::string name;
    Hist hist;
    std::vector<float> z;
};

class Tracks {
public:
    std::vector<Track> v;
    static bool wanted(std::string_view name);
    void clear();
    void sync(const Dir& d);
    void push(const Look& l);
    [[nodiscard]] int find(std::string_view name) const;

private:
    NameMap map_;
};

// ------------------------------------------------------------ derived

struct Derived {
    OptD cpu;
    std::array<OptD, kMaxGpus> gpu;
    OptD watts, ram, rx, tx;
};

struct PPart {
    std::string_view label;
    OptD w, limit;
};
struct Power {
    OptD total;
    std::string_view label = "";
    std::vector<PPart> parts;  // at most 8
    std::string note;
    void add(std::string_view l, OptD w, OptD lim = std::nullopt) {
        if (parts.size() < 8) parts.push_back({l, w, lim});
    }
};

enum class GpuKind { Nvidia, Amd, Apple };
struct GpuDesc {
    std::string prefix;  // at most 8 bytes
    GpuKind kind = GpuKind::Apple;
    std::string name;
};

std::vector<GpuDesc> gpus_of(const Info& info, size_t cap = kMaxGpus);
Power power_of(const Info& info, const Look& l);

// ------------------------------------------------------------ app

enum class StyleKind : uint8_t { Classic, Btop };
enum Mode : int { kLive = 0, kH1, kD1, kW1, kMo1 };
inline constexpr std::array<int64_t, 5> kModeSpan = {0, 3600, 86400, 7 * 86400, 30 * 86400};
inline constexpr std::array<std::string_view, 5> kModeName = {"live", "1h", "1d", "1w", "1mo"};

struct LayoutKey {
    size_t w = 0, h = 0, host = 0, np = 0, ng = 0;
    uint8_t style = 0;
    bool operator==(const LayoutKey&) const = default;
};
struct Layout {
    bool valid = false;
    LayoutKey key;
    size_t gh = 0;
    std::array<uint8_t, 16> side{};
};

struct LocalSrc;
struct HostCache;
class Fleet;

struct ZoomData {
    size_t n = 0;
    std::array<float, kZCap> cpu{}, watts{}, ram{}, rx{}, tx{};
    std::array<std::array<float, kZCap>, kMaxGpus> gpu{};
    double kwh = 0;
    int64_t start = 0, end = 0;
    std::string tier;
    [[nodiscard]] std::span<const float> of(const std::array<float, kZCap>& a) const { return {a.data(), n}; }
};

struct App {
    explicit App(Config& c);
    ~App();
    App(const App&) = delete;
    App& operator=(const App&) = delete;

    Config* cfg;
    Screen scr;
    Dir dir;
    Info info;
    std::unique_ptr<LocalSrc> local;
    std::optional<Conn> conn;
    std::vector<HostCfg> hosts;
    size_t host_i = 0;
    Hist h_cpu, h_watts, h_ram, h_rx, h_tx;
    std::array<Hist, kMaxGpus> h_gpu;
    Mode mode = kLive;
    int64_t offset = 0;
    ZoomData z;
    bool z_dirty = true;
    uint64_t z_last_ns = 0;
    size_t z_width = 0;
    int64_t last_t = 0;
    std::string status_msg;
    bool show_jobs = false;
    bool mem_split = false;
    JobsView jobs;
    uint32_t interval_s = 1;
    Fd wake_r, wake_w;
    uint64_t frames = 0, bytes_out = 0;
    Layout layout;
    StyleKind style = StyleKind::Btop;
    Tracks tracks;
    bool net_sync = false;
    bool narrow = false;
    std::array<std::unique_ptr<HostCache>, kMaxCached> cache;
    long loaded = -1;  // -1 before the first connect
    int64_t cache_ttl = 900;
    bool have_data = false;
    int64_t cached_at = 0;
    bool connecting = false;
    uint64_t connect_ns = 0;
    uint64_t reconnect_at_ns = 0, backoff_ms = 0, last_frame_ns = 0;
    bool tty = false, slow_painted = false;
    std::string pend_live;
    std::unique_ptr<Fleet> fleet;
    bool show_fleet = false;

    [[nodiscard]] bool has_conn() const { return conn.has_value(); }
    Derived derive(const Look& l) const;
    [[nodiscard]] std::vector<GpuDesc> gpus() const { return gpus_of(info); }
    [[nodiscard]] std::string_view iface_kind(std::string_view name) const;
    [[nodiscard]] std::string host_name() const;  // masked at privacy >= 1
    [[nodiscard]] std::string_view cpu_model() const;  // "CPU" at privacy 2
    [[nodiscard]] std::string cached_label() const;
    [[nodiscard]] std::optional<std::string> loading_msg() const;
    [[nodiscard]] bool zoomed() const { return mode != kLive && z.n > 0; }
    [[nodiscard]] std::span<const float> zs(const std::array<float, kZCap>& a) const { return z.of(a); }
    void footer(size_t y, size_t w);
    void set_status(std::string s) { status_msg = s.size() >= 128 ? std::string() : std::move(s); }
    void draw();
};

OptD last_z(std::span<const float> v);

// tui_classic.cpp
void classic_draw(App& app);
// panel heights for graph height gh into out; returns the panel count
using LayoutMeasure = std::function<size_t(size_t gh, size_t* out)>;
size_t layout_plan(Layout& l, const LayoutKey& key, size_t rows, size_t ncol, const LayoutMeasure& measure,
                   size_t* heights);

// btop.cpp
bool btop_fits(size_t w, size_t h);
void btop_draw(App& app);

}  // namespace vitals
