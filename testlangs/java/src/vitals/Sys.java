package vitals;

import java.io.*;
import java.lang.foreign.*;
import java.lang.invoke.MethodHandle;
import java.nio.ByteBuffer;
import java.nio.channels.FileChannel;
import java.nio.charset.StandardCharsets;
import java.nio.file.*;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;

/**
 * Port of sys.zig. Text convention for all of vitals-java: a "byte string"
 * is a java.lang.String whose chars are bytes (0..255, ISO-8859-1), so byte
 * offsets, lengths and cuts behave exactly as Zig's []const u8. Text from
 * files, sockets and argv is decoded as Latin-1 (argv re-encoded first); a
 * literal with non-ASCII characters goes through {@link #u}; output is
 * written with {@link #bytes}.
 */
public final class Sys {
    private Sys() {}

    public static final boolean IS_MACOS = Native.MAC;
    public static final boolean IS_LINUX = Native.LINUX;
    public static final boolean IS_WINDOWS = Native.WIN;

    public static final long I64_MIN = Long.MIN_VALUE, I64_MAX = Long.MAX_VALUE;

    // ------------------------------------------------------------ byte strings

    public static byte[] bytes(String s) {
        return s.getBytes(StandardCharsets.ISO_8859_1);
    }

    public static String str(byte[] b) {
        return new String(b, StandardCharsets.ISO_8859_1);
    }

    public static String str(byte[] b, int off, int len) {
        return new String(b, off, len, StandardCharsets.ISO_8859_1);
    }

    /** A Java (UTF-16) literal as a byte string of its UTF-8 bytes. */
    public static String u(String javaText) {
        return str(javaText.getBytes(StandardCharsets.UTF_8));
    }

    /** A byte string holding UTF-8 back to Java text (for display only). */
    public static String utf8(String bstr) {
        return new String(bytes(bstr), StandardCharsets.UTF_8);
    }

    public static String trim(String s, String chars) {
        int a = 0, b = s.length();
        while (a < b && chars.indexOf(s.charAt(a)) >= 0) a++;
        while (b > a && chars.indexOf(s.charAt(b - 1)) >= 0) b--;
        return s.substring(a, b);
    }

    public static String trimWs(String s) {
        return trim(s, " \t\r\n");
    }

    // ------------------------------------------------------------ output

    public static final PrintStream OUT_RAW = new PrintStream(new FileOutputStream(FileDescriptor.out), false);

    /** Write a byte string to fd 1 or 2 (unbuffered). Errors are ignored. */
    public static void writeFd(int fd, String s) {
        try {
            FileOutputStream f = new FileOutputStream(fd == 2 ? FileDescriptor.err : FileDescriptor.out);
            f.write(bytes(s));
            f.flush();
        } catch (IOException e) { /* EPIPE etc. */ }
    }

    public static void eprint(String s) {
        writeFd(2, s);
    }

    /**
     * Buffered stdout writer for CLI output (Zig's sys.Out): a fixed 64 KiB
     * byte buffer that byte strings, numbers and floats are written straight
     * into, written out when full and on flush.
     */
    public static final class Out {
        public static final int CAP = 64 * 1024;
        private final byte[] buf = new byte[CAP];
        private int n = 0;
        private final long[] me = new long[2];
        private final FileOutputStream fos = new FileOutputStream(FileDescriptor.out);

        /** A byte string (chars 0..255) as its bytes. */
        @SuppressWarnings("deprecation") // String.getBytes(int, int, byte[], int): the low byte of each char, as wanted
        public void write(String s) {
            int len = s.length();
            int i = 0;
            while (i < len) {
                if (n == CAP) drain();
                int k = Math.min(len - i, CAP - n);
                s.getBytes(i, i + k, buf, n);
                n += k;
                i += k;
            }
            if (n == CAP) drain();
        }

        public void print(String s) { write(s); }

        public void byte_(int c) {
            if (n == CAP) drain();
            buf[n++] = (byte) c;
        }

        /** Room for k more bytes. */
        private void room(int k) {
            if (CAP - n < k) drain();
        }

        /** Decimal of v (Long.toString). */
        public void num(long v) {
            pad0(v, 0);
        }

