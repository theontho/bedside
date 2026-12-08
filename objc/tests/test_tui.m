// TUI: term, graph, theme, btop plan and drawing, classic layout, fleet,
// jobs view and privacy (ports of the tests in tui/btop/graph/term/btheme/
// fleet/jobsview.zig and the C port's test_tui.c).
#import "VTBtheme.h"
#import "VTBtop.h"
#import "VTFleet.h"
#import "VTGraph.h"
#import "VTJobsView.h"
#import "VTTerm.h"
#import "VTTuiApp.h"
#import "test.h"
#import "VTJSON.h"

#include <fcntl.h>
#include <netinet/in.h>
#include <poll.h>
#include <signal.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <unistd.h>

#ifdef GNUSTEP
// libs-base's NSBundle +initialize (first reached here through the
// NSJSONSerialization parse-error path) keeps a class list from
// objc_getClassList that it never frees: a one-off runtime allocation.
const char *__lsan_default_suppressions(void);
const char *__lsan_default_suppressions(void) { return "leak:class_table_internal_next\n"; }
#endif

static VTScreen *screen(size_t w, size_t h) {
    VTScreen *s = [VTScreen new];
    [s resizeWidth:w height:h];
    return s;
}

// ------------------------------------------------------------ term

TEST(tui_screen_diff_only_writes_changes) {
    VTScreen *s = screen(10, 2);
    scr_text(s, 0, 0, "hello", st_bold(), 10);
    int fd = open("/dev/null", O_WRONLY);
    size_t first = [s flushTo:fd];
    CHECK(first > 20);
    [s clear];
    scr_text(s, 0, 0, "hello", st_bold(), 10);
    CHECK_EQ([s flushTo:fd], 0);
    scr_put(s, 9, 1, 0x2588, st_fgc(C_RED));
    size_t third = [s flushTo:fd];
    CHECK(third > 0 && third < 30);
    close(fd);
}

TEST(tui_256_colour_mapping_and_sgr) {
    CHECK_EQ(vt_to256(0, 0, 0), 16);
    CHECK_EQ(vt_to256(255, 255, 255), 231);
    CHECK_EQ(vt_to256(255, 0, 0), 196);
    CHECK_EQ(vt_to256(0, 255, 0), 46);
    CHECK_EQ(vt_to256(128, 128, 128), 244);
    char buf[64];
    size_t n = 0;
    VTColorMode saved = VTTermColorMode;
    VTTermColorMode = VTColorTrue;
    scr_sgr(buf, &n, (VTStyle){ink_rgb(1, 2, 3), ink_idx(236), true, false});
    buf[n] = 0;
    CHECK(!strcmp(buf, "\x1b[0;1;38;2;1;2;3;48;5;236m"));
    n = 0;
    VTTermColorMode = VTColor256;
    scr_sgr(buf, &n, st_ink(ink_rgb(255, 0, 0)));
    buf[n] = 0;
    CHECK(!strcmp(buf, "\x1b[0;38;5;196m"));
    n = 0;
    scr_sgr(buf, &n, st_fgc(C_RED));
    buf[n] = 0;
    CHECK(!strcmp(buf, "\x1b[0;31m"));
    n = 0;
    VTTermColorMode = VTColorTrue;
    scr_sgr(buf, &n, (VTStyle){ink_rgb(255, 255, 255), ink_rgb(255, 255, 255), true, true});
    CHECK(n <= VT_MAX_SGR);
    VTTermColorMode = saved;
}

TEST(tui_utf8_invalid_bytes_never_overrun) {
    VTScreen *s = screen(8, 1);
    const char bad[] = "ab\xe2\x80"
                       "c\x80";
    size_t n = scr_textn(s, 0, 0, bad, sizeof bad - 1, st_plain(), 8);
    CHECK(n <= 8);
    CHECK_EQ(s->clipped, 0);
    CHECK_EQ(ulen("…"), 1);
    CHECK_EQ(ulen("\xff"), 1);
}

// ------------------------------------------------------------ graph

TEST(tui_braille_cells) {
    CHECK_EQ(graph_cell(0, 0, false), 0x2800);
    CHECK_EQ(graph_cell(4, 4, false), 0x28FF);
    CHECK_EQ(graph_cell(4, 4, true), 0x28FF);
    CHECK_EQ(graph_cell(1, 0, false), 0x2840);
    CHECK_EQ(graph_cell(0, 1, false), 0x2880);
    CHECK_EQ(graph_cell(1, 1, false), 0x28C0);
    CHECK_EQ(graph_cell(1, 1, true), 0x2809);
    CHECK_EQ(graph_cell(4, 0, false), 0x2847);
    CHECK_EQ(graph_cell(2, 3, false), 0x28F4);
}

TEST(tui_levels_and_scaling) {
    CHECK_EQ(graph_level(NAN, 100, 2), 0);
    CHECK_EQ(graph_level(0, 100, 2), 0);
    CHECK_EQ(graph_level(0.1f, 100, 2), 1);
    CHECK_EQ(graph_level(50, 100, 2), 4);
    CHECK_EQ(graph_level(250, 100, 2), 8);
    CHECK(nice_top(0) == 1);
    CHECK(nice_top(1) == 1);
    CHECK(nice_top(1001) == 2000);
    CHECK(nice_top(3.3e6) == 5e6);
    CHECK(nice_top(0.31) == 0.5);
}

TEST(tui_gradient_endpoints_and_quantization) {
    VTInk g0 = grad_at(vt_default_grad, 0), g1 = grad_at(vt_default_grad, 1), gm = grad_at(vt_default_grad, 0.5);
    CHECK(ink_g(g0) > ink_r(g0));
    CHECK(ink_r(g1) > ink_g(g1));
    CHECK_EQ(grad_at(vt_default_grad, 0.5001), gm);
    CHECK_EQ(g0, ink_rgb(0x77, 0xca, 0x9b));
    CHECK_EQ(gm, ink_rgb(0xcb, 0xc0, 0x6c));
    CHECK_EQ(grad_at(vt_default_grad, -3), g0);
    CHECK_EQ(grad_at(vt_default_grad, 7), g1);
    CHECK_EQ(grad_at(vt_default_grad, NAN), g1); // Zig clamp: @min(NaN, 1) = 1
}

TEST(tui_graph_draws_inside_its_box) {
    VTScreen *s = screen(10, 6);
    const float vals[] = {0, 25, 50, 100, NAN, 75};
    VTSrc src = src_slice(vals, 6);
    VTGOpts o = gopts();
    graph_draw(s, 2, 1, 3, 2, &src, &o);
    VTGOpts od = gopts();
    od.down = true;
    od.by_value = true;
    graph_draw(s, 2, 3, 3, 2, &src, &od);
    CHECK_EQ(s->clipped, 0);
    CHECK_EQ(s->back[2 * 10 + 2].ch, graph_cell(0, 2, false));
    CHECK_EQ(s->back[1 * 10 + 2].ch, ' ');
    CHECK_EQ(s->back[2 * 10 + 3].ch, graph_cell(4, 4, false));
    CHECK_EQ(s->back[1 * 10 + 3].ch, graph_cell(0, 4, false));
    CHECK_EQ(s->back[3 * 10 + 2].ch, graph_cell(0, 2, true));
    VTMOpts mo = mopts();
    graph_meter(s, 0, 5, 10, 40, &mo);
    CHECK_EQ(s->clipped, 0);
    CHECK_EQ(ink_kind(s->back[5 * 10 + 3].st.fg), INK_RGB);
}

TEST(tui_zoom_source_resamples_the_whole_window) {
    const float z[] = {1, 2, 3, 4, 5, 6, 7, 8};
    VTSrc s = src_zoom(z, 8);
    CHECK(src_at(&s, 4, 0) == 2);
    CHECK(src_at(&s, 4, 3) == 8);
    CHECK(src_at(&s, 16, 0) == 1);
    CHECK(src_at(&s, 16, 15) == 8);
    VTSrc none = src_none();
    CHECK(isnan(src_at(&none, 4, 0)));
}

TEST(tui_hist_ring_wraps) {
    VTHist h;
    memset(&h, 0, sizeof h);
    for (int i = 0; i < 700; i++) hist_push(&h, i);
    CHECK_EQ(h.len, HIST_N);
    CHECK(hist_at(&h, HIST_N, HIST_N - 1) == 699);
    CHECK(hist_at(&h, HIST_N, 0) == 700 - HIST_N);
    hist_push(&h, vnil());
    CHECK(isnan(hist_at(&h, HIST_N, HIST_N - 1)));
}

// ------------------------------------------------------------ theme

TEST(tui_theme_colours_hex_grey_decimal) {
    VTInk k;
    CHECK(VTParseColor("#2d353b", 7, &k) && k == ink_rgb(0x2d, 0x35, 0x3b));
    CHECK(VTParseColor("#60", 3, &k) && k == ink_rgb(0x60, 0x60, 0x60));
    CHECK(VTParseColor("10 20 30", 8, &k) && k == ink_rgb(10, 20, 30));
    CHECK(!VTParseColor("", 0, &k));
    CHECK(!VTParseColor("#zz", 3, &k));
    CHECK(!VTParseColor("1 2 300", 7, &k));
}

TEST(tui_theme_file_overrides_default) {
    VTTheme t = vt_default_theme;
    const char text[] = "# comment\n"
                        "theme[main_bg]=\"#2d353b\"\n"
                        "theme[cpu_box]=\"#d699b6\"\n"
                        "theme[cpu_start]=\"#83c092\"\n"
                        "theme[cpu_mid]=\"#7fbbb3\"\n"
                        "theme[cpu_end]=\"#d699b6\"\n"
                        "theme[temp_start]=\"#000000\"\n"
                        "theme[temp_mid]=\"\"\n"
                        "theme[temp_end]=\"#ffffff\"\n"
                        "theme[used_start]=\"#a7c080\"\n"
                        "theme[used_mid]=\"\"\n"
                        "theme[used_end]=\"\"\n";
    VTParseTheme(&t, text, sizeof text - 1);
    CHECK_EQ(t.main_bg, ink_rgb(0x2d, 0x35, 0x3b));
    CHECK_EQ(t.cpu_box, ink_rgb(0xd6, 0x99, 0xb6));
    CHECK_EQ(t.cpu.m, ink_rgb(0x7f, 0xbb, 0xb3));
    CHECK_EQ(t.temp.m, ink_rgb(0x80, 0x80, 0x80));
    CHECK_EQ(t.used.s, t.used.e);
    CHECK_EQ(t.net_box, vt_default_theme.net_box);
    VTParseTheme(&t, "", 0);
}

TEST(tui_btop_conf_options) {
    VTBOpts o = VTBOptsDefault();
    const char text[] = "color_theme = \"current\"\n"
                        "theme_background = false\n"
                        "rounded_corners = true\n"
                        "cpu_single_graph = false\n"
                        "show_coretemp = false\n"
                        "net_sync = true\n"
                        "update_ms = 1500\n";
    NSString *name = VTParseBtopConf(&o, text, sizeof text - 1);
    CHECK([name isEqualToString:@"current"]);
    CHECK(!o.background && o.rounded && !o.coretemp && o.net_sync);
    CHECK_EQ(o.update_ms, 1500);
}

// ------------------------------------------------------------ btop plan

TEST(tui_plan_boxes_tile_the_screen) {
    static const size_t sizes[][2] = {{200, 55}, {160, 50}, {120, 40}, {80, 30}, {40, 60}, {60, 40}, {40, 24}};
    static const bool hp[][2] = {{true, true}, {false, true}, {false, false}};
    static unsigned char cover[200 * 60];
    for (size_t si = 0; si < VT_ARRAY_LEN(sizes); si++)
        for (size_t k = 0; k < 3; k++) {
            size_t W = sizes[si][0], H = sizes[si][1];
            VTBPlan p = btop_plan(W, H, hp[k][0], hp[k][1]);
            memset(cover, 0, sizeof cover);
            VTRect rs[6] = {p.cpu, p.mem, p.disks, p.net, p.gpu, p.power};
            for (size_t i = 0; i < 6; i++) {
                VTRect r = rs[i];
                if (r.h == 0) continue;
                CHECK(r.w >= 4 && r.h >= 3);
                CHECK(r.x + r.w <= W && r.y + r.h <= p.footer_y);
                for (size_t y = r.y; y < r.y + r.h && y < 60; y++)
                    for (size_t x = r.x; x < r.x + r.w && x < 200; x++) cover[y * 200 + x]++;
            }
            size_t bad = 0;
            for (size_t y = 0; y < p.footer_y; y++)
                for (size_t x = 0; x < W; x++) bad += cover[y * 200 + x] != 1;
            CHECK_EQ(bad, 0);
            if (W >= 100) CHECK(p.disks.h > 0 && (p.gpu.h > 0) == hp[k][0] && (p.power.h > 0) == hp[k][1]);
        }
    CHECK_EQ(btop_plan(200, 55, true, true).kind, K_WIDE);
    CHECK_EQ(btop_plan(120, 40, true, true).kind, K_MEDIUM);
    CHECK_EQ(btop_plan(80, 30, true, true).kind, K_NARROW);
    CHECK_EQ(btop_plan(100, 5, false, true).kind, K_TICKER);
}

