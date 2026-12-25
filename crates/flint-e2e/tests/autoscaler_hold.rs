//! Pause, hold and resume a KEDA ScaledObject (UP-134) through `review_write` and `run_write`,
//! against the fake API server serving `keda.sh` from a copy of the fixtures. No cluster needed.

use std::path::Path;

use flint_core::autoscaler_hold::{
    HoldChange, HoldState, KEDA_PAUSED, KEDA_PAUSED_REPLICAS, ScaleTarget, ScaledWorkload,
};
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
    server_with_options(annotations, Options::default()).await
}

/// As [`server_with`], with `options` but for its fixtures.
async fn server_with_options(
    annotations: Value,
    options: Options,
) -> (FakeApiServer, tempfile::TempDir) {
    let fixtures = tempfile::tempdir().unwrap();
    keda_fixtures(fixtures.path());
    let server = FakeApiServer::start_with(Options {
        fixtures: fixtures.path().to_owned(),
        ..options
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

/// What [`NAME`] scales: a Deployment of another name, and a status with no count of it.
fn web() -> ScaledWorkload {
    ScaledWorkload {
        target: Some(ScaleTarget {
            kind: "Deployment".to_owned(),
            name: "web".to_owned(),
        }),
        ..ScaledWorkload::default()
    }
}

fn pause(change: HoldChange) -> WriteProposal {
    WriteProposal::Autoscaler(change)
}

const MERGE: &str = "application/merge-patch+json";

fn version(server: &FakeApiServer) -> Value {
    live(server)["metadata"]["resourceVersion"].clone()
}

// covers UP-134: each change is a server dry run at review, then one write at run: a JSON Merge
// Patch of KEDA's two annotations as KEDA reads them, bound to the object's uid and to the
// `resourceVersion` its recheck read. Nothing else of the object is sent.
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
        let read = version(&server);
        let review = core
            .handle
            .review_write(target(&server), pause(change))
            .await
            .unwrap();
        assert_eq!(
            change_of(&review),
            ResourceChange::Autoscaler {
                change,
                from,
                workload: web(),
            }
        );
        let body = json!({"metadata": {
            "uid": "uid-scaler", "resourceVersion": read, "annotations": sent,
        }});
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

// covers UP-134: Resume removes the pause and nothing else: a change made during the hold, to
// another annotation or the spec, is kept.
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
    changed["metadata"]["annotations"] = json!({KEDA_PAUSED_REPLICAS: "3", "owner": "ops"});
    changed["spec"]["maxReplicaCount"] = json!(20);
    server.set_object(&scaled_objects(), changed);
    core.handle.run_write(review.into_intent()).await.unwrap();
    assert_eq!(annotations(&server), json!({"owner": "ops"}));
    assert_eq!(live(&server)["spec"]["maxReplicaCount"], 20);
}

// covers UP-134: a resume is bound to the pause its review read: a pause or hold set since, or a
// held count changed since, is a conflict. Nothing is written, and the newer one stays.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resume_never_removes_a_pause_set_since_its_review() {
    for (from, since) in [
        (
            json!({KEDA_PAUSED: "true"}),
            json!({KEDA_PAUSED_REPLICAS: "0"}),
        ),
        (
            json!({KEDA_PAUSED_REPLICAS: "3"}),
            json!({KEDA_PAUSED_REPLICAS: "5"}),
        ),
        (
            json!({KEDA_PAUSED_REPLICAS: "3"}),
            json!({KEDA_PAUSED: "true"}),
        ),
        (json!({KEDA_PAUSED: "false"}), json!({KEDA_PAUSED: "true"})),
    ] {
        let (server, _fixtures) = server_with(from.clone()).await;
        let core = Core::start_with(&server, Some("demo"), Settings::default()).await;
        let review = core
            .handle
            .review_write(target(&server), pause(HoldChange::Resume))
            .await
            .unwrap();
        changed_to(&server, since.clone());
        let before = server.writes().len();
        let result = core.handle.run_write(review.into_intent()).await;
        assert_eq!(
            result.unwrap_err(),
            WriteError::Conflict,
            "{from} then {since}"
        );
        assert!(patches(&server, before).is_empty(), "{from} then {since}");
        assert_eq!(annotations(&server), since, "{from} then {since}");
    }
}

// covers UP-134: a pause or a hold is bound to the state it was reviewed from: another pause by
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

// covers UP-134: a review is bound to the object it read: run for another target, or once the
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

// covers UP-134, UP-54: a protected cluster refuses each change at review, and RBAC refusing the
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

// covers UP-134, UP-06: a kubeconfig that can't be read by the time the change runs refuses it,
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

/// The same scaler with `annotations`, and a version other than the one read.
fn changed_to(server: &FakeApiServer, annotations: Value) {
    let mut changed = live(server);
    changed["metadata"]["resourceVersion"] = json!("999");
    changed["metadata"]["annotations"] = annotations;
    server.set_object(&scaled_objects(), changed);
}

// covers UP-134: each change is bound to the version its recheck read. A pause set elsewhere
// between that read and the PATCH is a conflict, the one PATCH sent is refused, and the other
// pause stays as set.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_after_the_recheck_is_a_conflict_not_overwritten() {
    for (from, change) in [
        (json!({}), HoldChange::Pause),
        (json!({}), HoldChange::Hold { replicas: 4 }),
        (json!({KEDA_PAUSED: "true"}), HoldChange::Resume),
    ] {
        let (server, _fixtures) = server_with(from).await;
        let core = Core::start_with(&server, Some("demo"), Settings::default()).await;
        let review = core
            .handle
            .review_write(target(&server), pause(change))
            .await
            .unwrap();
        let before = server.writes().len();
        let (fault, hold) = Fault::hold();
        server.inject(fault.on(&scaled_objects()).verb(Verb::Other).times(1));
        let handle = core.handle.clone();
        let run = tokio::spawn(async move { handle.run_write(review.into_intent()).await });
        hold.reached().await;
        changed_to(&server, json!({KEDA_PAUSED_REPLICAS: "0"}));
        hold.release();
        let result = run.await.unwrap();
        assert_eq!(result.unwrap_err(), WriteError::Conflict, "{change:?}");
        let sent = server.writes()[before..].to_vec();
        assert_eq!(sent.len(), 1, "{change:?}: one PATCH, never retried");
        assert!(!sent[0].is_dry_run());
        assert_eq!(sent[0].status, Some(409), "{change:?}");
        assert_eq!(
            annotations(&server),
            json!({KEDA_PAUSED_REPLICAS: "0"}),
            "{change:?}"
        );
    }
}