        /** Decimal of v left-padded with '0' to w bytes (Sys.pad0). */
        public void pad0(long v, int w) {
            room(Math.max(w, 20));
            int len = 1;
            for (long x = v; x <= -10 || x >= 10; x /= 10) len++;
            if (v < 0) len++;
            for (int i = len; i < w; i++) buf[n++] = '0';
            int end = n + len;
            int p = end;
            long x = v;
            do {
                buf[--p] = (byte) ('0' + Math.abs(x % 10));
                x /= 10;
            } while (x != 0);
            if (v < 0) buf[--p] = '-';
            n = end;
        }

        /** Zig "{d:.prec}" (prec >= 0) or "{d}" (prec < 0) of v (ZigFmt.fmt), formatted in place. */
        public void fmt(double v, int prec) {
            room(ZigFmt.MAX_LEN + Math.max(prec, 0));
            n = ZigFmt.fmtInto(buf, n, v, prec, me);
        }

        private void drain() {
            if (n == 0) return;
            try { fos.write(buf, 0, n); } catch (IOException e) { /* ignore */ }
            n = 0;
        }

        public void flush() {
            drain();
        }
    }

    // ------------------------------------------------------------ files

    /** Whole file as a byte array; throws VErr("NotFound"/"Access"), or VErr("Sys") past max. */
    public static byte[] readFile(String path, long max) {
        byte[] b;
        try {
            // sized from the file length and read straight into the result
            // (reads on to EOF for /proc and sysfs files that report size 0)
            b = Files.readAllBytes(Path.of(path));
        } catch (NoSuchFileException e) {
            throw new VErr("NotFound");
        } catch (AccessDeniedException e) {
            throw new VErr("Access");
        } catch (IOException | InvalidPathException | OutOfMemoryError e) {
            throw new VErr("Sys");
        }
        if (b.length > max) throw new VErr("Sys");
        return b;
    }

    /** Small sysfs-style file, trimmed, or null. */
    public static String readSmall(String path) {
        try {
            byte[] b = readFile(path, 1 << 16);
            return trimWs(str(b));
        } catch (VErr e) {
            return null;
        }
    }

    public static boolean exists(String path) {
        try {
            return Files.exists(Path.of(path), LinkOption.NOFOLLOW_LINKS) || Files.exists(Path.of(path));
        } catch (InvalidPathException e) {
            return false;
        }
    }

    public static long fileSize(String path) {
        try {
            return Files.size(Path.of(path));
        } catch (IOException | InvalidPathException e) {
            return -1;
        }
    }

    /** Modification time in ns, or Long.MIN_VALUE. */
    public static long mtimeNs(String path) {
        try {
            var ft = Files.getLastModifiedTime(Path.of(path));
            var in = ft.toInstant();
            return in.getEpochSecond() * 1_000_000_000L + in.getNano();
        } catch (IOException | InvalidPathException | ArithmeticException e) {
            return Long.MIN_VALUE;
        }
    }

    public static void mkdirp(String path) {
        if (path.length() >= 1024) throw new VErr("NameTooLong");
        if (IS_WINDOWS) {
            try {
                Files.createDirectories(Path.of(path));
                return;
            } catch (AccessDeniedException e) {
                throw new VErr("Access");
            } catch (IOException | InvalidPathException e) {
                throw new VErr("Sys");
            }
        }
        for (int i = 1; i <= path.length(); i++) {
            if (i == path.length() || path.charAt(i) == '/') {
                File f = new File(path.substring(0, i));
                if (f.isDirectory()) continue;
                if (!f.mkdir()) {
                    if (f.exists()) continue;
                    throw new VErr(f.getParentFile() != null && !f.getParentFile().canWrite() ? "Access" : "Sys");
                }
                f.setReadable(false, false);
                f.setWritable(false, false);
                f.setExecutable(false, false);
                f.setReadable(true, true);
                f.setWritable(true, true);
                f.setExecutable(true, true);
            }
        }
    }

    public static void fsyncDir(String dir) {
        if (IS_WINDOWS) return;
        int fd = Native.open(dir, Native.O_RDONLY | Native.O_DIRECTORY, 0);
        if (fd < 0) return;
        Native.fsync(fd);
        Native.close(fd);
    }

