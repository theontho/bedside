/* TUI: term, graph, theme, btop plan and drawing, classic layout, fleet
 * and jobs view (ports of the tests in tui/btop/graph/term/btheme/fleet/
 * jobsview.zig). */
#include <fcntl.h>
#include <math.h>
#include <stdlib.h>
#include <unistd.h>

#include "btheme.h"
#include "btop.h"
#include "fleet.h"
#include "graph.h"
#include "series.h"
#include "term.h"
#include "test.h"
#include "tui_app.h"

static bool screen_has(const screen_t *s, const char *needle) {
    char *line = xmalloc(s->w * 4 + 1);
    bool found = false;
    for (size_t y = 0; y < s->h && !found; y++) {
        size_t n = 0;
        for (size_t x = 0; x < s->w; x++) n += utf8_put(line + n, s->back[y * s->w + x].ch);
        line[n] = 0;
        if (strstr(line, needle)) found = true;
    }
    free(line);
    return found;
}

/* ------------------------------------------------------------ term */

TEST(tui_screen_diff_only_writes_changes) {
    screen_t s = {0};
    scr_resize(&s, 10, 2);
    scr_clear(&s);
    scr_text(&s, 0, 0, "hello", st_bold(), 10);
    int fd = open("/dev/null", O_WRONLY);
    size_t first = scr_flush(&s, fd);
    CHECK(first > 20);
    scr_clear(&s);
    scr_text(&s, 0, 0, "hello", st_bold(), 10);
    CHECK_EQ(scr_flush(&s, fd), 0);
    scr_put(&s, 9, 1, 0x2588, st_fgc(C_RED));
    size_t third = scr_flush(&s, fd);
    CHECK(third > 0 && third < 30);
    close(fd);
    scr_free(&s);
}

TEST(tui_256_colour_mapping_and_sgr) {
    CHECK_EQ(to256(0, 0, 0), 16);
    CHECK_EQ(to256(255, 255, 255), 231);
    CHECK_EQ(to256(255, 0, 0), 196);
    CHECK_EQ(to256(0, 255, 0), 46);
    CHECK_EQ(to256(128, 128, 128), 244);
    char buf[64];
    size_t n = 0;
    color_mode_t saved = color_mode;
    color_mode = CM_TRUECOLOR;
    scr_sgr(buf, &n, (style_t){ink_rgb(1, 2, 3), ink_idx(236), true, false});
    buf[n] = 0;
    CHECK_STR(buf, "\x1b[0;1;38;2;1;2;3;48;5;236m");
    n = 0;
    color_mode = CM_X256;
    scr_sgr(buf, &n, st_ink(ink_rgb(255, 0, 0)));
    buf[n] = 0;
    CHECK_STR(buf, "\x1b[0;38;5;196m");
    n = 0;
    scr_sgr(buf, &n, st_fgc(C_RED));
    buf[n] = 0;
    CHECK_STR(buf, "\x1b[0;31m");
    n = 0;
    color_mode = CM_TRUECOLOR;
    scr_sgr(buf, &n, (style_t){ink_rgb(255, 255, 255), ink_rgb(255, 255, 255), true, true});
    CHECK(n <= MAX_SGR);
    color_mode = saved;
}

TEST(tui_utf8_invalid_bytes_never_overrun) {
    screen_t s = {0};
    scr_resize(&s, 8, 1);
    scr_clear(&s);
    /* a truncated 3-byte sequence and a stray continuation byte */
    const char bad[] = "ab\xe2\x80" "c\x80";
    size_t n = scr_textn(&s, 0, 0, bad, sizeof bad - 1, st_plain(), 8);
    CHECK(n <= 8);
    CHECK_EQ(s.clipped, 0);
    CHECK_EQ(ulen("…"), 1);
    scr_free(&s);
}

/* ------------------------------------------------------------ graph */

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
    ink_t g0 = grad_at(default_grad, 0), g1 = grad_at(default_grad, 1), gm = grad_at(default_grad, 0.5);
    CHECK(ink_g(g0) > ink_r(g0));
    CHECK(ink_r(g1) > ink_g(g1));
    CHECK(ink_r(gm) > 0xc0 && ink_g(gm) >= 0xc0);
    CHECK_EQ(grad_at(default_grad, 0.5001), gm);
    CHECK_EQ(g0, ink_rgb(0x77, 0xca, 0x9b));
    CHECK_EQ(gm, ink_rgb(0xcb, 0xc0, 0x6c));
    CHECK_EQ(grad_at(default_grad, -3), g0);
    CHECK_EQ(grad_at(default_grad, 7), g1);
    CHECK_EQ(grad_at(default_grad, NAN), g1); /* Zig clamp: @min(NaN, 1) = 1 */
}

