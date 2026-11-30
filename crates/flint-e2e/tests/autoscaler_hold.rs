//! Pause, hold and resume a KEDA ScaledObject (UP-133) through `review_write` and `run_write`,
//! against the fake API server serving `keda.sh` from a copy of the fixtures. No cluster needed.

use std::path::Path;

use flint_core::autoscaler_hold::{HoldChange, HoldState, KEDA_PAUSED, KEDA_PAUSED_REPLICAS};
use flint_core::write::{
    ResourceChange, Stored, WriteAction, WriteError, WriteProposal, WriteReview, WriteTarget,
};
use flint_core::{KindId, Settings, WriteRefusal};
use flint_e2e::fake_api::{CONTEXT, FakeApiServer, Fault, Gvr, Options, Verb};
use serde_json::{Value, json};

#[allow(dead_code, reason = "this binary uses only the started core")]
mod core_support;

use core_support::Core;

const NAME: &str = "web-scaler";
const PATH: &str = "/apis/keda.sh/v1alpha1/namespaces/demo/scaledobjects/web-scaler";

fn scaled_objects() -> Gvr {
    Gvr::new("keda.sh", "v1alpha1", "scaledobjects")
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

fn write_json(path: &Path, value: &Value) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, serde_json::to_vec_pretty(value).unwrap()).unwrap();
}

/// The fixtures with KEDA's `scaledobjects` served, and none of them yet.
fn keda_fixtures(root: &Path) {
    copy_tree(&Options::default().fixtures, root);
    let discovery = root.join("discovery/apis.json");
    let mut groups: Value = serde_json::from_slice(&std::fs::read(&discovery).unwrap()).unwrap();
    groups["items"].as_array_mut().unwrap().push(json!({
        "metadata": {"name": "keda.sh"},
        "versions": [{
            "freshness": "Current",
            "version": "v1alpha1",
            "resources": [{
                "resource": "scaledobjects",
                "responseKind": {"group": "keda.sh", "kind": "ScaledObject", "version": "v1alpha1"},
                "scope": "Namespaced",
                "shortNames": ["so"],
                "singularResource": "scaledobject",
                "verbs": ["delete", "deletecollection", "get", "list", "patch", "create", "update",
                          "watch"],
            }],
        }],
    }));
    write_json(&discovery, &groups);
    write_json(
        &root.join("tables/keda.sh/v1alpha1/scaledobjects.json"),
        &json!({
            "apiVersion": "meta.k8s.io/v1",
            "kind": "Table",
            "metadata": {"resourceVersion": "1"},
            "columnDefinitions": [
                {"name": "Name", "type": "string", "format": "name", "priority": 0},
                {"name": "Age", "type": "date", "format": "", "priority": 0},
            ],
            "rows": [],
        }),
    );
    write_json(
        &root.join("objects/keda.sh/v1alpha1/scaledobjects.json"),
        &json!({
            "apiVersion": "keda.sh/v1alpha1",
            "kind": "ScaledObjectList",
            "metadata": {"resourceVersion": "1"},
            "items": [],
        }),
    );
}

/// A server with one ScaledObject whose annotations are `annotations`, and the fixtures it
/// serves, which must outlive it.
async fn server_with(annotations: Value) -> (FakeApiServer, tempfile::TempDir) {
    let fixtures = tempfile::tempdir().unwrap();
    keda_fixtures(fixtures.path());
    let server = FakeApiServer::start_with(Options {
        fixtures: fixtures.path().to_owned(),
        ..Options::default()
    })
    .await
    .unwrap();
    server.set_object(
        &scaled_objects(),
        json!({
            "apiVersion": "keda.sh/v1alpha1",
            "kind": "ScaledObject",
            "metadata": {
                "name": NAME,
                "namespace": "demo",
                "uid": "uid-scaler",
                "resourceVersion": "100",
                "generation": 1,
                "annotations": annotations,
            },
            "spec": {"scaleTargetRef": {"name": "web"}, "maxReplicaCount": 10},
        }),
    );
    (server, fixtures)
}

fn target(server: &FakeApiServer) -> WriteTarget {
    WriteTarget {
        cluster: CONTEXT.into(),
        server: Some(server.url()),
        kind: KindId::new("keda.sh", "scaledobjects"),
        namespace: Some("demo".to_owned()),
        name: NAME.to_owned(),
        uid: None,
        resource_version: None,
    }
}

