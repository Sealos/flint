use std::sync::{Arc, Mutex};
use std::time::Duration;

use http::{Request, Response};
use kube::client::Body;
use serde_json::{Value, json};

use super::{
    Anchor, MAX_CACHED_BYTES, MAX_CACHED_DOCUMENTS, ObjectSchemas, SchemaCache, SchemaScope, Seg,
    document_url, path_text, read_capped,
};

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

/// An API server whose index names one document under `hash`, and the requests it was sent.
struct Server {
    client: kube::Client,
    hash: Arc<Mutex<Option<&'static str>>>,
    sent: Arc<Mutex<Vec<String>>>,
}

impl Server {
    fn new() -> Self {
        let hash = Arc::new(Mutex::new(Some("A")));
        let sent: Arc<Mutex<Vec<String>>> = Arc::default();
        let (named, seen) = (hash.clone(), sent.clone());
        let service = tower::service_fn(move |request: Request<Body>| {
            let path = request.uri().path().to_owned();
            seen.lock().unwrap().push(path.clone());
            let body = if path == "/openapi/v3" {
                let url = named
                    .lock()
                    .unwrap()
                    .map(|hash| format!("/openapi/v3/apis/apps/v1?hash={hash}"));
                json!({"paths": {"apis/apps/v1": {"serverRelativeURL": url}}})
            } else {
                json!({"components": {"schemas": {}}})
            };
            let body = Body::from(serde_json::to_vec(&body).unwrap());
            std::future::ready(Ok::<_, std::convert::Infallible>(Response::new(body)))
        });
        // A stand-in server, with no kubeconfig behind it.
        #[allow(clippy::disallowed_methods)]
        let client = kube::Client::new(service, "default");
        Server { client, hash, sent }
    }

    /// Reads apps/v1 on `connection`, and says whether the document itself was asked for.
    async fn read(&self, cache: &SchemaCache, connection: &SchemaScope) -> bool {
        let token = connection.connection();
        let deadline = Duration::from_secs(5);
        cache
            .fetch(token, &self.client, "apps/v1", deadline)
            .await
            .expect("the schema is read");
        let sent: Vec<String> = self.sent.lock().unwrap().drain(..).collect();
        assert_eq!(sent[0], "/openapi/v3", "the index is read every time");
        sent.len() == 2
    }
}

