//! `bedside` TUI: the btop-style view (see `btop/`) with history zoom and
//! scrollback from the daemon's rollups, host switching with a
//! per-host cache, a fleet view of every host and a power/cost line. Falls
//! back to sampling locally when no daemon runs on the local socket, and
//! reconnects by itself when the daemon connection drops.
//!
//! Rendering allocates little: most text is formatted into fixed stack
//! buffers (`SBuf`), history lives in fixed rings, and the screen's cell
//! and output buffers change only on resize. Lists (the process rows, the
//! fleet's order) and names are built anew for each frame.
use crate::collect::Collector;
use crate::config::{Config, Host};
use crate::proto::{self, Conn, ConnError, Fill, resp};
use crate::series::{MISSING, Registry, Sample};
use crate::sys;
use crate::sys::{AsRawFd, LocalStream};
use std::borrow::Cow;
use std::cell::Cell;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::io::{self, Write as _};
use std::sync::atomic::Ordering;
use term::{Color, Screen, Style};

pub(crate) mod anon;
mod app;
mod conn;
mod draw;
#[cfg(test)]
mod fixtures;
mod fmt;
mod hostsview;
mod info;
mod keys;
mod model;
mod opener;
mod pattern;
mod procpage;
mod settings;
#[cfg(test)]
mod tests;
mod zoom;

pub mod btheme;
pub mod btop;
pub mod fleet;
pub mod graph;
pub mod input;
pub mod panels;
pub mod portsview;
pub mod storageview;
pub mod term;

pub use app::{ZOOM_LEVELS, dump_size, main};
use conn::*;
use draw::*;
use fmt::*;
use info::*;
use keys::*;
use model::*;
use opener::*;
pub use zoom::parse_at;
use zoom::*;

use input::{Act, Ev, GraphHover, GraphKind, GraphZones, Hint, Hits, Key, Mouse, Nav};

/// `--dump WxH [--ports]`: render one frame as text.
#[derive(Clone, Debug, Default)]
pub struct Dump {
    pub spec: String,
    /// --ports: the ports view
    pub ports: bool,
    /// --dump-ansi: keep the colours (truecolor SGR per style change).
    pub ansi: bool,
    /// --keys: key presses (and mouse reports) applied before the frame.
    pub keys: Option<Vec<u8>>,
    /// --scroll N: card rows in the fleet view, rows of a host view page.
    pub scroll: usize,
}

/// The label of the tailnet interface's traffic: "vpn" at privacy 2, which
/// hides interface names (and so the VPN product).
pub(crate) fn vpn_label(privacy: u8) -> &'static str {
    if privacy >= 2 { "vpn" } else { "tailscale" }
}

/// `real`, or "prefix N" when `privacy` is at least `level`.
pub(crate) fn masked<'a>(privacy: u8, level: u8, prefix: &str, n: usize, real: &'a str) -> Cow<'a, str> {
    if privacy < level { Cow::Borrowed(real) } else { Cow::Owned(format!("{prefix}{n}")) }
}

/// TUI options from the command line.
#[derive(Clone, Copy, Debug, Default)]
pub struct Opts {
    /// --fleet: start in the fleet view.
    pub fleet: bool,
    /// --at TIME: the history around then ([`parse_at`]).
    pub at: Option<(i64, bool)>,
    /// --zoom N: an index in the zoom levels (0: live).
    pub zoom: u8,
    /// --privacy 1|2 (p cycles it).
    pub privacy: u8,
    /// --no-mouse: no mouse reporting (config `mouse = false` too).
    pub no_mouse: bool,
}

const HIST: usize = 600;

const ZMAX: usize = 2048;

const MAX_GPUS: usize = 4;

const MAX_CACHED: usize = 10;

/// How long transient notices replace the bottom guide before auto-expiring.
pub(super) const NOTICE_TTL_NS: u64 = 5_000_000_000;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(super) enum StatusKind {
    #[default]
    None,
    /// Transient notice (auto-expires after `NOTICE_TTL_NS`, cleared by Esc).
    Notice,
    /// Transient zoom-history notice (also cleared on zoom or host change).
    ZoomNotice,
    /// Persistent connection/error status (never auto-expires or clears on Esc).
    Conn,
}

