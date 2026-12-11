package vitals;

import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;
import java.util.SplittableRandom;

/** Developer commands not in the usage text: recode, fuzz-chunks, fuzz-wal (as vitals-go's dev.go). */
public final class Dev {
    private Dev() {}

    /** Decode a chunk, re-encode it and say whether the bytes match. */
    public static int recode(String in, String out) {
        byte[] data = Sys.readFile(in, 256L << 20);
        Store.ChunkReader cr = Store.ChunkReader.open(data);
        Store.ChunkWriter w = new Store.ChunkWriter(new Codec.Scratch(), cr.kind, cr.start, cr.interval, cr.slots);
        Codec.DecodeScratch ds = new Codec.DecodeScratch();
        for (Store.Entry e = cr.next(); e != null; e = cr.next()) {
            long[][] cols = new long[e.ncols()][(int) cr.slots];
            Store.decodeEntry(e, cols, (int) cr.slots, ds);
            w.addSeries(e.name(), e.scale(), cols);
        }
        Codec.Buf enc = w.finish();
        byte[] b = enc.toArray();
        if (out != null && !out.isEmpty()) Sys.writeFile(out, b, 0, b.length);
        Sys.Out o = new Sys.Out();
        boolean same = Arrays.equals(b, data);
        if (same) o.print(in + ": identical (" + b.length + " bytes)\n");
        else o.print(in + ": DIFFERENT (" + data.length + " bytes in, " + b.length + " out)\n");
        o.flush();
        return same ? 0 : 1;
    }

    /** 1..8 random edits: bit flips, random or boundary bytes, insertions, deletions, runs of bytes >= 0x80. */
    static byte[] mutate(SplittableRandom r, byte[] b, int protect) {
        Codec.Buf x = new Codec.Buf(b.length + 64);
        x.bytes(b, 0, b.length);
        int edits = 1 + r.nextInt(8);
        for (int e = 0; e < edits; e++) {
            if (x.n <= protect) {
                x.byte_(r.nextInt(256));
                continue;
            }
            int pos = protect + r.nextInt(x.n - protect);
            switch (r.nextInt(6)) {
                case 0 -> x.a[pos] ^= (byte) (1 << r.nextInt(8));
                case 1 -> x.a[pos] = (byte) r.nextInt(256);
                case 2 -> x.a[pos] = (byte) new int[] {0, 1, 0x7f, 0x80, 0xff}[r.nextInt(5)];
                case 3 -> {
                    int n = 1 + r.nextInt(8);
                    byte[] ins = new byte[n];
                    for (int i = 0; i < n; i++) ins[i] = (byte) r.nextInt(256);
                    byte[] tail = Arrays.copyOfRange(x.a, pos, x.n);
                    x.n = pos;
                    x.bytes(ins, 0, n);
                    x.bytes(tail, 0, tail.length);
                }
                case 4 -> {
                    int n = Math.min(1 + r.nextInt(8), x.n - pos);
                    System.arraycopy(x.a, pos + n, x.a, pos, x.n - pos - n);
                    x.n -= n;
                }
                default -> {
                    int n = Math.min(1 + r.nextInt(10), x.n - pos);
                    for (int i = 0; i < n; i++) x.a[pos + i] = (byte) (0x80 | r.nextInt(128));
                }
            }
        }
        return x.toArray();
    }

    record SeedChunk(String tier, byte[] data) {}

