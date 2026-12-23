//! The rules for hidden problems as the inbox keeps them: through a dropped and repeated pass, and
//! through a restart.

use flint_core::alerts::AlertEvent;
use flint_core::handle::ClusterSummary;
use flint_core::problems::{Problem, ProblemKind, ProblemOwner, ProblemSubject, WorkloadKind};
use flint_core::suppressions::{Scope, Suppression};
use flint_core::telemetry::TelemetrySnapshot;

use super::super::tests::{
    AlertTracker, PROD, TrackerInput, at, bad_node, complete, connected, feed_of, input, raised,
    snapshot, tracker,
};
use super::super::{Delivery, MAX_INCIDENTS, Reading, RecentAlert};
use crate::notifications::Notification;

/// One cluster with the node `n1`, and the inbox that follows it.
struct Run {
    tracker: AlertTracker,
    prod: ClusterSummary,
    n1: Problem,
    /// Each pass is dropped once and read again.
    repeated: bool,
    /// When the suppressions expire.
    expiry: i64,
    /// When a person ends them.
    ends_at: i64,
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
            expiry: 1_000_000,
            ends_at: 630,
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
            expires_at: at(self.expiry),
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

    /// A person ends the suppression: its rule is gone at the next check. `seen`: its cluster can
    /// be read at that moment.
    fn end(&mut self, seen: bool) {
        let problems = [self.n1.clone()];
        let rule = self.rule();
        self.end_with(&rule, &[], seen.then_some(&problems));
    }

    fn end_with(&mut self, rule: &Suppression, others: &[Suppression], seen: Option<&[Problem]>) {
        self.tracker.end(rule, others, seen, at(self.ends_at));
    }

    /// The app is closed and started again: only what is saved is left.
    fn restart(&mut self) {
        let saved = self.tracker.incidents();
        self.tracker = tracker();
        self.tracker.inbox.restore(saved);
    }

    /// How many notifications a check at `second` sends that finds the pods `shown`, and those of
    /// `hidden` each under a rule of its own.
    fn pods(&mut self, shown: &[&Problem], hidden: &[&Problem], second: i64) -> usize {
        let own = |pods: &[&Problem]| pods.iter().map(|pod| (*pod).clone()).collect::<Vec<_>>();
        let mut read = snapshot(PROD, own(shown), at(second));
        read.hidden = own(hidden).into();
        let discovery = complete();
        let now = [TrackerInput {
            rules: hidden.iter().map(|pod| self.rule_for(pod)).collect(),
            ..input(&self.prod, feed_of(&read, &discovery))
        }];
        self.tracker.observe(&now, at(second)).len()
    }

