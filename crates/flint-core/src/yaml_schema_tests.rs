use serde_json::{Value, json};

use super::{Anchor, ObjectSchemas, Seg, document_url, path_text, read_capped};

/// The apps/v1 document recorded from the kind dev cluster.
const APPS_V1: &str = include_str!("../../flint-e2e/fixtures/openapi/v3/apis/apps/v1.json");

fn apps_v1() -> ObjectSchemas {
    ObjectSchemas::new(serde_json::from_str(APPS_V1).unwrap())
}

fn deployment() -> Value {
    json!({
        "apiVersion": "apps/v1",
        "kind": "Deployment",
        "metadata": {"name": "web", "namespace": "demo", "creationTimestamp": null,
                     "labels": {"app": "web"}},
        "spec": {
            "replicas": 2,
            "selector": {"matchLabels": {"app": "web"}},
            "strategy": {"rollingUpdate": {"maxSurge": "25%", "maxUnavailable": 1}},
            "template": {
                "metadata": {"labels": {"app": "web"}},
                "spec": {"containers": [{
                    "name": "web",
                    "image": "nginx",
                    "imagePullPolicy": "IfNotPresent",
                    "ports": [{"containerPort": 80, "protocol": "TCP"}],
                    "resources": {"limits": {"cpu": 1, "memory": "64Mi"}},
                }]},
            },
        },
    })
}

fn messages(schemas: &ObjectSchemas, object: &Value) -> Vec<(String, String)> {
    schemas
        .check(object)
        .into_iter()
        .map(|issue| (path_text(&issue.path), issue.message))
        .collect()
}

#[test]
fn a_valid_deployment_has_no_problems() {
    assert_eq!(messages(&apps_v1(), &deployment()), vec![]);
}

#[test]
fn a_wrong_type_names_the_field_and_both_types() {
    let mut object = deployment();
    object["spec"]["replicas"] = json!("three");
    let issues = apps_v1().check(&object);
    assert_eq!(issues.len(), 1, "{issues:?}");
    assert_eq!(
        issues[0].path,
        vec![Seg::Key("spec".into()), Seg::Key("replicas".into())]
    );
    assert_eq!(issues[0].anchor, Anchor::Value);
    assert_eq!(
        issues[0].message,
        "\"spec.replicas\" must be an integer, not a string"
    );
}

#[test]
fn a_decimal_is_not_an_integer() {
    let mut object = deployment();
    object["spec"]["replicas"] = json!(2.5);
    let found = messages(&apps_v1(), &object);
    assert_eq!(found.len(), 1);
    assert!(found[0].1.contains("not a decimal number"), "{found:?}");
}

#[test]
fn an_unknown_field_is_named_on_its_key() {
    let mut object = deployment();
    object["spec"]["replica"] = json!(3);
    let issues = apps_v1().check(&object);
    assert_eq!(issues.len(), 1, "{issues:?}");
    assert_eq!(issues[0].anchor, Anchor::Key);
    assert_eq!(path_text(&issues[0].path), "spec.replica");
    assert_eq!(issues[0].message, "unknown field \"replica\" in \"spec\"");
}

#[test]
fn a_missing_required_field_is_named_on_its_parent() {
    let mut object = deployment();
    object["spec"]["template"]["spec"]["containers"][0]
        .as_object_mut()
        .unwrap()
        .remove("name");
    object["spec"].as_object_mut().unwrap().remove("selector");
    assert_eq!(
        messages(&apps_v1(), &object),
        vec![
            (
                "spec".to_owned(),
                "\"spec\" is missing the required field \"selector\"".to_owned()
            ),
            (
                "spec.template.spec.containers[0]".to_owned(),
                "\"spec.template.spec.containers[0]\" is missing the required field \"name\""
                    .to_owned()
            ),
        ]
    );
}

#[test]
fn int_or_string_and_quantities_take_either() {
    let mut object = deployment();
    object["spec"]["strategy"]["rollingUpdate"]["maxSurge"] = json!(1);
    object["spec"]["template"]["spec"]["containers"][0]["resources"]["limits"]["cpu"] =
        json!("500m");
    assert_eq!(messages(&apps_v1(), &object), vec![]);

    object["spec"]["strategy"]["rollingUpdate"]["maxSurge"] = json!(true);
    object["spec"]["template"]["spec"]["containers"][0]["resources"]["limits"]["cpu"] = json!([1]);
    let found = messages(&apps_v1(), &object);
    assert_eq!(found.len(), 2, "{found:?}");
    assert!(
        found
            .iter()
            .any(|(path, m)| path == "spec.strategy.rollingUpdate.maxSurge"
                && m.ends_with("must be an integer or a string, not true or false")),
        "{found:?}"
    );
    assert!(
        found.iter().any(|(path, m)| path
            == "spec.template.spec.containers[0].resources.limits.cpu"
            && m.ends_with("must be a string or a number, not a list")),
        "{found:?}"
    );
}

