package vitals;

import java.lang.foreign.*;
import java.lang.invoke.MethodHandle;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.HashMap;
import java.util.Map;

import static java.lang.foreign.ValueLayout.*;

/**
 * Per-process statistics for the process panel (procs.zig; live only, never
 * stored). The daemon scans processes only while a client asks for them;
 * rates are deltas against the previous scan. Linux reads /proc (stat for
 * every process, io for the daemon's user, energy estimated from the CPU
 * package power); macOS uses proc_pid_rusage for the daemon's user, and
 * /usr/bin/nettop for per-process network while a client sorts by it.
 *
 * Optional values: float/double fields use NaN for Zig's null; `mem` uses
 * {@link #NONE}. The client half (Key, Header, Row, parse) is used by the TUI.
 */
public final class Procs {
    private Procs() {}

    /** "no value" for u64 fields held in a long */
    public static final long NONE = Long.MIN_VALUE;

    public enum Key {
        CPU, MEM, DISK, NET, ENERGY;

        static final Key[] ALL = values();

        /** The key with this wire number, or null when out of range. */
        public static Key fromIndex(int i) {
            return i >= 0 && i < ALL.length ? ALL[i] : null;
        }
    }

    public static final String[] KEY_NAMES = {"cpu", "mem", "disk", "net", "energy"};

    public static String keyName(Key k) {
        return k == null ? "cpu" : KEY_NAMES[k.ordinal()];
    }

    /** The key named `s`, or null. */
    public static Key keyFromName(String s) {
        for (int i = 0; i < KEY_NAMES.length; i++) if (KEY_NAMES[i].equals(s)) return Key.ALL[i];
        return null;
    }

    static double u2d(long v) {
        return v >= 0 ? (double) v : (double) (v >>> 1) * 2.0 + (v & 1);
    }

    /** Unsigned saturating add (Zig +| on u64). */
    static long satAddU(long a, long b) {
        long r = a + b;
        return Long.compareUnsigned(r, a) < 0 ? -1L : r;
    }

    /** One process in a scan. Rates are NaN when unknown (first scan, or not readable). */
    public static final class Proc {
        public int pid;
        /** % of one core (f32) */
        public float cpu = Float.NaN;
        /** bytes (Linux RSS, macOS phys_footprint), NONE when unknown */
        public long mem = NONE;
        public double rd = Double.NaN, wr = Double.NaN, rx = Double.NaN, tx = Double.NaN;
        public float watts = Float.NaN;
        public String name = "";

        public Proc() {}

        public Proc(int pid) {
            this.pid = pid;
        }

        public String nameStr() {
            return name;
        }

        public void setName(String s) {
            name = Sys.utf8Prefix(s, 32);
        }

        /** The value a sort key ranks by (higher first); -1 when unknown. */
        public double rank(Key k) {
            switch (k) {
                case MEM: return mem == NONE ? -1 : u2d(mem);
                case DISK: return Double.isNaN(rd) && Double.isNaN(wr) ? -1 : (Double.isNaN(rd) ? 0 : rd) + (Double.isNaN(wr) ? 0 : wr);
                case NET: return Double.isNaN(rx) && Double.isNaN(tx) ? -1 : (Double.isNaN(rx) ? 0 : rx) + (Double.isNaN(tx) ? 0 : tx);
                case ENERGY: return Float.isNaN(watts) ? -1 : watts;
                default: return Float.isNaN(cpu) ? -1 : cpu;
            }
        }
    }

    /** Indices of the `n` highest-ranked processes for `k` (ties: lower pid). */
    public static int[] topN(java.util.List<Proc> list, Key k, int n) {
        int len = list.size();
        double[] r = new double[len];
        Integer[] idx = new Integer[len];
        for (int i = 0; i < len; i++) {
            idx[i] = i;
            r[i] = list.get(i).rank(k);
        }
        Arrays.sort(idx, (a, b) -> {
            if (r[a] != r[b]) return r[a] > r[b] ? -1 : 1;
            return Integer.compare(list.get(a).pid, list.get(b).pid);
        });
        int m = Math.min(n, len);
        int[] out = new int[m];
        for (int i = 0; i < m; i++) out[i] = idx[i];
        return out;
    }

    // ---------------------------------------------------------------- Linux parsers

    public static final class StatFields {
        public String comm;
        public int state;
        public int ppid;
        /** utime + stime */
        public long ticks;
        public long threads;
        /** starttime, clock ticks after boot */
        public long start;
        public long rssPages;
    }

    /**
     * Parse /proc/<pid>/stat. The command name may hold spaces and
     * parentheses, so the fields start after the last ')'.
     */
    public static StatFields parseStat(String text) {
        int open = text.indexOf('(');
        if (open < 0) return null;
        int close = text.lastIndexOf(')');
        if (close < 0) return null;
        if (close < open || close + 2 > text.length()) return null;
        int[] fb = new int[22], fe = new int[22];
        int n = 0;
        int i = close + 1;
        int len = text.length();
        while (n < 22) {
            while (i < len && (text.charAt(i) == ' ' || text.charAt(i) == '\n')) i++;
            if (i == len) break;
            int b = i;
            while (i < len && text.charAt(i) != ' ' && text.charAt(i) != '\n') i++;
            fb[n] = b;
            fe[n] = i;
            n++;
        }
        if (n < 22) return null;
        StatFields st = new StatFields();
        st.comm = text.substring(open + 1, close);
        st.state = fe[0] > fb[0] ? text.charAt(fb[0]) : '?';
        Long pp = Sys.parseInt(text.substring(fb[1], fe[1]), Integer.MIN_VALUE, Integer.MAX_VALUE);
        st.ppid = pp == null ? 0 : (int) (long) pp;
        st.ticks = satAddU(statU64(text, fb[11], fe[11]), statU64(text, fb[12], fe[12]));
        long th = statU64(text, fb[17], fe[17]);
        st.threads = Long.compareUnsigned(th, 0xffffffffL) > 0 ? 0xffffffffL : th;
        st.start = statU64(text, fb[19], fe[19]);
        st.rssPages = statU64(text, fb[21], fe[21]);
        return st;
    }

