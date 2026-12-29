//! Metric aggregation, formatting, and statistical helpers.

use std::fmt::Write as _;

/// Basic descriptive statistics for a finite sample slice.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SummaryStats {
    pub count: usize,
    pub min: f64,
    pub max: f64,
    pub mean: f64,
    pub sum: f64,
}

impl SummaryStats {
    /// Compute summary statistics over finite values in `samples`.
    #[must_use]
    pub fn from_slice(samples: &[f64]) -> Option<Self> {
        let mut count = 0usize;
        let mut min = f64::INFINITY;
        let mut max = f64::NEG_INFINITY;
        let mut sum = 0.0f64;
        for &v in samples {
            if !v.is_finite() {
                continue;
            }
            count += 1;
            if v < min {
                min = v;
            }
            if v > max {
                max = v;
            }
            sum += v;
        }
        if count == 0 {
            return None;
        }
        Some(Self {
            count,
            min,
            max,
            mean: sum / (count as f64),
            sum,
        })
    }

    /// Return the spread (`max - min`) of the sample set.
    #[must_use]
    pub fn span(&self) -> f64 {
        self.max - self.min
    }
}

/// Fixed-capacity ring buffer for recent metric readings.
#[derive(Debug, Clone)]
pub struct RingWindow {
    buf: Vec<f64>,
    head: usize,
    len: usize,
}

impl RingWindow {
    /// Create a ring buffer holding up to `cap` samples (minimum 1).
    #[must_use]
    pub fn new(cap: usize) -> Self {
        let cap = cap.max(1);
        Self {
            buf: vec![0.0; cap],
            head: 0,
            len: 0,
        }
    }

    /// Push a sample, overwriting the oldest reading when full.
    pub fn push(&mut self, value: f64) {
        if !value.is_finite() {
            return;
        }
        self.buf[self.head] = value;
        self.head = (self.head + 1) % self.buf.len();
        if self.len < self.buf.len() {
            self.len += 1;
        }
    }

    /// Clear all buffered readings.
    pub fn clear(&mut self) {
        self.head = 0;
        self.len = 0;
    }

    /// Number of valid readings currently stored.
    #[must_use]
    pub fn len(&self) -> usize {
        self.len
    }

    /// True if no readings have been stored yet.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Return stored readings in chronological order.
    #[must_use]
    pub fn as_chronological(&self) -> Vec<f64> {
        let mut out = Vec::with_capacity(self.len);
        let cap = self.buf.len();
        let start = if self.len < cap { 0 } else { self.head };
        for i in 0..self.len {
            out.push(self.buf[(start + i) % cap]);
        }
        out
    }

    /// Return summary statistics for the window.
    #[must_use]
    pub fn stats(&self) -> Option<SummaryStats> {
        let vals = self.as_chronological();
        SummaryStats::from_slice(&vals)
    }
}

/// Compute the arithmetic mean of finite optional samples.
#[must_use]
pub fn mean_present(values: &[Option<f64>]) -> Option<f64> {
    let mut sum = 0.0;
    let mut n = 0usize;
    for v in values.iter().flatten().copied() {
        if v.is_finite() {
            sum += v;
            n += 1;
        }
    }
    if n == 0 {
        None
    } else {
        Some(sum / (n as f64))
    }
}

/// Compute population variance for finite values in `samples`.
#[must_use]
pub fn variance_f64(samples: &[f64]) -> Option<f64> {
    let st = SummaryStats::from_slice(samples)?;
    let mut acc = 0.0;
    for &v in samples {
        if v.is_finite() {
            let d = v - st.mean;
            acc += d * d;
        }
    }
    Some(acc / (st.count as f64))
}

/// Compute population standard deviation for finite values in `samples`.
#[must_use]
pub fn stddev_f64(samples: &[f64]) -> Option<f64> {
    variance_f64(samples).map(f64::sqrt)
}

