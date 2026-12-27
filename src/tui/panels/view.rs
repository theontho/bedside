use super::*;

#[derive(PartialEq, Eq)]
struct FilterCacheKey {
    rows_gen: u64,
    rows_len: usize,
    scope_mine: bool,
    hide_kernel: bool,
    privacy: u8,
    anon_ptr: usize,
    me: String,
}

/// Cached compiled filter pattern, reusable NFA workspace, and filtered row
/// indices so redraws (`j`/`k`, mouse move, 1 Hz tick) avoid recompiling or
/// re-scanning rows when neither the rows nor filter inputs changed.
#[derive(Default)]
pub(super) struct FilterCache {
    pat_text: String,
    pub(super) pat: Pattern,
    scratch: RegexScratch,
    key: Option<FilterCacheKey>,
    pub(super) matched: Vec<usize>,
    #[cfg(test)]
    pub(super) pat_compiles: u64,
    #[cfg(test)]
    pub(super) filter_rebuilds: u64,
}

impl FilterCache {
    pub(super) fn invalidate_rows(&mut self) {
        self.key = None;
    }
}

impl PanelState {
    /// A key for the boxes; true when handled. Sort keys the host does not
    /// offer do nothing (they are not shown either).
    pub fn on_key(&mut self, k: u8, info: &Info) -> bool {
        if self.filter_edit {
            return self.on_filter_key(k);
        }
        if k == b'U' {
            self.units_mode = !self.units_mode;
            self.scroll = 0;
            if self.units_mode {
                self.detail = false;
                self.cancel_prompt();
            }
            return true;
        }
        if k == b'V' {
            self.hist_sort = 3;
            self.scroll = 0;
            return true;
        }
        if let Some(i) = SORT_KEYS.iter().position(|&sk| sk == k) {
            let key = procs::KEYS[i];
            match key {
                Key::Cpu => self.hist_sort = 0,
                Key::Mem => self.hist_sort = 1,
                Key::Disk => self.hist_sort = 2,
                _ => {}
            }
            if !has_key(info, key) {
                return false;
            }
            if self.key == key {
                self.reverse = !self.reverse;
            } else {
                self.key = key;
                self.reverse = false;
            }
            self.scroll = 0;
            self.p_req_ns = 0;
            return true;
        }
        match k {
            b'/' => {
                self.filter_edit = true;
                self.cancel_prompt();
                true
            }
            b' ' => {
                self.paused = !self.paused;
                if !self.paused {
                    self.p_req_ns = 0;
                }
                true
            }
            b'u' => {
                self.sticky = !self.sticky;
                true
            }
            b't' => {
                self.tree = !self.tree;
                if self.tree {
                    self.grouped = false;
                    self.selected_group = None;
                }
                self.scroll = 0;
                self.request_if_more_rows_needed();
                true
            }
            b'G' => {
                self.grouped = !self.grouped;
                if self.grouped {
                    self.tree = false;
                    self.selected_pid = None;
                    self.cancel_prompt();
                } else {
                    self.selected_group = None;
                }
                self.detail = false;
                self.scroll = 0;
                self.request_if_more_rows_needed();
                true
            }
            b'%' => {
                self.mem_pct = !self.mem_pct;
                true
            }
            b'o' => {
                self.scope_mine = !self.scope_mine;
                self.scroll = 0;
                self.request_if_more_rows_needed();
                true
            }
            b'H' => {
                self.hide_kernel = !self.hide_kernel;
                self.scroll = 0;
                self.request_if_more_rows_needed();
                true
            }
            b'x' => {
                if self.grouped
                    && let Some(ref g) = self.selected_group
                {
                    if !self.expanded_groups.remove(g) {
                        self.expanded_groups.insert(g.clone());
                    }
                    return true;
                }
                if self.tree
                    && let Some(pid) = self.selected_pid
                {
                    if !self.collapsed.remove(&pid) {
                        self.collapsed.insert(pid);
                    }
                    return true;
                }
                false
            }
            b'\r' | b'\n' => {
                if self.grouped {
                    if self.selected_group.is_none() {
                        if let Some(g) = self.view_line_groups.get(self.scroll).or_else(|| self.view_groups.first()) {
                            self.selected_group = Some(g.clone());
                            self.detail = true;
                            return true;
                        }
                        return false;
                    }
                    self.detail = !self.detail;
                    return true;
                }
                if self.selected_pid.is_none() {
                    if let Some(&pid) = self.view_pids.get(self.scroll).or_else(|| self.view_pids.first()) {
                        self.selected_pid = Some(pid);
                        self.detail = true;
                        return true;
                    }
                    return false;
                }
                self.detail = !self.detail;
                true
            }
            _ => false,
        }
    }

