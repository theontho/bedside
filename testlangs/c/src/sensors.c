/* Sensor list for the sensors panel (port of sensors.zig). */
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <math.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#include "parse.h"
#include "sensors.h"

const char *const sensor_groups[SENSOR_GROUPS] = {"cpu",     "gpu",  "soc",   "memory", "drives",  "battery",
                                                  "fans",    "board", "power", "other",  "voltage", "current"};

size_t sensor_group_rank(const char *g, size_t n) {
    for (size_t i = 0; i < SENSOR_GROUPS; i++)
        if (strlen(sensor_groups[i]) == n && !memcmp(sensor_groups[i], g, n)) return i;
    return SENSOR_GROUPS;
}

static void field(buf_t *out, const char *s) {
    for (; *s; s++) buf_byte(out, (uint8_t)(*s == '\t' || *s == '\n' || *s == '\r' ? ' ' : *s));
}

static const char *fmt_val(char *buf, size_t cap, const char *unit, double v) {
    int prec = !strcmp(unit, "V") || !strcmp(unit, "A") ? 3 : !strcmp(unit, "W") || !strcmp(unit, "C") ? 2 : 0;
    return zfmt(buf, cap, v, prec);
}

void sensors_write_row(buf_t *out, const char *group, const char *label, const char *unit, bool has_value,
                       double value, bool has_max, double max) {
    if (!has_value || !isfinite(value)) return;
    char b[64];
    field(out, group);
    buf_byte(out, '\t');
    field(out, label);
    buf_byte(out, '\t');
    field(out, unit);
    buf_byte(out, '\t');
    buf_cstr(out, fmt_val(b, sizeof b, unit, value));
    if (has_max && isfinite(max) && max > 0) {
        buf_byte(out, '\t');
        buf_cstr(out, fmt_val(b, sizeof b, unit, max));
    }
    buf_byte(out, '\n');
}

void sensors_write_text(buf_t *out, const char *group, const char *label, const char *text) {
    field(out, group);
    buf_byte(out, '\t');
    field(out, label);
    buf_cstr(out, "\t\t");
    field(out, text);
    buf_byte(out, '\n');
}

static bool split_tab(const char **p, const char *end, str_t *out) {
    if (!*p) return false;
    const char *t = memchr(*p, '\t', (size_t)(end - *p));
    out->p = *p;
    out->n = (size_t)((t ? t : end) - *p);
    *p = t ? t + 1 : NULL;
    return true;
}

size_t sensors_parse(const char *text, size_t len, sentry_t *rows, size_t cap) {
    lines_t it = lines_init(text, len);
    str_t line;
    while (lines_next(&it, &line))
        if (line.n == 0) break;
    size_t n = 0;
    while (lines_next(&it, &line)) {
        if (n == cap) break;
        if (line.n == 0) continue;
        const char *p = line.p, *end = line.p + line.n;
        sentry_t e;
        memset(&e, 0, sizeof e);
        e.text.p = "";
        str_t v, m;
        if (!split_tab(&p, end, &e.group) || !split_tab(&p, end, &e.label) || !split_tab(&p, end, &e.unit) ||
            !split_tab(&p, end, &v))
            continue;
        double x;
        e.has_value = parse_f64(v.p, v.n, &x) && isfinite(x);
        if (e.has_value) e.value = x;
        else e.text = v;
        if (split_tab(&p, end, &m)) e.has_max = parse_f64(m.p, m.n, &e.max);
        rows[n++] = e;
    }
    return n;
}

/* ------------------------------------------------------------ battery */

