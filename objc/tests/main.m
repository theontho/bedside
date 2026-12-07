#import "test.h"

#include <stdlib.h>
#include <unistd.h>

int VTTestFailures;

typedef struct {
    const char *name;
    VTTestFn fn;
} test_t;

static test_t tests[512];
static int ntests;

void VTTestRegister(const char *name, VTTestFn fn) {
    if (ntests < 512) tests[ntests++] = (test_t){name, fn};
}

NSString *VTTestTmpdir(const char *tag) {
    NSString *p = [NSString stringWithFormat:@"%@/vitals-objc-test-%s-%d", VTEnv("TMPDIR", @"/tmp"), tag, (int)getpid()];
    VTTestRmtree(p);
    VTMkdirP(p);
    return p;
}

void VTTestRmtree(NSString *path) {
    if (!path.length || [path isEqualToString:@"/"]) return;
    [[NSFileManager defaultManager] removeItemAtPath:path error:NULL];
}

int main(int argc, char **argv) {
    int ran = 0;
    for (int i = 0; i < ntests; i++) {
        if (argc > 1 && !strstr(tests[i].name, argv[1])) continue;
        int before = VTTestFailures;
        @autoreleasepool {
            tests[i].fn();
        }
        ran++;
        fprintf(stderr, "%s %s\n", VTTestFailures == before ? "ok  " : "FAIL", tests[i].name);
    }
    fprintf(stderr, "%d tests, %d failed checks\n", ran, VTTestFailures);
    return VTTestFailures ? 1 : 0;
}
