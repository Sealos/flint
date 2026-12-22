use std::cell::RefCell;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;

/// A step's work: its cluster, and how its write ends, with how its wait ends if it leaves one.
type Work = (String, Result<Option<FleetStatus>, WriteError>);

fn step(cluster: &str, dropped: bool, outcome: Result<(), WriteError>) -> Step<Work> {
    Step {
        cluster: cluster.to_owned(),
        dropped,
        blocked: false,
        work: (cluster.to_owned(), outcome.map(|()| None)),
    }
}

/// A step whose write leaves a wait that ends with `status`.
fn waited(cluster: &str, status: FleetStatus) -> Step<Work> {
    Step {
        work: (cluster.to_owned(), Ok(Some(status))),
        ..step(cluster, false, Ok(()))
    }
}

/// Runs `steps`, and returns the report and the clusters whose work started.
async fn driven(
    steps: Vec<Step<Work>>,
    cancel: FleetCancel,
    cancel_after: Option<&str>,
) -> (FleetReport, Vec<String>) {
    let (report, started, _) = driven_hearing(steps, cancel, cancel_after).await;
    (report, started)
}

/// [`driven`], also returning everything `on_result` heard.
async fn driven_hearing(
    steps: Vec<Step<Work>>,
    cancel: FleetCancel,
    cancel_after: Option<&str>,
) -> (FleetReport, Vec<String>, Vec<FleetResult>) {
    driven_pausing(steps, cancel, cancel_after, false).await
}

/// [`driven_hearing`], ending after the first step tried with `pause`.
async fn driven_pausing(
    steps: Vec<Step<Work>>,
    cancel: FleetCancel,
    cancel_after: Option<&str>,
    pause: bool,
) -> (FleetReport, Vec<String>, Vec<FleetResult>) {
    let started = RefCell::new(Vec::new());
    let heard = RefCell::new(Vec::new());
    let report = drive(
        steps,
        cancel.clone(),
        pause,
        |_| std::future::ready(None),
        |result| heard.borrow_mut().push(result.clone()),
        |(cluster, outcome)| {
            started.borrow_mut().push(cluster.clone());
            if cancel_after == Some(cluster.as_str()) {
                cancel.cancel();
            }
            async move {
                outcome.map(|wait| match wait {
                    Some(status) => Turn::Waits(std::future::ready(status)),
                    None => Turn::Ended(FleetStatus::Done),
                })
            }
        },
    )
    .await;
    (report, started.into_inner(), heard.into_inner())
}

#[tokio::test]
async fn a_rollout_is_heard_as_waiting_then_as_its_end() {
    let (report, started, heard) = driven_hearing(
        vec![
            waited("a", FleetStatus::RolledOut),
            waited("b", FleetStatus::Done),
        ],
        FleetCancel::new(),
        None,
    )
    .await;
    assert_eq!(started, ["a", "b"]);
    assert_eq!(
        statuses(&report),
        [FleetStatus::RolledOut, FleetStatus::Done]
    );
    let heard: Vec<_> = heard
        .iter()
        .map(|r| (r.cluster.as_str(), r.status.clone()))
        .collect();
    assert_eq!(
        heard,
        [
            ("a", FleetStatus::WaitingForRollout),
            ("a", FleetStatus::RolledOut),
            ("b", FleetStatus::WaitingForRollout),
            ("b", FleetStatus::Done),
        ]
    );
}

#[tokio::test]
async fn a_failed_rollout_stops_the_run() {
    let failure = RolloutFailure::TimedOut(Duration::from_secs(600));
    let (report, started) = driven(
        vec![
            waited("a", FleetStatus::RolloutFailed(failure.clone())),
            step("b", false, Ok(())),
        ],
        FleetCancel::new(),
        None,
    )
    .await;
    assert_eq!(started, ["a"]);
    assert_eq!(
        statuses(&report),
        [
            FleetStatus::RolloutFailed(failure),
            FleetStatus::Skipped(FleetSkip::AfterFailure),
        ]
    );
}

