use super::*;

/// Every option of `o` as `[btop]` has it: its key and TOML value, None for
/// the default of one that then has no line (`panels`).
pub(super) fn opt_values(o: &Opts) -> Vec<(&'static str, Option<String>)> {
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
        ("panels", panels_str(o.panels).map(|p| q(&p))),
    ]);
    v
}

/// The keys of the options `a` and `b` differ in.
pub(super) fn changed_opts(a: &Opts, b: &Opts) -> Vec<&'static str> {
    if a == b {
        return Vec::new();
    }
    opt_values(a).into_iter().zip(opt_values(b)).filter(|(x, y)| x != y).map(|(x, _)| x.0).collect()
}

/// Give `to` the value `from` has for option `key`.
pub(super) fn copy_opt(to: &mut Opts, from: &Opts, key: &str) {
    match opt_values(from).into_iter().find(|(k, _)| *k == key) {
        Some((k, Some(v))) => {
            apply_opt(to, k, &toml::string(&v));
        }
        _ => to.panels = from.panels,
    }
}

/// Whether `[section]` of `text` has a line for `key`.
pub(super) fn has_line(text: &str, section: &str, key: &str) -> bool {
    toml::lines(text).any(|l| l.section == section && matches!(l.kind, toml::Kind::Pair(k, _) if k == key))
}

/// Config text `text` with these `[btop]` options, each on its own line if
/// it has one. A default without a line gets none, so a later default is
/// not pinned; nothing else in the file changes.
pub(super) fn set_options(text: &str, vals: &[(&'static str, Option<String>)]) -> String {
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
pub(super) enum Palette {
    Preset(&'static str),
    Colours(Box<Theme>),
}

/// Config text `text` with `[theme]` set to `p`. Colour keys would override
/// a preset, and a preset is not what a custom palette starts from: those
/// lines go. `dark`, `light`, unknown keys and comments stay.
pub(super) fn set_palette(text: &str, p: &Palette) -> String {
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

pub(super) fn avg(a: u8, b: u8) -> u8 {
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
pub(super) const GRADS: [&str; 9] = ["temp", "cpu", "free", "cached", "available", "used", "download", "upload", "process"];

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

pub(super) fn hex_str(ink: Ink) -> String {
    let (r, g, b) = ink.rgb8();
    format!("#{r:02x}{g:02x}{b:02x}")
}

/// The string options as `[btop]` has them (see [`opt_values`]).
pub(super) fn text_values(to: &TextOpts) -> Vec<(&'static str, Option<String>)> {
    [("net_iface", &to.net_iface), ("disks_filter", &to.disks_filter), ("custom_cpu_name", &to.custom_cpu_name)]
        .map(|(k, v)| (k, Some(format!("\"{}\"", toml::escape(v)))))
        .to_vec()
}

/// Every colour of `t` as `[theme]` has it.
pub(super) fn colour_values(t: &Theme) -> Vec<(String, String)> {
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

pub(super) fn read_small(path: &str) -> Option<String> {
    let b = crate::sys::read_file(path, 64 * 1024).ok()?;
    Some(String::from_utf8_lossy(&b).into_owned())
}

pub(super) fn btop_config_dir() -> Option<String> {
    if let Some(x) = crate::sys::getenv("XDG_CONFIG_HOME").filter(|x| !x.is_empty()) {
        return Some(format!("{x}/btop"));
    }
    crate::sys::getenv("HOME").map(|h| format!("{h}/.config/btop"))
}

/// A btop theme by `color_theme` value: a path, or a name looked up in each
/// of `dirs`' `themes/` and then btop's installed themes. Its path and text.
pub(super) fn find_theme(name: &str, dirs: &[&str]) -> Option<(String, String)> {
    if name.contains('/') || cfg!(windows) && name.contains('\\') {
        return read_small(name).map(|t| (name.to_string(), t));
    }
    dirs.iter().copied().chain(["/usr/share/btop", "/usr/local/share/btop", "/opt/homebrew/share/btop"]).filter(|d| !d.is_empty()).find_map(|d| {
        let p = format!("{d}/themes/{name}.theme");
        read_small(&p).map(|t| (p, t))
    })
}

/// Omarchy drives btop's theme from its own theme switcher.
pub(super) fn omarchy() -> bool {
    let Some(home) = crate::sys::getenv("HOME").filter(|h| !h.is_empty()) else { return false };
    [".local/state/omarchy/current/theme", ".config/omarchy/current/theme"].iter().any(|p| std::path::Path::new(&format!("{home}/{p}")).is_dir())
}

/// A cheap fingerprint of files: size, modification time and (on Unix) the
/// inode, following links. Omarchy swaps the whole theme directory.
pub(super) fn stamp(paths: &[&str]) -> u64 {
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
pub(super) fn import_into(text: &str, conf: &str, low_color: bool, p: Option<&Palette>) -> String {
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
    match p {
        Some(p) => set_palette(&text, p),
        None => text,
    }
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
