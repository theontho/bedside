package vitals;

import java.lang.foreign.*;
import java.lang.invoke.MethodHandle;
import java.util.ArrayList;
import java.util.List;
import java.util.function.Function;

/**
 * Port of fs.zig: filesystem space as fs.&lt;label&gt;.used / fs.&lt;label&gt;.size
 * in MiB, where used = size - available-to-users. Only local, persistent
 * filesystems of at least 1 GiB are listed, one per device (Linux), ZFS pool
 * or APFS container (macOS), under its shortest mount point. Labels follow
 * Zig's rules exactly (root, last component, lengthened on clashes, then
 * -2, -3 suffixes). The mount table and statfs are refreshed every 30 s.
 */
public final class Fs {
    public static final int MAX_FS = 32;
    /** Longest mount path kept (PATH_MAX on macOS; longer Linux paths are cut). */
    static final int PATH_MAX = 1024;
    static final long REFRESH_NS = 30_000_000_000L;
    static final long MIN_SIZE = 1L << 30;
    static final int LABEL_MAX = 80;
    static final int MAX_MOUNTS = 512;

    static String cut(String s, int n) {
        return s.length() > n ? s.substring(0, n) : s;
    }

    static final class Entry {
        String label = "";
        String mount = "";
        /** device / pool / container identity */
        String key = "";
        /** underlying block devices (Linux), comma-separated */
        StringBuilder devs = new StringBuilder();
        int usedId, sizeId;
        long usedMib = Long.MIN_VALUE, sizeMib = Long.MIN_VALUE;
        boolean seen;
    }

    /** One mounted filesystem as listed by the OS (sizes are u64 in longs). */
    record Mnt(String key, String mount, boolean zfs, long size, long avail, long used) {}

    static final class Pick {
        String key, mount;
        boolean zfs;
        long size, avail;
        String label = "";
    }

    private final List<Entry> entries = new ArrayList<>();
    private long lastNs = 0;

    public Fs() {}

    /** Refresh if due, then write the cached values into the sample. */
    public void sample(Series.Registry reg, Series.Sample s, long nowNs) {
        if (lastNs == 0 || nowNs - lastNs >= REFRESH_NS) {
            lastNs = nowNs;
            try {
                refresh(reg);
            } catch (VErr e) {
                // as Zig: refresh() catch {}
            }
        }
        for (Entry e : entries) {
            if (!e.seen) continue;
            if (e.usedMib != Long.MIN_VALUE) s.set(e.usedId, e.usedMib);
            if (e.sizeMib != Long.MIN_VALUE) s.set(e.sizeId, e.sizeMib);
        }
    }

    /** fs.&lt;label&gt;=&lt;mount point&gt; lines for the host description. */
    public void info(Codec.Buf out) {
        for (Entry e : entries) {
            if (!e.seen) continue;
            out.str8("fs." + e.label + "=" + e.mount + "\n");
            if (e.devs.length() > 0) out.str8("fs." + e.label + ".dev=" + e.devs + "\n");
        }
    }

    private void refresh(Series.Registry reg) {
        for (Entry e : entries) e.seen = false;
        List<Mnt> mnts = list();
        List<Pick> picks = pickAll(mnts, MAX_FS);
        for (Pick pk : picks) {
            Entry e = find(pk.key);
            if (e == null) {
                if (entries.size() == MAX_FS) continue;
                // a label taken by an earlier filesystem (one that went away
                // or was relabelled) gets a numeric suffix
                String label = pk.label;
                int k = 2;
                while (labelUsed(label)) label = suffixed(pk.label, k++);
                e = new Entry();
                e.key = cut(pk.key, PATH_MAX);
                e.label = label;
                e.usedId = reg.addFmt(1, "fs." + label + ".used");
                e.sizeId = reg.addFmt(1, "fs." + label + ".size");
                if (Sys.IS_LINUX) linuxDevs(pk.key, pk.zfs, e.devs);
                entries.add(e);
            }
            e.mount = cut(pk.mount, PATH_MAX);
            e.seen = true;
            e.sizeMib = pk.size >>> 20;
            e.usedMib = Parse.satSubU(pk.size, pk.avail) >>> 20;
        }
    }

