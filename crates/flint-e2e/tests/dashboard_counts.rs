//! UP-65: the dashboard's problem counts against the fake API server, with no view open. The
//! counts come from the telemetry feed the overview reads, so these tests read that feed.
//!
//! Not here, and why: the click-through to the filtered list and the tiles (the app's automation
//! state shows only the activity feed (UP-68), so `ui/dashboard_tests.rs` covers them), the usage tiles
//! and thresholds of UP-66 and UP-67 (the app tests in `app/dashboard_usage.rs` and
//! `app/dashboard_thresholds.rs`), the diagram of UP-62 to UP-64 and the cluster summary tool of
//! UP-17 (not built, see docs/USER-PATHS.md).

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use flint_core::dashboard::{ProblemCategory, count_pending_claims, count_recent_warnings};
use flint_core::metrics_trend::TrendStore;
use flint_core::problem_objects::ObjectKind;
use flint_core::problems::WORKLOAD_HOLD_DOWN;
use flint_core::telemetry::{
    Availability, Telemetry, TelemetrySnapshot, TelemetryTiming, start_for_tests,
};
use flint_core::{ProblemKind, ProblemSubject, Scaler, ScalingIssue};
use flint_e2e::fake_api::clock::FIXTURE_NOW_SECONDS;
use flint_e2e::fake_api::fixtures::{
    FIXTURES_DIR, copy_with_karpenter, copy_with_keda, node_claims, node_pools, scaled_objects,
};
use flint_e2e::fake_api::{CONTEXT, FakeApiServer, FakePod, Gvr, Options, WatchStep};
use k8s_openapi::jiff::Timestamp;
use serde_json::{Value, json};

const WAIT: Duration = Duration::from_secs(30);

/// A fixture time `minutes` before the fixtures' "now", which the server moves to its start.
fn ago(minutes: i64) -> String {
    Timestamp::from_second(FIXTURE_NOW_SECONDS - minutes * 60)
        .unwrap()
        .to_string()
}

async fn start(server: &FakeApiServer) -> Telemetry {
    let timing = TelemetryTiming {
        evaluate_every: Duration::from_millis(100),
        evaluate_gap: Duration::from_millis(10),
        metrics_every: Duration::from_millis(100),
        backoff_min: Duration::from_millis(20),
        backoff_max: Duration::from_millis(200),
        ..TelemetryTiming::default()
    };
    start_for_tests(
        &server.kubeconfig(None),
        CONTEXT,
        Arc::new(Mutex::new(TrendStore::new())),
        timing,
    )
    .await
    .unwrap()
}

/// Waits for a snapshot `check` accepts.
async fn until(
    feed: &mut Telemetry,
    what: &str,
    check: impl Fn(&TelemetrySnapshot) -> bool,
) -> Arc<TelemetrySnapshot> {
    until_within(feed, WAIT, what, check).await
}

/// [`until`] with its own time limit.
async fn until_within(
    feed: &mut Telemetry,
    limit: Duration,
    what: &str,
    check: impl Fn(&TelemetrySnapshot) -> bool,
) -> Arc<TelemetrySnapshot> {
    let waited = tokio::time::timeout(limit, async {
        loop {
            let latest = feed.latest();
            if check(&latest) {
                return latest;
            }
            assert!(feed.changed().await, "the feed ended");
        }
    })
    .await;
    waited.unwrap_or_else(|_| panic!("timed out on {what}: {:#?}", feed.latest()))
}

/// The counts the watched kinds give: failing pods, not-ready nodes, failed jobs, short
/// workloads and HPAs, once the feed has read them all.
fn watched_counts(snapshot: &TelemetrySnapshot) -> Option<[u32; 5]> {
    if snapshot.availability != Availability::Checked {
        return None;
    }
    let mut all = [0; 5];
    for (slot, category) in all.iter_mut().zip([
        ProblemCategory::FailingPods,
        ProblemCategory::NotReadyNodes,
        ProblemCategory::FailedJobs,
        ProblemCategory::ShortWorkloads,
        ProblemCategory::Hpas,
    ]) {
        *slot = snapshot.counts.get(category)?;
    }
    Some(all)
}

fn plus(base: [u32; 5], extra: [u32; 5]) -> [u32; 5] {
    std::array::from_fn(|i| base[i] + extra[i])
}

fn plus2(base: [u32; 2], extra: [u32; 2]) -> [u32; 2] {
    std::array::from_fn(|i| base[i] + extra[i])
}

