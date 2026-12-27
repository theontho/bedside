use super::*;
use std::borrow::Cow;

/// Join borrowed/owned lines into a preallocated `String`.
fn join_lines(out: &[Cow<'_, str>], hint: usize, trailing_nl: bool) -> String {
    let mut s = String::with_capacity(hint);
    for (i, line) in out.iter().enumerate() {
        if i > 0 {
            s.push('\n');
        }
        s.push_str(line);
    }
    if trailing_nl {
        s.push('\n');
    }
    s
}

/// Rewrite a `key = value` line with `new_val`, preserving its key spelling
/// and keeping any trailing comment in its original column when it fits.
fn rewrite_kv_line(l: &toml::Line, new_val: &str) -> String {
    let comment = &l.text[l.code.len()..];
    let eq = l.code.find('=').unwrap_or(l.code.len());
    let mut new = format!("{} = {new_val}", l.code[..eq].trim_end());
    if !comment.is_empty() {
        // the comment stays in its column when the value fits
        let pad = l.code.len().max(new.len() + 1);
        while new.len() < pad {
            new.push(' ');
        }
        new.push_str(comment);
    }
    new
}

/// `text` with the keys of `[section]` set (Some) or removed (None), every
/// other line, comment and section kept as it is. A set key keeps its
/// line, spelling and trailing comment; a missing one is added after the
/// section's last line, or in a new section at the end.
pub fn set_keys(text: &str, section: &str, keys: &[(&str, Option<String>)]) -> String {
    let mut out: Vec<Cow<'_, str>> = Vec::new();
    let mut done = vec![false; keys.len()];
    // where the first [section] ends: after its last key line
    let mut insert_at: Option<usize> = None;
    let (mut seen, mut in_first) = (false, false);
    let body = text.strip_suffix('\n').unwrap_or(text);
    for l in toml::lines(body).filter(|_| !text.is_empty()) {
        if let toml::Kind::Header = l.kind {
            in_first = l.section == section && !seen;
            if in_first {
                seen = true;
                insert_at = Some(out.len() + 1);
            }
        } else if l.section == section && !matches!(l.kind, toml::Kind::Blank) {
            if in_first {
                insert_at = Some(out.len() + 1);
            }
            if let toml::Kind::Pair(k, _) = l.kind
                && let Some(ki) = keys.iter().position(|(name, _)| *name == k)
            {
                done[ki] = true;
                let Some(v) = &keys[ki].1 else {
                    // the line goes
                    if in_first {
                        insert_at = Some(out.len());
                    }
                    continue;
                };
                out.push(Cow::Owned(rewrite_kv_line(&l, v)));
                continue;
            }
        }
        out.push(Cow::Borrowed(l.text));
    }
    let missing: Vec<String> = keys.iter().zip(&done).filter(|(_, d)| !**d).filter_map(|((k, v), _)| v.as_ref().map(|v| format!("{k} = {v}"))).collect();
    if !missing.is_empty() {
        match insert_at {
            Some(at) => {
                for (n, l) in missing.into_iter().enumerate() {
                    out.insert(at + n, Cow::Owned(l));
                }
            }
            None => {
                if out.last().is_some_and(|l| !l.trim().is_empty()) {
                    out.push(Cow::Borrowed(""));
                }
                out.push(Cow::Owned(format!("[{section}]")));
                out.extend(missing.into_iter().map(Cow::Owned));
            }
        }
    }
    join_lines(&out, text.len() + 128, true)
}

/// Rewrite the config file at `path` (created when missing) with `edit`:
/// the one way bedside changes it (the TUI, `bedside storage`,
/// `import-btop`, the daemon's `u`). A file that is not UTF-8, and an edit
/// whose result would not load, are refused; a symlink, the file's mode and
/// its owner stay (`sys::replace_file`). An edit that changes nothing does
/// not touch the file.
pub fn edit_file(path: &std::path::Path, edit: impl FnOnce(&str) -> String) -> io::Result<()> {
    let bad = |e: String| io::Error::new(io::ErrorKind::InvalidData, e);
    let old = match sys::read_file(path, 1 << 20) {
        Ok(b) => Some(String::from_utf8(b).map_err(|_| bad(format!("{} is not UTF-8 text", path.display())))?),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    let new = edit(old.as_deref().unwrap_or(""));
    if old.as_ref() == Some(&new) {
        return Ok(());
    }
    // a mistake here must not leave a config the daemon refuses
    apply(&mut Config::default(), &new).map_err(bad)?;
    sys::replace_file(path, new.as_bytes())
}

/// A retention as written to the config: whole days bare ("30"), else "90m".
pub fn fmt_retention(secs: i64) -> String {
    match secs {
        _ if secs % 86400 == 0 => (secs / 86400).to_string(),
        _ if secs % 60 == 0 => format!("\"{}m\"", secs / 60),
        _ => format!("\"{secs}s\""),
    }
}

/// The `[retention]` and `[budget]` settings the TUI's storage page edits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Storage {
    /// raw, 1m, 15m (seconds)
    pub retention: [i64; 3],
    pub budgets: crate::budget::Budgets,
}

impl Storage {
    pub fn of(cfg: &Config) -> Storage {
        Storage { retention: [cfg.tiers.raw.retention, cfg.tiers.m1.retention, cfg.tiers.m15.retention], budgets: cfg.budgets }
    }
}

/// Which storage settings are the planner's (docs/STORAGE.md, "One disk
/// limit per machine"): the daemon replans them from the disk and the growth
/// it measures. Set by hand: `[budget] total` with a size or "off", and a
/// raw, 1m or 15m line of `[retention]` or `[budget]` without the
/// [`AUTO_MARK`] comment. A missing line is the planner's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StorageAuto {
    /// `[budget] total = "auto"` (or no `total` line)
    pub total: bool,
    pub budget: [bool; 3],
    pub retention: [bool; 3],
}

