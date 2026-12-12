package vitals;

import java.lang.foreign.*;
import java.lang.invoke.MethodHandle;

/**
 * Terminal output (term.zig): a cell grid with front/back buffers; each frame
 * writes only changed cells (cursor moves + SGR + UTF-8) in one write().
 *
 * Styles are packed into a long exactly as Zig's packed struct(u64): fg ink
 * in bits 0..25 (value 0..23, kind 24..25), bg ink in bits 26..51, bold bit
 * 52, dim bit 53. An ink is the 26-bit value: kind 0 default, 1 ansi, 2 x256,
 * 3 rgb.
 */
public final class Term {
    private Term() {}

    // ---------------------------------------------------------------- inks and styles

    public static final int DEFAULT = 0, RED = 1, GREEN = 2, YELLOW = 3, BLUE = 4, MAGENTA = 5, CYAN = 6, WHITE = 7;
    public static final int K_DEFAULT = 0, K_ANSI = 1, K_X256 = 2, K_RGB = 3;

    /** Ink helpers (an ink is an int: v | kind << 24). */
    public static int inkAnsi(int col) { return col == DEFAULT ? 0 : (K_ANSI << 24) | col; }
    public static int inkIdx(int i) { return (K_X256 << 24) | (i & 0xff); }
    public static int rgb(int r, int g, int b) { return (K_RGB << 24) | ((r & 0xff) << 16) | ((g & 0xff) << 8) | (b & 0xff); }
    public static int kind(int ink) { return (ink >>> 24) & 3; }
    public static int r8(int ink) { return (ink >>> 16) & 0xff; }
    public static int g8(int ink) { return (ink >>> 8) & 0xff; }
    public static int b8(int ink) { return ink & 0xff; }

    public static final long PLAIN = 0;
    public static final long BOLD = 1L << 52;
    public static final long DIM = 1L << 53;

    public static long style(int fg, int bg, boolean bold, boolean dim) {
        return (fg & 0x3ffffffL) | ((bg & 0x3ffffffL) << 26) | (bold ? BOLD : 0) | (dim ? DIM : 0);
    }
    public static long fgc(int col) { return inkAnsi(col) & 0x3ffffffL; }
    public static long ink(int k) { return k & 0x3ffffffL; }
    public static long bgInk(int k) { return (k & 0x3ffffffL) << 26; }
    public static int fgOf(long st) { return (int) (st & 0x3ffffff); }
    public static int bgOf(long st) { return (int) ((st >>> 26) & 0x3ffffff); }
    public static boolean isBold(long st) { return (st & BOLD) != 0; }
    public static boolean isDim(long st) { return (st & DIM) != 0; }
    public static long withFg(long st, int k) { return (st & ~0x3ffffffL) | (k & 0x3ffffffL); }
    public static long withBg(long st, int k) { return (st & ~(0x3ffffffL << 26)) | ((k & 0x3ffffffL) << 26); }

    public static final int TRUECOLOR = 0, X256 = 1;
    public static int colorMode = X256;

    public static int detectColorMode() {
        String ct = Sys.getenv("COLORTERM");
        if (ct == null) return X256;
        if (ct.equals("truecolor") || ct.equals("24bit")) return TRUECOLOR;
        return X256;
    }

    private static int q(int x) {
        if (x < 48) return 0;
        if (x < 115) return 1;
        return (x - 35) / 40;
    }

    private static int lvl(int i) { return i == 0 ? 0 : 55 + i * 40; }

    /** Nearest xterm-256 index for an RGB colour (6x6x6 cube or the grey ramp). */
    public static int to256(int r, int g, int b) {
        int qr = q(r), qg = q(g), qb = q(b);
        int cube = 16 + 36 * qr + 6 * qg + qb;
        int avg = Math.floorDiv(r + g + b, 3);
        int gi = avg > 238 ? 23 : Math.max(0, Math.floorDiv(avg - 3, 10));
        int gv = 8 + gi * 10;
        int dc = d(r, g, b, lvl(qr), lvl(qg), lvl(qb));
        int dg = d(r, g, b, gv, gv, gv);
        return dg < dc ? 232 + gi : cube;
    }

    private static int d(int ar, int ag, int ab, int br, int bg, int bb) {
        return (ar - br) * (ar - br) + (ag - bg) * (ag - bg) + (ab - bb) * (ab - bb);
    }