TEST(tui_graph_draws_inside_its_box) {
    screen_t s = {0};
    scr_resize(&s, 10, 6);
    scr_clear(&s);
    const float vals[] = {0, 25, 50, 100, NAN, 75};
    src_t src = src_slice(vals, 6);
    gopts_t o = gopts();
    graph_draw(&s, 2, 1, 3, 2, &src, &o);
    gopts_t od = gopts();
    od.down = true;
    od.by_value = true;
    graph_draw(&s, 2, 3, 3, 2, &src, &od);
    CHECK_EQ(s.clipped, 0);
    CHECK_EQ(s.back[2 * 10 + 2].ch, graph_cell(0, 2, false));
    CHECK_EQ(s.back[1 * 10 + 2].ch, ' ');
    CHECK_EQ(s.back[2 * 10 + 3].ch, graph_cell(4, 4, false));
    CHECK_EQ(s.back[1 * 10 + 3].ch, graph_cell(0, 4, false));
    CHECK_EQ(s.back[3 * 10 + 2].ch, graph_cell(0, 2, true));
    CHECK_EQ(s.back[0].ch, ' ');
    CHECK_EQ(s.back[1 * 10 + 5].ch, ' ');
    mopts_t mo = mopts();
    graph_meter(&s, 0, 5, 10, 40, &mo);
    CHECK_EQ(s.clipped, 0);
    CHECK_EQ(ink_kind(s.back[5 * 10 + 3].st.fg), INK_RGB);
    scr_free(&s);
}

TEST(tui_zoom_source_resamples_the_whole_window) {
    const float z[] = {1, 2, 3, 4, 5, 6, 7, 8};
    src_t s = src_zoom(z, 8);
    CHECK(src_at(&s, 4, 0) == 2);
    CHECK(src_at(&s, 4, 3) == 8);
    CHECK(src_at(&s, 16, 0) == 1);
    CHECK(src_at(&s, 16, 15) == 8);
    src_t none = src_none();
    CHECK(isnan(src_at(&none, 4, 0)));
}

TEST(tui_hist_ring_wraps) {
    hist_t h;
    memset(&h, 0, sizeof h);
    for (int i = 0; i < 700; i++) hist_push(&h, i);
    CHECK_EQ(h.len, HIST_N);
    CHECK(hist_at(&h, HIST_N, HIST_N - 1) == 699);
    CHECK(hist_at(&h, HIST_N, 0) == 700 - HIST_N);
    hist_push(&h, nil());
    CHECK(isnan(hist_at(&h, HIST_N, HIST_N - 1)));
}

/* ------------------------------------------------------------ theme */

TEST(tui_theme_colours_hex_grey_decimal) {
    ink_t k;
    CHECK(btheme_parse_color("#2d353b", 7, &k) && k == ink_rgb(0x2d, 0x35, 0x3b));
    CHECK(btheme_parse_color("#60", 3, &k) && k == ink_rgb(0x60, 0x60, 0x60));
    CHECK(btheme_parse_color("10 20 30", 8, &k) && k == ink_rgb(10, 20, 30));
    CHECK(!btheme_parse_color("", 0, &k));
    CHECK(!btheme_parse_color("#zz", 3, &k));
}

TEST(tui_theme_file_overrides_default) {
    theme_t t = default_theme;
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
    btheme_parse_theme(&t, text, sizeof text - 1);
    CHECK_EQ(t.main_bg, ink_rgb(0x2d, 0x35, 0x3b));
    CHECK_EQ(t.cpu_box, ink_rgb(0xd6, 0x99, 0xb6));
    CHECK_EQ(t.cpu.m, ink_rgb(0x7f, 0xbb, 0xb3));
    CHECK_EQ(t.temp.m, ink_rgb(0x80, 0x80, 0x80));
    CHECK_EQ(t.used.s, t.used.e);
    CHECK_EQ(t.net_box, default_theme.net_box);
}

