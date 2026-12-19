//! The telemetry feed against the fake API server: problems with no view open, live changes,
//! relists, real failures reported as "cannot be checked", metrics into trends, and a clean stop.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use flint_core::dashboard::ProblemCategory;
use flint_core::metrics::MetricsError;
use flint_core::metrics_trend::{TrendResource, TrendScope, TrendStore};
use flint_core::problems::HelmIssue;
use flint_core::telemetry::{
    Availability, FailureCause, KindCheck, MetricsCheck, SideReads, Telemetry, TelemetrySnapshot,
    TelemetryTiming, UsageRead, VersionCheck, WatchedKind, start_for_tests,
};
use flint_core::{ProblemKind, ProblemSubject, Scaler, ScalingIssue};
use flint_e2e::fake_api::fixtures::{
    FIXTURES_DIR, copy_with_karpenter, copy_with_keda, node_claims, node_pools, scaled_objects,
};
use flint_e2e::fake_api::{
    CONTEXT, FakeApiServer, FakePod, Fault, Gvr, Options, Verb, WatchStep, helm_release_config_map,
    helm_release_secret,
};

const WAIT: Duration = Duration::from_secs(30);

fn timing() -> TelemetryTiming {
    TelemetryTiming {
        evaluate_every: Duration::from_millis(100),
        evaluate_gap: Duration::from_millis(10),
        metrics_every: Duration::from_millis(100),
        backoff_min: Duration::from_millis(20),
        backoff_max: Duration::from_millis(200),
        ..TelemetryTiming::default()
    }
}

fn trends() -> Arc<Mutex<TrendStore>> {
    Arc::new(Mutex::new(TrendStore::new()))
}

