use std::collections::BTreeMap;

use super::*;
use crate::metrics::{ContainerMetrics, PodMetrics};
use crate::problems::{Problem, ProblemId, ProblemSubject, WorkloadKind};
use crate::{Cell, Column, ColumnRole, ColumnType, ListFormat, Row, SyncState};

fn pod(namespace: &str, name: &str) -> Arc<Row> {
    Arc::new(Row {
        uid: format!("{namespace}/{name}").into(),
        name: name.into(),
        namespace: Some(namespace.into()),
        resource_version: "".into(),
        generation: None,
        created: None,
        labels: Box::new([]),
        controller_owner: None,
        cells: Box::new([Cell::Text("Running".into())]),
    })
}

fn pods(rows: &[(&str, &str)]) -> Arc<KindSnapshot> {
    Arc::new(KindSnapshot {
        columns: vec![Column::synthetic(
            "Status",
            ColumnType::Other,
            ColumnRole::Value,
        )]
        .into(),
        rows: rows.iter().map(|(ns, name)| pod(ns, name)).collect(),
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

fn problem(kind: ProblemKind, namespace: &str, name: &str) -> Problem {
    let subject = match kind {
        ProblemKind::WorkloadShort => ProblemSubject::Workload {
            kind: WorkloadKind::DaemonSet,
            namespace: namespace.into(),
            name: name.into(),
            uid: Some(name.into()),
        },
        _ => ProblemSubject::Container {
            namespace: namespace.into(),
            pod: name.into(),
            pod_uid: Some(name.into()),
            container: "app".into(),
        },
    };
    Problem {
        id: ProblemId {
            cluster: Arc::from("c"),
            kind,
            subject,
        },
        owner: None,
        owner_known: true,
        configured_hold_down: None,
        affected: 0,
        reason: None,
        since: None,
        detail: None,
    }
}

fn read(problems: Vec<Problem>, unchecked: Vec<ProblemKind>) -> ProblemRead {
    ProblemRead::for_tests(problems, Vec::new(), unchecked)
}

fn limit(listed: &[&str], current: &[bool]) -> Arc<NamespaceLimit> {
    Arc::new(NamespaceLimit {
        listed: listed.iter().map(|ns| (*ns).to_owned()).collect(),
        revisions: vec![1; listed.len()],
        current: current.to_vec(),
        ..Default::default()
    })
}

#[test]
fn sums_pods_problems_requests_and_metrics_per_namespace() {
    let requests = NamespaceRequests::for_tests(true, [("dev", usage("500m", "2Gi"))]);
    let samples = BTreeMap::from([
        metrics("dev", "one", usage("100m", "10Mi")),
        metrics("dev", "two", usage("20m", "5Mi")),
        metrics("prod", "one", usage("40m", "17Mi")),
    ]);
    let problems = read(
        vec![
            problem(ProblemKind::CrashLoop, "dev", "crash"),
            problem(ProblemKind::PodPending, "dev", "late"),
            problem(ProblemKind::WorkloadShort, "prod", "ds"),
        ],
        Vec::new(),
    );
    let summary = NamespaceSummary::of(
        &pods(&[("dev", "a"), ("dev", "b"), ("prod", "c")]),
        &problems,
        Arc::new(requests),
        &UsageRead::Current(Arc::new(samples)),
    );
    assert_eq!(
        summary.row("dev"),
        NamespaceRow {
            pods: Some(2),
            problems: Some(2),
            requests: Some(usage("500m", "2Gi")),
            usage: NamespaceUsage::Current(usage("120m", "15Mi")),
        }
    );
    assert_eq!(summary.row("prod").problems, Some(1));
    assert_eq!(
        summary.row("empty"),
        NamespaceRow {
            pods: Some(0),
            problems: Some(0),
            requests: Some(Usage::default()),
            usage: NamespaceUsage::Current(Usage::default()),
        }
    );
}

#[test]
fn problems_are_unavailable_when_a_category_could_not_be_checked() {
    for kind in [ProblemKind::PodPending, ProblemKind::WorkloadShort] {
        let summary = NamespaceSummary::of(
            &pods(&[("dev", "a")]),
            &read(Vec::new(), vec![kind]),
            Arc::default(),
            &UsageRead::Waiting,
        );
        assert_eq!(summary.row("dev").pods, Some(1));
        assert_eq!(summary.row("dev").problems, None, "{kind:?}");
    }
    let summary = NamespaceSummary::of(
        &pods(&[("dev", "a")]),
        &ProblemRead::default(),
        Arc::default(),
        &UsageRead::Waiting,
    );
    assert_eq!(summary.row("dev").problems, None, "no feed yet");
}

#[test]
fn a_lane_that_is_not_current_or_left_out_its_rows_is_unavailable() {
    let mut snapshot = pods(&[("dev", "a"), ("lagging", "b"), ("reconnecting", "c")]);
    Arc::make_mut(&mut snapshot).limited_to = Some(limit(
        &["dev", "empty", "lagging", "reconnecting"],
        // `lagging` has a revision but its rows were left out for different columns, and
        // `reconnecting` is between watches.
        &[true, true, false, false],
    ));
    let requests = NamespaceRequests::for_tests(
        false,
        [("dev", usage("250m", "64Mi")), ("empty", Usage::default())],
    );
    let summary = NamespaceSummary::of(
        &snapshot,
        &read(Vec::new(), Vec::new()),
        Arc::new(requests),
        &UsageRead::Waiting,
    );
    assert_eq!(summary.row("dev").pods, Some(1));
    assert_eq!(summary.row("dev").requests, Some(usage("250m", "64Mi")));
    assert_eq!(summary.row("empty").pods, Some(0));
    for ns in ["lagging", "reconnecting", "other"] {
        let row = summary.row(ns);
        assert_eq!((row.pods, row.requests), (None, None), "{ns}");
    }
}

#[test]
fn a_pods_list_that_is_not_current_has_no_counts() {
    let mut snapshot = pods(&[("dev", "a")]);
    Arc::make_mut(&mut snapshot).state = SyncState::Reconnecting { error: None };
    let summary = NamespaceSummary::of(
        &snapshot,
        &read(Vec::new(), Vec::new()),
        Arc::default(),
        &UsageRead::Waiting,
    );
    assert_eq!(summary.row("dev").pods, None);
}

#[test]
fn problems_of_a_namespace_the_pods_list_does_not_cover_are_unavailable() {
    let mut snapshot = pods(&[("dev", "a")]);
    Arc::make_mut(&mut snapshot).limited_to = Some(limit(&["dev"], &[true]));
    let summary = NamespaceSummary::of(
        &snapshot,
        &read(Vec::new(), Vec::new()),
        Arc::default(),
        &UsageRead::Waiting,
    );
    assert_eq!(summary.row("dev").problems, Some(0));
    assert_eq!(summary.row("elsewhere").problems, None);
}

#[test]
fn limited_problems_fill_in_only_when_telemetry_is_unavailable() {
    let mut snapshot = pods(&[("dev", "a")]);
    Arc::make_mut(&mut snapshot).limited_to = Some(limit(
        &["dev", "empty", "no-count", "reconnecting"],
        &[true, true, true, false],
    ));
    let mut inputs = NamespaceInputs {
        pods: snapshot,
        problems: read(
            vec![problem(ProblemKind::CrashLoop, "dev", "a")],
            Vec::new(),
        ),
        limited_problems: Arc::new(NamespaceProblemCounts::for_tests([
            ("dev", 4),
            ("empty", 0),
            ("reconnecting", 2),
            ("elsewhere", 3),
        ])),
        requests: Arc::default(),
        metrics: UsageRead::Waiting,
    };
    let telemetry = inputs.summarise(None);
    assert_eq!(telemetry.row("dev").problems, Some(1));
    assert_eq!(telemetry.row("no-count").problems, Some(0));
    assert_eq!(telemetry.row("elsewhere").problems, None);

    let fallback = NamespaceInputs {
        pods: inputs.pods.clone(),
        problems: ProblemRead::default(),
        limited_problems: inputs.limited_problems.clone(),
        requests: inputs.requests.clone(),
        metrics: inputs.metrics.clone(),
    };
    let limited = fallback.summarise(Some((&inputs, &telemetry)));
    assert_eq!(limited.row("dev").problems, Some(4));
    assert_eq!(limited.row("empty").problems, Some(0));
    for namespace in ["no-count", "reconnecting", "elsewhere"] {
        assert_eq!(limited.row(namespace).problems, None, "{namespace}");
    }

    inputs.problems = fallback.problems.clone();
    inputs.limited_problems = Arc::default();
    assert!(!inputs.same_as(&fallback));
    let cleared = inputs.summarise(Some((&fallback, &limited)));
    assert_eq!(cleared.row("dev").problems, None);
}

#[test]
fn usage_is_partial_until_every_running_pod_has_a_sample() {
    let requests = Arc::new(
        NamespaceRequests::for_tests(true, [])
            .with_running("dev", &["one", "two"])
            .with_running("idle", &["quiet"]),
    );
    let read = |samples: &[(&str, &str)]| {
        let samples = samples
            .iter()
            .map(|&(namespace, name)| metrics(namespace, name, usage("10m", "1Mi")))
            .collect();
        UsageRead::Current(Arc::new(samples))
    };
    let summarise = |metrics: &UsageRead<PodKey, PodSample>| {
        NamespaceSummary::of(
            &pods(&[("dev", "one"), ("dev", "two"), ("idle", "quiet")]),
            &ProblemRead::default(),
            requests.clone(),
            metrics,
        )
    };

    // A finished pod's sample adds to the sum but covers no running pod.
    let summary = summarise(&read(&[("dev", "one"), ("dev", "finished")]));
    assert_eq!(
        summary.row("dev").usage,
        NamespaceUsage::Partial {
            used: usage("20m", "2Mi"),
            sampled: 1,
            running: 2,
        }
    );
    assert_eq!(summary.row("idle").usage, NamespaceUsage::Unknown);
    assert!(summary.metrics_current());

    let summary = summarise(&read(&[("dev", "one"), ("dev", "two")]));
    assert_eq!(
        summary.row("dev").usage,
        NamespaceUsage::Current(usage("20m", "2Mi"))
    );
    assert!(!summarise(&UsageRead::Waiting).metrics_current());
}