pub(crate) const BLOCKS: [char; 9] = [' ', '▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];

/// What fills the window.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(crate) enum View {
    /// the boxes of one host
    #[default]
    Host,
    /// `b`: its listening sockets
    Ports,
    /// `f`: every host at once
    Fleet,
}

/// What lies over the view and takes the keys; one at a time.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(crate) enum Overlay {
    #[default]
    None,
    /// `?`: help, live options and layout presets
    Help,
    /// the storage page (`S` in the help)
    Storage,
    /// the hosts settings page (`H` in the help or fleet view): disconnect/reconnect
    Hosts,
    /// the full-screen big-button touch menu (`≡ MENU` on a phone)
    Menu,
    /// `O`: threads, files and environment of a process (`State::proc_page`)
    Proc,
}

/// Top alert bar state (like `dev_bar`, explaining active warnings/errors).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum AlertBar {
    /// Show automatically when an active alert exists for the current view.
    #[default]
    Auto,
    /// Explicitly pinned to a host/alert (by clicking a warning badge or `!`).
    Pinned { host_idx: usize, alert_idx: usize },
    /// Dismissed (`Esc` or `×`) while the active alert fingerprint matches.
    Dismissed(u64),
}

/// Everything but the screen, so drawing can borrow state and screen apart.
pub(crate) struct State<'c> {
    cfg: &'c Config,
    dir: Dir,
    info: Info,
    phys_net_cache: std::cell::RefCell<PhysNetCache>,
    local: Option<Box<Local>>,
    conn: Option<Conn>,
    /// the current host's connection being opened, whether it is a retry,
    /// and where the history to fill in after it starts (`switch_state`)
    opener: Opener,
    opening: (bool, Option<i64>),
    /// written to when a connection is open, to wake the main loop
    wake: Option<LocalStream>,
    hosts: Vec<Host>,
    host_i: usize,
    h_cpu: Hist,
    h_gpu: [Hist; MAX_GPUS],
    h_watts: Hist,
    h_ram: Hist,
    h_rx: Hist,
    h_tx: Hist,
    tracks: Tracks,
    mode: Mode,
    offset: i64, // seconds back from now (scrollback)
    z: Box<Zoom>,
    z_dirty: bool,
    /// `z` is of another window than the one picked: its answer is on the
    /// way (`z_out` history queries are out)
    z_stale: bool,
    z_out: u32,
    paste: Paste,
    paste_ns: u64,
    /// the go-to-time prompt (`@`) while it is typed
    goto: Option<String>,
    z_last_ns: u64,
    /// the first time the host's history holds (the changes answer), and
    /// whether this connection asked for it
    hist_oldest: Option<i64>,
    /// the marks of the zoomed window
    marks: Vec<proto::marks::Mark>,
    /// recorded top-process snapshots of the zoomed window (`[top_procs]`, F-1)
    top_hist: Vec<proto::top_procs::TopSnapshot>,
    /// cached summary/aggregate/sortedness for `top_hist`
    top_hist_cache: panels::TopHistCache,
    /// `(start, end)` Unix seconds of the active zoom query
    z_req_window: (i64, i64),
    /// whether `top_procs` has already been requested for `z_req_window`
    top_hist_asked: bool,
    /// number of `top_procs` replies currently in flight
    top_hist_out: u32,
    hist_asked: bool,
    last_t: i64,
    status: String,
    status_kind: StatusKind,
    status_until_ns: u64,
    /// the connection's status as shown, and with the host's name masked
    /// (privacy 1 and 2)
    conn_status: [String; 2],
    view: View,
    overlay: Overlay,
    /// the listening sockets; their answers also feed the process detail
    /// card's ports line
    ports: portsview::View,
    /// reads the sockets here while no daemon runs
    ports_local: Option<crate::listening::Collector>,
    interval_s: u32,
    quit: bool,
    /// btop memory box: one graph per kind instead of the stacked one.
    mem_split: bool,
    /// btop net graph: one scale for download and upload ("sync").
    net_sync: bool,
    /// btop net box: pinned single interface (`i` cycles), or None for summed physical NICs.
    net_iface: Option<String>,
    /// btop disks box: mirrored Read/Write throughput graphs (`I` toggles).
    disk_io_mode: bool,
    /// the version and dev-build label in the help banner (sys::BUILD;
    /// tests set their own)
    build: crate::sys::Build,
    help_sel: usize,
    /// rows `help_sel` steps through, as last drawn: the options, and the
    /// keys where they scroll
    help_rows: usize,
    storage: storageview::View,
    /// monotonic tag for async storage load/apply requests (discards stale replies)
    storage_req_id: u64,
    /// background storage load/apply thread reply channel
    storage_pending: Option<settings::StoragePending>,
    hosts_view: hostsview::View,
    /// while `Overlay::Proc` shows it, and not after
    proc_page: Option<procpage::View>,
    menu_scroll: usize,
    menu_vmax: usize,
    menu_page: usize,
    /// Config path to auto-persist `[btop]`/`[theme]` changes to (None in tests/--dump).
    persist_cfg: Option<std::path::PathBuf>,
    cache: Vec<Option<Box<HostCache>>>,
    /// Monotonic counter breaking same-second `HostCache` eviction ties (oldest first).
    cache_seq: u64,
    /// Host whose state is loaded (None before the first connect).
    loaded: Option<usize>,
    cache_ttl: i64,
    /// Values for the loaded host have arrived (live frame, prefill, cache
    /// or local sample). Until then panels say loading, never n/a or 0.
    have_data: bool,
    /// Shown values come from the host cache, saved at this time (0: fresh).
    cached_at: i64,
    /// A connection attempt is in progress (painted as "connecting to …").
    connecting: bool,
    /// After a switch to a host with nothing cached: frames are drawn but
    /// not shown until the screen is complete or this time (monotonic ns)
    /// passes, so a host that answers within `SETTLE_NS` shows no
    /// "connecting"/"loading" frame and no box layout that then changes.
    settle_until_ns: u64,
    /// The boxes the screen showed before switching to a host whose own are
    /// not known yet: the placeholder keeps them instead of a bare layout.
    layout_hint: Option<btop::Opts>,
    connect_ns: u64,
    /// When `INFO` was last received/requested on the active connection (60 s
    /// periodic refresh picks up dynamic keys such as calibrated `power_est`).
    info_req_ns: u64,
    // automatic reconnection: when the daemon connection drops, goes silent
    // or cannot be made, retry with backoff (1 s doubling to 10 s); while the
    // local daemon is down, sample locally and keep retrying
    reconnect_at_ns: u64,
    backoff_ms: u64,
    last_frame_ns: u64,
    /// The terminal is set up (connect progress can be painted).
    tty: bool,
    slow_painted: bool,
    /// Live frame received while waiting for the prefill result: its
    /// values show at once, its graph point is added after the history so
    /// that stays in time order.
    pend_live: Vec<u8>,
    /// history being filled in after connecting (see `start_prefill`)
    prefill: Option<Prefill>,
    /// a timed-out prefill query still in flight on `conn`, so its late
    /// `COMPACT`/`ERR` answer does not clobber zoom state
    late_prefill: Option<LatePrefill>,
    /// Wall time (Unix seconds) through which the loaded host's live `Hist`
    /// rings hold completed history (`None` until initial backfill succeeds
    /// or `HIST` contiguous live samples replace any incomplete/gapped ring).
    hist_upto: Option<i64>,
    /// Contiguous live samples pushed since `hist_upto` became `None`
    /// (tracks when all pre-gap/incomplete slots have aged out of the ring).
    hist_fresh: usize,
    /// Fleet view (f): every host at once over its own connections.
    fleet: Option<Box<fleet::Fleet>>,
    /// A key asked to (re)connect the current host.
    want_connect: bool,
    /// The current host refused our token (or wants one we do not have):
    /// shown instead of "loading", not retried until `r` or a host switch.
    auth_err: Option<String>,
    /// The current host's daemon speaks another protocol version (its
    /// version): shown instead of "loading", not retried until `r`.
    version_err: Option<u32>,
    /// How long the history fill-in may take (PREFILL_NS; short in tests).
    prefill_ns: u64,
    /// Live samples shown so far (`--dump` waits for two).
    live_n: u32,
    /// an escape sequence cut at the end of a read, and when a lone ESC
    /// at the end of a read was held back
    key_pend: Vec<u8>,
    key_pend_ns: u64,
    /// the terminal answered the background-colour query (OSC 11)
    bg_known: bool,
    /// the terminal answered the colour-scheme query (DSR 996)
    scheme_reports: bool,
    /// local on macOS: the system appearance stands in for a terminal that
    /// does not tell its background colour (OSC 11)
    os_scheme: bool,
    /// The status line says "reconnected; waiting for data" until a live
    /// frame arrives.
    await_live: bool,
    /// process and sensors boxes (btop view): answers and key state
    pv: panels::PanelState,
    /// `1`–`8`: the boxes the user turned on or off (None: the default),
    /// kept as `panels` in `[btop]`; the size never changes them
    panel_show: [Option<bool>; btop::BOX_COUNT],
    /// Full-screen solo panel focus (`M`, `[`/`]`, or clicking a box title):
    /// `Some(BOX_*)` gives that single panel the whole viewport without
    /// changing the saved `panel_show` toggles.
    pub(crate) focus_panel: Option<usize>,
    /// Last focused panel index so `M` toggles back into it.
    pub(crate) last_focus_panel: usize,
    /// clickable areas of the last frame
    hits: Hits,
    /// graph areas of the last frame (for mouse-hover crosshair & readout)
    graphs: GraphZones,
    /// active mouse-hover / pinned graph column
    hover: Option<GraphHover>,
    /// top alert bar selection / dismissal state
    alert_bar: AlertBar,
    /// Last known online host index per multi-boot `machine` group (learned
    /// from both Host view and Fleet view) so `Tab` skips expected-offline
    /// dual-boot siblings, Host view avoids dialing them, and reopening Fleet
    /// probes only the active OS first.
    machine_online: std::collections::HashMap<String, usize>,
    /// host view page taller than the window (the boxes the user has on
    /// need more rows than it has): first row shown, the largest first row
    /// (0: the page fits), rows shown, boxes wholly below the window
    vscroll: usize,
    vmax: usize,
    vpage: usize,
    vbelow: usize,
    /// the tall page is drawn here, then its visible rows are copied
    vscr: Screen,
    /// the process box has rows on screen this frame
    procs_on_screen: bool,
    press: Option<Press>,
    /// the screen size of the last frame
    scr_w: usize,
    scr_h: usize,
    /// reusable buffer for incoming daemon frames (avoids a Vec alloc per tick)
    frame_buf: Vec<u8>,
    /// the palette and `[btop]` options in use, and where they come from
    look: btheme::Look,
    /// Screenshot privacy (p cycles, --privacy N): 0 off; 1 hides host names
    /// and IP addresses ("host 2", tab number); 2 also hides hardware and OS
    /// identity: CPU/GPU models, interface, disk and volume names.
    /// Level 1 also shows work as generic labels (anon.rs).
    privacy: u8,
    /// the numbers of those labels ("process 3"), kept while the TUI runs
    anon: std::sync::Arc<anon::Anon>,
}

