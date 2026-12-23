use super::*;
use k8s_openapi::api::core::v1::Pod;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;

use crate::problems::{Classifier, ProblemId, ReplicaSetIndex, WorkloadKind};

const CLUSTER: &str = "cluster-a";

fn at(minute: i64) -> Timestamp {
    let start: Timestamp = "2026-06-01T12:00:00Z".parse().unwrap();
    start + SignedDuration::from_secs(minute * 60)
}

fn cluster() -> Arc<str> {
    Arc::from(CLUSTER)
}

fn config() -> AlertConfig {
    AlertConfig {
        cooldown: SignedDuration::from_secs(10 * 60),
        burst_limit: 3,
        burst_window: SignedDuration::from_secs(5 * 60),
        unavailable_after: SignedDuration::from_secs(2 * 60),
        coverage_loss_after: SignedDuration::from_secs(2 * 60),
        alert_on_existing: false,
    }
}

fn observation(kind: ProblemKind, subject: ProblemSubject, owner: Option<&str>) -> Problem {
    Problem {
        id: ProblemId {
            cluster: cluster(),
            kind,
            subject,
        },
        owner: owner.map(|name| ProblemOwner::workload(WorkloadKind::Deployment, name)),
        owner_known: true,
        configured_hold_down: None,
        affected: 0,
        reason: None,
        since: None,
        detail: None,
    }
}

/// A crash loop in a pod of Deployment `owner`.
fn crash(owner: &str, pod: &str) -> Problem {
    let subject = ProblemSubject::Container {
        namespace: "ns".into(),
        pod: pod.into(),
        pod_uid: Some(format!("uid-{pod}")),
        container: "c".into(),
    };
    observation(ProblemKind::CrashLoop, subject, Some(owner))
}

fn node(name: &str) -> Problem {
    let subject = ProblemSubject::Node {
        name: name.into(),
        uid: Some(format!("uid-{name}")),
    };
    observation(ProblemKind::NodeNotReady, subject, None)
}

fn job(name: &str) -> Problem {
    let subject = ProblemSubject::Job {
        namespace: "ns".into(),
        name: name.into(),
        uid: Some(format!("uid-{name}")),
    };
    observation(ProblemKind::JobFailed, subject, None)
}

/// A KEDA ScaledObject `name` with `issue`.
fn scaled_object(name: &str, issue: ScalingIssue) -> Problem {
    let subject = ProblemSubject::Scaler {
        scaler: Scaler::Keda,
        namespace: "ns".into(),
        name: name.into(),
        uid: Some(format!("uid-{name}")),
    };
    observation(ProblemKind::Scaling(Scaler::Keda, issue), subject, None)
}

/// A Karpenter NodePool `name` with `issue`.
fn node_pool(name: &str, issue: ScalingIssue) -> Problem {
    let subject = ProblemSubject::Scaler {
        scaler: Scaler::NodePool,
        namespace: String::new(),
        name: name.into(),
        uid: Some(format!("uid-{name}")),
    };
    observation(ProblemKind::Scaling(Scaler::NodePool, issue), subject, None)
}

/// A stuck NodeClaim `name` of NodePool `pool`.
fn node_claim(name: &str, pool: &str) -> Problem {
    let subject = ProblemSubject::Scaler {
        scaler: Scaler::NodeClaim,
        namespace: String::new(),
        name: name.into(),
        uid: Some(format!("uid-{name}")),
    };
    let kind = ProblemKind::Scaling(Scaler::NodeClaim, ScalingIssue::CannotScale);
    let mut problem = observation(kind, subject, None);
    problem.owner = Some(ProblemOwner {
        group: "karpenter.sh".into(),
        kind: "NodePool".into(),
        name: pool.into(),
    });
    problem
}

/// A compact form of an event for the expectation tables.
fn render(event: &AlertEvent) -> String {
    let name = |alert: &Alert| match &alert.key.subject {
        AlertSubject::Workload { owner, .. } => owner.name.clone(),
        AlertSubject::Pod { name, .. }
        | AlertSubject::Job { name, .. }
        | AlertSubject::Scaler { name, .. }
        | AlertSubject::Node { name }
        | AlertSubject::GitOps { name, .. }
        | AlertSubject::HelmRelease { name, .. }
        | AlertSubject::ExternalSecrets { name, .. } => name.clone(),
    };
    match event {
        AlertEvent::Raised(a) => format!("raise {} x{}", name(a), a.affected),
        AlertEvent::Resolved(a) => format!("resolve {}", name(a)),
        AlertEvent::Summary(s) => format!(
            "summary new={} resolved={} untracked={}",
            s.new, s.resolved, s.untracked
        ),
        AlertEvent::FleetSummary(s) => format!(
            "fleet clusters={} new={} resolved={} untracked={}",
            s.clusters, s.new, s.resolved, s.untracked
        ),
        AlertEvent::ClusterUnavailable { open, .. } => format!("unavailable open={open}"),
        AlertEvent::ClusterAvailable { .. } => "available".to_owned(),
    }
}

enum Pass {
    Up(Vec<Problem>),
    Partial(Vec<Problem>, Vec<ProblemKind>),
    Down,
}
use Pass::{Down, Partial, Up};

/// A pass at a minute, and the events it must produce.
struct Step(i64, Pass, &'static [&'static str]);

fn nodes(names: &[&str]) -> Pass {
    Up(names.iter().map(|name| node(name)).collect())
}

fn no_nodes_checked() -> Pass {
    Partial(vec![], vec![ProblemKind::NodeNotReady])
}

#[test]
fn scenarios() {
    let web = || crash("web", "web-1");
    let cases: Vec<(&str, AlertConfig, Vec<Step>)> = vec![
        (
            "raises once and stays quiet while open",
            config(),
            vec![
                Step(0, Up(vec![]), &[]),
                Step(1, Up(vec![web()]), &["raise web x1"]),
                Step(2, Up(vec![web()]), &[]),
                Step(30, Up(vec![web()]), &[]),
            ],
        ),
        (
            "a brief clear inside the cooldown does not re-alert or resolve",
            config(),
            vec![
                Step(0, Up(vec![]), &[]),
                Step(1, Up(vec![web()]), &["raise web x1"]),
                Step(2, Up(vec![]), &[]),
                Step(9, Up(vec![web()]), &[]),
                Step(10, Up(vec![]), &[]),
                Step(19, Up(vec![]), &[]),
                Step(20, Up(vec![]), &["resolve web"]),
                Step(21, Up(vec![web()]), &["raise web x1"]),
            ],
        ),
        (
            "a recurrence first seen after the cooldown resolves and raises again",
            config(),
            vec![
                Step(0, Up(vec![]), &[]),
                Step(1, Up(vec![web()]), &["raise web x1"]),
                Step(2, Up(vec![]), &[]),
                Step(12, Up(vec![web()]), &["resolve web", "raise web x1"]),
                Step(13, Up(vec![web()]), &[]),
            ],
        ),
        (
            "a baseline group that recurs after the cooldown raises without a resolve",
            config(),
            vec![
                Step(0, Up(vec![web()]), &[]),
                Step(1, Up(vec![]), &[]),
                Step(20, Up(vec![web()]), &["raise web x1"]),
            ],
        ),
        (
            "a rollout's replacement pods stay one alert",
            config(),
            vec![
                Step(0, Up(vec![]), &[]),
                Step(
                    1,
                    Up(vec![crash("web", "a"), crash("web", "b")]),
                    &["raise web x2"],
                ),
                Step(2, Up(vec![crash("web", "c"), crash("web", "d")]), &[]),
            ],
        ),
        (
            "a ScaledObject switching between its issues stays one alert",
            config(),
            vec![
                Step(0, Up(vec![]), &[]),
                Step(
                    1,
                    Up(vec![scaled_object("so", ScalingIssue::AtMaximum)]),
                    &["raise so x1"],
                ),
                Step(
                    2,
                    Up(vec![scaled_object("so", ScalingIssue::CannotScale)]),
                    &[],
                ),
                Step(
                    3,
                    Up(vec![scaled_object("so", ScalingIssue::AtMaximum)]),
                    &[],
                ),
                Step(4, Up(vec![]), &[]),
                Step(14, Up(vec![]), &["resolve so"]),
            ],
        ),
        (
            "a NodePool switching between its issues stays one alert",
            config(),
            vec![
                Step(0, Up(vec![]), &[]),
                Step(
                    1,
                    Up(vec![node_pool("general", ScalingIssue::AtMaximum)]),
                    &["raise general x1"],
                ),
                Step(
                    2,
                    Up(vec![node_pool("general", ScalingIssue::CannotScale)]),
                    &[],
                ),
                Step(
                    3,
                    Up(vec![node_pool("general", ScalingIssue::AtMaximum)]),
                    &[],
                ),
                Step(4, Up(vec![]), &[]),
                Step(14, Up(vec![]), &["resolve general"]),
            ],
        ),
        (
            "many stuck NodeClaims of one NodePool are one alert",
            config(),
            vec![
                Step(0, Up(vec![]), &[]),
                Step(
                    1,
                    Up((0..30)
                        .map(|i| node_claim(&format!("general-{i}"), "general"))
                        .collect()),
                    &["raise general x30"],
                ),
                Step(
                    2,
                    Up(vec![
                        node_claim("general-0", "general"),
                        node_claim("gpu-0", "gpu"),
                    ]),
                    &["raise gpu x1"],
                ),
            ],
        ),
        (
            "existing problems are baseline and resolve silently",
            config(),
            vec![
                Step(0, Up(vec![web(), node("n1")]), &[]),
                Step(1, Up(vec![web()]), &[]),
                Step(11, Up(vec![web()]), &[]),
                Step(12, Up(vec![]), &[]),
                Step(22, Up(vec![]), &[]),
                Step(23, Up(vec![web()]), &["raise web x1"]),
            ],
        ),
        (
            "existing problems raise when configured",
            AlertConfig {
                alert_on_existing: true,
                ..config()
            },
            vec![Step(0, Up(vec![web()]), &["raise web x1"])],
        ),
        (
            "an unavailable cluster never resolves and is reported once",
            config(),
            vec![
                Step(0, Up(vec![]), &[]),
                Step(1, Up(vec![web()]), &["raise web x1"]),
                Step(2, Down, &[]),
                Step(3, Down, &[]),
                Step(4, Down, &["unavailable open=1"]),
                Step(60, Down, &[]),
                Step(61, Up(vec![web()]), &["available"]),
                Step(62, Down, &[]),
                Step(63, Up(vec![]), &[]),
                Step(72, Up(vec![]), &[]),
                Step(73, Up(vec![]), &["resolve web"]),
            ],
        ),
        (
            "an unavailable pass restarts the cooldown",
            config(),
            vec![
                Step(0, Up(vec![]), &[]),
                Step(1, Up(vec![web()]), &["raise web x1"]),
                Step(2, Up(vec![]), &[]),
                Step(11, Down, &[]),
                Step(12, Up(vec![]), &[]),
                Step(21, Up(vec![]), &[]),
                Step(22, Up(vec![]), &["resolve web"]),
            ],
        ),
        (
            "an unchecked kind keeps its alerts and baselines on its first check",
            config(),
            vec![
                Step(0, no_nodes_checked(), &[]),
                Step(1, nodes(&["old"]), &[]),
                Step(2, nodes(&["old", "new"]), &["raise new x1"]),
                Step(3, no_nodes_checked(), &[]),
                Step(30, no_nodes_checked(), &[]),
                Step(31, nodes(&["old", "new"]), &[]),
            ],
        ),
        (
            "a burst becomes a summary, most urgent first",
            config(),
            vec![
                Step(0, Up(vec![]), &[]),
                Step(
                    1,
                    Up(vec![
                        job("j1"),
                        job("j2"),
                        node("n1"),
                        node("n2"),
                        node("n3"),
                    ]),
                    &[
                        "raise n1 x1",
                        "raise n2 x1",
                        "raise n3 x1",
                        "summary new=2 resolved=0 untracked=0",
                    ],
                ),
                Step(
                    2,
                    Up(vec![
                        job("j1"),
                        job("j2"),
                        node("n1"),
                        node("n2"),
                        node("n3"),
                    ]),
                    &[],
                ),
            ],
        ),
        (
            "only one summary per window, the rest wait for the next",
            config(),
            vec![
                Step(0, Up(vec![]), &[]),
                Step(
                    1,
                    nodes(&["a", "b", "c", "d"]),
                    &[
                        "raise a x1",
                        "raise b x1",
                        "raise c x1",
                        "summary new=1 resolved=0 untracked=0",
                    ],
                ),
                Step(2, nodes(&["a", "b", "c", "d", "e"]), &[]),
                Step(
                    6,
                    nodes(&["a", "b", "c", "d", "e"]),
                    &["summary new=1 resolved=0 untracked=0"],
                ),
            ],
        ),
        (
            "a mass recovery is summarised, and summarised groups stay silent",
            config(),
            vec![
                Step(0, Up(vec![]), &[]),
                Step(
                    1,
                    nodes(&["a", "b", "c", "d"]),
                    &[
                        "raise a x1",
                        "raise b x1",
                        "raise c x1",
                        "summary new=1 resolved=0 untracked=0",
                    ],
                ),
                Step(
                    6,
                    nodes(&["a", "b", "c", "d", "e", "f"]),
                    &["raise e x1", "raise f x1"],
                ),
                Step(7, Up(vec![]), &[]),
                Step(
                    17,
                    Up(vec![]),
                    &[
                        "resolve a",
                        "resolve b",
                        "resolve c",
                        "summary new=0 resolved=2 untracked=0",
                    ],
                ),
            ],
        ),
        (
            "a clock set back does not stall the cooldown",
            config(),
            vec![
                Step(100, Up(vec![]), &[]),
                Step(101, Up(vec![web()]), &["raise web x1"]),
                Step(102, Up(vec![]), &[]),
                Step(50, Up(vec![]), &[]),
                Step(60, Up(vec![]), &["resolve web"]),
            ],
        ),
    ];
    run_scenarios(cases);
}