    /// Move selection cursor if a row is selected, else scroll the list by `n`.
    pub fn scroll_by(&mut self, n: isize) {
        if self.grouped {
            if let Some(ref sg) = self.selected_group
                && !self.view_groups.is_empty()
            {
                let cur = self.view_groups.iter().position(|g| g == sg).unwrap_or(0);
                let next = (cur as isize + n).clamp(0, (self.view_groups.len() - 1) as isize) as usize;
                self.selected_group = Some(self.view_groups[next].clone());
                let line = self.view_group_lines.get(next).copied().unwrap_or(next);
                if line < self.scroll {
                    self.scroll = line;
                } else if self.visible > 0 && line >= self.scroll + self.visible {
                    self.scroll = line + 1 - self.visible;
                }
                return;
            }
            let max = self.max_scroll() as isize;
            self.scroll = (self.scroll as isize + n).clamp(0, max) as usize;
            return;
        }
        if let Some(pid) = self.selected_pid
            && !self.view_pids.is_empty()
        {
            let cur = self.view_pids.iter().position(|&p| p == pid).unwrap_or_else(|| self.scroll.min(self.view_pids.len() - 1));
            let next = (cur as isize + n).clamp(0, (self.view_pids.len() - 1) as isize) as usize;
            self.selected_pid = Some(self.view_pids[next]);
            if next < self.scroll {
                self.scroll = next;
            } else if self.visible > 0 && next >= self.scroll + self.visible {
                self.scroll = next + 1 - self.visible;
            }
            return;
        }
        let max = self.max_scroll() as isize;
        self.scroll = (self.scroll as isize + n).clamp(0, max) as usize;
        self.request_if_more_rows_needed();
    }

    pub(super) fn total(&self) -> usize {
        if self.grouped || self.custom_view_len {
            return self.view_len;
        }
        if self.narrowed() || self.tree {
            return self.view_pids.len();
        }
        self.hdr.procs.saturating_sub(self.hdr.unreadable).max(self.rows.len())
    }

    pub(super) fn max_scroll(&self) -> usize {
        if self.grouped || self.custom_view_len {
            return self.total().saturating_sub(self.visible);
        }
        self.total().min(self.rows.len().max(MAX_ROWS)).saturating_sub(self.visible)
    }

    /// The open question or menu about the selected process, in at most `w`
    /// columns where a shorter form does.
    pub(super) fn prompt(&self, w: usize) -> Option<super::super::SBuf<64>> {
        if let Some((pid, act)) = self.kill_confirm {
            return Some(sf!(64, "{} {pid}? y/n", act.label()));
        }
        if let Some((pid, name)) = &self.sig_edit {
            let full = sf!(64, "{pid}: signal (name or number): {name}_");
            return Some(if ulen(&full) <= w { full } else { sf!(64, "{pid}: signal {name}_") });
        }
        let pid = self.sig_menu?;
        let full = sf!(64, "{pid}: {}", procs::MENU.0);
        #[cfg(not(windows))]
        let short = [procs::MENU.0, "1trm 2kil 3hup 4int 5stp 6cnt 0oth +/-n"];
        #[cfg(windows)]
        let short = [procs::MENU.0];
        #[cfg(not(windows))]
        let least = "1trm 2kil 3hup 4int 5stp 6cnt +/-n";
        #[cfg(windows)]
        let least = "1end 2susp 3res +/-pri";
        if ulen(&full) <= w {
            return Some(full);
        }
        Some(sf!(64, "{}", short.into_iter().find(|m| ulen(m) <= w).unwrap_or(least)))
    }

    /// Why the list is empty.
    pub(super) fn nothing_shown(&self) -> super::super::SBuf<64> {
        let bad = if self.filter_cache.pat_text == self.filter { self.filter_cache.pat.is_bad() } else { Pattern::new(&self.filter).is_bad() };
        if bad {
            return sf!(64, "not a regular expression: {}", cut(&self.filter, 36));
        }
        match self.partial_total_procs() {
            _ if !self.narrowed() => sf!(64, "no readable processes"),
            Some(tot) if self.find_names => sf!(64, "no match in the names of {tot} processes"),
            Some(tot) => sf!(64, "no match in the top {} of {tot} processes", self.top_rows()),
            None => sf!(64, "no matching processes"),
        }
    }

    /// What is shown depends on rows that may not have been received.
    pub(super) fn selects(&self) -> bool {
        self.narrowed() || self.tree || self.reverse || self.grouped
    }

