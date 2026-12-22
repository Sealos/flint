//! Every health rule of ADR-0023, with its edge cases.

use k8s_openapi::jiff::{SignedDuration, Timestamp};
use serde_json::{Value, json};

use super::*;
use crate::external_secrets::model::{
    ClusterExternalSecret, ExternalSecret, SecretStore, StoreScope,
};
use crate::external_secrets::read::{KindRead, ReadGap, SecretPresence, TargetPresence};

fn now() -> Timestamp {
    "2026-11-30T12:00:00Z".parse().unwrap()
}

fn ago(d: SignedDuration) -> String {
    now().checked_sub(d).unwrap().to_string()
}

fn mins(m: i64) -> SignedDuration {
    SignedDuration::from_mins(m)
}

/// A synced, periodic `ExternalSecret` with `spec` and `status` merged over the defaults.
fn es(name: &str, spec: Value, status: Value) -> ExternalSecret {
    let mut object = json!({
        "metadata": {"name": name, "namespace": "shop", "uid": format!("uid-{name}")},
        "spec": {"secretStoreRef": {"name": "vault"}, "refreshInterval": "1h"},
        "status": {
            "refreshTime": ago(mins(10)),
            "conditions": [{"type": "Ready", "status": "True", "reason": "SecretSynced"}],
        },
    });
    merge(&mut object["spec"], spec);
    merge(&mut object["status"], status);
    ExternalSecret::from_object(&object).unwrap()
}

fn merge(into: &mut Value, from: Value) {
    if let (Some(into), Value::Object(from)) = (into.as_object_mut(), from) {
        for (k, v) in from {
            if v.is_null() {
                into.remove(&k);
            } else {
                into.insert(k, v);
            }
        }
    }
}

fn not_ready(reason: &str) -> Value {
    json!({"conditions": [{"type": "Ready", "status": "False", "reason": reason,
        "message": "upstream says: hunter2"}]})
}

fn store(name: &str, namespace: Option<&str>, ready: bool) -> SecretStore {
    let status = if ready { "True" } else { "False" };
    let mut metadata = json!({"name": name, "uid": format!("uid-store-{name}")});
    if let Some(ns) = namespace {
        metadata["namespace"] = json!(ns);
    }
    SecretStore::from_object(
        &json!({"metadata": metadata, "status": {"conditions": [
            {"type": "Ready", "status": status, "reason": "InvalidProviderConfig"}]}}),
        namespace.is_none(),
    )
    .unwrap()
}

/// An inventory of these `ExternalSecret`s, with every target present in `shop`, and stores.
fn inventory(external: Vec<ExternalSecret>, stores: Vec<SecretStore>) -> Inventory {
    let mut secrets = SecretPresence::default();
    for target in external.iter().filter(|e| e.checks_target()) {
        secrets.set("shop", target.target.clone(), true);
    }
    let (cluster, namespaced): (Vec<_>, Vec<_>) = stores
        .into_iter()
        .partition(|s| s.key.namespace().is_none());
    Inventory {
        external_secrets: KindRead::Listed(external),
        cluster_external_secrets: KindRead::Listed(Vec::new()),
        secret_stores: KindRead::Listed(namespaced),
        cluster_secret_stores: KindRead::Listed(cluster),
        secrets,
    }
}

fn failures_of(es: ExternalSecret) -> Vec<Failure> {
    let assessment = inventory(vec![es], Vec::new()).assess(now());
    assessment
        .findings
        .into_iter()
        .flat_map(|f| f.failures)
        .collect()
}

fn is_stale(spec: Value, last_refresh: SignedDuration) -> bool {
    let es = es("db", spec, json!({"refreshTime": ago(last_refresh)}));
    stale(&es, now()).is_some()
}

// covers UP-129
#[test]
fn a_healthy_resource_has_no_finding() {
    let assessment = inventory(
        vec![es("db", json!({}), json!({}))],
        vec![store("vault", Some("shop"), true)],
    )
    .assess(now());
    assert!(assessment.findings.is_empty());
    assert!(assessment.problems.is_empty());
    assert_eq!(
        assessment.counts[&EsKind::ExternalSecret],
        KindCount::Counted {
            total: 1,
            failing: 0
        }
    );
}