    private boolean labelUsed(String label) {
        for (Entry e : entries) if (e.label.equals(label)) return true;
        return false;
    }

    private Entry find(String key) {
        for (Entry e : entries) if (e.key.equals(key)) return e;
        return null;
    }

    /** `base` with "-k" appended, `base` cut so the whole fits in a label. */
    static String suffixed(String base, int k) {
        String suf = "-" + k;
        int keepN = Math.min(base.length(), LABEL_MAX - suf.length());
        return base.substring(0, keepN) + suf;
    }

    /** One pick per key: its size, its shortest mount, and a label unique among the picks. */
    static List<Pick> pickAll(List<Mnt> mnts, int cap) {
        List<Pick> out = new ArrayList<>();
        for (int i = 0; i < mnts.size(); i++) {
            Mnt m = mnts.get(i);
            boolean done = false;
            for (int p = 0; p < i; p++) if (mnts.get(p).key.equals(m.key)) done = true;
            if (done) continue;
            long size = m.size;
            long avail = m.avail;
            String mount = m.mount;
            if (m.zfs) {
                // pool: size = avail + sum of used over its mounted datasets
                long used = 0;
                avail = -1L; // maxInt(u64)
                for (int o = i; o < mnts.size(); o++) {
                    Mnt x = mnts.get(o);
                    if (!x.key.equals(m.key)) continue;
                    used += x.used;
                    if (Long.compareUnsigned(x.avail, avail) < 0) avail = x.avail;
                    if (x.mount.length() < mount.length()) mount = x.mount;
                }
                size = used + avail;
            } else {
                for (int o = i; o < mnts.size(); o++) {
                    Mnt x = mnts.get(o);
                    if (x.key.equals(m.key) && x.mount.length() < mount.length()) mount = x.mount;
                }
            }
            if (Long.compareUnsigned(size, MIN_SIZE) < 0 || out.size() == cap) continue;
            Pick pk = new Pick();
            pk.key = m.key;
            pk.mount = mount;
            pk.zfs = m.zfs;
            pk.size = size;
            pk.avail = avail;
            pk.label = cut(m.zfs ? sanitize(m.key, LABEL_MAX) : labelFor(mount, 1, LABEL_MAX), LABEL_MAX);
            out.add(pk);
        }
        uniqueLabels(out);
        return out;
    }

    /** Picks sharing a label take one more path component each round; any left equal get -2... */
    static void uniqueLabels(List<Pick> ps) {
        int n = ps.size();
        for (int depth = 2; depth <= 16; depth++) {
            boolean[] hit = new boolean[n];
            boolean clash = false;
            for (int i = 0; i < n; i++) {
                for (int j = 0; j < n; j++) {
                    if (i != j && ps.get(i).label.equals(ps.get(j).label)) {
                        hit[i] = !ps.get(i).zfs;
                        clash = clash || hit[i];
                    }
                }
            }
            if (!clash) return;
            for (int i = 0; i < n; i++) if (hit[i]) ps.get(i).label = cut(labelFor(ps.get(i).mount, depth, LABEL_MAX), LABEL_MAX);
        }
        // still equal (the same path): the first keeps the label, the others
        // get -2, -3, ... in order ("data", "data-2", "data-3")
        for (int i = 0; i < n; i++) {
            Pick p = ps.get(i);
            String base = p.label;
            int k = 2;
            while (labelIn(ps, i, p.label)) p.label = suffixed(base, k++);
        }
    }

    private static boolean labelIn(List<Pick> ps, int upto, String label) {
        for (int q = 0; q < upto; q++) if (ps.get(q).label.equals(label)) return true;
        return false;
    }