// covers UP-134: a cluster that does not keep the annotation sent (a mutating webhook dropping
// it) is told as altered, not as done.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dropped_annotation_is_an_altered_outcome() {
    let options = Options {
        dropped_annotation: Some(KEDA_PAUSED),
        ..Options::default()
    };
    let (server, _fixtures) = server_with_options(json!({}), options).await;
    let core = Core::start_with(&server, Some("demo"), Settings::default()).await;
    let review = core
        .handle
        .review_write(target(&server), pause(HoldChange::Pause))
        .await
        .unwrap();
    let outcome = core.handle.run_write(review.into_intent()).await.unwrap();
    assert!(
        matches!(&outcome.stored, Stored::Altered(why) if why.contains("did not keep")),
        "{:?}",
        outcome.stored
    );
    assert_eq!(annotations(&server), json!({}));
}

// covers UP-134: a PATCH that fails is sent once: nothing retries it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_patch_is_sent_once() {
    let (server, _fixtures) = server_with(json!({})).await;
    let core = Core::start_with(&server, Some("demo"), Settings::default()).await;
    let review = core
        .handle
        .review_write(target(&server), pause(HoldChange::Hold { replicas: 2 }))
        .await
        .unwrap();
    let before = server.writes().len();
    server.inject(Fault::status(500).on(&scaled_objects()).verb(Verb::Other));
    let result = core.handle.run_write(review.into_intent()).await;
    assert!(result.is_err(), "{result:?}");
    let sent = patches(&server, before);
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(!sent[0].0, "the one PATCH is the write");
    assert_eq!(annotations(&server), json!({}));
}

// covers UP-134: an admission webhook refusing the dry run stops the review: no confirmation,
// and nothing but the dry run reaches the server.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_webhook_refusing_the_dry_run_stops_the_review() {
    let (server, _fixtures) = server_with(json!({})).await;
    server
        .inject(Fault::admission_denied("scaler-guard", "pauses are frozen").on(&scaled_objects()));
    let core = Core::start_with(&server, Some("demo"), Settings::default()).await;
    let result = core
        .handle
        .review_write(target(&server), pause(HoldChange::Pause))
        .await;
    assert!(
        matches!(&result, Err(WriteError::Failed(why)) if why.contains("pauses are frozen")),
        "{result:?}"
    );
    let sent = patches(&server, 0);
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(sent[0].0, "only the dry run was sent");
    assert_eq!(annotations(&server), json!({}));
}

// covers UP-134, UP-51: a scaler that a GitOps tool took over since its review is a conflict,
// and nothing is written.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_gitops_manager_since_the_review_is_a_conflict() {
    let (server, _fixtures) = server_with(json!({})).await;
    let core = Core::start_with(&server, Some("demo"), Settings::default()).await;
    let review = core
        .handle
        .review_write(target(&server), pause(HoldChange::Pause))
        .await
        .unwrap();
    let mut managed = live(&server);
    managed["metadata"]["labels"] = json!({
        "kustomize.toolkit.fluxcd.io/name": "apps",
        "kustomize.toolkit.fluxcd.io/namespace": "flux-system",
    });
    server.set_object(&scaled_objects(), managed);
    let before = server.writes().len();
    let result = core.handle.run_write(review.into_intent()).await;
    assert_eq!(result.unwrap_err(), WriteError::Conflict);
    assert!(patches(&server, before).is_empty());
    assert_eq!(annotations(&server), json!({}));
}