fn run_scenarios(cases: Vec<(&str, AlertConfig, Vec<Step>)>) {
    for (name, config, steps) in cases {
        let mut engine = AlertEngine::new(config);
        for (index, Step(minute, pass, expected)) in steps.into_iter().enumerate() {
            let snapshot = match &pass {
                Up(problems) => ClusterSnapshot::complete(problems),
                Partial(problems, unchecked) => ClusterSnapshot::Available {
                    problems,
                    unchecked,
                    unverified: &[],
                    partial: &[],
                    hidden: &[],
                },
                Down => ClusterSnapshot::Unavailable,
            };
            let events = engine.observe(&cluster(), at(minute), snapshot).unwrap();
            let got: Vec<String> = events.iter().map(render).collect();
            assert_eq!(got, expected, "{name}: step {index}");
        }
    }
}

/// A replica shortfall of workload `name`, whose object has UID `uid`.
fn shortfall(kind: WorkloadKind, name: &str, uid: &str) -> Problem {
    let subject = ProblemSubject::Workload {
        kind,
        namespace: "ns".into(),
        name: name.into(),
        uid: Some(uid.into()),
    };
    observation(ProblemKind::WorkloadShort, subject, None)
}

/// A pass in which StatefulSet `db` is short. Its hold-down is two minutes.
fn db_short() -> Pass {
    Up(vec![shortfall(WorkloadKind::StatefulSet, "db", "uid-db")])
}

/// The same StatefulSet after being deleted and created again.
fn db_recreated() -> Pass {
    Up(vec![shortfall(WorkloadKind::StatefulSet, "db", "uid-new")])
}

fn shortfalls_unchecked() -> Pass {
    Partial(vec![], vec![ProblemKind::WorkloadShort])
}

#[test]
fn undated_argo_drift_baselines_existing_apps_and_holds_new_ones() {
    use crate::problems::{ProblemWaits, gitops::ArgoApplication};
    let pass = |minute, names: &[&str]| {
        let classifier = Classifier::new(CLUSTER, at(minute)).with_waits(ProblemWaits {
            gitops_after: 300,
            ..Default::default()
        });
        let mut problems = Vec::new();
        for name in names {
            let app: ArgoApplication = serde_json::from_value(serde_json::json!({
                "metadata": {"namespace": "ops", "name": name, "uid": name},
                "status": {"sync": {"status": "OutOfSync"}}
            }))
            .unwrap();
            classifier.gitops(&app.0, &mut problems);
        }
        Up(problems)
    };
    let both = &["existing", "new"];
    run_scenarios(vec![(
        "only new drift raises after five minutes",
        config(),
        vec![
            Step(0, pass(0, &["existing"]), &[]),
            Step(1, pass(1, both), &[]),
            Step(5, pass(5, both), &[]),
            Step(6, pass(6, both), &["raise new x1"]),
            Step(30, pass(30, both), &[]),
        ],
    )]);
}

#[test]
fn hold_down_scenarios() {
    let on_existing = AlertConfig {
        alert_on_existing: true,
        ..config()
    };
    let agent = || Up(vec![shortfall(WorkloadKind::DaemonSet, "agent", "uid-a")]);
    let long_name = "d".repeat(MAX_NAME_BYTES + 1);
    let oversized = || {
        Up(vec![shortfall(
            WorkloadKind::StatefulSet,
            &long_name,
            "uid-long",
        )])
    };
    let cases: Vec<(&str, AlertConfig, Vec<Step>)> = vec![
        (
            "a shortfall raises only once it has lasted the hold-down",
            config(),
            vec![
                Step(0, Up(vec![]), &[]),
                Step(1, db_short(), &[]),
                Step(2, db_short(), &[]),
                Step(3, db_short(), &["raise db x1"]),
                Step(4, db_short(), &[]),
            ],
        ),
        (
            "a DaemonSet shortfall waits too",
            config(),
            vec![
                Step(0, Up(vec![]), &[]),
                Step(1, agent(), &[]),
                Step(3, agent(), &["raise agent x1"]),
            ],
        ),
        (
            "a shortfall that clears in time raises and resolves nothing",
            config(),
            vec![
                Step(0, Up(vec![]), &[]),
                Step(1, db_short(), &[]),
                Step(2, Up(vec![]), &[]),
                Step(30, Up(vec![]), &[]),
            ],
        ),
        (
            "the wait restarts when a shortfall returns",
            config(),
            vec![
                Step(0, Up(vec![]), &[]),
                Step(1, db_short(), &[]),
                Step(2, Up(vec![]), &[]),
                Step(3, db_short(), &[]),
                Step(4, db_short(), &[]),
                Step(5, db_short(), &["raise db x1"]),
            ],
        ),
        (
            "a recreated object starts its own wait",
            config(),
            vec![
                Step(0, Up(vec![]), &[]),
                Step(1, db_short(), &[]),
                Step(3, db_recreated(), &[]),
                Step(5, db_recreated(), &["raise db x1"]),
            ],
        ),
        (
            "an unchecked pass keeps the wait running",
            config(),
            vec![
                Step(0, Up(vec![]), &[]),
                Step(1, db_short(), &[]),
                Step(2, shortfalls_unchecked(), &[]),
                Step(3, db_short(), &["raise db x1"]),
            ],
        ),
        (
            "nothing raises or resolves while the kind is unchecked",
            config(),
            vec![
                Step(0, Up(vec![]), &[]),
                Step(1, db_short(), &[]),
                Step(3, shortfalls_unchecked(), &[]),
                Step(30, shortfalls_unchecked(), &[]),
                Step(31, db_short(), &["raise db x1"]),
            ],
        ),
        (
            "an unavailable pass keeps the wait running",
            config(),
            vec![
                Step(0, Up(vec![]), &[]),
                Step(1, db_short(), &[]),
                Step(2, Down, &[]),
                Step(3, db_short(), &["raise db x1"]),
            ],
        ),
        (
            "a clock set back does not extend the wait",
            config(),
            vec![
                Step(100, Up(vec![]), &[]),
                Step(101, db_short(), &[]),
                Step(50, db_short(), &[]),
                Step(51, db_short(), &[]),
                Step(52, db_short(), &["raise db x1"]),
            ],
        ),
        (
            "a clock set back during an unchecked pass does not extend the wait",
            config(),
            vec![
                Step(100, Up(vec![]), &[]),
                Step(101, db_short(), &[]),
                Step(50, shortfalls_unchecked(), &[]),
                Step(52, db_short(), &["raise db x1"]),
            ],
        ),
        (
            "an open alert that returns inside the cooldown does not wait",
            config(),
            vec![
                Step(0, Up(vec![]), &[]),
                Step(1, db_short(), &[]),
                Step(3, db_short(), &["raise db x1"]),
                Step(4, Up(vec![]), &[]),
                Step(5, db_short(), &[]),
                Step(6, Up(vec![]), &[]),
                Step(15, Up(vec![]), &[]),
                Step(16, Up(vec![]), &["resolve db"]),
            ],
        ),
        (
            "an open alert survives its object being recreated",
            config(),
            vec![
                Step(0, Up(vec![]), &[]),
                Step(1, db_short(), &[]),
                Step(3, db_short(), &["raise db x1"]),
                Step(4, db_recreated(), &[]),
                Step(20, db_recreated(), &[]),
            ],
        ),
        (
            "a return after the cooldown resolves, then waits again",
            config(),
            vec![
                Step(0, Up(vec![]), &[]),
                Step(1, db_short(), &[]),
                Step(3, db_short(), &["raise db x1"]),
                Step(4, Up(vec![]), &[]),
                Step(15, db_short(), &["resolve db"]),
                Step(16, db_short(), &[]),
                Step(17, db_short(), &["raise db x1"]),
            ],
        ),
        (
            "a shortfall at the first check stays baseline past the hold-down",
            config(),
            vec![
                Step(0, db_short(), &[]),
                Step(3, db_short(), &[]),
                Step(30, db_short(), &[]),
            ],
        ),
        (
            "alerting on existing problems still waits for the hold-down",
            on_existing,
            vec![
                Step(0, db_short(), &[]),
                Step(1, db_short(), &[]),
                Step(2, db_short(), &["raise db x1"]),
            ],
        ),
        (
            "a Deployment shortfall has no hold-down",
            config(),
            vec![
                Step(0, Up(vec![]), &[]),
                Step(
                    1,
                    Up(vec![shortfall(WorkloadKind::Deployment, "web", "uid-web")]),
                    &["raise web x1"],
                ),
            ],
        ),
        (
            "a waiting shortfall with an oversized name is not summarised early",
            config(),
            vec![
                Step(0, Up(vec![]), &[]),
                Step(1, oversized(), &[]),
                Step(3, oversized(), &["summary new=0 resolved=0 untracked=1"]),
            ],
        ),
    ];
    run_scenarios(cases);
}

#[test]
fn a_waiting_shortfall_is_not_listed_as_open() {
    let mut engine = AlertEngine::new(config());
    let short = [shortfall(WorkloadKind::StatefulSet, "db", "uid-db")];
    let empty = ClusterSnapshot::complete(&[]);
    engine.observe(&cluster(), at(0), empty).unwrap();
    let up = ClusterSnapshot::complete(&short);
    engine.observe(&cluster(), at(1), up).unwrap();
    assert!(engine.open(CLUSTER).is_empty());
}

#[test]
fn forget_clears_the_wait() {
    let mut engine = AlertEngine::new(AlertConfig {
        alert_on_existing: true,
        ..config()
    });
    let short = [shortfall(WorkloadKind::StatefulSet, "db", "uid-db")];
    let up = ClusterSnapshot::complete(&short);
    assert!(engine.observe(&cluster(), at(0), up).unwrap().is_empty());
    engine.forget(CLUSTER);
    assert!(engine.observe(&cluster(), at(2), up).unwrap().is_empty());
    let raised = engine.observe(&cluster(), at(4), up).unwrap();
    let raised: Vec<String> = raised.iter().map(render).collect();
    assert_eq!(raised, ["raise db x1"]);
}