// covers UP-102: the check before each turn is the run's own: a connection that changed while
// an earlier member ran stops the run before the next member's work, whoever else heard of it.
#[tokio::test]
async fn a_changed_connection_stops_the_run_before_the_next_turn() {
    let started = RefCell::new(Vec::new());
    let checks = RefCell::new(0);
    let asked = RefCell::new(Vec::new());
    let heard = RefCell::new(Vec::new());
    let report = drive(
        vec![
            step("a", false, Ok(())),
            step("b", false, Ok(())),
            step("c", false, Ok(())),
        ],
        FleetCancel::new(),
        false,
        |to_come| {
            *checks.borrow_mut() += 1;
            asked.borrow_mut().push(to_come);
            // Once a's work has started, c's connection is another one.
            let moved = started.borrow().contains(&"a".to_owned());
            std::future::ready(moved.then(|| FleetSkip::ConnectionChanged("c".to_owned())))
        },
        |result| heard.borrow_mut().push(result.clone()),
        |(cluster, outcome): Work| {
            started.borrow_mut().push(cluster);
            async move {
                outcome.map(|_| Turn::<std::future::Ready<FleetStatus>>::Ended(FleetStatus::Done))
            }
        },
    )
    .await;
    assert_eq!(started.into_inner(), ["a"]);
    let changed = FleetStatus::Skipped(FleetSkip::ConnectionChanged("c".to_owned()));
    assert_eq!(
        statuses(&report),
        [FleetStatus::Done, changed.clone(), changed]
    );
    // Asked before a and before b; once changed, it stays changed.
    assert_eq!(checks.into_inner(), 2);
    let to_come = [vec!["a", "b", "c"], vec!["b", "c"]];
    assert_eq!(asked.into_inner(), to_come, "only those not written yet");
}

#[test]
fn a_rollout_failure_says_why() {
    let timed_out = RolloutFailure::TimedOut(Duration::from_secs(600));
    assert_eq!(
        timed_out.to_string(),
        "the rollout did not finish within 10 minutes"
    );
    let short = RolloutFailure::TimedOut(Duration::from_millis(1500));
    assert_eq!(short.to_string(), "the rollout did not finish within 1.5 s");
    let failed = RolloutFailure::Failed("ReplicaSet \"web-1\" has timed out progressing.".into());
    assert_eq!(
        failed.to_string(),
        "the rollout failed: ReplicaSet \"web-1\" has timed out progressing."
    );
}

fn statuses(report: &FleetReport) -> Vec<FleetStatus> {
    report.results.iter().map(|r| r.status.clone()).collect()
}

#[tokio::test]
async fn the_first_failure_stops_the_run() {
    let error = WriteError::Conflict;
    let (report, started) = driven(
        vec![
            step("a", false, Ok(())),
            step("b", false, Err(error.clone())),
            step("c", false, Ok(())),
        ],
        FleetCancel::new(),
        None,
    )
    .await;
    assert_eq!(started, ["a", "b"]);
    assert_eq!(
        statuses(&report),
        [
            FleetStatus::Done,
            FleetStatus::Failed(error),
            FleetStatus::Skipped(FleetSkip::AfterFailure),
        ]
    );
}

#[tokio::test]
async fn a_cancel_takes_effect_before_the_next_cluster() {
    let (report, started) = driven(
        vec![
            step("a", false, Ok(())),
            step("b", false, Ok(())),
            step("c", false, Ok(())),
        ],
        FleetCancel::new(),
        Some("a"),
    )
    .await;
    assert_eq!(started, ["a"]);
    assert_eq!(
        statuses(&report),
        [
            FleetStatus::Done,
            FleetStatus::Skipped(FleetSkip::Cancelled),
            FleetStatus::Skipped(FleetSkip::Cancelled),
        ]
    );
}

#[tokio::test]
async fn a_dropped_cluster_is_never_started_and_does_not_stop_the_run() {
    let (report, started) = driven(
        vec![
            step("a", true, Err(WriteError::Conflict)),
            step("b", false, Ok(())),
        ],
        FleetCancel::new(),
        None,
    )
    .await;
    assert_eq!(started, ["b"]);
    assert_eq!(
        statuses(&report),
        [FleetStatus::Skipped(FleetSkip::Dropped), FleetStatus::Done]
    );
}

#[test]
fn a_plan_needs_targets() {
    let object = FleetObject {
        kind: KindId::new("apps", "deployments"),
        namespace: Some("demo".to_owned()),
        name: "web".to_owned(),
    };
    assert_eq!(
        FleetPlan::new(FleetAction::RolloutRestart, object, Vec::new()).unwrap_err(),
        FleetPlanError::NoTargets
    );
}