static NSString *S(const char *s) { return @(s); }

TEST(tui_formatting) {
    char b[32];
    CHECK_STR(S(rate_str(b, sizeof b, 1.21 * 1048576)), @"1.21 MiB/s");
    CHECK_STR(S(rate_str(b, sizeof b, 512)), @"512 B/s");
    CHECK_STR(S(mbps(b, sizeof b, 1.25e6)), @"10.0 Mbps");
    CHECK_STR(S(uptime_str(b, sizeof b, 7 * 86400 + 15 * 3600 + 28 * 60 + 5)), @"up 7d 15:28");
    CHECK_STR(S(uptime_str(b, sizeof b, 300)), @"up 00:05");
    CHECK_STR(S(rate_str(b, sizeof b, nice_rate(9.54 * 1048576))), @"10.0 MiB/s");
    CHECK_STR(S(rate_str(b, sizeof b, nice_rate(0))), @"1.00 KiB/s");
    CHECK_STR(S(rate_str(b, sizeof b, nice_rate(650 * 1024))), @"1.00 MiB/s");
    char tiny[4];
    CHECK_STR(S(fmtb(tiny, sizeof tiny, "%s", "toolong")), @"");
    CHECK_STR(S(zd(2.5, 0)), @"3");
    CHECK_STR(S(zd(0.125, 2)), @"0.13");
    CHECK_STR(S(zdw(7, 0, 3, '>')), @"  7");
    CHECK_STR(S(human(b, sizeof b, 7.1 * 1073741824, "")), @"7.1G");
    CHECK_STR(S(human(b, 8, 1e300, "")), @"?"); // Zig: catch "?"
    vt_privacy = 0;
    CHECK_STR(S(masked(b, sizeof b, 1, "host ", 2, "nas")), @"nas");
    vt_privacy = 1;
    CHECK_STR(S(masked(b, sizeof b, 1, "host ", 2, "nas")), @"host 2");
    CHECK_STR(S(masked(b, sizeof b, 2, "disk", 3, "sda")), @"sda");
    vt_privacy = 0;
}

TEST(tui_stacked_graph_colours_by_majority_segment) {
    VTScreen *s = screen(4, 2);
    static const float a[8] = {10, 10, 10, 10, 10, 10, 10, 10};
    static const float b[8] = {40, 40, 40, 40, 40, 40, 40, 40};
    static const float c[8] = {50, 50, 50, 50, 50, 50, 50, 50};
    const VTInk inks[3] = {ink_rgb(1, 0, 0), ink_rgb(2, 0, 0), ink_rgb(3, 0, 0)};
    VTSrc srcs[3] = {src_zoom(a, 8), src_zoom(b, 8), src_zoom(c, 8)};
    btop_stacked_graph(s, (VTRect){0, 0, 4, 2}, srcs, 3, inks, 100);
    CHECK_EQ(s->clipped, 0);
    CHECK_EQ(s->back[4].st.fg, inks[1]);
    CHECK_EQ(s->back[0].st.fg, inks[2]);
    CHECK_EQ(s->back[0].ch, graph_cell(4, 4, false));
}

// ------------------------------------------------------------ app fixtures

static NSData *live_frame(VTDir *d, int64_t t) {
    NSMutableData *b = [NSMutableData data];
    [b vt_i64:t];
    [b vt_u16:(uint16_t)d->n];
    for (size_t i = 0; i < d->n; i++) [b vt_i32:d->vals[i] == VT_MISSING ? VT_PROTO_NONE : (int32_t)d->vals[i]];
    return b;
}

static VTTuiApp *fake_app(bool mac) {
    VTConfig *cfg = [VTConfig new];
    cfg.interval = 1;
    VTTuiApp *app = [[VTTuiApp alloc] initWithConfig:cfg];
    [app addHost:@"local" address:@"/nonexistent"];
    static const char *fixed[] = {"cpu",          "load1",          "load5",       "load15",      "cpu.mhz",      "t.cpu",
                                  "mem.total",    "mem.used",       "mem.avail",   "mem.cache",   "mem.free",     "mem.app",
                                  "mem.wired",    "mem.comp",       "swap.total",  "swap.used",   "g0.u",         "g0.mem",
                                  "g0.memt",      "g0.t",           "g0.pw",       "p.pkg",       "d.nvme0n1.u",  "d.nvme0n1.r",
                                  "d.nvme0n1.w",  "d.sda.u",        "d.sda.r",     "d.sda.w",     "fs.root.used", "fs.root.size",
                                  "fs.models.used", "fs.models.size", "n.eno1.rx", "n.eno1.tx",   "n.eno1.rxtot", "n.eno1.txtot"};
    size_t nf = VT_ARRAY_LEN(fixed), ncores = mac ? 10 : 12;
    VTDir *d = app->dir;
    [d reset:nf + ncores];
    for (size_t i = 0; i < nf + ncores; i++) {
        char nb[32];
        const char *nm = fixed[i < nf ? i : 0];
        if (i >= nf) nm = (snprintf(nb, sizeof nb, "c.%zu", i - nf), nb);
        [d set:i name:nm length:strlen(nm) scale:1];
        d->vals[i] = (int64_t)(10 + (i * 37) % 90);
    }
    [d index];
    [app->tracks sync:d];
    const char *info =
        mac ? "host=mac\nos=macos\njobs=1\ncpu=Apple M1 Pro\ncores=10\ncores.e=2\nboot=1700000000\ngpu.m0=Apple M1 Pro GPU\n"
              "if.eno1=ether\naddr.eno1=192.168.1.5\n"
            : "host=gpu-box\nos=linux\njobs=1\ncpu=Ryzen 5 5600X 6-Core\ncores=12\nboot=1700000000\ngpu.g0=RTX 3090\n"
              "if.eno1=ether\naddr.eno1=192.168.1.5\nfs.root.dev=nvme0n1\nfs.models.dev=sda\n";
    [app->info setBytes:info length:strlen(info)];
    VTLook l = look_dir(d);
    for (size_t i = 0; i < 700; i++) {
        hist_push(&app->h_cpu, (double)(i % 100));
        hist_push(&app->h_rx, (double)((i * 7919) % 5000000));
        hist_push(&app->h_tx, (double)((i * 104729) % 800000));
        [app->tracks push:&l];
    }
    app->style = STYLE_BTOP;
    app->have_data = true;
    return app;
}

static const size_t many_sizes[][2] = {{200, 55}, {160, 50}, {120, 40}, {80, 30}, {40, 60}, {60, 40}, {100, 24},
                                       {150, 24}, {200, 10}, {160, 12}, {120, 16}, {100, 8}, {60, 20}, {48, 6},
                                       {24, 50},  {34, 40},  {16, 30},  {30, 12},  {120, 4}, {80, 3},  {20, 2}};

TEST(tui_btop_writes_stay_inside_boxes_at_every_size) {
    for (int mac = 0; mac < 2; mac++) {
        VTTuiApp *app = fake_app(mac);
        for (size_t si = 0; si < VT_ARRAY_LEN(many_sizes); si++) {
            size_t W = many_sizes[si][0], H = many_sizes[si][1];
            [app->scr resizeWidth:W height:H];
            [app->scr clear];
            app->scr->clipped = 0;
            btop_draw(app);
            if (app->scr->clipped) fprintf(stderr, "  clipped at %zux%zu mac=%d: %zu\n", W, H, mac, app->scr->clipped);
            CHECK_EQ(app->scr->clipped, 0);
            uint32_t want = W < BARE_BELOW && H >= 6 && btop_plan(W, H, false, true).kind == K_NARROW ? 0x2500 : 0x256D;
            if (H >= 6) CHECK_EQ(app->scr->back[0].ch, want);
        }
        app->style = STYLE_CLASSIC;
        for (size_t si = 0; si < VT_ARRAY_LEN(many_sizes); si++) {
            [app->scr resizeWidth:many_sizes[si][0] height:many_sizes[si][1]];
            [app draw];
        }
    }
}

TEST(tui_btop_boxes_do_not_move_when_values_change) {
    VTTuiApp *app = fake_app(false);
    [app->scr resizeWidth:160 height:50];
    static bool first[160 * 50];
    for (size_t fr = 0; fr < 12; fr++) {
        VTDir *d = app->dir;
        for (size_t i = 0; i < d->n; i++) d->vals[i] = (i + fr) % 5 == 0 ? VT_MISSING : (int64_t)(5 + (i * 13 + fr * 29) % 95);
        [app->scr clear];
        app->scr->clipped = 0;
        btop_draw(app);
        CHECK_EQ(app->scr->clipped, 0);
        size_t moved = 0;
        for (size_t i = 0; i < 160 * 50; i++) {
            uint32_t ch = app->scr->back[i].ch;
            bool corner = ch == 0x256D || ch == 0x256F;
            if (fr == 0) first[i] = corner;
            else moved += first[i] != corner;
        }
        CHECK_EQ(moved, 0);
    }
}

TEST(tui_before_data_every_view_says_loading) {
    VTTuiApp *app = fake_app(false);
    [app->scr resizeWidth:120 height:40];
    app->have_data = false;
    VTConnection *fake = [[VTConnection alloc] initWithFD:-1];
    for (int sty = 0; sty < 2; sty++)
        for (int jobs = 0; jobs < 2; jobs++)
            for (int conning = 1; conning >= 0; conning--) {
                app->style = sty ? STYLE_CLASSIC : STYLE_BTOP;
                app->show_jobs = jobs;
                app->connecting = conning;
                app->conn = conning ? nil : fake;
                [app->jobs reset];
                app->connect_ns = VTMonoNs();
                app->scr->clipped = 0;
                [app draw];
                CHECK_EQ(app->scr->clipped, 0);
                CHECK([app->scr contains:conning ? @"connecting to local" : @"loading…"]);
                CHECK(![app->scr contains:@"no agent-coord jobs running"]);
                CHECK(![app->scr contains:@"n/a"]);
            }
    app->conn = fake;
    app->connecting = false;
    app->show_jobs = false;
    app->connect_ns = VTMonoNs() - 11000000000ull;
    [app draw];
    CHECK([app->scr contains:@"still waiting for data from local"]);
    vt_privacy = 1;
    [app draw];
    CHECK([app->scr contains:@"still waiting for data from host 1"]);
    vt_privacy = 0;
    app->conn = nil;
}

TEST(tui_host_switch_never_shows_old_hosts_data) {
    VTTuiApp *app = fake_app(false);
    [app addHost:@"nas" address:@"/nonexistent"];
    [app->scr resizeWidth:160 height:50];
    app->loaded = 0;
    const char js[] = "{\"live\":[{\"label\":\"train-on-A\",\"lease\":\"L1\"}],\"done\":[]}";
    [app->jobs onJobs:(const uint8_t *)js length:sizeof js - 1];
    app->conn = [[VTConnection alloc] initWithFD:-1];
    for (int sty = 0; sty < 2; sty++)
        for (int jobs = 0; jobs < 2; jobs++) {
            app->style = sty ? STYLE_CLASSIC : STYLE_BTOP;
            app->show_jobs = jobs;
            app->host_i = 1;
            int64_t since;
            CHECK(![app switchState:&since]);
            [app draw];
            CHECK(![app->scr contains:@"gpu-box"]);
            CHECK(![app->scr contains:@"train-on-A"]);
            CHECK(![app->scr contains:@"Ryzen"]);
            CHECK([app->scr contains:@"loading…"]);
            CHECK([app->scr contains:@"nas"]);
            app->host_i = 0;
            CHECK([app switchState:&since]);
            [app draw];
            CHECK([app->scr contains:@"gpu-box"]);
            CHECK([app->scr contains:@"cached 0s ago"]);
            if (jobs) CHECK([app->scr contains:@"train-on-A"]);
            NSData *lf = live_frame(app->dir, VTNowS());
            [app onLive:lf.bytes length:lf.length];
            NSData *again = app->jobs.raw;
            [app->jobs onJobs:again.bytes length:again.length];
            [app draw];
            CHECK(![app->scr contains:@"cached"]);
        }
    app->conn = nil;
}