    /** The last `parts` path components joined with '-', sanitised (cut to bufLen); "/" is root. */
    static String labelFor(String mount, int parts, int bufLen) {
        if (mount.equals("/")) return "root";
        if (mount.length() >= 2 && mount.charAt(1) == ':' && (mount.length() == 2
                || (mount.length() == 3 && (mount.charAt(2) == '\\' || mount.charAt(2) == '/')))) {
            return String.valueOf(Character.toLowerCase(mount.charAt(0)));
        }
        int tl = mount.length();
        while (tl > 0 && mount.charAt(tl - 1) == '/') tl--;
        String trimmed = mount.substring(0, tl);
        int start = trimmed.length();
        int k = 0;
        while (k < parts && start > 0) {
            int i = trimmed.lastIndexOf('/', start - 1);
            start = i >= 0 ? i : 0;
            k++;
        }
        int rs = start;
        while (rs < trimmed.length() && trimmed.charAt(rs) == '/') rs++;
        String rest = trimmed.substring(rs);
        int cap = LABEL_MAX;
        StringBuilder tb = new StringBuilder();
        while (!rest.isEmpty() && tb.length() < cap) {
            int e = rest.indexOf('/');
            if (e < 0) e = rest.length();
            if (tb.length() > 0 && tb.length() < cap) tb.append('-');
            int l = Math.min(e, cap - tb.length());
            tb.append(rest, 0, l);
            rest = e < rest.length() ? rest.substring(e + 1) : "";
        }
        return sanitize(tb.toString(), bufLen);
    }

    static String sanitize(String s, int bufLen) {
        StringBuilder b = new StringBuilder();
        for (int i = 0; i < s.length(); i++) {
            if (b.length() == bufLen) break;
            char ch = s.charAt(i);
            boolean ok = (ch >= 'a' && ch <= 'z') || (ch >= 'A' && ch <= 'Z') || (ch >= '0' && ch <= '9') || ch == '-' || ch == '_';
            b.append(ok ? ch : '_');
        }
        return b.length() == 0 ? "fs" : b.toString();
    }

    // ------------------------------------------------------------------ Linux

    static final String[] LINUX_TYPES = {
        "ext2", "ext3", "ext4", "xfs", "btrfs", "f2fs", "bcachefs", "zfs", "ntfs3", "ntfs", "exfat", "fuseblk", "vfat", "jfs", "reiserfs",
    };

    /** std.fmt.parseInt(u8, s, 8) for the 3-character escape body; -1 on error. */
    private static int octal3(String s) {
        int i = 0;
        boolean neg = false;
        if (s.charAt(0) == '+' || s.charAt(0) == '-') {
            neg = s.charAt(0) == '-';
            i = 1;
        }
        if (i == s.length() || s.charAt(i) == '_' || s.charAt(s.length() - 1) == '_') return -1;
        int v = 0;
        for (; i < s.length(); i++) {
            char c = s.charAt(i);
            if (c == '_') continue;
            if (c < '0' || c > '7') return -1;
            v = v * 8 + (c - '0');
        }
        if (neg && v != 0) return -1;
        return v > 255 ? -1 : v;
    }

    /** Undo the octal escapes /proc/self/mounts uses; null if the path does not fit in `cap`. */
    static String unescape(String s, int cap) {
        StringBuilder b = new StringBuilder();
        int i = 0;
        while (i < s.length()) {
            if (b.length() == cap) return null;
            if (s.charAt(i) == '\\' && i + 3 < s.length()) {
                int v = octal3(s.substring(i + 1, i + 4));
                if (v >= 0) {
                    b.append((char) v);
                    i += 4;
                    continue;
                }
            }
            b.append(s.charAt(i));
            i++;
        }
        return b.toString();
    }

    /** statfs result: {blocks, bfree, bavail, bsize-to-use} or null. */
    record StatFs(long blocks, long bfree, long bavail, long bs) {}

