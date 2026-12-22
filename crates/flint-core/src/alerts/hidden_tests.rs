//! The rows of the table in the module documentation.

use std::sync::Arc;

use k8s_openapi::jiff::{SignedDuration, Timestamp};

use super::HiddenChange;
use crate::alerts::{
    AlertConfig, AlertEngine, AlertEvent, AlertKey, ClusterSnapshot, MAX_TRACKED_PER_CLUSTER,
    key_of,
};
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

/// The engine, with the inbox's mark on the entry of [`web`].
struct Run {
    engine: AlertEngine,
    cluster: Arc<str>,
    /// It is marked suppressed, and whether it had an alert of its own.
    marked: Option<bool>,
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
            marked: None,
        }
    }

    /// A person ends every suppression, and Flint sees what they hid: the inbox clears the mark of an alert that was told.
    fn end(&mut self) {
        if self.marked == Some(true) {
            self.engine.open_again("prod", &web());
            self.marked = None;
        }
    }

    /// The app is started again. Only the mark is left.
    fn restart(&mut self) {
        let marked = self.marked;
        *self = Self::new();
        self.marked = marked;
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
        if !matches!(snapshot, ClusterSnapshot::Unavailable) {
            let key = web();
            let marked = self.marked.map(|told| (&key, told));
            self.engine.recall(&self.cluster, at(minute), marked);
        }
        let events = (self.engine)
            .observe(&self.cluster, at(minute), snapshot)
            .unwrap();
        let hidden = self.engine.take_hidden_changes("prod");
        for change in &hidden {
            self.marked = match change {
                HiddenChange::Hid { told, .. } => Some(*told),
                HiddenChange::Recovered(_) | HiddenChange::Summarised(_) => None,
            };
        }
        if events.iter().any(|e| matches!(e, AlertEvent::Raised(_))) {
            self.marked = None;
        }
        let hidden = hidden.iter().map(|change| match change {
            HiddenChange::Hid { told: true, .. } => "hid told",
            HiddenChange::Hid { told: false, .. } => "hid untold",
            HiddenChange::Recovered(_) => "recovered",
            HiddenChange::Summarised(_) => "summarised",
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
fn a_told_group_goes_on_in_silence_once_a_person_ends_its_suppression() {
    let mut run = Run::calm();
    assert_eq!(run.pass(1, &["a", "b"], &[]), ["raised"]);
    assert_eq!(run.pass(2, &[], &["a", "b"]), ["hid told"]);
    assert!(run.engine.open("prod").is_empty());
    // However long it was hidden.
    assert_eq!(run.pass(5000, &[], &["a", "b"]), NOTHING);
    run.end();
    assert_eq!(run.pass(5001, &["a", "b"], &[]), NOTHING);
    assert_eq!(run.engine.open("prod")[0].affected, 2);
    assert_eq!(run.pass(5002, &[], &[]), NOTHING);
    assert_eq!(run.pass(5012, &[], &[]), ["resolved"]);

    // Gone by the first check after that: its recovery is told all the same.
    let mut run = Run::calm();
    run.pass(1, &["a"], &[]);
    run.pass(2, &[], &["a"]);
    run.end();
    assert_eq!(run.pass(3, &[], &[]), NOTHING);
    assert_eq!(run.pass(13, &[], &[]), ["resolved"]);

    // Another suppression hides it after all, and then expires.
    let mut run = Run::calm();
    run.pass(1, &["a"], &[]);
    run.pass(2, &[], &["a"]);
    run.end();
    assert_eq!(run.pass(3, &[], &["a"]), ["hid told"]);
    assert_eq!(run.pass(4, &["a"], &[]), ["raised"]);
}

#[test]
fn a_problem_still_there_when_its_suppression_expires_is_raised() {
    let mut run = Run::calm();
    run.pass(1, &["a"], &[]);
    run.pass(2, &[], &["a"]);
    assert_eq!(run.pass(100, &["a"], &[]), ["raised"]);
    assert_eq!(run.pass(101, &["a"], &[]), NOTHING, "once");
}

#[test]
fn ending_one_of_two_suppressions_of_a_group_is_silent_and_a_new_pod_raises_it() {
    let mut run = Run::calm();
    run.pass(1, &["a", "b"], &[]);
    run.pass(2, &[], &["a", "b"]);
    run.end();
    assert_eq!(run.pass(3, &["a"], &["b"]), NOTHING);

    let mut run = Run::calm();
    run.pass(1, &["a"], &[]);
    run.pass(2, &[], &["a"]);
    assert_eq!(run.pass(3, &["b"], &["a"]), ["raised"]);
}

/// A check that cannot read its kind says nothing of a hidden group.
#[test]
fn ending_one_of_two_suppressions_is_silent_also_after_a_check_of_other_kinds() {
    let node = Problem {
        id: ProblemId {
            cluster: "prod".into(),
            kind: ProblemKind::NodeNotReady,
            subject: ProblemSubject::Node {
                name: "n1".into(),
                uid: None,
            },
        },
        owner: None,
        ..crash("any")
    };
    let mut run = Run::calm();
    run.pass(1, &["a", "b"], &[]);
    run.pass(2, &[], &["a", "b"]);
    let marked = run.marked;
    run.observe(
        3,
        ClusterSnapshot::Available {
            problems: &[],
            unchecked: &[ProblemKind::CrashLoop],
            unverified: &[],
            partial: &[],
            hidden: std::slice::from_ref(&node),
        },
    );
    // The mark follows one alert only, and the node has its own.
    run.marked = marked;
    run.end();
    assert_eq!(run.pass(4, &["a"], &["b"]), NOTHING);
}

#[test]
fn what_shows_beside_a_hidden_pod_keeps_its_own_cooldown() {
    let mut run = Run::calm();
    run.pass(1, &["a", "b"], &[]);
    assert_eq!(run.pass(2, &["b"], &["a"]), NOTHING);
    // It is fine for a check, or for a few.
    for minute in [3, 5, 6, 9] {
        let shown: &[&str] = if minute == 5 { &["b"] } else { &[] };
        assert_eq!(run.pass(minute, shown, &["a"]), NOTHING, "{minute}");
    }
    assert_eq!(
        run.pass(10, &["b"], &["a"]),
        NOTHING,
        "back within the cooldown"
    );
    // Fine for the whole cooldown: that is told, and what is left is only hidden.
    assert_eq!(run.pass(11, &[], &["a"]), NOTHING);
    assert_eq!(run.pass(21, &[], &["a"]), ["hid untold", "resolved"]);

    // Suppressed as well: all of it is hidden at once.
    let mut run = Run::calm();
    run.pass(1, &["a", "b"], &[]);
    run.pass(2, &["b"], &["a"]);
    assert_eq!(run.pass(3, &[], &["a", "b"]), ["hid told"]);
}

/// The hidden pod recovers for a check, and fails again as the other one does the opposite.
#[test]
fn what_showed_beside_a_hidden_pod_keeps_its_cooldown_when_they_take_turns() {
    let mut run = Run::calm();
    run.pass(1, &["a", "b"], &[]);
    assert_eq!(run.pass(2, &["b"], &["a"]), NOTHING);
    assert_eq!(run.pass(3, &["b"], &[]), NOTHING);
    assert_eq!(run.pass(4, &[], &["a"]), NOTHING);
    assert_eq!(
        run.pass(5, &["b"], &["a"]),
        NOTHING,
        "back within the cooldown"
    );
    // Suppressed as well after that: all of it is hidden at once.
    assert_eq!(run.pass(6, &["b"], &[]), NOTHING);
    assert_eq!(run.pass(7, &[], &["b"]), ["hid told"]);
}

/// More marks than hidden groups are followed: each is still told once it shows.
#[test]
fn no_mark_is_dropped_after_a_restart_however_many_there_are() {
    let count = MAX_TRACKED_PER_CLUSTER + 1;
    let problems: Vec<Problem> = (0..count)
        .map(|n| Problem {
            owner: Some(ProblemOwner::workload(
                WorkloadKind::Deployment,
                &format!("d{n}"),
            )),
            ..crash(&format!("p{n}"))
        })
        .collect();
    let keys: Vec<AlertKey> = problems.iter().map(key_of).collect();
    let mut run = Run::new();
    let cluster = Arc::clone(&run.cluster);
    let marks = keys.iter().map(|key| (key, true));
    run.engine.recall(&cluster, at(0), marks);
    let words = run.observe(0, ClusterSnapshot::complete(&problems));
    let due = words
        .iter()
        .filter(|word| ["raised", "summarised"].contains(*word));
    assert_eq!(due.count(), count);
}

/// The inbox can lose an entry, to its bounds or to another process.
#[test]
fn a_group_whose_mark_is_gone_is_told_and_not_taken_as_ended() {
    let mut run = Run::calm();
    run.pass(1, &["a"], &[]);
    run.pass(2, &[], &["a"]);
    run.marked = None;
    assert_eq!(run.pass(3, &["a"], &[]), ["raised"]);
}

#[test]
fn a_group_due_past_the_burst_limit_is_counted_in_a_summary() {
    let config = AlertConfig {
        burst_limit: 1,
        ..AlertConfig::default()
    };
    let mut engine = AlertEngine::new(config);
    let cluster: Arc<str> = "prod".into();
    let two = ["web", "api"].map(|owner| Problem {
        owner: Some(ProblemOwner::workload(WorkloadKind::Deployment, owner)),
        ..crash(owner)
    });
    let mut pass = |minute, problems: &[Problem], hidden: &[Problem]| {
        let snapshot = ClusterSnapshot::Available {
            problems,
            unchecked: &[],
            unverified: &[],
            partial: &[],
            hidden,
        };
        let events = engine.observe(&cluster, at(minute), snapshot).unwrap();
        (engine.take_hidden_changes("prod"), events)
    };
    pass(0, &[], &[]);
    assert_eq!(pass(1, &[], &two).0.len(), 2);
    let (changes, events) = pass(2, &two, &[]);
    assert!(
        matches!(changes[..], [HiddenChange::Summarised(_)]),
        "{changes:?}"
    );
    let raised = events.iter().filter(|e| matches!(e, AlertEvent::Raised(_)));
    assert_eq!(raised.count(), 1);
    let summary = events
        .iter()
        .any(|e| matches!(e, AlertEvent::Summary(s) if s.new == 1));
    assert!(summary, "{events:?}");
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
    run.end();
    assert_eq!(run.pass(4, &["a"], &[]), NOTHING);

    run.pass(5, &[], &["a"]);
    assert_eq!(run.pass(6, &[], &[]), NOTHING);
    assert_eq!(run.pass(16, &[], &[]), ["recovered"]);
    run.end();
    assert_eq!(run.pass(17, &["a"], &[]), ["raised"]);

    // Also when it is back at the check that ends the cooldown.
    run.pass(18, &[], &["a"]);
    assert_eq!(run.pass(19, &[], &[]), NOTHING);
    assert_eq!(run.pass(40, &["a"], &[]), ["recovered", "raised"]);
}

#[test]
fn how_it_ended_counts_and_not_when_it_is_checked() {
    for (by_person, answer) in [(true, None), (false, Some("raised"))] {
        for restart in [false, true] {
            let mut run = Run::calm();
            run.pass(1, &["a"], &[]);
            run.pass(2, &[], &["a"]);
            if by_person {
                run.end();
            }
            run.observe(3, ClusterSnapshot::Unavailable);
            if restart {
                run.restart();
            }
            // Long after any expiry.
            for minute in 4..60 {
                run.observe(minute, ClusterSnapshot::Unavailable);
            }
            let first = run.pass(60, &["a"], &[]);
            let told = first.into_iter().find(|word| *word == "raised");
            assert_eq!(told, answer, "by a person: {by_person}, restart: {restart}");
            assert_eq!(run.pass(61, &["a"], &[]), NOTHING);
        }
    }
}

#[test]
fn what_the_inbox_marks_answers_as_before_a_restart() {
    let mut untold = Run::calm();
    untold.pass(1, &[], &["a"]);
    untold.end();
    untold.restart();
    assert_eq!(untold.pass(2, &["a"], &[]), ["raised"]);
    // Still hidden after it, and then ended by a person or expired.
    for (by_person, answer) in [(true, &[][..]), (false, &["raised"])] {
        let mut run = Run::calm();
        run.pass(1, &["a"], &[]);
        run.pass(2, &[], &["a"]);
        run.restart();
        assert_eq!(run.pass(3, &[], &["a"]), NOTHING);
        if by_person {
            run.end();
        }
        assert_eq!(run.pass(4, &["a"], &[]), answer);
    }
    // It recovered meanwhile.
    let mut run = Run::calm();
    run.pass(1, &["a"], &[]);
    run.pass(2, &[], &["a"]);
    run.restart();
    assert_eq!(run.pass(3, &[], &[]), NOTHING);
    assert_eq!(run.pass(13, &[], &[]), ["recovered"]);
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
