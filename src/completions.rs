//! `bedside completions SHELL` and `bedside man`: completion scripts and
//! the man page, written from the command line's own tables (src/main.rs),
//! so they list what the parser takes.
use crate::{COMMANDS, COMMON, Cmd, DEV, HOST, OPTIONS, USAGE, VERBS, Val, val_of};
use std::fmt::Write as _;

/// The commands shown to users, the TUI (no command word) first.
fn commands() -> impl Iterator<Item = &'static Cmd> {
    COMMANDS.iter().filter(|c| !DEV.contains(&c.name))
}

/// The options `c` takes, in the table's order.
fn options(c: &Cmd) -> Vec<&'static str> {
    OPTIONS.iter().map(|(n, _)| *n).filter(|n| c.takes(n)).collect()
}

/// The words `c`'s first argument can be.
fn verbs(c: &Cmd) -> Vec<&'static str> {
    VERBS.iter().find(|(n, _)| *n == c.name).map(|(_, v)| v.iter().map(|(w, _)| *w).collect()).unwrap_or_default()
}

/// Options whose value is a file or directory.
const PATHS: [&str; 5] = ["--config", "--data", "--socket", "--log", "--from"];

fn takes_value(name: &str) -> bool {
    val_of(name).is_some_and(|v| !matches!(v, Val::Flag))
}

/// The completion script for `shell`; None for a shell there is none for.
pub fn script(shell: &str) -> Option<String> {
    match shell {
        "bash" => Some(bash()),
        // zsh runs the bash script through its own bashcompinit
        "zsh" => Some(format!("#compdef bedside\nautoload -U +X bashcompinit && bashcompinit\n{}", bash())),
        "fish" => Some(fish()),
        "powershell" => Some(powershell()),
        _ => None,
    }
}

fn bash() -> String {
    let words = |c: &Cmd| [verbs(c), options(c)].concat().join(" ");
    let names: Vec<&str> = commands().map(|c| c.name).filter(|n| *n != "tui").collect();
    let valued: Vec<&str> = OPTIONS.iter().map(|(n, _)| *n).filter(|n| takes_value(n)).collect();
    let free: Vec<&str> = valued.iter().copied().filter(|n| !PATHS.contains(n)).collect();
    let mut arms = String::new();
    for c in commands() {
        let (name, extra) = if c.name == "tui" { ("\"\"", format!("{} ", names.join(" "))) } else { (c.name, String::new()) };
        let _ = writeln!(arms, "    {name}) words=\"{extra}{} --help\" ;;", words(c));
    }
    format!(
        "# bedside completion (bedside completions bash)
_bedside() {{
  local cur prev cmd=\"\" words i
  cur=\"${{COMP_WORDS[COMP_CWORD]}}\"
  prev=\"${{COMP_WORDS[COMP_CWORD-1]}}\"
  case \"$prev\" in
    {}) COMPREPLY=($(compgen -f -- \"$cur\")); return ;;
    {}) COMPREPLY=(); return ;;
  esac
  for ((i = 1; i < COMP_CWORD; i++)); do
    case \"${{COMP_WORDS[i]}}\" in
      {}) ((i++)) ;;
      -*) ;;
      *) cmd=\"${{COMP_WORDS[i]}}\"; break ;;
    esac
  done
  case \"$cmd\" in
{arms}    *) words=\"\" ;;
  esac
  COMPREPLY=($(compgen -W \"$words\" -- \"$cur\"))
}}
complete -F _bedside bedside
",
        PATHS.join("|"),
        free.join("|"),
        valued.join("|"),
    )
}

fn fish() -> String {
    let mut o = String::from("# bedside completion (bedside completions fish)\ncomplete -c bedside -f\n");
    let names: Vec<&str> = commands().map(|c| c.name).filter(|n| *n != "tui").collect();
    let _ = writeln!(o, "complete -c bedside -n __fish_use_subcommand -a '{}'", names.join(" "));
    for c in commands() {
        let when = if c.name == "tui" { "__fish_use_subcommand".to_string() } else { format!("'__fish_seen_subcommand_from {}'", c.name) };
        let v = verbs(c);
        if !v.is_empty() {
            let _ = writeln!(o, "complete -c bedside -n {when} -a '{}'", v.join(" "));
        }
        for n in options(c) {
            let opt = n.strip_prefix("--").map_or_else(|| format!("-s {}", &n[1..]), |l| format!("-l {l}"));
            let value = if PATHS.contains(&n) {
                " -r -F"
            } else if takes_value(n) {
                " -x"
            } else {
                ""
            };
            let _ = writeln!(o, "complete -c bedside -n {when} {opt}{value}");
        }
    }
    o
}

fn powershell() -> String {
    let list = |v: &[&str]| v.iter().map(|w| format!("'{w}'")).collect::<Vec<_>>().join(", ");
    let names: Vec<&str> = commands().map(|c| c.name).filter(|n| *n != "tui").collect();
    let valued: Vec<&str> = OPTIONS.iter().map(|(n, _)| *n).filter(|n| takes_value(n)).collect();
    let mut table = String::new();
    for c in commands() {
        let mut w = if c.name == "tui" { names.clone() } else { verbs(c) };
        w.extend(options(c));
        w.push("--help");
        let _ = writeln!(table, "    '{}' = @({})", c.name, list(&w));
    }
    format!(
        "# bedside completion (bedside completions powershell)
Register-ArgumentCompleter -Native -CommandName bedside -ScriptBlock {{
  param($word, $ast, $cursor)
  $words = @{{
{table}  }}
  $valued = @({})
  $cmd = 'tui'
  $skip = $false
  foreach ($e in $ast.CommandElements | Select-Object -Skip 1) {{
    $t = $e.ToString()
    if ($e.Extent.EndOffset -ge $cursor) {{ break }}
    if ($skip) {{ $skip = $false; continue }}
    if ($valued -ccontains $t) {{ $skip = $true; continue }}
    if ($cmd -eq 'tui' -and -not $t.StartsWith('-')) {{ $cmd = $t }}
  }}
  if ($skip) {{ return }}
  $words[$cmd] | Where-Object {{ $_ -like \"$word*\" }} | ForEach-Object {{
    [System.Management.Automation.CompletionResult]::new($_, $_, 'ParameterValue', $_)
  }}
}}
",
        list(&valued)
    )
}