    private static List<Mnt> listLinux() {
        int fd = Parse.openRead("/proc/self/mounts");
        if (fd < 0) return new ArrayList<>();
        String text;
        try {
            int cap = 256 * 1024;
            while (true) {
                text = Parse.preadAll(fd, cap);
                if (text == null) return new ArrayList<>();
                if (text.length() < cap || cap >= (64 << 20)) break;
                cap *= 4;
            }
        } finally {
            Parse.close(fd);
        }
        return parseMounts(text, MAX_MOUNTS, Fs::linuxStatfs);
    }

    private static final MethodHandle STATFS = Sys.IS_LINUX ? Native.fn("statfs",
            FunctionDescriptor.of(Native.C_INT, Native.C_PTR, Native.C_PTR)) : null;

    private static StatFs linuxStatfs(String path) {
        if (STATFS == null || path.indexOf('\0') >= 0) return null;
        try (Arena a = Arena.ofConfined()) {
            MemorySegment st = a.allocate(120, 8);
            int rc = (int) STATFS.invokeExact(Native.cstr(a, path), st);
            if (rc != 0) return null;
            long bsize = st.get(ValueLayout.JAVA_LONG, 8);
            long frsize = st.get(ValueLayout.JAVA_LONG, 72);
            return new StatFs(st.get(ValueLayout.JAVA_LONG, 16), st.get(ValueLayout.JAVA_LONG, 24),
                    st.get(ValueLayout.JAVA_LONG, 32), frsize > 0 ? frsize : bsize);
        } catch (Throwable t) {
            return null;
        }
    }

    /** The filesystems of a /proc/self/mounts text, measured with `statfs`. */
    static List<Mnt> parseMounts(String text, int cap, Function<String, StatFs> statfs) {
        List<Mnt> out = new ArrayList<>();
        Parse.Lines lines = Parse.lines(text);
        String line;
        while ((line = lines.next()) != null) {
            if (out.size() == cap) break;
            Parse.Tok it = new Parse.Tok(line, " ");
            String dev = it.next();
            if (dev == null) continue;
            String mntEsc = it.next();
            if (mntEsc == null) continue;
            String ty = it.next();
            if (ty == null) continue;
            if (mntEsc.equals("/boot") || mntEsc.equals("/efi") || mntEsc.startsWith("/boot/")) continue;
            boolean ok = false;
            for (String t : LINUX_TYPES) if (t.equals(ty)) ok = true;
            if (!ok) continue;
            // a path too long to keep is skipped: cut, statfs would measure another directory
            String mnt = unescape(mntEsc, PATH_MAX);
            if (mnt == null) continue;
            StatFs st = statfs.apply(mnt);
            if (st == null) continue;
            long bs = st.bs;
            boolean isZfs = ty.equals("zfs");
            String pool = dev;
            if (isZfs) {
                int k = dev.indexOf('/');
                if (k >= 0) pool = dev.substring(0, k);
            }
            if (pool.length() > PATH_MAX) continue;
            String key = cut(isZfs ? pool : dev, PATH_MAX);
            out.add(new Mnt(key, cut(mnt, PATH_MAX), isZfs, st.blocks * bs, st.bavail * bs, Parse.satSubU(st.blocks, st.bfree) * bs));
        }
        return out;
    }

    /** Block devices under a filesystem (as in the d.&lt;d&gt; series). */
    private static void linuxDevs(String key, boolean isZfs, StringBuilder out) {
        out.setLength(0);
        if (isZfs) {
            List<String> names = Sys.listDir("/sys/class/block");
            if (names == null) return;
            for (String name : names) {
                if (("/sys/class/block/" + name + "/dev").length() >= 256) continue;
                String dev = Parse.readSmall("/sys/class/block/" + name + "/dev", 32);
                if (dev == null) continue;
                // a udev record lists every symlink: it can pass 4 KiB
                byte[] data;
                try {
                    data = Sys.readFile("/run/udev/data/b" + Sys.trim(dev, " \n"), 1 << 20);
                } catch (VErr e) {
                    continue;
                }
                if (!zfsMemberOf(Sys.str(data), key)) continue;
                addDisk(out, name);
            }
            return;
        }
        if (!key.startsWith("/dev/") || key.length() >= 256) return;
        String rs = Parse.realpath(key);
        if (rs == null) return;
        leaves(out, rs.substring(rs.lastIndexOf('/') + 1), 0);
    }

