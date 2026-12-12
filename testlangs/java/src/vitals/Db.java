package vitals;

import java.io.IOException;
import java.nio.ByteBuffer;
import java.nio.channels.FileChannel;
import java.nio.file.Path;
import java.nio.file.StandardOpenOption;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;

/** Live database: open raw chunk in memory, WAL, hourly sealing (db.zig). */
public final class Db {
    public static final int NONE32 = Integer.MIN_VALUE;
    static final long MISSING = Codec.MISSING;

    public final String root;
    public final Store.Tiers tiers;
    public final Series.Registry reg;
    public final long interval;
    public long openStart = 0;
    public final int slots;
    /** Per registry id: open-chunk column (lazily allocated), null when absent. */
    final List<int[]> cols = new ArrayList<>();
    final Codec.Scratch scratch = new Codec.Scratch();
    FileChannel wal;
    /** A native fd on the WAL for sync: Native.fsync is F_FULLFSYNC on macOS (Zig sys.fsync), FileChannel.force only fsync. */
    int walFd = -1;
    final Codec.Buf walBuf = new Codec.Buf(4096);
    int walDefined = 0;
    long[] walPrev = new long[0];
    long lastSyncNs = 0;
    public long syncEveryNs = 5_000_000_000L;
    public long walBytes = 0;
    public long lastT = 0;
    public long sealed = 0;
    public java.util.function.Consumer<String> log = m -> Sys.eprint("vitals: " + m + "\n");
    private final Codec.Buf rec = new Codec.Buf(256);

    public Db(String root, Store.Tiers tiers, Series.Registry reg) {
        Sys.mkdirp(root);
        Sys.mkdirp(Store.tierDir(root, "raw"));
        this.root = root;
        this.tiers = tiers;
        this.reg = reg;
        this.interval = tiers.raw.interval;
        this.slots = tiers.raw.slots();
    }

    public void deinit() {
        if (wal != null) try { wal.close(); } catch (IOException e) { /* ignore */ }
        wal = null;
        closeWalFd();
    }

    void closeWalFd() {
        if (walFd >= 0) Native.close(walFd);
        walFd = -1;
    }

    String walPath() { return root + "/wal"; }

    // ------------------------------------------------------------ open chunk

    int[] col(int id) {
        while (cols.size() <= id) cols.add(null);
        return cols.get(id);
    }

    int[] colAlloc(int id) {
        int[] c = col(id);
        if (c != null) return c;
        c = new int[slots];
        Arrays.fill(c, NONE32);
        cols.set(id, c);
        return c;
    }

    void clearOpen() {
        for (int i = 0; i < cols.size(); i++) cols.set(i, null);
    }

    void put(int id, int slot, long v) {
        int[] c = colAlloc(id);
        c[slot] = (int) Sys.clamp(v, Integer.MIN_VALUE + 1, Integer.MAX_VALUE);
    }

    /** Open-chunk value of series id at time t, or MISSING. */
    public long valueAt(int id, long t) {
        if (id >= cols.size()) return MISSING;
        int[] c = cols.get(id);
        if (c == null) return MISSING;
        if (t < openStart) return MISSING;
        long slot = Math.floorDiv(t - openStart, interval);
        if (slot >= slots) return MISSING;
        int v = c[(int) slot];
        return v == NONE32 ? MISSING : v;
    }

    // ------------------------------------------------------------ WAL

    void walRecord(Codec.Buf payload) {
        walBuf.u32(payload.n);
        walBuf.u32(Store.crc32(payload.a, 0, payload.n));
        walBuf.bytes(payload.a, 0, payload.n);
    }

    void walHeader() {
        rec.clear();
        rec.byte_('H');
        rec.i64(openStart);
        rec.u32(interval);
        walRecord(rec);
        walDefined = 0;
    }

    void walSample(int slot, long[] vals, int n) {
        while (walDefined < n) {
            int id = walDefined;
            Series.Def s = reg.get(id);
            rec.clear();
            rec.byte_('D');
            rec.varint(id);
            rec.varint(s.scale());
            rec.str(s.name());
            walRecord(rec);
            if (walPrev.length <= id) walPrev = Arrays.copyOf(walPrev, Math.max(id + 1, walPrev.length * 2));
            walPrev[id] = 0;
            walDefined++;
        }
        rec.clear();
        rec.byte_('S');
        rec.varint(slot);
        rec.varint(n);
        for (int i = 0; i < n; i++) {
            long v = vals[i];
            if (v == MISSING) {
                rec.varint(0);
            } else {
                long cv = Sys.clamp(v, Integer.MIN_VALUE + 1, Integer.MAX_VALUE);
                rec.varint(Codec.zigzag(cv - walPrev[i]) + 1);
                walPrev[i] = cv;
            }
        }
        walRecord(rec);
    }