    /**
     * A decimal field of /proc/<pid>/stat; 0 when it is not a number or
     * overflows (as std.fmt.parseInt(u64, s, 10) catch 0, which also takes a
     * leading '+' and '_' separators: kept for identical results).
     */
    static long statU64(String s, int b, int e) {
        long v = 0;
        for (int i = b; i < e; i++) {
            char ch = s.charAt(i);
            if (ch < '0' || ch > '9') {
                Long p = Sys.parseU64(s.substring(b, e));
                return p == null ? 0 : p;
            }
            long hi = Math.unsignedMultiplyHigh(v, 10);
            if (hi != 0) return 0;
            long nv = v * 10;
            long r = nv + (ch - '0');
            if (Long.compareUnsigned(r, nv) < 0) return 0;
            v = r;
        }
        if (e == b) return 0;
        return v;
    }

    /** read_bytes and write_bytes from /proc/<pid>/io (storage I/O, not cache), or null. */
    public static long[] parseIo(String text) {
        Long[] out = {null, null};
        String[] keys = {"read_bytes:", "write_bytes:"};
        int p = 0;
        while (true) {
            int nl = text.indexOf('\n', p);
            String line = nl < 0 ? text.substring(p) : text.substring(p, nl);
            for (int i = 0; i < 2; i++) {
                if (line.startsWith(keys[i])) out[i] = Sys.parseU64(Sys.trim(line.substring(keys[i].length()), " \t"));
            }
            if (nl < 0) break;
            p = nl + 1;
        }
        return out[0] != null && out[1] != null ? new long[] {out[0], out[1]} : null;
    }

    /** Real uid from /proc/<pid>/status ("Uid:\treal\teffective..."), or -1. */
    public static long parseStatusUid(String text) {
        int p = 0;
        while (true) {
            int nl = text.indexOf('\n', p);
            String line = nl < 0 ? text.substring(p) : text.substring(p, nl);
            if (line.startsWith("Uid:")) {
                String rest = line.substring(4);
                int i = 0;
                while (i < rest.length() && (rest.charAt(i) == ' ' || rest.charAt(i) == '\t')) i++;
                if (i == rest.length()) return -1;
                int b = i;
                while (i < rest.length() && rest.charAt(i) != ' ' && rest.charAt(i) != '\t') i++;
                Long v = Sys.parseInt(rest.substring(b, i), 0, 0xffffffffL);
                return v == null ? -1 : v;
            }
            if (nl < 0) return -1;
            p = nl + 1;
        }
    }

    static char ctl(char ch) {
        return ch < 0x20 || ch == 0x7f ? ' ' : ch;
    }

    /** /proc/<pid>/cmdline (NUL-separated) as one line, tabs and controls replaced, at most cap bytes. */
    public static String cmdline(String raw, int cap) {
        int len = raw.length();
        while (len > 0 && raw.charAt(len - 1) == 0) len--;
        int n = Math.min(len, cap);
        char[] o = new char[n];
        for (int i = 0; i < n; i++) o[i] = ctl(raw.charAt(i));
        return new String(o);
    }

    /**
     * macOS KERN_PROCARGS2 buffer: i32 argc, exec path, NULs, argc strings.
     * Returns the arguments joined by spaces (at most cap bytes).
     */
    public static String procArgs2(byte[] raw, int rawLen, int cap) {
        if (rawLen < 4) return "";
        int argc = (raw[0] & 0xff) | (raw[1] & 0xff) << 8 | (raw[2] & 0xff) << 16 | (raw[3] & 0xff) << 24;
        int i = 4;
        while (i < rawLen && raw[i] != 0) i++;
        while (i < rawLen && raw[i] == 0) i++;
        char[] buf = new char[cap];
        int o = 0;
        for (int k = 0; k < argc && i < rawLen && o < cap; k++) {
            if (k > 0) buf[o++] = ' ';
            while (i < rawLen && raw[i] != 0 && o < cap) {
                buf[o++] = ctl((char) (raw[i] & 0xff));
                i++;
            }
            i++;
        }
        return Sys.utf8Prefix(new String(buf, 0, o), o);
    }

    /** One line of `nettop -P -L 1 -x -J bytes_in,bytes_out`: "name.pid,in,out,": {pid, rx, tx} or null. */
    public static long[] parseNettopLine(String line) {
        Split it = new Split(line, ',');
        String who = it.next();
        if (who == null) return null;
        int dot = who.lastIndexOf('.');
        if (dot < 0) return null;
        Long pid = Sys.parseInt(who.substring(dot + 1), Integer.MIN_VALUE, Integer.MAX_VALUE);
        if (pid == null) return null;
        String a = it.next();
        if (a == null) return null;
        Long rx = Sys.parseU64(a);
        if (rx == null) return null;
        String b = it.next();
        if (b == null) return null;
        Long tx = Sys.parseU64(b);
        if (tx == null) return null;
        return new long[] {pid, rx, tx};
    }

    /** std.mem.splitScalar: every piece, empty ones included. */
    static final class Split {
        final String s;
        final char d;
        int p = 0;
        boolean done = false;

        Split(String s, char d) {
            this.s = s;
            this.d = d;
        }

        String next() {
            if (done) return null;
            int e = s.indexOf(d, p);
            if (e < 0) {
                done = true;
                return s.substring(p);
            }
            String r = s.substring(p, e);
            p = e + 1;
            return r;
        }
    }

    // ---------------------------------------------------------------- wire format

    /** Options for an answer. */
    public static final class Opts {
        public Key key = Key.CPU;
        public int n = 20;
        /** send command lines (the Unix socket); TCP clients get names only by default */
        public boolean args = true;

        public Opts() {}

        public Opts(Key key, int n, boolean args) {
            this.key = key;
            this.n = n;
            this.args = args;
        }
    }

    /** Header fields of a `P` answer. */
    public static final class Header {
        public Key sort = Key.CPU;
        public boolean[] keys = new boolean[KEY_NAMES.length];
        public boolean energyEst = false;
        public long procs = 0;
        public long unreadable = 0;
        public double window = 0;
        /** seconds between the daemon's scans (0: not sent, an older daemon) */
        public double interval = 0;

