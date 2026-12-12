// fs.zig: filesystem space: `fs.<label>.used` and `fs.<label>.size` in MiB,
// where used = size - available-to-users (so used + free = size, as `df`
// users expect on btrfs, ZFS and APFS where "free" is shared).
//
// Only local, persistent filesystems at least 1 GiB in size are listed, and
// each device (Linux), ZFS pool or APFS container (macOS) appears once, under
// its shortest mount point. Labels: "/" -> "root", otherwise the last path
// component (sanitised); a ZFS pool is labelled with the pool name. When two
// filesystems would share a label (/mnt/a/data and /mnt/b/data), both take
// more of their path ("a-data", "b-data"); a label, once given to a
// filesystem, is kept while the daemon runs.
//
// The mount table and statfs are refreshed every 30 s; between refreshes the
// cached values are written every sample so live views always have them.
using System;
using System.Buffers.Binary;
using System.Collections.Generic;
using System.Runtime.InteropServices;

namespace Vitals;

public sealed unsafe partial class Fs
{
    public const int MaxFs = 32;
    /// Longest mount path kept (PATH_MAX on macOS; longer Linux paths are cut).
    const int PathMax = 1024;
    const ulong RefreshNs = 30UL * 1_000_000_000UL;
    const ulong MinSize = 1UL << 30;

    /// Str.set: cut to `cap` bytes (a plain byte cut, as Zig's @memcpy).
    static string Cut(string s, int cap) => s.Length <= cap ? s : s.Substring(0, cap);

    public sealed class Entry
    {
        public string Label = "";
        public string Mount = "";
        /// device / pool / container identity
        public string Key = "";
        /// underlying block devices (Linux), comma-separated
        public string Devs = "";
        public uint UsedId;
        public uint SizeId;
        public long? UsedMib;
        public long? SizeMib;
        public bool Seen;
    }

    /// One mounted filesystem as listed by the OS.
    public sealed class Mnt
    {
        public string Key = "";
        public string Mount = "";
        public string? ZfsPool;
        public ulong Size;
        public ulong Avail;
        /// size - free (for ZFS summing)
        public ulong Used;
    }

    public Entry[] Entries = new Entry[MaxFs];
    public int N;
    public ulong LastNs;

    /// Refresh if due, then write the cached values into the sample.
    public void Sample(Series.Registry reg, Series.Sample s, ulong nowNs)
    {
        if (LastNs == 0 || nowNs - LastNs >= RefreshNs)
        {
            LastNs = nowNs;
            try { Refresh(reg); } catch (ZErr) { }
        }
        for (int i = 0; i < N; i++)
        {
            var e = Entries[i];
            if (!e.Seen) continue;
            if (e.UsedMib is long u) s.Set(e.UsedId, u);
            if (e.SizeMib is long z) s.Set(e.SizeId, z);
        }
    }

    /// `fs.<label>=<mount point>` lines for the host description.
    public void Info(Codec.Buf output)
    {
        for (int i = 0; i < N; i++)
        {
            var e = Entries[i];
            if (!e.Seen) continue;
            output.Text("fs." + e.Label + "=" + e.Mount + "\n");
            if (e.Devs.Length > 0) output.Text("fs." + e.Label + ".dev=" + e.Devs + "\n");
        }
    }

    void Refresh(Series.Registry reg)
    {
        for (int i = 0; i < N; i++) Entries[i].Seen = false;
        var mnts = List(MaxMounts);
        // the filesystems this refresh will list (one per key) and their
        // labels, made unique among themselves before any is registered
        var picks = PickAll(mnts, MaxFs);
        foreach (var pk in picks)
        {
            var e = Find(pk.Key);
            if (e == null)
            {
                if (N == MaxFs) continue;
                // a label taken by an earlier filesystem (one that went away
                // or was relabelled) gets a numeric suffix
                string label = pk.Label;
                int k = 2;
                while (LabelUsed(label))
                {
                    label = Suffixed(pk.Label, k);
                    k++;
                }
                e = new Entry { Key = Cut(pk.Key, PathMax), Label = Cut(label, PathMax) };
                Entries[N] = e;
                e.UsedId = AddFmt(reg, 1, "fs." + label + ".used");
                e.SizeId = AddFmt(reg, 1, "fs." + label + ".size");
                if (Sys.IsLinux) e.Devs = LinuxDevs(pk.Key, pk.Zfs);
                N++;
            }
            e.Mount = Cut(pk.Mount, PathMax);
            e.Seen = true;
            e.SizeMib = (long)(pk.Size >> 20);
            e.UsedMib = (long)(Z.SatSubU(pk.Size, pk.Avail) >> 20);
        }
    }