    /** Write buffered WAL records and fsync. */
    public void sync() {
        if (walBuf.n == 0) return;
        if (wal == null) return;
        try {
            ByteBuffer bb = ByteBuffer.wrap(walBuf.a, 0, walBuf.n);
            while (bb.hasRemaining()) wal.write(bb);
        } catch (IOException e) {
            Sys.eprint("vitals: WAL write failed: " + (e instanceof java.nio.file.AccessDeniedException ? "Access" : "Sys") + "\n");
            return;
        }
        walBytes += walBuf.n;
        if (walFd >= 0) Native.fsync(walFd); // errors ignored, as Zig
        else try {
            wal.force(true);
        } catch (IOException e) { /* ignore, as Zig */ }
        walBuf.clear();
    }

    void walReset() {
        String p = walPath();
        if (p.length() >= 1023) throw new VErr("NameTooLong");
        if (wal != null) try { wal.close(); } catch (IOException e) { /* ignore */ }
        closeWalFd();
        try {
            wal = FileChannel.open(Path.of(p), StandardOpenOption.WRITE, StandardOpenOption.CREATE,
                    StandardOpenOption.TRUNCATE_EXISTING);
        } catch (java.nio.file.AccessDeniedException e) {
            throw new VErr("Access");
        } catch (IOException e) {
            throw new VErr("Sys");
        }
        if (!Sys.IS_WINDOWS) {
            Native.chmod(p, 0600);
            walFd = Native.open(p, Native.O_WRONLY, 0);
        }
        walBuf.clear();
        walBytes = 0;
        walHeader();
    }

    /** Recover the open chunk from the WAL (tolerating a torn tail), then start a fresh WAL. */
    public void recover(long now) {
        byte[] data;
        try {
            data = Sys.readFile(walPath(), 1L << 30);
        } catch (VErr e) {
            if (e.name.equals("NotFound")) {
                openStart = tiers.raw.chunkStart(now);
                walReset();
                return;
            }
            throw e;
        }
        Replay res = replay(data);
        if (res.ok) {
            boolean already = Sys.exists(Store.tierDir(root, "raw") + "/" + openStart + ".vch");
            if (already) {
                clearOpen();
                openStart = tiers.raw.chunkStart(now);
            } else if (openStart + tiers.raw.chunkSecs <= now) {
                sealOpen();
                openStart = tiers.raw.chunkStart(now);
            }
            if (res.torn) log.accept("WAL: dropped torn tail after " + res.samples + " samples");
        } else {
            openStart = tiers.raw.chunkStart(now);
        }
        walReset();
        rewriteWal();
        sync();
    }

    record Replay(boolean ok, boolean torn, long samples) {}

    Replay replay(byte[] data) {
        Codec.Reader r = new Codec.Reader(data);
        int[] map = new int[16];
        int nmap = 0;
        long[] prev = new long[16];
        boolean haveHeader = false;
        long samples = 0;
        outer:
        while (r.rest() > 0) {
            if (r.rest() < 8) return new Replay(haveHeader, true, samples);
            long len = r.u32();
            long crc = r.u32();
            if (len > r.rest()) return new Replay(haveHeader, true, samples);
            int at = r.take(len);
            if (Store.crc32(data, at, (int) len) != crc || len == 0) return new Replay(haveHeader, true, samples);
            Codec.Reader pr = new Codec.Reader(data, at, (int) len);
            int ty = pr.byte_();
            switch (ty) {
                case 'H' -> {
                    long st, iv;
                    try {
                        st = pr.i64();
                        iv = pr.u32();
                    } catch (VErr e) {
                        return new Replay(false, true, 0);
                    }
                    if (iv != interval) return new Replay(false, false, 0);
                    if (!Sys.saneTime(st)) return new Replay(false, false, 0);
                    openStart = st;
                    haveHeader = true;
                }
                case 'D' -> {
                    long id, scale;
                    String name;
                    try {
                        id = pr.varint();
                        scale = pr.varint();
                        name = pr.str();
                    } catch (VErr e) {
                        break outer;
                    }
                    if (id != nmap) break outer;
                    if (nmap == map.length) {
                        map = Arrays.copyOf(map, nmap * 2);
                        prev = Arrays.copyOf(prev, nmap * 2);
                    }
                    long sc = Long.compareUnsigned(scale, 1L << 30) > 0 ? 1L << 30 : Math.max(scale, 1);
                    map[nmap] = reg.add(name, sc);
                    prev[nmap] = 0;
                    nmap++;
                }
                case 'S' -> {
                    if (!haveHeader) break outer;
                    long slot, n;
                    try {
                        slot = pr.varint();
                        n = pr.varint();
                    } catch (VErr e) {
                        break outer;
                    }
                    if (Long.compareUnsigned(slot, slots) >= 0 || Long.compareUnsigned(n, nmap) > 0) break outer;
                    for (int i = 0; i < n; i++) {
                        long x;
                        try {
                            x = pr.varint();
                        } catch (VErr e) {
                            break;
                        }
                        if (x == 0) continue;
                        prev[i] += Codec.unzigzag(x - 1);
                        put(map[i], (int) slot, prev[i]);
                    }
                    samples++;
                    lastT = openStart + slot * interval;
                }
                default -> {
                    break outer;
                }
            }
        }
        return new Replay(haveHeader, false, samples);
    }