/// Format a byte count using binary IEC suffixes (B, KiB, MiB, GiB, TiB).
#[must_use]
pub fn format_bytes_iec(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    const TIB: f64 = GIB * 1024.0;
    let b = bytes as f64;
    if b >= TIB {
        format!("{:.2} TiB", b / TIB)
    } else if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

/// Format a duration in seconds into a compact human string (`45s`, `3m12s`, `2h05m`).
#[must_use]
pub fn format_duration_compact(secs: u64) -> String {
    if secs < 60 {
        return format!("{secs}s");
    }
    if secs < 3600 {
        let m = secs / 60;
        let s = secs % 60;
        return format!("{m}m{s:02}s");
    }
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    format!("{h}h{m:02}m")
}

/// Format a percentage clamped to `0.0..=100.0` with one decimal place.
#[must_use]
pub fn format_pct(value: f64) -> String {
    if !value.is_finite() {
        return "--".to_owned();
    }
    let clamped = value.clamp(0.0, 100.0);
    format!("{clamped:.1}%")
}

/// Format power in watts, optionally prefixed with `≈` for estimated readings.
#[must_use]
pub fn format_watts(watts: f64, estimated: bool) -> String {
    if !watts.is_finite() || watts < 0.0 {
        return "--".to_owned();
    }
    let mut out = String::with_capacity(12);
    if estimated {
        out.push('≈');
    }
    let _ = write!(out, "{watts:.1}W");
    out
}

/// Format a Celsius temperature with optional unit suffix.
#[must_use]
pub fn format_temp_c(temp_c: f64) -> String {
    if !temp_c.is_finite() {
        return "--".to_owned();
    }
    format!("{temp_c:.1}C")
}

/// Downsample `values` into `buckets` bucket-means preserving overall shape.
#[must_use]
pub fn downsample_mean(values: &[f64], buckets: usize) -> Vec<f64> {
    if buckets == 0 || values.is_empty() {
        return Vec::new();
    }
    if values.len() <= buckets {
        return values.iter().copied().filter(|v| v.is_finite()).collect();
    }
    let mut out = Vec::with_capacity(buckets);
    let n = values.len();
    for b in 0..buckets {
        let lo = (b * n) / buckets;
        let hi = ((b + 1) * n) / buckets;
        if let Some(st) = SummaryStats::from_slice(&values[lo..hi]) {
            out.push(st.mean);
        }
    }
    out
}

/// Downsample `values` into `buckets` bucket-maxima to preserve spikes.
#[must_use]
pub fn downsample_max(values: &[f64], buckets: usize) -> Vec<f64> {
    if buckets == 0 || values.is_empty() {
        return Vec::new();
    }
    if values.len() <= buckets {
        return values.iter().copied().filter(|v| v.is_finite()).collect();
    }
    let mut out = Vec::with_capacity(buckets);
    let n = values.len();
    for b in 0..buckets {
        let lo = (b * n) / buckets;
        let hi = ((b + 1) * n) / buckets;
        if let Some(st) = SummaryStats::from_slice(&values[lo..hi]) {
            out.push(st.max);
        }
    }
    out
}

/// Simple counter delta tracker that resets cleanly on counter regression.
#[derive(Debug, Clone, Default)]
pub struct CounterDelta {
    last: Option<(u64, u64)>,
}

impl CounterDelta {
    /// Create a fresh tracker with no baseline.
    #[must_use]
    pub fn new() -> Self {
        Self { last: None }
    }

    /// Clear the stored baseline (e.g. after disconnect or source switch).
    pub fn reset(&mut self) {
        self.last = None;
    }

    /// Advance with `(ts_ms, counter)` and compute the per-second rate.
    pub fn update(&mut self, ts_ms: u64, counter: u64) -> Option<f64> {
        let prev = self.last.replace((ts_ms, counter))?;
        if ts_ms <= prev.0 || counter < prev.1 {
            return None;
        }
        let dt = (ts_ms - prev.0) as f64 / 1000.0;
        Some((counter - prev.1) as f64 / dt)
    }
}

/// Linearly interpolate between `a` and `b` at fraction `t` clamped to `0.0..=1.0`.
#[must_use]
pub fn lerp_clamped(a: f64, b: f64, t: f64) -> f64 {
    let t = t.clamp(0.0, 1.0);
    a + (b - a) * t
}

/// Convert a ratio in `0.0..=1.0` to a sparkline index in `0..levels`.
#[must_use]
pub fn spark_level(ratio: f64, levels: usize) -> usize {
    if levels == 0 || !ratio.is_finite() {
        return 0;
    }
    let r = ratio.clamp(0.0, 1.0);
    let idx = (r * ((levels - 1) as f64)).round() as usize;
    idx.min(levels - 1)
}

/// Bounded gauge tracker for CPU utilization (%).
#[derive(Debug, Clone)]
pub struct CpuLoadTracker {
    window: RingWindow,
    peak: Option<f64>,
    last: Option<f64>,
}

impl CpuLoadTracker {
    /// Create a new CPU utilization tracker keeping `cap` recent samples.
    #[must_use]
    pub fn new(cap: usize) -> Self {
        Self {
            window: RingWindow::new(cap),
            peak: None,
            last: None,
        }
    }

    /// Record a CPU utilization reading, clamping out-of-range values to `0.0..=100.0`.
    pub fn record(&mut self, raw: f64) -> Option<f64> {
        if !raw.is_finite() {
            return None;
        }
        let val = raw.clamp(0.0, 100.0);
        self.window.push(val);
        self.last = Some(val);
        self.peak = Some(match self.peak {
            Some(p) if p >= val => p,
            _ => val,
        });
        Some(val)
    }

    /// Return the latest valid reading.
    #[must_use]
    pub fn latest(&self) -> Option<f64> {
        self.last
    }

    /// Return the all-time peak since creation or last reset.
    #[must_use]
    pub fn peak(&self) -> Option<f64> {
        self.peak
    }

    /// Return rolling window summary stats.
    #[must_use]
    pub fn stats(&self) -> Option<SummaryStats> {
        self.window.stats()
    }

    /// Reset all tracked state.
    pub fn reset(&mut self) {
        self.window.clear();
        self.peak = None;
        self.last = None;
    }

    /// Format the latest reading with its unit `%`.
    #[must_use]
    pub fn format_latest(&self) -> String {
        match self.last {
            Some(v) => format!("{v:.1} %"),
            None => "--".to_owned(),
        }
    }
}

/// Bounded gauge tracker for Memory pressure (%).
#[derive(Debug, Clone)]
pub struct MemPressureTracker {
    window: RingWindow,
    peak: Option<f64>,
    last: Option<f64>,
}

impl MemPressureTracker {
    /// Create a new Memory pressure tracker keeping `cap` recent samples.
    #[must_use]
    pub fn new(cap: usize) -> Self {
        Self {
            window: RingWindow::new(cap),
            peak: None,
            last: None,
        }
    }

    /// Record a Memory pressure reading, clamping out-of-range values to `0.0..=100.0`.
    pub fn record(&mut self, raw: f64) -> Option<f64> {
        if !raw.is_finite() {
            return None;
        }
        let val = raw.clamp(0.0, 100.0);
        self.window.push(val);
        self.last = Some(val);
        self.peak = Some(match self.peak {
            Some(p) if p >= val => p,
            _ => val,
        });
        Some(val)
    }

    /// Return the latest valid reading.
    #[must_use]
    pub fn latest(&self) -> Option<f64> {
        self.last
    }

    /// Return the all-time peak since creation or last reset.
    #[must_use]
    pub fn peak(&self) -> Option<f64> {
        self.peak
    }

    /// Return rolling window summary stats.
    #[must_use]
    pub fn stats(&self) -> Option<SummaryStats> {
        self.window.stats()
    }

    /// Reset all tracked state.
    pub fn reset(&mut self) {
        self.window.clear();
        self.peak = None;
        self.last = None;
    }

    /// Format the latest reading with its unit `%`.
    #[must_use]
    pub fn format_latest(&self) -> String {
        match self.last {
            Some(v) => format!("{v:.1} %"),
            None => "--".to_owned(),
        }
    }
}

/// Bounded gauge tracker for GPU engine busy (%).
#[derive(Debug, Clone)]
pub struct GpuBusyTracker {
    window: RingWindow,
    peak: Option<f64>,
    last: Option<f64>,
}

impl GpuBusyTracker {
    /// Create a new GPU engine busy tracker keeping `cap` recent samples.
    #[must_use]
    pub fn new(cap: usize) -> Self {
        Self {
            window: RingWindow::new(cap),
            peak: None,
            last: None,
        }
    }

    /// Record a GPU engine busy reading, clamping out-of-range values to `0.0..=100.0`.
    pub fn record(&mut self, raw: f64) -> Option<f64> {
        if !raw.is_finite() {
            return None;
        }
        let val = raw.clamp(0.0, 100.0);
        self.window.push(val);
        self.last = Some(val);
        self.peak = Some(match self.peak {
            Some(p) if p >= val => p,
            _ => val,
        });
        Some(val)
    }

    /// Return the latest valid reading.
    #[must_use]
    pub fn latest(&self) -> Option<f64> {
        self.last
    }

    /// Return the all-time peak since creation or last reset.
    #[must_use]
    pub fn peak(&self) -> Option<f64> {
        self.peak
    }

    /// Return rolling window summary stats.
    #[must_use]
    pub fn stats(&self) -> Option<SummaryStats> {
        self.window.stats()
    }

    /// Reset all tracked state.
    pub fn reset(&mut self) {
        self.window.clear();
        self.peak = None;
        self.last = None;
    }

    /// Format the latest reading with its unit `%`.
    #[must_use]
    pub fn format_latest(&self) -> String {
        match self.last {
            Some(v) => format!("{v:.1} %"),
            None => "--".to_owned(),
        }
    }
}

/// Bounded gauge tracker for NPU active (%).
#[derive(Debug, Clone)]
pub struct NpuBusyTracker {
    window: RingWindow,
    peak: Option<f64>,
    last: Option<f64>,
}

impl NpuBusyTracker {
    /// Create a new NPU active tracker keeping `cap` recent samples.
    #[must_use]
    pub fn new(cap: usize) -> Self {
        Self {
            window: RingWindow::new(cap),
            peak: None,
            last: None,
        }
    }

    /// Record a NPU active reading, clamping out-of-range values to `0.0..=100.0`.
    pub fn record(&mut self, raw: f64) -> Option<f64> {
        if !raw.is_finite() {
            return None;
        }
        let val = raw.clamp(0.0, 100.0);
        self.window.push(val);
        self.last = Some(val);
        self.peak = Some(match self.peak {
            Some(p) if p >= val => p,
            _ => val,
        });
        Some(val)
    }

    /// Return the latest valid reading.
    #[must_use]
    pub fn latest(&self) -> Option<f64> {
        self.last
    }

    /// Return the all-time peak since creation or last reset.
    #[must_use]
    pub fn peak(&self) -> Option<f64> {
        self.peak
    }

    /// Return rolling window summary stats.
    #[must_use]
    pub fn stats(&self) -> Option<SummaryStats> {
        self.window.stats()
    }

    /// Reset all tracked state.
    pub fn reset(&mut self) {
        self.window.clear();
        self.peak = None;
        self.last = None;
    }

    /// Format the latest reading with its unit `%`.
    #[must_use]
    pub fn format_latest(&self) -> String {
        match self.last {
            Some(v) => format!("{v:.1} %"),
            None => "--".to_owned(),
        }
    }
}

/// Bounded gauge tracker for Disk queue await (ms).
#[derive(Debug, Clone)]
pub struct DiskAwaitTracker {
    window: RingWindow,
    peak: Option<f64>,
    last: Option<f64>,
}

impl DiskAwaitTracker {
    /// Create a new Disk queue await tracker keeping `cap` recent samples.
    #[must_use]
    pub fn new(cap: usize) -> Self {
        Self {
            window: RingWindow::new(cap),
            peak: None,
            last: None,
        }
    }

    /// Record a Disk queue await reading, clamping out-of-range values to `0.0..=5000.0`.
    pub fn record(&mut self, raw: f64) -> Option<f64> {
        if !raw.is_finite() {
            return None;
        }
        let val = raw.clamp(0.0, 5000.0);
        self.window.push(val);
        self.last = Some(val);
        self.peak = Some(match self.peak {
            Some(p) if p >= val => p,
            _ => val,
        });
        Some(val)
    }

    /// Return the latest valid reading.
    #[must_use]
    pub fn latest(&self) -> Option<f64> {
        self.last
    }

    /// Return the all-time peak since creation or last reset.
    #[must_use]
    pub fn peak(&self) -> Option<f64> {
        self.peak
    }

    /// Return rolling window summary stats.
    #[must_use]
    pub fn stats(&self) -> Option<SummaryStats> {
        self.window.stats()
    }

    /// Reset all tracked state.
    pub fn reset(&mut self) {
        self.window.clear();
        self.peak = None;
        self.last = None;
    }

    /// Format the latest reading with its unit `ms`.
    #[must_use]
    pub fn format_latest(&self) -> String {
        match self.last {
            Some(v) => format!("{v:.1} ms"),
            None => "--".to_owned(),
        }
    }
}

/// Bounded gauge tracker for Network round-trip (ms).
#[derive(Debug, Clone)]
pub struct NetRttTracker {
    window: RingWindow,
    peak: Option<f64>,
    last: Option<f64>,
}

impl NetRttTracker {
    /// Create a new Network round-trip tracker keeping `cap` recent samples.
    #[must_use]
    pub fn new(cap: usize) -> Self {
        Self {
            window: RingWindow::new(cap),
            peak: None,
            last: None,
        }
    }

    /// Record a Network round-trip reading, clamping out-of-range values to `0.0..=10000.0`.
    pub fn record(&mut self, raw: f64) -> Option<f64> {
        if !raw.is_finite() {
            return None;
        }
        let val = raw.clamp(0.0, 10000.0);
        self.window.push(val);
        self.last = Some(val);
        self.peak = Some(match self.peak {
            Some(p) if p >= val => p,
            _ => val,
        });
        Some(val)
    }

    /// Return the latest valid reading.
    #[must_use]
    pub fn latest(&self) -> Option<f64> {
        self.last
    }

    /// Return the all-time peak since creation or last reset.
    #[must_use]
    pub fn peak(&self) -> Option<f64> {
        self.peak
    }

    /// Return rolling window summary stats.
    #[must_use]
    pub fn stats(&self) -> Option<SummaryStats> {
        self.window.stats()
    }

    /// Reset all tracked state.
    pub fn reset(&mut self) {
        self.window.clear();
        self.peak = None;
        self.last = None;
    }

    /// Format the latest reading with its unit `ms`.
    #[must_use]
    pub fn format_latest(&self) -> String {
        match self.last {
            Some(v) => format!("{v:.1} ms"),
            None => "--".to_owned(),
        }
    }
}

/// Bounded gauge tracker for Thermal die temperature (C).
#[derive(Debug, Clone)]
pub struct ThermalDieTracker {
    window: RingWindow,
    peak: Option<f64>,
    last: Option<f64>,
}

impl ThermalDieTracker {
    /// Create a new thermal die tracker keeping `cap` recent samples.
    #[must_use]
    pub fn new(cap: usize) -> Self {
        Self {
            window: RingWindow::new(cap),
            peak: None,
            last: None,
        }
    }

    /// Record a temperature reading, clamping out-of-range values to `-40.0..=150.0`.
    pub fn record(&mut self, raw: f64) -> Option<f64> {
        if !raw.is_finite() {
            return None;
        }
        let val = raw.clamp(-40.0, 150.0);
        self.window.push(val);
        self.last = Some(val);
        self.peak = Some(match self.peak {
            Some(p) if p >= val => p,
            _ => val,
        });
        Some(val)
    }

    /// Return the latest valid reading.
    #[must_use]
    pub fn latest(&self) -> Option<f64> {
        self.last
    }

    /// Return the all-time peak since creation or last reset.
    #[must_use]
    pub fn peak(&self) -> Option<f64> {
        self.peak
    }

    /// Return rolling window summary stats.
    #[must_use]
    pub fn stats(&self) -> Option<SummaryStats> {
        self.window.stats()
    }

    /// Reset all tracked state.
    pub fn reset(&mut self) {
        self.window.clear();
        self.peak = None;
        self.last = None;
    }

    /// Format the latest reading with its unit `C`.
    #[must_use]
    pub fn format_latest(&self) -> String {
        match self.last {
            Some(v) => format!("{v:.1} C"),
            None => "--".to_owned(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_stats_ignores_non_finite() {
        let st = SummaryStats::from_slice(&[f64::NAN, 10.0, f64::INFINITY, 20.0, 30.0]).unwrap();
        assert_eq!(st.count, 3);
        assert_eq!(st.min, 10.0);
        assert_eq!(st.max, 30.0);
        assert!((st.mean - 20.0).abs() < 1e-9);
        assert!((st.span() - 20.0).abs() < 1e-9);
        assert!(SummaryStats::from_slice(&[f64::NAN]).is_none());
    }

    #[test]
    fn ring_window_wraps_chronologically() {
        let mut w = RingWindow::new(3);
        assert!(w.is_empty());
        w.push(1.0);
        w.push(2.0);
        w.push(3.0);
        w.push(4.0);
        assert_eq!(w.len(), 3);
        assert_eq!(w.as_chronological(), vec![2.0, 3.0, 4.0]);
        w.clear();
        assert!(w.is_empty());
    }

    #[test]
    fn formatting_helpers_handle_boundaries() {
        assert_eq!(format_bytes_iec(512), "512 B");
        assert_eq!(format_bytes_iec(2048), "2.0 KiB");
        assert_eq!(format_bytes_iec(5 * 1024 * 1024), "5.0 MiB");
        assert_eq!(format_duration_compact(42), "42s");
        assert_eq!(format_duration_compact(125), "2m05s");
        assert_eq!(format_duration_compact(7500), "2h05m");
        assert_eq!(format_pct(105.0), "100.0%");
        assert_eq!(format_pct(f64::NAN), "--");
        assert_eq!(format_watts(12.34, true), "≈12.3W");
        assert_eq!(format_watts(12.34, false), "12.3W");
        assert_eq!(format_temp_c(45.5), "45.5C");
    }

    #[test]
    fn downsample_preserves_shape_and_spikes() {
        let data = [1.0, 9.0, 2.0, 2.0, 3.0, 7.0];
        assert_eq!(downsample_mean(&data, 3), vec![5.0, 2.0, 5.0]);
        assert_eq!(downsample_max(&data, 3), vec![9.0, 2.0, 7.0]);
        assert!(downsample_mean(&data, 0).is_empty());
    }

    #[test]
    fn counter_delta_handles_regression_and_reset() {
        let mut cd = CounterDelta::new();
        assert!(cd.update(1000, 100).is_none());
        let rate = cd.update(3000, 300).unwrap();
        assert!((rate - 100.0).abs() < 1e-9);
        assert!(cd.update(4000, 50).is_none());
        cd.reset();
        assert!(cd.update(5000, 100).is_none());
    }

    #[test]
    fn stats_helpers_mean_variance_spark() {
        assert!((mean_present(&[Some(2.0), None, Some(4.0)]).unwrap() - 3.0).abs() < 1e-9);
        assert!(mean_present(&[None, Some(f64::NAN)]).is_none());
        assert!((variance_f64(&[2.0, 4.0]).unwrap() - 1.0).abs() < 1e-9);
        assert!((stddev_f64(&[2.0, 4.0]).unwrap() - 1.0).abs() < 1e-9);
        assert!((lerp_clamped(10.0, 20.0, 0.5) - 15.0).abs() < 1e-9);
        assert_eq!(spark_level(0.5, 5), 2);
    }

    #[test]
    fn cpu_load_tracker_clamps_and_resets() {
        let mut t = CpuLoadTracker::new(4);
        assert_eq!(t.format_latest(), "--");
        assert!(t.record(f64::NAN).is_none());
        assert_eq!(t.record(100.0 + 50.0), Some(100.0));
        assert_eq!(t.record(50.0), Some(50.0));
        assert_eq!(t.peak(), Some(100.0));
        assert_eq!(t.latest(), Some(50.0));
        assert!(t.stats().is_some());
        t.reset();
        assert!(t.latest().is_none());
        assert!(t.peak().is_none());
    }

    #[test]
    fn mem_pressure_tracker_clamps_and_resets() {
        let mut t = MemPressureTracker::new(4);
        assert_eq!(t.format_latest(), "--");
        assert!(t.record(f64::NAN).is_none());
        assert_eq!(t.record(100.0 + 50.0), Some(100.0));
        assert_eq!(t.record(50.0), Some(50.0));
        assert_eq!(t.peak(), Some(100.0));
        assert_eq!(t.latest(), Some(50.0));
        assert!(t.stats().is_some());
        t.reset();
        assert!(t.latest().is_none());
        assert!(t.peak().is_none());
    }

    #[test]
    fn gpu_busy_tracker_clamps_and_resets() {
        let mut t = GpuBusyTracker::new(4);
        assert_eq!(t.format_latest(), "--");
        assert!(t.record(f64::NAN).is_none());
        assert_eq!(t.record(100.0 + 50.0), Some(100.0));
        assert_eq!(t.record(50.0), Some(50.0));
        assert_eq!(t.peak(), Some(100.0));
        assert_eq!(t.latest(), Some(50.0));
        assert!(t.stats().is_some());
        t.reset();
        assert!(t.latest().is_none());
        assert!(t.peak().is_none());
    }

    #[test]
    fn npu_busy_tracker_clamps_and_resets() {
        let mut t = NpuBusyTracker::new(4);
        assert_eq!(t.format_latest(), "--");
        assert!(t.record(f64::NAN).is_none());
        assert_eq!(t.record(100.0 + 50.0), Some(100.0));
        assert_eq!(t.record(50.0), Some(50.0));
        assert_eq!(t.peak(), Some(100.0));
        assert_eq!(t.latest(), Some(50.0));
        assert!(t.stats().is_some());
        t.reset();
        assert!(t.latest().is_none());
        assert!(t.peak().is_none());
    }

    #[test]
    fn disk_await_tracker_clamps_and_resets() {
        let mut t = DiskAwaitTracker::new(4);
        assert_eq!(t.format_latest(), "--");
        assert!(t.record(f64::NAN).is_none());
        assert_eq!(t.record(5000.0 + 50.0), Some(5000.0));
        assert_eq!(t.record(2500.0), Some(2500.0));
        assert_eq!(t.peak(), Some(5000.0));
        assert_eq!(t.latest(), Some(2500.0));
        assert!(t.stats().is_some());
        t.reset();
        assert!(t.latest().is_none());
        assert!(t.peak().is_none());
    }

    #[test]
    fn net_rtt_tracker_clamps_and_resets() {
        let mut t = NetRttTracker::new(4);
        assert_eq!(t.format_latest(), "--");
        assert!(t.record(f64::NAN).is_none());
        assert_eq!(t.record(10000.0 + 50.0), Some(10000.0));
        assert_eq!(t.record(5000.0), Some(5000.0));
        assert_eq!(t.peak(), Some(10000.0));
        assert_eq!(t.latest(), Some(5000.0));
        assert!(t.stats().is_some());
        t.reset();
        assert!(t.latest().is_none());
        assert!(t.peak().is_none());
    }

}