    /// The top rows received (without those from below them).
    pub(super) fn top_rows(&self) -> usize {
        self.rows.len().saturating_sub(self.extra)
    }

    /// Only some of the rows are shown: a filter, or a kind left out.
    pub(super) fn narrowed(&self) -> bool {
        !self.filter.is_empty() || self.scope_mine || self.hide_kernel
    }

    /// Readable processes reported by the daemon when strictly greater than
    /// the rows received: a filter, the tree, the reversed order and the
    /// groups then work on the top rows only, and the box says so.
    pub(super) fn partial_total_procs(&self) -> Option<usize> {
        let readable = self.hdr.procs.saturating_sub(self.hdr.unreadable);
        (!self.rows.is_empty() && readable > self.top_rows()).then_some(readable)
    }

    /// The local user's name (the scope filter compares row users to it).
    pub(super) fn me(&mut self) -> &str {
        if self.me.is_empty() {
            self.me = procs::my_user();
        }
        &self.me
    }

    fn apply_inspect(&mut self, pid: i32, now: u64, d: procs::Inspect) {
        self.wake_rate = None;
        if let Some(w) = d.idle_wakeups {
            if let Some((pp, pw, pt)) = self.wake_prev
                && pp == pid
                && now > pt
                && w >= pw
            {
                self.wake_rate = Some((w - pw) as f64 / ((now - pt) as f64 / 1e9));
            }
            self.wake_prev = Some((pid, w, now));
        }
        self.insp = Some((pid, now, d));
    }

    /// The inspector refresh for the detail card: local host only, every
    /// 2 s while the card is open; dropped otherwise.
    ///
    /// When `wake` is `Some` (interactive TUI), `procs::inspect` runs on a
    /// single lightweight background worker thread so `draw()` never stalls
    /// on high-FD processes; when `None` (`--dump` and unit tests), it runs
    /// synchronously for deterministic output.
    pub fn refresh_inspect(&mut self, local: bool, wake: Option<&sys::LocalStream>) {
        if self.grouped {
            self.insp = None;
            if let Some(w) = self.inspect_worker.as_mut() {
                w.cancel();
            }
            return;
        }
        let pid = match self.selected_pid {
            Some(p) if self.detail && local => p,
            _ => {
                self.insp = None;
                if let Some(w) = self.inspect_worker.as_mut() {
                    w.cancel();
                }
                return;
            }
        };
        let now = sys::mono_ns();
        let Some(wake) = wake else {
            if self.insp.as_ref().is_some_and(|(p, t, _)| *p == pid && now.saturating_sub(*t) < INSPECT_EVERY_NS) {
                return;
            }
            let d = procs::inspect(pid);
            self.apply_inspect(pid, now, d);
            return;
        };
        if self.insp.as_ref().is_some_and(|(p, _, _)| *p != pid) {
            self.insp = None;
            self.wake_rate = None;
        }
        if self.inspect_worker.is_none() {
            self.inspect_worker = InspectWorker::spawn(Some(wake));
        }
        let Some(w) = self.inspect_worker.as_mut() else {
            if self.insp.as_ref().is_some_and(|(p, t, _)| *p == pid && now.saturating_sub(*t) < INSPECT_EVERY_NS) {
                return;
            }
            let d = procs::inspect(pid);
            self.apply_inspect(pid, now, d);
            return;
        };
        if let Some((at_ns, d)) = w.poll(pid) {
            self.apply_inspect(pid, at_ns, d);
        }
        let fresh = self.insp.as_ref().is_some_and(|(p, t, _)| *p == pid && now.saturating_sub(*t) < INSPECT_EVERY_NS);
        if !fresh && let Some(w) = self.inspect_worker.as_mut() {
            w.request(pid);
        }
    }

