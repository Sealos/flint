use std::sync::Arc;

use jiff::{SignedDuration, Timestamp};

use super::*;
use crate::dashboard::{ProblemSnapshot, ProblemSummariser};
use crate::problems::ExternalSecretsIssue;
use crate::problems::{Problem, ProblemKind, WORKLOAD_HOLD_DOWN};

fn now() -> Timestamp {
    "2026-06-01T12:00:00Z".parse().unwrap()
}

fn problem(kind: ProblemKind, subject: ProblemSubject) -> Problem {
    Problem {
        id: ProblemId {
            cluster: Arc::from("cluster-a"),
            kind,
            subject,
        },
        owner: None,
        owner_known: true,
        affected: 0,
        reason: None,
        since: None,
    }
}

fn container(namespace: &str, pod: &str, container: &str) -> ProblemSubject {
    ProblemSubject::Container {
        namespace: namespace.to_owned(),
        pod: pod.to_owned(),
        pod_uid: Some(format!("uid-{pod}")),
        container: container.to_owned(),
    }
}

fn workload(kind: WorkloadKind, namespace: &str, name: &str) -> Problem {
    problem(
        ProblemKind::WorkloadShort,
        ProblemSubject::Workload {
            kind,
            namespace: namespace.to_owned(),
            name: name.to_owned(),
            uid: Some(format!("uid-{name}")),
        },
    )
}

fn store(name: &str) -> EsSubject {
    EsSubject {
        kind: EsKind::SecretStore,
        namespace: Some("ns".to_owned()),
        name: name.to_owned(),
        uid: Some(format!("uid-{name}")),
    }
}

fn external_secret(name: &str) -> EsSubject {
    EsSubject {
        kind: EsKind::ExternalSecret,
        ..store(name)
    }
}

fn tally_at(
    summariser: &mut ProblemSummariser,
    problems: &[Problem],
    unchecked: &[ProblemCategory],
    at: Timestamp,
) -> ProblemObjects {
    summariser.tally(
        &ProblemSnapshot {
            problems,
            unchecked,
            warning_events: 0,
            pending_claims: 0,
        },
        at,
    )
}

fn tally(problems: &[Problem]) -> ProblemObjects {
    tally_at(&mut ProblemSummariser::default(), problems, &[], now())
}

fn names(objects: Option<impl Iterator<Item = &'static ProblemObject>>) -> Vec<String> {
    objects
        .expect("readable")
        .map(|object| object.name.clone())
        .collect()
}

fn leak(objects: ProblemObjects) -> &'static ProblemObjects {
    Box::leak(Box::new(objects))
}

#[test]
fn a_pod_with_two_crash_looping_containers_counts_once_everywhere() {
    let objects = tally(&[
        problem(ProblemKind::CrashLoop, container("ns", "twin", "app")),
        problem(ProblemKind::CrashLoop, container("ns", "twin", "sidecar")),
        problem(ProblemKind::OomKilled, container("ns", "twin", "sidecar")),
    ]);
    assert_eq!(objects.counts().get(ProblemCategory::FailingPods), Some(1));
    assert_eq!(objects.of_kind(ObjectKind::Pods).count(), 1);
    assert_eq!(objects.of_kind(ObjectKind::Pods).in_namespace("ns"), 1);
    assert_eq!(
        objects.badge(),
        SeverityCounts {
            critical: 1,
            warning: 0,
            incomplete: false,
        }
    );
    let objects = leak(objects);
    assert_eq!(
        names(objects.in_category(ProblemCategory::FailingPods)),
        ["twin"]
    );
}

#[test]
fn an_object_takes_the_worst_severity_of_its_problems() {
    let objects = tally(&[
        problem(ProblemKind::OomKilled, container("ns", "p", "a")),
        problem(ProblemKind::CrashLoop, container("ns", "p", "b")),
    ]);
    assert_eq!(objects.objects()[0].severity, ProblemSeverity::Critical);
}

#[test]
fn a_settling_workload_is_left_out_of_the_tile_and_its_list_alike() {
    let problems = [
        workload(WorkloadKind::Deployment, "ns", "web"),
        workload(WorkloadKind::StatefulSet, "ns", "db"),
    ];
    let mut summariser = ProblemSummariser::default();
    let first = leak(tally_at(&mut summariser, &problems, &[], now()));
    assert_eq!(first.counts().get(ProblemCategory::ShortWorkloads), Some(1));
    assert_eq!(
        names(first.in_category(ProblemCategory::ShortWorkloads)),
        ["web"]
    );
    assert_eq!(first.of_kind(ObjectKind::StatefulSets).count(), 0);
    assert_eq!(first.settling(), [problems[1].id.clone()]);
    assert_eq!(first.badge().total(), 1);

    let later = leak(tally_at(
        &mut summariser,
        &problems,
        &[],
        now() + WORKLOAD_HOLD_DOWN,
    ));
    assert_eq!(later.counts().get(ProblemCategory::ShortWorkloads), Some(2));
    assert_eq!(
        names(later.in_category(ProblemCategory::ShortWorkloads)),
        ["web", "db"]
    );
    assert_eq!(later.of_kind(ObjectKind::StatefulSets).count(), 1);
    assert!(later.settling().is_empty());
}

