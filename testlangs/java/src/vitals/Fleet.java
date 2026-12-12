package vitals;

import java.io.IOException;
import java.net.InetAddress;
import java.net.InetSocketAddress;
import java.nio.channels.SelectableChannel;
import java.nio.channels.SelectionKey;
import java.nio.channels.Selector;
import java.nio.channels.SocketChannel;
import java.util.ArrayList;
import java.util.Iterator;
import java.util.List;
import java.util.concurrent.atomic.AtomicInteger;
import vitals.Term.Screen;
import vitals.Tui.Hist;

/**
 * Fleet view (fleet.zig): every host in the hosts table at once, one
 * btop-style box each. The view keeps its own connections (one per host,
 * opened while it is shown, separate from the main single-host connection)
 * with the same reconnect backoff as the main view, and a short in-memory
 * history per host from live frames.
 *
 * I/O: Zig polls raw fds (fds() + handle(pollfds)); here the main loop
 * calls register(selector) before each select and handle(selector) after
 * it. Connects are non-blocking SocketChannels (OP_CONNECT), live
 * connections Proto.Conn channels (OP_READ); keys carry the Fleet.Host.
 */
public final class Fleet {
    /** Hosts the fleet view connects to and shows (more are counted in the footer). */
    public static final int MAX_HOSTS = 256;
    static final int MAX_GPU_ROWS = 2;
    static final int MAX_ADDRS = 8;
    static final long NS_PER_S = 1_000_000_000L;
    static final long NS_PER_MS = 1_000_000L;

    public enum State { IDLE, CONNECTING, LIVE, DOWN }

    /**
     * A name lookup on its own thread, so slow DNS never freezes the UI. The
     * fleet abandons a lookup it no longer wants (state: running -> done or
     * abandoned); the garbage collector frees it.
     */
    static final class Resolve {
        static final int RUNNING = 0, DONE = 1, ABANDONED = 2;
        final AtomicInteger state = new AtomicInteger(RUNNING);
        final String host;
        final String port;
        int n = 0;
        final InetSocketAddress[] addrs = new InetSocketAddress[MAX_ADDRS];

        Resolve(String host, String port) {
            this.host = host;
            this.port = port;
        }

        static Resolve start(String host, String port) {
            Resolve r = new Resolve(host, port);
            try {
                Thread th = new Thread(r::run, "fleet-resolve");
                th.setDaemon(true);
                th.start();
            } catch (Throwable e) {
                // no thread: resolve here (blocking)
                r.lookup();
                r.state.set(DONE);
            }
            return r;
        }

        /** getaddrinfo(host, port, SOCK_STREAM): at most MAX_ADDRS addresses. */
        void lookup() {
            int p = Proto.resolvePort(port);
            if (p < 0 || host.isEmpty()) return;
            InetAddress[] all;
            try {
                all = InetAddress.getAllByName(Sys.utf8(host));
            } catch (Exception e) {
                return;
            }
            for (InetAddress a : all) {
                if (n == MAX_ADDRS) break;
                addrs[n++] = new InetSocketAddress(a, p);
            }
        }

        void run() {
            lookup();
            state.compareAndSet(RUNNING, DONE);
        }

        /** The fleet no longer wants the answer. */
        void abandon() {
            state.compareAndSet(RUNNING, ABANDONED);
        }
    }

    public static final class Host {
        public final String name;
        public final String addr;
        /** App host index (the key that opens this host in the main view). */
        public final int idx;
        public Proto.Conn conn = null;
        /** name lookup in progress (TCP hosts) */
        Resolve res = null;
        /** its addresses, tried in order until one connects */
        final InetSocketAddress[] addrs = new InetSocketAddress[MAX_ADDRS];
        int nAddrs = 0;
        int addrI = 0;
        /** non-blocking connect in progress */
        SocketChannel pend = null;
        long pendUntilNs = 0;
        public State state = State.IDLE;
        public final Tui.Dir dir = new Tui.Dir();
        public final Tui.Info info = new Tui.Info();
        public boolean have = false;
        /** a live frame arrived on the current connection */
        public boolean liveSeen = false;
        public long lastT = 0;
        public long lastFrameNs = 0;
        long reconnectAtNs = 0;
        long backoffMs = 0;
        public long intervalS = 1;
        /** Same machine as an earlier entry: hidden and not reconnected. */
        public boolean dup = false;
        /** history asked for since the connection opened */
        boolean prefilled = false;
        /** ... and received */
        boolean filled = false;
        final Hist hCpu = new Hist();
        final Hist[] hGpu = {new Hist(), new Hist()};
        final Hist hRam = new Hist();
        final Hist hWatts = new Hist();
        /** busiest process (daemons with `procs=` in their info), every 5 s */
        String topName = "";
        Double topCpu = null;
        long topReqNs = 0;

        Host(String name, String addr, int idx) {
            this.name = name;
            this.addr = addr;
            this.idx = idx;
        }

        String label() {
            String h = info.get("host");
            return Tui.masked(24, 1, "host ", idx + 1, h != null ? h : name);
        }

        /** The channel the fleet waits on for this host, or null. */
        SocketChannel polled() {
            if (conn != null) return conn.ch;
            return pend;
        }
    }

    public final Host[] hosts;
    boolean open_ = false;
    /** hosts in the table beyond MAX_HOSTS (named in the footer) */
    public final int extra;
    /** first card row shown (wheel, swipe, arrows, PgUp/PgDn, Home/End) */
    public long scroll = 0;
    /** the grid of the last frame (scroll limits, drag step) */
    public Grid grid = new Grid();

    public Fleet(List<Config.Host> hs) {
        int n = Math.min(hs.size(), MAX_HOSTS);
        hosts = new Host[n];
        for (int i = 0; i < n; i++) hosts[i] = new Host(hs.get(i).name(), hs.get(i).addr(), i);
        extra = hs.size() - n;
    }

    public static Fleet init(List<Config.Host> hs) {
        return new Fleet(hs);
    }

    public static Fleet create(List<Config.Host> hs) {
        return new Fleet(hs);
    }

    public boolean isOpen() { return open_; }

    public void deinit() {
        close();
    }

