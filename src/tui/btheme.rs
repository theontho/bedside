//! Colours and options for the btop-style view, configured in
//! `~/.config/bedside/config.toml` (`[btop]` and `[theme]`). "Default" is
//! btop's built-in palette (its values, recorded as data).
//!
//! `bedside import-btop` imports an existing `btop.conf` and its theme file
//! into `config.toml` once. With `follow_btop` (on by default under Omarchy,
//! whose theme switcher drives btop) the TUI instead reads btop's own
//! `btop.conf` and theme, and follows changes to them while it runs.
use super::graph::{Grad, Symbol};
use super::term::{self, Ink};
use crate::toml;
use std::io;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Theme {
    pub main_bg: Ink,
    pub main_fg: Ink,
    pub title: Ink,
    pub hi_fg: Ink,
    pub inactive_fg: Ink,
    pub graph_text: Ink,
    pub meter_bg: Ink,
    pub div_line: Ink,
    pub cpu_box: Ink,
    pub mem_box: Ink,
    pub net_box: Ink,
    pub proc_box: Ink,
    pub temp: Grad,
    pub cpu: Grad,
    pub free: Grad,
    pub cached: Grad,
    pub available: Grad,
    pub used: Grad,
    pub download: Grad,
    pub upload: Grad,
    pub process: Grad,
}

const fn hex(v: u32) -> Ink {
    Ink::rgb((v >> 16) as u8, (v >> 8) as u8, v as u8)
}
const fn g3(a: u32, b: u32, c: u32) -> Grad {
    Grad { s: hex(a), m: hex(b), e: hex(c) }
}

/// btop's built-in "Default" theme.
pub const DEFAULT_THEME: Theme = Theme {
    main_bg: hex(0x000000),
    main_fg: hex(0xcccccc),
    title: hex(0xeeeeee),
    hi_fg: hex(0xb54040),
    inactive_fg: hex(0x404040),
    graph_text: hex(0x606060),
    meter_bg: hex(0x404040),
    div_line: hex(0x303030),
    cpu_box: hex(0x556d59),
    mem_box: hex(0x6c6c4b),
    net_box: hex(0x5c588d),
    proc_box: hex(0x805252),
    temp: g3(0x4897d4, 0x5474e8, 0xff40b6),
    cpu: g3(0x77ca9b, 0xcbc06c, 0xdc4c4c),
    free: g3(0x384f21, 0xb5e685, 0xdcff85),
    cached: g3(0x163350, 0x74e6fc, 0x26c5ff),
    available: g3(0x4e3f0e, 0xffd77a, 0xffb814),
    used: g3(0x592b26, 0xd9626d, 0xff4769),
    download: g3(0x291f75, 0x4f43a3, 0xb0a9de),
    upload: g3(0x620665, 0x7d4180, 0xdcafde),
    process: g3(0x80d0a3, 0xdcd179, 0xd45454),
};

/// High-contrast dark palette: deep slate background, bright text.
pub const DARK_THEME: Theme = Theme {
    main_bg: hex(0x101418),
    main_fg: hex(0xd8dee6),
    title: hex(0xffffff),
    hi_fg: hex(0xff6b6b),
    inactive_fg: hex(0x4a5260),
    graph_text: hex(0x7a8494),
    meter_bg: hex(0x2a313c),
    div_line: hex(0x2a313c),
    cpu_box: hex(0x4f9d8a),
    mem_box: hex(0xb59b4f),
    net_box: hex(0x6d7fd1),
    proc_box: hex(0xb5616a),
    temp: g3(0x56a8f5, 0x8a7cf0, 0xff5fa2),
    cpu: g3(0x5fd3a0, 0xf0d264, 0xff5c5c),
    free: g3(0x2e6b3a, 0x7fdc7a, 0xc8ff8a),
    cached: g3(0x1d4e6b, 0x5cc8f0, 0x9ae6ff),
    available: g3(0x6b5314, 0xf5c451, 0xffe08a),
    used: g3(0x6b2330, 0xf06a7a, 0xff8fa0),
    download: g3(0x2c3a8c, 0x5e78e6, 0xaab8ff),
    upload: g3(0x6b2a7a, 0xb066d6, 0xe6b0ff),
    process: g3(0x5fd3a0, 0xf0d264, 0xff5c5c),
};

/// Light palette: dark text and saturated mid-tone graphs that stay readable
/// on a white terminal, including with `theme_background = false`.
pub const LIGHT_THEME: Theme = Theme {
    main_bg: hex(0xfafafa),
    main_fg: hex(0x2b2f36),
    title: hex(0x111418),
    hi_fg: hex(0xc4302b),
    inactive_fg: hex(0x737b8a),
    graph_text: hex(0x5f6670),
    meter_bg: hex(0xced2da),
    div_line: hex(0x939cab),
    cpu_box: hex(0x2f7d5b),
    mem_box: hex(0x8a6d0f),
    net_box: hex(0x3b4fb8),
    proc_box: hex(0xa33a4a),
    temp: g3(0x2266b4, 0x6a4fd0, 0xbb2471),
    cpu: g3(0x167449, 0x855e00, 0xc02c29),
    free: g3(0x427129, 0x347323, 0x2c6e1c),
    cached: g3(0x266d89, 0x1a6c97, 0x135d8a),
    available: g3(0x7f600d, 0x836007, 0x875e00),
    used: g3(0xc02836, 0xbe2e3d, 0xa8233a),
    download: g3(0x4958d5, 0x4a55c8, 0x2b3299),
    upload: g3(0x9e37b3, 0x9542aa, 0x7a2a91),
    process: g3(0x167449, 0x855e00, 0xc02c29),
};

/// Warm violet evening palette.
pub const DUSK_THEME: Theme = Theme {
    main_bg: hex(0x1b1626),
    main_fg: hex(0xdcd3e8),
    title: hex(0xf3eefa),
    hi_fg: hex(0xff8a5c),
    inactive_fg: hex(0x4b4160),
    graph_text: hex(0x8a7fa3),
    meter_bg: hex(0x342a48),
    div_line: hex(0x2e2540),
    cpu_box: hex(0x9b6fd1),
    mem_box: hex(0xd18f6f),
    net_box: hex(0x6f9bd1),
    proc_box: hex(0xd16f9b),
    temp: g3(0x6f9bd1, 0xb07fe0, 0xff6f91),
    cpu: g3(0x8fd1b0, 0xf2c46f, 0xff6f6f),
    free: g3(0x2f4a3a, 0x8fd1a0, 0xc6f2b0),
    cached: g3(0x23344f, 0x7fb0e6, 0xa8d4ff),
    available: g3(0x4f3a1f, 0xf2b36f, 0xffd29a),
    used: g3(0x4f1f33, 0xe06f91, 0xff9ab8),
    download: g3(0x2f2a6b, 0x7f6fe0, 0xc0b8ff),
    upload: g3(0x5a1f5f, 0xc06fd1, 0xefb8f5),
    process: g3(0x8fd1b0, 0xf2c46f, 0xff6f6f),
};

/// Greyscale with a single amber accent for high values.
pub const MONO_THEME: Theme = Theme {
    main_bg: hex(0x000000),
    main_fg: hex(0xc8c8c8),
    title: hex(0xffffff),
    hi_fg: hex(0xffb000),
    inactive_fg: hex(0x3c3c3c),
    graph_text: hex(0x707070),
    meter_bg: hex(0x303030),
    div_line: hex(0x303030),
    cpu_box: hex(0x8c8c8c),
    mem_box: hex(0x7a7a7a),
    net_box: hex(0x9e9e9e),
    proc_box: hex(0x6e6e6e),
    temp: g3(0x5a5a5a, 0xb0b0b0, 0xffb000),
    cpu: g3(0x5a5a5a, 0xb0b0b0, 0xffb000),
    free: g3(0x3a3a3a, 0x9a9a9a, 0xe0e0e0),
    cached: g3(0x3a3a3a, 0x8a8a8a, 0xd0d0d0),
    available: g3(0x3a3a3a, 0xa0a0a0, 0xf0f0f0),
    used: g3(0x4a4a4a, 0xb8b8b8, 0xffb000),
    download: g3(0x3a3a3a, 0x9a9a9a, 0xffffff),
    upload: g3(0x3a3a3a, 0x9a9a9a, 0xffb000),
    process: g3(0x5a5a5a, 0xb0b0b0, 0xffb000),
};

/// Blue, yellow and orange in place of green, yellow and red, told apart
/// also with a red-green colour blindness (after Okabe and Ito).
pub const COLORBLIND_THEME: Theme = Theme {
    main_bg: hex(0x101418),
    main_fg: hex(0xd8dee6),
    title: hex(0xffffff),
    hi_fg: hex(0xf0a030),
    inactive_fg: hex(0x4a5260),
    graph_text: hex(0x7a8494),
    meter_bg: hex(0x2a313c),
    div_line: hex(0x2a313c),
    cpu_box: hex(0x56b4e9),
    mem_box: hex(0xc9a227),
    net_box: hex(0x4f7fd0),
    proc_box: hex(0xcc79a7),
    temp: g3(0x3d8fd1, 0xf0e442, 0xe8700a),
    cpu: g3(0x3d8fd1, 0xf0e442, 0xe8700a),
    free: g3(0x1d4e6b, 0x56b4e9, 0xa8dcff),
    cached: g3(0x2c3a8c, 0x5e78e6, 0xaab8ff),
    available: g3(0x6b5314, 0xd9b83a, 0xf0e442),
    used: g3(0x6b3408, 0xe8700a, 0xffa352),
    download: g3(0x1d4e6b, 0x3d8fd1, 0xa8dcff),
    upload: g3(0x6b3408, 0xe8700a, 0xffc078),
    process: g3(0x3d8fd1, 0xf0e442, 0xe8700a),
};

/// Built-in palettes, in the order the live switcher cycles them.
pub const PRESETS: [(&str, Theme); 6] =
    [("default", DEFAULT_THEME), ("dark", DARK_THEME), ("light", LIGHT_THEME), ("dusk", DUSK_THEME), ("mono", MONO_THEME), ("colorblind", COLORBLIND_THEME)];

/// A built-in palette by name (case-insensitive, so btop's "Default" too).
pub fn preset(name: &str) -> Option<Theme> {
    let n = name.trim();
    PRESETS.iter().find(|(k, _)| k.eq_ignore_ascii_case(n)).map(|&(_, t)| t)
}

/// The name of the preset `t` is identical to, or None for a custom palette.
pub fn preset_of(t: &Theme) -> Option<&'static str> {
    PRESETS.iter().find(|(_, p)| p == t).map(|&(k, _)| k)
}

/// `preset = "auto"`: the palette follows the terminal's background.
/// `dark` and `light` name the preset used on each side; colour keys
/// override both.
#[derive(Clone, Debug, PartialEq)]
pub struct Auto {
    pub dark: &'static str,
    pub light: &'static str,
    pub overrides: Vec<(String, String)>,
}

impl Default for Auto {
    fn default() -> Self {
        Auto { dark: "default", light: "light", overrides: Vec::new() }
    }
}

