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
        [f draw:s status:"" length:0];
        if (s->clipped) fprintf(stderr, "  fleet clipped at %zux%zu: %zu\n", sizes[si][0], sizes[si][1], s->clipped);
        CHECK_EQ(s->clipped, 0);
    }
    [s resizeWidth:120 height:40];
    [s clear];
    [f draw:s status:"" length:0];
    CHECK([s contains:@"unreachable, retrying in"]);
    CHECK([s contains:@"4 hosts"]);
    CHECK([s contains:@"gpu-box2"]);
    CHECK([s contains:@"Ryzen"]);
    vt_privacy = 2;
    [s clear];
    [f draw:s status:"" length:0];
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
    [f markDup:f.hosts[1]];
    CHECK(!f.hosts[0]->dup && f.hosts[1]->dup);
}

// ------------------------------------------------------------ jobs view

TEST(tui_jobs_untracked_host_says_so) {
    VTScreen *s = screen(100, 6);
    VTJobsView *v = [VTJobsView new];
    const char js[] = "{\"live\":[],\"done\":[]}";
    [v onJobs:(const uint8_t *)js length:sizeof js - 1];
    [v draw:s host:"mac" connected:YES tracked:0];
    CHECK([s contains:@"does not track agent-coord jobs"]);
    CHECK(![s contains:@"no agent-coord jobs running"]);
    [s clear];
    [v draw:s host:"mac" connected:YES tracked:-1];
    CHECK([s contains:@"loading"]);
    [s clear];
    [v draw:s host:"gpu-box" connected:YES tracked:1];
    CHECK([s contains:@"no agent-coord jobs running"]);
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
