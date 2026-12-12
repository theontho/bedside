package vitals;

import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.lang.foreign.*;
import java.net.InetAddress;
import java.net.InetSocketAddress;
import java.net.SocketTimeoutException;
import java.net.StandardSocketOptions;
import java.nio.ByteBuffer;
import java.nio.channels.Pipe;
import java.nio.channels.ServerSocketChannel;
import java.nio.channels.SocketChannel;
import java.util.concurrent.ConcurrentLinkedQueue;
import java.util.concurrent.atomic.AtomicInteger;

import static java.lang.foreign.ValueLayout.*;

/**
 * Native Windows IPC over Win32 Named Pipes, bridged to loopback
 * {@link SocketChannel} pairs so {@link Daemon.Server} and {@link Proto.Conn}
 * can multiplex them with {@link java.nio.channels.Selector} identically to
 * Unix domain sockets (modeled on src/win/pipe.rs).
 */
public final class WinPipe {
    private WinPipe() {}

    static final String PREFIX = "\\\\.\\pipe\\";
    static final int BUF = 32 << 10;
    static final int PIPE_BUF = 64 << 10;
    static final int IDLE_CHECK_MS = 5000;

    /** True when `addr` names a local pipe or filesystem path on Windows. */
    public static boolean isLocalAddr(String addr) {
        if (addr == null || addr.isEmpty()) return false;
        if (addr.startsWith("unix:")) return true;
        if (addr.length() >= PREFIX.length() && addr.regionMatches(true, 0, PREFIX, 0, PREFIX.length())) return true;
        char c0 = addr.charAt(0);
        if (c0 == '/' || c0 == '.' || c0 == '\\') return true;
        if (addr.length() >= 3 && ((c0 >= 'A' && c0 <= 'Z') || (c0 >= 'a' && c0 <= 'z'))
                && addr.charAt(1) == ':' && (addr.charAt(2) == '\\' || addr.charAt(2) == '/')) {
            return true;
        }
        return false;
    }

    /**
     * Map a local address to a Windows named pipe name.
     * {@code \\.\pipe\NAME} is kept as given; any other path is mapped to
     * {@code \\.\pipe\vitals-java-<sanitized>}.
     */
    public static String pipeName(String addr) {
        String s = addr.startsWith("unix:") ? addr.substring(5) : addr;
        if (s.length() >= PREFIX.length() && s.regionMatches(true, 0, PREFIX, 0, PREFIX.length())) {
            return s;
        }
        StringBuilder b = new StringBuilder(PREFIX).append("vitals-java-");
        int lim = Math.min(s.length(), 200);
        for (int i = 0; i < lim; i++) {
            char c = s.charAt(i);
            b.append(c == '\\' || c == '/' || c == ':' ? '-' : c);
        }
        return b.toString();
    }

    /** Default per-user local pipe name on Windows. */
    public static String defaultName() {
        String who = Win32.mySid();
        if (who == null || who.isEmpty()) who = Win32.myUser();
        return PREFIX + "vitals-java-" + who;
    }

    private static MemorySegment createEvent() {
        try (Arena a = Arena.ofConfined()) {
            MemorySegment gle = a.allocate(Native.CAPTURE);
            MemorySegment h = (MemorySegment) Win32.CREATE_EVENT_W.invokeExact(gle, MemorySegment.NULL, 1, 0, MemorySegment.NULL);
            if (h.equals(MemorySegment.NULL)) throw new VErr("Sys");
            return h;
        } catch (VErr e) {
            throw e;
        } catch (Throwable t) {
            throw new VErr("Sys");
        }
    }

    private static void setEvent(MemorySegment ev) {
        if (ev == null || ev.equals(MemorySegment.NULL)) return;
        try { int r = (int) Win32.SET_EVENT.invokeExact(ev); } catch (Throwable t) { /* ignore */ }
    }

    private static boolean signalled(MemorySegment ev) {
        try {
            return (int) Win32.WAIT_FOR_SINGLE.invokeExact(ev, 0) == Win32.WAIT_OBJECT_0;
        } catch (Throwable t) {
            return true;
        }
    }