pub struct App<'c> {
    scr: Screen,
    st: State<'c>,
    frames: u64,
    bytes_out: u64,
    /// mouse reporting while the TUI runs (config `mouse`, --no-mouse)
    mouse: bool,
}

/// This machine's id, read once.
fn this_machine() -> Option<&'static str> {
    static ID: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    ID.get_or_init(crate::machineid::machine_id).as_deref()
}

impl<'c> State<'c> {
    fn new(cfg: &'c Config) -> Self {
        State {
            cfg,
            dir: Dir::default(),
            info: Info::default(),
            phys_net_cache: std::cell::RefCell::new(PhysNetCache::default()),
            local: None,
            conn: None,
            opener: Opener::default(),
            opening: (false, None),
            wake: None,
            hosts: Vec::new(),
            host_i: 0,
            h_cpu: Hist::default(),
            h_gpu: Default::default(),
            h_watts: Hist::default(),
            h_ram: Hist::default(),
            h_rx: Hist::default(),
            h_tx: Hist::default(),
            tracks: Tracks::default(),
            mode: Mode::Live,
            offset: 0,
            z: Box::default(),
            z_stale: false,
            z_out: 0,
            paste: Paste::None,
            paste_ns: 0,
            goto: None,
            z_dirty: true,
            z_last_ns: 0,
            hist_oldest: None,
            marks: Vec::new(),
            top_hist: Vec::new(),
            top_hist_cache: panels::TopHistCache::default(),
            z_req_window: (0, 0),
            top_hist_asked: false,
            top_hist_out: 0,
            hist_asked: false,
            last_t: 0,
            status: String::new(),
            status_kind: StatusKind::None,
            status_until_ns: 0,
            conn_status: Default::default(),
            view: View::Host,
            overlay: Overlay::None,
            ports: portsview::View::default(),
            ports_local: None,
            interval_s: cfg.interval.max(1),
            quit: false,
            mem_split: cfg.mem_graphs == "split",
            net_sync: false,
            net_iface: None,
            disk_io_mode: false,
            build: crate::sys::BUILD,
            help_sel: 0,
            help_rows: btop::HELP_OPT_COUNT,
            storage: storageview::View::default(),
            storage_req_id: 0,
            storage_pending: None,
            hosts_view: hostsview::View::default(),
            proc_page: None,
            menu_scroll: 0,
            menu_vmax: 0,
            menu_page: 0,
            persist_cfg: None,
            cache: (0..MAX_CACHED).map(|_| None).collect(),
            cache_seq: 0,
            loaded: None,
            cache_ttl: cfg.cache_ttl,
            have_data: false,
            cached_at: 0,
            connecting: false,
            settle_until_ns: 0,
            layout_hint: None,
            connect_ns: 0,
            info_req_ns: 0,
            reconnect_at_ns: 0,
            backoff_ms: 0,
            last_frame_ns: 0,
            tty: false,
            slow_painted: false,
            pend_live: Vec::new(),
            prefill: None,
            late_prefill: None,
            hist_upto: None,
            hist_fresh: 0,
            fleet: None,
            want_connect: false,
            auth_err: None,
            version_err: None,
            prefill_ns: PREFILL_NS,
            live_n: 0,
            key_pend: Vec::with_capacity(input::KEY_PEND_MAX),
            key_pend_ns: 0,
            bg_known: false,
            scheme_reports: false,
            os_scheme: false,
            await_live: false,
            pv: panels::PanelState::new(),
            panel_show: [None; btop::BOX_COUNT],
            focus_panel: None,
            last_focus_panel: btop::BOX_PROCS,
            hits: Hits::default(),
            graphs: GraphZones::default(),
            hover: None,
            alert_bar: AlertBar::Auto,
            machine_online: std::collections::HashMap::new(),
            vscroll: 0,
            vmax: 0,
            vpage: 0,
            vbelow: 0,
            vscr: Screen::default(),
            procs_on_screen: false,
            press: None,
            scr_w: 0,
            scr_h: 0,
            frame_buf: Vec::new(),
            look: btheme::Look::default(),
            privacy: 0,
            anon: Default::default(),
        }
    }

