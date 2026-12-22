//! The rows of the table in the module documentation.

use std::sync::Arc;

use k8s_openapi::jiff::{SignedDuration, Timestamp};

use super::HiddenChange;
use crate::alerts::{AlertConfig, AlertEngine, AlertEvent, AlertKey, ClusterSnapshot, key_of};
use crate::problems::{
    Problem, ProblemId, ProblemKind, ProblemOwner, ProblemSubject, WorkloadKind,
};

fn at(minute: i64) -> Timestamp {
    Timestamp::from_second(1_000_000 + minute * 60).unwrap()
}

fn crash(pod: &str) -> Problem {
    Problem {
        id: ProblemId {
            cluster: "prod".into(),
            kind: ProblemKind::CrashLoop,
            subject: ProblemSubject::Container {
                namespace: "shop".into(),
                pod: pod.into(),
                pod_uid: Some(pod.into()),
                container: "app".into(),
            },
        },
        owner: Some(ProblemOwner::workload(WorkloadKind::Deployment, "web")),
        owner_known: true,
        configured_hold_down: None,
        affected: 0,
        reason: None,
        since: None,
        detail: None,
    }
}

/// The one alert of every [`crash`].
fn web() -> AlertKey {
    key_of(&crash("any"))
}

struct Run {
    engine: AlertEngine,
    cluster: Arc<str>,
}

impl Run {
    /// An engine with no history.
    fn new() -> Self {
        let config = AlertConfig {
            cooldown: SignedDuration::from_mins(10),
            ..AlertConfig::default()
        };
        Self {
            engine: AlertEngine::new(config),
            cluster: "prod".into(),
        }
    }

    /// One that had a first check with nothing wrong.
    fn calm() -> Self {
        let mut run = Self::new();
        assert!(run.pass(0, &[], &[]).is_empty());
        run
    }

    /// A pass that shows the pods `shown` and hides `hidden`, in a few words each: what it told,
    /// and what happened to hidden groups.
    fn pass(&mut self, minute: i64, shown: &[&str], hidden: &[&str]) -> Vec<&'static str> {
        let shown: Vec<Problem> = shown.iter().map(|pod| crash(pod)).collect();
        let hidden: Vec<Problem> = hidden.iter().map(|pod| crash(pod)).collect();
        self.observe(
            minute,
            ClusterSnapshot::Available {
                problems: &shown,
                unchecked: &[],
                unverified: &[],
                partial: &[],
                hidden: &hidden,
            },
        )
    }

    fn observe(&mut self, minute: i64, snapshot: ClusterSnapshot<'_>) -> Vec<&'static str> {
        let events = (self.engine)
            .observe(&self.cluster, at(minute), snapshot)
            .unwrap();
        let hidden = self.engine.take_hidden_changes("prod");
        let hidden = hidden.iter().map(|change| match change {
            HiddenChange::Hid { told: true, .. } => "hid told",
            HiddenChange::Hid { told: false, .. } => "hid untold",
            HiddenChange::Recovered(_) => "recovered",
            HiddenChange::Returned { told: true, .. } => "returned",
            HiddenChange::Returned { told: false, .. } => "returned in a summary",
        });
        let events = events.iter().map(|event| match event {
            AlertEvent::Raised(_) => "raised",
            AlertEvent::Resolved(_) => "resolved",
            _ => "other",
        });
        hidden.chain(events).collect()
    }
}

const NOTHING: [&str; 0] = [];

#[test]
fn a_told_group_is_open_again_and_its_recovery_is_told() {
    let mut run = Run::calm();
    assert_eq!(run.pass(1, &["a", "b"], &[]), ["raised"]);
    assert_eq!(run.pass(2, &[], &["a", "b"]), ["hid told"]);
    assert!(run.engine.open("prod").is_empty());
    // However long it was hidden.
    assert_eq!(run.pass(5000, &[], &["a", "b"]), NOTHING);
    assert_eq!(run.pass(5001, &["a", "b"], &[]), ["returned"]);
    assert_eq!(run.engine.open("prod")[0].affected, 2);
    assert_eq!(run.pass(5002, &[], &[]), NOTHING);
    assert_eq!(run.pass(5012, &[], &[]), ["resolved"]);
}

#[test]
fn ending_one_of_two_suppressions_of_a_group_opens_it_and_another_pod_raises_it() {
    let mut run = Run::calm();
    run.pass(1, &["a", "b"], &[]);
    run.pass(2, &[], &["a", "b"]);
    assert_eq!(run.pass(3, &["a"], &["b"]), ["returned"]);

    let mut run = Run::calm();
    run.pass(1, &["a"], &[]);
    run.pass(2, &[], &["a"]);
    assert_eq!(run.pass(3, &["b"], &["a"]), ["raised"]);
}

