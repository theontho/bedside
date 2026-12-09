//! Colours and options for the btop-style view, configured in
//! `~/.config/vitals/config.toml` (`[btop]` and `[theme]`). "Default" is
//! btop's built-in palette (its values, recorded as data).
//!
//! `vitals import-btop` imports an existing `btop.conf` and its theme file
//! into `config.toml` once; the TUI itself never opens btop's files.
use super::graph::Grad;
use super::term::Ink;
use std::cell::Cell;
use std::fmt::Write as _;
use std::io;
use std::path::PathBuf;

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

/// btop.conf options this view follows.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Opts {
    pub background: bool,    // theme_background: paint main_bg
    pub rounded: bool,       // rounded_corners
    pub single_graph: bool,  // cpu_single_graph: no lower half
    pub invert_lower: bool,  // cpu_invert_lower
    pub coretemp: bool,      // show_coretemp
    pub cpu_freq: bool,      // show_cpu_freq
    pub battery: bool,       // show_battery
    pub battery_watts: bool, // show_battery_watts
    pub net_sync: bool,      // net_sync (the initial state of the s toggle)
    pub swap_disk: bool,     // swap_disk
    pub io_stat: bool,       // show_io_stat
    pub uptime: bool,        // show_uptime
}

impl Default for Opts {
    fn default() -> Self {
        Opts {
            background: true,
            rounded: true,
            single_graph: false,
            invert_lower: true,
            coretemp: true,
            cpu_freq: true,
            battery: true,
            battery_watts: true,
            net_sync: true,
            swap_disk: true,
            io_stat: true,
            uptime: true,
        }
    }
}

thread_local! {
    static CUR: Cell<Theme> = const { Cell::new(DEFAULT_THEME) };
    static OPTS: Cell<Opts> = Cell::new(Opts::default());
}

/// The theme in use (`load` reads the user's btop.conf and theme).
pub fn cur() -> Theme {
    CUR.with(Cell::get)
}

pub fn opts() -> Opts {
    OPTS.with(Cell::get)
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
        "swap_disk" => o.swap_disk = yes,
        "show_io_stat" => o.io_stat = yes,
        "show_uptime" => o.uptime = yes,
        _ => return false,
    }
    true
}

/// Apply `(key, value)` theme colour entries (from `[theme]` in `config.toml`
/// or a btop `.theme` file) over `t`. Gradients follow btop: an unset mid
/// makes a two-stop gradient, an unset end a flat colour.
pub fn apply_entries<K: AsRef<str>, V: AsRef<str>>(t: &mut Theme, entries: &[(K, V)]) {
    const GRADS: [&str; 9] = ["temp", "cpu", "free", "cached", "available", "used", "download", "upload", "process"];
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
    let fields: [&mut Grad; 9] = [&mut t.temp, &mut t.cpu, &mut t.free, &mut t.cached, &mut t.available, &mut t.used, &mut t.download, &mut t.upload, &mut t.process];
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

/// Read `btop.conf`: returns `(color_theme, skipped_keys)` and fills `o` for
/// every option vitals implements. Unimplemented keys are returned in file
/// order (deduplicated) so `import-btop` can report and skip them.
pub fn parse_conf(o: &mut Opts, text: &str) -> (Option<String>, Vec<String>) {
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
        } else if !apply_opt(o, key, val) && !key.is_empty() && !skipped.iter().any(|k| k == key) {
            skipped.push(key.to_string());
        }
    }
    (theme, skipped)
}

/// Apply `[btop]` options and `[theme]` colour entries from vitals' own
/// `config.toml`. Never reads btop's files.
pub fn apply_config(o: Opts, theme_entries: &[(String, String)]) {
    OPTS.with(|c| c.set(o));
    let mut theme = DEFAULT_THEME;
    apply_entries(&mut theme, theme_entries);
    CUR.with(|c| c.set(theme));
}

fn hex_str(ink: Ink) -> String {
    let (r, g, b) = ink.rgb8();
    format!("#{r:02x}{g:02x}{b:02x}")
}

