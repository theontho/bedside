// The btop view's process and sensors boxes (port of panels.zig): request
// state (answers from the daemon's `p` / `n` requests, or the local
// collector) and key handling. Requests are sent only while a box is on
// screen and only to daemons that advertise them (`procs=` / `sensors=1`
// info keys), so older daemons never see an unknown request. The boxes are
// drawn in VTBtop.m.
#include <stdlib.h>
#include <string.h>

#import "VTTuiApp.h"

const uint8_t pv_sort_keys[PK_COUNT] = {'c', 'm', 'd', 'n', 'e'};

void pv_init(pview_t *p) {
    memset(p, 0, sizeof *p);
    p->visible = 20;
}

void pv_free(pview_t *p) {
    buf_free(&p->praw);
    buf_free(&p->sraw);
}

// Another host: nothing of the previous one stays.
void pv_reset(pview_t *p) {
    p->nrows = 0;
    p->nents = 0;
    p->have_procs = false;
    p->have_sensors = false;
    p->p_req_ns = 0;
    p->s_req_ns = 0;
    p->scroll = 0;
    memset(&p->hdr, 0, sizeof p->hdr);
}

void pv_on_procs(pview_t *p, const uint8_t *payload, size_t len) {
    buf_clear(&p->praw);
    buf_bytes(&p->praw, payload, len);
    p->nrows = procs_parse((const char *)p->praw.p, p->praw.len, &p->hdr, p->rows, PV_MAX_ROWS);
    p->have_procs = true;
}

void pv_on_sensors(pview_t *p, const uint8_t *payload, size_t len) {
    buf_clear(&p->sraw);
    buf_bytes(&p->sraw, payload, len);
    p->nents = sensors_parse((const char *)p->sraw.p, p->sraw.len, p->ents, PV_MAX_SENSORS);
    p->have_sensors = true;
}

size_t pv_want_rows(const pview_t *p) {
    size_t n = p->scroll + p->visible + 20;
    if (n < 40) n = 40;
    return n < PV_MAX_ROWS ? n : PV_MAX_ROWS;
}

size_t pv_max_scroll(const pview_t *p) {
    size_t readable = p->hdr.procs > p->hdr.unreadable ? p->hdr.procs - p->hdr.unreadable : 0;
    size_t total = readable > p->nrows ? readable : p->nrows;
    if (total > PV_MAX_ROWS) total = PV_MAX_ROWS;
    return total > p->visible ? total - p->visible : 0;
}

bool pv_supports_procs(const VTInfo *info) {
    const char *v = info_get(info, "procs");
    return v && v[0];
}

bool pv_supports_sensors(const VTInfo *info) { return info_get(info, "sensors") != NULL; }

bool pv_has_key(const VTInfo *info, int k) {
    const char *v = info_get(info, "procs");
    if (!v) v = "";
    const char *want = pkey_name(k);
    size_t wl = strlen(want);
    for (const char *p = v;;) {
        const char *c = strchr(p, ',');
        size_t n = c ? (size_t)(c - p) : strlen(p);
        if (n == wl && !memcmp(p, want, n)) return true;
        if (!c) return false;
        p = c + 1;
    }
}