#[test]
fn open_reports_unknown_while_unavailable() {
    let mut engine = AlertEngine::new(config());
    let seen = [node("n1")];
    let up = ClusterSnapshot::complete(&seen);
    engine.observe(&cluster(), at(0), up).unwrap();
    assert_eq!(engine.open(CLUSTER)[0].state, OpenAlertState::Open);
    engine
        .observe(&cluster(), at(1), ClusterSnapshot::Unavailable)
        .unwrap();
    assert_eq!(engine.open(CLUSTER)[0].state, OpenAlertState::Unknown);
    engine.observe(&cluster(), at(2), up).unwrap();
    assert_eq!(engine.open(CLUSTER)[0].state, OpenAlertState::Open);
}

#[test]
fn flapping_clusters_are_rate_limited_and_coalesced() {
    let config = AlertConfig::default();
    let mut engine = AlertEngine::new(config);
    let clusters: Vec<Arc<str>> = (0..5).map(|n| Arc::from(format!("c{n}"))).collect();
    let mut sent = 0;
    // Each cluster is down for two minutes and up for ten seconds, for half an hour.
    let mut second = 0;
    for cluster in &clusters {
        engine
            .observe(cluster, at(0), ClusterSnapshot::complete(&[]))
            .unwrap();
    }
    while second < 1800 {
        for offset in [0, 120] {
            let now = at(0) + SignedDuration::from_secs(second + offset);
            for cluster in &clusters {
                sent += engine
                    .observe(cluster, now, ClusterSnapshot::Unavailable)
                    .unwrap()
                    .len();
            }
        }
        let now = at(0) + SignedDuration::from_secs(second + 130);
        for cluster in &clusters {
            sent += engine
                .observe(cluster, now, ClusterSnapshot::complete(&[]))
                .unwrap()
                .len();
        }
        second += 140;
    }
    // Six windows at five changes each, against about 130 without a limit.
    assert!(sent <= 35, "{sent} notifications");
}

#[test]
fn a_pass_that_verified_nothing_is_not_a_recovery() {
    let name = cluster();
    let mut engine = AlertEngine::new(AlertConfig::default());
    engine
        .observe(&name, at(0), ClusterSnapshot::complete(&[]))
        .unwrap();
    engine
        .observe(&name, at(1), ClusterSnapshot::Unavailable)
        .unwrap();
    let down = engine
        .observe(&name, at(4), ClusterSnapshot::Unavailable)
        .unwrap();
    assert_eq!(down.len(), 1);
    let blind = engine
        .observe(
            &name,
            at(5),
            ClusterSnapshot::Available {
                problems: &[],
                unchecked: &ALL_KINDS,
                unverified: &[],
                partial: &[],
                hidden: &[],
            },
        )
        .unwrap();
    assert!(blind.is_empty(), "{blind:?}");
    let back = engine
        .observe(&name, at(6), ClusterSnapshot::complete(&[]))
        .unwrap();
    assert!(matches!(back[..], [AlertEvent::ClusterAvailable { .. }]));
}

#[test]
fn unavailable_before_any_read_tracks_nothing() {
    let mut engine = AlertEngine::new(config());
    for minute in [0, 10] {
        let events = engine.observe(&cluster(), at(minute), ClusterSnapshot::Unavailable);
        assert_eq!(events, Ok(vec![]));
    }
    assert!(engine.clusters.is_empty());
}

#[test]
fn a_watched_feed_reports_once_after_ten_minutes_and_recovers_on_a_full_check() {
    let mut engine = AlertEngine::new(AlertConfig::default());
    let name = cluster();
    let full = ClusterSnapshot::complete(&[]);
    assert!(engine.observe(&name, at(0), full).unwrap().is_empty());
    for minute in [1, 10] {
        assert!(
            engine
                .observe_expected_unavailable(&name, at(minute))
                .unwrap()
                .is_empty()
        );
    }
    let partial = ClusterSnapshot::Available {
        problems: &[],
        unchecked: &[ProblemKind::NodeNotReady],
        unverified: &[],
        partial: &[],
        hidden: &[],
    };
    let down = engine
        .observe_coverage_loss(&name, at(11), partial, CoverageLoss::Forbidden)
        .unwrap();
    assert!(matches!(
        down.as_slice(),
        [AlertEvent::ClusterUnavailable {
            reason: Some(CoverageLoss::Forbidden),
            ..
        }]
    ));
    assert!(
        engine
            .observe_coverage_loss(&name, at(20), partial, CoverageLoss::Forbidden)
            .unwrap()
            .is_empty()
    );
    let back = engine.observe(&name, at(21), full).unwrap();
    assert!(matches!(
        back.as_slice(),
        [AlertEvent::ClusterAvailable { .. }]
    ));
    assert!(engine.observe(&name, at(22), full).unwrap().is_empty());
}

fn denied_nodes() -> ClusterSnapshot<'static> {
    ClusterSnapshot::Available {
        problems: &[],
        unchecked: &[ProblemKind::NodeNotReady],
        unverified: &[],
        partial: &[],
        hidden: &[],
    }
}

#[test]
fn leaving_keep_watching_restarts_the_ordinary_outage_timer() {
    let config = AlertConfig {
        coverage_loss_after: SignedDuration::from_secs(10 * 60),
        ..config()
    };
    let mut engine = AlertEngine::new(config);
    let name = cluster();
    let full = ClusterSnapshot::complete(&[]);
    assert!(engine.observe(&name, at(0), full).unwrap().is_empty());
    for minute in [1, 4] {
        assert!(
            engine
                .observe_coverage_loss(&name, at(minute), denied_nodes(), CoverageLoss::Forbidden)
                .unwrap()
                .is_empty()
        );
    }
    // Keep Watching is off: the 2-minute grace starts now, not at minute 1.
    for minute in [5, 6] {
        let sent = engine
            .observe(&name, at(minute), ClusterSnapshot::Unavailable)
            .unwrap();
        assert!(sent.is_empty(), "minute {minute}: {sent:?}");
    }
    let sent = engine
        .observe(&name, at(7), ClusterSnapshot::Unavailable)
        .unwrap();
    assert!(
        matches!(
            sent.as_slice(),
            [AlertEvent::ClusterUnavailable { reason: None, .. }]
        ),
        "{sent:?}"
    );
}

#[test]
fn leaving_keep_watching_on_a_partly_read_cluster_reports_no_recovery() {
    let mut engine = AlertEngine::new(config());
    let name = cluster();
    let full = ClusterSnapshot::complete(&[]);
    assert!(
        engine
            .observe_full_check(&name, at(0), full)
            .unwrap()
            .is_empty()
    );
    engine
        .observe_coverage_loss(&name, at(1), denied_nodes(), CoverageLoss::Forbidden)
        .unwrap();
    let down = engine
        .observe_coverage_loss(&name, at(3), denied_nodes(), CoverageLoss::Forbidden)
        .unwrap();
    assert_eq!(down.len(), 1, "{down:?}");
    // The same partial pass once Keep Watching is off: nothing about the cluster changed.
    for minute in [4, 5] {
        let sent = engine.observe(&name, at(minute), denied_nodes()).unwrap();
        assert!(sent.is_empty(), "minute {minute}: {sent:?}");
    }
}

#[test]
fn leaving_keep_watching_still_reports_a_real_recovery() {
    let mut engine = AlertEngine::new(config());
    let name = cluster();
    let full = ClusterSnapshot::complete(&[]);
    assert!(
        engine
            .observe_full_check(&name, at(0), full)
            .unwrap()
            .is_empty()
    );
    for minute in [1, 3] {
        engine
            .observe_coverage_loss(
                &name,
                at(minute),
                ClusterSnapshot::Unavailable,
                CoverageLoss::Unreachable,
            )
            .unwrap();
    }
    // Unreachable under Keep Watching, partly readable once it is off: the cluster came back.
    let back = engine.observe(&name, at(4), denied_nodes()).unwrap();
    assert!(
        matches!(back.as_slice(), [AlertEvent::ClusterAvailable { .. }]),
        "{back:?}"
    );
}

#[test]
fn a_full_check_of_a_kept_feed_ends_its_coverage_loss() {
    let mut engine = AlertEngine::new(config());
    let name = cluster();
    let full = ClusterSnapshot::complete(&[]);
    assert!(
        engine
            .observe_full_check(&name, at(0), full)
            .unwrap()
            .is_empty()
    );
    for minute in [1, 3] {
        engine
            .observe_coverage_loss(&name, at(minute), denied_nodes(), CoverageLoss::Incomplete)
            .unwrap();
    }
    let back = engine.observe_full_check(&name, at(4), full).unwrap();
    assert!(
        matches!(back.as_slice(), [AlertEvent::ClusterAvailable { .. }]),
        "{back:?}"
    );
}

#[test]
fn an_expected_cluster_never_read_reports_unavailable_and_then_recovery() {
    let mut engine = AlertEngine::new(config());
    let name = cluster();
    let early = engine.observe_expected_unavailable(&name, at(0)).unwrap();
    assert!(early.is_empty(), "{early:?}");
    assert!(engine.tracks(CLUSTER));
    let still = engine.observe_expected_unavailable(&name, at(1)).unwrap();
    assert!(still.is_empty(), "{still:?}");
    let down = engine.observe_expected_unavailable(&name, at(2)).unwrap();
    let down: Vec<String> = down.iter().map(render).collect();
    assert_eq!(down, ["unavailable open=0"]);
    let again = engine.observe_expected_unavailable(&name, at(9)).unwrap();
    assert!(again.is_empty(), "reported once: {again:?}");
    // Its first read is the baseline: what is already wrong raises nothing.
    let seen = [node("n1")];
    let back = engine
        .observe(&name, at(10), ClusterSnapshot::complete(&seen))
        .unwrap();
    let back: Vec<String> = back.iter().map(render).collect();
    assert_eq!(back, ["available"]);
    assert_eq!(engine.open(CLUSTER)[0].state, OpenAlertState::Open);
}

#[test]
fn an_expected_cluster_that_connects_in_time_reports_nothing() {
    let mut engine = AlertEngine::new(config());
    let name = cluster();
    engine.observe_expected_unavailable(&name, at(0)).unwrap();
    let up = engine
        .observe(&name, at(1), ClusterSnapshot::complete(&[]))
        .unwrap();
    assert!(up.is_empty(), "{up:?}");
    // A later outage starts its own timer.
    engine
        .observe(&name, at(5), ClusterSnapshot::Unavailable)
        .unwrap();
    let early = engine
        .observe(&name, at(6), ClusterSnapshot::Unavailable)
        .unwrap();
    assert!(early.is_empty(), "{early:?}");
    let down = engine
        .observe(&name, at(7), ClusterSnapshot::Unavailable)
        .unwrap();
    assert_eq!(
        down.iter().map(render).collect::<Vec<_>>(),
        ["unavailable open=0"]
    );
}

#[test]
fn an_expected_outage_ends_unreported_once_it_is_no_longer_expected() {
    let mut engine = AlertEngine::new(config());
    let name = cluster();
    engine.observe_expected_unavailable(&name, at(0)).unwrap();
    engine.observe_expected_unavailable(&name, at(1)).unwrap();
    for minute in [2, 10] {
        let events = engine.observe(&name, at(minute), ClusterSnapshot::Unavailable);
        assert_eq!(events, Ok(vec![]));
    }
    assert!(!engine.tracks(CLUSTER));
}