impl Default for StorageAuto {
    fn default() -> StorageAuto {
        StorageAuto { total: true, budget: [true; 3], retention: [true; 3] }
    }
}

/// Write the settings of `st` that differ from `old` into the config file
/// at `path` (created when missing), changing only those `[retention]` and
/// `[budget]` keys. A budget set to unlimited loses its line.
#[cfg(test)]
pub fn save_storage(path: &std::path::Path, old: &Storage, st: &Storage) -> io::Result<()> {
    save_storage_marked(path, old, st, None)
}

/// The comment that marks a `[budget]` line a planner chose (the storage
/// page, `bedside storage`): the planner may change it when the total
/// moves; a budget without it was set by hand and stays.
pub const AUTO_MARK: &str = "# auto";

/// Which of the raw, 1m and 15m budgets in `text` are a planner's:
/// those whose `[budget]` line ends its comment with [`AUTO_MARK`], and
/// those without a line. A line without the mark (`"off"` included) was
/// set by hand.
#[cfg(test)]
pub fn budget_auto_marks(text: &str) -> [bool; 3] {
    let mut out = [true; 3];
    each_line(text, "budget", |c, _code, comment| out[c] = has_auto_mark(comment));
    out
}

/// The planner's settings in config text `text` ([`StorageAuto`]); a
/// text that does not parse gives the defaults (every setting the
/// planner's).
#[cfg(test)]
pub fn storage_auto_marks(text: &str) -> StorageAuto {
    let mut cfg = Config::default();
    match apply(&mut cfg, text) {
        Ok(()) => cfg.storage_auto,
        Err(_) => StorageAuto::default(),
    }
}

/// Whether a line's comment ends with [`AUTO_MARK`] (`# auto`, or a
/// comment of the user's followed by it: `# mine # auto`).
pub(super) fn has_auto_mark(comment: &str) -> bool {
    let c = comment.trim();
    c == AUTO_MARK || c.strip_suffix(AUTO_MARK).is_some_and(|rest| rest.ends_with([' ', '\t']))
}

/// Calls `f(category, code, comment)` for each raw, 1m or 15m line
/// under `[section]` (any of its sections).
#[cfg(test)]
pub(super) fn each_line(text: &str, section: &str, mut f: impl FnMut(usize, &str, &str)) {
    for l in toml::lines(text) {
        if let Some(c) = category(&l, section) {
            f(c, l.code, &l.text[l.code.len()..]);
        }
    }
}