TEST(tui_privacy_2_shows_the_tailnet_traffic_as_vpn) {
    VTTuiApp *app = fake_app(false);
    // add a tailnet interface beside eno1
    VTDir *d = app->dir;
    size_t n = d->n;
    char **names = calloc(n + 2, sizeof *names);
    for (size_t i = 0; i < n; i++) names[i] = strdup(d->names[i]);
    names[n] = strdup("n.tailscale0.rx");
    names[n + 1] = strdup("n.tailscale0.tx");
    [d reset:n + 2];
    for (size_t i = 0; i < n + 2; i++) {
        [d set:i name:names[i] length:strlen(names[i]) scale:1];
        d->vals[i] = (int64_t)(10 + (i * 37) % 90);
        free(names[i]);
    }
    free(names);
    [d index];
    [app->tracks sync:d];
    const char *info = "host=gpu-box\nos=linux\njobs=1\ncpu=Ryzen 5 5600X 6-Core\ncores=12\nboot=1700000000\ngpu.g0=RTX 3090\n"
                       "if.eno1=ether\naddr.eno1=192.168.1.5\nfs.root.dev=nvme0n1\nfs.models.dev=sda\nif.tailscale0=tailscale\n";
    [app->info setBytes:info length:strlen(info)];
    [app->scr resizeWidth:200 height:55];
    for (int sty = 0; sty < 2; sty++) {
        app->style = sty ? STYLE_CLASSIC : STYLE_BTOP;
        for (int lvl = 0; lvl < 3; lvl++) {
            vt_privacy = lvl;
            app->layout.valid = false;
            [app->scr clear];
            [app draw];
            CHECK([app->scr contains:@"tailscale"] == (lvl < 2));
            CHECK([app->scr contains:@"vpn ▼"] == (lvl >= 2));
        }
    }
    vt_privacy = 0;
}

TEST(tui_privacy_modes_hide_names_then_hardware) {
    VTTuiApp *app = fake_app(false);
    for (int sty = 0; sty < 2; sty++) {
        app->style = sty ? STYLE_CLASSIC : STYLE_BTOP;
        static const size_t sz[][2] = {{200, 55}, {120, 40}, {60, 40}, {160, 12}};
        for (size_t si = 0; si < 4; si++) {
            [app->scr resizeWidth:sz[si][0] height:sz[si][1]];
            for (int lvl = 0; lvl < 3; lvl++) {
                vt_privacy = lvl;
                app->layout.valid = false;
                [app draw];
                if (lvl == 0 && sty == 0 && sz[si][0] == 200) {
                    CHECK([app->scr contains:@"gpu-box"]);
                    CHECK([app->scr contains:@"Ryzen"]);
                }
                if (lvl >= 1) {
                    CHECK(![app->scr contains:@"gpu-box"]);
                    CHECK(![app->scr contains:@"192.168"]);
                }
                if (lvl >= 2) {
                    CHECK(![app->scr contains:@"Ryzen"]);
                    CHECK(![app->scr contains:@"RTX"]);
                    CHECK(![app->scr contains:@"models"]);
                    CHECK(![app->scr contains:@"nvme"]);
                }
            }
        }
    }
    // the p key cycles the levels
    vt_privacy = 0;
    [app onKeys:(const uint8_t *)"p" length:1];
    CHECK_EQ(vt_privacy, 1);
    [app onKeys:(const uint8_t *)"pp" length:2];
    CHECK_EQ(vt_privacy, 0);
}

// Hostile directory, live and info values (Zig 4b59f09 panics on each).
TEST(tui_hostile_frames_do_not_crash) {
    VTTuiApp *app = fake_app(false);
    const char *names[] = {"cpu", "n.rx", "n.tx", "d.u", "d..u", "fs..size", "g0.thr", "g0.sm", "g0.u", "c.0", "t.c.0", "n..rxtot", ""};
    size_t nn = VT_ARRAY_LEN(names);
    NSMutableData *d = [NSMutableData data];
    [d vt_u32:3];
    [d vt_u16:(uint16_t)nn];
    for (size_t i = 0; i < nn; i++) {
        [d vt_str16:names[i] length:strlen(names[i])];
        [d vt_u32:i % 2 ? 0 : 7];
    }
    const char *info = "host=x\ninterval=1e300\nboot=inf\ncores.e=1e30\ngpu.=x\ngpu.g0=y\nif.=ether\n";
    [app->info setBytes:info length:strlen(info)];
    for (int trunc = 0; trunc < 2; trunc++) {
        size_t len = trunc ? d.length / 2 : d.length;
        [app onDirectory:d.bytes length:len];
        CHECK(app->dir->n <= nn);
        for (size_t i = 0; i < app->dir->n; i++) app->dir->vals[i] = i % 2 ? INT32_MAX : -INT32_MAX;
        NSData *lf = live_frame(app->dir, INT64_MAX);
        [app onLive:lf.bytes length:lf.length];
        [app onLive:lf.bytes length:5];
        for (size_t si = 0; si < VT_ARRAY_LEN(many_sizes); si++) {
            [app->scr resizeWidth:many_sizes[si][0] height:many_sizes[si][1]];
            for (int sty = 0; sty < 2; sty++) {
                app->style = sty ? STYLE_CLASSIC : STYLE_BTOP;
                app->layout.valid = false;
                [app draw];
            }
        }
    }
}

// ------------------------------------------------------------ classic layout

static size_t meas_frame;
static size_t fluct_measure(void *ctx, size_t gh, size_t *out) {
    static const size_t a[4] = {10, 10, 5, 5}, b[4] = {10, 9, 5, 5};
    const size_t *src = meas_frame % 2 == 0 ? a : b;
    for (size_t i = 0; i < 4; i++) out[i] = src[i] + gh;
    return 4;
}

TEST(tui_layout_stays_put_when_panel_heights_fluctuate) {
    VTLayout l;
    memset(&l, 0, sizeof l);
    size_t h[16];
    VTLayoutKey key = {160, 50, 0, 4, 0, 0};
    meas_frame = 0;
    layout_plan(&l, key, 50, 2, fluct_measure, &meas_frame, h);
    uint8_t side0[4];
    memcpy(side0, l.side, 4);
    size_t gh0 = l.gh;
    meas_frame = 1;
    VTLayout fresh;
    memset(&fresh, 0, sizeof fresh);
    layout_plan(&fresh, key, 50, 2, fluct_measure, &meas_frame, h);
    CHECK(memcmp(side0, fresh.side, 4) != 0);
    for (size_t i = 0; i < 20; i++) {
        meas_frame = i;
        layout_plan(&l, key, 50, 2, fluct_measure, &meas_frame, h);
        CHECK(memcmp(side0, l.side, 4) == 0);
        CHECK_EQ(l.gh, gh0);
    }
    layout_plan(&l, key, 2 + 15 + 2 * gh0 - 2, 2, fluct_measure, &meas_frame, h);
    CHECK(memcmp(side0, l.side, 4) == 0);
    CHECK(l.gh < gh0);
}

// ------------------------------------------------------------ fleet

static void fake_host(VTFleetHost *h, char kind) {
    if (kind == 'x') {
        h->state = FS_DOWN;
        h->reconnect_at_ns = VTMonoNs() + 4000000000ull;
        return;
    }
    static const char *names[] = {"cpu",       "load1",    "t.cpu",     "mem.total", "mem.used", "mem.free",    "mem.app",
                                  "mem.wired", "mem.comp", "mem.cache", "g0.u",      "g0.mem",   "g0.memt",     "g0.t",
                                  "g0.pw",     "g0.pl",    "p.pkg",     "d.nvme0n1.u", "n.eno1.rx", "n.eno1.tx"};
    [h->dir reset:VT_ARRAY_LEN(names)];
    for (size_t k = 0; k < VT_ARRAY_LEN(names); k++) {
        [h->dir set:k name:names[k] length:strlen(names[k]) scale:1];
        h->dir->vals[k] = (int64_t)(5 + (k * 37) % 90);
    }
    [h->dir index];
    h->dir->vals[3] = 64000;
    const char *info = kind == 'g' ? "host=gpu-box\ncpu=Ryzen 5 5600X 6-Core\ngpu.g0=RTX 3090\nif.eno1=ether\ninterval=1\n"
                                   : "host=nas\ncpu=Ryzen 3 PRO 5350GE\nif.eno1=ether\n";
    [h->info setBytes:info length:strlen(info)];
    h->have = true;
    h->live_seen = true;
    h->state = FS_LIVE;
    h->last_frame_ns = VTMonoNs();
    for (int k = 0; k < 300; k++) fleet_push_hist(h);
}

static VTHost *host(NSString *n, NSString *a) {
    VTHost *h = [VTHost new];
    h.name = n;
    h.addr = a;
    return h;
}

TEST(tui_fleet_writes_stay_inside_the_screen) {
    NSArray *hosts = @[ host(@"local", @"/nonexistent"), host(@"gpu-box", @"127.0.0.1:1"), host(@"nas", @"127.0.0.1:2"),
                        host(@"away", @"127.0.0.1:3") ];
    VTFleet *f = [[VTFleet alloc] initWithHosts:hosts];
    fake_host(f.hosts[0], 'g');
    fake_host(f.hosts[1], 'g');
    const char i1[] = "host=gpu-box2\ngpu.g0=RTX 3090\n";
    [f.hosts[1]->info setBytes:i1 length:sizeof i1 - 1];
    fake_host(f.hosts[2], 'n');
    fake_host(f.hosts[3], 'x');
    VTScreen *s = [VTScreen new];
    static const size_t sizes[][2] = {{200, 55}, {120, 40}, {80, 24}, {40, 60}, {60, 40},
                                      {30, 20},  {20, 5},   {160, 12}, {100, 10}, {16, 2}};
    for (size_t si = 0; si < VT_ARRAY_LEN(sizes); si++) {
        [s resizeWidth:sizes[si][0] height:sizes[si][1]];
        [s clear];
        s->clipped = 0;
        [f draw:s status:"" length:0 hits:NULL];
        if (s->clipped) fprintf(stderr, "  fleet clipped at %zux%zu: %zu\n", sizes[si][0], sizes[si][1], s->clipped);
        CHECK_EQ(s->clipped, 0);
    }
    [s resizeWidth:120 height:40];
    [s clear];
    [f draw:s status:"" length:0 hits:NULL];
    CHECK([s contains:@"unreachable, retrying in"]);
    CHECK([s contains:@"4 hosts"]);
    CHECK([s contains:@"gpu-box2"]);
    CHECK([s contains:@"Ryzen"]);
    vt_privacy = 2;
    [s clear];
    [f draw:s status:"" length:0 hits:NULL];
    CHECK(![s contains:@"gpu-box"]);
    CHECK([s contains:@"host 2"]);
    CHECK(![s contains:@"Ryzen"]);
    vt_privacy = 0;
}

TEST(tui_fleet_hides_duplicate_host_names) {
    VTFleet *f = [[VTFleet alloc] initWithHosts:@[ host(@"local", @"/x"), host(@"mac", @"/y") ]];
    const char inf[] = "host=MacBookPro\n";
    [f.hosts[0]->info setBytes:inf length:sizeof inf - 1];
    [f.hosts[1]->info setBytes:inf length:sizeof inf - 1];
    [f markDups];
    CHECK(!f.hosts[0]->dup && f.hosts[1]->dup);
}

// ------------------------------------------------------------ jobs view

