//! Generic labels for what identifies work at privacy 1 and above:
//! programs named by a path in a home directory become "process 5",
//! filesystems mounted in one "fs 1", other such paths in messages "path 1"
//! and addresses a socket listens on that can name the host "addr 1".
//!
//! A number is handed out the first time a value is seen and kept while the
//! TUI runs, one map per kind.
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::Mutex;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Process,
    Fs,
    Path,
    Addr,
    Group,
}

const KINDS: usize = 5;

impl Kind {
    fn prefix(self) -> &'static str {
        match self {
            Kind::Process => "process",
            Kind::Fs => "fs",
            Kind::Path => "path",
            Kind::Addr => "addr",
            Kind::Group => "group",
        }
    }
}

/// The numbers handed out so far, per kind (real value -> number).
pub(crate) struct Anon {
    maps: Mutex<[BTreeMap<String, usize>; KINDS]>,
}

impl std::fmt::Debug for Anon {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Anon")
    }
}

impl Default for Anon {
    fn default() -> Self {
        Anon::new()
    }
}

/// The labels of `btop::Ctx::DEFAULT` (tests).
#[cfg(test)]
pub(crate) static SHARED: Anon = Anon::new();

impl Anon {
    pub const fn new() -> Self {
        Anon { maps: Mutex::new([const { BTreeMap::new() }; KINDS]) }
    }

    /// The number of `real` among its kind: the next free one the first
    /// time it is seen, the same one after that.
    pub fn num(&self, k: Kind, real: &str) -> usize {
        let mut maps = self.maps.lock().unwrap_or_else(|e| e.into_inner());
        let m = &mut maps[k as usize];
        if let Some(&n) = m.get(real) {
            return n;
        }
        let n = m.len() + 1;
        m.insert(real.to_string(), n);
        n
    }

    /// "process 3": `real`'s label.
    pub fn label(&self, k: Kind, real: &str) -> String {
        format!("{} {}", k.prefix(), self.num(k, real))
    }

    /// A program's name as shown: at privacy 1 the last part of a path
    /// ("process N" for a program in a home directory, where its own name
    /// can name the work), at 2 always "process N". `args` is its command
    /// line (empty when unknown): Linux names a program by its `comm`, the
    /// file's name alone, and the command line says where it was started
    /// from.
    pub fn program<'a>(&self, privacy: u8, name: &'a str, args: &str) -> Cow<'a, str> {
        if privacy == 0 || name.is_empty() {
            return Cow::Borrowed(name);
        }
        if privacy == 1 && !in_home(name) && !in_home(args) {
            return Cow::Borrowed(base(name));
        }
        Cow::Owned(self.label(Kind::Process, name))
    }

    /// A cgroup/unit label as shown: verbatim at privacy 0, `"group N"` at
    /// privacy 1 and above so container IDs and private service/unit names
    /// never appear in screenshots.
    pub fn cgroup<'a>(&self, privacy: u8, label: &'a str) -> Cow<'a, str> {
        if privacy == 0 || label.is_empty() {
            return Cow::Borrowed(label);
        }
        Cow::Owned(self.label(Kind::Group, label))
    }

    /// A mount point as shown: "fs N" at privacy 1 and above for one in a
    /// home directory.
    pub fn mount<'a>(&self, privacy: u8, m: &'a str) -> Cow<'a, str> {
        if privacy >= 1 && in_home(m) { Cow::Owned(self.label(Kind::Fs, m)) } else { Cow::Borrowed(m) }
    }

    /// Free text (status lines, messages) with every path in a home
    /// directory replaced by "path N" at privacy 1 and above.
    pub fn scrub<'a>(&self, privacy: u8, text: &'a str) -> Cow<'a, str> {
        if privacy == 0 || path_start(text).is_none() {
            return Cow::Borrowed(text);
        }
        let mut out = String::with_capacity(text.len());
        let mut rest = text;
        while let Some(i) = path_start(rest) {
            out.push_str(&rest[..i]);
            let tail = &rest[i..];
            // a path can hold spaces: it runs to the quote that opened it,
            // else to what ends a clause ("; ", ": ", ", ", " (", " · ") or
            // the end of the text (more hidden rather than less)
            let len = match rest[..i].chars().next_back() {
                Some(q @ ('\'' | '"' | '`')) => tail.find(q).unwrap_or(tail.len()),
                _ => ["; ", ": ", ", ", " (", " · ", " - ", "\n", "\t"].iter().filter_map(|sep| tail.find(sep)).min().unwrap_or(tail.len()),
            };
            let p = tail[..len].trim_end_matches(END);
            if p.is_empty() {
                // what stands where a drive letter would ends a clause
                let n = tail.chars().next().map_or(0, char::len_utf8);
                out.push_str(&tail[..n]);
                rest = &tail[n..];
                continue;
            }
            out.push_str(&self.label(Kind::Path, p));
            rest = &tail[p.len()..];
        }
        out.push_str(rest);
        Cow::Owned(out)
    }
}

