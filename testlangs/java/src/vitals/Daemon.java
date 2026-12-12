package vitals;

import java.io.IOException;
import java.net.InetAddress;
import java.net.InetSocketAddress;
import java.net.StandardProtocolFamily;
import java.net.StandardSocketOptions;
import java.net.UnixDomainSocketAddress;
import java.nio.ByteBuffer;
import java.nio.channels.*;
import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.CountDownLatch;

/** `vitals daemon` (daemon.zig): sample, store, serve the read-only API. */
public final class Daemon {
    public static final String VERSION_STRING = "0.1.0";

    static volatile boolean stopFlag = false;

    public static boolean stopping() { return stopFlag; }

    public static final int MAX_CLIENTS = 64;
    public static final int MAX_OUT = 8 << 20;
    public static final long MAX_OUT_HARD = MAX_OUT + Proto.MAX_FRAME + (1 << 20);
    public static final int MAX_REQ = 1 << 20;
    public static final long IDLE_NS = 30_000_000_000L;

    static final class Client {
        final SocketChannel ch;
        SelectionKey key;
        final Codec.Buf in = new Codec.Buf(1024);
        final Codec.Buf out = new Codec.Buf(1024);
        int outPos = 0;
        boolean subscribed = false;
        int dirGen = -1; // maxInt(u32)
        final boolean tcp;
        boolean dead = false;
        long activeNs;

        Client(SocketChannel ch, boolean tcp, long now) {
            this.ch = ch;
            this.tcp = tcp;
            this.activeNs = now;
        }

        int pending() { return out.n - outPos; }
    }

    static final class Listener {
        final ServerSocketChannel ch;
        final WinPipe.Listener pipe;
        final boolean tcp;
        SelectionKey key;

        Listener(ServerSocketChannel ch, boolean tcp) {
            this.ch = ch;
            this.pipe = null;
            this.tcp = tcp;
        }

        Listener(WinPipe.Listener pipe) {
            this.ch = null;
            this.pipe = pipe;
            this.tcp = false;
        }
    }

    // ------------------------------------------------------------ server

    static final class Server {
        final Selector sel;
        final List<Listener> listeners = new ArrayList<>();
        final List<Client> clients = new ArrayList<>();
        String socketPath = "";
        final ByteBuffer rbuf = ByteBuffer.allocate(16384);

        Server() {
            try {
                sel = Selector.open();
            } catch (IOException e) {
                throw new VErr("Sys");
            }
        }

        void listenUnix(String path) {
            if (Sys.IS_WINDOWS) {
                if (path.length() >= 511) throw new VErr("NameTooLong");
                WinPipe.Listener pl = WinPipe.Listener.bind(path);
                try {
                    Listener l = new Listener(pl);
                    l.key = pl.source.register(sel, SelectionKey.OP_READ, l);
                    listeners.add(l);
                } catch (IOException e) {
                    pl.close();
                    throw new VErr("Listen");
                }
                return;
            }
            try {
                SocketChannel probe = Proto.connect(path);
                try { probe.close(); } catch (IOException e) { /* ignore */ }
                throw new VErr("AlreadyRunning");
            } catch (VErr e) {
                if (e.name.equals("AlreadyRunning")) throw e;
            }
            if (path.length() >= 511) throw new VErr("NameTooLong");
            Sys.unlink(path);
            int slash = path.lastIndexOf('/');
            if (slash >= 0) Sys.mkdirp(path.substring(0, slash));
            UnixDomainSocketAddress sa = Proto.unixAddr(path);
            ServerSocketChannel ch;
            try {
                ch = ServerSocketChannel.open(StandardProtocolFamily.UNIX);
            } catch (IOException e) {
                throw new VErr("Socket");
            }
            try {
                ch.bind(sa, 16);
            } catch (IOException e) {
                try { ch.close(); } catch (IOException x) { /* ignore */ }
                throw new VErr("Bind");
            }
            Native.chmod(path, 0600);
            addListener(ch, false);
            socketPath = path;
        }

        static boolean numericHost(String h) {
            if (h.matches("[0-9]{1,3}(\\.[0-9]{1,3}){3}")) {
                for (String p : h.split("\\.")) if (Integer.parseInt(p) > 255) return false;
                return true;
            }
            return h.indexOf(':') >= 0 && h.matches("[0-9A-Fa-f:.%a-zA-Z]+");
        }

