//! The verdict of the memory soak test (`tests/app/soak.rs`, #126): a robust slope of the app's
//! resident memory over time, after a warm-up.
//!
//! The slope is the Theil-Sen estimate: the median slope over every pair of samples. One spike
//! (a collection, a burst of churn) moves a least-squares fit; it moves the median of the pairs
//! barely at all, so the bound can be tight without flaking.

use anyhow::{Result, ensure};

/// The fewest samples after the warm-up that give a slope worth failing a run for.
pub const MIN_SAMPLES: usize = 5;

/// The app's resident memory at a time since the soak began.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Sample {
    pub secs: f64,
    pub rss_kib: u64,
}

/// What the samples after the warm-up say.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Trend {
    /// The Theil-Sen slope, in KiB per minute.
    pub slope_kib_per_min: f64,
    /// How many samples it used.
    pub samples: usize,
}

/// The median of `values`, which must not be empty.
fn median(values: &mut [f64]) -> f64 {
    values.sort_by(f64::total_cmp);
    let mid = values.len() / 2;
    if values.len() % 2 == 1 {
        values[mid]
    } else {
        (values[mid - 1] + values[mid]) / 2.0
    }
}

/// The trend of the samples taken at or after `warmup_secs`. Fails with fewer than
/// [`MIN_SAMPLES`] of them: a run too short to judge must not pass as flat.
pub fn trend_after(samples: &[Sample], warmup_secs: f64) -> Result<Trend> {
    let kept: Vec<Sample> = samples
        .iter()
        .copied()
        .filter(|s| s.secs >= warmup_secs)
        .collect();
    ensure!(
        kept.len() >= MIN_SAMPLES,
        "{} samples after the {warmup_secs:.0} s warm-up; at least {MIN_SAMPLES} are needed",
        kept.len()
    );
    let mut slopes = Vec::with_capacity(kept.len() * (kept.len() - 1) / 2);
    for (i, a) in kept.iter().enumerate() {
        for b in &kept[i + 1..] {
            let dt = b.secs - a.secs;
            if dt > 0.0 {
                slopes.push((b.rss_kib as f64 - a.rss_kib as f64) / dt * 60.0);
            }
        }
    }
    ensure!(!slopes.is_empty(), "the samples share one time");
    Ok(Trend {
        slope_kib_per_min: median(&mut slopes),
        samples: kept.len(),
    })
}

/// Fails if `trend` climbs faster than `bound_kib_per_min`.
pub fn check_bound(trend: &Trend, bound_kib_per_min: f64) -> Result<()> {
    ensure!(
        trend.slope_kib_per_min <= bound_kib_per_min,
        "memory is still climbing after the warm-up: {:.0} KiB/min over {} samples, over the \
         {bound_kib_per_min:.0} KiB/min bound",
        trend.slope_kib_per_min,
        trend.samples
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn series(f: impl Fn(f64) -> f64, n: usize) -> Vec<Sample> {
        (0..n)
            .map(|i| Sample {
                secs: i as f64 * 10.0,
                rss_kib: f(i as f64 * 10.0) as u64,
            })
            .collect()
    }

    #[test]
    fn a_steady_climb_has_its_rate() {
        // 100 KiB per second is 6,000 KiB per minute.
        let samples = series(|t| 100_000.0 + t * 100.0, 30);
        let trend = trend_after(&samples, 0.0).unwrap();
        assert!((trend.slope_kib_per_min - 6_000.0).abs() < 1.0);
        assert!(check_bound(&trend, 1_000.0).is_err());
    }

    #[test]
    fn a_plateau_after_a_warm_up_climb_passes() {
        let samples = series(|t| 100_000.0 + t.min(100.0) * 500.0, 60);
        let trend = trend_after(&samples, 120.0).unwrap();
        assert!(trend.slope_kib_per_min.abs() < 1.0);
        check_bound(&trend, 1_000.0).unwrap();
    }

    #[test]
    fn a_spike_does_not_move_the_slope() {
        let mut samples = series(|_| 100_000.0, 40);
        samples[20].rss_kib = 400_000;
        let trend = trend_after(&samples, 0.0).unwrap();
        assert!(trend.slope_kib_per_min.abs() < 1.0);
    }

    #[test]
    fn the_warm_up_is_left_out_and_too_few_samples_fail() {
        let samples = series(|t| t, 10);
        assert_eq!(trend_after(&samples, 50.0).unwrap().samples, 5);
        assert!(trend_after(&samples, 60.0).is_err());
    }
}