#[test]
fn a_reported_expected_outage_stays_until_its_recovery() {
    let mut engine = AlertEngine::new(config());
    let name = cluster();
    engine.observe_expected_unavailable(&name, at(0)).unwrap();
    let down = engine.observe_expected_unavailable(&name, at(2)).unwrap();
    assert_eq!(down.len(), 1, "{down:?}");
    // No longer expected, as when keep watching is turned off on a selected cluster.
    let events = engine.observe(&name, at(3), ClusterSnapshot::Unavailable);
    assert_eq!(events, Ok(vec![]));
    assert!(engine.tracks(CLUSTER));
    let back = engine
        .observe(&name, at(4), ClusterSnapshot::complete(&[]))
        .unwrap();
    assert_eq!(back.iter().map(render).collect::<Vec<_>>(), ["available"]);
}

#[test]
fn expected_clusters_respect_the_cluster_limit() {
    let mut engine = AlertEngine::new(config());
    for n in 0..MAX_CLUSTERS {
        let name: Arc<str> = Arc::from(format!("c{n}"));
        engine.observe_expected_unavailable(&name, at(0)).unwrap();
    }
    let one_more: Arc<str> = Arc::from("extra");
    assert_eq!(
        engine.observe_expected_unavailable(&one_more, at(0)),
        Err(ClusterLimitReached)
    );
    assert!(!engine.tracks("extra"));
}

#[test]
fn tracking_is_bounded_and_overflow_is_summarised_once() {
    let mut engine = AlertEngine::new(config());
    engine
        .observe(&cluster(), at(0), ClusterSnapshot::complete(&[]))
        .unwrap();
    let extra = 10;
    let many: Vec<Problem> = (0..MAX_TRACKED_PER_CLUSTER + extra)
        .map(|i| node(&format!("n{i}")))
        .collect();
    let snapshot = ClusterSnapshot::complete(&many);
    let events = engine.observe(&cluster(), at(1), snapshot).unwrap();
    assert_eq!(engine.open(CLUSTER).len(), MAX_TRACKED_PER_CLUSTER);
    let Some(AlertEvent::Summary(summary)) = events.last() else {
        panic!("no summary: {events:?}");
    };
    assert_eq!(summary.untracked as usize, extra);
    let events = engine.observe(&cluster(), at(7), snapshot).unwrap();
    assert_eq!(events, vec![], "overflow must not repeat");
}

#[test]
fn warnings_cannot_take_the_room_kept_for_critical_groups() {
    let mut engine = AlertEngine::new(config());
    engine
        .observe(&cluster(), at(0), ClusterSnapshot::complete(&[]))
        .unwrap();
    let mut seen: Vec<Problem> = (0..MAX_TRACKED_PER_CLUSTER)
        .map(|i| job(&format!("j{i}")))
        .collect();
    engine
        .observe(&cluster(), at(1), ClusterSnapshot::complete(&seen))
        .unwrap();
    seen.push(node("n1"));
    let events = engine
        .observe(&cluster(), at(7), ClusterSnapshot::complete(&seen))
        .unwrap();
    let got: Vec<String> = events.iter().map(render).collect();
    assert!(got.contains(&"raise n1 x1".to_owned()), "{got:?}");
}

#[test]
fn growing_overflow_is_summarised_with_its_severity() {
    let mut engine = AlertEngine::new(config());
    engine
        .observe(&cluster(), at(0), ClusterSnapshot::complete(&[]))
        .unwrap();
    let nodes =
        |count: usize| -> Vec<Problem> { (0..count).map(|i| node(&format!("n{i:04}"))).collect() };
    let first = nodes(MAX_TRACKED_PER_CLUSTER + 1);
    engine
        .observe(&cluster(), at(1), ClusterSnapshot::complete(&first))
        .unwrap();
    let grown = nodes(MAX_TRACKED_PER_CLUSTER + 3);
    let events = engine
        .observe(&cluster(), at(7), ClusterSnapshot::complete(&grown))
        .unwrap();
    let Some(AlertEvent::Summary(summary)) = events.last() else {
        panic!("no summary: {events:?}");
    };
    assert_eq!(summary.untracked, 2);
    assert_eq!(summary.highest, Some(ProblemSeverity::Critical));
}

#[test]
fn resolved_text_states_what_was_observed() {
    let cases = [
        (
            ProblemKind::OomKilled,
            "Out-of-memory kill no longer reported",
        ),
        (
            ProblemKind::NodeNotReady,
            "Node no longer reported as not ready",
        ),
        (ProblemKind::JobFailed, "Job failure no longer reported"),
        (
            ProblemKind::Scaling(Scaler::Keda, ScalingIssue::CannotScale),
            "ScaledObject no longer reported as unable to scale or at its maximum",
        ),
    ];
    for (kind, expected) in cases {
        assert_eq!(resolved_text(kind), expected);
    }
}

#[test]
fn oversized_names_are_not_kept() {
    let mut engine = AlertEngine::new(config());
    engine
        .observe(&cluster(), at(0), ClusterSnapshot::complete(&[]))
        .unwrap();
    let long = [node(&"x".repeat(MAX_NAME_BYTES + 1))];
    let events = engine
        .observe(&cluster(), at(1), ClusterSnapshot::complete(&long))
        .unwrap();
    assert!(engine.open(CLUSTER).is_empty());
    let got: Vec<String> = events.iter().map(render).collect();
    assert_eq!(got, ["summary new=0 resolved=0 untracked=1"]);
}

#[test]
fn cluster_limit_is_enforced_and_forget_frees_a_slot() {
    let mut engine = AlertEngine::new(config());
    let snapshot = ClusterSnapshot::complete(&[]);
    for i in 0..MAX_CLUSTERS {
        let name: Arc<str> = Arc::from(format!("c{i}"));
        engine.observe(&name, at(0), snapshot).unwrap();
    }
    let extra: Arc<str> = Arc::from("extra");
    assert_eq!(
        engine.observe(&extra, at(0), snapshot),
        Err(ClusterLimitReached)
    );
    engine.forget("c0");
    assert!(engine.observe(&extra, at(0), snapshot).is_ok());
}

#[test]
fn observations_of_another_cluster_are_ignored() {
    let mut engine = AlertEngine::new(config());
    let other: Arc<str> = Arc::from("cluster-b");
    engine
        .observe(&other, at(0), ClusterSnapshot::complete(&[]))
        .unwrap();
    let foreign = [node("n1")];
    let events = engine
        .observe(&other, at(1), ClusterSnapshot::complete(&foreign))
        .unwrap();
    assert_eq!(events, vec![]);
    assert!(engine.open("cluster-b").is_empty());
}

#[test]
fn text_is_flints_wording_without_names() {
    let secret = "server-supplied-name";
    let name = || Arc::<str>::from(secret);
    let alert = Alert {
        cluster: name(),
        key: AlertKey {
            kind: ProblemKind::CrashLoop,
            subject: AlertSubject::Node {
                name: secret.into(),
            },
        },
        affected: 2,
        summary: "Container keeps crashing and restarting",
    };
    let summary = AlertSummary {
        cluster: name(),
        new: 2,
        resolved: 1,
        untracked: 0,
        highest: Some(ProblemSeverity::Critical),
    };
    let unavailable = |open| AlertEvent::ClusterUnavailable {
        reason: None,
        cluster: name(),
        open,
    };
    let cases = [
        (
            AlertEvent::Raised(alert.clone()),
            "Container keeps crashing and restarting (2 affected)",
        ),
        (AlertEvent::Resolved(alert), "Crash loop no longer reported"),
        (
            AlertEvent::Summary(summary),
            "2 new problems, 1 resolved problem",
        ),
        (
            unavailable(1),
            "Cluster can no longer be checked; 1 open problem now unknown",
        ),
        (unavailable(0), "Cluster can no longer be checked"),
        (
            AlertEvent::ClusterAvailable { cluster: name() },
            "Cluster can be checked again",
        ),
    ];
    for (event, expected) in cases {
        assert_eq!(event.text(), expected);
        assert!(!event.text().contains(secret));
    }
}

/// A crash-looping pod controlled by ReplicaSet `replica_set`, whose UID is `uid-<replica_set>`.
fn replica_set_pod(name: &str, replica_set: &str) -> Pod {
    serde_json::from_value(serde_json::json!({
        "metadata": {
            "name": name, "namespace": "ns", "uid": format!("uid-{name}"),
            "ownerReferences": [{
                "apiVersion": "apps/v1", "kind": "ReplicaSet", "name": replica_set,
                "uid": format!("uid-{replica_set}"), "controller": true,
            }],
        },
        "spec": {"containers": [{"name": "c"}]},
        "status": {"phase": "Running", "containerStatuses": [{
            "name": "c", "image": "i", "imageID": "", "ready": false, "restartCount": 5,
            "state": {"waiting": {"reason": "CrashLoopBackOff"}},
        }]},
    }))
    .unwrap()
}

/// The metadata of ReplicaSet `name`, controlled by Deployment `deployment` if given.
fn replica_set(name: &str, deployment: Option<&str>) -> ObjectMeta {
    let owners: Vec<_> = deployment
        .into_iter()
        .map(|deployment| {
            serde_json::json!({
                "apiVersion": "apps/v1", "kind": "Deployment", "name": deployment,
                "uid": format!("uid-{deployment}"), "controller": true,
            })
        })
        .collect();
    serde_json::from_value(serde_json::json!({
        "name": name, "namespace": "ns", "uid": format!("uid-{name}"), "ownerReferences": owners,
    }))
    .unwrap()
}

/// An engine fed from classified pods and a ReplicaSet read.
struct OwnerHarness {
    engine: AlertEngine,
}

impl OwnerHarness {
    fn new() -> Self {
        Self {
            engine: AlertEngine::new(config()),
        }
    }

    /// One pass with `replica_sets` as the read metadata, or none if it could not be read.
    fn pass(
        &mut self,
        minute: i64,
        pods: &[Pod],
        replica_sets: Option<&[ObjectMeta]>,
    ) -> Vec<String> {
        let index: ReplicaSetIndex<'_> = match replica_sets {
            Some(metas) => metas.iter().collect(),
            None => ReplicaSetIndex::unavailable(),
        };
        let problems = Classifier::new(CLUSTER, at(minute)).pods_with_replica_sets(pods, &index);
        let snapshot = ClusterSnapshot::complete(&problems);
        let events = self
            .engine
            .observe(&cluster(), at(minute), snapshot)
            .unwrap();
        events.iter().map(render).collect()
    }

    fn open_names(&self) -> Vec<String> {
        let open = self.engine.open(CLUSTER);
        open.iter()
            .map(|alert| match &alert.key.subject {
                AlertSubject::Workload { owner, .. } => format!("{} {}", owner.kind, owner.name),
                other => format!("{other:?}"),
            })
            .collect()
    }

    fn open_states(&self) -> Vec<OpenAlertState> {
        let open = self.engine.open(CLUSTER);
        open.iter().map(|alert| alert.state).collect()
    }

    /// Passes over `minutes` that must all produce no event.
    fn quiet(
        &mut self,
        minutes: std::ops::RangeInclusive<i64>,
        pods: &[Pod],
        replica_sets: Option<&[ObjectMeta]>,
    ) {
        for minute in minutes {
            let events = self.pass(minute, pods, replica_sets);
            assert!(events.is_empty(), "minute {minute}: {events:?}");
        }
    }
}

#[test]
fn owner_metadata_going_missing_neither_duplicates_nor_resolves() {
    let pods = [replica_set_pod("web-abc12-1", "web-abc12")];
    let read = [replica_set("web-abc12", Some("web"))];
    let mut owners = OwnerHarness::new();
    assert!(owners.pass(0, &[], Some(&read)).is_empty());
    assert_eq!(owners.pass(1, &pods, Some(&read)), ["raise web x1"]);
    owners.quiet(2..=30, &pods, None);
    assert_eq!(owners.open_names(), ["Deployment web"]);
    assert_eq!(owners.open_states(), [OpenAlertState::Unknown]);
}

