package vitals;

import java.io.IOException;
import java.net.*;
import java.nio.ByteBuffer;
import java.nio.channels.*;
import java.util.List;

/** Daemon wire protocol (proto.zig): u32 LE length, type byte, payload. */
public final class Proto {
    private Proto() {}

    public static final long MAX_FRAME = 16L << 20;
    public static final int VERSION = 1;
    public static final int PORT_DEFAULT = 7788;
    public static final int NONE = Integer.MIN_VALUE;

    // requests
    public static final int REQ_INFO = 'i', REQ_SUBSCRIBE = 's', REQ_QUERY = 'q', REQ_JOBS = 'j',
            REQ_JOB_SERIES = 'k', REQ_PROCS = 'p', REQ_SENSORS = 'n';
    // responses
    public static final int RESP_INFO = 'I', RESP_DIRECTORY = 'D', RESP_LIVE = 'L', RESP_RESULT = 'R',
            RESP_JOBS = 'J', RESP_PROCS = 'P', RESP_SENSORS = 'N', RESP_ERR = 'E';

    /** Start a frame of type `ty`; returns the offset to pass to end(). */
    public static int begin(Codec.Buf b, int ty) {
        int at = b.n;
        b.u32(0);
        b.byte_(ty);
        return at;
    }

    public static void end(Codec.Buf b, int at) {
        b.putU32At(at, b.n - at - 4);
    }

    public static void str16(Codec.Buf b, String s) {
        int n = Math.min(s.length(), 65535);
        b.u16(n);
        b.str8(n == s.length() ? s : s.substring(0, n));
    }

    public static String readStr16(Codec.Reader r) {
        int n = r.u16();
        return r.takeStr(n);
    }

    public static int clamp32(long v) {
        return (int) Sys.clamp(v, Integer.MIN_VALUE + 1, Integer.MAX_VALUE);
    }

    /** Encode a query result ('R'). */
    public static void encodeResult(Codec.Buf b, Store.Result res) {
        int at = begin(b, RESP_RESULT);
        b.i64(res.start);
        b.u32(res.step);
        b.u32(res.nb);
        str16(b, res.tier);
        b.u16(res.series.length);
        for (Store.SeriesResult s : res.series) {
            str16(b, s.name);
            b.u32(s.scale == 0 ? 1 : s.scale);
            for (int k = 0; k < s.n.length; k++) {
                long n = s.n[k];
                if (n == 0) {
                    b.i32(0);
                    b.i32(NONE);
                    b.i32(NONE);
                    b.i32(NONE);
                } else {
                    b.i32((int) Math.min(n, Integer.MAX_VALUE));
                    b.i32(clamp32(s.min[k]));
                    b.i32(clamp32(Sys.satI64(Sys.round(s.avg(k)))));
                    b.i32(clamp32(s.max[k]));
                }
            }
        }
        end(b, at);
    }

    /**
     * One decoded series: bucket k is (n[k], min[k], avg[k], max[k]), scaled,
     * NONE where n[k] == 0. Parallel primitive arrays, no object per bucket.
     */
    public record RSeries(String name, long scale, int[] n, int[] min, int[] avg, int[] max) {
        public RSeries(String name, long scale, int nb) {
            this(name, scale, new int[nb], new int[nb], new int[nb], new int[nb]);
        }
    }

    public static final class RFrame {
        public long start;
        public long step; // u32
        public long nb; // u32
        public String tier = "";
        public RSeries[] series = new RSeries[0];

        public RSeries find(String name) {
            for (RSeries s : series) if (s.name().equals(name)) return s;
            return null;
        }
    }

    /** Decode an 'R' payload (after the type byte). */
    public static RFrame decodeResult(byte[] d, int off, int len) {
        Codec.Reader r = new Codec.Reader(d, off, len);
        RFrame f = new RFrame();
        f.start = r.i64();
        f.step = r.u32();
        f.nb = r.u32();
        f.tier = readStr16(r);
        int ns = r.u16();
        f.series = new RSeries[ns];
        for (int i = 0; i < ns; i++) {
            String name = readStr16(r);
            long scale = r.u32();
            if (f.nb * 16 > r.rest()) throw new VErr("Corrupt");
            RSeries s = new RSeries(name, scale, (int) f.nb);
            for (int k = 0; k < (int) f.nb; k++) {
                s.n()[k] = r.i32();
                s.min()[k] = r.i32();
                s.avg()[k] = r.i32();
                s.max()[k] = r.i32();
            }
            f.series[i] = s;
        }
        return f;
    }