// covers UP-129
#[test]
fn a_failed_sync_is_failing_and_keeps_only_the_reason() {
    let failures = failures_of(es("db", json!({}), not_ready("SecretSyncedError")));
    assert_eq!(
        failures,
        [Failure::SyncFailed {
            reason: Some("SecretSyncedError".into())
        }]
    );
    assert!(!format!("{failures:?}").contains("hunter2"));
}

// covers UP-129
#[test]
fn a_store_that_is_not_ready_is_failing() {
    let assessment = inventory(
        Vec::new(),
        vec![
            store("vault", Some("shop"), false),
            store("global", None, false),
            store("fine", None, true),
        ],
    )
    .assess(now());
    let subjects: Vec<(EsKind, Option<&str>, &str)> = assessment
        .findings
        .iter()
        .map(|f| {
            (
                f.subject.kind,
                f.subject.namespace.as_deref(),
                f.subject.name.as_str(),
            )
        })
        .collect();
    assert_eq!(
        subjects,
        [
            (EsKind::SecretStore, Some("shop"), "vault"),
            (EsKind::ClusterSecretStore, None, "global"),
        ]
    );
    assert_eq!(
        assessment.findings[0].failures,
        [Failure::StoreNotReady {
            reason: Some("InvalidProviderConfig".into())
        }]
    );
    assert_eq!(
        assessment.counts[&EsKind::ClusterSecretStore],
        KindCount::Counted {
            total: 2,
            failing: 1
        }
    );
}

// covers UP-129
#[test]
fn a_cluster_external_secret_with_failing_namespaces_is_failing() {
    let mut inventory = inventory(Vec::new(), Vec::new());
    let ces = |name: &str, status: Value| {
        ClusterExternalSecret::from_object(&json!({"metadata": {"name": name}, "status": status}))
            .unwrap()
    };
    inventory.cluster_external_secrets = KindRead::Listed(vec![
        ces(
            "partial",
            json!({"failedNamespaces": [{"namespace": "b"}, {"namespace": "a"}],
                "conditions": [{"type": "Ready", "status": "False"}]}),
        ),
        ces(
            "down",
            json!({"conditions": [{"type": "Ready", "status": "False"}]}),
        ),
        ces(
            "fine",
            json!({"provisionedNamespaces": ["a"],
            "conditions": [{"type": "Ready", "status": "True"}]}),
        ),
    ]);
    let assessment = inventory.assess(now());
    let by_name = |name: &str| {
        assessment
            .findings
            .iter()
            .find(|f| f.subject.name == name)
            .map(|f| f.failures.clone())
    };
    assert_eq!(
        by_name("partial"),
        Some(vec![Failure::NamespacesFailing {
            namespaces: vec!["a".into(), "b".into()]
        }])
    );
    assert_eq!(
        by_name("down"),
        Some(vec![Failure::SyncFailed { reason: None }])
    );
    assert_eq!(by_name("fine"), None);
}

// covers UP-129
#[test]
fn a_missing_target_secret_is_failing() {
    let mut inventory = inventory(
        vec![es("db", json!({"target": {"name": "db-creds"}}), json!({}))],
        Vec::new(),
    );
    inventory.secrets.set("shop", "db-creds", false);
    let assessment = inventory.assess(now());
    assert_eq!(
        assessment.findings[0].failures,
        [Failure::TargetMissing {
            secret: "db-creds".into()
        }]
    );
}

#[test]
fn a_target_is_only_missing_when_one_should_exist_and_was_checked() {
    let missing = |es: ExternalSecret, presence: TargetPresence| {
        let mut inventory = inventory(vec![es], Vec::new());
        inventory.secrets.insert("shop", "db", presence);
        inventory
            .assess(now())
            .findings
            .iter()
            .flat_map(|f| f.failures.clone())
            .any(|f| matches!(f, Failure::TargetMissing { .. }))
    };
    let none = || TargetPresence::Absent;
    // Each policy that makes or merges into a Secret expects one.
    for policy in ["Owner", "Orphan", "Merge", "CreateOrMerge"] {
        let spec = json!({"target": {"creationPolicy": policy}});
        assert!(missing(es("db", spec, json!({})), none()), "{policy}");
    }
    // `None` makes no Secret, and an unknown policy is not guessed at.
    for policy in ["None", "Later"] {
        let spec = json!({"target": {"creationPolicy": policy}});
        assert!(!missing(es("db", spec, json!({})), none()), "{policy}");
    }
    // Never synced: nothing was written yet (a failed sync says why).
    assert!(!missing(
        es("db", json!({}), json!({"refreshTime": null})),
        none()
    ));
    // Synced moments ago: the Secret list may predate the write.
    assert!(!missing(
        es(
            "db",
            json!({}),
            json!({"refreshTime": ago(SignedDuration::from_secs(5))})
        ),
        none()
    ));
    // Synced "in the future" (clock skew): not judged.
    assert!(!missing(
        es("db", json!({}), json!({"refreshTime": ago(mins(-30))})),
        none()
    ));
    // The target could not be checked: not missing, and said so.
    assert!(!missing(
        es("db", json!({}), json!({})),
        TargetPresence::Unknown(ReadGap::Forbidden)
    ));
    // A manifest target of another kind is not a Secret to look for.
    let config_map = json!({"target": {"manifest": {"apiVersion": "v1", "kind": "ConfigMap"}}});
    assert!(!missing(es("db", config_map, json!({})), none()));
}