void battery_write(const battery_t *b, buf_t *out) {
    const char *g = "battery";
    sensors_write_row(out, g, "Charge", "%", b->has_pct, b->pct, true, 100);
    if (b->state && b->state[0]) sensors_write_text(out, g, "State", b->state);
    sensors_write_row(out, g, "Health", "%", b->has_health, b->health, true, 100);
    sensors_write_row(out, g, "Cycles", "cycles", b->has_cycles, b->cycles, b->has_design_cycles, b->design_cycles);
    sensors_write_row(out, g, "Full charge", "mAh", b->has_full_mah, b->full_mah, b->has_design_mah, b->design_mah);
    sensors_write_row(out, g, "Full charge", "Wh", b->has_full_wh, b->full_wh, b->has_design_wh, b->design_wh);
    sensors_write_row(out, g, "Power", "W", b->has_watts, b->watts, false, 0);
    sensors_write_row(out, g, "Voltage", "V", b->has_volts, b->volts, false, 0);
    sensors_write_row(out, g, "Current", "A", b->has_amps, b->amps, false, 0);
    sensors_write_row(out, g, "Temperature", "C", b->has_temp, b->temp, false, 0);
    sensors_write_row(out, g, b->has_watts && b->watts > 0 ? "Time to full" : "Time left", "min", b->has_minutes,
                      b->minutes, false, 0);
    sensors_write_row(out, g, "Adapter", "W", b->has_adapter_w, b->adapter_w, false, 0);
}

void sensors_parse_uevent(const char *text, size_t len, battery_t *b) {
    memset(b, 0, sizeof *b);
    b->state = "";
    str_t st = {"", 0};
    bool h_en = false, h_ch = false, h_cur = false, h_pw = false;
    double en_now = 0, ch_now = 0, cur = 0, pw = 0;
    lines_t it = lines_init(text, len);
    str_t line;
    static const char pre[] = "POWER_SUPPLY_";
    while (lines_next(&it, &line)) {
        const char *eq = memchr(line.p, '=', line.n);
        if (!eq) continue;
        if (line.n < sizeof pre - 1 || memcmp(line.p, pre, sizeof pre - 1) != 0) continue;
        if ((size_t)(eq - line.p) < sizeof pre - 1) continue;
        str_t k = {line.p + sizeof pre - 1, (size_t)(eq - line.p) - (sizeof pre - 1)};
        str_t v = {eq + 1, (size_t)(line.p + line.n - eq - 1)};
        double x = 0;
        bool hx = parse_f64(v.p, v.n, &x);
#define SETV(has, dst, expr)                                                                                           \
    do {                                                                                                               \
        has = hx;                                                                                                      \
        if (hx) dst = (expr);                                                                                          \
    } while (0)
        if (str_eqc(k, "STATUS")) st = v;
        else if (str_eqc(k, "CAPACITY")) SETV(b->has_pct, b->pct, x);
        else if (str_eqc(k, "CYCLE_COUNT")) SETV(b->has_cycles, b->cycles, x);
        else if (str_eqc(k, "ENERGY_FULL")) SETV(b->has_full_wh, b->full_wh, x / 1e6);
        else if (str_eqc(k, "ENERGY_FULL_DESIGN")) SETV(b->has_design_wh, b->design_wh, x / 1e6);
        else if (str_eqc(k, "ENERGY_NOW")) SETV(h_en, en_now, x / 1e6);
        else if (str_eqc(k, "CHARGE_FULL")) SETV(b->has_full_mah, b->full_mah, x / 1e3);
        else if (str_eqc(k, "CHARGE_FULL_DESIGN")) SETV(b->has_design_mah, b->design_mah, x / 1e3);
        else if (str_eqc(k, "CHARGE_NOW")) SETV(h_ch, ch_now, x / 1e3);
        else if (str_eqc(k, "POWER_NOW")) SETV(h_pw, pw, x / 1e6);
        else if (str_eqc(k, "CURRENT_NOW")) SETV(h_cur, cur, x / 1e6);
        else if (str_eqc(k, "VOLTAGE_NOW")) SETV(b->has_volts, b->volts, x / 1e6);
        else if (str_eqc(k, "TEMP")) SETV(b->has_temp, b->temp, x / 10);
#undef SETV
    }
    b->state = str_eqc(st, "Charging") ? "charging"
               : str_eqc(st, "Discharging") ? "discharging"
               : str_eqc(st, "Full") ? "full"
               : str_eqc(st, "Not charging") ? "not charging"
                                              : "";
    double sign = !strcmp(b->state, "discharging") ? -1 : 1;
    if (!h_pw && h_cur && b->has_volts) {
        h_pw = true;
        pw = cur * b->volts;
    }
    if (h_pw) {
        b->has_watts = true;
        b->watts = sign * fabs(pw);
    }
    if (h_cur) {
        b->has_amps = true;
        b->amps = sign * fabs(cur);
    }
    if (b->has_full_wh && b->has_design_wh && b->design_wh > 0) {
        b->has_health = true;
        b->health = 100 * b->full_wh / b->design_wh;
    } else if (b->has_full_mah && b->has_design_mah && b->design_mah > 0) {
        b->has_health = true;
        b->health = 100 * b->full_mah / b->design_mah;
    }
    if (b->has_watts && fabs(b->watts) > 0.05) {
        double w = b->watts;
        if (h_en) {
            double full = b->has_full_wh ? b->full_wh : en_now;
            b->has_minutes = true;
            b->minutes = 60 * (w < 0 ? en_now : fmax(full - en_now, 0)) / fabs(w);
        } else if (h_ch && b->has_amps && fabs(b->amps) > 0.001) {
            double a = b->amps, full = b->has_full_mah ? b->full_mah : ch_now;
            b->has_minutes = true;
            b->minutes = 60 * (a < 0 ? ch_now : fmax(full - ch_now, 0)) / 1000 / fabs(a);
        }
    }
    if (!b->state[0] && !b->has_pct) {
        memset(b, 0, sizeof *b);
        b->state = "";
    }
}