    /** Start connecting to every host (non-blocking). */
    public void open() {
        open_ = true;
        for (Host h : hosts) {
            h.backoffMs = 0;
            h.reconnectAtNs = 0;
            if (h.conn == null && h.pend == null && !h.dup) startConnect(h);
        }
    }

    /** Close every connection (values and history stay for the next open). */
    public void close() {
        open_ = false;
        for (Host h : hosts) {
            if (h.conn != null) h.conn.close();
            h.conn = null;
            closePend(h);
            if (h.res != null) h.res.abandon();
            h.res = null;
            h.reconnectAtNs = 0;
            h.state = State.IDLE;
        }
    }

    static void closePend(Host h) {
        if (h.pend != null) try { h.pend.close(); } catch (IOException e) { /* ignore */ }
        h.pend = null;
    }

    // ------------------------------------------------------------ connections

    void startConnect(Host h) {
        h.state = State.CONNECTING;
        String addr = h.addr;
        String path = addr;
        if (addr.startsWith("unix:")) path = addr.substring(5);
        if ((Sys.IS_WINDOWS && WinPipe.isLocalAddr(addr))
                || (!path.isEmpty() && (path.charAt(0) == '/' || path.charAt(0) == '.'))) {
            SocketChannel ch;
            try {
                ch = Proto.connect(addr);
            } catch (VErr e) {
                failed(h);
                return;
            }
            established(h, ch);
            return;
        }
        String host = addr;
        String port = "7788";
        int colon = addr.lastIndexOf(':');
        if (colon >= 0) {
            host = addr.substring(0, colon);
            port = addr.substring(colon + 1);
        }
        host = Sys.trim(host, "[]");
        // sys.z into [256] / [16] buffers (NUL included)
        if (host.length() >= 256 || port.length() >= 16) {
            failed(h);
            return;
        }
        // resolved again on every attempt; the answer is picked up by tick()
        h.res = Resolve.start(host, port);
        h.pendUntilNs = Sys.monoNs() + 10 * NS_PER_S;
        takeResolve(h);
    }

    /** A finished lookup: connect to its first address. */
    void takeResolve(Host h) {
        Resolve r = h.res;
        if (r == null) return;
        if (r.state.get() != Resolve.DONE) return;
        h.res = null;
        h.nAddrs = r.n;
        System.arraycopy(r.addrs, 0, h.addrs, 0, r.n);
        h.addrI = 0;
        connectNext(h);
    }

    /** Non-blocking connect to the next address; every address failed: down. */
    void connectNext(Host h) {
        while (h.addrI < h.nAddrs) {
            InetSocketAddress sa = h.addrs[h.addrI];
            SocketChannel ch = null;
            try {
                ch = SocketChannel.open();
                ch.configureBlocking(false);
                if (ch.connect(sa)) {
                    established(h, ch);
                    return;
                }
                h.pend = ch;
                h.pendUntilNs = Sys.monoNs() + 3 * NS_PER_S;
                return;
            } catch (IOException | RuntimeException e) {
                if (ch != null) try { ch.close(); } catch (IOException x) { /* ignore */ }
            }
            h.addrI++;
        }
        failed(h);
    }

    /** The pending connect failed or timed out: the next address, if any. */
    void pendFailed(Host h) {
        closePend(h);
        h.addrI++;
        connectNext(h);
    }

    void established(Host h, SocketChannel ch) {
        h.conn = new Proto.Conn(ch);
        try {
            if (ch.isBlocking()) ch.configureBlocking(false);
        } catch (IOException | RuntimeException e) {
            lost(h);
            return;
        }
        Codec.Buf b = new Codec.Buf();
        int at = Proto.begin(b, 'i');
        Proto.end(b, at);
        at = Proto.begin(b, 's');
        Proto.end(b, at);
        try {
            h.conn.send(b);
        } catch (VErr e) {
            lost(h);
            return;
        }
        h.state = State.LIVE;
        h.liveSeen = false;
        h.prefilled = false;
        h.filled = false;
        h.backoffMs = 0;
        h.reconnectAtNs = 0;
        h.lastFrameNs = Sys.monoNs();
    }

    static void schedule(Host h) {
        h.backoffMs = h.backoffMs == 0 ? 1000 : Math.min(h.backoffMs * 2, 10_000);
        h.reconnectAtNs = Sys.monoNs() + h.backoffMs * NS_PER_MS;
        h.state = State.DOWN;
    }

    void failed(Host h) {
        closePend(h);
        if (h.res != null) h.res.abandon();
        h.res = null;
        schedule(h);
    }

    void lost(Host h) {
        if (h.conn != null) h.conn.close();
        h.conn = null;
        schedule(h);
    }

    /**
     * Register what to wait on with `sel` (Zig fds()): live connections for
     * reading, pending connects for OP_CONNECT; keys of channels no longer
     * waited on are cancelled. Returns the number of channels registered.
     */
    public int register(Selector sel) {
        for (SelectionKey k : sel.keys()) {
            if (!(k.attachment() instanceof Host h) || !k.isValid()) continue;
            SelectableChannel want = open_ ? h.polled() : null;
            if (k.channel() != want) k.cancel();
        }
        if (!open_) return 0;
        int n = 0;
        for (Host h : hosts) {
            SocketChannel ch = h.polled();
            if (ch == null) continue;
            int ops = h.conn != null ? SelectionKey.OP_READ : SelectionKey.OP_CONNECT;
            try {
                SelectionKey k = ch.keyFor(sel);
                if (k != null) {
                    if (!k.isValid()) continue; // cancelled, deregistered at the next select
                    if (k.interestOps() != ops) k.interestOps(ops);
                    k.attach(h);
                } else {
                    if (ch.isBlocking()) ch.configureBlocking(false);
                    ch.register(sel, ops, h);
                }
                n++;
            } catch (IOException | RuntimeException e) {
                // a channel closed meanwhile: not waited on
            }
        }
        return n;
    }

