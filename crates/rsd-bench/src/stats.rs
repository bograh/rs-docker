//! Latency summaries.
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Summary {
    pub n: usize,
    pub min: Duration,
    pub p50: Duration,
    pub p95: Duration,
    pub max: Duration,
    pub mean: Duration,
}

impl Summary {
    /// Nearest-rank percentiles over a sorted copy; `None` for no samples.
    pub fn new(samples: &[Duration]) -> Option<Summary> {
        let mut sorted = samples.to_vec();
        sorted.sort_unstable();
        let (&min, &max) = (sorted.first()?, sorted.last()?);
        let n = sorted.len();
        let rank = |percent: usize| sorted[(percent * n).div_ceil(100) - 1];
        let mean_nanos = sorted.iter().map(Duration::as_nanos).sum::<u128>() / n as u128;
        Some(Summary { n, min, p50: rank(50), p95: rank(95), max, mean: Duration::from_nanos(mean_nanos as u64) })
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
        assert_eq!((s.n, s.min, s.p50, s.p95, s.max), (100, ms(1), ms(50), ms(95), ms(100)));
        assert_eq!(s.mean, Duration::from_micros(50_500));

        let one = Summary::new(&[ms(7)]).unwrap();
        assert_eq!(one, Summary { n: 1, min: ms(7), p50: ms(7), p95: ms(7), max: ms(7), mean: ms(7) });
        assert_eq!(Summary::new(&[]), None);
    }
}