/// The warning events of the last hour and the pending claims, as the polled reads give them.
fn polled_counts(feed: &Telemetry) -> Option<[u32; 2]> {
    let reads = feed.side_reads();
    let warnings = count_recent_warnings(reads.warning_events.current()?, Timestamp::now());
    let claims = count_pending_claims(reads.pending_claims.current()?);
    Some([warnings, claims])
}

/// What a fresh feed reports once every category has been read: the problems and counts of the
/// watched kinds, and the polled warnings and claims. The fake server's objects change silently,
/// so each reading is a new feed; the live following of pods is `telemetry.rs`.
async fn dashboard(server: &FakeApiServer) -> (Arc<TelemetrySnapshot>, [u32; 5], [u32; 2]) {
    let mut feed = start(server).await;
    let snapshot = until(&mut feed, "the first full read", |s| {
        watched_counts(s).is_some()
    })
    .await;
    let watched = watched_counts(&snapshot).expect("counted");
    let polled = tokio::time::timeout(WAIT, async {
        loop {
            if let Some(polled) = polled_counts(&feed) {
                return polled;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the polled reads answer");
    feed.stop().await;
    (snapshot, watched, polled)
}

fn object(
    api_version: &str,
    kind: &str,
    namespace: Option<&str>,
    name: &str,
    rest: Value,
) -> Value {
    let mut metadata =
        json!({"name": name, "uid": format!("uid-{name}"), "creationTimestamp": ago(600)});
    if let Some(namespace) = namespace {
        metadata["namespace"] = json!(namespace);
    }
    let mut object = json!({"apiVersion": api_version, "kind": kind, "metadata": metadata});
    for (key, value) in rest.as_object().unwrap() {
        object[key] = value.clone();
    }
    object
}

/// A condition that changed two hours ago, past every grace period.
fn condition(condition_type: &str, status: &str, reason: &str) -> Value {
    json!({"type": condition_type, "status": status, "reason": reason,
           "lastTransitionTime": ago(120), "lastUpdateTime": ago(120)})
}

fn failing_pod(name: &str, reason: &str) -> FakePod {
    let pod = FakePod::new("demo", name, &["app"]);
    if reason == "CrashLoopBackOff" {
        pod.restarted("app")
            .restarted("app")
            .restarted("app")
            .restarted("app")
            .waiting("app", reason)
    } else {
        pod.waiting("app", reason)
    }
}

fn node(name: &str, ready: bool) -> Value {
    let (status, reason) = if ready {
        ("True", "KubeletReady")
    } else {
        ("False", "KubeletNotReady")
    };
    object(
        "v1",
        "Node",
        None,
        name,
        json!({"status": {"conditions": [condition("Ready", status, reason)]}}),
    )
}

fn job(name: &str, failed: bool) -> Value {
    let status = if failed { "True" } else { "False" };
    object(
        "batch/v1",
        "Job",
        Some("demo"),
        name,
        json!({"status": {"conditions": [condition("Failed", status, "BackoffLimitExceeded")]}}),
    )
}

fn deployment(name: &str, available: i64) -> Value {
    let status = if available >= 3 { "True" } else { "False" };
    object(
        "apps/v1",
        "Deployment",
        Some("demo"),
        name,
        json!({
        "spec": {"replicas": 3, "selector": {}, "template": {}},
        "status": {"replicas": 3, "updatedReplicas": 3, "availableReplicas": available,
            "conditions": [
                condition("Available", status, "MinimumReplicasUnavailable"),
                condition("Progressing", "True", "NewReplicaSetAvailable"),
            ]}}),
    )
}

/// A StatefulSet of three replicas with `ready` of them ready.
fn stateful_set(name: &str, ready: i64) -> Value {
    object(
        "apps/v1",
        "StatefulSet",
        Some("demo"),
        name,
        json!({
        "spec": {"replicas": 3, "serviceName": name, "selector": {}, "template": {}},
        "status": {"replicas": 3, "readyReplicas": ready, "availableReplicas": ready,
                   "currentReplicas": 3, "updatedReplicas": 3}}),
    )
}

/// An HPA from one to five replicas whose condition `condition` changed two hours ago.
fn hpa(name: &str, min: i64, condition: Value) -> Value {
    object(
        "autoscaling/v2",
        "HorizontalPodAutoscaler",
        Some("demo"),
        name,
        json!({
        "spec": {"minReplicas": min, "maxReplicas": 5,
                 "scaleTargetRef": {"apiVersion": "apps/v1", "kind": "Deployment", "name": name}},
        "status": {"currentReplicas": 5, "desiredReplicas": 5, "conditions": [condition]}}),
    )
}

fn event(name: &str, kind: &str, minutes: i64) -> Value {
    object(
        "v1",
        "Event",
        Some("demo"),
        name,
        json!({"type": kind, "reason": "BackOff", "message": "Back-off restarting",
               "involvedObject": {"kind": "Pod", "name": "crashing", "namespace": "demo"},
               "lastTimestamp": ago(minutes), "count": 1}),
    )
}

fn claim(name: &str, phase: &str) -> Value {
    object(
        "v1",
        "PersistentVolumeClaim",
        Some("demo"),
        name,
        json!({"status": {"phase": phase}}),
    )
}

/// What a problem names, as `kind/name`.
fn subject_name(subject: &ProblemSubject) -> String {
    match subject {
        ProblemSubject::Container { pod, .. } => format!("pod/{pod}"),
        ProblemSubject::Pod { name, .. } => format!("pod/{name}"),
        ProblemSubject::Node { name, .. } => format!("node/{name}"),
        ProblemSubject::Job { name, .. } => format!("job/{name}"),
        ProblemSubject::Workload { name, .. } => format!("workload/{name}"),
        ProblemSubject::Scaler { name, .. } => format!("scaler/{name}"),
        ProblemSubject::ExternalSecrets(subject) => {
            let kind = subject.kind.qualified_plural();
            match &subject.namespace {
                Some(namespace) => format!("{kind}/{namespace}/{}", subject.name),
                None => format!("{kind}/{}", subject.name),
            }
        }
        ProblemSubject::GitOps {
            kind,
            namespace,
            name,
            ..
        } => format!("{}/{namespace}/{name}", kind.qualified_plural()),
        ProblemSubject::HelmRelease { namespace, name } => format!("helm/{namespace}/{name}"),
    }
}

fn named(snapshot: &TelemetrySnapshot, kind: ProblemKind) -> Vec<String> {
    let mut names: Vec<_> = snapshot
        .problems
        .iter()
        .filter(|p| p.kind() == kind)
        .map(|p| subject_name(&p.id.subject))
        .collect();
    names.sort();
    names
}

// covers UP-133: HPAs that cannot scale or sit at their maximum are counted and named, and an HPA
// turned off or pinned at one size is not.
// covers UP-65: each count matches what the cluster holds and names exactly those objects, and
// goes back down once they are fixed or removed.
#[tokio::test]
async fn up_65_dashboard_counts_match_the_cluster() {
    let server = FakeApiServer::start().await.unwrap();
    let (_, base, polled_base) = dashboard(&server).await;

    let nodes = Gvr::core("nodes");
    let jobs = Gvr::new("batch", "v1", "jobs");
    let deployments = Gvr::new("apps", "v1", "deployments");
    let events = Gvr::core("events");
    let claims = Gvr::core("persistentvolumeclaims");
    let hpas = Gvr::new("autoscaling", "v2", "horizontalpodautoscalers");

    // One problem of each category, and healthy twins that must not count.
    server.add_pod(failing_pod("crashing", "CrashLoopBackOff"));
    server.add_pod(failing_pod("crashing-too", "CrashLoopBackOff"));
    server.add_pod(FakePod::new("demo", "fine", &["app"]));
    server.set_object(&nodes, node("down", false));
    server.set_object(&nodes, node("up", true));
    server.set_object(&jobs, job("failed-job", true));
    server.set_object(&jobs, job("running-job", false));
    server.set_object(&deployments, deployment("short-deploy", 1));
    server.set_object(&deployments, deployment("whole-deploy", 3));
    server.set_object(&events, event("warned", "Warning", 5));
    server.set_object(&events, event("too-old", "Warning", 180));
    server.set_object(&events, event("normal", "Normal", 5));
    server.set_object(&claims, claim("waiting-claim", "Pending"));
    server.set_object(&claims, claim("bound-claim", "Bound"));
    let at_max = || condition("ScalingLimited", "True", "TooManyReplicas");
    let no_metrics = condition("ScalingActive", "False", "FailedGetResourceMetric");
    server.set_object(&hpas, hpa("blind-hpa", 1, no_metrics));
    server.set_object(&hpas, hpa("full-hpa", 1, at_max()));
    server.set_object(&hpas, hpa("pinned-hpa", 5, at_max()));
    let off = condition("ScalingActive", "False", "ScalingDisabled");
    server.set_object(&hpas, hpa("off-hpa", 1, off));

    // Failing pods, not-ready nodes, failed jobs, short workloads and HPAs; then warnings and
    // claims.
    let (snapshot, watched, polled) = dashboard(&server).await;
    assert_eq!(watched, plus(base, [2, 1, 1, 1, 2]), "{snapshot:#?}");
    assert_eq!(polled, plus2(polled_base, [1, 1]));
    assert_eq!(named(&snapshot, ProblemKind::NodeNotReady), ["node/down"]);
    assert_eq!(named(&snapshot, ProblemKind::JobFailed), ["job/failed-job"]);
    assert_eq!(
        named(&snapshot, ProblemKind::WorkloadShort),
        ["workload/short-deploy"]
    );
    let cannot_scale = ProblemKind::Scaling(Scaler::Hpa, ScalingIssue::CannotScale);
    assert_eq!(named(&snapshot, cannot_scale), ["scaler/blind-hpa"]);
    let at_maximum = ProblemKind::Scaling(Scaler::Hpa, ScalingIssue::AtMaximum);
    assert_eq!(named(&snapshot, at_maximum), ["scaler/full-hpa"]);
    let crashing = named(&snapshot, ProblemKind::CrashLoop);
    assert!(
        crashing.contains(&"pod/crashing".to_owned()),
        "{crashing:?}"
    );
    assert!(
        crashing.contains(&"pod/crashing-too".to_owned()),
        "{crashing:?}"
    );
    assert!(!crashing.contains(&"pod/fine".to_owned()), "{crashing:?}");

    // Fixing or removing each takes every count back to the start.
    server.delete_pod("demo", "crashing");
    server.delete_pod("demo", "crashing-too");
    server.set_object(&nodes, node("down", true));
    server.remove_object(&jobs, Some("demo"), "failed-job");
    server.set_object(&deployments, deployment("short-deploy", 3));
    server.remove_object(&events, Some("demo"), "warned");
    server.remove_object(&claims, Some("demo"), "waiting-claim");
    server.remove_object(&hpas, Some("demo"), "blind-hpa");
    let within = condition("ScalingLimited", "False", "DesiredWithinRange");
    server.set_object(&hpas, hpa("full-hpa", 1, within));
    let (snapshot, watched, polled) = dashboard(&server).await;
    assert_eq!(watched, base, "{snapshot:#?}");
    assert_eq!(polled, polled_base);
    assert!(server.writes().is_empty());
}

// covers UP-65: a StatefulSet that is short of ready replicas is a problem from the first read,
// but the short-workloads count leaves it out until the shortfall has lasted its hold-down (a
// pod being replaced is not an alert); a short Deployment counts at once.
#[tokio::test]
async fn up_65_a_short_stateful_set_is_not_counted_while_it_is_held_down() {
    let server = FakeApiServer::start().await.unwrap();
    let (_, base, _) = dashboard(&server).await;

    let deployments = Gvr::new("apps", "v1", "deployments");
    let stateful_sets = Gvr::new("apps", "v1", "statefulsets");
    server.set_object(&deployments, deployment("short-deploy", 1));
    server.set_object(&stateful_sets, stateful_set("short-db", 1));
    server.set_object(&stateful_sets, stateful_set("whole-db", 3));

    let (snapshot, watched, _) = dashboard(&server).await;
    // The feed knows both shortfalls, so each is a problem to list and alert on later ...
    assert_eq!(
        named(&snapshot, ProblemKind::WorkloadShort),
        ["workload/short-db", "workload/short-deploy"],
        "{snapshot:#?}"
    );
    // ... and the tile counts the Deployment only: the new feed has just seen the StatefulSet.
    assert_eq!(watched, plus(base, [0, 0, 0, 1, 0]), "{snapshot:#?}");
    assert!(server.writes().is_empty());
}

/// What core's tally gives for one category: its badge total, the category's count, the names of
/// the objects that count holds and the list kind's own count: what the sidebar badge, the tile,
/// the list it opens and the nav badge each show (#1263).
fn tally(
    snapshot: &TelemetrySnapshot,
    category: ProblemCategory,
    kind: ObjectKind,
) -> (u32, u32, Vec<String>, u32) {
    let objects = &snapshot.objects;
    let mut listed: Vec<_> = objects
        .in_category(category)
        .expect("the category was read")
        .map(|object| object.name.clone())
        .collect();
    listed.sort();
    (
        snapshot.problem_badge().expect("a kind was read").total(),
        snapshot
            .counts
            .get(category)
            .expect("the category was read"),
        listed,
        snapshot
            .kind_problems(kind)
            .expect("the kind was read")
            .count(),
    )
}

// covers #1263: a pod with two crash-looping containers is two problems but one object,
// so core's tally counts it once in its badge total, its failing-pods count, that count's objects
// and its Pods count; and a short StatefulSet still inside its hold-down is in neither the
// short-workloads count nor its objects. The app's views read these counts; its own tests check
// that each view shows them.
#[tokio::test]
async fn core_tally_counts_each_problem_object_once() {
    let server = FakeApiServer::start().await.unwrap();
    let (before, _, _) = dashboard(&server).await;
    let (badge, tile, listed, kind) =
        tally(&before, ProblemCategory::FailingPods, ObjectKind::Pods);

    let mut twin = FakePod::new("demo", "twin", &["app", "side"]);
    for container in ["app", "side"] {
        twin = twin
            .restarted(container)
            .restarted(container)
            .restarted(container)
            .restarted(container)
            .waiting(container, "CrashLoopBackOff");
    }
    server.add_pod(twin);
    let stateful_sets = Gvr::new("apps", "v1", "statefulsets");
    let deployments = Gvr::new("apps", "v1", "deployments");
    server.set_object(&stateful_sets, stateful_set("short-db", 1));
    server.set_object(&deployments, deployment("short-deploy", 1));

    let (snapshot, _, _) = dashboard(&server).await;
    assert_eq!(
        named(&snapshot, ProblemKind::CrashLoop)
            .iter()
            .filter(|name| *name == "pod/twin")
            .count(),
        2,
        "two problems, one per container: {snapshot:#?}"
    );
    let (badge_now, tile_now, listed_now, kind_now) =
        tally(&snapshot, ProblemCategory::FailingPods, ObjectKind::Pods);
    // One more object in the failing-pods count, its objects and the Pods count; the badge total
    // also takes the short Deployment, but not the settling StatefulSet.
    assert_eq!(tile_now, tile + 1, "{snapshot:#?}");
    assert_eq!(kind_now, kind + 1, "{snapshot:#?}");
    assert_eq!(listed_now.len(), listed.len() + 1);
    assert!(listed_now.contains(&"twin".to_owned()), "{listed_now:?}");
    assert_eq!(badge_now, badge + 2, "{snapshot:#?}");

    let (_, short, short_listed, _) = tally(
        &snapshot,
        ProblemCategory::ShortWorkloads,
        ObjectKind::StatefulSets,
    );
    assert!(
        snapshot
            .settling
            .iter()
            .any(|id| subject_name(&id.subject) == "workload/short-db"),
        "{snapshot:#?}"
    );
    assert_eq!(short as usize, short_listed.len(), "{snapshot:#?}");
    assert!(short_listed.contains(&"short-deploy".to_owned()));
    assert!(!short_listed.contains(&"short-db".to_owned()));
    assert_eq!(
        snapshot
            .kind_problems(ObjectKind::StatefulSets)
            .map(|tally| tally.count()),
        Some(0)
    );
    assert!(server.writes().is_empty());
}

// covers UP-65: the short-workloads count takes a short StatefulSet in once the shortfall has
// lasted its hold-down, and lets it go when the StatefulSet is whole again. The feed times the
// hold-down on its own clock, so this test waits it out. The core dashboard tests check the
// exact boundary with supplied timestamps.
#[tokio::test]
#[ignore = "waits two real minutes for the telemetry feed's StatefulSet hold-down"]
async fn up_65_a_short_stateful_set_is_counted_once_its_hold_down_has_passed() {
    let server = FakeApiServer::start().await.unwrap();
    let (_, base, _) = dashboard(&server).await;
    let short = plus(base, [0, 0, 0, 1, 0]);
    let hold_down = WORKLOAD_HOLD_DOWN.unsigned_abs();

    let stateful_sets = Gvr::new("apps", "v1", "statefulsets");
    server.set_object(&stateful_sets, stateful_set("short-db", 1));

    // One feed throughout: the hold-down starts when this feed first sees the shortfall.
    let mut feed = start(&server).await;
    let first = until(&mut feed, "the first full read", |s| {
        watched_counts(s).is_some()
    })
    .await;
    assert_eq!(watched_counts(&first), Some(base), "{first:#?}");

    let counted = until_within(&mut feed, hold_down + WAIT, "the held count", |s| {
        watched_counts(s) == Some(short)
    })
    .await;
    assert_eq!(
        named(&counted, ProblemKind::WorkloadShort),
        ["workload/short-db"]
    );

    server.set_object(&stateful_sets, stateful_set("short-db", 3));
    let row = server
        .row(&stateful_sets, Some("demo"), "short-db")
        .expect("a row");
    assert!(server.send_watch(&stateful_sets, WatchStep::Modified(row)) > 0);
    let fixed = until(&mut feed, "the count to fall", |s| {
        watched_counts(s) == Some(base)
    })
    .await;
    assert!(named(&fixed, ProblemKind::WorkloadShort).is_empty());
    feed.stop().await;
    assert!(server.writes().is_empty());
}

/// A NodePool limited to 100 CPUs, with 40 provisioned, whose conditions are `conditions`.
fn node_pool(name: &str, conditions: Value) -> Value {
    object(
        "karpenter.sh/v1",
        "NodePool",
        None,
        name,
        json!({"spec": {"limits": {"cpu": "100"},
                        "template": {"spec": {"nodeClassRef": {"name": "default"}}}},
               "status": {"resources": {"cpu": "40", "nodes": "10"}, "conditions": conditions}}),
    )
}

/// A NodeClaim of the NodePool `general`, registered two hours ago, whose `Initialized`
/// condition is `initialized`.
fn node_claim(name: &str, initialized: Value) -> Value {
    let mut claim = object(
        "karpenter.sh/v1",
        "NodeClaim",
        None,
        name,
        json!({"status": {"conditions": [
            condition("Launched", "True", "Launched"),
            condition("Registered", "True", "Registered"),
            initialized,
        ]}}),
    );
    claim["metadata"]["ownerReferences"] = json!([{
        "apiVersion": "karpenter.sh/v1", "kind": "NodePool", "name": "general",
        "uid": "uid-general", "blockOwnerDeletion": true}]);
    claim
}

// covers UP-137: a NodePool not ready and a NodeClaim whose node never initializes are counted
// together, one problem each under its own kind; a NodeClaim waiting on a node that is not ready
// is left to the node, and a cluster without Karpenter has a hidden zero.
#[tokio::test]
async fn up_137_karpenter_problems_are_counted_together() {
    let plain = FakeApiServer::start().await.unwrap();
    let (snapshot, _, _) = dashboard(&plain).await;
    assert_eq!(snapshot.counts.get(ProblemCategory::Karpenter), Some(0));
    assert!(snapshot.unchecked.is_empty(), "{:?}", snapshot.unchecked);

    let fixtures = tempfile::tempdir().unwrap();
    copy_with_karpenter(Path::new(FIXTURES_DIR), fixtures.path()).unwrap();
    let server = FakeApiServer::start_with(Options {
        fixtures: fixtures.path().to_owned(),
        ..Options::default()
    })
    .await
    .unwrap();
    let (_, base, _) = dashboard(&server).await;
    let healthy = json!([
        condition("Ready", "True", "Ready"),
        condition("NodeClassReady", "True", "Ready"),
        condition("NodeRegistrationHealthy", "True", "Ready"),
    ]);
    server.set_object(&node_pools(), node_pool("general", healthy));
    let mut class = condition("NodeClassReady", "False", "NodeClassNotFound");
    class["message"] = json!("EC2NodeClass \"gpu\" not found");
    let broken = json!([condition("Ready", "False", "NodeClassReady"), class]);
    server.set_object(&node_pools(), node_pool("gpu", broken));
    let stuck = condition("Initialized", "Unknown", "StartupTaintsExist");
    server.set_object(&node_claims(), node_claim("general-stuck", stuck));
    let done = condition("Initialized", "True", "Initialized");
    server.set_object(&node_claims(), node_claim("general-done", done));
    let waiting = condition("Initialized", "Unknown", "NodeNotReady");
    server.set_object(&node_claims(), node_claim("general-waiting", waiting));

    let (snapshot, watched, _) = dashboard(&server).await;
    assert_eq!(watched, base, "{snapshot:#?}");
    assert_eq!(snapshot.counts.get(ProblemCategory::Karpenter), Some(2));
    let pool_cannot = ProblemKind::Scaling(Scaler::NodePool, ScalingIssue::CannotScale);
    assert_eq!(named(&snapshot, pool_cannot), ["scaler/gpu"]);
    // The problem says what the NodeClass condition says, its quoted name hidden.
    let gpu = snapshot
        .problems
        .iter()
        .find(|p| p.kind() == pool_cannot)
        .unwrap();
    assert_eq!(
        gpu.description(),
        "NodePool cannot launch nodes: its NodeClass is not ready \u{2014} EC2NodeClass \"…\" not found"
    );
    let claim_stuck = ProblemKind::Scaling(Scaler::NodeClaim, ScalingIssue::CannotScale);
    assert_eq!(named(&snapshot, claim_stuck), ["scaler/general-stuck"]);
    assert!(server.writes().is_empty());
}

/// A ScaledObject whose conditions are `conditions`.
fn scaled_object(name: &str, conditions: Value) -> Value {
    object(
        "keda.sh/v1alpha1",
        "ScaledObject",
        Some("demo"),
        name,
        json!({"spec": {"scaleTargetRef": {"name": name}, "minReplicaCount": 1,
                        "maxReplicaCount": 5},
               "status": {"conditions": conditions}}),
    )
}

/// An HPA as [`hpa`] makes, owned by the ScaledObject `owner` as KEDA owns the HPAs it makes.
fn keda_hpa(name: &str, owner: &str, condition: Value) -> Value {
    let mut hpa = hpa(name, 1, condition);
    hpa["metadata"]["ownerReferences"] = json!([{
        "apiVersion": "keda.sh/v1alpha1", "kind": "ScaledObject", "name": owner,
        "uid": format!("uid-{owner}"), "controller": true, "blockOwnerDeletion": true}]);
    hpa
}

// covers UP-136: an HPA a ScaledObject owns gives one KEDA problem, matched by owner and not by
// name, a paused ScaledObject gives none, a cluster without KEDA has a hidden zero, and the
// counts of HPAs and KEDA stay apart.
#[tokio::test]
async fn up_136_keda_problems_are_counted_apart_from_hpas() {
    // No KEDA in the recorded cluster: a known zero, and the cluster fully checked.
    let plain = FakeApiServer::start().await.unwrap();
    let (snapshot, _, _) = dashboard(&plain).await;
    assert_eq!(snapshot.counts.get(ProblemCategory::Keda), Some(0));
    assert!(snapshot.unchecked.is_empty(), "{:?}", snapshot.unchecked);

    let fixtures = tempfile::tempdir().unwrap();
    copy_with_keda(Path::new(FIXTURES_DIR), fixtures.path()).unwrap();
    let server = FakeApiServer::start_with(Options {
        fixtures: fixtures.path().to_owned(),
        ..Options::default()
    })
    .await
    .unwrap();
    let (_, base, _) = dashboard(&server).await;
    let hpas = Gvr::new("autoscaling", "v2", "horizontalpodautoscalers");
    let ready = || json!([condition("Ready", "True", "ScaledObjectReady")]);
    let at_max = || condition("ScalingLimited", "True", "TooManyReplicas");

    server.set_object(&scaled_objects(), scaled_object("busy", ready()));
    server.set_object(&hpas, keda_hpa("keda-hpa-busy", "busy", at_max()));
    let paused = json!([
        condition("Ready", "True", "ScaledObjectReady"),
        condition("Paused", "True", "ScaledObjectPaused")
    ]);
    server.set_object(&scaled_objects(), scaled_object("resting", paused));
    server.set_object(&hpas, keda_hpa("keda-hpa-resting", "resting", at_max()));
    // Named like a ScaledObject's HPA, but not owned by one.
    server.set_object(&hpas, hpa("keda-hpa-lookalike", 1, at_max()));
    // Failing for less than the grace.
    let failing = json!([condition("Ready", "False", "TriggerError")]);
    server.set_object(&scaled_objects(), scaled_object("new-failure", failing));

    let (snapshot, watched, _) = dashboard(&server).await;
    assert_eq!(watched, plus(base, [0, 0, 0, 0, 1]), "{snapshot:#?}");
    assert_eq!(snapshot.counts.get(ProblemCategory::Keda), Some(1));
    let keda_at_max = ProblemKind::Scaling(Scaler::Keda, ScalingIssue::AtMaximum);
    assert_eq!(named(&snapshot, keda_at_max), ["scaler/busy"]);
    let hpa_at_max = ProblemKind::Scaling(Scaler::Hpa, ScalingIssue::AtMaximum);
    assert_eq!(named(&snapshot, hpa_at_max), ["scaler/keda-hpa-lookalike"]);
    let keda_cannot = ProblemKind::Scaling(Scaler::Keda, ScalingIssue::CannotScale);
    assert!(named(&snapshot, keda_cannot).is_empty());
    assert!(server.writes().is_empty());
}

// covers UP-141
#[tokio::test]
async fn up_141_dashboard_groups_large_inventory_and_checks_only_eligible_targets() {
    use flint_core::external_secrets::EsKind;
    use flint_core::problems::ExternalSecretsIssue;
    use flint_e2e::fake_api::Verb;
    use flint_e2e::fake_api::fixtures::{
        copy_with_external_secrets, external_secrets_gvr, external_secrets_object,
    };

    let fixtures = tempfile::tempdir().unwrap();
    let version = "v1beta1";
    copy_with_external_secrets(Path::new(FIXTURES_DIR), fixtures.path(), version).unwrap();
    let server = FakeApiServer::start_with(Options {
        fixtures: fixtures.path().to_owned(),
        ..Options::default()
    })
    .await
    .unwrap();
    let condition = |ready| {
        json!({"conditions": [{
        "type": "Ready", "status": if ready { "True" } else { "False" },
        "reason": if ready { "SecretSynced" } else { "SecretSyncedError" },
        "message": "provider message sentinel",
    }], "refreshTime": ago(10)})
    };
    let stores = external_secrets_gvr(version, EsKind::SecretStore);
    let external = external_secrets_gvr(version, EsKind::ExternalSecret);
    for i in 0..50 {
        server.set_object(
            &stores,
            external_secrets_object(
                version,
                EsKind::SecretStore,
                &format!("vault-{i}"),
                condition(false),
            ),
        );
    }
    for i in 0..2000 {
        let eligible = i < 100;
        let mut row = external_secrets_object(
            version,
            EsKind::ExternalSecret,
            &format!("secret-{i:04}"),
            condition(eligible),
        );
        row["spec"] = json!({
            "secretStoreRef": {"name": format!("vault-{}", i % 50)},
            "target": {"name": format!("target-{}", if eligible { i % 4 } else { i })},
            "refreshInterval": "1h",
        });
        server.set_object(&external, row);
    }

    let mut feed = start(&server).await;
    let snapshot = until(&mut feed, "complete External Secrets counts", |s| {
        s.counts.get(ProblemCategory::ExternalSecrets) == Some(50)
            && s.grouped_external_secrets.len() == 2000
    })
    .await;
    let grouped: Vec<_> = snapshot
        .problems
        .iter()
        .filter(|p| {
            p.kind()
                == ProblemKind::ExternalSecrets(
                    EsKind::SecretStore,
                    ExternalSecretsIssue::StoreNotReady,
                )
        })
        .collect();
    assert_eq!(grouped.len(), 50);
    assert!(grouped.iter().all(|p| p.affected == 40));
    assert!(!format!("{grouped:?}").contains("provider message sentinel"));
    feed.stop().await;

    let requests = server.requests();
    let secret_requests: Vec<_> = requests
        .iter()
        .filter(|r| r.is_about(&Gvr::core("secrets")))
        // The problem feed's watch of Helm's own records, by their label.
        .filter(|r| r.parsed_query().label_selector.as_deref() != Some("owner=helm"))
        .collect();
    assert_eq!(
        secret_requests.len(),
        4,
        "unexpected number of list requests"
    );
    let mut selectors = Vec::new();
    for request in secret_requests {
        assert_eq!(request.verb, Verb::List);
        assert_eq!(request.path, "/api/v1/namespaces/demo/secrets");
        assert!(request.accept.contains("as=PartialObjectMetadataList"));
        selectors.push(request.parsed_query().field_selector.unwrap());
    }
    selectors.sort_unstable();
    assert_eq!(
        selectors,
        (0..4)
            .map(|i| format!("metadata.name=target-{i}"))
            .collect::<Vec<_>>()
    );
    // 2,000 items fit in four pages of the preferred-version list.
    assert_eq!(
        requests
            .iter()
            .filter(|r| r.is_about(&external) && r.verb == Verb::List)
            .count(),
        4
    );
    assert!(
        requests
            .iter()
            .all(|r| !r.path.starts_with("/apis/external-secrets.io/v1/"))
    );
    assert!(server.writes().is_empty());
}