    public static void fsyncPath(String path) {
        if (IS_WINDOWS) {
            try (FileChannel ch = FileChannel.open(Path.of(path), StandardOpenOption.WRITE)) {
                ch.force(true);
                return;
            } catch (NoSuchFileException e) {
                throw new VErr("NotFound");
            } catch (AccessDeniedException e) {
                throw new VErr("Access");
            } catch (IOException | InvalidPathException e) {
                throw new VErr("Sys");
            }
        }
        int fd = Native.open(path, Native.O_RDONLY, 0);
        if (fd < 0) throw new VErr(exists(path) ? "Access" : "NotFound");
        try {
            if (Native.fsync(fd) != 0) throw new VErr("Sys");
        } finally {
            Native.close(fd);
        }
    }

    /** Write data to a file (create/truncate, mode 0600), no sync. */
    public static void writeFile(String path, byte[] data, int off, int len) {
        try (FileChannel ch = FileChannel.open(Path.of(path), StandardOpenOption.WRITE,
                StandardOpenOption.CREATE, StandardOpenOption.TRUNCATE_EXISTING)) {
            ByteBuffer bb = ByteBuffer.wrap(data, off, len);
            while (bb.hasRemaining()) ch.write(bb);
        } catch (AccessDeniedException e) {
            throw new VErr("Access");
        } catch (NoSuchFileException e) {
            throw new VErr("NotFound");
        } catch (IOException | InvalidPathException e) {
            throw new VErr("Sys");
        }
        Native.chmod(path, 0600);
    }

    /** Write dir/name atomically: temp file, full sync, rename, sync dir. */
    public static void writeAtomic(String dir, String name, byte[] data, int len) {
        String tmp = dir + "/.tmp-" + name;
        String fin = dir + "/" + name;
        if (tmp.length() >= 1023) throw new VErr("NameTooLong");
        try {
            writeFile(tmp, data, 0, len);
            fsyncPath(tmp);
            rename(tmp, fin);
        } catch (VErr e) {
            unlink(tmp);
            throw e;
        }
        fsyncDir(dir);
    }

    public static void rename(String from, String to) {
        try {
            Files.move(Path.of(from), Path.of(to), StandardCopyOption.REPLACE_EXISTING, StandardCopyOption.ATOMIC_MOVE);
        } catch (NoSuchFileException e) {
            throw new VErr("NotFound");
        } catch (IOException e) {
            if (IS_WINDOWS) {
                try {
                    Files.move(Path.of(from), Path.of(to), StandardCopyOption.REPLACE_EXISTING);
                    return;
                } catch (IOException e2) {
                    throw new VErr("Sys");
                }
            }
            throw new VErr("Sys");
        } catch (InvalidPathException e) {
            throw new VErr("Sys");
        }
    }

    public static boolean tryRename(String from, String to) {
        try {
            rename(from, to);
            return true;
        } catch (VErr e) {
            return false;
        }
    }

    public static void unlink(String path) {
        try {
            Files.deleteIfExists(Path.of(path));
        } catch (IOException | InvalidPathException e) { /* ignore */ }
    }

    /** Directory entry names (no . and ..), or null when it cannot be opened. */
    public static List<String> listDir(String path) {
        try (DirectoryStream<Path> ds = Files.newDirectoryStream(Path.of(path))) {
            List<String> out = new ArrayList<>();
            for (Path p : ds) out.add(fromJavaName(p.getFileName().toString()));
            return out;
        } catch (IOException | InvalidPathException e) {
            return null;
        }
    }

    /** A Java file name (decoded by sun.jnu.encoding) back to a byte string. */
    public static String fromJavaName(String s) {
        boolean ascii = true;
        for (int i = 0; i < s.length(); i++) if (s.charAt(i) >= 0x80) { ascii = false; break; }
        return ascii ? s : u(s);
    }

    // ------------------------------------------------------------ time

    public static long nowNs() {
        java.time.Instant i = java.time.Instant.now();
        return i.getEpochSecond() * 1_000_000_000L + i.getNano();
    }

    public static long now() {
        return Math.floorDiv(System.currentTimeMillis(), 1000L);
    }

    /** Monotonic ns (non-negative, as an unsigned u64 in Zig). */
    public static long monoNs() {
        return Native.monotonicNs();
    }

    public static void sleepMs(long ms) {
        try {
            Thread.sleep(ms);
        } catch (InterruptedException e) {
            Thread.currentThread().interrupt();
        }
    }

    public static String getenv(String name) {
        String v = System.getenv(name);
        return v == null ? null : fromJavaName(v);
    }