async fn start(server: &FakeApiServer, trends: &Arc<Mutex<TrendStore>>) -> Telemetry {
    start_for_tests(
        &server.kubeconfig(None),
        CONTEXT,
        Arc::clone(trends),
        timing(),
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
    let waited = tokio::time::timeout(WAIT, async {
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

fn crash_looping(name: &str) -> FakePod {
    FakePod::new("demo", name, &["app"])
        .restarted("app")
        .restarted("app")
        .restarted("app")
        .restarted("app")
        .waiting("app", "CrashLoopBackOff")
}

fn reports_pod(snapshot: &TelemetrySnapshot, name: &str) -> bool {
    snapshot.problems.iter().any(|problem| {
        problem.kind() == ProblemKind::CrashLoop
            && matches!(&problem.id.subject, ProblemSubject::Container { pod, .. } if pod == name)
    })
}

fn checked(snapshot: &TelemetrySnapshot) -> bool {
    snapshot.availability == Availability::Checked
}

fn watched_gvrs() -> [Gvr; 10] {
    [
        Gvr::core("pods"),
        Gvr::core("nodes"),
        Gvr::new("batch", "v1", "jobs"),
        Gvr::new("apps", "v1", "deployments"),
        Gvr::new("apps", "v1", "statefulsets"),
        Gvr::new("apps", "v1", "daemonsets"),
        Gvr::new("apps", "v1", "replicasets"),
        Gvr::new("autoscaling", "v2", "horizontalpodautoscalers"),
        // Helm's release storage, as metadata only.
        Gvr::core("secrets"),
        Gvr::core("configmaps"),
    ]
}

#[tokio::test]
async fn problems_follow_the_cluster_with_no_view_open() {
    let server = FakeApiServer::start().await.unwrap();
    server.add_pod(crash_looping("listed"));
    let store = trends();
    let mut feed = start(&server, &store).await;

    let first = until(&mut feed, "the first read", |s| {
        checked(s) && reports_pod(s, "listed")
    })
    .await;
    let failing = first.counts.get(ProblemCategory::FailingPods).unwrap();
    assert!(failing >= 1);
    assert_eq!(first.counts.get(ProblemCategory::WarningEvents), None);
    assert_eq!(first.counts.get(ProblemCategory::PendingClaims), None);

    server.add_pod(crash_looping("arrived"));
    until(&mut feed, "a pod that arrives", |s| {
        reports_pod(s, "arrived")
    })
    .await;

    server.delete_pod("demo", "arrived");
    until(&mut feed, "a pod that goes", |s| !reports_pod(s, "arrived")).await;

    feed.stop().await;
    assert!(server.writes().is_empty());
}

#[tokio::test]
async fn it_reads_only_the_watched_kinds_and_metrics() {
    let server = FakeApiServer::start().await.unwrap();
    let store = trends();
    let mut feed = start(&server, &store).await;
    until(&mut feed, "the first read", |s| {
        checked(s) && matches!(s.metrics, MetricsCheck::Current { .. })
    })
    .await;
    tokio::time::timeout(WAIT, async {
        while !polls_answered(&feed.side_reads()) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("every poll answers");
    feed.stop().await;

    let events = Gvr::core("events").collection_path(None);
    let polled = [
        Gvr::core("persistentvolumeclaims").collection_path(None),
        "/apis/metrics.k8s.io/v1beta1/pods".to_owned(),
        "/apis/metrics.k8s.io/v1beta1/nodes".to_owned(),
    ];
    let watched: Vec<String> = watched_gvrs()
        .iter()
        .map(|gvr| gvr.collection_path(None))
        .chain(["/version".to_owned()])
        .collect();
    let keda = scaled_objects().collection_path(None);
    let requests = server.requests();
    for request in &requests {
        assert_eq!(request.method, "GET", "{}", request.path);
        if request.path == events {
            assert_eq!(request.verb, Verb::List, "{request}");
            assert_eq!(
                request.parsed_query().field_selector.as_deref(),
                Some("type=Warning"),
                "{request}"
            );
        } else if polled.contains(&request.path) {
            assert_eq!(request.verb, Verb::List, "{request}");
        } else if request.path == "/apis" {
            // Discovery, asked whether the cluster serves ScaledObjects, NodePools and NodeClaims.
        } else {
            assert!(
                watched.contains(&request.path),
                "unexpected read of {}",
                request.path
            );
        }
    }
    assert!(requests.iter().any(|r| r.path == events));
    // The recorded cluster does not serve ScaledObjects, which discovery says: never read.
    assert!(
        !requests.iter().any(|r| r.path.starts_with(&keda)),
        "ScaledObjects were read on a cluster without KEDA"
    );
    for gvr in [node_pools(), node_claims()] {
        let karpenter = gvr.collection_path(None);
        assert!(
            !requests.iter().any(|r| r.path.starts_with(&karpenter)),
            "{karpenter} was read on a cluster without Karpenter"
        );
    }
}

/// Whether the polled reads have each succeeded once.
fn polls_answered(reads: &SideReads) -> bool {
    reads.warning_events.current().is_some()
        && reads.pending_claims.current().is_some()
        && matches!(reads.pod_usage, UsageRead::Current(_))
        && matches!(reads.node_usage, UsageRead::Current(_))
}

#[tokio::test]
async fn a_relist_after_an_expired_watch_catches_up() {
    let server = FakeApiServer::start().await.unwrap();
    let store = trends();
    let mut feed = start(&server, &store).await;
    until(&mut feed, "the first read", checked).await;

    let pods = Gvr::core("pods");
    server.wait_for_watches(&pods, 1, WAIT).await.unwrap();
    let lists = pod_lists(&server);
    server.send_watch(&pods, WatchStep::Expired);
    server.add_pod(crash_looping("during-relist"));
    until(&mut feed, "the relist", |s| {
        checked(s) && reports_pod(s, "during-relist")
    })
    .await;
    assert!(pod_lists(&server) > lists, "no new list after the 410");
    feed.stop().await;
}

fn pod_lists(server: &FakeApiServer) -> usize {
    let pods = Gvr::core("pods");
    server
        .requests()
        .iter()
        .filter(|r| r.is_about(&pods) && r.verb == Verb::List)
        .count()
}

#[tokio::test]
async fn recovery_expires_while_the_first_retry_is_still_asleep() {
    let server = FakeApiServer::start().await.unwrap();
    let store = trends();
    let timing = TelemetryTiming {
        relist_recovery: Duration::from_millis(100),
        backoff_min: Duration::from_secs(5),
        backoff_max: Duration::from_secs(5),
        ..timing()
    };
    let mut feed = start_for_tests(
        &server.kubeconfig(None),
        CONTEXT,
        Arc::clone(&store),
        timing,
    )
    .await
    .unwrap();
    until(&mut feed, "the first read", checked).await;
    let pods = Gvr::core("pods");
    server.wait_for_watches(&pods, 1, WAIT).await.unwrap();
    let before = pod_lists(&server);
    server.send_watch(&pods, WatchStep::Expired);
    tokio::time::timeout(
        Duration::from_secs(3),
        until(&mut feed, "stale during backoff", |s| {
            matches!(s.kind(WatchedKind::Pods), KindCheck::Failed(_))
        }),
    )
    .await
    .expect("coverage should expire before retry");
    assert_eq!(pod_lists(&server), before);
    feed.stop().await;
}

#[tokio::test]
async fn a_relist_that_keeps_expiring_stops_counting_as_current() {
    let server = FakeApiServer::start().await.unwrap();
    let store = trends();
    let timing = TelemetryTiming {
        relist_recovery: Duration::from_millis(200),
        ..timing()
    };
    let kubeconfig = server.kubeconfig(None);
    let mut feed = start_for_tests(&kubeconfig, CONTEXT, Arc::clone(&store), timing)
        .await
        .unwrap();
    until(&mut feed, "the first read", checked).await;

    let pods = Gvr::core("pods");
    server.wait_for_watches(&pods, 1, WAIT).await.unwrap();
    server.inject(Fault::status(410).on(&pods).verb(Verb::List));
    server.send_watch(&pods, WatchStep::Expired);
    let stale = until(&mut feed, "the kind going unknown", |s| {
        matches!(s.kind(WatchedKind::Pods), KindCheck::Failed(_))
    })
    .await;
    assert_eq!(stale.counts.get(ProblemCategory::FailingPods), None);

    server.clear_faults();
    until(&mut feed, "the recovery", checked).await;
    feed.stop().await;
}

#[tokio::test]
async fn an_expired_login_is_reported_and_recovers() {
    let server = FakeApiServer::start().await.unwrap();
    let store = trends();
    let mut feed = start(&server, &store).await;
    until(&mut feed, "the first read", checked).await;

    server.inject(Fault::status(401));
    for gvr in watched_gvrs() {
        server.send_watch(&gvr, WatchStep::Drop);
    }
    let lost = until(&mut feed, "the failure", |s| {
        matches!(s.availability, Availability::CannotBeChecked(_))
    })
    .await;
    let Availability::CannotBeChecked(Some(failure)) = &lost.availability else {
        panic!("{:?}", lost.availability);
    };
    assert_eq!(failure.cause, FailureCause::LoginFailed);
    for category in ProblemCategory::ALL {
        assert_eq!(lost.counts.get(category), None, "{category:?}");
    }
    assert!(lost.problems.is_empty());

    server.clear_faults();
    until(&mut feed, "the recovery", checked).await;
    feed.stop().await;
}

// covers UP-133: HPAs it may not read are "cannot be checked", never a healthy zero.
#[tokio::test]
async fn hpas_it_may_not_read_are_unknown_never_zero() {
    let server = FakeApiServer::start().await.unwrap();
    let hpas = Gvr::new("autoscaling", "v2", "horizontalpodautoscalers");
    server.inject(Fault::forbidden().on(&hpas).verb(Verb::List));
    let store = trends();
    let mut feed = start(&server, &store).await;

    // Every other kind read, so only the autoscaler kinds can be unchecked.
    let partial = until(&mut feed, "the partial read", |s| {
        s.availability == Availability::Partial
            && matches!(
                s.kind(WatchedKind::HorizontalPodAutoscalers),
                KindCheck::Failed(_)
            )
            && s.kinds.iter().all(|(kind, check)| {
                *kind == WatchedKind::HorizontalPodAutoscalers || check.known(*kind)
            })
    })
    .await;
    let KindCheck::Failed(failure) = partial.kind(WatchedKind::HorizontalPodAutoscalers) else {
        unreachable!();
    };
    assert_eq!(failure.cause, FailureCause::Forbidden);
    assert_eq!(partial.counts.get(ProblemCategory::Hpas), None);
    assert!(
        partial
            .unchecked
            .iter()
            .all(|kind| matches!(kind, ProblemKind::Scaling(..)))
    );
    assert_eq!(partial.unchecked.len(), 2);
    feed.stop().await;
}

// covers UP-136: ScaledObjects it may not read are "cannot be checked", never a healthy zero, on
// a cluster that serves KEDA.
#[tokio::test]
async fn scaled_objects_it_may_not_read_are_unknown_never_zero() {
    let fixtures = tempfile::tempdir().unwrap();
    copy_with_keda(Path::new(FIXTURES_DIR), fixtures.path()).unwrap();
    let server = FakeApiServer::start_with(Options {
        fixtures: fixtures.path().to_owned(),
        ..Options::default()
    })
    .await
    .unwrap();
    server.inject(Fault::forbidden().on(&scaled_objects()).verb(Verb::List));
    let store = trends();
    let mut feed = start(&server, &store).await;

    let partial = until(&mut feed, "the partial read", |s| {
        s.availability == Availability::Partial
            && matches!(s.kind(WatchedKind::ScaledObjects), KindCheck::Failed(_))
            && s.kinds
                .iter()
                .all(|(kind, check)| *kind == WatchedKind::ScaledObjects || check.known(*kind))
    })
    .await;
    let KindCheck::Failed(failure) = partial.kind(WatchedKind::ScaledObjects) else {
        unreachable!();
    };
    assert_eq!(failure.cause, FailureCause::Forbidden);
    assert_eq!(partial.counts.get(ProblemCategory::Keda), None);
    assert_eq!(partial.counts.get(ProblemCategory::Hpas), Some(0));
    assert_eq!(
        partial.unchecked,
        [
            ProblemKind::Scaling(Scaler::Keda, ScalingIssue::CannotScale),
            ProblemKind::Scaling(Scaler::Keda, ScalingIssue::AtMaximum),
        ]
    );
    feed.stop().await;
}

// covers UP-136: on a cluster whose discovery lists no ScaledObjects, they are a known zero and
// are never listed, so an identity that may not list them (refused before the server looks for
// the kind) still gets that zero.
#[tokio::test]
async fn scaled_objects_missing_from_discovery_are_a_known_zero_and_never_listed() {
    let fixtures = tempfile::tempdir().unwrap();
    copy_with_keda(Path::new(FIXTURES_DIR), fixtures.path()).unwrap();
    let server = FakeApiServer::start_with(Options {
        fixtures: fixtures.path().to_owned(),
        hidden: vec![scaled_objects()],
        ..Options::default()
    })
    .await
    .unwrap();
    let store = trends();
    let mut feed = start(&server, &store).await;
    let snapshot = until(&mut feed, "the first read", checked).await;
    assert_eq!(snapshot.counts.get(ProblemCategory::Keda), Some(0));
    assert!(snapshot.unchecked.is_empty(), "{:?}", snapshot.unchecked);
    let KindCheck::Failed(failure) = snapshot.kind(WatchedKind::ScaledObjects) else {
        panic!("{:?}", snapshot.kind(WatchedKind::ScaledObjects));
    };
    assert_eq!(failure.cause, FailureCause::NotServed);
    feed.stop().await;
    let keda = scaled_objects().collection_path(None);
    assert!(!server.requests().iter().any(|r| r.path.starts_with(&keda)));
}

// covers UP-137: NodeClaims it may not read make the Karpenter count "cannot be checked", never
// a healthy zero, on a cluster that serves Karpenter, though NodePools are still read.
#[tokio::test]
async fn node_claims_it_may_not_read_are_unknown_never_zero() {
    let fixtures = tempfile::tempdir().unwrap();
    copy_with_karpenter(Path::new(FIXTURES_DIR), fixtures.path()).unwrap();
    let server = FakeApiServer::start_with(Options {
        fixtures: fixtures.path().to_owned(),
        ..Options::default()
    })
    .await
    .unwrap();
    server.inject(Fault::forbidden().on(&node_claims()).verb(Verb::List));
    let store = trends();
    let mut feed = start(&server, &store).await;

    let partial = until(&mut feed, "the partial read", |s| {
        s.availability == Availability::Partial
            && matches!(s.kind(WatchedKind::NodeClaims), KindCheck::Failed(_))
            && *s.kind(WatchedKind::NodePools) == KindCheck::Current
            && s.kinds
                .iter()
                .all(|(kind, check)| *kind == WatchedKind::NodeClaims || check.known(*kind))
    })
    .await;
    let KindCheck::Failed(failure) = partial.kind(WatchedKind::NodeClaims) else {
        unreachable!();
    };
    assert_eq!(failure.cause, FailureCause::Forbidden);
    // One count for NodePools and NodeClaims: unknown while either is.
    assert_eq!(partial.counts.get(ProblemCategory::Karpenter), None);
    assert_eq!(
        partial.unchecked,
        [
            ProblemKind::Scaling(Scaler::NodePool, ScalingIssue::CannotScale),
            ProblemKind::Scaling(Scaler::NodePool, ScalingIssue::AtMaximum),
            ProblemKind::Scaling(Scaler::NodeClaim, ScalingIssue::CannotScale),
        ]
    );
    feed.stop().await;
}

// covers UP-137: on a cluster whose discovery lists no Karpenter, NodePools and NodeClaims are
// known zeros and are never listed.
#[tokio::test]
async fn karpenter_missing_from_discovery_is_a_known_zero_and_never_listed() {
    let fixtures = tempfile::tempdir().unwrap();
    copy_with_karpenter(Path::new(FIXTURES_DIR), fixtures.path()).unwrap();
    let server = FakeApiServer::start_with(Options {
        fixtures: fixtures.path().to_owned(),
        hidden: vec![node_pools(), node_claims()],
        ..Options::default()
    })
    .await
    .unwrap();
    let store = trends();
    let mut feed = start(&server, &store).await;
    let snapshot = until(&mut feed, "the first read", checked).await;
    assert_eq!(snapshot.counts.get(ProblemCategory::Karpenter), Some(0));
    assert!(snapshot.unchecked.is_empty(), "{:?}", snapshot.unchecked);
    for kind in [WatchedKind::NodePools, WatchedKind::NodeClaims] {
        let KindCheck::Failed(failure) = snapshot.kind(kind) else {
            panic!("{:?}", snapshot.kind(kind));
        };
        assert_eq!(failure.cause, FailureCause::NotServed);
    }
    feed.stop().await;
    for gvr in [node_pools(), node_claims()] {
        let path = gvr.collection_path(None);
        assert!(!server.requests().iter().any(|r| r.path.starts_with(&path)));
    }
}

#[tokio::test]
async fn a_kind_it_may_not_read_is_unknown_while_others_are_counted() {
    let server = FakeApiServer::start().await.unwrap();
    let nodes = Gvr::core("nodes");
    server.inject(Fault::forbidden().on(&nodes).verb(Verb::List));
    let store = trends();
    let mut feed = start(&server, &store).await;

    let partial = until(&mut feed, "the partial read", |s| {
        s.availability == Availability::Partial
            && matches!(s.kind(WatchedKind::Nodes), KindCheck::Failed(_))
            && s.kinds
                .iter()
                .filter(|(kind, check)| check.known(*kind))
                .count()
                == WatchedKind::ALL.len() - 1
    })
    .await;
    let KindCheck::Failed(failure) = partial.kind(WatchedKind::Nodes) else {
        unreachable!();
    };
    assert_eq!(failure.cause, FailureCause::Forbidden);
    assert_eq!(partial.counts.get(ProblemCategory::NotReadyNodes), None);
    assert!(partial.counts.get(ProblemCategory::FailingPods).is_some());
    assert!(partial.unchecked.contains(&ProblemKind::NodeNotReady));
    feed.stop().await;
}

#[tokio::test]
async fn capacity_needs_no_metrics_server_and_the_version_is_read_once() {
    let server = FakeApiServer::start_with(Options {
        no_metrics: true,
        ..Options::default()
    })
    .await
    .unwrap();
    let store = trends();
    let mut feed = start(&server, &store).await;
    let snapshot = until(&mut feed, "capacity and the version", |s| {
        checked(s) && s.version != VersionCheck::Waiting && s.capacity.is_some()
    })
    .await;
    assert!(matches!(snapshot.version, VersionCheck::Known(_)));
    let capacity = snapshot.capacity.as_ref().unwrap();
    assert_eq!(Some(capacity.nodes.len()), snapshot.inventory.nodes);
    assert!(capacity.requests().cpu.is_some());
    assert!(capacity.pods().is_some());
    assert!(snapshot.inventory.pods.is_some());
    feed.stop().await;

    let requests = server.requests();
    let versions = requests.iter().filter(|r| r.path == "/version").count();
    assert_eq!(versions, 2, "the connection check and the feed's one read");
    assert!(server.writes().is_empty());
}

// The store is the cluster's history: a stopped feed leaves its samples to the next feed on it.
#[tokio::test]
async fn metrics_reach_the_trend_store_and_outlive_the_feed() {
    let server = FakeApiServer::start().await.unwrap();
    let store = trends();
    let mut feed = start(&server, &store).await;
    let polled = until(
        &mut feed,
        "a metrics poll",
        |s| matches!(s.metrics, MetricsCheck::Current { nodes } if nodes > 0),
    )
    .await;
    let samples = |store: &Arc<Mutex<TrendStore>>| -> usize {
        store
            .lock()
            .unwrap()
            .series(
                CONTEXT,
                TrendScope::Node("flint-dev-control-plane"),
                TrendResource::Cpu,
                polled.at,
            )
            .map_or(0, |series| series.flatten().count())
    };
    assert_eq!(samples(&store), 1);

    feed.stop().await;
    assert_eq!(samples(&store), 1, "stopping keeps the samples");

    let mut next = start(&server, &store).await;
    until(
        &mut next,
        "the next feed's metrics poll",
        |s| matches!(s.metrics, MetricsCheck::Current { nodes } if nodes > 0),
    )
    .await;
    assert_eq!(samples(&store), 1, "the next feed writes on into them");
    next.stop().await;
}

#[tokio::test]
async fn a_cluster_without_metrics_server_is_still_checked() {
    let server = FakeApiServer::start_with(Options {
        no_metrics: true,
        ..Options::default()
    })
    .await
    .unwrap();
    let store = trends();
    let mut feed = start(&server, &store).await;
    let snapshot = until(&mut feed, "the metrics answer", |s| {
        checked(s) && s.metrics != MetricsCheck::Waiting
    })
    .await;
    assert_eq!(
        snapshot.metrics,
        MetricsCheck::Unavailable(MetricsError::NotInstalled)
    );
    feed.stop().await;
}

#[tokio::test]
async fn stopping_closes_every_watch_and_sends_nothing_more() {
    let server = FakeApiServer::start().await.unwrap();
    let store = trends();
    let mut feed = start(&server, &store).await;
    until(&mut feed, "the first read", checked).await;
    // Helm's records are watched by their label, and counted apart from other watches.
    let open = |gvr: &Gvr| server.open_watches(gvr) + server.open_helm_watches(gvr);
    tokio::time::timeout(WAIT, async {
        while watched_gvrs().iter().any(|g| open(g) == 0) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("every kind is watched");

    feed.stop().await;
    tokio::time::timeout(WAIT, async {
        while watched_gvrs().iter().any(|g| open(g) > 0) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("every watch closes");
    let after = server.requests().len();
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(server.requests().len(), after);
}

fn deployment_object(name: &str, status: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "apiVersion": "apps/v1", "kind": "Deployment",
        "metadata": {"name": name, "namespace": "demo", "uid": format!("uid-{name}"), "generation": 2},
        "spec": {"replicas": 3, "selector": {}, "template": {}},
        "status": status,
    })
}

fn progressing(status: &str, reason: &str, minutes_ago: i64) -> serde_json::Value {
    // The fake server shifts fixture times to its start, so write them relative to the fixtures.
    let fixture_now = flint_e2e::fake_api::clock::FIXTURE_NOW_SECONDS;
    let at = k8s_openapi::jiff::Timestamp::from_second(fixture_now - minutes_ago * 60).unwrap();
    serde_json::json!({
        "type": "Progressing", "status": status, "reason": reason,
        "message": "deadline passed", "lastUpdateTime": at.to_string(),
        "lastTransitionTime": at.to_string(),
    })
}

#[tokio::test]
async fn deployment_rollouts_come_from_the_watch_already_kept() {
    use flint_core::rollout::RolloutState;
    let server = FakeApiServer::start().await.unwrap();
    let deployments = Gvr::new("apps", "v1", "deployments");
    let status = |updated: i32, available: i32, condition: serde_json::Value| {
        serde_json::json!({"observedGeneration": 2, "replicas": 3, "updatedReplicas": updated,
                           "availableReplicas": available, "conditions": [condition]})
    };
    let rolling = status(1, 3, progressing("True", "ReplicaSetUpdated", 1));
    let stuck = status(1, 2, progressing("False", "ProgressDeadlineExceeded", 5));
    let done = status(3, 3, progressing("True", "NewReplicaSetAvailable", 2));
    let old = status(3, 3, progressing("True", "NewReplicaSetAvailable", 600));
    server.set_object(&deployments, deployment_object("rolling", rolling));
    server.set_object(&deployments, deployment_object("stuck", stuck));
    server.set_object(&deployments, deployment_object("done", done));
    server.set_object(&deployments, deployment_object("long-ago", old));
    let store = trends();
    let mut feed = start(&server, &store).await;

    let snapshot = until(&mut feed, "the rollouts", |s| {
        let has = |name: &str| s.rollouts.iter().any(|r| r.name == name);
        checked(s) && has("rolling") && has("stuck") && has("done")
    })
    .await;
    let state_of = |name: &str| {
        let matching: Vec<_> = snapshot
            .rollouts
            .iter()
            .filter(|r| r.name == name)
            .collect();
        assert!(matching.len() <= 1, "{name} is one entry");
        matching.first().map(|r| r.state)
    };
    assert_eq!(state_of("rolling"), Some(RolloutState::Progressing));
    assert_eq!(state_of("stuck"), Some(RolloutState::Stalled));
    assert_eq!(state_of("done"), Some(RolloutState::Complete));
    assert_eq!(state_of("long-ago"), None, "{:#?}", snapshot.rollouts);
    feed.stop().await;
    assert!(server.writes().is_empty());
}

/// A pod of `web-1` asking for 250m CPU and 64Mi, limited to 128Mi of memory and no CPU.
fn budgeted(name: &str) -> FakePod {
    let mut pod = FakePod::new("demo", name, &["app"])
        .owner("ReplicaSet", "web-1")
        .into_json();
    pod["spec"]["containers"][0]["resources"] = serde_json::json!({
        "requests": {"cpu": "250m", "memory": "64Mi"},
        "limits": {"memory": "128Mi"},
    });
    FakePod::from_json(pod)
}

#[tokio::test]
async fn pod_budgets_nodes_and_owners_come_from_the_pods_already_watched() {
    let server = FakeApiServer::start().await.unwrap();
    let pod = budgeted("budgeted");
    let uid = pod.uid().to_owned();
    server.add_pod(pod);
    let store = trends();
    let mut feed = start(&server, &store).await;
    let snapshot = until(&mut feed, "the pod's record", |s| {
        checked(s)
            && s.pods.as_ref().is_some_and(|pods| pods.get(&uid).is_some())
            && s.capacity.is_some()
    })
    .await;
    let pods = snapshot.pods.as_ref().unwrap();
    let record = pods.get(&uid).unwrap();
    assert_eq!(&*record.name, "budgeted");
    assert_eq!(&*record.namespace, "demo");
    assert!(!record.finished);
    let node = record.node.clone().expect("scheduled");
    let owner = record.owner.as_ref().unwrap();
    assert_eq!((&*owner.kind, &*owner.name), ("ReplicaSet", "web-1"));

    let capacity = snapshot.capacity.as_ref().unwrap();
    let on_node = capacity.node(&node).expect("the pod's node is listed");
    let requested = on_node.requests.cpu.expect("every request readable");
    assert!(requested.millis() >= 250, "{requested:?}");

    let lists_before = pod_lists(&server);
    server.delete_pod("demo", "budgeted");
    until(&mut feed, "the stopped pod's record", |s| {
        s.pods
            .as_ref()
            .and_then(|pods| pods.get(&uid))
            .is_some_and(|record| record.finished)
    })
    .await;
    server.finish_delete("demo", "budgeted");
    until(&mut feed, "the deleted pod's record to go", |s| {
        s.pods.as_ref().is_some_and(|pods| pods.get(&uid).is_none())
    })
    .await;
    feed.stop().await;
    assert_eq!(
        pod_lists(&server),
        lists_before,
        "the watch carries the change"
    );
    assert!(server.writes().is_empty());
}

// covers UP-141
#[tokio::test]
async fn up_141_external_secrets_are_never_listed_on_an_addon_free_cluster() {
    use flint_core::external_secrets::{EsKind, GROUP};
    let server = FakeApiServer::start().await.unwrap();
    let mut feed = start(&server, &trends()).await;
    let snapshot = until(&mut feed, "the full check", checked).await;
    assert_eq!(
        snapshot.counts.get(ProblemCategory::ExternalSecrets),
        Some(0)
    );
    for kind in EsKind::ALL {
        assert!(matches!(
            snapshot.kind(WatchedKind::of_external_secrets(kind)),
            KindCheck::Failed(failure) if failure.cause == FailureCause::NotServed
        ));
    }
    feed.stop().await;
    // Only Helm's own records are read among Secrets, by their label, for Helm problems.
    let helm = |r: &flint_e2e::fake_api::RequestRecord| {
        r.parsed_query().label_selector.as_deref() == Some("owner=helm")
    };
    assert!(
        server
            .requests()
            .iter()
            .all(|r| !r.path.contains(GROUP) && (!r.is_about(&Gvr::core("secrets")) || helm(r)))
    );
    assert!(server.writes().is_empty());
}

// covers UP-141
#[tokio::test]
async fn up_141_a_forbidden_external_secrets_kind_is_unknown() {
    use flint_core::external_secrets::EsKind;
    use flint_e2e::fake_api::fixtures::{copy_with_external_secrets, external_secrets_gvr};

    let fixtures = tempfile::tempdir().unwrap();
    copy_with_external_secrets(Path::new(FIXTURES_DIR), fixtures.path(), "v1").unwrap();
    let server = FakeApiServer::start_with(Options {
        fixtures: fixtures.path().to_owned(),
        ..Options::default()
    })
    .await
    .unwrap();
    let store = external_secrets_gvr("v1", EsKind::SecretStore);
    server.inject(
        Fault::forbidden()
            .on(&store)
            .verb(Verb::List)
            .cluster_wide(),
    );
    let mut feed = start(&server, &trends()).await;
    let snapshot = until(&mut feed, "forbidden SecretStores", |s| {
        matches!(s.kind(WatchedKind::SecretStores), KindCheck::Failed(f) if f.cause == FailureCause::Forbidden)
            && EsKind::ALL.into_iter().filter(|kind| *kind != EsKind::SecretStore)
                .all(|kind| *s.kind(WatchedKind::of_external_secrets(kind)) == KindCheck::Current)
    }).await;
    assert_eq!(snapshot.availability, Availability::Partial);
    assert_eq!(snapshot.counts.get(ProblemCategory::ExternalSecrets), None);
    feed.stop().await;
    assert!(
        server
            .requests()
            .iter()
            .all(|r| !r.is_about(&store) || r.verb != Verb::Watch)
    );
    assert!(server.writes().is_empty());
}

// covers UP-141
#[tokio::test]
async fn up_141_an_unreadable_target_is_unchecked_and_a_checked_absent_target_is_missing() {
    use flint_core::external_secrets::EsKind;
    use flint_core::problems::ExternalSecretsIssue;
    use flint_e2e::fake_api::fixtures::{
        copy_with_external_secrets, external_secrets_gvr, external_secrets_object,
    };
    use serde_json::json;

    let fixtures = tempfile::tempdir().unwrap();
    copy_with_external_secrets(Path::new(FIXTURES_DIR), fixtures.path(), "v1").unwrap();
    let server = FakeApiServer::start_with(Options {
        fixtures: fixtures.path().to_owned(),
        ..Options::default()
    })
    .await
    .unwrap();
    let kind = EsKind::ExternalSecret;
    let external = external_secrets_gvr("v1", kind);
    let name = "not-created";
    let mut row = external_secrets_object(
        "v1",
        kind,
        name,
        json!({
            "conditions": [{"type": "Ready", "status": "True", "reason": "SecretSynced"}],
            "refreshTime": "2020-01-01T00:00:00Z",
        }),
    );
    row["spec"]["refreshPolicy"] = json!("OnChange");
    server.set_object(&external, row);
    let secrets = Gvr::core("secrets");
    server.inject(
        Fault::forbidden()
            .on(&secrets)
            .in_namespace("demo")
            .verb(Verb::List)
            .times(1),
    );

    let mut first = start(&server, &trends()).await;
    let missing = ProblemKind::ExternalSecrets(kind, ExternalSecretsIssue::TargetMissing);
    server
        .wait_for_request(WAIT, |r| r.is_about(&secrets) && r.status == Some(403))
        .await
        .unwrap();
    let snapshot = until(&mut first, "the read with an unchecked target", checked).await;
    // The kind is judged as usual; only this ExternalSecret's own alert is held.
    assert!(!snapshot.unchecked.contains(&missing));
    assert_eq!(snapshot.unverified.len(), 1);
    assert_eq!(snapshot.counts.get(ProblemCategory::ExternalSecrets), None);
    assert!(!snapshot.problems.iter().any(|p| p.kind() == missing));
    first.stop().await;

    let mut next = start(&server, &trends()).await;
    let snapshot = until(&mut next, "the absence of the target", |s| {
        s.counts.get(ProblemCategory::ExternalSecrets) == Some(1)
    })
    .await;
    assert!(snapshot.problems.iter().any(|p| p.kind() == missing));
    next.stop().await;
    assert!(server.writes().is_empty());
}

/// The Helm problems of a snapshot, as `namespace/release` and issue, sorted.
fn helm_problems(snapshot: &TelemetrySnapshot) -> Vec<(String, HelmIssue)> {
    let mut found: Vec<_> = snapshot
        .problems
        .iter()
        .filter_map(|problem| match (problem.kind(), &problem.id.subject) {
            (ProblemKind::HelmRelease(issue), ProblemSubject::HelmRelease { namespace, name }) => {
                Some((format!("{namespace}/{name}"), issue))
            }
            _ => None,
        })
        .collect();
    found.sort();
    found
}

/// A release record's payload, which the feed must never receive.
fn helm_payload(release: &str) -> serde_json::Value {
    serde_json::json!({"name": release, "info": {"status": "failed"}, "config": {"token": "q9-payload"}})
}

// covers #1088: a release whose latest revision failed, or that has been pending past the wait,
// is a problem; an older failed revision fixed by a newer one is not. Only metadata is read, of
// Helm's own objects alone, and nothing is fetched by name.
#[tokio::test]
async fn failed_and_stuck_helm_releases_are_problems_read_from_metadata_only() {
    let server = FakeApiServer::start().await.unwrap();
    let secrets = Gvr::core("secrets");
    let config_maps = Gvr::core("configmaps");
    for (namespace, release, version, status) in [
        ("apps", "web", 1, "failed"),
        ("apps", "web", 2, "deployed"),
        ("data", "db", 1, "deployed"),
        ("data", "db", 2, "failed"),
    ] {
        server.set_object(
            &secrets,
            helm_release_secret(namespace, release, version, status, &helm_payload(release)),
        );
    }
    // Stored an hour ago and never finished. The fake moves object times along with its clock,
    // so the time comes from Helm's own label.
    let mut stuck =
        helm_release_config_map("ops", "stuck", 1, "pending-install", &helm_payload("stuck"));
    let an_hour_ago = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        - 3600;
    stuck["metadata"]["labels"]["modifiedAt"] = an_hour_ago.to_string().into();
    server.set_object(&config_maps, stuck);
    let mut feed = start(&server, &trends()).await;
    let snapshot = until(&mut feed, "the Helm problems", |s| {
        checked(s) && helm_problems(s).len() == 2
    })
    .await;
    assert_eq!(
        helm_problems(&snapshot),
        [
            ("data/db".to_owned(), HelmIssue::Failed),
            ("ops/stuck".to_owned(), HelmIssue::StuckPending),
        ]
    );
    assert_eq!(snapshot.counts.get(ProblemCategory::HelmReleases), Some(2));

    // A fix arriving through the watch clears the problem.
    server.set_object(
        &secrets,
        helm_release_secret("data", "db", 3, "deployed", &helm_payload("db")),
    );
    server.send_watch(&secrets, WatchStep::Expired);
    until(&mut feed, "the fixed release", |s| {
        helm_problems(s) == [("ops/stuck".to_owned(), HelmIssue::StuckPending)]
    })
    .await;
    feed.stop().await;

    let storage: Vec<_> = server
        .requests()
        .into_iter()
        .filter(|r| r.is_about(&secrets) || r.is_about(&config_maps))
        .collect();
    assert!(!storage.is_empty());
    for request in &storage {
        assert!(
            matches!(request.verb, Verb::List | Verb::Watch),
            "a Helm object was read by name: {request}"
        );
        assert!(
            request.accept.contains("as=PartialObjectMeta"),
            "not a metadata-only read: {request}"
        );
        assert_eq!(
            request.parsed_query().label_selector.as_deref(),
            Some("owner=helm"),
            "{request}"
        );
    }
    assert!(server.writes().is_empty());
}

/// Whether Helm's Secrets were refused for arriving whole, where only metadata was asked for.
fn whole_secrets_refused(snapshot: &TelemetrySnapshot) -> bool {
    matches!(snapshot.kind(WatchedKind::HelmSecrets), KindCheck::Failed(f)
        if f.cause == FailureCause::Failed && f.detail.as_str().contains("whole objects"))
}

// covers #1088: a server that answers the metadata-only list of Helm's records with whole
// objects, payloads included, is refused: no record from it is judged, and the count is unknown.
#[tokio::test]
async fn whole_helm_objects_in_a_metadata_list_are_refused() {
    let server = FakeApiServer::start_with(Options {
        whole_metadata_lists: true,
        ..Options::default()
    })
    .await
    .unwrap();
    let secrets = Gvr::core("secrets");
    server.set_object(
        &secrets,
        helm_release_secret("apps", "web", 1, "failed", &helm_payload("web")),
    );
    let mut feed = start(&server, &trends()).await;
    let refused = until(&mut feed, "the refused list", whole_secrets_refused).await;
    assert!(helm_problems(&refused).is_empty());
    assert_eq!(refused.counts.get(ProblemCategory::HelmReleases), None);
    feed.stop().await;
    assert!(server.writes().is_empty());
}

// covers #1088: a watch that sends a whole Helm object where metadata was asked for is refused
// too. What the metadata list showed is dropped with it, so nothing is judged from a store that
// held a payload.
#[tokio::test]
async fn whole_helm_objects_in_a_metadata_watch_are_refused() {
    let server = FakeApiServer::start_with(Options {
        whole_metadata_watches: true,
        ..Options::default()
    })
    .await
    .unwrap();
    let secrets = Gvr::core("secrets");
    server.set_object(
        &secrets,
        helm_release_secret("apps", "web", 1, "failed", &helm_payload("web")),
    );
    let mut feed = start(&server, &trends()).await;
    until(&mut feed, "the metadata list", |s| {
        helm_problems(s) == [("apps/web".to_owned(), HelmIssue::Failed)]
    })
    .await;
    tokio::time::timeout(WAIT, async {
        while server.open_helm_watches(&secrets) == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("Helm's Secrets are watched");

    server.set_object(
        &secrets,
        helm_release_secret("apps", "db", 1, "failed", &helm_payload("db")),
    );
    let row = server
        .row(&secrets, Some("apps"), "sh.helm.release.v1.db.v1")
        .expect("the record's row");
    server.send_watch(&secrets, WatchStep::Modified(row));
    let refused = until(&mut feed, "the refused watch", whole_secrets_refused).await;
    assert!(helm_problems(&refused).is_empty());
    assert_eq!(refused.counts.get(ProblemCategory::HelmReleases), None);
    feed.stop().await;
    assert!(server.writes().is_empty());
}

// covers #1088: Secrets it may not list make Helm releases "cannot be checked", never a healthy
// zero, while the rest of the cluster is counted.
#[tokio::test]
async fn helm_releases_it_may_not_read_are_unknown_never_zero() {
    let server = FakeApiServer::start().await.unwrap();
    let secrets = Gvr::core("secrets");
    server.inject(Fault::forbidden().on(&secrets).verb(Verb::List));
    let mut feed = start(&server, &trends()).await;
    let partial = until(&mut feed, "the partial read", |s| {
        matches!(s.kind(WatchedKind::HelmSecrets), KindCheck::Failed(f) if f.cause == FailureCause::Forbidden)
            && s.kinds
                .iter()
                .all(|(kind, check)| *kind == WatchedKind::HelmSecrets || check.known(*kind))
    })
    .await;
    assert_eq!(partial.availability, Availability::Partial);
    assert_eq!(partial.counts.get(ProblemCategory::HelmReleases), None);
    assert_eq!(
        partial.unchecked,
        [
            ProblemKind::HelmRelease(HelmIssue::Failed),
            ProblemKind::HelmRelease(HelmIssue::StuckPending),
        ]
    );
    assert!(partial.counts.get(ProblemCategory::FailingPods).is_some());
    feed.stop().await;
    assert!(server.writes().is_empty());
}