        void listenTcp(String addr) {
            String host = addr;
            String port = "7788";
            int colon = addr.lastIndexOf(':');
            if (colon >= 0) {
                host = addr.substring(0, colon);
                port = addr.substring(colon + 1);
            }
            host = Sys.trim(host, "[]");
            if (host.length() >= 256 || port.length() >= 16) throw new VErr("NameTooLong");
            int p = Proto.resolvePort(port);
            if (p < 0 || !numericHost(host)) throw new VErr("Resolve");
            InetAddress ia;
            try {
                ia = InetAddress.getByName(host);
            } catch (IOException e) {
                throw new VErr("Resolve");
            }
            ServerSocketChannel ch;
            try {
                ch = ServerSocketChannel.open();
            } catch (IOException e) {
                throw new VErr("Socket");
            }
            try {
                ch.setOption(StandardSocketOptions.SO_REUSEADDR, true);
                ch.bind(new InetSocketAddress(ia, p), 16);
            } catch (IOException e) {
                try { ch.close(); } catch (IOException x) { /* ignore */ }
                throw new VErr("Bind");
            }
            addListener(ch, true);
        }

        void addListener(ServerSocketChannel ch, boolean tcp) {
            try {
                ch.configureBlocking(false);
                Listener l = new Listener(ch, tcp);
                l.key = ch.register(sel, SelectionKey.OP_ACCEPT, l);
                listeners.add(l);
            } catch (IOException e) {
                throw new VErr("Listen");
            }
        }

        void deinit() {
            for (Listener l : listeners) {
                if (l.pipe != null) l.pipe.close();
                else if (l.ch != null) try { l.ch.close(); } catch (IOException e) { /* ignore */ }
            }
            for (Client c : clients) freeClient(c);
            clients.clear();
            if (!socketPath.isEmpty()) Sys.unlink(socketPath);
            try { sel.close(); } catch (IOException e) { /* ignore */ }
        }

        void freeClient(Client c) {
            if (c.key != null) c.key.cancel();
            try { c.ch.close(); } catch (IOException e) { /* ignore */ }
        }

        void accept(Listener l) {
            if (l.pipe != null) {
                while (true) {
                    SocketChannel ch = l.pipe.accept();
                    if (ch == null) return;
                    addClient(ch, false, Sys.monoNs());
                }
            }
            while (true) {
                SocketChannel ch;
                try {
                    ch = l.ch.accept();
                } catch (IOException e) {
                    return;
                }
                if (ch == null) return;
                addClient(ch, l.tcp, Sys.monoNs());
            }
        }

        /** Serve a new connection; evict the longest-idle unsubscribed client when full. */
        boolean addClient(SocketChannel ch, boolean tcp, long now) {
            reap();
            if (clients.size() >= MAX_CLIENTS) {
                int victim = oldestIdle();
                if (victim < 0) {
                    try { ch.close(); } catch (IOException e) { /* ignore */ }
                    return false;
                }
                Client c = swapRemove(victim);
                freeClient(c);
            }
            Client c = new Client(ch, tcp, now);
            try {
                ch.configureBlocking(false);
                c.key = ch.register(sel, SelectionKey.OP_READ, c);
            } catch (IOException e) {
                try { ch.close(); } catch (IOException x) { /* ignore */ }
                return false;
            }
            clients.add(c);
            return true;
        }

        Client swapRemove(int i) {
            Client c = clients.get(i);
            int last = clients.size() - 1;
            clients.set(i, clients.get(last));
            clients.remove(last);
            return c;
        }

        int oldestIdle() {
            int best = -1;
            for (int i = 0; i < clients.size(); i++) {
                Client c = clients.get(i);
                if (c.subscribed) continue;
                if (best < 0 || c.activeNs < clients.get(best).activeNs) best = i;
            }
            return best;
        }

        void sweepIdle(long now) {
            for (Client c : clients) if (!c.subscribed && Sys.satSubU(now, c.activeNs) >= IDLE_NS) c.dead = true;
        }

        static void flushClient(Client c) {
            while (c.pending() > 0) {
                int n;
                try {
                    n = c.ch.write(ByteBuffer.wrap(c.out.a, c.outPos, c.pending()));
                } catch (IOException e) {
                    c.dead = true;
                    return;
                }
                if (n == 0) break;
                c.activeNs = Sys.monoNs();
                c.outPos += n;
            }
            if (c.outPos == c.out.n) {
                c.out.clear();
                c.outPos = 0;
            } else if (c.outPos >= 1 << 20) {
                c.out.dropFront(c.outPos);
                c.outPos = 0;
            }
            if (c.pending() > MAX_OUT_HARD) c.dead = true;
        }