    #[cfg(test)]
    pub(super) fn build_view(&mut self) -> Vec<ViewRow<'_>> {
        if self.scope_mine {
            self.me();
        }
        Self::view_of(&self.rows, self, &btop::Ctx::DEFAULT)
    }

    #[cfg(test)]
    pub(super) fn build_groups(&mut self) -> Vec<GroupRollup<'_>> {
        if self.scope_mine {
            self.me();
        }
        Self::groups_of(&self.rows, self, &btop::Ctx::DEFAULT)
    }

    /// Whether `r` is shown: the scope, `H` and the filter `pat`, which at
    /// privacy 1 and above sees only what the screen shows (else typing
    /// would tell what a hidden command line holds).
    fn shows_with(r: &procs::Row, pat: &Pattern, sc: &mut RegexScratch, scope_mine: bool, me: &str, hide_kernel: bool, cx: &btop::Ctx) -> bool {
        if scope_mine && r.user != me || hide_kernel && is_kernel_thread(r) {
            return false;
        }
        if pat.is_empty() {
            return true;
        }
        if pat.is_bad() {
            return false;
        }
        pat.is_match_with(&cx.program(&r.name, &r.args), sc)
            || cx.privacy == 0 && (pat.is_match_with(&r.args, sc) || pat.is_match_with(&r.user, sc))
            || !r.cgroup.is_empty() && pat.is_match_with(&cx.cgroup(&r.cgroup), sc)
            || pat.is_match_with(&sf!(16, "{}", r.pid), sc)
    }

    /// Ensure the cached compiled `Pattern` and filtered row index list are up
    /// to date for the current rows, filter, scope, kernel-thread toggle, and
    /// privacy context.
    pub(super) fn ensure_filter_cache(&mut self, cx: &btop::Ctx) {
        if self.filter_cache.pat_text != self.filter {
            self.filter_cache.pat = Pattern::new(&self.filter);
            self.filter_cache.pat_text.clear();
            self.filter_cache.pat_text.push_str(&self.filter);
            self.filter_cache.key = None;
            #[cfg(test)]
            {
                self.filter_cache.pat_compiles += 1;
            }
        }
        let me = if self.scope_mine { self.me.as_str() } else { "" };
        let anon_ptr = std::ptr::from_ref(cx.anon) as usize;
        if let Some(ref k) = self.filter_cache.key
            && k.rows_gen == self.rows_gen
            && k.rows_len == self.rows.len()
            && k.scope_mine == self.scope_mine
            && k.hide_kernel == self.hide_kernel
            && k.privacy == cx.privacy
            && k.anon_ptr == anon_ptr
            && k.me == me
        {
            return;
        }
        self.filter_cache.matched.clear();
        if !self.filter_cache.pat.is_bad() {
            if self.filter_cache.pat.is_empty() && !self.scope_mine && !self.hide_kernel {
                self.filter_cache.matched.extend(0..self.rows.len());
            } else {
                let pat = &self.filter_cache.pat;
                let sc = &mut self.filter_cache.scratch;
                let scope_mine = self.scope_mine;
                let hide_kernel = self.hide_kernel;
                let me_s = self.me.as_str();
                for (i, r) in self.rows.iter().enumerate() {
                    if Self::shows_with(r, pat, sc, scope_mine, me_s, hide_kernel, cx) {
                        self.filter_cache.matched.push(i);
                    }
                }
            }
        }
        self.filter_cache.key = Some(FilterCacheKey {
            rows_gen: self.rows_gen,
            rows_len: self.rows.len(),
            scope_mine: self.scope_mine,
            hide_kernel: self.hide_kernel,
            privacy: cx.privacy,
            anon_ptr,
            me: me.to_string(),
        });
        #[cfg(test)]
        {
            self.filter_cache.filter_rebuilds += 1;
        }
    }

    /// Roll up filtered processes by Linux cgroup/unit label when present,
    /// falling back to program/app name on macOS, Windows, and ungrouped
    /// Linux processes. Aggregates CPU, memory, disk, net, watts, GPU %,
    /// VRAM, threads, time, and totals; sorts by `pv.key` (with `reverse`
    /// and `sticky`).
    #[cfg(test)]
    pub(super) fn groups_of<'r>(rows: &'r [procs::Row], pv: &PanelState, cx: &btop::Ctx) -> Vec<GroupRollup<'r>> {
        let owned_pat;
        let pat = if pv.filter_cache.pat_text == pv.filter {
            &pv.filter_cache.pat
        } else {
            owned_pat = Pattern::new(&pv.filter);
            &owned_pat
        };
        let mut sc = RegexScratch::default();
        let matched: Vec<usize> = (0..rows.len()).filter(|&i| Self::shows_with(&rows[i], pat, &mut sc, pv.scope_mine, &pv.me, pv.hide_kernel, cx)).collect();
        Self::groups_of_matched(rows, pv, &matched)
    }

    pub(super) fn groups_of_matched<'r>(rows: &'r [procs::Row], pv: &PanelState, matched: &[usize]) -> Vec<GroupRollup<'r>> {
        let mut by_key: HashMap<(bool, &str), usize, sys::FastBuildHasher> = HashMap::default();
        let mut groups: Vec<GroupRollup<'r>> = Vec::new();
        let mut e12_by_name: Vec<HashMap<&str, f64, sys::FastBuildHasher>> = Vec::new();
        let mut sleep_sets: Vec<Vec<&str>> = Vec::new();

        for &i in matched {
            let r = &rows[i];
            let (is_cgroup, key_str) = if !r.cgroup.is_empty() {
                (true, r.cgroup.as_str())
            } else if !r.bundle.is_empty() {
                (false, r.bundle.as_str())
            } else if !r.name.is_empty() {
                (false, r.name.as_str())
            } else {
                (false, "?")
            };
            let gi = if let Some(&idx) = by_key.get(&(is_cgroup, key_str)) {
                idx
            } else {
                let idx = groups.len();
                by_key.insert((is_cgroup, key_str), idx);
                groups.push(GroupRollup {
                    id: GroupId { is_cgroup, key: key_str.to_string() },
                    agg: procs::Row {
                        name: key_str.to_string(),
                        cgroup: if is_cgroup { key_str.to_string() } else { String::new() },
                        args: if is_cgroup { String::new() } else { r.args.clone() },
                        ..Default::default()
                    },
                    count: 0,
                    members: Vec::new(),
                });
                e12_by_name.push(HashMap::default());
                sleep_sets.push(Vec::new());
                idx
            };
            let g = &mut groups[gi];
            g.count += 1;
            g.members.push(r);
            let a = &mut g.agg;
            add_usage(a, r);
            if !r.user.is_empty() {
                if a.user.is_empty() {
                    a.user.push_str(&r.user);
                } else if a.user != r.user && a.user != "multi" {
                    a.user.clear();
                    a.user.push_str("multi");
                }
            }
            if let Some(e) = r.e12 {
                let slot = e12_by_name[gi].entry(r.name.as_str()).or_insert(0.0);
                if e > *slot {
                    *slot = e;
                }
            }
            if !r.sleep.is_empty() {
                for code in r.sleep.split(',') {
                    if !code.is_empty() && !sleep_sets[gi].contains(&code) {
                        sleep_sets[gi].push(code);
                    }
                }
            }
        }

        for (gi, g) in groups.iter_mut().enumerate() {
            if !e12_by_name[gi].is_empty() {
                g.agg.e12 = Some(e12_by_name[gi].values().sum());
            }
            if !sleep_sets[gi].is_empty() {
                g.agg.sleep = sleep_sets[gi].join(",");
            }
            g.members.sort_unstable_by(|a, b| {
                let (ra, rb) = (row_rank(a, pv.key), row_rank(b, pv.key));
                if ra != rb {
                    return rb.partial_cmp(&ra).unwrap_or(std::cmp::Ordering::Equal);
                }
                a.pid.cmp(&b.pid)
            });
        }

        if pv.sticky && !pv.view_groups.is_empty() {
            let pos: HashMap<&GroupId, usize, sys::FastBuildHasher> = pv.view_groups.iter().enumerate().map(|(i, id)| (id, i)).collect();
            groups.sort_by_key(|g| pos.get(&g.id).copied().unwrap_or(usize::MAX));
        } else {
            groups.sort_unstable_by(|a, b| {
                let (ra, rb) = (row_rank(&a.agg, pv.key), row_rank(&b.agg, pv.key));
                if ra != rb {
                    return rb.partial_cmp(&ra).unwrap_or(std::cmp::Ordering::Equal);
                }
                b.count.cmp(&a.count).then_with(|| a.id.key.cmp(&b.id.key)).then_with(|| b.id.is_cgroup.cmp(&a.id.is_cgroup))
            });
            if pv.reverse {
                groups.reverse();
            }
        }
        groups
    }

    /// The rows of `pv` (`rows`, borrowed apart so the view outlives other
    /// borrows of the state) after the filter, the scope (`me()` looked up
    /// before), and the tree or the order. Rows are copied only to add a
    /// collapsed subtree's totals.
    #[cfg(test)]
    pub(super) fn view_of<'r>(rows: &'r [procs::Row], pv: &PanelState, cx: &btop::Ctx) -> Vec<ViewRow<'r>> {
        let owned_pat;
        let pat = if pv.filter_cache.pat_text == pv.filter {
            &pv.filter_cache.pat
        } else {
            owned_pat = Pattern::new(&pv.filter);
            &owned_pat
        };
        let mut sc = RegexScratch::default();
        let matched: Vec<usize> = (0..rows.len()).filter(|&i| Self::shows_with(&rows[i], pat, &mut sc, pv.scope_mine, &pv.me, pv.hide_kernel, cx)).collect();
        Self::view_of_matched(rows, pv, &matched, pat.is_empty())
    }

    pub(super) fn view_of_matched<'r>(rows: &'r [procs::Row], pv: &PanelState, matched: &[usize], pat_empty: bool) -> Vec<ViewRow<'r>> {
        let mut order: Vec<usize> = matched.to_vec();
        if pv.sticky && !pv.view_pids.is_empty() {
            let pos: HashMap<i32, usize, sys::FastBuildHasher> = pv.view_pids.iter().enumerate().map(|(i, &p)| (p, i)).collect();
            order.sort_by_key(|&i| pos.get(&rows[i].pid).copied().unwrap_or(usize::MAX));
        } else if pv.reverse {
            order.reverse();
        }
        if pv.tree {
            // what a filter looks for is never inside a folded row
            let none = HashSet::new();
            return Tree::view(rows, &order, if pat_empty { &pv.collapsed } else { &none });
        }
        order.into_iter().map(|i| ViewRow { row: Cow::Borrowed(&rows[i]), prefix: String::new(), collapsed_n: 0, has_children: false }).collect()
    }
}