fn live(server: &FakeApiServer) -> Value {
    server
        .object(&scaled_objects(), Some("demo"), NAME)
        .expect("the ScaledObject")
}

fn annotations(server: &FakeApiServer) -> Value {
    live(server)["metadata"]["annotations"].clone()
}

/// Every PATCH sent since `from`, as (dry run, content type, body).
fn patches(server: &FakeApiServer, from: usize) -> Vec<(bool, String, Value)> {
    server.writes()[from..]
        .iter()
        .map(|w| {
            assert_eq!((w.method.as_str(), w.path.as_str()), ("PATCH", PATH));
            (w.is_dry_run(), w.content_type.clone(), w.json().unwrap())
        })
        .collect()
}

fn change_of(review: &WriteReview) -> ResourceChange {
    let WriteAction::Resource(action) = review.action() else {
        panic!("a resource action");
    };
    action.change().clone()
}

fn pause(change: HoldChange) -> WriteProposal {
    WriteProposal::Autoscaler(change)
}

const MERGE: &str = "application/merge-patch+json";

// covers UP-133: each change is a server dry run at review, then one write at run: a JSON Merge
// Patch of KEDA's two annotations as KEDA reads them, bound to the object's uid. Nothing else of
// the object is sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_change_is_dry_run_then_written_with_kedas_annotations() {
    let (server, _fixtures) = server_with(json!({"team": "web"})).await;
    let core = Core::start_with(&server, Some("demo"), Settings::default()).await;
    let steps = [
        (
            HoldChange::Hold { replicas: 3 },
            HoldState::Scaling,
            json!({KEDA_PAUSED: null, KEDA_PAUSED_REPLICAS: "3"}),
            json!({"team": "web", KEDA_PAUSED_REPLICAS: "3"}),
        ),
        (
            HoldChange::Pause,
            HoldState::Held(3),
            json!({KEDA_PAUSED: "true", KEDA_PAUSED_REPLICAS: null}),
            json!({"team": "web", KEDA_PAUSED: "true"}),
        ),
        (
            HoldChange::Resume,
            HoldState::Paused,
            json!({KEDA_PAUSED: null, KEDA_PAUSED_REPLICAS: null}),
            json!({"team": "web"}),
        ),
    ];
    for (change, from, sent, stored) in steps {
        let before = server.writes().len();
        let review = core
            .handle
            .review_write(target(&server), pause(change))
            .await
            .unwrap();
        assert_eq!(
            change_of(&review),
            ResourceChange::Autoscaler { change, from }
        );
        let body = json!({"metadata": {"uid": "uid-scaler", "annotations": sent}});
        assert_eq!(
            patches(&server, before),
            [(true, MERGE.to_owned(), body.clone())],
            "{change:?}: the review sends only its dry run"
        );
        let outcome = core.handle.run_write(review.into_intent()).await.unwrap();
        assert_eq!(outcome.stored, Stored::Generation(1), "{change:?}");
        assert_eq!(
            patches(&server, before),
            [
                (true, MERGE.to_owned(), body.clone()),
                (false, MERGE.to_owned(), body)
            ],
            "{change:?}"
        );
        assert_eq!(annotations(&server), stored, "{change:?}");
        assert_eq!(live(&server)["spec"]["maxReplicaCount"], 10);
    }
}

// covers UP-133: Resume removes the pause and nothing else: a change made during the hold, to the
// held count, another annotation or the spec, is kept.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resume_keeps_a_change_made_during_the_hold() {
    let (server, _fixtures) = server_with(json!({KEDA_PAUSED_REPLICAS: "3"})).await;
    let core = Core::start_with(&server, Some("demo"), Settings::default()).await;
    let review = core
        .handle
        .review_write(target(&server), pause(HoldChange::Resume))
        .await
        .unwrap();
    let mut changed = live(&server);
    changed["metadata"]["annotations"] = json!({KEDA_PAUSED_REPLICAS: "5", "owner": "ops"});
    changed["spec"]["maxReplicaCount"] = json!(20);
    server.set_object(&scaled_objects(), changed);
    core.handle.run_write(review.into_intent()).await.unwrap();
    assert_eq!(annotations(&server), json!({"owner": "ops"}));
    assert_eq!(live(&server)["spec"]["maxReplicaCount"], 20);
}

