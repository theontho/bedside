package vitals;

import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;

/** `vitals import-host-telemetry DIR` (import.zig). */
public final class Import {
    private Import() {}

    static final long MISSING = Codec.MISSING;
    static final long MAX_IMPORT_TIME = 1L << 34;

    static final class Segment {
        String[] specs;
        long[][] cols;
        LongList[] grow;

        int rows() { return cols.length > 0 ? cols[0].length : 0; }
    }

    static final class LongList {
        long[] a = new long[64];
        int n;

        void add(long v) {
            if (n == a.length) a = Arrays.copyOf(a, n * 2);
            a[n++] = v;
        }

        long[] toArray() { return Arrays.copyOf(a, n); }
    }

    static final class Table {
        String host = "";
        final List<Segment> segments = new ArrayList<>();
    }

    static String specName(String spec) {
        int i = spec.indexOf('/');
        return i >= 0 ? spec.substring(0, i) : spec;
    }

    static long specScale(String spec) {
        int i = spec.indexOf('/');
        if (i < 0) return 1;
        Long v = Sys.parseInt(spec.substring(i + 1), 0, 0xffffffffL);
        return Math.max(1, v == null ? 1 : v);
    }

    static final int PARSE_OK = 0, PARSE_INVALID = 1, PARSE_OVERFLOW = 2;

    /**
     * std.fmt.parseInt (i64 or u64) over s[b, e), in place: the value, with
     * {@link #err} PARSE_OK, PARSE_INVALID (InvalidCharacter) or PARSE_OVERFLOW.
     */
    static final class IntParser {
        int err;

        long parse(String s, int b, int e, boolean unsigned) {
            err = PARSE_OK;
            if (b >= e) return fail(PARSE_INVALID);
            int i = b;
            boolean neg = false;
            char c0 = s.charAt(b);
            if (c0 == '+' || c0 == '-') {
                neg = c0 == '-';
                i++;
            }
            if (i == e) return fail(PARSE_INVALID);
            if (s.charAt(i) == '_' || s.charAt(e - 1) == '_') return fail(PARSE_INVALID);
            long acc = 0;
            boolean started = false;
            for (; i < e; i++) {
                char c = s.charAt(i);
                if (c == '_') continue;
                if (c < '0' || c > '9') return fail(PARSE_INVALID);
                int d = c - '0';
                if (unsigned) {
                    if (acc != 0) {
                        if (Math.unsignedMultiplyHigh(acc, 10) != 0) return fail(PARSE_OVERFLOW);
                        acc *= 10;
                    } else if (neg) {
                        if (d != 0) return fail(PARSE_OVERFLOW);
                        continue;
                    }
                    long r = acc + d;
                    if (Long.compareUnsigned(r, acc) < 0) return fail(PARSE_OVERFLOW);
                    acc = r;
                } else {
                    try {
                        if (acc != 0) acc = Math.multiplyExact(acc, 10L);
                        else if (neg && !started) {
                            acc = -d;
                            started = true;
                            continue;
                        }
                        acc = neg ? Math.subtractExact(acc, d) : Math.addExact(acc, d);
                    } catch (ArithmeticException x) {
                        return fail(PARSE_OVERFLOW);
                    }
                }
            }
            return acc;
        }

        private long fail(int code) {
            err = code;
            return 0;
        }
    }

    /** std.fmt.parseInt with its error names (InvalidCharacter / Overflow). */
    static long parseIntErr(String s, boolean unsigned) {
        IntParser p = new IntParser();
        long v = p.parse(s, 0, s.length(), unsigned);
        if (p.err != PARSE_OK) throw new VErr(p.err == PARSE_OVERFLOW ? "Overflow" : "InvalidCharacter");
        return v;
    }

