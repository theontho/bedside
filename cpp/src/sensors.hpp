// Sensor list for the sensors panel (port of sensors.zig): every
// temperature, fan, voltage, current and power reading the host exposes,
// grouped, plus battery details. Text format: docs/PROTOCOL.md (`n` / `N`).
#pragma once

#include <array>
#include <optional>
#include <string>
#include <string_view>
#include <vector>

#include "util.hpp"

namespace vitals::sensors {

// Group order for display. Unknown groups sort last.
inline constexpr std::array<std::string_view, 12> kGroups = {"cpu",     "gpu",  "soc",   "memory", "drives",  "battery",
                                                               "fans",    "board", "power", "other",  "voltage", "current"};
size_t group_rank(std::string_view g);

struct Entry {
    std::string_view group, label, unit;  // unit: C rpm V A W % mAh min cycles, or "" (text)
    std::optional<double> value;
    std::optional<double> max;  // meter bound: fan max rpm, critical temperature, design capacity
    std::string_view text;      // non-numeric value (battery state)
};

// group TAB label TAB unit TAB value [TAB max]; nothing for a missing value.
void write_row(std::string& out, std::string_view group, std::string_view label, std::string_view unit, std::optional<double> value,
               std::optional<double> max);
// A text value (unit empty).
void write_text(std::string& out, std::string_view group, std::string_view label, std::string_view text);
// Rows of an `N` payload (after the header); views point into text.
std::vector<Entry> parse(std::string_view text, size_t max_rows = 512);

struct Battery {
    std::optional<double> pct;
    std::string_view state;  // charging, discharging, full, not charging, on AC, not charging
    std::optional<double> cycles, design_cycles, health, full_mah, design_mah, full_wh, design_wh;
    std::optional<double> watts;  // + charging, - discharging
    std::optional<double> volts, amps, temp, minutes, adapter_w;
    void write(std::string& out) const;
};

// Linux /sys/class/power_supply/<BAT>/uevent.
Battery parse_uevent(std::string_view text);
// The first power_supply of type Battery.
std::optional<Battery> linux_battery();

// ---------------------------------------------------------------- hwmon
std::string_view chip_group(std::string_view name);
enum class Kind : uint8_t { Temp, Fan, In, Curr, Power };
struct HwFile {
    Kind kind;
    uint32_t n;
};
// "temp3_input" -> (temp, 3); also power1_average.
std::optional<HwFile> hwmon_file(std::string_view name);
bool plausible(Kind k, double v);

struct Item {
    Fd fd;
    Kind kind = Kind::Temp;
    std::string_view group;
    std::string label;
    std::optional<double> max;
    bool slow = false, board = false, stored = false;
    std::optional<double> value;
};

// Every hwmon reading (Linux), read on demand at most every 2 s (drive
// sensors every 10 s).
class Hwmon {
public:
    std::string root = "/sys/class/hwmon";
    std::vector<Item> items;
    uint64_t scan_ns = 0, read_ns = 0, slow_ns = 0;

    void scan();
    void refresh_all(uint64_t now_ns);
    void refresh_stored();
    [[nodiscard]] std::optional<double> value_at(size_t i) const { return i < items.size() ? items[i].value : std::nullopt; }
    void write(std::string& out) const;
    // Hottest motherboard temperature (t.board).
    [[nodiscard]] std::optional<double> board_max() const;

private:
    void scan_chip(const std::string& hw);
};

// ---------------------------------------------------------------- macOS SMC
struct SmcGroup {
    std::string_view group, what;
};
std::optional<SmcGroup> smc_group(std::string_view key);
// A reading worth listing (by the key's first letter).
bool smc_plausible(char kind, double v);

}  // namespace vitals::sensors