    public static RFrame decodeResult(byte[] payload) {
        return decodeResult(payload, 0, payload.length);
    }

    public static void encodeQuery(Codec.Buf b, long start, long stop, long step, List<String> names) {
        int at = begin(b, REQ_QUERY);
        b.i64(start);
        b.i64(stop);
        b.u32(step);
        b.u16(names.size());
        for (String n : names) str16(b, n);
        end(b, at);
    }

    /** Validate a query before any arithmetic (BadRange / TooLarge). */
    public static void checkQuery(long start, long stop, long step, List<String> names) {
        if (!Sys.saneTime(start) || !Sys.saneTime(stop) || stop <= start) throw new VErr("BadRange");
        long span = stop - start;
        long st = Math.max(step, 1);
        if (span / st > 200_000) throw new VErr("BadRange");
        long nb = span / st + (span % st != 0 ? 1 : 0);
        long size = 1 + 8 + 4 + 4 + 2 + 3 + 2;
        for (String nm : names) size += 2 + nm.length() + 4 + nb * 16;
        if (size > MAX_FRAME) throw new VErr("TooLarge");
    }

    // ---------------------------------------------------------------- connections

    /** sockaddr_un path capacity (104 on macOS, 108 on Linux). */
    public static final int SUN_PATH = Sys.IS_MACOS ? 104 : 108;

    public static UnixDomainSocketAddress unixAddr(String path) {
        if (path.length() >= SUN_PATH) throw new VErr("NameTooLong");
        try {
            return UnixDomainSocketAddress.of(Sys.utf8(path));
        } catch (java.nio.file.InvalidPathException e) {
            throw new VErr("NameTooLong");
        }
    }

    /** Connect to "unix:/path", "/path", Windows pipe/path, or "host:port" (default 7788); blocking channel. */
    public static SocketChannel connect(String addr) {
        if (Sys.IS_WINDOWS && WinPipe.isLocalAddr(addr)) return WinPipe.connect(addr);
        String path = addr;
        if (addr.startsWith("unix:")) path = addr.substring(5);
        if (!path.isEmpty() && (path.charAt(0) == '/' || path.charAt(0) == '.')) return connectUnix(path);
        String host = addr;
        String port = "7788";
        int colon = addr.lastIndexOf(':');
        if (colon >= 0) {
            host = addr.substring(0, colon);
            port = addr.substring(colon + 1);
        }
        host = Sys.trim(host, "[]");
        if (host.length() >= 256 || port.length() >= 16) throw new VErr("NameTooLong");
        int p = resolvePort(port);
        InetAddress[] addrs;
        try {
            if (p < 0 || host.isEmpty()) throw new UnknownHostException();
            addrs = InetAddress.getAllByName(Sys.utf8(host));
        } catch (UnknownHostException | SecurityException e) {
            throw new VErr("Resolve");
        }
        for (InetAddress ia : addrs) {
            SocketChannel ch = null;
            try {
                ch = SocketChannel.open();
                ch.socket().connect(new InetSocketAddress(ia, p), 3000);
                return ch;
            } catch (IOException | RuntimeException e) {
                if (ch != null) try { ch.close(); } catch (IOException x) { /* ignore */ }
            }
        }
        throw new VErr("Connect");
    }

    /** getaddrinfo's numeric service: 0..65535, or -1 (Resolve). */
    static int resolvePort(String port) {
        Long v = Sys.parseInt(port, 0, 65535);
        if (v == null) {
            // getaddrinfo also takes service names; vitals only ever uses numbers
            return switch (port) {
                case "http" -> 80;
                case "https" -> 443;
                default -> -1;
            };
        }
        return (int) (long) v;
    }

    static SocketChannel connectUnix(String path) {
        UnixDomainSocketAddress sa = unixAddr(path);
        try {
            SocketChannel ch = SocketChannel.open(StandardProtocolFamily.UNIX);
            try {
                ch.connect(sa);
            } catch (IOException | RuntimeException e) {
                ch.close();
                throw new VErr("Connect");
            }
            return ch;
        } catch (IOException e) {
            throw new VErr("Connect");
        }
    }