#[test]
fn owner_metadata_coming_back_neither_duplicates_nor_resolves() {
    let pods = [replica_set_pod("web-abc12-1", "web-abc12")];
    let read = [replica_set("web-abc12", Some("web"))];
    let mut owners = OwnerHarness::new();
    assert!(owners.pass(0, &[], Some(&read)).is_empty());
    assert_eq!(owners.pass(1, &pods, Some(&read)), ["raise web x1"]);
    assert!(owners.pass(2, &pods, None).is_empty());
    owners.quiet(3..=30, &pods, Some(&read));
    assert_eq!(owners.open_names(), ["Deployment web"]);
    assert_eq!(owners.open_states(), [OpenAlertState::Open]);
}

#[test]
fn a_partial_replica_set_read_does_not_split_a_deployment() {
    let pods = [
        replica_set_pod("web-abc12-1", "web-abc12"),
        replica_set_pod("web-def34-1", "web-def34"),
    ];
    let partial = [replica_set("web-abc12", Some("web"))];
    let full = [
        replica_set("web-abc12", Some("web")),
        replica_set("web-def34", Some("web")),
    ];
    let mut owners = OwnerHarness::new();
    assert!(owners.pass(0, &[], Some(&full)).is_empty());
    // The pod whose owner is known raises; the other is never taken for a ReplicaSet's own.
    assert_eq!(owners.pass(1, &pods, Some(&partial)), ["raise web x1"]);
    owners.quiet(2..=14, &pods, Some(&partial));
    assert_eq!(
        owners.open_names(),
        ["Deployment web"],
        "nothing raises on a guess"
    );
    owners.quiet(15..=15, &pods, Some(&full));
    owners.quiet(16..=20, &pods, Some(&partial));
    owners.quiet(21..=40, &pods, Some(&full));
    assert_eq!(owners.open_names(), ["Deployment web"]);
}

#[test]
fn web_and_web_api_never_affect_each_other() {
    let web = [replica_set_pod("web-abc12-1", "web-abc12")];
    let api = [replica_set_pod("web-api-xyz12-1", "web-api-xyz12")];
    let read = [
        replica_set("web-abc12", Some("web")),
        replica_set("web-api-xyz12", Some("web-api")),
    ];
    let mut owners = OwnerHarness::new();
    owners.pass(0, &[], Some(&read));
    assert_eq!(owners.pass(1, &web, Some(&read)), ["raise web x1"]);
    owners.quiet(2..=30, &api, None);
    assert_eq!(
        owners.pass(31, &api, Some(&read)),
        ["raise web-api x1"],
        "web-api raises as soon as it is known, without waiting for web"
    );
    owners.quiet(32..=40, &api, Some(&read));
    assert_eq!(
        owners.pass(41, &api, Some(&read)),
        ["resolve web"],
        "a web-api pod must not keep web open"
    );
    assert_eq!(owners.open_names(), ["Deployment web-api"]);
}

#[test]
fn a_rollout_during_an_outage_neither_duplicates_nor_resolves() {
    let old = [replica_set_pod("web-abc12-1", "web-abc12")];
    let new = [replica_set_pod("web-def34-1", "web-def34")];
    let read = [
        replica_set("web-abc12", Some("web")),
        replica_set("web-def34", Some("web")),
    ];
    let mut owners = OwnerHarness::new();
    owners.pass(0, &[], Some(&read));
    assert_eq!(owners.pass(1, &old, Some(&read)), ["raise web x1"]);
    owners.quiet(2..=5, &old, None);
    owners.quiet(6..=30, &new, None);
    owners.quiet(31..=60, &new, Some(&read));
    assert_eq!(owners.open_names(), ["Deployment web"]);
    assert_eq!(owners.open_states(), [OpenAlertState::Open]);
}

#[test]
fn a_problem_coming_and_going_in_an_outage_waits_for_its_owner() {
    let pods = [replica_set_pod("web-abc12-1", "web-abc12")];
    let read = [replica_set("web-abc12", Some("web"))];
    let mut owners = OwnerHarness::new();
    owners.pass(0, &[], Some(&read));
    for minute in 1..=240 {
        let seen: &[Pod] = if minute % 2 == 1 { &pods } else { &[] };
        let events = owners.pass(minute, seen, None);
        assert!(events.is_empty(), "minute {minute}: {events:?}");
    }
    assert!(owners.open_names().is_empty());
    assert_eq!(owners.pass(241, &pods, Some(&read)), ["raise web x1"]);
    owners.quiet(242..=250, &pods, Some(&read));

    let mut gone = OwnerHarness::new();
    gone.pass(0, &[], Some(&read));
    gone.quiet(1..=5, &pods, None);
    gone.quiet(6..=20, &[], Some(&read));
    assert!(gone.open_names().is_empty(), "it never raised");
}

#[test]
fn a_real_recovery_in_an_outage_resolves_once_owners_are_known() {
    let web = replica_set_pod("web-abc12-1", "web-abc12");
    let api = replica_set_pod("api-xyz12-1", "api-xyz12");
    let read = [
        replica_set("web-abc12", Some("web")),
        replica_set("api-xyz12", Some("api")),
    ];
    let mut owners = OwnerHarness::new();
    owners.pass(0, &[], Some(&read));
    assert_eq!(
        owners.pass(1, std::slice::from_ref(&web), Some(&read)),
        ["raise web x1"]
    );
    // Web recovers, while a pod of unknown owner in its namespace may still be web's.
    let rest = [api];
    owners.quiet(2..=40, &rest, None);
    assert_eq!(owners.open_states(), [OpenAlertState::Unknown]);
    assert_eq!(owners.pass(41, &rest, Some(&read)), ["raise api x1"]);
    owners.quiet(42..=50, &rest, Some(&read));
    assert_eq!(owners.pass(51, &rest, Some(&read)), ["resolve web"]);
}

#[test]
fn a_pass_with_no_problem_of_a_kind_is_a_check_even_without_replica_sets() {
    let pods = [replica_set_pod("web-abc12-1", "web-abc12")];
    let read = [replica_set("web-abc12", Some("web"))];
    let mut owners = OwnerHarness::new();
    owners.pass(0, &[], Some(&read));
    assert_eq!(owners.pass(1, &pods, Some(&read)), ["raise web x1"]);
    assert!(owners.pass(2, &pods, None).is_empty());
    owners.quiet(3..=12, &[], None);
    assert_eq!(owners.pass(13, &[], None), ["resolve web"]);
}

#[test]
fn a_new_crash_after_an_outage_raises_once() {
    let pods = [replica_set_pod("web-abc12-1", "web-abc12")];
    let read = [replica_set("web-abc12", Some("web"))];
    let mut owners = OwnerHarness::new();
    owners.pass(0, &[], Some(&read));
    owners.quiet(1..=5, &[], None);
    owners.quiet(6..=10, &pods, None);
    assert_eq!(owners.pass(11, &pods, Some(&read)), ["raise web x1"]);
    owners.quiet(12..=30, &pods, Some(&read));
    assert_eq!(owners.open_names(), ["Deployment web"]);
}

#[test]
fn an_unknown_owner_leaves_other_kinds_checked() {
    let pods = [replica_set_pod("web-abc12-1", "web-abc12")];
    let mut problems = Classifier::new(CLUSTER, at(1)).pods(&pods);
    problems.push(node("n1"));
    let mut engine = AlertEngine::new(config());
    engine
        .observe(&cluster(), at(0), ClusterSnapshot::complete(&[]))
        .unwrap();
    let events = engine
        .observe(&cluster(), at(1), ClusterSnapshot::complete(&problems))
        .unwrap();
    let got: Vec<String> = events.iter().map(render).collect();
    assert_eq!(got, ["raise n1 x1"]);
}

#[test]
fn an_unknown_owner_in_another_cluster_changes_nothing() {
    let pods = [replica_set_pod("web-abc12-1", "web-abc12")];
    let foreign = Classifier::new("cluster-b", at(1)).pods(&pods);
    let pass = ReadPass {
        problems: &foreign,
        unchecked: &[],
        unverified: &[],
        partial: &[],
        hidden: &[],
    };
    let coverage = Coverage::of(&cluster(), &pass, &HashSet::new());
    assert!(coverage.unchecked.is_empty());
    assert!(coverage.unknown_owners.is_empty());
}

/// A crash loop in pod `pod` of Deployment `owner` in `namespace`.
fn crash_in(namespace: &str, owner: &str, pod: &str) -> Problem {
    let mut problem = crash(owner, pod);
    if let ProblemSubject::Container { namespace: ns, .. } = &mut problem.id.subject {
        *ns = namespace.into();
    }
    problem
}

/// A crash loop in a pod of ReplicaSet `web-abc12`, which could not be read, in namespace `ns`.
fn unknown_owner_crash() -> Problem {
    let pods = [replica_set_pod("web-abc12-1", "web-abc12")];
    let mut problems = Classifier::new(CLUSTER, at(0))
        .pods_with_replica_sets(&pods, &ReplicaSetIndex::unavailable());
    assert_eq!(problems.len(), 1);
    assert!(!problems[0].owner_known);
    problems.remove(0)
}

fn rendered(engine: &mut AlertEngine, minute: i64, problems: &[Problem]) -> Vec<String> {
    let events = engine
        .observe(&cluster(), at(minute), ClusterSnapshot::complete(problems))
        .unwrap();
    events.iter().map(render).collect()
}

// One crash loop whose owner cannot be resolved defers only what it could belong to: a new crash
// loop of a known owner raises, and one that recovers elsewhere resolves.
#[test]
fn an_unknown_owner_defers_only_the_groups_it_could_belong_to() {
    let unknown = unknown_owner_crash();
    let mut engine = AlertEngine::new(config());
    assert!(rendered(&mut engine, 0, &[]).is_empty());
    let db = crash_in("data", "db", "db-1");
    assert_eq!(rendered(&mut engine, 1, &[db]), ["raise db x1"]);

    // The unknown pod arrives; a new crash loop in its own namespace and one elsewhere both raise.
    let api = crash_in("ns", "api", "api-1");
    let jobs = crash_in("batch", "jobs", "jobs-1");
    let both = [unknown.clone(), api.clone(), jobs.clone()];
    let mut got = rendered(&mut engine, 2, &both);
    got.sort();
    assert_eq!(got, ["raise api x1", "raise jobs x1"]);

    // Db, in another namespace, recovers and resolves after its cooldown.
    for minute in 3..12 {
        assert!(
            rendered(&mut engine, minute, &both).is_empty(),
            "minute {minute}"
        );
    }
    assert_eq!(rendered(&mut engine, 12, &both), ["resolve db"]);

    // Api, in the unknown pod's namespace, may be that pod's: it never resolves meanwhile.
    for minute in 13..40 {
        let rest = [unknown.clone(), jobs.clone()];
        assert!(
            rendered(&mut engine, minute, &rest).is_empty(),
            "minute {minute}"
        );
    }
    let states: Vec<(String, OpenAlertState)> = engine
        .open(CLUSTER)
        .into_iter()
        .map(|alert| match alert.key.subject {
            AlertSubject::Workload { owner, .. } => (owner.name, alert.state),
            other => (format!("{other:?}"), alert.state),
        })
        .collect();
    assert!(
        states.contains(&("api".to_owned(), OpenAlertState::Unknown)),
        "{states:?}"
    );
    assert!(
        states.contains(&("jobs".to_owned(), OpenAlertState::Open)),
        "{states:?}"
    );

    // Once the unknown pod is gone, api clears and resolves as usual.
    let jobs_only = [jobs];
    for minute in 40..50 {
        assert!(
            rendered(&mut engine, minute, &jobs_only).is_empty(),
            "minute {minute}"
        );
    }
    assert_eq!(rendered(&mut engine, 50, &jobs_only), ["resolve api"]);
}