TEST(tui_jobs_untracked_host_says_so) {
    VTScreen *s = screen(100, 6);
    VTJobsView *v = [VTJobsView new];
    const char js[] = "{\"live\":[],\"done\":[]}";
    [v onJobs:(const uint8_t *)js length:sizeof js - 1];
    [v draw:s host:"mac" connected:YES tracked:0];
    CHECK([s contains:@"does not track agent-coord jobs (an older version)"]);
    CHECK(![s contains:@"no agent-coord jobs running"]);
    v->off = YES;
    [s clear];
    [v draw:s host:"mac" connected:YES tracked:0];
    CHECK([s contains:@"job tracking is off on this host"]);
    v->off = NO;
    [s clear];
    [v draw:s host:"mac" connected:YES tracked:-1];
    CHECK([s contains:@"loading"]);
    [s clear];
    [v draw:s host:"gpu-box" connected:YES tracked:1];
    CHECK([s contains:@"no agent-coord jobs running"]);
    // no state.json: agent-coord is not installed (an answer without the key: found)
    const char na[] = "{\"live\":[],\"done\":[],\"agent_coord\":false}";
    [v onJobs:(const uint8_t *)na length:sizeof na - 1];
    [s clear];
    [v draw:s host:"gpu-box" connected:YES tracked:1];
    CHECK([s contains:@"agent-coord not found on this host"]);
    CHECK(![s contains:@"no agent-coord jobs running"]);
}

// Regression (hostile-daemon json-bomb on Linux): a 100 000-deep "J" reply
// overflowed the stack in GNUstep's recursive NSJSONSerialization (SIGSEGV).
TEST(tui_jobs_deep_json_is_rejected_not_a_crash) {
    NSMutableData *bomb = [NSMutableData data];
    for (int i = 0; i < 100000; i++) [bomb appendBytes:"[" length:1];
    for (int i = 0; i < 100000; i++) [bomb appendBytes:"]" length:1];
    CHECK(!VTJSONDepthOK(bomb));
    CHECK(VTJSONParse(bomb) == nil);
    CHECK(VTJSONDepthOK([NSData dataWithBytes:"{\"a\":\"[[[[\",\"b\":[[1]]}" length:22]));
    VTScreen *s = screen(120, 10);
    VTJobsView *v = [VTJobsView new];
    [v onJobs:bomb.bytes length:bomb.length];
    [v draw:s host:"gpu-box" connected:YES tracked:1];
    CHECK_EQ(s->clipped, 0);
}

// A corrupt jobs frame (parity hostile-daemon bitflip) fails the JSON parse,
// and GNUstep's parse error creates NSUserDefaults. Its exit clean-up then
// ran after libobjc2 had destroyed its weak-reference table and segfaulted
// now and then (about 1 exit in 100). VTExitProcess, which main ends with,
// skips the atexit handlers under GNUstep: a child that registers one must
// leave with its exit code and without running it, every time.
static int exit_marker_fd = -1;
static void exit_marker(void) {
    if (exit_marker_fd >= 0) (void)!write(exit_marker_fd, "x", 1);
}

TEST(tui_jobs_corrupt_frame_then_exit_is_clean) {
    const char bad[] = "{\"live\":[{\"label\":\"L1\",\"wall\":1108,\"spark\":[1.08,1.0(]}],\"done\":[]}";
    enum { N = 40 };
    int crashed = 0, wrong_rc = 0, handlers_ran = 0;
    for (int i = 0; i < N; i++) {
        int pfd[2];
        CHECK(pipe(pfd) == 0);
        pid_t pid = fork();
        if (pid == 0) {
            close(pfd[0]);
            exit_marker_fd = pfd[1];
            atexit(exit_marker);
            @autoreleasepool {
                VTJobsView *v = [VTJobsView new];
                [v onJobs:(const uint8_t *)bad length:sizeof bad - 1];
                [v onJobs:(const uint8_t *)bad length:sizeof bad - 1];
                __weak VTJobsView *w = v; // the weak table exists, as in the app
                (void)w;
            }
            VTExitProcess(7);
        }
        close(pfd[1]);
        int st = 0;
        CHECK(waitpid(pid, &st, 0) == pid);
        char c;
        if (read(pfd[0], &c, 1) == 1) handlers_ran++;
        close(pfd[0]);
        if (WIFSIGNALED(st)) crashed++;
        else if (!WIFEXITED(st) || WEXITSTATUS(st) != 7) wrong_rc++;
    }
    CHECK_EQ(crashed, 0);
    CHECK_EQ(wrong_rc, 0);
#ifdef GNUSTEP
    CHECK_EQ(handlers_ran, 0); // GNUstep's handleExit is skipped too
#else
    CHECK_EQ(handlers_ran, N); // Apple Foundation: a normal exit
#endif
}

TEST(tui_jobs_hostile_values_do_not_crash) {
    // values that panic Zig 4b59f09 (negative spark, huge wall/end)
    const char js[] = "{\"live\":[{\"label\":\"x\",\"lease\":\"L1\",\"wall\":1e300,\"spark\":[-5,1e308,null,true],"
                      "\"res_cores\":-1,\"now\":{\"cpu\":-1e300,\"mem\":1e300,\"w\":true}}],"
                      "\"done\":[{\"label\":\"y\",\"end\":1e300,\"wall\":-1e300}]}";
    VTScreen *s = screen(120, 10);
    VTJobsView *v = [VTJobsView new];
    v->price = 0.5;
    [v onJobs:(const uint8_t *)js length:sizeof js - 1];
    [v draw:s host:"gpu-box" connected:YES tracked:1];
    CHECK_EQ(s->clipped, 0);
    CHECK([s contains:@"running 1"]);
    // a bad answer keeps the previous rows
    [v onJobs:(const uint8_t *)"{\"live\":[" length:9];
    [s clear];
    [v draw:s host:"gpu-box" connected:YES tracked:1];
    CHECK([s contains:@"running 1"]);
}

// ------------------------------------------------------------ panels, input, scrolling
// (ports of the btop.zig, panels.zig, tui.zig, term.zig and fleet.zig tests
// for the process and sensors boxes, mouse, keys and scrolling)


static void fake_panels(VTTuiApp *app) {
    char cur[INFO_CAP + 1], ib[INFO_CAP + 64];
    memcpy(cur, app->info->buf, app->info->len);
    for (size_t i = 0; i < app->info->len; i++)
        if (!cur[i]) cur[i] = '\n';
    cur[app->info->len] = 0;
    snprintf(ib, sizeof ib, "%sprocs=cpu,mem,disk,energy\nsensors=1\n", cur);
    [app->info setBytes:ib length:strlen(ib)];
    buf_t pb = {0};
    buf_cstr(&pb, "sort=cpu\nkeys=cpu,mem,disk,energy\nenergy=est\nprocs=412\nunreadable=37\nwindow=2.00\n\n");
    for (int i = 0; i < 60; i++)
        buf_printf(&pb, "%d\tsecretuser\t%d.5\t%d\t%d\t%d\t-\t-\t%d.25\tsshd-session\t/usr/sbin/sshd-session --token=hunter2 -D\n",
                   1000 + i, 99 - i, (60 - i) * 1048576, i * 4096, i * 512, i % 7);
    pv_on_procs(app->pv, (const uint8_t *)pb.p, pb.len);
    buf_free(&pb);
    const char *sens =
        "t=1\n\ncpu\tk10temp Tctl\tC\t71.50\t95\ncpu\tk10temp Tccd1\tC\t68.00\ngpu\tRTX 3090 temperature\tC\t55\n"
        "drives\tnvme0 Composite\tC\t41.85\t84.85\n"
        "board\tgigabyte_wmi temp1\tC\t38\nfans\tnct6798 fan2\trpm\t1203\t2400\nvoltage\tnct6798 in0\tV\t1.218\n"
        "power\tCPU package\tW\t45.20\n"
        "battery\tCharge\t%\t80\t100\nbattery\tState\t\tcharging\nbattery\tTime to full\tmin\t75\nother\tacpitz temp1\tC\t16.80\n";
    pv_on_sensors(app->pv, (const uint8_t *)sens, strlen(sens));
}

static const char *screen_row(VTScreen *s, size_t y, char *buf) {
    size_t n = 0;
    for (size_t x = 0; x < s->w; x++) n += utf8_put(buf + n, s->back[y * s->w + x].ch);
    buf[n] = 0;
    return buf;
}

static bool keys(VTTuiApp *app, const char *k) { return app_on_keys(app, (const uint8_t *)k, strlen(k)); }

static bool click(VTTuiApp *app, size_t x, size_t y) {
    char b[64];
    snprintf(b, sizeof b, "\x1b[<0;%zu;%zuM", x + 1, y + 1);
    bool changed = keys(app, b);
    snprintf(b, sizeof b, "\x1b[<0;%zu;%zum", x + 1, y + 1);
    changed = keys(app, b) || changed;
    [app draw];
    return changed;
}

static const VTHit *hit_of(const VTTuiApp *app, VTAct a) {
    for (size_t i = 0; i < app->hits.n; i++)
        if (act_eq(app->hits.items[i].act, a)) return &app->hits.items[i];
    return NULL;
}

TEST(tui_plan_with_panels_tiles_the_screen_both_ways_of_o) {
    static const size_t sizes[][2] = {{200, 55}, {160, 50}, {120, 40}, {80, 30}, {40, 60}, {60, 40}, {40, 24}};
    static unsigned char cover[200 * 60];
    VTBPlanOpts os[3] = {{false, true, true, true, false}, {false, false, true, false, false}, {false, true, false, true, false}};
    for (size_t si = 0; si < VT_ARRAY_LEN(sizes); si++)
        for (size_t k = 0; k < 3; k++)
            for (int flip = 0; flip < 2; flip++) {
                size_t W = sizes[si][0], H = sizes[si][1];
                VTBPlanOpts o = os[k];
                o.flip = flip;
                VTBPlan p = btop_plan_with(W, H, o);
                memset(cover, 0, sizeof cover);
                VTRect rs[8] = {p.cpu, p.mem, p.disks, p.net, p.gpu, p.power, p.procs, p.sensors};
                for (size_t i = 0; i < 8; i++) {
                    VTRect r = rs[i];
                    if (r.h == 0 || r.w == 0) continue;
                    CHECK(r.w >= 4 && r.h >= 3);
                    CHECK(r.x + r.w <= W && r.y + r.h <= p.footer_y);
                    for (size_t y = r.y; y < r.y + r.h && y < 60; y++)
                        for (size_t x = r.x; x < r.x + r.w && x < 200; x++) cover[y * 200 + x]++;
                }
                size_t bad = 0;
                for (size_t y = 0; y < p.footer_y; y++)
                    for (size_t x = 0; x < W; x++) bad += cover[y * 200 + x] != 1;
                CHECK_EQ(bad, 0);
                bool on = p.procs.h > 0 || p.sensors.h > 0;
                if (p.kind == K_WIDE) CHECK_EQ(on, !flip);
                else if (p.kind == K_MEDIUM) CHECK_EQ(on, (bool)flip);
                else if (flip) CHECK(!on);
            }
    VTBPlanOpts all = {false, true, true, true, false};
    CHECK(btop_plan_with(60, 40, all).procs.h >= 6);
    VTBPlan sp = btop_plan_with(200, 14, all);
    CHECK(sp.procs.h > 0 && sp.sensors.h > 0);
}

TEST(tui_btop_with_panels_writes_stay_inside_at_every_size_and_scroll) {
    static const size_t sizes[][2] = {{200, 55}, {160, 50}, {120, 40}, {80, 30}, {40, 60},  {60, 40}, {100, 24},
                                      {150, 24}, {200, 10}, {160, 12}, {120, 16}, {100, 8}, {60, 20},  {48, 6},
                                      {24, 50},  {34, 40},  {16, 30},  {30, 12},  {120, 4}, {80, 3},   {20, 2}};
    for (int mac = 0; mac < 2; mac++)
        for (int pmode = 0; pmode < 3; pmode++) {
            VTTuiApp *app = fake_app(mac);
            if (pmode > 0) fake_panels(app);
            app->panels_flip = pmode == 2;
            for (size_t si = 0; si < VT_ARRAY_LEN(sizes); si++) {
                size_t W = sizes[si][0], H = sizes[si][1];
                [app->scr resizeWidth:W height:H];
                app->vscroll = 0;
                bool seen_procs = false, seen_sensors = false;
                for (;;) {
                    [app->scr clear];
                    app->scr->clipped = 0;
                    btop_draw(app);
                    if (app->scr->clipped)
                        fprintf(stderr, "  clipped at %zux%zu mac=%d panels=%d scroll=%zu: %zu\n", W, H, mac, pmode,
                                app->vscroll, app->scr->clipped);
                    CHECK_EQ(app->scr->clipped, 0);
                    uint32_t want = W < BARE_BELOW && H >= 6 && btop_plan(W, H, false, true).kind == K_NARROW ? 0x2500 : 0x256D;
                    if (H >= 6 && app->vscroll == 0) CHECK_EQ(app->scr->back[0].ch, want);
                    if (H >= 6 && W >= BARE_BELOW) CHECK(app->scr->back[(H - 1) * W].ch != ' ');
                    seen_procs = seen_procs || [app->scr contains:@"sshd-session"];
                    seen_sensors = seen_sensors || [app->scr contains:@"cpu"];
                    if (app->vscroll >= app->vmax) break;
                    app->vscroll = app->vscroll + 3 < app->vmax ? app->vscroll + 3 : app->vmax;
                }
                VTBPlanOpts o = {false, true, pv_supports_procs(app->info), pv_supports_sensors(app->info), app->panels_flip};
                VTBPlan p = btop_plan_with(W, H, o);
                if (p.procs.h >= 4 && p.procs.w >= 30) CHECK(seen_procs);
                if (p.sensors.h >= 3 && p.sensors.w >= 24) CHECK(seen_sensors);
            }
        }
}