    public static String hostname() {
        String h = Native.gethostname();
        if (h == null) return "localhost";
        int dot = h.indexOf('.');
        return dot >= 0 ? h.substring(0, dot) : h;
    }

    // ------------------------------------------------------------ getifaddrs

    private static final MethodHandle GETIFADDRS = Native.fn("getifaddrs",
            FunctionDescriptor.of(Native.C_INT, Native.C_PTR));
    private static final MethodHandle FREEIFADDRS = Native.fn("freeifaddrs",
            FunctionDescriptor.ofVoid(Native.C_PTR));

    /** (interface name, dotted IPv4) pairs from getifaddrs, in order. */
    public static List<String[]> ipv4Addrs() {
        if (IS_WINDOWS) return Win32.ipv4Addrs();
        List<String[]> out = new ArrayList<>();
        try (Arena a = Arena.ofConfined()) {
            MemorySegment head = a.allocate(Native.C_PTR);
            if ((int) GETIFADDRS.invokeExact(head) != 0) return out;
            MemorySegment first = head.get(Native.C_PTR, 0);
            MemorySegment it = first;
            while (!it.equals(MemorySegment.NULL)) {
                MemorySegment ifa = it.reinterpret(56);
                MemorySegment name = ifa.get(Native.C_PTR, 8);
                MemorySegment addr = ifa.get(Native.C_PTR, 24);
                if (!addr.equals(MemorySegment.NULL)) {
                    MemorySegment ad = addr.reinterpret(16);
                    int fam = IS_MACOS ? (ad.get(ValueLayout.JAVA_BYTE, 1) & 0xff) : (ad.get(ValueLayout.JAVA_BYTE, 0) & 0xff);
                    if (fam == 2) {
                        String ip = (ad.get(ValueLayout.JAVA_BYTE, 4) & 0xff) + "." + (ad.get(ValueLayout.JAVA_BYTE, 5) & 0xff)
                                + "." + (ad.get(ValueLayout.JAVA_BYTE, 6) & 0xff) + "." + (ad.get(ValueLayout.JAVA_BYTE, 7) & 0xff);
                        out.add(new String[] {Native.fromC(name, 256), ip});
                    }
                }
                it = ifa.get(Native.C_PTR, 0);
            }
            FREEIFADDRS.invokeExact(first);
        } catch (Throwable t) {
            return out;
        }
        return out;
    }

    /** First IPv4 address of interface `name`, or null. */
    public static String ipv4Of(String name) {
        for (String[] p : ipv4Addrs()) if (p[0].equals(name)) return p[1];
        return null;
    }

    /** True when addr ("host:port" or "host") names this machine. */
    public static boolean isLocalAddr(String addr) {
        int i = addr.lastIndexOf(':');
        String host = i >= 0 ? addr.substring(0, i) : addr;
        if (host.equals("localhost") || host.startsWith("127.")) return true;
        for (String[] p : ipv4Addrs()) if (p[1].equals(host)) return true;
        return false;
    }

    // ------------------------------------------------------------ numbers

    /** Float to i64 that cannot panic: NaN is 0, out of range saturates. */
    public static long satI64(double v) {
        if (Double.isNaN(v)) return 0;
        if (v >= 0x1p63) return Long.MAX_VALUE;
        if (v <= -0x1p63) return Long.MIN_VALUE;
        return (long) v;
    }

    /** Float to usize clamped to [0, max] (NaN is 0). */
    public static long clampUsize(double v, long max) {
        if (Double.isNaN(v) || v <= 0) return 0;
        double m = (double) max;
        if (v >= m) return max;
        return (long) v;
    }

    public static final long SANE_TIME = 1L << 62;

    public static boolean saneTime(long t) {
        return t > -SANE_TIME && t < SANE_TIME;
    }

    /** Saturating i64 add/sub/mul (Zig +| -| *|). */
    public static long satAdd(long a, long b) {
        long r = a + b;
        if (((a ^ r) & (b ^ r)) < 0) return a < 0 ? Long.MIN_VALUE : Long.MAX_VALUE;
        return r;
    }

    public static long satSub(long a, long b) {
        long r = a - b;
        if (((a ^ b) & (a ^ r)) < 0) return a < 0 ? Long.MIN_VALUE : Long.MAX_VALUE;
        return r;
    }