        public void reset() {
            sort = Key.CPU;
            Arrays.fill(keys, false);
            energyEst = false;
            procs = 0;
            unreadable = 0;
            window = 0;
            interval = 0;
        }
    }

    /** A parsed row; NaN for "-". */
    public static final class Row {
        public int pid = 0;
        public String user = "";
        public double cpu = Double.NaN, mem = Double.NaN, rd = Double.NaN, wr = Double.NaN,
                rx = Double.NaN, tx = Double.NaN, watts = Double.NaN;
        public String name = "";
        public String args = "";

        public double rank(Key k) {
            switch (k) {
                case MEM: return Double.isNaN(mem) ? -1 : mem;
                case DISK: return Double.isNaN(rd) && Double.isNaN(wr) ? -1 : (Double.isNaN(rd) ? 0 : rd) + (Double.isNaN(wr) ? 0 : wr);
                case NET: return Double.isNaN(rx) && Double.isNaN(tx) ? -1 : (Double.isNaN(rx) ? 0 : rx) + (Double.isNaN(tx) ? 0 : tx);
                case ENERGY: return Double.isNaN(watts) ? -1 : watts;
                default: return Double.isNaN(cpu) ? -1 : cpu;
            }
        }
    }

    /** A number column: NaN for empty, "-", unparsable or non-finite. */
    static double optNum(String s) {
        if (s.isEmpty() || s.equals("-")) return Double.NaN;
        Double v = Sys.parseFloat(s);
        if (v == null || v.isNaN() || v.isInfinite()) return Double.NaN;
        return v;
    }

    private static String orEmpty(String s) {
        return s == null ? "" : s;
    }

    /**
     * Parse a `P` payload: header lines (key=value) up to an empty line, then
     * one tab-separated row per process. Unknown header keys and extra
     * columns are ignored. Fills rows[0..n) (new Row objects) and returns n.
     */
    public static int parse(String text, Header hdr, Row[] rows) {
        hdr.reset();
        Split it = new Split(text, '\n');
        String line;
        while ((line = it.next()) != null) {
            if (line.isEmpty()) break;
            int eq = line.indexOf('=');
            if (eq < 0) continue;
            String k = line.substring(0, eq);
            String v = line.substring(eq + 1);
            switch (k) {
                case "sort" -> {
                    Key kk = keyFromName(v);
                    hdr.sort = kk == null ? Key.CPU : kk;
                }
                case "keys" -> {
                    Split ki = new Split(v, ',');
                    String nm;
                    while ((nm = ki.next()) != null) {
                        Key kk = keyFromName(nm);
                        if (kk != null) hdr.keys[kk.ordinal()] = true;
                    }
                }
                case "energy" -> hdr.energyEst = v.equals("est");
                case "procs" -> {
                    Long x = Sys.parseU64(v);
                    hdr.procs = x == null ? 0 : x;
                }
                case "unreadable" -> {
                    Long x = Sys.parseU64(v);
                    hdr.unreadable = x == null ? 0 : x;
                }
                case "window" -> {
                    double x = optNum(v);
                    hdr.window = Double.isNaN(x) ? 0 : x;
                }
                case "interval" -> {
                    double x = optNum(v);
                    hdr.interval = Double.isNaN(x) ? 0 : x;
                }
                default -> { }
            }
        }
        int n = 0;
        while ((line = it.next()) != null) {
            if (n == rows.length) break;
            if (line.isEmpty()) continue;
            Split f = new Split(line, '\t');
            Row r = new Row();
            String ps = f.next();
            if (ps == null) continue;
            Long pid = Sys.parseInt(ps, Integer.MIN_VALUE, Integer.MAX_VALUE);
            if (pid == null) continue;
            r.pid = (int) (long) pid;
            r.user = orEmpty(f.next());
            r.cpu = optNum(orEmpty(f.next()));
            r.mem = optNum(orEmpty(f.next()));
            r.rd = optNum(orEmpty(f.next()));
            r.wr = optNum(orEmpty(f.next()));
            r.rx = optNum(orEmpty(f.next()));
            r.tx = optNum(orEmpty(f.next()));
            r.watts = optNum(orEmpty(f.next()));
            r.name = orEmpty(f.next());
            r.args = orEmpty(f.next());
            rows[n++] = r;
        }
        return n;
    }

    /** Text field with tabs and line breaks replaced (they delimit the format). */
    static void field(Codec.Buf out, String s) {
        for (int i = 0; i < s.length(); i++) {
            char ch = s.charAt(i);
            out.byte_(ch == '\t' || ch == '\n' || ch == '\r' ? ' ' : ch);
        }
    }

    /** A number with `prec` decimals into a 48-byte buffer ("-" when unknown or too long). */
    static void num(Codec.Buf out, double v, int prec) {
        if (Double.isNaN(v) || Double.isInfinite(v)) {
            out.str8("-");
            return;
        }
        String s = ZigFmt.fmt(v, prec);
        out.str8(s.length() > 48 ? "-" : s);
    }

    /** Write one row (see parse for the column order). */
    public static void writeRow(Codec.Buf out, Proc p, String user, String args) {
        out.str8(Integer.toString(p.pid));
        out.byte_('\t');
        field(out, user);
        out.byte_('\t');
        num(out, Float.isNaN(p.cpu) ? Double.NaN : (double) p.cpu, 1);
        out.byte_('\t');
        num(out, p.mem == NONE ? Double.NaN : u2d(p.mem), 0);
        out.byte_('\t');
        num(out, p.rd, 0);
        out.byte_('\t');
        num(out, p.wr, 0);
        out.byte_('\t');
        num(out, p.rx, 0);
        out.byte_('\t');
        num(out, p.tx, 0);
        out.byte_('\t');
        num(out, Float.isNaN(p.watts) ? Double.NaN : (double) p.watts, 3);
        out.byte_('\t');
        field(out, p.nameStr());
        out.byte_('\t');
        field(out, args);
        out.byte_('\n');
    }

    // ---------------------------------------------------------------- users