TEST(tui_process_box_sort_keys_scrolling_only_offered_keys) {
    VTTuiApp *app = fake_app(false);
    fake_panels(app);
    [app->scr resizeWidth:200 height:55];
    [app->scr clear];
    btop_draw(app);
    CHECK(app->pv->want_procs && app->pv->want_sensors);
    CHECK([app->scr contains:@"c cpu"]);
    CHECK([app->scr contains:@"e energy"]);
    CHECK(![app->scr contains:@"n net"]);
    CHECK([app->scr contains:@"W est"]);
    CHECK([app->scr contains:@"37 other users"]);
    CHECK([app->scr contains:@"↑↓ 1-"]);
    CHECK(pv_on_key(app->pv, 'm', app->info));
    CHECK(!pv_on_key(app->pv, 'n', app->info));
    CHECK_EQ(app->pv->key, PK_MEM);
    pv_scroll_by(app->pv, 5);
    CHECK_EQ(app->pv->scroll, 5);
    pv_scroll_by(app->pv, -100);
    CHECK_EQ(app->pv->scroll, 0);
    pv_scroll_by(app->pv, 10000);
    CHECK(app->pv->scroll + app->pv->visible <= 412);
    [app->scr clear];
    app->scr->clipped = 0;
    btop_draw(app);
    CHECK_EQ(app->scr->clipped, 0);
}

TEST(tui_classic_view_does_not_ask_for_panels) {
    VTTuiApp *app = fake_app(true);
    fake_panels(app);
    app->style = STYLE_CLASSIC;
    [app->scr resizeWidth:200 height:55];
    app->pv->want_procs = app->pv->want_sensors = false;
    [app->scr clear];
    [app draw];
    CHECK(!app->pv->want_procs && !app->pv->want_sensors);
}

TEST(tui_privacy_hides_process_owners_command_lines_then_names) {
    VTTuiApp *app = fake_app(false);
    fake_panels(app);
    static const size_t sizes[][2] = {{200, 55}, {120, 40}, {60, 40}, {160, 12}};
    for (int sty = 0; sty < 2; sty++) {
        app->style = sty ? STYLE_CLASSIC : STYLE_BTOP;
        for (size_t k = 0; k < VT_ARRAY_LEN(sizes); k++) {
            [app->scr resizeWidth:sizes[k][0] height:sizes[k][1]];
            for (uint8_t lvl = 0; lvl < 3; lvl++) {
                vt_privacy = lvl;
                [app->scr clear];
                [app draw];
                if (lvl == 0 && !sty && sizes[k][0] == 200) {
                    CHECK([app->scr contains:@"secretus"]);
                    CHECK([app->scr contains:@"--token"]);
                }
                if (lvl >= 1) {
                    CHECK(![app->scr contains:@"secretus"]);
                    CHECK(![app->scr contains:@"--token"]);
                }
                if (lvl >= 2) {
                    CHECK(![app->scr contains:@"sshd"]);
                    CHECK(![app->scr contains:@"nvme"]);
                    CHECK(![app->scr contains:@"RTX"]);
                }
            }
        }
    }
    vt_privacy = 0;
}

static bool tail_is(const char *name, const char *args, const char *want) {
    str_t t = pv_args_tail(str_c(name), str_c(args));
    return t.n == strlen(want) && !memcmp(t.p, want, t.n);
}

TEST(panels_command_line_tail_drops_the_program_path) {
    CHECK(tail_is("bun", "/opt/bin/bun --x 1", "--x 1"));
    CHECK(tail_is("corespotlightd", "/System/Library/corespotlightd", ""));
    CHECK(tail_is("2.1.337", "claude --flag", "claude --flag"));
    CHECK(tail_is("MainThread", "/usr/bin/node a.js", "node a.js"));
    CHECK(tail_is("identityservice", "/System/x/identityservicesd -l", "-l"));
    CHECK(tail_is("Brave Browser", "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser --type=gpu", "--type=gpu"));
}

TEST(panels_sort_keys_only_offered_keys_respond) {
    VTInfo *info = [VTInfo new];
    [info setBytes:"host=x\nprocs=cpu,mem,disk,energy\n" length:32];
    pview_t *st = xcalloc(1, sizeof *st);
    pv_init(st);
    CHECK(pv_on_key(st, 'm', info));
    CHECK_EQ(st->key, PK_MEM);
    CHECK(!pv_on_key(st, 'n', info));
    CHECK_EQ(st->key, PK_MEM);
    CHECK(!pv_on_key(st, 'x', info));
    [info setBytes:"host=x\n" length:7];
    CHECK(!pv_on_key(st, 'c', info));
    CHECK(!pv_supports_procs(info) && !pv_supports_sensors(info));
    pv_free(st);
    free(st);
}

static NSData *frame_text(uint8_t ty, const char *text) { return VTFrame(ty, [NSData dataWithBytes:text length:strlen(text)]); }

TEST(panels_requests_reach_only_daemons_that_offer_them) {
    int fds[2];
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, fds) == 0);
    VTConnection *cn = [[VTConnection alloc] initWithFD:fds[0]];
    VTConnection *peer = [[VTConnection alloc] initWithFD:fds[1]];
    pview_t *st = xcalloc(1, sizeof *st);
    pv_init(st);
    st->want_procs = st->want_sensors = true;
    VTInfo *info = [VTInfo new];
    [info setBytes:"host=x\nproto=1\n" length:15];
    pv_maybe_request(st, cn, info, 1);
    struct pollfd pfd = {fds[1], POLLIN, 0};
    CHECK_EQ(poll(&pfd, 1, 50), 0);
    const char *ni = "host=x\nprocs=cpu,mem,disk,energy\nsensors=1\n";
    [info setBytes:ni length:strlen(ni)];
    pv_on_key(st, 'm', info);
    pv_maybe_request(st, cn, info, 1);
    uint8_t ty;
    const uint8_t *p;
    size_t n;
    CHECK_EQ([peer fill:500], 1);
    CHECK_EQ([peer poll:&ty payload:&p length:&n], 1);
    CHECK_EQ(ty, 'p');
    CHECK_EQ(p[0], PK_MEM);
    CHECK((p[1] | p[2] << 8) >= 40);
    if ([peer poll:&ty payload:&p length:&n] != 1) {
        [peer fill:500];
        CHECK_EQ([peer poll:&ty payload:&p length:&n], 1);
    }
    CHECK_EQ(ty, 'n');
    NSMutableData *b = [NSMutableData data];
    [b appendData:frame_text('P', "sort=mem\nkeys=cpu,mem\nprocs=2\nwindow=2.00\n\n7\troot\t1.5\t4096\t-\t-\t-\t-\t-\tinit\t/sbin/init\n")];
    [b appendData:frame_text('N', "t=1\n\nfans\tFan 1\trpm\t1200\t5000\n")];
    [peer send:b];
    int got = 0;
    while (got < 2 && [cn fill:500] == 1)
        while ([cn poll:&ty payload:&p length:&n] == 1) {
            if (ty == 'P') pv_on_procs(st, p, n), got++;
            if (ty == 'N') pv_on_sensors(st, p, n), got++;
        }
    CHECK_EQ(got, 2);
    CHECK_EQ(st->nrows, 1);
    CHECK(str_eqc(st->rows[0].name, "init"));
    CHECK(st->rows[0].has_mem && st->rows[0].mem == 4096);
    CHECK(!st->rows[0].has_rd);
    CHECK_EQ(st->nents, 1);
    CHECK(st->ents[0].has_max && st->ents[0].max == 5000);
    pv_maybe_request(st, cn, info, 2);
    CHECK_EQ(poll(&pfd, 1, 50), 0);
    pv_free(st);
    free(st);
    [cn close];
    [peer close];
}

static size_t read_all_now(int fd, char *buf, size_t cap) {
    ssize_t n = read(fd, buf, cap - 1);
    buf[n < 0 ? 0 : n] = 0;
    return n < 0 ? 0 : (size_t)n;
}

#define CHECK_CSTR(a, b) CHECK(strcmp((a), (b)) == 0)

TEST(term_mouse_on_only_on_a_terminal_always_off_on_leave) {
    int fds[2];
    CHECK(pipe(fds) == 0);
    char buf[256];
    VTTerminal *tm = [VTTerminal new];
    tm.fdIn = -1;
    tm.fdOut = fds[1];
    tm.mouse = YES;
    [tm enterTty:YES];
    read_all_now(fds[0], buf, sizeof buf);
    CHECK_CSTR(buf, VT_SCREEN_ON VT_MOUSE_ON);
    [tm leave];
    read_all_now(fds[0], buf, sizeof buf);
    CHECK_CSTR(buf, VT_MOUSE_OFF VT_SCREEN_OFF);
    CHECK(strstr(buf, "\x1b[?1000l") && strstr(buf, "\x1b[?1002l") && strstr(buf, "\x1b[?1006l"));
    fcntl(fds[0], F_SETFL, fcntl(fds[0], F_GETFL) | O_NONBLOCK);
    [tm leave]; // a second leave writes nothing
    CHECK_EQ(read_all_now(fds[0], buf, sizeof buf), 0);
    [tm enterTty:YES];
    read_all_now(fds[0], buf, sizeof buf);
    CHECK_CSTR(buf, VT_SCREEN_ON VT_MOUSE_ON);
    [tm leave];
    read_all_now(fds[0], buf, sizeof buf);
    CHECK_CSTR(buf, VT_MOUSE_OFF VT_SCREEN_OFF);
    [tm enterTty:NO];
    [tm leave];
    read_all_now(fds[0], buf, sizeof buf);
    CHECK_CSTR(buf, VT_SCREEN_ON VT_SCREEN_OFF);
    tm.mouse = NO;
    [tm enterTty:YES];
    [tm leave];
    read_all_now(fds[0], buf, sizeof buf);
    CHECK_CSTR(buf, VT_SCREEN_ON VT_SCREEN_OFF);
    close(fds[0]);
    close(fds[1]);
}

TEST(tui_hint_line_clickable_hints_pinned_scroll_counts) {
    VTScreen *s = screen(30, 1);
    VTHits hits;
    hits_clear(&hits);
    VTHint segs[4] = {{.t = "q quits"},
                      {.t = "b classic", .act = act_key('b')},
                      {.t = "p privacy", .act = act_key('p')},
                      {.t = "▼ 5 more", .act = act_nav(NAV_PAGE_DOWN)}};
    hint_line(s, 0, 30, segs, 4, 3, &hits);
    char lb[256];
    screen_row(s, 0, lb);
    size_t ll = strlen(lb), tl = strlen("▼ 5 more");
    CHECK(ll >= tl && !strcmp(lb + ll - tl, "▼ 5 more"));
    CHECK(!strncmp(lb, "q quits · b classic   ▼", strlen("q quits · b classic   ▼")));
    CHECK(!hits_has(&hits, act_key('p')));
    CHECK(act_eq(hits_at(&hits, 10, 0), act_key('b')));
    CHECK(act_eq(hits_at(&hits, 29, 0), act_nav(NAV_PAGE_DOWN)));
    CHECK_EQ(hits_at(&hits, 0, 0).kind, ACT_NONE);
    VTHits h2;
    hits_clear(&h2);
    h2.dy = 10;
    h2.clip_h = 5;
    CHECK(hits_add(&h2, 0, 8, 10, 4, act_procs()));
    CHECK(!hits_add(&h2, 0, 20, 10, 4, act_key('c')));
    CHECK_EQ(h2.n, 1);
    CHECK_EQ(hits_at(&h2, 3, 1).kind, ACT_PROCS);
    CHECK_EQ(hits_at(&h2, 3, 2).kind, ACT_NONE);
}