/// The category (raw, 1m, 15m) a `[section]` line sets.
pub(super) fn category(l: &toml::Line, section: &str) -> Option<usize> {
    match l.kind {
        toml::Kind::Pair(k, _) if l.section == section => crate::budget::NAMES.iter().position(|n| *n == k),
        _ => None,
    }
}

/// Add or remove [`AUTO_MARK`] on one `[budget]` or `[retention]` line,
/// borrowing unchanged lines without allocating.
fn apply_auto_mark<'a>(line: &'a str, code: &'a str, want_auto: bool) -> Cow<'a, str> {
    let comment = line[code.len()..].trim_end_matches('\r');
    let marked = has_auto_mark(comment);
    if want_auto && comment.trim().is_empty() {
        Cow::Owned(format!("{}   {AUTO_MARK}", code.trim_end()))
    } else if want_auto && !marked {
        Cow::Owned(format!("{} {AUTO_MARK}", line.trim_end()))
    } else if !want_auto && comment.trim() == AUTO_MARK {
        Cow::Owned(code.trim_end().to_string())
    } else if !want_auto && marked {
        let l = line.trim_end();
        Cow::Owned(l[..l.len() - AUTO_MARK.len()].trim_end().to_string())
    } else {
        Cow::Borrowed(line)
    }
}

fn apply_auto_mark_owned(line: String, want_auto: bool) -> String {
    let code_len = toml::strip_comment(&line).len();
    match apply_auto_mark(&line, &line[..code_len], want_auto) {
        Cow::Borrowed(_) => line,
        Cow::Owned(s) => s,
    }
}

/// Scan `text` once to collect `[budget]`/`[retention]` auto marks and line
/// presence without running a full `config::apply()`.
fn scan_storage_lines(text: &str) -> (StorageAuto, [bool; 3], [bool; 3]) {
    let mut old_auto = StorageAuto::default();
    let mut bline = [false; 3];
    let mut rline = [false; 3];
    for l in toml::lines(text) {
        if l.section == "budget" {
            if let toml::Kind::Pair("total", v) = l.kind {
                old_auto.total = toml::string(v).eq_ignore_ascii_case("auto");
            } else if let Some(c) = category(&l, "budget") {
                bline[c] = true;
                old_auto.budget[c] = has_auto_mark(&l.text[l.code.len()..]);
            }
        } else if l.section == "retention"
            && let Some(c) = category(&l, "retention")
        {
            rline[c] = true;
            old_auto.retention[c] = has_auto_mark(&l.text[l.code.len()..]);
        }
    }
    (old_auto, bline, rline)
}

struct SectionEdit<'a> {
    name: &'static str,
    keys: &'a [(&'static str, Option<String>)],
    done: Vec<bool>,
    marks: Option<[bool; 3]>,
    seen: bool,
    in_first: bool,
    insert_at: Option<usize>,
}