/// Text as roff takes it literally.
fn roff(s: &str) -> String {
    s.lines()
        .map(|l| {
            let l = l.replace('\\', "\\e").replace('-', "\\-");
            // a line that starts with a dot or a quote is a request
            if l.starts_with(['.', '\'']) { format!("\\&{l}\n") } else { format!("{l}\n") }
        })
        .collect()
}

/// `bedside.1`, from [`USAGE`] and the tables.
pub fn man() -> String {
    let (usage, notes) = USAGE.split_once("\n\nusage: ").map_or(("", USAGE), |(_, r)| r.split_once("\n\n").unwrap_or((r, "")));
    let mut o = format!(
        ".TH BEDSIDE 1 \"\" \"bedside {}\" \"User Commands\"\n.SH NAME\nbedside \\- compact system stats daemon and TUI\n.SH SYNOPSIS\n.nf\n",
        env!("CARGO_PKG_VERSION")
    );
    o.push_str(&roff(&format!("       {usage}")));
    o.push_str(".fi\n.SH DESCRIPTION\n");
    o.push_str(&roff(notes));
    o.push_str(".SH OPTIONS\n");
    for (name, val) in OPTIONS {
        let by: Vec<&str> = commands().filter(|c| c.takes(name)).map(|c| if c.name == "tui" { "the TUI" } else { c.name }).collect();
        if by.is_empty() {
            continue;
        }
        let value = match val {
            Val::Flag => String::new(),
            Val::Text(m) | Val::Num(m, ..) | Val::Interval(m) => format!(" {m}"),
        };
        let by = if COMMON.contains(name) || HOST.contains(name) { "see above".to_string() } else { by.join(", ") };
        let _ = write!(o, ".TP\n.B {}{}", roff(&format!("{name}{value}")), roff(&by));
    }
    o.push_str(
        ".SH EXIT STATUS\n0 on success, 1 on failure (for status: no daemon answered; for fsck: damaged files), 2 for a command line or config that is not valid, 69 from connect when no daemon runs.\n",
    );
    o.push_str(".SH SEE ALSO\nhttps://github.com/theontho/bedside (docs/CLI.md, docs/CONFIG.md)\n");
    o
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every script names every command and each command's options.
    #[test]
    fn scripts_list_the_tables() {
        for sh in ["bash", "zsh", "fish", "powershell"] {
            let t = script(sh).unwrap();
            for c in commands() {
                assert!(c.name == "tui" || t.contains(c.name), "{sh}: {}", c.name);
                for o in options(c) {
                    let o = if sh == "fish" { o.trim_start_matches('-') } else { o };
                    assert!(t.contains(o), "{sh}: {o}");
                }
                assert!(verbs(c).iter().all(|v| t.contains(v)), "{sh}: {}", c.name);
            }
            assert!(!t.contains("bench-sample"), "{sh}");
        }
        assert!(script("tcsh").is_none());
        assert!(PATHS.iter().all(|p| takes_value(p)));
    }

    /// The bash script completes, where there is a bash.
    #[cfg(unix)]
    #[test]
    fn bash_completes() {
        let run = |line: &str| {
            let n = line.split(' ').count() - 1;
            let words: Vec<String> = line.split(' ').map(|w| format!("'{w}'")).collect();
            let code = format!("{}\nCOMP_WORDS=({}); COMP_CWORD={n}; _bedside; echo \"${{COMPREPLY[*]}}\"", bash(), words.join(" "));
            let out = std::process::Command::new("bash").args(["--norc", "-c", &code]).output().ok()?;
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
        };
        let Some(got) = run("bedside su") else {
            eprintln!("no bash here: nothing checked");
            return;
        };
        assert_eq!(got, "summary");
        assert_eq!(run("bedside --data D export --me").unwrap(), "--metrics");
        assert_eq!(run("bedside token re").unwrap(), "revoke");
        assert_eq!(run("bedside summary --since ").unwrap(), "", "a value is the user's");
    }

    #[test]
    fn the_man_page_has_every_command() {
        let m = man();
        for c in commands().filter(|c| c.name != "tui") {
            assert!(m.contains(&format!("bedside {}", roff(c.name).trim_end())), "{}", c.name);
        }
        assert!(m.contains(".B \\-\\-since T\n") && m.contains(".SH EXIT STATUS"), "{m}");
        // nothing but requests starts a line with a dot
        assert!(m.lines().filter(|l| l.starts_with('.')).all(|l| [".TH", ".SH", ".TP", ".B ", ".nf", ".fi"].iter().any(|r| l.starts_with(r))));
    }

    #[test]
    fn powershell_skips_valued_flags_before_and_after_subcommand() {
        let ps = powershell();
        assert!(ps.contains("if ($skip) { return }"), "must suppress completions while expecting a flag value");
        assert!(ps.contains("if ($cmd -eq 'tui' -and -not $t.StartsWith('-')) { $cmd = $t }"), "must keep scanning options after subcommand");
    }
}