    private static void leaves(StringBuilder out, String name, int depth) {
        if (depth > 4) return;
        String p = "/sys/class/block/" + name + "/slaves";
        if (p.length() > 256) return;
        List<String> sl = Sys.listDir(p);
        boolean any = false;
        if (sl != null) {
            for (String s : sl) {
                any = true;
                if (s.length() > 64) continue;
                leaves(out, s, depth + 1);
            }
        }
        if (!any) addDisk(out, name);
    }

    /** Whether a udev record (/run/udev/data/bM:N) is a member of ZFS pool `pool`. */
    static boolean zfsMemberOf(String text, String pool) {
        boolean typeOk = false, labelOk = false;
        Parse.Split it = new Parse.Split(text, '\n');
        String line;
        while ((line = it.next()) != null) {
            if (line.equals("E:ID_FS_TYPE=zfs_member")) typeOk = true;
            if (line.startsWith("E:ID_FS_LABEL=") && line.substring(14).equals(pool)) labelOk = true;
        }
        return typeOk && labelOk;
    }

    /** Append the whole disk of block device `name` (a partition's parent). */
    private static void addDisk(StringBuilder out, String name) {
        String disk = name;
        if (("/sys/class/block/" + name + "/partition").length() >= 256) return;
        if (Parse.exists("/sys/class/block/" + name + "/partition")) {
            String t = Parse.readlink("/sys/class/block/" + name, 512);
            if (t != null) {
                int last = t.lastIndexOf('/');
                if (last < 0) return;
                int prev = t.lastIndexOf('/', last - 1);
                if (prev < 0) return;
                disk = t.substring(prev + 1, last);
            }
        }
        appendDisk(out, disk);
    }

    /** Add `disk` to the comma-separated list unless it is there (or the list is full). */
    static void appendDisk(StringBuilder out, String disk) {
        Parse.Split it = new Parse.Split(out.toString(), ',');
        String x;
        while ((x = it.next()) != null) if (x.equals(disk)) return;
        int sep = out.length() > 0 ? 1 : 0;
        if (disk.isEmpty() || out.length() + sep + disk.length() > PATH_MAX) return;
        if (sep == 1) out.append(',');
        out.append(disk);
    }

    // ------------------------------------------------------------------ macOS

    static final int MAC_STATFS_SIZE = 2168;
    static final int MNT_LOCAL = 0x1000, MNT_DONTBROWSE = 0x100000, MNT_NOWAIT = 2;

    private static final MethodHandle GETFSSTAT = Sys.IS_MACOS ? Native.fn(
            "aarch64".equals(System.getProperty("os.arch")) ? "getfsstat" : "getfsstat$INODE64",
            FunctionDescriptor.of(Native.C_INT, Native.C_PTR, Native.C_INT, Native.C_INT)) : null;

    private static String cField(MemorySegment st, long off, int max) {
        int n = 0;
        while (n < max && st.get(ValueLayout.JAVA_BYTE, off + n) != 0) n++;
        byte[] b = new byte[n];
        MemorySegment.copy(st, ValueLayout.JAVA_BYTE, off, b, 0, n);
        return Sys.str(b);
    }

