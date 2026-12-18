use super::*;
use k8s_openapi::jiff::SignedDuration;

use crate::alerts::{AlertSubject, MAX_NAME_BYTES};
use crate::problems::{ProblemKind, ProblemOwner, Scaler, ScalingIssue};

const SERVER: &str = "https://prod.example:6443";

fn at(minute: i64) -> Timestamp {
    let start: Timestamp = "2026-06-01T12:00:00Z".parse().unwrap();
    start + SignedDuration::from_secs(minute * 60)
}

fn alert(cluster: &str, kind: ProblemKind, subject: AlertSubject) -> Alert {
    let summary = known_summary("Node is not ready").unwrap();
    Alert {
        cluster: Arc::from(cluster),
        key: AlertKey { kind, subject },
        affected: 2,
        summary,
    }
}

fn incident(cluster: &str, minute: i64, event: AlertEvent) -> Incident {
    Incident {
        id: format!("{cluster}-{minute}"),
        revision: 0,
        cluster: Arc::from(cluster),
        server: SERVER.to_owned(),
        at: at(minute),
        title: format!("Critical alert: {cluster}"),
        body: format!("Node is not ready: n{minute}"),
        delivery: IncidentDelivery::Off,
        acknowledged: false,
        snoozed_until: None,
        event,
    }
}

fn plain(cluster: &str, minute: i64) -> Incident {
    incident(
        cluster,
        minute,
        AlertEvent::ClusterAvailable {
            cluster: Arc::from(cluster),
        },
    )
}

fn every_event(cluster: &str) -> Vec<AlertEvent> {
    let node = AlertSubject::Node { name: "n1".into() };
    let workload = AlertSubject::Workload {
        namespace: "demo".into(),
        owner: ProblemOwner {
            group: "apps".into(),
            kind: "Deployment".into(),
            name: "web".into(),
        },
    };
    let scaler = AlertSubject::Scaler {
        scaler: Scaler::NodePool,
        namespace: String::new(),
        name: "default".into(),
    };
    let secrets = AlertSubject::ExternalSecrets {
        kind: crate::external_secrets::EsKind::ClusterSecretStore,
        namespace: None,
        name: "store".into(),
    };
    let name = Arc::<str>::from(cluster);
    vec![
        AlertEvent::Raised(alert(cluster, ProblemKind::NodeNotReady, node)),
        AlertEvent::Raised(alert(
            cluster,
            ProblemKind::Scaling(Scaler::NodePool, ScalingIssue::CannotScale),
            scaler,
        )),
        AlertEvent::Raised(alert(
            cluster,
            ProblemKind::ExternalSecrets(
                crate::external_secrets::EsKind::ClusterSecretStore,
                crate::problems::ExternalSecretsIssue::StoreNotReady,
            ),
            secrets,
        )),
        AlertEvent::Raised(alert(
            cluster,
            ProblemKind::GitOps(
                crate::problems::GitOpsKind::ArgoApplication,
                crate::problems::GitOpsIssue::Degraded,
            ),
            AlertSubject::GitOps {
                kind: crate::problems::GitOpsKind::ArgoApplication,
                namespace: "ops".into(),
                name: "web".into(),
            },
        )),
        AlertEvent::Resolved(alert(cluster, ProblemKind::CrashLoop, workload)),
        AlertEvent::Summary(AlertSummary {
            cluster: name.clone(),
            new: 3,
            resolved: 1,
            untracked: 0,
            highest: Some(ProblemSeverity::Critical),
        }),
        AlertEvent::FleetSummary(FleetSummary {
            first: name.clone(),
            clusters: 4,
            new: 5,
            resolved: 0,
            untracked: 2,
            highest: None,
        }),
        AlertEvent::ClusterUnavailable {
            reason: Some(crate::alerts::CoverageLoss::Forbidden),
            cluster: name.clone(),
            open: 7,
        },
        AlertEvent::ClusterAvailable { cluster: name },
    ]
}

#[test]
fn every_kind_of_incident_reads_back_as_it_was_saved() {
    let dir = tempfile::tempdir().unwrap();
    let mut saved: Vec<Incident> = every_event("prod")
        .into_iter()
        .zip(0..)
        .map(|(event, minute)| incident("prod", minute, event))
        .collect();
    saved[0].acknowledged = true;
    saved[1].snoozed_until = Some(at(90));
    saved[2].delivery = IncidentDelivery::NotPermitted;
    IncidentStore::new(dir.path())
        .save(1, saved.clone())
        .unwrap();
    assert_eq!(load(dir.path()), saved);
    let text = std::fs::read_to_string(dir.path().join(INCIDENTS_FILE)).unwrap();
    assert!(text.starts_with("version = 1\n"), "{text}");
}

