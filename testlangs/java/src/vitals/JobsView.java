package vitals;

import java.util.Arrays;
import java.util.Comparator;
import java.util.List;
import java.util.Map;
import vitals.Term.Screen;

/**
 * TUI jobs view (jobsview.zig): live agent-coord jobs (reserved vs used
 * cores, memory, GPU, power, energy) plus jobs that ended in the last 24 h.
 * Data comes from the daemon's 'j' request every 2 s.
 */
public final class JobsView {
    private JobsView() {}

    static final int MAX_ROWS = 48;

    // jobs.zig messages (private copies until Jobs.java has them)
    static final String MSG_OFF = "job tracking is off on this host (jobs = false in its vitals config)";
    static final String MSG_OLD = "this host's vitals daemon does not track agent-coord jobs (an older version)";
    static final String MSG_NO_AGENT_COORD = "agent-coord not found on this host (no state.json): no jobs to track";

    static final class Row {
        String lease = "";
        String label = "";
        String as = "";
        String locks = "";
        double wall = 0;
        double resCores = 0;
        double resMem = 0; // bytes (agent-coord "mem")
        Double coresNow = null;
        double coresAvg = 0;
        double coresP95 = 0;
        Double memNow = null; // MiB
        double memPeak = 0; // bytes
        Double vram = null; // MiB
        double vramPeak = 0;
        Double sm = null;
        double smAvg = 0;
        Double watts = null;
        double eWh = 0;
        double end = 0;
        /** NaN = null */
        final float[] spark = new float[60];

        Row() {
            Arrays.fill(spark, Float.NaN);
        }
    }

    public static final class View {
        public long lastReqNs = 0;
        final Row[] live = new Row[MAX_ROWS];
        int nLive = 0;
        final Row[] done = new Row[MAX_ROWS];
        int nDone = 0;
        public boolean have = false;
        /** Last jobs answer as received (the per-host cache keeps a copy). */
        public byte[] raw = new byte[0];
        /** When the shown list was cached (restored from the host cache), or 0 when fresh. */
        public long cachedAt = 0;
        public Double price = null;
        public String currency = "$";
        /** The host is macOS: jobs are process trees. */
        public boolean macos = false;
        /** The daemon's config turns job tracking off (info `jobs=0`). */
        public boolean off = false;
        /** agent-coord's state.json exists on the host (older daemons: assumed). */
        public boolean agentCoord = true;

        public View() {}

        public static View init() {
            return new View();
        }

        public void deinit() {}

        public int nLive() { return nLive; }

        public int nDone() { return nDone; }

        public void maybeRequest(Proto.Conn cn) {
            long now = Sys.monoNs();
            if (now - lastReqNs < 2_000_000_000L && lastReqNs != 0) return;
            lastReqNs = now;
            Codec.Buf b = new Codec.Buf(16);
            b.u32(9);
            b.byte_('j');
            b.i64(Sys.now() - 86400);
            try {
                cn.send(b);
            } catch (VErr e) { /* ignore */ }
        }

        /** A jobs answer from the daemon: fresh. */
        public void onJobs(byte[] payload) {
            raw = payload.clone();
            cachedAt = 0;
            parse(Sys.str(payload));
        }

        public void onJobs(String payload) {
            onJobs(Sys.bytes(payload));
        }

        /** Show a cached answer saved at `saved` (marked with its age). */
        public void restore(byte[] payload, long saved) {
            raw = payload.clone();
            parse(Sys.str(payload));
            cachedAt = have ? saved : 0;
        }

        public void restore(String payload, long saved) {
            restore(Sys.bytes(payload), saved);
        }

        /** Hand the last answer to the host cache (raw is left empty). */
        public byte[] takeRaw() {
            byte[] r = raw;
            raw = new byte[0];
            return r;
        }

        /** Forget the shown list (host switch): loading until an answer comes. */
        public void reset() {
            have = false;
            nLive = 0;
            nDone = 0;
            cachedAt = 0;
            raw = new byte[0];
            lastReqNs = 0;
        }

        void parse(String payload) {
            Object val = Json.parseOrNull(payload);
            Map<String, Object> o = Json.obj(val);
            if (o == null) return;
            Object ac = o.get("agent_coord");
            agentCoord = ac == null || !(ac instanceof Boolean b && !b);
            nLive = fill(live, o.get("live"));
            nDone = fill(done, o.get("done"));
            // most recent first (std.mem.sort and Arrays.sort are both stable)
            Arrays.sort(done, 0, nDone, desc(r -> r.end));
            Arrays.sort(live, 0, nLive, desc(r -> r.watts != null ? r.watts : 0));
            have = true;
        }

        interface Key {
            double of(Row r);
        }

        /** lt(x, y) = key(x) > key(y), as a comparator (equal otherwise). */
        static Comparator<Row> desc(Key k) {
            return (x, y) -> {
                double a = k.of(x), b = k.of(y);
                return a > b ? -1 : b > a ? 1 : 0;
            };
        }