    // ---------------------------------------------------------------- byte output helpers

    /** A growable byte buffer for frames (reused across frames). */
    public static final class Bytes {
        public byte[] a = new byte[4096];
        public int n = 0;

        void ensure(int k) {
            if (n + k > a.length) a = java.util.Arrays.copyOf(a, Math.max(a.length * 2, n + k));
        }

        public void add(String s) {
            ensure(s.length());
            for (int i = 0; i < s.length(); i++) a[n++] = (byte) s.charAt(i);
        }

        public void addByte(int b) {
            ensure(1);
            a[n++] = (byte) b;
        }

        public void addInt(long v) {
            if (v < 0) {
                addByte('-');
                v = -v;
            }
            if (v >= 10) addInt(v / 10);
            addByte((int) ('0' + v % 10));
        }

        /** UTF-8 of codepoint cp; '?' when not encodable (surrogates). Returns bytes. */
        public int utf8(int cp) {
            ensure(4);
            if (cp < 0x80) {
                a[n++] = (byte) cp;
                return 1;
            }
            if (cp < 0x800) {
                a[n++] = (byte) (0xC0 | (cp >> 6));
                a[n++] = (byte) (0x80 | (cp & 0x3f));
                return 2;
            }
            if (cp < 0x10000) {
                if (cp >= 0xD800 && cp <= 0xDFFF) {
                    a[n++] = '?';
                    return -1;
                }
                a[n++] = (byte) (0xE0 | (cp >> 12));
                a[n++] = (byte) (0x80 | ((cp >> 6) & 0x3f));
                a[n++] = (byte) (0x80 | (cp & 0x3f));
                return 3;
            }
            if (cp > 0x10FFFF) {
                a[n++] = '?';
                return -1;
            }
            a[n++] = (byte) (0xF0 | (cp >> 18));
            a[n++] = (byte) (0x80 | ((cp >> 12) & 0x3f));
            a[n++] = (byte) (0x80 | ((cp >> 6) & 0x3f));
            a[n++] = (byte) (0x80 | (cp & 0x3f));
            return 4;
        }

        public String str() { return Sys.str(a, 0, n); }
    }

    /** Codepoint as a byte string (UTF-8). */
    public static String cpStr(int cp) {
        Bytes b = new Bytes();
        b.utf8(cp);
        return b.str();
    }

    private static final String[] FGS = {"", ";31", ";32", ";33", ";34", ";35", ";36", ";37"};
    private static final String[] BGS = {"", ";41", ";42", ";43", ";44", ";45", ";46", ";47"};

    static void inkSgr(Bytes t, int ink, boolean bg) {
        switch (kind(ink)) {
            case K_ANSI -> t.add((bg ? BGS : FGS)[ink & 7]);
            case K_X256 -> {
                t.add(bg ? ";48;5;" : ";38;5;");
                t.addInt(ink & 0xff);
            }
            case K_RGB -> {
                if (colorMode == TRUECOLOR) {
                    t.add(bg ? ";48;2;" : ";38;2;");
                    t.addInt(r8(ink));
                    t.addByte(';');
                    t.addInt(g8(ink));
                    t.addByte(';');
                    t.addInt(b8(ink));
                } else {
                    t.add(bg ? ";48;5;" : ";38;5;");
                    t.addInt(to256(r8(ink), g8(ink), b8(ink)));
                }
            }
            default -> {}
        }
    }

    public static final int MAX_SGR = 48;

    public static void sgr(Bytes t, long st) {
        t.add("\u001b[0");
        if (isBold(st)) t.add(";1");
        if (isDim(st)) t.add(";2");
        inkSgr(t, fgOf(st), false);
        inkSgr(t, bgOf(st), true);
        t.addByte('m');
    }

    public static String sgrStr(long st) {
        Bytes b = new Bytes();
        sgr(b, st);
        return b.str();
    }

    // ---------------------------------------------------------------- native write

    private static final MethodHandle WRITE = Native.fn("write",
            FunctionDescriptor.of(ValueLayout.JAVA_LONG, ValueLayout.JAVA_INT, ValueLayout.ADDRESS, ValueLayout.JAVA_LONG));
    private static MemorySegment wseg = MemorySegment.NULL;
    private static final Object WLOCK = new Object();