    fn rule_for(&self, problem: &Problem) -> Suppression {
        Suppression {
            kind: problem.kind(),
            scope: Scope::Object(problem.id.subject.clone()),
            ..self.rule()
        }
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

    /// Those of them that raise a problem.
    fn raised_and_listed(&self) -> usize {
        let listed = self.tracker.recent().filter(|r| !r.never_told());
        listed
            .filter(|r| matches!(r.event, AlertEvent::Raised(_)))
            .count()
    }

    /// The entries the Alerts view lists.
    fn listed(&self) -> usize {
        self.tracker.recent().filter(|r| !r.never_told()).count()
    }
}

/// A crash loop of the pod `name` of the Deployment `owner`: one alert for each Deployment.
fn pod(name: &str, owner: &str) -> Problem {
    let mut problem = bad_node(PROD, name);
    problem.id.kind = ProblemKind::CrashLoop;
    problem.id.subject = ProblemSubject::Container {
        namespace: "shop".into(),
        pod: name.into(),
        pod_uid: None,
        container: "app".into(),
    };
    problem.owner = Some(ProblemOwner::workload(WorkloadKind::Deployment, owner));
    problem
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
fn ended_while_its_cluster_cannot_be_read_is_told_once() {
    for repeated in WAYS {
        let mut run = Run::told(repeated);
        run.check(N1::Hidden, 620);
        run.check(N1::Unreachable, 625);
        run.end(false);
        assert_eq!(run.open(), 0, "it stays marked");
        // Also far past the time the rule was set to expire.
        assert_eq!((run.check(N1::Shown, 2_000_000), run.open()), (1, 1));
        assert_eq!((run.check(N1::Shown, 2_000_020), run.listed()), (0, 2));
    }
}

#[test]
fn ended_before_the_first_check_after_a_restart_is_told_once() {
    for repeated in WAYS {
        for seen in WAYS {
            // Seen before the restart, or after it and before a check could read the cluster.
            let mut run = Run::told(repeated);
            run.check(N1::Hidden, 620);
            if seen {
                run.end(true);
                run.restart();
            } else {
                run.restart();
                run.check(N1::Unreachable, 625);
                run.end(false);
            }
            assert_eq!(run.check(N1::Unreachable, 640), 0);
            let told = usize::from(!seen);
            assert_eq!((run.check(N1::Shown, 700), run.open()), (told, 1));
            assert_eq!((run.check(N1::Shown, 720), run.listed()), (0, 1 + told));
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
fn ending_a_suppression_opens_only_what_it_is_seen_to_hide_alone() {
    let mut run = Run::told(false);
    run.check(N1::Hidden, 620);
    let (rule, n1) = (run.rule(), [run.n1.clone()]);
    // A second rule hides it too.
    let other = Suppression {
        reason: "another".into(),
        ..rule.clone()
    };
    run.end_with(&rule, &[other], Some(&n1));
    // The rule is about another object, or a server the context no longer points at.
    let n2 = Suppression {
        scope: Scope::Object(bad_node(PROD, "n2").id.subject),
        ..rule.clone()
    };
    run.end_with(&n2, &[], Some(&n1));
    let elsewhere = Suppression {
        server: "https://elsewhere".into(),
        ..rule.clone()
    };
    run.end_with(&elsewhere, &[], Some(&n1));
    // Its problem is not among those seen, or the cluster could not be read.
    run.end_with(&rule, &[], Some(&[]));
    run.end_with(&rule, &[], None);
    assert_eq!(run.open(), 0);
    run.end(true);
    assert_eq!(run.open(), 1);
}

/// Rule A about a pod of one Deployment never touches the alert of another, which rule B hides.
#[test]
fn ending_one_rule_leaves_the_alert_another_one_hides() {
    let (a, b) = (pod("web-1", "web"), pod("api-1", "api"));
    for seen in WAYS {
        let mut run = Run::calm(false);
        let (rule_a, rule_b) = (run.rule_for(&a), run.rule_for(&b));
        assert_eq!(run.pods(&[&a, &b], &[], 600), 2);
        run.pods(&[], &[&a, &b], 620);
        let problems = [a.clone(), b.clone()];
        run.end_with(&rule_a, &[rule_b], seen.then_some(&problems));
        let marked = run.tracker.recent().filter(|r| r.suppressed).count();
        assert_eq!(marked, if seen { 1 } else { 2 });
        // Rule B expires before the next check: its alert is told, and not lost.
        assert_eq!(run.pods(&[&a, &b], &[], 700), marked);
        assert_eq!(run.pods(&[&a, &b], &[], 720), 0);
        assert_eq!(run.open(), 2);
    }
}

#[test]
fn a_pod_back_after_one_check_beside_a_hidden_one_changes_nothing() {
    let (a, b) = (pod("web-1", "web"), pod("web-2", "web"));
    for snoozed in WAYS {
        let mut run = Run::calm(false);
        assert_eq!(run.pods(&[&a, &b], &[], 600), 1);
        run.pods(&[&b], &[&a], 620);
        let tag = run.tag();
        let kept = if snoozed {
            run.tracker.snooze(&tag, at(625), 4)
        } else {
            run.tracker.acknowledge(&tag)
        };
        assert!(kept);
        assert_eq!(run.pods(&[], &[&a], 640), 0);
        assert_eq!(run.pods(&[&b], &[&a], 660), 0, "it is the same alert");
        let entry = run.tracker.find(&tag).unwrap();
        assert_eq!(
            (entry.snoozed_until.is_some(), entry.acknowledged),
            (snoozed, !snoozed)
        );
        assert_eq!((run.listed(), run.open()), (1, 0));
    }
}

#[test]
fn another_pod_failing_while_a_rule_is_in_force_is_told() {
    let (a, b) = (pod("web-1", "web"), pod("web-2", "web"));
    let mut run = Run::calm(false);
    assert_eq!(run.pods(&[&a], &[], 600), 1);
    assert_eq!(run.pods(&[], &[&a], 620), 0);
    assert_eq!((run.pods(&[&b], &[&a], 640), run.open()), (1, 1));
}

/// An entry of an earlier run says nothing of a failure that started while hidden in this one.
#[test]
fn an_older_entry_does_not_stand_for_a_new_failure() {
    for repeated in WAYS {
        let mut run = Run::told(repeated);
        run.restart();
        run.check(N1::Fine, 700);
        assert_eq!(run.check(N1::Hidden, 2000), 1, "the older one recovered");
        assert_eq!(run.open(), 0);
        run.end(true);
        assert_eq!((run.check(N1::Shown, 2020), run.open()), (1, 1));
        assert_eq!(run.check(N1::Shown, 2040), 0);
    }
}

#[test]
fn a_problem_with_no_alert_of_its_own_is_told_however_its_suppression_ends() {
    for by_person in WAYS {
        // It started while hidden, was hidden at the first check, or showed at the first check.
        for start in 0..3 {
            let mut run = Run::with(tracker(), connected(PROD), false);
            let first = [N1::Fine, N1::Hidden, N1::Shown][start];
            assert_eq!(run.check(first, 0), 0, "{start}");
            assert_eq!(run.check(N1::Hidden, 600), 0);
            if by_person {
                run.end(true);
            }
            assert_eq!((run.check(N1::Shown, 700), run.open()), (1, 1), "{start}");
            assert_eq!(run.check(N1::Shown, 720), 0);
        }
    }
}

#[test]
fn many_hidden_problems_due_at_once_are_all_open_and_the_rest_in_a_summary() {
    let pods: Vec<Problem> = (0..7)
        .map(|n| pod(&format!("p{n}"), &format!("d{n}")))
        .collect();
    let pods: Vec<&Problem> = pods.iter().collect();
    let mut run = Run::calm(false);
    run.pods(&[], &pods, 600);
    let sent = run.pods(&pods, &[], 700);
    assert!(sent < pods.len(), "{sent}");
    let raised = |r: &&RecentAlert| matches!(r.event, AlertEvent::Raised(_));
    let open = run
        .tracker
        .recent()
        .filter(raised)
        .filter(|r| !r.suppressed && !r.acknowledged);
    assert_eq!(open.count(), pods.len());
}

/// Told, left alone, and due again at once when their suppressions expire: more than are told one
/// by one.
#[test]
fn an_alert_only_a_summary_tells_again_is_open_as_a_new_one() {
    let pods: Vec<Problem> = (0..7)
        .map(|n| pod(&format!("p{n}"), &format!("d{n}")))
        .collect();
    let pods: Vec<&Problem> = pods.iter().collect();
    for snoozed in WAYS {
        let mut run = Run::calm(false);
        // Two at a time, so each has its own alert.
        for (n, second) in (1..=pods.len()).zip((600..).step_by(1000)) {
            assert_eq!(run.pods(&pods[..n], &[], second), 1);
        }
        let tags: Vec<String> = run
            .tracker
            .recent()
            .map(|r| r.notification.tag.clone())
            .collect();
        for tag in &tags {
            assert!(if snoozed {
                run.tracker.snooze(tag, at(8000), 24)
            } else {
                run.tracker.acknowledge(tag)
            });
        }
        run.pods(&[], &pods, 8000);
        assert!(
            run.pods(&pods, &[], 9000) < pods.len(),
            "some only in a summary"
        );
        let mut open: Vec<_> = run
            .tracker
            .recent()
            .filter(|r| !r.suppressed && !r.acknowledged && r.snoozed_until.is_none())
            .filter_map(|r| match &r.event {
                AlertEvent::Raised(alert) => Some(alert.key.clone()),
                _ => None,
            })
            .collect();
        open.sort();
        open.dedup();
        assert_eq!(open.len(), pods.len(), "snoozed: {snoozed}");
    }
}

/// It recovers and fails again at one check, and the file lists what is of one instant by id.
#[test]
fn a_problem_that_recurs_while_hidden_is_told_once_and_not_after_every_restart() {
    let mut run = Run::told(false);
    run.check(N1::Hidden, 620);
    run.check(N1::Fine, 640);
    assert_eq!(run.check(N1::Hidden, 1300), 0);
    let recent = &mut run.tracker.inbox.recent;
    let last = recent.len() - 1;
    assert_eq!(recent[last].at, recent[last - 1].at);
    recent.swap(last, last - 1);
    run.restart();
    assert_eq!((run.check(N1::Shown, 1400), run.open()), (1, 1));
    run.restart();
    assert_eq!((run.check(N1::Shown, 1500), run.open()), (0, 1));
}

#[test]
fn an_inbox_full_of_suppressed_entries_changes_none_of_them_for_a_new_one() {
    let mut run = Run::told(false);
    let of = [input(&run.prod, Reading::Lost)];
    let first = run.tracker.recent().next().unwrap().event.clone();
    while run.tracker.recent().count() < MAX_INCIDENTS {
        run.tracker.record(first.clone(), &of[0], at(610));
    }
    for entry in &mut run.tracker.inbox.recent {
        (entry.suppressed, entry.delivery) = (true, Delivery::Accepted);
    }
    let web = pod("web-1", "web");
    run.pods(&[], &[&web], 620);
    let told = run
        .tracker
        .recent()
        .filter(|r| r.delivery == Delivery::Accepted);
    assert_eq!(told.count(), MAX_INCIDENTS);

    // One that is told is listed all the same.
    let db = pod("db-1", "db");
    assert_eq!(run.pods(&[&db], &[&web], 640), 1);
    let newest = run.tracker.recent().next().unwrap();
    assert_eq!((newest.at, newest.suppressed), (at(640), false));
}

/// The inbox drops an entry of that age with its mark, so the problem gets a new one.
#[test]
fn ending_a_suppression_past_the_age_limit_never_loses_the_alert() {
    const LATER: i64 = 600 + 40 * 86_400;
    let mut run = Run::told(false);
    (run.expiry, run.ends_at) = (LATER + 1000, LATER + 10);
    run.check(N1::Hidden, 620);
    assert_eq!(run.check(N1::Hidden, LATER), 0);
    run.end(true);
    assert_eq!((run.check(N1::Shown, LATER + 20), run.open()), (1, 1));
    assert_eq!((run.check(N1::Shown, LATER + 40), run.open()), (0, 1));

    // Also where only a summary tells it.
    let pods: Vec<Problem> = (0..7)
        .map(|n| pod(&format!("p{n}"), &format!("d{n}")))
        .collect();
    let pods: Vec<&Problem> = pods.iter().collect();
    let mut run = Run::calm(false);
    run.expiry = LATER + 10;
    run.pods(&[], &pods, 600);
    run.pods(&[], &pods, LATER);
    run.pods(&pods, &[], LATER + 20);
    run.pods(&pods, &[], LATER + 40);
    assert_eq!(run.raised_and_listed(), pods.len());
}

#[test]
fn an_alert_only_a_summary_told_stays_listed_once_acknowledged() {
    let pods: Vec<Problem> = (0..7)
        .map(|n| pod(&format!("p{n}"), &format!("d{n}")))
        .collect();
    let pods: Vec<&Problem> = pods.iter().collect();
    let mut run = Run::calm(false);
    run.pods(&[], &pods, 600);
    run.pods(&pods, &[], 700);
    let held_back = |r: &&RecentAlert| r.delivery == Delivery::Suppressed;
    assert_eq!(
        run.tracker.recent().filter(held_back).count(),
        0,
        "it says why"
    );
    let all = run.tracker.bulk_action_on_all();
    run.tracker.acknowledge_all(&all);
    assert_eq!(run.raised_and_listed(), pods.len());
}

#[test]
fn a_suppressed_entry_is_kept_past_the_bounds_of_the_inbox() {
    const LATER: i64 = 600 + 40 * 86_400;
    for restart in WAYS {
        let mut run = Run::told(false);
        run.expiry = LATER + 10;
        run.check(N1::Hidden, 620);
        assert_eq!(run.check(N1::Hidden, LATER), 0);
        if restart {
            run.restart();
            assert_eq!(run.check(N1::Hidden, LATER + 5), 0);
        }
        assert_eq!(run.tracker.recent().filter(|r| r.suppressed).count(), 1);
        assert_eq!((run.check(N1::Shown, LATER + 20), run.open()), (1, 1));
    }
    // Nor does a full inbox drop it.
    let mut run = Run::told(false);
    run.check(N1::Hidden, 620);
    let tag = run.tag();
    let of = [input(&run.prod, Reading::Lost)];
    for _ in 0..MAX_INCIDENTS {
        let event = AlertEvent::ClusterAvailable {
            cluster: PROD.into(),
        };
        run.tracker.record(event, &of[0], at(630));
    }
    assert!(run.tracker.find(&tag).is_some());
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
    let all = run.tracker.bulk_action_on_all();
    run.tracker.acknowledge_all(&all);
    run.end(true);
    run.check(N1::Shown, 700);
    assert_eq!(run.open(), 1);
}