        void readInput(Client c) {
            while (c.pending() <= MAX_OUT && c.in.n < 4 + MAX_REQ) {
                int room = Math.min(rbuf.capacity(), 4 + MAX_REQ - c.in.n);
                rbuf.clear().limit(room);
                int n;
                try {
                    n = c.ch.read(rbuf);
                } catch (IOException e) {
                    c.dead = true;
                    return;
                }
                if (n < 0) {
                    c.dead = true;
                    return;
                }
                if (n == 0) break;
                c.in.bytes(rbuf.array(), 0, n);
                if (c.in.n >= 4) {
                    long len = Codec.le32(c.in.a, 0) & 0xffffffffL;
                    if (len == 0 || len > MAX_REQ) {
                        c.dead = true;
                        return;
                    }
                    if (c.in.n >= 4 + len) break;
                }
            }
        }

        /** The next complete request if the client may be answered now: {ty, off, len, size} or null. */
        static int[] nextFrame(Client c) {
            if (c.dead || c.pending() > MAX_OUT || c.in.n < 4) return null;
            long len = Codec.le32(c.in.a, 0) & 0xffffffffL;
            if (len == 0 || len > MAX_REQ) {
                c.dead = true;
                return null;
            }
            if (c.in.n < 4 + len) return null;
            return new int[] {c.in.a[4] & 0xff, 5, (int) len - 1, 4 + (int) len};
        }

        static void consume(Client c, int[] f) {
            c.in.dropFront(f[3]);
            c.activeNs = Sys.monoNs();
        }

        void reap() {
            int i = 0;
            while (i < clients.size()) {
                Client c = clients.get(i);
                if (c.dead) {
                    swapRemove(i);
                    freeClient(c);
                } else i++;
            }
        }
    }

    // ------------------------------------------------------------ daemon

    final Config cfg;
    final Series.Registry reg = new Series.Registry();
    Db db;
    Collector col;
    final Series.Sample sample = new Series.Sample();
    final Server server = new Server();
    final Codec.Buf info = new Codec.Buf(1024);
    Jobs.Tracker jobs;
    Plug plug;
    String host;
    java.nio.channels.FileChannel lockCh;
    java.nio.channels.FileLock lockObj;
    long lastInfoNs = 0;
    long ticks = 0;
    long sampleNsTotal = 0;
    final List<String> pendingListen = new ArrayList<>();
    long lastListenTryNs = 0;
    final Procs.Scanner procs = new Procs.Scanner();
    long procsUntilNs = 0;
    Procs.PowerMean procsW = new Procs.PowerMean();

    Daemon(Config cfg) {
        this.cfg = cfg;
        host = Sys.hostname();
        Sys.mkdirp(cfg.dataDir);
        String lp = cfg.dataDir + "/lock";
        if (lp.length() >= 1023) throw new VErr("NameTooLong");
        if (Sys.IS_WINDOWS) {
            try {
                lockCh = java.nio.channels.FileChannel.open(java.nio.file.Path.of(lp),
                        java.nio.file.StandardOpenOption.READ,
                        java.nio.file.StandardOpenOption.WRITE,
                        java.nio.file.StandardOpenOption.CREATE);
                lockObj = lockCh.tryLock();
            } catch (java.nio.file.AccessDeniedException e) {
                throw new VErr("Access");
            } catch (java.nio.channels.OverlappingFileLockException e) {
                lockObj = null;
            } catch (IOException e) {
                throw new VErr("Sys");
            }
            if (lockObj == null) {
                if (lockCh != null) try { lockCh.close(); } catch (IOException e) { /* ignore */ }
                lockCh = null;
                throw new VErr("AlreadyRunning");
            }
        } else {
            int fd = Native.open(lp, Native.O_RDWR | Native.O_CREAT, 0600);
            if (fd < 0) throw new VErr(Sys.exists(lp) ? "Access" : "NotFound");
            lockFd = fd;
            if (Native.flock(fd, Native.LOCK_EX | Native.LOCK_NB) != 0) throw new VErr("AlreadyRunning");
        }
        db = new Db(cfg.dataDir, cfg.tiers, reg);
        db.syncEveryNs = cfg.fsyncSeconds * 1_000_000_000L;
        col = Collector.create(reg);
        if (!cfg.plug.url.isEmpty()) {
            try {
                plug = new Plug(cfg.plug, reg);
            } catch (VErr e) {
                plug = null;
            }
        }
        if (cfg.jobs) jobs = new Jobs.Tracker(cfg, col);
    }

