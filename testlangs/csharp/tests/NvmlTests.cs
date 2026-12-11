// Tests ported from nvml.zig.
using System;
using System.Buffers.Binary;
using System.Collections.Generic;
using System.Text;

namespace Vitals.Tests;

public static class NvmlTests
{
    [Test]
    public static void MapsPathKeepsSpaces()
    {
        T.Eq("/opt/my libs/libnvidia-ml.so.1", Nvml.MapsPath("7f0000000000-7f0000100000 r-xp 00000000 08:01 1234                       /opt/my libs/libnvidia-ml.so.1"));
        T.Eq("", Nvml.MapsPath("7f0000100000-7f0001300000 rw-p 00000000 00:00 0 "));
        T.Eq("", Nvml.MapsPath("7f0000100000-7f0001300000 rw-p 00000000 00:00 0"));
        T.Eq("[heap]", Nvml.MapsPath("55d0-55e0 rw-p 00000000 00:00 0      [heap]"));
    }

    [Test]
    public static void LoadWithoutDriverIsNull()
    {
        if (!OperatingSystem.IsLinux()) return;
        if (Sys.Exists("/proc/driver/nvidia/version")) return;
        T.True(Nvml.Load() == null);
    }
}