    /** write(2) all of a[0..n] to fd (loops on short writes; errors end it). */
    public static void writeAll(int fd, byte[] a, int n) {
        if (n <= 0) return;
        if (Native.WIN) {
            Win32.writeStd(fd, a, n);
            return;
        }
        synchronized (WLOCK) {
            if (wseg.byteSize() < n) wseg = Arena.global().allocate(Math.max(n, 65536));
            MemorySegment.copy(a, 0, wseg, ValueLayout.JAVA_BYTE, 0, n);
            long off = 0;
            while (off < n) {
                long r;
                try {
                    r = (long) WRITE.invokeExact(fd, wseg.asSlice(off), n - off);
                } catch (Throwable e) {
                    return;
                }
                if (r <= 0) return;
                off += r;
            }
        }
    }

    public static void writeAll(int fd, String s) {
        byte[] b = Sys.bytes(s);
        writeAll(fd, b, b.length);
    }

    // ---------------------------------------------------------------- screen

    public static final class Screen {
        public int w = 0, h = 0;
        public int[] ch = new int[0];
        public long[] st = new long[0];
        int[] fch = new int[0];
        long[] fst = new long[0];
        final Bytes out = new Bytes();
        public boolean full = true;
        /** Writes that fell outside the screen (clipped); layout tests expect 0. */
        public long clipped = 0;

        public void resize(int nw, int nh) {
            if (nw == w && nh == h) return;
            ch = new int[nw * nh];
            st = new long[nw * nh];
            fch = new int[nw * nh];
            fst = new long[nw * nh];
            w = nw;
            h = nh;
            full = true;
        }

        /** A grid drawn into but never flushed (no front buffer). */
        public void resizeGrid(int nw, int nh) {
            if (nw == w && nh == h) return;
            ch = new int[nw * nh];
            st = new long[nw * nh];
            w = nw;
            h = nh;
        }

        public void clear() {
            java.util.Arrays.fill(ch, ' ');
            java.util.Arrays.fill(st, 0L);
        }

        public void put(long x, long y, int c, long s) {
            if (x < 0 || y < 0 || x >= w || y >= h) {
                clipped++;
                return;
            }
            int i = (int) y * w + (int) x;
            ch[i] = c;
            st[i] = s;
        }

        /** Write text at (x, y), clipped at maxw cells; returns cells used. */
        public int text(long x, long y, String str, long s, long maxw) {
            int n = 0;
            int i = 0;
            int len = str.length();
            while (i < len) {
                if (n >= maxw) break;
                int cp = 0xFFFD;
                int l = 1;
                int b0 = str.charAt(i) & 0xff;
                int sl = seqLen(b0);
                if (sl > 0 && i + sl <= len) {
                    int d = decode(str, i, sl);
                    if (d >= 0) {
                        cp = d;
                        l = sl;
                    }
                }
                put(x + n, y, cp, s);
                n++;
                i += l;
            }
            return n;
        }

        public void repeat(long x, long y, int c, long n, long s) {
            for (long i = 0; i < n; i++) put(x + i, y, c, s);
        }

        /** Emit changed cells and swap. Returns bytes written. */
        public int flush(int fd) {
            Bytes o = out;
            o.n = 0;
            if (full) o.add("\u001b[0m\u001b[2J");
            boolean haveSt = false;
            long cur = 0;
            int cx = -1, cy = -1;
            for (int y = 0; y < h; y++) {
                for (int x = 0; x < w; x++) {
                    int i = y * w + x;
                    if (!full && ch[i] == fch[i] && st[i] == fst[i]) continue;
                    if (cy != y || cx != x) {
                        o.add("\u001b[");
                        o.addInt(y + 1);
                        o.addByte(';');
                        o.addInt(x + 1);
                        o.addByte('H');
                    }
                    if (!haveSt || cur != st[i]) {
                        sgr(o, st[i]);
                        cur = st[i];
                        haveSt = true;
                    }
                    o.utf8(ch[i]);
                    cx = x + 1;
                    cy = y;
                }
            }
            int p = o.n;
            if (p > 0) {
                o.add("\u001b[0m");
                p = o.n;
                writeAll(fd, o.a, p);
            }
            System.arraycopy(ch, 0, fch, 0, ch.length);
            System.arraycopy(st, 0, fst, 0, st.length);
            full = false;
            return p;
        }
    }

