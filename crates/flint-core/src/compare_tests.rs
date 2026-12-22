//! The cross-cluster comparison: matching, ignored fields, redaction and unreadable sides.

use std::sync::Arc;

use serde_json::{Value, json};

use super::*;
use crate::cluster::ClusterError;

fn detail(object: Value) -> SideRead {
    SideRead::Present(Arc::new(ObjectDetail {
        object,
        yaml: String::new(),
        managed_fields: Some(json!([{"manager": "kubectl"}])),
        events: Vec::new(),
        events_truncated: false,
        events_error: None,
    }))
}

fn target(kind: KindId) -> CompareTarget {
    CompareTarget {
        kind,
        namespace: Some("demo".into()),
        name: "web".into(),
    }
}

fn deployments() -> CompareTarget {
    target(KindId::new("apps", "deployments"))
}

fn secrets() -> CompareTarget {
    target(KindId::new("", "secrets"))
}

fn deployment(image: &str, uid: &str) -> Value {
    json!({
        "apiVersion": "apps/v1",
        "kind": "Deployment",
        "metadata": {
            "name": "web",
            "namespace": "demo",
            "uid": uid,
            "resourceVersion": uid,
            "generation": 3,
            "creationTimestamp": "2026-01-01T00:00:00Z",
            "labels": {"app.kubernetes.io/name": "web"},
            "annotations": {"deployment.kubernetes.io/revision": uid},
            "ownerReferences": [{"kind": "Thing", "name": "owner", "uid": uid}],
        },
        "spec": {"template": {"spec": {"containers": [{"name": "app", "image": image}]}}},
        "status": {"readyReplicas": 1},
    })
}

fn secret(value: &str, annotation: &str) -> Value {
    json!({
        "apiVersion": "v1",
        "kind": "Secret",
        "metadata": {
            "name": "web",
            "namespace": "demo",
            "annotations": {
                "kubectl.kubernetes.io/last-applied-configuration": annotation,
                "custom/copy": annotation,
                "meta.helm.sh/release-name": "web",
            },
        },
        "type": "Opaque",
        "data": {"password": value},
        "stringData": {"token": value},
    })
}

fn row<'a>(comparison: &'a Comparison, path: &str) -> &'a CompareRow {
    comparison
        .rows
        .iter()
        .find(|row| row.path == path)
        .unwrap_or_else(|| panic!("no row {path}"))
}

const IMAGE: &str = "spec.template.spec.containers[name=\"app\"].image";

#[test]
fn a_changed_field_is_the_only_difference() {
    let reads = [
        detail(deployment("web:1", "a")),
        detail(deployment("web:2", "b")),
    ];
    let result = compare(&deployments(), &reads, CompareOptions::default());
    let differing: Vec<&str> = result
        .rows
        .iter()
        .filter(|row| row.state == RowState::Differs)
        .map(|row| row.path.as_str())
        .collect();
    assert_eq!(differing, [IMAGE]);
    assert_eq!(result.verdict(), Verdict::Differs { fields: 1 });
    assert_eq!(
        row(&result, IMAGE).values,
        [
            FieldValue::Value(json!("web:1")),
            FieldValue::Value(json!("web:2"))
        ]
    );
}

#[test]
fn volatile_fields_are_ignored_by_default_and_kept_on_request() {
    let reads = [
        detail(deployment("web:1", "a")),
        detail(deployment("web:1", "b")),
    ];
    let result = compare(&deployments(), &reads, CompareOptions::default());
    assert_eq!(result.verdict(), Verdict::Same);
    for gone in [
        "uid",
        "resourceVersion",
        "managedFields",
        "status",
        "revision",
    ] {
        assert!(
            result.rows.iter().all(|row| !row.path.contains(gone)),
            "{gone}"
        );
    }

    let all = compare(
        &deployments(),
        &reads,
        CompareOptions {
            include_volatile: true,
            ..Default::default()
        },
    );
    assert!(all.rows.iter().all(|row| !row.path.starts_with("status")));
    assert_eq!(row(&all, "metadata.uid").state, RowState::Differs);
    assert_eq!(
        row(&all, "metadata.managedFields[0].manager").state,
        RowState::Same
    );
}

