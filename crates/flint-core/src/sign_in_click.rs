//! When a Sign in was clicked. The click is consent for one start of a cluster's sign-in program,
//! good for [`SIGN_IN_WINDOW`], time the computer sleeps included ([`sleep_clock`]): a click made
//! before the lid was closed starts nothing on wake.

use std::time::{Duration, Instant};

use crate::sleep_clock;

/// How long a sign-in asked for waits for its program to start. Attempts start within seconds;
/// one that starts later runs nothing, and the cluster asks for a sign-in again.
const SIGN_IN_WINDOW: Duration = Duration::from_secs(60);

/// A click on a Sign in, made when this was.
#[derive(Debug, Clone, Copy)]
pub struct SignInClick {
    /// `None` if the clock could not be read: such a click counts as too old from the start.
    at: Option<Duration>,
    /// The same moment for timers, which stand still while the computer sleeps.
    awake: Instant,
}

impl SignInClick {
    /// A click made now. Call it when the click is handled, before anything is waited for.
    #[must_use]
    pub fn now() -> Self {
        Self {
            at: sleep_clock::now(),
            awake: Instant::now(),
        }
    }

    /// Whether it is still consent: under [`SIGN_IN_WINDOW`] old. Not if its age is unknown.
    pub(crate) fn in_time(&self) -> bool {
        let age = self
            .at
            .zip(sleep_clock::now())
            .and_then(|(at, now)| now.checked_sub(at));
        age.is_some_and(|age| age < SIGN_IN_WINDOW)
    }

    /// When a timer for the window ends. After a sleep that is too late, so what the timer bounds
    /// asks [`Self::in_time`] before it starts anything.
    pub(crate) fn window_ends(&self) -> Instant {
        self.awake + SIGN_IN_WINDOW
    }

    /// A click made `age` ago, with the computer awake since.
    #[cfg(test)]
    pub(crate) fn aged(age: Duration) -> Self {
        let now = Self::now();
        Self {
            at: now.at.and_then(|at| at.checked_sub(age)),
            awake: now.awake.checked_sub(age).unwrap(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_click_is_good_for_its_window() {
        assert!(SignInClick::now().in_time());
        assert!(SignInClick::aged(Duration::from_secs(50)).in_time());
        assert!(!SignInClick::aged(SIGN_IN_WINDOW).in_time());
    }

    #[test]
    fn time_asleep_counts() {
        let click = SignInClick::now();
        sleep_clock::fake::sleep(Duration::from_secs(50));
        assert!(click.in_time());
        sleep_clock::fake::sleep(Duration::from_secs(10));
        assert!(!click.in_time());
        assert!(SignInClick::now().in_time(), "one made after it");
    }

    #[test]
    fn a_click_of_unknown_age_is_too_old() {
        let click = SignInClick::now();
        let unreadable = sleep_clock::fake::Unreadable::new();
        assert!(!click.in_time());
        let undated = SignInClick::now();
        drop(unreadable);
        assert!(!undated.in_time());
        assert!(click.in_time());
    }
}