#[test]
fn an_unchecked_target_is_reported() {
    let mut inventory = inventory(vec![es("db", json!({}), json!({}))], Vec::new());
    inventory
        .secrets
        .insert("shop", "db", TargetPresence::Unknown(ReadGap::TimedOut));
    let assessment = inventory.assess(now());
    assert!(assessment.findings.is_empty());
    assert_eq!(
        assessment.targets_unchecked,
        [UncheckedTarget {
            namespace: "shop".into(),
            secret: "db".into(),
            gap: ReadGap::TimedOut,
        }]
    );
}

fn ready_with(status: &str, reason: &str) -> Value {
    json!({"conditions": [{"type": "Ready", "status": status, "reason": reason}]})
}

#[test]
fn a_target_deleted_on_purpose_is_neither_missing_nor_a_failed_sync() {
    // The operator marks `deletionPolicy: Delete` done with `Ready=True`; `False` with the
    // same reason is not a failed sync either.
    for status in ["True", "False"] {
        let mut inventory = inventory(
            vec![es("db", json!({}), ready_with(status, "SecretDeleted"))],
            Vec::new(),
        );
        inventory.secrets.set("shop", "db", false);
        let assessment = inventory.assess(now());
        assert!(assessment.findings.is_empty(), "{status}: {assessment:?}");
    }
}

#[test]
fn a_merge_target_the_operator_reports_missing_is_failing() {
    // `Ready=True` with `SecretMissing`, synced moments ago: the operator keeps advancing the
    // refresh time, so no grace applies.
    let merge = json!({"target": {"creationPolicy": "Merge"}});
    let status = json!({
        "refreshTime": ago(SignedDuration::from_secs(5)),
        "conditions": [{"type": "Ready", "status": "True", "reason": "SecretMissing"}],
    });
    let mut inventory = inventory(vec![es("db", merge, status)], Vec::new());
    inventory.secrets.set("shop", "db", false);
    let failures = &inventory.assess(now()).findings[0].failures;
    assert_eq!(
        failures,
        &[Failure::TargetMissing {
            secret: "db".into()
        }]
    );
    // Said by the operator even when the check could not be made.
    inventory
        .secrets
        .insert("shop", "db", TargetPresence::Unknown(ReadGap::Forbidden));
    assert_eq!(inventory.assess(now()).findings.len(), 1);
}

// covers UP-129
#[test]
fn a_periodic_resource_is_stale_after_two_missed_intervals_and_five_minutes() {
    // 1h interval: stale once two hours have passed.
    assert!(!is_stale(json!({}), mins(119)));
    assert!(!is_stale(json!({}), mins(120)));
    assert!(is_stale(json!({}), mins(121)));
    let es = es("db", json!({}), json!({"refreshTime": ago(mins(150))}));
    assert_eq!(
        stale(&es, now()),
        Some(Stale {
            last_synced: now().checked_sub(mins(150)).unwrap(),
            interval: mins(60),
            late: mins(90),
        })
    );
    assert_eq!(failures_of(es).len(), 1);
}

#[test]
fn a_short_interval_must_also_be_five_minutes_late() {
    // 30s interval: two intervals pass in a minute, but it is not five minutes late until
    // 5m30s after the last refresh.
    let spec = || json!({"refreshInterval": "30s"});
    assert!(!is_stale(spec(), mins(2)));
    assert!(!is_stale(spec(), SignedDuration::from_secs(5 * 60 + 29)));
    assert!(is_stale(spec(), SignedDuration::from_secs(5 * 60 + 30)));
    // 3m interval: two intervals (6m) but only 3m late; stale at 8m.
    let spec = || json!({"refreshInterval": "3m"});
    assert!(!is_stale(spec(), mins(7)));
    assert!(is_stale(spec(), mins(8)));
}