/// Deepest level drawn as a tree; what is below starts again at the left.
pub(super) const TREE_DEPTH: usize = 32;

/// The process tree being laid out.
pub(super) struct Tree<'r, 'a> {
    pub(super) rows: &'r [procs::Row],
    /// the children of each row, in order
    pub(super) kids: Vec<Vec<usize>>,
    pub(super) collapsed: &'a HashSet<i32>,
    pub(super) seen: Vec<bool>,
    pub(super) out: Vec<ViewRow<'r>>,
}

impl<'r> Tree<'r, '_> {
    /// The rows `order` as a tree, siblings in that order. A row whose
    /// parent is not among them hangs on the nearest ancestor that is, and
    /// each row comes exactly once, also when parents form a circle (pids
    /// used again while the list was read).
    pub(super) fn view(rows: &'r [procs::Row], order: &[usize], collapsed: &HashSet<i32>) -> Vec<ViewRow<'r>> {
        let by_pid: HashMap<i32, usize, sys::FastBuildHasher> = rows.iter().enumerate().map(|(i, r)| (r.pid, i)).collect();
        let mut shown = vec![false; rows.len()];
        for &i in order {
            shown[i] = true;
        }
        let parent = |i: usize| {
            let mut at = i;
            for _ in 0..rows.len() {
                at = *by_pid.get(&rows[at].ppid).filter(|&&p| p != at && p != i)?;
                if shown[at] {
                    return Some(at);
                }
            }
            None
        };
        let mut t = Tree { rows, kids: vec![Vec::new(); rows.len()], collapsed, seen: vec![false; rows.len()], out: Vec::with_capacity(order.len()) };
        let mut roots = Vec::new();
        for &i in order {
            match parent(i) {
                Some(p) => t.kids[p].push(i),
                None => roots.push(i),
            }
        }
        // then what no root reaches: below TREE_DEPTH, or in a circle
        for i in roots.into_iter().chain(order.iter().copied()) {
            if !t.seen[i] {
                t.walk(i, "", "", 0);
            }
        }
        t.out
    }

    /// Row `i` behind `prefix`, then its children behind `below`.
    pub(super) fn walk(&mut self, i: usize, prefix: &str, below: &str, depth: usize) {
        self.seen[i] = true;
        let kids: Vec<usize> = self.kids[i].iter().copied().filter(|&k| !self.seen[k]).collect();
        let mut row = Cow::Borrowed(&self.rows[i]);
        let mut collapsed_n = 0;
        if !kids.is_empty() && self.collapsed.contains(&row.pid) {
            let mut todo = kids.clone();
            while let Some(k) = todo.pop() {
                if !std::mem::replace(&mut self.seen[k], true) {
                    collapsed_n += 1;
                    add_usage(row.to_mut(), &self.rows[k]);
                    todo.extend(&self.kids[k]);
                }
            }
        }
        self.out.push(ViewRow { row, prefix: prefix.to_string(), collapsed_n, has_children: !kids.is_empty() });
        if collapsed_n > 0 || depth == TREE_DEPTH {
            return;
        }
        for (n, &k) in kids.iter().enumerate() {
            // reached through a circle meanwhile
            if self.seen[k] {
                continue;
            }
            let (branch, under) = if n + 1 == kids.len() { ("└─", "  ") } else { ("├─", "│ ") };
            self.walk(k, &format!("{below}{branch}"), &format!("{below}{under}"), depth + 1);
        }
    }
}