/* ------------------------------------------------------------ hwmon */

const char *sensors_chip_group(const char *n) {
#define EQ(x) (!strcmp(n, x))
#define SW(x) starts_with(n, x)
    if (EQ("k10temp") || EQ("zenpower") || EQ("coretemp") || EQ("cpu_thermal") || SW("x86_pkg")) return "cpu";
    if (EQ("amdgpu") || EQ("radeon") || EQ("nouveau") || EQ("i915") || EQ("xe")) return "gpu";
    if (EQ("nvme") || EQ("drivetemp")) return "drives";
    if (EQ("spd5118") || EQ("jc42")) return "memory";
    if (SW("BAT") || EQ("battery")) return "battery";
    if (SW("nct") || SW("it8") || SW("w83") || SW("f71") || SW("asus") || EQ("gigabyte_wmi") || EQ("dell_smm") ||
        EQ("thinkpad") || SW("applesmc"))
        return "board";
    return "other";
#undef EQ
#undef SW
}

static const char *const kind_prefix[5] = {"temp", "fan", "in", "curr", "power"};
static const char *const kind_unit[5] = {"C", "rpm", "V", "A", "W"};
static const double kind_div[5] = {1000, 1, 1000, 1000, 1e6};

bool sensors_hwmon_file(const char *name, skind_t *kind, uint32_t *num) {
    const char *us = strchr(name, '_');
    if (!us) return false;
    const char *suffix = us + 1;
    bool input = !strcmp(suffix, "input");
    if (!input && strcmp(suffix, "average") != 0) return false;
    for (int k = 0; k < 5; k++) {
        size_t pl = strlen(kind_prefix[k]);
        if (strncmp(name, kind_prefix[k], pl) != 0) continue;
        if ((size_t)(us - name) < pl) continue;
        size_t dl = (size_t)(us - name) - pl;
        if (dl == 0) continue;
        uint64_t v;
        if (!parse_u64(name + pl, dl, &v) || name[pl] == '+' || v > UINT32_MAX) continue;
        if (!input && k != SK_POWER) return false;
        *kind = (skind_t)k;
        *num = (uint32_t)v;
        return true;
    }
    return false;
}

bool sensors_plausible(skind_t k, double v) {
    switch (k) {
    case SK_TEMP: return v > -40 && v < 200 && v != 0;
    case SK_FAN: return v >= 0 && v < 30000;
    case SK_IN: return v > -100 && v < 1000;
    case SK_CURR: return v > -1000 && v < 1000;
    default: return v >= 0 && v < 5000;
    }
}

void hwmon_init(hwmon_t *h) {
    memset(h, 0, sizeof *h);
    snprintf(h->root, sizeof h->root, "/sys/class/hwmon");
}

static void close_all(hwmon_t *h) {
    for (size_t i = 0; i < h->n; i++) close(h->items[i].fd);
    h->n = 0;
}

void hwmon_free(hwmon_t *h) {
    close_all(h);
    free(h->items);
    h->items = NULL;
    h->cap = 0;
}