/// Format `[btop]` options and resolved `[theme]` colours as TOML sections.
pub fn format_toml(o: &Opts, t: &Theme) -> String {
    let mut s = String::with_capacity(1024);
    let _ = writeln!(s, "[btop]");
    let _ = writeln!(s, "theme_background = {}", o.background);
    let _ = writeln!(s, "rounded_corners = {}", o.rounded);
    let _ = writeln!(s, "cpu_single_graph = {}", o.single_graph);
    let _ = writeln!(s, "cpu_invert_lower = {}", o.invert_lower);
    let _ = writeln!(s, "show_coretemp = {}", o.coretemp);
    let _ = writeln!(s, "show_cpu_freq = {}", o.cpu_freq);
    let _ = writeln!(s, "show_battery = {}", o.battery);
    let _ = writeln!(s, "show_battery_watts = {}", o.battery_watts);
    let _ = writeln!(s, "net_sync = {}", o.net_sync);
    let _ = writeln!(s, "swap_disk = {}", o.swap_disk);
    let _ = writeln!(s, "show_io_stat = {}", o.io_stat);
    let _ = writeln!(s, "show_uptime = {}", o.uptime);
    let _ = writeln!(s, "\n[theme]");
    for (k, v) in [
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
    ] {
        let _ = writeln!(s, "{k} = \"{}\"", hex_str(v));
    }
    for (k, g) in [
        ("temp", t.temp),
        ("cpu", t.cpu),
        ("free", t.free),
        ("cached", t.cached),
        ("available", t.available),
        ("used", t.used),
        ("download", t.download),
        ("upload", t.upload),
        ("process", t.process),
    ] {
        let _ = writeln!(s, "{k}_start = \"{}\"", hex_str(g.s));
        let _ = writeln!(s, "{k}_mid = \"{}\"", hex_str(g.m));
        let _ = writeln!(s, "{k}_end = \"{}\"", hex_str(g.e));
    }
    s
}