    /**
     * Handle the selected keys that belong to the fleet (removed from
     * sel.selectedKeys(); others are left alone). True when something changed.
     */
    public boolean handle(Selector sel) {
        boolean changed = false;
        Iterator<SelectionKey> it = sel.selectedKeys().iterator();
        while (it.hasNext()) {
            SelectionKey k = it.next();
            if (!(k.attachment() instanceof Host h)) continue;
            it.remove();
            changed = true;
            if (h.pend != null && k.channel() == h.pend) {
                SocketChannel ch = h.pend;
                try {
                    if (!ch.finishConnect()) continue;
                } catch (IOException | RuntimeException e) {
                    pendFailed(h);
                    continue;
                }
                h.pend = null;
                established(h, ch);
                if (h.conn != null && h.conn.ch == ch && k.isValid()) {
                    try { k.interestOps(SelectionKey.OP_READ); } catch (RuntimeException e) { /* ignore */ }
                }
                continue;
            }
            if (h.conn != null && k.channel() == h.conn.ch) {
                boolean alive;
                try {
                    alive = h.conn.fill(0);
                } catch (VErr e) {
                    continue;
                }
                if (!alive) {
                    lost(h);
                    continue;
                }
                h.lastFrameNs = Sys.monoNs();
                drain(h);
            }
        }
        return changed;
    }

    /** Timers: pending connects that took too long, silent connections, reconnects due. */
    public boolean tick() {
        if (!open_) return false;
        long now = Sys.monoNs();
        boolean changed = false;
        for (Host h : hosts) {
            if (h.dup) continue;
            if (h.res != null) {
                takeResolve(h);
                if (h.res == null) changed = true;
                else if (now >= h.pendUntilNs) {
                    failed(h); // a lookup that does not finish
                    changed = true;
                }
            }
            if (h.pend != null && now >= h.pendUntilNs) {
                pendFailed(h);
                changed = true;
            }
            if (h.conn != null) {
                String procs = h.info.get("procs");
                if (h.have && procs != null && !procs.isEmpty() && Sys.satSubU(now, h.topReqNs) >= 5 * NS_PER_S) {
                    h.topReqNs = now;
                    byte[] req = {4, 0, 0, 0, 'p', 0, 1, 0}; // cpu, n = 1
                    try {
                        h.conn.send(req, 0, req.length);
                    } catch (VErr e) { /* ignore */ }
                }
            }
            if (h.conn != null) {
                long quiet = Math.max(3 * h.intervalS * NS_PER_S, 10 * NS_PER_S);
                if (Sys.satSubU(now, h.lastFrameNs) > quiet) {
                    lost(h);
                    changed = true;
                }
            }
            if (h.conn == null && h.pend == null && h.reconnectAtNs != 0 && now >= h.reconnectAtNs) {
                h.reconnectAtNs = 0;
                startConnect(h);
                changed = true;
            }
        }
        return changed;
    }

    /** Milliseconds until the next timer (capped at 1000). */
    public int timeoutMs() {
        if (!open_) return 1000;
        long now = Sys.monoNs();
        long t = 1000 * NS_PER_MS;
        for (Host h : hosts) {
            if (h.reconnectAtNs != 0) t = Math.min(t, Sys.satSubU(h.reconnectAtNs, now));
            if (h.pend != null) t = Math.min(t, Sys.satSubU(h.pendUntilNs, now));
            // a lookup is checked for its answer every 50 ms
            if (h.res != null) t = Math.min(t, 50 * NS_PER_MS);
        }
        return (int) (t / NS_PER_MS + 1);
    }

    /** Headless: wait until every visible host has a live frame (or failed), at most `ms`. */
    public void gather(long ms) {
        long until = Sys.monoNs() + ms * NS_PER_MS;
        Selector sel;
        try {
            sel = Selector.open();
        } catch (IOException e) {
            return;
        }
        try {
            while (Sys.monoNs() < until) {
                boolean done = true;
                boolean resolving = false;
                for (Host h : hosts) {
                    if (!h.dup && !(h.liveSeen && h.filled) && h.state != State.DOWN) done = false;
                    if (h.res != null) {
                        takeResolve(h);
                        resolving = resolving || h.res != null;
                    }
                }
                if (done) break;
                int n = register(sel);
                if (n == 0 && !resolving) break;
                try {
                    sel.select(resolving ? 20 : 100);
                } catch (IOException e) {
                    break;
                }
                handle(sel);
                // only pending-connect timeouts here: no reconnects in a dump
                long now = Sys.monoNs();
                for (Host h : hosts) if (h.pend != null && now >= h.pendUntilNs) pendFailed(h);
            }
        } finally {
            try { sel.close(); } catch (IOException e) { /* ignore */ }
        }
    }

    // ------------------------------------------------------------ frames

    void drain(Host h) {
        Proto.Conn cn = h.conn;
        if (cn == null) return;
        while (true) {
            Proto.Frame fr;
            try {
                fr = cn.poll();
            } catch (VErr e) {
                fr = null;
            }
            if (fr == null) break;
            switch (fr.ty()) {
                case 'D' -> {
                    try {
                        onDirectory(h, fr);
                    } catch (VErr e) { /* ignore */ }
                    if (!h.prefilled) prefill(h);
                }
                case 'L' -> {
                    try {
                        onLive(h, new Codec.Reader(fr.data(), fr.off(), fr.len()));
                    } catch (VErr e) { /* ignore */ }
                }
                case 'R' -> onResult(h, fr);
                case 'P' -> onTop(h, fr.text());
                case 'I' -> {
                    h.info.set(fr.text());
                    Double iv = h.info.num("interval");
                    if (iv != null) h.intervalS = Math.max(1, Sys.clampUsize(iv, 3600));
                    markDups();
                    // a duplicate's connection is closed: `cn` is gone
                    if (h.conn == null) return;
                }
                default -> { }
            }
        }
    }

    static void onTop(Host h, String payload) {
        Procs.Header hdr = new Procs.Header();
        Procs.Row[] rows = new Procs.Row[1];
        if (Procs.parse(payload, hdr, rows) == 0) {
            h.topName = "";
            return;
        }
        // 32 characters, then at most 32 bytes ending on a character boundary
        h.topName = Sys.utf8Prefix(Tui.ucut(rows[0].name, 32), 32);
        h.topCpu = Double.isNaN(rows[0].cpu) ? null : rows[0].cpu;
    }