    /** A frame: type and payload (a copy, or a view valid until the next fill). */
    public record Frame(int ty, byte[] data, int off, int len) {
        public byte[] payload() {
            byte[] b = new byte[len];
            System.arraycopy(data, off, b, 0, len);
            return b;
        }

        public String text() { return Sys.str(data, off, len); }
    }

    /** Blocking-style frame reader for clients (proto.zig Conn). */
    public static final class Conn {
        public final SocketChannel ch;
        private Selector sel;
        private byte[] in = new byte[65536];
        private int len = 0, start = 0;
        /** A write failed (the daemon closed first): the connection is lost. */
        public boolean broken = false;

        public Conn(SocketChannel ch) {
            this.ch = ch;
        }

        public static Conn open(String addr) {
            return new Conn(connect(addr));
        }

        public void close() {
            try { ch.close(); } catch (IOException e) { /* ignore */ }
            if (sel != null) try { sel.close(); } catch (IOException e) { /* ignore */ }
        }

        private Selector selector() throws IOException {
            if (sel == null) {
                sel = Selector.open();
                if (ch.isBlocking()) ch.configureBlocking(false);
                ch.register(sel, SelectionKey.OP_READ);
            }
            return sel;
        }

        public void send(Codec.Buf b) { send(b.a, 0, b.n); }

        public void send(byte[] data, int off, int n) {
            try {
                ByteBuffer bb = ByteBuffer.wrap(data, off, n);
                if (ch.isBlocking()) {
                    while (bb.hasRemaining()) ch.write(bb);
                    return;
                }
                Selector ws = null;
                try {
                    while (bb.hasRemaining()) {
                        int k = ch.write(bb);
                        if (k == 0) {
                            if (ws == null) {
                                ws = Selector.open();
                                ch.register(ws, SelectionKey.OP_WRITE);
                            }
                            ws.select(1000);
                        }
                    }
                } finally {
                    if (ws != null) ws.close();
                }
            } catch (IOException | RuntimeException e) {
                broken = true;
                throw new VErr("Sys");
            }
        }

        /** The next complete frame already buffered, or null. Throws Corrupt. */
        public Frame poll() {
            int avail = len - start;
            if (avail < 4) return null;
            long n = Codec.le32(in, start) & 0xffffffffL;
            if (n == 0 || n > MAX_FRAME) throw new VErr("Corrupt");
            if (avail < 4 + n) return null;
            Frame f = new Frame(in[start + 4] & 0xff, in, start + 5, (int) n - 1);
            start += 4 + (int) n;
            return f;
        }

        /**
         * Read more bytes (call when poll() returned null). Invalidates views
         * returned earlier. Returns false on EOF; throws Timeout.
         */
        public boolean fill(int timeoutMs) {
            if (start > 0) {
                System.arraycopy(in, start, in, 0, len - start);
                len -= start;
                start = 0;
            }
            try {
                Selector s = selector();
                int r;
                if (timeoutMs == 0) r = s.selectNow();
                else if (timeoutMs < 0) r = s.select();
                else r = s.select(timeoutMs);
                s.selectedKeys().clear();
                if (r == 0) {
                    // a select can return early; a read tells whether data is there
                    if (len + 65536 > in.length) in = java.util.Arrays.copyOf(in, Math.max(in.length * 2, len + 65536));
                    int k = ch.read(ByteBuffer.wrap(in, len, in.length - len));
                    if (k < 0) return false;
                    if (k == 0) throw new VErr("Timeout");
                    len += k;
                    return true;
                }
                if (len + 65536 > in.length) in = java.util.Arrays.copyOf(in, Math.max(in.length * 2, len + 65536));
                int k = ch.read(ByteBuffer.wrap(in, len, in.length - len));
                if (k < 0) return false;
                if (k == 0) return true;
                len += k;
                return true;
            } catch (IOException e) {
                return false;
            }
        }

        /** Bytes buffered and not yet returned by poll(). */
        public int buffered() { return len - start; }

        /** Wait for a frame of type `want` (skipping others), copying its payload. */
        public byte[] await_(int want, int timeoutMs) {
            while (true) {
                Frame f;
                while ((f = poll()) != null) {
                    if (f.ty() == want) return f.payload();
                    if (f.ty() == RESP_ERR) {
                        Sys.eprint("vitals: server error: " + f.text() + "\n");
                        throw new VErr("ServerError");
                    }
                }
                if (!fill(timeoutMs)) throw new VErr("Closed");
            }
        }
    }
}