#[test]
fn a_fleet_plan_refuses_more_than_five_targets() {
    let plan = |count| {
        let object = FleetObject {
            kind: KindId::new("apps", "deployments"),
            namespace: Some("demo".to_owned()),
            name: "web".to_owned(),
        };
        let members = (0..count)
            .map(|i| AdmittedMember {
                pin: crate::settings::ClusterPin::new(format!("prod-{i}"), "https://prod"),
                at: crate::recheck::ContextPin::stale(),
                endpoint: 0,
            })
            .collect();
        FleetPlan::new(FleetAction::RolloutRestart, object, members)
    };
    assert!(plan(5).is_ok());
    assert_eq!(plan(6).unwrap_err(), FleetPlanError::TooManyTargets);
}

#[test]
fn a_plan_needs_a_plain_name_and_namespace() {
    let plan = |namespace: &str, name: &str| {
        let object = FleetObject {
            kind: KindId::new("apps", "deployments"),
            namespace: Some(namespace.to_owned()),
            name: name.to_owned(),
        };
        FleetPlan::new(FleetAction::RolloutRestart, object, Vec::new()).unwrap_err()
    };
    for name in [
        "web#x", "web?x=1", "web/x", "web%23", "..", "-web", "Web", "",
    ] {
        assert_eq!(plan("demo", name), FleetPlanError::InvalidObject, "{name}");
    }
    for namespace in ["demo#x", "demo?x=1", "demo/x", "demo.x", ""] {
        assert_eq!(
            plan(namespace, "web"),
            FleetPlanError::InvalidObject,
            "{namespace}"
        );
    }
    assert_eq!(plan("demo", "web.v2-1"), FleetPlanError::NoTargets);
}

#[test]
fn each_action_is_its_write_proposal() {
    assert_eq!(
        FleetAction::RolloutRestart.proposal(),
        WriteProposal::RolloutRestart
    );
    assert_eq!(
        FleetAction::Scale { to: 3 }.proposal(),
        WriteProposal::Scale { to: 3 }
    );
    assert_eq!(FleetAction::Delete.proposal(), WriteProposal::Delete);
    let manifest = FleetManifest::new("kind: ConfigMap");
    assert_eq!(
        FleetAction::ApplyYaml { manifest }.proposal(),
        WriteProposal::ApplyManifest {
            yaml: "kind: ConfigMap".to_owned()
        }
    );
}

#[test]
fn a_manifest_is_never_printed() {
    let action = FleetAction::ApplyYaml {
        manifest: FleetManifest::new("data:\n  password: hunter2"),
    };
    assert!(!format!("{action:?}").contains("hunter2"));
}

#[tokio::test]
async fn a_blocked_run_starts_no_cluster() {
    let blocked = |cluster: &str| Step {
        blocked: true,
        ..step(cluster, false, Ok(()))
    };
    let (report, started) = driven(
        vec![
            blocked("a"),
            step("b", false, Err(WriteError::Conflict)),
            blocked("c"),
        ],
        FleetCancel::new(),
        None,
    )
    .await;
    // Only the refused cluster's work starts, and it fails with its refusal, sending nothing.
    assert_eq!(started, ["b"]);
    assert_eq!(
        statuses(&report),
        [
            FleetStatus::Skipped(FleetSkip::NotStarted),
            FleetStatus::Failed(WriteError::Conflict),
            FleetStatus::Skipped(FleetSkip::NotStarted),
        ]
    );
}

fn refused_entry(cluster: &str, error: WriteError) -> FleetPreviewEntry {
    FleetPreviewEntry {
        member: AdmittedMember {
            pin: crate::settings::ClusterPin::new(cluster, "https://example.invalid"),
            at: crate::recheck::ContextPin::stale(),
            endpoint: 0,
        },
        review: Err(error),
        dropped: false,
        connection: None,
    }
}

#[test]
fn refused_clusters_are_dropped_and_never_run() {
    let mut preview = FleetPreview {
        action: FleetAction::RolloutRestart,
        object: FleetObject {
            kind: KindId::new("apps", "deployments"),
            namespace: Some("demo".to_owned()),
            name: "web".to_owned(),
        },
        entries: vec![
            refused_entry("a", WriteError::Conflict),
            refused_entry("b", WriteError::Gone),
        ],
        rollout_timeout: ROLLOUT_TIMEOUT,
        pause_after_first: false,
        hold: None,
    };
    assert!(preview.entries().iter().all(|e| !e.will_run()));
    assert_eq!(preview.unresolved(), ["a", "b"]);
    assert!(!preview.is_ready());
    assert_eq!(preview.drop_refused(), ["a", "b"]);
    assert!(preview.unresolved().is_empty());
    // Nothing is left to run.
    assert!(!preview.is_ready());
    assert!(preview.entries().iter().all(|e| e.is_dropped()));
    // A refusal stays one when the cluster is put back: it would fail at its turn.
    assert!(preview.set_dropped("a", false));
    assert!(!preview.entries()[0].will_run());
    assert_eq!(preview.unresolved(), ["a"]);
}

