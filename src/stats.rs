//! Statistics helpers shared by benchmarks and reports: latency percentiles
//! and minimal JSON escaping.

/// Nearest-rank percentile on an ascending-sorted slice. Returns `None` for
/// an empty slice. `p` is clamped to `[0, 1]`.
pub fn percentile_sorted(sorted: &[u64], p: f64) -> Option<f64> {
    if sorted.is_empty() {
        return None;
    }
    let p = p.clamp(0.0, 1.0);
    // Linear interpolation between closest ranks (type 7), deterministic and
    // standard for small latency samples.
    let rank = p * (sorted.len() - 1) as f64;
    let lo = rank.floor() as usize;
    let hi = rank.ceil() as usize;
    let frac = rank - lo as f64;
    let a = sorted[lo] as f64;
    let b = sorted[hi] as f64;
    Some(a + (b - a) * frac)
}

/// Latency summary in nanoseconds.
#[derive(Clone, Debug, PartialEq)]
pub struct LatencySummary {
    pub count: usize,
    pub min_ns: u64,
    pub mean_ns: f64,
    pub p50_ns: f64,
    pub p90_ns: f64,
    pub p99_ns: f64,
    pub max_ns: u64,
}

impl LatencySummary {
    /// Build a summary from raw nanosecond samples. Does not modify the input.
    pub fn from_samples(samples: &[u64]) -> Self {
        if samples.is_empty() {
            return Self {
                count: 0,
                min_ns: 0,
                mean_ns: 0.0,
                p50_ns: 0.0,
                p90_ns: 0.0,
                p99_ns: 0.0,
                max_ns: 0,
            };
        }
        let mut s = samples.to_vec();
        s.sort_unstable();
        let sum: f64 = s.iter().map(|&v| v as f64).sum();
        Self {
            count: s.len(),
            min_ns: s[0],
            mean_ns: sum / s.len() as f64,
            p50_ns: percentile_sorted(&s, 0.50).unwrap_or(0.0),
            p90_ns: percentile_sorted(&s, 0.90).unwrap_or(0.0),
            p99_ns: percentile_sorted(&s, 0.99).unwrap_or(0.0),
            max_ns: *s.last().unwrap_or(&0),
        }
    }

    /// One-line human summary with microseconds.
    pub fn summary_us(&self) -> String {
        format!(
            "n={} min={:.1}us p50={:.1}us p90={:.1}us p99={:.1}us max={:.1}us mean={:.1}us",
            self.count,
            self.min_ns as f64 / 1000.0,
            self.p50_ns / 1000.0,
            self.p90_ns / 1000.0,
            self.p99_ns / 1000.0,
            self.max_ns as f64 / 1000.0,
            self.mean_ns / 1000.0
        )
    }
}

/// Escape a string as a JSON string literal (including quotes).
pub fn json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Format an f64 for JSON; non-finite values become `null`.
pub fn json_f64(v: f64) -> String {
    if v.is_finite() {
        format!("{v:.6}")
    } else {
        "null".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentiles_on_small_samples() {
        assert_eq!(percentile_sorted(&[], 0.5), None);
        assert_eq!(percentile_sorted(&[10], 0.99), Some(10.0));
        let s = [1u64, 2, 3, 4, 5];
        assert_eq!(percentile_sorted(&s, 0.0), Some(1.0));
        assert_eq!(percentile_sorted(&s, 0.5), Some(3.0));
        assert_eq!(percentile_sorted(&s, 1.0), Some(5.0));
        let p90 = percentile_sorted(&s, 0.9).unwrap();
        assert!((4.5..=4.7).contains(&p90), "{p90}");
        // Clamping outside [0,1].
        assert_eq!(percentile_sorted(&s, -1.0), Some(1.0));
        assert_eq!(percentile_sorted(&s, 2.0), Some(5.0));
    }

    #[test]
    fn latency_summary_from_samples() {
        let empty = LatencySummary::from_samples(&[]);
        assert_eq!(empty.count, 0);
        assert_eq!(empty.p99_ns, 0.0);
        let samples: Vec<u64> = (1..=100).collect();
        let s = LatencySummary::from_samples(&samples);
        assert_eq!(s.count, 100);
        assert_eq!(s.min_ns, 1);
        assert_eq!(s.max_ns, 100);
        assert!((s.mean_ns - 50.5).abs() < 1e-9);
        assert!((s.p50_ns - 50.5).abs() < 1e-9);
        assert!((s.p90_ns - 90.1).abs() < 1e-9);
        assert!((s.p99_ns - 99.01).abs() < 1e-9);
        assert!(s.summary_us().contains("n=100"));
        // Tail-heavy distribution: one very slow sample only moves the tail.
        let mut skew = vec![100u64; 99];
        skew.push(1_000_000);
        let s = LatencySummary::from_samples(&skew);
        assert_eq!(s.p50_ns, 100.0);
        assert!(s.p99_ns > 100.0);
        assert_eq!(s.max_ns, 1_000_000);
        assert!(s.mean_ns > 10_000.0);
    }

    #[test]
    fn json_helpers() {
        assert_eq!(json_str("a\"b\\c\n"), "\"a\\\"b\\\\c\\n\"");
        assert_eq!(json_str("\u{1}"), "\"\\u0001\"");
        assert_eq!(json_f64(1.5), "1.500000");
        assert_eq!(json_f64(f64::NAN), "null");
        assert_eq!(json_f64(f64::INFINITY), "null");
    }
}