    int lockFd = -1;

    void deinit() {
        db.close();
        if (jobs != null) jobs.close();
        server.deinit();
        col.close();
        db.deinit();
        if (lockObj != null) try { lockObj.release(); } catch (IOException e) { /* ignore */ }
        if (lockCh != null) try { lockCh.close(); } catch (IOException e) { /* ignore */ }
        if (lockFd >= 0) Native.close(lockFd);
    }

    void buildInfo() {
        info.clear();
        info.str8("host=" + host + "\nversion=" + VERSION_STRING + "\nproto=" + Proto.VERSION + "\ninterval=" + cfg.interval + "\nsource=daemon\n");
        col.info(info);
        if (cfg.pricePerKwh != null) info.str8("price_per_kwh=" + ZigFmt.fmt(cfg.pricePerKwh) + "\ncurrency=" + cfg.currency + "\n");
        info.str8("baseline_watts=" + ZigFmt.fmt(cfg.baselineWatts) + "\npsu_efficiency=" + ZigFmt.fmt(cfg.psuEfficiency) + "\n");
        info.str8(jobs != null ? "jobs=1\n" : "jobs=0\n");
        info.str8("procs=" + procs.keysText() + "\n");
    }

    void run() {
        long now = Sys.now();
        db.recover(now);
        try {
            server.listenUnix(cfg.socket);
        } catch (VErr e) {
            Sys.eprint("vitals: cannot listen on " + cfg.socket + ": " + e.name + "\n");
            if (e.name.equals("AlreadyRunning")) throw e;
        }
        for (String addr : cfg.listen) {
            try {
                server.listenTcp(addr);
            } catch (VErr e) {
                Sys.eprint("vitals: cannot listen on " + addr + ": " + e.name + "; retrying every 30 s\n");
                pendingListen.add(addr);
            }
        }
        lastListenTryNs = Sys.monoNs();
        sample.reset(reg.count(), now);
        col.sample(sample);
        buildInfo();
        lastInfoNs = Sys.monoNs();
        long ivNs = cfg.interval * 1_000_000_000L;
        long nextNs = Math.floorDiv(Sys.nowNs(), ivNs) * ivNs + ivNs;
        while (!stopping()) {
            long waitNs = nextNs - Sys.nowNs();
            if (waitNs <= 0) {
                long t = Math.floorDiv(nextNs, 1_000_000_000L);
                try {
                    tick(t);
                } catch (VErr e) {
                    Sys.eprint("vitals: tick failed: " + e.name + "\n");
                }
                nextNs += ivNs;
                long behind = Sys.nowNs() - nextNs;
                if (behind > 0) nextNs += Math.floorDiv(behind, ivNs) * ivNs + ivNs;
                continue;
            }
            for (Client c : server.clients) {
                if (c.key == null || !c.key.isValid()) continue;
                int ev = c.pending() > MAX_OUT ? 0 : SelectionKey.OP_READ;
                if (c.pending() > 0) ev |= SelectionKey.OP_WRITE;
                c.key.interestOps(ev);
            }
            long ms = Math.min(Math.floorDiv(waitNs, 1_000_000L) + 1, 1000);
            int n;
            try {
                n = server.sel.select(ms);
            } catch (IOException e) {
                n = 0;
            }
            server.sweepIdle(Sys.monoNs());
            if (n <= 0) {
                server.sel.selectedKeys().clear();
                server.reap();
                continue;
            }
            List<Listener> ready = new ArrayList<>();
            List<Client> snapshot = new ArrayList<>(server.clients);
            for (Client c : snapshot) {
                SelectionKey k = c.key;
                if (k == null || !server.sel.selectedKeys().contains(k)) continue;
                int ro;
                try {
                    ro = k.readyOps();
                } catch (CancelledKeyException e) {
                    continue;
                }
                if ((ro & SelectionKey.OP_READ) != 0) readClient(c);
                if ((ro & SelectionKey.OP_WRITE) != 0) {
                    Server.flushClient(c);
                    answer(c);
                }
            }
            for (Listener l : server.listeners) if (server.sel.selectedKeys().contains(l.key)) ready.add(l);
            server.sel.selectedKeys().clear();
            server.reap();
            for (Listener l : ready) server.accept(l);
        }
        db.sync();
    }

