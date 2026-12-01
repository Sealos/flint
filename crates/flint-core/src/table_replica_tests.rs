use super::*;
use crate::store::{KindSnapshot, Store};
use crate::watch::{KubeSource, Source, WatchRequest};
use kube::client::Body;
use serde_json::json;

#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<Cell>() == 24);

fn kind(group: &str, name: &str, plural: &str) -> KindInfo {
    KindInfo {
        resource: kube::core::ApiResource {
            group: group.into(),
            version: "v1".into(),
            api_version: if group.is_empty() {
                "v1".into()
            } else {
                format!("{group}/v1")
            },
            kind: name.into(),
            plural: plural.into(),
        },
        namespaced: true,
        verbs: Vec::new(),
        singular: String::new(),
        short_names: Vec::new(),
        scale: Default::default(),
    }
}

fn table(defs: Value, cells: Value, object: Value) -> Value {
    json!({"kind": "Table", "columnDefinitions": defs, "rows": [{"cells": cells, "object": object}]})
}

fn deployment_table(full: bool) -> Value {
    let mut object = json!({"kind": "PartialObjectMetadata", "metadata": {
        "name": "web", "namespace": "demo", "generation": 2
    }});
    if full {
        object["kind"] = "Deployment".into();
        object["spec"] = json!({"replicas": 3, "strategy": {"type": "RollingUpdate"}});
        object["status"] = json!({"replicas": 4, "readyReplicas": 2, "updatedReplicas": 3,
            "availableReplicas": 1, "observedGeneration": 1});
    }
    table(
        json!([
            {"name": "Name", "type": "string"}, {"name": "Ready", "type": "string"},
            {"name": "Up-to-date", "type": "integer"}, {"name": "Available", "type": "integer"}
        ]),
        json!(["web", "1/5", 1, 0]),
        object,
    )
}

fn apply(store: &mut Store, table: Value) -> KindSnapshot {
    let result = store.apply(serde_json::from_value(table).unwrap(), false, 0);
    assert!(!result.relayout);
    store.snapshot(KindSnapshot::default())
}

fn ready(snapshot: &KindSnapshot) -> &ReplicaFacts {
    let index = snapshot.column(ColumnRole::Ready).unwrap();
    let Cell::Replicas(facts) = &snapshot.rows[0].cells[index] else {
        panic!("expected replica facts")
    };
    facts
}

#[test]
fn replica_set_store_keeps_the_raw_columns_in_server_order_and_reuses_the_layout() {
    let mut store = Store::new(true).with_kind(&kind("apps", "ReplicaSet", "replicasets"));
    let mut payload = table(
        json!([
            {"name": "Name"}, {"name": "Current", "type": "integer"}, {"name": "Other"},
            {"name": "Ready", "type": "integer", "priority": 2}, {"name": "Desired", "type": "integer"}
        ]),
        json!(["rs", 3, "other", 1, 2]),
        json!({"metadata": {"name": "rs", "namespace": "demo"}}),
    );
    let snapshot = apply(&mut store, payload.clone());
    let columns: Vec<_> = snapshot
        .columns
        .iter()
        .map(|c| (&*c.name, c.priority))
        .collect();
    assert_eq!(
        columns,
        [
            ("Name", 0),
            ("Namespace", 0),
            ("Ready", 0),
            ("Current", 1),
            ("Ready", 2),
            ("Desired", 1),
            ("Other", 0)
        ]
    );
    assert_eq!(snapshot.columns[2].key(), "flint:ready");
    assert_eq!(snapshot.columns[2].ty, ColumnType::Other);
    assert_eq!(snapshot.columns[4].key(), "server:Ready");
    assert_eq!(
        ready(&snapshot),
        &ReplicaFacts::from_cells(ReplicaKind::ReplicaSet, 1, 2, 3)
    );
    assert_eq!(snapshot.rows[0].cell_text(2, 0), "1/2 · 3 current");
    assert_eq!(snapshot.rows[0].cells[3], Cell::Int(3));
    assert_eq!(snapshot.rows[0].cells[5], Cell::Int(2));
    let repeated = apply(&mut store, payload.clone());
    assert!(Arc::ptr_eq(&snapshot.columns, &repeated.columns));

    // Interleaving a raw column elsewhere on the wire leaves the published columns the same.
    payload["columnDefinitions"]
        .as_array_mut()
        .unwrap()
        .swap(2, 3);
    payload["rows"][0]["cells"] = json!(["rs", 3, 2, "other changed", 2]);
    let reordered = apply(&mut store, payload);
    assert!(Arc::ptr_eq(&snapshot.columns, &reordered.columns));
    assert_eq!(reordered.rows[0].cell_text(2, 0), "2/2 · 3 current");
    assert_eq!(reordered.rows[0].cell_text(6, 0), "other changed");
}