    /// registry addFmt: names over 128 bytes are NameTooLong.
    internal static uint AddFmt(Series.Registry reg, uint scale, string name)
    {
        if (name.Length > 128) throw new ZErr("NameTooLong");
        return reg.Add(name, scale);
    }

    bool LabelUsed(string label)
    {
        for (int i = 0; i < N; i++) if (Entries[i].Label == label) return true;
        return false;
    }

    Entry? Find(string key)
    {
        for (int i = 0; i < N; i++) if (Entries[i].Key == key) return Entries[i];
        return null;
    }

    const int MaxMounts = 512;

    public sealed class Pick
    {
        public string Key = "";
        public string Mount = "";
        public bool Zfs;
        public ulong Size;
        public ulong Avail;
        public string Label = "";
    }

    /// Longest label (fs.<label>.used must stay a short series name).
    public const int LabelMax = 80;

    /// `base` with "-k" appended, `base` cut so the whole fits in a label: the
    /// suffix is never dropped, or two filesystems would write the same series.
    public static string Suffixed(string bse, int k)
    {
        string suf = "-" + k;
        int keepN = Math.Min(bse.Length, LabelMax - suf.Length);
        return bse.Substring(0, keepN) + suf;
    }

    /// One pick per key (device, ZFS pool, APFS container): its size, its
    /// shortest mount, and a label unique among the picks.
    public static List<Pick> PickAll(List<Mnt> mnts, int cap)
    {
        var o = new List<Pick>();
        for (int i = 0; i < mnts.Count; i++)
        {
            var m = mnts[i];
            bool done = false;
            for (int j = 0; j < i; j++) if (mnts[j].Key == m.Key) done = true;
            if (done) continue;
            ulong size = m.Size;
            ulong avail = m.Avail;
            string mount = m.Mount;
            if (m.ZfsPool != null)
            {
                // pool: size = avail + sum of used over its mounted datasets
                ulong used = 0;
                avail = ulong.MaxValue;
                for (int j = i; j < mnts.Count; j++)
                {
                    var q = mnts[j];
                    if (q.Key != m.Key) continue;
                    used += q.Used;
                    avail = Math.Min(avail, q.Avail);
                    if (q.Mount.Length < mount.Length) mount = q.Mount;
                }
                size = used + avail;
            }
            else
            {
                for (int j = i; j < mnts.Count; j++)
                    if (mnts[j].Key == m.Key && mnts[j].Mount.Length < mount.Length) mount = mnts[j].Mount;
            }
            if (size < MinSize || o.Count == cap) continue;
            var p = new Pick { Key = m.Key, Mount = mount, Zfs = m.ZfsPool != null, Size = size, Avail = avail };
            p.Label = Cut(m.ZfsPool is string pool ? Sanitize(pool, LabelMax) : LabelFor(mount, 1, LabelMax), LabelMax);
            o.Add(p);
        }
        UniqueLabels(o);
        return o;
    }

    /// Picks sharing a label take one more path component each round
    /// ("data" -> "a-data"), up to the whole path; any left equal get "-2"...
    static void UniqueLabels(List<Pick> ps)
    {
        for (int depth = 2; depth <= 16; depth++)
        {
            // find every clashing pick first, then lengthen them together
            var hit = new bool[ps.Count];
            bool clash = false;
            for (int i = 0; i < ps.Count; i++)
                for (int j = 0; j < ps.Count; j++)
                    if (i != j && ps[i].Label == ps[j].Label)
                    {
                        hit[i] = !ps[i].Zfs;
                        clash = clash || hit[i];
                    }
            if (!clash) return;
            for (int i = 0; i < ps.Count; i++)
                if (hit[i]) ps[i].Label = Cut(LabelFor(ps[i].Mount, depth, LabelMax), LabelMax);
        }
        // still equal (the same path): the first keeps the label, the others
        // get -2, -3, ... in order ("data", "data-2", "data-3")
        for (int i = 0; i < ps.Count; i++)
        {
            var p = ps[i];
            string bse = p.Label;
            int k = 2;
            while (LabelIn(ps, i, p.Label))
            {
                p.Label = Suffixed(bse, k);
                k++;
            }
        }
    }