    /** Create a connected loopback TCP SocketChannel pair. */
    static SocketChannel[] tcpPair() {
        ServerSocketChannel srv = null;
        SocketChannel a = null;
        SocketChannel b = null;
        try {
            srv = ServerSocketChannel.open();
            srv.bind(new InetSocketAddress(InetAddress.getLoopbackAddress(), 0), 1);
            a = SocketChannel.open(srv.getLocalAddress());
            b = srv.accept();
            a.setOption(StandardSocketOptions.TCP_NODELAY, true);
            b.setOption(StandardSocketOptions.TCP_NODELAY, true);
            return new SocketChannel[] {a, b};
        } catch (IOException e) {
            closeQuiet(a);
            closeQuiet(b);
            throw new VErr("Sys");
        } finally {
            closeQuiet(srv);
        }
    }

    private static void closeQuiet(java.io.Closeable c) {
        if (c != null) try { c.close(); } catch (IOException e) { /* ignore */ }
    }

    /**
     * One overlapped ReadFile or WriteFile on `pipe`, cancelled if `stop` is
     * signalled first. Returns bytes transferred, or -1 on EOF/error.
     */
    private static int pipeIo(Arena a, MemorySegment pipe, MemorySegment ev, MemorySegment stop,
                              boolean read, MemorySegment buf, int len,
                              MemorySegment ov, MemorySegment hs, MemorySegment gle, MemorySegment nOut) {
        ov.fill((byte) 0);
        ov.set(ADDRESS, 24, ev);
        try {
            int ok = read
                    ? (int) Win32.READ_FILE.invokeExact(gle, pipe, buf, len, MemorySegment.NULL, ov)
                    : (int) Win32.WRITE_FILE.invokeExact(gle, pipe, buf, len, MemorySegment.NULL, ov);
            if (ok == 0) {
                int err = Win32.lastError(gle);
                if (err != Win32.ERROR_IO_PENDING) return -1;
                hs.set(ADDRESS, 0, ev);
                hs.set(ADDRESS, 8, stop);
                int w = (int) Win32.WAIT_FOR_MULTIPLE.invokeExact(2, hs, 0, Win32.INFINITE);
                if (w != Win32.WAIT_OBJECT_0) {
                    int r = (int) Win32.CANCEL_IO_EX.invokeExact(pipe, ov);
                }
            }
            nOut.set(JAVA_INT, 0, 0);
            int res = (int) Win32.GET_OVERLAPPED_RESULT.invokeExact(gle, pipe, ov, nOut, 1);
            if (res == 0) return -1;
            return nOut.get(JAVA_INT, 0);
        } catch (Throwable t) {
            return -1;
        }
    }

    /** Bridge `pipe` <-> `sock` in both directions; closes both when done. */
    private static void bridge(MemorySegment pipe, SocketChannel sock) {
        MemorySegment stop = createEvent();
        AtomicInteger refs = new AtomicInteger(2);
        Runnable release = () -> {
            if (refs.decrementAndGet() == 0) {
                Win32.closeHandle(pipe);
                Win32.closeHandle(stop);
            }
        };
        try {
            sock.socket().setSoTimeout(IDLE_CHECK_MS);
        } catch (IOException e) {
            Win32.closeHandle(pipe);
            Win32.closeHandle(stop);
            closeQuiet(sock);
            throw new VErr("Sys");
        }

        // pipe -> socket
        Thread tIn = new Thread(() -> {
            MemorySegment ev = null;
            try (Arena a = Arena.ofConfined()) {
                ev = createEvent();
                MemorySegment nbuf = a.allocate(BUF, 8);
                MemorySegment ov = a.allocate(Win32.OVERLAPPED_SIZE, 8);
                MemorySegment hs = a.allocate(16, 8);
                MemorySegment gle = a.allocate(Native.CAPTURE);
                MemorySegment nOut = a.allocate(4, 4);
                byte[] jbuf = new byte[BUF];
                OutputStream os = sock.socket().getOutputStream();
                while (true) {
                    int n = pipeIo(a, pipe, ev, stop, true, nbuf, BUF, ov, hs, gle, nOut);
                    if (n <= 0) break;
                    MemorySegment.copy(nbuf, JAVA_BYTE, 0, jbuf, 0, n);
                    os.write(jbuf, 0, n);
                }
            } catch (Throwable t) {
                // EOF or closed
            } finally {
                if (ev != null) Win32.closeHandle(ev);
                try { sock.shutdownOutput(); } catch (IOException e) { /* ignore */ }
                setEvent(stop);
                release.run();
            }
        }, "vitals-pipe-in");
        tIn.setDaemon(true);

        // socket -> pipe
        Thread tOut = new Thread(() -> {
            MemorySegment ev = null;
            try (Arena a = Arena.ofConfined()) {
                ev = createEvent();
                MemorySegment nbuf = a.allocate(BUF, 8);
                MemorySegment ov = a.allocate(Win32.OVERLAPPED_SIZE, 8);
                MemorySegment hs = a.allocate(16, 8);
                MemorySegment gle = a.allocate(Native.CAPTURE);
                MemorySegment nOut = a.allocate(4, 4);
                byte[] jbuf = new byte[BUF];
                InputStream is = sock.socket().getInputStream();
                outer:
                while (true) {
                    int n;
                    try {
                        n = is.read(jbuf);
                    } catch (SocketTimeoutException e) {
                        if (signalled(stop)) break;
                        continue;
                    }
                    if (n <= 0) break;
                    int off = 0;
                    while (off < n) {
                        int chunk = n - off;
                        MemorySegment.copy(jbuf, off, nbuf, JAVA_BYTE, 0, chunk);
                        int k = pipeIo(a, pipe, ev, stop, false, nbuf, chunk, ov, hs, gle, nOut);
                        if (k <= 0) break outer;
                        off += k;
                    }
                }
            } catch (Throwable t) {
                // EOF or closed
            } finally {
                if (ev != null) Win32.closeHandle(ev);
                setEvent(stop);
                closeQuiet(sock);
                release.run();
            }
        }, "vitals-pipe-out");
        tOut.setDaemon(true);

        tIn.start();
        tOut.start();
    }

