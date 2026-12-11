// Tests ported from fs.zig.
using System;
using System.Buffers.Binary;
using System.Collections.Generic;
using System.Text;

namespace Vitals.Tests;

public static class FsTests
{
    static Fs.Mnt M(string key, string mount) => new() { Key = key, Mount = mount, Size = 2UL << 30, Avail = 1UL << 30, Used = 1UL << 30 };

    [Test]
    public static void Labels()
    {
        T.Eq("root", Fs.LabelFor("/", 1, 64));
        T.Eq("models", Fs.LabelFor("/mnt/models", 1, 64));
        T.Eq("My_Disk", Fs.LabelFor("/Volumes/My Disk", 1, 64));
        T.Eq("a-data", Fs.LabelFor("/mnt/a/data", 2, 64));
        T.Eq("mnt-a-data", Fs.LabelFor("/mnt/a/data", 5, 64));
        T.Eq("/mnt/a b", Fs.Unescape("/mnt/a\\040b", 64));
    }

    [Test]
    public static void SameLastComponentGetsDistinctLabels()
    {
        var mnts = new List<Fs.Mnt> { M("/dev/sda1", "/mnt/a/data"), M("/dev/sdb1", "/mnt/b/data"), M("/dev/sdc1", "/srv/models"), M("/dev/sdd1", "/x/data"), M("/dev/sde1", "/y/data") };
        var p = Fs.PickAll(mnts, 8);
        T.Eq(5, p.Count);
        T.Eq("a-data", p[0].Label);
        T.Eq("b-data", p[1].Label);
        T.Eq("models", p[2].Label);
        T.Eq("x-data", p[3].Label);
        T.Eq("y-data", p[4].Label);
    }

    [Test]
    public static void LongMountPathsKept()
    {
        var e = new Fs.Entry();
        string lng = "/Volumes/" + new string('a', 200);
        e.Mount = lng;
        T.Eq(lng, e.Mount);
    }

    [Test]
    public static void DiskListsHoldManyDisks()
    {
        var s = new Fs.DevList();
        for (int i = 0; i < 40; i++) Fs.AppendDisk(s, "nvme" + i + "n1");
        Fs.AppendDisk(s, "nvme3n1");
        T.Eq(40, s.Get().Split(',').Length);
        T.True(s.Get().EndsWith(",nvme39n1", StringComparison.Ordinal));
    }

    [Test]
    public static void UdevRecordsPast4KiB()
    {
        var rec = new StringBuilder();
        for (int i = 0; i < 120; i++) rec.Append("S:disk/by-id/wwn-0x5000c500" + Z.D0(i, 8) + "-part1\n");
        rec.Append("E:ID_FS_TYPE=zfs_member\n");
        string pool = new string('p', 200);
        rec.Append("E:ID_FS_LABEL=" + pool + "\n");
        T.True(rec.Length > 4096);
        T.True(Fs.ZfsMemberOf(rec.ToString(), pool));
        T.False(Fs.ZfsMemberOf(rec.ToString(), "p"));
        T.False(Fs.ZfsMemberOf("E:ID_FS_LABEL=tank\n", "tank"));
        T.True(Fs.ZfsMemberOf("E:ID_FS_TYPE=zfs_member\nE:ID_FS_LABEL=tank", "tank"));
    }

    [Test]
    public static void LongMountPathsSkippedNotCut()
    {
        var text = new StringBuilder();
        text.Append("/dev/nvme0n1p2 / ext4 rw 0 0\n");
        text.Append("proc /proc proc rw 0 0\n");
        text.Append("/dev/sda1 /mnt/").Append('x', 1100).Append(" xfs rw 0 0\n");
        text.Append("/dev/sdb1 /mnt/a\\040b").Append('y', 1020 - "/mnt/a b".Length).Append(" ext4 rw 0 0\n");
        text.Append("tank/home /home zfs rw 0 0\n");
        var seen = new List<string>();
        Fs.LinuxStatfs? Fake(string path)
        {
            seen.Add(path);
            return new Fs.LinuxStatfs { FBsize = 4096, FBlocks = 1UL << 20, FBfree = 1UL << 19, FBavail = 1UL << 19 };
        }
        var m = Fs.ParseMounts(text.ToString(), 8, Fake);
        T.Eq(3, m.Count);
        T.Eq(3, seen.Count);
        T.Eq("/", m[0].Mount);
        T.Eq(1020, m[1].Mount.Length);
        T.True(m[1].Mount.StartsWith("/mnt/a b", StringComparison.Ordinal));
        T.Eq("tank", m[2].Key);
        T.Eq("tank", m[2].ZfsPool);
        foreach (var p in seen) T.True(p.Length < 1100);
    }

    [Test]
    public static void LabelSuffixesNearLimit()
    {
        string lng = new string('L', Fs.LabelMax);
        string sfx = Fs.Suffixed(lng, 2);
        T.Eq(Fs.LabelMax, sfx.Length);
        T.True(sfx.EndsWith("L-2", StringComparison.Ordinal));
        T.Eq("data-12", Fs.Suffixed("data", 12));
        string path = "/" + new string('m', 79);
        var p = Fs.PickAll(new List<Fs.Mnt> { M("/dev/sda1", path), M("/dev/sdb1", path) }, 4);
        T.Eq(2, p.Count);
        T.True(p[0].Label != p[1].Label);
        T.True(p[1].Label.EndsWith("-2", StringComparison.Ordinal));
    }

    [Test]
    public static void ThreeFilesystemsAtSamePath()
    {
        var p = Fs.PickAll(new List<Fs.Mnt> { M("/dev/sda1", "/data"), M("/dev/sdb1", "/data"), M("/dev/sdc1", "/data"), M("/dev/sdd1", "/data") }, 4);
        T.Eq("data", p[0].Label);
        T.Eq("data-2", p[1].Label);
        T.Eq("data-3", p[2].Label);
        T.Eq("data-4", p[3].Label);
    }

    [Test]
    public static void ListsThisMachine()
    {
        // the real mount table: whatever is listed has a label and sizes
        var f = new Fs();
        var reg = new Series.Registry();
        var s = new Series.Sample();
        s.Reset(0, 0);
        f.Sample(reg, s, 1);
        var b = new Codec.Buf();
        f.Info(b);
        if (OperatingSystem.IsMacOS()) T.True(b.ToString().Contains("fs.root=/", StringComparison.Ordinal), b.ToString());
    }
}
