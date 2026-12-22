//! What ending a suppression, or letting it expire, tells.

use std::sync::Arc;

use k8s_openapi::jiff::{SignedDuration, Timestamp};

use crate::alerts::{
    AlertConfig, AlertEngine, AlertEvent, AlertKey, ClusterSnapshot, OpenAlertState, key_of,
};
use crate::problems::{
    Problem, ProblemId, ProblemKind, ProblemOwner, ProblemSubject, WorkloadKind,
};

fn at(minute: i64) -> Timestamp {
    Timestamp::from_second(1_000_000 + minute * 60).unwrap()
}

/// The suppressions below last until then.
const EXPIRY: i64 = 100;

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

struct Run {
    engine: AlertEngine,
    cluster: Arc<str>,
}

impl Run {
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

    /// A pass that shows `shown` and hides `hidden`: how many alerts it raised and resolved, and
    /// how many groups came back without one.
    fn pass(&mut self, minute: i64, shown: &[&str], hidden: &[&str]) -> (usize, usize, usize) {
        let shown: Vec<Problem> = shown.iter().map(|pod| crash(pod)).collect();
        let hidden: Vec<Problem> = hidden.iter().map(|pod| crash(pod)).collect();
        // One alert stands for the Deployment: it is suppressed only when no pod of it shows.
        let keys: Vec<AlertKey> = (shown.is_empty() && !hidden.is_empty())
            .then(|| key_of(&crash("any")))
            .into_iter()
            .collect();
        let hidden = hidden.iter().map(|problem| (problem, at(EXPIRY)));
        self.engine
            .suppress(&self.cluster, at(minute), &keys, hidden);
        let snapshot = ClusterSnapshot::Available {
            problems: &shown,
            unchecked: &[],
            unverified: &[],
            partial: &[],
        };
        let events = self
            .engine
            .observe(&self.cluster, at(minute), snapshot)
            .unwrap();
        let count = |wanted: fn(&AlertEvent) -> bool| events.iter().filter(|e| wanted(e)).count();
        (
            count(|e| matches!(e, AlertEvent::Raised(_))),
            count(|e| matches!(e, AlertEvent::Resolved(_))),
            self.engine.take_returned("prod").len(),
        )
    }
}

const NOTHING: (usize, usize, usize) = (0, 0, 0);
const RAISED: (usize, usize, usize) = (1, 0, 0);
const RETURNED: (usize, usize, usize) = (0, 0, 1);

#[test]
fn a_told_problem_comes_back_untold_and_its_recovery_is_still_reported() {
    let mut run = Run::new();
    assert_eq!(run.pass(0, &[], &[]), NOTHING);
    assert_eq!(run.pass(1, &["a", "b"], &[]), RAISED);
    assert_eq!(run.pass(2, &[], &["a", "b"]), NOTHING);
    assert!(run.engine.open("prod").is_empty());
    assert_eq!(run.pass(3, &["a", "b"], &[]), RETURNED);
    let open = run.engine.open("prod");
    assert_eq!((open.len(), open[0].affected), (1, 2));
    assert_eq!(open[0].state, OpenAlertState::Open);
    assert_eq!(run.pass(4, &["a", "b"], &[]), NOTHING);
    assert_eq!(run.pass(5, &[], &[]), NOTHING);
    assert_eq!(run.pass(15, &[], &[]), (0, 1, 0));
}

#[test]
fn a_problem_still_there_when_its_suppression_expires_is_raised() {
    let mut run = Run::new();
    run.pass(0, &[], &[]);
    run.pass(1, &["a"], &[]);
    run.pass(2, &[], &["a"]);
    assert_eq!(run.pass(EXPIRY, &["a"], &[]), RAISED);
}

#[test]
fn a_problem_that_started_while_hidden_is_raised() {
    let mut run = Run::new();
    run.pass(0, &[], &[]);
    assert_eq!(run.pass(1, &[], &["a"]), NOTHING);
    assert_eq!(run.pass(2, &["a"], &[]), RAISED);

    // So is another pod of a Deployment one of whose pods is hidden.
    let mut run = Run::new();
    run.pass(0, &[], &[]);
    run.pass(1, &["a"], &[]);
    run.pass(2, &[], &["a"]);
    assert_eq!(run.pass(3, &["b"], &["a"]), RAISED);
}

#[test]
fn ending_one_of_two_suppressions_of_a_group_brings_it_back() {
    let mut run = Run::new();
    run.pass(0, &[], &[]);
    run.pass(1, &["a", "b"], &[]);
    run.pass(2, &[], &["a", "b"]);
    assert_eq!(run.pass(3, &["a"], &["b"]), RETURNED);
    assert_eq!(run.pass(4, &["a", "b"], &[]), NOTHING);
}

#[test]
fn a_problem_hidden_at_the_first_check_was_there_before() {
    let mut run = Run::new();
    assert_eq!(run.pass(0, &[], &["a"]), NOTHING);
    assert_eq!(run.pass(1, &["a"], &[]), RETURNED);
    // As with every problem of the first check, nothing was told, so no recovery is either.
    assert_eq!(run.pass(2, &[], &[]), NOTHING);
    assert_eq!(run.pass(20, &[], &[]), NOTHING);
    assert_eq!(run.pass(21, &["a"], &[]), RAISED);
}

#[test]
fn one_that_recovered_while_hidden_is_raised_when_it_fails_again() {
    let mut run = Run::new();
    run.pass(0, &[], &[]);
    run.pass(1, &["a"], &[]);
    run.pass(2, &[], &["a"]);
    // A crash loop between two restarts: the same problem.
    assert_eq!(run.pass(3, &[], &[]), NOTHING);
    assert_eq!(run.pass(4, &["a"], &[]), RETURNED);

    run.pass(5, &[], &["a"]);
    assert_eq!(run.pass(6, &[], &[]), NOTHING);
    assert_eq!(run.pass(16, &[], &[]), NOTHING, "no recovery is sent");
    assert_eq!(run.pass(17, &["a"], &[]), RAISED);
}
