package vitals;

import java.util.List;

/** `vitals status` and `vitals fsck` (status.zig). */
public final class Status {
    private Status() {}

    static final class TierUse {
        long files, bytes, oldest, newest, fullBytes, fullFiles;
    }

    static TierUse tierUse(String root, Store.Tier tier, long now) {
        String dir = Store.tierDir(root, tier.name);
        long[] starts = Store.listChunks(dir);
        TierUse u = new TierUse();
        u.files = starts.length;
        for (int i = 0; i < starts.length; i++) {
            long s = starts[i];
            String p = dir + "/" + s + ".vch";
            if (p.length() >= 1023) throw new VErr("NameTooLong");
            long size = Math.max(Sys.fileSize(p), 0);
            u.bytes += size;
            if (i == 0) u.oldest = s;
            u.newest = s;
            if (Sys.satAdd(s, tier.chunkSecs) <= now && i > 0) {
                u.fullBytes += size;
                u.fullFiles++;
            }
        }
        return u;
    }

    static String l(String s, int w) { return ZigFmt.padRight(s, w); }

    static String r(String s, int w) { return ZigFmt.padLeft(s, w); }

    public static void status(Config cfg) {
        Sys.Out out = new Sys.Out();
        try {
            long now = Sys.now();
            Proto.Conn cn = null;
            try {
                cn = Proto.Conn.open(cfg.socket);
            } catch (VErr e) {
                cn = null;
            }
            if (cn != null) {
                try {
                    Codec.Buf b = new Codec.Buf();
                    int at = Proto.begin(b, 'i');
                    Proto.end(b, at);
                    cn.send(b);
                    String info;
                    try {
                        info = Sys.str(cn.await_(Proto.RESP_INFO, 3000));
                    } catch (VErr e) {
                        info = "";
                    }
                    out.print("daemon     running (" + cfg.socket + ")\n");
                    for (String line : info.split("\n", -1)) if (!line.isEmpty()) out.print("  " + line + "\n");
                } finally {
                    cn.close();
                }
            } else {
                out.print("daemon     not running (no answer on " + cfg.socket + ")\n");
            }
            out.print("data       " + cfg.dataDir + "\n");
            String wp = cfg.dataDir + "/wal";
            if (wp.length() >= 1023) throw new VErr("NameTooLong");
            long w = Sys.fileSize(wp);
            if (w >= 0 && Sys.exists(wp)) out.print("wal        " + Sys.humanBytes((double) w) + "\n");
            double projected = 0;
            out.print(l("tier", 6) + " " + r("files", 6) + " " + r("size", 11) + " " + r("per day", 12) + " " + r("oldest", 17) + "  retention\n");
            for (Store.Tier t : cfg.tiers.all()) {
                TierUse u = tierUse(cfg.dataDir, t, now);
                double perDay = u.fullFiles > 0 ? (double) u.fullBytes / (double) u.fullFiles * 86400.0 / (double) t.chunkSecs : 0;
                projected += perDay * (double) Math.floorDiv(t.retention, 86400);
                out.print(l(t.name, 6) + " " + r(Long.toString(u.files), 6) + " " + r(Sys.humanBytes((double) u.bytes), 11) + " "
                        + r(u.fullFiles > 0 ? Sys.humanBytes(perDay) : "-", 12) + " " + r(u.files > 0 ? Sys.fmtLocal(u.oldest) : "-", 17)
                        + "  " + Math.floorDiv(t.retention, 86400) + "d\n");
            }
            out.print("full-retention projection: " + Sys.humanBytes(projected) + " (from complete chunks so far)\n");
            String jdir = cfg.dataDir + "/jobs";
            if (jdir.length() > 1024) throw new VErr("NoSpaceLeft");
            long jbytes = 0, jfiles = 0;
            List<String> names = Sys.listDir(jdir);
            if (names != null) {
                for (String name : names) {
                    String p2 = jdir + "/" + name;
                    if (p2.length() >= 1023) throw new VErr("NameTooLong");
                    jbytes += Math.max(Sys.fileSize(p2), 0);
                    jfiles++;
                }
            }
            if (jfiles > 0) out.print("jobs       " + jfiles + " files, " + Sys.humanBytes((double) jbytes) + "\n");
        } finally {
            out.flush();
        }
    }

