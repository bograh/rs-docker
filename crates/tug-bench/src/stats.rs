//! Latency summaries.
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Summary {
    pub p50: Duration,
    pub p95: Duration,
    pub mean: Duration,
}

impl Summary {
    /// Nearest-rank percentiles over a sorted copy; `None` for no samples.
    pub fn new(samples: &[Duration]) -> Option<Summary> {
        let mut sorted = samples.to_vec();
        sorted.sort_unstable();
        let n = sorted.len();
        if n == 0 {
            return None;
        }
        let rank = |percent: usize| sorted[(percent * n).div_ceil(100) - 1];
        let mean_nanos = sorted.iter().map(Duration::as_nanos).sum::<u128>() / n as u128;
        Some(Summary { p50: rank(50), p95: rank(95), mean: Duration::from_nanos(mean_nanos as u64) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentiles_nearest_rank() {
        let ms = Duration::from_millis;
        let samples: Vec<_> = (1..=100).rev().map(ms).collect();
        let s = Summary::new(&samples).unwrap();
        assert_eq!((s.p50, s.p95), (ms(50), ms(95)));
        assert_eq!(s.mean, Duration::from_micros(50_500));

        let one = Summary::new(&[ms(7)]).unwrap();
        assert_eq!(one, Summary { p50: ms(7), p95: ms(7), mean: ms(7) });
        assert_eq!(Summary::new(&[]), None);
    }
}
