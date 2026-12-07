// macOS collector helpers (sensor classification, route-message parser,
// rounding, agent names, IOReport units), a live smoke test, and the smart
// plug's JSON parser and HTTP poller (both platforms). No root needed.
#import "test.h"

#import "VTCollect.h"
#import "VTPlug.h"
#if VT_MACOS
#import "mac/VTCollectMac.h"
#endif

#include <arpa/inet.h>
#include <netinet/in.h>
#include <pthread.h>
#include <string.h>
#include <sys/socket.h>
#include <unistd.h>

#if VT_MACOS
#include <net/route.h>

TEST(mac_classify_temp) {
    CHECK_EQ(VTMacClassifyTemp(@"PMU tdie3"), VTMacTempCPU);
    CHECK_EQ(VTMacClassifyTemp(@"PMU TP2g"), VTMacTempGPU);
    CHECK_EQ(VTMacClassifyTemp(@"PMU TP2s"), VTMacTempNone);
    CHECK_EQ(VTMacClassifyTemp(@"PMU TP"), VTMacTempNone); // needs more than "PMU TP"
    CHECK_EQ(VTMacClassifyTemp(@"pACC MTR Temp Sensor4"), VTMacTempCPU);
    CHECK_EQ(VTMacClassifyTemp(@"eACC MTR Temp Sensor0"), VTMacTempCPU);
    CHECK_EQ(VTMacClassifyTemp(@"GPU MTR Temp Sensor1"), VTMacTempGPU);
    CHECK_EQ(VTMacClassifyTemp(@"NAND CH0 temp"), VTMacTempSSD);
    CHECK_EQ(VTMacClassifyTemp(@"gas gauge battery"), VTMacTempBattery);
    CHECK_EQ(VTMacClassifyTemp(@""), VTMacTempNone);
}

TEST(mac_agent_kind) {
#define AK(s) VTMacAgentKind(s, strlen(s))
    CHECK_EQ(AK("claude"), 0);
    CHECK_EQ(AK("2.1.3"), 0);
    CHECK_EQ(AK("2.1"), -1);
    CHECK_EQ(AK("2.1.3.4"), -1);
    CHECK_EQ(AK("1.2.x"), -1);
    CHECK_EQ(AK("codex"), 1);
    CHECK_EQ(AK("node"), 2);
    CHECK_EQ(AK("node-20"), 2);
    CHECK_EQ(AK("nodejs"), -1);
    CHECK_EQ(AK(""), -1);
    CHECK_EQ(VTMacAgentKind("claudeX", 6), 0); // length-delimited (proc_name)
#undef AK
}

TEST(mac_sig_and_units) {
    CHECK(VTMacSig(0, 2) == 0);
    CHECK(VTMacSig(-5, 2) == 0);
    CHECK(VTMacSig(NAN, 2) == 0);
    CHECK(VTMacSig(7.4, 2) == 7);
    CHECK(VTMacSig(54.4, 2) == 54);
    CHECK(VTMacSig(1234, 2) == 1200);
    CHECK(VTMacSig(4449, 2) == 4400);
    CHECK(VTMacSig(4450, 2) == 4500);
    CHECK(VTMacEnergyJ(1500, @"mJ") == 1.5);
    CHECK(VTMacEnergyJ(2e6, @"uJ") == 2);
    CHECK(VTMacEnergyJ(3e9, @"nJ") == 3);
    CHECK(VTMacEnergyJ(1000, @"??") == 1);
    CHECK(VTMacWantChannel(@"CPU Energy"));
    CHECK(VTMacWantChannel(@"GPU Energy"));
    CHECK(VTMacWantChannel(@"GPUPH"));
    CHECK(VTMacWantChannel(@"ANE0"));
    CHECK(VTMacWantChannel(@"DRAM0"));
    CHECK(VTMacWantChannel(@"GPU0"));
    CHECK(!VTMacWantChannel(@"GPU0 DTL"));
    CHECK(!VTMacWantChannel(@"ECPU0"));
}

