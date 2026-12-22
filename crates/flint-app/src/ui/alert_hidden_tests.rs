//! The rules for hidden problems as the inbox keeps them: through a dropped and repeated pass, and
//! through a restart.

use flint_core::handle::ClusterSummary;
use flint_core::problems::Problem;
use flint_core::suppressions::{Scope, Suppression};
use flint_core::telemetry::TelemetrySnapshot;

use super::super::tests::{
    AlertTracker, PROD, TrackerInput, at, bad_node, complete, connected, feed_of, input, raised,
    snapshot, tracker,
};
use super::super::{Delivery, Reading};
use crate::notifications::Notification;

/// One cluster with the node `n1`, and the inbox that follows it.
struct Run {
    tracker: AlertTracker,
    prod: ClusterSummary,
    n1: Problem,
    /// Each pass is dropped once and read again.
    repeated: bool,
}

/// What a check finds of `n1`.
#[derive(Clone, Copy, PartialEq)]
enum N1 {
    Fine,
    Shown,
    /// Suppressed. Its feed follows the rule.
    Hidden,
    /// Suppressed a moment ago: its feed still shows it.
    Lagging,
    /// Its suppression ended a moment ago: its feed still hides it.
    Ending,
    Unreachable,
}

impl Run {
    /// `n1` was told at 600.
    fn told(repeated: bool) -> Self {
        let prod = connected(PROD);
        let mut tracker = tracker();
        raised(&mut tracker, &prod, "n1");
        Self::with(tracker, prod, repeated)
    }

    /// `n1` was fine at the first check.
    fn calm(repeated: bool) -> Self {
        let mut run = Self::with(tracker(), connected(PROD), repeated);
        assert_eq!(run.check(N1::Fine, 0), 0);
        run
    }

    fn with(tracker: AlertTracker, prod: ClusterSummary, repeated: bool) -> Self {
        let n1 = bad_node(PROD, "n1");
        Self {
            tracker,
            prod,
            n1,
            repeated,
        }
    }

    fn rule(&self) -> Suppression {
        Suppression {
            cluster: PROD.into(),
            server: self.prod.info.server.clone().unwrap(),
            kind: self.n1.kind(),
            scope: Scope::Object(self.n1.id.subject.clone()),
            reason: "planned".into(),
            who: "operator".into(),
            expires_at: at(1_000_000),
        }
    }

    /// How many notifications a check at `second` sends.
    fn check(&mut self, n1: N1, second: i64) -> usize {
        self.sent(n1, second).len()
    }

    fn sent(&mut self, n1: N1, second: i64) -> Vec<Notification> {
        let shows = matches!(n1, N1::Shown | N1::Lagging);
        let hides = matches!(n1, N1::Hidden | N1::Ending);
        let problems = |there: bool| there.then(|| self.n1.clone()).into_iter().collect();
        let mut read: TelemetrySnapshot = snapshot(PROD, problems(shows), at(second));
        let hidden: Vec<Problem> = problems(hides);
        read.hidden = hidden.into();
        let discovery = complete();
        let reading = match n1 {
            N1::Unreachable => Reading::Lost,
            _ => feed_of(&read, &discovery),
        };
        let now = [TrackerInput {
            rules: (matches!(n1, N1::Hidden | N1::Lagging).then(|| self.rule()))
                .into_iter()
                .collect(),
            ..input(&self.prod, reading)
        }];
        if self.repeated {
            let judged = self.tracker.start(&now, at(second));
            let mut other = now.clone();
            other[0].label = "renamed meanwhile".into();
            assert!(self.tracker.finish(judged, &other).is_none());
        }
        self.tracker.observe(&now, at(second))
    }

    /// A person ends the suppression: its rule is gone at the next check. `seen`: its cluster's
    /// last reading still shows what it hid.
    fn end(&mut self, seen: bool) {
        let rule = self.rule();
        let hidden: Vec<Problem> = seen.then(|| self.n1.clone()).into_iter().collect();
        self.tracker.open_again(&rule, &[], &hidden, at(630));
    }

