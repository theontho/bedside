package vitals;

import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;
import java.util.Map;
import java.util.function.Function;

/** `vitals summary`, `vitals jobs` and `vitals export` (report.zig). */
public final class Report {
    private Report() {}

    static final int MAX_BUCKETS = 50_000;
    static final String DOT = Sys.u(" · ");
    static final String ARROW = Sys.u("→");

    public static final class Source {
        final Config cfg;
        Proto.Conn conn;
        String infoText = "";
        List<String> names = new ArrayList<>();
        long interval = 1;
        String label = "";

        Source(Config cfg) { this.cfg = cfg; }

        public static Source open(Config cfg, String hostArg) {
            Source s = new Source(cfg);
            String addr = cfg.socket;
            if (hostArg != null) {
                addr = hostArg;
                for (Config.Host h : cfg.hosts) if (h.name().equals(hostArg)) addr = h.addr();
            }
            Proto.Conn c = null;
            try {
                c = Proto.Conn.open(addr);
            } catch (VErr e) {
                c = null;
            }
            if (c != null) {
                s.conn = c;
                Codec.Buf b = new Codec.Buf();
                int at = Proto.begin(b, 'i');
                Proto.end(b, at);
                at = Proto.begin(b, 's');
                Proto.end(b, at);
                s.conn.send(b);
                s.infoText = Sys.str(s.conn.await_(Proto.RESP_INFO, 5000));
                byte[] dir = s.conn.await_(Proto.RESP_DIRECTORY, 5000);
                s.conn.close();
                s.conn = null;
                s.conn = Proto.Conn.open(addr);
                Codec.Reader r = new Codec.Reader(dir);
                r.u32();
                int n = r.u16();
                for (int i = 0; i < n; i++) {
                    s.names.add(Proto.readStr16(r));
                    r.u32();
                }
                s.interval = remoteInterval(s.num("interval"));
                String h = s.get("host");
                s.label = h != null ? h : addr;
            } else {
                if (hostArg != null) {
                    Sys.eprint("vitals: cannot connect to " + addr + "\n");
                    throw new VErr("Connect");
                }
                s.names = localNames(cfg.dataDir);
                s.interval = cfg.interval;
                s.label = Sys.hostname() + " (files; open hour not included)";
                String it = "baseline_watts=" + ZigFmt.fmt(cfg.baselineWatts) + "\npsu_efficiency=" + ZigFmt.fmt(cfg.psuEfficiency) + "\ncurrency=" + cfg.currency + "\n";
                if (cfg.pricePerKwh != null) it += "price_per_kwh=" + ZigFmt.fmt(cfg.pricePerKwh) + "\n";
                s.infoText = it;
            }
            return s;
        }

        void close() {
            if (conn != null) conn.close();
        }

        String get(String key) {
            for (String line : infoText.split("\n", -1)) {
                int eq = line.indexOf('=');
                if (eq < 0) continue;
                if (line.substring(0, eq).equals(key)) return line.substring(eq + 1);
            }
            return null;
        }

        Double num(String key) {
            String v = get(key);
            if (v == null) return null;
            return Sys.parseFloat(v);
        }

        Energy.Params params() {
            Double b = num("baseline_watts"), p = num("psu_efficiency");
            return new Energy.Params(b != null ? b : 30, p != null ? p : 0.9);
        }

        Proto.RFrame query(List<String> qnames, long start, long end, long step) {
            if (conn != null) {
                Codec.Buf b = new Codec.Buf();
                Proto.encodeQuery(b, start, end, step, qnames);
                conn.send(b);
                byte[] payload = conn.await_(Proto.RESP_RESULT, 60_000);
                Proto.RFrame f = Proto.decodeResult(payload);
                if (f.series.length != qnames.size()) throw new VErr("Corrupt");
                return f;
            }
            Proto.checkQuery(start, end, step, qnames);
            Store.Tier tier = Store.pickTier(cfg.tiers, start, step, Sys.now());
            Store.Result res = Store.newResult(qnames, start, end, step, tier.name);
            Store.queryFiles(cfg.dataDir, tier, res);
            return toFrame(res);
        }

