use super::*;
use crate::external_secrets::Subject;

fn checked() -> TelemetrySnapshot {
    let mut snapshot = TelemetrySnapshot::starting(Arc::from("cluster-a"), Timestamp::UNIX_EPOCH);
    snapshot.availability = Availability::Checked;
    snapshot.kinds = WatchedKind::ALL.map(|kind| (kind, KindCheck::Current));
    snapshot.counts = ProblemCounts::from_fn(|_| Some(0));
    snapshot
}

#[test]
fn external_secrets_are_counted_once_every_target_is_verified() {
    let snapshot = checked();
    assert_eq!(
        snapshot
            .kind_problems(ObjectKind::ExternalSecrets)
            .map(KindTally::count),
        Some(0)
    );
}

#[test]
fn external_secrets_are_unknown_while_a_target_is_unverified() {
    let mut snapshot = checked();
    snapshot.unverified = vec![AlertKey::external_secret_target(&Subject {
        kind: crate::external_secrets::EsKind::ExternalSecret,
        namespace: Some("ns".to_owned()),
        name: "db".to_owned(),
        uid: None,
    })];
    assert!(
        snapshot
            .kind_problems(ObjectKind::ExternalSecrets)
            .is_none()
    );
    // A store judges its own health, so its list still counts.
    assert!(snapshot.kind_problems(ObjectKind::SecretStores).is_some());
}

#[test]
fn external_secrets_are_unknown_while_their_category_is() {
    let mut snapshot = checked();
    snapshot.counts = ProblemCounts::from_fn(|category| {
        (category != ProblemCategory::ExternalSecrets).then_some(0)
    });
    assert!(
        snapshot
            .kind_problems(ObjectKind::ExternalSecrets)
            .is_none()
    );
}

fn crash(pod: &str, container: &str) -> Problem {
    Problem {
        id: ProblemId {
            cluster: Arc::from("cluster-a"),
            kind: ProblemKind::CrashLoop,
            subject: crate::problems::ProblemSubject::Container {
                namespace: "ns".to_owned(),
                pod: pod.to_owned(),
                pod_uid: None,
                container: container.to_owned(),
            },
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

#[test]
fn the_badge_counts_objects_and_needs_a_kind_that_can_hold_a_problem() {
    let mut snapshot = checked();
    snapshot.problems = vec![crash("twin", "app"), crash("twin", "side")].into();
    snapshot.recount_problems();
    let badge = snapshot.problem_badge().expect("read");
    assert_eq!((badge.critical, badge.total()), (1, 1));
    snapshot.kinds = WatchedKind::ALL.map(|kind| (kind, KindCheck::Starting));
    snapshot.kinds[WatchedKind::ReplicaSets as usize].1 = KindCheck::Current;
    assert_eq!(snapshot.problem_badge(), None);
}

#[test]
fn counted_problems_leave_out_those_still_settling() {
    let mut snapshot = checked();
    let settling = crash("new", "app");
    snapshot.problems = vec![crash("old", "app"), settling.clone()].into();
    assert_eq!(snapshot.counted_problems().count(), 2);
    snapshot.settling = vec![settling.id];
    let counted: Vec<_> = snapshot.counted_problems().collect();
    assert_eq!(counted, [&crash("old", "app")]);
}