    /** std.unicode.utf8ByteSequenceLength: 0 when invalid. */
    public static int seqLen(int b) {
        if (b < 0x80) return 1;
        if ((b & 0xE0) == 0xC0) return 2;
        if ((b & 0xF0) == 0xE0) return 3;
        if ((b & 0xF8) == 0xF0) return 4;
        return 0;
    }

    /** std.unicode.utf8Decode of s[i..i+l]: -1 on error (overlong, surrogate, > 0x10FFFF, bad continuation). */
    public static int decode(String s, int i, int l) {
        int b0 = s.charAt(i) & 0xff;
        switch (l) {
            case 1:
                return b0;
            case 2: {
                int b1 = s.charAt(i + 1) & 0xff;
                if ((b1 & 0xC0) != 0x80) return -1;
                int v = ((b0 & 0x1F) << 6) | (b1 & 0x3F);
                if (v < 0x80) return -1;
                return v;
            }
            case 3: {
                int b1 = s.charAt(i + 1) & 0xff, b2 = s.charAt(i + 2) & 0xff;
                if ((b1 & 0xC0) != 0x80 || (b2 & 0xC0) != 0x80) return -1;
                int v = ((b0 & 0x0F) << 12) | ((b1 & 0x3F) << 6) | (b2 & 0x3F);
                if (v < 0x800) return -1;
                if (v >= 0xD800 && v <= 0xDFFF) return -1;
                return v;
            }
            case 4: {
                int b1 = s.charAt(i + 1) & 0xff, b2 = s.charAt(i + 2) & 0xff, b3 = s.charAt(i + 3) & 0xff;
                if ((b1 & 0xC0) != 0x80 || (b2 & 0xC0) != 0x80 || (b3 & 0xC0) != 0x80) return -1;
                int v = ((b0 & 0x07) << 18) | ((b1 & 0x3F) << 12) | ((b2 & 0x3F) << 6) | (b3 & 0x3F);
                if (v < 0x10000 || v > 0x10FFFF) return -1;
                return v;
            }
            default:
                return -1;
        }
    }

    // ---------------------------------------------------------------- terminal mode

    public static final String MOUSE_ON = "\u001b[?1000h\u001b[?1002h\u001b[?1006h";
    public static final String MOUSE_OFF = "\u001b[?1006l\u001b[?1002l\u001b[?1000l";
    static final String SCREEN_ON = "\u001b[?1049h\u001b[?25l";
    static final String SCREEN_OFF = "\u001b[0m\u001b[?25h\u001b[?1049l";

    // termios layout: macOS (tcflag_t = unsigned long) vs Linux glibc
    static final boolean MAC = Native.MAC;
    static final int TERMIOS_SIZE = MAC ? 72 : 60;
    static final long LFLAG_OFF = MAC ? 24 : 12;
    static final long CC_OFF = MAC ? 32 : 17;
    static final int VMIN = MAC ? 16 : 6, VTIME = MAC ? 17 : 5;
    /** VQUIT index and _POSIX_VDISABLE: the JVM keeps SIGQUIT for itself (thread
     * dumps), so the TUI turns the terminal's quit character into a plain byte
     * and quits on it, as Zig does on the SIGQUIT it raises. */
    static final int VQUIT = MAC ? 9 : 1;
    static final int VDISABLE = MAC ? 0xff : 0;
    static final long ICANON = MAC ? 0x100 : 0x2, ECHO = 0x8;
    static final int TCSAFLUSH = 2;
    static final long TIOCGWINSZ = MAC ? 0x40087468L : 0x5413L;

    private static final MethodHandle TCGETATTR = Native.fn("tcgetattr",
            FunctionDescriptor.of(ValueLayout.JAVA_INT, ValueLayout.JAVA_INT, ValueLayout.ADDRESS));
    private static final MethodHandle TCSETATTR = Native.fn("tcsetattr",
            FunctionDescriptor.of(ValueLayout.JAVA_INT, ValueLayout.JAVA_INT, ValueLayout.JAVA_INT, ValueLayout.ADDRESS));
    private static final MethodHandle IOCTL = Native.WIN ? null : Native.LINKER.downcallHandle(
            Native.LIBC.find("ioctl").orElseThrow(),
            FunctionDescriptor.of(ValueLayout.JAVA_INT, ValueLayout.JAVA_INT, ValueLayout.JAVA_LONG, ValueLayout.ADDRESS),
            Linker.Option.firstVariadicArg(2));