fn pod_with_init(names: &[&str]) -> Value {
    let items: Vec<Value> = names
        .iter()
        .map(|name| json!({"name": name, "image": format!("{name}:1")}))
        .collect();
    json!({"kind": "Pod", "apiVersion": "v1", "spec": {"initContainers": items}})
}

#[test]
fn a_reordered_list_differs_in_one_row_with_items_still_matched_by_name() {
    let reads = [
        detail(pod_with_init(&["migrate", "seed"])),
        detail(pod_with_init(&["seed", "migrate"])),
    ];
    let result = compare(&target(KindId::pods()), &reads, CompareOptions::default());
    assert_eq!(result.verdict(), Verdict::Differs { fields: 1 });
    let order = row(&result, "spec.initContainers[order]");
    assert_eq!(order.state, RowState::Differs);
    assert_eq!(
        order.values[0],
        FieldValue::Value(json!(["migrate", "seed"]))
    );
    assert_eq!(
        row(&result, "spec.initContainers[name=\"seed\"].image").state,
        RowState::Same
    );
}

#[test]
fn an_added_item_is_not_also_called_a_reorder() {
    let reads = [
        detail(pod_with_init(&["migrate", "seed"])),
        detail(pod_with_init(&["migrate", "extra", "seed"])),
    ];
    let result = compare(&target(KindId::pods()), &reads, CompareOptions::default());
    assert!(result.rows.iter().all(|row| !row.path.ends_with(ORDER)));
    assert!(
        result
            .rows
            .iter()
            .filter(|row| row.state == RowState::Differs)
            .all(|row| row.path.contains("extra"))
    );
}

#[test]
fn a_deletion_timestamp_is_volatile() {
    let mut deleting = deployment("web:1", "b");
    deleting["metadata"]["deletionTimestamp"] = json!("2026-02-01T00:00:00Z");
    let reads = [detail(deployment("web:1", "a")), detail(deleting)];
    let result = compare(&deployments(), &reads, CompareOptions::default());
    assert_eq!(result.verdict(), Verdict::Same);
    let all = compare(
        &deployments(),
        &reads,
        CompareOptions {
            include_volatile: true,
            ..Default::default()
        },
    );
    assert_eq!(
        row(&all, "metadata.deletionTimestamp").state,
        RowState::Differs
    );
}

#[test]
fn an_object_outside_the_target_namespace_is_unavailable() {
    let mut cluster_scoped = deployment("web:1", "a");
    cluster_scoped["metadata"]
        .as_object_mut()
        .unwrap()
        .remove("namespace");
    let mut elsewhere = deployment("web:1", "a");
    elsewhere["metadata"]["namespace"] = json!("other");
    for object in [cluster_scoped.clone(), elsewhere] {
        let SideRead::Present(read) = detail(object) else {
            unreachable!()
        };
        assert!(matches!(
            SideRead::from_fetch(&deployments(), Ok(read)),
            SideRead::Unavailable(ref why) if why == OTHER_SCOPE
        ));
    }

    let SideRead::Present(namespaced) = detail(deployment("web:1", "a")) else {
        unreachable!()
    };
    assert!(matches!(
        SideRead::from_fetch(&deployments(), Ok(namespaced.clone())),
        SideRead::Present(_)
    ));
    let cluster_target = CompareTarget {
        namespace: None,
        ..deployments()
    };
    assert!(matches!(
        SideRead::from_fetch(&cluster_target, Ok(namespaced)),
        SideRead::Unavailable(ref why) if why == OTHER_SCOPE
    ));
    let SideRead::Present(cluster_read) = detail(cluster_scoped) else {
        unreachable!()
    };
    assert!(matches!(
        SideRead::from_fetch(&cluster_target, Ok(cluster_read)),
        SideRead::Present(_)
    ));
}