// An outage reported while one kind can never be read ends at the first pass that reads the
// cluster, so the next outage is reported too.
#[test]
fn a_cluster_with_a_kind_it_never_reads_reports_each_outage() {
    let hpas = [
        ProblemKind::Scaling(Scaler::Hpa, ScalingIssue::CannotScale),
        ProblemKind::Scaling(Scaler::Hpa, ScalingIssue::AtMaximum),
    ];
    let restricted = || Partial(vec![], hpas.to_vec());
    run_scenarios(vec![(
        "outage, recovery, outage",
        config(),
        vec![
            Step(0, restricted(), &[]),
            Step(1, Down, &[]),
            Step(3, Down, &["unavailable open=0"]),
            Step(4, restricted(), &["available"]),
            Step(10, Down, &[]),
            Step(12, Down, &["unavailable open=0"]),
            Step(13, restricted(), &["available"]),
        ],
    )]);
}

fn observe_partial(
    engine: &mut AlertEngine,
    minute: i64,
    problems: &[Problem],
    partial: &[ProblemKind],
) -> Vec<String> {
    let events = engine
        .observe(
            &cluster(),
            at(minute),
            ClusterSnapshot::Available {
                problems,
                unchecked: partial,
                unverified: &[],
                partial,
                hidden: &[],
            },
        )
        .unwrap();
    events.iter().map(render).collect()
}

const KEDA: [ProblemKind; 2] = [
    ProblemKind::Scaling(Scaler::Keda, ScalingIssue::CannotScale),
    ProblemKind::Scaling(Scaler::Keda, ScalingIssue::AtMaximum),
];

// A ScaledObject's own failure is certain while its HPA cannot be read: it raises, even if the
// kind's first check was partial, and nothing of the kind resolves until it is fully checked.
#[test]
fn a_partly_checked_kind_raises_what_it_finds_and_resolves_nothing() {
    let mut engine = AlertEngine::new(config());
    assert!(observe_partial(&mut engine, 0, &[], &KEDA).is_empty());
    let failing = [scaled_object("orders", ScalingIssue::CannotScale)];
    assert_eq!(
        observe_partial(&mut engine, 1, &failing, &KEDA),
        ["raise orders x1"]
    );
    for minute in 2..30 {
        assert!(
            observe_partial(&mut engine, minute, &[], &KEDA).is_empty(),
            "minute {minute}"
        );
    }
    assert_eq!(
        engine
            .open(CLUSTER)
            .iter()
            .map(|a| a.state)
            .collect::<Vec<_>>(),
        [OpenAlertState::Unknown]
    );
    // Fully checked again: it clears and resolves after its cooldown.
    assert!(rendered(&mut engine, 30, &[]).is_empty());
    assert_eq!(rendered(&mut engine, 40, &[]), ["resolve orders"]);
}

// A partial kind listed by the caller but not unchecked is simply checked.
#[test]
fn partial_means_nothing_for_a_kind_that_was_checked() {
    let mut engine = AlertEngine::new(config());
    let observe = |engine: &mut AlertEngine, minute, problems: &[Problem]| {
        let events = engine
            .observe(
                &cluster(),
                at(minute),
                ClusterSnapshot::Available {
                    problems,
                    unchecked: &[],
                    unverified: &[],
                    partial: &KEDA,
                    hidden: &[],
                },
            )
            .unwrap();
        events.iter().map(render).collect::<Vec<_>>()
    };
    assert!(observe(&mut engine, 0, &[]).is_empty());
    let failing = [scaled_object("orders", ScalingIssue::CannotScale)];
    assert_eq!(observe(&mut engine, 1, &failing), ["raise orders x1"]);
    assert!(observe(&mut engine, 2, &[]).is_empty());
    assert_eq!(observe(&mut engine, 12, &[]), ["resolve orders"]);
}

#[test]
fn a_new_crash_alerts_as_soon_as_its_owner_is_known() {
    let pods = [replica_set_pod("web-abc12-1", "web-abc12")];
    let read = [replica_set("web-abc12", Some("web"))];
    let mut owners = OwnerHarness::new();
    owners.pass(0, &[], Some(&[]));
    assert!(owners.pass(1, &pods, None).is_empty());
    assert_eq!(owners.pass(2, &pods, Some(&read)), ["raise web x1"]);
    assert_eq!(owners.open_names(), ["Deployment web"]);
}

#[test]
fn a_problem_of_unknown_owner_at_the_first_check_is_baseline() {
    let pods = [replica_set_pod("web-abc12-1", "web-abc12")];
    let read = [replica_set("web-abc12", Some("web"))];
    let mut owners = OwnerHarness::new();
    owners.quiet(0..=5, &pods, None);
    assert!(owners.pass(6, &pods, Some(&read)).is_empty());
    assert_eq!(owners.open_names(), ["Deployment web"]);
}

#[test]
fn a_replica_set_read_with_no_deployment_stays_its_own_owner() {
    let pods = [replica_set_pod("solo-abc12-1", "solo-abc12")];
    let read = [replica_set("solo-abc12", None)];
    let mut owners = OwnerHarness::new();
    owners.pass(0, &[], Some(&read));
    assert_eq!(owners.pass(1, &pods, Some(&read)), ["raise solo-abc12 x1"]);
    owners.quiet(2..=20, &pods, None);
    assert_eq!(owners.open_names(), ["ReplicaSet solo-abc12"]);
}

/// Raised, resolved and summarised counts of a pass's events.
#[derive(Default)]
struct Delivered {
    events: usize,
    raised: u32,
    resolved: u32,
    held_new: u32,
    held_resolved: u32,
}

impl Delivered {
    fn add(&mut self, events: &[AlertEvent]) {
        self.events += events.len();
        for event in events {
            match event {
                AlertEvent::Raised(_) => self.raised += 1,
                AlertEvent::Resolved(_) => self.resolved += 1,
                AlertEvent::Summary(s) => {
                    self.held_new += s.new;
                    self.held_resolved += s.resolved;
                }
                AlertEvent::FleetSummary(s) => {
                    self.held_new += s.new;
                    self.held_resolved += s.resolved;
                }
                _ => {}
            }
        }
    }
}

fn pass_all(
    engine: &mut AlertEngine,
    clusters: &[(Arc<str>, Vec<Problem>)],
    now: Timestamp,
) -> Delivered {
    let mut delivered = Delivered::default();
    for (name, problems) in clusters {
        let events = engine
            .observe(name, now, ClusterSnapshot::complete(problems))
            .unwrap();
        delivered.add(&events);
    }
    delivered.add(&Vec::from_iter(engine.take_fleet_summary(now)));
    delivered
}

#[test]
fn many_clusters_share_one_delivery_budget_and_still_resolve() {
    const CLUSTERS: usize = 32;
    const GROUPS: usize = 8;
    let names: Vec<Arc<str>> = (0..CLUSTERS)
        .map(|n| Arc::from(format!("c{n:02}")))
        .collect();
    let quiet: Vec<(Arc<str>, Vec<Problem>)> =
        names.iter().map(|n| (Arc::clone(n), vec![])).collect();
    let stuck: Vec<(Arc<str>, Vec<Problem>)> = names
        .iter()
        .enumerate()
        .map(|(at_cluster, name)| {
            let mut problems: Vec<Problem> =
                (0..GROUPS).map(|n| job(&format!("job-{n}"))).collect();
            if at_cluster == CLUSTERS - 1 {
                problems.push(crash("web", "web-1"));
            }
            for problem in &mut problems {
                problem.id.cluster = Arc::clone(name);
            }
            (Arc::clone(name), problems)
        })
        .collect();

    let mut engine = AlertEngine::new(AlertConfig::default());
    pass_all(&mut engine, &quiet, at(0));
    let storm = pass_all(&mut engine, &stuck, at(1));
    assert!(storm.events <= 12, "{} notifications", storm.events);
    assert_eq!(
        (storm.raised + storm.held_new) as usize,
        CLUSTERS * GROUPS + 1,
        "every new group is told, one way or the other"
    );
    assert!(
        engine
            .open("c31")
            .iter()
            .any(|open| { open.key.kind == ProblemKind::CrashLoop })
    );

    // Only a group that raised its own alert reports its own resolution.
    pass_all(&mut engine, &quiet, at(2));
    let cleared = pass_all(&mut engine, &quiet, at(13));
    assert_eq!(cleared.resolved + cleared.held_resolved, storm.raised);
    for name in &names {
        assert!(engine.open(name).is_empty());
    }
}

#[test]
fn a_critical_alert_keeps_its_share_of_the_budget() {
    let names: Vec<Arc<str>> = (0..12).map(|n| Arc::from(format!("c{n:02}"))).collect();
    let quiet: Vec<(Arc<str>, Vec<Problem>)> =
        names.iter().map(|n| (Arc::clone(n), vec![])).collect();
    let mut stuck: Vec<(Arc<str>, Vec<Problem>)> = Vec::new();
    for (index, name) in names.iter().enumerate() {
        let mut problem = if index == 11 {
            crash("web", "web-1")
        } else {
            job("batch")
        };
        problem.id.cluster = Arc::clone(name);
        stuck.push((Arc::clone(name), vec![problem]));
    }
    let mut engine = AlertEngine::new(AlertConfig::default());
    pass_all(&mut engine, &quiet, at(0));
    let mut raised_critical = false;
    for (name, problems) in &stuck {
        let events = engine
            .observe(name, at(1), ClusterSnapshot::complete(problems))
            .unwrap();
        raised_critical |= events.iter().any(|event| {
            matches!(event, AlertEvent::Raised(alert) if alert.key.kind == ProblemKind::CrashLoop)
        });
    }
    assert!(raised_critical, "warnings must not use up the whole budget");
}

#[test]
fn forgetting_a_cluster_drops_what_the_budget_held_for_it() {
    let names: Vec<Arc<str>> = (0..4).map(|n| Arc::from(format!("c{n}"))).collect();
    let quiet: Vec<(Arc<str>, Vec<Problem>)> =
        names.iter().map(|n| (Arc::clone(n), vec![])).collect();
    let stuck: Vec<(Arc<str>, Vec<Problem>)> = names
        .iter()
        .map(|name| {
            let mut problems: Vec<Problem> = (0..8).map(|n| job(&format!("job-{n}"))).collect();
            for problem in &mut problems {
                problem.id.cluster = Arc::clone(name);
            }
            (Arc::clone(name), problems)
        })
        .collect();
    let mut engine = AlertEngine::new(AlertConfig::default());
    pass_all(&mut engine, &quiet, at(0));
    for (name, problems) in &stuck {
        engine
            .observe(name, at(1), ClusterSnapshot::complete(problems))
            .unwrap();
    }
    for name in &names {
        engine.forget(name);
    }
    assert_eq!(engine.take_fleet_summary(at(1)), None);
}

#[test]
fn an_outage_of_one_kind_does_not_resend_its_overflow() {
    let over = MAX_TRACKED_PER_CLUSTER - CRITICAL_RESERVED_PER_CLUSTER + 2;
    let jobs: Vec<Problem> = (0..over).map(|n| job(&format!("job-{n}"))).collect();
    let mut engine = AlertEngine::new(config());
    let first = engine
        .observe(&cluster(), at(0), ClusterSnapshot::complete(&jobs))
        .unwrap();
    assert_eq!(
        first.iter().map(render).collect::<Vec<_>>(),
        ["summary new=0 resolved=0 untracked=2"]
    );
    let outage = ClusterSnapshot::Available {
        problems: &[],
        unchecked: &[ProblemKind::JobFailed],
        unverified: &[],
        partial: &[],
        hidden: &[],
    };
    assert!(
        engine
            .observe(&cluster(), at(1), outage)
            .unwrap()
            .is_empty()
    );
    let back = engine
        .observe(&cluster(), at(6), ClusterSnapshot::complete(&jobs))
        .unwrap();
    assert!(
        back.is_empty(),
        "{:?}",
        back.iter().map(render).collect::<Vec<_>>()
    );

    // Real growth is still reported.
    let more: Vec<Problem> = (0..over + 1).map(|n| job(&format!("job-{n}"))).collect();
    let grown = engine
        .observe(&cluster(), at(12), ClusterSnapshot::complete(&more))
        .unwrap();
    assert_eq!(
        grown.iter().map(render).collect::<Vec<_>>(),
        ["summary new=0 resolved=0 untracked=1"]
    );
}