    /**
     * Parse decompressed .htz text or live .csv text in place: lines and
     * fields are index ranges of `text`, integers parsed from those ranges
     * (Zig: slices), so no String per line or field and no boxing.
     */
    static Table parseTable(String text, boolean archive) {
        Table t = new Table();
        final int len = text.length();
        IntParser ip = new IntParser();
        long[] vals = archive ? null : new long[512];
        int pos = 0; // start of the next line; pos > len: no more lines
        Segment cur = null;
        while (pos <= len) {
            int ls = pos;
            int le = text.indexOf('\n', pos);
            if (le < 0) le = len;
            pos = le + 1;
            if (ls == le) continue;
            if (text.charAt(ls) == '#') {
                String line = text.substring(ls, le);
                if (line.startsWith("#ht1")) {
                    for (String word : line.split(" ", -1)) if (word.startsWith("host=")) t.host = word.substring(5);
                } else if (line.startsWith("#cols ")) {
                    Segment sg = new Segment();
                    sg.specs = line.substring(6).split(",", -1);
                    sg.cols = new long[sg.specs.length][];
                    for (int k = 0; k < sg.cols.length; k++) sg.cols[k] = new long[0];
                    sg.grow = archive ? new LongList[0] : new LongList[sg.cols.length];
                    for (int k = 0; k < sg.grow.length; k++) sg.grow[k] = new LongList();
                    t.segments.add(sg);
                    cur = sg;
                    if (archive) {
                        if (pos > len) throw new VErr("Corrupt");
                        int rs = pos;
                        int re = text.indexOf('\n', pos);
                        if (re < 0) re = len;
                        pos = re + 1;
                        if (!text.startsWith("#rows ", rs) || rs + 6 > re) throw new VErr("Corrupt");
                        int nb = rs + 6, ne = re;
                        while (nb < ne && (text.charAt(nb) == ' ' || text.charAt(nb) == '\r')) nb++;
                        while (ne > nb && (text.charAt(ne - 1) == ' ' || text.charAt(ne - 1) == '\r')) ne--;
                        long nrows = ip.parse(text, nb, ne, true);
                        if (ip.err != PARSE_OK) throw new VErr(ip.err == PARSE_OVERFLOW ? "Overflow" : "InvalidCharacter");
                        for (int ci = 0; ci < sg.cols.length; ci++) {
                            if (pos > len) throw new VErr("Corrupt");
                            int cs = pos;
                            int ce = text.indexOf('\n', pos);
                            if (ce < 0) ce = len;
                            pos = ce + 1;
                            if (Long.compareUnsigned(nrows, (Long.MAX_VALUE / 8)) > 0) throw new VErr("OutOfMemory");
                            // a column line holds at most len+1 fields: with more rows
                            // the line is only checked (it cannot match, Corrupt below)
                            long[] col = nrows > (long) (ce - cs) + 1 ? null : new long[(int) nrows];
                            long prev = 0;
                            int k = 0;
                            if (nrows > 0) {
                                int st = cs;
                                while (true) {
                                    int comma = text.indexOf(',', st, ce);
                                    int fe = comma < 0 ? ce : comma;
                                    if (k >= nrows) throw new VErr("Corrupt");
                                    if (st == fe) {
                                        if (col != null) col[k] = MISSING;
                                    } else {
                                        long delta = ip.parse(text, st, fe, false);
                                        if (ip.err != PARSE_OK) throw new VErr(ip.err == PARSE_OVERFLOW ? "Overflow" : "InvalidCharacter");
                                        long r = prev + delta;
                                        if (((prev ^ r) & (delta ^ r)) < 0) throw new VErr("Corrupt");
                                        prev = r;
                                        if (col != null) col[k] = prev;
                                    }
                                    k++;
                                    if (comma < 0) break;
                                    st = comma + 1;
                                }
                            }
                            if (k != nrows || col == null) throw new VErr("Corrupt");
                            sg.cols[ci] = col;
                        }
                    }
                }
                continue;
            }
            if (archive) continue;
            if (cur == null) continue;
            int n = 0;
            boolean ok = true;
            int st = ls;
            while (true) {
                int comma = text.indexOf(',', st, le);
                int fe = comma < 0 ? le : comma;
                if (n >= vals.length) {
                    ok = false;
                    break;
                }
                if (st == fe) vals[n] = MISSING;
                else {
                    long v = ip.parse(text, st, fe, false);
                    if (ip.err != PARSE_OK) {
                        ok = false;
                        break;
                    }
                    vals[n] = v;
                }
                n++;
                if (comma < 0) break;
                st = comma + 1;
            }
            if (!ok || n != cur.specs.length || vals[0] == MISSING) continue;
            for (int i = 0; i < cur.grow.length; i++) cur.grow[i].add(vals[i]);
        }
        for (Segment sg : t.segments) for (int i = 0; i < sg.grow.length; i++) sg.cols[i] = sg.grow[i].toArray();
        for (Segment sg : t.segments) {
            if (sg.cols.length > 0) for (long ts : sg.cols[0]) if (ts < 0 || ts >= MAX_IMPORT_TIME) throw new VErr("Corrupt");
        }
        return t;
    }