// covers UP-129
#[test]
fn create_once_and_on_change_are_never_stale() {
    let years = mins(60 * 24 * 365);
    assert!(!is_stale(json!({"refreshPolicy": "CreatedOnce"}), years));
    assert!(!is_stale(json!({"refreshPolicy": "OnChange"}), years));
    assert!(is_stale(json!({"refreshPolicy": "Periodic"}), years));
    assert!(!is_stale(json!({"refreshPolicy": "Someday"}), years));
}

#[test]
fn no_interval_or_a_zero_interval_is_never_stale() {
    let years = mins(60 * 24 * 365);
    assert!(!is_stale(json!({"refreshInterval": null}), years));
    assert!(!is_stale(json!({"refreshInterval": "0"}), years));
    assert!(!is_stale(json!({"refreshInterval": "0s"}), years));
    assert!(!is_stale(json!({"refreshInterval": "-1h"}), years));
    assert!(!is_stale(json!({"refreshInterval": "hourly"}), years));
}

#[test]
fn never_synced_or_a_refresh_in_the_future_is_never_stale() {
    let es_never = es("db", json!({}), json!({"refreshTime": null}));
    assert_eq!(stale(&es_never, now()), None);
    // The server's clock is ahead of ours by a day.
    assert!(!is_stale(json!({}), mins(-60 * 24)));
    // A huge interval does not overflow.
    assert!(!is_stale(
        json!({"refreshInterval": "99999999999h"}),
        mins(60)
    ));
}

// covers UP-130
#[test]
fn failures_behind_a_broken_store_are_one_problem_with_the_affected_count() {
    let assessment = inventory(
        vec![
            es("a", json!({}), not_ready("SecretSyncedError")),
            es("b", json!({}), not_ready("SecretSyncedError")),
            // Behind the broken store but still synced: not failing, not counted.
            es("c", json!({}), json!({})),
            // Its own failure, on a healthy store.
            es(
                "d",
                json!({"secretStoreRef": {"name": "other"}}),
                not_ready("SecretSyncedError"),
            ),
        ],
        vec![
            store("vault", Some("shop"), false),
            store("other", Some("shop"), true),
        ],
    )
    .assess(now());
    // The screen still lists each affected resource.
    let listed: Vec<&str> = assessment
        .findings
        .iter()
        .map(|f| f.subject.name.as_str())
        .collect();
    assert_eq!(listed, ["a", "b", "d", "vault"]);
    assert_eq!(
        assessment.findings[0]
            .behind
            .as_ref()
            .map(|s| s.name.as_str()),
        Some("vault")
    );
    assert_eq!(assessment.findings[2].behind, None);
    let problems: Vec<(&str, usize)> = assessment
        .problems
        .iter()
        .map(|p| (p.subject.name.as_str(), p.affected))
        .collect();
    assert_eq!(problems, [("d", 0), ("vault", 2)]);
    assert_eq!(
        assessment.counts[&EsKind::ExternalSecret],
        KindCount::Counted {
            total: 4,
            failing: 3
        }
    );
}

#[test]
fn namespaced_and_cluster_stores_of_one_name_are_kept_apart() {
    let assessment = inventory(
        vec![
            // Reads the namespaced `vault`, which is fine.
            es("a", json!({}), not_ready("SecretSyncedError")),
            // Reads the cluster `vault`, which is broken.
            es(
                "b",
                json!({"secretStoreRef": {"name": "vault", "kind": "ClusterSecretStore"}}),
                not_ready("SecretSyncedError"),
            ),
        ],
        vec![
            store("vault", Some("shop"), true),
            store("vault", None, false),
        ],
    )
    .assess(now());
    let problems: Vec<(EsKind, &str, usize)> = assessment
        .problems
        .iter()
        .map(|p| (p.subject.kind, p.subject.name.as_str(), p.affected))
        .collect();
    assert_eq!(
        problems,
        [
            (EsKind::ExternalSecret, "a", 0),
            (EsKind::ClusterSecretStore, "vault", 1),
        ]
    );
}