    fn set_notice_kind(&mut self, kind: StatusKind, args: std::fmt::Arguments) {
        // cut with "…" past STATUS_MAX bytes, so a long path cannot flood the line
        self.status = fmt_cut(STATUS_MAX, args);
        self.status_kind = kind;
        self.status_until_ns = sys::mono_ns().saturating_add(NOTICE_TTL_NS);
    }

    fn set_status(&mut self, args: std::fmt::Arguments) {
        self.set_notice_kind(StatusKind::Notice, args);
    }

    fn set_zoom_status(&mut self, args: std::fmt::Arguments) {
        self.set_notice_kind(StatusKind::ZoomNotice, args);
    }

    /// Persistent connection/error status. Background retries avoid clobbering
    /// an active transient notice; it surfaces once the notice expires or is
    /// dismissed.
    fn set_conn_status(&mut self, urgent: bool, text: impl Fn(u8) -> String) {
        // the text at privacy 0 and above, so `p` masks it at once
        self.conn_status = [0, 1].map(|p| fmt_cut(STATUS_MAX, format_args!("{}", text(p))));
        if urgent || !matches!(self.status_kind, StatusKind::Notice | StatusKind::ZoomNotice) {
            self.show_conn_status();
        }
    }

    fn conn_status(&self) -> &str {
        &self.conn_status[usize::from(self.privacy >= 1)]
    }