        String jobsJson(long since) {
            if (conn != null) {
                Codec.Buf b = new Codec.Buf();
                b.u32(9);
                b.byte_('j');
                b.i64(since);
                conn.send(b);
                return Sys.str(conn.await_(Proto.RESP_JOBS, 30_000));
            }
            Codec.Buf out = new Codec.Buf();
            out.str8("{\"live\":[],\"done\":[");
            String jd = cfg.dataDir + "/jobs";
            if (jd.length() > 1024) throw new VErr("NoSpaceLeft");
            Jobs.appendSummaries(jd, since, out);
            out.str8("]}");
            return out.string();
        }
    }

    static Proto.RFrame toFrame(Store.Result res) {
        Proto.RFrame f = new Proto.RFrame();
        f.start = res.start;
        f.step = res.step;
        f.nb = res.nb;
        f.tier = res.tier;
        f.series = new Proto.RSeries[res.series.length];
        for (int k = 0; k < res.series.length; k++) {
            Store.SeriesResult sr = res.series[k];
            Proto.RSeries rs = new Proto.RSeries(sr.name, sr.scale == 0 ? 1 : sr.scale, res.nb);
            for (int i = 0; i < res.nb; i++) {
                long n = sr.n[i];
                if (n == 0) {
                    rs.n()[i] = 0;
                    rs.min()[i] = Proto.NONE;
                    rs.avg()[i] = Proto.NONE;
                    rs.max()[i] = Proto.NONE;
                } else {
                    rs.n()[i] = (int) Math.min(n, Integer.MAX_VALUE);
                    rs.min()[i] = Proto.clamp32(sr.min[i]);
                    rs.avg()[i] = Proto.clamp32(Sys.satI64(Sys.round(sr.sum[i] / (double) n)));
                    rs.max()[i] = Proto.clamp32(sr.max[i]);
                }
            }
            f.series[k] = rs;
        }
        return f;
    }

    static List<String> localNames(String root) {
        String dir = Store.tierDir(root, "raw");
        long[] starts = Store.listChunks(dir);
        List<String> list = new ArrayList<>();
        java.util.HashSet<String> seenNames = new java.util.HashSet<>();
        int i = starts.length;
        int seen = 0;
        while (i > 0 && seen < 3) {
            seen++;
            i--;
            byte[] data;
            Store.ChunkReader cr;
            try {
                data = Store.readChunk(dir, starts[i]);
                cr = Store.ChunkReader.open(data);
            } catch (VErr e) {
                continue;
            }
            Store.Entry e;
            while ((e = cr.nextOrNull()) != null) {
                if (seenNames.add(e.name())) list.add(e.name());
            }
        }
        return list;
    }

    static long remoteInterval(Double v) {
        return Math.max(1, Sys.clampUsize(v == null ? 1 : v, 86400));
    }

    static double real(int v, long scale) {
        return (double) v / (double) Math.max(scale, 1);
    }

    static long pickStep(long interval, long span, long cap) {
        long per = Math.floorDiv(Sys.satAdd(span, cap) - 1, cap);
        long step = Sys.clamp(per, interval, 365L * 86400);
        if (step > 60) step = (step + 59) / 60 * 60;
        else step = (step + interval - 1) / interval * interval;
        return step;
    }

    static String fmtTime(long t) {
        return Sys.fmtLocal(t);
    }

    static long parseSince(String arg, String def) {
        String txt = arg != null ? arg : def;
        Long t = Sys.parseTime(txt, Sys.now());
        if (t != null) return t;
        Long d = Sys.parseDuration(txt);
        if (d == null) {
            Sys.eprint("vitals: bad --since '" + txt + "' (use 7d, 12h, 30m or YYYY-MM-DD[ HH:MM])\n");
            throw new VErr("BadArgs");
        }
        return Sys.now() - d;
    }

    static void jsonNum(Sys.Out out, Double v) {
        if (v != null && Double.isFinite(v)) out.fmt(v, 3);
        else out.write("null");
    }

    static void jsonStr(Sys.Out out, String s) {
        Codec.Buf b = new Codec.Buf();
        Jobs.jsonStr(b, s);
        out.write(b.string());
    }

    // ---------------------------------------------------------------- summary

    record Stats(String name, String unit, double avg, double p5, double p50, double p95, double max, Double thr, Double above) {}