/// Add what `r` uses to `sum`: everything a group or a folded subtree shows
/// as one number.
pub(super) fn add_usage(sum: &mut procs::Row, r: &procs::Row) {
    let add = |to: &mut Option<f64>, v: Option<f64>| {
        if let Some(v) = v {
            *to = Some(to.unwrap_or(0.0) + v);
        }
    };
    add(&mut sum.cpu, r.cpu);
    add(&mut sum.mem, r.mem);
    add(&mut sum.rd, r.rd);
    add(&mut sum.wr, r.wr);
    add(&mut sum.rx, r.rx);
    add(&mut sum.tx, r.tx);
    add(&mut sum.watts, r.watts);
    add(&mut sum.time, r.time);
    add(&mut sum.rdtot, r.rdtot);
    add(&mut sum.wrtot, r.wrtot);
    add(&mut sum.rxtot, r.rxtot);
    add(&mut sum.txtot, r.txtot);
    add(&mut sum.gpu, r.gpu);
    if let Some(v) = r.gpu_mem {
        sum.gpu_mem = Some(sum.gpu_mem.unwrap_or(0).saturating_add(v));
    }
    sum.threads = sum.threads.saturating_add(r.threads);
}

/// A Linux kernel thread: kthreadd (pid 2) or a child of it. They have no
/// memory of their own, which tells them from a container's pid 2 and from
/// other systems' processes.
pub(super) fn is_kernel_thread(r: &procs::Row) -> bool {
    (r.pid == 2 || r.ppid == 2) && r.mem.unwrap_or(0.0) == 0.0 && r.args.is_empty()
}