#[test]
fn a_namespaced_store_only_covers_its_own_namespace() {
    let mut other = es("a", json!({}), not_ready("SecretSyncedError"));
    other.namespace = "elsewhere".into();
    other.stores = vec![StoreKey {
        scope: StoreScope::Namespaced("elsewhere".into()),
        name: "vault".into(),
    }];
    let assessment =
        inventory(vec![other], vec![store("vault", Some("shop"), false)]).assess(now());
    assert!(assessment.problems.iter().all(|p| p.affected == 0));
    assert_eq!(assessment.problems.len(), 2);
}

#[test]
fn unreadable_kinds_are_neither_healthy_nor_missing() {
    let mut inventory = inventory(
        vec![es("a", json!({}), not_ready("SecretSyncedError"))],
        Vec::new(),
    );
    inventory.secret_stores = KindRead::Unreadable(ReadGap::Forbidden);
    inventory.cluster_secret_stores = KindRead::NotServed;
    let assessment = inventory.assess(now());
    assert_eq!(
        assessment.counts[&EsKind::SecretStore],
        KindCount::Unreadable(ReadGap::Forbidden)
    );
    assert_eq!(
        assessment.counts[&EsKind::ClusterSecretStore],
        KindCount::NotServed
    );
    // Its store's state is unknown, so its failure stands alone.
    assert_eq!(assessment.problems.len(), 1);
    assert_eq!(assessment.findings[0].behind, None);
}

#[test]
fn a_failed_sync_is_one_cause_not_also_missing_or_stale() {
    let mut inventory = inventory(
        vec![es(
            "db",
            json!({}),
            json!({"refreshTime": ago(mins(300)), "conditions": [
                {"type": "Ready", "status": "False", "reason": "SecretSyncedError"}]}),
        )],
        Vec::new(),
    );
    inventory.secrets.set("shop", "db", false);
    let failures = &inventory.assess(now()).findings[0].failures;
    assert_eq!(
        failures,
        &[Failure::SyncFailed {
            reason: Some("SecretSyncedError".into())
        }]
    );
}

#[test]
fn a_missing_merge_target_is_the_one_cause_of_a_failed_sync() {
    let mut inventory = inventory(
        vec![es(
            "db",
            json!({"target": {"creationPolicy": "Merge"}}),
            json!({"refreshTime": ago(mins(300)), "conditions": [
                {"type": "Ready", "status": "False", "reason": "SecretSyncedError"}]}),
        )],
        Vec::new(),
    );
    inventory.secrets.set("shop", "db", false);
    let failures = &inventory.assess(now()).findings[0].failures;
    assert_eq!(
        failures,
        &[Failure::TargetMissing {
            secret: "db".into()
        }]
    );
}

#[test]
fn sync_windows_are_never_stale() {
    let windows = json!({"syncWindows": {"kind": "allow",
        "windows": [{"schedule": "0 2 * * *", "duration": "1h"}]}});
    assert!(!is_stale(windows, mins(60 * 24)));
}

#[test]
fn stores_named_by_data_entries_group_their_failures() {
    let entry_store = json!({
        "secretStoreRef": null,
        "data": [{"secretKey": "a", "sourceRef": {"storeRef":
            {"name": "global", "kind": "ClusterSecretStore"}}}],
    });
    let assessment = inventory(
        vec![
            es("a", entry_store.clone(), not_ready("SecretSyncedError")),
            es("b", entry_store, not_ready("SecretSyncedError")),
        ],
        vec![store("global", None, false)],
    )
    .assess(now());
    let problems: Vec<(EsKind, &str, usize)> = assessment
        .problems
        .iter()
        .map(|p| (p.subject.kind, p.subject.name.as_str(), p.affected))
        .collect();
    assert_eq!(problems, [(EsKind::ClusterSecretStore, "global", 2)]);
}

fn failing_parent() -> KindRead<ClusterExternalSecret> {
    KindRead::Listed(vec![
        ClusterExternalSecret::from_object(&json!({
            "metadata": {"name": "shared"},
            "status": {"failedNamespaces": [{"namespace": "team-b"}]},
        }))
        .unwrap(),
    ])
}