    record Target(String name, long scale, double mul) {
        Target(String name, long scale) { this(name, scale, 1); }
    }

    static final String[][] FIXED = {
        {"cpu", "cpu", "10"}, {"usr", "cpu.usr", "1"}, {"sys", "cpu.sys", "1"}, {"iow", "cpu.iow", "1"}, {"nic", "cpu.nice", "1"},
        {"load1", "load1", "100"}, {"run", "procs.run", "1"}, {"blk", "procs.blk", "1"}, {"forks", "forks", "1"},
        {"mused", "mem.used", "1"}, {"mavail", "mem.avail", "1"}, {"mcache", "mem.cache", "1"}, {"swap", "swap.used", "1"},
        {"zorig", "zram.orig", "1"}, {"zmem", "zram.mem", "1"}, {"arc", "arc.size", "1"}, {"therm", "thermal", "1"},
        {"batt", "batt", "1"}, {"ac", "ac", "1"}, {"procs", "procs", "1"},
    };

    /** host-telemetry metric -> vitals series (null = drop). */
    static Target mapName(String name) {
        for (String[] f : FIXED) if (name.equals(f[0])) return new Target(f[1], Long.parseLong(f[2]));
        if (name.startsWith("st.")) {
            String rest = name.substring(3);
            boolean full = rest.endsWith("f");
            String base = full ? rest.substring(0, rest.length() - 1) : rest;
            return new Target("psi." + base + (full ? ".f" : ""), 1, 0.1);
        }
        if (name.startsWith("psi.")) return null;
        if (name.startsWith("ag.")) return new Target(name, 1);
        if (name.startsWith("t.")) return new Target(name, 1);
        if ((name.startsWith("d.") && !name.endsWith(".io")) || name.startsWith("n.")) return new Target(name, 1);
        if (name.equals("p.in") || name.equals("p.batt")) return new Target("ht." + name, 10);
        if (name.startsWith("p.")) return new Target(name, 10);
        if (name.length() > 3 && name.charAt(0) == 'g' && name.charAt(1) >= '0' && name.charAt(1) <= '9')
            return new Target(name, name.endsWith(".pw") ? 10 : 1);
        return new Target("ht." + name, 0);
    }

    static long convert(long v, long fromScale, Target tgt) {
        long scale = tgt.scale() == 0 ? fromScale : tgt.scale();
        if (scale == fromScale && tgt.mul() == 1) return v;
        double real = (double) v / (double) Math.max(fromScale, 1) * tgt.mul();
        return Sys.satI64(Sys.round(real * (double) scale));
    }

    static final class Stats {
        long hours, skipped, rawChunks, bucketsFiles, rows;
    }

    record Mapped(Target tgt, long fromScale) {}