// covers #882: a preview's answers keep the plan's order, however its members finish.
#[tokio::test(start_paused = true)]
async fn previewed_answers_keep_the_plan_order() {
    let items: Vec<u64> = (0..6).collect();
    let answers = in_order(items, 6, |item| async move {
        // The first answers last.
        tokio::time::sleep(Duration::from_millis(60 - item * 10)).await;
        item
    })
    .await;
    assert_eq!(answers, [0, 1, 2, 3, 4, 5]);
}

/// Counts reviews going now, and the most that ever went at once.
#[derive(Default)]
struct Going {
    now: AtomicUsize,
    most: AtomicUsize,
    started: AtomicUsize,
    stopped: AtomicUsize,
}

/// Counts a review as going until dropped, finished or not.
struct Review<'a>(&'a Going);

impl<'a> Review<'a> {
    fn start(going: &'a Going) -> Self {
        let now = going.now.fetch_add(1, Ordering::SeqCst) + 1;
        going.most.fetch_max(now, Ordering::SeqCst);
        going.started.fetch_add(1, Ordering::SeqCst);
        Review(going)
    }
}

impl Drop for Review<'_> {
    fn drop(&mut self) {
        self.0.now.fetch_sub(1, Ordering::SeqCst);
        self.0.stopped.fetch_add(1, Ordering::SeqCst);
    }
}

// covers #882: no more members are reviewed at once than the bound.
#[tokio::test(start_paused = true)]
async fn a_preview_reviews_at_most_its_bound_at_once() {
    let going = Going::default();
    let items: Vec<u64> = (0..10).collect();
    let answers = in_order(items, PREVIEW_CONCURRENCY, |item| {
        let going = &going;
        async move {
            let _review = Review::start(going);
            tokio::time::sleep(Duration::from_millis(10 + item % 3)).await;
            item
        }
    })
    .await;
    assert_eq!(answers, (0..10).collect::<Vec<_>>());
    assert_eq!(going.most.load(Ordering::SeqCst), PREVIEW_CONCURRENCY);
    assert_eq!(going.started.load(Ordering::SeqCst), 10);
}

// covers #882: a slow member holds back only its own entry: every other member is reviewed while
// it is still going, the ones past the bound too.
#[tokio::test]
async fn a_slow_member_does_not_hold_back_the_others() {
    let others_done = tokio::sync::Notify::new();
    let done = AtomicUsize::new(0);
    let items: Vec<usize> = (0..8).collect();
    let answers = tokio::time::timeout(
        Duration::from_secs(10),
        in_order(items, PREVIEW_CONCURRENCY, |item| {
            let (others_done, done) = (&others_done, &done);
            async move {
                if item == 0 {
                    // Ends only once all seven others have.
                    others_done.notified().await;
                } else if done.fetch_add(1, Ordering::SeqCst) + 1 == 7 {
                    others_done.notify_one();
                }
                item
            }
        }),
    )
    .await
    .expect("the others finish while the first is still going");
    assert_eq!(answers, (0..8).collect::<Vec<_>>());
}

// covers #882: dropping a preview stops every review still going, and starts no other.
#[tokio::test]
async fn a_dropped_preview_stops_its_reviews() {
    let going = Going::default();
    let reached = tokio::sync::Semaphore::new(0);
    let items: Vec<u64> = (0..10).collect();
    {
        let preview = in_order(items, PREVIEW_CONCURRENCY, |_| {
            let (going, reached) = (&going, &reached);
            async move {
                let _review = Review::start(going);
                reached.add_permits(1);
                std::future::pending::<()>().await;
            }
        });
        tokio::select! {
            _ = preview => unreachable!("no review ends"),
            permits = reached.acquire_many(PREVIEW_CONCURRENCY as u32) => drop(permits),
        }
    }
    assert_eq!(going.started.load(Ordering::SeqCst), PREVIEW_CONCURRENCY);
    assert_eq!(going.stopped.load(Ordering::SeqCst), PREVIEW_CONCURRENCY);
    assert_eq!(going.now.load(Ordering::SeqCst), 0);
}