// covers UP-141
#[test]
fn up_141_store_alerts_keep_their_key_when_the_affected_count_changes() {
    use crate::external_secrets::Subject;
    use crate::problems::ExternalSecretsIssue;

    let cluster = cluster();
    let mut engine = AlertEngine::new(config());
    let observe = |engine: &mut AlertEngine, minute, problems: &[Problem]| {
        engine
            .observe(
                &cluster,
                at(minute),
                ClusterSnapshot::Available {
                    problems,
                    unchecked: &[],
                    unverified: &[],
                    partial: &[],
                    hidden: &[],
                },
            )
            .unwrap()
    };
    let store = |kind: EsKind, namespace: Option<&str>, affected| {
        let mut problem = observation(
            ProblemKind::ExternalSecrets(kind, ExternalSecretsIssue::StoreNotReady),
            ProblemSubject::ExternalSecrets(Subject {
                kind,
                namespace: namespace.map(str::to_owned),
                name: "vault".into(),
                uid: Some("vault-uid".into()),
            }),
            None,
        );
        problem.affected = affected;
        problem
    };
    assert!(observe(&mut engine, 0, &[]).is_empty());
    let mut namespaced = store(EsKind::SecretStore, Some("demo"), 2);
    let clustered = store(EsKind::ClusterSecretStore, None, 1);
    let alerts = observe(&mut engine, 1, &[namespaced.clone(), clustered.clone()]);
    assert_eq!(alerts.len(), 2);
    assert!(
        alerts
            .iter()
            .any(|event| event.text().ends_with("(2 affected)"))
    );
    assert!(
        alerts
            .iter()
            .any(|event| event.text().ends_with("(1 affected)"))
    );

    namespaced.affected = 3;
    assert!(observe(&mut engine, 2, &[namespaced.clone(), clustered.clone()]).is_empty());
    let alerts = engine.open(&cluster);
    assert_eq!(alerts.len(), 2);
    assert!(alerts.iter().any(|alert| alert.affected == 3));

    assert!(observe(&mut engine, 3, std::slice::from_ref(&clustered)).is_empty());
    assert!(matches!(
        observe(&mut engine, 13, &[clustered]).as_slice(),
        [AlertEvent::Resolved(alert)] if alert.affected == 3
    ));
    assert!(matches!(
        observe(&mut engine, 14, &[namespaced]).as_slice(),
        [AlertEvent::Raised(alert)] if alert.affected == 3
    ));
}

// covers UP-141
#[test]
fn up_141_an_unverified_target_holds_only_its_own_alert() {
    use crate::external_secrets::Subject;
    use crate::problems::ExternalSecretsIssue;

    let cluster = cluster();
    let mut engine = AlertEngine::new(config());
    let subject = |name: &str| Subject {
        kind: EsKind::ExternalSecret,
        namespace: Some("demo".into()),
        name: name.into(),
        uid: None,
    };
    let missing = |name: &str| {
        observation(
            ProblemKind::ExternalSecrets(
                EsKind::ExternalSecret,
                ExternalSecretsIssue::TargetMissing,
            ),
            ProblemSubject::ExternalSecrets(subject(name)),
            None,
        )
    };
    let observe =
        |engine: &mut AlertEngine, minute, problems: &[Problem], unverified: &[AlertKey]| {
            engine
                .observe(
                    &cluster,
                    at(minute),
                    ClusterSnapshot::Available {
                        problems,
                        unchecked: &[],
                        unverified,
                        partial: &[],
                        hidden: &[],
                    },
                )
                .unwrap()
        };
    assert!(observe(&mut engine, 0, &[], &[]).is_empty());
    let (a, b, c) = (missing("a"), missing("b"), missing("c"));
    assert_eq!(
        observe(&mut engine, 1, &[a.clone(), b.clone()], &[]).len(),
        2
    );

    // B's target cannot be read: A keeps its alert, and C, confirmed missing, raises.
    let unverified = [AlertKey::external_secret_target(&subject("b"))];
    let raised = observe(&mut engine, 2, &[a.clone(), c.clone()], &unverified);
    assert!(matches!(raised.as_slice(), [AlertEvent::Raised(_)]));
    // However long B stays unverified, its alert neither resolves nor repeats.
    assert!(observe(&mut engine, 30, &[a.clone(), c.clone()], &unverified).is_empty());
    assert_eq!(engine.open(&cluster).len(), 3);

    // A recovers while B is still unverified: only A resolves.
    assert!(observe(&mut engine, 31, std::slice::from_ref(&c), &unverified).is_empty());
    let resolved = observe(&mut engine, 50, &[c], &unverified);
    assert!(matches!(resolved.as_slice(), [AlertEvent::Resolved(_)]));
    assert_eq!(engine.open(&cluster).len(), 2);
}

fn target_missing(name: &str) -> (Problem, AlertKey) {
    use crate::external_secrets::Subject;
    use crate::problems::ExternalSecretsIssue;

    let subject = Subject {
        kind: EsKind::ExternalSecret,
        namespace: Some("demo".into()),
        name: name.into(),
        uid: None,
    };
    let key = AlertKey::external_secret_target(&subject);
    let problem = observation(
        ProblemKind::ExternalSecrets(EsKind::ExternalSecret, ExternalSecretsIssue::TargetMissing),
        ProblemSubject::ExternalSecrets(subject),
        None,
    );
    (problem, key)
}

fn observe_unverified(
    engine: &mut AlertEngine,
    minute: i64,
    problems: &[Problem],
    unverified: &[AlertKey],
) -> Vec<AlertEvent> {
    engine
        .observe(
            &cluster(),
            at(minute),
            ClusterSnapshot::Available {
                problems,
                unchecked: &[],
                unverified,
                partial: &[],
                hidden: &[],
            },
        )
        .unwrap()
}

// covers UP-141
#[test]
fn up_141_a_problem_the_operator_reports_while_unverified_updates_its_alert_and_raises_once() {
    let mut engine = AlertEngine::new(config());
    let (b, b_key) = target_missing("b");
    assert!(observe_unverified(&mut engine, 0, &[], &[]).is_empty());
    assert_eq!(
        observe_unverified(&mut engine, 1, std::slice::from_ref(&b), &[]).len(),
        1
    );
    let unverified = [b_key];
    for minute in 2..6 {
        assert!(
            observe_unverified(&mut engine, minute, std::slice::from_ref(&b), &unverified)
                .is_empty()
        );
    }
    assert_eq!(engine.open(&cluster()).len(), 1);
}

// covers UP-141
#[test]
fn up_141_a_target_unverified_at_the_first_check_is_baseline_when_it_turns_out_missing() {
    let mut engine = AlertEngine::new(config());
    let (a, a_key) = target_missing("a");
    let (b, _) = target_missing("b");
    // The first check of the kind: A's target is still queued.
    let unverified = [a_key];
    assert!(observe_unverified(&mut engine, 0, &[], &unverified).is_empty());
    // A's answer arrives: it was already missing at the first check, so nothing is raised.
    assert!(observe_unverified(&mut engine, 1, std::slice::from_ref(&a), &[]).is_empty());
    // A target that went missing afterwards still alerts.
    let raised = observe_unverified(&mut engine, 2, &[a, b], &[]);
    assert!(matches!(raised.as_slice(), [AlertEvent::Raised(_)]));
}

// covers UP-141
#[test]
fn up_141_alert_on_existing_raises_a_target_unverified_at_the_first_check() {
    let mut engine = AlertEngine::new(AlertConfig {
        alert_on_existing: true,
        ..config()
    });
    let (a, a_key) = target_missing("a");
    assert!(observe_unverified(&mut engine, 0, &[], &[a_key]).is_empty());
    let raised = observe_unverified(&mut engine, 1, &[a], &[]);
    assert!(matches!(raised.as_slice(), [AlertEvent::Raised(_)]));
}

// A ScaledObject at its maximum all along, hidden while HPAs could not be read at the first
// check, is baseline when the first full check shows it. One that fails later still raises.
#[test]
fn the_first_full_check_after_a_partial_one_is_a_baseline_for_what_it_reveals() {
    let mut engine = AlertEngine::new(config());
    assert!(observe_partial(&mut engine, 0, &[], &KEDA).is_empty());
    let full = [scaled_object("orders", ScalingIssue::AtMaximum)];
    assert!(rendered(&mut engine, 1, &full).is_empty());
    assert_eq!(engine.open(CLUSTER).len(), 1);
    let more = [
        scaled_object("orders", ScalingIssue::AtMaximum),
        scaled_object("payments", ScalingIssue::CannotScale),
    ];
    assert_eq!(rendered(&mut engine, 2, &more), ["raise payments x1"]);
}

// Groups that do not fit are reported while a pod of unknown owner defers part of the kind, and
// a lower count shown meanwhile is not taken for fewer.
#[test]
fn overflow_is_reported_while_part_of_a_kind_is_deferred() {
    let over = MAX_TRACKED_PER_CLUSTER + 2;
    let crashes = |n: usize| -> Vec<Problem> {
        (0..n)
            .map(|i| crash_in("other", &format!("app-{i}"), &format!("app-{i}-1")))
            .collect()
    };
    let mut engine = AlertEngine::new(AlertConfig {
        burst_limit: 1000,
        ..config()
    });
    assert!(rendered(&mut engine, 0, &[]).is_empty());
    let mut first = crashes(over);
    first.push(unknown_owner_crash());
    let got = rendered(&mut engine, 1, &first);
    assert!(
        got.iter().any(|e| e.contains("untracked=2")),
        "overflow reported with an unknown owner present: {got:?}"
    );
    // The same overflow shown again later is nothing new to report.
    let mut fewer = crashes(over - 1);
    fewer.push(unknown_owner_crash());
    let _ = rendered(&mut engine, 7, &fewer);
    let again = rendered(&mut engine, 13, &first);
    assert!(!again.iter().any(|e| e.contains("untracked=")), "{again:?}");
}

/// A large cluster during a mass incident, a quarter of its full size for each of `quarters`. In
/// full: 10,000 ExternalSecrets whose targets cannot be verified, 10,000 crash-looping pods over
/// 2,000 Deployments, 2,000 short StatefulSets inside their hold-down, and pods of unknown owner in
/// 500 namespaces.
fn mass_incident(quarters: usize) -> (Vec<Problem>, Vec<AlertKey>) {
    let unverified = (0..2_500 * quarters)
        .map(|i| target_missing(&format!("es-{i}")).1)
        .collect();
    let deployments = 500 * quarters;
    let mut problems: Vec<Problem> = (0..2_500 * quarters)
        .map(|i| crash(&format!("web-{}", i % deployments), &format!("p-{i}")))
        .collect();
    problems.extend((0..500 * quarters).map(|i| {
        shortfall(
            WorkloadKind::StatefulSet,
            &format!("db-{i}"),
            &format!("uid-db-{i}"),
        )
    }));
    problems.extend((0..125 * quarters).map(|i| {
        let mut problem = crash("unknown", &format!("orphan-{i}"));
        if let ProblemSubject::Container { namespace, .. } = &mut problem.id.subject {
            *namespace = format!("ns-{i}");
        }
        problem.owner_known = false;
        problem
    }));
    (problems, unverified)
}

/// The CPU time this thread has used. Unlike the wall clock it does not count the time other
/// threads and programs take from it.
fn thread_cpu_time() -> std::time::Duration {
    let mut time = std::mem::MaybeUninit::<libc::timespec>::uninit();
    // SAFETY: `clock_gettime` fills in the timespec when it returns 0, which is asserted.
    let time = unsafe {
        assert_eq!(
            libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, time.as_mut_ptr()),
            0
        );
        time.assume_init()
    };
    std::time::Duration::new(
        u64::try_from(time.tv_sec).unwrap(),
        u32::try_from(time.tv_nsec).unwrap(),
    )
}

