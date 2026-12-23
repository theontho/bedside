//! The TOML subset bedside's files are written in (`config.toml`, the
//! `[btop]` and `[theme]` sections the TUI saves into it): `[section]`
//! headers, one `key = value` a line, `#` comments, basic ("...", with
//! the `\\` and `\"` escapes) and literal ('...') strings, bare
//! values, `[a, b]` arrays and `{ k = v }` inline tables. The one reader
//! for them: the config parser, the code that rewrites single keys
//! (`config::set_keys`) and the TUI's theme saving all split lines here.

use std::borrow::Cow;

/// One line of a file, split.
pub struct Line<'a> {
    /// 1-based
    pub no: usize,
    /// the whole line, without its `\n`
    pub text: &'a str,
    /// the line up to its comment (`text[code.len()..]` is the comment)
    pub code: &'a str,
    /// the section the line is in; for a header, the one it opens
    pub section: &'a str,
    pub kind: Kind<'a>,
}

pub enum Kind<'a> {
    /// empty, or only a comment
    Blank,
    /// `[section]`
    Header,
    /// `key = value`: the key unquoted, the value as written (trimmed)
    Pair(&'a str, &'a str),
    /// anything else
    Bad,
}

/// The lines of `text`, each with its section.
pub fn lines(text: &str) -> impl Iterator<Item = Line<'_>> {
    let mut section = "";
    text.split('\n').enumerate().map(move |(i, raw)| {
        let code = strip_comment(raw);
        let t = code.trim_matches(|c| c == ' ' || c == '\t' || c == '\r');
        let kind = if t.is_empty() {
            Kind::Blank
        } else if t.starts_with('[') {
            section = t.trim_matches(|c| c == ' ' || c == '[' || c == ']');
            Kind::Header
        } else {
            match t.find('=') {
                Some(eq) => Kind::Pair(key(&t[..eq]), t[eq + 1..].trim_matches(|c| c == ' ' || c == '\t')),
                None => Kind::Bad,
            }
        };
        Line { no: i + 1, text: raw, code, section, kind }
    })
}

/// A key: bare, or quoted (no escapes in keys).
fn key(k: &str) -> &str {
    let k = k.trim_matches(|c| c == ' ' || c == '\t');
    let b = k.as_bytes();
    if b.len() >= 2 && (b[0] == b'"' || b[0] == b'\'') && b[b.len() - 1] == b[0] { &k[1..k.len() - 1] } else { k }
}

/// `line` up to a `#` outside strings.
pub fn strip_comment(line: &str) -> &str {
    let (mut q, mut esc) = (0u8, false);
    for (i, c) in line.bytes().enumerate() {
        if q == b'"' && esc {
            esc = false;
        } else if q == b'"' && c == b'\\' {
            esc = true;
        } else if q != 0 {
            if c == q {
                q = 0;
            }
        } else if c == b'"' || c == b'\'' {
            q = c;
        } else if c == b'#' {
            return &line[..i];
        }
    }
    line
}

/// A value as a string: a basic string unescaped, a literal string as it
/// is, anything else (numbers, booleans, bare words) as written.
pub fn string(v: &str) -> Cow<'_, str> {
    let b = v.as_bytes();
    if b.len() < 2 || b[b.len() - 1] != b[0] {
        return Cow::Borrowed(v);
    }
    let inner = &v[1..v.len() - 1];
    match b[0] {
        b'\'' => Cow::Borrowed(inner),
        b'"' if !inner.contains('\\') => Cow::Borrowed(inner),
        b'"' => {
            let mut out = String::with_capacity(inner.len());
            let mut it = inner.chars();
            while let Some(c) = it.next() {
                if c != '\\' {
                    out.push(c);
                    continue;
                }
                match it.next() {
                    Some(e @ ('\\' | '"')) => out.push(e),
                    // anything else is kept as written: "C:\Users\me\tokens"
                    // is a Windows path, not a tab
                    Some(e) => {
                        out.push('\\');
                        out.push(e);
                    }
                    None => out.push('\\'),
                }
            }
            Cow::Owned(out)
        }
        _ => Cow::Borrowed(v),
    }
}

/// `s` as a basic string's contents (what [`string`] reads back).
pub fn escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Split `a = "x", b = 'y, z'` at the commas outside strings.
pub fn split_top(v: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let (mut q, mut esc, mut from) = (0u8, false, 0);
    for (i, c) in v.bytes().enumerate() {
        if q == b'"' && esc {
            esc = false;
        } else if q == b'"' && c == b'\\' {
            esc = true;
        } else if q != 0 {
            if c == q {
                q = 0;
            }
        } else if c == b'"' || c == b'\'' {
            q = c;
        } else if c == b',' {
            out.push(&v[from..i]);
            from = i + 1;
        }
    }
    out.push(&v[from..]);
    out
}