impl Auto {
    /// The palette for one side, painting its own background.
    pub fn theme(&self, light: bool) -> Theme {
        let mut t = preset(if light { self.light } else { self.dark }).unwrap_or(DEFAULT_THEME);
        apply_entries(&mut t, &self.overrides);
        t
    }

    /// The palette as drawn: with `theme_background` off the background,
    /// text and title colours are the terminal's own (unless set under
    /// `[theme]`), as most programs draw, so a wrong guess at light or dark
    /// only changes the accents. With it on the palette paints everything.
    pub fn drawn(&self, light: bool, background: bool) -> Theme {
        let mut t = self.theme(light);
        if !background {
            let base = preset(if light { self.light } else { self.dark }).unwrap_or(DEFAULT_THEME);
            let keep = |k: &str| self.overrides.iter().any(|(o, _)| o == k);
            if !keep("main_bg") {
                t.main_bg = Ink::Default;
            }
            if !keep("main_fg") && t.main_fg == base.main_fg {
                t.main_fg = Ink::Default;
            }
            if !keep("title") && t.title == base.title {
                t.title = Ink::Default;
            }
        }
        t
    }
}

fn preset_name(v: &str) -> Option<&'static str> {
    PRESETS.iter().find(|(k, _)| k.eq_ignore_ascii_case(v)).map(|&(k, _)| k)
}

/// Auto mode from `[theme]` entries: `preset = "auto"`, or no `[theme]`
/// palette at all. None for a fixed palette, `preset = "default"` included.
pub fn resolve_auto<K: AsRef<str>, V: AsRef<str>>(entries: &[(K, V)]) -> Option<Auto> {
    let pre = entries.iter().rev().find(|(k, _)| k.as_ref() == "preset").map(|(_, v)| v.as_ref());
    let side_key = |k: &str| k == "dark" || k == "light";
    let colours = entries.iter().any(|(k, _)| k.as_ref() != "preset" && !side_key(k.as_ref()));
    let auto = match pre {
        Some(p) => p.eq_ignore_ascii_case("auto"),
        None => !colours,
    };
    if !auto {
        return None;
    }
    let mut a = sides_of(entries);
    for (k, v) in entries {
        if !["preset", "dark", "light"].contains(&k.as_ref()) {
            a.overrides.push((k.as_ref().to_string(), v.as_ref().to_string()));
        }
    }
    Some(a)
}

/// The `dark` and `light` presets of `[theme]` entries, whatever the palette.
fn sides_of<K: AsRef<str>, V: AsRef<str>>(entries: &[(K, V)]) -> Auto {
    let mut a = Auto::default();
    for (k, v) in entries {
        match k.as_ref() {
            "dark" => a.dark = preset_name(v.as_ref()).unwrap_or(a.dark),
            "light" => a.light = preset_name(v.as_ref()).unwrap_or(a.light),
            _ => {}
        }
    }
    a
}

/// Resolve `[theme]` entries: `preset = "NAME"` picks the base palette
/// (default otherwise) and any colour keys override it. In auto mode this
/// is the dark side, until the terminal reports a light background.
pub fn resolve_theme<K: AsRef<str>, V: AsRef<str>>(entries: &[(K, V)]) -> Theme {
    if let Some(a) = resolve_auto(entries) {
        return a.theme(false);
    }
    let mut theme = entries.iter().rev().find(|(k, _)| k.as_ref() == "preset").and_then(|(_, v)| preset(v.as_ref())).unwrap_or(DEFAULT_THEME);
    apply_entries(&mut theme, entries);
    theme
}

/// A background colour is light when its luminance is above half.
pub fn is_light_rgb(r: f64, g: f64, b: f64) -> bool {
    0.2126 * r + 0.7152 * g + 0.0722 * b > 0.5
}

/// The reply to an OSC 11 background query, `11;rgb:RRRR/GGGG/BBBB` (1 to
/// 4 hex digits a channel): whether the background is light.
pub fn osc11_light(payload: &[u8]) -> Option<bool> {
    let s = std::str::from_utf8(payload).ok()?;
    let rest = s.strip_prefix("11;")?;
    let rest = rest.strip_prefix("rgb:").or_else(|| rest.strip_prefix("rgba:"))?;
    let mut ch = [0f64; 3];
    let mut parts = rest.split('/');
    for c in &mut ch {
        let h = parts.next()?;
        if h.is_empty() || h.len() > 4 {
            return None;
        }
        let v = u32::from_str_radix(h, 16).ok()?;
        *c = v as f64 / ((1u32 << (4 * h.len())) - 1) as f64;
    }
    Some(is_light_rgb(ch[0], ch[1], ch[2]))
}

/// A colour-scheme report (`CSI ? 997 ; 1 n` dark, `; 2 n` light), sent by
/// terminals with mode 2031 on when their appearance changes.
pub fn scheme_report_light(params: &[u8], fin: u8) -> Option<bool> {
    match (params, fin) {
        (b"?997;1", b'n') => Some(false),
        (b"?997;2", b'n') => Some(true),
        _ => None,
    }
}

/// `COLORFGBG` ("15;0", "0;default;15"): whether its background is light.
pub fn colorfgbg_light(v: &str) -> Option<bool> {
    let bg: u8 = v.rsplit(';').next()?.trim().parse().ok()?;
    Some(bg == 7 || bg >= 9)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum TempScale {
    #[default]
    Celsius,
    Fahrenheit,
    Kelvin,
}

impl TempScale {
    pub fn as_str(self) -> &'static str {
        match self {
            TempScale::Celsius => "celsius",
            TempScale::Fahrenheit => "fahrenheit",
            TempScale::Kelvin => "kelvin",
        }
    }
    pub fn parse(v: &str) -> Option<Self> {
        match v.trim().to_ascii_lowercase().as_str() {
            "celsius" | "c" => Some(TempScale::Celsius),
            "fahrenheit" | "f" => Some(TempScale::Fahrenheit),
            "kelvin" | "k" => Some(TempScale::Kelvin),
            _ => None,
        }
    }
    pub fn next(self) -> Self {
        match self {
            TempScale::Celsius => TempScale::Fahrenheit,
            TempScale::Fahrenheit => TempScale::Kelvin,
            TempScale::Kelvin => TempScale::Celsius,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum CpuStat {
    #[default]
    Total,
    User,
    System,
    /// niced user time (`cpu.nice`)
    Nice,
    Iowait,
    /// hardware/DPC interrupt time (`cpu.irq`)
    Irq,
}

impl CpuStat {
    pub fn as_str(self) -> &'static str {
        match self {
            CpuStat::Total => "total",
            CpuStat::User => "user",
            CpuStat::System => "system",
            CpuStat::Nice => "nice",
            CpuStat::Iowait => "iowait",
            CpuStat::Irq => "irq",
        }
    }
    pub fn parse(v: &str) -> Option<Self> {
        match v.trim().to_ascii_lowercase().as_str() {
            "total" => Some(CpuStat::Total),
            "user" | "usr" => Some(CpuStat::User),
            "system" | "sys" => Some(CpuStat::System),
            "nice" => Some(CpuStat::Nice),
            "iowait" | "iow" => Some(CpuStat::Iowait),
            "irq" | "dpc" => Some(CpuStat::Irq),
            _ => None,
        }
    }
    pub fn next(self) -> Self {
        match self {
            CpuStat::Total => CpuStat::User,
            CpuStat::User => CpuStat::System,
            CpuStat::System => CpuStat::Nice,
            CpuStat::Nice => CpuStat::Iowait,
            CpuStat::Iowait => CpuStat::Irq,
            CpuStat::Irq => CpuStat::Total,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum CpuLower {
    #[default]
    Auto,
    Gpu,
    Total,
    User,
    System,
    Nice,
    Iowait,
    Irq,
}

impl CpuLower {
    pub fn as_str(self) -> &'static str {
        match self {
            CpuLower::Auto => "auto",
            CpuLower::Gpu => "gpu-totals",
            CpuLower::Total => "total",
            CpuLower::User => "user",
            CpuLower::System => "system",
            CpuLower::Nice => "nice",
            CpuLower::Iowait => "iowait",
            CpuLower::Irq => "irq",
        }
    }
    pub fn parse(v: &str) -> Option<Self> {
        match v.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(CpuLower::Auto),
            "gpu" | "gpu-totals" => Some(CpuLower::Gpu),
            "total" => Some(CpuLower::Total),
            "user" | "usr" => Some(CpuLower::User),
            "system" | "sys" => Some(CpuLower::System),
            "nice" => Some(CpuLower::Nice),
            "iowait" | "iow" => Some(CpuLower::Iowait),
            "irq" | "dpc" => Some(CpuLower::Irq),
            _ => None,
        }
    }
    pub fn next(self) -> Self {
        match self {
            CpuLower::Auto => CpuLower::Gpu,
            CpuLower::Gpu => CpuLower::Total,
            CpuLower::Total => CpuLower::User,
            CpuLower::User => CpuLower::System,
            CpuLower::System => CpuLower::Nice,
            CpuLower::Nice => CpuLower::Iowait,
            CpuLower::Iowait => CpuLower::Irq,
            CpuLower::Irq => CpuLower::Auto,
        }
    }
}

/// `[btop]` options this view follows (kept `Copy` for zero-alloc per-frame reads).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Opts {
    pub background: bool,       // theme_background: paint main_bg
    pub rounded: bool,          // rounded_corners
    pub single_graph: bool,     // cpu_single_graph: no lower half
    pub invert_lower: bool,     // cpu_invert_lower
    pub coretemp: bool,         // show_coretemp
    pub cpu_freq: bool,         // show_cpu_freq
    pub battery: bool,          // show_battery
    pub battery_watts: bool,    // show_battery_watts
    pub net_sync: bool,         // net_sync (initial state of the s toggle)
    pub net_auto: bool,         // net_auto (false uses net_download/net_upload)
    pub net_download_mbit: u64, // net_download (Mbit/s fixed ceiling when !net_auto)
    pub net_upload_mbit: u64,   // net_upload (Mbit/s fixed ceiling when !net_auto)
    pub swap_disk: bool,        // swap_disk
    pub zfs_arc_cached: bool,   // zfs_arc_cached: count ZFS ARC as cached, not used
    pub io_stat: bool,          // show_io_stat
    pub io_mode: bool,          // io_mode: mirrored disk Read/Write graphs
    pub uptime: bool,           // show_uptime
    pub low_color: bool,        // force_tty / 16-color ANSI quantization
    pub base_10_sizes: bool,    // base_10_sizes: 1000 vs 1024 byte units
    pub vim_keys: bool,         // vim_keys: j/k list navigation
    pub graph_symbol: Symbol,   // graph_symbol: braille | block | tty
    pub temp_scale: TempScale,  // temp_scale: celsius | fahrenheit | kelvin
    pub cpu_upper: CpuStat,     // cpu_graph_upper
    pub cpu_lower: CpuLower,    // cpu_graph_lower
    pub update_ms: u32,         // update_ms: 0 = auto (daemon interval), else ms
    pub proc_per_core: bool,    // proc_per_core: process CPU% of one core (true) or of all cores
    pub follow_btop: Follow,    // follow_btop: btop's btop.conf and theme decide, live
    /// panels: the host view's boxes `1`–`8` the user turned on (Some(true))
    /// or off; None: the default (on, but the GPU box). Never the size.
    pub panels: [Option<bool>; PANEL_COUNT],
}

/// The host view's boxes in key order (`1`–`8`), as `panels` names them.
pub const PANEL_NAMES: [&str; PANEL_COUNT] = ["cpu", "mem", "disks", "net", "power", "proc", "sensors", "gpu"];
pub const PANEL_COUNT: usize = 8;

/// Whether panel `i` is on when the user has not chosen: all but the GPU
/// box, whose rows live in the CPU box until `8` turns it on.
pub const fn panel_default(i: usize) -> bool {
    i != PANEL_COUNT - 1
}

/// `panels = "cpu mem net proc"`: the boxes listed are on, the others off
/// (names separated by spaces or commas; unknown names are skipped).
pub fn panels_of(v: &str) -> [Option<bool>; PANEL_COUNT] {
    let mut out = [Some(false); PANEL_COUNT];
    for n in v.split([' ', ',', '\t']).map(str::trim).filter(|n| !n.is_empty()) {
        let n = match n {
            "procs" | "processes" => "proc",
            "disk" => "disks",
            "sensor" => "sensors",
            n => n,
        };
        if let Some(i) = PANEL_NAMES.iter().position(|&p| p == n) {
            out[i] = Some(true);
        }
    }
    out
}

/// The `panels` value for `show`, None when it is the default.
pub fn panels_str(show: &[Option<bool>; PANEL_COUNT]) -> Option<String> {
    let on: Vec<bool> = (0..PANEL_COUNT).map(|i| show[i].unwrap_or(panel_default(i))).collect();
    if (0..PANEL_COUNT).all(|i| on[i] == panel_default(i)) {
        return None;
    }
    Some((0..PANEL_COUNT).filter(|&i| on[i]).map(|i| PANEL_NAMES[i]).collect::<Vec<_>>().join(" "))
}

/// `follow_btop`: whether btop's own config decides the options and palette.
/// Auto (the default) follows it under Omarchy, which switches btop's theme
/// with its own.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Follow {
    Auto,
    On,
    Off,
}

pub const UPDATE_STEPS_MS: [u32; 6] = [0, 500, 1000, 2000, 5000, 10000];

pub fn next_update_ms(cur: u32) -> u32 {
    for &s in &UPDATE_STEPS_MS {
        if s > cur {
            return s;
        }
    }
    0
}

pub fn update_ms_label(ms: u32) -> super::SBuf<16> {
    if ms == 0 {
        super::sf!(16, "auto")
    } else if ms.is_multiple_of(1000) {
        super::sf!(16, "{}s", ms / 1000)
    } else {
        super::sf!(16, "{:.1}s", ms as f64 / 1000.0)
    }
}

/// The sample rate as the TUI gets it: the chosen `update_ms`, and the
/// daemon's interval when that is slower (the TUI cannot draw new data
/// faster than the daemon samples it).
pub fn rate_label(ms: u32, interval_s: u32) -> super::SBuf<32> {
    if ms == 0 {
        super::sf!(32, "auto ({interval_s}s)")
    } else if u64::from(ms) < u64::from(interval_s) * 1000 {
        super::sf!(32, "{} (daemon {interval_s}s)", update_ms_label(ms))
    } else {
        super::sf!(32, "{}", update_ms_label(ms))
    }
}

impl Opts {
    /// btop's defaults (and bedside's for its own options).
    pub const DEFAULT: Opts = Opts {
        background: true,
        rounded: true,
        single_graph: false,
        invert_lower: true,
        coretemp: true,
        cpu_freq: true,
        battery: true,
        battery_watts: true,
        net_sync: true,
        net_auto: true,
        net_download_mbit: 100,
        net_upload_mbit: 100,
        swap_disk: true,
        zfs_arc_cached: true,
        io_stat: true,
        io_mode: false,
        uptime: true,
        low_color: false,
        base_10_sizes: false,
        vim_keys: false,
        graph_symbol: Symbol::Braille,
        temp_scale: TempScale::Celsius,
        cpu_upper: CpuStat::Total,
        cpu_lower: CpuLower::Auto,
        update_ms: 0,
        proc_per_core: true,
        follow_btop: Follow::Auto,
        panels: [None; PANEL_COUNT],
    };
}

impl Default for Opts {
    fn default() -> Self {
        Opts::DEFAULT
    }
}

/// String-valued `[btop]` options kept outside `Copy` `Opts`.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct TextOpts {
    pub net_iface: String,
    pub disks_filter: String,
    pub custom_cpu_name: String,
}