#[tokio::test]
async fn a_document_is_read_once_per_connection_while_its_hash_holds() {
    let (server, cache) = (Server::new(), Arc::new(SchemaCache::default()));
    let connection = cache.scope();
    assert!(server.read(&cache, &connection).await);
    assert!(!server.read(&cache, &connection).await, "kept");

    // Another connection, of this or of another cluster, reads its own.
    let other = cache.scope();
    assert!(server.read(&cache, &other).await);
    assert!(!server.read(&cache, &connection).await);

    // An upgraded server or a changed CRD names another hash.
    *server.hash.lock().unwrap() = Some("B");
    assert!(server.read(&cache, &connection).await);
    assert_eq!(cache.kept().len(), 2, "in place of the one it had");

    // A connection that ended leaves nothing behind, at once: looked at without the pruning
    // an access does.
    drop(connection);
    assert_eq!(cache.kept.lock().unwrap().len(), 1);
    drop(other);
    assert!(cache.kept.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_document_without_a_hash_is_read_every_time() {
    let (server, cache) = (Server::new(), Arc::new(SchemaCache::default()));
    *server.hash.lock().unwrap() = None;
    let connection = cache.scope();
    assert!(server.read(&cache, &connection).await);
    assert!(server.read(&cache, &connection).await);
    assert!(cache.kept().is_empty());
}

#[test]
fn the_cache_is_bounded_in_documents_and_bytes() {
    let cache = Arc::new(SchemaCache::default());
    let connection = cache.scope();
    let token = connection.connection();
    let schemas = Arc::new(ObjectSchemas::new(json!({})));
    let url = |at: usize| format!("/openapi/v3/apis/g{at}/v1?hash=A");
    for at in 0..=MAX_CACHED_DOCUMENTS {
        cache.keep(token.clone(), url(at), 1, schemas.clone());
    }
    assert_eq!(cache.kept().len(), MAX_CACHED_DOCUMENTS);
    assert!(cache.get(&token, &url(0)).is_none(), "the oldest went");

    // Over the bytes: the ones unused the longest go, not the one just asked for.
    assert!(cache.get(&token, &url(1)).is_some());
    cache.keep(token.clone(), url(99), MAX_CACHED_BYTES - 1, schemas);
    assert_eq!(cache.kept().len(), 2);
    assert!(cache.get(&token, &url(1)).is_some());
    assert!(cache.get(&token, &url(99)).is_some());
}

#[test]
fn a_kind_is_covered_only_if_the_document_has_it() {
    assert!(apps_v1().covers("apps/v1", "Deployment"));
    assert!(!apps_v1().covers("v1", "ConfigMap"));
    assert!(!apps_v1().covers("apps/v2", "Deployment"));
}

#[test]
fn an_entry_that_names_no_fields_types_none() {
    assert!(apps_v1().types_fields("apps/v1", "Deployment"));
    let widget = |spec: Value| custom(spec).types_fields("example.dev/v1", "Widget");
    assert!(widget(
        json!({"type": "object", "properties": {"size": {"type": "integer"}}})
    ));
    assert!(widget(json!({"type": "string"})));
    assert!(!widget(
        json!({"type": "object", "x-kubernetes-preserve-unknown-fields": true})
    ));
    assert!(!widget(json!({})));
    let bare = ObjectSchemas::new(json!({"components": {"schemas": {"w": {
        "type": "object",
        "x-kubernetes-preserve-unknown-fields": true,
        "x-kubernetes-group-version-kind": [{"group": "example.dev", "version": "v1", "kind": "Widget"}],
    }}}}));
    assert!(bare.covers("example.dev/v1", "Widget"));
    assert!(!bare.types_fields("example.dev/v1", "Widget"));
}

// What stands beside a `oneOf` holds whichever branch does: it is checked, at the root and
// nested.
#[test]
fn properties_beside_a_one_of_are_checked() {
    let schemas = custom(json!({
        "type": "object",
        "properties": {
            "a": {"type": "string"},
            "b": {"type": "string"},
            "port": {"x-kubernetes-int-or-string": true},
            "cpu": {"oneOf": [{"type": "string"}, {"type": "number"}]},
        },
        "oneOf": [{"required": ["a"]}, {"required": ["b"]}],
    }));
    let widget = |spec: Value| {
        messages(
            &schemas,
            &json!({"apiVersion": "example.dev/v1", "kind": "Widget", "spec": spec}),
        )
    };
    for port in [json!(80), json!("http")] {
        for cpu in [json!(1), json!("100m")] {
            let spec = json!({"a": "x", "port": port, "cpu": cpu});
            assert_eq!(widget(spec), vec![]);
        }
    }
    let wrong = widget(json!({"a": 1, "bogus": true}));
    assert_eq!(wrong.len(), 2, "{wrong:?}");
}

// A field only a branch of a `oneOf` or `anyOf` names is no problem, and is said to be
// unchecked.
#[test]
fn a_field_only_a_branch_names_is_left_unchecked() {
    let branch = |name: &str| json!({"properties": {name: {"type": "string"}}});
    for spec in [
        json!({"type": "object", "properties": {"x": {}}, "oneOf": [branch("a"), branch("b")]}),
        json!({"type": "object", "properties": {"x": {}}, "anyOf": [branch("a")]}),
        json!({"type": "object", "oneOf": [branch("a")]}),
        json!({"oneOf": [branch("a")]}),
    ] {
        let object = json!({"apiVersion": "example.dev/v1", "kind": "Widget", "spec": {"a": 1}});
        let (issues, skipped) = custom(spec.clone()).check_fields(&object);
        assert_eq!(issues, vec![], "{spec}");
        assert!(skipped, "{spec}");
    }
    assert!(!apps_v1().check_fields(&deployment()).1);
}