#[test]
fn deployment_store_uses_full_status_then_falls_back_to_the_server_ready_cell() {
    let mut store = Store::new(true).with_kind(&kind("apps", "Deployment", "deployments"));
    let snapshot = apply(&mut store, deployment_table(true));
    assert_eq!(ready(&snapshot).text(), "2/3 · 4 current ↻ rolling out");
    assert_eq!(ready(&snapshot).generation, Some(2));
    assert_eq!(ready(&snapshot).observed_generation, Some(1));
    assert_eq!(
        ready(&snapshot).details(),
        "3 up-to-date\n1 available\nrolling out"
    );
    assert_eq!(snapshot.rows[0].cell_text(3, 0), "1/5");

    let mut event = deployment_table(false);
    event["columnDefinitions"] = Value::Null;
    let fallback = apply(&mut store, event);
    assert!(Arc::ptr_eq(&snapshot.columns, &fallback.columns));
    assert_eq!(ready(&fallback).text(), "1/5");
    assert_eq!(ready(&fallback).updated, None);
    assert_eq!(ready(&fallback).observed_generation, None);
}

#[test]
fn missing_count_columns_keep_the_server_columns_and_put_flint_ready_after_namespace() {
    let mut store = Store::new(true).with_kind(&kind("apps", "Deployment", "deployments"));
    let payload = table(
        json!([
            {"name": "Name"}, {"name": "Image"}, {"name": "Ready", "type": "string"}
        ]),
        json!(["web", "web:v2", "1/2"]),
        json!({"metadata": {"name": "web", "namespace": "demo"}}),
    );
    let snapshot = apply(&mut store, payload);
    let keys: Vec<_> = snapshot.columns.iter().map(Column::key).collect();
    assert_eq!(
        keys,
        [
            "flint:name",
            "flint:namespace",
            "flint:ready",
            "server:Image",
            "server:Ready"
        ]
    );
    assert_eq!(snapshot.columns[4].priority, 1);
    assert_eq!(ready(&snapshot).text(), "1/2");
}

#[test]
fn daemon_set_metadata_fallback_uses_its_integer_cells() {
    let mut store = Store::new(true).with_kind(&kind("apps", "DaemonSet", "daemonsets"));
    let payload = table(
        json!([
            {"name": "Name"}, {"name": "Desired"}, {"name": "Current"}, {"name": "Ready"},
            {"name": "Up-to-date"}, {"name": "Available"}
        ]),
        json!(["agent", 3, 4, 2, 1, 1]),
        json!({"metadata": {"name": "agent"}}),
    );
    let snapshot = apply(&mut store, payload);
    assert_eq!(ready(&snapshot).text(), "2/3 · 4 current");
    assert_eq!(ready(&snapshot).updated, None);
}

#[test]
fn fallback_lists_accept_resource_specific_spec_and_status() {
    let mut store = Store::new(true).with_kind(&kind("custom.test", "Widget", "widgets"));
    let snapshot = apply(
        &mut store,
        json!({"kind": "WidgetList", "items": [{
            "metadata": {"name": "widget"}, "spec": {"strategy": "fast"}, "status": "ready"
        }]}),
    );
    assert_eq!(snapshot.format, ListFormat::Fallback);
    assert_eq!(snapshot.names(), ["widget"]);
    assert_eq!(snapshot.column(ColumnRole::Ready), None);
}