/// bedside's own `[btop]` options, string options and palette
#[derive(Clone)]
struct Own {
    o: Opts,
    to: TextOpts,
    theme: Theme,
    auto: Option<Auto>,
}

#[derive(Clone)]
struct Followed {
    dir: String,
    theme: Option<String>,
    stamp: u64,
}

/// The palette and options in use, and where they come from: bedside's own
/// `config.toml`, auto mode (the palette follows the terminal's background)
/// or btop's own config (`follow_btop`). The TUI's `State` owns one; drawing
/// gets the palette and options from it once a frame.
#[derive(Clone)]
pub struct Look {
    /// the palette drawn with
    theme: Theme,
    /// `preset = "auto"`: its sides and overrides
    auto: Option<Auto>,
    /// the terminal's background is light (as far as it is known)
    light: bool,
    opts: Opts,
    text: TextOpts,
    /// bedside's own options and palette, kept while btop's config is
    /// followed so that saving and unfollowing use them (taken when
    /// following starts; only edits made while following change it)
    base: Own,
    /// following btop's config: its directory, and the files' last state
    following: Option<Followed>,
    /// options changed by hand while following: they win over btop's
    edited: Vec<&'static str>,
    /// the options as `config.toml` has them (read or last saved): saving
    /// writes only what differs
    saved: Opts,
    /// a palette was picked by hand and is not saved yet
    picked: bool,
    /// the `dark` and `light` of `[theme]`, for when auto is picked
    sides: Auto,
}

impl Default for Look {
    fn default() -> Self {
        Look {
            theme: DEFAULT_THEME,
            auto: None,
            light: false,
            opts: Opts::default(),
            text: TextOpts::default(),
            base: Own { o: Opts::default(), to: TextOpts::default(), theme: DEFAULT_THEME, auto: None },
            following: None,
            edited: Vec::new(),
            saved: Opts::default(),
            picked: false,
            sides: Auto::default(),
        }
    }
}

impl Look {
    /// The palette in use (`apply_config` loads it from `config.toml`).
    pub fn theme(&self) -> &Theme {
        &self.theme
    }

    pub fn opts(&self) -> &Opts {
        &self.opts
    }

    /// The string-valued options.
    pub fn text(&self) -> &TextOpts {
        &self.text
    }

    pub fn set_opts(&mut self, o: Opts) {
        self.opts = o;
        term::set_low_color(o.low_color);
        self.pick_auto(); // theme_background decides who paints the background
    }

    /// Change options by hand: `f` applies to the options in use and, while
    /// btop's config is followed, the values it changed are bedside's own too,
    /// so they are saved, win over a reload of btop's config, and stay after
    /// unfollowing (btop's other options are not copied over).
    pub fn update_opts(&mut self, f: impl Fn(&mut Opts)) {
        let mut o = self.opts;
        f(&mut o);
        if self.following() {
            for k in changed_opts(&self.opts, &o) {
                copy_opt(&mut self.base.o, &o, k);
                if !self.edited.contains(&k) {
                    self.edited.push(k);
                }
            }
        }
        self.set_opts(o);
    }

    /// The settings in use now (not following btop).
    fn own(&self) -> Own {
        Own { o: self.opts, to: self.text.clone(), theme: self.theme, auto: self.auto.clone() }
    }

    /// Apply `[btop]` options and `[theme]` colour entries from bedside' own
    /// `config.toml`, or follow btop's config instead when `follow_btop` says
    /// so (Auto: under Omarchy) and btop has one.
    pub fn apply_config(&mut self, o: Opts, to: TextOpts, theme_entries: &[(String, String)]) {
        let follow = match o.follow_btop {
            Follow::On => true,
            Follow::Off => false,
            Follow::Auto => omarchy(),
        };
        let dir = if follow { btop_config_dir() } else { None };
        self.apply_config_in(o, to, theme_entries, dir.as_deref());
    }

    /// `apply_config` with the decision made: `btop_dir` is btop's config
    /// directory when its config is to be followed, None to use bedside's
    /// own. Never reads anything else from the environment.
    pub fn apply_config_in<K: AsRef<str>, V: AsRef<str>>(&mut self, o: Opts, to: TextOpts, theme_entries: &[(K, V)], btop_dir: Option<&str>) {
        let own = Own { o, to, theme: resolve_theme(theme_entries), auto: resolve_auto(theme_entries) };
        self.saved = o;
        self.picked = false;
        self.sides = sides_of(theme_entries);
        self.base = own.clone();
        self.following = None;
        self.edited.clear();
        if let Some(dir) = btop_dir
            && self.follow_btop_at(dir)
        {
            return;
        }
        self.apply_own(own);
    }

    fn apply_own(&mut self, own: Own) {
        self.opts = own.o;
        term::set_low_color(own.o.low_color);
        self.text = own.to;
        let auto_on = own.auto.is_some();
        self.auto = own.auto;
        if auto_on {
            self.pick_auto();
        } else {
            self.theme = own.theme;
        }
    }