    /** Ask for the last few minutes so the histories start full. */
    void prefill(Host h) {
        h.prefilled = true;
        Proto.Conn cn = h.conn;
        if (cn == null) return;
        List<String> names = new ArrayList<>(24);
        for (String x : PREFILL_NAMES) names.add(x);
        for (Tui.GpuDesc g : Tui.gpusOf(h.info)) {
            if (names.size() + 2 > 24) break;
            names.add(g.prefix() + ".u");
            names.add(g.prefix() + ".pw");
        }
        long step = h.intervalS;
        long end = Sys.now();
        Codec.Buf b = new Codec.Buf();
        Proto.encodeQuery(b, end - PREFILL_SAMPLES * step, end, step, names);
        try {
            cn.send(b);
        } catch (VErr e) { /* ignore */ }
    }

    /** A query answer's bucket i as a value lookup. */
    record RLook(Proto.RFrame r, int i) implements Tui.Look {
        public Double get(String name) {
            Proto.RSeries s = r.find(name);
            if (s == null) return null;
            if (s.n()[i] == 0) return null;
            return (double) s.avg()[i] / (double) (s.scale() == 0 ? 1 : s.scale());
        }
    }

    void onResult(Host h, Proto.Frame fr) {
        Proto.RFrame r;
        try {
            r = Proto.decodeResult(fr.data(), fr.off(), fr.len());
        } catch (RuntimeException e) {
            return;
        }
        List<Tui.GpuDesc> gd = Tui.gpusOf(h.info);
        int ng = gd.size();
        h.hCpu.clear();
        h.hRam.clear();
        h.hWatts.clear();
        for (Hist g : h.hGpu) g.clear();
        for (int i = 0; i < r.nb; i++) {
            RLook lk = new RLook(r, i);
            h.hCpu.push(lk.get("cpu"));
            for (int gi = 0; gi < MAX_GPU_ROWS; gi++) {
                h.hGpu[gi].push(gi < ng ? lk.get(gd.get(gi).prefix() + ".u") : null);
            }
            h.hRam.push(ramPct(lk));
            h.hWatts.push(Tui.powerOf(h.info, lk).total);
        }
        // the newest live value, so the rings end where the meters are
        if (h.have) pushHist(h);
        h.filled = true;
    }

    /**
     * Hide every host that reports the same name as an earlier, visible
     * one. Run over all hosts after each info frame.
     */
    void markDups() {
        for (int i = 0; i < hosts.length; i++) {
            Host h = hosts[i];
            if (h.dup) continue;
            String name = h.info.get("host");
            if (name == null) continue;
            for (int j = 0; j < i; j++) {
                Host o = hosts[j];
                if (o.dup) continue;
                String on = o.info.get("host");
                if (on == null) continue;
                if (on.equals(name)) {
                    // hidden for good: drop its connection and any reconnect in progress
                    h.dup = true;
                    if (h.conn != null) h.conn.close();
                    h.conn = null;
                    closePend(h);
                    if (h.res != null) h.res.abandon();
                    h.res = null;
                    h.reconnectAtNs = 0;
                    h.state = State.IDLE;
                    break;
                }
            }
        }
    }

    static void onDirectory(Host h, Proto.Frame fr) {
        Codec.Reader r = new Codec.Reader(fr.data(), fr.off(), fr.len());
        r.u32();
        int n = r.u16();
        h.dir.reset(n);
        for (int i = 0; i < n; i++) {
            try {
                String name = Proto.readStr16(r);
                long scale = r.u32();
                h.dir.set(i, name, scale);
            } catch (VErr e) {
                h.dir.keep(i);
                throw e;
            }
        }
    }

    static void onLive(Host h, Codec.Reader r) {
        long t = r.i64();
        int n = r.u16();
        for (int i = 0; i < n; i++) {
            int v = r.i32();
            if (i < h.dir.n) h.dir.vals[i] = v == Proto.NONE ? Series.MISSING : v;
        }
        h.lastT = t;
        h.have = true;
        h.liveSeen = true;
        pushHist(h);
    }

    /** Append the current values to the host's history rings. */
    public static void pushHist(Host h) {
        Tui.Dir d = h.dir;
        h.hCpu.push(d.get("cpu"));
        List<Tui.GpuDesc> gd = Tui.gpusOf(h.info);
        int ng = gd.size();
        for (int i = 0; i < MAX_GPU_ROWS; i++) {
            // "{s}.u" in a 32-byte buffer: an 8-byte prefix always fits
            h.hGpu[i].push(i < ng ? d.get(gd.get(i).prefix() + ".u") : null);
        }
        h.hRam.push(ramPct(d));
        h.hWatts.push(Tui.powerOf(h.info, d).total);
    }

    static Double ramPct(Tui.Look look) {
        Double u = look.get("mem.used");
        if (u == null) return null;
        Double t = look.get("mem.total");
        if (t == null) return null;
        return t > 0 ? 100 * u / t : null;
    }

    static final int PREFILL_SAMPLES = 300;
    static final String[] PREFILL_NAMES = {"cpu", "mem.used", "mem.total", "p.sys", "p.cpu", "p.gpu", "p.ane", "p.dram",
            "p.display", "p.apu", "p.apu.cpu", "p.apu.soc", "p.apu.gfx", "p.pkg"};

    // ---------------------------------------------------------------- drawing

    static BTheme.Theme T() {
        return BTheme.cur;
    }

    static long st(int k) {
        return Term.ink(k);
    }

    static long titleSt() {
        return Term.ink(T().title) | Term.BOLD;
    }

    static long hiSt() {
        return Term.ink(T().hiFg) | Term.BOLD;
    }

    static long gtext() {
        return st(T().graphText);
    }

    static long warnSt() {
        return st(T().available.e());
    }

    static long pctStyle(Double p) {
        if (p == null) return st(T().inactiveFg);
        return st(T().cpu.at(p / 100));
    }

    /** "{d:.0}%" into a buffer of cap bytes ("" when it does not fit). */
    static String pct0(int cap, double v) {
        return Tui.fit(cap, ZigFmt.fmt(v, 0) + "%", "");
    }

    /** tui.wattsStr into a buffer of cap bytes ("?" when it does not fit). */
    static String wattsStr(int cap, double w) {
        return Tui.fit(cap, Tui.wattsStr(w), "?");
    }

    record Rect(int x, int y, int w, int h) {}

