//! A clock that goes on while the computer sleeps. [`std::time::Instant`], and tokio's with it,
//! stands still then, so by it something from before a sleep looks fresh. The wall clock counts a
//! sleep but can be set back, by hand or by time sync, which hides one. This clock does neither.

use std::time::Duration;

/// It goes on during sleep, and no change of the date or time moves it.
#[cfg(target_vendor = "apple")]
const CLOCK: libc::clockid_t = libc::CLOCK_MONOTONIC_RAW;
#[cfg(not(target_vendor = "apple"))]
const CLOCK: libc::clockid_t = libc::CLOCK_BOOTTIME;

/// The time since some fixed moment before now, sleep included; only the difference of two means
/// anything. `None` if the system does not say.
pub(crate) fn now() -> Option<Duration> {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `time` is a valid `timespec` to write to.
    if unsafe { libc::clock_gettime(CLOCK, &raw mut time) } != 0 {
        return None;
    }
    let seconds = u64::try_from(time.tv_sec).ok()?;
    let nanos = u32::try_from(time.tv_nsec).ok()?;
    Some(Duration::new(seconds, nanos))
}

#[cfg(test)]
mod tests {
    use super::*;

    // A test can't put the computer to sleep. What it can check: the clock is there, and awake it
    // goes at the pace of the one that stands still during sleep.
    #[test]
    fn it_goes_on_while_awake() {
        let before = now().expect("a clock");
        let awake = std::time::Instant::now();
        std::thread::sleep(Duration::from_millis(50));
        let awake = awake.elapsed();
        let passed = now().expect("a clock").checked_sub(before);
        let passed = passed.expect("it does not go back");
        // A millisecond for clocks that are corrected apart.
        assert!(
            passed + Duration::from_millis(1) >= awake,
            "{passed:?}, {awake:?}"
        );
    }
}