    static bool LabelIn(List<Pick> ps, int n, string label)
    {
        for (int i = 0; i < n; i++) if (ps[i].Label == label) return true;
        return false;
    }

    /// The last `parts` path components joined with '-', sanitised; "/" is
    /// root. `cap` is the size of Zig's output buffer.
    public static string LabelFor(string mount, int parts, int cap = LabelMax)
    {
        if (mount == "/") return "root";
        if (mount.Length >= 2 && char.IsAsciiLetter(mount[0]) && mount[1] == ':' && (mount.Length == 2 || (mount.Length == 3 && (mount[2] == '\\' || mount[2] == '/'))))
            return char.ToLowerInvariant(mount[0]).ToString();
        string trimmed = B.TrimRight(mount, "/");
        int start = trimmed.Length;
        int k = 0;
        while (k < parts && start > 0)
        {
            int i = trimmed.LastIndexOf('/', start - 1);
            start = i >= 0 ? i : 0;
            k++;
        }
        string rest = B.TrimLeft(trimmed.Substring(start), "/");
        var tb = new char[LabelMax];
        int n = 0;
        while (rest.Length > 0 && n < tb.Length)
        {
            int e = rest.IndexOf('/');
            if (e < 0) e = rest.Length;
            if (n > 0 && n < tb.Length) tb[n++] = '-';
            int l = Math.Min(e, tb.Length - n);
            rest.CopyTo(0, tb, n, l);
            n += l;
            rest = e < rest.Length ? rest.Substring(e + 1) : "";
        }
        return Sanitize(new string(tb, 0, n), cap);
    }

    static string Sanitize(string s, int cap)
    {
        var o = new char[Math.Min(s.Length, cap)];
        for (int i = 0; i < o.Length; i++)
        {
            char ch = s[i];
            o[i] = B.IsAlnum(ch) || ch == '-' || ch == '_' ? ch : '_';
        }
        return o.Length == 0 ? "fs" : new string(o);
    }

    // ------------------------------------------------------------ Linux

    static readonly string[] LinuxTypes =
    {
        "ext2", "ext3", "ext4", "xfs", "btrfs", "f2fs", "bcachefs", "zfs", "ntfs3", "ntfs", "exfat", "fuseblk", "vfat", "jfs", "reiserfs",
    };

    /// The fields of Linux's struct statfs that are used (64-bit layout).
    public struct LinuxStatfs
    {
        public long FBsize;
        public ulong FBlocks;
        public ulong FBfree;
        public ulong FBavail;
        public long FFrsize;
    }

    /// Undo the octal escapes /proc/self/mounts uses for space, tab, \n and \\.
    /// Null if the path does not fit in `cap` bytes.
    public static string? Unescape(string s, int cap = PathMax)
    {
        var buf = new char[cap];
        int n = 0, i = 0;
        while (i < s.Length)
        {
            if (n == buf.Length) return null;
            if (s[i] == '\\' && i + 3 < s.Length)
            {
                if (B.ParseU(s.Substring(i + 1, 3), 255, 8) is ulong v)
                {
                    buf[n++] = (char)v;
                    i += 4;
                    continue;
                }
            }
            buf[n++] = s[i];
            i++;
        }
        return new string(buf, 0, n);
    }

    static List<Mnt> ListLinux(int max)
    {
        // the mount table can be large (containers, snaps): read it whole
        int cap = 256 * 1024;
        string text;
        while (true)
        {
            int fd = Sys.TryOpenRead("/proc/self/mounts");
            if (fd < 0) return new List<Mnt>();
            var tb = new byte[cap];
            int n;
            try { n = Sys.PreadAll(fd, tb); }
            catch (ZErr) { return new List<Mnt>(); }
            finally { Sys.Close(fd); }
            if (n < tb.Length || cap >= 64 << 20)
            {
                text = B.FromBytes(tb, 0, n);
                break;
            }
            cap *= 4;
        }
        return ParseMounts(text, max, LinuxStatfsOf);
    }