#[test]
fn children_of_a_failing_cluster_external_secret_are_grouped_under_it() {
    let child = |name: &str| {
        let mut es = es(name, json!({}), not_ready("SecretSyncedError"));
        es.made_by = Some("shared".into());
        es
    };
    let mut inventory = inventory(vec![child("a"), child("b")], Vec::new());
    inventory.cluster_external_secrets = failing_parent();
    let assessment = inventory.assess(now());
    let problems: Vec<(EsKind, &str, usize)> = assessment
        .problems
        .iter()
        .map(|p| (p.subject.kind, p.subject.name.as_str(), p.affected))
        .collect();
    assert_eq!(problems, [(EsKind::ClusterExternalSecret, "shared", 2)]);
    // Each is still listed, and counted once.
    assert_eq!(assessment.findings.len(), 3);
    assert_eq!(
        assessment.counts[&EsKind::ExternalSecret],
        KindCount::Counted {
            total: 2,
            failing: 2
        }
    );
}

#[test]
fn a_broken_store_takes_a_child_before_its_parent() {
    let mut child = es("c", json!({}), not_ready("SecretSyncedError"));
    child.made_by = Some("shared".into());
    let mut inventory = inventory(vec![child], vec![store("vault", Some("shop"), false)]);
    inventory.cluster_external_secrets = failing_parent();
    let assessment = inventory.assess(now());
    let problems: Vec<(EsKind, &str, usize)> = assessment
        .problems
        .iter()
        .map(|p| (p.subject.kind, p.subject.name.as_str(), p.affected))
        .collect();
    assert_eq!(
        problems,
        [
            (EsKind::ClusterExternalSecret, "shared", 0),
            (EsKind::SecretStore, "vault", 1),
        ]
    );
}

// covers UP-141
#[test]
fn up_141_classifies_all_external_secrets_problem_kinds() {
    use crate::problems::{Classifier, ExternalSecretsIssue as Issue, ProblemKind, ProblemReason};

    let rows = vec![
        es("ready", Value::Null, Value::Null),
        es("sync-failed", Value::Null, not_ready("SecretSyncedError")),
        es("missing", Value::Null, Value::Null),
        es("stale", json!({"refreshInterval": "2m"}), Value::Null),
        es(
            "on-change",
            json!({"refreshInterval": "2m", "refreshPolicy": "OnChange"}),
            Value::Null,
        ),
        es(
            "recent",
            Value::Null,
            json!({"refreshTime": ago(SignedDuration::from_secs(59))}),
        ),
        es("deleted", Value::Null, not_ready("SecretDeleted")),
    ];
    let mut inventory = inventory(
        rows,
        vec![store("bad", Some("shop"), false), store("good", None, true)],
    );
    for name in ["missing", "recent", "deleted"] {
        inventory.secrets.set("shop", name, false);
    }
    inventory.cluster_external_secrets = KindRead::Listed(vec![
        ClusterExternalSecret::from_object(&json!({
            "metadata": {"name": "cluster"},
            "status": {"failedNamespaces": [{"namespace": "dev", "reason": "message hunter2"}]},
        }))
        .unwrap(),
    ]);
    let classifier = Classifier::new("one", now());
    let (problems, grouped) = classifier.external_secrets(&inventory);
    assert!(grouped.is_empty());
    assert_eq!(problems.len(), 5);
    for (index, kind) in [
        ProblemKind::ExternalSecrets(EsKind::ExternalSecret, Issue::SyncFailed),
        ProblemKind::ExternalSecrets(EsKind::ExternalSecret, Issue::TargetMissing),
        ProblemKind::ExternalSecrets(EsKind::ExternalSecret, Issue::Stale),
        ProblemKind::ExternalSecrets(EsKind::ClusterExternalSecret, Issue::NamespacesFailing),
        ProblemKind::ExternalSecrets(EsKind::SecretStore, Issue::StoreNotReady),
    ]
    .into_iter()
    .enumerate()
    {
        assert!(
            problems.iter().any(|problem| problem.kind() == kind),
            "expected problem number {index} is missing"
        );
    }
    assert!(
        problems
            .iter()
            .any(|p| p.reason == Some(ProblemReason::SecretSyncedError))
    );
    assert!(!format!("{problems:?}").contains("hunter2"));

    inventory.secrets.insert(
        "shop",
        "missing",
        TargetPresence::Unknown(ReadGap::Forbidden),
    );
    let (problems, _) = classifier.external_secrets(&inventory);
    assert!(
        !problems.iter().any(|p| p.kind()
            == ProblemKind::ExternalSecrets(EsKind::ExternalSecret, Issue::TargetMissing))
    );
}