        static int fill(Row[] rows, Object arr) {
            List<Object> x = Json.arr(arr);
            if (x == null) return 0;
            int n = 0;
            for (Object ov : x) {
                Map<String, Object> m = Json.obj(ov);
                if (m == null || n == MAX_ROWS) continue;
                Row r = new Row();
                r.lease = str(m.get("lease"));
                r.label = str(m.get("label"));
                r.as = str(m.get("as"));
                r.locks = str(m.get("locks"));
                r.wall = or0(num(m.get("wall")));
                r.resCores = or0(num(m.get("res_cores")));
                r.resMem = or0(num(m.get("res_mem")));
                r.coresAvg = or0(num(m.get("cores_avg")));
                r.coresP95 = or0(num(m.get("cores_p95")));
                r.memPeak = or0(num(m.get("mem_peak")));
                r.vramPeak = or0(num(m.get("vram_peak")));
                r.smAvg = or0(num(m.get("sm_avg")));
                r.eWh = or0(num(m.get("e_wh")));
                r.end = or0(num(m.get("end")));
                Map<String, Object> nw = Json.obj(m.get("now"));
                if (nw != null) {
                    r.coresNow = num(nw.get("cpu"));
                    r.memNow = num(nw.get("mem"));
                    r.vram = num(nw.get("vram"));
                    r.sm = num(nw.get("sm"));
                    r.watts = num(nw.get("w"));
                }
                List<Object> sp = Json.arr(m.get("spark"));
                if (sp != null) {
                    for (int i = 0; i < sp.size(); i++) {
                        if (i >= r.spark.length) break;
                        Double f = num(sp.get(i));
                        r.spark[i] = f != null ? (float) (double) f : Float.NaN;
                    }
                }
                rows[n++] = r;
            }
            return n;
        }

        static double or0(Double v) {
            return v == null ? 0 : v;
        }

        static String str(Object x) {
            return x instanceof String s ? s : "";
        }

        static Double num(Object x) {
            if (x instanceof Long l) return (double) l;
            if (x instanceof Double d) return d;
            if (x instanceof Json.NumStr ns) return Sys.parseFloat(ns.text());
            return null;
        }

        /** sys.clampUsize(s, maxInt(u64)) as an unsigned long. */
        static long clampU64(double v) {
            if (Double.isNaN(v) || v <= 0) return 0;
            if (v >= 0x1p64) return -1L;
            if (v >= 0x1p63) return (long) (v - 0x1p63) + Long.MIN_VALUE;
            return (long) v;
        }

        static String dur(double sIn) {
            long s = clampU64(sIn);
            String r;
            if (Long.compareUnsigned(s, 3600) < 0) {
                r = s / 60 + "m" + Sys.pad0(s % 60, 2) + "s";
            } else if (Long.compareUnsigned(s, 86400) < 0) {
                r = s / 3600 + "h" + Sys.pad0(s % 3600 / 60, 2) + "m";
            } else {
                r = Long.toUnsignedString(Long.divideUnsigned(s, 86400)) + "d"
                        + Sys.pad0(Long.remainderUnsigned(s, 86400) / 3600, 2) + "h";
            }
            return Tui.fit(32, r, "?");
        }

        static String name(Row r) {
            return !r.label.isEmpty() ? r.label : r.lease;
        }

        static final String LOADING = Sys.u("loading…");
        static final String TITLE = Sys.u(" · jobs");
        static final int[] BARS = {' ', 0x2581, 0x2582, 0x2583, 0x2584, 0x2585, 0x2586, 0x2587, 0x2588};