    public static void run(Config cfg, String srcDir) {
        Sys.mkdirp(cfg.dataDir);
        String lp = cfg.dataDir + "/lock";
        if (lp.length() >= 1023) throw new VErr("NameTooLong");
        int lockFd = -1;
        java.nio.channels.FileChannel lockCh = null;
        java.nio.channels.FileLock lockObj = null;
        if (Sys.IS_WINDOWS) {
            try {
                lockCh = java.nio.channels.FileChannel.open(java.nio.file.Path.of(lp),
                        java.nio.file.StandardOpenOption.READ,
                        java.nio.file.StandardOpenOption.WRITE,
                        java.nio.file.StandardOpenOption.CREATE);
            } catch (java.nio.file.AccessDeniedException e) {
                throw new VErr("Access");
            } catch (java.io.IOException e) {
                throw new VErr("NotFound");
            }
        } else {
            lockFd = Native.open(lp, Native.O_RDWR | Native.O_CREAT, 0600);
            if (lockFd < 0) throw new VErr(Sys.exists(lp) ? "Access" : "NotFound");
        }
        Codec.Scratch scratch = new Codec.Scratch();
        Store.Batch batch = new Store.Batch(cfg.dataDir);
        Sys.Out out = new Sys.Out();
        try {
            if (Sys.IS_WINDOWS) {
                try {
                    lockObj = lockCh.tryLock();
                } catch (java.io.IOException | java.nio.channels.OverlappingFileLockException e) {
                    lockObj = null;
                }
                if (lockObj == null) {
                    Sys.eprint("vitals: the daemon is using " + cfg.dataDir + "; stop it first (or import into another --data directory)\n");
                    throw new VErr("BadArgs");
                }
            } else if (Native.flock(lockFd, Native.LOCK_EX | Native.LOCK_NB) != 0) {
                Sys.eprint("vitals: the daemon is using " + cfg.dataDir + "; stop it first (or import into another --data directory)\n");
                throw new VErr("BadArgs");
            }
            Stats st = new Stats();
            List<String> rawDays = new ArrayList<>();
            List<String> m1Days = new ArrayList<>();
            long now = Sys.now();
            String me = Sys.hostname();
            for (String tierName : new String[] {"raw", "1m", "15m"}) {
                String dir = srcDir + "/" + tierName;
                if (dir.length() > 1024) throw new VErr("NoSpaceLeft");
                List<String> files = new ArrayList<>();
                List<String> names = Sys.listDir(dir);
                if (names != null) {
                    for (String name : names) {
                        if (name.length() != 14 || !(name.endsWith(".htz") || name.endsWith(".csv"))) continue;
                        files.add(name);
                    }
                }
                files.sort(null); // Latin-1 chars compare as bytes
                for (String name : files) {
                    String day = name.substring(0, 10);
                    if (!tierName.equals("raw")) {
                        boolean covered = rawDays.contains(day);
                        if (tierName.equals("15m")) covered = covered || m1Days.contains(day);
                        if (covered) continue;
                    }
                    String path = dir + "/" + name;
                    if (path.length() >= 1023) throw new VErr("NameTooLong");
                    byte[] blob;
                    try {
                        blob = Sys.readFile(path, 1L << 30);
                    } catch (VErr e) {
                        out.print(path + ": " + e.name + "\n");
                        continue;
                    }
                    boolean archive = name.endsWith(".htz");
                    String text;
                    Table table;
                    try {
                        text = archive ? Sys.str(Xz.decode(blob)) : Sys.str(blob);
                        table = parseTable(text, archive);
                    } catch (VErr e) {
                        out.print(path + ": " + e.name + "\n");
                        continue;
                    } catch (OutOfMemoryError e) {
                        out.print(path + ": OutOfMemory\n");
                        continue;
                    }
                    if (!table.host.isEmpty() && !table.host.equals(me))
                        out.print("note: " + name + " was recorded on host '" + table.host + "', importing into this host's data\n");
                    long nrows = 0;
                    for (Segment sg : table.segments) nrows += sg.rows();
                    st.rows += nrows;
                    if (tierName.equals("raw")) {
                        rawDays.add(day);
                        importRaw(cfg, scratch, table, now, st, batch);
                    } else {
                        if (tierName.equals("1m")) m1Days.add(day);
                        Store.Tier[] targets = tierName.equals("1m") ? new Store.Tier[] {cfg.tiers.m1, cfg.tiers.m15} : new Store.Tier[] {cfg.tiers.m15};
                        importBuckets(cfg, scratch, table, targets, now, st, batch);
                    }
                    if (batch.size() >= Store.Batch.LIMIT) batch.flush();
                    out.print(tierName + "/" + name + ": " + nrows + " rows\n");
                }
            }
            batch.flush();
            out.print("imported " + st.rows + " rows: " + st.hours + " raw hours (" + st.rawChunks + " raw chunks written, " + st.skipped
                    + " hours skipped because vitals already has them), " + st.bucketsFiles + " rollup-only files\n");
        } finally {
            out.flush();
            batch.deinit();
            if (lockObj != null) try { lockObj.release(); } catch (java.io.IOException e) { /* ignore */ }
            if (lockCh != null) try { lockCh.close(); } catch (java.io.IOException e) { /* ignore */ }
            if (lockFd >= 0) Native.close(lockFd);
        }
    }