/// Replace any existing `[btop]` and `[theme]` sections in `existing` with
/// `imported`, preserving all other sections and comments.
pub fn merge_config_toml(existing: &str, imported: &str) -> String {
    let mut out = String::with_capacity(existing.len() + imported.len() + 4);
    let mut drop_sec = false;
    for line in existing.split_inclusive('\n') {
        let trim = line.trim();
        if trim.starts_with('[') && !trim.starts_with("[[") {
            let sec = trim.trim_matches(|c| c == ' ' || c == '[' || c == ']');
            drop_sec = sec == "btop" || sec == "theme";
        }
        if !drop_sec {
            out.push_str(line);
        }
    }
    while out.ends_with('\n') && out.len() >= 2 && out.as_bytes()[out.len() - 2] == b'\n' {
        out.pop();
    }
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    if !out.is_empty() {
        out.push('\n');
    }
    out.push_str(imported);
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

/// `vitals import-btop [--from PATH] [--theme NAME|PATH] [--config PATH] [--dry-run]`:
/// one-shot import of `btop.conf` and its resolved theme colours into vitals'
/// own `config.toml`. Reports any unsupported btop.conf keys and skips them.
pub fn import_btop(from: Option<&str>, theme_over: Option<&str>, config_path: Option<&str>, dry_run: bool) -> io::Result<()> {
    let bdir = btop_config_dir().unwrap_or_default();
    let src = match from {
        Some(p) => p.to_string(),
        None if !bdir.is_empty() => format!("{bdir}/btop.conf"),
        None => return Err(io::Error::new(io::ErrorKind::NotFound, "HOME not set; pass --from PATH")),
    };
    let text = match crate::sys::read_file(&src, 64 * 1024) {
        Ok(b) => String::from_utf8_lossy(&b).into_owned(),
        Err(e) if from.is_none() && theme_over.is_some() && e.kind() == io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(io::Error::new(e.kind(), format!("{src}: {e}"))),
    };
    let mut o = Opts::default();
    let (conf_theme, skipped) = parse_conf(&mut o, &text);
    let mut theme = DEFAULT_THEME;
    let name = theme_over.map(str::to_string).or(conf_theme).unwrap_or_else(|| "Default".to_string());
    let mut theme_src = String::from("Default (built-in)");
    if !(name.is_empty() || name.eq_ignore_ascii_case("Default") || name.eq_ignore_ascii_case("TTY")) {
        let parent = std::path::Path::new(&src).parent().and_then(|p| p.to_str()).unwrap_or("");
        let found = if name.contains('/') {
            read_small(&name).map(|t| (name.clone(), t))
        } else {
            [parent, bdir.as_str(), "/usr/share/btop", "/usr/local/share/btop", "/opt/homebrew/share/btop"]
                .iter()
                .filter(|d| !d.is_empty())
                .find_map(|d| {
                    let p = format!("{d}/themes/{name}.theme");
                    read_small(&p).map(|t| (p, t))
                })
        };
        match found {
            Some((p, t)) => {
                parse_theme(&mut theme, &t);
                theme_src = p;
            }
            None => {
                crate::elog!("import-btop: theme '{name}' not found; keeping Default palette");
            }
        }
    }
    let block = format_toml(&o, &theme);
    if !skipped.is_empty() {
        eprintln!("skipped {} unsupported btop.conf keys: {}", skipped.len(), skipped.join(", "));
    }
    if dry_run {
        print!("{block}");
        return Ok(());
    }
    let dst: PathBuf = match config_path {
        Some(p) => PathBuf::from(p),
        None => crate::config::default_path(),
    };
    let existing = match crate::sys::read_file(&dst, 1 << 20) {
        Ok(b) => String::from_utf8_lossy(&b).into_owned(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e),
    };
    let merged = merge_config_toml(&existing, &block);
    let dir = dst.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| std::path::Path::new("."));
    let file = dst.file_name().and_then(|n| n.to_str()).unwrap_or("config.toml");
    crate::sys::mkdirp(dir)?;
    crate::sys::write_atomic(dir, file, merged.as_bytes())?;
    println!("imported {} (theme: {}) -> {}", if text.is_empty() { "defaults" } else { src.as_str() }, theme_src, dst.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let (name, skipped) = parse_conf(
            &mut o,
            "color_theme = \"current\"\ntheme_background = false\nrounded_corners = true\ncpu_single_graph = false\nshow_coretemp = false\nnet_sync = true\nupdate_ms = 1500\nvim_keys = true\n",
        );
        assert_eq!(name.as_deref(), Some("current"));
        assert!(!o.background && o.rounded && !o.coretemp && o.net_sync);
        assert_eq!(skipped, vec!["update_ms", "vim_keys"]);
    }

    #[test]
    fn import_round_trip_and_merge_preserves_other_sections() {
        let o = Opts { background: false, rounded: false, ..Opts::default() };
        let mut t = DEFAULT_THEME;
        t.main_bg = Ink::rgb(0x2d, 0x35, 0x3b);
        t.cpu_box = Ink::rgb(0xa7, 0xc0, 0x80);
        let toml = format_toml(&o, &t);
        let base = "interval = 2\n\n[btop]\nrounded_corners = true\n\n[hosts]\nnas = \"10.0.0.2:7777\"\n\n[theme]\nmain_bg = \"#000000\"\n";
        let merged = merge_config_toml(base, &toml);
        assert!(merged.contains("interval = 2"));
        assert!(merged.contains("nas = \"10.0.0.2:7777\""));
        assert!(!merged.contains("main_bg = \"#000000\""));
        let mut cfg = crate::config::Config::default();
        crate::config::apply(&mut cfg, &merged).unwrap();
        assert_eq!(cfg.btop_opts, o);
        let mut t2 = DEFAULT_THEME;
        apply_entries(&mut t2, &cfg.theme_entries);
        assert_eq!(t2, t);
    }
}