    /** Writes clipped to a rectangle; a write starting outside it counts in Screen.clipped. */
    record Reg(Screen s, Rect r) {
        void put(int x, int y, int ch, long sty) {
            if (x >= r.w() || y >= r.h()) {
                s.clipped++;
                return;
            }
            s.put(r.x() + x, r.y() + y, ch, sty);
        }

        int text(int x, int y, String str, long sty) {
            if (str.isEmpty()) return 0;
            if (x >= r.w() || y >= r.h()) {
                s.clipped++;
                return 0;
            }
            return s.text(r.x() + x, r.y() + y, str, sty, r.w() - x);
        }

        void textR(int end, int y, String str, long sty) {
            int n = Tui.ulen(str);
            if (n == 0 || n > end) return;
            text(end - n, y, str, sty);
        }

        Reg sub(int x, int y, int w, int h) {
            int cx = Math.min(x, r.w());
            int cy = Math.min(y, r.h());
            return new Reg(s, new Rect(r.x() + cx, r.y() + cy, Math.min(w, r.w() - cx), Math.min(h, r.h() - cy)));
        }

        void graphAt(int x, int y, int w, int h, Graph.Src src, Graph.Opts o) {
            if (w == 0 || h == 0) return;
            if (x + w > r.w() || y + h > r.h()) {
                s.clipped++;
                return;
            }
            Graph.draw(s, r.x() + x, r.y() + y, w, h, src, o);
        }

        void meter(int x, int w, Double pct, Graph.Grad grad) {
            if (w == 0) return;
            if (x + w > r.w() || r.h() == 0) {
                s.clipped++;
                return;
            }
            Graph.meter(s, r.x() + x, r.y(), w, pct == null ? Double.NaN : pct, new Graph.MeterOpts().grad(grad).empty(T().meterBg));
        }
    }

    static void frame(Screen s, Rect r, int col) {
        Reg g = new Reg(s, r);
        if (r.w() < 2 || r.h() < 2) return;
        long b = st(col);
        boolean rd = BTheme.opts.rounded;
        g.put(0, 0, rd ? 0x256D : 0x250C, b);
        g.put(r.w() - 1, 0, rd ? 0x256E : 0x2510, b);
        g.put(0, r.h() - 1, rd ? 0x2570 : 0x2514, b);
        g.put(r.w() - 1, r.h() - 1, rd ? 0x256F : 0x2518, b);
        for (int x = 1; x < r.w() - 1; x++) {
            g.put(x, 0, 0x2500, b);
            g.put(x, r.h() - 1, 0x2500, b);
        }
        for (int y = 1; y < r.h() - 1; y++) {
            g.put(0, y, 0x2502, b);
            g.put(r.w() - 1, y, 0x2502, b);
        }
    }

    record Seg(String t, long st) {}

    static int tagWidth(Seg[] segs) {
        int n = 2;
        for (Seg sg : segs) n += Tui.ulen(sg.t());
        return n;
    }

    /** "┐text┌" in row y of r at column x; skipped when it does not fit. */
    static int tag(Screen s, Rect r, int x, int y, int col, Seg... segs) {
        int w = tagWidth(segs);
        if (x < 1 || x + w + 1 > r.w() || w == 2) return 0;
        Reg g = new Reg(s, r);
        boolean bottom = y > 0;
        g.put(x, y, bottom ? 0x2518 : 0x2510, st(col));
        int cx = x + 1;
        for (Seg sg : segs) cx += g.text(cx, y, sg.t(), sg.st());
        g.put(cx, y, bottom ? 0x2514 : 0x250C, st(col));
        return w;
    }

    static int tagR(Screen s, Rect r, int end, int y, int col, Seg... segs) {
        int w = tagWidth(segs);
        if (end < w + 1) return 0;
        return tag(s, r, end - w, y, col, segs);
    }

    static void paintTheme(Screen s) {
        int fg = T().mainFg;
        int bgk = T().mainBg;
        boolean bgOn = BTheme.opts.background;
        for (int i = 0; i < s.st.length; i++) {
            long c = s.st[i];
            if (Term.kind(Term.fgOf(c)) == Term.K_DEFAULT) c = Term.withFg(c, fg);
            if (bgOn && Term.kind(Term.bgOf(c)) == Term.K_DEFAULT) c = Term.withBg(c, bgk);
            s.st[i] = c;
        }
    }

    static int boxInk(int i) {
        BTheme.Theme t = T();
        return switch (i % 4) {
            case 0 -> t.cpuBox;
            case 1 -> t.memBox;
            case 2 -> t.netBox;
            default -> t.procBox;
        };
    }

    static final String[] SUPERSCRIPT = {Sys.u("¹"), Sys.u("²"), Sys.u("³"), Sys.u("⁴"), Sys.u("⁵"), Sys.u("⁶"),
            Sys.u("⁷"), Sys.u("⁸"), Sys.u("⁹")};

    /** Smallest card that shows CPU, RAM and the info line (border included). */
    public static final int CARD_MIN = 5;

    /**
     * Cards in a grid: `cols` per row, `rows` rows in all, `vis` of them on
     * screen from row `first`; `avail` rows for the cards (the rest is the footer).
     */
    public static final class Grid {
        public int cols = 1;
        public int rows = 0;
        public int vis = 0;
        public int first = 0;
        public int avail = 0;
        public boolean footer = false;

        public boolean scrolls() {
            return vis < rows;
        }

        public int maxFirst() {
            return rows - vis;
        }

        /** Height of visible row ri (the first ones get the remainder). */
        public int rowH(int ri) {
            if (vis == 0) return 0;
            return avail / vis + (ri < avail % vis ? 1 : 0);
        }

        /** Hosts above and below the visible rows. */
        public int above() {
            return first * cols;
        }

        public int below(int n) {
            return Math.max(0, n - (first + vis) * cols);
        }
    }

    static int clampI(int v, int lo, int hi) {
        return Math.max(lo, Math.min(v, hi));
    }