        /**
         * `tracked`: null while the host's info is unknown, false when its
         * daemon does not track agent-coord jobs (`off`, or an older daemon).
         */
        public void draw(Screen s, String host, boolean connected, Boolean tracked) {
            int y = 0;
            s.text(0, y, host, Term.BOLD, s.w);
            int hw = Tui.ulen(host); // columns, not bytes
            int tx = hw + s.text(hw, y, TITLE, Term.DIM, Math.max(0, s.w - hw));
            if (cachedAt != 0 && have) {
                long age = Math.max(0, Sys.now() - cachedAt);
                s.text(tx, y, Tui.fit(48, Sys.u(" · cached ") + age + "s ago", ""), Term.DIM, Math.max(0, s.w - tx));
            }
            y += 1;
            if (!connected) {
                s.text(0, y + 1, "jobs need a daemon (vitals daemon)", Term.DIM, s.w);
                return;
            }
            if (tracked == null) {
                s.text(0, y + 1, LOADING, Term.DIM, s.w);
                return;
            }
            if (!tracked) {
                s.text(0, y + 1, off ? MSG_OFF : MSG_OLD, Term.DIM, s.w);
                return;
            }
            if (!have) {
                s.text(0, y + 1, LOADING, Term.DIM, s.w);
                return;
            }
            int w = s.w;
            // live jobs: two lines each
            s.repeat(0, y, 0x2500, w, Term.DIM);
            s.text(2, y, " running " + nLive + " ", Term.BOLD, w);
            y += 1;
            if (nLive == 0) {
                s.text(0, y, agentCoord ? "no agent-coord jobs running" : MSG_NO_AGENT_COORD, Term.DIM, w);
                y += 1;
            }
            int nameW = Math.min(28, w / 4);
            for (int k = 0; k < nLive; k++) {
                Row r = live[k];
                if (y + 2 >= s.h) break;
                s.text(0, y, name(r), Term.BOLD, nameW);
                int x = nameW + 1;
                String who = Sys.fmtCut(256, r.as + " " + r.lease);
                s.text(x, y, who, Term.DIM, Math.max(0, w - x));
                String wall = dur(r.wall);
                if (w > wall.length()) s.text(w - wall.length(), y, wall, Term.DIM, wall.length());
                y += 1;
                // cores: used/reserved bar + sparkline
                double cn = r.coresNow != null ? r.coresNow : 0;
                Double pct = r.resCores > 0 ? cn / r.resCores * 100 : null;
                String head = Tui.fit(256, "CPU " + ZigFmt.padLeft(ZigFmt.fmt(cn, 2), 5) + "/" + ZigFmt.padRight(ZigFmt.fmt(r.resCores, 1), 4), "");
                x = s.text(0, y, head, Tui.pctColor(pct), w);
                x += 1;
                int sw = Math.min(30, w / 4);
                float top = (float) Graph.zmax(r.resCores, 1);
                for (float p : r.spark) if (!Float.isNaN(p)) top = (float) Graph.zmax(top, p);
                for (int i = 0; i < sw; i++) {
                    int idx = r.spark.length - sw + i;
                    float val = r.spark[idx];
                    if (Float.isNaN(val)) continue;
                    float q = val / top * 8;
                    int lvl = (int) Sys.clampUsize(Sys.roundF(q), 8);
                    long sty = r.resCores > 0 && val > r.resCores * 1.05 ? Term.fgc(Term.RED) : Term.fgc(Term.CYAN);
                    s.put(x + i, y, BARS[lvl], sty);
                }
                x += sw + 2;
                String mem = Tui.fit(256, "mem " + Tui.human(16, (r.memNow != null ? r.memNow : 0) * 1024 * 1024, "") + " pk "
                        + Tui.human(16, r.memPeak, "") + "/" + (r.resMem > 0 ? Tui.human(16, r.resMem, "") : "-"), "");
                x += s.text(x, y, mem, Term.PLAIN, Math.max(0, w - x)) + 2;
                if (r.vram != null || r.vramPeak > 0) {
                    String g = Tui.fit(256, "GPU " + ZigFmt.fmt(r.sm != null ? r.sm : 0, 0) + "% "
                            + Tui.human(16, (r.vram != null ? r.vram : 0) * 1024 * 1024, ""), "");
                    x += s.text(x, y, g, Tui.pctColor(r.sm), Math.max(0, w - x)) + 2;
                }
                String pw = Tui.fit(256, (r.watts != null ? Tui.fit(16, Tui.wattsStr(r.watts), "?") : "n/a") + " "
                        + ZigFmt.fmt(r.eWh, 1) + "Wh" + costStr(r.eWh), "");
                if (w > x + pw.length()) s.text(w - pw.length(), y, pw, Term.fgc(Term.YELLOW), pw.length());
                else s.text(x, y, pw, Term.fgc(Term.YELLOW), Math.max(0, w - x));
                y += 1;
            }
            // finished jobs: one line each
            if (y + 2 < s.h) {
                s.repeat(0, y, 0x2500, w, Term.DIM);
                s.text(2, y, " ended in 24h: " + nDone + " ", Term.BOLD, w);
                y += 1;
            }
            for (int k = 0; k < nDone; k++) {
                Row r = done[k];
                if (y + 1 >= s.h) break;
                s.text(0, y, name(r), Term.PLAIN, nameW);
                Sys.Tm tm = Sys.localTm(Sys.satI64(r.end));
                String line = Tui.fit(256, Sys.pad0(tm.hour, 2) + ":" + Sys.pad0(tm.min, 2) + " "
                        + ZigFmt.padLeft(dur(r.wall), 7) + " cores " + ZigFmt.fmt(r.coresAvg, 1) + "/" + ZigFmt.fmt(r.resCores, 1)
                        + " p95 " + ZigFmt.fmt(r.coresP95, 1) + "  pk " + Tui.human(16, r.memPeak, "") + "  "
                        + ZigFmt.fmt(r.eWh, 1) + "Wh" + costStr(r.eWh), "");
                boolean over = r.resCores > 0 && r.coresP95 > r.resCores * 1.1;
                s.text(nameW + 1, y, line, over ? Term.fgc(Term.YELLOW) : Term.DIM, Math.max(0, w - (nameW + 1)));
                y += 1;
            }
            String foot = macos
                    ? Sys.u("j back · q quits · cores used/reserved · energy measured per process · pressure, GPU n/a")
                    : Sys.u("j back · q quits · cores used/reserved · energy apportioned by CPU share and GPU SM");
            s.text(0, s.h - 1, foot, Term.DIM, w);
        }

        String costStr(double wh) {
            if (price == null) return "";
            return Tui.fit(32, " " + currency + ZigFmt.fmt(wh / 1000 * price, 2), "");
        }
    }
}