// Ask the daemon for what the visible boxes show: processes every sampling
// interval, at least 2 s and at least the daemon's scan interval (interval=
// in the P header: 4 s on hosts with many processes), sensors every 5 s.
void pv_maybe_request(pview_t *p, VTConnection *cn, const VTInfo *info, uint32_t interval_s) {
    uint64_t now = mono_ns();
    // the first answer after a pause has no rates (window=0): ask again in 1 s
    // (the daemon rescans at most every `interval` s, so asking faster gains
    // nothing)
    uint64_t scan_s = p->hdr.interval >= 1 && p->hdr.interval <= 60 ? (uint64_t)p->hdr.interval : 0;
    uint64_t every_s = interval_s > 2 ? interval_s : 2;
    if (scan_s > every_s) every_s = scan_s;
    uint64_t every = p->have_procs && p->hdr.window == 0 ? 1000000000ULL : every_s * 1000000000ULL;
    if (p->want_procs && pv_supports_procs(info) && (p->p_req_ns == 0 || (now > p->p_req_ns && now - p->p_req_ns >= every))) {
        p->p_req_ns = now;
        uint8_t b[8] = {4, 0, 0, 0, 'p', (uint8_t)p->key, 0, 0};
        size_t n = pv_want_rows(p);
        b[6] = (uint8_t)n;
        b[7] = (uint8_t)(n >> 8);
        [cn send:[NSData dataWithBytes:b length:8]];
    }
    if (p->want_sensors && pv_supports_sensors(info) &&
        (p->s_req_ns == 0 || (now > p->s_req_ns && now - p->s_req_ns >= 5000000000ULL))) {
        p->s_req_ns = now;
        uint8_t b[5] = {1, 0, 0, 0, 'n'};
        [cn send:[NSData dataWithBytes:b length:5]];
    }
}

// A key for the boxes; true when handled. Sort keys the host does not offer
// do nothing (they are not shown either).
bool pv_on_key(pview_t *p, uint8_t k, const VTInfo *info) {
    for (int i = 0; i < PK_COUNT; i++) {
        if (k != pv_sort_keys[i]) continue;
        if (!pv_has_key(info, i)) return false;
        p->key = i;
        p->scroll = 0;
        p->p_req_ns = 0;
        return true;
    }
    return false;
}

void pv_scroll_by(pview_t *p, long n) {
    long max = (long)pv_max_scroll(p);
    long v = (long)p->scroll + n;
    p->scroll = (size_t)(v < 0 ? 0 : v > max ? max : v);
    p->p_req_ns = 0;
}

static str_t trim_start(str_t s) {
    while (s.n > 0 && s.p[0] == ' ') s.p++, s.n--;
    return s;
}

static long index_of(str_t hay, size_t from, str_t needle) {
    if (needle.n == 0 || hay.n < needle.n) return needle.n == 0 && from <= hay.n ? (long)from : -1;
    for (size_t i = from; i + needle.n <= hay.n; i++)
        if (!memcmp(hay.p + i, needle.p, needle.n)) return (long)i;
    return -1;
}

str_t pv_args_tail(str_t name, str_t args) {
    // a path with spaces ("/Applications/Brave Browser.app/…/Brave Browser")
    if (args.n > 0 && args.p[0] == '/' && name.n > 0) {
        long at;
        for (size_t pos = 0; (at = index_of(args, pos, name)) >= 0; pos = (size_t)at + 1) {
            size_t a = (size_t)at, end = a + name.n;
            if (a > 0 && args.p[a - 1] == '/' && (end == args.n || args.p[end] == ' ')) {
                str_t head = {args.p, a};
                str_t app = {".app/", 5};
                if (!memchr(head.p, ' ', head.n) || index_of(head, 0, app) >= 0)
                    return trim_start((str_t){args.p + end, args.n - end});
            }
        }
    }
    const char *sp = memchr(args.p, ' ', args.n);
    size_t a0 = sp ? (size_t)(sp - args.p) : args.n;
    const char *slash = NULL;
    for (size_t i = a0; i > 0; i--)
        if (args.p[i - 1] == '/') {
            slash = args.p + i - 1;
            break;
        }
    if (!slash) return args;
    str_t base = {slash + 1, (size_t)(args.p + a0 - slash - 1)};
    str_t rest = trim_start((str_t){args.p + a0, args.n - a0});
    // macOS truncates p_comm to 16 bytes
    if (str_eq(base, name) || (name.n >= 15 && base.n >= name.n && !memcmp(base.p, name.p, name.n))) return rest;
    return (str_t){base.p, args.n - (size_t)(base.p - args.p)};
}