    public static long satMul(long a, long b) {
        long hi = Math.multiplyHigh(a, b);
        long lo = a * b;
        if ((hi == 0 && lo >= 0) || (hi == -1 && lo < 0)) return lo;
        return ((a ^ b) < 0) ? Long.MIN_VALUE : Long.MAX_VALUE;
    }

    /** Unsigned saturating subtract (Zig -| on u64). */
    public static long satSubU(long a, long b) {
        return Long.compareUnsigned(a, b) <= 0 ? 0 : a - b;
    }

    public static long clamp(long v, long lo, long hi) {
        return v < lo ? lo : (v > hi ? hi : v);
    }

    public static double clampF(double v, double lo, double hi) {
        // std.math.clamp: NaN passes through max/min as Zig's @max/@min
        return Math.max(lo, Math.min(hi, v));
    }

    /** Zig's @round: half away from zero. */
    public static double round(double v) {
        if (Double.isNaN(v) || Double.isInfinite(v)) return v;
        double r = Math.floor(Math.abs(v) + 0.5);
        // Math.abs(v)+0.5 can round up for the largest doubles below .5
        if (r - Math.abs(v) > 0.5) r -= 1;
        return Math.copySign(r, v);
    }

    public static float roundF(float v) {
        if (Float.isNaN(v) || Float.isInfinite(v)) return v;
        float a = Math.abs(v);
        float r = (float) Math.floor(a + 0.5f);
        if (r - a > 0.5f) r -= 1;
        return Math.copySign(r, v);
    }

    /** std.fmt.parseInt(T, s, 10) for a T in [min, max]; null on error. */
    public static Long parseInt(String s, long min, long max) {
        if (s.isEmpty()) return null;
        int i = 0;
        boolean neg = false;
        if (s.charAt(0) == '+' || s.charAt(0) == '-') {
            neg = s.charAt(0) == '-';
            i = 1;
        }
        if (i == s.length()) return null;
        if (s.charAt(i) == '_' || s.charAt(s.length() - 1) == '_') return null;
        StringBuilder d = new StringBuilder();
        for (; i < s.length(); i++) {
            char c = s.charAt(i);
            if (c == '_') continue;
            if (c < '0' || c > '9') return null;
            d.append(c);
        }
        java.math.BigInteger v = new java.math.BigInteger(d.toString());
        if (neg) v = v.negate();
        if (v.compareTo(java.math.BigInteger.valueOf(min)) < 0 || v.compareTo(java.math.BigInteger.valueOf(max)) > 0) return null;
        return v.longValue();
    }

    /** std.fmt.parseInt for u64 (unsigned, full range); null on error. */
    public static Long parseU64(String s) {
        if (s.isEmpty()) return null;
        int i = 0;
        if (s.equals("-0")) return 0L;
        if (s.charAt(0) == '+') i = 1;
        if (i == s.length()) return null;
        if (s.charAt(i) == '_' || s.charAt(s.length() - 1) == '_') return null;
        long v = 0;
        for (; i < s.length(); i++) {
            char c = s.charAt(i);
            if (c == '_') continue;
            if (c < '0' || c > '9') return null;
            long hi = Math.unsignedMultiplyHigh(v, 10);
            long nv = v * 10;
            if (hi != 0) return null;
            long r = nv + (c - '0');
            if (Long.compareUnsigned(r, nv) < 0) return null;
            v = r;
        }
        return v;
    }

    public static Long parseI64(String s) {
        return parseInt(s, Long.MIN_VALUE, Long.MAX_VALUE);
    }

    /** std.fmt.parseFloat(f64): decimal or hex floats, inf/nan words; null on error. */
    public static Double parseFloat(String s) {
        return ZigFmt.parseFloat(s);
    }

    /** Longest prefix of at most max bytes that does not cut a UTF-8 sequence. */
    public static String utf8Prefix(String s, int max) {
        if (s.length() <= max) return s;
        int n = max;
        while (n > 0 && (s.charAt(n) & 0xC0) == 0x80) n--;
        return s.substring(0, n);
    }

    public static final String ELLIPSIS = u("…");

    /** sys.fmtCut: `s` as it would fit a buffer of `cap` bytes. */
    public static String fmtCut(int cap, String s) {
        if (s.length() <= cap) return s;
        String w = s.substring(0, cap);
        if (cap < 3) return utf8Prefix(w, Math.max(cap - 1, 0));
        int keep = utf8Prefix(w, cap - 3).length();
        return w.substring(0, keep) + ELLIPSIS;
    }