#[test]
fn an_unread_category_has_no_count_and_no_tile_list_but_keeps_its_objects() {
    let problems = [workload(WorkloadKind::Deployment, "ns", "web")];
    let objects = tally_at(
        &mut ProblemSummariser::default(),
        &problems,
        &[ProblemCategory::ShortWorkloads],
        now(),
    );
    assert_eq!(objects.counts().get(ProblemCategory::ShortWorkloads), None);
    assert!(
        objects
            .in_category(ProblemCategory::ShortWorkloads)
            .is_none()
    );
    // The badge keeps the problem it knows about and says the count may be short.
    assert_eq!(objects.badge().total(), 1);
    assert!(objects.badge().incomplete);
    // Whether the Deployments list can be trusted is the feed's to say, from its kind checks.
    assert_eq!(objects.of_kind(ObjectKind::Deployments).count(), 1);
}

#[test]
fn grouped_external_secrets_are_rows_of_their_kind_but_not_counted() {
    let mut objects = tally(&[problem(
        ProblemKind::ExternalSecrets(EsKind::SecretStore, ExternalSecretsIssue::StoreNotReady),
        ProblemSubject::ExternalSecrets(store("vault")),
    )]);
    objects.add_grouped(&[
        external_secret("a"),
        external_secret("b"),
        external_secret("a"),
    ]);
    assert_eq!(
        objects.counts().get(ProblemCategory::ExternalSecrets),
        Some(1)
    );
    assert_eq!(objects.of_kind(ObjectKind::SecretStores).count(), 1);
    assert_eq!(objects.of_kind(ObjectKind::ExternalSecrets).count(), 2);
    assert_eq!(objects.badge().total(), 1);
    let objects = leak(objects);
    assert_eq!(
        names(objects.in_category(ProblemCategory::ExternalSecrets)),
        ["vault"]
    );
}

#[test]
fn kind_summary_uses_the_worst_severity_in_scope() {
    use ProblemSeverity::{Critical, Warning};

    let objects = tally(&[
        problem(ProblemKind::CrashLoop, container("a", "p1", "c")),
        problem(ProblemKind::OomKilled, container("a", "p2", "c")),
        problem(ProblemKind::OomKilled, container("b", "p3", "c")),
    ]);
    let pods = objects.of_kind(ObjectKind::Pods);
    assert_eq!(pods.summary_in_namespaces(&[]), (3, Some(Critical)));
    assert_eq!(
        pods.summary_in_namespaces(&["a".into()]),
        (2, Some(Critical))
    );
    assert_eq!(
        pods.summary_in_namespaces(&["b".into()]),
        (1, Some(Warning))
    );
    assert_eq!(pods.summary_in_namespaces(&["c".into()]), (0, None));
}

#[test]
fn per_namespace_counts_add_up_to_the_tiles() {
    let objects = tally(&[
        problem(ProblemKind::CrashLoop, container("a", "p1", "c")),
        problem(ProblemKind::CrashLoop, container("a", "p1", "d")),
        problem(ProblemKind::ImagePull, container("b", "p2", "c")),
        workload(WorkloadKind::Deployment, "a", "web"),
    ]);
    let pods = objects.of_kind(ObjectKind::Pods);
    assert_eq!(pods.in_namespaces(&["a".to_owned()]), 1);
    assert_eq!(pods.in_namespaces(&[]), 2);
    let column = objects.by_namespace(&[
        ProblemCategory::FailingPods,
        ProblemCategory::ShortWorkloads,
    ]);
    assert_eq!(column.get("a"), Some(&2));
    assert_eq!(column.get("b"), Some(&1));
}

#[test]
fn a_node_pool_and_a_node_claim_of_one_name_are_two_objects() {
    let scaler = |scaler| ProblemSubject::Scaler {
        scaler,
        namespace: String::new(),
        name: "same".to_owned(),
        uid: None,
    };
    let issue = crate::problems::ScalingIssue::CannotScale;
    let objects = tally(&[
        problem(
            ProblemKind::Scaling(Scaler::NodePool, issue),
            scaler(Scaler::NodePool),
        ),
        problem(
            ProblemKind::Scaling(Scaler::NodeClaim, issue),
            scaler(Scaler::NodeClaim),
        ),
    ]);
    assert_eq!(objects.counts().get(ProblemCategory::Karpenter), Some(2));
    assert_eq!(objects.of_kind(ObjectKind::NodePools).count(), 1);
    assert_eq!(objects.objects()[0].namespace, None);
}

#[test]
fn the_summariser_counts_what_the_tally_counts() {
    let problems = [
        problem(ProblemKind::CrashLoop, container("ns", "p", "a")),
        workload(WorkloadKind::DaemonSet, "ns", "agent"),
    ];
    let at = now() + SignedDuration::from_secs(5);
    let counted = ProblemSummariser::default().summarise(
        &ProblemSnapshot {
            problems: &problems,
            unchecked: &[],
            warning_events: 3,
            pending_claims: 2,
        },
        at,
    );
    let objects = ProblemSummariser::default().tally(
        &ProblemSnapshot {
            problems: &problems,
            unchecked: &[],
            warning_events: 3,
            pending_claims: 2,
        },
        at,
    );
    assert_eq!(&counted, objects.counts());
    assert_eq!(counted.get(ProblemCategory::WarningEvents), Some(3));
    assert_eq!(counted.get(ProblemCategory::PendingClaims), Some(2));
}