    /// The status line says what the connection does, or nothing.
    fn show_conn_status(&mut self) {
        self.status = self.conn_status().to_string();
        self.status_kind = if self.status.is_empty() { StatusKind::None } else { StatusKind::Conn };
        self.status_until_ns = 0;
    }

    /// `p`: the next privacy level. The status line follows: a connection's
    /// names its host at the new level, a notice (which may name one) goes.
    pub(super) fn cycle_privacy(&mut self) {
        self.privacy = (self.privacy + 1) % 3;
        self.show_conn_status();
    }

    pub(super) fn clear_notice(&mut self) -> bool {
        if !matches!(self.status_kind, StatusKind::Notice | StatusKind::ZoomNotice) {
            return false;
        }
        self.show_conn_status();
        true
    }

    pub(super) fn clear_zoom_notice(&mut self) -> bool {
        if self.status_kind == StatusKind::ZoomNotice { self.clear_notice() } else { false }
    }

    pub(super) fn clear_conn_status(&mut self) {
        self.conn_status = Default::default();
        if self.status_kind == StatusKind::Conn {
            self.status.clear();
            self.status_kind = StatusKind::None;
            self.status_until_ns = 0;
        }
    }

    pub(super) fn clear_all_status(&mut self) {
        self.status.clear();
        self.conn_status = Default::default();
        self.status_kind = StatusKind::None;
        self.status_until_ns = 0;
    }

