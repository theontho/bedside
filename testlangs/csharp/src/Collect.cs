// collect.zig: platform collector selection. Zig picks the Linux or Mac
// struct at compile time; here both derive from Collector and Create picks
// one at run time.
using System;

namespace Vitals;

public abstract class Collector : IDisposable
{
    /// Per-interval figures the jobs tracker shares (collect_linux.Shared).
    public CollectLinux.Shared Shared = new();
    /// NVML when loaded (Linux), else null.
    public virtual Nvml? Nv => null;

    /// Fill `s` (already Reset to the registry size and time).
    public abstract void Sample(Series.Sample s);
    /// Append the daemon's info lines ("key=value\n").
    public abstract void Info(Codec.Buf output);
    /// Append the sensors list (the 'N' answer body).
    public abstract void SensorList(Codec.Buf output, Series.Sample s);
    public virtual void Dispose() { }

    public static Collector Create(Series.Registry reg)
    {
        if (OperatingSystem.IsLinux()) return new CollectLinux.Linux(reg);
        if (OperatingSystem.IsMacOS()) return new CollectMacos.Mac(reg);
        if (OperatingSystem.IsWindows()) return new CollectWindows.WinCollector(reg);
        throw new PlatformNotSupportedException("vitals supports Linux, macOS and Windows");
    }
}