TEST(tui_btop_conf_options) {
    bopts_t o = bopts_default();
    const char text[] = "color_theme = \"current\"\n"
                        "theme_background = false\n"
                        "rounded_corners = true\n"
                        "cpu_single_graph = false\n"
                        "show_coretemp = false\n"
                        "net_sync = true\n"
                        "update_ms = 1500\n";
    const char *name = btheme_parse_conf(&o, text, sizeof text - 1);
    CHECK(name && !strcmp(name, "current"));
    CHECK(!o.background && o.rounded && !o.coretemp && o.net_sync);
    CHECK_EQ(o.update_ms, 1500);
}

/* ------------------------------------------------------------ btop plan */

TEST(tui_plan_boxes_tile_the_screen) {
    static const size_t sizes[][2] = {{200, 55}, {160, 50}, {120, 40}, {80, 30}, {40, 60}, {60, 40}, {40, 24}};
    static const bool hp[][2] = {{true, true}, {false, true}, {false, false}};
    static unsigned char cover[200 * 60];
    for (size_t si = 0; si < ARRAY_LEN(sizes); si++)
        for (size_t k = 0; k < 3; k++) {
            size_t W = sizes[si][0], H = sizes[si][1];
            bplan_t p = btop_plan(W, H, hp[k][0], hp[k][1]);
            memset(cover, 0, sizeof cover);
            rect_t rs[6] = {p.cpu, p.mem, p.disks, p.net, p.gpu, p.power};
            for (size_t i = 0; i < 6; i++) {
                rect_t r = rs[i];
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
    CHECK_EQ(btop_plan(160, 50, true, true).kind, K_WIDE);
    CHECK_EQ(btop_plan(120, 40, true, true).kind, K_MEDIUM);
    CHECK_EQ(btop_plan(80, 30, true, true).kind, K_NARROW);
    bplan_t n = btop_plan(60, 40, true, true);
    CHECK(n.gpu.h > 0 && n.power.h > 0 && n.disks.h > 0);
    CHECK_EQ(btop_plan(100, 5, false, true).kind, K_TICKER);
}

TEST(tui_formatting) {
    char b[32];
    CHECK_STR(rate_str(b, sizeof b, 1.21 * 1048576), "1.21 MiB/s");
    CHECK_STR(rate_str(b, sizeof b, 512), "512 B/s");
    CHECK_STR(mbps(b, sizeof b, 1.25e6), "10.0 Mbps");
    CHECK_STR(uptime_str(b, sizeof b, 7 * 86400 + 15 * 3600 + 28 * 60 + 5), "up 7d 15:28");
    CHECK_STR(uptime_str(b, sizeof b, 300), "up 00:05");
    CHECK_STR(rate_str(b, sizeof b, nice_rate(9.54 * 1048576)), "10.0 MiB/s");
    CHECK_STR(rate_str(b, sizeof b, nice_rate(0)), "1.00 KiB/s");
    CHECK_STR(rate_str(b, sizeof b, nice_rate(300 * 1024)), "500 KiB/s");
    CHECK_STR(rate_str(b, sizeof b, nice_rate(650 * 1024)), "1.00 MiB/s");
    /* Zig bufPrint failure gives "" rather than a truncated string */
    char tiny[4];
    CHECK_STR(fmtb(tiny, sizeof tiny, "%s", "toolong"), "");
    CHECK_STR(zd(2.5, 0), "3");
    CHECK_STR(zd(0.125, 2), "0.13");
    CHECK_STR(zdw(7, 0, 3, '>'), "  7");
}

TEST(tui_stacked_graph_colours_by_majority_segment) {
    screen_t s = {0};
    scr_resize(&s, 4, 2);
    scr_clear(&s);
    static const float a[8] = {10, 10, 10, 10, 10, 10, 10, 10};
    static const float b[8] = {40, 40, 40, 40, 40, 40, 40, 40};
    static const float c[8] = {50, 50, 50, 50, 50, 50, 50, 50};
    const ink_t inks[3] = {ink_rgb(1, 0, 0), ink_rgb(2, 0, 0), ink_rgb(3, 0, 0)};
    src_t srcs[3] = {src_zoom(a, 8), src_zoom(b, 8), src_zoom(c, 8)};
    btop_stacked_graph(&s, (rect_t){0, 0, 4, 2}, srcs, 3, inks, 100);
    CHECK_EQ(s.clipped, 0);
    CHECK_EQ(s.back[4].st.fg, inks[1]);
    CHECK_EQ(s.back[0].st.fg, inks[2]);
    CHECK_EQ(s.back[0].ch, graph_cell(4, 4, false));
    scr_free(&s);
}

/* ------------------------------------------------------------ app fixtures */

static config_t test_cfg;

static app_t *fake_app(bool mac) {
    app_t *app = xcalloc(1, sizeof *app);
    memset(&test_cfg, 0, sizeof test_cfg);
    test_cfg.interval = 1;
    app_init(app, &test_cfg);
    app_add_host(app, "local", "/nonexistent");
    static const char *fixed[] = {"cpu",          "load1",         "load5",          "load15",       "cpu.mhz",     "t.cpu",
                                  "mem.total",    "mem.used",      "mem.avail",      "mem.cache",    "mem.free",    "mem.app",
                                  "mem.wired",    "mem.comp",      "swap.total",     "swap.used",    "g0.u",        "g0.mem",
                                  "g0.memt",      "g0.t",          "g0.pw",          "p.pkg",        "d.nvme0n1.u", "d.nvme0n1.r",
                                  "d.nvme0n1.w",  "d.sda.u",       "d.sda.r",        "d.sda.w",      "fs.root.used", "fs.root.size",
                                  "fs.models.used", "fs.models.size", "n.eno1.rx",   "n.eno1.tx",    "n.eno1.rxtot", "n.eno1.txtot"};
    size_t nf = ARRAY_LEN(fixed), ncores = mac ? 10 : 12;
    dir_reset(&app->dir, nf + ncores);
    for (size_t i = 0; i < nf + ncores; i++) {
        char nb[32];
        const char *nm = fixed[i < nf ? i : 0];
        if (i >= nf) nm = (snprintf(nb, sizeof nb, "c.%zu", i - nf), nb);
        dir_set(&app->dir, i, nm, strlen(nm), 1);
        app->dir.vals[i] = (int64_t)(10 + (i * 37) % 90);
    }
    dir_index(&app->dir);
    tracks_sync(&app->tracks, &app->dir);
    const char *info =
        mac ? "host=mac\nos=macos\njobs=1\ncpu=Apple M1 Pro\ncores=10\ncores.e=2\nboot=1700000000\ngpu.m0=Apple M1 Pro GPU\n"
              "if.eno1=ether\naddr.eno1=192.168.1.5\n"
            : "host=gpu-box\nos=linux\njobs=1\ncpu=Ryzen 5 5600X 6-Core\ncores=12\nboot=1700000000\ngpu.g0=RTX 3090\n"
              "if.eno1=ether\naddr.eno1=192.168.1.5\nfs.root.dev=nvme0n1\nfs.models.dev=sda\n";
    info_set(&app->info, info, strlen(info));
    look_t l = look_dir(&app->dir);
    for (size_t i = 0; i < 700; i++) {
        hist_push(&app->h_cpu, (double)(i % 100));
        hist_push(&app->h_rx, (double)((i * 7919) % 5000000));
        hist_push(&app->h_tx, (double)((i * 104729) % 800000));
        tracks_push(&app->tracks, &l);
    }
    app->style = STYLE_BTOP;
    app->have_data = true;
    return app;
}

static void free_app(app_t *app) {
    app_free(app);
    free(app);
}

TEST(tui_btop_writes_stay_inside_boxes_at_every_size) {
    static const size_t sizes[][2] = {{200, 55}, {160, 50}, {120, 40}, {80, 30}, {40, 60},  {60, 40}, {100, 24},
                                      {150, 24}, {200, 10}, {160, 12}, {120, 16}, {100, 8}, {60, 20},  {48, 6},
                                      {24, 50},  {34, 40},  {16, 30},  {30, 12},  {120, 4}, {80, 3},   {20, 2}};
    for (int mac = 0; mac < 2; mac++) {
        app_t *app = fake_app(mac);
        for (size_t si = 0; si < ARRAY_LEN(sizes); si++) {
            size_t W = sizes[si][0], H = sizes[si][1];
            scr_resize(&app->scr, W, H);
            scr_clear(&app->scr);
            app->scr.clipped = 0;
            btop_draw(app);
            if (app->scr.clipped) fprintf(stderr, "  clipped at %zux%zu mac=%d: %zu\n", W, H, mac, app->scr.clipped);
            CHECK_EQ(app->scr.clipped, 0);
            uint32_t want = W < BARE_BELOW && H >= 6 && btop_plan(W, H, false, true).kind == K_NARROW ? 0x2500 : 0x256D;
            if (H >= 6) CHECK_EQ(app->scr.back[0].ch, want);
            if (H >= 6 && W >= BARE_BELOW) CHECK(app->scr.back[(H - 1) * W].ch != ' ');
        }
        /* classic view at the same sizes */
        app->style = STYLE_CLASSIC;
        for (size_t si = 0; si < ARRAY_LEN(sizes); si++) {
            scr_resize(&app->scr, sizes[si][0], sizes[si][1]);
            scr_clear(&app->scr);
            app_draw(app);
        }
        free_app(app);
    }
}

TEST(tui_btop_boxes_do_not_move_when_values_change) {
    app_t *app = fake_app(false);
    scr_resize(&app->scr, 160, 50);
    static bool first[160 * 50];
    for (size_t fr = 0; fr < 12; fr++) {
        for (size_t i = 0; i < app->dir.n; i++)
            app->dir.vals[i] = (i + fr) % 5 == 0 ? MISSING : (int64_t)(5 + (i * 13 + fr * 29) % 95);
        scr_clear(&app->scr);
        app->scr.clipped = 0;
        btop_draw(app);
        CHECK_EQ(app->scr.clipped, 0);
        size_t moved = 0;
        for (size_t i = 0; i < 160 * 50; i++) {
            uint32_t ch = app->scr.back[i].ch;
            bool corner = ch == 0x256D || ch == 0x256F;
            if (fr == 0) first[i] = corner;
            else moved += first[i] != corner;
        }
        CHECK_EQ(moved, 0);
    }
    free_app(app);
}

TEST(tui_before_data_every_view_says_loading) {
    app_t *app = fake_app(false);
    scr_resize(&app->scr, 120, 40);
    app->have_data = false;
    for (int sty = 0; sty < 2; sty++)
        for (int jobs = 0; jobs < 2; jobs++)
            for (int conning = 1; conning >= 0; conning--) {
                app->style = sty ? STYLE_CLASSIC : STYLE_BTOP;
                app->show_jobs = jobs;
                app->connecting = conning;
                app->has_conn = !conning;
                conn_init(&app->conn, -1);
                app->jobs.have = false;
                app->connect_ns = mono_ns();
                scr_clear(&app->scr);
                app->scr.clipped = 0;
                app_draw(app);
                CHECK_EQ(app->scr.clipped, 0);
                CHECK(screen_has(&app->scr, conning ? "connecting to local" : "loading…"));
                CHECK(!screen_has(&app->scr, "no agent-coord jobs running"));
                CHECK(!screen_has(&app->scr, "n/a"));
                app->has_conn = false;
            }
    app->has_conn = true;
    conn_init(&app->conn, -1);
    app->connecting = false;
    app->show_jobs = false;
    app->connect_ns = mono_ns() - 11000000000ull;
    scr_clear(&app->scr);
    app_draw(app);
    CHECK(screen_has(&app->scr, "still waiting for data from local"));
    app->has_conn = false;
    free_app(app);
}

TEST(tui_host_switch_never_shows_old_hosts_data) {
    app_t *app = fake_app(false);
    app_add_host(app, "nas", "/nonexistent");
    scr_resize(&app->scr, 160, 50);
    app->loaded = 0;
    const char js[] = "{\"live\":[{\"label\":\"train-on-A\",\"lease\":\"L1\"}],\"done\":[]}";
    jobs_on_jobs(&app->jobs, (const uint8_t *)js, sizeof js - 1);
    app->has_conn = true;
    conn_init(&app->conn, -1);
    for (int sty = 0; sty < 2; sty++)
        for (int jobs = 0; jobs < 2; jobs++) {
            app->style = sty ? STYLE_CLASSIC : STYLE_BTOP;
            app->show_jobs = jobs;
            app->host_i = 1;
            int64_t since;
            CHECK_EQ(app_switch_state(app, &since), 0);
            scr_clear(&app->scr);
            app_draw(app);
            CHECK(!screen_has(&app->scr, "gpu-box"));
            CHECK(!screen_has(&app->scr, "train-on-A"));
            CHECK(!screen_has(&app->scr, "Ryzen"));
            CHECK(screen_has(&app->scr, "loading…"));
            CHECK(screen_has(&app->scr, "nas"));
            app->host_i = 0;
            CHECK_EQ(app_switch_state(app, &since), 1);
            scr_clear(&app->scr);
            app_draw(app);
            CHECK(screen_has(&app->scr, "gpu-box"));
            CHECK(screen_has(&app->scr, "cached 0s ago"));
            if (jobs) CHECK(screen_has(&app->scr, "train-on-A"));
            buf_t b = {0};
            buf_i64(&b, now_s());
            buf_u16(&b, (uint16_t)app->dir.n);
            for (size_t i = 0; i < app->dir.n; i++)
                buf_i32(&b, app->dir.vals[i] == MISSING ? PROTO_NONE : (int32_t)app->dir.vals[i]);
            app_on_live(app, b.p, b.len);
            buf_free(&b);
            buf_t again = {0};
            buf_bytes(&again, app->jobs.raw.p, app->jobs.raw.len);
            jobs_on_jobs(&app->jobs, again.p, again.len);
            buf_free(&again);
            scr_clear(&app->scr);
            app_draw(app);
            CHECK(!screen_has(&app->scr, "cached"));
        }
    app->has_conn = false;
    free_app(app);
}

/* ------------------------------------------------------------ classic layout */

static size_t meas_frame;
static size_t fluct_measure(void *ctx, size_t gh, size_t *out) {
    static const size_t a[4] = {10, 10, 5, 5}, b[4] = {10, 9, 5, 5};
    const size_t *src = meas_frame % 2 == 0 ? a : b;
    for (size_t i = 0; i < 4; i++) out[i] = src[i] + gh;
    return 4;
}

TEST(tui_layout_stays_put_when_panel_heights_fluctuate) {
    layout_t l;
    memset(&l, 0, sizeof l);
    size_t h[16];
    layout_key_t key = {160, 50, 0, 4, 0, 0};
    meas_frame = 0;
    layout_plan(&l, key, 50, 2, fluct_measure, NULL, h);
    uint8_t side0[4];
    memcpy(side0, l.side, 4);
    size_t gh0 = l.gh;
    meas_frame = 1;
    layout_t fresh;
    memset(&fresh, 0, sizeof fresh);
    layout_plan(&fresh, key, 50, 2, fluct_measure, NULL, h);
    CHECK(memcmp(side0, fresh.side, 4) != 0);
    for (size_t i = 0; i < 20; i++) {
        meas_frame = i;
        layout_plan(&l, key, 50, 2, fluct_measure, NULL, h);
        CHECK(memcmp(side0, l.side, 4) == 0);
        CHECK_EQ(l.gh, gh0);
    }
    layout_plan(&l, key, 2 + 15 + 2 * gh0 - 2, 2, fluct_measure, NULL, h);
    CHECK(memcmp(side0, l.side, 4) == 0);
    CHECK(l.gh < gh0);
    layout_key_t k2 = {100, 50, 0, 4, 0, 0};
    layout_plan(&l, k2, 50, 2, fluct_measure, NULL, h);
    CHECK_EQ(l.key.w, 100);
}

/* ------------------------------------------------------------ fleet */

static void fake_host(fleet_t *f, size_t i, char kind) {
    fhost_t *h = &f->hosts[i];
    if (kind == 'x') {
        h->state = FS_DOWN;
        h->reconnect_at_ns = mono_ns() + 4000000000ull;
        return;
    }
    static const char *names[] = {"cpu",      "load1",   "t.cpu", "mem.total", "mem.used", "mem.free", "mem.app",
                                  "mem.wired", "mem.comp", "mem.cache", "g0.u",   "g0.mem",   "g0.memt",  "g0.t",
                                  "g0.pw",    "g0.pl",   "p.pkg", "d.nvme0n1.u", "n.eno1.rx", "n.eno1.tx"};
    dir_reset(&h->dir, ARRAY_LEN(names));
    for (size_t k = 0; k < ARRAY_LEN(names); k++) {
        dir_set(&h->dir, k, names[k], strlen(names[k]), 1);
        h->dir.vals[k] = (int64_t)(5 + (k * 37) % 90);
    }
    dir_index(&h->dir);
    h->dir.vals[3] = 64000;
    const char *info = kind == 'g' ? "host=gpu-box\ncpu=Ryzen 5 5600X 6-Core\ngpu.g0=RTX 3090\nif.eno1=ether\ninterval=1\n"
                                   : "host=nas\ncpu=Ryzen 3 PRO 5350GE\nif.eno1=ether\n";
    info_set(&h->info, info, strlen(info));
    h->have = true;
    h->state = FS_LIVE;
    h->last_frame_ns = mono_ns();
    for (int k = 0; k < 300; k++) fleet_push_hist(h);
}

TEST(tui_fleet_writes_stay_inside_the_screen) {
    host_t hosts[4] = {{"local", "/nonexistent"}, {"gpu-box", "127.0.0.1:1"}, {"nas", "127.0.0.1:2"}, {"away", "127.0.0.1:3"}};
    fleet_t *f = fleet_new(hosts, 4);
    fake_host(f, 0, 'g');
    fake_host(f, 1, 'g');
    const char i1[] = "host=gpu-box2\ngpu.g0=RTX 3090\n";
    info_set(&f->hosts[1].info, i1, sizeof i1 - 1);
    fake_host(f, 2, 'n');
    fake_host(f, 3, 'x');
    screen_t s = {0};
    static const size_t sizes[][2] = {{200, 55}, {120, 40}, {80, 24}, {40, 60}, {60, 40},
                                      {30, 20},  {20, 5},   {160, 12}, {100, 10}, {16, 2}};
    for (size_t si = 0; si < ARRAY_LEN(sizes); si++) {
        scr_resize(&s, sizes[si][0], sizes[si][1]);
        scr_clear(&s);
        s.clipped = 0;
        fleet_draw(f, &s, "", 0);
        if (s.clipped) fprintf(stderr, "  fleet clipped at %zux%zu: %zu\n", sizes[si][0], sizes[si][1], s.clipped);
        CHECK_EQ(s.clipped, 0);
    }
    scr_resize(&s, 120, 40);
    scr_clear(&s);
    fleet_draw(f, &s, "", 0);
    CHECK(screen_has(&s, "unreachable, retrying in"));
    CHECK(screen_has(&s, "4 hosts"));
    scr_free(&s);
    fleet_free(f);
}

TEST(tui_fleet_hides_duplicate_host_names) {
    host_t hosts[2] = {{"local", "/x"}, {"mac", "/y"}};
    fleet_t *f = fleet_new(hosts, 2);
    const char inf[] = "host=MacBookPro\n";
    info_set(&f->hosts[0].info, inf, sizeof inf - 1);
    info_set(&f->hosts[1].info, inf, sizeof inf - 1);
    fleet_mark_dup(f, &f->hosts[1]);
    CHECK(!f->hosts[0].dup && f->hosts[1].dup);
    fleet_free(f);
}

/* ------------------------------------------------------------ jobs view */

TEST(tui_jobs_untracked_host_says_so) {
    screen_t s = {0};
    scr_resize(&s, 100, 6);
    jobsview_t v;
    jobs_init(&v);
    v.have = true;
    scr_clear(&s);
    jobs_draw(&v, &s, "mac", true, 0);
    CHECK(screen_has(&s, "does not track agent-coord jobs"));
    CHECK(!screen_has(&s, "no agent-coord jobs running"));
    scr_clear(&s);
    jobs_draw(&v, &s, "mac", true, -1);
    CHECK(screen_has(&s, "loading"));
    scr_clear(&s);
    jobs_draw(&v, &s, "gpu-box", true, 1);
    CHECK(screen_has(&s, "no agent-coord jobs running"));
    jobs_free(&v);
    scr_free(&s);
}

TEST(tui_jobs_hostile_values_do_not_crash) {
    /* values that panic Zig 4b59f09 (negative spark, huge wall/end) */
    const char js[] = "{\"live\":[{\"label\":\"x\",\"lease\":\"L1\",\"wall\":1e300,\"spark\":[-5,1e308,null],"
                      "\"cores\":-1,\"mem\":1e300}],"
                      "\"done\":[{\"label\":\"y\",\"end\":1e300,\"wall\":-1e300}]}";
    screen_t s = {0};
    scr_resize(&s, 120, 10);
    jobsview_t v;
    jobs_init(&v);
    jobs_on_jobs(&v, (const uint8_t *)js, sizeof js - 1);
    scr_clear(&s);
    jobs_draw(&v, &s, "gpu-box", true, 1);
    CHECK_EQ(s.clipped, 0);
    CHECK(screen_has(&s, "running 1"));
    /* a bad answer keeps the previous rows */
    jobs_on_jobs(&v, (const uint8_t *)"{\"live\":[", 9);
    scr_clear(&s);
    jobs_draw(&v, &s, "gpu-box", true, 1);
    CHECK(screen_has(&s, "running 1"));
    jobs_free(&v);
    scr_free(&s);
}

TEST(tui_ucut_cuts_labels_on_codepoint_boundaries) {
    CHECK_EQ(ucut("abc", 3, 2), 2);
    CHECK_EQ(ucut("\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac", 9, 2), 6);
    CHECK_EQ(ucut("\xe2\x82\xac", 3, 9), 3);
    CHECK_EQ(ucut("a\xe2\x82", 3, 3), 1);
}

TEST(tui_privacy_modes_hide_names_then_hardware) {
    app_t *app = fake_app(false);
    static const size_t sizes[][2] = {{200, 55}, {120, 40}, {60, 40}, {160, 12}};
    for (int sty = 0; sty < 2; sty++) {
        app->style = sty ? STYLE_CLASSIC : STYLE_BTOP;
        for (size_t k = 0; k < ARRAY_LEN(sizes); k++) {
            scr_resize(&app->scr, sizes[k][0], sizes[k][1]);
            app->layout.valid = false;
            for (uint8_t lvl = 0; lvl < 3; lvl++) {
                g_privacy = lvl;
                scr_clear(&app->scr);
                app_draw(app);
                if (lvl == 0 && !sty && sizes[k][0] == 200) {
                    CHECK(screen_has(&app->scr, "gpu-box"));
                    CHECK(screen_has(&app->scr, "Ryzen"));
                }
                if (lvl >= 1) {
                    CHECK(!screen_has(&app->scr, "gpu-box"));
                    CHECK(!screen_has(&app->scr, "192.168"));
                }
                if (lvl >= 2) {
                    CHECK(!screen_has(&app->scr, "Ryzen"));
                    CHECK(!screen_has(&app->scr, "RTX"));
                    CHECK(!screen_has(&app->scr, "models"));
                    CHECK(!screen_has(&app->scr, "nvme"));
                }
                if (sizes[k][0] == 200 && sizes[k][1] == 55)
                    CHECK(screen_has(&app->scr, lvl == 0 ? "p privacy ·" : lvl == 1 ? "p privacy:names" : "p privacy:all"));
            }
        }
    }
    /* the loading messages mask the host too */
    g_privacy = 1;
    app->have_data = false;
    app->connecting = true;
    scr_resize(&app->scr, 120, 40);
    scr_clear(&app->scr);
    app_draw(app);
    CHECK(screen_has(&app->scr, "connecting to host 1"));
    CHECK(!screen_has(&app->scr, "connecting to local"));
    g_privacy = 0;
    free_app(app);
}

TEST(tui_jobs_title_follows_host_by_columns) {
    screen_t s = {0};
    scr_resize(&s, 40, 5);
    jobsview_t v;
    jobs_init(&v);
    scr_clear(&s);
    jobs_draw(&v, &s, "h\xc3\xb6st", true, 1);
    CHECK_EQ(s.back[4].ch, ' ');
    CHECK_EQ(s.back[5].ch, 0xB7);
    jobs_free(&v);
    scr_free(&s);
}

/* ------------------------------------------------------------ SIGPIPE */

#include <signal.h>
#include <sys/socket.h>

#include "proto.h"

/* regression (Z1): the TUI died of SIGPIPE when the daemon closed first;
 * with SIGPIPE ignored the write fails and the connection counts as lost */
TEST(conn_send_to_a_closed_daemon_marks_the_connection_lost) {
    signal(SIGPIPE, SIG_IGN);
    int fds[2];
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, fds) == 0);
    close(fds[1]);
    conn_t c = {.fd = fds[0]};
    CHECK(conn_send(&c, "\x01\x00\x00\x00i", 5) != 0);
    CHECK(c.broken);
    close(fds[0]);
}