    // ------------------------------------------------------------ client connect

    private static void checkOwner(MemorySegment pipe) {
        try (Arena a = Arena.ofConfined()) {
            MemorySegment ownerPtr = a.allocate(ADDRESS);
            MemorySegment sdPtr = a.allocate(ADDRESS);
            int r = (int) Win32.GET_SECURITY_INFO.invokeExact(
                    pipe, Win32.SE_KERNEL_OBJECT, Win32.OWNER_SECURITY_INFORMATION,
                    ownerPtr, MemorySegment.NULL, MemorySegment.NULL, MemorySegment.NULL, sdPtr);
            if (r != 0) throw new VErr("Access");
            MemorySegment sd = sdPtr.get(ADDRESS, 0);
            String who;
            try {
                who = Win32.sidToString(ownerPtr.get(ADDRESS, 0));
            } finally {
                if (!sd.equals(MemorySegment.NULL)) {
                    MemorySegment ignored = (MemorySegment) Win32.LOCAL_FREE.invokeExact(sd);
                }
            }
            String me = Win32.mySid();
            boolean ok = who != null && (who.equals(me) || who.equals("S-1-5-32-544") || who.equals("S-1-5-18"));
            if (!ok) throw new VErr("Access");
        } catch (VErr e) {
            throw e;
        } catch (Throwable t) {
            throw new VErr("Access");
        }
    }

    /** Connect to a Windows named pipe and return a Selector-ready SocketChannel. */
    public static SocketChannel connect(String addr) {
        String name = pipeName(addr);
        MemorySegment h = null;
        try (Arena a = Arena.ofConfined()) {
            MemorySegment w = Win32.wide(a, name);
            MemorySegment gle = a.allocate(Native.CAPTURE);
            int tries = 0;
            while (true) {
                MemorySegment cand = (MemorySegment) Win32.CREATE_FILE_W.invokeExact(
                        gle, w,
                        Win32.GENERIC_READ | Win32.GENERIC_WRITE,
                        0,
                        MemorySegment.NULL,
                        Win32.OPEN_EXISTING,
                        Win32.FILE_FLAG_OVERLAPPED | Win32.SECURITY_SQOS_PRESENT | Win32.SECURITY_IDENTIFICATION,
                        MemorySegment.NULL);
                if (cand.address() != Win32.INVALID_HANDLE_VALUE && !cand.equals(MemorySegment.NULL)) {
                    h = cand;
                    break;
                }
                int err = Win32.lastError(gle);
                if (err == Win32.ERROR_PIPE_BUSY && tries < 5) {
                    tries++;
                    int r = (int) Win32.WAIT_NAMED_PIPE_W.invokeExact(gle, w, 1000);
                    continue;
                }
                throw new VErr("Connect");
            }
        } catch (VErr e) {
            throw e;
        } catch (Throwable t) {
            throw new VErr("Connect");
        }
        try {
            checkOwner(h);
        } catch (VErr e) {
            Win32.closeHandle(h);
            throw e;
        }
        SocketChannel[] pair = tcpPair();
        try {
            bridge(h, pair[1]);
        } catch (VErr e) {
            closeQuiet(pair[0]);
            throw e;
        }
        return pair[0];
    }

