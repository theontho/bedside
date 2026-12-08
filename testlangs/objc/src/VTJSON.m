#import "VTJSON.h"

// Deepest nesting accepted. GNUstep's NSJSONSerialization recurses once per
// level, so a daemon's 100 000-deep "J" reply overflowed the stack (SIGSEGV
// in the jobs view on Linux, hostile-daemon json-bomb).
#define VT_JSON_MAX_DEPTH 512

BOOL VTJSONDepthOK(NSData *data) {
    const uint8_t *p = data.bytes;
    size_t n = data.length, depth = 0;
    BOOL in_str = NO;
    for (size_t i = 0; i < n; i++) {
        uint8_t ch = p[i];
        if (in_str) {
            if (ch == '\\') i++;
            else if (ch == '"') in_str = NO;
        } else if (ch == '"') {
            in_str = YES;
        } else if (ch == '[' || ch == '{') {
            if (++depth > VT_JSON_MAX_DEPTH) return NO;
        } else if ((ch == ']' || ch == '}') && depth > 0) {
            depth--;
        }
    }
    return YES;
}

id VTJSONParse(NSData *data) {
    if (!data.length || !VTJSONDepthOK(data)) return nil;
    NSError *err = nil;
    id v = [NSJSONSerialization JSONObjectWithData:data options:NSJSONReadingAllowFragments error:&err];
    return err ? nil : v;
}

NSString *VTJSONStr(id v) { return [v isKindOfClass:[NSString class]] ? v : @""; }

double VTJSONNum(id v) {
    // NSNumber also boxes JSON booleans; Zig's std.json keeps them apart
    if (![v isKindOfClass:[NSNumber class]]) return 0;
    NSNumber *n = v;
    if ([n class] == [@YES class] || [n class] == [@NO class]) return 0;
    return n.doubleValue;
}

void VTJSONEscape(NSMutableData *b, const void *p, size_t n) {
    const uint8_t *s = p;
    [b vt_byte:'"'];
    for (size_t i = 0; i < n; i++) {
        uint8_t c = s[i];
        switch (c) {
        case '"': [b vt_cstr:"\\\""]; break;
        case '\\': [b vt_cstr:"\\\\"]; break;
        case '\n': [b vt_cstr:"\\n"]; break;
        case '\r': [b vt_cstr:"\\r"]; break;
        case '\t': [b vt_cstr:"\\t"]; break;
        default:
            if (c < 32) {
                char t[8];
                snprintf(t, sizeof t, "\\u%04x", c);
                [b vt_cstr:t];
            } else {
                [b vt_byte:c];
            }
        }
    }
    [b vt_byte:'"'];
}