static void put_msg(NSMutableData *d, uint16_t len, uint8_t type, uint32_t flags, uint16_t index, uint64_t ib, uint64_t ob) {
    NSMutableData *m = [NSMutableData dataWithLength:len];
    uint8_t *p = m.mutableBytes;
    p[0] = (uint8_t)len;
    p[1] = (uint8_t)(len >> 8);
    p[2] = 5; // version
    p[3] = type;
    if (len >= 14) {
        vt_put_le32(p + 8, flags);
        p[12] = (uint8_t)index;
        p[13] = (uint8_t)(index >> 8);
    }
    if (len >= 32 + 80) {
        vt_put_le32(p + 32 + 64, (uint32_t)ib);
        vt_put_le32(p + 32 + 68, (uint32_t)(ib >> 32));
        vt_put_le32(p + 32 + 72, (uint32_t)ob);
        vt_put_le32(p + 32 + 76, (uint32_t)(ob >> 32));
    }
    [d appendData:m];
}

TEST(mac_route_parser) {
    NSMutableData *d = [NSMutableData data];
    put_msg(d, 160, RTM_IFINFO2, 0x8843, 4, 0x123456789ULL, 42);
    put_msg(d, 40, RTM_NEWMADDR2, 0, 0, 0, 0); // other message types are skipped
    put_msg(d, 60, RTM_IFINFO2, 1, 9, 0, 0);    // too short for if_data64: skipped
    put_msg(d, 112, RTM_IFINFO2, 1, 7, 5, 6);
    size_t pos = 0;
    VTMacRtEntry e;
    CHECK(VTMacRtNext(d.bytes, d.length, &pos, &e));
    CHECK_EQ(e.index, 4);
    CHECK_EQ(e.flags, 0x8843);
    CHECK(e.ibytes == 0x123456789ULL);
    CHECK_EQ(e.obytes, 42);
    CHECK(VTMacRtNext(d.bytes, d.length, &pos, &e));
    CHECK_EQ(e.index, 7);
    CHECK_EQ(e.ibytes, 5);
    CHECK_EQ(e.obytes, 6);
    CHECK(!VTMacRtNext(d.bytes, d.length, &pos, &e));
    CHECK_EQ(pos, d.length);
    // truncated and malformed buffers end the walk without reading past the end
    for (size_t cut = 0; cut < 160; cut += 7) {
        pos = 0;
        CHECK(!VTMacRtNext(d.bytes, cut, &pos, &e));
    }
    uint8_t zero[8] = {0};
    pos = 0;
    CHECK(!VTMacRtNext(zero, sizeof zero, &pos, &e)); // length 0 would loop forever
    pos = 100;
    CHECK(!VTMacRtNext(zero, sizeof zero, &pos, &e)); // position past the end
}

TEST(mac_collector_smoke) {
    @autoreleasepool {
        VTRegistry *reg = [[VTRegistry alloc] init];
        id<VTCollector> c = VTCollectorCreate(reg);
        CHECK(reg.count >= 43);
        CHECK([reg[0].string isEqualToString:@"cpu"]);
        CHECK_EQ([reg find:@"p.display"], 31);
        CHECK_EQ([reg find:@"thermal"], 41);
        CHECK_EQ([reg find:@"c.0"], 42);
        VTSample *s = [[VTSample alloc] init];
        for (int i = 0; i < 2; i++) {
            [s resetCount:reg.count time:VTNowS()];
            CHECK_EQ([c sample:s], 0);
            VTSleepMs(50);
        }
        CHECK([s get:0] != VT_MISSING);
        CHECK([s get:(uint32_t)[reg find:@"mem.total"]] > 0);
        NSMutableString *info = [NSMutableString string];
        [c appendInfo:info];
        CHECK([info hasPrefix:@"os=macos\n"]);
        CHECK([info containsString:@"\ncores="]);
        CHECK([c respondsToSelector:@selector(profile:samples:)]);
        VTMacCollector *mc = (VTMacCollector *)c;
        CHECK_EQ(VTMacCollector.profileNames.count, 10);
        CHECK_EQ(mc.profileNs.count, 10);
    }
}
#endif

// ------------------------------------------------------------ plug (both platforms)

static BOOL parse(VTPlugKind k, const char *json, double *w) {
    return VTPlugParsePower(k, [NSData dataWithBytes:json length:strlen(json)], w);
}

