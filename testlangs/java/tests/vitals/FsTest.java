package vitals;

import java.util.ArrayList;
import java.util.List;

import static vitals.TestMain.check;
import static vitals.TestMain.eq;

/** Port of fs.zig's tests. */
public final class FsTest {
    static Fs.Mnt m(String key, String mount) {
        return new Fs.Mnt(key, mount, false, 2L << 30, 1L << 30, 1L << 30);
    }

    static void testLabels() {
        eq("root", Fs.labelFor("/", 1, 64));
        eq("models", Fs.labelFor("/mnt/models", 1, 64));
        eq("My_Disk", Fs.labelFor("/Volumes/My Disk", 1, 64));
        eq("a-data", Fs.labelFor("/mnt/a/data", 2, 64));
        eq("mnt-a-data", Fs.labelFor("/mnt/a/data", 5, 64));
        eq("/mnt/a b", Fs.unescape("/mnt/a\\040b", 64));
        eq("/mnt/a ", Fs.unescape("/mnt/a\\040", 64));
        // a cut escape stays literal (Zig's `i + 3 < len`)
        eq("/mnt/a\\04", Fs.unescape("/mnt/a\\04", 64));
    }

    static void testSameLastComponent() {
        List<Fs.Pick> p = Fs.pickAll(List.of(m("/dev/sda1", "/mnt/a/data"), m("/dev/sdb1", "/mnt/b/data"), m("/dev/sdc1", "/srv/models"),
                m("/dev/sdd1", "/x/data"), m("/dev/sde1", "/y/data")), 8);
        eq(5, p.size());
        eq("a-data", p.get(0).label);
        eq("b-data", p.get(1).label);
        eq("models", p.get(2).label);
        eq("x-data", p.get(3).label);
        eq("y-data", p.get(4).label);
    }

    static void testLongMountKept() {
        // mount paths longer than the old 96-byte cap are kept
        String lng = "/Volumes/" + "a".repeat(200);
        List<Fs.Pick> p = Fs.pickAll(List.of(m("/dev/disk9", lng)), 4);
        eq(lng, p.get(0).mount);
    }

    static void testDiskListsHoldManyDisks() {
        StringBuilder s = new StringBuilder();
        for (int i = 0; i < 40; i++) Fs.appendDisk(s, "nvme" + i + "n1");
        Fs.appendDisk(s, "nvme3n1");
        eq(40, s.toString().split(",").length);
        check(s.toString().endsWith(",nvme39n1"), "last");
    }

    static void testUdevRecords() {
        StringBuilder rec = new StringBuilder();
        for (int i = 0; i < 120; i++) rec.append("S:disk/by-id/wwn-0x5000c500").append(Sys.pad0(i, 8)).append("-part1\n");
        rec.append("E:ID_FS_TYPE=zfs_member\n");
        String pool = "p".repeat(200);
        rec.append("E:ID_FS_LABEL=").append(pool).append('\n');
        check(rec.length() > 4096, "long");
        check(Fs.zfsMemberOf(rec.toString(), pool), "member");
        check(!Fs.zfsMemberOf(rec.toString(), "p"), "other pool");
        check(!Fs.zfsMemberOf("E:ID_FS_LABEL=tank\n", "tank"), "no type");
        check(Fs.zfsMemberOf("E:ID_FS_TYPE=zfs_member\nE:ID_FS_LABEL=tank", "tank"), "tank");
    }

    static void testLongMountPathsSkipped() {
        StringBuilder t = new StringBuilder();
        t.append("/dev/nvme0n1p2 / ext4 rw 0 0\nproc /proc proc rw 0 0\n/dev/sda1 /mnt/").append("x".repeat(1100)).append(" xfs rw 0 0\n");
        t.append("/dev/sdb1 /mnt/a\\040b").append("y".repeat(1020 - "/mnt/a b".length())).append(" ext4 rw 0 0\n");
        t.append("tank/home /home zfs rw 0 0\n");
        List<String> seen = new ArrayList<>();
        List<Fs.Mnt> r = Fs.parseMounts(t.toString(), 8, path -> {
            seen.add(path);
            return new Fs.StatFs(1L << 20, 1L << 19, 1L << 19, 4096);
        });
        eq(3, r.size());
        eq(3, seen.size());
        eq("/", r.get(0).mount());
        eq(1020, r.get(1).mount().length());
        check(r.get(1).mount().startsWith("/mnt/a b"), "unescaped");
        eq("tank", r.get(2).key());
        check(r.get(2).zfs(), "zfs");
        for (String p : seen) check(p.length() < 1100, "short");
    }

    static void testLabelSuffixesNearLimit() {
        String lng = "L".repeat(80);
        String sfx = Fs.suffixed(lng, 2);
        eq(80, sfx.length());
        check(sfx.endsWith("L-2"), "L-2");
        eq("data-12", Fs.suffixed("data", 12));
        String path = "/" + "m".repeat(79);
        List<Fs.Pick> p = Fs.pickAll(List.of(m("/dev/sda1", path), m("/dev/sdb1", path)), 4);
        eq(2, p.size());
        check(!p.get(0).label.equals(p.get(1).label), "distinct");
        check(p.get(1).label.endsWith("-2"), "-2");
    }

    static void testThreeAtSamePath() {
        List<Fs.Pick> p = Fs.pickAll(List.of(m("/dev/sda1", "/data"), m("/dev/sdb1", "/data"), m("/dev/sdc1", "/data"), m("/dev/sdd1", "/data")), 4);
        eq("data", p.get(0).label);
        eq("data-2", p.get(1).label);
        eq("data-3", p.get(2).label);
        eq("data-4", p.get(3).label);
    }

    static void testZfsPoolSums() {
        List<Fs.Mnt> ms = List.of(new Fs.Mnt("tank", "/tank/a", true, 0, 5L << 30, 1L << 30),
                new Fs.Mnt("tank", "/tank", true, 0, 4L << 30, 2L << 30));
        List<Fs.Pick> p = Fs.pickAll(ms, 4);
        eq(1, p.size());
        eq("tank", p.get(0).label);
        eq("/tank", p.get(0).mount);
        eq(7L << 30, p.get(0).size);
    }

    static void testLiveSample() {
        // the host's own filesystems: every series registered is fs.<label>.used/size
        Series.Registry reg = new Series.Registry();
        Series.Sample s = new Series.Sample();
        Fs fs = new Fs();
        s.reset(0, 0);
        fs.sample(reg, s, Sys.monoNs());
        for (Series.Def d : reg.list) check(d.name().startsWith("fs.") && (d.name().endsWith(".used") || d.name().endsWith(".size")), d.name());
        Codec.Buf b = new Codec.Buf();
        fs.info(b);
        if (reg.count() > 0) check(b.string().startsWith("fs."), "info");
    }
}
