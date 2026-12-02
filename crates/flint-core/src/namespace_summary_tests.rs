use std::collections::BTreeMap;

use super::*;
use crate::dashboard::ProblemCategory;
use crate::metrics::{ContainerMetrics, PodMetrics};
use crate::replicas::{ReplicaFacts, ReplicaKind};
use crate::{Cell, Column, ColumnRole, ColumnType, ListFormat, NamespaceLimit, Row, SyncState};

fn row(namespace: &str, name: &str, cell: Cell) -> Arc<Row> {
    Arc::new(Row {
        uid: format!("{namespace}/{name}").into(),
        name: name.into(),
        namespace: Some(namespace.into()),
        resource_version: "".into(),
        generation: None,
        created: None,
        labels: Box::new([]),
        controller_owner: None,
        cells: Box::new([cell]),
    })
}

fn table(role: ColumnRole, name: &str, rows: Vec<Arc<Row>>) -> Arc<KindSnapshot> {
    Arc::new(KindSnapshot {
        columns: vec![Column::synthetic(name, ColumnType::Other, role)].into(),
        rows,
        state: SyncState::Synced,
        format: ListFormat::Table,
        ..Default::default()
    })
}

fn usage(cpu: &str, memory: &str) -> Usage {
    Usage {
        cpu: cpu.parse().unwrap(),
        memory: memory.parse().unwrap(),
    }
}

fn metrics(namespace: &str, name: &str, usage: Usage) -> (PodKey, PodSample) {
    let pod = PodMetrics {
        namespace: namespace.into(),
        name: name.into(),
        timestamp: None,
        window: None,
        containers: vec![ContainerMetrics {
            name: "app".into(),
            usage,
        }],
    };
    ((namespace.to_owned(), name.to_owned()), pod.sample())
}

fn tables() -> [Arc<KindSnapshot>; 4] {
    let workload = |ns, name, facts| row(ns, name, Cell::Replicas(Box::new(facts)));
    let replica = |kind, updated| ReplicaFacts {
        updated: Some(updated),
        ..ReplicaFacts::from_cells(kind, 1, 3, 3)
    };
    [
        table(
            ColumnRole::Value,
            "Status",
            vec![
                row("dev", "crash", Cell::Text("Init:CrashLoopBackOff".into())),
                row("dev", "server", Cell::Text("Running".into())),
                row("prod", "bad-image", Cell::Text("ErrImagePull".into())),
                row("prod", "done", Cell::Text("Completed".into())),
            ],
        ),
        table(
            ColumnRole::Ready,
            "Ready",
            vec![
                workload("dev", "rollout", replica(ReplicaKind::Deployment, 1)),
                workload(
                    "dev",
                    "stuck",
                    ReplicaFacts {
                        stuck: Some("deadline exceeded".into()),
                        ..replica(ReplicaKind::Deployment, 1)
                    },
                ),
            ],
        ),
        table(
            ColumnRole::Ready,
            "Ready",
            vec![workload(
                "dev",
                "short",
                replica(ReplicaKind::StatefulSet, 3),
            )],
        ),
        table(
            ColumnRole::Ready,
            "Ready",
            vec![workload(
                "prod",
                "short",
                replica(ReplicaKind::DaemonSet, 3),
            )],
        ),
    ]
}

#[test]
fn sums_pods_problem_rows_requests_and_metrics_per_namespace() {
    let tables = tables();
    let requests = NamespaceRequests {
        all: true,
        totals: [(Arc::from("dev"), usage("500m", "2Gi"))].into(),
    };
    let samples = BTreeMap::from([
        metrics("dev", "one", usage("100m", "10Mi")),
        metrics("dev", "two", usage("20m", "5Mi")),
        metrics("prod", "one", usage("40m", "17Mi")),
    ]);
    let summary = NamespaceSummary::of(
        &tables,
        Arc::new(requests),
        &UsageRead::Current(Arc::new(samples)),
    );
    assert_eq!(
        summary.row("dev"),
        NamespaceRow {
            pods: Some(2),
            problems: Some(3),
            requests: Some(usage("500m", "2Gi")),
            usage: NamespaceUsage::Current(usage("120m", "15Mi")),
        }
    );
    assert_eq!(
        summary.row("prod"),
        NamespaceRow {
            pods: Some(2),
            problems: Some(2),
            requests: Some(Usage::default()),
            usage: NamespaceUsage::Current(usage("40m", "17Mi")),
        }
    );
    assert_eq!(
        summary.row("empty"),
        NamespaceRow {
            pods: Some(0),
            problems: Some(0),
            requests: Some(Usage::default()),
            usage: NamespaceUsage::Current(Usage::default()),
        }
    );
    let dashboard = TableProblems::of(&tables);
    assert!(dashboard.complete(ProblemCategory::FailingPods));
    assert!(dashboard.complete(ProblemCategory::ShortWorkloads));
    let counts = dashboard.rows().map(Iterator::count);
    assert_eq!(counts, [2, 1, 1, 1]);
    assert_eq!(counts.into_iter().sum::<usize>(), 5);
}

#[test]
fn coverage_distinguishes_empty_unread_and_partially_read_namespaces() {
    let mut tables = tables();
    Arc::make_mut(&mut tables[0]).limited_to = Some(Arc::new(NamespaceLimit {
        listed: vec!["dev".into(), "empty".into(), "loading".into()],
        revisions: vec![1, 1, 0],
        denied: vec!["prod".into()],
        ..Default::default()
    }));
    Arc::make_mut(&mut tables[1]).limited_to = Some(Arc::new(NamespaceLimit {
        listed: vec!["empty".into()],
        revisions: vec![1],
        ..Default::default()
    }));
    let requests = NamespaceRequests {
        all: false,
        totals: [
            (Arc::from("dev"), usage("250m", "64Mi")),
            (Arc::from("empty"), Usage::default()),
        ]
        .into(),
    };
    let summary = NamespaceSummary::of(&tables, Arc::new(requests), &UsageRead::Waiting);
    assert_eq!(summary.row("prod"), NamespaceRow::default());
    assert_eq!(summary.row("loading"), NamespaceRow::default());
    assert_eq!(summary.row("other"), NamespaceRow::default());
    assert_eq!(summary.row("dev").pods, Some(2));
    assert_eq!(summary.row("dev").problems, None);
    assert_eq!(summary.row("dev").requests, Some(usage("250m", "64Mi")));
    assert_eq!(summary.row("empty").problems, Some(0));
    assert_eq!(summary.row("empty").requests, Some(Usage::default()));
    let dashboard = TableProblems::of(&tables);
    assert!(!dashboard.complete(ProblemCategory::FailingPods));
    assert!(!dashboard.complete(ProblemCategory::ShortWorkloads));
}

#[test]
fn a_missing_status_column_cannot_report_healthy_pods() {
    let mut tables = tables();
    Arc::make_mut(&mut tables[0]).columns = Arc::new([]);
    let summary = NamespaceSummary::of(&tables, Arc::default(), &UsageRead::Waiting);
    assert_eq!(summary.row("dev").pods, Some(2));
    assert_eq!(summary.row("dev").problems, None);
}