/// The clusters of `report` with how each ended.
fn ends(report: &FleetReport) -> Vec<(&str, FleetStatus)> {
    let results = report.results.iter();
    results
        .map(|r| (r.cluster.as_str(), r.status.clone()))
        .collect()
}

const PAUSED: FleetStatus = FleetStatus::Skipped(FleetSkip::Paused);

// covers #1442: with a pause the run ends after the first cluster it acts on, whose rollout is
// still awaited; one left out before it is not that first cluster.
#[tokio::test]
async fn a_pause_ends_the_run_after_its_first_cluster() {
    let steps = vec![
        step("left-out", true, Ok(())),
        waited("a", FleetStatus::RolledOut),
        step("b", false, Ok(())),
        step("c", false, Ok(())),
    ];
    let (report, started, heard) = driven_pausing(steps, FleetCancel::new(), None, true).await;
    assert_eq!(started, ["a"]);
    assert_eq!(
        ends(&report),
        [
            ("left-out", FleetStatus::Skipped(FleetSkip::Dropped)),
            ("a", FleetStatus::RolledOut),
            ("b", PAUSED),
            ("c", PAUSED),
        ]
    );
    assert!(
        heard
            .iter()
            .any(|r| r.status == FleetStatus::WaitingForRollout)
    );
}

// covers #1442: a pause hides neither a failure of the first cluster nor a stop asked for.
#[tokio::test]
async fn a_pause_hides_no_failure_and_no_stop() {
    let failure = FleetStatus::RolloutFailed(RolloutFailure::TimedOut(Duration::from_secs(600)));
    let steps = vec![waited("a", failure.clone()), step("b", false, Ok(()))];
    let (report, ..) = driven_pausing(steps, FleetCancel::new(), None, true).await;
    let after = FleetStatus::Skipped(FleetSkip::AfterFailure);
    assert_eq!(ends(&report), [("a", failure), ("b", after)]);

    let steps = vec![step("a", false, Ok(())), step("b", false, Ok(()))];
    let (report, ..) = driven_pausing(steps, FleetCancel::new(), Some("a"), true).await;
    let stopped = FleetStatus::Skipped(FleetSkip::Cancelled);
    assert_eq!(ends(&report), [("a", FleetStatus::Done), ("b", stopped)]);
}

// covers #1442: a run that ended at its pause asks nothing more about the clusters left.
#[tokio::test]
async fn a_paused_run_checks_no_later_turn() {
    let checks = RefCell::new(0);
    let report = drive(
        vec![step("a", false, Ok(())), step("b", false, Ok(()))],
        FleetCancel::new(),
        true,
        |_| {
            *checks.borrow_mut() += 1;
            std::future::ready(None)
        },
        |_| {},
        |_| std::future::ready(Ok(Turn::<std::future::Ready<_>>::Ended(FleetStatus::Done))),
    )
    .await;
    assert_eq!(ends(&report), [("a", FleetStatus::Done), ("b", PAUSED)]);
    assert_eq!(*checks.borrow(), 1);
}

// covers #1442: a cluster the run would not write cannot be put first, and moves nothing.
// covers #1465: a delete, and a kind without rollouts, are waited for by no run.
#[test]
fn a_refused_cluster_cannot_go_first_and_only_rollouts_are_awaited() {
    let mut preview = FleetPreview {
        action: FleetAction::Delete,
        object: FleetObject {
            kind: KindId::new("apps", "deployments"),
            namespace: Some("demo".to_owned()),
            name: "web".to_owned(),
        },
        entries: vec![
            refused_entry("a", WriteError::Conflict),
            refused_entry("b", WriteError::Gone),
        ],
        rollout_timeout: ROLLOUT_TIMEOUT,
        pause_after_first: false,
        hold: None,
    };
    assert!(!preview.run_first("b"));
    assert!(!preview.run_first("elsewhere"));
    let order: Vec<_> = preview.entries().iter().map(|e| e.cluster()).collect();
    assert_eq!(order, ["a", "b"]);
    assert_eq!(preview.rollout_wait(), None);
    preview.action = FleetAction::RolloutRestart;
    assert_eq!(preview.rollout_wait(), Some(ROLLOUT_TIMEOUT));
    preview.object.kind = KindId::new("", "configmaps");
    assert_eq!(preview.rollout_wait(), None);
}
