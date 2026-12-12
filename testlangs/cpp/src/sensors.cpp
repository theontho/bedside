#include "sensors.hpp"

#include <fcntl.h>
#if VITALS_WINDOWS
#include <io.h>
#else
#include <unistd.h>
#endif

#include <algorithm>
#include <cmath>

#include "parse.hpp"

namespace vitals::sensors {

size_t group_rank(std::string_view g) {
    for (size_t i = 0; i < kGroups.size(); i++)
        if (kGroups[i] == g) return i;
    return kGroups.size();
}

namespace {

void field(std::string& out, std::string_view s) {
    for (char ch : s) out += (ch == '\t' || ch == '\n' || ch == '\r') ? ' ' : ch;
}

void fmt_val(std::string& out, std::string_view unit, double v) {
    if (unit == "V" || unit == "A") zfmt_to(out, v, 3);
    else if (unit == "W" || unit == "C") zfmt_to(out, v, 2);
    else zfmt_to(out, v, 0);
}

std::optional<double> pf(std::string_view s) { return parse_f64(s); }

}  // namespace

void write_row(std::string& out, std::string_view group, std::string_view label, std::string_view unit, std::optional<double> value,
               std::optional<double> max) {
    if (!value || !std::isfinite(*value)) return;
    field(out, group);
    out += '\t';
    field(out, label);
    out += '\t';
    field(out, unit);
    out += '\t';
    fmt_val(out, unit, *value);
    if (max && std::isfinite(*max) && *max > 0) {
        out += '\t';
        fmt_val(out, unit, *max);
    }
    out += '\n';
}

void write_text(std::string& out, std::string_view group, std::string_view label, std::string_view text) {
    field(out, group);
    out += '\t';
    field(out, label);
    out += "\t\t";
    field(out, text);
    out += '\n';
}

std::vector<Entry> parse(std::string_view text, size_t max_rows) {
    std::vector<Entry> rows;
    Split it(text, '\n');
    while (auto line = it.next())
        if (line->empty()) break;
    while (auto line = it.next()) {
        if (rows.size() == max_rows) break;
        if (line->empty()) continue;
        Split f(*line, '\t');
        Entry e;
        auto g = f.next(), l = f.next(), u = f.next();
        if (!g || !l || !u) continue;
        e.group = *g;
        e.label = *l;
        e.unit = *u;
        auto v = f.next();
        if (!v) continue;
        if (auto x = pf(*v); x && std::isfinite(*x)) e.value = x;
        else e.text = *v;
        if (auto m = f.next()) e.max = pf(*m);
        rows.push_back(e);
    }
    return rows;
}

void Battery::write(std::string& out) const {
    const std::string_view g = "battery";
    write_row(out, g, "Charge", "%", pct, 100);
    if (!state.empty()) write_text(out, g, "State", state);
    write_row(out, g, "Health", "%", health, 100);
    write_row(out, g, "Cycles", "cycles", cycles, design_cycles);
    write_row(out, g, "Full charge", "mAh", full_mah, design_mah);
    write_row(out, g, "Full charge", "Wh", full_wh, design_wh);
    write_row(out, g, "Power", "W", watts, std::nullopt);
    write_row(out, g, "Voltage", "V", volts, std::nullopt);
    write_row(out, g, "Current", "A", amps, std::nullopt);
    write_row(out, g, "Temperature", "C", temp, std::nullopt);
    write_row(out, g, watts && *watts > 0 ? "Time to full" : "Time left", "min", minutes, std::nullopt);
    write_row(out, g, "Adapter", "W", adapter_w, std::nullopt);
}

Battery parse_uevent(std::string_view text) {
    Battery b;
    std::string_view st;
    std::optional<double> en_now, ch_now, cur, pw;
    auto div = [](std::optional<double> x, double d) -> std::optional<double> {
        if (!x) return std::nullopt;
        return *x / d;
    };
    Split it(text, '\n');
    while (auto line = it.next()) {
        const size_t eq = line->find('=');
        if (eq == std::string_view::npos) continue;
        if (!line->starts_with("POWER_SUPPLY_")) continue;
        if (eq < 13) continue;
        const std::string_view k = line->substr(13, eq - 13), v = line->substr(eq + 1);
        const auto x = pf(v);
        if (k == "STATUS") st = v;
        else if (k == "CAPACITY") b.pct = x;
        else if (k == "CYCLE_COUNT") b.cycles = x;
        else if (k == "ENERGY_FULL") b.full_wh = div(x, 1e6);
        else if (k == "ENERGY_FULL_DESIGN") b.design_wh = div(x, 1e6);
        else if (k == "ENERGY_NOW") en_now = div(x, 1e6);
        else if (k == "CHARGE_FULL") b.full_mah = div(x, 1e3);
        else if (k == "CHARGE_FULL_DESIGN") b.design_mah = div(x, 1e3);
        else if (k == "CHARGE_NOW") ch_now = div(x, 1e3);
        else if (k == "POWER_NOW") pw = div(x, 1e6);
        else if (k == "CURRENT_NOW") cur = div(x, 1e6);
        else if (k == "VOLTAGE_NOW") b.volts = div(x, 1e6);
        else if (k == "TEMP") b.temp = div(x, 10);
    }
    b.state = st == "Charging"       ? "charging"
              : st == "Discharging"  ? "discharging"
              : st == "Full"         ? "full"
              : st == "Not charging" ? "not charging"
                                     : "";
    const double sign = b.state == "discharging" ? -1 : 1;
    if (!pw && cur && b.volts) pw = *cur * *b.volts;
    if (pw) b.watts = sign * std::fabs(*pw);
    if (cur) b.amps = sign * std::fabs(*cur);
    if (b.full_wh && b.design_wh && *b.design_wh > 0) b.health = 100 * *b.full_wh / *b.design_wh;
    else if (b.full_mah && b.design_mah && *b.design_mah > 0) b.health = 100 * *b.full_mah / *b.design_mah;
    if (b.watts && std::fabs(*b.watts) > 0.05) {
        const double w = *b.watts;
        if (en_now) {
            const double e = *en_now, full = b.full_wh.value_or(e);
            b.minutes = 60 * (w < 0 ? e : std::max(full - e, 0.0)) / std::fabs(w);
        } else if (ch_now && b.amps && std::fabs(*b.amps) > 0.001) {
            const double q = *ch_now, a = *b.amps, full = b.full_mah.value_or(q);
            b.minutes = 60 * (a < 0 ? q : std::max(full - q, 0.0)) / 1000 / std::fabs(a);
        }
    }
    if (b.state.empty() && !b.pct) return {};
    return b;
}

std::optional<Battery> linux_battery() {
    const std::string root = "/sys/class/power_supply";
    auto names = list_dir(root);
    if (!names) return std::nullopt;
    for (const auto& name : *names) {
        auto ty = read_small(root + "/" + name + "/type", 32);
        if (!ty || *ty != "Battery") continue;
        // the uevent text outlives the call: keep it in a static buffer
        // per call site is not needed, Battery views only static strings
        auto text = read_small(root + "/" + name + "/uevent", 2048);
        if (!text) continue;
        Battery b = parse_uevent(*text);
        if (b.pct || !b.state.empty()) return b;
    }
    return std::nullopt;
}

// ---------------------------------------------------------------- hwmon

std::string_view chip_group(std::string_view n) {
    auto sw = [&](std::string_view p) { return n.starts_with(p); };
    if (n == "k10temp" || n == "zenpower" || n == "coretemp" || n == "cpu_thermal" || sw("x86_pkg")) return "cpu";
    if (n == "amdgpu" || n == "radeon" || n == "nouveau" || n == "i915" || n == "xe") return "gpu";
    if (n == "nvme" || n == "drivetemp") return "drives";
    if (n == "spd5118" || n == "jc42") return "memory";
    if (sw("BAT") || n == "battery") return "battery";
    if (sw("nct") || sw("it8") || sw("w83") || sw("f71") || sw("asus") || n == "gigabyte_wmi" || n == "dell_smm" || n == "thinkpad" ||
        sw("applesmc"))
        return "board";
    return "other";
}

namespace {
constexpr std::string_view kKindPrefix[] = {"temp", "fan", "in", "curr", "power"};
constexpr std::string_view kKindUnit[] = {"C", "rpm", "V", "A", "W"};
constexpr double kKindDiv[] = {1000, 1, 1000, 1000, 1e6};
size_t ki(Kind k) { return static_cast<size_t>(k); }
}  // namespace

std::optional<HwFile> hwmon_file(std::string_view name) {
    const size_t us = name.find('_');
    if (us == std::string_view::npos) return std::nullopt;
    const std::string_view suffix = name.substr(us + 1);
    if (suffix != "input" && suffix != "average") return std::nullopt;
    for (size_t k = 0; k < 5; k++) {
        const auto p = kKindPrefix[k];
        if (!name.starts_with(p) || us < p.size()) continue;
        const std::string_view digits = name.substr(p.size(), us - p.size());
        if (digits.empty()) continue;
        auto n = parse_u64(digits);
        if (!n || *n > UINT32_MAX || digits[0] == '+') continue;
        const Kind kind = static_cast<Kind>(k);
        if (suffix != "input" && kind != Kind::Power) return std::nullopt;
        return HwFile{kind, static_cast<uint32_t>(*n)};
    }
    return std::nullopt;
}

bool plausible(Kind k, double v) {
    switch (k) {
    case Kind::Temp: return v > -40 && v < 200 && v != 0;
    case Kind::Fan: return v >= 0 && v < 30000;
    case Kind::In: return v > -100 && v < 1000;
    case Kind::Curr: return v > -1000 && v < 1000;
    case Kind::Power: return v >= 0 && v < 5000;
    }
    return false;
}

void Hwmon::scan() {
    items.clear();
    auto names = list_dir(root);
    if (!names) return;
    std::vector<std::string> hws = std::move(*names);
    if (hws.size() > 64) hws.resize(64);
    for (auto& h : hws)
        if (h.size() > 15) h.resize(15);
    // hwmonN in numeric order, so the list order is stable
    std::sort(hws.begin(), hws.end(), [](const std::string& a, const std::string& b) {
        if (a.size() != b.size()) return a.size() < b.size();
        return a < b;
    });
    for (const auto& h : hws) scan_chip(h);
}

void Hwmon::scan_chip(const std::string& hw) {
    const std::string dir = root + "/" + hw;
    auto chip_raw = read_small(dir + "/name", 64);
    if (!chip_raw) return;
    std::string chip = *chip_raw;
    const std::string_view group = chip_group(chip);
    // a drive's sensors are named after the drive (nvme0, sda)
#if !VITALS_WINDOWS
    if (chip == "nvme") {
        char lb[256];
        const ssize_t n = ::readlink((dir + "/device").c_str(), lb, sizeof lb);
        if (n > 0) {
            const std::string_view t(lb, static_cast<size_t>(n));
            const size_t sl = t.rfind('/');
            const std::string_view base = t.substr(sl == std::string_view::npos ? 0 : sl + 1);
            if (base.starts_with("nvme")) chip = std::string(base.substr(0, 64));
        }
    } else
#endif
    if (chip == "drivetemp") {
        if (auto ds = list_dir(dir + "/device/block"); ds && !ds->empty()) chip = (*ds)[0].substr(0, 64);
    }
    std::vector<std::string> files;
    if (auto fs = list_dir(dir)) {
        for (auto& f : *fs) {
            if (files.size() == 128) break;
            if (f.size() >= 24 || !hwmon_file(f)) continue;
            files.push_back(f);
        }
    }
    std::sort(files.begin(), files.end(), [](const std::string& a, const std::string& b) {
        const auto fa = *hwmon_file(a), fb = *hwmon_file(b);
        if (fa.kind != fb.kind) return fa.kind < fb.kind;
        if (fa.n != fb.n) return fa.n < fb.n;
        return a.ends_with("_input") && !b.ends_with("_input");
    });
    for (size_t fi = 0; fi < files.size(); fi++) {
        const std::string& f = files[fi];
        const HwFile hf = *hwmon_file(f);
        // power: skip *_average when *_input of the same sensor exists
        if (hf.kind == Kind::Power && f.ends_with("_average") && fi > 0) {
            if (auto pf2 = hwmon_file(files[fi - 1]); pf2 && pf2->kind == Kind::Power && pf2->n == hf.n) continue;
        }
        Fd fd = open_fd(dir + "/" + f, O_RDONLY);
        if (!fd) continue;
        Item item;
        item.fd = std::move(fd);
        item.kind = hf.kind;
        const bool gpu = group == "gpu";
        if (hf.kind == Kind::Fan && !gpu) item.group = "fans";
        else if (hf.kind == Kind::In) item.group = gpu ? group : "voltage";
        else if (hf.kind == Kind::Curr) item.group = gpu ? group : "current";
        else item.group = group;
        item.board = group == "board" && hf.kind == Kind::Temp;
        item.slow = group == "drives";
        item.stored = item.board || (hf.kind == Kind::Fan && item.group == "fans");
        const std::string_view pre = kKindPrefix[ki(hf.kind)];
        auto lab = read_small(std::format("{}/{}{}_label", dir, pre, hf.n), 64);
        std::string text;
        if (lab) text = lab->empty() ? chip : std::format("{} {}", chip, *lab);
        else text = std::format("{} {}{}", chip, pre, hf.n);
        if (text.size() > 64) text = chip;  // Zig: the 64-byte buffer did not fit
        item.label = std::string(utf8_prefix(text, 64));
        const std::string_view max_name = hf.kind == Kind::Temp ? "crit" : hf.kind == Kind::Power ? "cap" : "max";
        if (auto ms = read_small(std::format("{}/{}{}_{}", dir, pre, hf.n, max_name), 32)) {
            if (auto m = parse_f64(*ms); m && *m > 0) item.max = *m / kKindDiv[ki(hf.kind)];
        }
        items.push_back(std::move(item));
    }
}

namespace {
void read_item(Item& it) {
    char b[32];
    // a sysfs attribute is one show(): a single read gets all of it
    ssize_t r;
#if VITALS_WINDOWS
    ::_lseek(it.fd.get(), 0, SEEK_SET);
    r = ::_read(it.fd.get(), b, sizeof b);
#else
    while ((r = ::pread(it.fd.get(), b, sizeof b, 0)) < 0 && errno == EINTR) {}
#endif
    if (r < 0) {
        it.value.reset();
        return;
    }
    const size_t n = static_cast<size_t>(r);
    auto x = parse_f64(trim(std::string_view(b, n), " \n"));
    if (!x) {
        it.value.reset();
        return;
    }
    const double v = *x / kKindDiv[ki(it.kind)];
    if (plausible(it.kind, v)) it.value = v;
    else it.value.reset();
}
}  // namespace

void Hwmon::refresh_all(uint64_t now_ns) {
    if (scan_ns == 0) {
        scan();
        scan_ns = now_ns;
    }
    if (read_ns != 0 && now_ns - read_ns < 2'000'000'000ULL) return;
    read_ns = now_ns;
    const bool slow = slow_ns == 0 || now_ns - slow_ns >= 10'000'000'000ULL;
    if (slow) slow_ns = now_ns;
    for (auto& it : items) {
        if (it.slow && !slow && it.value) continue;
        read_item(it);
    }
}

void Hwmon::refresh_stored() {
    for (auto& it : items)
        if (it.stored) read_item(it);
}

void Hwmon::write(std::string& out) const {
    for (const auto& it : items) write_row(out, it.group, it.label, kKindUnit[ki(it.kind)], it.value, it.max);
}

std::optional<double> Hwmon::board_max() const {
    std::optional<double> m;
    for (const auto& it : items)
        if (it.board && it.value) m = m ? std::max(*m, *it.value) : *it.value;
    return m;
}

// ---------------------------------------------------------------- SMC

namespace {
std::string_view smc_power_name(std::string_view key) {
    constexpr std::pair<std::string_view, std::string_view> names[] = {
        {"PSTR", "System total"}, {"PDTR", "DC in"}, {"PPBR", "Battery"}, {"PDBR", "Display"}, {"PBwo", "Display"}};
    for (const auto& [k, v] : names)
        if (k == key) return v;
    return "";
}
}  // namespace

std::optional<SmcGroup> smc_group(std::string_view key) {
    if (key.size() != 4) return std::nullopt;
    const char k1 = key[1];
    switch (key[0]) {
    case 'T':
        if (key.substr(2) == "0P" && k1 == 's') return SmcGroup{"other", "Palm rest"};
        switch (k1) {
        case 'p': return SmcGroup{"cpu", "P-core"};
        case 'e': return SmcGroup{"cpu", "E-core"};
        case 'C': return SmcGroup{"cpu", "CPU"};
        case 'g':
        case 'G': return SmcGroup{"gpu", "GPU"};
        case 'm': return SmcGroup{"memory", "Memory"};
        case 's':
        case 'S': return SmcGroup{"soc", "SoC"};
        case 'B': return SmcGroup{"battery", "Battery"};
        case 'H': return SmcGroup{"drives", "SSD"};
        case 'a': return SmcGroup{"other", "Airflow"};
        case 'W': return SmcGroup{"other", "Wi-Fi"};
        default: return SmcGroup{"other", ""};
        }
    case 'P': return SmcGroup{"power", smc_power_name(key)};
    case 'V': return SmcGroup{"voltage", key == "VD0R" ? "DC in" : ""};
    case 'I': return SmcGroup{"current", key == "ID0R" ? "DC in" : ""};
    default: return std::nullopt;
    }
}

bool smc_plausible(char kind, double v) {
    switch (kind) {
    case 'T': return v > 10 && v < 150;
    case 'P': return v != 0 && std::fabs(v) < 400 && !(std::fabs(v) >= 100 && v == std::round(v));
    case 'V': return v != 0 && std::fabs(v) <= 60;
    default: return v != 0 && std::fabs(v) <= 40;
    }
}

}  // namespace vitals::sensors