/// What ends a sentence or quote after a path.
const END: [char; 8] = [';', ',', ':', ')', ']', '\'', '"', '.'];

/// Prefixes of home directories on any host (a remote host's home is not
/// this one's `$HOME`).
const HOME_MARKS: [&str; 6] = ["/Users/", "/home/", "/root/", "/var/home/", "~/", ":\\Users\\"];

fn home() -> Option<&'static str> {
    static HOME: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    HOME.get_or_init(|| {
        std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")).ok().map(|h| h.trim_end_matches(['/', '\\']).to_string()).filter(|h| h.len() > 2)
    })
    .as_deref()
}

/// Whether `p` is a path in a home directory (any host's).
pub(crate) fn in_home(p: &str) -> bool {
    path_start(p) == Some(0)
}

/// Where the first path in a home directory starts in `word`.
fn path_start(word: &str) -> Option<usize> {
    path_start_with_home(word, home())
}

fn path_start_with_home(word: &str, home: Option<&str>) -> Option<usize> {
    let mut best: Option<usize> = None;
    let mut see = |i: usize| best = Some(best.map_or(i, |b| b.min(i)));
    for m in HOME_MARKS {
        if let Some(i) = word.find(m) {
            // "C:\Users\…": from the drive letter
            let drive = m.starts_with(':') && i > 0 && word.as_bytes()[i - 1].is_ascii_alphabetic();
            see(if drive { i - 1 } else { i });
        }
    }
    if let Some(h) = home
        && !h.is_empty()
    {
        let step = h.chars().next().map_or(1, char::len_utf8);
        let mut from = 0;
        while let Some(k) = word[from..].find(h) {
            let i = from + k;
            if word[i + h.len()..].chars().next().is_none_or(|c| c == '/' || c == '\\') {
                see(i);
                break;
            }
            from = i + step;
        }
    }
    // "/root" alone, at the end of the text or of a clause
    let mut from = 0;
    while let Some(k) = word[from..].find("/root") {
        let i = from + k;
        if word[i + 5..].chars().next().is_none_or(|c| !c.is_alphanumeric() && c != '_' && c != '-' && c != '.') {
            see(i);
            break;
        }
        from = i + 5;
    }
    best
}