TEST(plug_parse_power) {
    double w = -1;
    CHECK(parse(VTPlugShelly, "{\"id\":0,\"source\":\"init\",\"output\":true,\"apower\":12.3,\"voltage\":230.1}", &w));
    CHECK(w == 12.3);
    CHECK(parse(VTPlugShelly1, "{\"power\":101.5,\"overpower\":0.00,\"is_valid\":true}", &w));
    CHECK(w == 101.5);
    CHECK(parse(VTPlugTasmota, "{\"StatusSNS\":{\"Time\":\"x\",\"ENERGY\":{\"Total\":1.2,\"Power\":87,\"Voltage\":231}}}", &w));
    CHECK(w == 87);
    CHECK(parse(VTPlugShelly, "{\"apower\" : 1e2}", &w));
    CHECK(w == 100);
    CHECK(!parse(VTPlugShelly, "{\"power\":5}", &w));      // Gen1 key under the Gen2 kind
    CHECK(!parse(VTPlugShelly, "{\"apower\":-3}", &w));    // negative
    CHECK(!parse(VTPlugShelly, "{\"apower\":200000}", &w)); // implausible
    CHECK(!parse(VTPlugShelly, "{\"apower\":null}", &w));
    CHECK(!parse(VTPlugShelly, "{\"apower\":1.2.3}", &w));
    CHECK(!parse(VTPlugShelly, "{\"apower\":", &w)); // truncated
    CHECK(!parse(VTPlugShelly, "", &w));
    CHECK(!VTPlugParsePower(VTPlugShelly, [NSData data], &w));
}

// A one-request-per-connection HTTP server on 127.0.0.1: Shelly Gen1 replies
// for /meter/0, 404 for anything else.
typedef struct {
    int lfd;
    volatile int stop;
    volatile int requests;
} fake_plug_t;

static void *fake_plug_serve(void *arg) {
    fake_plug_t *fp = arg;
    while (!fp->stop) {
        int fd = accept(fp->lfd, NULL, NULL);
        if (fd < 0) break;
        char req[1024];
        ssize_t n = read(fd, req, sizeof req - 1);
        const char *reply = "HTTP/1.0 404 Not Found\r\n\r\n";
        if (n > 0) {
            req[n] = 0;
            if (strstr(req, "GET /meter/0 ")) reply = "HTTP/1.0 200 OK\r\nContent-Type: application/json\r\n\r\n{\"power\":42.5}";
        }
        fp->requests++;
        (void)!write(fd, reply, strlen(reply));
        close(fd);
    }
    return NULL;
}

TEST(plug_poll_fake_server) {
    @autoreleasepool {
        fake_plug_t fp = {0};
        fp.lfd = socket(AF_INET, SOCK_STREAM, 0);
        struct sockaddr_in a = {0};
        a.sin_family = AF_INET;
        a.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
        socklen_t al = sizeof a;
        CHECK(bind(fp.lfd, (struct sockaddr *)&a, sizeof a) == 0);
        CHECK(listen(fp.lfd, 8) == 0);
        CHECK(getsockname(fp.lfd, (struct sockaddr *)&a, &al) == 0);
        pthread_t th;
        pthread_create(&th, NULL, fake_plug_serve, &fp);

        VTRegistry *reg = [[VTRegistry alloc] init];
        VTPlugConfig *pc = [[VTPlugConfig alloc] init];
        pc.kind = @"shelly1";
        pc.url = [NSString stringWithFormat:@"http://127.0.0.1:%u/ignored", ntohs(a.sin_port)];
        pc.channel = 0;
        pc.interval = 1;
        VTPlug *p = [VTPlug plugWithConfig:pc registry:reg];
        CHECK(p != nil);
        CHECK_EQ([reg find:@"p.wall"], 0);
        VTSample *s = [[VTSample alloc] init];
        int64_t got = VT_MISSING;
        for (int i = 0; i < 40 && got == VT_MISSING; i++) {
            [s resetCount:reg.count time:VTNowS()];
            [p sampleInto:s];
            got = [s get:0];
            if (got == VT_MISSING) VTSleepMs(50);
        }
        CHECK_EQ(got, 425);
        [p stop];

        // bad URLs: no plug
        pc.url = @"https://example.invalid/";
        CHECK([VTPlug plugWithConfig:pc registry:reg] == nil);
        pc.url = @"http:///x";
        CHECK([VTPlug plugWithConfig:pc registry:reg] == nil);
        pc.url = @"";
        CHECK([VTPlug plugWithConfig:pc registry:reg] == nil);

        // wake the accept loop with one last connection, then join it
        fp.stop = 1;
        int wake = socket(AF_INET, SOCK_STREAM, 0);
        CHECK(connect(wake, (struct sockaddr *)&a, sizeof a) == 0);
        close(wake);
        pthread_join(th, NULL);
        close(fp.lfd);
    }
}
