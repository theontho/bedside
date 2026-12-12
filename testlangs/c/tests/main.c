#include <stdlib.h>
#include <sys/stat.h>
#include <unistd.h>

#include "net.h"
#include "test.h"

int test_failures;
static struct {
    const char *name;
    test_fn fn;
} tests[512];
static int ntests;

void test_register(const char *name, test_fn fn) {
    if (ntests < 512) {
        tests[ntests].name = name;
        tests[ntests++].fn = fn;
    }
}

char *test_tmpdir(const char *tag) {
    static int seq;
    char *p = xasprintf("%s/vitals-c-test-%s-%d-%d", tmp_dir(), tag, (int)getpid(), seq++);
    mkdirp(p);
    return p;
}

void test_rmtree(const char *path) {
    strv_t names = {0};
    if (list_dir(path, &names) == 0) {
        for (size_t i = 0; i < names.n; i++) {
            char *p = xasprintf("%s/%s", path, names.v[i]);
            if (unlink(p) != 0) test_rmtree(p);
            free(p);
        }
    }
    strv_free(&names);
    rmdir(path);
}

int main(int argc, char **argv) {
    sock_init();
    int failed = 0, ran = 0;
    for (int i = 0; i < ntests; i++) {
        if (argc > 1 && !strstr(tests[i].name, argv[1])) continue;
        int before = test_failures;
        tests[i].fn();
        ran++;
        if (test_failures != before) {
            failed++;
            fprintf(stderr, "FAIL %s\n", tests[i].name);
        }
    }
    printf("%d tests, %d failed\n", ran, failed);
    return failed ? 1 : 0;
}
