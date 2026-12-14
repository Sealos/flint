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
