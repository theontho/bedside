// tui.zig: signals, dump mode (`--dump WxH`) and Main.
//
// Signals: .NET owns the process's signal handlers, so the TUI registers
// PosixSignalRegistration handlers (they run on a runtime thread, not in
// signal context): WINCH, TERM, INT, HUP and QUIT set the quit flag (except
// WINCH) and write to the wake pipe, as Zig's handlers do. ^Z (TSTP) gives
// the terminal back and stops the process with SIGSTOP (the runtime keeps
// SIGTSTP's handler, so it cannot re-raise it with the default action);
// CONT takes the terminal again. Zig also restores the terminal on SEGV,
// BUS, ILL, FPE and ABRT; .NET cannot handle those signals (a managed
// exception in the TUI still restores it through Run's finally and
// EmergencyRestore).
using System;
using System.Runtime.InteropServices;
using System.Text;
using St = Vitals.Term.Style;
using ZF = Vitals.Z;
using PBox = Vitals.Panels;
using FleetM = Vitals.Fleet;

namespace Vitals;

public static unsafe partial class Tui
{
    public static volatile bool QuitFlag;
    static volatile int WakeFd = -1;
    /// the terminal set up by Run (restored by the signal and exit paths)
    static volatile Term? ActiveTerm;
    /// set on SIGCONT: repaint every cell
    static volatile bool RedrawAll;
    /// Term state is touched by the main loop and the signal thread.
    static readonly object termLock = new();
    static PosixSignalRegistration[] regs = Array.Empty<PosixSignalRegistration>();

    static void Wake()
    {
        int fd = WakeFd;
        if (fd < 0) return;
        byte x = (byte)'x';
        Libc.write(fd, &x, 1);
    }

    static void OnWinch(PosixSignalContext ctx)
    {
        ctx.Cancel = true;
        if (ctx.Signal != PosixSignal.SIGWINCH) QuitFlag = true; // TERM, INT, HUP, QUIT
        Wake();
    }

    /// ^Z: give the terminal back (mouse reporting off, main screen, the
    /// saved mode), stop, and take it again on fg.
    static void OnTstp(PosixSignalContext ctx)
    {
        ctx.Cancel = true;
        lock (termLock) ActiveTerm?.Leave();
        Libc.kill(Libc.getpid(), Libc.SIGSTOP); // stops here until fg
        Retake();
    }

    /// fg (also a SIGCONT after an outside SIGSTOP): repaint, and take the
    /// terminal again if it was given back.
    static void OnCont(PosixSignalContext ctx)
    {
        ctx.Cancel = true;
        Retake();
    }

    static void Retake()
    {
        lock (termLock)
        {
            if (ActiveTerm is Term t && !t.Active) t.EnterTty(Libc.isatty(t.FdOut) != 0);
        }
        RedrawAll = true;
        Wake();
    }

    /// Leave the TUI's terminal modes (mouse reporting first) from a signal
    /// or crash path; nothing when the TUI is not running.
    public static void EmergencyRestore()
    {
        lock (termLock) ActiveTerm?.Leave();
    }

    static void InstallSignals()
    {
        if (OperatingSystem.IsWindows()) return;
        regs = new[]
        {
            PosixSignalRegistration.Create(PosixSignal.SIGWINCH, OnWinch),
            PosixSignalRegistration.Create(PosixSignal.SIGTERM, OnWinch),
            PosixSignalRegistration.Create(PosixSignal.SIGINT, OnWinch),
            PosixSignalRegistration.Create(PosixSignal.SIGHUP, OnWinch),
            PosixSignalRegistration.Create(PosixSignal.SIGQUIT, OnWinch),
            PosixSignalRegistration.Create(PosixSignal.SIGTSTP, OnTstp),
            PosixSignalRegistration.Create(PosixSignal.SIGCONT, OnCont),
        };
    }

    static void UninstallSignals()
    {
        foreach (var r in regs) r.Dispose();
        regs = Array.Empty<PosixSignalRegistration>();
        WakeFd = -1;
    }

