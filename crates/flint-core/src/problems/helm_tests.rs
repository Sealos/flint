use jiff::Timestamp;
use serde_json::json;

use super::*;
use crate::problems::{ProblemSeverity, ProblemWaits};

const NOW: i64 = 1_800_000_000;

fn classifier() -> Classifier {
    Classifier::new("cluster-a", Timestamp::from_second(NOW).unwrap())
}

/// The metadata of the storage object of revision `version` of `release`, last changed
/// `minutes` ago by its `modifiedAt` label.
fn meta(release: &str, version: u64, status: &str, minutes: i64) -> ObjectMeta {
    serde_json::from_value(json!({
        "name": format!("sh.helm.release.v1.{release}.v{version}"),
        "namespace": "apps",
        "creationTimestamp": "2020-01-01T00:00:00Z",
        "labels": {
            "owner": "helm",
            "name": release,
            "version": version.to_string(),
            "status": status,
            "modifiedAt": (NOW - minutes * 60).to_string(),
        },
    }))
    .unwrap()
}

fn record(release: &str, version: u64, status: &str, minutes: i64) -> HelmRecord {
    HelmRecord::of(Driver::Secrets, &meta(release, version, status, minutes)).unwrap()
}

fn issues(records: &[HelmRecord]) -> Vec<(String, HelmIssue)> {
    classifier()
        .helm_releases(records)
        .into_iter()
        .map(|problem| match (problem.id.kind, problem.id.subject) {
            (ProblemKind::HelmRelease(issue), ProblemSubject::HelmRelease { name, .. }) => {
                (name, issue)
            }
            other => panic!("not a Helm release problem: {other:?}"),
        })
        .collect()
}

#[test]
fn a_failed_latest_revision_is_a_problem_at_once() {
    let found = classifier().helm_releases(&[record("web", 3, "failed", 0)]);
    assert_eq!(found.len(), 1);
    let problem = &found[0];
    assert_eq!(problem.kind(), ProblemKind::HelmRelease(HelmIssue::Failed));
    assert_eq!(
        problem.id.subject,
        ProblemSubject::HelmRelease {
            namespace: "apps".into(),
            name: "web".into(),
        }
    );
    assert_eq!(problem.since, Some(Timestamp::from_second(NOW).unwrap()));
    assert_eq!(problem.summary(), "Helm release's latest revision failed");
    assert_eq!(problem.severity(), ProblemSeverity::Warning);
}

#[test]
fn each_pending_status_past_the_helm_pending_wait_is_stuck() {
    let wait = i64::from(ProblemWaits::default().helm_pending_after) / 60;
    for status in ["pending-install", "pending-upgrade", "pending-rollback"] {
        assert_eq!(
            issues(&[record("web", 2, status, wait + 1)]),
            [("web".to_owned(), HelmIssue::StuckPending)],
            "{status}"
        );
        assert_eq!(
            issues(&[record("web", 2, status, wait - 1)]),
            [],
            "{status}"
        );
    }
}

#[test]
fn the_helm_wait_is_independent_of_the_pod_wait() {
    let pending = [record("web", 1, "pending-install", 2)];
    let found = |seconds| {
        classifier()
            .with_waits(ProblemWaits {
                helm_pending_after: seconds,
                ..Default::default()
            })
            .with_pending_after(1)
            .helm_releases(&pending)
            .len()
    };
    assert_eq!(found(60), 1);
    assert_eq!(found(10 * 60), 0);
}

#[test]
fn deployed_superseded_and_uninstalled_releases_have_no_problem() {
    let records = [
        record("a", 1, "deployed", 600),
        record("b", 4, "superseded", 600),
        record("c", 2, "uninstalled", 600),
        record("d", 1, "uninstalling", 600),
        record("e", 1, "unknown", 600),
    ];
    assert_eq!(issues(&records), []);
}

#[test]
fn only_the_latest_revision_counts() {
    // A failed upgrade fixed by the next one.
    let fixed = [
        record("web", 3, "failed", 30),
        record("web", 4, "deployed", 10),
        record("web", 2, "superseded", 60),
    ];
    assert_eq!(issues(&fixed), []);
    // A good revision, then one that failed: the order seen does not matter.
    let broke = [
        record("api", 6, "failed", 1),
        record("api", 5, "superseded", 60),
    ];
    assert_eq!(issues(&broke), [("api".to_owned(), HelmIssue::Failed)]);
    let reversed: Vec<HelmRecord> = broke.iter().rev().cloned().collect();
    assert_eq!(issues(&reversed), [("api".to_owned(), HelmIssue::Failed)]);
    // A pending revision older than a newer deployed one is history.
    let stale = [
        record("db", 1, "pending-install", 600),
        record("db", 2, "deployed", 1),
    ];
    assert_eq!(issues(&stale), []);
}

