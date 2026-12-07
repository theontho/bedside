// JSON: parsing goes through NSJSONSerialization; writing is done by hand so
// numbers and escapes match the Zig output byte for byte.
#import "VTCommon.h"

NS_ASSUME_NONNULL_BEGIN

// Parse; nil on malformed input. Objects are NSDictionary, arrays NSArray,
// numbers NSNumber, null NSNull.
id _Nullable VTJSONParse(NSData *data);
// NO when arrays/objects nest deeper than the parser can take (512 levels).
BOOL VTJSONDepthOK(NSData *data);
NSString *VTJSONStr(id _Nullable v);  // @"" unless a string
double VTJSONNum(id _Nullable v);      // 0 unless a number
// Append bytes p[0..n) as a quoted JSON string, escaped as Zig does.
void VTJSONEscape(NSMutableData *b, const void *p, size_t n);

NS_ASSUME_NONNULL_END