    static Mapped[] mapSegment(Segment sg) {
        Mapped[] m = new Mapped[sg.specs.length];
        for (int i = 0; i < sg.specs.length; i++) {
            String name = specName(sg.specs[i]);
            if (i == 0 || name.equals("n") || name.endsWith("~max")) continue;
            Target tgt = mapName(name);
            if (tgt == null) continue;
            m[i] = new Mapped(tgt, specScale(sg.specs[i]));
        }
        return m;
    }

    static void importRaw(Config cfg, Codec.Scratch scratch, Table t, long now, Stats st, Store.Batch batch) {
        long iv = cfg.tiers.raw.interval;
        int slots = cfg.tiers.raw.slots();
        long lo = Long.MAX_VALUE, hi = Long.MIN_VALUE;
        for (Segment sg : t.segments) {
            if (sg.rows() > 0) {
                lo = Math.min(lo, sg.cols[0][0]);
                hi = Math.max(hi, sg.cols[0][sg.rows() - 1]);
            }
        }
        if (lo > hi) return;
        Mapped[][] maps = new Mapped[t.segments.size()][];
        for (int i = 0; i < maps.length; i++) maps[i] = mapSegment(t.segments.get(i));
        int[] cursor = new int[t.segments.size()];
        String rawDir = Store.tierDir(cfg.dataDir, "raw");
        Sys.mkdirp(rawDir);
        for (long h = lo - Math.floorMod(lo, 3600); h <= hi; h += 3600) {
            if (h + 3600 > now - Math.floorMod(now, 3600)) break;
            boolean exists = Sys.exists(batch.path(rawDir, Store.chunkName(h)));
            List<Store.RawSeries> raws = new ArrayList<>();
            boolean any = false;
            for (int si = 0; si < t.segments.size(); si++) {
                Segment sg = t.segments.get(si);
                Mapped[] m = maps[si];
                long[] times = sg.cols[0];
                int r = cursor[si];
                while (r < times.length && times[r] < h) r++;
                int first = r;
                while (r < times.length && times[r] < h + 3600) r++;
                cursor[si] = r;
                if (r == first || exists) continue;
                for (int ci = 0; ci < m.length; ci++) {
                    Mapped mp = m[ci];
                    if (mp == null) continue;
                    long[] slotVals = null;
                    long scale = mp.tgt().scale() == 0 ? mp.fromScale() : mp.tgt().scale();
                    for (Store.RawSeries rs : raws) if (rs.name().equals(mp.tgt().name())) slotVals = rs.vals();
                    if (slotVals == null) {
                        slotVals = new long[slots];
                        Arrays.fill(slotVals, MISSING);
                        raws.add(new Store.RawSeries(mp.tgt().name(), scale, slotVals));
                    }
                    for (int row = first; row < r; row++) {
                        long v = sg.cols[ci][row];
                        if (v == MISSING) continue;
                        long slotI = Math.floorDiv(times[row] - h, iv);
                        if (slotI < 0 || slotI >= slots) continue;
                        slotVals[(int) slotI] = convert(v, mp.fromScale(), mp.tgt());
                        any = true;
                    }
                }
            }
            if (exists) {
                st.skipped++;
                continue;
            }
            if (!any) continue;
            st.hours++;
            if (h + 3600 > now - cfg.tiers.raw.retention) {
                Store.ChunkWriter w = new Store.ChunkWriter(scratch, Store.KIND_RAW, h, iv, slots);
                for (Store.RawSeries rs : raws) w.addSeries(rs.name(), rs.scale(), new long[][] {rs.vals()});
                batch.write(rawDir, Store.chunkName(h), w.finish());
                st.rawChunks++;
            }
            for (Store.Tier tier : cfg.tiers.rollups()) {
                if (h + 3600 <= now - tier.retention) continue;
                Store.rollupInto(scratch, cfg.dataDir, tier, h, iv, raws, batch);
            }
            if (batch.size() >= Store.Batch.LIMIT) batch.flush();
        }
    }