#[test]
fn a_release_kept_in_both_drivers_is_judged_from_its_secrets() {
    let secret = record("web", 2, "deployed", 10);
    let config_map = HelmRecord::of(Driver::ConfigMaps, &meta("web", 3, "failed", 1)).unwrap();
    assert_eq!(issues(&[secret.clone(), config_map.clone()]), []);
    assert_eq!(issues(&[config_map.clone(), secret]), []);
    assert_eq!(
        issues(&[config_map]),
        [("web".to_owned(), HelmIssue::Failed)]
    );
}

#[test]
fn releases_of_the_same_name_in_two_namespaces_are_two() {
    let mut other = record("web", 1, "failed", 1);
    other.namespace = "staging".into();
    let found = classifier().helm_releases(&[record("web", 1, "failed", 1), other]);
    let namespaces: Vec<_> = found
        .iter()
        .map(|problem| match &problem.id.subject {
            ProblemSubject::HelmRelease { namespace, .. } => namespace.as_str(),
            _ => unreachable!(),
        })
        .collect();
    assert_eq!(namespaces, ["apps", "staging"]);
}

#[test]
fn the_time_comes_from_modified_at_then_created_at_then_the_object() {
    let mut meta = meta("web", 1, "failed", 5);
    let modified = Timestamp::from_second(NOW - 5 * 60).unwrap();
    assert_eq!(
        HelmRecord::of(Driver::Secrets, &meta).unwrap().changed,
        Some(modified)
    );
    let labels = meta.labels.as_mut().unwrap();
    labels.remove("modifiedAt");
    labels.insert("createdAt".into(), (NOW - 60).to_string());
    assert_eq!(
        HelmRecord::of(Driver::Secrets, &meta).unwrap().changed,
        Some(Timestamp::from_second(NOW - 60).unwrap())
    );
    meta.labels.as_mut().unwrap().remove("createdAt");
    let created: Timestamp = "2020-01-01T00:00:00Z".parse().unwrap();
    assert_eq!(
        HelmRecord::of(Driver::Secrets, &meta).unwrap().changed,
        Some(created)
    );
}

#[test]
fn a_pending_revision_with_no_time_is_not_judged() {
    let mut pending = record("web", 1, "pending-upgrade", 600);
    pending.changed = None;
    assert_eq!(issues(&[pending]), []);
}

#[test]
fn objects_that_are_not_release_records_are_ignored() {
    let mut not_helm = meta("web", 1, "failed", 1);
    not_helm
        .labels
        .as_mut()
        .unwrap()
        .insert("owner".into(), "someone".into());
    assert_eq!(HelmRecord::of(Driver::Secrets, &not_helm), None);

    let mut renamed = meta("web", 1, "failed", 1);
    renamed.name = Some("web-copy".into());
    assert_eq!(HelmRecord::of(Driver::Secrets, &renamed), None);
}

fn deleting(release: &str, version: u64, status: &str) -> HelmRecord {
    let mut meta = meta(release, version, status, 1);
    meta.deletion_timestamp = Some(k8s_openapi::apimachinery::pkg::apis::meta::v1::Time(
        Timestamp::from_second(NOW).unwrap(),
    ));
    let record = HelmRecord::of(Driver::Secrets, &meta).unwrap();
    assert!(record.deleting);
    record
}

// An uninstall under way deletes the latest record: the release is not judged by an older one.
#[test]
fn a_release_whose_latest_record_is_being_deleted_has_no_problem() {
    let records = [
        record("web", 1, "failed", 60),
        deleting("web", 2, "deployed"),
    ];
    assert_eq!(issues(&records), []);
    let records = [deleting("web", 1, "failed")];
    assert_eq!(issues(&records), []);
}

// Helm prunes old revisions from history: a deleted older record changes nothing.
#[test]
fn a_deleted_older_record_leaves_the_latest_judged() {
    let records = [
        deleting("web", 1, "deployed"),
        record("web", 2, "failed", 1),
    ];
    assert_eq!(issues(&records), [("web".to_owned(), HelmIssue::Failed)]);
}

#[test]
fn the_rules_never_quote_the_cluster() {
    let found = classifier().helm_releases(&[record("web", 1, "failed", 1)]);
    assert_eq!(found[0].reason, None);
    assert_eq!(found[0].owner, None);
}