    static Stats computeStats(Proto.RSeries s) {
        int[] bn = s.n(), bavg = s.avg(), bmax = s.max();
        double[] vals = new double[bn.length];
        int nv = 0;
        double sum = 0, n = 0, mx = Double.NEGATIVE_INFINITY;
        double t = Series.defaultThreshold(s.name());
        Double thr = Double.isNaN(t) ? null : t;
        double above = 0;
        for (int k = 0; k < bn.length; k++) {
            if (bn[k] <= 0) continue;
            double v = real(bavg[k], s.scale());
            double w = bn[k];
            vals[nv++] = v;
            sum += v * w;
            n += w;
            mx = Math.max(mx, real(bmax[k], s.scale()));
            if (thr != null && v > thr) above += w;
        }
        if (nv == 0) return null;
        double[] v = Arrays.copyOf(vals, nv);
        Arrays.sort(v);
        return new Stats(s.name(), Series.unitSuffix(Series.unitOf(s.name())), sum / n, q(v, 0.05), q(v, 0.5), q(v, 0.95), mx, thr,
                thr != null ? 100 * above / n : null);
    }

    static double q(double[] v, double p) {
        return v[(int) Sys.round(p * (double) (v.length - 1))];
    }

    static boolean summaryWanted(String name) {
        return !name.startsWith("c.");
    }

    static final class EnergyStats {
        double kwh = 0, coveredS = 0, avgW = 0;
        Double idleW = null;
        Energy.Method method = null;
    }

    static Function<String, Double> look(Proto.RFrame f, int i) {
        return name -> {
            Proto.RSeries s = f.find(name);
            if (s == null) return null;
            if (s.n()[i] <= 0) return null;
            return real(s.avg()[i], s.scale());
        };
    }

    static EnergyStats computeEnergy(Source src, long start, long end, long step) {
        List<String> inputs = new ArrayList<>();
        Energy.inputs(src.names, inputs);
        EnergyStats es = new EnergyStats();
        if (inputs.isEmpty()) return es;
        Proto.RFrame f = src.query(inputs, start, end, step);
        List<Double> ws = new ArrayList<>();
        Energy.Params p = src.params();
        double j = 0;
        for (int i = 0; i < f.nb; i++) {
            int n = 0;
            for (Proto.RSeries s : f.series) n = Math.max(n, s.n()[i]);
            if (n <= 0) continue;
            Energy.Wall wl = Energy.wall(look(f, i), src.names, p);
            if (wl == null) continue;
            es.method = wl.method();
            double secs = (double) n * (double) src.interval;
            double covered = Math.min(secs, (double) step);
            j += wl.w() * covered;
            es.coveredS += covered;
            ws.add(wl.w());
        }
        es.kwh = j / 3.6e6;
        if (es.coveredS > 0) es.avgW = j / es.coveredS;
        if (!ws.isEmpty()) {
            double[] a = new double[ws.size()];
            for (int i = 0; i < a.length; i++) a[i] = ws.get(i);
            Arrays.sort(a);
            es.idleW = a[(int) Sys.round(0.05 * (double) (a.length - 1))];
        }
        return es;
    }

    static String pl(String s, int w) { return ZigFmt.padRight(s, w); }

    static String pr(String s, int w) { return ZigFmt.padLeft(s, w); }