#[test]
fn an_enum_lists_its_values_and_never_the_typed_one() {
    let mut object = deployment();
    object["spec"]["template"]["spec"]["containers"][0]["imagePullPolicy"] = json!("Sometimes");
    let found = messages(&apps_v1(), &object);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(
        found[0].1.contains("Always, IfNotPresent, Never"),
        "{found:?}"
    );
    assert!(!found[0].1.contains("Sometimes"), "{found:?}");
}

#[test]
fn a_kind_the_document_does_not_have_is_not_checked() {
    let object = json!({"apiVersion": "v1", "kind": "ConfigMap", "data": {"a": 1}, "x": 1});
    assert_eq!(messages(&apps_v1(), &object), vec![]);
}

fn custom(spec: Value) -> ObjectSchemas {
    ObjectSchemas::new(json!({"components": {"schemas": {
        "dev.example.v1.Widget": {
            "type": "object",
            "x-kubernetes-group-version-kind": [{"group": "example.dev", "version": "v1", "kind": "Widget"}],
            "properties": {
                "apiVersion": {"type": "string"},
                "kind": {"type": "string"},
                "metadata": {"type": "object"},
                "spec": spec,
            },
        },
    }}}))
}

#[test]
fn preserved_unknown_fields_are_accepted() {
    let schemas = custom(json!({
        "type": "object",
        "x-kubernetes-preserve-unknown-fields": true,
        "properties": {"size": {"type": "integer"}},
    }));
    let object = json!({"apiVersion": "example.dev/v1", "kind": "Widget",
                        "spec": {"size": 1, "anything": {"goes": true}}});
    assert_eq!(messages(&schemas, &object), vec![]);
    let wrong = json!({"apiVersion": "example.dev/v1", "kind": "Widget", "spec": {"size": "big"}});
    assert_eq!(messages(&schemas, &wrong).len(), 1);
}

#[test]
fn an_object_without_listed_fields_takes_any() {
    let schemas = custom(json!({"type": "object"}));
    let object = json!({"apiVersion": "example.dev/v1", "kind": "Widget", "spec": {"a": 1}});
    assert_eq!(messages(&schemas, &object), vec![]);
}

#[test]
fn null_is_a_field_left_out() {
    let mut object = deployment();
    object["spec"]["replicas"] = Value::Null;
    assert_eq!(messages(&apps_v1(), &object), vec![]);
}

#[test]
fn documents_are_found_by_api_version() {
    assert_eq!(
        ObjectSchemas::document_path("v1").as_deref(),
        Some("api/v1")
    );
    assert_eq!(
        ObjectSchemas::document_path("apps/v1").as_deref(),
        Some("apis/apps/v1")
    );
    for bad in ["", "apps/", "/v1", "a/b/c", "../v1", "apps/v1?x"] {
        assert_eq!(ObjectSchemas::document_path(bad), None, "{bad}");
    }
}

#[test]
fn the_index_url_is_kept_only_below_the_document() {
    let index = json!({"paths": {
        "apis/apps/v1": {"serverRelativeURL": "/openapi/v3/apis/apps/v1?hash=ABC"},
        "api/v1": {"serverRelativeURL": "/api/v1/namespaces"},
    }});
    assert_eq!(
        document_url(&index, "apis/apps/v1"),
        "/openapi/v3/apis/apps/v1?hash=ABC"
    );
    assert_eq!(document_url(&index, "api/v1"), "/openapi/v3/api/v1");
    assert_eq!(
        document_url(&json!({}), "apis/x/v1"),
        "/openapi/v3/apis/x/v1"
    );
}

// A schema answer over the cap is refused after reading one byte past it, so the editor falls
// back to the syntax alone instead of holding an unbounded document.
#[tokio::test]
async fn a_schema_over_the_cap_is_refused() {
    let body = vec![b' '; 2048];
    let read = read_capped(futures::io::Cursor::new(body.clone()), 2048)
        .await
        .expect("at the cap");
    assert_eq!(read.len(), 2048);
    let refused = read_capped(futures::io::Cursor::new(body), 2047)
        .await
        .expect_err("over the cap");
    assert!(refused.to_string().contains("larger than"), "{refused}");
}