    [LibraryImport("libc", EntryPoint = "statfs", SetLastError = true)]
    private static partial int statfs_c(byte* path, byte* buf);

    static LinuxStatfs? LinuxStatfsOf(string path)
    {
        if (!Sys.IsLinux) return null;
        var z = Libc.Z(path);
        var b = new byte[120];
        int rc;
        fixed (byte* p = z)
        fixed (byte* q = b)
            rc = statfs_c(p, q);
        if (rc < 0) return null;
        return new LinuxStatfs
        {
            FBsize = BinaryPrimitives.ReadInt64LittleEndian(b.AsSpan(8)),
            FBlocks = BinaryPrimitives.ReadUInt64LittleEndian(b.AsSpan(16)),
            FBfree = BinaryPrimitives.ReadUInt64LittleEndian(b.AsSpan(24)),
            FBavail = BinaryPrimitives.ReadUInt64LittleEndian(b.AsSpan(32)),
            FFrsize = BinaryPrimitives.ReadInt64LittleEndian(b.AsSpan(72)),
        };
    }

    /// The filesystems of a /proc/self/mounts text, measured with `statfs`.
    public static List<Mnt> ParseMounts(string text, int max, Func<string, LinuxStatfs?> statfs)
    {
        var o = new List<Mnt>();
        foreach (var line in text.Split('\n'))
        {
            if (o.Count == max) break;
            var it = B.Tokenize(line, " ");
            if (it.Count < 3) continue;
            string dev = it[0], mntEsc = it[1], ty = it[2];
            if (mntEsc == "/boot" || mntEsc == "/efi" || B.StartsWith(mntEsc, "/boot/")) continue;
            if (Array.IndexOf(LinuxTypes, ty) < 0) continue;
            // a path too long to keep is skipped: cut, statfs would measure
            // another directory (or fail)
            string? mnt = Unescape(mntEsc, PathMax);
            if (mnt == null) continue;
            if (mnt.Length + 1 > PathMax + 4) continue;
            // the path handed to statfs ends at the first NUL (an escaped \000)
            int nul = mnt.IndexOf('\0');
            if (statfs(nul >= 0 ? mnt.Substring(0, nul) : mnt) is not LinuxStatfs st) continue;
            ulong bs = (ulong)(st.FFrsize > 0 ? st.FFrsize : st.FBsize);
            bool isZfs = ty == "zfs";
            string pool = isZfs ? (dev.IndexOf('/') is int k && k >= 0 ? dev.Substring(0, k) : dev) : dev;
            if (pool.Length > PathMax) continue;
            string key = Cut(isZfs ? pool : dev, PathMax);
            o.Add(new Mnt
            {
                Key = key,
                Mount = mnt,
                ZfsPool = isZfs ? key : null,
                Size = st.FBlocks * bs,
                Avail = st.FBavail * bs,
                Used = Z.SatSubU(st.FBlocks, st.FBfree) * bs,
            });
        }
        return o;
    }

    [LibraryImport("libc", SetLastError = true)]
    private static partial nint realpath(byte* path, byte* resolved);