// covers UP-141
#[test]
fn up_141_groups_behind_stores_and_the_cluster_parent_and_recovers() {
    use crate::problems::{Classifier, ProblemSubject};

    let mut parent_child = es(
        "parent-child",
        json!({"secretStoreRef": null}),
        not_ready("SecretSyncedError"),
    );
    parent_child.made_by = Some("parent".into());
    let ns_child = es(
        "namespaced-child",
        Value::Null,
        not_ready("SecretSyncedError"),
    );
    let cluster_child = es(
        "cluster-child",
        json!({"secretStoreRef": {"name": "vault", "kind": "ClusterSecretStore"}}),
        not_ready("SecretSyncedError"),
    );
    let parent = |failed| {
        ClusterExternalSecret::from_object(&json!({
        "metadata": {"name": "parent"},
        "status": {"failedNamespaces": if failed { json!([{"namespace": "shop"}]) } else { json!([]) }},
    })).unwrap()
    };
    let mut inventory = inventory(
        vec![parent_child, ns_child, cluster_child],
        vec![
            store("vault", Some("shop"), false),
            store("vault", None, false),
        ],
    );
    inventory.cluster_external_secrets = KindRead::Listed(vec![parent(true)]);
    let classifier = Classifier::new("one", now());
    let (problems, grouped) = classifier.external_secrets(&inventory);
    assert_eq!(grouped.len(), 3);
    assert_eq!(problems.len(), 3);
    assert!(problems.iter().all(|p| p.affected == 1));
    assert!(problems.iter().any(|p| matches!(&p.id.subject,
        ProblemSubject::ExternalSecrets(subject) if subject.kind == EsKind::SecretStore && subject.namespace.as_deref() == Some("shop"))));
    assert!(problems.iter().any(|p| matches!(&p.id.subject,
        ProblemSubject::ExternalSecrets(subject) if subject.kind == EsKind::ClusterSecretStore && subject.namespace.is_none())));
    inventory.cluster_external_secrets = KindRead::Listed(vec![parent(false)]);
    inventory.secret_stores = KindRead::Listed(vec![store("vault", Some("shop"), true)]);
    inventory.cluster_secret_stores = KindRead::Listed(vec![store("vault", None, true)]);
    if let KindRead::Listed(external) = &mut inventory.external_secrets {
        for es in external {
            es.ready = Readiness::Ready { reason: None };
        }
    }
    assert_eq!(classifier.external_secrets(&inventory), (vec![], vec![]));
}

// covers UP-130: a problem starts when its `Ready` condition turned false, so one that just broke
// ranks above a problem of the same severity from before.
#[test]
fn a_problem_starts_when_the_condition_turned_false() {
    use crate::problem_list::rank;
    use crate::problems::Classifier;

    let failing = |minutes| {
        json!({"conditions": [{"type": "Ready", "status": "False",
            "reason": "SecretSyncedError", "lastTransitionTime": ago(mins(minutes))}]})
    };
    let broken = |name: &str, minutes| {
        SecretStore::from_object(
            &json!({"metadata": {"name": name, "namespace": "shop"}, "status": failing(minutes)}),
            false,
        )
        .unwrap()
    };
    let inventory = inventory(
        vec![
            es(
                "sync",
                json!({"secretStoreRef": {"name": "other"}}),
                failing(30),
            ),
            es(
                "late",
                json!({"secretStoreRef": {"name": "other"}}),
                json!({"refreshTime": ago(mins(300))}),
            ),
        ],
        vec![broken("new", 2), broken("old", 90), broken("ahead", -5)],
    );
    let (problems, _) = Classifier::new("one", now()).external_secrets(&inventory);
    let start = |name: &str| {
        let found = problems.iter().find(|problem| {
            matches!(&problem.id.subject,
                crate::problems::ProblemSubject::ExternalSecrets(s) if s.name == name)
        });
        found.unwrap().since.map(|at| at.to_string())
    };
    assert_eq!(start("new"), Some(ago(mins(2))));
    assert_eq!(start("old"), Some(ago(mins(90))));
    assert_eq!(
        start("ahead"),
        Some(now().to_string()),
        "not a time to come"
    );
    assert_eq!(start("sync"), Some(ago(mins(30))));
    assert_eq!(start("late"), Some(ago(mins(300))), "its last sync");
    let problem = |name: &str| {
        let at = start(name);
        problems
            .iter()
            .find(|p| p.since.map(|s| s.to_string()) == at)
            .unwrap()
    };
    assert!(rank(problem("new"), now()) < rank(problem("old"), now()));
}