    public static Grid gridFor(int w, int h, int n, long scroll) {
        Grid g = new Grid();
        g.footer = h >= 12;
        g.avail = g.footer ? h - 1 : h;
        g.cols = n == 0 ? 1
                : h < 24 ? clampI(w / 32, 1, n)
                : (n >= 2 && (w >= 160 || (w >= 100 && g.avail / n < 6))) ? 2 : 1;
        g.rows = (n + g.cols - 1) / g.cols;
        g.vis = g.rows;
        if (g.rows > 0 && g.avail / g.rows < CARD_MIN) {
            // a short pane that scrolls gets a footer row for the "more" counts
            if (!g.footer && h >= 4) {
                g.footer = true;
                g.avail = h - 1;
            }
            g.vis = clampI(g.avail / CARD_MIN, 1, g.rows);
        }
        g.first = (int) Math.min(Math.max(scroll, 0), g.rows - g.vis);
        return g;
    }

    /**
     * The whole fleet view: boxes in a grid, then the footer (or `status`).
     * Clickable things go to `hits` (may be null).
     */
    public static void draw(Fleet f, Screen s, String status, Tui.Hits hits) {
        Host[] vis = new Host[f.hosts.length];
        int nv = 0;
        for (Host h : f.hosts) {
            if (h.dup) continue;
            vis[nv++] = h;
        }
        Grid g = gridFor(s.w, s.h, nv, f.scroll);
        f.grid = g;
        f.scroll = g.first;
        int y = 0;
        for (int vi = 0; vi < g.vis; vi++) {
            int ri = g.first + vi;
            int bh = g.rowH(vi);
            int first = ri * g.cols;
            int inRow = Math.min(g.cols, nv - first);
            int x = 0;
            for (int ci = 0; ci < inRow; ci++) {
                int bw = s.w / inRow + (ci < s.w % inRow ? 1 : 0);
                Host h = vis[first + ci];
                hostBox(s, new Rect(x, y, bw, bh), h, first + ci);
                if (hits != null) hits.add(x, y, bw, bh, Tui.Act.host(h.idx));
                x += bw;
            }
            y += bh;
        }
        if (g.footer) {
            int fy = s.h - 1;
            int up = g.above();
            int down = g.below(nv);
            // only while there is something to scroll to; kept in view
            Tui.Hint[] more = {
                new Tui.Hint(up > 0 ? Tui.fit(24, Sys.u("▲ ") + up + " more", "") : "", Tui.Act.nav(Tui.NAV_PAGE_UP)),
                new Tui.Hint(down > 0 ? Tui.fit(24, Sys.u("▼ ") + down + " more", "") : "", Tui.Act.nav(Tui.NAV_PAGE_DOWN)),
            };
            if (!status.isEmpty()) {
                Tui.Hint[] segs = {Tui.Hint.styled(status, st(T().available.e())), more[0], more[1]};
                Tui.hintLine(s, fy, s.w, segs, 1, hits);
            } else {
                Tui.Hint[] segs = {
                    new Tui.Hint("q quits"),
                    new Tui.Hint("f host view", Tui.Act.key('f')),
                    new Tui.Hint("1-" + Math.max(Math.min(f.hosts.length, 9), 1) + " open a host"),
                    new Tui.Hint(nv + " hosts"),
                    // past MAX_HOSTS: counted, never shown
                    new Tui.Hint(f.extra > 0 ? "+" + f.extra + " not shown" : ""),
                    more[0], more[1],
                };
                Tui.hintLine(s, fy, s.w, segs, segs.length - 2, hits);
            }
        }
        paintTheme(s);
    }

    record StateLabel(String t, boolean warn) {}

    static final String RECONNECTED = Sys.u("reconnected · waiting…");
    static final String LOADING = Sys.u("loading…");
    static final String CONNECTING = Sys.u("connecting…");
    static final String WAITING = Sys.u("waiting…");
    static final String LOST = Sys.u("lost · retrying in ");
    static final String DOT = Sys.u(" · ");

    static StateLabel stateLabel(Host h) {
        long now = Sys.monoNs();
        switch (h.state) {
            case LIVE:
                if (h.have && h.liveSeen) {
                    long age = Sys.satSubU(now, h.lastFrameNs) / NS_PER_S;
                    if (age > 2 * h.intervalS) return new StateLabel(age + "s ago", true);
                    return new StateLabel("live", false);
                }
                if (h.have) return new StateLabel(RECONNECTED, true);
                return new StateLabel(LOADING, false);
            case CONNECTING:
                return new StateLabel(CONNECTING, false);
            case IDLE:
                return new StateLabel(h.have ? "paused" : "", false);
            default: {
                long secs = Math.max(1, (Sys.satSubU(h.reconnectAtNs, now) + NS_PER_S - 1) / NS_PER_S);
                return new StateLabel(h.have ? LOST + secs + "s" : "unreachable, retrying in " + secs + "s", true);
            }
        }
    }

