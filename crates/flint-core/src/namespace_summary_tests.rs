use std::collections::BTreeMap;

use k8s_openapi::jiff::{SignedDuration, Timestamp};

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
    metrics_at(namespace, name, usage, 1000)
}

/// A sample whose window opened at `opened`, in Unix seconds.
fn metrics_at(namespace: &str, name: &str, usage: Usage, opened: i64) -> (PodKey, PodSample) {
    let pod = PodMetrics {
        namespace: namespace.into(),
        name: name.into(),
        timestamp: Some(Timestamp::from_second(opened + 30).unwrap()),
        window: Some(SignedDuration::from_secs(30)),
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
    let requests = NamespaceRequests::for_tests(true, [("dev", usage("500m", "2Gi"))])
        .with_running("dev", &[("one", 0), ("two", 0)]);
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
fn usage_sums_the_running_pods_and_is_partial_until_each_has_a_sample() {
    let requests = Arc::new(
        NamespaceRequests::for_tests(true, [])
            .with_running("dev", &[("one", 0), ("two", 0)])
            .with_running("idle", &[("quiet", 0)]),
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

    // A finished pod's sample is neither in the sum nor covers a running pod.
    let summary = summarise(&read(&[("dev", "one"), ("dev", "finished")]));
    assert_eq!(
        summary.row("dev").usage,
        NamespaceUsage::Partial {
            used: usage("10m", "1Mi"),
            sampled: 1,
            running: 2,
        }
    );
    assert_eq!(
        summary.row("idle").usage,
        NamespaceUsage::Unmeasured { running: 1 }
    );
    assert!(summary.metrics_current());

    let summary = summarise(&read(&[("dev", "one"), ("dev", "two")]));
    assert_eq!(
        summary.row("dev").usage,
        NamespaceUsage::Current(usage("20m", "2Mi"))
    );
    assert!(!summarise(&UsageRead::Waiting).metrics_current());
}

#[test]
fn a_recreated_pod_does_not_take_its_predecessors_sample() {
    let requests = NamespaceRequests::for_tests(true, []).with_running("dev", &[("web-0", 500)]);
    let sample = |opened| {
        let sample = metrics_at("dev", "web-0", usage("10m", "1Mi"), opened);
        UsageRead::Current(Arc::new(BTreeMap::from([sample])))
    };
    let row = |opened| {
        NamespaceSummary::of(
            &pods(&[("dev", "web-0")]),
            &ProblemRead::default(),
            Arc::new(requests.clone()),
            &sample(opened),
        )
        .row("dev")
    };
    assert_eq!(row(100).usage, NamespaceUsage::Unmeasured { running: 1 });
    assert_eq!(row(500).usage, NamespaceUsage::Current(usage("10m", "1Mi")));
}

#[test]
fn the_sum_is_unchecked_while_the_running_pods_are_not_known() {
    let samples = BTreeMap::from([metrics("dev", "one", usage("10m", "1Mi"))]);
    let summary = NamespaceSummary::of(
        &pods(&[("dev", "one"), ("dev", "two")]),
        &ProblemRead::default(),
        Arc::default(),
        &UsageRead::Current(Arc::new(samples)),
    );
    assert_eq!(
        summary.row("dev").usage,
        NamespaceUsage::Unchecked(usage("10m", "1Mi"))
    );
}

#[test]
fn a_change_of_the_running_pods_alone_recounts_the_sum() {
    let pods = pods(&[("dev", "one"), ("dev", "two")]);
    let metrics = UsageRead::Current(Arc::new(BTreeMap::from([metrics(
        "dev",
        "one",
        usage("10m", "1Mi"),
    )])));
    let inputs = |running: &[(&str, i64)]| NamespaceInputs {
        pods: pods.clone(),
        problems: ProblemRead::default(),
        limited_problems: Arc::default(),
        requests: Arc::new(NamespaceRequests::for_tests(true, []).with_running("dev", running)),
        metrics: metrics.clone(),
    };
    let first = inputs(&[("two", 0)]);
    let summary = first.summarise(None);
    assert_eq!(
        summary.row("dev").usage,
        NamespaceUsage::Unmeasured { running: 1 }
    );

    // Only the requests watch reported: the pod that has a sample came to run.
    let next = NamespaceInputs {
        requests: inputs(&[("one", 0), ("two", 0)]).requests,
        pods: first.pods.clone(),
        problems: first.problems.clone(),
        limited_problems: first.limited_problems.clone(),
        metrics: first.metrics.clone(),
    };
    assert_eq!(
        next.summarise(Some((&first, &summary))).row("dev").usage,
        NamespaceUsage::Partial {
            used: usage("10m", "1Mi"),
            sampled: 1,
            running: 2,
        }
    );
}

// The pods list, the requests watch and the metrics poll are read independently.
#[test]
fn a_pod_list_that_lags_does_not_turn_a_measured_namespace_into_zero() {
    let row = |running: &[(&str, i64)], samples: &[&str]| {
        let samples = samples
            .iter()
            .map(|&name| metrics("dev", name, usage("10m", "1Mi")))
            .collect();
        NamespaceSummary::of(
            &pods(&[]),
            &ProblemRead::default(),
            Arc::new(NamespaceRequests::for_tests(true, []).with_running("dev", running)),
            &UsageRead::Current(Arc::new(samples)),
        )
        .row("dev")
    };
    assert_eq!(
        row(&[("one", 0)], &["one"]).usage,
        NamespaceUsage::Current(usage("10m", "1Mi"))
    );
    assert_eq!(
        row(&[("one", 0)], &[]).usage,
        NamespaceUsage::Unmeasured { running: 1 }
    );
    assert_eq!(
        row(&[], &[]).usage,
        NamespaceUsage::Current(Usage::default())
    );

    let unknown = NamespaceSummary::of(
        &pods(&[]),
        &ProblemRead::default(),
        Arc::default(),
        &UsageRead::Current(Arc::new(BTreeMap::from([metrics(
            "dev",
            "one",
            usage("10m", "1Mi"),
        )]))),
    );
    assert_eq!(
        unknown.row("dev").usage,
        NamespaceUsage::Unchecked(usage("10m", "1Mi"))
    );
}

#[test]
fn only_a_change_of_the_running_pods_calls_for_a_recount() {
    let first = NamespaceRequests::for_tests(true, [("dev", usage("1", "1Gi"))])
        .with_running("dev", &[("one", 0)]);
    let mut totals_only = first.clone();
    totals_only.totals.clear();
    assert!(first.same_running(&totals_only));

    let mut changed = first.clone();
    let pods = changed.running.get_mut("dev").unwrap();
    Arc::make_mut(pods).insert("two".into(), Some(0));
    assert!(!first.same_running(&changed));
    assert!(!first.same_running(&NamespaceRequests::default()));
}