    public static void summary(Config cfg, String host, String sinceArg, boolean asJson) {
        Source src = Source.open(cfg, host);
        try {
            long now = Sys.now();
            long startRaw = parseSince(sinceArg, "7d");
            long span = now - startRaw;
            long step = pickStep(src.interval, span, MAX_BUCKETS);
            long start = startRaw - Math.floorMod(startRaw, step);
            List<Stats> stats = new ArrayList<>();
            String tier = "";
            double coverage = 0;
            for (String name : src.names) {
                if (!summaryWanted(name)) continue;
                Proto.RFrame f = src.query(List.of(name), start, now, step);
                tier = f.tier;
                if (name.equals("cpu")) {
                    double n = 0;
                    for (int bn : f.series[0].n()) if (bn > 0) n += bn;
                    double perBucket = (double) step / (double) src.interval;
                    coverage = 100 * n / (perBucket * (double) f.nb);
                }
                Stats st = computeStats(f.series[0]);
                if (st != null) stats.add(st);
            }
            EnergyStats es = computeEnergy(src, start, now, step);
            Double price = src.num("price_per_kwh");
            String cur = src.get("currency");
            if (cur == null) cur = "$";
            Sys.Out out = new Sys.Out();
            try {
                if (asJson) {
                    out.write("{\"host\":");
                    jsonStr(out, src.label);
                    out.write(",\"start\":" + start + ",\"end\":" + now + ",\"step\":" + step + ",\"tier\":");
                    jsonStr(out, tier);
                    out.write(",\"coverage_pct\":");
                    jsonNum(out, coverage);
                    out.write(",\"series\":[");
                    for (int i = 0; i < stats.size(); i++) {
                        Stats s = stats.get(i);
                        if (i > 0) out.write(",");
                        out.write("{\"name\":");
                        jsonStr(out, s.name());
                        out.write(",\"unit\":");
                        jsonStr(out, s.unit());
                        out.write(",\"avg\":");
                        jsonNum(out, s.avg());
                        out.write(",\"p5\":");
                        jsonNum(out, s.p5());
                        out.write(",\"p50\":");
                        jsonNum(out, s.p50());
                        out.write(",\"p95\":");
                        jsonNum(out, s.p95());
                        out.write(",\"max\":");
                        jsonNum(out, s.max());
                        out.write(",\"threshold\":");
                        jsonNum(out, s.thr());
                        out.write(",\"above_pct\":");
                        jsonNum(out, s.above());
                        out.write("}");
                    }
                    out.write("],\"energy\":{\"kwh\":");
                    jsonNum(out, es.kwh);
                    out.write(",\"avg_w\":");
                    jsonNum(out, es.avgW);
                    out.write(",\"covered_s\":");
                    jsonNum(out, es.coveredS);
                    out.write(",\"cost\":");
                    jsonNum(out, price != null ? es.kwh * price : null);
                    out.write(",\"currency\":");
                    jsonStr(out, cur);
                    out.write(",\"idle_w\":");
                    jsonNum(out, es.idleW);
                    out.write(",\"idle_kwh_year\":");
                    jsonNum(out, es.idleW != null ? es.idleW * 8.766 : null);
                    out.write(",\"idle_cost_year\":");
                    jsonNum(out, es.idleW != null && price != null ? es.idleW * 8.766 * price : null);
                    out.write(",\"method\":");
                    jsonStr(out, es.method == null ? "none" : es.method.name().toLowerCase(java.util.Locale.ROOT));
                    out.write("}}\n");
                    return;
                }
                out.print(src.label + " " + DOT + " " + fmtTime(start) + " " + ARROW + " " + fmtTime(now) + " " + DOT + " coverage "
                        + ZigFmt.fmt(coverage, 1) + "% " + DOT + " " + tier + " tier, " + step + "s buckets\n\n");
                out.print(pl("series", 18) + " " + pr("unit", 6) + " " + pr("avg", 9) + " " + pr("p5", 9) + " " + pr("p50", 9) + " "
                        + pr("p95", 9) + " " + pr("max", 9) + "  time above\n");
                for (Stats s : stats) {
                    String above = s.above() != null ? pr(ZigFmt.fmt(s.above(), 1), 5) + "% >" + ZigFmt.fmt(s.thr()) : "";
                    if (above.length() > 48) above = "";
                    out.print(pl(s.name(), 18) + " " + pr(s.unit(), 6) + " " + pr(ZigFmt.fmt(s.avg(), 1), 9) + " " + pr(ZigFmt.fmt(s.p5(), 1), 9)
                            + " " + pr(ZigFmt.fmt(s.p50(), 1), 9) + " " + pr(ZigFmt.fmt(s.p95(), 1), 9) + " " + pr(ZigFmt.fmt(s.max(), 1), 9)
                            + "  " + above + "\n");
                }
                out.write("\n");
                if (es.method != null) {
                    out.print("energy   " + ZigFmt.fmt(es.kwh, 2) + " kWh over " + ZigFmt.fmt(es.coveredS / 3600, 1) + " h " + DOT + " avg "
                            + ZigFmt.fmt(es.avgW, 0) + " W " + DOT + " " + Energy.methodText(es.method) + "\n");
                    if (price != null) out.print("cost     " + cur + ZigFmt.fmt(es.kwh * price, 2) + " at " + cur + ZigFmt.fmt(price) + "/kWh\n");
                    if (es.idleW != null) {
                        double w = es.idleW;
                        out.print("idle     floor (p5) " + ZigFmt.fmt(w, 0) + " W " + DOT + " " + ZigFmt.fmt(w * 8.766, 0) + " kWh/year");
                        if (price != null) out.print(" " + DOT + " " + cur + ZigFmt.fmt(w * 8.766 * price, 0) + "/year");
                        out.write("\n");
                    }
                } else out.write("energy   no power series recorded\n");
            } finally {
                out.flush();
            }
        } finally {
            src.close();
        }
    }