/// Wake byte written by [`InspectWorker`] on completion (distinct from
/// `opener::WAKE = b'c'` so `app::run_loop` triggers a redraw on arrival).
const WAKE_INSPECT: u8 = b'i';

struct InspectReq {
    pid: i32,
    seq: u64,
}

struct InspectRes {
    pid: i32,
    seq: u64,
    at_ns: u64,
    data: procs::Inspect,
}

/// Lightweight single-thread background worker for [`PanelState::refresh_inspect`].
/// Tagged with `(pid, seq)` so stale results from a previously selected or
/// closed process are always discarded cleanly. [`Drop`] detaches the worker
/// by closing `tx` without calling `join()`, so quitting never hangs on a
/// process stuck in uninterruptible kernel `D` state (e.g. hung NFS/FUSE).
pub(super) struct InspectWorker {
    tx: Option<std::sync::mpsc::Sender<InspectReq>>,
    rx: std::sync::mpsc::Receiver<InspectRes>,
    #[cfg(test)]
    handle: Option<std::thread::JoinHandle<()>>,
    seq: u64,
    in_flight: Option<(i32, u64)>,
}

impl InspectWorker {
    pub(super) fn spawn(wake: Option<&sys::LocalStream>) -> Option<Self> {
        Self::spawn_with(wake, procs::inspect)
    }

    pub(super) fn spawn_with<F>(wake: Option<&sys::LocalStream>, f: F) -> Option<Self>
    where
        F: Fn(i32) -> procs::Inspect + Send + 'static,
    {
        let (req_tx, req_rx) = std::sync::mpsc::channel::<InspectReq>();
        let (res_tx, res_rx) = std::sync::mpsc::channel::<InspectRes>();
        let mut wake = wake.and_then(|w| w.try_clone().ok());
        let handle = std::thread::Builder::new()
            .name("inspect".into())
            .stack_size(512 << 10)
            .spawn(move || {
                while let Ok(mut req) = req_rx.recv() {
                    // Coalesce burst selections straight to the latest requested PID.
                    while let Ok(newer) = req_rx.try_recv() {
                        req = newer;
                    }
                    let data = f(req.pid);
                    let at_ns = sys::mono_ns();
                    if res_tx.send(InspectRes { pid: req.pid, seq: req.seq, at_ns, data }).is_err() {
                        break;
                    }
                    if let Some(ref mut w) = wake {
                        let _ = std::io::Write::write(w, &[WAKE_INSPECT]);
                    }
                }
            })
            .ok()?;
        #[cfg(not(test))]
        let _ = handle;
        Some(InspectWorker {
            tx: Some(req_tx),
            rx: res_rx,
            #[cfg(test)]
            handle: Some(handle),
            seq: 0,
            in_flight: None,
        })
    }

    pub(super) fn cancel(&mut self) {
        self.seq = self.seq.wrapping_add(1);
        self.in_flight = None;
        while self.rx.try_recv().is_ok() {}
    }

    /// Drain completed results, returning only one matching `(pid, self.seq)`.
    pub(super) fn poll(&mut self, pid: i32) -> Option<(u64, procs::Inspect)> {
        let mut matched = None;
        while let Ok(res) = self.rx.try_recv() {
            if res.pid == pid && res.seq == self.seq {
                self.in_flight = None;
                matched = Some((res.at_ns, res.data));
            }
        }
        matched
    }