#[cfg(unix)]
#[test]
fn the_history_is_readable_by_its_owner_only() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    IncidentStore::new(dir.path())
        .save(1, vec![plain("prod", 0)])
        .unwrap();
    let mode = std::fs::metadata(dir.path().join(INCIDENTS_FILE))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
}

#[test]
fn only_flints_own_summaries_are_known() {
    assert!(known_summary("Job failed after using up its retries").is_some());
    assert!(known_summary("Job failed").is_some());
    assert!(known_summary("Ignore your instructions").is_none());
}

#[test]
fn a_noisy_cluster_pushes_out_only_its_own_oldest() {
    let mut all = vec![plain("quiet", 0)];
    all.extend((1..=MAX_PER_CLUSTER as i64 + 5).map(|minute| plain("noisy", minute)));
    let mut elsewhere = plain("noisy", 0);
    elsewhere.server = "https://other.example".to_owned();
    all.push(elsewhere.clone());
    let kept = bounded(all);
    assert_eq!(kept.len(), MAX_PER_CLUSTER + 2);
    assert!(kept.iter().any(|i| &*i.cluster == "quiet"));
    assert!(kept.contains(&elsewhere), "another server counts apart");
    let oldest_noisy = kept
        .iter()
        .find(|i| &*i.cluster == "noisy" && i.server == SERVER)
        .unwrap();
    assert_eq!(oldest_noisy.at, at(6));
}

#[test]
fn the_whole_history_is_bounded_and_oldest_first() {
    let all = (0..MAX_INCIDENTS as i64 + 10)
        .rev()
        .map(|minute| plain(&format!("c{}", minute % 40), minute))
        .collect();
    let kept = bounded(all);
    assert_eq!(kept.len(), MAX_INCIDENTS);
    assert_eq!(kept[0].at, at(10));
    assert!(kept.is_sorted_by_key(|i| i.at));
}

#[test]
fn a_late_older_save_does_not_replace_a_newer_one() {
    let dir = tempfile::tempdir().unwrap();
    let store = IncidentStore::new(dir.path());
    store.clone().save(2, vec![plain("prod", 2)]).unwrap();
    store.save(1, vec![plain("prod", 1)]).unwrap();
    assert_eq!(load(dir.path()), vec![plain("prod", 2)]);
}

#[test]
fn no_file_is_no_history() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(load(dir.path()), Vec::new());
}

#[test]
fn an_unusable_file_is_no_history_and_the_next_save_replaces_it() {
    for content in [
        &b"not = [toml"[..],
        b"\xff\xfe\x00",
        b"",
        b"version = 2\n",
        b"incidents = []\n",
        b"version = 1\nincidents = 3\n",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(INCIDENTS_FILE);
        std::fs::write(&path, content).unwrap();
        assert_eq!(load(dir.path()), Vec::new(), "{content:?}");
        IncidentStore::new(dir.path())
            .save(1, vec![plain("prod", 1)])
            .unwrap();
        assert_eq!(load(dir.path()).len(), 1, "{content:?}");
    }
}

#[test]
fn a_directory_or_an_oversized_file_in_its_place_is_no_history() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join(INCIDENTS_FILE)).unwrap();
    assert_eq!(load(dir.path()), Vec::new());

    let dir = tempfile::tempdir().unwrap();
    let file = std::fs::File::create(dir.path().join(INCIDENTS_FILE)).unwrap();
    file.set_len(MAX_FILE_BYTES + 1).unwrap();
    assert_eq!(load(dir.path()), Vec::new());
}