    public static int fuzzChunks(String from, String out, long iters, long seed) {
        if (from == null || from.isEmpty()) {
            Sys.eprint("usage: vitals fuzz-chunks --from DATA [--out DIR] [-n N] [--seed S]\n");
            return 2;
        }
        SplittableRandom r = new SplittableRandom(seed * 0x9E3779B97F4A7C15L ^ 0x5eed);
        List<SeedChunk> seeds = new ArrayList<>();
        for (String t : new String[] {"raw", "1m", "15m"}) {
            String dir = Store.tierDir(from, t);
            long[] starts = Store.listChunks(dir);
            for (int i = Math.max(starts.length - 4, 0); i < starts.length; i++) {
                try {
                    seeds.add(new SeedChunk(t, Store.readChunk(dir, starts[i])));
                } catch (VErr e) { /* skip */ }
            }
        }
        if (seeds.isEmpty()) {
            Sys.eprint("vitals: no chunks under " + from + "\n");
            return 1;
        }
        if (out != null) for (String t : new String[] {"raw", "1m", "15m"}) Sys.mkdirp(Store.tierDir(out, t));
        long decoded = 0, rejected = 0;
        Codec.DecodeScratch ds = new Codec.DecodeScratch();
        for (long it = 0; it < iters; it++) {
            SeedChunk sd = seeds.get(r.nextInt(seeds.size()));
            byte[] b = Arrays.copyOf(sd.data, sd.data.length - 4);
            int protect = r.nextInt(4) == 0 ? 0 : 4;
            b = mutate(r, b, protect);
            byte[] full = Arrays.copyOf(b, b.length + 4);
            int crc = (int) Store.crc32(b, 0, b.length);
            for (int k = 0; k < 4; k++) full[b.length + k] = (byte) (crc >>> (8 * k));
            boolean ok;
            try {
                Store.ChunkReader cr = Store.ChunkReader.open(full);
                for (Store.Entry e = cr.next(); e != null; e = cr.next()) {
                    long[][] outs = new long[e.ncols()][(int) cr.slots];
                    Store.decodeEntry(e, outs, (int) cr.slots, ds);
                }
                ok = true;
            } catch (VErr e) {
                ok = false;
            }
            if (ok) decoded++;
            else rejected++;
            if (out != null) Sys.writeAtomic(Store.tierDir(out, sd.tier), (1796000000L + it * 60) + ".vch", full, full.length);
        }
        Sys.Out o = new Sys.Out();
        o.print(iters + " mutations: " + decoded + " decoded, " + rejected + " rejected, 0 crashes\n");
        if (out != null) {
            for (Store.Tier t : new Store.Tiers().all()) {
                Store.Result res = Store.newResult(List.of("cpu", "mem.used", "load1"), 1796000000L, 1796000000L + iters * 60 + 30 * 86400, 600, t.name);
                Store.queryFiles(out, t, res);
            }
            o.print("queried the corpus in every tier: 0 crashes\n");
        }
        o.flush();
        return 0;
    }

    static void rmTree(String dir) {
        try (var s = java.nio.file.Files.walk(java.nio.file.Path.of(dir))) {
            s.sorted(java.util.Comparator.reverseOrder()).forEach(p -> p.toFile().delete());
        } catch (java.io.IOException e) { /* ignore */ }
    }

    /** Replays CRC-valid mutated WALs (and WALs with wild deltas). */
    public static int fuzzWal(long iters, long seed) {
        SplittableRandom r = new SplittableRandom(seed * 0x9E3779B97F4A7C15L ^ 0xa11);
        String root;
        try {
            root = java.nio.file.Files.createTempDirectory("vitals-java-fuzzwal-").toString();
        } catch (java.io.IOException e) {
            throw new VErr("Sys");
        }
        try {
            long now = 1796594400L + 5;
            byte[] base;
            {
                Series.Registry reg = new Series.Registry();
                Db db = new Db(root, new Store.Tiers(), reg);
                db.log = m -> {};
                db.recover(now);
                reg.add("cpu", 10);
                reg.add("mem.used", 1);
                reg.add("n.eth0.rx", 1);
                for (long t = now; t < now + 200; t++) db.append(t, new long[] {t % 1000, 50000 + t % 7, Codec.MISSING}, 3);
                db.close();
                db.deinit();
                base = Sys.readFile(root + "/wal", 1L << 30);
            }
            List<byte[]> recs = new ArrayList<>();
            for (int p = 0; p + 8 <= base.length;) {
                int n = Codec.le32(base, p);
                recs.add(Arrays.copyOfRange(base, p + 8, p + 8 + n));
                p += 8 + n;
            }
            long recovered = 0;
            Codec.Buf wal = new Codec.Buf(base.length + 1024);
            for (long it = 0; it < iters; it++) {
                wal.clear();
                for (byte[] rec : recs) {
                    byte[] p = rec;
                    if (r.nextInt(10) == 0) p = mutate(r, p.clone(), 0);
                    if (r.nextInt(50) == 0) {
                        Codec.Buf q = new Codec.Buf(64);
                        q.byte_('S');
                        q.byte_(r.nextInt(100));
                        q.byte_(3);
                        for (int k = 0; k < 3; k++) q.varint(-1L - r.nextInt(3));
                        p = q.toArray();
                    }
                    if (p.length == 0) continue;
                    wal.u32(p.length);
                    wal.u32(Store.crc32(p, 0, p.length));
                    wal.bytes(p, 0, p.length);
                }
                if (r.nextInt(5) == 0 && wal.n > 0) wal.n = r.nextInt(wal.n);
                Sys.writeFile(root + "/wal", wal.a, 0, wal.n);
                Series.Registry reg = new Series.Registry();
                Db db = new Db(root, new Store.Tiers(), reg);
                db.log = m -> {};
                try {
                    db.recover(now + r.nextInt(2) * 3600L);
                    recovered++;
                } catch (VErr e) { /* rejected */ }
                db.close();
                db.deinit();
                for (String t : new String[] {"raw", "1m", "15m"}) rmTree(Store.tierDir(root, t));
            }
            Sys.Out o = new Sys.Out();
            o.print(iters + " mutated WALs: " + recovered + " recovered, 0 crashes\n");
            o.flush();
        } finally {
            rmTree(root);
        }
        return 0;
    }
}