static VTKeyEv pk(const char *s) { return parse_key((const uint8_t *)s, strlen(s)); }
static VTKeyEv pkn(const char *s, size_t n) { return parse_key((const uint8_t *)s, n); }

TEST(tui_escape_sequences_are_parsed_whole) {
    CHECK_EQ(pk("\x1bOQ").final, 'Q');
    CHECK_EQ(pk("\x1bOQq").len, 3);
    VTKeyEv sr = pk("\x1b[1;2Cx");
    CHECK_EQ(sr.len, 6);
    CHECK(sr.nparams == 3 && !memcmp(sr.params, "1;2", 3));
    CHECK_EQ(sr.final, 'C');
    CHECK_EQ(pk("\x1b[15~").len, 5);
    CHECK_EQ(pk("\x1b[1;").kind, KEY_INCOMPLETE);
    CHECK_EQ(pk("\x1bO").kind, KEY_INCOMPLETE);
    CHECK_EQ(pk("\x1bq").len, 2);
    CHECK_EQ(pk("\x1b\x1b[C").len, 1);
    CHECK(pk("q").kind == KEY_BYTE && pk("q").byte == 'q');
}

TEST(tui_f_keys_and_modified_arrows_are_not_read_as_their_bytes) {
    VTTuiApp *app = fake_app(false);
    [app addHost:@"two" address:@"/nonexistent-2"];
    [app addHost:@"five" address:@"/nonexistent-5"];
    uint8_t priv0 = vt_privacy;
    static const char *seqs[] = {"\x1bOP", "\x1bOQ", "\x1bOS", "\x1b[1;2C", "\x1b[1;5C", "\x1b[15~", "\x1b[2~", "\x1b[1;2D"};
    for (size_t i = 0; i < VT_ARRAY_LEN(seqs); i++) {
        keys(app, seqs[i]);
        CHECK_EQ(vt_privacy, priv0);
        CHECK(!tui_quit_requested());
        CHECK_EQ(app->host_i, 0);
        CHECK_EQ(app->mode, M_LIVE);
        CHECK(!app->net_sync);
    }
    keys(app, "\x1b[1;");
    keys(app, "2Q");
    CHECK(!tui_quit_requested());
    CHECK_EQ(vt_privacy, priv0);
    keys(app, "\x1b[D");
    CHECK_EQ(app->mode, M_H1);
    app->mode = M_LIVE;
    keys(app, "\x1bOD");
    CHECK_EQ(app->mode, M_H1);
    keys(app, "q");
    CHECK(tui_quit_requested());
    tui_quit_reset();
}

TEST(tui_after_a_reconnect_the_status_says_so_until_data_arrives) {
    VTTuiApp *app = fake_app(false);
    NSString *dir = VTTestTmpdir("stall");
    NSString *path = [dir stringByAppendingString:@"/s.sock"];
    int lfd = socket(AF_UNIX, SOCK_STREAM, 0);
    struct sockaddr_un sa = {.sun_family = AF_UNIX};
    snprintf(sa.sun_path, sizeof sa.sun_path, "%s", path.fileSystemRepresentation);
    CHECK(bind(lfd, (struct sockaddr *)&sa, sizeof sa) == 0);
    CHECK(listen(lfd, 4) == 0);
    app->hosts[0].addr = path;
    app->loaded = 0;
    app->have_data = true;
    app_conn_lost(app, "went silent");
    app_connect_host(app);
    CHECK(app->conn != nil);
    CHECK(memmem(app->status_msg, app->status_len, "waiting for data", 16) != NULL);
    uint8_t lb[10] = {0};
    int64_t t = 1800000000;
    memcpy(lb, &t, 8);
    [app onLive:lb length:10];
    CHECK_EQ(app->status_len, 0);
    [app setStatus:"x"];
    app->loaded = 1;
    app_connect_host(app);
    CHECK_EQ(app->status_len, 0);
    [app->conn close];
    app->conn = nil;
    close(lfd);
    VTTestRmtree(dir);
}

TEST(tui_scrolling_back_stops_at_the_longest_retention) {
    VTTuiApp *app = fake_app(false);
    app->cfg.tiers = VTTiersDefault();
    app->mode = M_MO1;
    for (int i = 0; i < 1000; i++) keys(app, "h");
    CHECK_EQ(app->offset, app->cfg.tiers.m15.retention);
    keys(app, "l");
    CHECK(app->offset < app->cfg.tiers.m15.retention);
    for (int i = 0; i < 1000; i++) keys(app, "l");
    CHECK_EQ(app->offset, 0);
}

static bool mouse_is(VTKeyEv k, VTMev ev, uint8_t b, size_t x, size_t y) {
    return k.kind == KEY_MOUSE && k.m.ev == ev && k.m.button == b && k.m.x == x && k.m.y == y;
}

TEST(tui_mouse_reports_sgr_and_legacy_releases_big_coordinates_split_reads) {
    VTKeyEv p = pk("\x1b[<0;12;5Mq");
    CHECK_EQ(p.len, 10);
    CHECK(mouse_is(p, MEV_PRESS, 0, 11, 4));
    CHECK(mouse_is(pk("\x1b[<0;12;5m"), MEV_RELEASE, 0, 11, 4));
    CHECK_EQ(pk("\x1b[<64;1;1M").m.ev, MEV_WHEEL_UP);
    CHECK_EQ(pk("\x1b[<65;1;1M").m.ev, MEV_WHEEL_DOWN);
    CHECK_EQ(pk("\x1b[<69;1;1M").m.ev, MEV_WHEEL_DOWN);
    CHECK(mouse_is(pk("\x1b[<32;3;8M"), MEV_DRAG, 0, 2, 7));
    CHECK_EQ(pk("\x1b[<2;3;8m").m.ev, MEV_RELEASE);
    CHECK(mouse_is(pk("\x1b[<0;300;250M"), MEV_PRESS, 0, 299, 249));
    static const char *bad[] = {"\x1b[<0;1M", "\x1b[<0;1;2;3M", "\x1b[<;1;1M", "\x1b[<99999999999;1;1M"};
    for (size_t i = 0; i < VT_ARRAY_LEN(bad); i++) {
        VTKeyEv r = pk(bad[i]);
        CHECK_EQ(r.kind, KEY_IGNORED);
        CHECK_EQ(r.len, strlen(bad[i]));
    }
    CHECK_EQ(pk("\x1b[<0;12").kind, KEY_INCOMPLETE);
    const char x[] = {0x1b, '[', 'M', 32, 32 + 10, 32 + 5, 'z'};
    VTKeyEv xk = pkn(x, 7);
    CHECK_EQ(xk.len, 6);
    CHECK(mouse_is(xk, MEV_PRESS, 0, 9, 4));
    const char rel[] = {0x1b, '[', 'M', 35, 33, 33};
    CHECK_EQ(pkn(rel, 6).m.ev, MEV_RELEASE);
    const char wd[] = {0x1b, '[', 'M', 97, 33, 33};
    CHECK_EQ(pkn(wd, 6).m.ev, MEV_WHEEL_DOWN);
    const char inc[] = {0x1b, '[', 'M', 32};
    CHECK_EQ(pkn(inc, 4).kind, KEY_INCOMPLETE);
    CHECK_EQ(pk("\x1b[M").kind, KEY_INCOMPLETE);
}

TEST(tui_mouse_reports_never_act_as_keys_split_or_in_bursts) {
    VTTuiApp *app = fake_app(false);
    [app addHost:@"two" address:@"/nonexistent-2"];
    uint8_t priv0 = vt_privacy;
    [app->scr resizeWidth:120 height:40];
    [app draw];
    const char *rep = "\x1b[<65;21;13M";
    size_t rl = strlen(rep);
    for (size_t cut = 1; cut < rl; cut++) {
        app_on_keys(app, (const uint8_t *)rep, cut);
        app_on_keys(app, (const uint8_t *)rep + cut, rl - cut);
        CHECK_EQ(app->key_pend_len, 0);
    }
    const uint8_t leg[] = {0x1b, '[', 'M', 'q', '2', 'p'};
    for (size_t cut = 1; cut < sizeof leg; cut++) {
        app_on_keys(app, leg, cut);
        app_on_keys(app, leg + cut, sizeof leg - cut);
    }
    uint8_t burst[READ_MAX];
    size_t n = 0;
    while (n + rl <= sizeof burst) {
        memcpy(burst + n, rep, rl);
        n += rl;
    }
    memset(burst + n, 'x', sizeof burst - n);
    burst[sizeof burst - 1] = 0x1b;
    app_on_keys(app, burst, sizeof burst);
    CHECK_EQ(app->key_pend_len, 1);
    app_on_keys(app, (const uint8_t *)rep + 1, rl - 1);
    CHECK_EQ(app->key_pend_len, 0);
    CHECK(!tui_quit_requested());
    CHECK_EQ(vt_privacy, priv0);
    CHECK_EQ(app->host_i, 0);
    keys(app, "\x1b");
    CHECK_EQ(app->key_pend_len, 1);
    app->key_pend_ns -= 2 * ESC_JOIN_NS;
    keys(app, "p");
    CHECK_EQ(vt_privacy, (priv0 + 1) % 3);
    vt_privacy = priv0;
}

TEST(tui_clicks_sort_tags_footer_keys_nothing_else_drags_do_not_click) {
    VTTuiApp *app = fake_app(true);
    fake_panels(app);
    uint8_t priv0 = vt_privacy;
    [app->scr resizeWidth:200 height:55];
    [app draw];
    const VTHit *m = hit_of(app, act_key('m'));
    CHECK(m != NULL);
    if (!m) return;
    CHECK(m->y < app->scr->h - 1);
    CHECK(click(app, m->x + 1, m->y));
    CHECK_EQ(app->pv->key, PK_MEM);
    const VTHit *ph0 = hit_of(app, act_key('p'));
    CHECK(ph0 != NULL);
    if (!ph0) return;
    VTHit ph = *ph0;
    CHECK_EQ(ph.y, app->scr->h - 1);
    CHECK(click(app, ph.x, ph.y));
    CHECK_EQ(vt_privacy, (priv0 + 1) % 3);
    const VTHit *bh0 = hit_of(app, act_key('b'));
    CHECK(bh0 != NULL);
    if (!bh0) return;
    VTHit bh = *bh0;
    keys(app, "\x1b[<0;1;1M");
    char b[128];
    snprintf(b, sizeof b, "\x1b[<0;%zu;%zuM\x1b[<32;%zu;%zuM\x1b[<0;%zu;%zum", bh.x + 1, bh.y + 1, bh.x + 1, bh.y, bh.x + 1,
             bh.y + 1);
    keys(app, b);
    CHECK_EQ(app->style, STYLE_BTOP);
    snprintf(b, sizeof b, "\x1b[<0;%zu;%zuM\x1b[<0;%zu;%zum", bh.x + 1, bh.y + 1, ph.x + 1, ph.y + 1);
    keys(app, b);
    CHECK_EQ(app->style, STYLE_BTOP);
    CHECK(click(app, bh.x, bh.y));
    CHECK_EQ(app->style, STYLE_CLASSIC);
    CHECK(!click(app, 0, app->scr->h - 1));
    CHECK(!tui_quit_requested());
    CHECK(!click(app, app->scr->w / 2, app->scr->h / 2));
    const VTHit *bh2 = hit_of(app, act_key('b'));
    CHECK(bh2 != NULL);
    if (bh2) {
        snprintf(b, sizeof b, "\x1b[<2;%zu;%zuM\x1b[<2;%zu;%zum", bh2->x + 1, bh2->y + 1, bh2->x + 1, bh2->y + 1);
        keys(app, b);
        CHECK_EQ(app->style, STYLE_CLASSIC);
    }
    vt_privacy = priv0;
}

