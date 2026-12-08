// The btop view's process and sensors boxes: request state (answers from
// the daemon's `p` / `n` requests, or the local scanner) and key handling
// (panels.zig). The drawing is in btop.cpp. Requests are sent only while a
// box is on screen and only to daemons that advertise them (`procs=` /
// `sensors=1` info keys), so older daemons never see an unknown request.
#include <algorithm>

#include "tui_app.hpp"

namespace vitals {

namespace {
// Hotkeys of the sort keys, in procs::Key order.
constexpr std::array<uint8_t, 5> kSortKeys = {'c', 'm', 'd', 'n', 'e'};
constexpr uint64_t kSec = 1'000'000'000;
}  // namespace

void PanelState::reset() {
    rows.clear();
    ents.clear();
    have_procs = false;
    have_sensors = false;
    p_req_ns = 0;
    s_req_ns = 0;
    scroll = 0;
    hdr = procs::Header{};
}

void PanelState::on_procs(std::string_view payload) {
    praw.assign(payload);
    rows = procs::parse(praw, hdr, kMaxRows);
    have_procs = true;
}

void PanelState::on_sensors(std::string_view payload) {
    sraw.assign(payload);
    ents = sensors::parse(sraw, kMaxSensors);
    have_sensors = true;
}

size_t PanelState::want_rows() const { return std::min(kMaxRows, std::max<size_t>(40, scroll + visible + 20)); }

void PanelState::maybe_request(Conn& cn, const Info& info, uint32_t interval_s) {
    const uint64_t now = mono_ns();
    // the first answer after a pause has no rates (window=0): ask again in 1 s
    // (the daemon rescans at most every `interval` s, 4 s on hosts with many
    // processes, so asking faster gains nothing)
    const uint64_t scan_s = hdr.interval >= 1 && hdr.interval <= 60 ? static_cast<uint64_t>(hdr.interval) : 0;
    const uint64_t every = have_procs && hdr.window == 0 ? kSec : std::max<uint64_t>({interval_s, 2, scan_s}) * kSec;
    if (want_procs && supports_procs(info) && (p_req_ns == 0 || subz(now, p_req_ns) >= every)) {
        p_req_ns = now;
        std::string b(8, '\0');
        wr_le32(b.data(), 4);
        b[4] = 'p';
        b[5] = static_cast<char>(key);
        const auto n = static_cast<uint16_t>(want_rows());
        b[6] = static_cast<char>(n & 0xff);
        b[7] = static_cast<char>(n >> 8);
        (void)cn.send(b);
    }
    if (want_sensors && supports_sensors(info) && (s_req_ns == 0 || subz(now, s_req_ns) >= 5 * kSec)) {
        s_req_ns = now;
        std::string b(5, '\0');
        wr_le32(b.data(), 1);
        b[4] = 'n';
        (void)cn.send(b);
    }
}

void PanelState::local_refresh(procs::Scanner& sc, procs::PowerMean& pw, Collector& col, const Sample& sample, OptD cpu_w) {
    std::string b;
    if (want_procs) {
        if (key == procs::Key::Net) sc.want_net(mono_ns());
        // every refresh on small hosts (as before); at the long period on
        // hosts with many processes, re-sorting the last scan in between
        // when the key or the scroll position changed
        const uint64_t now0 = mono_ns();
        const bool scan = sc.period_ns() <= procs::kPeriodSmallNs || sc.window_s() == 0 || sc.due(now0, 100'000'000ULL);
        if (scan) sc.scan(now0, pw.take(cpu_w));
        if (scan || p_req_ns == 0) {
            p_req_ns = now0;
            procs::Opts o;
            o.key = key;
            o.n = want_rows();
            sc.write(b, o);
            on_procs(b);
        }
    }
    const uint64_t now = mono_ns();
    if (want_sensors && (s_req_ns == 0 || subz(now, s_req_ns) >= 5 * kSec)) {
        s_req_ns = now;
        b = "t=0\n\n";
        col.sensor_list(b, sample);
        on_sensors(b);
    }
}

bool PanelState::on_key(uint8_t k, const Info& info) {
    for (size_t i = 0; i < kSortKeys.size(); i++) {
        if (k != kSortKeys[i]) continue;
        const auto pk = static_cast<procs::Key>(i);
        if (!has_key(info, pk)) return false;
        key = pk;
        scroll = 0;
        p_req_ns = 0;
        return true;
    }
    return false;
}

void PanelState::scroll_by(long n) {
    const auto max = static_cast<long>(max_scroll());
    scroll = static_cast<size_t>(std::clamp(static_cast<long>(scroll) + n, 0L, max));
    p_req_ns = 0;
}

size_t PanelState::max_scroll() const {
    const size_t total = std::max(subz(hdr.procs, hdr.unreadable), rows.size());
    return subz(std::min(total, kMaxRows), visible);
}

bool supports_procs(const Info& info) {
    auto v = info.get("procs");
    return v && !v->empty();
}
bool supports_sensors(const Info& info) { return info.get("sensors").has_value(); }

bool has_key(const Info& info, procs::Key k) {
    const std::string_view list = info.get("procs").value_or("");
    Split it(list, ',');
    while (auto name = it.next())
        if (*name == procs::key_name(k)) return true;
    return false;
}

std::string_view args_tail(std::string_view name, std::string_view args) {
    // a path with spaces ("/Applications/Brave Browser.app/.../Brave Browser")
    if (!args.empty() && args[0] == '/' && !name.empty()) {
        size_t pos = 0;
        while (true) {
            const size_t at = args.find(name, pos);
            if (at == std::string_view::npos) break;
            const size_t end = at + name.size();
            if (at > 0 && args[at - 1] == '/' && (end == args.size() || args[end] == ' ')) {
                const std::string_view head = args.substr(0, at);
                if (head.find(' ') == std::string_view::npos || head.find(".app/") != std::string_view::npos) {
                    std::string_view rest = args.substr(end);
                    while (!rest.empty() && rest[0] == ' ') rest.remove_prefix(1);
                    return rest;
                }
            }
            pos = at + 1;
        }
    }
    const size_t sp = std::min(args.find(' '), args.size());
    const std::string_view argv0 = args.substr(0, sp);
    const size_t slash = argv0.rfind('/');
    if (slash == std::string_view::npos) return args;
    const std::string_view base = argv0.substr(slash + 1);
    std::string_view rest = args.substr(sp);
    while (!rest.empty() && rest[0] == ' ') rest.remove_prefix(1);
    // macOS truncates p_comm to 16 bytes
    if (base == name || (name.size() >= 15 && base.starts_with(name))) return rest;
    return args.substr(argv0.size() - base.size());
}

}  // namespace vitals