    pub(super) fn expire_notice(&mut self, now_ns: u64) -> bool {
        if matches!(self.status_kind, StatusKind::Notice | StatusKind::ZoomNotice) && self.status_until_ns != 0 && now_ns >= self.status_until_ns {
            self.clear_notice()
        } else {
            false
        }
    }

    pub(super) fn clear_hover(&mut self) -> bool {
        self.hover.take().is_some()
    }

    pub(super) fn hover_col(&self, kind: GraphKind, w: usize) -> Option<usize> {
        let h = self.hover?;
        (h.kind == kind && h.col < w).then_some(h.col)
    }

    /// Whether the current host's directory advertises any power series.
    fn has_power(&self) -> bool {
        self.dir.names.iter().any(|n| {
            let b = n.as_bytes();
            n == "batt.w" || n.starts_with("p.") || (b.len() > 3 && b[1].is_ascii_digit() && n.ends_with(".pw"))
        })
    }

    /// Which boxes the btop layout has for this host.
    fn box_opts(&self, has_power: bool) -> btop::Opts {
        btop::Opts {
            has_gpu: self.gpus().next().is_some(),
            has_power,
            procs: panels::supports_procs(&self.info),
            sensors: panels::supports_sensors(&self.info),
            show: self.panel_show,
        }
    }

    /// The boxes a placeholder ("connecting", "loading") is drawn with: the
    /// host's own once its info is known, else those shown before the
    /// switch, so the layout does not change when the data arrives.
    fn loading_layout(&self) -> btop::Opts {
        if self.info.get("host").is_some() {
            return self.box_opts(self.has_power());
        }
        let mut o = self.layout_hint.unwrap_or_default();
        o.show = self.panel_show;
        o
    }

    /// Whether the frame just drawn is complete: data, and the process and
    /// True once the current view has enough initial data to paint without
    /// flashing a throwaway placeholder (host view: live data + visible panels;
    /// fleet view: every active host has live data + prefill or settled).
    fn settled(&self) -> bool {
        if self.view == View::Fleet {
            return self.fleet.as_ref().is_none_or(|f| f.settled());
        }
        if self.local.is_some() || self.conn.is_none() && !self.connecting {
            return true;
        }
        self.have_data && (!self.pv.wants_live_procs() || self.pv.have_procs) && (!self.pv.want_sensors || self.pv.have_sensors)
    }

    /// Frames are being held back after a switch (see `settle_until_ns`).
    fn settling(&mut self) -> bool {
        if self.settle_until_ns != 0 && (sys::mono_ns() >= self.settle_until_ns || self.settled()) {
            self.settle_until_ns = 0;
        }
        self.settle_until_ns != 0
    }

