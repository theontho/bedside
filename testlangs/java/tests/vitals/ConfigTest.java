package vitals;

import static vitals.TestMain.check;
import static vitals.TestMain.eq;

/** config.zig tests. */
final class ConfigTest {
    private ConfigTest() {}

    static void testConfigParse() {
        Config cfg = new Config();
        cfg.apply(String.join("\n",
                "# vitals config",
                "price_per_kwh = 0.55   # USD",
                "baseline_watts = 25",
                "style = \"btop\"",
                "mem_graphs = \"split\"",
                "[retention]",
                "raw = \"14d\"",
                "1m = 365",
                "[cache]",
                "ttl = \"10m\"",
                "[api]",
                "listen = [\"100.64.0.1:7777\", \"127.0.0.1:7778\"]",
                "[hosts]",
                "gpu-box = \"100.64.0.1:7777\"",
                "nas = \"nas.example:7777\"",
                "[plug]",
                "type = \"shelly\"",
                "url = \"http://192.0.2.10\""));
        eq(0.55, cfg.pricePerKwh);
        eq(25.0, cfg.baselineWatts);
        eq("btop", cfg.style);
        eq("split", cfg.memGraphs);
        eq(600L, cfg.cacheTtl);
        eq(14L * 86400, cfg.tiers.raw.retention);
        eq(365L * 86400, cfg.tiers.m1.retention);
        eq(2, cfg.listen.size());
        eq("127.0.0.1:7778", cfg.listen.get(1));
        eq(2, cfg.hosts.size());
        eq("nas", cfg.hosts.get(1).name());
        eq("shelly", cfg.plug.kind);
    }

    static void testConfigNumbersOutOfRangeSaturate() {
        // regression: a huge or NaN interval / fsync_seconds panicked @intFromFloat
        Config cfg = new Config();
        cfg.apply(String.join("\n",
                "interval = 1e30",
                "fsync_seconds = nan",
                "[retention]",
                "raw = 999999999y",
                "1m = -106751991167300",
                "[plug]",
                "channel = -3",
                "interval = inf"));
        eq(3600L, cfg.interval);
        eq(1L, cfg.fsyncSeconds);
        eq(0L, cfg.plug.channel);
        eq(0xffffffffL, cfg.plug.interval);
        eq(0L, cfg.tiers.m1.retention);
        try {
            cfg.apply("[retention]\nraw = 999999999999999999");
            check(false, "expected BadConfig");
        } catch (VErr e) {
            eq("BadConfig", e.name);
        }
        cfg.apply("interval = 2.5\nfsync_seconds = 1e10");
        eq(2L, cfg.interval);
        eq(0xffffffffL, cfg.fsyncSeconds);
    }
}