static int hw_name_cmp(const void *a, const void *b) {
    const char *x = a, *y = b;
    size_t lx = strlen(x), ly = strlen(y);
    if (lx != ly) return lx < ly ? -1 : 1;
    return strcmp(x, y);
}

static int file_cmp(const void *a, const void *b) {
    const char *x = a, *y = b;
    skind_t ka, kb;
    uint32_t na, nb;
    sensors_hwmon_file(x, &ka, &na);
    sensors_hwmon_file(y, &kb, &nb);
    if (ka != kb) return ka < kb ? -1 : 1;
    if (na != nb) return na < nb ? -1 : 1;
    bool ia = ends_with(x, "_input"), ib = ends_with(y, "_input");
    if (ia && !ib) return -1;
    if (ib && !ia) return 1;
    return 0;
}

/* sys.readSmall: whole file (up to cap-1 bytes), trimmed */
static const char *read_trim(const char *path, char *buf, size_t cap) { return read_small(path, buf, cap); }

static void scan_chip(hwmon_t *h, const char *hw) {
    char pb[512], vb[65];
    if ((size_t)snprintf(pb, sizeof pb, "%s/%s/name", h->root, hw) >= sizeof pb) return;
    const char *chip_raw = read_trim(pb, vb, sizeof vb);
    if (!chip_raw) return;
    char chip[65];
    snprintf(chip, sizeof chip, "%s", chip_raw);
    const char *group = sensors_chip_group(chip);
    if (!strcmp(chip, "nvme")) {
#ifndef _WIN32
        char lb[257];
        ssize_t n = (size_t)snprintf(pb, sizeof pb, "%s/%s/device", h->root, hw) >= sizeof pb ? -1 : readlink(pb, lb, 256);
        if (n > 0) {
            lb[n] = 0;
            const char *slash = strrchr(lb, '/');
            const char *base = slash ? slash + 1 : lb;
            if (starts_with(base, "nvme")) snprintf(chip, sizeof chip, "%.64s", base);
        }
#endif
    } else if (!strcmp(chip, "drivetemp")) {
        DIR *d = (size_t)snprintf(pb, sizeof pb, "%s/%s/device/block", h->root, hw) >= sizeof pb ? NULL : opendir(pb);
        if (d) {
            struct dirent *de;
            while ((de = readdir(d)))
                if (strcmp(de->d_name, ".") && strcmp(de->d_name, "..")) {
                    snprintf(chip, sizeof chip, "%.64s", de->d_name);
                    break;
                }
            closedir(d);
        }
    }
    char dir[512];
    if ((size_t)snprintf(dir, sizeof dir, "%s/%s", h->root, hw) >= sizeof dir) return;
    char files[128][24];
    size_t nf = 0;
    DIR *d = opendir(dir);
    if (d) {
        struct dirent *de;
        while ((de = readdir(d))) {
            skind_t k;
            uint32_t num;
            size_t l = strlen(de->d_name);
            if (nf == 128 || l >= 24 || !sensors_hwmon_file(de->d_name, &k, &num)) continue;
            memcpy(files[nf], de->d_name, l + 1);
            nf++;
        }
        closedir(d);
    }
    qsort(files, nf, sizeof files[0], file_cmp);
    for (size_t fi = 0; fi < nf; fi++) {
        const char *f = files[fi];
        skind_t kind;
        uint32_t num;
        sensors_hwmon_file(f, &kind, &num);
        if (kind == SK_POWER && ends_with(f, "_average") && fi > 0) {
            skind_t pk;
            uint32_t pn;
            if (sensors_hwmon_file(files[fi - 1], &pk, &pn) && pk == SK_POWER && pn == num) continue;
        }
        char fp[600];
        if ((size_t)snprintf(fp, sizeof fp, "%s/%s", dir, f) >= sizeof fp) continue;
        int fd = open(fp, O_RDONLY | O_CLOEXEC);
        if (fd < 0) continue;
        sitem_t it;
        memset(&it, 0, sizeof it);
        it.fd = fd;
        it.kind = kind;
        bool gpu = !strcmp(group, "gpu");
        if (kind == SK_FAN && !gpu) it.group = "fans";
        else if (kind == SK_IN) it.group = gpu ? group : "voltage";
        else if (kind == SK_CURR) it.group = gpu ? group : "current";
        else it.group = group;
        it.board = !strcmp(group, "board") && kind == SK_TEMP;
        it.slow = !strcmp(group, "drives");
        it.stored = it.board || (kind == SK_FAN && !strcmp(it.group, "fans"));
        const char *pre = kind_prefix[kind];
        char lb2[65], tb[200];
        snprintf(fp, sizeof fp, "%s/%s%u_label", dir, pre, num);
        const char *lab = read_trim(fp, lb2, sizeof lb2);
        if (lab) {
            if (lab[0]) snprintf(tb, sizeof tb, "%s %s", chip, lab);
            else snprintf(tb, sizeof tb, "%s", chip);
        } else {
            snprintf(tb, sizeof tb, "%s %s%u", chip, pre, num);
        }
        if (strlen(tb) > 64) snprintf(tb, sizeof tb, "%s", chip); /* Zig: bufPrint into 64 bytes, else the chip */
        size_t vl = utf8_prefix(tb, strlen(tb), 64);
        memcpy(it.label, tb, vl);
        it.label[vl] = 0;
        static const char *const max_names[5] = {"crit", "max", "max", "max", "cap"};
        char mb[33];
        snprintf(fp, sizeof fp, "%s/%s%u_%s", dir, pre, num, max_names[kind]);
        const char *ms = read_trim(fp, mb, sizeof mb);
        double m;
        if (ms && parse_f64(ms, strlen(ms), &m) && m > 0) {
            it.has_max = true;
            it.max = m / kind_div[kind];
        }
        if (h->n == h->cap) {
            h->cap = h->cap ? h->cap * 2 : 32;
            h->items = xrealloc(h->items, h->cap * sizeof *h->items);
        }
        h->items[h->n++] = it;
    }
}