    /// The app is closed and started again: only what is saved is left.
    fn restart(&mut self) {
        let saved = self.tracker.incidents();
        self.tracker = tracker();
        self.tracker.inbox.restore(saved);
    }

    /// How many alerts need someone.
    fn open(&self) -> usize {
        self.tracker.unacknowledged_count()
    }

    /// The newest entry that says something was raised.
    fn tag(&self) -> String {
        let newest = self.tracker.recent().next().unwrap();
        newest.notification.tag.clone()
    }

    /// The entries the Alerts view lists.
    fn listed(&self) -> usize {
        self.tracker.recent().filter(|r| !r.never_told()).count()
    }
}

const WAYS: [bool; 2] = [false, true];

#[test]
fn ending_a_suppression_opens_the_alert_at_once_and_sends_nothing() {
    for repeated in WAYS {
        for (first, last) in [(N1::Hidden, N1::Shown), (N1::Lagging, N1::Ending)] {
            let mut run = Run::told(repeated);
            assert_eq!((run.check(first, 620), run.open()), (0, 0));
            run.end(true);
            assert_eq!(run.open(), 1, "before any check");
            assert_eq!((run.check(last, 700), run.open()), (0, 1));
            assert_eq!(run.listed(), 1, "the same entry");
            assert_eq!(
                (run.check(N1::Fine, 720), run.check(N1::Fine, 1400)),
                (0, 1)
            );
        }
    }
}

#[test]
fn ended_while_unreachable_and_checked_after_the_expiry_is_silent() {
    for repeated in WAYS {
        let mut run = Run::told(repeated);
        run.check(N1::Hidden, 620);
        run.check(N1::Unreachable, 625);
        run.end(false);
        // Far past the time the rule was set to expire.
        assert_eq!(run.check(N1::Shown, 2_000_000), 0);
        assert_eq!((run.open(), run.listed()), (1, 1));
    }
}

#[test]
fn ended_and_restarted_before_the_first_check_is_silent() {
    for repeated in WAYS {
        for again in WAYS {
            // Ended before the restart, or after it and before a check could read the cluster.
            let mut run = Run::told(repeated);
            run.check(N1::Hidden, 620);
            if again {
                run.restart();
                run.check(N1::Unreachable, 625);
                run.end(false);
            } else {
                run.end(true);
                run.restart();
            }
            assert_eq!(run.check(N1::Unreachable, 640), 0);
            assert_eq!((run.check(N1::Shown, 700), run.open()), (0, 1));
            assert_eq!(run.listed(), 1);
        }
    }
}

#[test]
fn a_problem_that_outlasts_its_suppression_is_told_again_once() {
    for repeated in WAYS {
        // Expired while the app ran, or while it was closed.
        for restart in WAYS {
            // As it was left: new, snoozed, or acknowledged before or while hidden.
            for left in 0..4 {
                let mut run = Run::told(repeated);
                let tag = run.tag();
                match left {
                    1 => assert!(run.tracker.snooze(&tag, at(610), 24)),
                    2 => assert!(run.tracker.acknowledge(&tag)),
                    _ => {}
                }
                run.check(N1::Hidden, 620);
                assert!(left != 3 || run.tracker.acknowledge(&tag));
                if restart {
                    run.restart();
                }
                assert_eq!((run.check(N1::Shown, 700), run.open()), (1, 1), "{left}");
                assert_eq!((run.check(N1::Shown, 720), run.listed()), (0, 2));
                let old = run.tracker.recent().last().unwrap();
                assert!(old.acknowledged && !old.suppressed);
            }
        }
    }
}

#[test]
fn ending_a_suppression_opens_only_what_it_alone_hid() {
    let hidden = || {
        let mut run = Run::told(false);
        run.check(N1::Hidden, 620);
        run
    };
    for seen in WAYS {
        let mut run = hidden();
        let problems: Vec<Problem> = seen.then(|| run.n1.clone()).into_iter().collect();
        let rule = run.rule();
        // A second rule hides it too.
        let other = Suppression {
            reason: "another".into(),
            ..rule.clone()
        };
        run.tracker.open_again(&rule, &[other], &problems, at(630));
        assert_eq!(run.open(), 0);
        // The rule is about another object, or another server.
        for unrelated in [
            Suppression {
                scope: Scope::Object(bad_node(PROD, "n2").id.subject),
                ..rule.clone()
            },
            Suppression {
                server: "https://elsewhere".into(),
                ..rule.clone()
            },
        ] {
            run.tracker.open_again(&unrelated, &[], &problems, at(630));
            assert_eq!(run.open(), 0);
        }
        run.end(seen);
        assert_eq!(run.open(), 1);
    }
}