/// `["a", 'b', c]`: its items as strings (empty ones left out).
pub fn array(v: &str) -> Vec<String> {
    let inner = v.trim().trim_start_matches('[').trim_end_matches(']');
    split_top(inner).into_iter().map(|t| string(t.trim()).into_owned()).filter(|t| !t.is_empty()).collect()
}

/// One entry inside an inline table (`{ k = v }`), keeping both the unquoted
/// key name and the raw key token (preserving quotes such as `"owner#tag"`).
pub struct TableItem<'a> {
    pub key: &'a str,
    pub raw_key: &'a str,
    pub val: &'a str,
}

/// `{ a = 1, b = "x" }`: its entries with raw key tokens preserved; None when
/// `v` is not an inline table, Err for an item that is not `key = value`.
pub fn inline_table_raw(v: &str) -> Option<Result<Vec<TableItem<'_>>, ()>> {
    let inner = v.trim().strip_prefix('{')?.strip_suffix('}')?;
    let mut out = Vec::new();
    for item in split_top(inner) {
        let item = item.trim();
        if item.is_empty() {
            continue;
        }
        let Some((k, val)) = item.split_once('=') else { return Some(Err(())) };
        let raw_key = k.trim_matches(|c| c == ' ' || c == '\t');
        out.push(TableItem { key: key(raw_key), raw_key, val: val.trim() });
    }
    Some(Ok(out))
}

/// `{ a = 1, b = "x" }`: its keys and raw values; None when `v` is not an
/// inline table, Err for an item that is not `key = value`.
pub fn inline_table(v: &str) -> Option<Result<Vec<(&str, &str)>, ()>> {
    inline_table_raw(v).map(|r| r.map(|items| items.into_iter().map(|it| (it.key, it.val)).collect()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strings_comments_and_lines() {
        assert_eq!(string("\"a\\\"b\\\\c\""), "a\"b\\c");
        assert_eq!(string("'C:\\x'"), "C:\\x");
        assert_eq!(string("\"C:\\x\""), "C:\\x", "an unknown escape stays");
        assert_eq!(string(r#""C:\Temp\tokens\new""#), r"C:\Temp\tokens\new", "no tab, no newline");
        assert_eq!(string("42"), "42");
        assert_eq!(string("\""), "\"");
        for s in ["plain", "a \"quoted\" \\ path", "C:\\tmp\\new", ""] {
            assert_eq!(string(&format!("\"{}\"", escape(s))), s);
        }
        assert_eq!(strip_comment("a = \"x # y\" # z"), "a = \"x # y\" ");
        assert_eq!(strip_comment("a = \"x \\\" # y\" # z"), "a = \"x \\\" # y\" ");
        assert_eq!(strip_comment("a = 'x \\' # y"), "a = 'x \\' ");
        assert_eq!(array("[\"a, b\", 'c' , , d]"), ["a, b", "c", "d"]);
        let t = inline_table("{ addr = \"h:1\", 'token' = \"x, y\" }").unwrap().unwrap();
        assert_eq!(t, [("addr", "\"h:1\""), ("token", "\"x, y\"")]);
        assert!(inline_table("\"x\"").is_none());
        assert!(inline_table("{ oops }").unwrap().is_err());

        let text = "top = 1\n[a] # c\n\"k\" = \"v\"  # note\n\n  # only a comment\nbad line\n[b.c]\nx=y";
        let got: Vec<(usize, &str, String)> = lines(text)
            .map(|l| {
                let k = match l.kind {
                    Kind::Blank => "blank".to_string(),
                    Kind::Header => "header".to_string(),
                    Kind::Pair(k, v) => format!("{k}={v}"),
                    Kind::Bad => "bad".to_string(),
                };
                (l.no, l.section, k)
            })
            .collect();
        let want: Vec<(usize, &str, String)> = [
            (1, "", "top=1"),
            (2, "a", "header"),
            (3, "a", "k=\"v\""),
            (4, "a", "blank"),
            (5, "a", "blank"),
            (6, "a", "bad"),
            (7, "b.c", "header"),
            (8, "b.c", "x=y"),
        ]
        .into_iter()
        .map(|(n, s, k)| (n, s, k.to_string()))
        .collect();
        assert_eq!(got, want);
        let l = lines("k = 1   # mine").next().unwrap();
        assert_eq!((l.code, &l.text[l.code.len()..]), ("k = 1   ", "# mine"));
    }
}