#[test]
fn a_group_that_was_not_told_is_raised() {
    // It started while hidden.
    let mut run = Run::calm();
    assert_eq!(run.pass(1, &[], &["a"]), ["hid untold"]);
    assert_eq!(run.pass(2, &["a"], &[]), ["raised"]);
    // It was there at the first check, hidden or not.
    let mut run = Run::new();
    assert_eq!(run.pass(0, &[], &["a"]), ["hid untold"]);
    assert_eq!(run.pass(1, &["a"], &[]), ["raised"]);
    let mut run = Run::new();
    assert_eq!(run.pass(0, &["a"], &[]), NOTHING);
    assert_eq!(run.pass(1, &[], &["a"]), ["hid untold"]);
    assert_eq!(run.pass(2, &["a"], &[]), ["raised"]);
}

#[test]
fn a_group_that_recovered_while_hidden_is_over() {
    let mut run = Run::calm();
    run.pass(1, &["a"], &[]);
    run.pass(2, &[], &["a"]);
    // A crash loop between two restarts: the same occurrence.
    assert_eq!(run.pass(3, &[], &[]), NOTHING);
    assert_eq!(run.pass(4, &["a"], &[]), ["returned"]);

    run.pass(5, &[], &["a"]);
    assert_eq!(run.pass(6, &[], &[]), NOTHING);
    assert_eq!(run.pass(16, &[], &[]), ["recovered"]);
    assert_eq!(run.pass(17, &["a"], &[]), ["raised"]);

    // Also when it is back at the check that ends the cooldown.
    run.pass(18, &[], &["a"]);
    assert_eq!(run.pass(19, &[], &[]), NOTHING);
    assert_eq!(run.pass(40, &["a"], &[]), ["recovered", "raised"]);
}

#[test]
fn a_group_hidden_while_the_cluster_was_away_answers_from_the_first_check() {
    let mut run = Run::calm();
    run.pass(1, &["a"], &[]);
    run.pass(2, &[], &["a"]);
    for minute in 3..60 {
        run.observe(minute, ClusterSnapshot::Unavailable);
    }
    let back = run.pass(60, &["a"], &[]);
    assert!(
        back.contains(&"returned") && !back.contains(&"raised"),
        "{back:?}"
    );
}

#[test]
fn what_the_inbox_lists_answers_as_before_a_restart() {
    let recalled = |told| {
        let mut run = Run::new();
        let cluster = Arc::clone(&run.cluster);
        run.engine.recall(&cluster, at(0), [(&web(), told)]);
        run
    };
    // Nothing hides it any more at the first check.
    assert_eq!(recalled(true).pass(0, &["a"], &[]), ["returned"]);
    assert_eq!(recalled(false).pass(0, &["a"], &[]), ["raised"]);
    // It is still hidden then.
    for (told, answer) in [(true, "returned"), (false, "raised")] {
        let mut run = recalled(told);
        assert_eq!(run.pass(0, &[], &["a"]), NOTHING);
        assert_eq!(run.pass(1, &["a"], &[]), [answer]);
    }
    // It recovered meanwhile.
    let mut run = recalled(true);
    assert_eq!(run.pass(0, &[], &[]), NOTHING);
    assert_eq!(run.pass(10, &[], &[]), ["recovered"]);
    // The others of a first check are still what was there before.
    let mut run = Run::new();
    assert_eq!(run.pass(0, &["a"], &[]), NOTHING);
}

#[test]
fn a_hold_down_goes_on_while_hidden() {
    let pending = || Problem {
        configured_hold_down: Some(SignedDuration::from_mins(5)),
        ..crash("a")
    };
    assert!(pending().hold_down().is_some());
    let mut run = Run::calm();
    let mut pass = |minute, hidden: bool| {
        let one = [pending()];
        let (problems, hidden): (&[Problem], &[Problem]) =
            if hidden { (&[], &one) } else { (&one, &[]) };
        run.observe(
            minute,
            ClusterSnapshot::Available {
                problems,
                unchecked: &[],
                unverified: &[],
                partial: &[],
                hidden,
            },
        )
    };
    assert_eq!(pass(1, true), NOTHING, "not listed yet");
    assert_eq!(pass(4, false), NOTHING);
    assert_eq!(pass(6, false), ["raised"], "five minutes in all");
}