    private static final MethodHandle GETPWUID = Native.fn("getpwuid", FunctionDescriptor.of(ADDRESS, JAVA_INT));

    /** uid -> user name, cached (getpwuid once per uid). */
    public static final class Users {
        final HashMap<Long, String> map = new HashMap<>();

        public String name(long uid) {
            String v = map.get(uid);
            if (v != null) return v;
            String s = null;
            try {
                MemorySegment pw = (MemorySegment) GETPWUID.invokeExact((int) uid);
                if (!pw.equals(MemorySegment.NULL)) {
                    MemorySegment nm = pw.reinterpret(8).get(ADDRESS, 0);
                    String full = Native.fromC(nm, 4096);
                    if (full != null) s = Sys.utf8Prefix(full, 23);
                }
            } catch (Throwable t) {
                s = null;
            }
            if (s == null) s = Long.toString(uid);
            // Zig keeps the name in a zeroed 24-byte buffer and slices to the first NUL
            int z = s.indexOf('\0');
            if (z >= 0) s = s.substring(0, z);
            map.put(uid, s);
            return s;
        }
    }

    // ---------------------------------------------------------------- scan period

    public static final long NS_PER_S = 1_000_000_000L;
    public static final long PERIOD_SMALL_NS = 2 * NS_PER_S;
    public static final long PERIOD_LARGE_NS = 4 * NS_PER_S;
    public static final long LARGE_ABOVE = 1100;
    public static final long SMALL_BELOW = 900;

    /** The period after a scan that saw `procs` processes, from the current one. */
    public static long nextPeriod(long cur, long procs) {
        if (cur == PERIOD_LARGE_NS) return procs < SMALL_BELOW ? PERIOD_SMALL_NS : PERIOD_LARGE_NS;
        return procs > LARGE_ABOVE ? PERIOD_LARGE_NS : PERIOD_SMALL_NS;
    }

    /**
     * The mean CPU package power over a scan window, for the Linux energy
     * split: the caller adds each sample taken since the last scan and takes
     * the mean at the next one.
     */
    public static final class PowerMean {
        public double sum = 0;
        public long n = 0;

        /** Add a reading (NaN: none). */
        public void add(double w) {
            if (Double.isNaN(w) || Double.isInfinite(w)) return;
            sum += w;
            n++;
        }

        /** The mean since the last take (`fallback`, NaN for null, when nothing was added); clears. */
        public double take(double fallback) {
            double r = n > 0 ? sum / (double) n : fallback;
            sum = 0;
            n = 0;
            return r;
        }
    }

    // ---------------------------------------------------------------- native (Linux scan)

    private static final MethodHandle OPENAT = Native.LINUX ? Native.LINKER.downcallHandle(
            Native.LIBC.find("openat").orElseThrow(),
            FunctionDescriptor.of(JAVA_INT, JAVA_INT, ADDRESS, JAVA_INT, JAVA_INT), Linker.Option.firstVariadicArg(3)) : null;
    private static final MethodHandle PREAD = Native.fnErrno("pread",
            FunctionDescriptor.of(JAVA_LONG, JAVA_INT, ADDRESS, JAVA_LONG, JAVA_LONG));
    private static final MethodHandle CLOSE = Native.fn("close", FunctionDescriptor.of(JAVA_INT, JAVA_INT));
    private static final MethodHandle OPENDIR = Native.LINUX ? Native.fn("opendir", FunctionDescriptor.of(ADDRESS, ADDRESS)) : null;
    private static final MethodHandle READDIR = Native.LINUX ? Native.fn("readdir", FunctionDescriptor.of(ADDRESS, ADDRESS)) : null;
    private static final MethodHandle CLOSEDIR = Native.LINUX ? Native.fn("closedir", FunctionDescriptor.of(JAVA_INT, ADDRESS)) : null;
    private static final MethodHandle SYSCONF = Native.fn("sysconf", FunctionDescriptor.of(JAVA_LONG, JAVA_INT));
    private static final MethodHandle GETRLIMIT = Native.fn("getrlimit", FunctionDescriptor.of(JAVA_INT, JAVA_INT, ADDRESS));
    private static final MethodHandle SETRLIMIT = Native.fn("setrlimit", FunctionDescriptor.of(JAVA_INT, JAVA_INT, ADDRESS));
    private static final int O_RDONLY_CLOEXEC = Native.O_RDONLY | Native.O_CLOEXEC;

    static void closeFd(int fd) {
        try { int r = (int) CLOSE.invokeExact(fd); } catch (Throwable t) { /* ignore */ }
    }

    /** Native scratch for the Linux scan (one per scanner). */
    static final class Nat {
        final Arena arena = Arena.ofShared();
        final MemorySegment errno = arena.allocate(Native.CAPTURE);
        final MemorySegment path = arena.allocate(64);
        final MemorySegment buf = arena.allocate(2048);
        final MemorySegment rl = arena.allocate(16, 8);
        final byte[] jb = new byte[2048];

        /** NUL-terminated ASCII path into `path` (fits: pid + suffix). */
        MemorySegment z(String s) {
            int n = Math.min(s.length(), 63);
            for (int i = 0; i < n; i++) path.set(JAVA_BYTE, i, (byte) s.charAt(i));
            path.set(JAVA_BYTE, n, (byte) 0);
            return path;
        }

        int openat(int dirfd, String rel) {
            if (OPENAT == null) return -1;
            try { return (int) OPENAT.invokeExact(dirfd, z(rel), O_RDONLY_CLOEXEC, 0); } catch (Throwable t) { return -1; }
        }

        /** One pread at offset `off` of up to len bytes into buf; -1 on error (EINTR retried). */
        long pread1(int fd, long off, long len) {
            while (true) {
                long r;
                try {
                    r = (long) PREAD.invokeExact(errno, fd, buf.asSlice(off), len, off);
                } catch (Throwable t) {
                    return -1;
                }
                if (r < 0) {
                    if (Native.errno(errno) == 4) continue;
                    return -1;
                }
                return r;
            }
        }