    static int isatty(int fd) {
        return fd >= 0 && Native.isatty(fd) ? 1 : 0;
    }

    public static final class Tty {
        public int fdIn = 0, fdOut = 1;
        /** the terminal's mode before enter (restored by leave) */
        MemorySegment saved = null;
        public boolean mouse = false;
        public boolean mouseActive = false;
        public volatile boolean active = false;
        /** the terminal's quit character (Ctrl-\\), read as a key while raw; -1: none */
        public volatile int quitChar = -1;
        private final MemorySegment ws = Arena.global().allocate(16);

        public void enter() {
            if (!Native.WIN && isatty(fdIn) != 0) {
                MemorySegment tio = Arena.global().allocate(TERMIOS_SIZE);
                try {
                    if ((int) TCGETATTR.invokeExact(fdIn, tio) == 0) saved = tio;
                } catch (Throwable e) { /* ignore */ }
            }
            enterTty(isatty(fdOut) != 0);
        }

        /** Raw mode, alternate screen, hidden cursor and mouse reporting. */
        public synchronized void enterTty(boolean outTty) {
            if (Native.WIN) {
                Win32.consoleEnter();
            } else if (saved != null) {
                MemorySegment tio = Arena.global().allocate(TERMIOS_SIZE);
                MemorySegment.copy(saved, 0, tio, 0, TERMIOS_SIZE);
                if (MAC) {
                    long lf = tio.get(ValueLayout.JAVA_LONG_UNALIGNED, LFLAG_OFF);
                    tio.set(ValueLayout.JAVA_LONG_UNALIGNED, LFLAG_OFF, lf & ~(ICANON | ECHO));
                } else {
                    int lf = tio.get(ValueLayout.JAVA_INT_UNALIGNED, LFLAG_OFF);
                    tio.set(ValueLayout.JAVA_INT_UNALIGNED, LFLAG_OFF, (int) (lf & ~(ICANON | ECHO)));
                }
                tio.set(ValueLayout.JAVA_BYTE, CC_OFF + VMIN, (byte) 1);
                tio.set(ValueLayout.JAVA_BYTE, CC_OFF + VTIME, (byte) 0);
                int q = tio.get(ValueLayout.JAVA_BYTE, CC_OFF + VQUIT) & 0xff;
                quitChar = q == VDISABLE ? -1 : q;
                tio.set(ValueLayout.JAVA_BYTE, CC_OFF + VQUIT, (byte) VDISABLE);
                try {
                    int r = (int) TCSETATTR.invokeExact(fdIn, TCSAFLUSH, tio);
                } catch (Throwable e) { /* ignore */ }
            }
            String b = SCREEN_ON;
            mouseActive = mouse && outTty;
            if (mouseActive) b += MOUSE_ON;
            active = true;
            if (fdOut >= 0) writeAll(fdOut, b);
        }

        /** Undo enter: mouse reporting off first, then the main screen, cursor and saved mode. */
        public synchronized void leave() {
            if (!active) return;
            String b = mouseActive ? MOUSE_OFF + SCREEN_OFF : SCREEN_OFF;
            if (fdOut >= 0) writeAll(fdOut, b);
            mouseActive = false;
            active = false;
            if (Native.WIN) {
                Win32.consoleLeave();
            } else if (saved != null) {
                try {
                    int r = (int) TCSETATTR.invokeExact(fdIn, TCSAFLUSH, saved);
                } catch (Throwable e) { /* ignore */ }
            }
        }

        public int[] size() {
            if (Native.WIN) return Win32.consoleSize(fdOut);
            try {
                if ((int) IOCTL.invokeExact(fdOut, TIOCGWINSZ, ws) == 0) {
                    int row = ws.get(ValueLayout.JAVA_SHORT, 0) & 0xffff;
                    int col = ws.get(ValueLayout.JAVA_SHORT, 2) & 0xffff;
                    if (col > 0 && row > 0) return new int[] {col, row};
                }
            } catch (Throwable e) { /* ignore */ }
            return new int[] {80, 24};
        }
    }
}