TEST(tui_fleet_click_on_a_card_opens_that_host_wheel_and_keys_scroll_by_rows) {
    VTTuiApp *app = fake_app(false);
    for (int i = 1; i < 30; i++) [app addHost:[NSString stringWithFormat:@"h%d", i] address:@"/nonexistent-h"];
    VTFleet *f = [[VTFleet alloc] initWithHosts:app->hosts];
    app->fleet = f;
    app->show_fleet = true;
    [app->scr resizeWidth:80 height:24];
    [app draw];
    CHECK(fgrid_scrolls(f.grid));
    CHECK_EQ(f.scroll, 0);
    keys(app, "\x1b[<65;10;10M");
    CHECK_EQ(f.scroll, 1);
    keys(app, "\x1b[B");
    CHECK_EQ(f.scroll, 2);
    keys(app, "\x1b[6~");
    CHECK_EQ(f.scroll, 2 + f.grid.vis - 1);
    keys(app, "\x1b[F");
    CHECK_EQ(f.scroll, fgrid_max_first(f.grid));
    CHECK(!keys(app, "\x1b[<65;10;10M"));
    keys(app, "\x1b[H");
    CHECK_EQ(f.scroll, 0);
    size_t rh = fgrid_row_h(f.grid, 0);
    char b[96];
    snprintf(b, sizeof b, "\x1b[<0;5;%zuM\x1b[<32;5;%dM\x1b[<0;5;%dm", rh + 2, 2, 2);
    keys(app, b);
    CHECK_EQ(f.scroll, 1);
    CHECK(app->show_fleet);
    [app draw];
    const VTHit *more = hit_of(app, act_nav(NAV_PAGE_DOWN));
    CHECK(more != NULL);
    if (more) {
        CHECK(click(app, more->x, more->y));
        CHECK_EQ(f.scroll, 1 + f.grid.vis - 1);
    }
    keys(app, "\x1b[F");
    [app draw];
    size_t last = app->hosts.count - 1;
    const VTHit *card = hit_of(app, act_host(last));
    CHECK(card != NULL);
    if (card) {
        CHECK(click(app, card->x + 2, card->y + 1));
        CHECK(!app->show_fleet);
        CHECK_EQ(app->host_i, last);
    }
}

TEST(tui_narrow_window_too_short_for_every_box_scrolls_the_page) {
    VTTuiApp *app = fake_app(true);
    fake_panels(app);
    static const size_t fits[][2] = {{40, 80}, {50, 100}, {200, 55}, {120, 40}, {100, 30}};
    for (size_t i = 0; i < VT_ARRAY_LEN(fits); i++) {
        [app->scr resizeWidth:fits[i][0] height:fits[i][1]];
        [app draw];
        CHECK_EQ(app->vmax, 0);
        CHECK(!keys(app, "\x1b[H"));
        CHECK(!keys(app, "\x1b[1;2B"));
    }
    [app->scr resizeWidth:60 height:40];
    app->vscroll = 0;
    [app draw];
    CHECK(app->vmax > 0);
    CHECK_EQ(app->vpage, 39);
    char lb[1024];
    screen_row(app->scr, 39, lb);
    CHECK(strstr(lb, "▼") && !strstr(lb, "▲"));
    CHECK(keys(app, "\x1b[<65;5;3M"));
    CHECK_EQ(app->vscroll, 3);
    CHECK(keys(app, "\x1b[<64;5;3M"));
    CHECK_EQ(app->vscroll, 0);
    CHECK(!keys(app, "\x1b[<64;5;3M"));
    keys(app, "\x1b[F");
    CHECK_EQ(app->vscroll, app->vmax);
    [app draw];
    screen_row(app->scr, 39, lb);
    CHECK(strstr(lb, "▲") && !strstr(lb, "▼"));
    keys(app, "\x1b[H");
    CHECK_EQ(app->vscroll, 0);
    keys(app, "\x1b[1;2B");
    CHECK_EQ(app->vscroll, 1);
    keys(app, "\x1b[6;2~");
    CHECK_EQ(app->vscroll, 1 + 38 < app->vmax ? 1 + 38 : app->vmax);
    keys(app, "\x1b[H");
    [app draw];
    CHECK(!app->procs_on_screen);
    keys(app, "\x1b[B");
    CHECK_EQ(app->vscroll, 1);
    CHECK_EQ(app->pv->scroll, 0);
    keys(app, "\x1b[F");
    [app draw];
    CHECK(app->procs_on_screen);
    const VTHit *pr = hit_of(app, act_procs());
    CHECK(pr != NULL);
    if (pr) {
        char b[64];
        snprintf(b, sizeof b, "\x1b[<65;%zu;%zuM", pr->x + 3, pr->y + 2);
        CHECK(keys(app, b));
        CHECK_EQ(app->pv->scroll, 3);
        CHECK_EQ(app->vscroll, app->vmax);
    }
    keys(app, "\x1b[B");
    CHECK_EQ(app->pv->scroll, 4);
    keys(app, "\x1b[A\x1b[A\x1b[A\x1b[A");
    CHECK_EQ(app->pv->scroll, 0);
    CHECK_EQ(app->vscroll, app->vmax);
    keys(app, "\x1b[A");
    CHECK_EQ(app->vscroll, app->vmax - 1);
    keys(app, "\x1b[H");
    [app draw];
    CHECK(hit_of(app, act_key('m')) == NULL);
    VTTerminal *tm = [VTTerminal new];
    tm.fdIn = -1;
    tm.fdOut = -1;
    tm.mouse = NO;
    [tm enterTty:YES];
    CHECK(!VTTermMouseActive());
    [tm leave];
}

TEST(tui_dump_size_parsing) {
    size_t w, h;
    CHECK(VTParseDumpSize(@("120x40"), &w, &h) && w == 120 && h == 40);
    CHECK(VTParseDumpSize(@("0x0"), &w, &h) && w == 0 && h == 0);
    CHECK(VTParseDumpSize(@("+2_0x1__0"), &w, &h) && w == 20 && h == 10);
    static const char *bad[] = {"x", "99999x1", "80", "80x", "x24", "-1x5", "80x24x", "1x1001", "_1x1", "1_x1"};
    for (size_t i = 0; i < VT_ARRAY_LEN(bad); i++) CHECK(!VTParseDumpSize(@(bad[i]), &w, &h));
}

// ------------------------------------------------------------ fleet scrolling

TEST(fleet_reconnected_host_is_not_live_before_its_first_live_frame) {
    signal(SIGPIPE, SIG_IGN);
    VTFleet *f = [[VTFleet alloc] initWithHosts:@[ host(@"gpu-box", @"127.0.0.1:1") ]];
    VTFleetHost *h = f.hosts[0];
    fake_host(h, 'g');
    char buf[64];
    bool warn;
    CHECK_CSTR(fleet_state_label(h, buf, sizeof buf, &warn), "live");
    int fds[2];
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, fds) == 0);
    fleet_lost(h);
    fleet_established(h, fds[0]);
    const char *sl = fleet_state_label(h, buf, sizeof buf, &warn);
    CHECK(strcmp(sl, "live") != 0);
    CHECK(warn);
    uint8_t live[10] = {1, 0, 0, 0, 0, 0, 0, 0, 0, 0};
    fleet_on_live(h, live, 10);
    CHECK_CSTR(fleet_state_label(h, buf, sizeof buf, &warn), "live");
    [f close];
    close(fds[1]);
}

TEST(fleet_tries_every_address_of_a_host_not_only_the_first) {
    int lfd = socket(AF_INET, SOCK_STREAM, 0);
    struct sockaddr_in sa = {.sin_family = AF_INET, .sin_addr.s_addr = htonl(0x7f000001)};
    CHECK(bind(lfd, (struct sockaddr *)&sa, sizeof sa) == 0);
    CHECK(listen(lfd, 4) == 0);
    socklen_t sl = sizeof sa;
    getsockname(lfd, (struct sockaddr *)&sa, &sl);
    struct sockaddr_in6 sa6 = {.sin6_family = AF_INET6, .sin6_port = sa.sin_port};
    sa6.sin6_addr.s6_addr[15] = 1;
    VTFleet *f = [[VTFleet alloc] initWithHosts:@[ host(@"x", @"localhost:1") ]];
    f.isOpen = YES;
    VTFleetHost *h = f.hosts[0];
    h->n_addrs = 2;
    memset(h->addrs, 0, sizeof h->addrs);
    memcpy(&h->addrs[0], &sa6, sizeof sa6);
    h->lens[0] = sizeof sa6;
    h->fams[0] = AF_INET6;
    memcpy(&h->addrs[1], &sa, sizeof sa);
    h->lens[1] = sizeof sa;
    h->fams[1] = AF_INET;
    h->addr_i = 0;
    h->state = FS_CONNECTING;
    fleet_connect_next(h);
    uint64_t until = VTMonoNs() + 3000000000ull;
    while (!h->conn && h->state != FS_DOWN && VTMonoNs() < until) {
        struct pollfd pfds[FLEET_MAX_HOSTS];
        size_t n = [f pollFDs:pfds capacity:FLEET_MAX_HOSTS];
        if (n == 0) break;
        poll(pfds, (nfds_t)n, 100);
        [f handle:pfds count:n];
    }
    CHECK(h->conn != nil);
    CHECK_EQ(h->state, FS_LIVE);
    CHECK_EQ(h->addr_i, 1);
    [f close];
    close(lfd);
}

TEST(fleet_lookups_run_off_the_ui_thread_and_resolve_numeric_hosts) {
    VTFleet *f = [[VTFleet alloc] initWithHosts:@[ host(@"a", @"127.0.0.1:1"), host(@"b", @"127.0.0.1:2") ]];
    [f open];
    uint64_t until = VTMonoNs() + 5000000000ull;
    while ((f.hosts[0]->state != FS_DOWN || f.hosts[1]->state != FS_DOWN) && VTMonoNs() < until) {
        struct pollfd pfds[FLEET_MAX_HOSTS];
        size_t n = [f pollFDs:pfds capacity:FLEET_MAX_HOSTS];
        poll(pfds, (nfds_t)n, 20);
        [f handle:pfds count:n];
        [f tick];
    }
    CHECK_EQ(f.hosts[0]->state, FS_DOWN);
    CHECK(f.hosts[0]->res == NULL);
    f.hosts[1]->reconnect_at_ns = 1;
    [f tick];
    [f close];
    CHECK(f.hosts[1]->res == NULL);
}

TEST(fleet_scroll_math_every_host_reachable_cards_never_squeezed) {
    static const size_t sizes[][2] = {{40, 80}, {80, 24}, {120, 40}, {200, 60}, {50, 100}, {60, 40}, {100, 10}, {30, 5}};
    static const size_t ns[] = {1, 16, 40, 100};
    for (size_t ni = 0; ni < VT_ARRAY_LEN(ns); ni++)
        for (size_t si = 0; si < VT_ARRAY_LEN(sizes); si++) {
            size_t n = ns[ni], W = sizes[si][0], H = sizes[si][1];
            VTFGrid g0 = fleet_grid_for(W, H, n, 0);
            CHECK(g0.vis >= 1 && g0.vis <= g0.rows);
            CHECK(g0.rows * g0.cols >= n && (g0.rows - 1) * g0.cols < n);
            size_t sum = 0;
            for (size_t r = 0; r < g0.vis; r++) sum += fgrid_row_h(g0, r);
            CHECK_EQ(g0.avail, sum);
            if (fgrid_scrolls(g0)) {
                if (g0.avail >= FLEET_CARD_MIN) CHECK(fgrid_row_h(g0, g0.vis - 1) >= FLEET_CARD_MIN);
                CHECK(g0.footer);
                CHECK_EQ(fgrid_above(g0), 0);
                CHECK(fgrid_below(g0, n) > 0);
                VTFGrid ge = fleet_grid_for(W, H, n, 1 << 20);
                CHECK_EQ(ge.first, ge.rows - ge.vis);
                CHECK_EQ(fgrid_below(ge, n), 0);
                CHECK(fgrid_above(ge) > 0);
                for (size_t sc = 0; sc <= ge.first; sc++) {
                    VTFGrid g = fleet_grid_for(W, H, n, sc);
                    size_t end = (g.first + g.vis) * g.cols;
                    size_t shown = (n < end ? n : end) - g.first * g.cols;
                    CHECK_EQ(n, fgrid_above(g) + shown + fgrid_below(g, n));
                }
            } else {
                CHECK_EQ(fgrid_below(g0, n), 0);
                if (g0.avail >= FLEET_CARD_MIN * g0.rows) CHECK(fgrid_row_h(g0, g0.vis - 1) >= FLEET_CARD_MIN);
            }
        }
    CHECK(!fgrid_scrolls(fleet_grid_for(80, 24, 1, 0)));
    CHECK(!fgrid_scrolls(fleet_grid_for(200, 60, 16, 0)));
    VTFGrid g = fleet_grid_for(80, 24, 100, 0);
    CHECK_EQ(g.cols, 1);
    CHECK_EQ(g.vis, 4);
    CHECK_EQ(fleet_grid_for(80, 24, 100, 99).first, 96);
    CHECK_EQ(fleet_grid_for(200, 60, 100, 0).cols, 2);
}

