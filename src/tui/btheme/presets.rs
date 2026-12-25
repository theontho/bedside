use super::*;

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

pub(super) const fn hex(v: u32) -> Ink {
    Ink::rgb((v >> 16) as u8, (v >> 8) as u8, v as u8)
}
pub(super) const fn g3(a: u32, b: u32, c: u32) -> Grad {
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

pub(super) fn preset_name(v: &str) -> Option<&'static str> {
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
pub(super) fn sides_of<K: AsRef<str>, V: AsRef<str>>(entries: &[(K, V)]) -> Auto {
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