    // ------------------------------------------------------------ server listener

    private static MemorySegment ownerOnlySd() {
        String sid = Win32.mySid();
        if (sid == null || sid.isEmpty()) return MemorySegment.NULL;
        try (Arena a = Arena.ofConfined()) {
            MemorySegment sddl = Win32.wideJava(a, "D:P(A;;GA;;;SY)(A;;GA;;;" + sid + ")");
            MemorySegment sdPtr = a.allocate(ADDRESS);
            if ((int) Win32.CONVERT_SDDL_TO_SD_W.invokeExact(sddl, Win32.SDDL_REVISION_1, sdPtr, MemorySegment.NULL) == 0) {
                return MemorySegment.NULL;
            }
            return sdPtr.get(ADDRESS, 0);
        } catch (Throwable t) {
            return MemorySegment.NULL;
        }
    }

    private static MemorySegment createInstance(String name, MemorySegment sd, boolean first) {
        try (Arena a = Arena.ofConfined()) {
            MemorySegment w = Win32.wide(a, name);
            MemorySegment sa = MemorySegment.NULL;
            if (sd != null && !sd.equals(MemorySegment.NULL)) {
                sa = a.allocate(Win32.SECURITY_ATTRIBUTES_SIZE, 8);
                sa.set(JAVA_INT, 0, Win32.SECURITY_ATTRIBUTES_SIZE);
                sa.set(ADDRESS, 8, sd);
                sa.set(JAVA_INT, 16, 0);
            }
            int open = Win32.PIPE_ACCESS_DUPLEX | Win32.FILE_FLAG_OVERLAPPED
                    | (first ? Win32.FILE_FLAG_FIRST_PIPE_INSTANCE : 0);
            MemorySegment gle = a.allocate(Native.CAPTURE);
            MemorySegment h = (MemorySegment) Win32.CREATE_NAMED_PIPE_W.invokeExact(
                    gle, w, open,
                    Win32.PIPE_TYPE_BYTE | Win32.PIPE_REJECT_REMOTE_CLIENTS,
                    Win32.PIPE_UNLIMITED_INSTANCES,
                    PIPE_BUF, PIPE_BUF, 0, sa);
            if (h.address() == Win32.INVALID_HANDLE_VALUE || h.equals(MemorySegment.NULL)) {
                int err = Win32.lastError(gle);
                if (first && err == Win32.ERROR_ACCESS_DENIED) throw new VErr("AlreadyRunning");
                throw new VErr("Bind");
            }
            return h;
        } catch (VErr e) {
            throw e;
        } catch (Throwable t) {
            throw new VErr("Bind");
        }
    }

    /**
     * Named-pipe listener integrated with {@link java.nio.channels.Selector}
     * via a {@link Pipe.SourceChannel} wakeup channel.
     */
    public static final class Listener {
        public final Pipe.SourceChannel source;
        private final Pipe.SinkChannel sink;
        private final ConcurrentLinkedQueue<SocketChannel> queue = new ConcurrentLinkedQueue<>();
        private final MemorySegment stop;
        private final Thread thread;
        private final ByteBuffer drainBuf = ByteBuffer.allocate(64);
        private volatile boolean closed = false;

        private Listener(String name, MemorySegment sd, MemorySegment first) {
            Pipe p;
            try {
                p = Pipe.open();
                p.source().configureBlocking(false);
            } catch (IOException e) {
                Win32.closeHandle(first);
                freeSd(sd);
                throw new VErr("Listen");
            }
            this.source = p.source();
            this.sink = p.sink();
            this.stop = createEvent();
            this.thread = new Thread(() -> serve(name, sd, first), "vitals-pipe-listen");
            this.thread.setDaemon(true);
            this.thread.start();
        }