// covers UP-133: a pause or a hold is bound to the state it was reviewed from: another pause by
// then is a conflict, and nothing is written.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pause_changed_since_the_review_is_a_conflict() {
    for change in [HoldChange::Pause, HoldChange::Hold { replicas: 4 }] {
        let (server, _fixtures) = server_with(json!({})).await;
        let core = Core::start_with(&server, Some("demo"), Settings::default()).await;
        let review = core
            .handle
            .review_write(target(&server), pause(change))
            .await
            .unwrap();
        let mut changed = live(&server);
        changed["metadata"]["annotations"] = json!({KEDA_PAUSED_REPLICAS: "0"});
        server.set_object(&scaled_objects(), changed);
        let before = server.writes().len();
        let result = core.handle.run_write(review.into_intent()).await;
        assert_eq!(result.unwrap_err(), WriteError::Conflict, "{change:?}");
        assert!(patches(&server, before).is_empty(), "{change:?}");
        assert_eq!(annotations(&server), json!({KEDA_PAUSED_REPLICAS: "0"}));
    }
}

// covers UP-133: a review is bound to the object it read: run for another target, or once the
// object was deleted and created again under its name, nothing is written.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_review_is_bound_to_its_target() {
    let (server, _fixtures) = server_with(json!({})).await;
    let core = Core::start_with(&server, Some("demo"), Settings::default()).await;
    let review = core
        .handle
        .review_write(target(&server), pause(HoldChange::Pause))
        .await
        .unwrap();
    assert_eq!(review.target().uid.as_deref(), Some("uid-scaler"));
    let before = server.writes().len();

    let mut elsewhere = review.clone().into_intent();
    elsewhere.target.name = "other-scaler".to_owned();
    let result = core.handle.run_write(elsewhere).await;
    assert_eq!(result.unwrap_err(), WriteError::ReviewMismatch);

    let mut replaced = live(&server);
    replaced["metadata"]["uid"] = json!("uid-new");
    server.set_object(&scaled_objects(), replaced);
    let result = core.handle.run_write(review.into_intent()).await;
    assert_eq!(result.unwrap_err(), WriteError::Conflict);
    assert!(patches(&server, before).is_empty());
    assert_eq!(annotations(&server), json!({}));
}

// covers UP-133, UP-54: a protected cluster refuses each change at review, and RBAC refusing the
// patch refuses it at the dry run; nothing is stored either way.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_protected_cluster_or_a_forbidden_patch_refuses_the_change() {
    let (server, _fixtures) = server_with(json!({})).await;
    let settings = Settings {
        protect_local_clusters: true,
        ..Settings::default()
    };
    let core = Core::start_with(&server, Some("demo"), settings).await;
    let protected = WriteError::Refused(WriteRefusal::Protected {
        cluster: CONTEXT.to_owned(),
    });
    for change in [
        HoldChange::Pause,
        HoldChange::Hold { replicas: 2 },
        HoldChange::Resume,
    ] {
        let result = core
            .handle
            .review_write(target(&server), pause(change))
            .await;
        assert_eq!(result.unwrap_err(), protected, "{change:?}");
    }
    assert!(server.writes().is_empty(), "no write reached the server");

    let (server, _fixtures) = server_with(json!({})).await;
    server.inject(
        Fault::forbidden_as("patch")
            .on(&scaled_objects())
            .verb(Verb::Other),
    );
    let core = Core::start_with(&server, Some("demo"), Settings::default()).await;
    let result = core
        .handle
        .review_write(target(&server), pause(HoldChange::Pause))
        .await;
    assert!(
        matches!(&result, Err(WriteError::Failed(why)) if why.contains("cannot patch")),
        "{result:?}"
    );
    assert_eq!(annotations(&server), json!({}));
}

// covers UP-133, UP-06: a kubeconfig that can't be read by the time the change runs refuses it,
// and nothing is written.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unreadable_kubeconfig_refuses_the_change() {
    let (server, _fixtures) = server_with(json!({})).await;
    let core = Core::start_with(&server, Some("demo"), Settings::default()).await;
    let review = core
        .handle
        .review_write(target(&server), pause(HoldChange::Hold { replicas: 1 }))
        .await
        .unwrap();
    let before = server.writes().len();
    std::fs::write(core.dir.path().join("kubeconfig"), "").unwrap();
    let result = core.handle.run_write(review.into_intent()).await;
    assert_eq!(result.unwrap_err(), WriteError::KubeconfigUnreadable);
    assert!(patches(&server, before).is_empty());
    assert_eq!(annotations(&server), json!({}));
}