    public static String repeat(String s, int n) {
        return n <= 0 ? "" : s.repeat(n);
    }

    /** Parse 30s, 15m, 12h, 7d, 2w, 3mo, 1y into seconds; null when bad. */
    public static Long parseDuration(String s) {
        if (s.isEmpty()) return null;
        int i = 0;
        while (i < s.length() && s.charAt(i) >= '0' && s.charAt(i) <= '9') i++;
        if (i == 0) return null;
        Long n = parseI64(s.substring(0, i));
        if (n == null) return null;
        String unit = s.substring(i);
        long mult;
        switch (unit) {
            case "", "s" -> mult = 1;
            case "m", "min" -> mult = 60;
            case "h" -> mult = 3600;
            case "d" -> mult = 86400;
            case "w" -> mult = 7 * 86400;
            case "mo" -> mult = 30 * 86400;
            case "y" -> mult = 365 * 86400;
            default -> { return null; }
        }
        try {
            return Math.multiplyExact(n, mult);
        } catch (ArithmeticException e) {
            return null;
        }
    }

    // ------------------------------------------------------------ local time

    /** struct tm fields. */
    public static final class Tm {
        public int sec, min, hour, mday, mon, year, wday, yday, isdst;
        public long gmtoff;
    }

    private static final MethodHandle LOCALTIME_R = Native.fn("localtime_r",
            FunctionDescriptor.of(Native.C_PTR, Native.C_PTR, Native.C_PTR));
    private static final MethodHandle MKTIME = Native.fn("mktime",
            FunctionDescriptor.of(Native.C_LONG, Native.C_PTR));
    private static final MethodHandle TZSET = Native.fn("tzset", FunctionDescriptor.ofVoid());

    static {
        try { TZSET.invokeExact(); } catch (Throwable t) { /* ignore */ }
    }

    public static Tm localTm(long t) {
        long tt = clamp(t, -62_167_219_200L + 86400, 253_402_300_799L - 86400);
        Tm tm = new Tm();
        if (IS_WINDOWS) {
            java.time.ZoneId zid = java.time.ZoneId.systemDefault();
            java.time.ZonedDateTime zdt = java.time.Instant.ofEpochSecond(tt).atZone(zid);
            tm.sec = zdt.getSecond();
            tm.min = zdt.getMinute();
            tm.hour = zdt.getHour();
            tm.mday = zdt.getDayOfMonth();
            tm.mon = zdt.getMonthValue() - 1;
            tm.year = zdt.getYear() - 1900;
            tm.wday = zdt.getDayOfWeek().getValue() % 7;
            tm.yday = zdt.getDayOfYear() - 1;
            tm.isdst = zid.getRules().isDaylightSavings(zdt.toInstant()) ? 1 : 0;
            tm.gmtoff = zdt.getOffset().getTotalSeconds();
            return tm;
        }
        try (Arena a = Arena.ofConfined()) {
            MemorySegment ts = a.allocate(8);
            ts.set(ValueLayout.JAVA_LONG, 0, tt);
            MemorySegment m = a.allocate(64);
            MemorySegment r = (MemorySegment) LOCALTIME_R.invokeExact(ts, m);
            tm.sec = m.get(ValueLayout.JAVA_INT, 0);
            tm.min = m.get(ValueLayout.JAVA_INT, 4);
            tm.hour = m.get(ValueLayout.JAVA_INT, 8);
            tm.mday = m.get(ValueLayout.JAVA_INT, 12);
            tm.mon = m.get(ValueLayout.JAVA_INT, 16);
            tm.year = m.get(ValueLayout.JAVA_INT, 20);
            tm.wday = m.get(ValueLayout.JAVA_INT, 24);
            tm.yday = m.get(ValueLayout.JAVA_INT, 28);
            tm.isdst = m.get(ValueLayout.JAVA_INT, 32);
            tm.gmtoff = m.get(ValueLayout.JAVA_LONG, 40);
        } catch (Throwable e) {
            throw new RuntimeException(e);
        }
        return tm;
    }