void hwmon_scan(hwmon_t *h) {
    close_all(h);
    DIR *d = opendir(h->root);
    if (!d) return;
    char names[64][16];
    size_t nn = 0;
    struct dirent *de;
    while ((de = readdir(d))) {
        if (!strcmp(de->d_name, ".") || !strcmp(de->d_name, "..")) continue;
        if (nn == 64) break;
        snprintf(names[nn], sizeof names[nn], "%.15s", de->d_name);
        nn++;
    }
    closedir(d);
    qsort(names, nn, sizeof names[0], hw_name_cmp);
    for (size_t i = 0; i < nn; i++) scan_chip(h, names[i]);
}

static void read_item(sitem_t *it) {
    char b[32];
    /* a sysfs attribute is one show(): a single read gets all of it */
    ssize_t r;
#ifdef _WIN32
    lseek(it->fd, 0, SEEK_SET);
    while ((r = read(it->fd, b, sizeof b)) < 0 && errno == EINTR) {}
#else
    while ((r = pread(it->fd, b, sizeof b, 0)) < 0 && errno == EINTR) {}
#endif
    if (r < 0) {
        it->has_value = false;
        return;
    }
    size_t n = (size_t)r;
    size_t s = 0;
    while (s < n && (b[s] == ' ' || b[s] == '\n')) s++;
    while (n > s && (b[n - 1] == ' ' || b[n - 1] == '\n')) n--;
    double x;
    if (!parse_f64(b + s, n - s, &x)) {
        it->has_value = false;
        return;
    }
    double v = x / kind_div[it->kind];
    it->has_value = sensors_plausible(it->kind, v);
    it->value = it->has_value ? v : 0;
}

void hwmon_refresh_all(hwmon_t *h, uint64_t now_ns) {
    if (h->scan_ns == 0) {
        hwmon_scan(h);
        h->scan_ns = now_ns;
    }
    if (h->read_ns != 0 && now_ns - h->read_ns < 2000000000ULL) return;
    h->read_ns = now_ns;
    bool slow = h->slow_ns == 0 || now_ns - h->slow_ns >= 10000000000ULL;
    if (slow) h->slow_ns = now_ns;
    for (size_t i = 0; i < h->n; i++) {
        sitem_t *it = &h->items[i];
        if (it->slow && !slow && it->has_value) continue;
        read_item(it);
    }
}

