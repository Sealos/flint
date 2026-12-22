//! A clock that goes on while the computer sleeps. [`std::time::Instant`], and tokio's with it,
//! stands still then, so by it something from before a sleep looks fresh. The wall clock counts a
//! sleep but can be set back, by hand or by time sync, which hides one. This clock does neither.

use std::time::Duration;

#[cfg(test)]
pub(crate) use fake::now;
#[cfg(not(test))]
pub(crate) use read as now;

/// It goes on during sleep, and no change of the date or time moves it.
#[cfg(target_vendor = "apple")]
const CLOCK: libc::clockid_t = libc::CLOCK_MONOTONIC_RAW;
#[cfg(not(target_vendor = "apple"))]
const CLOCK: libc::clockid_t = libc::CLOCK_BOOTTIME;

/// The time since some fixed moment before now, sleep included; only the difference of two means
/// anything. `None` if the system does not say.
pub(crate) fn read() -> Option<Duration> {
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

/// What a test makes of the clock, on its own thread only.
#[cfg(test)]
pub(crate) mod fake {
    use std::cell::Cell;
    use std::time::Duration;

    thread_local! {
        static SLEPT: Cell<Duration> = const { Cell::new(Duration::ZERO) };
        static UNREADABLE: Cell<bool> = const { Cell::new(false) };
    }

    pub(crate) fn now() -> Option<Duration> {
        let now = super::read().filter(|_| !UNREADABLE.get())?;
        Some(now + SLEPT.get())
    }

    /// The computer sleeps for `time`: only this clock goes on.
    pub(crate) fn sleep(time: Duration) {
        SLEPT.set(SLEPT.get() + time);
    }

    /// The clock can't be read until this is dropped.
    pub(crate) struct Unreadable(());

    impl Unreadable {
        pub(crate) fn new() -> Self {
            UNREADABLE.set(true);
            Self(())
        }
    }

    impl Drop for Unreadable {
        fn drop(&mut self) {
            UNREADABLE.set(false);
        }
    }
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