    static long mktime(int year, int mon, int mday, int hour, int min, int sec) {
        if (IS_WINDOWS) {
            java.time.LocalDateTime ldt = java.time.LocalDateTime.of(year + 1900, 1, 1, 0, 0, 0)
                    .plusMonths(mon).plusDays(mday - 1L).plusHours(hour).plusMinutes(min).plusSeconds(sec);
            return ldt.atZone(java.time.ZoneId.systemDefault()).toEpochSecond();
        }
        try (Arena a = Arena.ofConfined()) {
            MemorySegment m = a.allocate(64);
            m.set(ValueLayout.JAVA_INT, 0, sec);
            m.set(ValueLayout.JAVA_INT, 4, min);
            m.set(ValueLayout.JAVA_INT, 8, hour);
            m.set(ValueLayout.JAVA_INT, 12, mday);
            m.set(ValueLayout.JAVA_INT, 16, mon);
            m.set(ValueLayout.JAVA_INT, 20, year);
            m.set(ValueLayout.JAVA_INT, 32, -1);
            return (long) MKTIME.invokeExact(m);
        } catch (Throwable e) {
            throw new RuntimeException(e);
        }
    }

    public static String pad0(long v, int w) {
        String s = Long.toString(v);
        return s.length() >= w ? s : "0".repeat(w - s.length()) + s;
    }

    /** "2026-12-06 14:05" in local time. */
    public static String fmtLocal(long t) {
        Tm tm = localTm(t);
        return pad0(tm.year + 1900, 4) + "-" + pad0(tm.mon + 1, 2) + "-" + pad0(tm.mday, 2) + " " + pad0(tm.hour, 2) + ":" + pad0(tm.min, 2);
    }

    private static boolean anyOf(String s, String chars) {
        for (int i = 0; i < s.length(); i++) if (chars.indexOf(s.charAt(i)) >= 0) return true;
        return false;
    }

    /** Absolute time: epoch seconds, a duration ago, "YYYY-MM-DD[THH:MM[:SS]]" local; null when bad. */
    public static Long parseTime(String s, long nowS) {
        Long d = parseDuration(s);
        if (d != null) {
            if (!anyOf(s, "smhdwy") && d > 1_000_000_000L) return d;
            return nowS - d; // Zig: overflow would panic; durations are bounded by the parse
        }
        if (s.length() < 10 || s.charAt(4) != '-' || s.charAt(7) != '-') return null;
        Long y = parseInt(s.substring(0, 4), Integer.MIN_VALUE, Integer.MAX_VALUE);
        Long mo = parseInt(s.substring(5, 7), Integer.MIN_VALUE, Integer.MAX_VALUE);
        Long dd = parseInt(s.substring(8, 10), Integer.MIN_VALUE, Integer.MAX_VALUE);
        if (y == null || mo == null || dd == null) return null;
        int hour = 0, min = 0, sec = 0;
        if (s.length() >= 16 && (s.charAt(10) == 'T' || s.charAt(10) == ' ')) {
            Long h = parseInt(s.substring(11, 13), Integer.MIN_VALUE, Integer.MAX_VALUE);
            Long mi = parseInt(s.substring(14, 16), Integer.MIN_VALUE, Integer.MAX_VALUE);
            if (h == null || mi == null) return null;
            hour = (int) (long) h;
            min = (int) (long) mi;
            if (s.length() >= 19) {
                Long se = parseInt(s.substring(17, 19), Integer.MIN_VALUE, Integer.MAX_VALUE);
                sec = se == null ? 0 : (int) (long) se;
            }
        }
        return mktime((int) (y - 1900), (int) (mo - 1), (int) (long) dd, hour, min, sec);
    }

    public static String humanBytes(double n) {
        String[] units = {"B", "KiB", "MiB", "GiB", "TiB"};
        double v = n;
        int i = 0;
        while (Math.abs(v) >= 1024 && i + 1 < units.length) {
            v /= 1024;
            i++;
        }
        if (i == 0) return ZigFmt.fmt(v, 0) + " B";
        return ZigFmt.fmt(v, 1) + " " + units[i];
    }

    // ------------------------------------------------------------ misc

    public static boolean contains(String[] arr, String s) {
        for (String x : arr) if (x.equals(s)) return true;
        return false;
    }

    public static byte[] concat(byte[] a, byte[] b) {
        byte[] r = Arrays.copyOf(a, a.length + b.length);
        System.arraycopy(b, 0, r, a.length, b.length);
        return r;
    }
}