    /// True during the initial settle window before the view is ready to paint
    /// (so drawing would only paint a discarded placeholder).
    fn waiting_initial(&self) -> bool {
        if self.settle_until_ns == 0 || sys::mono_ns() >= self.settle_until_ns {
            return false;
        }
        if self.view == View::Fleet {
            return self.fleet.as_ref().is_some_and(|f| !f.settled());
        }
        self.local.is_none() && (self.connecting || self.conn.is_some()) && !self.have_data && self.info.get("host").is_none()
    }

    /// Active full-screen solo panel if one is set and available on this host.
    pub(crate) fn active_focus_panel(&self, has_power: bool) -> Option<usize> {
        let idx = self.focus_panel?;
        if idx >= btop::BOX_COUNT {
            return None;
        }
        let o = self.box_opts(has_power);
        o.avail()[idx].then_some(idx)
    }

    /// Focus (or unfocus if already focused) panel `idx` in full-screen solo mode.
    fn focus_or_unfocus_panel(&mut self, idx: usize) -> bool {
        if idx >= btop::BOX_COUNT || self.view != View::Host {
            return false;
        }
        if self.focus_panel == Some(idx) {
            self.focus_panel = None;
            self.hover = None;
            self.vscroll = 0;
            self.maybe_fetch_top_procs();
            return true;
        }
        let o = self.box_opts(self.has_power());
        if !o.avail()[idx] {
            return false;
        }
        self.focus_panel = Some(idx);
        self.last_focus_panel = idx;
        self.hover = None;
        self.vscroll = 0;
        self.maybe_fetch_top_procs();
        true
    }

    /// `M`: toggle full-screen solo mode on the last focused panel (or `proc`
    /// if available, else `cpu`).
    fn toggle_focus_panel(&mut self) -> bool {
        if self.view != View::Host {
            return false;
        }
        if self.active_focus_panel(self.has_power()).is_some() {
            self.focus_panel = None;
            self.hover = None;
            self.vscroll = 0;
            self.maybe_fetch_top_procs();
            return true;
        }
        let avail = self.box_opts(self.has_power()).avail();
        let target = if self.last_focus_panel < btop::BOX_COUNT && avail[self.last_focus_panel] {
            self.last_focus_panel
        } else if avail[btop::BOX_PROCS] {
            btop::BOX_PROCS
        } else {
            btop::BOX_CPU
        };
        self.focus_or_unfocus_panel(target)
    }

    /// `[` / `]`: step through available panels in full-screen solo mode.
    /// From the dashboard, `]` enters the first available panel (`cpu`) and
    /// `[` enters the last available panel (e.g. `sensors` or `gpu`).
    fn step_focus_panel(&mut self, dir: isize) -> bool {
        if self.view != View::Host {
            return false;
        }
        let avail = self.box_opts(self.has_power()).avail();
        let list: Vec<usize> = (0..btop::BOX_COUNT).filter(|&i| avail[i]).collect();
        if list.is_empty() {
            return false;
        }
        let cur = self.active_focus_panel(self.has_power());
        let next = match cur.and_then(|c| list.iter().position(|&i| i == c)) {
            Some(pos) => list[(pos as isize + dir).rem_euclid(list.len() as isize) as usize],
            None if dir < 0 => *list.last().unwrap(),
            None => list[0],
        };
        self.focus_panel = Some(next);
        self.last_focus_panel = next;
        self.hover = None;
        self.vscroll = 0;
        self.maybe_fetch_top_procs();
        true
    }

    /// Toggle one of the 8 numbered btop boxes (`1`–`8`), keeping at least
    /// one box visible. Returns true when visibility changed.
    fn toggle_panel(&mut self, idx: usize) -> bool {
        if idx >= btop::BOX_COUNT || self.view != View::Host {
            return false;
        }
        let kind = btop::kind_of(self.scr_w, self.scr_h);
        if kind == btop::Kind::Ticker {
            return false;
        }
        let o = self.box_opts(self.has_power());
        if !o.avail()[idx] {
            return false;
        }
        let vis = o.visible();
        if vis[idx] {
            if vis.iter().filter(|&&v| v).count() <= 1 {
                return false;
            }
            self.panel_show[idx] = Some(false);
        } else {
            self.panel_show[idx] = Some(true);
        }
        if idx == btop::BOX_PROCS {
            self.pv.scroll = 0;
            self.maybe_fetch_top_procs();
        }
        self.hover = None;
        self.save_panels();
        true
    }

