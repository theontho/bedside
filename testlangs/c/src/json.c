#include "json.h"

#include <stdlib.h>
#include <string.h>

typedef struct {
    const char *p, *end;
    int depth;
} jp_t;

static void ws(jp_t *j) {
    while (j->p < j->end && (*j->p == ' ' || *j->p == '\t' || *j->p == '\n' || *j->p == '\r')) j->p++;
}

static int parse_value(jp_t *j, jval_t *v);

static int hexval(char c) {
    if (c >= '0' && c <= '9') return c - '0';
    if (c >= 'a' && c <= 'f') return c - 'a' + 10;
    if (c >= 'A' && c <= 'F') return c - 'A' + 10;
    return -1;
}

static void put_utf8(buf_t *b, uint32_t cp) {
    if (cp < 0x80) buf_byte(b, (uint8_t)cp);
    else if (cp < 0x800) {
        buf_byte(b, (uint8_t)(0xC0 | (cp >> 6)));
        buf_byte(b, (uint8_t)(0x80 | (cp & 0x3F)));
    } else if (cp < 0x10000) {
        buf_byte(b, (uint8_t)(0xE0 | (cp >> 12)));
        buf_byte(b, (uint8_t)(0x80 | ((cp >> 6) & 0x3F)));
        buf_byte(b, (uint8_t)(0x80 | (cp & 0x3F)));
    } else {
        buf_byte(b, (uint8_t)(0xF0 | (cp >> 18)));
        buf_byte(b, (uint8_t)(0x80 | ((cp >> 12) & 0x3F)));
        buf_byte(b, (uint8_t)(0x80 | ((cp >> 6) & 0x3F)));
        buf_byte(b, (uint8_t)(0x80 | (cp & 0x3F)));
    }
}

static int parse_string(jp_t *j, char **out) {
    if (j->p >= j->end || *j->p != '"') return -1;
    j->p++;
    buf_t b = {0};
    while (j->p < j->end && *j->p != '"') {
        char c = *j->p++;
        if (c != '\\') {
            buf_byte(&b, (uint8_t)c);
            continue;
        }
        if (j->p >= j->end) goto bad;
        c = *j->p++;
        switch (c) {
        case '"': buf_byte(&b, '"'); break;
        case '\\': buf_byte(&b, '\\'); break;
        case '/': buf_byte(&b, '/'); break;
        case 'b': buf_byte(&b, '\b'); break;
        case 'f': buf_byte(&b, '\f'); break;
        case 'n': buf_byte(&b, '\n'); break;
        case 'r': buf_byte(&b, '\r'); break;
        case 't': buf_byte(&b, '\t'); break;
        case 'u': {
            if (j->end - j->p < 4) goto bad;
            uint32_t cp = 0;
            for (int i = 0; i < 4; i++) {
                int h = hexval(j->p[i]);
                if (h < 0) goto bad;
                cp = cp * 16 + (uint32_t)h;
            }
            j->p += 4;
            if (cp >= 0xD800 && cp < 0xDC00 && j->end - j->p >= 6 && j->p[0] == '\\' && j->p[1] == 'u') {
                uint32_t lo = 0;
                bool ok = true;
                for (int i = 0; i < 4; i++) {
                    int h = hexval(j->p[2 + i]);
                    if (h < 0) ok = false;
                    else lo = lo * 16 + (uint32_t)h;
                }
                if (ok && lo >= 0xDC00 && lo < 0xE000) {
                    cp = 0x10000 + ((cp - 0xD800) << 10) + (lo - 0xDC00);
                    j->p += 6;
                }
            }
            put_utf8(&b, cp);
            break;
        }
        default: goto bad;
        }
    }
    if (j->p >= j->end) goto bad;
    j->p++;
    buf_byte(&b, 0);
    *out = (char *)b.p;
    return 0;
bad:
    buf_free(&b);
    return -1;
}

