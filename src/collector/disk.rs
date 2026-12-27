use super::*;

// ---------------------------------------------------------------- disk

/// What [`enforce`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Enforced {
    /// files removed, and their size
    pub files: usize,
    pub bytes: u64,
    /// bytes still over the budget: in files that are never deleted, or
    /// could not be
    pub over: u64,
    /// seconds by which the clock is ahead of the time retention went by
    /// (0: it is believed)
    pub doubted: i64,
}

/// Retention of every copy (its host's, or the defaults for a host no
/// longer configured; a tier at 0 is deleted), then the budget over all
/// of them (`budget::plan_cats`): while over it, the oldest file of the host
/// and tier furthest through its retention goes, never the newest file of a
/// host's tier nor one whose span reaches now.
///
/// After a jump of the clock by a week or more retention goes by the time
/// before it, as the store's does ([`store::trusted_now`], here over the
/// hours of all copies): a wrong clock must not empty every copy.
pub fn enforce(opts: &Opts, now: i64) -> Enforced {
    let mut done = Enforced::default();
    let mut cats: Vec<Cat> = Vec::new();
    let mut host_meta: Vec<(PathBuf, i64, i64)> = Vec::new();
    for d in sys::list_dir(&opts.dir) {
        let hdir = opts.dir.join(&d);
        if !hdir.is_dir() {
            continue;
        }
        let t = opts.targets.iter().find(|t| copy::dir_name(&t.name) == d);
        let m1_ret = t.map_or(opts.m1_retention, |t| t.m1_retention);
        let m15_ret = t.map_or(opts.m15_retention, |t| t.m15_retention);
        cats.extend(
            [copy::M1, copy::M15].into_iter().zip([m1_ret, m15_ret]).map(|(tier, retention)| budget::tier_cat(&hdir, &Tier { retention, ..tier }, now)),
        );
        host_meta.push((hdir, m1_ret, m15_ret));
    }
    let trusted = store::trusted_now(&last_hours(&cats, now), now);
    done.doubted = now.saturating_sub(trusted);
    let mut remove = |path: PathBuf, size: u64| {
        let gone = std::fs::remove_file(path).is_ok();
        if gone {
            done.files += 1;
            done.bytes = done.bytes.saturating_add(size);
        }
        gone
    };
    // Add top_procs daily TSVs and marks files to the same retention and budget
    // accounting pass so zero retention removes them and budget covers them.
    for (hdir, m1_ret, m15_ret) in &host_meta {
        let max_ret = (*m1_ret).max(*m15_ret);
        let marks_path = hdir.join(crate::marks::FILE);
        if max_ret <= 0 {
            if let Some(sz) = sys::file_size(&marks_path) {
                let _ = remove(marks_path, sz);
            }
        } else {
            crate::marks::expire_dir(hdir, trusted.saturating_sub(max_ret));
            if let Some(sz) = sys::file_size(&marks_path) {
                cats.push(Cat {
                    dir: hdir.clone(),
                    span: 86400,
                    retention: max_ret,
                    files: vec![DataFile { name: crate::marks::FILE.into(), start: now, end: now + 86400, size: sz, keep: true }],
                });
            }
        }
        let top_ret = (*m1_ret).min(30 * 86400);
        let top_dir = hdir.join(crate::top_procs::DIR);
        let day_files = crate::top_procs::list_day_files(&top_dir);
        if !day_files.is_empty() {
            let last_idx = day_files.len() - 1;
            let files = day_files
                .into_iter()
                .enumerate()
                .map(|(i, (day, name, size))| {
                    let start = day.saturating_mul(86400);
                    let end = start.saturating_add(86400);
                    DataFile { name, start, end, size, keep: i == last_idx || end > now }
                })
                .collect();
            cats.push(Cat { dir: top_dir, span: 86400, retention: top_ret, files });
        }
    }
    for c in &mut cats {
        // a tier kept 0 days is not kept at all
        let old = |f: &DataFile| c.retention <= 0 || f.end <= trusted.saturating_sub(c.retention);
        c.files.retain(|f| !(old(f) && remove(c.dir.join(&f.name), f.size)));
    }
    if let Some(budget) = opts.budget {
        let left = budget::plan_cats(&cats, &[], Some(budget), now, |c, f| {
            let f = &cats[c].files[f];
            remove(cats[c].dir.join(&f.name), f.size)
        });
        done.over = left.saturating_sub(budget);
    }
    done
}

/// Whether every hour in `[start, end)` with `h <= now` is already in `hours`.
fn all_hours_covered(hours: &std::collections::BTreeSet<i64>, start: i64, end: i64, now: i64) -> bool {
    let hour = store::HOUR as i64;
    let Some(span) = end.checked_sub(start) else { return false };
    if span <= 0 || span % hour != 0 {
        return false;
    }
    let last_in_chunk = end - hour;
    let max_h = last_in_chunk.min(now);
    if max_h < start {
        return true;
    }
    let count = (max_h - start) / hour + 1;
    if (hours.len() as i64) < count {
        return false;
    }
    (0..count).all(|k| hours.contains(&(start + k * hour)))
}

/// The last hours up to `now` the files of `cats` have data for, ascending,
/// at least as many as `store::trusted_now` looks at. The files are read for
/// it, newest first: a week's file can hold a quarter of an hour.
pub(super) fn last_hours(cats: &[Cat], now: i64) -> Vec<i64> {
    let mut files: Vec<(&Cat, &DataFile)> = cats.iter().flat_map(|c| c.files.iter().map(move |f| (c, f))).filter(|(_, f)| f.start <= now).collect();
    files.sort_by_key(|(_, f)| std::cmp::Reverse((f.end, f.start)));
    let mut hours = std::collections::BTreeSet::new();
    let mut buf = Vec::new();
    for (c, f) in files {
        if hours.len() >= store::JUMP_HOLDS {
            break;
        }
        if all_hours_covered(&hours, f.start, f.end, now) {
            continue;
        }
        if store::read_chunk_into(&c.dir, f.start, &mut buf).is_ok() {
            store::hours_with_data_into(&buf, now, &mut hours);
        }
    }
    hours.into_iter().collect()
}

/// Disk use of every copy: (host dir name, files, bytes, the state).
pub fn usage(dir: &Path) -> Vec<(String, usize, u64, State)> {
    let mut out = Vec::new();
    for d in sys::list_dir(dir) {
        let hdir = dir.join(&d);
        if !hdir.is_dir() {
            continue;
        }
        let (mut files, mut bytes) = (0usize, 0u64);
        for t in [copy::M1, copy::M15] {
            let tdir = store::tier_dir(&hdir, t.name);
            for s in store::list_chunks(&tdir) {
                files += 1;
                bytes += sys::file_size(tdir.join(store::chunk_name(s))).unwrap_or(0);
            }
        }
        for (_, _, sz) in crate::top_procs::list_day_files(&hdir.join(crate::top_procs::DIR)) {
            files += 1;
            bytes = bytes.saturating_add(sz);
        }
        if let Some(sz) = sys::file_size(hdir.join(crate::marks::FILE)) {
            files += 1;
            bytes = bytes.saturating_add(sz);
        }
        out.push((d, files, bytes, State::load(&hdir)));
    }
    out.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    out
}