    void rewriteWal() {
        int nreg = reg.count();
        long[] vals = new long[nreg];
        for (int slot = 0; slot < slots; slot++) {
            boolean any = false;
            for (int id = 0; id < nreg; id++) {
                vals[id] = MISSING;
                if (id < cols.size()) {
                    int[] c = cols.get(id);
                    if (c != null && c[slot] != NONE32) {
                        vals[id] = c[slot];
                        any = true;
                    }
                }
            }
            if (any) walSample(slot, vals, nreg);
        }
    }

    // ------------------------------------------------------------ append / seal

    /** Append a sample (values by registry id) at unix time t. */
    public void append(long t, long[] vals, int n) {
        if (wal == null) recover(t);
        if (t < openStart) return;
        if (t >= openStart + tiers.raw.chunkSecs) {
            sealOpen();
            openStart = tiers.raw.chunkStart(t);
            walReset();
        }
        int slot = (int) Math.floorDiv(t - openStart, interval);
        for (int id = 0; id < n; id++) {
            if (vals[id] != MISSING) put(id, slot, vals[id]);
        }
        walSample(slot, vals, n);
        lastT = t;
        long mono = Sys.monoNs();
        if (mono - lastSyncNs >= syncEveryNs) {
            sync();
            lastSyncNs = mono;
        }
    }

    /** Encode the open chunk, update rollups, apply retention. */
    public void sealOpen() {
        boolean any = false;
        for (int[] c : cols) if (c != null) { any = true; break; }
        if (!any) return;
        Store.ChunkWriter w = new Store.ChunkWriter(scratch, Store.KIND_RAW, openStart, interval, slots);
        List<Store.RawSeries> raws = new ArrayList<>();
        for (int id = 0; id < cols.size(); id++) {
            int[] cc = cols.get(id);
            if (cc == null) continue;
            long[] v64 = new long[slots];
            for (int i = 0; i < slots; i++) v64[i] = cc[i] == NONE32 ? MISSING : cc[i];
            Series.Def s = reg.get(id);
            raws.add(new Store.RawSeries(s.name(), s.scale(), v64));
            w.addSeries(s.name(), s.scale(), new long[][] {v64});
        }
        String dir = Store.tierDir(root, "raw");
        Codec.Buf out = w.finish();
        Sys.writeAtomic(dir, Store.chunkName(openStart), out.a, out.n);
        for (Store.Tier tier : tiers.rollups()) {
            try {
                Store.rollupInto(scratch, root, tier, openStart, interval, raws, null);
            } catch (VErr e) {
                Sys.eprint("vitals: rollup " + tier.name + " failed: " + e.name + "\n");
            }
        }
        clearOpen();
        sealed++;
        retention(Sys.now());
    }

    public void retention(long now) {
        for (Store.Tier t : tiers.all()) {
            try {
                Store.applyRetention(root, t, now);
            } catch (VErr e) { /* ignore */ }
        }
    }

    public void close() { sync(); }

    // ------------------------------------------------------------ queries

    public Store.Result query(List<String> names, long start, long end, long step) {
        Store.Tier tier = Store.pickTier(tiers, start, step, Sys.now());
        Store.Result res = Store.newResult(names, start, end, step, tier.name);
        Store.queryFiles(root, tier, res);
        for (int si = 0; si < res.series.length; si++) {
            int id = reg.find(res.series[si].name);
            if (id < 0 || id >= cols.size()) continue;
            int[] c = cols.get(id);
            if (c == null) continue;
            res.addRawSlots(si, openStart, interval, c, reg.get(id).scale());
        }
        return res;
    }
}