        /** sys.preadOnce into a buffer of `cap` bytes: the text, or null on error. */
        String preadOnce(int fd, int cap) {
            long r = pread1(fd, 0, cap);
            if (r < 0) return null;
            return text((int) r);
        }

        /** sys.preadAll into a buffer of `cap` bytes. */
        String preadAll(int fd, int cap) {
            int n = 0;
            while (n < cap) {
                long r = pread1(fd, n, cap - n);
                if (r < 0) return null;
                if (r == 0) break;
                n += (int) r;
            }
            return text(n);
        }

        private String text(int n) {
            MemorySegment.copy(buf, JAVA_BYTE, 0, jb, 0, n);
            return Sys.str(jb, 0, n);
        }

        void close() {
            arena.close();
        }
    }

    // ---------------------------------------------------------------- scanner

    /** The previous reading of a process. */
    public static final class Prev {
        public long start;
        /** Linux clock ticks; macOS ns */
        public long cpu;
        public long rd = NONE, wr = NONE;
        /** nJ */
        public long energy = NONE;
        public boolean ioDenied = false;
        /**
         * Linux: /proc/<pid>/stat and /proc/<pid>/io kept open (pread is
         * ~2.5x cheaper than openat + read + close); owned by whichever map
         * holds the entry
         */
        public int statFd = -1, ioFd = -1;

        Prev(long start, long cpu) {
            this.start = start;
            this.cpu = cpu;
        }
    }

    static final long NO_DTICKS = -1L; // u64 max

    public static final class Scanner {
        public final ArrayList<Proc> list = new ArrayList<>();
        /** Linux: per list entry, CPU ticks since the previous scan (NO_DTICKS: none) */
        long[] dticks = new long[256];
        public HashMap<Integer, Prev> prev = new HashMap<>();
        HashMap<Integer, Prev> next = new HashMap<>();
        public long lastNs = 0;
        public double windowS = 0;
        public long unreadable = 0;
        /** scan period chosen from the last scan's process count (nextPeriod) */
        public long periodNs = PERIOD_SMALL_NS;
        final Users users = new Users();
        public boolean energyEst = Sys.IS_LINUX;
        // Linux
        final String root;
        int procFd = -1;
        public long page = 4096;
        /** stat files kept open, and how many may be (below RLIMIT_NOFILE) */
        public long openFds = 0;
        public long fdBudget = 0;
        Nat nat;
        // macOS
        Darwin.PidList pids;
        Darwin.RusageV6 ri;
        long tbNum = 1, tbDen = 1;
        // Windows
        Arena winArena;
        final MemorySegment[] winBuf = new MemorySegment[1];
        // network (macOS nettop), on demand
        long netUntilNs = 0;
        long netLastNs = 0;
        HashMap<Integer, long[]> netPrev = new HashMap<>();
        final HashMap<Integer, double[]> netRates = new HashMap<>();
        boolean netOk = false;
        Arena macArena;
        MemorySegment argsBuf;
        byte[] argsJava;
        MemorySegment nameBuf, shortInfo, mib, lenp;
        /** proc_pid_rusage v6 works on this kernel */
        boolean v6Ok = false;

        public Scanner() {
            this("/proc");
        }

        /** A scanner of another proc root (tests use a fake one; Linux only). */
        public Scanner(String root) {
            this.root = root;
            if (Sys.IS_LINUX) {
                nat = new Nat();
                try {
                    procFd = Native.open(root, Native.O_RDONLY | Native.O_DIRECTORY, 0);
                    long ps = (long) SYSCONF.invokeExact(30 /* _SC_PAGESIZE */);
                    if (ps > 0) page = ps;
                    // room for a stat fd per process: raise the soft limit toward
                    // the hard one, and leave 512 for clients and collectors
                    MemorySegment rl = nat.rl;
                    if ((int) GETRLIMIT.invokeExact(7 /* RLIMIT_NOFILE */, rl) == 0) {
                        long cur = rl.get(JAVA_LONG, 0), max = rl.get(JAVA_LONG, 8);
                        long want = Long.compareUnsigned(max, 16384) < 0 ? max : 16384;
                        if (Long.compareUnsigned(cur, want) < 0) {
                            rl.set(JAVA_LONG, 0, want);
                            int r1 = (int) SETRLIMIT.invokeExact(7, rl);
                            int r2 = (int) GETRLIMIT.invokeExact(7, rl);
                            cur = rl.get(JAVA_LONG, 0);
                        }
                        long m = Long.compareUnsigned(cur, 16384) < 0 ? cur : 16384;
                        fdBudget = Math.max(m - 512, 0);
                    }
                } catch (Throwable t) {
                    // keep defaults
                }
            }
            if (Sys.IS_MACOS) {
                long[] tb = Darwin.machTimebaseInfo();
                if (tb != null) {
                    tbNum = tb[0];
                    tbDen = tb[1];
                }
                netOk = Darwin.access("/usr/bin/nettop", 1);
                pids = new Darwin.PidList();
                macArena = Arena.ofShared();
                ri = new Darwin.RusageV6(macArena);
                nameBuf = macArena.allocate(64);
                shortInfo = macArena.allocate(Darwin.BSD_SHORT_INFO_SIZE, 8);
                mib = macArena.allocate(12, 4);
                lenp = macArena.allocate(8, 8);
            }
            if (Sys.IS_WINDOWS) {
                winArena = Arena.ofShared();
            }
        }

        private void closeFds(Map<Integer, Prev> m) {
            for (Prev v : m.values()) {
                v.statFd = dropFd(v.statFd);
                v.ioFd = dropFd(v.ioFd);
            }
        }

        private int dropFd(int fd) {
            if (fd < 0) return -1;
            closeFd(fd);
            openFds = Math.max(openFds - 1, 0);
            return -1;
        }

        public void close() {
            closeFds(prev);
            closeFds(next);
            if (procFd >= 0) closeFd(procFd);
            procFd = -1;
            if (nat != null) nat.close();
            nat = null;
            if (pids != null) pids.close();
            if (macArena != null) macArena.close();
            macArena = null;
            if (winArena != null) winArena.close();
            winArena = null;
            winBuf[0] = null;
        }