    /// Queue `pid` unless an identical `(pid, seq)` request is already in flight.
    pub(super) fn request(&mut self, pid: i32) -> bool {
        if self.in_flight == Some((pid, self.seq)) {
            return true;
        }
        self.seq = self.seq.wrapping_add(1);
        let seq = self.seq;
        if let Some(ref tx) = self.tx
            && tx.send(InspectReq { pid, seq }).is_ok()
        {
            self.in_flight = Some((pid, seq));
            return true;
        }
        self.in_flight = None;
        false
    }
    #[cfg(test)]
    fn join(mut self) {
        self.tx.take();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for InspectWorker {
    fn drop(&mut self) {
        self.tx.take();
    }
}

#[cfg(test)]
mod worker_tests {
    use super::*;
    use std::io::Read as _;
    use std::sync::{Arc, Barrier};

    #[test]
    fn inspect_worker_rejects_stale_pid_wakes_and_drops_cleanly() {
        let (mut wake_r, wake_w) = sys::LocalStream::pair().unwrap();
        let started = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let started_bg = Arc::clone(&started);
        let release_bg = Arc::clone(&release);
        let mut w = InspectWorker::spawn_with(Some(&wake_w), move |pid| {
            if pid == 100 {
                // Signal that PID 100 is actively executing, then hold until
                // the caller switches selection to PID 200.
                started_bg.wait();
                release_bg.wait();
            }
            procs::Inspect { fds: Some(pid as usize), ..Default::default() }
        })
        .unwrap();

        assert!(w.request(100));
        // Duplicate request for the same PID while in flight does not bump seq.
        let seq1 = w.seq;
        assert!(w.request(100));
        assert_eq!(w.seq, seq1);

        // Wait until the worker is mid-inspect of PID 100, then switch to PID 200.
        started.wait();
        assert!(w.request(200));
        assert_ne!(w.seq, seq1);
        // Release PID 100 so both 100 (stale) and 200 (current) complete.
        release.wait();

        // Wait for wake bytes until PID 200 arrives; PID 100 must be rejected.
        let deadline = sys::mono_ns() + 5_000_000_000;
        let mut got = None;
        let mut buf = [0u8; 8];
        while sys::mono_ns() < deadline {
            let n = wake_r.read(&mut buf).unwrap();
            assert!(buf[..n].contains(&WAKE_INSPECT));
            if let Some((_, d)) = w.poll(200) {
                got = Some(d);
                break;
            }
        }
        let d = got.expect("PID 200 result");
        assert_eq!(d.fds, Some(200));

        // Cancel invalidates any further results and join() exits the worker cleanly.
        w.cancel();
        assert!(w.poll(200).is_none());
        w.join();
    }

    #[test]
    fn inspect_worker_drop_detaches_without_blocking_on_stuck_inspect() {
        let started = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let started_bg = Arc::clone(&started);
        let release_bg = Arc::clone(&release);
        let mut w = InspectWorker::spawn_with(None, move |_pid| {
            started_bg.wait();
            release_bg.wait();
            procs::Inspect::default()
        })
        .unwrap();
        let handle = w.handle.take().unwrap();
        assert!(w.request(42));
        started.wait();

        // Dropping while inspect is stuck (simulating kernel D-state) must not block.
        let t0 = std::time::Instant::now();
        drop(w);
        assert!(t0.elapsed() < std::time::Duration::from_millis(200), "Drop blocked: {:?}", t0.elapsed());

        release.wait();
        handle.join().unwrap();
    }

    #[test]
    fn refresh_inspect_async_populates_and_clears_on_close() {
        let (mut wake_r, wake_w) = sys::LocalStream::pair().unwrap();
        let mut pv = PanelState::new();
        pv.selected_pid = Some(std::process::id() as i32);
        pv.detail = true;
        // First call dispatches async without blocking.
        pv.refresh_inspect(true, Some(&wake_w));
        let mut b = [0u8; 4];
        let n = wake_r.read(&mut b).unwrap();
        assert!(b[..n].contains(&WAKE_INSPECT));
        // Second call drains the completed result into `pv.insp`.
        pv.refresh_inspect(true, Some(&wake_w));
        assert_eq!(pv.insp.as_ref().map(|(p, _, _)| *p), Some(std::process::id() as i32));
        // Closing detail clears `insp` and cancels worker cleanly.
        pv.detail = false;
        pv.refresh_inspect(true, Some(&wake_w));
        assert!(pv.insp.is_none());
    }
}