        public static Listener bind(String addr) {
            String name = pipeName(addr);
            MemorySegment sd = ownerOnlySd();
            MemorySegment first;
            try {
                first = createInstance(name, sd, true);
            } catch (VErr e) {
                freeSd(sd);
                throw e;
            }
            return new Listener(name, sd, first);
        }

        private static void freeSd(MemorySegment sd) {
            if (sd != null && !sd.equals(MemorySegment.NULL)) {
                try { MemorySegment ignored = (MemorySegment) Win32.LOCAL_FREE.invokeExact(sd); } catch (Throwable t) { /* ignore */ }
            }
        }

        private void serve(String name, MemorySegment sd, MemorySegment cur) {
            MemorySegment ev = createEvent();
            ByteBuffer one = ByteBuffer.allocate(1);
            try (Arena a = Arena.ofConfined()) {
                MemorySegment ov = a.allocate(Win32.OVERLAPPED_SIZE, 8);
                MemorySegment hs = a.allocate(16, 8);
                MemorySegment gle = a.allocate(Native.CAPTURE);
                MemorySegment nOut = a.allocate(4, 4);
                while (!closed) {
                    ov.fill((byte) 0);
                    ov.set(ADDRESS, 24, ev);
                    boolean connected = false;
                    int ok = (int) Win32.CONNECT_NAMED_PIPE.invokeExact(gle, cur, ov);
                    if (ok != 0) {
                        connected = true;
                    } else {
                        int err = Win32.lastError(gle);
                        if (err == Win32.ERROR_PIPE_CONNECTED) {
                            connected = true;
                        } else if (err == Win32.ERROR_IO_PENDING) {
                            hs.set(ADDRESS, 0, ev);
                            hs.set(ADDRESS, 8, stop);
                            int w = (int) Win32.WAIT_FOR_MULTIPLE.invokeExact(2, hs, 0, Win32.INFINITE);
                            if (w != Win32.WAIT_OBJECT_0) {
                                int r = (int) Win32.CANCEL_IO_EX.invokeExact(cur, ov);
                                int r2 = (int) Win32.GET_OVERLAPPED_RESULT.invokeExact(gle, cur, ov, nOut, 1);
                                break;
                            }
                            connected = (int) Win32.GET_OVERLAPPED_RESULT.invokeExact(gle, cur, ov, nOut, 1) != 0;
                        }
                    }
                    // Create the next instance before bridging so a client always finds one waiting.
                    MemorySegment next = null;
                    while (!closed) {
                        try {
                            next = createInstance(name, sd, false);
                            break;
                        } catch (VErr e) {
                            hs.set(ADDRESS, 0, stop);
                            if ((int) Win32.WAIT_FOR_MULTIPLE.invokeExact(1, hs, 0, 1000) == Win32.WAIT_OBJECT_0) {
                                break;
                            }
                        }
                    }
                    MemorySegment client = cur;
                    cur = next;
                    if (!connected) {
                        Win32.closeHandle(client);
                    } else {
                        try {
                            SocketChannel[] pair = tcpPair();
                            bridge(client, pair[1]);
                            queue.add(pair[0]);
                            one.clear();
                            one.put((byte) 1);
                            one.flip();
                            while (one.hasRemaining()) sink.write(one);
                        } catch (Throwable t) {
                            Win32.closeHandle(client);
                        }
                    }
                    if (cur == null) break;
                }
            } catch (Throwable t) {
                // exit listener thread
            } finally {
                if (cur != null) Win32.closeHandle(cur);
                Win32.closeHandle(ev);
                freeSd(sd);
                Win32.closeHandle(stop);
            }
        }

        /** Drain wakeup bytes and return the next accepted SocketChannel, or null. */
        public SocketChannel accept() {
            try {
                drainBuf.clear();
                while (source.read(drainBuf) > 0) drainBuf.clear();
            } catch (IOException e) { /* ignore */ }
            return queue.poll();
        }

        public void close() {
            closed = true;
            setEvent(stop);
            closeQuiet(sink);
            closeQuiet(source);
            try { thread.join(2000); } catch (InterruptedException e) { Thread.currentThread().interrupt(); }
            SocketChannel c;
            while ((c = queue.poll()) != null) closeQuiet(c);
        }
    }
}