#[test]
fn no_secret_annotation_value_is_shown_or_compared() {
    const HELM: &str = "metadata.annotations[\"meta.helm.sh/release-name\"]";
    let with_release = |release: &str| {
        let mut object = secret("b25l", "x");
        object["metadata"]["annotations"]["meta.helm.sh/release-name"] = json!(release);
        object
    };
    let different = [
        detail(with_release("release-one")),
        detail(with_release("release-two")),
    ];
    let equal = [
        detail(with_release("release-one")),
        detail(with_release("release-one")),
    ];
    let shown = compare(&secrets(), &different, CompareOptions::default());
    assert_eq!(
        shown,
        compare(&secrets(), &equal, CompareOptions::default())
    );
    let text = format!("{shown:?}");
    assert!(!text.contains("release-one") && !text.contains("release-two"));
    assert_eq!(row(&shown, HELM).state, RowState::Hidden);
    assert_eq!(
        row(&shown, HELM).values,
        [FieldValue::Hidden, FieldValue::Hidden]
    );
}

#[test]
fn a_key_holding_dots_is_not_a_nested_path() {
    let reads = [
        detail(deployment("web:1", "a")),
        detail(deployment("web:1", "b")),
    ];
    let result = compare(&deployments(), &reads, CompareOptions::default());
    row(&result, "metadata.labels[\"app.kubernetes.io/name\"]");
}

#[test]
fn a_string_and_a_number_are_different_values() {
    let object = |value: Value| json!({"kind": "Thing", "apiVersion": "v1", "spec": {"a": value}});
    let reads = [detail(object(json!("1"))), detail(object(json!(1)))];
    let result = compare(&deployments(), &reads, CompareOptions::default());
    assert_eq!(row(&result, "spec.a").state, RowState::Differs);
}

// Different values, and equal ones, must read the same: a comparison can't be an equality oracle.
#[test]
fn secret_values_are_never_kept_or_compared() {
    for options in [
        CompareOptions::default(),
        CompareOptions {
            include_volatile: true,
            include_status: true,
        },
    ] {
        let different = [
            detail(secret("c2VjcmV0LW9uZQ==", "copy-one")),
            detail(secret("c2VjcmV0LXR3bw==", "copy-two")),
        ];
        let equal = [
            detail(secret("c2VjcmV0LW9uZQ==", "copy-one")),
            detail(secret("c2VjcmV0LW9uZQ==", "copy-one")),
        ];
        let shown = compare(&secrets(), &different, options);
        assert_eq!(shown, compare(&secrets(), &equal, options));
        let text = format!("{shown:?}");
        for value in ["c2VjcmV0", "copy-one", "copy-two"] {
            assert!(!text.contains(value), "{value} in {text}");
        }
        for path in ["data.password", "stringData.token"] {
            let hidden = row(&shown, path);
            assert_eq!(hidden.state, RowState::Hidden);
            assert_eq!(hidden.values, [FieldValue::Hidden, FieldValue::Hidden]);
        }
        assert_eq!(
            row(&shown, "metadata.annotations[\"custom/copy\"]").state,
            RowState::Hidden
        );
        assert!(matches!(
            shown.verdict(),
            Verdict::SameExceptHidden { fields: 3.. }
        ));
    }
}

#[test]
fn a_secret_key_on_one_side_is_a_difference_without_its_value() {
    let mut extra = secret("b25l", "x");
    extra["data"]["extra"] = json!("dG9wLXNlY3JldA==");
    let reads = [detail(secret("b25l", "x")), detail(extra)];
    let result = compare(&secrets(), &reads, CompareOptions::default());
    let key = row(&result, "data.extra");
    assert_eq!(key.state, RowState::Differs);
    assert_eq!(key.values, [FieldValue::NotSet, FieldValue::Hidden]);
    assert!(!format!("{result:?}").contains("dG9wLXNlY3JldA"));
}

#[test]
fn a_secret_field_of_an_unexpected_shape_is_hidden_whole() {
    let mut odd = secret("b25l", "x");
    odd["data"] = json!("raw-value");
    odd["metadata"]["annotations"] = json!("raw-annotation");
    let reads = [detail(odd.clone()), detail(odd)];
    let result = compare(&secrets(), &reads, CompareOptions::default());
    let text = format!("{result:?}");
    assert!(!text.contains("raw-value") && !text.contains("raw-annotation"));
    assert_eq!(row(&result, "data").values[0], FieldValue::Hidden);
    assert_eq!(
        row(&result, "metadata.annotations").values[0],
        FieldValue::Hidden
    );
}