        /** Forget previous readings (a scan after a long pause would average rates over the whole pause). */
        public void reset() {
            closeFds(prev);
            prev.clear();
            lastNs = 0;
            windowS = 0;
        }

        /** Time from the last scan to the next one (the short period after a scan without rates). */
        public long periodNow() {
            return windowS == 0 ? PERIOD_SMALL_NS : periodNs;
        }

        /** A scan is due at `now` (`slack`: how early a periodic caller may be). */
        public boolean due(long nowNs, long slackNs) {
            return lastNs == 0 || Sys.satSubU(nowNs, lastNs) + slackNs >= periodNow();
        }

        /** Sort keys this host can answer. */
        public boolean[] keys() {
            boolean[] k = new boolean[KEY_NAMES.length];
            Arrays.fill(k, true);
            k[Key.NET.ordinal()] = Sys.IS_MACOS && netOk;
            return k;
        }

        public String keysText() {
            StringBuilder b = new StringBuilder();
            boolean[] k = keys();
            for (int i = 0; i < k.length; i++) {
                if (!k[i]) continue;
                if (b.length() > 0) b.append(',');
                b.append(KEY_NAMES[i]);
            }
            return b.toString();
        }

        /** Read every process; rates are against the previous scan. `cpuW` is the package power (NaN: none). */
        public void scan(long nowNs, double cpuW) {
            double dt = lastNs > 0 && Long.compareUnsigned(nowNs, lastNs) > 0 ? u2d(nowNs - lastNs) / 1e9 : 0;
            list.clear();
            next.clear();
            unreadable = 0;
            if (Sys.IS_LINUX) scanLinux(dt, cpuW);
            else if (Sys.IS_MACOS) scanMac(dt);
            else if (Sys.IS_WINDOWS) scanWindows(dt);
            closeFds(prev); // processes that are gone
            HashMap<Integer, Prev> t = prev;
            prev = next;
            next = t;
            windowS = dt;
            lastNs = nowNs;
            periodNs = nextPeriod(periodNs, list.size() + unreadable);
            if (Sys.IS_MACOS && Long.compareUnsigned(nowNs, netUntilNs) < 0
                    && Long.compareUnsigned(Sys.satSubU(nowNs, netLastNs), 4900L * 1_000_000L) >= 0) sampleNet(nowNs);
            if (Sys.IS_MACOS && !netRates.isEmpty() && Long.compareUnsigned(nowNs, netUntilNs) < 0) {
                for (Proc p : list) {
                    double[] r = netRates.get(p.pid);
                    if (r != null) {
                        p.rx = r[0];
                        p.tx = r[1];
                    }
                }
            }
        }

        private void scanWindows(double dt) {
            if (winArena == null) return;
            CollectWindows.scanProcessTable(winBuf, winArena, (pid, ppid, name, start, cpuNs, mem, rd, wr, threads, state, runnable) -> {
                Proc p = new Proc(pid);
                p.setName(name.isEmpty() ? "System" : name);
                p.mem = mem;
                Prev old = prev.get(pid);
                if (old != null && old.start == start && dt > 0.0) {
                    if (Long.compareUnsigned(cpuNs, old.cpu) >= 0) {
                        double dCpuS = u2d(cpuNs - old.cpu) / 1e9;
                        p.cpu = (float) (100.0 * dCpuS / dt);
                    }
                    if (old.rd != NONE && Long.compareUnsigned(rd, old.rd) >= 0) {
                        p.rd = u2d(rd - old.rd) / 1024.0 / dt;
                    }
                    if (old.wr != NONE && Long.compareUnsigned(wr, old.wr) >= 0) {
                        p.wr = u2d(wr - old.wr) / 1024.0 / dt;
                    }
                }
                Prev cur = new Prev(start, cpuNs);
                cur.rd = rd;
                cur.wr = wr;
                next.put(pid, cur);
                list.add(p);
            });
        }

        private void scanLinux(double dt, double cpuW) {
            if (procFd < 0 || OPENDIR == null) return;
            MemorySegment dir;
            try (Arena a = Arena.ofConfined()) {
                dir = (MemorySegment) OPENDIR.invokeExact(Native.cstr(a, root));
            } catch (Throwable t) {
                return;
            }
            if (dir.equals(MemorySegment.NULL)) return;
            try {
                long totalDticks = 0;
                while (true) {
                    MemorySegment ent;
                    try {
                        ent = (MemorySegment) READDIR.invokeExact(dir);
                    } catch (Throwable t) {
                        break;
                    }
                    if (ent.equals(MemorySegment.NULL)) break;
                    // glibc struct dirent: d_name at offset 19
                    String name = Native.fromC(ent.reinterpret(19 + 256).asSlice(19), 256);
                    if (name.isEmpty() || name.equals(".") || name.equals("..")) continue;
                    if (name.charAt(0) < '0' || name.charAt(0) > '9') continue;
                    Long pidL = Sys.parseInt(name, Integer.MIN_VALUE, Integer.MAX_VALUE);
                    if (pidL == null) continue;
                    int pid = (int) (long) pidL;
                    totalDticks += scanOne(pid, name, dt);
                }
                // energy estimate: package power split by each process's CPU time
                if (!Double.isNaN(cpuW) && totalDticks != 0 && dt > 0) {
                    for (int i = 0; i < list.size(); i++) {
                        long dtk = dticks[i];
                        if (dtk == NO_DTICKS) continue;
                        double share = u2d(dtk) / u2d(totalDticks);
                        list.get(i).watts = (float) (share * cpuW);
                    }
                }
            } finally {
                try { int r = (int) CLOSEDIR.invokeExact(dir); } catch (Throwable t) { /* ignore */ }
            }
        }