TEST(fleet_scrolls_past_16_hosts_counts_only_when_there_is_more) {
    NSMutableArray *hosts = [NSMutableArray array];
    for (int i = 0; i < 100; i++) [hosts addObject:host([NSString stringWithFormat:@"h%d", i], @"/nonexistent")];
    static const size_t ns[] = {1, 16, 40, 100};
    static const size_t sizes[][2] = {{40, 80}, {80, 24}, {120, 40}, {200, 60}};
    char *lb = xmalloc(1600);
    VTHits *hits = xmalloc(sizeof *hits);
    for (size_t ni = 0; ni < VT_ARRAY_LEN(ns); ni++) {
        size_t n = ns[ni];
        VTFleet *f = [[VTFleet alloc] initWithHosts:[hosts subarrayWithRange:NSMakeRange(0, n)]];
        CHECK_EQ(f.extra, 0);
        for (size_t i = 0; i < n; i++) fake_host(f.hosts[i], i % 3 == 0 ? 'g' : i % 3 == 1 ? 'n' : 'x');
        VTScreen *s = [VTScreen new];
        for (size_t si = 0; si < VT_ARRAY_LEN(sizes); si++) {
            [s resizeWidth:sizes[si][0] height:sizes[si][1]];
            for (size_t sc = 0;; sc++) {
                f.scroll = sc;
                [s clear];
                s->clipped = 0;
                hits_clear(hits);
                [f draw:s status:"" length:0 hits:hits];
                CHECK_EQ(s->clipped, 0);
                VTFGrid g = f.grid;
                screen_row(s, s->h - 1, lb);
                CHECK_EQ(fgrid_above(g) > 0, strstr(lb, "▲") != NULL);
                CHECK_EQ(fgrid_below(g, n) > 0, strstr(lb, "▼") != NULL);
                CHECK(!strstr(lb, "not shown"));
                CHECK(act_eq(hits_at(hits, 1, 1), act_host(g.first * g.cols)));
                if (fgrid_below(g, n) > 0) CHECK(hits_has(hits, act_nav(NAV_PAGE_DOWN)));
                if (fgrid_above(g) > 0) CHECK(hits_has(hits, act_nav(NAV_PAGE_UP)));
                CHECK_EQ(strstr(lb, "f host view") != NULL, hits_has(hits, act_key('f')));
                if ((sc >= g.first && sc > 0) || !fgrid_scrolls(g)) break;
            }
            if (n == 100) CHECK(fgrid_scrolls(f.grid));
        }
    }
    free(hits);
    free(lb);
}

TEST(fleet_footer_counts_hosts_past_the_ones_it_can_show) {
    size_t n = FLEET_MAX_HOSTS + 4;
    NSMutableArray *hosts = [NSMutableArray array];
    for (size_t i = 0; i < n; i++) [hosts addObject:host(@"h", @"/nonexistent")];
    VTFleet *f = [[VTFleet alloc] initWithHosts:hosts];
    CHECK_EQ(f.extra, 4);
    VTScreen *s = screen(200, 60);
    [f draw:s status:"" length:0 hits:NULL];
    char *lb = xmalloc(1600);
    CHECK(strstr(screen_row(s, s->h - 1, lb), "+4 not shown") != NULL);
    free(lb);
}

// ------------------------------------------------------------ zig-fixes2

@interface VTFleet (FixesTest)
- (void)drain:(VTFleetHost *)h;
@end

TEST(tui_cut_text_keeps_what_fits_and_ends_a_cut_with_an_ellipsis) {
    // Zig sys "fmtCut keeps what fits and ends a cut text with an ellipsis"
    char b[11];
    CHECK(fmtcut(b, 10, "%s %d", "abc", 12) == 6 && !strcmp(b, "abc 12"));
    fmtcut(b, 10, "%s", "0123456789"); // exactly full
    CHECK(!strcmp(b, "0123456789"));
    fmtcut(b, 10, "%s", "0123456789a");
    CHECK(!strcmp(b, "0123456…"));
    // never inside a character: "é" (2 bytes) would straddle byte 7
    fmtcut(b, 10, "abcdef%s", "ééé");
    CHECK(!strcmp(b, "abcdef…"));
    fmtcut(b, 10, "%s", "€€€€");
    CHECK(!strcmp(b, "€€…"));
    char t[3];
    fmtcut(t, 2, "abc");
    CHECK(!strcmp(t, "a"));
}

TEST(tui_long_status_is_cut_with_an_ellipsis_not_dropped) {
    // regression (Z6/RC2): a status of 128+ bytes was emptied, so "cannot
    // connect to …" never showed for a long address
    VTTuiApp *app = fake_app(false);
    char addr[256], d[121];
    memset(d, 'd', 120);
    d[120] = 0;
    snprintf(addr, sizeof addr, "/private/var/folders/xy/%s/T/vitals-parity/host-unknown/vitals.sock", d);
    [app setStatus:"cannot connect to %s (%s); retrying in %ds (r now)", "nope", addr, 1];
    CHECK(app->status_len > 40 && !memcmp(app->status_msg, "cannot connect to nope (/private", 32));
    const char *tail = "retrying in 1s (r now)";
    CHECK(!strcmp(app->status_msg + app->status_len - strlen(tail), tail));
    char lng[901] = "";
    for (int i = 0; i < 300; i++) strcat(lng, "€");
    [app setStatus:"cannot connect to %s", lng];
    CHECK(app->status_len <= VT_STATUS_MAX && app->status_len > VT_STATUS_MAX - 6);
    CHECK(!strcmp(app->status_msg + app->status_len - 6, "€…"));
}

TEST(tui_leaving_btop_stops_process_and_sensor_requests) {
    // regression: want_procs was reset only when the btop view drew, so after
    // `b` (classic) or `j` (jobs) the TUI kept asking every interval
    VTTuiApp *app = fake_app(false);
    fake_panels(app);
    [app->scr resizeWidth:200 height:55];
    [app draw];
    CHECK(app->pv->want_procs && app->pv->want_sensors);
    app->style = STYLE_CLASSIC;
    [app draw];
    CHECK(!app->pv->want_procs && !app->pv->want_sensors);
    // the sort keys do nothing in the classic view
    int before = (int)app->pv->key;
    keys(app, "m");
    CHECK_EQ((int)app->pv->key, before);
    app->style = STYLE_BTOP;
    [app draw];
    CHECK(app->pv->want_procs);
    app->show_jobs = true;
    [app draw];
    CHECK(!app->pv->want_procs && !app->pv->want_sensors);
    app->show_jobs = false;
    // `o` hides the boxes
    app->panels_flip = true;
    [app draw];
    CHECK(!app->pv->want_procs && !app->pv->want_sensors);
    app->panels_flip = false;
    [app draw];
    CHECK(app->pv->want_procs);
    // too small to draw anything
    [app->scr resizeWidth:10 height:1];
    [app draw];
    CHECK(!app->pv->want_procs && !app->pv->want_sensors);
}

// One screen row as ASCII ('?' for anything else), for column checks.
static const char *ascii_row(VTScreen *s, size_t y, char *buf) {
    for (size_t x = 0; x < s->w; x++) {
        uint32_t ch = s->back[y * s->w + x].ch;
        buf[x] = ch < 128 ? (char)ch : '?';
    }
    buf[s->w] = 0;
    return buf;
}

TEST(tui_process_header_below_35_columns_lines_up_with_rows) {
    // regression: without the pid column the header drew its titles from
    // x = 0 and then wrote "Program" over them
    VTTuiApp *app = fake_app(false);
    fake_panels(app);
    const size_t ws[] = {22, 28, 30, 34, 36, 40, 60};
    for (size_t k = 0; k < sizeof ws / sizeof ws[0]; k++) {
        size_t w = ws[k];
        [app->scr resizeWidth:w height:12];
        [app->scr clear];
        btop_proc_box(app, (VTRect){0, 0, w, 12});
        char hb[128], rb[128];
        const char *head = ascii_row(app->scr, 1, hb), *row = ascii_row(app->scr, 2, rb);
        // fake_panels' first row: cpu 99.5, name sshd-session
        const char *hc = strstr(head, "Cpu%"), *rc = strstr(row, "99.5");
        CHECK(hc && rc && hc - head == rc - row);
        const char *hp = strstr(head, "Program"), *rp = strstr(row, "sshd-session");
        CHECK(hp && rp && hp - head == rp - row);
    }
}

// Connect h to a socket pair and hand it one frame (Zig feedHost).
static int feed_open(VTFleetHost *h) {
    int fds[2];
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, fds) == 0);
    fleet_established(h, fds[0]);
    return fds[1];
}

static void feed(VTFleet *f, VTFleetHost *h, int peer, char ty, const char *p) {
    size_t n = strlen(p);
    uint8_t hdr[5] = {(uint8_t)(n + 1), (uint8_t)((n + 1) >> 8), (uint8_t)((n + 1) >> 16), (uint8_t)((n + 1) >> 24), (uint8_t)ty};
    CHECK(write(peer, hdr, 5) == 5);
    CHECK(write(peer, p, n) == (ssize_t)n);
    if (!h->conn) return;
    CHECK([h->conn fill:1000] == 1);
    [f drain:h];
}

TEST(tui_fleet_top_process_name_cut_to_32_bytes_on_a_character_boundary) {
    // regression (Zig RC1): 32 characters could be more than 32 bytes
    VTFleet *f = [[VTFleet alloc] initWithHosts:@[ host(@"local", @"/x") ]];
    VTFleetHost *h = f.hosts[0];
    int peer = feed_open(h);
    struct {
        const char *unit;
        int n;
        const char *want_unit;
        int want_n;
        const char *tail;
    } cases[] = {
        {"Ä", 20, "Ä", 16, ""},          // 2-byte: 32 bytes exactly
        {"€", 20, "€", 10, ""},          // 3-byte: 30, not 33
        {"\U0001f600", 9, "\U0001f600", 8, ""},    // 4-byte: 32
        {"a", 40, "a", 32, ""},
        {"x", 31, "x", 31, "Ä"},              // a character straddling byte 32
        {"short Ä", 1, "short Ä", 1, ""},
    };
    for (size_t i = 0; i < sizeof cases / sizeof cases[0]; i++) {
        char name[256] = "", want[256] = "", p[512];
        for (int k = 0; k < cases[i].n; k++) strcat(name, cases[i].unit);
        strcat(name, cases[i].tail);
        for (int k = 0; k < cases[i].want_n; k++) strcat(want, cases[i].want_unit);
        snprintf(p, sizeof p, "sort=cpu\n\n1\troot\t50\t\t\t\t\t\t\t%s\t\n", name);
        feed(f, h, peer, 'P', p);
        CHECK(!strcmp(h->top_name, want));
    }
    close(peer);
}

TEST(tui_fleet_duplicates_do_not_depend_on_which_info_frame_arrives_first) {
    // regression (Zig RC3): the later entry's info arriving first left both shown
    const int orders[4][3] = {{0, 1, 2}, {1, 0, 2}, {2, 1, 0}, {1, 2, 0}};
    const char *names[] = {"host=MacBookPro\n", "host=MacBookPro\n", "host=gpu-box\n"};
    for (int o = 0; o < 4; o++) {
        VTFleet *f = [[VTFleet alloc] initWithHosts:@[ host(@"local", @"/x"), host(@"mac", @"/y"), host(@"other", @"/z") ]];
        int peers[3];
        for (int i = 0; i < 3; i++) peers[i] = feed_open(f.hosts[i]);
        for (int k = 0; k < 3; k++) {
            int i = orders[o][k];
            feed(f, f.hosts[i], peers[i], 'I', names[i]);
        }
        CHECK(!f.hosts[0]->dup && f.hosts[1]->dup && !f.hosts[2]->dup);
        CHECK(f.hosts[1]->conn == nil);
        [f close];
        for (int i = 0; i < 3; i++) close(peers[i]);
    }
}
