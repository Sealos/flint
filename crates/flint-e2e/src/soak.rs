//! The verdict of the memory soak test (`tests/app/soak.rs`, #126): a robust slope of the app's
//! resident memory over time, after a warm-up.
//!
//! The slope is the Theil-Sen estimate: the median slope over every pair of samples. One spike
//! (a collection, a burst of churn) moves a least-squares fit; it moves the median of the pairs
//! barely at all, so the bound can be tight without flaking. The slope over the whole window
//! would dilute a leak that starts late, so the last third of the window and the growth from the
//! first third to the last are judged too.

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
    /// The Theil-Sen slope over every sample after the warm-up, in KiB per minute.
    pub slope_kib_per_min: f64,
    /// The Theil-Sen slope over the last third of those samples: a leak that starts late is
    /// diluted in the whole window, not here.
    pub tail_slope_kib_per_min: f64,
    /// The median of the last third minus the median of the first third, in KiB.
    pub growth_kib: f64,
    /// Minutes between the middles of those two thirds: what [`check_bound`] lets the growth
    /// take.
    pub growth_minutes: f64,
    /// How many samples it used.
    pub samples: usize,
}

/// The tail window's slope may be this many times the bound: fewer samples, so more noise.
const TAIL_BOUND_FACTOR: f64 = 2.0;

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

/// The Theil-Sen slope of `samples`, in KiB per minute.
fn theil_sen(samples: &[Sample]) -> Result<f64> {
    let mut slopes = Vec::with_capacity(samples.len() * samples.len().saturating_sub(1) / 2);
    for (i, a) in samples.iter().enumerate() {
        for b in &samples[i + 1..] {
            let dt = b.secs - a.secs;
            if dt > 0.0 {
                slopes.push((b.rss_kib as f64 - a.rss_kib as f64) / dt * 60.0);
            }
        }
    }
    ensure!(!slopes.is_empty(), "the samples share one time");
    Ok(median(&mut slopes))
}

/// The median size and the median time of `samples`.
fn middle(samples: &[Sample]) -> (f64, f64) {
    let mut sizes: Vec<f64> = samples.iter().map(|s| s.rss_kib as f64).collect();
    let mut times: Vec<f64> = samples.iter().map(|s| s.secs).collect();
    (median(&mut sizes), median(&mut times))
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
    let third = (kept.len() / 3).max(MIN_SAMPLES);
    let (head, tail) = (&kept[..third], &kept[kept.len() - third..]);
    let ((first_kib, first_secs), (last_kib, last_secs)) = (middle(head), middle(tail));
    Ok(Trend {
        slope_kib_per_min: theil_sen(&kept)?,
        tail_slope_kib_per_min: theil_sen(tail)?,
        growth_kib: last_kib - first_kib,
        growth_minutes: (last_secs - first_secs) / 60.0,
        samples: kept.len(),
    })
}

/// Fails if `trend` climbs faster than `bound_kib_per_min` over the window, or faster than
/// [`TAIL_BOUND_FACTOR`] times that over its last third, or has grown by more than the bound
/// allows between the first third and the last.
pub fn check_bound(trend: &Trend, bound_kib_per_min: f64) -> Result<()> {
    ensure!(
        trend.slope_kib_per_min <= bound_kib_per_min,
        "memory is still climbing after the warm-up: {:.0} KiB/min over {} samples, over the \
         {bound_kib_per_min:.0} KiB/min bound",
        trend.slope_kib_per_min,
        trend.samples
    );
    let tail_bound = bound_kib_per_min * TAIL_BOUND_FACTOR;
    ensure!(
        trend.tail_slope_kib_per_min <= tail_bound,
        "memory climbs late in the run: {:.0} KiB/min over the last third, over the \
         {tail_bound:.0} KiB/min bound",
        trend.tail_slope_kib_per_min
    );
    let allowed = bound_kib_per_min * trend.growth_minutes;
    ensure!(
        trend.growth_kib <= allowed,
        "memory grew {:.0} KiB between the first and the last third of the judged window, over \
         the {allowed:.0} KiB the bound allows",
        trend.growth_kib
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
    fn a_leak_that_starts_late_fails_though_the_whole_window_is_flat() {
        // Flat for 24 minutes, then 20 MiB a minute: after a 6-minute warm-up, the median pair
        // slope over the judged window is still near zero.
        let samples = series(
            |t| 100_000.0 + (t - 1_440.0).max(0.0) / 60.0 * 20_480.0,
            180,
        );
        let trend = trend_after(&samples, 360.0).unwrap();
        assert!(trend.slope_kib_per_min < 1_024.0, "{trend:?}");
        assert!(trend.tail_slope_kib_per_min > 10_000.0, "{trend:?}");
        let error = check_bound(&trend, 1_024.0).unwrap_err().to_string();
        assert!(error.contains("late"), "{error}");
    }

    #[test]
    fn growth_over_what_the_bound_allows_fails_though_the_slopes_are_within_it() {
        let trend = Trend {
            slope_kib_per_min: 100.0,
            tail_slope_kib_per_min: 1_500.0,
            growth_kib: 40_000.0,
            growth_minutes: 16.0,
            samples: 100,
        };
        let error = check_bound(&trend, 1_024.0).unwrap_err().to_string();
        assert!(error.contains("grew"), "{error}");
        check_bound(
            &Trend {
                growth_kib: 10_000.0,
                ..trend
            },
            1_024.0,
        )
        .unwrap();
    }

    #[test]
    fn the_warm_up_is_left_out_and_too_few_samples_fail() {
        let samples = series(|t| t, 10);
        assert_eq!(trend_after(&samples, 50.0).unwrap().samples, 5);
        assert!(trend_after(&samples, 60.0).is_err());
    }
}
