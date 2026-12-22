//! UP-69: the Namespaces list's aggregate columns against the fake API server. The tests
//! read the same watch as the list. `app/namespaces.rs` checks the displayed text.

use flint_core::dashboard::ProblemCategory;
use flint_core::metrics::Usage;
use flint_core::namespace_summary::{NamespaceRow, NamespaceUsage, NamespaceWatch};
use flint_core::problems::WorkloadKind;
use flint_core::{ProblemKind, ProblemSubject, Settings};
use flint_e2e::fake_api::{CONTEXT, FakeApiServer, FakePod, Fault, Gvr, Options, Verb, WatchStep};

#[allow(dead_code, reason = "this binary uses only the started core")]
mod core_support;
mod namespace_columns_support;

use core_support::{Core, WAIT};
use namespace_columns_support::{
    DEMO, HEALTHY, OTHER, SHORT_DB, aged, populate, requested_pod, set_metrics,
};

async fn open_watch(core: &Core) -> NamespaceWatch {
    NamespaceWatch::open(core.handle.clone(), CONTEXT.into()).await
}

async fn until_row(
    watch: &mut NamespaceWatch,
    namespace: &str,
    ready: impl Fn(NamespaceRow) -> bool,
) -> NamespaceRow {
    tokio::time::timeout(WAIT, async {
        loop {
            let row = watch.inputs().summarise(None).row(namespace);
            if ready(row) {
                return row;
            }
            assert!(watch.changed().await, "namespace watch ended: {row:?}");
        }
    })
    .await
    .unwrap_or_else(|_| {
        let last = watch.inputs().summarise(None).row(namespace);
        panic!("timed out waiting for {namespace}: {last:?}");
    })
}

fn usage(cpu: &str, memory: &str) -> Usage {
    Usage {
        cpu: cpu.parse().unwrap(),
        memory: memory.parse().unwrap(),
    }
}

// covers UP-69: a crash loop and a short Deployment count, and a settling StatefulSet is held.
#[tokio::test]
async fn up_69_problems_and_pods_match_the_dashboard_and_list() {
    let server = FakeApiServer::start().await.unwrap();
    populate(&server);
    let core = Core::start_with(&server, None, Settings::default()).await;
    let mut watch = open_watch(&core).await;
    let demo = until_row(&mut watch, DEMO, |row| row.problems.is_some()).await;

    let snapshot = core.handle.telemetry(CONTEXT).unwrap().snapshot;
    let failing_pods = snapshot.counts.get(ProblemCategory::FailingPods).unwrap();
    let short_workloads = snapshot
        .counts
        .get(ProblemCategory::ShortWorkloads)
        .unwrap();
    assert_eq!((failing_pods, short_workloads), (1, 1), "{snapshot:#?}");
    assert_eq!(
        demo.problems,
        Some(u64::from(failing_pods + short_workloads))
    );
    assert_eq!(demo.problems, Some(2));
    assert_eq!(demo.pods, Some(2));

    let short_db = snapshot.problems.iter().find(|problem| {
        problem.kind() == ProblemKind::WorkloadShort
            && matches!(&problem.id.subject,
                ProblemSubject::Workload { kind: WorkloadKind::StatefulSet, namespace, name, .. }
                if namespace == DEMO && name == SHORT_DB)
    });
    let short_db = short_db.expect("telemetry knows about the StatefulSet shortfall");
    assert!(snapshot.settling.contains(&short_db.id), "{snapshot:#?}");
    let other = watch.inputs().summarise(None).row(OTHER);
    assert_eq!(other.problems, Some(0));
    assert_eq!(other.pods, Some(1));
}

// covers UP-69: effective requests for unfinished pods and usage from the metrics poll.
#[tokio::test]
async fn up_69_sums_effective_requests_and_current_usage() {
    let server = FakeApiServer::start().await.unwrap();
    populate(&server);
    let mut completed = requested_pod(DEMO, "completed", "3", "1Gi");
    completed["spec"]["restartPolicy"] = "Never".into();
    server.add_pod(FakePod::from_json(completed).terminated("app", 0));
    set_metrics(&server);
    let core = Core::start_with(&server, None, Settings::default()).await;
    let mut watch = open_watch(&core).await;
    let demo = until_row(&mut watch, DEMO, |row| {
        row.requests.is_some() && matches!(row.usage, NamespaceUsage::Current(_))
    })
    .await;

    // The crash-looping pod requests 225m / 72Mi, the healthy one 275m / 112Mi.
    assert_eq!(demo.requests, Some(usage("500m", "184Mi")));
    assert_eq!(demo.pods, Some(3));
    assert_eq!(demo.usage, NamespaceUsage::Current(usage("60m", "48Mi")));

    // A running pod without a sample leaves the sum partial.
    let silent = aged(requested_pod(DEMO, "silent", "1m", "1Mi"));
    server.add_pod(FakePod::from_json(silent));
    until_row(&mut watch, DEMO, |row| {
        row.usage
            == NamespaceUsage::Partial {
                used: usage("60m", "48Mi"),
                sampled: 2,
                running: 3,
            }
    })
    .await;
    server.force_delete_pod(DEMO, "silent");
    until_row(&mut watch, DEMO, |row| {
        row.pods == Some(3) && row.requests == demo.requests
    })
    .await;

    // The requests watch subtracts the deleted pod's contribution from the initial tally.
    server.force_delete_pod(DEMO, HEALTHY);
    let reduced = until_row(&mut watch, DEMO, |row| {
        row.pods == Some(2) && row.requests.is_some() && row.requests != demo.requests
    })
    .await;
    assert_eq!(reduced.requests, Some(usage("225m", "72Mi")));
}