    void retryListeners() {
        int i = 0;
        while (i < pendingListen.size()) {
            String addr = pendingListen.get(i);
            try {
                server.listenTcp(addr);
                Sys.eprint("vitals: now listening on " + addr + "\n");
                pendingListen.set(i, pendingListen.get(pendingListen.size() - 1));
                pendingListen.remove(pendingListen.size() - 1);
            } catch (VErr e) {
                i++;
            }
        }
    }

    void tick(long t) {
        long t0 = Sys.monoNs();
        sample.reset(reg.count(), t);
        col.sample(sample);
        if (plug != null) plug.sample(sample);
        if (jobs != null) {
            try {
                jobs.tick(t, col);
            } catch (VErr e) {
                Sys.eprint("vitals: jobs: " + e.name + "\n");
            }
        }
        if (Sys.monoNs() < procsUntilNs) {
            procsW.add(cpuWatts());
            if (procs.due(Sys.monoNs(), 100_000_000L)) procs.scan(Sys.monoNs(), procsW.take(cpuWatts()));
        }
        if (Sys.monoNs() >= procsUntilNs && procs.lastNs != 0) {
            procs.reset();
            procsW = new Procs.PowerMean();
        }
        db.append(t, sample.vals, sample.n);
        sampleNsTotal += Sys.monoNs() - t0;
        ticks++;
        if (!pendingListen.isEmpty() && Sys.monoNs() - lastListenTryNs >= 30_000_000_000L) {
            lastListenTryNs = Sys.monoNs();
            retryListeners();
        }
        if (Sys.monoNs() - lastInfoNs > 60_000_000_000L) {
            try {
                buildInfo();
            } catch (VErr e) { /* keep the old one */ }
            lastInfoNs = Sys.monoNs();
        }
        for (Client c : server.clients) {
            if (!c.subscribed || c.dead) continue;
            if (c.pending() > MAX_OUT) {
                c.dead = true;
                continue;
            }
            if (c.dirGen != reg.generation) {
                writeDirectory(c.out);
                c.dirGen = reg.generation;
            }
            writeLive(c.out);
            Server.flushClient(c);
        }
        server.reap();
    }

    /** CPU package power for the per-process energy estimate, NaN when unknown. */
    double cpuWatts() {
        for (String name : new String[] {"p.pkg", "p.apu.cpu"}) {
            int id = reg.find(name);
            if (id < 0) continue;
            long v = sample.get(id);
            if (v == Codec.MISSING) continue;
            return (double) v / (double) reg.get(id).scale();
        }
        return Double.NaN;
    }

    void answerProcs(Client c, byte[] d, int off, int len) {
        Codec.Reader r = new Codec.Reader(d, off, len);
        int kraw;
        try {
            kraw = r.byte_();
        } catch (VErr e) {
            kraw = 0;
        }
        int n;
        try {
            n = r.u16();
        } catch (VErr e) {
            n = 20;
        }
        int key = kraw;
        if (kraw >= Procs.KEY_NAMES.length || !procs.keys()[kraw]) key = 0; // cpu
        long now = Sys.monoNs();
        if (key == Procs.Key.NET.ordinal()) procs.wantNet(now);
        if (now >= procsUntilNs || procs.lastNs == 0) {
            procs.reset();
            procsW = new Procs.PowerMean();
            procs.scan(now, cpuWatts());
        } else if (procs.due(now, 0)) {
            procs.scan(now, procsW.take(cpuWatts()));
        }
        procsUntilNs = Sys.monoNs() + 10_000_000_000L;
        boolean args = cfg.procArgs.equals("all") ? true : cfg.procArgs.equals("none") ? false : !c.tcp;
        int at = Proto.begin(c.out, Proto.RESP_PROCS);
        procs.write(c.out, new Procs.Opts(Procs.Key.values()[key], Math.max(n, 1), args));
        Proto.end(c.out, at);
    }

    void writeDirectory(Codec.Buf b) {
        int at = Proto.begin(b, Proto.RESP_DIRECTORY);
        b.u32(reg.generation);
        b.u16(reg.count());
        for (Series.Def s : reg.list) {
            Proto.str16(b, s.name());
            b.u32(s.scale());
        }
        Proto.end(b, at);
    }

    void writeLive(Codec.Buf b) {
        int at = Proto.begin(b, Proto.RESP_LIVE);
        b.i64(sample.t);
        b.u16(sample.n);
        for (int i = 0; i < sample.n; i++) {
            long v = sample.vals[i];
            b.i32(v == Codec.MISSING ? Proto.NONE : Proto.clamp32(v));
        }
        Proto.end(b, at);
    }