    /// Name shown in the options overlay: a preset name, "custom", or in
    /// auto mode which side of it the terminal picked.
    pub fn theme_name(&self) -> &'static str {
        if self.following() {
            return "btop";
        }
        if self.auto.is_some() {
            return if self.auto_light() { "auto (light)" } else { "auto (dark)" };
        }
        preset_of(&self.theme).unwrap_or("custom")
    }

    /// Switch live to the next palette: auto, then each preset in order, then
    /// auto again (a custom palette goes to auto).
    pub fn next_preset(&mut self) {
        if self.following() {
            // picking a palette by hand stops following btop's
            self.set_follow(false);
        }
        self.picked = true;
        if self.auto.take().is_some() {
            self.theme = PRESETS[0].1;
            return;
        }
        match PRESETS.iter().position(|(_, p)| *p == self.theme) {
            Some(i) if i + 1 < PRESETS.len() => self.theme = PRESETS[i + 1].1,
            _ => {
                self.auto = Some(self.sides.clone());
                self.pick_auto();
            }
        }
    }

    /// Whether the palette follows the terminal (`preset = "auto"`).
    pub fn is_auto(&self) -> bool {
        self.auto.is_some()
    }

    /// The side auto draws: the terminal's, except that with the theme
    /// background on bedside paints its own background, so the theme stays on
    /// its dark side whatever the terminal does.
    fn auto_light(&self) -> bool {
        self.light && !self.opts.background
    }

    fn pick_auto(&mut self) {
        let light = self.auto_light();
        let bg = self.opts.background;
        if let Some(a) = &self.auto {
            self.theme = a.drawn(light, bg);
        }
    }

    /// The terminal's background is light (or dark): in auto mode switch to the
    /// matching palette. True when the palette in use changed.
    pub fn set_light(&mut self, light: bool) -> bool {
        self.light = light;
        let before = self.theme;
        self.pick_auto();
        self.theme != before
    }

    /// Whether btop's own config is being followed (`follow_btop`).
    pub fn following(&self) -> bool {
        self.following.is_some()
    }

    /// Turn following btop's config on or off, from the options menu.
    pub fn set_follow(&mut self, on: bool) {
        self.set_follow_in(on, btop_config_dir().as_deref());
    }

    /// `set_follow`, with btop's config directory given.
    fn set_follow_in(&mut self, on: bool, dir: Option<&str>) {
        // starting to follow: what is in use now (edits since startup included)
        // is what saving and unfollowing go back to
        let mut own = if self.following() { self.base.clone() } else { self.own() };
        own.o.follow_btop = if on { Follow::On } else { Follow::Off };
        self.base = own.clone();
        self.following = None;
        self.edited.clear();
        if on
            && let Some(dir) = dir
            && self.follow_btop_at(dir)
        {
            return;
        }
        self.apply_own(own);
    }

    /// Apply btop's `btop.conf` in `dir`, and the theme its `color_theme`
    /// names, over bedside's own options. False when there is no `btop.conf`.
    fn follow_btop_at(&mut self, dir: &str) -> bool {
        let conf = format!("{dir}/btop.conf");
        let Some(text) = read_small(&conf) else { return false };
        let Own { mut o, mut to, .. } = self.base.clone();
        let follow = o.follow_btop;
        let (name, _) = parse_conf_text(&mut o, &mut to, &text);
        o.follow_btop = follow;
        let name = name.unwrap_or_default();
        let by_hand = std::mem::take(&mut self.edited);
        let mut theme = DEFAULT_THEME;
        let mut theme_path = None;
        if name.eq_ignore_ascii_case("TTY") {
            o.low_color = true;
        } else if !(name.is_empty() || name.eq_ignore_ascii_case("Default")) {
            if let Some((p, t)) = find_theme(&name, &[dir]) {
                parse_theme(&mut theme, &t);
                theme_path = Some(p);
            } else if let Some(t) = preset(&name) {
                theme = t;
            }
        }
        for k in &by_hand {
            copy_opt(&mut o, &self.base.o, k);
        }
        self.edited = by_hand;
        self.opts = o;
        term::set_low_color(o.low_color);
        self.text = to;
        self.auto = None;
        self.theme = theme;
        let stamp = stamp(&[&conf, theme_path.as_deref().unwrap_or("")]);
        self.following = Some(Followed { dir: dir.to_string(), theme: theme_path, stamp });
        true
    }

    /// While following btop's config, pick up a change to `btop.conf` or its
    /// theme (Omarchy switching themes): true when the palette or options were
    /// reloaded. Two `stat`s when nothing changed.
    pub fn poll_btop(&mut self) -> bool {
        let Some(Followed { dir, theme, stamp: old }) = self.following.clone() else { return false };
        let conf = format!("{dir}/btop.conf");
        if stamp(&[&conf, theme.as_deref().unwrap_or("")]) == old {
            return false;
        }
        if !self.follow_btop_at(&dir) {
            // btop.conf went away: back to bedside's own settings
            self.following = None;
            self.apply_own(self.base.clone());
        }
        true
    }

    /// Save what was changed by hand since `config.toml` was read or last
    /// saved: those `[btop]` keys and, when one was picked, the palette.
    /// While btop's config is followed these are bedside's own, not btop's.
    pub fn save_current(&mut self, dst: &Path) -> io::Result<()> {
        let own = if self.following() { self.base.o } else { self.opts };
        let keys = changed_opts(&self.saved, &own);
        let picked = self.picked.then(|| if self.auto.is_some() { "auto" } else { preset_of(&self.theme).unwrap_or("default") });
        if keys.is_empty() && picked.is_none() {
            return Ok(());
        }
        crate::config::edit_file(dst, |text| {
            let mut vals = opt_values(&own);
            vals.retain(|(k, _)| keys.contains(k));
            let text = set_options(text, &vals);
            match picked {
                Some(name) => set_palette(&text, &Palette::Preset(name)),
                None => text,
            }
        })?;
        self.saved = own;
        self.picked = false;
        Ok(())
    }
}

/// Every option of `o` as `[btop]` has it: its key and TOML value, None for
/// the default of one that then has no line (`panels`).
fn opt_values(o: &Opts) -> Vec<(&'static str, Option<String>)> {
    let q = |s: &str| format!("\"{}\"", toml::escape(s));
    let mut v: Vec<(&'static str, Option<String>)> = [
        ("theme_background", o.background),
        ("rounded_corners", o.rounded),
        ("force_tty", o.low_color),
        ("base_10_sizes", o.base_10_sizes),
        ("vim_keys", o.vim_keys),
        ("proc_per_core", o.proc_per_core),
        ("cpu_single_graph", o.single_graph),
        ("cpu_invert_lower", o.invert_lower),
        ("show_coretemp", o.coretemp),
        ("show_cpu_freq", o.cpu_freq),
        ("show_battery", o.battery),
        ("show_battery_watts", o.battery_watts),
        ("net_sync", o.net_sync),
        ("net_auto", o.net_auto),
        ("swap_disk", o.swap_disk),
        ("zfs_arc_cached", o.zfs_arc_cached),
        ("show_io_stat", o.io_stat),
        ("io_mode", o.io_mode),
        ("show_uptime", o.uptime),
    ]
    .into_iter()
    .map(|(k, b)| (k, Some(b.to_string())))
    .collect();
    v.extend([
        ("graph_symbol", Some(q(o.graph_symbol.as_str()))),
        ("temp_scale", Some(q(o.temp_scale.as_str()))),
        ("cpu_graph_upper", Some(q(o.cpu_upper.as_str()))),
        ("cpu_graph_lower", Some(q(o.cpu_lower.as_str()))),
        ("net_download", Some(o.net_download_mbit.to_string())),
        ("net_upload", Some(o.net_upload_mbit.to_string())),
        ("update_ms", Some(o.update_ms.to_string())),
        (
            "follow_btop",
            Some(match o.follow_btop {
                Follow::Auto => q("auto"),
                f => (f == Follow::On).to_string(),
            }),
        ),
        ("panels", panels_str(&o.panels).map(|p| q(&p))),
    ]);
    v
}

/// The keys of the options `a` and `b` differ in.
fn changed_opts(a: &Opts, b: &Opts) -> Vec<&'static str> {
    if a == b {
        return Vec::new();
    }
    opt_values(a).into_iter().zip(opt_values(b)).filter(|(x, y)| x != y).map(|(x, _)| x.0).collect()
}

/// Give `to` the value `from` has for option `key`.
fn copy_opt(to: &mut Opts, from: &Opts, key: &str) {
    match opt_values(from).into_iter().find(|(k, _)| *k == key) {
        Some((k, Some(v))) => {
            apply_opt(to, k, &toml::string(&v));
        }
        _ => to.panels = from.panels,
    }
}

/// Whether `[section]` of `text` has a line for `key`.
fn has_line(text: &str, section: &str, key: &str) -> bool {
    toml::lines(text).any(|l| l.section == section && matches!(l.kind, toml::Kind::Pair(k, _) if k == key))
}