        /** One /proc/<pid>; returns the ticks it adds to the total. */
        private long scanOne(int pid, String name, double dt) {
            // the previous reading; its fds move to the new one or stay for
            // closeFds (a process that is gone)
            Prev oldp = prev.get(pid);
            int fd = -1;
            String text = null;
            if (oldp != null && oldp.statFd >= 0) {
                fd = oldp.statFd;
                oldp.statFd = -1;
                text = nat.preadOnce(fd, 1024);
                if (text == null) {
                    closeFd(fd);
                    openFds = Math.max(openFds - 1, 0);
                    fd = -1;
                }
            }
            if (text == null) {
                fd = nat.openat(procFd, name + "/stat");
                if (fd < 0) return 0;
                text = nat.preadOnce(fd, 1024);
                if (text == null || openFds >= fdBudget) {
                    closeFd(fd);
                    fd = -1;
                } else openFds++;
            }
            if (text == null) return 0;
            StatFields st = parseStat(text);
            if (st == null) {
                if (fd >= 0) {
                    closeFd(fd);
                    openFds = Math.max(openFds - 1, 0);
                }
                return 0;
            }
            Proc p = new Proc(pid);
            p.mem = st.rssPages * page;
            p.setName(st.comm);
            boolean same = oldp != null && oldp.start == st.start;
            Prev np = new Prev(st.start, st.ticks);
            np.statFd = fd;
            long dtk = NO_DTICKS;
            long add = 0;
            if (same) {
                dtk = Sys.satSubU(st.ticks, oldp.cpu);
                if (dt > 0) {
                    add = dtk;
                    p.cpu = (float) (u2d(dtk) / 100.0 / dt * 100);
                }
            }
            // storage I/O: readable for our own processes only; a denied
            // process is not retried. A process that used no CPU since the
            // last scan keeps its counters (and its kept fd)
            boolean idle = same && st.ticks == oldp.cpu && !oldp.ioDenied;
            if (idle) {
                np.rd = oldp.rd;
                np.wr = oldp.wr;
                np.ioDenied = oldp.ioDenied;
                np.ioFd = oldp.ioFd;
                oldp.ioFd = -1;
                if (dt > 0 && np.rd != NONE) {
                    p.rd = 0;
                    p.wr = 0;
                }
            } else if (!(same && oldp.ioDenied)) {
                int[] keep = {-1};
                String ioText = readIo(same ? oldp : null, name, keep);
                np.ioFd = keep[0];
                if (ioText != null) {
                    long[] io = parseIo(ioText);
                    if (io != null) {
                        np.rd = io[0];
                        np.wr = io[1];
                        if (same && dt > 0 && oldp.rd != NONE && oldp.wr != NONE) {
                            p.rd = u2d(Sys.satSubU(io[0], oldp.rd)) / dt;
                            p.wr = u2d(Sys.satSubU(io[1], oldp.wr)) / dt;
                        }
                    }
                } else np.ioDenied = true;
            } else np.ioDenied = true;
            next.put(pid, np);
            if (list.size() == dticks.length) dticks = Arrays.copyOf(dticks, dticks.length * 2);
            dticks[list.size()] = dtk;
            list.add(p);
            return add;
        }

        /**
         * /proc/<pid>/io through the fd kept for the same process (`old`),
         * else a fresh open. The fd is kept in keep[0] (within the fd budget)
         * only for a process seen before that used CPU.
         */
        private String readIo(Prev old, String name, int[] keep) {
            if (old != null && old.ioFd >= 0) {
                int fd = old.ioFd;
                old.ioFd = -1;
                String t = nat.preadOnce(fd, 512);
                if (t != null) {
                    keep[0] = fd;
                    return t;
                }
                closeFd(fd);
                openFds = Math.max(openFds - 1, 0);
            }
            int fd = nat.openat(procFd, name + "/io");
            if (fd < 0) return null;
            String t = nat.preadOnce(fd, 512);
            if (t == null) {
                closeFd(fd);
                return null;
            }
            if (old != null && openFds < fdBudget) {
                keep[0] = fd;
                openFds++;
            } else closeFd(fd);
            return t;
        }

        private void scanMac(double dt) {
            int n = pids.load();
            for (int i = 0; i < n; i++) {
                int pid = pids.get(i);
                if (pid <= 0) continue;
                boolean energyOk = true;
                if (ri.read(pid, 6) != 0) {
                    energyOk = false;
                    // macOS before 14 has no v6: v4 lacks ri_energy_nj. Once v6
                    // worked, a failure means no access: skip the second call.
                    if (v6Ok || ri.read(pid, 4) != 0) {
                        unreadable++;
                        continue;
                    }
                }
                if (energyOk) v6Ok = true;
                long cpuNs = Long.divideUnsigned(satAddU(ri.f(0), ri.f(1)) * tbNum, tbDen);
                long f40 = ri.f(40), f31 = ri.f(31);
                long energy = energyOk && f40 != 0 ? f40 : (f31 != 0 ? f31 : NONE);
                Proc p = new Proc(pid);
                p.mem = ri.f(7);
                Prev np = new Prev(ri.f(8), cpuNs);
                np.rd = ri.f(16);
                np.wr = ri.f(17);
                np.energy = energy;
                Prev old = prev.get(pid);
                if (old != null && old.start == np.start && dt > 0) {
                    p.cpu = (float) (u2d(Sys.satSubU(cpuNs, old.cpu)) / 1e9 / dt * 100);
                    p.rd = u2d(Sys.satSubU(np.rd, old.rd == NONE ? 0 : old.rd)) / dt;
                    p.wr = u2d(Sys.satSubU(np.wr, old.wr == NONE ? 0 : old.wr)) / dt;
                    if (energy != NONE && old.energy != NONE) {
                        p.watts = (float) (u2d(Sys.satSubU(energy, old.energy)) / 1e9 / dt);
                    }
                }
                next.put(pid, np);
                list.add(p);
            }
        }