#[test]
fn only_the_servers_not_found_for_this_kind_means_missing() {
    let kind = deployments();
    let summary = |text: &str| ClusterError::Api(text.to_owned()).summary().to_string();
    let not_found = summary("NotFound: deployments.apps \"web\" not found");
    assert!(matches!(
        SideRead::from_fetch(&kind, Err(not_found)),
        SideRead::Missing
    ));
    for error in [
        summary("NotFound: the server could not find the requested resource"),
        summary("NotFound: namespaces \"demo\" not found"),
        summary("forbidden: User \"jane\" cannot get deployments.apps"),
        "\"prod\" is not connected".to_owned(),
        "\"prod\" does not serve deployments.apps".to_owned(),
        "the core stopped before answering".to_owned(),
    ] {
        assert!(
            matches!(
                SideRead::from_fetch(&kind, Err(error.clone())),
                SideRead::Unavailable(ref why) if *why == error
            ),
            "{error}"
        );
    }
}

#[test]
fn a_missing_side_is_told_from_an_unreadable_one() {
    let reads = [
        detail(deployment("web:1", "a")),
        detail(deployment("web:1", "b")),
        SideRead::Missing,
        SideRead::Unavailable("\"prod\" is not connected".into()),
    ];
    let result = compare(&deployments(), &reads, CompareOptions::default());
    assert_eq!(result.verdict(), Verdict::MatchOnSome);
    assert_eq!(result.sides[2], SideState::Missing);
    assert_eq!(
        result.sides[3],
        SideState::Unavailable("\"prod\" is not connected".into())
    );
    let image = row(&result, IMAGE);
    assert_eq!(image.state, RowState::Same);
    assert_eq!(image.values[2], FieldValue::NoObject);
    assert_eq!(image.values[3], FieldValue::Unknown);
}

#[test]
fn fewer_than_two_objects_are_not_called_the_same() {
    let reads = [
        detail(deployment("web:1", "a")),
        SideRead::Unavailable("timed out".into()),
    ];
    let result = compare(&deployments(), &reads, CompareOptions::default());
    assert_eq!(result.verdict(), Verdict::NotComparable);
    assert!(
        result
            .rows
            .iter()
            .all(|row| row.state == RowState::NotCompared)
    );

    let none = [SideRead::Missing, SideRead::Unavailable("x".into())];
    let result = compare(&deployments(), &none, CompareOptions::default());
    assert_eq!(result.verdict(), Verdict::NotComparable);
    assert!(result.rows.is_empty());
}

#[test]
fn an_answer_still_on_its_way_gives_no_verdict() {
    let reads = [
        detail(deployment("web:1", "a")),
        detail(deployment("web:2", "b")),
        SideRead::Reading,
    ];
    let result = compare(&deployments(), &reads, CompareOptions::default());
    assert_eq!(result.verdict(), Verdict::Reading);
    assert_eq!(row(&result, IMAGE).values[2], FieldValue::Unknown);
}

#[test]
fn coverage_counts_what_an_incomplete_comparison_left_out() {
    let reads = [
        detail(deployment("web:1", "a")),
        detail(deployment("web:2", "b")),
        SideRead::Missing,
        SideRead::Unavailable("timed out".into()),
    ];
    let result = compare(&deployments(), &reads, CompareOptions::default());
    assert_eq!(result.verdict(), Verdict::Differs { fields: 1 });
    assert_eq!(
        result.coverage(),
        Some(Coverage {
            compared: 2,
            total: 4,
            missing: 1,
            unavailable: 1,
        })
    );
    let complete = compare(&deployments(), &reads[..2], CompareOptions::default());
    assert_eq!(complete.coverage(), None);
    let reading = compare(
        &deployments(),
        &[SideRead::Reading, SideRead::Missing],
        CompareOptions::default(),
    );
    assert_eq!(reading.coverage(), None);
}

