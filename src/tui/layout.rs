//! The sticky classic-view layout.

/// What a cached layout depends on; any change re-plans from scratch.
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub(super) struct LayoutKey {
    pub(super) w: usize,
    pub(super) h: usize,
    pub(super) host: usize,
    pub(super) np: usize,
    pub(super) ng: usize,
    pub(super) style: u8,
}

/// Sticky panel layout (classic view): graph height `gh` and the column of
/// each panel are chosen once per key (size, host, panel set, style). A panel
/// whose height changes by a line never moves to the other column: when the
/// cached layout no longer fits, `gh` shrinks first, and only if even gh = 0
/// does not fit are panels reassigned.
#[derive(Default)]
pub(super) struct Layout {
    pub(super) valid: bool,
    pub(super) key: LayoutKey,
    pub(super) gh: usize,
    pub(super) side: [u8; 16],
}

impl Layout {
    /// `measure(gh, heights)` fills panel heights for a graph height and
    /// returns the panel count. Returns the panel count; heights are left for
    /// the chosen `gh`.
    pub(super) fn plan(
        &mut self,
        key: LayoutKey,
        rows: usize,
        ncol: usize,
        measure: &mut dyn FnMut(usize, &mut [usize]) -> usize,
        heights: &mut [usize],
    ) -> usize {
        if self.valid && self.key == key {
            let mut gh = self.gh;
            loop {
                let np = measure(gh, heights);
                if np != key.np {
                    break;
                }
                if self.body(&heights[..np], ncol) + 2 <= rows {
                    self.gh = gh;
                    return np;
                }
                if gh == 0 {
                    break;
                }
                gh -= 1;
            }
        }
        let mut gh = (rows / 3).clamp(8, 30);
        let np = loop {
            let np = measure(gh, heights);
            let b = if ncol == 1 { heights[..np].iter().sum() } else { two_col_height(&heights[..np]) };
            if b + 2 <= rows || gh == 0 {
                break np;
            }
            gh -= 1;
        };
        let (mut hl, mut hr) = (0, 0);
        for (i, &x) in heights[..np].iter().enumerate() {
            if ncol == 1 || hl <= hr {
                self.side[i] = 0;
                hl += x;
            } else {
                self.side[i] = 1;
                hr += x;
            }
        }
        self.gh = gh;
        self.key = key;
        self.valid = true;
        np
    }

    fn body(&self, h: &[usize], ncol: usize) -> usize {
        let mut t = [0, 0];
        for (i, &x) in h.iter().enumerate() {
            t[if ncol == 1 { 0 } else { self.side[i] as usize }] += x;
        }
        t[0].max(t[1])
    }
}

fn two_col_height(h: &[usize]) -> usize {
    let (mut hl, mut hr) = (0, 0);
    for &x in h {
        if hl <= hr {
            hl += x;
        } else {
            hr += x;
        }
    }
    hl.max(hr)
}
