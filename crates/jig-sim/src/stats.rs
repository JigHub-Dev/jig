//! Latency samples and their percentiles.

use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

/// Latency samples (milliseconds) by operation name.
#[derive(Debug, Default, Clone)]
pub struct Latencies {
    samples: BTreeMap<&'static str, Vec<f64>>,
}

impl Latencies {
    /// Records one sample of `op`.
    pub fn record(&mut self, op: &'static str, elapsed: Duration) {
        self.samples
            .entry(op)
            .or_default()
            .push(elapsed.as_secs_f64() * 1000.0);
    }

    /// Records one sample of `op` already measured in milliseconds.
    pub fn record_ms(&mut self, op: &'static str, ms: f64) {
        self.samples.entry(op).or_default().push(ms);
    }

    /// Adds every sample of `other`.
    pub fn merge(&mut self, other: Latencies) {
        for (op, mut v) in other.samples {
            self.samples.entry(op).or_default().append(&mut v);
        }
    }

    /// The summary of `op`, if it has samples.
    pub fn summary(&self, op: &str) -> Option<Summary> {
        let mut v = self.samples.get(op)?.clone();
        if v.is_empty() {
            return None;
        }
        v.sort_by(f64::total_cmp);
        Some(Summary {
            count: v.len(),
            p50: percentile(&v, 50.0),
            p90: percentile(&v, 90.0),
            p99: percentile(&v, 99.0),
            p95: percentile(&v, 95.0),
            max: v[v.len() - 1],
        })
    }

    /// The operations that have samples, sorted by name.
    pub fn ops(&self) -> Vec<&'static str> {
        self.samples.keys().copied().collect()
    }
}

/// The nearest-rank percentile of a sorted, non-empty slice.
fn percentile(sorted: &[f64], p: f64) -> f64 {
    let rank = ((p / 100.0) * sorted.len() as f64).ceil() as usize;
    sorted[rank.clamp(1, sorted.len()) - 1]
}

/// Count, median, 95th percentile and maximum of a set of samples, in milliseconds.
#[derive(Debug, Clone, Copy)]
pub struct Summary {
    /// Number of samples.
    pub count: usize,
    /// Median.
    pub p50: f64,
    /// 90th percentile.
    pub p90: f64,
    /// 99th percentile.
    pub p99: f64,
    /// 95th percentile.
    pub p95: f64,
    /// Slowest sample.
    pub max: f64,
}

impl fmt::Display for Summary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "n={:<5} p50={:>8.1} ms  p95={:>8.1} ms  max={:>8.1} ms",
            self.count, self.p50, self.p95, self.max
        )
    }
}

impl fmt::Display for Latencies {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for op in self.ops() {
            if let Some(s) = self.summary(op) {
                writeln!(f, "  {op:<8} {s}")?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nearest_rank_percentiles() {
        let mut l = Latencies::default();
        for ms in 1..=100u64 {
            l.record("op", Duration::from_millis(ms));
        }
        let s = l.summary("op").unwrap();
        assert_eq!(s.count, 100);
        assert!((s.p50 - 50.0).abs() < 1e-6);
        assert!((s.p95 - 95.0).abs() < 1e-6);
        assert!((s.max - 100.0).abs() < 1e-6);
        assert!(l.summary("none").is_none());
    }

    #[test]
    fn single_sample() {
        let mut l = Latencies::default();
        l.record("op", Duration::from_millis(7));
        let s = l.summary("op").unwrap();
        assert!((s.p50 - 7.0).abs() < 1e-6 && (s.max - 7.0).abs() < 1e-6);
    }
}