/// Config text `text` with these `[btop]` options, each on its own line if
/// it has one. A default without a line gets none, so a later default is
/// not pinned; nothing else in the file changes.
fn set_options(text: &str, vals: &[(&'static str, Option<String>)]) -> String {
    let mut defaults = opt_values(&Opts::DEFAULT);
    defaults.extend(text_values(&TextOpts::default()));
    let mut set: Vec<(&str, Option<String>)> = Vec::new();
    for (k, v) in vals {
        // `low_color` is the same option: the line there is the one to change
        let alias = if *k == "force_tty" && has_line(text, "btop", "low_color") { Some("low_color") } else { None };
        set.extend(alias.map(|a| (a, v.clone())));
        if has_line(text, "btop", k) || alias.is_none() && !defaults.contains(&(*k, v.clone())) {
            set.push((k, v.clone()));
        }
    }
    if set.is_empty() { text.to_string() } else { crate::config::set_keys(text, "btop", &set) }
}

/// What `[theme]` is set to: a built-in palette (or `auto`) by name, or
/// every colour.
enum Palette {
    Preset(&'static str),
    Colours(Box<Theme>),
}

/// Config text `text` with `[theme]` set to `p`. Colour keys would override
/// a preset, and a preset is not what a custom palette starts from: those
/// lines go. `dark`, `light`, unknown keys and comments stay.
fn set_palette(text: &str, p: &Palette) -> String {
    let mut set: Vec<(&str, Option<String>)> = Vec::new();
    match p {
        Palette::Preset(name) => {
            set.push(("preset", Some(format!("\"{name}\""))));
            for l in toml::lines(text).filter(|l| l.section == "theme") {
                if let toml::Kind::Pair(k, _) = l.kind
                    && is_theme_key(k)
                    && !["preset", "dark", "light"].contains(&k)
                {
                    set.push((k, None));
                }
            }
            crate::config::set_keys(text, "theme", &set)
        }
        Palette::Colours(t) => {
            let colours = colour_values(t);
            set.push(("preset", None));
            set.extend(colours.iter().map(|(k, v)| (k.as_str(), Some(format!("\"{v}\"")))));
            crate::config::set_keys(text, "theme", &set)
        }
    }
}

/// "#rrggbb", "#gg" (grey) or "r g b" (decimal). None for anything else,
/// including "" (unset in the theme).
pub fn parse_color(v: &str) -> Option<Ink> {
    let t = v.trim_matches(|c| c == ' ' || c == '\t');
    if let Some(h) = t.strip_prefix('#') {
        if h.len() == 6 {
            let x = u32::from_str_radix(h, 16).ok()?;
            return Some(hex(x));
        }
        if h.len() == 2 {
            let x = u8::from_str_radix(h, 16).ok()?;
            return Some(Ink::rgb(x, x, x));
        }
    }
    let mut it = t.split([' ', '\t']).filter(|s| !s.is_empty());
    let mut c = [0u8; 3];
    for p in &mut c {
        *p = it.next()?.parse().ok()?;
    }
    if it.next().is_some() {
        return None;
    }
    Some(Ink::rgb(c[0], c[1], c[2]))
}

fn avg(a: u8, b: u8) -> u8 {
    (a as u16 + b as u16).div_ceil(2) as u8
}

/// Apply one `[btop]` option key/value; returns true when recognized.
pub fn apply_opt(o: &mut Opts, key: &str, val: &str) -> bool {
    let yes = val == "true" || val == "True";
    match key {
        "theme_background" => o.background = yes,
        "rounded_corners" => o.rounded = yes,
        "cpu_single_graph" => o.single_graph = yes,
        "cpu_invert_lower" => o.invert_lower = yes,
        "show_coretemp" => o.coretemp = yes,
        "show_cpu_freq" => o.cpu_freq = yes,
        "show_battery" => o.battery = yes,
        "show_battery_watts" => o.battery_watts = yes,
        "net_sync" => o.net_sync = yes,
        "net_auto" => o.net_auto = yes,
        "net_download" => {
            if let Ok(n) = val.trim().parse::<u64>() {
                o.net_download_mbit = n;
            }
        }
        "net_upload" => {
            if let Ok(n) = val.trim().parse::<u64>() {
                o.net_upload_mbit = n;
            }
        }
        "swap_disk" => o.swap_disk = yes,
        "zfs_arc_cached" => o.zfs_arc_cached = yes,
        "show_io_stat" => o.io_stat = yes,
        "io_mode" => o.io_mode = yes,
        "show_uptime" => o.uptime = yes,
        "force_tty" | "low_color" => o.low_color = yes,
        "base_10_sizes" => o.base_10_sizes = yes,
        "vim_keys" => o.vim_keys = yes,
        "proc_per_core" => o.proc_per_core = yes,
        "panels" => o.panels = panels_of(val.trim().trim_matches('"')),
        "follow_btop" => {
            o.follow_btop = match val.trim() {
                "auto" | "Auto" => Follow::Auto,
                _ if yes => Follow::On,
                _ => Follow::Off,
            }
        }
        "graph_symbol" => {
            if let Some(sym) = Symbol::parse(val) {
                o.graph_symbol = sym;
            }
        }
        "temp_scale" => {
            if let Some(sc) = TempScale::parse(val) {
                o.temp_scale = sc;
            }
        }
        "cpu_graph_upper" => {
            if let Some(st) = CpuStat::parse(val) {
                o.cpu_upper = st;
            }
        }
        "cpu_graph_lower" => {
            if let Some(st) = CpuLower::parse(val) {
                o.cpu_lower = st;
            }
        }
        "update_ms" => {
            if val.eq_ignore_ascii_case("auto") {
                o.update_ms = 0;
            } else if let Ok(n) = val.trim().parse::<u32>() {
                o.update_ms = if n == 0 { 0 } else { n.clamp(200, 60_000) };
            }
        }
        _ => return false,
    }
    true
}

/// The `[btop]` options that are booleans (`follow_btop` also takes auto).
pub const BOOL_OPTS: [&str; 20] = [
    "theme_background", "rounded_corners", "cpu_single_graph", "cpu_invert_lower", "show_coretemp", "show_cpu_freq", "show_battery", "show_battery_watts",
    "net_sync", "net_auto", "swap_disk", "zfs_arc_cached", "show_io_stat", "io_mode", "show_uptime", "force_tty", "low_color", "base_10_sizes", "vim_keys",
    "proc_per_core",
];

/// Whether `key` is a `[btop]` option.
pub fn is_opt_key(key: &str) -> bool {
    apply_opt_text(&mut Opts::default(), &mut TextOpts::default(), key, "")
}

/// Whether `key` is a `[theme]` key: `preset`, `dark`, `light` or a colour.
pub fn is_theme_key(key: &str) -> bool {
    let mut t = DEFAULT_THEME;
    apply_entries(&mut t, &[(key, "#010203")]);
    ["preset", "dark", "light"].contains(&key)
        || t != DEFAULT_THEME
        || GRADS.iter().any(|g| key.strip_prefix(g).and_then(|p| p.strip_prefix('_')).is_some_and(|p| ["start", "mid", "end"].contains(&p)))
}

/// Apply one `[btop]` option key/value into both `Opts` and `TextOpts`.
pub fn apply_opt_text(o: &mut Opts, t: &mut TextOpts, key: &str, val: &str) -> bool {
    if apply_opt(o, key, val) {
        return true;
    }
    match key {
        "net_iface" => t.net_iface = val.trim().to_string(),
        "disks_filter" => t.disks_filter = val.trim().to_string(),
        "custom_cpu_name" => t.custom_cpu_name = val.trim().to_string(),
        _ => return false,
    }
    true
}

/// The config's `[btop]` entries (`Config::btop_entries`) applied in order
/// over the defaults.
pub fn opts_from_entries(entries: &[(String, String)]) -> (Opts, TextOpts) {
    let (mut o, mut t) = (Opts::default(), TextOpts::default());
    for (k, v) in entries {
        apply_opt_text(&mut o, &mut t, k, v);
    }
    (o, t)
}

/// The gradients of a theme, `NAME_start`, `NAME_mid` and `NAME_end`.
const GRADS: [&str; 9] = ["temp", "cpu", "free", "cached", "available", "used", "download", "upload", "process"];

/// Apply `(key, value)` theme colour entries (from `[theme]` in `config.toml`
/// or a btop `.theme` file) over `t`. Gradients follow btop: an unset mid
/// makes a two-stop gradient, an unset end a flat colour.
pub fn apply_entries<K: AsRef<str>, V: AsRef<str>>(t: &mut Theme, entries: &[(K, V)]) {
    let mut stops: [[Option<Ink>; 3]; 9] = [[None; 3]; 9];
    let mut seen = [false; 9];
    for (rk, rv) in entries {
        let key = rk.as_ref();
        let val = rv.as_ref();
        let col = parse_color(val);
        let field: Option<&mut Ink> = match key {
            "main_bg" => Some(&mut t.main_bg),
            "main_fg" => Some(&mut t.main_fg),
            "title" => Some(&mut t.title),
            "hi_fg" => Some(&mut t.hi_fg),
            "inactive_fg" => Some(&mut t.inactive_fg),
            "graph_text" => Some(&mut t.graph_text),
            "meter_bg" => Some(&mut t.meter_bg),
            "div_line" => Some(&mut t.div_line),
            "cpu_box" => Some(&mut t.cpu_box),
            "mem_box" => Some(&mut t.mem_box),
            "net_box" => Some(&mut t.net_box),
            "proc_box" => Some(&mut t.proc_box),
            _ => None,
        };
        if let (Some(f), Some(c)) = (field, col) {
            *f = c;
        }
        for (gi, g) in GRADS.iter().enumerate() {
            let Some(part) = key.strip_prefix(g).and_then(|p| p.strip_prefix('_')) else { continue };
            let k = match part {
                "start" => 0,
                "mid" => 1,
                "end" => 2,
                _ => continue,
            };
            stops[gi][k] = col;
            seen[gi] = true;
        }
    }
    let fields: [&mut Grad; 9] =
        [&mut t.temp, &mut t.cpu, &mut t.free, &mut t.cached, &mut t.available, &mut t.used, &mut t.download, &mut t.upload, &mut t.process];
    for (gi, f) in fields.into_iter().enumerate() {
        if !seen[gi] {
            continue;
        }
        let Some(s0) = stops[gi][0] else { continue };
        let e = stops[gi][2].unwrap_or(s0);
        let m = stops[gi][1].unwrap_or_else(|| {
            let (a, b) = (s0.rgb8(), e.rgb8());
            Ink::rgb(avg(a.0, b.0), avg(a.1, b.1), avg(a.2, b.2))
        });
        *f = Grad { s: s0, m, e };
    }
}

/// Apply a btop `.theme` file over `t`.
pub fn parse_theme(t: &mut Theme, text: &str) {
    let mut entries: Vec<(&str, &str)> = Vec::new();
    for raw in text.split('\n') {
        let line = raw.trim_matches(|c| c == ' ' || c == '\t' || c == '\r');
        let Some(rest) = line.strip_prefix("theme[") else { continue };
        let Some(close) = rest.find(']') else { continue };
        let key = &rest[..close];
        let Some(eq) = rest[close..].find('=') else { continue };
        let val = rest[close + eq + 1..].trim_matches(|c| c == ' ' || c == '\t' || c == '"' || c == '\'');
        entries.push((key, val));
    }
    apply_entries(t, &entries);
}

/// Read `btop.conf`: returns `(color_theme, skipped_keys)` and fills `o` and
/// `text_opts` for every option bedside implements. Unimplemented keys are
/// returned in file order (deduplicated) so `import-btop` can report and skip
/// them.
pub fn parse_conf_text(o: &mut Opts, to: &mut TextOpts, text: &str) -> (Option<String>, Vec<String>) {
    let mut theme = None;
    let mut skipped: Vec<String> = Vec::new();
    for raw in text.split('\n') {
        let line = raw.trim_matches(|c| c == ' ' || c == '\t' || c == '\r');
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some(eq) = line.find('=') else { continue };
        let key = line[..eq].trim_matches(|c| c == ' ' || c == '\t');
        let val = line[eq + 1..].trim_matches(|c| c == ' ' || c == '\t' || c == '"');
        if key == "color_theme" {
            theme = Some(val.to_string());
        } else if !apply_opt_text(o, to, key, val) && !key.is_empty() && !skipped.iter().any(|k| k == key) {
            skipped.push(key.to_string());
        }
    }
    (theme, skipped)
}

fn hex_str(ink: Ink) -> String {
    let (r, g, b) = ink.rgb8();
    format!("#{r:02x}{g:02x}{b:02x}")
}

/// The string options as `[btop]` has them (see [`opt_values`]).
fn text_values(to: &TextOpts) -> Vec<(&'static str, Option<String>)> {
    [("net_iface", &to.net_iface), ("disks_filter", &to.disks_filter), ("custom_cpu_name", &to.custom_cpu_name)]
        .map(|(k, v)| (k, Some(format!("\"{}\"", toml::escape(v)))))
        .to_vec()
}

/// Every colour of `t` as `[theme]` has it.
fn colour_values(t: &Theme) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = [
        ("main_bg", t.main_bg),
        ("main_fg", t.main_fg),
        ("title", t.title),
        ("hi_fg", t.hi_fg),
        ("inactive_fg", t.inactive_fg),
        ("graph_text", t.graph_text),
        ("meter_bg", t.meter_bg),
        ("div_line", t.div_line),
        ("cpu_box", t.cpu_box),
        ("mem_box", t.mem_box),
        ("net_box", t.net_box),
        ("proc_box", t.proc_box),
    ]
    .map(|(k, v)| (k.to_string(), hex_str(v)))
    .to_vec();
    for (k, g) in GRADS.iter().zip([t.temp, t.cpu, t.free, t.cached, t.available, t.used, t.download, t.upload, t.process]) {
        out.extend([("start", g.s), ("mid", g.m), ("end", g.e)].map(|(p, c)| (format!("{k}_{p}"), hex_str(c))));
    }
    out
}

fn read_small(path: &str) -> Option<String> {
    let b = crate::sys::read_file(path, 64 * 1024).ok()?;
    Some(String::from_utf8_lossy(&b).into_owned())
}

fn btop_config_dir() -> Option<String> {
    if let Some(x) = crate::sys::getenv("XDG_CONFIG_HOME").filter(|x| !x.is_empty()) {
        return Some(format!("{x}/btop"));
    }
    crate::sys::getenv("HOME").map(|h| format!("{h}/.config/btop"))
}

/// A btop theme by `color_theme` value: a path, or a name looked up in each
/// of `dirs`' `themes/` and then btop's installed themes. Its path and text.
fn find_theme(name: &str, dirs: &[&str]) -> Option<(String, String)> {
    if name.contains('/') || cfg!(windows) && name.contains('\\') {
        return read_small(name).map(|t| (name.to_string(), t));
    }
    dirs.iter().copied().chain(["/usr/share/btop", "/usr/local/share/btop", "/opt/homebrew/share/btop"]).filter(|d| !d.is_empty()).find_map(|d| {
        let p = format!("{d}/themes/{name}.theme");
        read_small(&p).map(|t| (p, t))
    })
}

/// Omarchy drives btop's theme from its own theme switcher.
fn omarchy() -> bool {
    let Some(home) = crate::sys::getenv("HOME").filter(|h| !h.is_empty()) else { return false };
    [".local/state/omarchy/current/theme", ".config/omarchy/current/theme"].iter().any(|p| std::path::Path::new(&format!("{home}/{p}")).is_dir())
}

/// A cheap fingerprint of files: size, modification time and (on Unix) the
/// inode, following links. Omarchy swaps the whole theme directory.
fn stamp(paths: &[&str]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for p in paths {
        match std::fs::metadata(p) {
            Ok(m) => {
                m.len().hash(&mut h);
                m.modified().ok().hash(&mut h);
                #[cfg(unix)]
                std::os::unix::fs::MetadataExt::ino(&m).hash(&mut h);
            }
            Err(_) => 0u8.hash(&mut h),
        }
    }
    h.finish()
}

/// Config text `text` with the options of btop.conf text `conf` and the
/// palette `p` (None: the one it has). The options btop.conf does not set,
/// bedside's own among them, stay as they are.
fn import_into(text: &str, conf: &str, low_color: bool, p: Option<&Palette>) -> String {
    let mut cfg = crate::config::Config::default();
    // a config that does not load is refused when it is written
    let _ = crate::config::apply(&mut cfg, text);
    let (mut o, mut to) = opts_from_entries(&cfg.btop_entries);
    let values = |o: &Opts, to: &TextOpts| [opt_values(o), text_values(to)].concat();
    let before = values(&o, &to);
    parse_conf_text(&mut o, &mut to, conf);
    o.low_color |= low_color;
    let vals: Vec<_> = values(&o, &to).into_iter().zip(before).filter(|(new, old)| new != old).map(|(new, _)| new).collect();
    let text = set_options(text, &vals);
    p.map_or_else(|| text.clone(), |p| set_palette(&text, p))
}

/// `bedside import-btop [--from PATH] [--theme NAME|PATH] [--config PATH] [--dry-run]`:
/// one-shot import of `btop.conf` and its resolved theme colours into bedside's
/// own `config.toml`. Reports any unsupported btop.conf keys and skips them;
/// a theme that is not found is an error, and nothing is written.
pub fn import_btop(from: Option<&str>, theme_over: Option<&str>, config_path: Option<&str>, dry_run: bool) -> io::Result<()> {
    let bdir = btop_config_dir().unwrap_or_default();
    let src = match from {
        Some(p) => p.to_string(),
        None if !bdir.is_empty() => format!("{bdir}/btop.conf"),
        None => return Err(io::Error::new(io::ErrorKind::NotFound, "HOME not set; pass --from PATH")),
    };
    let conf = match crate::sys::read_file(&src, 64 * 1024) {
        Ok(b) => String::from_utf8_lossy(&b).into_owned(),
        Err(e) if from.is_none() && theme_over.is_some() && e.kind() == io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(io::Error::new(e.kind(), format!("{src}: {e}"))),
    };
    let (conf_theme, skipped) = parse_conf_text(&mut Opts::default(), &mut TextOpts::default(), &conf);
    let name = theme_over.map(str::to_string).or(conf_theme);
    let mut low_color = false;
    let (palette, theme_src) = match name.as_deref() {
        None => (None, "unchanged".to_string()),
        Some(n) if n.eq_ignore_ascii_case("TTY") => {
            low_color = true;
            (Some(Palette::Preset("default")), "TTY (16-color)".to_string())
        }
        Some(n) if n.is_empty() || n.eq_ignore_ascii_case("Default") => (Some(Palette::Preset("default")), "Default (built-in)".to_string()),
        Some(n) => {
            let parent = Path::new(&src).parent().and_then(|p| p.to_str()).unwrap_or("");
            match (find_theme(n, &[parent, bdir.as_str()]), preset_name(n)) {
                (Some((p, t)), _) => {
                    let mut theme = DEFAULT_THEME;
                    parse_theme(&mut theme, &t);
                    (Some(preset_of(&theme).map_or_else(|| Palette::Colours(Box::new(theme)), Palette::Preset)), p)
                }
                (None, Some(k)) => (Some(Palette::Preset(k)), format!("{k} (bedside built-in)")),
                (None, None) => {
                    return Err(io::Error::new(
                        io::ErrorKind::NotFound,
                        format!(
                            "theme '{n}' not found, nothing written; --theme picks another (a .theme file, or one of {})",
                            PRESETS.map(|(k, _)| k).join(", ")
                        ),
                    ));
                }
            }
        }
    };
    if !skipped.is_empty() {
        eprintln!("skipped {} unsupported btop.conf keys: {}", skipped.len(), skipped.join(", "));
    }
    let dst: PathBuf = match config_path {
        Some(p) => PathBuf::from(p),
        None => crate::config::default_path(),
    };
    if dry_run {
        let text = match crate::sys::read_file(&dst, 1 << 20) {
            Ok(b) => String::from_utf8_lossy(&b).into_owned(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(io::Error::new(e.kind(), format!("{}: {e}", dst.display()))),
        };
        for l in toml::lines(&import_into(&text, &conf, low_color, palette.as_ref())).filter(|l| l.section == "btop" || l.section == "theme") {
            println!("{}", l.text);
        }
        return Ok(());
    }
    crate::config::edit_file(&dst, |text| import_into(text, &conf, low_color, palette.as_ref()))?;
    println!("imported {} (theme: {}) -> {}", if conf.is_empty() { "defaults" } else { src.as_str() }, theme_src, dst.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bool_opts_are_the_boolean_options() {
        for k in BOOL_OPTS {
            let (mut a, mut b) = (Opts::default(), Opts::default());
            assert!(apply_opt(&mut a, k, "true") && apply_opt(&mut b, k, "false"), "{k}");
            assert!(format!("{a:?}") != format!("{b:?}"), "{k} is not a boolean");
        }
    }

    #[test]
    fn theme_colours_hex_grey_decimal() {
        assert_eq!(parse_color("#2d353b"), Some(Ink::rgb(0x2d, 0x35, 0x3b)));
        assert_eq!(parse_color("#60"), Some(Ink::rgb(0x60, 0x60, 0x60)));
        assert_eq!(parse_color("10 20 30"), Some(Ink::rgb(10, 20, 30)));
        assert_eq!(parse_color(""), None);
    }

    #[test]
    fn theme_file_overrides_the_default() {
        let mut t = DEFAULT_THEME;
        parse_theme(
            &mut t,
            "# comment\ntheme[main_bg]=\"#2d353b\"\ntheme[cpu_box]=\"#d699b6\"\ntheme[cpu_start]=\"#83c092\"\ntheme[cpu_mid]=\"#7fbbb3\"\n\
             theme[cpu_end]=\"#d699b6\"\ntheme[temp_start]=\"#000000\"\ntheme[temp_mid]=\"\"\ntheme[temp_end]=\"#ffffff\"\n\
             theme[used_start]=\"#a7c080\"\ntheme[used_mid]=\"\"\ntheme[used_end]=\"\"\n",
        );
        assert_eq!(t.main_bg, Ink::rgb(0x2d, 0x35, 0x3b));
        assert_eq!(t.cpu_box, Ink::rgb(0xd6, 0x99, 0xb6));
        assert_eq!(t.cpu.m, Ink::rgb(0x7f, 0xbb, 0xb3));
        assert_eq!(t.temp.m, Ink::rgb(0x80, 0x80, 0x80)); // two-stop
        assert_eq!(t.used.s, t.used.e); // flat
        assert_eq!(t.net_box, DEFAULT_THEME.net_box);
    }

    #[test]
    fn btop_conf_options() {
        let mut o = Opts::default();
        let mut to = TextOpts::default();
        let (name, skipped) = parse_conf_text(
            &mut o,
            &mut to,
            "color_theme = \"current\"\ntheme_background = false\nrounded_corners = true\ncpu_single_graph = false\nshow_coretemp = false\nnet_sync = true\nupdate_ms = 1500\nclock_format = \"%X\"\nvim_keys = true\ngraph_symbol = \"block\"\ntemp_scale = \"fahrenheit\"\nbase_10_sizes = true\nio_mode = true\ncpu_graph_upper = \"user\"\ncpu_graph_lower = \"system\"\nnet_iface = \"en0\"\ndisks_filter = \"exclude=/boot\"\ncustom_cpu_name = \"My CPU\"\nproc_per_core = false\n",
        );
        assert!(!o.proc_per_core);
        assert_eq!(name.as_deref(), Some("current"));
        assert!(!o.background && o.rounded && !o.coretemp && o.net_sync && o.vim_keys && o.base_10_sizes && o.io_mode);
        assert_eq!(o.update_ms, 1500);
        assert_eq!(o.graph_symbol, Symbol::Block);
        assert_eq!(o.temp_scale, TempScale::Fahrenheit);
        assert_eq!(o.cpu_upper, CpuStat::User);
        assert_eq!(o.cpu_lower, CpuLower::System);
        assert_eq!(to.net_iface, "en0");
        assert_eq!(to.disks_filter, "exclude=/boot");
        assert_eq!(to.custom_cpu_name, "My CPU");
        assert_eq!(skipped, vec!["clock_format"]);
    }

    /// `[btop]` and `[theme]` as the config reader hands them to the TUI.
    fn read(text: &str) -> (Opts, TextOpts, Vec<(String, String)>) {
        let mut cfg = crate::config::Config::default();
        crate::config::apply(&mut cfg, text).unwrap();
        let (o, to) = opts_from_entries(&cfg.btop_entries);
        (o, to, cfg.theme_entries)
    }

    /// Every option and colour reads back as it was written.
    #[test]
    fn options_and_colours_round_trip() {
        let o = Opts {
            background: false,
            rounded: false,
            graph_symbol: Symbol::Tty,
            temp_scale: TempScale::Kelvin,
            low_color: true,
            base_10_sizes: true,
            io_mode: true,
            vim_keys: true,
            cpu_upper: CpuStat::User,
            cpu_lower: CpuLower::Gpu,
            net_auto: false,
            net_download_mbit: 500,
            net_upload_mbit: 250,
            update_ms: 2000,
            follow_btop: Follow::Off,
            panels: panels_of("cpu gpu"),
            ..Opts::default()
        };
        let to = TextOpts { net_iface: "en0".into(), disks_filter: "/ /home".into(), custom_cpu_name: "Custom \"x\"".into() };
        let text = set_options("", &[opt_values(&o), text_values(&to)].concat());
        assert_eq!((read(&text).0, read(&text).1), (o, to));
        assert!(!text.contains("show_uptime"), "a default is not written: {text}");
        assert_eq!(set_options("x = 1\n", &opt_values(&Opts::default())), "x = 1\n");
        for k in changed_opts(&Opts::default(), &o) {
            let mut c = Opts::default();
            copy_opt(&mut c, &o, k);
            assert_eq!(changed_opts(&Opts::default(), &c), [k]);
        }
        // `low_color` is `force_tty`: its line is the one that changes
        assert_eq!(set_options("[btop]\nlow_color = true # x\n", &[("force_tty", Some("false".into()))]), "[btop]\nlow_color = false # x\n");

        let t = Theme { main_bg: hex(0x2d353b), cpu_box: hex(0xa7c080), ..DUSK_THEME };
        let text = set_palette("[theme]\npreset = \"dusk\"\ndark = \"mono\"\nmine = 1\n", &Palette::Colours(Box::new(t)));
        assert!(text.starts_with("[theme]\ndark = \"mono\"\nmine = 1\nmain_bg = \"#2d353b\"\n") && !text.contains("preset"), "{text}");
        assert_eq!(resolve_theme(&read(&text).2), t);
        assert_eq!(set_palette(&text, &Palette::Preset("light")), "[theme]\ndark = \"mono\"\nmine = 1\npreset = \"light\"\n");
    }

    /// A change in the TUI edits its own key: comments, unknown keys, the
    /// order of the file and edits made meanwhile in an editor stay.
    #[test]
    fn a_change_rewrites_only_its_line() {
        let dir = crate::store::TmpDir::new("btop-keys");
        let dst = dir.0.join("config.toml");
        let text = "interval = 2\n\n[btop] # looks\n# corners\nrounded_corners = true   # round\nfancy = 1\n\n[theme]\ndark = \"dusk\"\ncpu_box = \"#112233\" # mine\npreset = \"auto\"\n\n[hosts]\nnas = \"192.0.2.2:7777\"\n";
        std::fs::write(&dst, text).unwrap();
        let mut look = Look::default();
        let (o, to, theme) = read(text);
        look.apply_config_in(o, to, &theme, None);
        look.save_current(&dst).unwrap();
        assert_eq!(std::fs::read_to_string(&dst).unwrap(), text, "nothing changed, nothing written");
        look.update_opts(|o| o.rounded = false);
        // edited by hand since the TUI read it
        let text = text.replace("interval = 2", "interval = 5").replace("fancy = 1", "fancy = 1\nvim_keys = true");
        std::fs::write(&dst, &text).unwrap();
        look.save_current(&dst).unwrap();
        let want = text.replace("rounded_corners = true   # round", "rounded_corners = false  # round");
        assert_eq!(std::fs::read_to_string(&dst).unwrap(), want);
        // back to the default: the line there says so; one without a line gets none
        look.update_opts(|o| o.rounded = true);
        look.update_opts(|o| o.uptime = false);
        look.save_current(&dst).unwrap();
        look.update_opts(|o| o.uptime = true);
        look.save_current(&dst).unwrap();
        let want = text.replace("vim_keys = true", "vim_keys = true\nshow_uptime = true");
        assert_eq!(std::fs::read_to_string(&dst).unwrap(), want);
        // a palette picked: the colour keys that would override it go
        look.next_preset();
        look.save_current(&dst).unwrap();
        let want = want.replace("cpu_box = \"#112233\" # mine\npreset = \"auto\"", "preset = \"default\"");
        assert_eq!(std::fs::read_to_string(&dst).unwrap(), want);
        // round to auto: with the dark side the config names
        for _ in 0..PRESETS.len() {
            look.next_preset();
        }
        assert!(look.is_auto());
        assert_eq!(look.theme(), &DUSK_THEME);
        // a save that fails is tried again by the next one
        std::fs::write(&dst, b"\xff").unwrap();
        assert!(look.save_current(&dst).is_err());
        std::fs::write(&dst, "").unwrap();
        look.save_current(&dst).unwrap();
        assert_eq!(std::fs::read_to_string(&dst).unwrap(), "\n[theme]\npreset = \"auto\"\n".trim_start());
    }

    /// `import-btop` changes what btop.conf sets and the palette; a theme
    /// that is not there changes nothing.
    #[test]
    fn import_keeps_bedsides_own_settings() {
        let dir = crate::store::TmpDir::new("import-btop");
        let (conf, dst) = (dir.0.join("btop.conf"), dir.0.join("config.toml"));
        let (conf_s, dst_s) = (conf.to_str().unwrap(), dst.to_str().unwrap());
        let own =
            "[btop]\npanels = \"cpu proc\" # two\nfollow_btop = false\nnet_iface = \"en0\"\nvim_keys = true\n\n[theme]\npreset = \"dusk\"\nlight = \"mono\"\n";
        std::fs::write(&dst, own).unwrap();
        std::fs::write(&conf, "color_theme = \"nowhere\"\nvim_keys = False\nshow_uptime = True\nio_mode = True\n").unwrap();
        let e = import_btop(Some(conf_s), None, Some(dst_s), false).unwrap_err().to_string();
        assert!(e.contains("theme 'nowhere' not found"), "{e}");
        assert!(import_btop(Some(conf_s), Some("typo"), Some(dst_s), false).is_err());
        assert_eq!(std::fs::read_to_string(&dst).unwrap(), own);
        import_btop(Some(conf_s), Some("light"), Some(dst_s), true).unwrap();
        assert_eq!(std::fs::read_to_string(&dst).unwrap(), own, "a dry run writes nothing");
        import_btop(Some(conf_s), Some("light"), Some(dst_s), false).unwrap();
        let want = own.replace("vim_keys = true", "vim_keys = false\nio_mode = true").replace("dusk", "light");
        assert_eq!(std::fs::read_to_string(&dst).unwrap(), want);
        // no theme named anywhere: the palette stays; a theme file: its colours
        std::fs::write(&conf, "io_mode = False\n").unwrap();
        import_btop(Some(conf_s), None, Some(dst_s), false).unwrap();
        assert_eq!(std::fs::read_to_string(&dst).unwrap(), want.replace("io_mode = true", "io_mode = false"));
        std::fs::write(dir.0.join("my.theme"), "theme[main_bg]=\"#2d353b\"\n").unwrap();
        import_btop(Some(conf_s), Some(dir.0.join("my.theme").to_str().unwrap()), Some(dst_s), false).unwrap();
        let (_, _, theme) = read(&std::fs::read_to_string(&dst).unwrap());
        assert_eq!(resolve_theme(&theme), Theme { main_bg: hex(0x2d353b), ..DEFAULT_THEME });
    }

    #[test]
    fn presets_are_distinct_and_named() {
        for (i, (a, ta)) in PRESETS.iter().enumerate() {
            assert_eq!(preset(a), Some(*ta));
            assert_eq!(preset(&a.to_ascii_uppercase()), Some(*ta));
            assert_eq!(preset_of(ta), Some(*a));
            for (b, tb) in &PRESETS[i + 1..] {
                assert_ne!(ta, tb, "{a} == {b}");
            }
        }
        assert_eq!(preset("nope"), None);
        // The light palette draws dark text, so it reads on a light terminal
        // when theme_background = false.
        let lum = |i: Ink| {
            let (r, g, b) = i.rgb8();
            (r as u32 * 299 + g as u32 * 587 + b as u32 * 114) / 1000
        };
        assert!(lum(LIGHT_THEME.main_fg) < 80 && lum(LIGHT_THEME.main_bg) > 230);
        assert!(lum(DARK_THEME.main_fg) > 180 && lum(DARK_THEME.main_bg) < 40);
    }

    /// With red and green seen as one, low, middle and high values still
    /// differ in `colorblind`, in lightness or in blue.
    #[test]
    fn the_colorblind_palette_does_not_need_red_and_green() {
        let seen = |i: Ink| {
            let (r, g, b) = i.rgb8();
            let (r, g, b) = (i32::from(r), i32::from(g), i32::from(b));
            ((r * 3 + g * 6 + b) / 10, b)
        };
        let t = COLORBLIND_THEME;
        let apart = |a: Ink, b: Ink| {
            let (a, b) = (seen(a), seen(b));
            (a.0 - b.0).abs() + (a.1 - b.1).abs()
        };
        for g in [t.cpu, t.temp, t.process] {
            assert!(apart(g.s, g.m) > 80 && apart(g.m, g.e) > 80 && apart(g.s, g.e) > 80);
        }
        assert!(apart(t.download.m, t.upload.m) > 80);
    }

    #[test]
    fn preset_entries_resolve_and_colours_override() {
        let e = [("preset", "light")];
        assert_eq!(resolve_theme(&e), LIGHT_THEME);
        let e = [("preset", "Dusk"), ("cpu_box", "#112233")];
        let t = resolve_theme(&e);
        assert_eq!(t.cpu_box, Ink::rgb(0x11, 0x22, 0x33));
        assert_eq!(t.main_bg, DUSK_THEME.main_bg);
        assert_eq!(preset_of(&t), None);
        let none: [(&str, &str); 0] = [];
        assert_eq!(resolve_theme(&none), Auto::default().theme(false));
        assert_eq!(resolve_theme(&[("preset", "missing")]), DEFAULT_THEME);
    }

    #[test]
    fn preset_persists_by_name_and_cycles_live() {
        let dir = crate::store::TmpDir::new("theme-preset");
        let dst = dir.0.join("config.toml");
        std::fs::write(&dst, "interval = 2\n\n[theme]\nmain_bg = \"#000000\"\n").unwrap();
        let mut look = Look::default();
        let mut seen = Vec::new();
        for _ in 0..PRESETS.len() + 1 {
            look.next_preset();
            seen.push(look.theme_name());
            look.save_current(&dst).unwrap();
            let text = std::fs::read_to_string(&dst).unwrap();
            let want = if look.is_auto() { "auto" } else { look.theme_name() };
            assert!(text.contains(&format!("preset = \"{want}\"")), "{text}");
            assert!(!text.contains("main_bg"));
            let cfg = crate::config::load(Some(dst.to_str().unwrap())).unwrap();
            assert_eq!(cfg.interval, 2);
            assert_eq!(&resolve_theme(&cfg.theme_entries), look.theme());
            assert_eq!(resolve_auto(&cfg.theme_entries).is_some(), look.is_auto());
        }
        assert_eq!(seen, ["dark", "light", "dusk", "mono", "colorblind", "auto (dark)", "default"]);
        // a custom palette cycles to auto
        let mut custom = DARK_THEME;
        custom.hi_fg = Ink::rgb(1, 2, 3);
        look.theme = custom;
        assert_eq!(look.theme_name(), "custom");
        look.next_preset();
        assert_eq!(look.theme_name(), "auto (dark)");
    }

    #[test]
    fn auto_follows_the_terminal_background() {
        // no palette configured, or preset = "auto": follow the terminal
        let none: [(&str, &str); 0] = [];
        assert_eq!(resolve_auto(&none), Some(Auto::default()));
        assert!(resolve_auto(&[("preset", "Auto")]).is_some());
        assert_eq!(resolve_auto(&[("preset", "dark")]), None);
        assert_eq!(resolve_auto(&[("main_bg", "#123456")]), None, "a custom palette stays fixed");
        assert_eq!(resolve_auto(&[("preset", "default")]), None);
        // the default palette written out colour by colour is a fixed palette
        let whole = set_palette("", &Palette::Colours(Box::new(Theme { hi_fg: hex(0xb54041), ..DEFAULT_THEME })));
        let cfg_dir = crate::store::TmpDir::new("theme-whole");
        let path = cfg_dir.0.join("config.toml");
        std::fs::write(&path, &whole).unwrap();
        let cfg = crate::config::load(Some(path.to_str().unwrap())).unwrap();
        assert!(cfg.theme_entries.len() > 30 && cfg.warnings.is_empty(), "{:?}", cfg.warnings);
        assert_eq!(resolve_auto(&cfg.theme_entries), None);
        let a = resolve_auto(&[("preset", "auto"), ("dark", "dusk"), ("light", "mono"), ("hi_fg", "#010203")]).unwrap();
        assert_eq!((a.dark, a.light), ("dusk", "mono"));
        assert_eq!(a.theme(false).cpu, DUSK_THEME.cpu);
        assert_eq!(a.theme(true).cpu, MONO_THEME.cpu);
        assert_eq!(a.theme(true).hi_fg, Ink::rgb(1, 2, 3));

        // theme background off: the terminal's own background and text,
        // the side's accents; on: the palette paints everything
        let d = Auto::default().drawn(false, false);
        assert_eq!((d.main_bg, d.main_fg, d.title), (Ink::Default, Ink::Default, Ink::Default));
        assert_eq!((d.cpu, d.div_line), (DEFAULT_THEME.cpu, DEFAULT_THEME.div_line));
        let l = Auto::default().drawn(true, false);
        assert_eq!((l.main_bg, l.cpu), (Ink::Default, LIGHT_THEME.cpu));
        assert_eq!(Auto::default().drawn(true, true), LIGHT_THEME);
        assert_eq!(Auto::default().drawn(false, true), DEFAULT_THEME);
        let o = resolve_auto(&[("preset", "auto"), ("main_bg", "#101010")]).unwrap().drawn(true, false);
        assert_eq!(o.main_bg, Ink::rgb(16, 16, 16), "an explicit background still applies");

        // apply_config_in reads nothing from the environment (no btop
        // config is followed here, whatever the machine has)
        let mut look = Look::default();
        let none: [(&str, &str); 0] = [];
        let o = Opts::default();
        look.apply_config_in(Opts { background: false, ..o }, TextOpts::default(), &none, None);
        assert_eq!(look.theme(), &d);
        assert!(look.set_light(true));
        assert_eq!((look.theme(), look.theme_name()), (&l, "auto (light)"));
        assert!(!look.set_light(true), "no change, no redraw");
        // the theme background on locks the theme to its dark side
        look.set_opts(Opts { background: true, ..o });
        assert_eq!((look.theme(), look.theme_name()), (&DEFAULT_THEME, "auto (dark)"));
        assert!(!look.set_light(true), "the terminal no longer matters");
        look.set_opts(Opts { background: false, ..o });
        assert_eq!(look.theme(), &l, "and follows it again with the background off");
        assert!(look.set_light(false));
        assert_eq!(look.theme(), &d);
        // a fixed preset ignores the terminal
        look.apply_config_in(o, TextOpts::default(), &[("preset", "dusk")], None);
        assert!(!look.set_light(true));
        assert_eq!(look.theme(), &DUSK_THEME);
    }

    #[test]
    fn background_replies_and_scheme_reports() {
        assert_eq!(osc11_light(b"11;rgb:ffff/ffff/ffff"), Some(true));
        assert_eq!(osc11_light(b"11;rgb:1e1e/1e1e/2e2e"), Some(false));
        assert_eq!(osc11_light(b"11;rgb:fa/fa/fa"), Some(true));
        assert_eq!(osc11_light(b"11;rgb:0/0/0"), Some(false));
        assert_eq!(osc11_light(b"11;rgba:ffff/ffff/ffff/ffff"), Some(true));
        assert_eq!(osc11_light(b"11;?"), None);
        assert_eq!(osc11_light(b"10;rgb:ffff/ffff/ffff"), None, "foreground, not background");
        assert_eq!(osc11_light(b"11;rgb:fffff/0/0"), None);
        assert_eq!(scheme_report_light(b"?997;1", b'n'), Some(false));
        assert_eq!(scheme_report_light(b"?997;2", b'n'), Some(true));
        assert_eq!(scheme_report_light(b"?997;2", b'm'), None);
        assert_eq!(colorfgbg_light("15;0"), Some(false));
        assert_eq!(colorfgbg_light("0;15"), Some(true));
        assert_eq!(colorfgbg_light("0;default;7"), Some(true));
        assert_eq!(colorfgbg_light("x"), None);
    }

    #[test]
    fn follows_btops_config_and_theme_switches() {
        let mut look = Look::default();
        let d = crate::store::TmpDir::new("follow-btop");
        let dir = d.0.to_str().unwrap();
        std::fs::create_dir_all(d.0.join("themes")).unwrap();
        std::fs::write(d.0.join("btop.conf"), "color_theme = \"current\"\nrounded_corners = False\nvim_keys = True\n").unwrap();
        let theme = d.0.join("themes/current.theme");
        std::fs::write(&theme, "theme[main_bg]=\"#2d353b\"\ntheme[cpu_box]=\"#d699b6\"\n").unwrap();
        // bedside's own settings: a preset, and a key btop.conf leaves alone
        let mut own = Opts { follow_btop: Follow::On, swap_disk: false, ..Opts::default() };
        own.rounded = true;
        let entries = vec![("preset".to_string(), "dusk".to_string())];
        look.apply_config_in(own, TextOpts::default(), &entries, Some(dir));
        assert!(look.following());
        assert_eq!(look.theme_name(), "btop");
        assert_eq!(look.theme().main_bg, Ink::rgb(0x2d, 0x35, 0x3b));
        let o = *look.opts();
        assert!(!o.rounded && o.vim_keys && !o.swap_disk && o.follow_btop == Follow::On);
        assert!(!look.poll_btop(), "nothing changed");

        // a theme switch: the file is replaced
        std::fs::remove_file(&theme).unwrap();
        std::fs::write(&theme, "theme[main_bg]=\"#282828\"\ntheme[cpu_box]=\"#fabd2f\"\ntheme[title]=\"#ebdbb2\"\n").unwrap();
        assert!(look.poll_btop());
        assert_eq!(look.theme().cpu_box, Ink::rgb(0xfa, 0xbd, 0x2f));
        assert!(!look.poll_btop());

        // saving keeps bedside's own palette and the flag, not btop's colours
        let cfg = d.0.join("config.toml");
        let text = "[btop]\nfollow_btop = true\nswap_disk = false\n\n[theme]\npreset = \"dusk\"\n";
        std::fs::write(&cfg, text).unwrap();
        look.save_current(&cfg).unwrap();
        assert_eq!(std::fs::read_to_string(&cfg).unwrap(), text);
        // a toggle flips what is shown, saves that, and survives a reload
        look.update_opts(|o| o.vim_keys = !o.vim_keys);
        look.update_opts(|o| o.rounded = !o.rounded);
        look.save_current(&cfg).unwrap();
        assert_eq!(std::fs::read_to_string(&cfg).unwrap(), text, "both are the defaults, which need no line");
        look.update_opts(|o| o.temp_scale = o.temp_scale.next());
        look.save_current(&cfg).unwrap();
        assert_eq!(std::fs::read_to_string(&cfg).unwrap(), text.replace("= false\n", "= false\ntemp_scale = \"fahrenheit\"\n"));
        std::fs::write(d.0.join("btop.conf"), "color_theme = \"current\"\nrounded_corners = False\nvim_keys = True\nbase_10_sizes = True\n").unwrap();
        assert!(look.poll_btop());
        let o = *look.opts();
        assert!(o.rounded && !o.vim_keys && o.temp_scale == TempScale::Fahrenheit, "changed by hand");
        assert!(o.base_10_sizes, "btop's other options still apply");

        // btop.conf gone: back to bedside's own settings
        std::fs::remove_file(d.0.join("btop.conf")).unwrap();
        assert!(look.poll_btop());
        assert!(!look.following());
        assert_eq!(*look.theme(), preset("dusk").unwrap());
        assert!(look.opts().rounded);
        std::fs::remove_dir_all(&d.0).unwrap();
    }

    /// Following starts from the settings in use (edits since startup
    /// included); an option changed while following changes only that
    /// option of bedside's own; unfollowing restores them.
    #[test]
    fn following_keeps_edits_made_before_and_during_it() {
        let mut look = Look::default();
        let d = crate::store::TmpDir::new("follow-edits");
        let dir = d.0.to_str().unwrap();
        std::fs::write(d.0.join("btop.conf"), "rounded_corners = False\nvim_keys = True\n").unwrap();
        look.apply_config_in(
            Opts { follow_btop: Follow::Off, rounded: true, vim_keys: false, low_color: false, ..Opts::default() },
            TextOpts::default(),
            &[("preset", "dusk")],
            None,
        );
        // edits before following: a palette and an option
        look.next_preset();
        let picked = *look.theme();
        assert_ne!(picked, DUSK_THEME);
        look.update_opts(|o| o.low_color = true);
        look.set_follow_in(true, Some(dir));
        assert!(look.following());
        assert!(!look.opts().rounded && look.opts().vim_keys, "btop's options apply");
        // an edit while following: only that option becomes bedside's own
        look.update_opts(|o| o.single_graph = !o.single_graph);
        let single = look.opts().single_graph;
        look.set_follow_in(false, Some(dir));
        assert!(!look.following());
        let o = *look.opts();
        assert_eq!((o.rounded, o.vim_keys, o.low_color, o.single_graph), (true, false, true, single));
        assert_eq!(*look.theme(), picked, "the palette picked before following");
        look.set_opts(Opts { low_color: false, ..o });
        std::fs::remove_dir_all(&d.0).unwrap();
    }

    #[test]
    fn follow_btop_setting_round_trips() {
        let mut o = Opts::default();
        assert_eq!(o.follow_btop, Follow::Auto);
        for (v, f) in [("false", Follow::Off), ("true", Follow::On), ("auto", Follow::Auto)] {
            assert!(apply_opt(&mut o, "follow_btop", v));
            assert_eq!(o.follow_btop, f);
            assert_eq!(read(&crate::config::set_keys("", "btop", &opt_values(&o))).0.follow_btop, f);
        }
    }

    #[test]
    fn rate_label_names_a_slower_daemon() {
        assert_eq!(&*rate_label(0, 2), "auto (2s)");
        assert_eq!(&*rate_label(1000, 2), "1s (daemon 2s)");
        assert_eq!(&*rate_label(500, 1), "0.5s (daemon 1s)");
        assert_eq!(&*rate_label(2000, 2), "2s");
        assert_eq!(&*rate_label(1000, 1), "1s");
    }
}