    /// Render frames as plain text (testing/screenshots): `vitals --dump 120x40`.
    static void Dump(App app, string spec, int frames)
    {
        if (ParseDumpSize(spec) is not var (w, h)) throw new ZErr("BadSize");
        app.Scr.Resize(w, h);
        if (!app.ShowFleet) app.ConnectHost();
        var output = new Out();
        try
        {
            for (int fi = 0; fi < frames; fi++)
            {
                // fleet: one live frame from every host, at most 3 s
                if (app.ShowFleet && app.Fleet is FleetM f) f.Gather(3000);
                // gather ~2 samples
                ulong until = Sys.MonoNs() + 2500UL * 1_000_000;
                while (!app.ShowFleet && Sys.MonoNs() < until)
                {
                    if (app.Local != null)
                    {
                        app.LocalSampleNow();
                        Sys.SleepMs((ulong)app.IntervalS * 1000);
                    }
                    else if (app.Conn is Proto.Conn cn)
                    {
                        if (app.ShowJobs) app.Jobs.MaybeRequest(cn);
                        try { cn.Fill(200); } catch (ZErr) { }
                        app.DrainFrames();
                    }
                    else Sys.SleepMs(50); // no daemon: wait out the window, do not spin
                }
                if (app.Mode != Mode.Live)
                {
                    app.RefreshZoomNow();
                    if (app.Conn is Proto.Conn cn)
                    {
                        ulong tEnd = Sys.MonoNs() + 3000UL * 1_000_000;
                        while (app.Z.N == 0 && Sys.MonoNs() < tEnd)
                        {
                            try { cn.Fill(200); } catch (ZErr) { }
                            app.DrainFrames();
                        }
                    }
                }
                app.Draw();
                // --scroll N: card rows (fleet) or page rows (host view) scrolled
                if (DumpScroll > 0)
                {
                    if (app.ShowFleet)
                    {
                        if (app.Fleet is FleetM f2) f2.Scroll = DumpScroll;
                    }
                    else app.Vscroll = DumpScroll;
                    app.Draw();
                }
                // --keys: keys pressed before the screenshot (o, sort keys, arrows,
                // mouse reports such as "\e[<65;10;5M" for a wheel step down)
                if (DumpKeys is string ksS)
                {
                    byte[] ks = B.ToBytes(ksS);
                    int i = 0;
                    while (i < ks.Length)
                    {
                        int n = ParseKey(ks.AsSpan(i)).Len;
                        app.OnKeys(ks.AsSpan(i, n));
                        app.Draw();
                        i += n;
                    }
                }
                // the process and sensors boxes ask once they are on screen
                if (!app.ShowFleet && !app.ShowJobs && (app.Pv.WantProcs || app.Pv.WantSensors))
                {
                    if (app.Local != null)
                    {
                        app.LocalPanelsNow();
                        if (app.Pv.WantProcs)
                        {
                            Sys.SleepMs(1000); // a second scan: rates
                            app.LocalPanelsNow();
                        }
                    }
                    else if (app.Conn is Proto.Conn cn)
                    {
                        app.Pv.MaybeRequest(cn, app.Info, app.IntervalS);
                        ulong tEnd = Sys.MonoNs() + 4000UL * 1_000_000;
                        while (Sys.MonoNs() < tEnd && ((app.Pv.WantProcs && PBox.SupportsProcs(app.Info) && (!app.Pv.HaveProcs || app.Pv.Hdr.Window == 0)) ||
                                                       (app.Pv.WantSensors && PBox.SupportsSensors(app.Info) && !app.Pv.HaveSensors)))
                        {
                            bool alive;
                            try { alive = cn.Fill(200); } catch (ZErr) { alive = true; } // timeout: keep waiting
                            if (!alive) break;
                            app.DrainFrames();
                            app.Pv.MaybeRequest(cn, app.Info, app.IntervalS); // rates: a second answer
                        }
                    }
                    app.Draw();
                }
                var line = new StringBuilder(w * 8);
                var sg = new byte[64];
                for (int y = 0; y < h; y++)
                {
                    line.Clear();
                    ulong? cur = null;
                    for (int xx = 0; xx < w; xx++)
                    {
                        var cell = app.Scr.Back[y * w + xx];
                        if (DumpAnsi && (cur == null || cur.Value != cell.St.Bits()))
                        {
                            int n = 0;
                            Term.Screen.Sgr(sg, ref n, cell.St);
                            for (int k = 0; k < n; k++) line.Append((char)sg[k]);
                            cur = cell.St.Bits();
                        }
                        line.Append(Utf8Encode(cell.Ch));
                    }
                    if (DumpAnsi)
                    {
                        line.Append("\x1b[0m");
                        output.Write(line.ToString());
                    }
                    else output.Write(B.TrimRight(line.ToString(), " "));
                    output.Write("\n");
                }
                output.Write("----\n");
            }
        }
        finally { output.Flush(); }
    }