    /** Verify every chunk file; returns the bad count. */
    public static long fsck(Config cfg) {
        Sys.Out out = new Sys.Out();
        long bad = 0, total = 0;
        Codec.DecodeScratch ds = new Codec.DecodeScratch();
        try {
            for (Store.Tier t : cfg.tiers.all()) {
                String dir = Store.tierDir(cfg.dataDir, t.name);
                long[] starts = Store.listChunks(dir);
                long nseries = 0;
                for (long s : starts) {
                    total++;
                    byte[] data;
                    try {
                        data = Store.readChunk(dir, s);
                    } catch (VErr e) {
                        out.print(dir + "/" + s + ".vch: unreadable\n");
                        bad++;
                        continue;
                    }
                    boolean ok;
                    check:
                    {
                        Store.ChunkReader cr;
                        try {
                            cr = Store.ChunkReader.open(data);
                        } catch (VErr e) {
                            ok = false;
                            break check;
                        }
                        if (cr.start != s || cr.interval != t.interval || cr.slots != t.slots())
                            out.print(dir + "/" + s + ".vch: header does not match tier (interval " + cr.interval + ", slots " + cr.slots + ")\n");
                        int slots = (int) cr.slots;
                        long[][] outs = new long[4][slots];
                        while (true) {
                            Store.Entry e;
                            try {
                                e = cr.next();
                            } catch (VErr x) {
                                ok = false;
                                break check;
                            }
                            if (e == null) break;
                            try {
                                Store.decodeEntry(e, outs, slots, ds);
                            } catch (VErr x) {
                                ok = false;
                                break check;
                            }
                            nseries++;
                        }
                        ok = cr.seen == cr.nseries;
                    }
                    if (!ok) {
                        out.print(dir + "/" + s + ".vch: CORRUPT\n");
                        bad++;
                    }
                }
                out.print(l(t.name, 4) + " " + starts.length + " chunks, " + nseries + " series columns checked\n");
            }
            out.print((total - bad) + " of " + total + " chunk files OK\n");
        } finally {
            out.flush();
        }
        return bad;
    }

    /** Development: per-series encoded size of one chunk file. */
    public static void chunkStats(String path) {
        if (path.length() >= 1023) throw new VErr("NameTooLong");
        byte[] data = Sys.readFile(path, 256L << 20);
        Store.ChunkReader cr = Store.ChunkReader.open(data);
        Sys.Out out = new Sys.Out();
        try {
            int slots = (int) cr.slots;
            long[][] outs = new long[4][slots];
            Codec.DecodeScratch ds = new Codec.DecodeScratch();
            long total = 0;
            Store.Entry e;
            while ((e = cr.next()) != null) {
                Store.decodeEntry(e, outs, slots, ds);
                long present = 0, runs = 0;
                long prev = Codec.MISSING;
                for (int i = 0; i < slots; i++) {
                    long v = outs[0][i];
                    if (v != Codec.MISSING) present++;
                    if (v != prev) runs++;
                    prev = v;
                }
                int mode = e.len() > 0 ? (e.data()[e.off()] & 0xff) : 0;
                out.print(l(e.name(), 20) + " " + r(Long.toString(e.len()), 6) + " B  " + r(Long.toString(present), 5) + " present  "
                        + r(Long.toString(runs), 5) + " changes  " + ZigFmt.fmt((double) (e.len() * 8L) / (double) Math.max(present, 1), 2)
                        + " bits/value  mode " + mode + "\n");
                total += e.len();
            }
            out.print("total " + total + " B of " + data.length + " (header+names " + (data.length - total) + ")\n");
        } finally {
            out.flush();
        }
    }
}