impl<'a> SectionEdit<'a> {
    fn new(name: &'static str, keys: &'a [(&'static str, Option<String>)], marks: Option<[bool; 3]>) -> Self {
        Self { name, keys, done: vec![false; keys.len()], marks, seen: false, in_first: false, insert_at: None }
    }

    fn on_header(&mut self, section: &str, out_len: usize) {
        self.in_first = section == self.name && !self.seen;
        if self.in_first {
            self.seen = true;
            self.insert_at = Some(out_len + 1);
        }
    }

    fn on_line<'t>(&mut self, l: &toml::Line<'t>, out: &mut Vec<Cow<'t, str>>) {
        if !matches!(l.kind, toml::Kind::Blank) {
            if self.in_first {
                self.insert_at = Some(out.len() + 1);
            }
            if let toml::Kind::Pair(k, _) = l.kind {
                let cat = crate::budget::NAMES.iter().position(|n| *n == k);
                if let Some(ki) = self.keys.iter().position(|(name, _)| *name == k) {
                    self.done[ki] = true;
                    let Some(v) = &self.keys[ki].1 else {
                        if self.in_first {
                            self.insert_at = Some(out.len());
                        }
                        return;
                    };
                    let mut line = rewrite_kv_line(l, v);
                    if let (Some(marks), Some(c)) = (self.marks, cat) {
                        line = apply_auto_mark_owned(line, marks[c]);
                    }
                    out.push(Cow::Owned(line));
                    return;
                }
                if let (Some(marks), Some(c)) = (self.marks, cat) {
                    out.push(apply_auto_mark(l.text, l.code, marks[c]));
                    return;
                }
            }
        }
        out.push(Cow::Borrowed(l.text));
    }

    fn insert_missing(&self, out: &mut Vec<Cow<'_, str>>, other_insert_at: Option<&mut Option<usize>>) {
        let missing: Vec<String> = self
            .keys
            .iter()
            .zip(&self.done)
            .filter(|(_, d)| !**d)
            .filter_map(|((k, v), _)| {
                let v = v.as_ref()?;
                let mut line = format!("{k} = {v}");
                if let (Some(marks), Some(c)) = (self.marks, crate::budget::NAMES.iter().position(|n| n == k)) {
                    line = apply_auto_mark_owned(line, marks[c]);
                }
                Some(line)
            })
            .collect();
        if missing.is_empty() {
            return;
        }
        match self.insert_at {
            Some(at) => {
                let added = missing.len();
                for (n, l) in missing.into_iter().enumerate() {
                    out.insert(at + n, Cow::Owned(l));
                }
                if let Some(Some(other_at)) = other_insert_at
                    && *other_at >= at
                {
                    *other_at += added;
                }
            }
            None => {
                if out.last().is_some_and(|l| !l.trim().is_empty()) {
                    out.push(Cow::Borrowed(""));
                }
                out.push(Cow::Owned(format!("[{}]", self.name)));
                out.extend(missing.into_iter().map(Cow::Owned));
            }
        }
    }
}

/// [`save_storage`], and with `auto` whose each setting is: the
/// planner's lines carry [`AUTO_MARK`] (a retention or budget of the
/// planner's with no line keeps having none; `total` "auto" is written
/// only over a line already there), the others lose it.
pub fn save_storage_marked(path: &std::path::Path, old: &Storage, st: &Storage, auto: Option<StorageAuto>) -> io::Result<()> {
    edit_file(path, |text| storage_text(text, old, st, auto))
}

/// Config text `text` with the settings of [`save_storage_marked`].
pub(super) fn storage_text(text: &str, old: &Storage, st: &Storage, auto: Option<StorageAuto>) -> String {
    let names = crate::budget::NAMES;
    let (old_auto, bline, rline) = scan_storage_lines(text);
    let def = Storage::of(&Config::default());
    let mut ret: Vec<(&str, Option<String>)> = Vec::new();
    for i in 0..3 {
        let changed = st.retention[i] != old.retention[i];
        let write = match auto {
            // the planner's at the default with no line: still no line
            Some(a) if a.retention[i] => changed && (rline[i] || st.retention[i] != def.retention[i]) || rline[i] && !old_auto.retention[i],
            Some(_) => changed || !rline[i] || old_auto.retention[i],
            None => changed,
        };
        if write {
            ret.push((names[i], Some(fmt_retention(st.retention[i]))));
        }
    }
    let size = |b: Option<u64>| b.map(|b| format!("\"{}\"", crate::budget::fmt_size(b)));
    let mut bud: Vec<(&str, Option<String>)> =
        (0..3).filter(|&i| st.budgets.cat[i] != old.budgets.cat[i]).map(|i| (names[i], size(st.budgets.cat[i]))).collect();
    if let Some(a) = auto {
        // no budget: no line when it is the planner's, `"off"` when set by
        // hand (a missing line reads as the planner's)
        for i in (0..3).filter(|&i| st.budgets.cat[i].is_none()) {
            bud.retain(|(n, _)| *n != names[i]);
            if a.budget[i] && bline[i] {
                bud.push((names[i], None));
            } else if !a.budget[i] && (!bline[i] || old.budgets.cat[i].is_some()) {
                bud.push((names[i], Some("\"off\"".into())));
            }
        }
    }
    let total_auto = auto.map(|a| a.total);
    match total_auto {
        Some(true) if !old_auto.total => bud.push(("total", Some("\"auto\"".into()))),
        Some(true) => {}
        Some(false) if old_auto.total || st.budgets.total != old.budgets.total => {
            bud.push(("total", Some(size(st.budgets.total).unwrap_or_else(|| "\"off\"".into()))));
        }
        _ if st.budgets.total != old.budgets.total => bud.push(("total", size(st.budgets.total))),
        _ => {}
    }
    if ret.is_empty() && bud.is_empty() {
        let Some(a) = auto else { return text.to_string() };
        let mut out: Vec<Cow<'_, str>> = Vec::new();
        for l in toml::lines(text) {
            if let Some(c) = category(&l, "budget") {
                out.push(apply_auto_mark(l.text, l.code, a.budget[c]));
            } else if let Some(c) = category(&l, "retention") {
                out.push(apply_auto_mark(l.text, l.code, a.retention[c]));
            } else {
                out.push(Cow::Borrowed(l.text));
            }
        }
        return join_lines(&out, text.len() + 64, false);
    }
    let mut ret_edit = SectionEdit::new("retention", &ret, auto.map(|a| a.retention));
    let mut bud_edit = SectionEdit::new("budget", &bud, auto.map(|a| a.budget));
    let mut out: Vec<Cow<'_, str>> = Vec::new();
    let body = text.strip_suffix('\n').unwrap_or(text);
    for l in toml::lines(body).filter(|_| !text.is_empty()) {
        if let toml::Kind::Header = l.kind {
            ret_edit.on_header(l.section, out.len());
            bud_edit.on_header(l.section, out.len());
            out.push(Cow::Borrowed(l.text));
        } else if l.section == "retention" {
            ret_edit.on_line(&l, &mut out);
        } else if l.section == "budget" {
            bud_edit.on_line(&l, &mut out);
        } else {
            out.push(Cow::Borrowed(l.text));
        }
    }
    ret_edit.insert_missing(&mut out, Some(&mut bud_edit.insert_at));
    bud_edit.insert_missing(&mut out, None);
    join_lines(&out, text.len() + 256, true)
}

/// Re-read only `[retention]` and `[budget]` from the config file at
/// `path`, with whose each setting is; a missing file is the defaults.
pub fn load_storage(path: &std::path::Path) -> io::Result<(Storage, StorageAuto)> {
    if !path.exists() {
        return Ok((Storage::of(&Config::default()), StorageAuto::default()));
    }
    let mut cfg = load(Some(&path.to_string_lossy()))?;
    finish(&mut cfg);
    Ok((Storage::of(&cfg), cfg.storage_auto))
}

/// Rewrite one `[hosts]` entry in `text` to set (`Some(val_toml)`) or clear
/// (`None`) a single inline-table `field`, inserting a new field before
/// `before_key` when present. Keeps every other key, comment and section as
/// written, upgrading a bare string entry to an inline table when setting.
fn set_host_field_text(text: &str, host: &str, field: &str, value: Option<&str>, before_key: Option<&str>) -> (String, bool) {
    let mut out: Vec<String> = Vec::new();
    let mut found = false;
    let body = text.strip_suffix('\n').unwrap_or(text);
    for l in toml::lines(body).filter(|_| !text.is_empty()) {
        if l.section == "hosts"
            && let toml::Kind::Pair(k, v) = l.kind
            && k == host
        {
            found = true;
            let new_val = if let Some(Ok(items)) = toml::inline_table_raw(v) {
                let mut pairs: Vec<String> = Vec::new();
                let mut had_field = false;
                let mut insert_pos: Option<usize> = None;
                for it in items {
                    if it.key == field {
                        had_field = true;
                        if let Some(val) = value {
                            pairs.push(format!("{} = {val}", it.raw_key));
                        }
                    } else {
                        if before_key == Some(it.key) && insert_pos.is_none() {
                            insert_pos = Some(pairs.len());
                        }
                        pairs.push(format!("{} = {}", it.raw_key, it.val));
                    }
                }
                if !had_field && let Some(val) = value {
                    let entry = format!("{field} = {val}");
                    match insert_pos {
                        Some(pos) => pairs.insert(pos, entry),
                        None => pairs.push(entry),
                    }
                }
                format!("{{ {} }}", pairs.join(", "))
            } else if let Some(val) = value {
                format!("{{ addr = {}, {field} = {val} }}", v.trim())
            } else {
                v.trim().to_string()
            };
            out.push(rewrite_kv_line(&l, &new_val));
            continue;
        }
        out.push(l.text.to_string());
    }
    let mut result = out.join("\n");
    if !result.is_empty() {
        result.push('\n');
    }
    (result, found)
}

/// Rewrite one `[hosts]` entry in `text` to set or clear `disconnected = true`,
/// keeping every other key, comment and section as written. Returns the new
/// text and whether a matching `[hosts]` entry was found.
pub fn set_host_disconnected_text(text: &str, host: &str, disconnected: bool) -> (String, bool) {
    set_host_field_text(text, host, "disconnected", disconnected.then_some("true"), None)
}

/// Persist `disconnected` for `[hosts]` entry `host` in `path`, keeping
/// comments, formatting and all other host keys intact. Returns `Ok(true)` if
/// a matching `[hosts]` entry was found in `path`, or `Ok(false)` when the
/// host is ad-hoc (not listed in `[hosts]`, so the change is session-only).
pub fn save_host_disconnected(path: &std::path::Path, host: &str, disconnected: bool) -> io::Result<bool> {
    let mut found = false;
    edit_file(path, |text| {
        let (new, hit) = set_host_disconnected_text(text, host, disconnected);
        found = hit;
        new
    })?;
    Ok(found)
}

/// Maximum length (in Unicode scalar values) of a `[hosts]` `machine` group
/// name edited via the TUI or persisted via [`save_host_machine`].
pub const MACHINE_MAX_LEN: usize = 48;

/// Validate and trim a `[hosts]` `machine` group name before persisting it to
/// `config.toml`. An empty (or whitespace-only) value is valid and clears the
/// host's `machine` grouping. Quotes, backslashes, TOML delimiters, `#`, `=`,
/// `,`, and control characters are rejected to prevent TOML injection.
pub fn validate_machine(machine: &str) -> Result<String, String> {
    let clean = machine.trim();
    if clean.is_empty() {
        return Ok(String::new());
    }
    if clean.chars().count() > MACHINE_MAX_LEN {
        return Err(format!("machine group name too long (max {MACHINE_MAX_LEN} chars)"));
    }
    if clean.chars().any(|c| c.is_control() || matches!(c, '"' | '\'' | '\\' | '{' | '}' | '[' | ']' | '#' | '=' | ',')) {
        return Err("machine group cannot contain quotes, \\, braces, brackets, #, =, commas, or control chars".into());
    }
    Ok(clean.to_string())
}

/// Rewrite one `[hosts]` entry in `raw` to set or clear `machine = "..."`,
/// keeping every other key, token, comment and section as written. Converts a
/// bare string entry (`foo = "1.2.3.4:7777"`) to an inline table when setting
/// a non-empty `machine`, and cleanly removes `machine = "..."` when cleared
/// to empty. Returns `Ok((new_text, found))`, or `Err` if `machine` is invalid.
pub fn set_host_machine_text(raw: &str, host_name: &str, machine: &str) -> Result<(String, bool), String> {
    let clean = validate_machine(machine)?;
    let val = (!clean.is_empty()).then(|| format!("\"{clean}\""));
    Ok(set_host_field_text(raw, host_name, "machine", val.as_deref(), Some("disconnected")))
}

/// Persist `machine` for `[hosts]` entry `host_name` in `path`, keeping
/// comments, tokens, formatting and all other host keys intact. Returns
/// `Ok(true)` if a matching `[hosts]` entry was found in `path`, or
/// `Ok(false)` when the host is ad-hoc (session-only).
pub fn save_host_machine(path: &std::path::Path, host_name: &str, machine: &str) -> io::Result<bool> {
    let clean = validate_machine(machine).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let mut found = false;
    edit_file(path, |text| {
        let (new, hit) = set_host_machine_text(text, host_name, &clean).expect("validated machine");
        found = hit;
        new
    })?;
    Ok(found)
}