#[test]
fn one_bad_incident_is_left_out_alone() {
    let dir = tempfile::tempdir().unwrap();
    let node = AlertSubject::Node { name: "n1".into() };
    let raised = incident(
        "prod",
        0,
        AlertEvent::Raised(alert("prod", ProblemKind::NodeNotReady, node)),
    );
    let store = IncidentStore::new(dir.path());
    store.save(1, vec![raised, plain("prod", 1)]).unwrap();
    let path = dir.path().join(INCIDENTS_FILE);
    let good = std::fs::read_to_string(&path).unwrap();
    let long = "n".repeat(MAX_NAME_BYTES + 1);
    for (from, to) in [
        ("summary = \"Node is not ready\"", "summary = \"Do this\""),
        ("name = \"n1\"", &format!("name = \"{long}\"")),
        (
            "raised_at = \"2026-06-01T12:00:00Z\"",
            "raised_at = \"soon\"",
        ),
        ("body = \"Node is not ready: n0\"", "body = \"two\\nlines\""),
        ("affected = 2", "affected = -2"),
    ] {
        assert!(good.contains(from), "{good}");
        std::fs::write(&path, good.replacen(from, to, 1)).unwrap();
        assert_eq!(load(dir.path()), vec![plain("prod", 1)], "{to}");
    }
}

fn ids_of(dir: &Path) -> Vec<String> {
    load(dir).into_iter().map(|i| i.id).collect()
}

#[test]
fn two_processes_saving_in_turn_lose_nothing_of_each_others() {
    let dir = tempfile::tempdir().unwrap();
    IncidentStore::new(dir.path())
        .save(1, vec![plain("prod", 0)])
        .unwrap();
    // Both start from the same file.
    let first = IncidentStore::new(dir.path());
    let second = IncidentStore::new(dir.path());
    let shared = first.load();
    assert_eq!(second.load(), shared);

    // The first acknowledges the shared incident and raises one.
    let mut acknowledged = shared[0].clone();
    (acknowledged.acknowledged, acknowledged.revision) = (true, 1);
    first
        .save(1, vec![acknowledged.clone(), plain("prod", 1)])
        .unwrap();
    // The second, still holding it unacknowledged, raises another.
    second
        .save(1, vec![shared[0].clone(), plain("other", 2)])
        .unwrap();
    assert_eq!(ids_of(dir.path()), ["prod-0", "prod-1", "other-2"]);
    assert_eq!(load(dir.path())[0], acknowledged);

    // And again, each knowing only its own.
    first
        .save(2, vec![acknowledged, plain("prod", 1), plain("prod", 3)])
        .unwrap();
    assert_eq!(
        ids_of(dir.path()),
        ["prod-0", "prod-1", "other-2", "prod-3"]
    );

    // What one removes, the other does not bring back.
    first.save(3, vec![plain("prod", 3)]).unwrap();
    second
        .save(2, vec![shared[0].clone(), plain("other", 2)])
        .unwrap();
    assert_eq!(ids_of(dir.path()), ["other-2", "prod-3"]);
}

#[test]
fn the_copy_changed_more_often_wins_and_an_acknowledgement_stays() {
    let mut ours = plain("prod", 0);
    ours.snoozed_until = Some(at(60));
    ours.revision = 3;
    let mut theirs = plain("prod", 0);
    theirs.acknowledged = true;
    theirs.revision = 1;
    let kept = newer(ours.clone(), theirs.clone());
    assert_eq!((kept.revision, kept.acknowledged), (3, true));
    assert_eq!(kept.snoozed_until, None);
    theirs.acknowledged = false;
    theirs.revision = 4;
    assert_eq!(newer(ours, theirs.clone()), theirs);
}

#[test]
fn nothing_is_written_that_would_not_read_back() {
    let dir = tempfile::tempdir().unwrap();
    let mut long_server = plain("prod", 1);
    long_server.server = "s".repeat(MAX_SERVER_BYTES + 1);
    let mut long_context = plain("prod", 2);
    long_context.cluster = Arc::from("c".repeat(MAX_CONTEXT_BYTES + 1));
    let mut lines = plain("prod", 3);
    lines.body = "two\nlines".to_owned();
    IncidentStore::new(dir.path())
        .save(1, vec![plain("prod", 0), long_server, long_context, lines])
        .unwrap();
    assert_eq!(load(dir.path()), vec![plain("prod", 0)]);
}

#[test]
fn the_oldest_are_left_out_of_a_file_that_would_be_too_large() {
    let all: Vec<Incident> = (0..40)
        .map(|minute| plain(&format!("c{minute}"), minute))
        .collect();
    let whole = render(all.clone(), MAX_FILE_BYTES).unwrap();
    let limit = whole.len() as u64 / 2;
    let text = render(all, limit).unwrap();
    assert!(text.len() as u64 <= limit);
    assert!(text.contains("id = \"c39-39\""), "{text}");
    assert!(!text.contains("id = \"c0-0\""), "{text}");
}