/// The last part of a path.
fn base(p: &str) -> &str {
    let t = p.trim_end_matches(['/', '\\']);
    t.rsplit(['/', '\\']).next().filter(|b| !b.is_empty()).unwrap_or(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_are_stable_per_kind_and_value() {
        let a = Anon::new();
        assert_eq!(a.label(Kind::Process, "build-x"), "process 1");
        assert_eq!(a.label(Kind::Process, "test-y"), "process 2");
        assert_eq!(a.label(Kind::Process, "build-x"), "process 1", "seen again: the same number");
        // each kind counts on its own
        assert_eq!(a.label(Kind::Path, "build-x"), "path 1");
        assert_eq!(a.label(Kind::Path, "/w/secret"), "path 2");
        assert_eq!(a.label(Kind::Process, "test-y"), "process 2");
        // asked a thousand times in any order, nothing moves
        for i in 0..1000 {
            let _ = a.label(Kind::Addr, &format!("a{}", i % 7));
        }
        assert_eq!(a.label(Kind::Addr, "a3"), "addr 4");
        assert_eq!(a.label(Kind::Process, "build-x"), "process 1");
    }

    #[test]
    fn programs_mounts_and_free_text() {
        let a = Anon::new();
        // programs: a plain name stays at 1; a path keeps its last part,
        // unless it is in a home directory; at 2 every name is a number
        assert_eq!(a.program(1, "sshd", "/usr/sbin/sshd -D"), "sshd");
        assert_eq!(a.program(1, "/usr/bin/python3", ""), "python3");
        assert_eq!(a.program(1, "python3", "python3 /home/u/secret.py"), "python3", "a script's path is an argument");
        assert_eq!(a.program(1, "/home/u/secret-proj/target/release/tool", ""), "process 1");
        assert_eq!(a.program(1, "/Users/u/x/run.sh", ""), "process 2");
        // Linux: the name is the file's name alone; the command line says
        // it was started from a home directory
        assert_eq!(a.program(1, "secret-tool", "/home/u/secret-proj/secret-tool --x"), "process 3");
        assert_eq!(a.program(2, "sshd", ""), "process 4");
        assert_eq!(a.program(2, "/home/u/secret-proj/target/release/tool", ""), "process 1");
        assert_eq!(a.program(0, "/home/u/secret", ""), "/home/u/secret");
        // mounts in a home directory only
        assert_eq!(a.mount(1, "/"), "/");
        assert_eq!(a.mount(1, "/Volumes/Backup"), "/Volumes/Backup");
        assert_eq!(a.mount(1, "/home/u/secret-mount"), "fs 1");
        assert_eq!(a.mount(0, "/home/u/secret-mount"), "/home/u/secret-mount");
        // free text: the path only, the punctuation around it stays
        assert_eq!(a.scrub(1, "saved to /home/u/.config/bedside/config.toml; reloaded"), "saved to path 1; reloaded");
        assert_eq!(a.scrub(1, "no daemon on unix:/Users/u/s.sock (x)"), "no daemon on unix:path 2 (x)");
        assert_eq!(a.scrub(1, "open '/home/u/.config/bedside/config.toml': denied"), "open 'path 1': denied");
        assert_eq!(a.scrub(1, "C:\\Users\\u\\secret, ok"), "path 3, ok");
        // a path with spaces: hidden whole, to its quote or clause end
        assert_eq!(a.scrub(1, "saved to /home/u/Client Secret/config.toml; the daemon reloaded it"), "saved to path 4; the daemon reloaded it");
        assert_eq!(a.scrub(1, "open '/home/u/Client Secret/c.toml' failed"), "open 'path 5' failed");
        assert_eq!(a.scrub(1, "saved to /home/u/Client Secret/config.toml"), "saved to path 4");
        assert_eq!(a.scrub(1, "home is /root, ok"), "home is path 6, ok");
        assert_eq!(a.scrub(1, "nothing here /usr/lib"), "nothing here /usr/lib");
        assert_eq!(a.scrub(0, "/home/u/x"), "/home/u/x");
        // no drive letter before the colon, but half a character (SEC-6)
        for c in ["é", "名", "😀", " ", "1"] {
            let t = a.scrub(1, &format!("{c}:\\Users\\u\\zq, ok")).into_owned();
            assert!(t.starts_with(&format!("{c}path ")) && t.ends_with(", ok") && !t.contains("zq"), "{t}");
        }
        assert!(a.scrub(2, ":\\Users\\zq").starts_with("path "));
        assert!(in_home("/root/x") && in_home("/root") && !in_home("/rootfs") && !in_home("/usr/home"));
        // TUI-001: a non-boundary custom $HOME prefix earlier in the string must not skip a later $HOME path
        // (uses a non-HOME_MARKS prefix so the $HOME loop is exercised unconditionally on all OSes).
        let sample = "prefix /srv/alice2: /srv/alice/secret-file";
        assert_eq!(path_start_with_home(sample, Some("/srv/alice")), sample.find("/srv/alice/secret-file"));
        assert_eq!(path_start_with_home("prefix /srv/alice2: ok", Some("/srv/alice")), None);
        assert_eq!(path_start_with_home("prefix /srv/alice", Some("/srv/alice")), Some(7));
        // cgroups / units: verbatim at 0, stable "group N" at 1 and 2
        assert_eq!(a.cgroup(0, "docker:a1b2c3d4e5f6"), "docker:a1b2c3d4e5f6");
        assert_eq!(a.cgroup(1, "docker:a1b2c3d4e5f6"), "group 1");
        assert_eq!(a.cgroup(1, "postgres.service"), "group 2");
        assert_eq!(a.cgroup(2, "docker:a1b2c3d4e5f6"), "group 1");
        assert_eq!(a.cgroup(1, ""), "");
    }
}