    // ---------------------------------------------------------------- jobs

    static final class JobRow {
        String key;
        long count = 0, live = 0;
        double wall = 0, resCoreS = 0, usedCoreS = 0, p95Max = 0, memPeak = 0, resMem = 0, vramPeak = 0, gpuS = 0, wh = 0, lastEnd = 0;

        JobRow(String key) { this.key = key; }
    }

    static List<JobRow> jobRows(String text, String keyField) {
        Object v;
        try {
            v = Json.parse(text);
        } catch (VErr | StackOverflowError e) {
            throw new VErr("Corrupt");
        }
        Map<String, Object> top = Json.obj(v);
        if (top == null) throw new VErr("Corrupt");
        List<JobRow> rows = new ArrayList<>();
        for (String part : new String[] {"live", "done"}) {
            List<Object> arr = Json.arr(top.get(part));
            if (arr == null) continue;
            for (Object o : arr) {
                Map<String, Object> m = Json.obj(o);
                if (m == null) continue;
                String key = keyField != null ? Json.str(m.get(keyField)) : Json.str(m.get("lease"));
                JobRow row = null;
                if (keyField != null) for (JobRow r : rows) if (r.key.equals(key)) row = r;
                if (row == null) {
                    row = new JobRow(keyField == null && !Json.str(m.get("label")).isEmpty() ? Json.str(m.get("label")) : key);
                    rows.add(row);
                }
                double wall = Json.num(m.get("wall"));
                row.count++;
                if (part.equals("live")) row.live++;
                row.wall += wall;
                row.resCoreS += Json.num(m.get("res_cores")) * wall;
                row.usedCoreS += Json.num(m.get("cores_avg")) * wall;
                row.p95Max = zmax(row.p95Max, Json.num(m.get("cores_p95")));
                row.memPeak = zmax(row.memPeak, Json.num(m.get("mem_peak")));
                row.resMem = zmax(row.resMem, Json.num(m.get("res_mem")));
                row.vramPeak = zmax(row.vramPeak, Json.num(m.get("vram_peak")));
                row.gpuS += Json.num(m.get("gpu_active_s"));
                row.wh += Json.num(m.get("e_wh"));
                row.lastEnd = zmax(row.lastEnd, m.get("end") != null ? Json.num(m.get("end")) : (double) Sys.now());
            }
        }
        return rows;
    }

    /** Zig's @max on floats: a NaN operand gives the other one. */
    static double zmax(double a, double b) {
        if (Double.isNaN(a)) return b;
        if (Double.isNaN(b)) return a;
        return Math.max(a, b);
    }