    void readClient(Client c) {
        while (!c.dead) {
            int before = c.in.n;
            server.readInput(c);
            answer(c);
            if (c.in.n == before || c.pending() > MAX_OUT) break;
        }
    }

    void answer(Client c) {
        int[] f;
        while ((f = Server.nextFrame(c)) != null) {
            int mark = c.out.n;
            try {
                handle(c, f[0], c.in.a, f[1], f[2]);
            } catch (VErr e) {
                c.out.n = Math.max(c.out.n, mark);
                sendError(c, e.name);
            } catch (OutOfMemoryError e) {
                sendError(c, "OutOfMemory");
            }
            Server.consume(c, f);
        }
        Server.flushClient(c);
    }

    void sendError(Client c, String msg) {
        int at = Proto.begin(c.out, Proto.RESP_ERR);
        c.out.str8(msg);
        Proto.end(c.out, at);
    }

    void handle(Client c, int ty, byte[] d, int off, int len) {
        switch (ty) {
            case Proto.REQ_INFO -> {
                int at = Proto.begin(c.out, Proto.RESP_INFO);
                c.out.bytes(info.a, 0, info.n);
                Proto.end(c.out, at);
            }
            case Proto.REQ_SUBSCRIBE -> {
                c.subscribed = true;
                writeDirectory(c.out);
                c.dirGen = reg.generation;
                if (sample.t != 0) writeLive(c.out);
            }
            case Proto.REQ_QUERY -> {
                Codec.Reader r = new Codec.Reader(d, off, len);
                long start = r.i64();
                long stop = r.i64();
                long step = Math.max(r.u32(), 1);
                int n = r.u16();
                List<String> names = new ArrayList<>(n);
                for (int i = 0; i < n; i++) names.add(Proto.readStr16(r));
                Proto.checkQuery(start, stop, step, names);
                Store.Result res = db.query(names, start, stop, step);
                Proto.encodeResult(c.out, res);
            }
            case Proto.REQ_JOBS -> {
                Codec.Reader r = new Codec.Reader(d, off, len);
                long since;
                try {
                    since = r.i64();
                } catch (VErr e) {
                    since = 0;
                }
                int at = Proto.begin(c.out, Proto.RESP_JOBS);
                if (jobs != null) jobs.writeJson(c.out, since);
                else c.out.str8("{\"live\":[],\"done\":[]}");
                Proto.end(c.out, at);
            }
            case Proto.REQ_JOB_SERIES -> {
                Codec.Reader r = new Codec.Reader(d, off, len);
                String key = Proto.readStr16(r);
                if (jobs == null) throw new VErr("NoJobs");
                Store.Result res = jobs.series(key);
                Proto.encodeResult(c.out, res);
            }
            case Proto.REQ_PROCS -> answerProcs(c, d, off, len);
            case Proto.REQ_SENSORS -> {
                int at = Proto.begin(c.out, Proto.RESP_SENSORS);
                c.out.str8("t=" + sample.t + "\n\n");
                col.sensorList(c.out, sample);
                Proto.end(c.out, at);
            }
            default -> throw new VErr("UnknownRequest");
        }
    }

    // ------------------------------------------------------------ main

    public static void main(Config cfg) {
        CountDownLatch done = new CountDownLatch(1);
        Thread hook = new Thread(() -> {
            stopFlag = true;
            try {
                done.await(10, java.util.concurrent.TimeUnit.SECONDS);
            } catch (InterruptedException e) { /* exit */ }
        }, "vitals-stop");
        Runtime.getRuntime().addShutdownHook(hook);
        Daemon d;
        try {
            d = new Daemon(cfg);
        } catch (VErr e) {
            if (e.name.equals("AlreadyRunning")) Sys.eprint("vitals: another daemon already uses " + cfg.dataDir + "\n");
            done.countDown();
            throw e;
        }
        try {
            Sys.eprint("vitals: daemon on " + d.host + ": " + d.reg.count() + " series, data in " + cfg.dataDir + ", socket " + cfg.socket + "\n");
            d.run();
            Sys.eprint("vitals: stopping after " + d.ticks + " samples (avg " + (d.ticks > 0 ? d.sampleNsTotal / d.ticks / 1000 : 0) + " us/sample)\n");
        } finally {
            d.deinit();
            done.countDown();
        }
    }
}
