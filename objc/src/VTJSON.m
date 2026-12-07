#import "VTJSON.h"

id VTJSONParse(NSData *data) {
    if (!data.length) return nil;
    NSError *err = nil;
    id v = [NSJSONSerialization JSONObjectWithData:data options:NSJSONReadingFragmentsAllowed error:&err];
    return err ? nil : v;
}

NSString *VTJSONStr(id v) { return [v isKindOfClass:[NSString class]] ? v : @""; }

double VTJSONNum(id v) {
    // NSNumber also boxes JSON booleans; Zig's std.json keeps them apart
    if (![v isKindOfClass:[NSNumber class]]) return 0;
    NSNumber *n = v;
    if (strcmp(n.objCType, @encode(BOOL)) == 0 || strcmp(n.objCType, @encode(bool)) == 0) return 0;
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
