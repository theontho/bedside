package vitals;

/**
 * Platform collector (collect.zig picks collect_linux.Linux or
 * collect_macos.Mac). One instance per daemon or local TUI; not thread-safe.
 */
public interface Collector {
    /** Values the jobs tracker and the process panel share with the collector. */
    final class Shared {
        /** seconds covered by the last sample */
        public double dtS = 0;
        /** all-CPU busy time during the last interval, microseconds */
        public double busyUs = 0;
        /** CPU package watts, NaN when unknown (Zig: null) */
        public double pkgW = Double.NaN;
        /** per-GPU watts (NVML index), NaN when unknown */
        public final double[] gpuW = {Double.NaN, Double.NaN, Double.NaN, Double.NaN,
                Double.NaN, Double.NaN, Double.NaN, Double.NaN};
    }

    /** Fill `s` (already reset to the registry size and time). */
    void sample(Series.Sample s);

    /** The 'N' answer body after "t=...\n\n" (sensors panel). */
    void sensorList(Codec.Buf out, Series.Sample s);

    /** Collector lines of the 'I' answer. */
    void info(Codec.Buf out);

    Shared shared();

    /** Release native resources. */
    void close();

    /** The collector for this OS, registering its series in `reg`. */
    static Collector create(Series.Registry reg) {
        if (Sys.IS_LINUX) return CollectLinux.create(reg);
        if (Sys.IS_MACOS) return CollectMacos.create(reg);
        if (Sys.IS_WINDOWS) return CollectWindows.create(reg);
        throw new VErr("Unsupported");
    }
}