    static void importBuckets(Config cfg, Codec.Scratch scratch, Table t, Store.Tier[] targets, long now, Stats st, Store.Batch batch) {
        List<Store.BucketSeries> list = new ArrayList<>();
        for (Segment sg : t.segments) {
            int rows = sg.rows();
            if (rows == 0) continue;
            long[] times = sg.cols[0];
            long width = 0;
            for (int r = 1; r < rows; r++) {
                long d = times[r] - times[r - 1];
                if (d > 0 && (width == 0 || d < width)) width = d;
            }
            if (width <= 0) width = Math.floorMod(times[0], 900) == 0 ? 900 : 60;
            if (width > 7 * 86400) continue;
            long start = times[0];
            long spanI = Math.floorDiv(times[rows - 1] - start, width) + 1;
            if (spanI <= 0) continue;
            if (spanI > Integer.MAX_VALUE - 16) throw new VErr("OutOfMemory");
            int span = (int) spanI;
            long[] nCol = null;
            for (int i = 0; i < sg.specs.length; i++) if (specName(sg.specs[i]).equals("n")) nCol = sg.cols[i];
            Mapped[] m = mapSegment(sg);
            for (int ci = 0; ci < m.length; ci++) {
                Mapped mp = m[ci];
                if (mp == null) continue;
                long[] maxCol = null;
                String base = specName(sg.specs[ci]);
                for (int k = 0; k < sg.specs.length; k++) {
                    String nm = specName(sg.specs[k]);
                    if (nm.length() == base.length() + 4 && nm.startsWith(base) && nm.endsWith("~max")) maxCol = sg.cols[k];
                }
                long[] n, avg, mx;
                try {
                    n = new long[span];
                    avg = new long[span];
                    mx = new long[span];
                } catch (OutOfMemoryError e) {
                    throw new VErr("OutOfMemory");
                }
                boolean any = false;
                for (int r = 0; r < rows; r++) {
                    long v = sg.cols[ci][r];
                    if (v == MISSING) continue;
                    long bi = Math.floorDiv(times[r] - start, width);
                    if (bi < 0 || bi >= span) continue;
                    int b = (int) bi;
                    long cnt = nCol != null ? (nCol[r] == MISSING ? 1 : nCol[r]) : 1;
                    n[b] = Math.max(cnt, 1);
                    avg[b] = convert(v, mp.fromScale(), mp.tgt());
                    long mv = maxCol != null ? (maxCol[r] == MISSING ? v : maxCol[r]) : v;
                    mx[b] = convert(mv, mp.fromScale(), mp.tgt());
                    any = true;
                }
                if (!any) continue;
                long scale = mp.tgt().scale() == 0 ? mp.fromScale() : mp.tgt().scale();
                list.add(new Store.BucketSeries(mp.tgt().name(), scale, start, width, n, avg, avg, mx));
            }
        }
        for (Store.Tier tier : targets) {
            if (list.isEmpty()) break;
            if (list.get(0).start() + 86400 <= now - tier.retention) continue;
            if (Math.floorMod(tier.interval, list.get(0).interval()) != 0) continue;
            Store.mergeBuckets(scratch, cfg.dataDir, tier, list, batch);
        }
        st.bucketsFiles++;
    }
}
