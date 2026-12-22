use serde_json::json;

use super::*;

fn pod(uid: &str, phase: &str, cpu: &str) -> Pod {
    serde_json::from_value(json!({
        "kind": "Pod",
        "metadata": {"namespace": "dev", "uid": uid, "resourceVersion": "3"},
        "spec": {"containers": [{"name": "app", "resources": {"requests": {"cpu": cpu}}}]},
        "status": {"phase": phase},
    }))
    .unwrap()
}

#[test]
fn tally_replaces_contributions_and_removes_finished_and_deleted_pods() {
    let mut tally = Tally::default();
    let cpu = |tally: &Tally| tally.total("dev").cpu.millis();
    assert!(tally.apply(pod("one", "Pending", "100m"), false).unwrap());
    assert!(tally.apply(pod("two", "Running", "200m"), false).unwrap());
    assert!(!tally.apply(pod("two", "Running", "200m"), false).unwrap());
    assert_eq!(cpu(&tally), 300);

    assert!(tally.apply(pod("one", "Running", "500m"), false).unwrap());
    assert_eq!(cpu(&tally), 700);
    assert!(tally.apply(pod("two", "Succeeded", "200m"), false).unwrap());
    assert_eq!(cpu(&tally), 500);
    assert!(tally.apply(pod("one", "Running", "500m"), true).unwrap());
    assert!(!tally.apply(pod("one", "Running", "500m"), true).unwrap());
    assert!(tally.totals().is_empty());
    assert!(tally.previous.is_empty());
}

#[test]
fn reads_pod_objects_and_versions_from_tables_and_plain_responses() {
    let object = serde_json::to_value(pod("one", "Pending", "100m")).unwrap();
    let table = json!({"kind": "Table", "rows": [{"object": object.clone()}]});
    let list =
        json!({"kind": "PodList", "metadata": {"resourceVersion": "3"}, "items": [object.clone()]});
    let plain = object;
    for response in [table, list, plain] {
        let wire: Wire = serde_json::from_value(response).unwrap();
        assert_eq!(wire.version(), Some("3"));
        let mut tally = Tally::default();
        for pod in wire.pods().unwrap() {
            tally.apply(pod, false).unwrap();
        }
        assert_eq!(tally.total("dev").cpu.millis(), 100);
    }
}

#[test]
fn a_table_with_only_pod_metadata_does_not_claim_to_know_requests() {
    let parsed = serde_json::from_value::<Wire>(json!({
        "kind": "Table",
        "rows": [{"object": {"kind": "PartialObjectMetadata", "metadata": {"namespace": "dev", "uid": "pod"}}}]
    }));
    assert!(parsed.is_err());
    let wire: Wire = serde_json::from_value(json!({
        "kind": "Table",
        "rows": [{"object": {"metadata": {"namespace": "dev", "uid": "pod"}}}]
    }))
    .unwrap();
    let mut tally = Tally::default();
    assert!(tally.apply(wire.pods().unwrap().remove(0), false).is_err());
    assert!(tally.totals().is_empty());
}

#[test]
fn tally_lists_the_running_pods_whether_or_not_they_request_anything() {
    let named = |uid: &str, phase: &str| {
        let mut pod = pod(uid, phase, "0");
        pod.metadata.name = Some(format!("web-{uid}"));
        pod.metadata.creation_timestamp =
            Some(serde_json::from_value(json!("1970-01-01T00:01:00Z")).unwrap());
        pod
    };
    let names = |tally: &Tally| {
        let mut names: Vec<_> = tally.running_in("dev").keys().cloned().collect();
        names.sort();
        names
    };
    let mut tally = Tally::default();
    assert!(tally.apply(named("one", "Running"), false).unwrap());
    assert!(!tally.apply(named("one", "Running"), false).unwrap());
    assert!(!tally.apply(named("two", "Pending"), false).unwrap());
    assert_eq!(names(&tally), ["web-one".into()]);
    assert_eq!(tally.running_in("dev")["web-one"], Some(60));

    assert!(tally.apply(named("two", "Running"), false).unwrap());
    assert!(tally.apply(named("one", "Succeeded"), false).unwrap());
    assert_eq!(names(&tally), ["web-two".into()]);
    assert!(tally.apply(named("two", "Running"), true).unwrap());
    assert!(tally.running().is_empty());
}
