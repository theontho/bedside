/* Sensor list for the sensors panel (port of sensors.zig): every
 * temperature, fan, voltage, current and power reading the host exposes,
 * grouped, plus battery details. Read on demand (an `n` request) and
 * throttled; text format in docs/PROTOCOL.md (`n` / `N`). */
#ifndef VITALS_SENSORS_H
#define VITALS_SENSORS_H

#include "util.h"

#define SENSOR_GROUPS 12
extern const char *const sensor_groups[SENSOR_GROUPS];
size_t sensor_group_rank(const char *g, size_t n);

typedef struct {
    str_t group, label, unit, text;
    bool has_value, has_max;
    double value, max;
} sentry_t;

/* group TAB label TAB unit TAB value [TAB max]; nothing when !has_value */
void sensors_write_row(buf_t *out, const char *group, const char *label, const char *unit, bool has_value,
                       double value, bool has_max, double max);
void sensors_write_text(buf_t *out, const char *group, const char *label, const char *text);
size_t sensors_parse(const char *text, size_t len, sentry_t *rows, size_t cap);

typedef struct {
    bool has_pct, has_cycles, has_design_cycles, has_health, has_full_mah, has_design_mah, has_full_wh,
        has_design_wh, has_watts, has_volts, has_amps, has_temp, has_minutes, has_adapter_w;
    double pct, cycles, design_cycles, health, full_mah, design_mah, full_wh, design_wh, watts, volts, amps, temp,
        minutes, adapter_w;
    const char *state; /* "" or a static string */
} battery_t;

void battery_write(const battery_t *b, buf_t *out);
void sensors_parse_uevent(const char *text, size_t len, battery_t *b);

const char *sensors_chip_group(const char *name);
typedef enum { SK_TEMP, SK_FAN, SK_IN, SK_CURR, SK_POWER } skind_t;
bool sensors_hwmon_file(const char *name, skind_t *kind, uint32_t *n);
bool sensors_plausible(skind_t k, double v);

typedef struct {
    int fd;
    skind_t kind;
    const char *group; /* static */
    char label[65];
    bool has_max, slow, board, stored, has_value;
    double max, value;
} sitem_t;

typedef struct {
    char root[256];
    sitem_t *items;
    size_t n, cap;
    uint64_t scan_ns, read_ns, slow_ns;
} hwmon_t;

void hwmon_init(hwmon_t *h);
void hwmon_free(hwmon_t *h);
void hwmon_scan(hwmon_t *h);
void hwmon_refresh_all(hwmon_t *h, uint64_t now_ns);
void hwmon_refresh_stored(hwmon_t *h);
void hwmon_write(const hwmon_t *h, buf_t *out);
bool hwmon_board_max(const hwmon_t *h, double *out);

/* Linux: the first power_supply of type Battery. */
bool sensors_linux_battery(battery_t *b);

/* Apple Silicon SMC key -> group and label prefix ("what" may be ""). */
bool sensors_smc_group(const char *key, size_t n, const char **group, const char **what);

#endif