void hwmon_refresh_stored(hwmon_t *h) {
    for (size_t i = 0; i < h->n; i++)
        if (h->items[i].stored) read_item(&h->items[i]);
}

void hwmon_write(const hwmon_t *h, buf_t *out) {
    for (size_t i = 0; i < h->n; i++) {
        const sitem_t *it = &h->items[i];
        sensors_write_row(out, it->group, it->label, kind_unit[it->kind], it->has_value, it->value, it->has_max,
                          it->max);
    }
}

bool hwmon_board_max(const hwmon_t *h, double *out) {
    bool has = false;
    for (size_t i = 0; i < h->n; i++) {
        const sitem_t *it = &h->items[i];
        if (!it->board || !it->has_value) continue;
        if (!has || it->value > *out) *out = it->value;
        has = true;
    }
    return has;
}

bool sensors_linux_battery(battery_t *b) {
#ifdef _WIN32
    (void)b;
    return false;
#else
    DIR *d = opendir("/sys/class/power_supply");
    if (!d) return false;
    struct dirent *de;
    bool found = false;
    while (!found && (de = readdir(d))) {
        if (!strcmp(de->d_name, ".") || !strcmp(de->d_name, "..")) continue;
        char pb[512], tb[33];
        snprintf(pb, sizeof pb, "/sys/class/power_supply/%s/type", de->d_name);
        const char *ty = read_small(pb, tb, sizeof tb);
        if (!ty || strcmp(ty, "Battery") != 0) continue;
        snprintf(pb, sizeof pb, "/sys/class/power_supply/%s/uevent", de->d_name);
        int fd = open(pb, O_RDONLY | O_CLOEXEC);
        if (fd < 0) continue;
        char buf[2048];
        size_t n = 0;
        bool ok = true;
        while (n < sizeof buf) {
            ssize_t r = pread(fd, buf + n, sizeof buf - n, (off_t)n);
            if (r < 0) {
                if (errno == EINTR) continue;
                ok = false;
                break;
            }
            if (r == 0) break;
            n += (size_t)r;
        }
        close(fd);
        if (!ok) continue;
        sensors_parse_uevent(buf, n, b);
        if (b->has_pct || b->state[0]) found = true;
    }
    closedir(d);
    return found;
#endif
}

/* ------------------------------------------------------------ SMC keys */

bool sensors_smc_group(const char *key, size_t n, const char **group, const char **what) {
    if (n != 4) return false;
    char k1 = key[1];
    switch (key[0]) {
    case 'T':
        if (key[2] == '0' && key[3] == 'P' && k1 == 's') {
            *group = "other";
            *what = "Palm rest";
            return true;
        }
        switch (k1) {
        case 'p': *group = "cpu", *what = "P-core"; break;
        case 'e': *group = "cpu", *what = "E-core"; break;
        case 'C': *group = "cpu", *what = "CPU"; break;
        case 'g':
        case 'G': *group = "gpu", *what = "GPU"; break;
        case 'm': *group = "memory", *what = "Memory"; break;
        case 's':
        case 'S': *group = "soc", *what = "SoC"; break;
        case 'B': *group = "battery", *what = "Battery"; break;
        case 'H': *group = "drives", *what = "SSD"; break;
        case 'a': *group = "other", *what = "Airflow"; break;
        case 'W': *group = "other", *what = "Wi-Fi"; break;
        default: *group = "other", *what = ""; break;
        }
        return true;
    case 'P': {
        static const char *const names[5][2] = {
            {"PSTR", "System total"}, {"PDTR", "DC in"}, {"PPBR", "Battery"}, {"PDBR", "Display"}, {"PBwo", "Display"}};
        *group = "power";
        *what = "";
        for (int i = 0; i < 5; i++)
            if (!memcmp(names[i][0], key, 4)) *what = names[i][1];
        return true;
    }
    case 'V':
        *group = "voltage";
        *what = !memcmp(key, "VD0R", 4) ? "DC in" : "";
        return true;
    case 'I':
        *group = "current";
        *what = !memcmp(key, "ID0R", 4) ? "DC in" : "";
        return true;
    default: return false;
    }
}