    public static void jobs(Config cfg, String host, String sinceArg, String by, boolean asJson) {
        Source src = Source.open(cfg, host);
        try {
            long since = parseSince(sinceArg, "7d");
            String text = src.jobsJson(since);
            Sys.Out out = new Sys.Out();
            try {
                if (asJson && by == null) {
                    out.write(text);
                    out.write("\n");
                    return;
                }
                String keyField = null;
                if (by != null) {
                    if (by.equals("label") || by.equals("as") || by.equals("repo")) keyField = by;
                    else if (by.equals("agent") || by.equals("requester")) keyField = "as";
                    else {
                        Sys.eprint("vitals: --by takes label, as (requester) or repo\n");
                        throw new VErr("BadArgs");
                    }
                }
                List<JobRow> rows = jobRows(text, keyField);
                rows.sort((x, y) -> Boolean.compare(y.wh > x.wh, x.wh > y.wh));
                Double price = src.num("price_per_kwh");
                String cur = src.get("currency");
                if (cur == null) cur = "$";
                if (asJson) {
                    out.write("[");
                    for (int i = 0; i < rows.size(); i++) {
                        JobRow r = rows.get(i);
                        if (i > 0) out.write(",");
                        out.write("{\"key\":");
                        jsonStr(out, r.key);
                        out.print(",\"jobs\":" + r.count + ",\"live\":" + r.live + ",\"wall_s\":" + ZigFmt.fmt(r.wall, 0) + ",\"reserved_core_h\":"
                                + ZigFmt.fmt(r.resCoreS / 3600, 2) + ",\"used_core_h\":" + ZigFmt.fmt(r.usedCoreS / 3600, 2) + ",\"cores_p95_max\":"
                                + ZigFmt.fmt(r.p95Max, 2) + ",\"mem_peak\":" + ZigFmt.fmt(r.memPeak, 0) + ",\"res_mem\":" + ZigFmt.fmt(r.resMem, 0)
                                + ",\"vram_peak\":" + ZigFmt.fmt(r.vramPeak, 0) + ",\"gpu_active_s\":" + ZigFmt.fmt(r.gpuS, 0) + ",\"wh\":"
                                + ZigFmt.fmt(r.wh, 2) + ",\"cost\":");
                        jsonNum(out, price != null ? r.wh / 1000 * price : null);
                        out.write("}");
                    }
                    out.write("]\n");
                    return;
                }
                out.print(src.label + " " + DOT + " jobs since " + fmtTime(since) + (src.conn == null ? " (finished jobs only)" : "") + "\n\n");
                out.print(pl(keyField != null ? keyField : "job", 30) + " " + pr("n", 4) + " " + pr("wall", 8) + " " + pr("core-h used/res", 13) + " "
                        + pr("p95", 5) + " " + pr("mem peak/res", 15) + " " + pr("vram", 7) + " " + pr("gpu-h", 6) + " " + pr("energy", 9) + " "
                        + pr("cost", 8) + "\n");
                for (JobRow r : rows) {
                    String key = r.key.isEmpty() ? "(none)" : Sys.utf8Prefix(r.key, 30);
                    String cb = cut(ZigFmt.fmt(r.usedCoreS / 3600, 1) + "/" + ZigFmt.fmt(r.resCoreS / 3600, 1), 24);
                    String mb = cut(bytes(r.memPeak) + "/" + (r.resMem > 0 ? bytes(r.resMem) : "-"), 24);
                    String eb = cut(ZigFmt.fmt(r.wh, 1) + "Wh", 16);
                    String kb = price != null ? cut(cur + ZigFmt.fmt(r.wh / 1000 * price, 2), 16) : "-";
                    out.print(pl(key, 30) + " " + pr(Long.toString(r.count), 4) + " " + pr(dur(r.wall), 8) + " " + pr(cb, 13) + " "
                            + pr(ZigFmt.fmt(r.p95Max, 1), 5) + " " + pr(mb, 15) + " " + pr(r.vramPeak > 0 ? cutq(bytes(r.vramPeak), 16) : "-", 7) + " "
                            + pr(ZigFmt.fmt(r.gpuS / 3600, 1), 6) + " " + pr(eb, 9) + " " + pr(kb, 8) + (r.live > 0 ? "  (running)" : "") + "\n");
                }
                if (rows.isEmpty()) out.print(noJobsNote(text, src.get("jobs")) + "\n");
            } finally {
                out.flush();
            }
        } finally {
            src.close();
        }
    }

    /** bufPrint into a fixed buffer: "" when it does not fit (the catch ""). */
    static String cut(String s, int cap) {
        return s.length() <= cap ? s : "";
    }

    /** humanBytes into a fixed buffer: "?" when it does not fit. */
    static String cutq(String s, int cap) {
        return s.length() <= cap ? s : "?";
    }

    static String noJobsNote(String text, String jobsInfo) {
        if (jobsInfo != null && jobsInfo.equals("0")) return Jobs.MSG_OFF;
        Object v = Json.parseOrNull(text);
        if (v == null) return "no agent-coord jobs in this period";
        Map<String, Object> m = Json.obj(v);
        if (m != null && m.get("agent_coord") instanceof Boolean b && !b) return Jobs.MSG_NO_AGENT_COORD;
        return "no agent-coord jobs in this period";
    }

    static String dur(double sIn) {
        long s = Sys.satI64(zmax(sIn, 0));
        String r;
        if (s < 3600) r = (s / 60) + "m" + Sys.pad0(s % 60, 2) + "s";
        else if (s < 86400 * 2) r = (s / 3600) + "h" + Sys.pad0(s % 3600 / 60, 2) + "m";
        else r = (s / 86400) + "d" + Sys.pad0(s % 86400 / 3600, 2) + "h";
        return cutq(r, 16);
    }