    static void hostBox(Screen s, Rect r, Host h, int i) {
        if (r.w() < 4 || r.h() < 2) return;
        int col = boxInk(i);
        frame(s, r, col);
        String num = h.idx < SUPERSCRIPT.length ? SUPERSCRIPT[h.idx] : "";
        String name = h.label();
        int x = 2;
        x += tag(s, r, x, 0, col, new Seg(num, hiSt()), new Seg(Tui.ucut(name, Math.max(0, r.w() - 6)), titleSt()));
        StateLabel sl = stateLabel(h);
        Double pw = null;
        if (h.have) pw = Tui.powerOf(h.info, h.dir).total;
        int end = r.w() - 1;
        if (pw != null) {
            String t = Tui.fit(24, Sys.u("↯") + wattsStr(16, pw), "");
            if (end > x + Tui.ulen(t) + 4) end = Math.max(0, end - tagR(s, r, end, 0, col, new Seg(t, st(T().available.e()))));
        }
        // battery, as the host view shows it: BAT▼ 82% with a short meter
        if (h.have) {
            Double bpv = h.dir.get("batt");
            if (bpv != null) {
                double bp = bpv;
                Double ac = h.dir.get("ac");
                boolean charging = (ac != null ? ac : 0) > 0;
                String sym = bp >= 99.5 && charging ? Sys.u("■") : charging ? Sys.u("▲") : Sys.u("▼");
                String bt = Tui.fit(24, "BAT" + sym + " " + ZigFmt.fmt(bp, 0) + "%", "");
                long bst = bp < 20 && !charging ? warnSt() : titleSt();
                int mw = 8;
                if (end > x + Tui.ulen(bt) + mw + 3 + 12) {
                    int w = Tui.ulen(bt) + 1 + mw + 2;
                    int bx = end - w;
                    tag(s, r, bx, 0, col, new Seg(bt, bst));
                    int mx = bx + 1 + Tui.ulen(bt);
                    // the meter sits inside the tag, before its closing corner
                    s.put(r.x() + mx, r.y(), ' ', Term.PLAIN);
                    Graph.meter(s, r.x() + mx + 1, r.y(), mw, bp,
                            new Graph.MeterOpts().grad(T().cpu).empty(T().meterBg).reverse(true));
                    s.put(r.x() + mx + 1 + mw, r.y(), 0x250C, st(col));
                    end = bx;
                } else if (end > x + Tui.ulen(bt) + 4 + 12) {
                    end = Math.max(0, end - tagR(s, r, end, 0, col, new Seg(bt, bst)));
                }
            }
        }
        if (!sl.t().isEmpty() && end > x + Tui.ulen(sl.t()) + 3) {
            tagR(s, r, end, 0, col, new Seg(sl.t(), sl.warn() ? warnSt() : gtext()));
        }
        // bottom border: CPU model
        String model = h.info.get("cpu");
        if (model != null && r.h() > 2 && Tui.privacy < 2) {
            String mc = Tui.ucut(model, Math.max(0, r.w() - 8));
            if (Tui.ulen(mc) > 4) tag(s, r, 2, r.h() - 1, col, new Seg(mc, gtext()));
        }
        Reg in = new Reg(s, r).sub(1, 1, r.w() - 2, r.h() - 2);
        if (in.r().w() == 0 || in.r().h() == 0) return;
        if (!h.have) {
            String msg = !sl.t().isEmpty() ? sl.t() : WAITING;
            String m = Tui.ucut(msg, in.r().w());
            in.text(Math.max(0, in.r().w() - Tui.ulen(m)) / 2, in.r().h() / 2, m, sl.warn() ? warnSt() : gtext());
            return;
        }
        body(in, h);
    }

    static void body(Reg in, Host h) {
        Tui.Dir d = h.dir;
        List<Tui.GpuDesc> gd = Tui.gpusOf(h.info);
        int ngAll = gd.size();
        int H = in.r().h();
        // rows by priority: CPU, RAM, info, first GPU, more GPUs
        boolean hasRam = d.map.containsKey("mem.total");
        int wantGpu = Math.min(ngAll, MAX_GPU_ROWS);
        int left = H;
        left = Math.max(0, left - 1); // cpu
        boolean ramOn = hasRam && left > 0;
        if (ramOn) left -= 1;
        boolean infoOn = left > 0;
        if (infoOn) left -= 1;
        wantGpu = Math.min(wantGpu, left);
        left -= wantGpu;
        int y = 0;
        // spare rows: CPU history above the meters, GPU mirrored below it
        if (left >= 2) {
            int gh = left;
            int w = in.r().w();
            boolean mirror = wantGpu > 0 && gh >= 4;
            int upH = mirror ? gh - gh / 2 : gh;
            in.graphAt(0, 0, w, upH, h.hCpu, new Graph.Opts().grad(T().cpu));
            if (mirror) in.graphAt(0, upH, w, gh - upH, h.hGpu[0], new Graph.Opts().grad(T().cpu).dir(Graph.DOWN));
            // labels over the graph's left edge
            in.text(0, 0, "cpu", gtext());
            if (mirror) in.text(0, gh - 1, "gpu", gtext());
            y = gh;
        }
        // CPU ■■■■■■ 42% ⣀⣤⣶ 66°C
        {
            Double t = d.get("t.cpu");
            String right = t != null ? Tui.fit(16, ZigFmt.fmt(t, 0) + Sys.u("°C"), "") : "";
            meterRow(in.sub(0, y, in.r().w(), 1), "CPU", d.get("cpu"), h.hCpu, right, T().cpu);
            y += 1;
        }
        for (int gi = 0; gi < wantGpu; gi++) {
            Tui.GpuDesc g = gd.get(gi);
            String pre = g.prefix();
            boolean amd = g.kind() == Tui.GPU_AMD;
            Double used = d.get(pre + "." + (amd ? "vram" : "mem"));
            Double total = d.get(pre + "." + (amd ? "vramt" : "memt"));
            String right = used != null && total != null && total > 0
                    ? Tui.fit(40, Tui.human(16, used * 1048576, "") + "/" + Tui.human(16, total * 1048576, ""), "")
                    : "";
            String label = ngAll > 1 ? Tui.fit(8, "GPU" + gi, "") : "GPU";
            meterRow(in.sub(0, y, in.r().w(), 1), label, d.get(pre + ".u"), h.hGpu[gi], right, T().cpu);
            y += 1;
        }
        if (ramOn) {
            ramRow(in.sub(0, y, in.r().w(), 1), d);
            y += 1;
        }
        if (infoOn) infoRow(in.sub(0, y, in.r().w(), 1), h);
    }

    /** "LBL ■■■■■■ 42% ⣀⣤⣶ right": label, meter, %, optional history, right text. */
    static void meterRow(Reg g, String label, Double pct, Hist hist, String rightIn, Graph.Grad grad) {
        int w = g.r().w();
        int lw = Math.max(Tui.ulen(label), 3) + 1;
        if (w < lw + 5) {
            g.text(0, 0, label, Term.BOLD);
            g.textR(w, 0, pct != null ? pct0(8, pct) : "n/a", pctStyle(pct));
            return;
        }
        String right = rightIn;
        if (w < lw + 5 + 4 + Tui.ulen(right) + 1) right = "";
        int rw = !right.isEmpty() ? Tui.ulen(right) + 1 : 0;
        int room = w - lw - 5 - rw;
        int spark = room >= 24 ? room / 3 : 0;
        int mw = Math.max(0, room - (spark > 0 ? spark + 1 : 0));
        g.text(0, 0, label, Term.BOLD);
        if (mw > 0) g.meter(lw, mw, pct, grad);
        g.textR(lw + mw + 5, 0, pct != null ? pct0(8, pct) : "n/a", pctStyle(pct));
        if (spark > 0) {
            g.graphAt(lw + mw + 6, 0, spark, 1, hist,
                    new Graph.Opts().top(100).color(Graph.BY_VALUE).grad(grad).baseline(T().inactiveFg));
        }
        if (!right.isEmpty()) g.textR(w, 0, right, Term.PLAIN);
    }