/// The CPU time each of the first passes over `mass_incident(quarters)` takes, a minute apart.
fn pass_times(quarters: usize) -> [std::time::Duration; 5] {
    let (problems, unverified) = mass_incident(quarters);
    let mut engine = AlertEngine::new(config());
    // A first check with nothing wrong, so every kind is baselined: the crash loops are grouped
    // and the unknown owners fill their index instead of leaving the kind unchecked.
    observe_unverified(&mut engine, 0, &[], &unverified);
    let times = [1, 2, 3, 4, 5].map(|minute| {
        let started = thread_cpu_time();
        observe_unverified(&mut engine, minute, &problems, &unverified);
        thread_cpu_time() - started
    });
    let open = engine.open(&cluster());
    assert!(
        open.iter()
            .any(|alert| alert.key.kind == ProblemKind::CrashLoop)
    );
    times
}

/// Every lookup a pass makes is constant time, so a pass stays linear in what the cluster holds.
/// Two sizes are compared instead of setting a time limit, which a slow runner or a sanitizer
/// build would exceed.
#[test]
fn a_pass_over_ten_thousand_unverified_external_secrets_and_problems_is_linear() {
    const RUNS: usize = 4;
    const MOST_RUNS: usize = 12;
    // Four times the cluster takes about 4 times as long, also under AddressSanitizer. It took 15
    // times as long while each lookup scanned the unverified targets, and 8.6 times in the first
    // pass alone when only that one scanned the problems it had seen.
    const MOST: f64 = 7.0;

    // The sizes take turns and each minute keeps its fastest run. A busy machine can still slow
    // one size more, through slower cores and cold caches, so growth over the limit is measured
    // again: load passes, a slow lookup stays.
    let mut fastest = [[std::time::Duration::MAX; 5]; 2];
    let mut growth = [f64::MAX; 5];
    let mut runs = 0;
    while runs < RUNS || (runs < MOST_RUNS && growth.iter().any(|growth| *growth >= MOST)) {
        for (fastest, quarters) in fastest.iter_mut().zip([1, 4]) {
            for (fastest, took) in fastest.iter_mut().zip(pass_times(quarters)) {
                *fastest = took.min(*fastest);
            }
        }
        // Each minute on its own: the first passes also start and end the hold-downs, and a slow
        // lookup there must not hide behind the later ones.
        let [small, large] = &fastest;
        growth = std::array::from_fn(|i| large[i].as_secs_f64() / small[i].as_secs_f64());
        runs += 1;
    }
    let [small, large] = fastest;
    eprintln!(
        "a pass: {small:?}, over four times as much: {large:?}, growth {growth:.1?} in {runs} runs"
    );
    assert!(
        growth.iter().all(|growth| *growth < MOST),
        "{small:?} grew to {large:?}: {growth:.1?} times"
    );
}

// A problem list row names its problem by kind, subject and known owner: the key built from
// those is the alert the engine raised for the row's problems, so a row finds its inbox entry.
#[test]
fn a_problem_list_row_names_the_alert_its_problems_raised() {
    let problems = [
        crash("web", "web-1"),
        crash("web", "web-2"),
        node("n1"),
        job("migrate"),
        node_claim("claim-1", "pool-a"),
    ];
    let mut engine = AlertEngine::new(AlertConfig {
        alert_on_existing: true,
        ..config()
    });
    observe_unverified(&mut engine, 0, &problems, &[]);
    let open: Vec<AlertKey> = engine.open(CLUSTER).into_iter().map(|a| a.key).collect();
    let list = crate::problem_list::build_capped(
        [crate::problem_list::ClusterInput::Covered {
            cluster: CLUSTER,
            problems: &problems,
        }],
        at(0),
        usize::MAX,
    );
    assert_eq!(list.rows.len(), 4, "the two crashes are one row");
    for row in &list.rows {
        let key = AlertKey::of(row.kind, &row.subject, row.owner.as_ref());
        assert!(open.contains(&key), "{key:?} not in {open:?}");
    }
}

/// One of every kind of subject, with and without an owner.
fn every_subject() -> Vec<Problem> {
    use crate::external_secrets::Subject;
    let (namespace, name) = ("ns".to_owned(), "x".to_owned());
    let uid = Some("uid".to_owned());
    let mut problems = Vec::new();
    for owner in [None, Some("web")] {
        for subject in [
            ProblemSubject::Container {
                namespace: namespace.clone(),
                pod: name.clone(),
                pod_uid: uid.clone(),
                container: "c".into(),
            },
            ProblemSubject::Pod {
                namespace: namespace.clone(),
                name: name.clone(),
                uid: uid.clone(),
            },
            ProblemSubject::Node {
                name: name.clone(),
                uid: uid.clone(),
            },
            ProblemSubject::Job {
                namespace: namespace.clone(),
                name: name.clone(),
                uid: uid.clone(),
            },
            ProblemSubject::Workload {
                kind: WorkloadKind::DaemonSet,
                namespace: namespace.clone(),
                name: name.clone(),
                uid: uid.clone(),
            },
            ProblemSubject::Scaler {
                scaler: Scaler::NodeClaim,
                namespace: String::new(),
                name: name.clone(),
                uid: uid.clone(),
            },
            ProblemSubject::Scaler {
                scaler: Scaler::Keda,
                namespace: namespace.clone(),
                name: name.clone(),
                uid: uid.clone(),
            },
            ProblemSubject::GitOps {
                kind: crate::problems::GitOpsKind::ArgoApplication,
                namespace: namespace.clone(),
                name: name.clone(),
                uid: uid.clone(),
            },
            ProblemSubject::ExternalSecrets(Subject {
                kind: EsKind::ClusterSecretStore,
                namespace: None,
                name: name.clone(),
                uid: uid.clone(),
            }),
            ProblemSubject::HelmRelease {
                namespace: namespace.clone(),
                name: name.clone(),
            },
        ] {
            problems.push(observation(ProblemKind::CrashLoop, subject, owner));
        }
    }
    problems
}

// A pass groups by the borrowed key and tracks by the owned one, so the two must always agree.
#[test]
fn a_borrowed_key_is_its_owned_key_and_sorts_as_it_does() {
    let problems = every_subject();
    let keys: Vec<(KeyRef<'_>, AlertKey)> = problems
        .iter()
        .map(|problem| (KeyRef::of_problem(problem), key_of(problem)))
        .collect();
    for (borrowed, owned) in &keys {
        assert_eq!(*borrowed, owned.borrowed());
        for (other, other_owned) in &keys {
            assert_eq!(borrowed.cmp(other), owned.cmp(other_owned), "{owned:?}");
        }
    }
}

/// What `engine` does with `problems` at `minute`.
fn look(engine: &mut AlertEngine, minute: i64, problems: &[Problem]) -> Vec<AlertEvent> {
    observe_unverified(engine, minute, problems, &[])
}

#[test]
fn a_pass_over_a_copy_leaves_the_original_as_it_was() {
    let mut engine = AlertEngine::new(config());
    look(&mut engine, 0, &[]);
    look(&mut engine, 1, &[node("old")]);
    assert!(look(&mut engine, 2, &[]).is_empty(), "its cooldown runs");
    let bad: Vec<Problem> = (0..5).map(|n| node(&format!("n{n}"))).collect();
    let dropped = look(&mut engine.clone(), 12, &bad);
    assert!(dropped.iter().any(|e| matches!(e, AlertEvent::Resolved(_))));
    assert!(dropped.iter().any(|e| matches!(e, AlertEvent::Summary(_))));
    assert_eq!(look(&mut engine, 12, &bad), dropped);
    assert!(look(&mut engine, 13, &bad).is_empty());
}

#[test]
fn a_recovery_with_no_event_of_its_own_is_still_named() {
    let mut engine = AlertEngine::new(config());
    let mut pass = |minute: i64, names: &[&str]| {
        let problems: Vec<Problem> = names.iter().map(|name| node(name)).collect();
        let snapshot = ClusterSnapshot::complete(&problems);
        let events = engine.observe(&cluster(), at(minute), snapshot).unwrap();
        let resolved = (events.iter())
            .filter(|event| matches!(event, AlertEvent::Resolved(_)))
            .count();
        (resolved, engine.take_recovered(CLUSTER))
    };
    // `old` is there at the first check. The burst limit lets three recoveries be told.
    assert_eq!(pass(0, &["old"]), (0, vec![]));
    pass(1, &["old", "a", "b", "c"]);
    pass(7, &["old", "a", "b", "c", "d"]);
    assert_eq!(pass(8, &[]), (0, vec![]), "clear for too short a time");
    let (told, named) = pass(18, &[]);
    assert_eq!((told, named.len()), (3, 2), "{named:?}");
    let old = named.iter().find(|r| r.alert.key == key_of(&node("old")));
    assert!(old.is_some_and(|r| !r.in_summary), "{named:?}");
    assert_eq!(named.iter().filter(|r| r.in_summary).count(), 1);
    assert_eq!(pass(19, &[]), (0, vec![]), "each once");
}

#[test]
fn an_alert_of_an_earlier_run_recovers_whether_or_not_its_problem_is_still_there() {
    for still_there in [false, true] {
        let mut engine = AlertEngine::new(config());
        let (web, db) = (key_of(&node("web")), key_of(&node("db")));
        let first: Vec<Problem> = still_there.then(|| node("web")).into_iter().collect();
        let mut pass = |minute: i64, snapshot: ClusterSnapshot<'_>| {
            engine.recall_open(&cluster(), at(minute), [(&web, true)]);
            let events = engine.observe(&cluster(), at(minute), snapshot).unwrap();
            events.iter().map(render).collect::<Vec<_>>()
        };
        let nothing: [&str; 0] = [];
        // Not read, or not that kind: nothing is known of it.
        assert_eq!(pass(0, ClusterSnapshot::Unavailable), nothing);
        let unchecked = ClusterSnapshot::Available {
            problems: &[],
            unchecked: &[ProblemKind::NodeNotReady],
            unverified: &[],
            partial: &[],
            hidden: &[],
        };
        assert_eq!(pass(20, unchecked), nothing);
        assert_eq!(pass(40, ClusterSnapshot::complete(&first)), nothing);
        assert_eq!(pass(41, ClusterSnapshot::complete(&[])), nothing);
        assert_eq!(pass(51, ClusterSnapshot::complete(&[])), ["resolve web"]);
        // Once its kind is checked the engine knows best: an alert it does not follow is told
        // again if its problem comes.
        engine.recall_open(&cluster(), at(52), [(&db, true)]);
        let problems = [node("db")];
        let events = engine.observe(&cluster(), at(53), ClusterSnapshot::complete(&problems));
        assert_eq!(events.unwrap().len(), 1);
    }
}

/// Hidden groups have a bound of their own, on this path as when a problem is found.
#[test]
fn hidden_groups_take_no_room_from_an_alert_of_an_earlier_run() {
    let mut engine = AlertEngine::new(config());
    let keys: Vec<AlertKey> = (0..MAX_TRACKED_PER_CLUSTER)
        .map(|i| {
            let subject = ProblemSubject::Pod {
                namespace: "app".into(),
                name: format!("p{i}"),
                uid: None,
            };
            AlertKey::of(ProblemKind::PodPending, &subject, None)
        })
        .collect();
    let web = keys[0].clone();
    engine.recall(&cluster(), at(0), keys[1..].iter().map(|key| (key, true)));
    engine.recall_open(&cluster(), at(0), [(&web, true)]);
    let open = engine.open(CLUSTER);
    assert_eq!(open.len(), 1, "{open:?}");
    assert_eq!(open[0].key, web);
}
