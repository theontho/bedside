package vitals;

import static vitals.TestMain.check;
import static vitals.TestMain.eq;

import java.io.IOException;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.StandardOpenOption;
import java.util.Arrays;
import java.util.List;

/** db.zig tests. */
final class DbTest {
    private DbTest() {}

    static final long MISSING = Codec.MISSING;

    static void quiet(Db db) {
        db.log = m -> { };
    }

    static void testAppendRecoverAfterCrashWithTornTailSeal() throws IOException {
        String root = TestDirs.make("db");
        try {
            long hour = 1_796_594_400L;
            {
                Series.Registry reg = new Series.Registry();
                Db db = new Db(root, new Store.Tiers(), reg);
                try {
                    db.recover(hour + 10);
                    reg.add("cpu", 10);
                    reg.add("mem.used", 1);
                    for (long t = hour + 10; t < hour + 110; t++) {
                        db.append(t, new long[] {(t % 7) * 10, 1000 + t % 3}, 2);
                    }
                    db.sync();
                    // simulate a torn write: append half a record
                    Files.write(Path.of(db.walPath()), new byte[] {50, 0, 0, 0, 1, 2}, StandardOpenOption.WRITE, StandardOpenOption.APPEND);
                    // no close(): crash
                } finally {
                    db.deinit();
                }
            }
            {
                Series.Registry reg = new Series.Registry();
                // a different registration order after restart
                reg.add("mem.used", 1);
                Db db = new Db(root, new Store.Tiers(), reg);
                try {
                    quiet(db);
                    db.recover(hour + 200);
                    int cpu = reg.find("cpu");
                    int mem = reg.find("mem.used");
                    check(cpu >= 0 && mem >= 0, "series recovered");
                    eq(((hour + 50) % 7) * 10, db.valueAt(cpu, hour + 50));
                    eq(1000 + (hour + 109) % 3, db.valueAt(mem, hour + 109));
                    eq(MISSING, db.valueAt(mem, hour + 110));
                    // keep appending after recovery, then cross the hour -> seal
                    long[] vals = {5, MISSING};
                    vals[mem] = 7;
                    vals[cpu] = 3;
                    db.append(hour + 200, vals, 2);
                    db.append(hour + 3600 + 5, vals, 2);
                    Store.Result q = db.query(List.of("cpu", "mem.used"), hour, hour + 7200, 60);
                    eq("1m", q.tier);
                    eq(50L, q.find("cpu").n[1]);
                    eq(1L, q.find("cpu").n[60]); // open chunk
                    Store.Result r = db.query(List.of("cpu"), hour, hour + 7200, 1);
                    eq("raw", r.tier);
                    eq(3L, r.series[0].min[200]);
                    db.close();
                } finally {
                    db.deinit();
                }
            }
            {
                // restart in the new hour: WAL holds hour+3605; earlier hour sealed
                Series.Registry reg = new Series.Registry();
                Db db = new Db(root, new Store.Tiers(), reg);
                try {
                    db.recover(hour + 3700);
                    eq(3L, db.valueAt(reg.find("cpu"), hour + 3605));
                    // restart much later: stale WAL chunk is sealed on recovery
                    db.sync();
                } finally {
                    db.deinit();
                }
            }
            {
                Series.Registry reg = new Series.Registry();
                Db db = new Db(root, new Store.Tiers(), reg);
                try {
                    db.recover(hour + 4 * 3600);
                    long[] starts = Store.listChunks(Store.tierDir(root, "raw"));
                    check(Arrays.equals(new long[] {hour, hour + 3600}, starts), "raw chunks " + Arrays.toString(starts));
                } finally {
                    db.deinit();
                }
            }
        } finally {
            TestDirs.remove(root);
        }
    }

