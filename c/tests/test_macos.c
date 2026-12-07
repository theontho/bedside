/* macOS collector: sensor classification and a live two-sample smoke test. */
#ifdef __APPLE__
#include "collect.h"
#include "test.h"

int mac_classify_temp(const char *name);

TEST(mac_classify_temp) {
    CHECK_EQ(mac_classify_temp("PMU tdie3"), 0);
    CHECK_EQ(mac_classify_temp("PMU TP2g"), 1);
    CHECK_EQ(mac_classify_temp("PMU TP2s"), 4);
    CHECK_EQ(mac_classify_temp("pACC MTR Temp Sensor4"), 0);
    CHECK_EQ(mac_classify_temp("GPU MTR Temp Sensor1"), 1);
    CHECK_EQ(mac_classify_temp("NAND CH0 temp"), 2);
    CHECK_EQ(mac_classify_temp("gas gauge battery"), 3);
    CHECK_EQ(mac_classify_temp(""), 4);
}

TEST(mac_collector_smoke) {
    registry_t reg = {0};
    collector_t *c = collector_new(&reg);
    CHECK(reg.n >= 43);
    CHECK_STR(reg.list[0].name, "cpu");
    sample_t s = {0};
    for (int i = 0; i < 2; i++) {
        sample_reset(&s, reg.n, now_s());
        CHECK_EQ(collector_sample(c, &s), 0);
        sleep_ms(50);
    }
    CHECK(sample_get(&s, 0) != MISSING);
    CHECK(sample_get(&s, 9) > 0); /* mem.total */
    buf_t info = {0};
    collector_info(c, &info);
    CHECK(info.len > 0 && !memcmp(info.p, "os=macos\n", 9));
    buf_free(&info);
    sample_free(&s);
    collector_free(c);
    reg_free(&reg);
}
#endif