static int parse_value(jp_t *j, jval_t *v) {
    memset(v, 0, sizeof *v);
    ws(j);
    if (j->p >= j->end) return -1;
    char c = *j->p;
    if (c == '"') {
        v->type = J_STR;
        return parse_string(j, &v->str);
    }
    if (c == '{' || c == '[') {
        if (++j->depth > 64) return -1;
        bool obj = c == '{';
        v->type = obj ? J_OBJ : J_ARR;
        j->p++;
        size_t cap = 0;
        ws(j);
        if (j->p < j->end && *j->p == (obj ? '}' : ']')) {
            j->p++;
            j->depth--;
            return 0;
        }
        for (;;) {
            if (v->n == cap) {
                cap = cap ? cap * 2 : 8;
                v->items = xrealloc(v->items, cap * sizeof *v->items);
                if (obj) v->keys = xrealloc(v->keys, cap * sizeof *v->keys);
            }
            if (obj) {
                ws(j);
                if (parse_string(j, &v->keys[v->n])) return -1;
                ws(j);
                if (j->p >= j->end || *j->p != ':') {
                    free(v->keys[v->n]);
                    return -1;
                }
                j->p++;
            }
            int rc = parse_value(j, &v->items[v->n]);
            v->n++;
            if (rc) return -1;
            ws(j);
            if (j->p >= j->end) return -1;
            if (*j->p == ',') {
                j->p++;
                continue;
            }
            if (*j->p == (obj ? '}' : ']')) {
                j->p++;
                j->depth--;
                return 0;
            }
            return -1;
        }
    }
    if (j->end - j->p >= 4 && !memcmp(j->p, "null", 4)) {
        j->p += 4;
        v->type = J_NULL;
        return 0;
    }
    if (j->end - j->p >= 4 && !memcmp(j->p, "true", 4)) {
        j->p += 4;
        v->type = J_BOOL;
        v->b = true;
        return 0;
    }
    if (j->end - j->p >= 5 && !memcmp(j->p, "false", 5)) {
        j->p += 5;
        v->type = J_BOOL;
        return 0;
    }
    /* number */
    char tmp[64];
    size_t n = 0;
    while (j->p + n < j->end && n < sizeof tmp - 1 && strchr("+-0123456789.eE", j->p[n])) n++;
    if (n == 0) return -1;
    memcpy(tmp, j->p, n);
    tmp[n] = 0;
    char *e;
    v->num = strtod(tmp, &e);
    if (e != tmp + n) return -1;
    v->type = J_NUM;
    j->p += n;
    return 0;
}

int json_parse(const char *text, size_t len, jval_t *out) {
    jp_t j = {text, text + len, 0};
    if (parse_value(&j, out)) {
        json_free(out);
        return -1;
    }
    ws(&j);
    if (j.p != j.end) {
        json_free(out);
        return -1;
    }
    return 0;
}

void json_free(jval_t *v) {
    if (v->type == J_STR) free(v->str);
    if (v->type == J_ARR || v->type == J_OBJ) {
        for (size_t i = 0; i < v->n; i++) {
            json_free(&v->items[i]);
            if (v->keys) free(v->keys[i]);
        }
        free(v->items);
        free(v->keys);
    }
    memset(v, 0, sizeof *v);
}

const jval_t *json_get(const jval_t *obj, const char *key) {
    if (!obj || obj->type != J_OBJ) return NULL;
    /* the last duplicate wins, like std.json's hash map */
    const jval_t *found = NULL;
    for (size_t i = 0; i < obj->n; i++)
        if (!strcmp(obj->keys[i], key)) found = &obj->items[i];
    return found;
}

const char *json_str(const jval_t *v) { return v && v->type == J_STR ? v->str : ""; }
double json_num(const jval_t *v) { return v && v->type == J_NUM ? v->num : 0; }

void json_escape(buf_t *b, const char *s, size_t n) {
    buf_byte(b, '"');
    for (size_t i = 0; i < n; i++) {
        uint8_t c = (uint8_t)s[i];
        switch (c) {
        case '"': buf_cstr(b, "\\\""); break;
        case '\\': buf_cstr(b, "\\\\"); break;
        case '\n': buf_cstr(b, "\\n"); break;
        case '\r': buf_cstr(b, "\\r"); break;
        case '\t': buf_cstr(b, "\\t"); break;
        default:
            if (c < 32) buf_printf(b, "\\u%04x", c);
            else buf_byte(b, c);
        }
    }
    buf_byte(b, '"');
}