    /// Block devices (as in the `d.<d>` series) under a filesystem: partitions
    /// map to their disk, device-mapper/md devices to their slaves, and a ZFS
    /// pool to the disks whose udev record says zfs_member with the pool label.
    static string LinuxDevs(string key, bool isZfs)
    {
        var o = new DevList();
        if (isZfs)
        {
            var ents = Sys.ListDir("/sys/class/block");
            if (ents == null) return "";
            foreach (var name in ents)
            {
                string dp = "/sys/class/block/" + name + "/dev";
                if (dp.Length + 1 > 256) continue;
                string? dev = Sys.ReadSmall(dp, 32);
                if (dev == null) continue;
                // a udev record lists every symlink: it can pass 4 KiB
                string up = "/run/udev/data/b" + B.Trim(dev, " \n");
                if (up.Length + 1 > 256) continue;
                string text;
                try { text = Sys.ReadFileAlloc(up, 1 << 20); }
                catch (ZErr) { continue; }
                if (!ZfsMemberOf(text, key)) continue;
                AddDisk(o, name);
            }
            return o.Get();
        }
        if (!B.StartsWith(key, "/dev/")) return "";
        if (key.Length + 1 > 256) return "";
        var z = Libc.Z(key);
        var rb = new byte[4096];
        nint r;
        fixed (byte* p = z)
        fixed (byte* q = rb)
            r = realpath(p, q);
        if (r == 0) return "";
        int len = Array.IndexOf(rb, (byte)0);
        if (len < 0) len = rb.Length;
        string rs = B.FromBytes(rb, 0, len);
        Leaves(o, rs.Substring(rs.LastIndexOf('/') + 1), 0);
        return o.Get();
    }

    static void Leaves(DevList o, string name, int depth)
    {
        if (depth > 4) return;
        string sp = "/sys/class/block/" + name + "/slaves";
        if (sp.Length > 256) return; // bufPrint into 256 bytes failed: Zig returns
        bool any = false;
        var it = Sys.ListDir(sp);
        if (it != null)
        {
            foreach (var sl in it)
            {
                any = true;
                if (sl.Length > 64) continue;
                Leaves(o, sl, depth + 1);
            }
        }
        if (!any) AddDisk(o, name);
    }

    /// Whether a udev record (/run/udev/data/bM:N) is a member of ZFS pool `pool`.
    public static bool ZfsMemberOf(string text, string pool)
    {
        bool typeOk = false, labelOk = false;
        foreach (var line in text.Split('\n'))
        {
            if (line == "E:ID_FS_TYPE=zfs_member") typeOk = true;
            if (B.StartsWith(line, "E:ID_FS_LABEL=") && line.Substring("E:ID_FS_LABEL=".Length) == pool) labelOk = true;
        }
        return typeOk && labelOk;
    }

    /// The comma-separated disk list (Zig's Str of path_max bytes).
    public sealed class DevList
    {
        public System.Text.StringBuilder Sb = new();
        public string Get() => Sb.ToString();
    }

    /// Append the whole disk of block device `name` (a partition's parent).
    static void AddDisk(DevList o, string name)
    {
        string disk = name;
        string pp = "/sys/class/block/" + name + "/partition";
        if (pp.Length + 1 > 256) return;
        if (Sys.Exists(pp))
        {
            string lp = "/sys/class/block/" + name;
            if (Sensors.Readlink(lp, 512) is string t)
            {
                int last = t.LastIndexOf('/');
                if (last < 0) return;
                int prev = last == 0 ? -1 : t.LastIndexOf('/', last - 1);
                if (prev < 0) return;
                disk = t.Substring(prev + 1, last - prev - 1);
            }
        }
        AppendDisk(o, disk);
    }

    /// Add `disk` to the comma-separated list unless it is there (or the list
    /// is full: path_max bytes, about 100 disk names).
    public static void AppendDisk(DevList o, string disk)
    {
        string cur = o.Get();
        foreach (var x in cur.Split(',')) if (x == disk) return;
        int sep = cur.Length > 0 ? 1 : 0;
        if (disk.Length == 0 || cur.Length + sep + disk.Length > PathMax) return;
        if (sep == 1) o.Sb.Append(',');
        o.Sb.Append(disk);
    }

    // ------------------------------------------------------------ macOS

    const int MacStatfsSize = 2168;
    const uint MNT_LOCAL = 0x1000;
    const uint MNT_DONTBROWSE = 0x100000;
    const int MNT_NOWAIT = 2;

    [LibraryImport("libc", EntryPoint = "getfsstat")]
    private static partial int getfsstat_arm(byte* buf, int size, int mode);
    [LibraryImport("libc", EntryPoint = "getfsstat$INODE64")]
    private static partial int getfsstat_x64(byte* buf, int size, int mode);

    static int Getfsstat(byte* buf, int size, int mode) =>
        RuntimeInformation.ProcessArchitecture == Architecture.X64 ? getfsstat_x64(buf, size, mode) : getfsstat_arm(buf, size, mode);