#[test]
fn a_problem_that_started_while_hidden_is_told_also_after_a_restart() {
    for repeated in WAYS {
        for (restart, first) in [
            (false, N1::Hidden),
            (true, N1::Hidden),
            // The suppression ended or expired before the first check.
            (true, N1::Shown),
        ] {
            let mut run = Run::calm(repeated);
            assert_eq!(run.check(N1::Hidden, 600), 0);
            assert_eq!((run.open(), run.listed()), (0, 0));
            if restart {
                run.restart();
            }
            let mut told = run.check(first, 700);
            told += run.check(N1::Shown, 720);
            assert_eq!((told, run.open(), run.listed()), (1, 1, 1));
            assert_eq!(
                run.tracker.recent().count(),
                1,
                "one entry for one incident"
            );
        }
    }
}

#[test]
fn a_problem_that_recovered_while_hidden_is_told_when_it_comes_back() {
    for repeated in WAYS {
        for restart in WAYS {
            let mut run = Run::told(repeated);
            run.check(N1::Hidden, 620);
            if restart {
                run.restart();
            }
            assert_eq!(run.check(N1::Fine, 640), 0);
            // Back at the first check after the cooldown.
            assert_eq!(run.check(N1::Shown, 1300), 1);
            assert_eq!(run.open(), 1);
        }
    }
}

#[test]
fn a_snooze_and_an_acknowledgement_stay_when_a_person_ends_the_suppression() {
    for repeated in WAYS {
        for restart in WAYS {
            let mut run = Run::told(repeated);
            let tag = run.tag();
            assert!(run.tracker.snooze(&tag, at(610), 4));
            run.check(N1::Hidden, 620);
            run.end(true);
            if restart {
                run.restart();
            }
            assert_eq!((run.check(N1::Shown, 700), run.open()), (0, 0));
            let entry = run.tracker.recent().next().unwrap();
            assert_eq!(entry.snoozed_until, Some(at(610 + 4 * 3600)));

            // Acknowledged before, or while it was hidden.
            for before in WAYS {
                let mut run = Run::told(repeated);
                let tag = run.tag();
                assert!(!before || run.tracker.acknowledge(&tag));
                run.check(N1::Hidden, 620);
                assert!(before || run.tracker.acknowledge(&tag));
                run.end(true);
                if restart {
                    run.restart();
                }
                assert_eq!((run.check(N1::Shown, 700), run.open()), (0, 0));
            }
        }
    }
}

#[test]
fn an_alert_that_waited_for_permission_is_told_once_nothing_hides_it() {
    for repeated in WAYS {
        for restart in WAYS {
            let mut run = Run::told(repeated);
            let tag = run.tag();
            run.tracker.delivered(&tag, Delivery::AwaitingPermission);
            assert_eq!(run.check(N1::Hidden, 620), 0);
            let entry = run.tracker.find(&tag).unwrap();
            assert_eq!(entry.delivery, Delivery::Suppressed, "it no longer waits");
            if restart {
                run.restart();
            }
            assert_eq!((run.check(N1::Shown, 700), run.open()), (1, 1));
            assert_eq!(run.check(N1::Shown, 720), 0);
            assert_eq!(run.listed(), 1);
        }
    }
}

#[test]
fn acknowledging_every_alert_leaves_out_the_suppressed_ones() {
    let mut run = Run::told(false);
    run.check(N1::Hidden, 620);
    let all = run.tracker.bulk_action();
    run.tracker.acknowledge_all(&all);
    run.end(true);
    run.check(N1::Shown, 700);
    assert_eq!(run.open(), 1);
}
