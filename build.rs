// Marks development builds (src/buildinfo.rs decides): sets BEDSIDE_DEV
// ("1" or "0") and BEDSIDE_BUILD_LABEL (the branch, commit or build time of
// a development build; empty for a release) for src/sys.rs.
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

include!("src/buildinfo.rs");

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src/buildinfo.rs");
    println!("cargo:rerun-if-env-changed=BEDSIDE_BUILD");
    println!("cargo:rerun-if-env-changed=SOURCE_DATE_EPOCH");
    println!("cargo:rerun-if-env-changed=BEDSIDE_BUILD_LABEL");
    println!("cargo:rerun-if-env-changed=BEDSIDE_BUILD_SHA");
    println!("cargo:rerun-if-env-changed=BEDSIDE_BUILD_TIME");
    // Windows: load the DLLs the program is linked to from System32 only,
    // not from the directory it is started from or its own
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo:rustc-link-arg-bins=/DEPENDENTLOADFLAG:0x800");
    }
    let dir = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let version = std::env::var("CARGO_PKG_VERSION").expect("CARGO_PKG_VERSION");
    // only a checkout of bedside itself: a crate unpacked inside some other
    // repository (cargo package's verify step, a vendored copy) is a release
    let git = if dir.join(".git").exists() { git_state(&dir, &version) } else { None };
    let epoch = std::env::var("SOURCE_DATE_EPOCH")
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or_else(|| SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64));
    let build = std::env::var("BEDSIDE_BUILD").ok();
    let label = match decide(&version, build.as_deref(), git.as_ref(), epoch) {
        Ok(l) => l,
        Err(e) => panic!("{e}"),
    };
    // a build where git can't see the checkout (tools/deploy.sh's container)
    // is given its label by whoever can
    let given = std::env::var("BEDSIDE_BUILD_LABEL").ok().map(|l| l.trim().to_string()).filter(|l| !l.is_empty());
    let label = label.map(|l| given.map_or(l, |g| clean(&g)));
    // the TUI's dev bar: branch - commit (time is formatted dynamically at
    // render time in local time with age, from BEDSIDE_BUILD_TIME or git, or
    // epoch when there is no git checkout)
    let env = |k: &str| std::env::var(k).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
    let sha = env("BEDSIDE_BUILD_SHA").or_else(|| git.as_ref().and_then(|g| g.sha.clone()));
    let time = env("BEDSIDE_BUILD_TIME")
        .or_else(|| git.as_ref().and_then(|_| run_git(&dir, &["log", "-1", "--format=%ct"])))
        .and_then(|t| t.parse::<i64>().ok())
        .or_else(|| git.is_none().then_some(epoch));
    let bar = label.as_ref().map(|l| bar_text(l, sha.as_deref(), time)).unwrap_or_default();
    let time_env = label.as_ref().and(time).map_or_else(String::new, |t| t.to_string());
    println!("cargo:rustc-env=BEDSIDE_DEV={}", if label.is_some() { "1" } else { "0" });
    println!("cargo:rustc-env=BEDSIDE_BUILD_LABEL={}", label.unwrap_or_default());
    println!("cargo:rustc-env=BEDSIDE_BUILD_BAR={bar}");
    println!("cargo:rustc-env=BEDSIDE_BUILD_TIME={time_env}");
}

/// HEAD's tags, branch and commit, or None if git is missing or fails. Asks
/// cargo to rerun this when HEAD moves (checkout, commit, tag), not on every
/// edit.
fn git_state(dir: &Path, version: &str) -> Option<GitState> {
    let sha = run_git(dir, &["rev-parse", "--short", "HEAD"])?;
    let branch = run_git(dir, &["symbolic-ref", "--short", "-q", "HEAD"]);
    let tags_at_head = run_git(dir, &["tag", "--points-at", "HEAD"]).map_or_else(Vec::new, |t| t.lines().map(str::to_string).collect());
    // a worktree keeps HEAD in its own git dir and the refs in the common
    // one; --git-path knows which
    let mut watch = vec!["HEAD".to_string(), "packed-refs".into(), "refs/tags".into(), format!("refs/tags/v{version}")];
    if let Some(b) = &branch {
        watch.push(format!("refs/heads/{b}"));
    }
    let mut seen = Vec::new();
    for w in watch {
        // a missing path would rerun this on every build: for a ref that is
        // only in packed-refs, watch the nearest directory of refs/ that
        // exists, so a commit writing the ref out is seen
        let mut name = w.as_str();
        loop {
            if let Some(p) = run_git(dir, &["rev-parse", "--git-path", name]).map(|p| dir.join(p)).filter(|p| p.exists()) {
                if !seen.contains(&p) {
                    println!("cargo:rerun-if-changed={}", p.display());
                    seen.push(p);
                }
                break;
            }
            match name.rsplit_once('/') {
                Some((parent, _)) if parent.starts_with("refs") => name = parent,
                _ => break,
            }
        }
    }
    Some(GitState { tags_at_head, branch, sha: Some(sha) })
}

fn run_git(dir: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git").env_remove("GIT_DIR").env_remove("GIT_WORK_TREE").arg("-C").arg(dir).args(args).output().ok()?;
    let s = String::from_utf8(out.stdout).ok()?;
    let s = s.trim();
    (out.status.success() && !s.is_empty()).then(|| s.to_string())
}
