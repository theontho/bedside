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
    h->live_seen = true;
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
        fleet_draw(f, &s, "", 0, NULL);
        if (s.clipped) fprintf(stderr, "  fleet clipped at %zux%zu: %zu\n", sizes[si][0], sizes[si][1], s.clipped);
        CHECK_EQ(s.clipped, 0);
    }
    scr_resize(&s, 120, 40);
    scr_clear(&s);
    fleet_draw(f, &s, "", 0, NULL);
    CHECK(screen_has(&s, "unreachable, retrying in"));
    CHECK(screen_has(&s, "4 hosts"));
    scr_free(&s);
    fleet_free(f);
}

TEST(tui_fleet_hides_duplicate_host_names) {
    host_t hosts[2] = {{"local", "/x"}, {"mac", "/y"}};
    fleet_t *f = fleet_new(hosts, 2);
    const char inf[] = "host=mac\n";
    info_set(&f->hosts[0].info, inf, sizeof inf - 1);
    info_set(&f->hosts[1].info, inf, sizeof inf - 1);
    fleet_mark_dups(f);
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
    CHECK(screen_has(&s, "does not track agent-coord jobs (an older version)"));
    CHECK(!screen_has(&s, "no agent-coord jobs running"));
    v.off = true;
    scr_clear(&s);
    jobs_draw(&v, &s, "mac", true, 0);
    CHECK(screen_has(&s, "job tracking is off on this host"));
    v.off = false;
    scr_clear(&s);
    jobs_draw(&v, &s, "mac", true, -1);
    CHECK(screen_has(&s, "loading"));
    scr_clear(&s);
    jobs_draw(&v, &s, "gpu-box", true, 1);
    CHECK(screen_has(&s, "no agent-coord jobs running"));
    /* no state.json: agent-coord is not installed (an answer without the key: found) */
    const char na[] = "{\"live\":[],\"done\":[],\"agent_coord\":false}";
    jobs_on_jobs(&v, (const uint8_t *)na, sizeof na - 1);
    scr_clear(&s);
    jobs_draw(&v, &s, "gpu-box", true, 1);
    CHECK(screen_has(&s, "agent-coord not found on this host"));
    CHECK(!screen_has(&s, "no agent-coord jobs running"));
    const char old[] = "{\"live\":[],\"done\":[]}";
    jobs_on_jobs(&v, (const uint8_t *)old, sizeof old - 1);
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

TEST(tui_privacy_2_shows_the_tailnet_traffic_as_vpn) {
    app_t *app = fake_app(false);
    /* add a tailnet interface beside eno1 */
    size_t n = app->dir.n;
    char **names = xcalloc(n + 2, sizeof *names);
    for (size_t i = 0; i < n; i++) names[i] = xstrdup(app->dir.names[i].p);
    names[n] = xstrdup("n.tailscale0.rx");
    names[n + 1] = xstrdup("n.tailscale0.tx");
    dir_reset(&app->dir, n + 2);
    for (size_t i = 0; i < n + 2; i++) {
        dir_set(&app->dir, i, names[i], strlen(names[i]), 1);
        app->dir.vals[i] = (int64_t)(10 + (i * 37) % 90);
        free(names[i]);
    }
    free(names);
    dir_index(&app->dir);
    tracks_sync(&app->tracks, &app->dir);
    const char *info = "host=gpu-box\nos=linux\njobs=1\ncpu=Ryzen 5 5600X 6-Core\ncores=12\nboot=1700000000\ngpu.g0=RTX 3090\n"
                       "if.eno1=ether\naddr.eno1=192.168.1.5\nfs.root.dev=nvme0n1\nfs.models.dev=sda\nif.tailscale0=tailscale\n";
    info_set(&app->info, info, strlen(info));
    scr_resize(&app->scr, 200, 55);
    for (int sty = 0; sty < 2; sty++) {
        app->style = sty ? STYLE_CLASSIC : STYLE_BTOP;
        app->layout.valid = false;
        for (uint8_t lvl = 0; lvl < 3; lvl++) {
            g_privacy = lvl;
            scr_clear(&app->scr);
            app_draw(app);
            CHECK(screen_has(&app->scr, "tailscale") == (lvl < 2));
            CHECK(screen_has(&app->scr, "vpn ▼") == (lvl >= 2));
        }
    }
    g_privacy = 0;
    free_app(app);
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

#include "net.h"
#include "proto.h"

/* regression (Z1): the TUI died of SIGPIPE when the daemon closed first;
 * with SIGPIPE ignored the write fails and the connection counts as lost */
TEST(conn_send_to_a_closed_daemon_marks_the_connection_lost) {
#ifndef _WIN32
    signal(SIGPIPE, SIG_IGN);
#endif
    vsock_t fds[2];
    CHECK(sock_pair(fds) == 0);
    sock_close(fds[1]);
    conn_t c = {.fd = fds[0]};
    /* On Windows loopback TCP, the first small send after peer close can
     * still be buffered locally before RST arrives; loop briefly to trigger it. */
    int rc = 0;
    for (int i = 0; i < 64 && rc == 0; i++) {
        rc = conn_send(&c, "\x01\x00\x00\x00i", 5);
        if (rc == 0) sleep_ms(5);
    }
    CHECK(rc != 0);
    CHECK(c.broken);
    sock_close(fds[0]);
}

/* ------------------------------------------------------------ panels, input, scrolling
 * (ports of the btop.zig, panels.zig, tui.zig, term.zig and fleet.zig tests
 * for the process and sensors boxes, mouse, keys and scrolling) */

#ifndef _WIN32
#include <sys/un.h>
#include <netinet/in.h>
#endif

static void fake_panels(app_t *app) {
    char cur[INFO_CAP + 1], ib[INFO_CAP + 64];
    memcpy(cur, app->info.buf, app->info.len);
    for (size_t i = 0; i < app->info.len; i++)
        if (!cur[i]) cur[i] = '\n';
    cur[app->info.len] = 0;
    snprintf(ib, sizeof ib, "%sprocs=cpu,mem,disk,energy\nsensors=1\n", cur);
    info_set(&app->info, ib, strlen(ib));
    buf_t pb = {0};
    buf_cstr(&pb, "sort=cpu\nkeys=cpu,mem,disk,energy\nenergy=est\nprocs=412\nunreadable=37\nwindow=2.00\n\n");
    for (int i = 0; i < 60; i++)
        buf_printf(&pb, "%d\tsecretuser\t%d.5\t%d\t%d\t%d\t-\t-\t%d.25\tsshd-session\t/usr/sbin/sshd-session --token=hunter2 -D\n",
                   1000 + i, 99 - i, (60 - i) * 1048576, i * 4096, i * 512, i % 7);
    pv_on_procs(&app->pv, pb.p, pb.len);
    buf_free(&pb);
    const char *sens =
        "t=1\n\ncpu\tk10temp Tctl\tC\t71.50\t95\ncpu\tk10temp Tccd1\tC\t68.00\ngpu\tRTX 3090 temperature\tC\t55\n"
        "drives\tnvme0 Composite\tC\t41.85\t84.85\n"
        "board\tgigabyte_wmi temp1\tC\t38\nfans\tnct6798 fan2\trpm\t1203\t2400\nvoltage\tnct6798 in0\tV\t1.218\n"
        "power\tCPU package\tW\t45.20\n"
        "battery\tCharge\t%\t80\t100\nbattery\tState\t\tcharging\nbattery\tTime to full\tmin\t75\nother\tacpitz temp1\tC\t16.80\n";
    pv_on_sensors(&app->pv, (const uint8_t *)sens, strlen(sens));
}

static const char *screen_row(const screen_t *s, size_t y, char *buf) {
    size_t n = 0;
    for (size_t x = 0; x < s->w; x++) n += utf8_put(buf + n, s->back[y * s->w + x].ch);
    buf[n] = 0;
    return buf;
}

static bool keys(app_t *app, const char *k) { return app_on_keys(app, (const uint8_t *)k, strlen(k)); }

static bool click(app_t *app, size_t x, size_t y) {
    char b[64];
    snprintf(b, sizeof b, "\x1b[<0;%zu;%zuM", x + 1, y + 1);
    bool changed = keys(app, b);
    snprintf(b, sizeof b, "\x1b[<0;%zu;%zum", x + 1, y + 1);
    changed = keys(app, b) || changed;
    app_draw(app);
    return changed;
}

static const hit_t *hit_of(const app_t *app, act_t a) {
    for (size_t i = 0; i < app->hits.n; i++)
        if (act_eq(app->hits.items[i].act, a)) return &app->hits.items[i];
    return NULL;
}

TEST(tui_plan_with_panels_tiles_the_screen_both_ways_of_o) {
    static const size_t sizes[][2] = {{200, 55}, {160, 50}, {120, 40}, {80, 30}, {40, 60}, {60, 40}, {40, 24}};
    static unsigned char cover[200 * 60];
    bplan_opts_t os[3] = {{false, true, true, true, false}, {false, false, true, false, false}, {false, true, false, true, false}};
    for (size_t si = 0; si < ARRAY_LEN(sizes); si++)
        for (size_t k = 0; k < 3; k++)
            for (int flip = 0; flip < 2; flip++) {
                size_t W = sizes[si][0], H = sizes[si][1];
                bplan_opts_t o = os[k];
                o.flip = flip;
                bplan_t p = btop_plan_with(W, H, o);
                memset(cover, 0, sizeof cover);
                rect_t rs[8] = {p.cpu, p.mem, p.disks, p.net, p.gpu, p.power, p.procs, p.sensors};
                for (size_t i = 0; i < 8; i++) {
                    rect_t r = rs[i];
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
    bplan_opts_t all = {false, true, true, true, false};
    CHECK(btop_plan_with(60, 40, all).procs.h >= 6);
    bplan_t sp = btop_plan_with(200, 14, all);
    CHECK(sp.procs.h > 0 && sp.sensors.h > 0);
}

TEST(tui_btop_with_panels_writes_stay_inside_at_every_size_and_scroll) {
    static const size_t sizes[][2] = {{200, 55}, {160, 50}, {120, 40}, {80, 30}, {40, 60},  {60, 40}, {100, 24},
                                      {150, 24}, {200, 10}, {160, 12}, {120, 16}, {100, 8}, {60, 20},  {48, 6},
                                      {24, 50},  {34, 40},  {16, 30},  {30, 12},  {120, 4}, {80, 3},   {20, 2}};
    for (int mac = 0; mac < 2; mac++)
        for (int pmode = 0; pmode < 3; pmode++) {
            app_t *app = fake_app(mac);
            if (pmode > 0) fake_panels(app);
            app->panels_flip = pmode == 2;
            for (size_t si = 0; si < ARRAY_LEN(sizes); si++) {
                size_t W = sizes[si][0], H = sizes[si][1];
                scr_resize(&app->scr, W, H);
                app->vscroll = 0;
                bool seen_procs = false, seen_sensors = false;
                for (;;) {
                    scr_clear(&app->scr);
                    app->scr.clipped = 0;
                    btop_draw(app);
                    if (app->scr.clipped)
                        fprintf(stderr, "  clipped at %zux%zu mac=%d panels=%d scroll=%zu: %zu\n", W, H, mac, pmode,
                                app->vscroll, app->scr.clipped);
                    CHECK_EQ(app->scr.clipped, 0);
                    uint32_t want = W < BARE_BELOW && H >= 6 && btop_plan(W, H, false, true).kind == K_NARROW ? 0x2500 : 0x256D;
                    if (H >= 6 && app->vscroll == 0) CHECK_EQ(app->scr.back[0].ch, want);
                    if (H >= 6 && W >= BARE_BELOW) CHECK(app->scr.back[(H - 1) * W].ch != ' ');
                    seen_procs = seen_procs || screen_has(&app->scr, "sshd-session");
                    seen_sensors = seen_sensors || screen_has(&app->scr, "cpu");
                    if (app->vscroll >= app->vmax) break;
                    app->vscroll = app->vscroll + 3 < app->vmax ? app->vscroll + 3 : app->vmax;
                }
                bplan_opts_t o = {false, true, pv_supports_procs(&app->info), pv_supports_sensors(&app->info), app->panels_flip};
                bplan_t p = btop_plan_with(W, H, o);
                if (p.procs.h >= 4 && p.procs.w >= 30) CHECK(seen_procs);
                if (p.sensors.h >= 3 && p.sensors.w >= 24) CHECK(seen_sensors);
            }
            free_app(app);
        }
}

TEST(tui_process_box_sort_keys_scrolling_only_offered_keys) {
    app_t *app = fake_app(false);
    fake_panels(app);
    scr_resize(&app->scr, 200, 55);
    scr_clear(&app->scr);
    btop_draw(app);
    CHECK(app->pv.want_procs && app->pv.want_sensors);
    CHECK(screen_has(&app->scr, "c cpu"));
    CHECK(screen_has(&app->scr, "e energy"));
    CHECK(!screen_has(&app->scr, "n net"));
    CHECK(screen_has(&app->scr, "W est"));
    CHECK(screen_has(&app->scr, "37 other users"));
    CHECK(screen_has(&app->scr, "↑↓ 1-"));
    CHECK(pv_on_key(&app->pv, 'm', &app->info));
    CHECK(!pv_on_key(&app->pv, 'n', &app->info));
    CHECK_EQ(app->pv.key, PK_MEM);
    pv_scroll_by(&app->pv, 5);
    CHECK_EQ(app->pv.scroll, 5);
    pv_scroll_by(&app->pv, -100);
    CHECK_EQ(app->pv.scroll, 0);
    pv_scroll_by(&app->pv, 10000);
    CHECK(app->pv.scroll + app->pv.visible <= 412);
    scr_clear(&app->scr);
    app->scr.clipped = 0;
    btop_draw(app);
    CHECK_EQ(app->scr.clipped, 0);
    free_app(app);
}

TEST(tui_classic_view_does_not_ask_for_panels) {
    app_t *app = fake_app(true);
    fake_panels(app);
    app->style = STYLE_CLASSIC;
    scr_resize(&app->scr, 200, 55);
    app->pv.want_procs = app->pv.want_sensors = false;
    scr_clear(&app->scr);
    app_draw(app);
    CHECK(!app->pv.want_procs && !app->pv.want_sensors);
    free_app(app);
}

TEST(tui_privacy_hides_process_owners_command_lines_then_names) {
    app_t *app = fake_app(false);
    fake_panels(app);
    static const size_t sizes[][2] = {{200, 55}, {120, 40}, {60, 40}, {160, 12}};
    for (int sty = 0; sty < 2; sty++) {
        app->style = sty ? STYLE_CLASSIC : STYLE_BTOP;
        for (size_t k = 0; k < ARRAY_LEN(sizes); k++) {
            scr_resize(&app->scr, sizes[k][0], sizes[k][1]);
            for (uint8_t lvl = 0; lvl < 3; lvl++) {
                g_privacy = lvl;
                scr_clear(&app->scr);
                app_draw(app);
                if (lvl == 0 && !sty && sizes[k][0] == 200) {
                    CHECK(screen_has(&app->scr, "secretus"));
                    CHECK(screen_has(&app->scr, "--token"));
                }
                if (lvl >= 1) {
                    CHECK(!screen_has(&app->scr, "secretus"));
                    CHECK(!screen_has(&app->scr, "--token"));
                }
                if (lvl >= 2) {
                    CHECK(!screen_has(&app->scr, "sshd"));
                    CHECK(!screen_has(&app->scr, "nvme"));
                    CHECK(!screen_has(&app->scr, "RTX"));
                }
            }
        }
    }
    g_privacy = 0;
    free_app(app);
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
    info_t info = {0};
    info_set(&info, "host=x\nprocs=cpu,mem,disk,energy\n", 32);
    pview_t *st = xcalloc(1, sizeof *st);
    pv_init(st);
    CHECK(pv_on_key(st, 'm', &info));
    CHECK_EQ(st->key, PK_MEM);
    CHECK(!pv_on_key(st, 'n', &info));
    CHECK_EQ(st->key, PK_MEM);
    CHECK(!pv_on_key(st, 'x', &info));
    info_set(&info, "host=x\n", 7);
    CHECK(!pv_on_key(st, 'c', &info));
    CHECK(!pv_supports_procs(&info) && !pv_supports_sensors(&info));
    pv_free(st);
    free(st);
    info_set(&info, "", 0);
}

TEST(panels_requests_reach_only_daemons_that_offer_them) {
    vsock_t fds[2];
    CHECK(sock_pair(fds) == 0);
    conn_t cn, peer;
    conn_init(&cn, fds[0]);
    conn_init(&peer, fds[1]);
    pview_t *st = xcalloc(1, sizeof *st);
    pv_init(st);
    st->want_procs = st->want_sensors = true;
    info_t info = {0};
    info_set(&info, "host=x\nproto=1\n", 15);
    pv_maybe_request(st, &cn, &info, 1);
    vpollfd_t pfd = {fds[1], POLLIN, 0};
    CHECK_EQ(sock_poll(&pfd, 1, 50), 0);
    const char *ni = "host=x\nprocs=cpu,mem,disk,energy\nsensors=1\n";
    info_set(&info, ni, strlen(ni));
    pv_on_key(st, 'm', &info);
    pv_maybe_request(st, &cn, &info, 1);
    uint8_t ty;
    const uint8_t *p;
    size_t n;
    CHECK_EQ(conn_fill(&peer, 500), 1);
    CHECK_EQ(conn_poll(&peer, &ty, &p, &n), 1);
    CHECK_EQ(ty, 'p');
    CHECK_EQ(p[0], PK_MEM);
    CHECK((p[1] | p[2] << 8) >= 40);
    if (conn_poll(&peer, &ty, &p, &n) != 1) {
        conn_fill(&peer, 500);
        CHECK_EQ(conn_poll(&peer, &ty, &p, &n), 1);
    }
    CHECK_EQ(ty, 'n');
    buf_t b = {0};
    size_t at = frame_begin(&b, 'P');
    buf_cstr(&b, "sort=mem\nkeys=cpu,mem\nprocs=2\nwindow=2.00\n\n7\troot\t1.5\t4096\t-\t-\t-\t-\t-\tinit\t/sbin/init\n");
    frame_end(&b, at);
    at = frame_begin(&b, 'N');
    buf_cstr(&b, "t=1\n\nfans\tFan 1\trpm\t1200\t5000\n");
    frame_end(&b, at);
    conn_send(&peer, b.p, b.len);
    buf_free(&b);
    int got = 0;
    while (got < 2 && conn_fill(&cn, 500) == 1)
        while (conn_poll(&cn, &ty, &p, &n) == 1) {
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
    pv_maybe_request(st, &cn, &info, 2);
    CHECK_EQ(sock_poll(&pfd, 1, 50), 0);
    pv_free(st);
    free(st);
    info_set(&info, "", 0);
    conn_close(&cn);
    conn_close(&peer);
}

static size_t read_all_now(int fd, char *buf, size_t cap) {
    ssize_t n = read(fd, buf, cap - 1);
    buf[n < 0 ? 0 : n] = 0;
    return n < 0 ? 0 : (size_t)n;
}

TEST(term_mouse_on_only_on_a_terminal_always_off_on_leave) {
    int fds[2];
#ifdef _WIN32
    CHECK(_pipe(fds, 4096, O_BIN) == 0);
#else
    CHECK(pipe(fds) == 0);
#endif
    char buf[256];
    term_t tm = {.fd_in = -1, .fd_out = fds[1], .mouse = true};
    term_enter_tty(&tm, true);
    read_all_now(fds[0], buf, sizeof buf);
    CHECK_STR(buf, SCREEN_ON MOUSE_ON);
    term_leave(&tm);
    read_all_now(fds[0], buf, sizeof buf);
    CHECK_STR(buf, MOUSE_OFF SCREEN_OFF);
    CHECK(strstr(buf, "\x1b[?1000l") && strstr(buf, "\x1b[?1002l") && strstr(buf, "\x1b[?1006l"));
    term_leave(&tm); /* a second leave writes nothing */
    term_enter_tty(&tm, true);
    read_all_now(fds[0], buf, sizeof buf);
    CHECK_STR(buf, SCREEN_ON MOUSE_ON);
    term_leave(&tm);
    read_all_now(fds[0], buf, sizeof buf);
    CHECK_STR(buf, MOUSE_OFF SCREEN_OFF);
    term_enter_tty(&tm, false);
    term_leave(&tm);
    read_all_now(fds[0], buf, sizeof buf);
    CHECK_STR(buf, SCREEN_ON SCREEN_OFF);
    tm.mouse = false;
    term_enter_tty(&tm, true);
    term_leave(&tm);
    read_all_now(fds[0], buf, sizeof buf);
    CHECK_STR(buf, SCREEN_ON SCREEN_OFF);
    close(fds[0]);
    close(fds[1]);
}

TEST(tui_hint_line_clickable_hints_pinned_scroll_counts) {
    screen_t s = {0};
    scr_resize(&s, 30, 1);
    scr_clear(&s);
    hits_t hits;
    hits_clear(&hits);
    hint_t segs[4] = {{.t = "q quits"},
                      {.t = "b classic", .act = act_key('b')},
                      {.t = "p privacy", .act = act_key('p')},
                      {.t = "▼ 5 more", .act = act_nav(NAV_PAGE_DOWN)}};
    hint_line(&s, 0, 30, segs, 4, 3, &hits);
    char lb[256];
    screen_row(&s, 0, lb);
    size_t ll = strlen(lb), tl = strlen("▼ 5 more");
    CHECK(ll >= tl && !strcmp(lb + ll - tl, "▼ 5 more"));
    CHECK(!strncmp(lb, "q quits · b classic   ▼", strlen("q quits · b classic   ▼")));
    CHECK(!hits_has(&hits, act_key('p')));
    CHECK(act_eq(hits_at(&hits, 10, 0), act_key('b')));
    CHECK(act_eq(hits_at(&hits, 29, 0), act_nav(NAV_PAGE_DOWN)));
    CHECK_EQ(hits_at(&hits, 0, 0).kind, ACT_NONE);
    hits_t h2;
    hits_clear(&h2);
    h2.dy = 10;
    h2.clip_h = 5;
    CHECK(hits_add(&h2, 0, 8, 10, 4, act_procs()));
    CHECK(!hits_add(&h2, 0, 20, 10, 4, act_key('c')));
    CHECK_EQ(h2.n, 1);
    CHECK_EQ(hits_at(&h2, 3, 1).kind, ACT_PROCS);
    CHECK_EQ(hits_at(&h2, 3, 2).kind, ACT_NONE);
    scr_free(&s);
}

static keyev_t pk(const char *s) { return parse_key((const uint8_t *)s, strlen(s)); }
static keyev_t pkn(const char *s, size_t n) { return parse_key((const uint8_t *)s, n); }

TEST(tui_escape_sequences_are_parsed_whole) {
    CHECK_EQ(pk("\x1bOQ").final, 'Q');
    CHECK_EQ(pk("\x1bOQq").len, 3);
    keyev_t sr = pk("\x1b[1;2Cx");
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
    app_t *app = fake_app(false);
    app_add_host(app, "two", "/nonexistent-2");
    app_add_host(app, "five", "/nonexistent-5");
    uint8_t priv0 = g_privacy;
    static const char *seqs[] = {"\x1bOP", "\x1bOQ", "\x1bOS", "\x1b[1;2C", "\x1b[1;5C", "\x1b[15~", "\x1b[2~", "\x1b[1;2D"};
    for (size_t i = 0; i < ARRAY_LEN(seqs); i++) {
        keys(app, seqs[i]);
        CHECK_EQ(g_privacy, priv0);
        CHECK(!tui_quit_requested());
        CHECK_EQ(app->host_i, 0);
        CHECK_EQ(app->mode, M_LIVE);
        CHECK(!app->net_sync);
    }
    keys(app, "\x1b[1;");
    keys(app, "2Q");
    CHECK(!tui_quit_requested());
    CHECK_EQ(g_privacy, priv0);
    keys(app, "\x1b[D");
    CHECK_EQ(app->mode, M_H1);
    app->mode = M_LIVE;
    keys(app, "\x1bOD");
    CHECK_EQ(app->mode, M_H1);
    keys(app, "q");
    CHECK(tui_quit_requested());
    tui_quit_reset();
    free_app(app);
}

TEST(tui_after_a_reconnect_the_status_says_so_until_data_arrives) {
    app_t *app = fake_app(false);
    char *dir = test_tmpdir("stall");
    char path[200];
#ifdef _WIN32
    snprintf(path, sizeof path, "\\\\.\\pipe\\vitals-c-test-stall-%d", (int)getpid());
    win_pipe_server_t *srv = NULL;
    vsock_t notify = VSOCK_INVALID;
    CHECK_EQ(win_pipe_listen(path, &srv, &notify), 0);
#else
    snprintf(path, sizeof path, "%s/s.sock", dir);
    int lfd = socket(AF_UNIX, SOCK_STREAM, 0);
    struct sockaddr_un sa = {.sun_family = AF_UNIX};
    CHECK((size_t)snprintf(sa.sun_path, sizeof sa.sun_path, "%s", path) < sizeof sa.sun_path);
    CHECK(bind(lfd, (struct sockaddr *)&sa, sizeof sa) == 0);
    CHECK(listen(lfd, 4) == 0);
#endif
    free(app->hosts[0].addr);
    app->hosts[0].addr = xstrdup(path);
    app->loaded = 0;
    app->have_data = true;
    app_conn_lost(app, "went silent");
    app_connect_host(app);
    CHECK(app->has_conn);
    CHECK(memmem(app->status_msg, app->status_len, "waiting for data", 16) != NULL);
    uint8_t lb[10] = {0};
    int64_t t = 1800000000;
    memcpy(lb, &t, 8);
    app_on_live(app, lb, 10);
    CHECK_EQ(app->status_len, 0);
    app_set_status(app, "x");
    app->loaded = 1;
    app_connect_host(app);
    CHECK_EQ(app->status_len, 0);
#ifdef _WIN32
    win_pipe_server_free(srv);
#else
    close(lfd);
#endif
    free_app(app);
    test_rmtree(dir);
    free(dir);
}

TEST(tui_scrolling_back_stops_at_the_longest_retention) {
    app_t *app = fake_app(false);
    test_cfg.tiers = tiers_default();
    app->mode = M_MO1;
    for (int i = 0; i < 1000; i++) keys(app, "h");
    CHECK_EQ(app->offset, test_cfg.tiers.m15.retention);
    keys(app, "l");
    CHECK(app->offset < test_cfg.tiers.m15.retention);
    for (int i = 0; i < 1000; i++) keys(app, "l");
    CHECK_EQ(app->offset, 0);
    free_app(app);
}

static bool mouse_is(keyev_t k, mev_t ev, uint8_t b, size_t x, size_t y) {
    return k.kind == KEY_MOUSE && k.m.ev == ev && k.m.button == b && k.m.x == x && k.m.y == y;
}

TEST(tui_mouse_reports_sgr_and_legacy_releases_big_coordinates_split_reads) {
    keyev_t p = pk("\x1b[<0;12;5Mq");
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
    for (size_t i = 0; i < ARRAY_LEN(bad); i++) {
        keyev_t r = pk(bad[i]);
        CHECK_EQ(r.kind, KEY_IGNORED);
        CHECK_EQ(r.len, strlen(bad[i]));
    }
    CHECK_EQ(pk("\x1b[<0;12").kind, KEY_INCOMPLETE);
    const char x[] = {0x1b, '[', 'M', 32, 32 + 10, 32 + 5, 'z'};
    keyev_t xk = pkn(x, 7);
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
    app_t *app = fake_app(false);
    app_add_host(app, "two", "/nonexistent-2");
    uint8_t priv0 = g_privacy;
    scr_resize(&app->scr, 120, 40);
    app_draw(app);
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
    CHECK_EQ(g_privacy, priv0);
    CHECK_EQ(app->host_i, 0);
    keys(app, "\x1b");
    CHECK_EQ(app->key_pend_len, 1);
    app->key_pend_ns -= 2 * ESC_JOIN_NS;
    keys(app, "p");
    CHECK_EQ(g_privacy, (priv0 + 1) % 3);
    g_privacy = priv0;
    free_app(app);
}

TEST(tui_clicks_sort_tags_footer_keys_nothing_else_drags_do_not_click) {
    app_t *app = fake_app(true);
    fake_panels(app);
    uint8_t priv0 = g_privacy;
    scr_resize(&app->scr, 200, 55);
    app_draw(app);
    const hit_t *m = hit_of(app, act_key('m'));
    CHECK(m != NULL);
    if (!m) return;
    CHECK(m->y < app->scr.h - 1);
    CHECK(click(app, m->x + 1, m->y));
    CHECK_EQ(app->pv.key, PK_MEM);
    const hit_t *ph0 = hit_of(app, act_key('p'));
    CHECK(ph0 != NULL);
    if (!ph0) return;
    hit_t ph = *ph0;
    CHECK_EQ(ph.y, app->scr.h - 1);
    CHECK(click(app, ph.x, ph.y));
    CHECK_EQ(g_privacy, (priv0 + 1) % 3);
    const hit_t *bh0 = hit_of(app, act_key('b'));
    CHECK(bh0 != NULL);
    if (!bh0) return;
    hit_t bh = *bh0;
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
    CHECK(!click(app, 0, app->scr.h - 1));
    CHECK(!tui_quit_requested());
    CHECK(!click(app, app->scr.w / 2, app->scr.h / 2));
    const hit_t *bh2 = hit_of(app, act_key('b'));
    CHECK(bh2 != NULL);
    if (bh2) {
        snprintf(b, sizeof b, "\x1b[<2;%zu;%zuM\x1b[<2;%zu;%zum", bh2->x + 1, bh2->y + 1, bh2->x + 1, bh2->y + 1);
        keys(app, b);
        CHECK_EQ(app->style, STYLE_CLASSIC);
    }
    g_privacy = priv0;
    free_app(app);
}

TEST(tui_fleet_click_on_a_card_opens_that_host_wheel_and_keys_scroll_by_rows) {
    app_t *app = fake_app(false);
    char names[30][16];
    for (int i = 1; i < 30; i++) {
        snprintf(names[i], sizeof names[i], "h%d", i);
        app_add_host(app, names[i], "/nonexistent-h");
    }
    fleet_t *f = fleet_new(app->hosts, app->nhosts);
    app->fleet = f;
    app->show_fleet = true;
    scr_resize(&app->scr, 80, 24);
    app_draw(app);
    CHECK(fgrid_scrolls(f->grid));
    CHECK_EQ(f->scroll, 0);
    keys(app, "\x1b[<65;10;10M");
    CHECK_EQ(f->scroll, 1);
    keys(app, "\x1b[B");
    CHECK_EQ(f->scroll, 2);
    keys(app, "\x1b[6~");
    CHECK_EQ(f->scroll, 2 + f->grid.vis - 1);
    keys(app, "\x1b[F");
    CHECK_EQ(f->scroll, fgrid_max_first(f->grid));
    CHECK(!keys(app, "\x1b[<65;10;10M"));
    keys(app, "\x1b[H");
    CHECK_EQ(f->scroll, 0);
    size_t rh = fgrid_row_h(f->grid, 0);
    char b[96];
    snprintf(b, sizeof b, "\x1b[<0;5;%zuM\x1b[<32;5;%dM\x1b[<0;5;%dm", rh + 2, 2, 2);
    keys(app, b);
    CHECK_EQ(f->scroll, 1);
    CHECK(app->show_fleet);
    app_draw(app);
    const hit_t *more = hit_of(app, act_nav(NAV_PAGE_DOWN));
    CHECK(more != NULL);
    if (more) {
        CHECK(click(app, more->x, more->y));
        CHECK_EQ(f->scroll, 1 + f->grid.vis - 1);
    }
    keys(app, "\x1b[F");
    app_draw(app);
    size_t last = app->nhosts - 1;
    const hit_t *card = hit_of(app, act_host(last));
    CHECK(card != NULL);
    if (card) {
        CHECK(click(app, card->x + 2, card->y + 1));
        CHECK(!app->show_fleet);
        CHECK_EQ(app->host_i, last);
    }
    free_app(app);
}

TEST(tui_narrow_window_too_short_for_every_box_scrolls_the_page) {
    app_t *app = fake_app(true);
    fake_panels(app);
    static const size_t fits[][2] = {{40, 80}, {50, 100}, {200, 55}, {120, 40}, {100, 30}};
    for (size_t i = 0; i < ARRAY_LEN(fits); i++) {
        scr_resize(&app->scr, fits[i][0], fits[i][1]);
        app_draw(app);
        CHECK_EQ(app->vmax, 0);
        CHECK(!keys(app, "\x1b[H"));
        CHECK(!keys(app, "\x1b[1;2B"));
    }
    scr_resize(&app->scr, 60, 40);
    app->vscroll = 0;
    app_draw(app);
    CHECK(app->vmax > 0);
    CHECK_EQ(app->vpage, 39);
    char lb[1024];
    screen_row(&app->scr, 39, lb);
    CHECK(strstr(lb, "▼") && !strstr(lb, "▲"));
    CHECK(keys(app, "\x1b[<65;5;3M"));
    CHECK_EQ(app->vscroll, 3);
    CHECK(keys(app, "\x1b[<64;5;3M"));
    CHECK_EQ(app->vscroll, 0);
    CHECK(!keys(app, "\x1b[<64;5;3M"));
    keys(app, "\x1b[F");
    CHECK_EQ(app->vscroll, app->vmax);
    app_draw(app);
    screen_row(&app->scr, 39, lb);
    CHECK(strstr(lb, "▲") && !strstr(lb, "▼"));
    keys(app, "\x1b[H");
    CHECK_EQ(app->vscroll, 0);
    keys(app, "\x1b[1;2B");
    CHECK_EQ(app->vscroll, 1);
    keys(app, "\x1b[6;2~");
    CHECK_EQ(app->vscroll, 1 + 38 < app->vmax ? 1 + 38 : app->vmax);
    keys(app, "\x1b[H");
    app_draw(app);
    CHECK(!app->procs_on_screen);
    keys(app, "\x1b[B");
    CHECK_EQ(app->vscroll, 1);
    CHECK_EQ(app->pv.scroll, 0);
    keys(app, "\x1b[F");
    app_draw(app);
    CHECK(app->procs_on_screen);
    const hit_t *pr = hit_of(app, act_procs());
    CHECK(pr != NULL);
    if (pr) {
        char b[64];
        snprintf(b, sizeof b, "\x1b[<65;%zu;%zuM", pr->x + 3, pr->y + 2);
        CHECK(keys(app, b));
        CHECK_EQ(app->pv.scroll, 3);
        CHECK_EQ(app->vscroll, app->vmax);
    }
    keys(app, "\x1b[B");
    CHECK_EQ(app->pv.scroll, 4);
    keys(app, "\x1b[A\x1b[A\x1b[A\x1b[A");
    CHECK_EQ(app->pv.scroll, 0);
    CHECK_EQ(app->vscroll, app->vmax);
    keys(app, "\x1b[A");
    CHECK_EQ(app->vscroll, app->vmax - 1);
    keys(app, "\x1b[H");
    app_draw(app);
    CHECK(hit_of(app, act_key('m')) == NULL);
    term_t tm = {.fd_in = -1, .fd_out = -1, .mouse = false};
    term_enter_tty(&tm, true);
    CHECK(!tm.mouse_active);
    tm.active = false;
    free_app(app);
}

TEST(tui_dump_size_parsing) {
    size_t w, h;
    CHECK(tui_parse_dump_size("120x40", &w, &h) && w == 120 && h == 40);
    CHECK(tui_parse_dump_size("0x0", &w, &h) && w == 0 && h == 0);
    CHECK(tui_parse_dump_size("+2_0x1__0", &w, &h) && w == 20 && h == 10);
    static const char *bad[] = {"x", "99999x1", "80", "80x", "x24", "-1x5", "80x24x", "1x1001", "_1x1", "1_x1"};
    for (size_t i = 0; i < ARRAY_LEN(bad); i++) CHECK(!tui_parse_dump_size(bad[i], &w, &h));
}

/* ------------------------------------------------------------ fleet scrolling */

TEST(fleet_reconnected_host_is_not_live_before_its_first_live_frame) {
#ifndef _WIN32
    signal(SIGPIPE, SIG_IGN);
#endif
    host_t hosts[1] = {{"gpu-box", "127.0.0.1:1"}};
    fleet_t *f = fleet_new(hosts, 1);
    fake_host(f, 0, 'g');
    fhost_t *h = &f->hosts[0];
    char buf[64];
    bool warn;
    CHECK_STR(fleet_state_label(h, buf, sizeof buf, &warn), "live");
    vsock_t fds[2];
    CHECK(sock_pair(fds) == 0);
    fleet_lost(h);
    fleet_established(h, fds[0]);
    const char *sl = fleet_state_label(h, buf, sizeof buf, &warn);
    CHECK(strcmp(sl, "live") != 0);
    CHECK(warn);
    uint8_t live[10] = {1, 0, 0, 0, 0, 0, 0, 0, 0, 0};
    fleet_on_live(h, live, 10);
    CHECK_STR(fleet_state_label(h, buf, sizeof buf, &warn), "live");
    fleet_free(f);
    sock_close(fds[1]);
}

TEST(fleet_tries_every_address_of_a_host_not_only_the_first) {
    vsock_t lfd = (vsock_t)socket(AF_INET, SOCK_STREAM, 0);
    struct sockaddr_in sa = {.sin_family = AF_INET, .sin_addr.s_addr = htonl(0x7f000001)};
    CHECK(bind(lfd, (struct sockaddr *)&sa, sizeof sa) == 0);
    CHECK(listen(lfd, 4) == 0);
    socklen_t sl = sizeof sa;
    getsockname(lfd, (struct sockaddr *)&sa, &sl);
    struct sockaddr_in6 sa6 = {.sin6_family = AF_INET6, .sin6_port = sa.sin_port};
    sa6.sin6_addr.s6_addr[15] = 1;
    host_t hosts[1] = {{"x", "localhost:1"}};
    fleet_t *f = fleet_new(hosts, 1);
    f->open_ = true;
    fhost_t *h = &f->hosts[0];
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
    fleet_connect_next(f, h);
    uint64_t until = mono_ns() + 3000000000ull;
    while (!h->has_conn && h->state != FS_DOWN && mono_ns() < until) {
        vpollfd_t pfds[FLEET_MAX_HOSTS];
        size_t n = fleet_fds(f, pfds, FLEET_MAX_HOSTS);
        if (n == 0) break;
        sock_poll(pfds, n, 100);
        fleet_handle(f, pfds, n);
    }
    CHECK(h->has_conn);
    CHECK_EQ(h->state, FS_LIVE);
    CHECK_EQ(h->addr_i, 1);
    fleet_free(f);
    sock_close(lfd);
}

TEST(fleet_lookups_run_off_the_ui_thread_and_resolve_numeric_hosts) {
    host_t hosts[2] = {{"a", "127.0.0.1:1"}, {"b", "127.0.0.1:2"}};
    fleet_t *f = fleet_new(hosts, 2);
    fleet_open(f);
    uint64_t until = mono_ns() + 5000000000ull;
    while ((f->hosts[0].state != FS_DOWN || f->hosts[1].state != FS_DOWN) && mono_ns() < until) {
        vpollfd_t pfds[FLEET_MAX_HOSTS];
        size_t n = fleet_fds(f, pfds, FLEET_MAX_HOSTS);
        sock_poll(pfds, n, 20);
        fleet_handle(f, pfds, n);
        fleet_tick(f);
    }
    CHECK_EQ(f->hosts[0].state, FS_DOWN);
    CHECK(f->hosts[0].res == NULL);
    f->hosts[1].reconnect_at_ns = 1;
    fleet_tick(f);
    fleet_close(f);
    CHECK(f->hosts[1].res == NULL);
    fleet_free(f);
}

TEST(fleet_scroll_math_every_host_reachable_cards_never_squeezed) {
    static const size_t sizes[][2] = {{40, 80}, {80, 24}, {120, 40}, {200, 60}, {50, 100}, {60, 40}, {100, 10}, {30, 5}};
    static const size_t ns[] = {1, 16, 40, 100};
    for (size_t ni = 0; ni < ARRAY_LEN(ns); ni++)
        for (size_t si = 0; si < ARRAY_LEN(sizes); si++) {
            size_t n = ns[ni], W = sizes[si][0], H = sizes[si][1];
            fgrid_t g0 = fleet_grid_for(W, H, n, 0);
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
                fgrid_t ge = fleet_grid_for(W, H, n, 1 << 20);
                CHECK_EQ(ge.first, ge.rows - ge.vis);
                CHECK_EQ(fgrid_below(ge, n), 0);
                CHECK(fgrid_above(ge) > 0);
                for (size_t sc = 0; sc <= ge.first; sc++) {
                    fgrid_t g = fleet_grid_for(W, H, n, sc);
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
    fgrid_t g = fleet_grid_for(80, 24, 100, 0);
    CHECK_EQ(g.cols, 1);
    CHECK_EQ(g.vis, 4);
    CHECK_EQ(fleet_grid_for(80, 24, 100, 99).first, 96);
    CHECK_EQ(fleet_grid_for(200, 60, 100, 0).cols, 2);
}

TEST(fleet_scrolls_past_16_hosts_counts_only_when_there_is_more) {
    host_t hosts[100];
    char names[100][16];
    for (int i = 0; i < 100; i++) {
        snprintf(names[i], sizeof names[i], "h%d", i);
        hosts[i] = (host_t){names[i], "/nonexistent"};
    }
    static const size_t ns[] = {1, 16, 40, 100};
    static const size_t sizes[][2] = {{40, 80}, {80, 24}, {120, 40}, {200, 60}};
    char *lb = xmalloc(1600);
    for (size_t ni = 0; ni < ARRAY_LEN(ns); ni++) {
        size_t n = ns[ni];
        fleet_t *f = fleet_new(hosts, n);
        CHECK_EQ(f->extra, 0);
        for (size_t i = 0; i < n; i++) fake_host(f, i, i % 3 == 0 ? 'g' : i % 3 == 1 ? 'n' : 'x');
        screen_t s = {0};
        for (size_t si = 0; si < ARRAY_LEN(sizes); si++) {
            scr_resize(&s, sizes[si][0], sizes[si][1]);
            for (size_t sc = 0;; sc++) {
                f->scroll = sc;
                scr_clear(&s);
                s.clipped = 0;
                hits_t *hits = xmalloc(sizeof *hits);
                hits_clear(hits);
                fleet_draw(f, &s, "", 0, hits);
                CHECK_EQ(s.clipped, 0);
                fgrid_t g = f->grid;
                screen_row(&s, s.h - 1, lb);
                CHECK_EQ(fgrid_above(g) > 0, strstr(lb, "▲") != NULL);
                CHECK_EQ(fgrid_below(g, n) > 0, strstr(lb, "▼") != NULL);
                CHECK(!strstr(lb, "not shown"));
                CHECK(act_eq(hits_at(hits, 1, 1), act_host(g.first * g.cols)));
                if (fgrid_below(g, n) > 0) CHECK(hits_has(hits, act_nav(NAV_PAGE_DOWN)));
                if (fgrid_above(g) > 0) CHECK(hits_has(hits, act_nav(NAV_PAGE_UP)));
                CHECK_EQ(strstr(lb, "f host view") != NULL, hits_has(hits, act_key('f')));
                free(hits);
                if ((sc >= g.first && sc > 0) || !fgrid_scrolls(g)) break;
            }
            if (n == 100) CHECK(fgrid_scrolls(f->grid));
        }
        scr_free(&s);
        fleet_free(f);
    }
    free(lb);
}

TEST(fleet_footer_counts_hosts_past_the_ones_it_can_show) {
    size_t n = FLEET_MAX_HOSTS + 4;
    host_t *hosts = xcalloc(n, sizeof *hosts);
    for (size_t i = 0; i < n; i++) hosts[i] = (host_t){"h", "/nonexistent"};
    fleet_t *f = fleet_new(hosts, n);
    CHECK_EQ(f->extra, 4);
    screen_t s = {0};
    scr_resize(&s, 200, 60);
    scr_clear(&s);
    fleet_draw(f, &s, "", 0, NULL);
    char *lb = xmalloc(1600);
    CHECK(strstr(screen_row(&s, s.h - 1, lb), "+4 not shown") != NULL);
    free(lb);
    scr_free(&s);
    fleet_free(f);
    free(hosts);
}

/* ------------------------------------------------------------ zig-fixes2 */

static char *repeat(const char *s, size_t n) {
    size_t l = strlen(s);
    char *o = xmalloc(l * n + 1);
    for (size_t i = 0; i < n; i++) memcpy(o + i * l, s, l);
    o[l * n] = 0;
    return o;
}

/* sys.zig "fmtCut keeps what fits and ends a cut text with an ellipsis" */
TEST(tui_fmt_cut_keeps_what_fits_and_ends_a_cut_text_with_an_ellipsis) {
    char b[11];
    CHECK_EQ(fmt_cut(b, 10, "%s %d", "abc", 12), 6);
    CHECK_STR(b, "abc 12");
    fmt_cut(b, 10, "%s", "0123456789"); /* exactly full */
    CHECK_STR(b, "0123456789");
    fmt_cut(b, 10, "%s", "0123456789a");
    CHECK_STR(b, "0123456…");
    /* never inside a character: "é" (2 bytes) would straddle byte 7 */
    fmt_cut(b, 10, "abcdef%s", "ééé");
    CHECK_STR(b, "abcdef…");
    fmt_cut(b, 10, "%s", "€€€€");
    CHECK_STR(b, "€€…");
    char t[3];
    CHECK_EQ(fmt_cut(t, 2, "abc"), 1);
    CHECK_STR(t, "a");
    /* bytes, NULs included */
    CHECK_EQ(cut_text(b, 10, "0123456789ab", 12), 10);
    CHECK_STR(b, "0123456…");
}

/* tui.zig "a status message too long for its buffer is cut with an
 * ellipsis, not dropped" (regression Z6/RC2: messages of 128+ bytes were
 * dropped, so "cannot connect to …" never showed for a long address) */
TEST(tui_a_long_status_message_is_cut_with_an_ellipsis_not_dropped) {
    app_t *app = fake_app(false);
    char *d = repeat("d", 120);
    char addr[400];
    snprintf(addr, sizeof addr, "/private/var/folders/xy/%s/T/vitals-parity/host-unknown/vitals.sock", d);
    app_set_status(app, "cannot connect to %s (%s); retrying in %ds (r now)", "nope", addr, 1);
    CHECK(app->status_len > 128);
    CHECK(starts_with(app->status_msg, "cannot connect to nope (/private"));
    CHECK(ends_with(app->status_msg, "retrying in 1s (r now)"));
    char *lng = repeat("€", 300);
    app_set_status(app, "cannot connect to %s", lng);
    CHECK(app->status_len <= STATUS_MAX && app->status_len > STATUS_MAX - 6);
    CHECK_EQ(strlen(app->status_msg), app->status_len);
    CHECK(ends_with(app->status_msg, "€…"));
    for (size_t i = strlen("cannot connect to "); i < app->status_len;) { /* whole euro signs, then "…" */
        CHECK((uint8_t)app->status_msg[i] == 0xE2);
        i += 3;
        CHECK(i <= app->status_len);
    }
    /* the fleet footer shows it whole */
    fleet_t *f = fleet_new((host_t[]){{"local", "/x"}}, 1);
    screen_t s = {0};
    scr_resize(&s, 600, 40);
    scr_clear(&s);
    app_set_status(app, "cannot connect to nope (%s%s); retrying", addr, addr); /* over 255 bytes */
    fleet_draw(f, &s, app->status_msg, app->status_len, NULL);
    bool shown = screen_has(&s, "host-unknown/vitals.sock); retrying");
    if (!shown)
        for (size_t y = 0; y < s.h; y++) {
            char rb[4096];
            fprintf(stderr, "  |%.200s|\n", screen_row(&s, y, rb));
        }
    CHECK(shown);
    scr_free(&s);
    fleet_free(f);
    free(lng);
    free(d);
    free_app(app);
}

/* fleet.zig "the top process name is cut to 32 bytes on a character
 * boundary" (regression RC1: 32 characters were copied into top_name) */
TEST(fleet_the_top_process_name_is_cut_to_32_bytes_on_a_character_boundary) {
    fleet_t *f = fleet_new((host_t[]){{"local", "/x"}}, 1);
    fhost_t *h = &f->hosts[0];
    struct {
        const char *ch;
        size_t n;
        const char *tail;
        size_t want_n;
        const char *want_tail;
    } cases[] = {
        {"Ä", 20, "", 16, ""},          /* 2-byte: 32 bytes exactly */
        {"€", 20, "", 10, ""},          /* 3-byte: 30, not 33 */
        {"\U0001F600", 9, "", 8, ""},        /* 4-byte: 32 */
        {"a", 40, "", 32, ""},               /* ASCII */
        {"x", 31, "Ä", 31, ""},         /* a character straddling byte 32 */
        {"short ", 1, "Ä", 1, "Ä"}, /* short: whole */
    };
    for (size_t c = 0; c < ARRAY_LEN(cases); c++) {
        char *name = repeat(cases[c].ch, cases[c].n), *want = repeat(cases[c].ch, cases[c].want_n);
        char p[512], w[256];
        int pl = snprintf(p, sizeof p, "sort=cpu\n\n1\troot\t50\t\t\t\t\t\t\t%s%s\t\n", name, cases[c].tail);
        snprintf(w, sizeof w, "%s%s", want, cases[c].want_tail);
        fleet_on_frame(f, h, 'P', (const uint8_t *)p, (size_t)pl);
        CHECK_STR(h->top_name, w);
        CHECK_EQ(h->top_len, strlen(w));
        free(name);
        free(want);
    }
    fleet_free(f);
}

/* fleet.zig "duplicate hosts do not depend on which info frame arrives
 * first" (regression RC3: the later entry answering first left both) */
TEST(fleet_duplicate_hosts_do_not_depend_on_which_info_frame_arrives_first) {
#ifndef _WIN32
    signal(SIGPIPE, SIG_IGN);
#endif
    static const size_t orders[4][3] = {{0, 1, 2}, {1, 0, 2}, {2, 1, 0}, {1, 2, 0}};
    static const char *names[3] = {"host=mac\n", "host=mac\n", "host=gpu-box\n"};
    for (size_t o = 0; o < 4; o++) {
        fleet_t *f = fleet_new((host_t[]){{"local", "/x"}, {"mac", "/y"}, {"other", "/z"}}, 3);
        vsock_t peers[3];
        for (size_t i = 0; i < 3; i++) {
            vsock_t fds[2];
            CHECK(sock_pair(fds) == 0);
            fleet_established(&f->hosts[i], fds[0]);
            peers[i] = fds[1];
        }
        /* a reconnect in progress on the duplicate is dropped too */
        vsock_t pend[2];
        CHECK(sock_pair(pend) == 0);
        sock_close(pend[1]);
        for (size_t k = 0; k < 3; k++) {
            size_t i = orders[o][k];
            if (k == 0 && i == 1) f->hosts[1].pend_fd = pend[0];
            fleet_on_frame(f, &f->hosts[i], 'I', (const uint8_t *)names[i], strlen(names[i]));
        }
        CHECK(!f->hosts[0].dup && f->hosts[1].dup && !f->hosts[2].dup);
        CHECK(!f->hosts[1].has_conn && f->hosts[1].pend_fd == VSOCK_INVALID);
        CHECK(f->hosts[0].has_conn && f->hosts[2].has_conn);
        if (f->hosts[1].pend_fd == VSOCK_INVALID && orders[o][0] != 1) sock_close(pend[0]);
        fleet_free(f);
        for (size_t i = 0; i < 3; i++) sock_close(peers[i]);
    }
}

/* btop.zig "leaving the btop view stops the process and sensor requests" */
TEST(tui_leaving_the_btop_view_stops_the_process_and_sensor_requests) {
    app_t *app = fake_app(false);
    fake_panels(app);
    scr_resize(&app->scr, 200, 55);
    app_draw(app);
    CHECK(app->pv.want_procs && app->pv.want_sensors);
    app->style = STYLE_CLASSIC;
    app_draw(app);
    CHECK(!app->pv.want_procs && !app->pv.want_sensors);
    /* the sort keys do nothing in the classic view */
    int before = app->pv.key;
    keys(app, "m");
    CHECK_EQ(app->pv.key, before);
    app->style = STYLE_BTOP;
    app_draw(app);
    CHECK(app->pv.want_procs);
    app->show_jobs = true;
    app_draw(app);
    CHECK(!app->pv.want_procs && !app->pv.want_sensors);
    app->show_jobs = false;
    /* `o` hides the boxes */
    app->panels_flip = true;
    app_draw(app);
    CHECK(!app->pv.want_procs && !app->pv.want_sensors);
    app->panels_flip = false;
    app_draw(app);
    CHECK(app->pv.want_procs);
    /* too small to draw anything */
    scr_resize(&app->scr, 10, 1);
    app_draw(app);
    CHECK(!app->pv.want_procs && !app->pv.want_sensors);
    free_app(app);
}

/* btop.zig "process box below 35 columns: the header lines up with the
 * rows" (regression: the titles were drawn from x = 0, then "Program" over
 * them) */
TEST(tui_process_box_below_35_columns_the_header_lines_up_with_the_rows) {
    app_t *app = fake_app(false);
    fake_panels(app);
    static const size_t widths[] = {22, 28, 30, 34, 36, 40, 60};
    char hb[1024], rb[1024];
    for (size_t k = 0; k < ARRAY_LEN(widths); k++) {
        size_t w = widths[k];
        scr_resize(&app->scr, w, 12);
        scr_clear(&app->scr);
        btop_proc_box(app, (rect_t){0, 0, w, 12});
        const char *head = screen_row(&app->scr, 1, hb);
        const char *row = screen_row(&app->scr, 2, rb);
        /* fake_panels' first row: cpu 99.5, name sshd-session */
        const char *hc = strstr(head, "Cpu%"), *rc = strstr(row, "99.5");
        const char *hp = strstr(head, "Program"), *rp = strstr(row, "sshd-session");
        CHECK(hc && rc && hp && rp);
        if (!(hc && rc && hp && rp)) continue;
        CHECK_EQ(ulenn(head, (size_t)(hc - head)), ulenn(row, (size_t)(rc - row)));
        CHECK_EQ(ulenn(head, (size_t)(hp - head)), ulenn(row, (size_t)(rp - row)));
    }
    free_app(app);
}