#[test]
fn a_withdrawn_cluster_leaves_nothing_behind() {
    let reads = [
        detail(deployment("web:1", "a")),
        detail(deployment("web:old", "b")),
    ];
    let mut result = compare(&deployments(), &reads, CompareOptions::default());
    result.withdraw(1, "gone");
    assert_eq!(result.sides[1], SideState::Unavailable("gone".into()));
    assert_eq!(result.verdict(), Verdict::NotComparable);
    assert!(!format!("{result:?}").contains("web:old"));
    assert_eq!(row(&result, IMAGE).values[1], FieldValue::Unknown);
}

// covers #1460: status is a choice of its own, without the fields that always differ.
#[test]
fn status_is_compared_on_its_own() {
    let mut behind = deployment("web:1", "b");
    behind["status"]["readyReplicas"] = json!(0);
    let reads = [detail(deployment("web:1", "a")), detail(behind)];
    let plain = compare(&deployments(), &reads, CompareOptions::default());
    assert_eq!(plain.verdict(), Verdict::Same);
    assert!(plain.status_skipped);

    let status = CompareOptions {
        include_status: true,
        ..Default::default()
    };
    let result = compare(&deployments(), &reads, status);
    assert!(!result.status_skipped);
    assert_eq!(result.verdict(), Verdict::Differs { fields: 1 });
    assert_eq!(
        row(&result, "status.readyReplicas").state,
        RowState::Differs
    );
    for gone in ["uid", "resourceVersion", "managedFields"] {
        assert!(result.rows.iter().all(|row| !row.path.contains(gone)));
    }
}

#[test]
fn only_an_object_with_a_status_has_it_skipped() {
    let config = json!({"apiVersion": "v1", "kind": "ConfigMap", "status": {}});
    let reads = [detail(config.clone()), detail(config)];
    let configmaps = target(KindId::new("", "configmaps"));
    assert!(!compare(&configmaps, &reads, CompareOptions::default()).status_skipped);
}

fn trouble(kind: KindId, object: Value) -> Option<String> {
    health_of(&kind, &object).trouble
}

// covers #1460: a match says nothing of an object that is going away or not ready.
#[test]
fn an_object_deleted_or_not_ready_is_told_beside_a_match() {
    let mut leaving = deployment("web:1", "b");
    leaving["metadata"]["deletionTimestamp"] = json!("2026-02-01T00:00:00Z");
    leaving["spec"]["replicas"] = json!(3);
    let mut ready = deployment("web:1", "a");
    ready["spec"]["replicas"] = json!(3);
    ready["status"] = json!({"replicas": 3, "readyReplicas": 3, "updatedReplicas": 3,
                             "observedGeneration": 3});
    let reads = [detail(ready), detail(leaving), SideRead::Missing];
    let mut result = compare(&deployments(), &reads, CompareOptions::default());
    assert_eq!(result.verdict(), Verdict::MatchOnSome);
    let expected = SideHealth {
        deleting: true,
        trouble: Some("1 of 3 ready".to_owned()),
    };
    assert_eq!(
        result.health,
        [SideHealth::default(), expected, SideHealth::default()]
    );
    result.withdraw(1, "gone");
    assert_eq!(result.health[1], SideHealth::default());
}

#[test]
fn trouble_is_read_from_conditions_and_phases() {
    let object = |status: Value| json!({"kind": "Thing", "apiVersion": "v1", "status": status});
    let condition = |type_: &str, status: &str| json!({"type": type_, "status": status});
    let said = |status: Value| trouble(KindId::new("", "nodes"), object(status));
    let failing = json!({"conditions": [condition("MemoryPressure", "True"),
                                         condition("Ready", "False")]});
    assert_eq!(said(failing).as_deref(), Some("Ready is False"));
    let silent = json!({"conditions": [condition("Ready", "Unknown")]});
    assert_eq!(said(silent).as_deref(), Some("Ready is Unknown"));
    let pending = object(json!({"phase": "Pending"}));
    assert_eq!(
        trouble(KindId::pods(), pending).as_deref(),
        Some("phase is Pending")
    );
    // A type Flint does not know is not repeated, and a finished pod is not in trouble.
    assert_eq!(
        said(json!({"conditions": [condition("b25l", "False")]})),
        None
    );
    let done = json!({"phase": "Succeeded", "conditions": [condition("Ready", "False")]});
    assert_eq!(said(done), None);

    let paused = json!({"kind": "Deployment", "apiVersion": "apps/v1",
                        "spec": {"replicas": 0}, "status": {}});
    assert_eq!(trouble(deployments().kind, paused), None);
}