    /// Whether the listening sockets are wanted now: the ports view, or the
    /// process detail card (its ports line).
    fn want_ports(&self) -> bool {
        match self.view {
            View::Ports => true,
            View::Host => self.pv.detail && self.pv.selected_pid.is_some(),
            View::Fleet => false,
        }
    }

    /// Ask for (or, with no daemon, read) the listening sockets when due.
    pub(super) fn ports_tick(&mut self) {
        if !self.want_ports() {
            return;
        }
        if self.local.is_some() {
            self.ports.maybe_collect(&mut self.ports_local);
        } else if let Some(cn) = self.conn.as_mut() {
            self.ports.maybe_request(cn);
        }
    }

    /// The processes on the screen are this machine's: pids may be acted on.
    /// Not right after a switch, while they are still the last host's, nor
    /// for a socket forwarded from another machine.
    fn is_local_host(&self) -> bool {
        if self.want_connect {
            return false;
        }
        self.local.is_some()
            || (self.hosts.get(self.host_i).is_some_and(|h| sys::is_socket_path(&h.addr))
                && self.info.get("machine_id").is_none_or(|id| this_machine().is_none_or(|me| me == id.trim())))
    }

    fn host_name(&self) -> Cow<'_, str> {
        self.host_name_at(self.privacy)
    }

    /// The host's name as shown at a privacy level.
    fn host_name_at(&self, privacy: u8) -> Cow<'_, str> {
        masked(privacy, 1, "host ", self.host_i + 1, self.info.get("host").unwrap_or(&self.hosts[self.host_i].name))
    }

    /// The CPU model, or `[btop] custom_cpu_name`, or "CPU" at privacy 2.
    fn cpu_model(&self) -> &str {
        if self.privacy >= 2 {
            return "CPU";
        }
        let custom = &self.look.text().custom_cpu_name;
        if !custom.is_empty() {
            return custom;
        }
        self.info.get("cpu").unwrap_or("CPU")
    }

    /// GPU `gi`'s model as the daemon names it, or None at privacy 2 (which
    /// hides it like the CPU's) and for an unnamed GPU.
    fn gpu_name(&self, gi: usize) -> Option<&str> {
        if self.privacy >= 2 {
            return None;
        }
        self.gpus().nth(gi).map(|g| g.name.trim()).filter(|n| !n.is_empty())
    }

    /// What panels show while the loaded host has no data yet, or None.
    fn loading_msg(&self) -> Option<SBuf<96>> {
        if self.have_data || self.local.is_some() {
            return None;
        }
        let host = masked(self.privacy, 1, "host ", self.host_i + 1, &self.hosts[self.host_i].name);
        if self.connecting {
            return Some(sf!(96, "connecting to {host}…"));
        }
        if self.auth_err.is_some() && self.reconnect_at_ns != 0 {
            return Some(sf!(96, "{host} refused the connection (see the status line)"));
        }
        if self.auth_err.is_some() {
            return Some(sf!(96, "auth failed for {host} (see the status line; r retries)"));
        }
        if let Some(v) = self.version_err {
            let side = if v < proto::VERSION { "there" } else { "here" };
            return Some(sf!(96, "{host} speaks protocol {v}: upgrade bedside {side}"));
        }
        self.conn.as_ref()?; // failed: the status line explains
        if sys::mono_ns().saturating_sub(self.connect_ns) > 10_000_000_000 {
            return Some(sf!(96, "still waiting for data from {host}…"));
        }
        Some(sf!(96, "loading…"))
    }

    /// " · cached 12s ago" while the shown values come from the host cache.
    fn cached_label(&self) -> SBuf<48> {
        if self.cached_at == 0 {
            return SBuf::new();
        }
        sf!(48, " · cached {}s ago", (sys::now() - self.cached_at).max(0))
    }
}