    static void testWalGarbageIsTolerated() {
        String root = TestDirs.make("walfuzz");
        try {
            ZigRandom rnd = new ZigRandom(99);
            for (int iter = 0; iter < 50; iter++) {
                Series.Registry reg = new Series.Registry();
                Db db = new Db(root, new Store.Tiers(), reg);
                try {
                    quiet(db);
                    // valid prefix then random garbage
                    byte[] junk = new byte[300];
                    rnd.bytes(junk, junk.length);
                    Sys.writeAtomic(root, "wal", junk, (int) rnd.uintLessThan64(junk.length));
                    db.recover(1_796_594_400L + 5);
                } finally {
                    db.deinit();
                }
            }
        } finally {
            TestDirs.remove(root);
        }
    }

    static void rec(Codec.Buf w, Codec.Buf payload) {
        byte[] p = payload.toArray();
        w.u32(p.length);
        w.u32(Store.crc32(p, 0, p.length));
        w.bytes(p);
    }

    static void testWalReplaySurvivesCrcValidRecordsWithOverflowingDeltas() {
        // regression: `prev += unzigzag(x - 1)` overflowed i64 and the daemon
        // could not start until the WAL was deleted
        String root = TestDirs.make("waloverflow");
        try {
            Series.Registry reg = new Series.Registry();
            Db db = new Db(root, new Store.Tiers(), reg);
            try {
                quiet(db);
                long now = 1_796_594_400L + 5;
                Codec.Buf wal = new Codec.Buf();
                Codec.Buf p = new Codec.Buf();
                p.byte_('H');
                p.i64(db.tiers.raw.chunkStart(now));
                p.u32(db.interval);
                rec(wal, p);
                p.clear();
                p.byte_('D');
                p.varint(0);
                p.varint(1);
                p.str("x");
                rec(wal, p);
                for (int slot = 0; slot < 3; slot++) {
                    p.clear();
                    p.byte_('S');
                    p.varint(slot);
                    p.varint(1);
                    p.varint(-2L); // maxInt(u64) - 1: zigzag of maxInt(i64), plus 1
                    rec(wal, p);
                }
                Sys.writeAtomic(root, "wal", wal.toArray(), wal.len());
                db.recover(now);
            } finally {
                db.deinit();
            }
        } finally {
            TestDirs.remove(root);
        }
    }

    static void testWalReplayIgnoresACrcValidHeaderWithAnAbsurdStart() {
        // regression: start + slot * interval overflowed i64 (daemon crash loop)
        String root = TestDirs.make("walstart");
        try {
            long now = 1_796_594_400L + 5;
            for (long start : new long[] {Long.MAX_VALUE - 100, Long.MIN_VALUE + 7, 1_796_594_400L}) {
                Series.Registry reg = new Series.Registry();
                Db db = new Db(root, new Store.Tiers(), reg);
                try {
                    quiet(db);
                    Codec.Buf wal = new Codec.Buf();
                    Codec.Buf p = new Codec.Buf();
                    p.byte_('H');
                    p.i64(start);
                    p.u32(db.interval);
                    rec(wal, p);
                    p.clear();
                    p.byte_('D');
                    p.varint(0);
                    p.varint(0); // scale 0 is invalid too
                    p.str("x");
                    rec(wal, p);
                    p.clear();
                    p.byte_('S');
                    p.varint(3599);
                    p.varint(1);
                    p.varint(5);
                    rec(wal, p);
                    Sys.writeAtomic(root, "wal", wal.toArray(), wal.len());
                    db.recover(now);
                    eq(db.tiers.raw.chunkStart(now), db.openStart);
                    int id = reg.find("x");
                    if (id >= 0) {
                        check(Sys.saneTime(start), "replayed only from a sane header");
                        eq(1L, reg.get(id).scale());
                        eq(2L, db.valueAt(id, start + 3599)); // unzigzag(5 - 1)
                        db.append(now + 1, new long[] {7}, 1);
                    } else {
                        check(!Sys.saneTime(start), "a sane header must replay");
                        db.append(now + 1, new long[0], 0);
                    }
                } finally {
                    db.deinit();
                }
            }
        } finally {
            TestDirs.remove(root);
        }
    }
}