        /**
         * Per-process network bytes from one run of nettop (macOS). Its
         * counters are per open socket, so a closed socket lowers a total:
         * such deltas count as 0.
         */
        private void sampleNet(long nowNs) {
            if (!Sys.IS_MACOS || !netOk) return;
            double dt = netLastNs > 0 ? u2d(nowNs - netLastNs) / 1e9 : 0;
            netLastNs = nowNs;
            String out = runCapture(new String[] {"/usr/bin/nettop", "-P", "-L", "1", "-x", "-n", "-J", "bytes_in,bytes_out"}, 1500);
            if (out == null) return;
            HashMap<Integer, long[]> cur = new HashMap<>();
            netRates.clear();
            Split it = new Split(out, '\n');
            String line;
            while ((line = it.next()) != null) {
                long[] e = parseNettopLine(line);
                if (e == null) continue;
                int pid = (int) e[0];
                cur.put(pid, new long[] {e[1], e[2]});
                if (dt > 0) {
                    long[] p = netPrev.get(pid);
                    if (p != null) netRates.put(pid, new double[] {u2d(Sys.satSubU(e[1], p[0])) / dt, u2d(Sys.satSubU(e[2], p[1])) / dt});
                }
            }
            netPrev = cur;
        }

        /** Keep network sampling on while a client sorts by network. */
        public void wantNet(long nowNs) {
            if (!Sys.IS_MACOS || !netOk) return;
            boolean was = Long.compareUnsigned(nowNs, netUntilNs) < 0;
            netUntilNs = nowNs + 10 * NS_PER_S;
            if (!was) {
                netLastNs = 0;
                sampleNet(nowNs);
            }
        }

        /** Answer: header, then the top `o.n` rows for `o.key`. */
        public void write(Codec.Buf out, Opts o) {
            out.str8("sort=" + keyName(o.key) + "\nkeys=" + keysText() + "\nenergy=" + (energyEst ? "est" : "measured")
                    + "\nprocs=" + (list.size() + unreadable) + "\nunreadable=" + unreadable
                    + "\nwindow=" + ZigFmt.fmt(windowS, 2) + "\ninterval=" + Long.divideUnsigned(periodNs, NS_PER_S) + "\n\n");
            int[] top = topN(list, o.key, Math.min(Math.max(o.n, 0), 500));
            for (int i : top) {
                Proc p = list.get(i);
                String user = "";
                String args = "";
                if (Sys.IS_LINUX) {
                    String t = readAt(p.pid + "/status", 2048, false);
                    if (t != null) {
                        long uid = parseStatusUid(t);
                        if (uid >= 0) user = users.name(uid);
                    }
                    if (o.args) {
                        String c = readAt(p.pid + "/cmdline", 512, true);
                        if (c != null) args = cmdline(c, 512);
                    }
                } else if (Sys.IS_MACOS) {
                    int k = Darwin.procName(p.pid, nameBuf, 64);
                    if (k > 0) {
                        byte[] nb = nameBuf.asSlice(0, Math.min(k, 64)).toArray(JAVA_BYTE);
                        p.setName(Sys.str(nb));
                    }
                    if (Darwin.procPidinfo(p.pid, 13, 0, shortInfo, Darwin.BSD_SHORT_INFO_SIZE) == Darwin.BSD_SHORT_INFO_SIZE) {
                        user = users.name(Integer.toUnsignedLong(shortInfo.get(JAVA_INT, Darwin.BSD_SHORT_UID_OFF)));
                        if (p.name.isEmpty()) p.setName(Native.fromC(shortInfo.asSlice(Darwin.BSD_SHORT_COMM_OFF, 16), 16));
                    }
                    if (o.args) {
                        // the argument area includes the environment: it can be
                        // far over a page, and a short buffer fails the call
                        if (argsBuf == null) {
                            argsBuf = macArena.allocate(256 * 1024);
                            argsJava = new byte[256 * 1024];
                        }
                        mib.set(JAVA_INT, 0, 1);
                        mib.set(JAVA_INT, 4, 49); // CTL_KERN, KERN_PROCARGS2
                        mib.set(JAVA_INT, 8, p.pid);
                        lenp.set(JAVA_LONG, 0, argsBuf.byteSize());
                        if (Darwin.sysctl(mib, 3, argsBuf, lenp, MemorySegment.NULL, 0) == 0) {
                            int len = (int) Math.min(lenp.get(JAVA_LONG, 0), argsBuf.byteSize());
                            MemorySegment.copy(argsBuf, JAVA_BYTE, 0, argsJava, 0, len);
                            args = procArgs2(argsJava, len, 512);
                        }
                    }
                }
                writeRow(out, p, user, args);
            }
        }

        /** A file under /proc (relative to the proc root fd). */
        private String readAt(String rel, int cap, boolean all) {
            if (procFd < 0) return null;
            int fd = nat.openat(procFd, rel);
            if (fd < 0) return null;
            try {
                return all ? nat.preadAll(fd, cap) : nat.preadOnce(fd, cap);
            } finally {
                closeFd(fd);
            }
        }
    }

    /** Run a program (no shell, empty environment) and collect its stdout, waiting at most `ms`. */
    static String runCapture(String[] argv, long ms) {
        ProcessBuilder pb = new ProcessBuilder(argv);
        pb.environment().clear();
        pb.redirectInput(ProcessBuilder.Redirect.from(new java.io.File("/dev/null")));
        pb.redirectError(ProcessBuilder.Redirect.DISCARD);
        Process pr;
        try {
            pr = pb.start();
        } catch (java.io.IOException e) {
            return null;
        }
        java.io.ByteArrayOutputStream out = new java.io.ByteArrayOutputStream();
        long deadline = System.nanoTime() + ms * 1_000_000L;
        byte[] buf = new byte[8192];
        try (java.io.InputStream in = pr.getInputStream()) {
            while (System.nanoTime() < deadline) {
                int av = in.available();
                if (av > 0) {
                    int n = in.read(buf, 0, Math.min(av, buf.length));
                    if (n < 0) break;
                    out.write(buf, 0, n);
                    if (out.size() > 4 << 20) break;
                    continue;
                }
                if (!pr.isAlive()) {
                    // drain what is left after exit
                    int n = in.read(buf);
                    if (n < 0) break;
                    out.write(buf, 0, n);
                    continue;
                }
                Sys.sleepMs(5);
            }
        } catch (java.io.IOException e) {
            // keep what was read
        }
        if (pr.isAlive()) pr.destroyForcibly();
        try {
            pr.waitFor();
        } catch (InterruptedException e) {
            Thread.currentThread().interrupt();
        }
        return Sys.str(out.toByteArray());
    }
}