// covers UP-69
#[tokio::test]
async fn short_pod_request_watches_refresh_the_tally_from_a_new_list() {
    let server = FakeApiServer::start().await.unwrap();
    populate(&server);
    let core = Core::start_with(&server, None, Settings::default()).await;
    let mut watch = open_watch(&core).await;
    let pods = Gvr::core("pods");
    until_row(&mut watch, DEMO, |row| row.requests.is_some()).await;
    let watches = || {
        server
            .requests()
            .iter()
            .filter(|r| {
                r.is_about(&pods)
                    && r.verb == Verb::Watch
                    && r.query.contains("includeObject=Object")
            })
            .count()
    };
    for count in 1..=2 {
        tokio::time::timeout(WAIT, async {
            while watches() < count {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        if count == 2 {
            server.send_watch(&pods, WatchStep::Bookmark);
        }
        server.send_watch(&pods, WatchStep::End);
        until_row(&mut watch, DEMO, |row| row.requests.is_none()).await;
        server.add_pod(FakePod::from_json(requested_pod(
            DEMO,
            &format!("extra-{count}"),
            "100m",
            "1Mi",
        )));
        let expected = if count == 1 {
            usage("600m", "185Mi")
        } else {
            usage("700m", "186Mi")
        };
        until_row(&mut watch, DEMO, |row| row.requests == Some(expected)).await;
    }
}

// covers UP-69: missing metrics leave the other aggregates available.
#[tokio::test]
async fn up_69_without_metrics_server_counts_and_requests_still_show() {
    let server = FakeApiServer::start_with(Options {
        no_metrics: true,
        ..Options::default()
    })
    .await
    .unwrap();
    populate(&server);
    let core = Core::start_with(&server, None, Settings::default()).await;
    let mut watch = open_watch(&core).await;
    let demo = until_row(&mut watch, DEMO, |row| {
        row.problems.is_some()
            && row.requests.is_some()
            && row.usage == NamespaceUsage::NotInstalled
    })
    .await;
    assert_eq!(
        demo,
        NamespaceRow {
            problems: Some(2),
            pods: Some(2),
            requests: Some(usage("500m", "184Mi")),
            usage: NamespaceUsage::NotInstalled,
        },
    );
}

// covers UP-69: pods, requests and problems are available in the readable namespace.
#[tokio::test]
async fn up_69_limited_access_counts_problems_for_the_readable_namespace_only() {
    let server = FakeApiServer::start().await.unwrap();
    populate(&server);
    set_metrics(&server);
    let namespaces = server.rows(&Gvr::core("namespaces"));
    for kind in [
        Gvr::core("pods"),
        Gvr::new("apps", "v1", "replicasets"),
        Gvr::new("apps", "v1", "deployments"),
        Gvr::new("apps", "v1", "statefulsets"),
        Gvr::new("apps", "v1", "daemonsets"),
    ] {
        let deny = Fault::forbidden()
            .on(&kind)
            .verb(Verb::List)
            .verb(Verb::Watch);
        server.inject(deny.clone().cluster_wide());
        for row in &namespaces {
            if row.name() != DEMO {
                server.inject(deny.clone().in_namespace(row.name()));
            }
        }
    }
    let core = Core::start_with(&server, Some(DEMO), Settings::default()).await;
    let mut watch = open_watch(&core).await;
    let demo = until_row(&mut watch, DEMO, |row| {
        row.problems.is_some()
            && row.requests.is_some()
            && row.usage == NamespaceUsage::Current(usage("60m", "48Mi"))
    })
    .await;
    assert_eq!(demo.pods, Some(2));
    assert_eq!(demo.requests, Some(usage("500m", "184Mi")));
    assert_eq!(demo.problems, Some(2));

    let summary = watch.inputs().summarise(None);
    for row in &namespaces {
        if row.name() != DEMO {
            let other = summary.row(row.name());
            assert_eq!(other.pods, None, "{}", row.name());
            assert_eq!(other.problems, None, "{}", row.name());
            assert_eq!(other.requests, None, "{}", row.name());
        }
    }
}