#[tokio::test]
#[allow(
    clippy::disallowed_methods,
    reason = "the test uses an in-process transport"
)]
async fn one_shot_deployment_lists_request_metadata_and_keep_the_server_columns() {
    let service = tower::service_fn(|request: http::Request<Body>| async move {
        let query = request.uri().query().unwrap();
        assert!(
            query
                .split('&')
                .any(|pair| pair == "includeObject=Metadata")
        );
        assert_eq!(request.headers()["accept"], TABLE_ACCEPT);
        let body = Body::from(deployment_table(false).to_string().into_bytes());
        Ok::<_, std::convert::Infallible>(http::Response::new(body))
    });
    let client = Client::new(service, "default");
    let deployment = kind("apps", "Deployment", "deployments");
    let page = list_table(&client, &deployment, &ListQuery::default())
        .await
        .unwrap();
    let keys: Vec<_> = page.columns.iter().map(Column::key).collect();
    assert_eq!(
        keys,
        [
            "flint:name",
            "flint:namespace",
            "server:Ready",
            "server:Up-to-date",
            "server:Available"
        ]
    );
    assert_eq!(page.columns[2].priority, 0);
    assert_eq!(page.rows[0].cells[2], Cell::Text("1/5".into()));
}

#[tokio::test]
#[allow(
    clippy::disallowed_methods,
    reason = "the test uses an in-process transport"
)]
async fn live_lists_and_watches_request_full_objects_only_for_rollout_kinds() {
    for (group, name, plural, include) in [
        ("apps", "Deployment", "deployments", "Object"),
        ("apps", "StatefulSet", "statefulsets", "Object"),
        ("apps", "DaemonSet", "daemonsets", "Object"),
        ("apps", "ReplicaSet", "replicasets", "Metadata"),
        (
            "",
            "ReplicationController",
            "replicationcontrollers",
            "Metadata",
        ),
        ("", "Pod", "pods", "Metadata"),
        ("custom.test", "Deployment", "deployments", "Metadata"),
    ] {
        let service = tower::service_fn(move |request: http::Request<Body>| async move {
            let query = request.uri().query().unwrap();
            assert_eq!(
                query
                    .split('&')
                    .find_map(|pair| pair.strip_prefix("includeObject=")),
                Some(include)
            );
            assert_eq!(request.headers()["accept"], TABLE_ACCEPT);
            let body = if query.split('&').any(|pair| pair == "watch=true") {
                Body::from(Vec::new())
            } else {
                Body::from(deployment_table(false).to_string().into_bytes())
            };
            Ok::<_, std::convert::Infallible>(http::Response::new(body))
        });
        let source = KubeSource::new(Client::new(service, "default"), None, Default::default());
        let kind = kind(group, name, plural);
        assert!(
            source
                .list(&kind, None, None, None)
                .await
                .unwrap()
                .is_table()
        );
        let watch = WatchRequest {
            resource_version: "1".into(),
            initial_events: false,
            timeout_secs: 5,
        };
        let _events = source.watch(&kind, None, watch).await.unwrap();
    }
}

#[test]
fn a_server_ready_left_beside_flint_ready_is_demoted_to_wide() {
    let mut store = Store::new(true).with_kind(&kind("apps", "Deployment", "deployments"));
    // no Up-to-date or Available column, so the server columns are kept, not replaced
    let payload = table(
        json!([{"name": "Name"}, {"name": "Ready", "type": "string"}]),
        json!(["web", "1/2"]),
        json!({"metadata": {"name": "web", "namespace": "demo"}}),
    );
    let snapshot = apply(&mut store, payload);
    let ready: Vec<_> = snapshot
        .columns
        .iter()
        .filter(|c| &*c.name == "Ready")
        .map(|c| (c.role, c.priority))
        .collect();
    assert_eq!(ready, [(ColumnRole::Ready, 0), (ColumnRole::Value, 1)]);
}