    static string CStr(byte[] b, int off, int len)
    {
        int e = Array.IndexOf(b, (byte)0, off, len);
        return B.FromBytes(b, off, (e < 0 ? off + len : e) - off);
    }

    static List<Mnt> ListMac(int max)
    {
        var o = new List<Mnt>();
        // as many entries as are mounted (getfsstat with no buffer counts them)
        int want = Getfsstat(null, 0, MNT_NOWAIT);
        if (want <= 0) return o;
        int cnt0 = want + 16;
        var buf = new byte[cnt0 * MacStatfsSize];
        int cnt;
        fixed (byte* p = buf) cnt = Getfsstat(p, buf.Length, MNT_NOWAIT);
        if (cnt <= 0) return o;
        for (int i = 0; i < cnt; i++)
        {
            if (o.Count == max) break;
            int b0 = i * MacStatfsSize;
            var sp = buf.AsSpan(b0);
            uint flags = BinaryPrimitives.ReadUInt32LittleEndian(sp.Slice(64));
            if ((flags & MNT_LOCAL) == 0) continue;
            string mnt = CStr(buf, b0 + 88, 1024);
            string from = CStr(buf, b0 + 1112, 1024);
            string ty = CStr(buf, b0 + 72, 16);
            if (ty == "devfs" || ty == "autofs") continue;
            // the sealed system volume and its siblings live under /System/Volumes;
            // "/" stands for the whole boot container.
            if (B.StartsWith(mnt, "/System/Volumes/")) continue;
            if ((flags & MNT_DONTBROWSE) != 0 && mnt != "/") continue;
            if (!B.StartsWith(from, "/dev/disk")) continue;
            // APFS container identity: /dev/diskNsM[sK] -> diskN
            string dn = from.Substring(5);
            int e = 4;
            while (e < dn.Length && B.IsDigit(dn[e])) e++;
            string key = ty == "apfs" ? dn.Substring(0, e) : dn;
            ulong bs = BinaryPrimitives.ReadUInt32LittleEndian(sp);
            ulong blocks = BinaryPrimitives.ReadUInt64LittleEndian(sp.Slice(8));
            ulong bfree = BinaryPrimitives.ReadUInt64LittleEndian(sp.Slice(16));
            ulong bavail = BinaryPrimitives.ReadUInt64LittleEndian(sp.Slice(24));
            o.Add(new Mnt
            {
                Key = Cut(key, PathMax),
                Mount = Cut(mnt, PathMax),
                Size = blocks * bs,
                Avail = bavail * bs,
                Used = Z.SatSubU(blocks, bfree) * bs,
            });
        }
        return o;
    }

    static List<Mnt> ListWin(int max)
    {
        var o = new List<Mnt>();
        char* buf = stackalloc char[512];
        uint n = Win.GetLogicalDriveStringsW(512, buf);
        if (n == 0 || n > 512) return o;
        int i = 0;
        while (i < (int)n && o.Count < max)
        {
            int start = i;
            while (i < (int)n && buf[i] != '\0') i++;
            int len = i - start;
            i++; // skip NUL
            if (len == 0) continue;
            char* root = buf + start;
            if (Win.GetDriveTypeW(root) != Win.DRIVE_FIXED) continue;
            ulong avail = 0, total = 0, free = 0;
            if (Win.GetDiskFreeSpaceExW(root, &avail, &total, &free) == 0) continue;
            uint serial = 0;
            Win.GetVolumeInformationW(root, null, 0, &serial, null, null, null, 0);
            string mount = B.FromUtf16(new string(root, 0, len));
            string key = serial != 0 ? serial.ToString("x8", System.Globalization.CultureInfo.InvariantCulture) : mount;
            o.Add(new Mnt
            {
                Key = Cut(key, PathMax),
                Mount = Cut(mount, PathMax),
                Size = total,
                Avail = avail,
                Used = Z.SatSubU(total, free),
            });
        }
        return o;
    }

    static List<Mnt> List(int max)
    {
        if (Sys.IsLinux) return ListLinux(max);
        if (Sys.IsMacos) return ListMac(max);
        if (Sys.IsWindows) return ListWin(max);
        return new List<Mnt>();
    }
}