#[test]
fn a_secrets_status_is_never_kept_or_read() {
    let mut odd = secret("b25l", "x");
    odd["status"] = json!({"phase": "Failed", "copy": "b25l"});
    let options = CompareOptions {
        include_volatile: true,
        include_status: true,
    };
    let result = compare(&secrets(), &[detail(odd.clone()), detail(odd)], options);
    assert!(
        result
            .rows
            .iter()
            .all(|row| !row.path.starts_with("status"))
    );
    assert_eq!(result.health[0], SideHealth::default());
}

fn outliers(values: &[Value]) -> Vec<bool> {
    let reads: Vec<SideRead> = values
        .iter()
        .map(|value| match value {
            Value::Null => SideRead::Unavailable("timed out".into()),
            value => {
                detail(json!({"kind": "Thing", "apiVersion": "v1", "spec": {"a": value, "b": 1}}))
            }
        })
        .collect();
    let result = compare(&deployments(), &reads, CompareOptions::default());
    row(&result, "spec.a").outliers(&result.sides)
}

// covers #1460
#[test]
fn only_a_value_unlike_most_is_an_outlier() {
    let (a, b, c) = (json!("a"), json!("b"), json!("c"));
    assert_eq!(
        outliers(&[a.clone(), a.clone(), b.clone()]),
        [false, false, true]
    );
    assert_eq!(
        outliers(&[b.clone(), a.clone(), a.clone(), c.clone()]),
        [true, false, false, true]
    );
    // A tie, two clusters, and a match name none.
    for even in [
        vec![a.clone(), b.clone()],
        vec![a.clone(), a.clone(), b.clone(), b.clone()],
        vec![a.clone(), b.clone(), c],
        vec![a.clone(), a.clone()],
    ] {
        assert!(!outliers(&even).contains(&true), "{even:?}");
    }
    // An unread cluster neither votes nor stands out.
    assert_eq!(
        outliers(&[a.clone(), Value::Null, a, b]),
        [false, false, false, true]
    );
}

// Unlike hidden values must not show through who stands out.
#[test]
fn hidden_values_count_as_one_when_one_cluster_lacks_the_key() {
    let mut lacking = secret("dHdv", "x");
    lacking["data"] = json!({});
    let reads = [
        detail(secret("b25l", "x")),
        detail(secret("dHdv", "x")),
        detail(lacking),
    ];
    let result = compare(&secrets(), &reads, CompareOptions::default());
    let key = row(&result, "data.password");
    assert_eq!(key.outliers(&result.sides), [false, false, true]);
}

// covers #1460: another project's idle state is not trouble.
#[test]
fn a_condition_flint_does_not_know_of_a_kind_says_nothing() {
    let operator = |type_: &str, status: &str| {
        let object = json!({
            "kind": "ClusterOperator",
            "apiVersion": "config.openshift.io/v1",
            "status": {"phase": "Pending", "conditions": [{"type": type_, "status": status}]},
        });
        trouble(
            KindId::new("config.openshift.io", "clusteroperators"),
            object,
        )
    };
    assert_eq!(operator("Progressing", "False"), None);
    assert_eq!(operator("Accepted", "False"), None);
    assert_eq!(operator("Ready", "Unknown"), None);
    assert_eq!(
        operator("Available", "False").as_deref(),
        Some("Available is False")
    );
    let job = json!({"kind": "Job", "apiVersion": "batch/v1",
                     "status": {"conditions": [{"type": "Failed", "status": "True"}]}});
    assert_eq!(
        trouble(KindId::new("batch", "jobs"), job).as_deref(),
        Some("Failed is True")
    );
}