    static String bytes(double n) {
        return cutq(Sys.humanBytes(zmax(n, 0)), 16);
    }

    // ---------------------------------------------------------------- export

    public static void exportCsv(Config cfg, String host, String sinceArg, String untilArg, String stepArg, String seriesArg, boolean withWall) {
        Source src = Source.open(cfg, host);
        try {
            long startRaw = parseSince(sinceArg, "1d");
            long end;
            if (untilArg != null) {
                Long u = Sys.parseTime(untilArg, Sys.now());
                if (u == null) throw new VErr("BadArgs");
                end = u;
            } else end = Sys.now();
            if (end <= startRaw) throw new VErr("BadArgs");
            long span = end - startRaw;
            if (!Sys.saneTime(startRaw) || !Sys.saneTime(end)) throw new VErr("BadArgs");
            long step;
            if (stepArg != null) {
                Long d = Sys.parseDuration(stepArg);
                if (d == null || d < 0 || d > 0xffffffffL) throw new VErr("BadArgs");
                step = d;
            } else step = pickStep(src.interval, span, 200_000);
            step = Math.max(step, src.interval);
            if (Math.floorDiv(span, step) > 200_000) step = pickStep(src.interval, span, 200_000);
            long start = startRaw - Math.floorMod(startRaw, step);
            Proto.checkQuery(start, end, step, List.of());
            List<String> names = new ArrayList<>();
            if (seriesArg != null) {
                for (String n : seriesArg.split(",", -1)) if (!n.isEmpty()) names.add(n);
            } else {
                for (String n : src.names) if (summaryWanted(n)) names.add(n);
            }
            int nb = (int) Math.floorDiv(end - start + step - 1, step);
            double[][] cols = new double[names.size()][];
            for (int k = 0; k < names.size(); k++) {
                double[] col = new double[nb];
                Arrays.fill(col, Double.NaN);
                Proto.RFrame f = src.query(List.of(names.get(k)), start, end, step);
                Proto.RSeries s = f.series[0];
                int[] bn = s.n(), bavg = s.avg();
                for (int i = 0; i < bn.length; i++) {
                    if (bn[i] > 0 && i < nb) col[i] = real(bavg[i], s.scale());
                }
                cols[k] = col;
            }
            double[] wallCol = null;
            if (withWall) {
                List<String> inputs = new ArrayList<>();
                Energy.inputs(src.names, inputs);
                if (!inputs.isEmpty()) {
                    Proto.RFrame f = src.query(inputs, start, end, step);
                    double[] wc = new double[nb];
                    Arrays.fill(wc, Double.NaN);
                    for (int i = 0; i < Math.min(nb, f.nb); i++) {
                        Energy.Wall w = Energy.wall(look(f, i), src.names, src.params());
                        if (w != null) wc[i] = w.w();
                    }
                    wallCol = wc;
                }
            }
            Sys.Out out = new Sys.Out();
            try {
                out.write("time,unix");
                for (String n : names) {
                    out.byte_(',');
                    out.write(n);
                }
                if (wallCol != null) out.write(",wall_w");
                out.byte_('\n');
                // each row formatted straight into the output buffer
                for (int i = 0; i < nb; i++) {
                    boolean any = false;
                    for (double[] col : cols) any = any || !Double.isNaN(col[i]);
                    if (!any) continue;
                    long t = start + (long) i * step;
                    Sys.Tm tm = Sys.localTm(t);
                    out.pad0(tm.year + 1900, 4);
                    out.byte_('-');
                    out.pad0(tm.mon + 1, 2);
                    out.byte_('-');
                    out.pad0(tm.mday, 2);
                    out.byte_('T');
                    out.pad0(tm.hour, 2);
                    out.byte_(':');
                    out.pad0(tm.min, 2);
                    out.byte_(':');
                    out.pad0(tm.sec, 2);
                    out.byte_(',');
                    out.num(t);
                    for (double[] col : cols) {
                        out.byte_(',');
                        if (!Double.isNaN(col[i])) out.fmt(col[i], -1);
                    }
                    if (wallCol != null) {
                        out.byte_(',');
                        if (!Double.isNaN(wallCol[i])) out.fmt(wallCol[i], 1);
                    }
                    out.byte_('\n');
                }
            } finally {
                out.flush();
            }
        } finally {
            src.close();
        }
    }
}