// covers UP-134: a resume whose scaler was resumed another way since its review says so, and
// writes nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resume_after_a_resume_elsewhere_says_so() {
    let (server, _fixtures) = server_with(json!({KEDA_PAUSED: "true"})).await;
    let core = Core::start_with(&server, Some("demo"), Settings::default()).await;
    let review = core
        .handle
        .review_write(target(&server), pause(HoldChange::Resume))
        .await
        .unwrap();
    changed_to(&server, json!({}));
    let before = server.writes().len();
    let result = core.handle.run_write(review.into_intent()).await;
    assert!(
        matches!(&result, Err(WriteError::Rejected(why)) if why.contains("resumed since")),
        "{result:?}"
    );
    assert!(patches(&server, before).is_empty());
}

// covers UP-134: a `paused: "false"` pauses on some KEDA versions only: Pause is refused over
// it, and Resume removes it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_false_pause_is_refused_a_pause_and_resumed() {
    let (server, _fixtures) = server_with(json!({KEDA_PAUSED: "false"})).await;
    let core = Core::start_with(&server, Some("demo"), Settings::default()).await;
    let result = core
        .handle
        .review_write(target(&server), pause(HoldChange::Pause))
        .await;
    assert!(
        matches!(&result, Err(WriteError::Rejected(why)) if why.starts_with("Can't pause it")),
        "{result:?}"
    );
    assert!(server.writes().is_empty());
    let review = core
        .handle
        .review_write(target(&server), pause(HoldChange::Resume))
        .await
        .unwrap();
    assert_eq!(
        change_of(&review),
        ResourceChange::Autoscaler {
            change: HoldChange::Resume,
            from: HoldState::Unreadable,
            workload: web(),
        }
    );
    core.handle.run_write(review.into_intent()).await.unwrap();
    assert_eq!(annotations(&server), json!({}));
}

// covers UP-134: every change is bound to the scale target its review read: a scaler pointed at
// another workload since is a conflict, and nothing is written, so a hold at 0 never stops a
// workload it was not reviewed for.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_retargeted_scaler_is_a_conflict() {
    for (from, change) in [
        (json!({}), HoldChange::Hold { replicas: 0 }),
        (json!({}), HoldChange::Pause),
        (json!({KEDA_PAUSED: "true"}), HoldChange::Resume),
    ] {
        let (server, _fixtures) = server_with(from.clone()).await;
        let core = Core::start_with(&server, Some("demo"), Settings::default()).await;
        let review = core
            .handle
            .review_write(target(&server), pause(change))
            .await
            .unwrap();
        // The confirmation names the target the change is bound to.
        let ResourceChange::Autoscaler { workload, .. } = change_of(&review) else {
            panic!("an autoscaler's change");
        };
        assert_eq!(workload, web(), "{change:?}");
        let mut moved = live(&server);
        moved["spec"]["scaleTargetRef"] = json!({"name": "payments"});
        server.set_object(&scaled_objects(), moved);
        let before = server.writes().len();
        let result = core.handle.run_write(review.into_intent()).await;
        assert_eq!(result.unwrap_err(), WriteError::Conflict, "{change:?}");
        assert!(patches(&server, before).is_empty(), "{change:?}");
        assert_eq!(annotations(&server), from, "{change:?}");
    }

    // Retargeted and resumed elsewhere: the retarget still asks for a new review.
    let (server, _fixtures) = server_with(json!({KEDA_PAUSED: "true"})).await;
    let core = Core::start_with(&server, Some("demo"), Settings::default()).await;
    let review = core
        .handle
        .review_write(target(&server), pause(HoldChange::Resume))
        .await
        .unwrap();
    let mut moved = live(&server);
    moved["spec"]["scaleTargetRef"] = json!({"name": "payments"});
    moved["metadata"]["annotations"] = json!({});
    server.set_object(&scaled_objects(), moved);
    let before = server.writes().len();
    let result = core.handle.run_write(review.into_intent()).await;
    assert_eq!(result.unwrap_err(), WriteError::Conflict);
    assert!(patches(&server, before).is_empty());
}

// covers UP-134: a hold is bound to the exact pause annotations reviewed, not only to what they
// read as: a `paused: "false"` changed to `"0"` reads alike, and is still a conflict.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_raw_pause_since_the_review_is_a_conflict() {
    let (server, _fixtures) = server_with(json!({KEDA_PAUSED: "false"})).await;
    let core = Core::start_with(&server, Some("demo"), Settings::default()).await;
    let review = core
        .handle
        .review_write(target(&server), pause(HoldChange::Hold { replicas: 2 }))
        .await
        .unwrap();
    let mut changed = live(&server);
    changed["metadata"]["annotations"] = json!({KEDA_PAUSED: "0"});
    server.set_object(&scaled_objects(), changed);
    let before = server.writes().len();
    let result = core.handle.run_write(review.into_intent()).await;
    assert_eq!(result.unwrap_err(), WriteError::Conflict);
    assert!(patches(&server, before).is_empty());
    assert_eq!(annotations(&server), json!({KEDA_PAUSED: "0"}));
}