    private static List<Mnt> listMac() {
        List<Mnt> out = new ArrayList<>();
        if (GETFSSTAT == null) return out;
        try (Arena a = Arena.ofConfined()) {
            int want = (int) GETFSSTAT.invokeExact(MemorySegment.NULL, 0, MNT_NOWAIT);
            if (want <= 0) return out;
            int cnt0 = want + 16;
            MemorySegment buf = a.allocate((long) cnt0 * MAC_STATFS_SIZE, 8);
            int cnt = (int) GETFSSTAT.invokeExact(buf, cnt0 * MAC_STATFS_SIZE, MNT_NOWAIT);
            if (cnt <= 0) return out;
            for (int i = 0; i < cnt; i++) {
                if (out.size() == MAX_MOUNTS) break;
                MemorySegment st = buf.asSlice((long) i * MAC_STATFS_SIZE, MAC_STATFS_SIZE);
                int flags = st.get(ValueLayout.JAVA_INT, 64);
                if ((flags & MNT_LOCAL) == 0) continue;
                String mnt = cField(st, 88, 1024);
                String from = cField(st, 1112, 1024);
                String ty = cField(st, 72, 16);
                if (ty.equals("devfs") || ty.equals("autofs")) continue;
                // the sealed system volume and its siblings live under /System/Volumes;
                // "/" stands for the whole boot container.
                if (mnt.startsWith("/System/Volumes/")) continue;
                if ((flags & MNT_DONTBROWSE) != 0 && !mnt.equals("/")) continue;
                if (!from.startsWith("/dev/disk")) continue;
                // APFS container identity: /dev/diskNsM[sK] -> diskN
                String dn = from.substring(5);
                int e = 4;
                while (e < dn.length() && dn.charAt(e) >= '0' && dn.charAt(e) <= '9') e++;
                String key = ty.equals("apfs") ? dn.substring(0, e) : dn;
                long bs = st.get(ValueLayout.JAVA_INT, 0) & 0xffffffffL;
                long blocks = st.get(ValueLayout.JAVA_LONG, 8);
                long bfree = st.get(ValueLayout.JAVA_LONG, 16);
                long bavail = st.get(ValueLayout.JAVA_LONG, 24);
                out.add(new Mnt(cut(key, PATH_MAX), cut(mnt, PATH_MAX), false, blocks * bs, bavail * bs, Parse.satSubU(blocks, bfree) * bs));
            }
        } catch (Throwable t) {
            return out;
        }
        return out;
    }

    private static List<Mnt> listWindows() {
        List<Mnt> out = new ArrayList<>();
        if (Win32.GET_LOGICAL_DRIVE_STRINGS == null) return out;
        try (Arena a = Arena.ofConfined()) {
            MemorySegment buf = a.allocate(1024, 2);
            int n = (int) Win32.GET_LOGICAL_DRIVE_STRINGS.invokeExact(511, buf);
            if (n <= 0 || n > 511) return out;
            MemorySegment avail = a.allocate(8, 8);
            MemorySegment total = a.allocate(8, 8);
            MemorySegment free = a.allocate(8, 8);
            int i = 0;
            while (i < n && out.size() < MAX_MOUNTS) {
                int s = i;
                while (i < n && buf.get(ValueLayout.JAVA_CHAR, (long) i * 2) != 0) i++;
                if (i == s) break;
                MemorySegment rootSeg = buf.asSlice((long) s * 2);
                int ty = (int) Win32.GET_DRIVE_TYPE.invokeExact(rootSeg);
                if (ty == Win32.DRIVE_FIXED) {
                    if ((int) Win32.GET_DISK_FREE_SPACE_EX.invokeExact(rootSeg, avail, total, free) != 0) {
                        long sz = total.get(ValueLayout.JAVA_LONG, 0);
                        long av = avail.get(ValueLayout.JAVA_LONG, 0);
                        long fr = free.get(ValueLayout.JAVA_LONG, 0);
                        String mnt = Win32.fromWideLen(buf, (long) s * 2, i - s);
                        out.add(new Mnt(cut(mnt, PATH_MAX), cut(mnt, PATH_MAX), false, sz, av, Parse.satSubU(sz, fr)));
                    }
                }
                i++;
            }
        } catch (Throwable t) {
            return out;
        }
        return out;
    }

    private static List<Mnt> list() {
        if (Sys.IS_LINUX) return listLinux();
        if (Sys.IS_MACOS) return listMac();
        if (Sys.IS_WINDOWS) return listWindows();
        return new ArrayList<>();
    }
}