    public static void Main(Config cfg, string? hostArg)
    {
        Term.ColorMode_ = DumpAnsi ? Term.ColorMode.Truecolor : Term.DetectColorMode();
        var app = new App(cfg);
        app.Style = cfg.Style == "classic" ? Style_.Classic : Style_.Btop;
        app.T.Mouse = cfg.Mouse && !NoMouse;
        app.MemSplit = cfg.MemGraphs == "split";
        app.CacheTtl = cfg.CacheTtl;
        Btheme.Load(cfg.BtopTheme);
        app.NetSync = Btheme.Opts_.NetSync;
        if (StyleOverride is string st) app.Style = st == "classic" ? Style_.Classic : Style_.Btop;
        try
        {
            app.Hosts.Add(new Config.Host("local", cfg.Socket));
            // a hosts entry for this machine (its tailnet address) would be a second
            // tab of the same host: the local socket already is it
            string? selfName = null;
            foreach (var h in cfg.Hosts)
            {
                if (Sys.IsLocalAddr(h.Addr))
                {
                    selfName = h.Name;
                    continue;
                }
                app.Hosts.Add(h);
            }
            if (hostArg is string ha)
            {
                bool found = selfName != null && selfName == ha;
                for (int i = 0; i < app.Hosts.Count; i++)
                {
                    if (app.Hosts[i].Name == ha)
                    {
                        app.HostI = i;
                        found = true;
                    }
                }
                if (!found)
                {
                    app.Hosts.Add(new Config.Host(ha, ha));
                    app.HostI = app.Hosts.Count - 1;
                }
            }
            if (FleetStart) app.ToggleFleet();
            if (DumpSpec is string spec)
            {
                if (DumpZoom > 0) app.Mode = ZoomMode(DumpZoom) ?? Mode.Mo1;
                if (DumpJobs) app.ShowJobs = true;
                Dump(app, spec, 1);
                return;
            }
            ulong t0 = Sys.MonoNs();
            app.Run();
            if (Sys.Getenv("VITALS_STATS") != null)
            {
                byte* ru = stackalloc byte[256];
                new Span<byte>(ru, 256).Clear();
                Libc.getrusage(0, ru);
                // struct rusage: two timevals (16 bytes each on 64-bit macOS and
                // Linux; usec read as 32 bits works on both), then ru_maxrss
                long cpuUs = (*(long*)ru + *(long*)(ru + 16)) * 1000000 + *(int*)(ru + 8) + *(int*)(ru + 24);
                double wallS = (double)(Sys.MonoNs() - t0) / 1e9;
                long maxrss = *(long*)(ru + 32);
                long rssKib = Sys.IsMacos ? ZF.DivFloor(maxrss, 1024) : maxrss;
                Sys.Eprint("tui: " + ZF.D(wallS, 1) + "s wall, " + ZF.D(ZF.DivFloor(cpuUs, 1000)) + " ms CPU (" + ZF.D((double)cpuUs / 1e4 / wallS, 3) +
                    "% of a core), max RSS " + ZF.D(rssKib) + " KiB, " + ZF.D(app.Frames) + " frames, " + ZF.D(app.BytesOut) + " bytes out\n");
            }
        }
        finally
        {
            app.Close();
        }
    }

    public static string? DumpSpec = null;
    public static byte DumpZoom = 0;
    public static bool DumpJobs = false;
    /// --keys STR: keys applied before a --dump screenshot ("\e[B" style
    /// escapes are given literally by the shell)
    public static string? DumpKeys = null;
    /// --scroll N: a --dump screenshot scrolled N card rows (fleet view) or N
    /// rows (a host view page taller than the window)
    public static int DumpScroll = 0;
    /// --no-mouse or config `mouse = false`: no mouse reporting (the terminal
    /// keeps its own selection and wheel scrollback)
    public static bool NoMouse = false;
    /// --dump-ansi: the dump keeps its colours (truecolor SGR per style change)
    public static bool DumpAnsi = false;
    public static string? StyleOverride = null;
    /// --fleet: start in the fleet view
    public static bool FleetStart = false;

    public sealed partial class App
    {
        // entry points for Dump (Zig calls the private fns from the same file)
        internal void LocalSampleNow() => LocalSample();
        internal void LocalPanelsNow() => LocalPanels();
        internal void RefreshZoomNow() => RefreshZoom(GraphWidth());

        /// Release connections and the local collector (Zig's deferred deinit).
        public void Close()
        {
            for (int i = 0; i < MaxCached; i++) FreeCached(i);
            StopLocal();
            Conn?.Dispose();
            Conn = null;
            Fleet?.Dispose();
            Fleet = null;
            if (Wake[0] >= 0) Sys.Close(Wake[0]);
            if (Wake[1] >= 0) Sys.Close(Wake[1]);
            Wake[0] = Wake[1] = -1;
        }
    }
}