    /** vitals' four memory kinds in the theme's hues (as the btop mem box). */
    static int[] memInks() {
        BTheme.Theme t = T();
        int u = t.used.e();
        int cc = t.cached.e();
        int comp = Term.rgb((Term.r8(u) + Term.r8(cc)) / 2, (Term.g8(u) + Term.g8(cc)) / 2, (Term.b8(u) + Term.b8(cc)) / 2);
        return new int[] {u, t.available.e(), comp, t.cached.m()};
    }

    static double orZero(Double v) {
        return v == null ? 0 : v;
    }

    /** RAM ■■■■■■■■ 33% 20.4G/62.7G with app / wired / comp / cache stacked. */
    static void ramRow(Reg g, Tui.Dir d) {
        Double totalV = d.get("mem.total");
        if (totalV == null) return;
        double total = totalV;
        String compName = d.map.containsKey("mem.comp") ? "mem.comp" : d.map.containsKey("zram.mem") ? "zram.mem" : null;
        double[] v = {orZero(d.get("mem.app")), orZero(d.get("mem.wired")), compName != null ? orZero(d.get(compName)) : 0, 0};
        // hosts without the split: everything used is "app"
        if (v[0] == 0 && v[1] == 0) v[0] = orZero(d.get("mem.used"));
        double free = orZero(d.get("mem.free"));
        double rest = Graph.zmax(0, total - v[0] - v[1] - v[2] - free);
        Double cache = d.get("mem.cache");
        v[3] = Graph.zmin(cache != null ? cache : rest, rest);
        double used = v[0] + v[1] + v[2];
        double pct = 100 * used / Graph.zmax(total, 1);
        int w = g.r().w();
        String right = Tui.fit(40, Tui.human(16, used * 1048576, "") + "/" + Tui.human(16, total * 1048576, ""), "");
        if (w < 4 + 5 + 4 + Tui.ulen(right) + 1) right = "";
        int rw = !right.isEmpty() ? Tui.ulen(right) + 1 : 0;
        g.text(0, 0, "RAM", Term.BOLD);
        int bw = Math.max(0, w - (4 + 5 + rw));
        int[] inks = memInks();
        if (bw > 0) {
            double acc = 0;
            int drawn = 0;
            for (int k = 0; k < 4; k++) {
                acc += v[k];
                int upto = (int) Sys.round(Graph.zclamp(acc / total, 0, 1) * (double) bw);
                while (drawn < upto) {
                    g.put(4 + drawn, 0, 0x25A0, Term.ink(inks[k]));
                    drawn++;
                }
            }
            while (drawn < bw) {
                g.put(4 + drawn, 0, 0x25A0, Term.ink(T().meterBg));
                drawn++;
            }
        }
        if (w >= 4 + bw + 5) g.textR(4 + bw + 5, 0, pct0(8, pct), pctStyle(pct));
        if (!right.isEmpty()) g.textR(w, 0, right, Term.PLAIN);
    }

    /** "▼ 38K/s ▲ 14K/s · disk 12% · max 76°C · load 11.8", parts that do not fit are left out. */
    static void infoRow(Reg g, Host h) {
        Tui.Dir d = h.dir;
        String[] parts = new String[5];
        int np = 0;
        // network: physical interfaces only (as the main view's totals)
        double rx = 0;
        double tx = 0;
        boolean anyNet = false;
        Double disk = null;
        Double tmax = null;
        for (int i = 0; i < d.n; i++) {
            String name = d.names[i];
            if (name.startsWith("n.")) {
                boolean isRx = name.endsWith(".rx");
                if ((!isRx && !name.endsWith(".tx")) || name.length() < 5) continue;
                String key = Tui.fit(64, "if." + name.substring(2, name.length() - 3), "");
                String kind = h.info.get(key);
                if (kind == null) kind = "";
                if (!kind.equals("ether") && !kind.equals("wifi")) continue;
                Double v = d.get(name);
                if (v == null) continue;
                anyNet = true;
                if (isRx) rx += v * 1024;
                else tx += v * 1024;
            } else if (name.startsWith("d.") && name.endsWith(".u")) {
                Double u = d.get(name);
                if (u != null) disk = Graph.zmax(disk != null ? disk : 0, u);
            } else if (name.startsWith("t.") || (name.length() > 3 && Tui.isDigit(name.charAt(1)) && name.endsWith(".t"))) {
                Double t = d.get(name);
                if (t != null && t > 0 && t < 150) tmax = Graph.zmax(tmax != null ? tmax : 0, t);
            }
        }
        if (anyNet) {
            parts[np++] = Tui.fit(48, Sys.u("▼") + Tui.human(16, rx, "/s") + " " + Sys.u("▲") + Tui.human(16, tx, "/s"), "");
        }
        if (disk != null) parts[np++] = Tui.fit(48, "disk " + ZigFmt.fmt(disk, 0) + "%", "");
        if (tmax != null) parts[np++] = Tui.fit(48, "max " + ZigFmt.fmt(tmax, 0) + Sys.u("°C"), "");
        Double l = d.get("load1");
        if (l != null) parts[np++] = Tui.fit(48, "load " + ZigFmt.fmt(l, 1), "");
        // the busiest process (its name hidden at privacy 2)
        if (!h.topName.isEmpty() && h.topCpu != null) {
            double cpu = h.topCpu;
            parts[np++] = Tui.privacy >= 2
                    ? Tui.fit(48, "top " + ZigFmt.fmt(cpu, 0) + "%", "")
                    : Tui.fit(48, "top " + h.topName + " " + ZigFmt.fmt(cpu, 0) + "%", "");
        }
        int x = 0;
        for (int i = 0; i < np; i++) {
            String t = parts[i];
            int sep = i > 0 ? 3 : 0;
            if (x + sep + Tui.ulen(t) > g.r().w()) continue;
            if (i > 0 && x > 0) x += g.text(x, 0, DOT, gtext());
            x += g.text(x, 0, t, Term.PLAIN);
        }
    }
}
