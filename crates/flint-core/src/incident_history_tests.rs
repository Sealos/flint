use super::*;
use k8s_openapi::jiff::SignedDuration;

use crate::alerts::{AlertSubject, MAX_NAME_BYTES};
use crate::problems::{ProblemKind, ProblemOwner, Scaler, ScalingIssue};

const SERVER: &str = "https://prod.example:6443";

fn at(minute: i64) -> Timestamp {
    static START: std::sync::OnceLock<Timestamp> = std::sync::OnceLock::new();
    let start = *START.get_or_init(Timestamp::now);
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
        history: IncidentHistory {
            resolved_at: matches!(event, AlertEvent::Resolved(_)).then_some(at(minute)),
            ..IncidentHistory::new(at(minute))
        },
        recording: None,
        title: format!("Critical alert: {cluster}"),
        body: format!("Node is not ready: n{minute}"),
        delivery: IncidentDelivery::Off,
        acknowledged: false,
        ack_changed: None,
        in_summary: false,
        notes_recovery: true,
        suppressed: false,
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
    saved[0].recording = Some(RecordingId(42));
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
fn age_cutoff_is_inclusive_and_applies_across_clusters() {
    let now = at(30 * 1440);
    let mut all = vec![plain("quiet", -1), plain("quiet", 0)];
    all.extend((1..=250).map(|minute| plain("noisy", minute)));
    let kept = bounded_at(all, now, DEFAULT_MAX_AGE);
    assert_eq!(kept.len(), 251);
    assert_eq!(kept[0], plain("quiet", 0));
    assert!(bounded_at(kept, now, SignedDuration::from_secs(60)).is_empty());
}

#[test]
fn recurrence_requires_resolution_and_the_same_server_object_and_problem() {
    let node = |name: &str| AlertSubject::Node { name: name.into() };
    let problem = alert("prod", ProblemKind::NodeNotReady, n1());
    let raised = |minute| incident("prod", minute, AlertEvent::Raised(problem.clone()));
    let mut elsewhere = raised(4);
    elsewhere.server = "https://elsewhere".into();
    let events = vec![
        raised(0),
        raised(1),
        incident("prod", 2, AlertEvent::Resolved(problem.clone())),
        incident(
            "prod",
            3,
            AlertEvent::Raised(alert("prod", ProblemKind::NodeNotReady, node("n2"))),
        ),
        elsewhere,
        incident(
            "prod",
            5,
            AlertEvent::Raised(alert("prod", ProblemKind::CrashLoop, node("n1"))),
        ),
        raised(6),
    ];
    let rows = bounded(events);
    let closed = IncidentHistory {
        first_seen: at(0),
        last_seen: at(1),
        resolved_at: Some(at(2)),
        recurrence_count: 0,
    };
    assert!(rows[..3].iter().all(|i| i.history == closed));
    assert!(
        rows[3..6]
            .iter()
            .all(|i| i.history == IncidentHistory::new(i.at))
    );
    assert_eq!(
        rows[6].history,
        IncidentHistory {
            first_seen: at(0),
            last_seen: at(6),
            resolved_at: None,
            recurrence_count: 1
        }
    );
    let dir = tempfile::tempdir().unwrap();
    IncidentStore::new(dir.path())
        .save(1, rows.clone())
        .unwrap();
    assert_eq!(load(dir.path()), rows);
    assert_eq!(
        bounded_at(rows.clone(), at(6), SignedDuration::from_secs(30)),
        rows[6..]
    );
}

#[test]
fn old_records_default_to_the_event_time() {
    let item = plain("prod", 2);
    let mut table = toml::Table::try_from(Record::of(&item)).unwrap();
    for field in [
        "first_seen",
        "last_seen",
        "resolved_at",
        "recurrence_count",
        "recording",
    ] {
        table.remove(field);
    }
    assert_eq!(table.try_into::<Record>().unwrap().incident(), Some(item));
}

#[test]
fn handover_keeps_context_identifiers_and_redacts_unsafe_names() {
    for cluster in [
        "cluster/prod",
        "user@cluster",
        "demo/api-example:6443/alice",
    ] {
        assert!(handover([&plain(cluster, 0)]).contains(&format!(" {cluster} ")));
    }
    for cluster in ["prod west", "prod\nwest", "prod;west", "https://prod"] {
        let text = handover([&plain(cluster, 0)]);
        assert!(text.contains(" [redacted] "));
        assert!(!text.contains(cluster));
    }
}

#[test]
fn a_gitops_incident_is_found_by_its_namespace() {
    let rows = [incident("prod", 1, every_event("prod").remove(3))];
    let found = |namespace| {
        let filter = IncidentFilter {
            namespace: Some(namespace),
            ..Default::default()
        };
        filter.query(&rows).len()
    };
    assert_eq!((found("ops"), found("demo")), (1, 0));
    assert!(handover(&rows).contains("ops/web"));
}

#[test]
fn query_and_timeline_respect_cluster_pins_and_handover_uses_only_safe_fields() {
    let mut row = incident("prod", 1, every_event("prod").remove(4));
    row.title = "secret title".into();
    row.body = "secret body".into();
    row.server = "https://secret@prod".into();
    if let AlertEvent::Resolved(a) = &mut row.event {
        a.summary = "secret summary";
    }
    let mut other = row.clone();
    other.server = SERVER.into();
    let pin = ClusterPin::new("prod", &row.server);
    let set = ClusterSet::new("pair", vec![pin.clone(), ClusterPin::new("other", SERVER)]).unwrap();
    let mut later = plain("prod", 2);
    later.server.clone_from(&row.server);
    let rows = vec![later, other, row];
    let mut filter = IncidentFilter {
        cluster: Some("prod"),
        set: Some(&set),
        namespace: Some("demo"),
        workload: Some("web"),
        kind: Some(ProblemKind::CrashLoop),
        from: Some(at(1)),
        until: Some(at(1)),
    };
    assert_eq!(filter.query(&rows), vec![&rows[2]]);
    assert_eq!(timeline(&rows, &pin), vec![&rows[2], &rows[0]]);
    let text = handover(filter.query(&rows));
    assert!(text.contains("demo/web") && text.contains("CrashLoop"));
    assert!(!text.contains("secret"));
    filter.from = Some(at(2));
    assert!(filter.query(&rows).is_empty());
    filter.from = None;
    filter.workload = Some("worker");
    assert!(filter.query(&rows).is_empty());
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

// A full history lets older entries go, but not one that is still needed.
#[test]
fn a_full_history_keeps_open_outages_and_suppressed_entries() {
    let outage = AlertEvent::ClusterUnavailable {
        cluster: Arc::from("prod"),
        open: 0,
        reason: Some(crate::alerts::CoverageLoss::SignIn),
    };
    let outage = incident("prod", 0, outage);
    let mut hidden = plain("prod", 1);
    hidden.suppressed = true;
    let newer = (2..MAX_INCIDENTS as i64 + 10).map(|minute| plain("c", minute));
    let mut all = vec![outage.clone(), hidden.clone()];
    all.extend(newer);
    let last = all.last().unwrap().id.clone();
    let kept = bounded_at(all, at(MAX_INCIDENTS as i64 + 10), DEFAULT_MAX_AGE);
    assert_eq!(kept.len(), MAX_INCIDENTS);
    assert_eq!(kept[..2], [outage, hidden]);
    assert_eq!(kept.last().unwrap().id, last, "the oldest of the others go");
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
            &format!("raised_at = \"{}\"", at(0)),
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
fn the_later_change_of_an_acknowledgement_counts() {
    let dir = tempfile::tempdir().unwrap();
    let store = IncidentStore::new(dir.path());
    let with = |acknowledged, changed: Option<i64>, revision| Incident {
        acknowledged,
        ack_changed: changed.map(at),
        revision,
        ..plain("prod", 0)
    };
    store.save(1, vec![with(true, Some(1), 1)]).unwrap();
    let undone = with(false, Some(2), 2);
    store.save(2, vec![undone.clone()]).unwrap();
    assert_eq!(load(dir.path()), std::slice::from_ref(&undone));

    // Another Flint acknowledged it after that undo, on a copy that never saw it.
    let again = with(true, Some(3), 1);
    let kept = newer(undone.clone(), again.clone());
    assert_eq!((kept.acknowledged, kept.ack_changed), (true, Some(at(3))));
    assert!(newer(again, undone.clone()).acknowledged);
    // Before it.
    assert!(!newer(with(true, Some(1), 9), undone).acknowledged);
    // An older file does not say when.
    assert!(newer(with(true, None, 1), with(false, None, 5)).acknowledged);
}

#[test]
fn the_later_of_a_snooze_and_an_acknowledgement_decides_both() {
    let with = |acknowledged, snoozed: Option<i64>, changed, revision| Incident {
        acknowledged,
        snoozed_until: snoozed.map(at),
        ack_changed: Some(at(changed)),
        revision,
        ..plain("prod", 0)
    };
    let kept = |a: &Incident, b: &Incident| {
        let kept = newer(a.clone(), b.clone());
        let other = newer(b.clone(), a.clone());
        let state = |i: &Incident| (i.acknowledged, i.snoozed_until, i.ack_changed);
        assert_eq!(state(&kept), state(&other));
        (kept.acknowledged, kept.snoozed_until)
    };
    // Snoozed here after the other Flint undid its own acknowledgement, which took more changes.
    let snoozed = with(false, Some(90), 3, 1);
    assert_eq!(
        kept(&snoozed, &with(false, None, 2, 5)),
        (false, Some(at(90)))
    );
    // The snooze ended here after the other one's Undo brought it back.
    let ended = with(false, None, 4, 2);
    assert_eq!(kept(&ended, &with(false, Some(90), 3, 7)), (false, None));
    // An acknowledgement before the snooze, and one after it.
    assert_eq!(
        kept(&snoozed, &with(true, None, 2, 5)),
        (false, Some(at(90)))
    );
    assert_eq!(kept(&snoozed, &with(true, None, 4, 0)), (true, None));
}

fn n1() -> AlertSubject {
    AlertSubject::Node { name: "n1".into() }
}

#[test]
fn a_recovery_and_a_recurrence_of_one_pass_keep_their_order() {
    let alert = || alert("prod", ProblemKind::NodeNotReady, n1());
    let named = |id: &str, minute, event| Incident {
        id: id.to_owned(),
        ..incident("prod", minute, event)
    };
    // As text "run-10" comes before "run-9".
    let events = vec![
        named("run-8", 0, AlertEvent::Raised(alert())),
        named("run-9", 5, AlertEvent::Resolved(alert())),
        named("run-10", 5, AlertEvent::Raised(alert())),
    ];
    let dir = tempfile::tempdir().unwrap();
    IncidentStore::new(dir.path())
        .save(1, events.clone())
        .unwrap();
    // A second save merges with the file.
    IncidentStore::new(dir.path()).save(1, events).unwrap();
    let read = load(dir.path());
    assert_eq!(ids_of(dir.path()), ["run-8", "run-9", "run-10"]);
    let resolved: Vec<_> = read.iter().map(|i| i.history.resolved_at).collect();
    assert_eq!(resolved, [Some(at(5)), Some(at(5)), None]);
    assert_eq!(read[2].history.recurrence_count, 1);

    // A file the text order already went wrong in is read right too.
    let mut wrong = vec![read[0].clone(), read[2].clone(), read[1].clone()];
    wrong[1].history.resolved_at = Some(at(5));
    let mended = bounded_at(wrong, at(6), SignedDuration::from_secs(3600));
    let open = mended.iter().find(|i| i.id == "run-10").unwrap();
    assert_eq!(open.history.resolved_at, None);
}

#[test]
fn a_raise_keeps_a_recovery_that_has_no_event() {
    let raised = |minute| {
        let alert = alert("prod", ProblemKind::NodeNotReady, n1());
        incident("prod", minute, AlertEvent::Raised(alert))
    };
    let mut first = raised(0);
    first.history.resolved_at = Some(at(3));
    let read = bounded_at(
        vec![first.clone(), raised(4)],
        at(5),
        SignedDuration::from_secs(3600),
    );
    assert_eq!(read[0].history.resolved_at, Some(at(3)));
    assert_eq!(read[1].history.resolved_at, None);
    assert_eq!(read[1].history.recurrence_count, 1);
    let again = bounded_at(read.clone(), at(5), SignedDuration::from_secs(3600));
    assert_eq!(again, read, "reading it again changes nothing");

    // Another Flint's copy that changed more often does not know of it.
    let mut busier = raised(0);
    busier.revision = 5;
    assert_eq!(newer(first, busier).history.resolved_at, Some(at(3)));
}

#[test]
fn a_suppressed_entry_outlives_the_age_limit() {
    let mut hidden = plain("prod", 0);
    hidden.suppressed = true;
    let old = plain("prod", 1);
    let kept = bounded_at(vec![hidden.clone(), old], at(60 * 24 * 40), DEFAULT_MAX_AGE);
    assert_eq!(kept, [hidden]);
}

#[test]
fn an_open_outage_outlives_the_age_limit_until_it_is_over() {
    let outage = |minute, reason| {
        let event = AlertEvent::ClusterUnavailable {
            cluster: Arc::from("prod"),
            open: 0,
            reason,
        };
        incident("prod", minute, event)
    };
    let open = outage(0, Some(crate::alerts::CoverageLoss::SignIn));
    let mut over = outage(1, Some(crate::alerts::CoverageLoss::SignIn));
    over.history.resolved_at = Some(at(2));
    // Of a cluster only looked at: nothing goes on from it.
    let looked_at = outage(3, None);
    let all = vec![open.clone(), over, looked_at];
    assert_eq!(bounded_at(all, at(60 * 24 * 40), DEFAULT_MAX_AGE), [open]);
}

/// As the version before entries could be suppressed wrote it.
#[test]
fn a_file_without_the_mark_loads_with_nothing_suppressed() {
    let dir = tempfile::tempdir().unwrap();
    let raised = at(0);
    let text = r#"version = 1

[[incidents]]
id = "run-1"
revision = 2
cluster = "prod"
server = "https://prod.example"
raised_at = "RAISED"
first_seen = "RAISED"
last_seen = "RAISED"
recurrence_count = 0
title = "Critical alert: prod"
body = "Node is not ready: n1"
delivery = "accepted"
acknowledged = true

[incidents.event]
type = "raised"
affected = 1
summary = "Node is not ready"

[incidents.event.key]
kind = "NodeNotReady"

[incidents.event.key.subject.Node]
name = "n1"
"#;
    let text = text.replace("RAISED", &raised.to_string());
    std::fs::write(dir.path().join(INCIDENTS_FILE), text).unwrap();
    let found = load(dir.path());
    assert_eq!(found.len(), 1);
    assert!(found[0].acknowledged && !found[0].suppressed);
    // An entry that is not suppressed is still written without the mark.
    let store = IncidentStore::new(dir.path());
    store.save(1, vec![plain("prod", 0)]).unwrap();
    let saved = std::fs::read_to_string(dir.path().join(INCIDENTS_FILE)).unwrap();
    assert!(!saved.contains("suppressed"), "{saved}");
}

#[test]
fn an_entry_keeps_that_it_is_suppressed_until_a_newer_copy_says_otherwise() {
    let dir = tempfile::tempdir().unwrap();
    let store = IncidentStore::new(dir.path());
    let mut hidden = plain("prod", 0);
    (hidden.suppressed, hidden.revision) = (true, 1);
    (hidden.snoozed_until, hidden.delivery) = (Some(at(60)), IncidentDelivery::Suppressed);
    store.save(1, vec![hidden.clone()]).unwrap();
    assert_eq!(load(dir.path()), [hidden.clone()]);
    let mut open = hidden.clone();
    (open.suppressed, open.revision) = (false, 2);
    store.save(2, vec![open.clone()]).unwrap();
    assert_eq!(load(dir.path()), [open]);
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

#[test]
fn a_snooze_brought_back_by_undo_is_saved_over_a_copy_changed_more_often() {
    let dir = tempfile::tempdir().unwrap();
    // Another Flint acknowledged it, and changed it more often since.
    let theirs = Incident {
        acknowledged: true,
        ack_changed: Some(at(1)),
        revision: 9,
        ..plain("prod", 0)
    };
    IncidentStore::new(dir.path())
        .save(1, vec![theirs])
        .unwrap();
    let undone = Incident {
        ack_changed: Some(at(2)),
        snoozed_until: Some(at(60)),
        revision: 3,
        ..plain("prod", 0)
    };
    IncidentStore::new(dir.path())
        .save(1, vec![undone])
        .unwrap();
    let saved = load(dir.path());
    assert!(!saved[0].acknowledged);
    assert_eq!(saved[0].snoozed_until, Some(at(60)));
}

#[test]
fn an_older_file_lists_a_recovery_before_the_recurrence_of_its_time() {
    let alert = || alert("prod", ProblemKind::NodeNotReady, n1());
    let mut wrong = vec![
        incident("prod", 0, AlertEvent::Raised(alert())),
        incident("prod", 5, AlertEvent::Raised(alert())),
        incident("prod", 5, AlertEvent::Resolved(alert())),
    ];
    wrong[1].id = "again".into();
    let read = bounded_at(wrong, at(6), SignedDuration::from_secs(3600));
    assert!(matches!(read[1].event, AlertEvent::Resolved(_)));
    assert_eq!(read[2].id, "again");
    let shown = timeline(&read, &ClusterPin::new("prod", SERVER));
    assert_eq!(shown[2].id, "again");
}
