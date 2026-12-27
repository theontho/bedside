//! Host `Info` metadata index, GPU descriptors, and cached physical-NIC
//! resolution for the TUI.

use super::*;

static MODEL_REV: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

#[inline]
pub(super) fn next_rev() -> u64 {
    MODEL_REV.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// Compare `stored` lexicographically against the concatenation `prefix + key`
/// without allocating.
#[inline]
fn cmp_key2(stored: &str, prefix: &str, key: &str) -> std::cmp::Ordering {
    let sb = stored.as_bytes();
    let pb = prefix.as_bytes();
    let p_len = sb.len().min(pb.len());
    match sb[..p_len].cmp(&pb[..p_len]) {
        std::cmp::Ordering::Equal => {
            if sb.len() < pb.len() {
                std::cmp::Ordering::Less
            } else {
                sb[pb.len()..].cmp(key.as_bytes())
            }
        }
        ord => ord,
    }
}

/// Info text (key=value lines) from the daemon or the local collector.
/// Pre-indexes `(line_start, eq_pos, line_end)` offsets and a stably sorted
/// `by_key` table on `set()` so `get` / `get2` run in `O(log K)` time while
/// keeping first-match semantics on duplicate keys and original line order in
/// `iter()` / `gpus_of()`.
#[derive(Default, Clone)]
pub(crate) struct Info {
    text: String,
    kv: Vec<(u16, u16, u16)>,
    /// Positions in `kv`, stably sorted by key (`text[s..eq]`).
    by_key: Vec<u32>,
    /// Positions in `kv` for up to `MAX_GPUS` valid `gpu.<prefix>=<name>` lines, in line order.
    gpus: Vec<u32>,
    linux: bool,
    rev: u64,
}

impl Info {
    #[inline]
    pub(super) fn rev(&self) -> u64 {
        self.rev
    }
    pub(crate) fn as_str(&self) -> &str {
        &self.text
    }
    pub(crate) fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.kv.iter().map(|&(s, eq, le)| (&self.text[s as usize..eq as usize], &self.text[eq as usize + 1..le as usize]))
    }
    pub(crate) fn serves_top_procs(&self) -> bool {
        self.get("caps").is_some_and(|c| c.split(',').any(|k| k.trim() == crate::proto::info::CAP_TOP_PROCS))
    }
    pub(super) fn set(&mut self, text: &[u8]) {
        self.text.clear();
        self.text.push_str(&String::from_utf8_lossy(&text[..text.len().min(16384)]));
        self.kv.clear();
        self.by_key.clear();
        self.gpus.clear();
        self.linux = false;
        let b = self.text.as_bytes();
        let mut pos = 0usize;
        while pos < b.len() {
            let end = b[pos..].iter().position(|&c| c == b'\n').map_or(b.len(), |i| pos + i);
            let line_end = if end > pos && b[end - 1] == b'\r' { end - 1 } else { end };
            if let Some(rel) = b[pos..line_end].iter().position(|&c| c == b'=') {
                let eq = pos + rel;
                if let (Ok(s), Ok(e), Ok(le)) = (u16::try_from(pos), u16::try_from(eq), u16::try_from(line_end)) {
                    let idx = self.kv.len() as u32;
                    self.kv.push((s, e, le));
                    let k = &b[pos..eq];
                    if k == b"os" && &b[eq + 1..line_end] == b"linux" {
                        self.linux = true;
                    }
                    if self.gpus.len() < MAX_GPUS && k.starts_with(b"gpu.") && k.len() > 4 {
                        self.gpus.push(idx);
                    }
                }
            }
            pos = if end < b.len() { end + 1 } else { b.len() };
        }
        self.by_key.extend(0..self.kv.len() as u32);
        // stable: duplicate keys keep their earliest occurrence first
        let text_ref = self.text.as_str();
        let kv_ref = &self.kv;
        self.by_key.sort_by(|&a, &b| {
            let (sa, eqa, _) = kv_ref[a as usize];
            let (sb, eqb, _) = kv_ref[b as usize];
            text_ref[sa as usize..eqa as usize].cmp(&text_ref[sb as usize..eqb as usize])
        });
        self.rev = next_rev();
    }
    /// Value of `{prefix}{key}`, in `O(log K)` time.
    #[inline]
    pub(super) fn get2(&self, prefix: &str, key: &str) -> Option<&str> {
        let at = self.by_key.partition_point(|&i| {
            let (s, eq, _) = self.kv[i as usize];
            cmp_key2(&self.text[s as usize..eq as usize], prefix, key).is_lt()
        });
        let &(s, eq, le) = self.kv.get(*self.by_key.get(at)? as usize)?;
        cmp_key2(&self.text[s as usize..eq as usize], prefix, key).is_eq().then_some(&self.text[eq as usize + 1..le as usize])
    }
    #[inline]
    pub(super) fn get(&self, key: &str) -> Option<&str> {
        let at = self.by_key.partition_point(|&i| {
            let (s, eq, _) = self.kv[i as usize];
            &self.text[s as usize..eq as usize] < key
        });
        let &(s, eq, le) = self.kv.get(*self.by_key.get(at)? as usize)?;
        (&self.text[s as usize..eq as usize] == key).then_some(&self.text[eq as usize + 1..le as usize])
    }
    pub(super) fn num(&self, key: &str) -> Option<f64> {
        // remote text: non-finite values are treated as absent
        self.get(key)?.trim().parse().ok().filter(|v: &f64| v.is_finite())
    }
    #[inline]
    pub(super) fn is_linux(&self) -> bool {
        self.linux
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum GpuKind {
    Nvidia,
    Amd,
    Apple,
    /// Any other GPU (e.g. Raspberry Pi V3D, `gpu.v0`): utilization only,
    /// plus whatever generic `.mem`/`.memt`/`.t`/`.pw` series it has.
    Other,
}

impl GpuKind {
    /// The memory a GPU of this kind reports: (label, used series, total
    /// series), suffixes of its prefix (AMD's shared GTT comes on top).
    pub(super) fn mem_keys(self) -> (&'static str, &'static str, &'static str) {
        match self {
            GpuKind::Amd => ("VRAM", "vram", "vramt"),
            GpuKind::Apple => ("GMEM", "mem", "memt"),
            GpuKind::Nvidia => ("VRAM", "mem", "memt"),
            GpuKind::Other => ("MEM", "mem", "memt"),
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Gpu<'a> {
    pub(super) prefix: &'a str,
    pub(super) kind: GpuKind,
    pub(super) name: &'a str,
}

/// A GPU name without its vendor words, for tight places: "NVIDIA GeForce
/// RTX 3090" → "RTX 3090", "Apple M1 Pro GPU" → "M1 Pro GPU", "AMD Radeon
/// RX 7900 XTX" → "RX 7900 XTX". A word stays when what follows it would
/// not name the GPU ("Radeon (integrated)", "Radeon").
pub(crate) fn short_gpu_name(name: &str) -> &str {
    const VENDOR: [&str; 9] = ["NVIDIA ", "GeForce ", "AMD ", "Radeon ", "Apple ", "Intel(R) ", "Intel ", "Qualcomm(R) ", "Qualcomm "];
    let mut s = name.trim();
    while let Some(rest) = VENDOR.iter().find_map(|v| s.strip_prefix(v)).map(str::trim_start) {
        if rest.is_empty() || rest.starts_with('(') {
            break;
        }
        s = rest;
    }
    s
}

/// GPUs from the info `gpu.PREFIX=name` lines (at most MAX_GPUS), in line order.
pub(crate) fn gpus_of(info: &Info) -> impl Iterator<Item = Gpu<'_>> {
    info.gpus.iter().map(|&idx| {
        let (s, eq, le) = info.kv[idx as usize];
        let k = &info.text[s as usize + 4..eq as usize];
        let name = &info.text[eq as usize + 1..le as usize];
        let kind = match k.as_bytes()[0] {
            b'g' => GpuKind::Nvidia,
            b'a' => GpuKind::Amd,
            b'm' => GpuKind::Apple,
            _ => GpuKind::Other,
        };
        Gpu { prefix: k, kind, name }
    })
}

/// Cached physical NIC (`ether` / `wifi`) series indices in `Dir.names`,
/// automatically invalidated whenever `Info` or `Dir` changes.
#[derive(Default)]
pub(crate) struct PhysNetCache {
    info_rev: u64,
    dir_rev: u64,
    valid: bool,
    /// `(dir_idx, is_rx)` in ascending `Dir.names` order.
    pub(super) entries: Vec<(usize, bool)>,
}

impl PhysNetCache {
    pub(super) fn refresh(&mut self, info: &Info, dir: &Dir) {
        if self.valid && self.info_rev == info.rev && self.dir_rev == dir.rev() {
            return;
        }
        self.entries.clear();
        for (idx, name) in dir.names.iter().enumerate() {
            let Some(rest) = name.strip_prefix("n.") else { continue };
            let (ifname, is_rx) = match (rest.strip_suffix(".rx"), rest.strip_suffix(".tx")) {
                (Some(i), _) => (i, true),
                (_, Some(i)) => (i, false),
                _ => continue,
            };
            if matches!(info.get2("if.", ifname).unwrap_or(""), "ether" | "wifi") {
                self.entries.push((idx, is_rx));
            }
        }
        self.info_rev = info.rev;
        self.dir_rev = dir.rev();
        self.valid = true;
    }
}

/// Download and upload in B/s summed over pre-resolved physical interface
/// history series at bucket `i`, or None when none of them has a value.
pub(super) fn phys_net_at(series: &[(&proto::RSeries, bool)], i: usize) -> Option<(f64, f64)> {
    let (mut rx, mut tx, mut any) = (0.0, 0.0, false);
    for &(sr, is_rx) in series {
        let Some(v) = sr.avg(i) else { continue };
        any = true;
        if is_rx {
            rx += v * 1024.0;
        } else {
            tx += v * 1024.0;
        }
    }
    any.then_some((rx, tx))
}

/// Download and upload in B/s summed over the physical interfaces (ether,
/// wifi) among `names`, or None when none of them has a value.
pub(crate) fn phys_net(info: &Info, names: &[String], look: Look) -> Option<(f64, f64)> {
    let (mut rx, mut tx, mut any) = (0.0, 0.0, false);
    for name in names {
        let Some(rest) = name.strip_prefix("n.") else { continue };
        let (ifname, is_rx) = match (rest.strip_suffix(".rx"), rest.strip_suffix(".tx")) {
            (Some(i), _) => (i, true),
            (_, Some(i)) => (i, false),
            _ => continue,
        };
        if !matches!(info.get2("if.", ifname).unwrap_or(""), "ether" | "wifi") {
            continue;
        }
        let Some(v) = look(name) else { continue };
        any = true;
        if is_rx {
            rx += v * 1024.0;
        } else {
            tx += v * 1024.0;
        }
    }
    any.then_some((rx, tx))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn info_get_and_get2_binary_search_parity() {
        let mut text = String::from("host=first-host\r\nos=linux\n");
        text.push_str("host=second-host\n");
        text.push_str("if=bare\nif.=empty-suffix\nif.eth0=ether\nif.eth0=virtual\n");
        text.push_str("gpu.=bad\ngpu.g1=Second GPU\ngpu.a0=First AMD\n");
        // Unsorted high-cardinality keys to exercise O(log K) binary search thoroughly
        for i in (1..=600).rev() {
            let kind = if i % 3 == 0 {
                "ether"
            } else if i % 3 == 1 {
                "wifi"
            } else {
                "virtual"
            };
            text.push_str(&format!("if.nic{i:04}={kind}\n"));
        }
        let mut info = Info::default();
        info.set(text.as_bytes());

        // Exact and prefix+suffix matches, including duplicate keys (first-wins parity)
        assert_eq!(info.get("host"), Some("first-host"));
        assert_eq!(info.get2("ho", "st"), Some("first-host"));
        assert_eq!(info.get2("", "host"), Some("first-host"));
        assert_eq!(info.get2("host", ""), Some("first-host"));
        assert_eq!(info.get("if"), Some("bare"));
        assert_eq!(info.get2("if.", ""), Some("empty-suffix"));
        assert_eq!(info.get2("if.", "eth0"), Some("ether"));
        assert_eq!(info.get("if.eth0"), Some("ether"));
        assert_eq!(info.get("missing"), None);
        assert_eq!(info.get2("if.", "missing"), None);
        assert_eq!(info.get2("zzzz.", "k"), None);
        assert_eq!(info.get2("aa.", "k"), None);

        // Parity against bedside_proto::info::Info across all keys
        let proto_info = crate::proto::info::Info::parse(text.as_bytes());
        for i in 1..=600 {
            let suffix = format!("nic{i:04}");
            let full = format!("if.{suffix}");
            assert_eq!(info.get(&full), proto_info.get(&full));
            assert_eq!(info.get2("if.", &suffix), proto_info.get(&full));
        }

        // gpus_of preserves original line order and skips malformed `gpu.=`
        let gpus: Vec<_> = gpus_of(&info).map(|g| (g.prefix, g.kind == GpuKind::Nvidia, g.name)).collect();
        assert_eq!(gpus, [("g1", true, "Second GPU"), ("a0", false, "First AMD")]);
    }

    #[test]
    fn phys_net_cache_updates_on_dir_and_info_changes() {
        let cfg = crate::config::Config::default();
        let mut st = State::new(&cfg);
        st.info.set(b"host=box\nif.eth0=ether\nif.wlan0=wifi\nif.veth0=virtual\nif.ts0=tailscale\n");
        st.dir.set_all(
            [("cpu", 10), ("n.eth0.rx", 1), ("n.eth0.tx", 1), ("n.wlan0.rx", 1), ("n.wlan0.tx", 1), ("n.veth0.rx", 1), ("n.veth0.tx", 1), ("n.ts0.rx", 1)]
                .into_iter(),
        );
        st.dir.set("n.eth0.rx", 1, 10);
        st.dir.set("n.eth0.tx", 1, 2);
        st.dir.set("n.wlan0.rx", 1, 5);
        st.dir.set("n.wlan0.tx", 1, 3);
        st.dir.set("n.veth0.rx", 1, 999);
        st.dir.set("n.ts0.rx", 1, 888);

        // 1. Initial: eth0 (ether) + wlan0 (wifi) summed, veth0/ts0 excluded
        let d1 = st.derive(&|n| st.dir.get(n));
        assert_eq!((d1.rx, d1.tx), (Some(15.0 * 1024.0), Some(5.0 * 1024.0)));
        assert_eq!((d1.rx, d1.tx), phys_net(&st.info, &st.dir.names, &|n| st.dir.get(n)).map_or((None, None), |(r, t)| (Some(r), Some(t))));

        // 2. Reclassify via Info::set: eth0 becomes virtual, veth0 becomes ether
        st.info.set(b"host=box\nif.eth0=virtual\nif.wlan0=wifi\nif.veth0=ether\nif.ts0=tailscale\n");
        let d2 = st.derive(&|n| st.dir.get(n));
        assert_eq!((d2.rx, d2.tx), (Some(1004.0 * 1024.0), Some(3.0 * 1024.0)));

        // 3. Replace Dir via set_all: only eth1 (ether) present
        st.info.set(b"host=box\nif.eth1=ether\n");
        st.dir.set_all([("n.eth1.rx", 1), ("n.eth1.tx", 1)].into_iter());
        st.dir.set("n.eth1.rx", 1, 7);
        st.dir.set("n.eth1.tx", 1, 11);
        let d3 = st.derive(&|n| st.dir.get(n));
        assert_eq!((d3.rx, d3.tx), (Some(7.0 * 1024.0), Some(11.0 * 1024.0)));

        // 4. Direct Info replacement (as in host cache restore) invalidates cache
        let mut empty_info = Info::default();
        empty_info.set(b"host=box\nif.eth1=virtual\n");
        st.info = empty_info;
        let d4 = st.derive(&|n| st.dir.get(n));
        assert_eq!((d4.rx, d4.tx), (None, None));

        // 5. phys_net_series + phys_net_at matches phys_net on multi-bucket RFrame with gaps
        st.info.set(b"host=box\nif.eth1=ether\nif.wlan1=wifi\nif.veth1=virtual\n");
        st.dir.set_all([("n.eth1.rx", 1), ("n.eth1.tx", 1), ("n.wlan1.rx", 1), ("n.veth1.rx", 1)].into_iter());
        let mk = |name: &str, vals: &[Option<i32>]| {
            let buckets = vals
                .iter()
                .map(|&v| match v {
                    Some(x) => proto::Bucket { n: 1, min: x, avg: x, max: x },
                    None => proto::Bucket { n: 0, min: proto::NONE, avg: proto::NONE, max: proto::NONE },
                })
                .collect();
            proto::RSeries::new(name, 1, buckets)
        };
        let rf = proto::RFrame::new(
            1000,
            60,
            3,
            "1m",
            vec![
                mk("n.eth1.rx", &[Some(10), None, None]),
                mk("n.eth1.tx", &[Some(4), Some(8), None]),
                mk("n.wlan1.rx", &[Some(2), Some(3), None]),
                mk("n.veth1.rx", &[Some(500), Some(500), Some(500)]),
            ],
        );
        let idx = rf.index();
        let net_s = st.phys_net_series(&idx);
        for i in 0..3 {
            assert_eq!(phys_net_at(&net_s, i), phys_net(&st.info, &st.dir.names, &rf.at(i)));
        }
        assert_eq!(phys_net_at(&net_s, 0), Some((12.0 * 1024.0, 4.0 * 1024.0)));
        assert_eq!(phys_net_at(&net_s, 1), Some((3.0 * 1024.0, 8.0 * 1024.0)));
        assert_eq!(phys_net_at(&net_s, 2), None);
    }
}
