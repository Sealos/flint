//! Undo a Deployment's rollout (#1073): put back its previous revision's pod template through
//! `review_write` and `run_write`, against the fake API server. No cluster needed.

use flint_core::rollout_follow::RolloutEnd;
use flint_core::rollout_undo::REVISION;
use flint_core::write::{
    ResourceChange, Stored, WriteAction, WriteError, WriteProposal, WriteReview, WriteTarget,
};
use flint_core::{KindId, Settings, WriteRefusal};
use flint_e2e::fake_api::{CONTEXT, FakeApiServer, Fault, Gvr, Options, Rollouts, Verb};
use serde_json::{Value, json};

#[allow(dead_code, reason = "this binary uses only the started core")]
mod core_support;

use core_support::{Core, WAIT, deployments};

const NAMESPACE: &str = "demo";
const NAME: &str = "shop";
const UID: &str = "uid-shop";
const PATH: &str = "/apis/apps/v1/namespaces/demo/deployments/shop";

fn replica_sets() -> Gvr {
    Gvr::new("apps", "v1", "replicasets")
}

/// A pod template running `image`, with the hash label a ReplicaSet's copy carries.
fn template(image: &str, hash: Option<&str>) -> Value {
    let mut labels = json!({"app": NAME});
    if let Some(hash) = hash {
        labels["pod-template-hash"] = json!(hash);
    }
    json!({"metadata": {"labels": labels},
           "spec": {"containers": [{"name": NAME, "image": image}]}})
}

/// The Deployment at `revision`, running `image`.
fn deployment(revision: u64, image: &str) -> Value {
    json!({
        "apiVersion": "apps/v1",
        "kind": "Deployment",
        "metadata": {
            "name": NAME, "namespace": NAMESPACE, "uid": UID, "resourceVersion": "300",
            "generation": 3, "annotations": {REVISION: revision.to_string()},
        },
        "spec": {"replicas": 2, "selector": {"matchLabels": {"app": NAME}},
                 "template": template(image, None)},
        "status": {"observedGeneration": 3, "replicas": 2, "updatedReplicas": 2,
                   "readyReplicas": 2, "availableReplicas": 2},
    })
}

/// A ReplicaSet of the Deployment, at `revision`, running `image`.
fn replica_set(revision: u64, image: &str) -> Value {
    let name = format!("{NAME}-{revision}");
    json!({
        "apiVersion": "apps/v1",
        "kind": "ReplicaSet",
        "metadata": {
            "name": name, "namespace": NAMESPACE, "uid": format!("uid-{name}"),
            "labels": {"app": NAME, "pod-template-hash": name},
            "annotations": {REVISION: revision.to_string()},
            "ownerReferences": [{"apiVersion": "apps/v1", "kind": "Deployment", "name": NAME,
                                 "uid": UID, "controller": true}],
        },
        "spec": {"replicas": 0, "template": template(image, Some(&name))},
    })
}

/// A server with the Deployment at revision 3 and the ReplicaSets of `kept` revisions.
async fn server_keeping(kept: &[u64]) -> FakeApiServer {
    seeded(FakeApiServer::start().await.unwrap(), kept)
}

fn seeded(server: FakeApiServer, kept: &[u64]) -> FakeApiServer {
    server.set_object(&deployments(), deployment(3, "shop:3"));
    for revision in kept {
        server.set_object(
            &replica_sets(),
            replica_set(*revision, &format!("shop:{revision}")),
        );
    }
    server
}

fn target(server: &FakeApiServer) -> WriteTarget {
    WriteTarget {
        cluster: CONTEXT.into(),
        server: Some(server.url()),
        kind: KindId::new("apps", "deployments"),
        namespace: Some(NAMESPACE.to_owned()),
        name: NAME.to_owned(),
        uid: None,
        resource_version: None,
    }
}

fn live(server: &FakeApiServer) -> Value {
    server
        .object(&deployments(), Some(NAMESPACE), NAME)
        .expect("the Deployment")
}

async fn review(core: &Core, server: &FakeApiServer) -> Result<WriteReview, WriteError> {
    core.handle
        .review_write(target(server), WriteProposal::UndoRollout)
        .await
}

/// Every write sent, as (dry run, content type, body).
fn writes(server: &FakeApiServer) -> Vec<(bool, String, Value)> {
    server
        .writes()
        .iter()
        .map(|w| {
            assert_eq!((w.method.as_str(), w.path.as_str()), ("PATCH", PATH));
            (w.is_dry_run(), w.content_type.clone(), w.json().unwrap())
        })
        .collect()
}

// covers UP-163: an undo goes back to the highest revision below the current one, shows the pod
// template, current against it, has the server check it in a dry run, and writes it once: a JSON
// Patch that tests the uid and version and replaces the template whole, without the
// ReplicaSet's hash label. The stored template is the one shown.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_undo_puts_back_the_previous_revisions_template() {
    let server = server_keeping(&[1, 2, 3]).await;
    let core = Core::start_with(&server, None, Settings::default()).await;
    let review = review(&core, &server).await.expect("the review");
    let WriteAction::Resource(action) = review.action() else {
        panic!("a resource action");
    };
    let ResourceChange::UndoRollout { plan } = action.change() else {
        panic!("an undo: {:?}", action.change());
    };
    assert_eq!((plan.from_revision(), plan.to_revision()), (3, 2));
    assert_eq!(plan.replica_set(), "shop-2");
    assert!(plan.before().contains("image: shop:3"), "{}", plan.before());
    assert!(plan.after().contains("image: shop:2"), "{}", plan.after());
    let reviewed = writes(&server);
    assert_eq!(reviewed.len(), 1, "one dry run at review");
    assert!(reviewed[0].0, "the review's write is a dry run");

    let version = live(&server)["metadata"]["resourceVersion"].clone();
    let outcome = core
        .handle
        .run_write(review.into_intent())
        .await
        .expect("the write");
    let sent = writes(&server);
    assert_eq!(sent.len(), 2, "one write, never retried");
    let (dry_run, content_type, body) = &sent[1];
    assert!(!dry_run);
    assert!(content_type.starts_with("application/json-patch+json"));
    assert_eq!(
        body[0],
        json!({"op": "test", "path": "/metadata/uid", "value": UID})
    );
    assert_eq!(
        body[1],
        json!({"op": "test", "path": "/metadata/resourceVersion", "value": version})
    );
    assert_eq!(
        body[2],
        json!({"op": "replace", "path": "/spec/template", "value": template("shop:2", None)})
    );
    assert_eq!(live(&server)["spec"]["template"], template("shop:2", None));
    assert!(
        matches!(outcome.stored, Stored::Generation(_)),
        "{:?}",
        outcome.stored
    );
}

// covers UP-163: with no earlier revision kept, or the earlier one the same template, the review
// refuses with a plain reason and nothing is written.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_undo_without_an_earlier_revision_is_refused() {
    let server = server_keeping(&[3]).await;
    let core = Core::start_with(&server, None, Settings::default()).await;
    let Err(WriteError::Rejected(why)) = review(&core, &server).await else {
        panic!("refused");
    };
    assert!(
        why.starts_with("Nothing to undo: no revision before 3 is kept."),
        "{why}"
    );
    assert!(server.writes().is_empty());

    let server = server_keeping(&[3]).await;
    server.set_object(&replica_sets(), replica_set(2, "shop:3"));
    let core = Core::start_with(&server, None, Settings::default()).await;
    let Err(WriteError::Rejected(why)) = review(&core, &server).await else {
        panic!("refused");
    };
    assert_eq!(
        why,
        "Nothing to undo: revision 2 has the same pod template as revision 3."
    );
    assert!(server.writes().is_empty());
}

// covers UP-163: a paused Deployment is refused, as kubectl does, and so is any kind other than
// Deployments.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_paused_deployment_or_another_kind_is_refused() {
    let server = server_keeping(&[2, 3]).await;
    let mut paused = deployment(3, "shop:3");
    paused["spec"]["paused"] = json!(true);
    server.set_object(&deployments(), paused);
    let core = Core::start_with(&server, None, Settings::default()).await;
    let Err(WriteError::Rejected(why)) = review(&core, &server).await else {
        panic!("refused");
    };
    assert!(why.contains("is paused"), "{why}");

    let stateful_sets = Gvr::new("apps", "v1", "statefulsets");
    server.set_object(
        &stateful_sets,
        json!({"apiVersion": "apps/v1", "kind": "StatefulSet",
               "metadata": {"name": "db", "namespace": NAMESPACE, "uid": "uid-db",
                            "resourceVersion": "1"},
               "spec": {"template": template("db", None)}}),
    );
    let other = WriteTarget {
        kind: KindId::new("apps", "statefulsets"),
        name: "db".to_owned(),
        ..target(&server)
    };
    let result = core
        .handle
        .review_write(other, WriteProposal::UndoRollout)
        .await;
    assert!(matches!(result, Err(WriteError::Rejected(_))), "{result:?}");
    assert!(server.writes().is_empty());
}

// covers UP-163: a Deployment whose template or revision changed after the review is a conflict
// before any write, and its new template is left as it is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_since_the_review_is_a_conflict() {
    let server = server_keeping(&[2, 3]).await;
    let core = Core::start_with(&server, None, Settings::default()).await;
    let review = review(&core, &server).await.expect("the review");
    let mut moved = deployment(4, "shop:4");
    moved["metadata"]["resourceVersion"] = json!("400");
    server.set_object(&deployments(), moved);
    let result = core.handle.run_write(review.into_intent()).await;
    assert_eq!(result.unwrap_err(), WriteError::Conflict);
    assert_eq!(writes(&server).len(), 1, "only the review's dry run");
    assert_eq!(live(&server)["spec"]["template"], template("shop:4", None));
}

// covers UP-163: a protected cluster refuses the undo at review, before its ReplicaSets are read,
// and RBAC refusing the patch refuses it at the dry run; nothing is stored either way.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_protected_cluster_or_a_forbidden_patch_refuses_the_undo() {
    let server = server_keeping(&[2, 3]).await;
    let settings = Settings {
        protect_local_clusters: true,
        ..Settings::default()
    };
    let core = Core::start_with(&server, None, settings).await;
    assert_eq!(
        review(&core, &server).await.unwrap_err(),
        WriteError::Refused(WriteRefusal::Protected {
            cluster: CONTEXT.to_owned(),
        })
    );
    assert!(server.writes().is_empty());

    let server = server_keeping(&[2, 3]).await;
    server.inject(
        Fault::forbidden_as("patch")
            .on(&deployments())
            .verb(Verb::Other),
    );
    let core = Core::start_with(&server, None, Settings::default()).await;
    let result = review(&core, &server).await;
    assert!(
        matches!(&result, Err(WriteError::Failed(why)) if why.contains("forbidden")),
        "{result:?}"
    );
    assert!(server.writes().iter().all(|w| w.is_dry_run()));
    assert_eq!(live(&server)["spec"]["template"], template("shop:3", None));
}

// covers UP-163: an undo is followed as its rollout runs, as a restart is, until the Deployment
// reports it done; following it writes nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_undo_is_followed_until_its_rollout_finishes() {
    let server = FakeApiServer::start_with(Options {
        rollouts: Rollouts::Started,
        ..Options::default()
    })
    .await
    .unwrap();
    let server = seeded(server, &[2, 3]);
    let core = Core::start_with(&server, None, Settings::default()).await;
    let intent = review(&core, &server)
        .await
        .expect("the review")
        .into_intent();
    let connection = core
        .handle
        .connection_identities()
        .await
        .get(CONTEXT)
        .cloned()
        .expect("the context is connected");
    let follow = core
        .handle
        .rollout_follow(&intent, Some(connection))
        .expect("an undo has a rollout to follow");
    let outcome = core.handle.run_write(intent).await.expect("the write");
    let following = tokio::spawn(follow.follow(&outcome, |_| {}));
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(!following.is_finished(), "the rollout is still running");
    server.finish_rollout(&deployments(), Some(NAMESPACE), NAME);
    let end = tokio::time::timeout(WAIT, following)
        .await
        .expect("the follow ends")
        .unwrap();
    assert_eq!(end, RolloutEnd::RolledOut);
    let real = server.writes().iter().filter(|w| !w.is_dry_run()).count();
    assert_eq!(real, 1, "following writes nothing");
}

// covers UP-163, UP-54: a cluster locked after the confirmation, while the run's recheck read is
// on its way, refuses the undo at its next request: no PATCH is sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lock_just_before_the_patch_sends_nothing() {
    let server = server_keeping(&[2, 3]).await;
    let settings = Settings {
        protect_local_clusters: true,
        ..Settings::default()
    };
    let core = Core::start_with(&server, None, settings).await;
    core.handle.unlock(CONTEXT, &server.url());
    let review = review(&core, &server).await.expect("the review");
    let (fault, hold) = Fault::hold();
    server.inject(
        fault
            .on(&deployments())
            .verb(Verb::Get)
            .named(NAME)
            .times(1),
    );
    let handle = core.handle.clone();
    let mut run = tokio::spawn(async move { handle.run_write(review.into_intent()).await });
    tokio::select! {
        () = hold.reached() => {}
        ended = &mut run => panic!("the run ended before its recheck: {ended:?}"),
    }
    assert!(core.handle.lock(CONTEXT));
    hold.release();
    assert_eq!(
        run.await.unwrap().unwrap_err(),
        WriteError::Refused(WriteRefusal::Protected {
            cluster: CONTEXT.to_owned(),
        })
    );
    assert_eq!(writes(&server).len(), 1, "only the review's dry run");
    assert_eq!(live(&server)["spec"]["template"], template("shop:3", None));
}

// covers UP-163: the PATCH is bound to the newest read, the run's recheck, not the review's: a
// new resourceVersion that leaves the template and revision as reviewed is the one tested.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_undo_patches_against_the_newest_resource_version() {
    let server = server_keeping(&[2, 3]).await;
    let core = Core::start_with(&server, None, Settings::default()).await;
    let review = review(&core, &server).await.expect("the review");
    let reviewed = live(&server)["metadata"]["resourceVersion"].clone();
    let mut status_only = live(&server);
    status_only["status"]["readyReplicas"] = json!(1);
    // The fake server stores it at a new resourceVersion of its own.
    server.set_object(&deployments(), status_only);
    let newest = live(&server)["metadata"]["resourceVersion"].clone();
    assert_ne!(newest, reviewed, "the change moved the version");
    core.handle
        .run_write(review.into_intent())
        .await
        .expect("the write");
    let sent = writes(&server);
    assert_eq!(sent.len(), 2, "the review's dry run and one write");
    assert_eq!(
        sent[1].2[1],
        json!({"op": "test", "path": "/metadata/resourceVersion", "value": newest})
    );
    assert_eq!(live(&server)["spec"]["template"], template("shop:2", None));
}

// covers UP-163: a Deployment changed between the run's recheck read and its PATCH fails the
// PATCH's resourceVersion test: a conflict, sent once and never retried, and the newer change is
// left as it is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_between_the_read_and_the_patch_is_a_conflict() {
    let server = server_keeping(&[2, 3]).await;
    let core = Core::start_with(&server, None, Settings::default()).await;
    let review = review(&core, &server).await.expect("the review");
    let (fault, hold) = Fault::hold();
    server.inject(
        fault
            .on(&deployments())
            .verb(Verb::Other)
            .named(NAME)
            .times(1),
    );
    let handle = core.handle.clone();
    let mut run = tokio::spawn(async move { handle.run_write(review.into_intent()).await });
    tokio::select! {
        () = hold.reached() => {}
        ended = &mut run => panic!("the run ended before its PATCH: {ended:?}"),
    }
    let mut changed = deployment(4, "shop:4");
    changed["metadata"]["resourceVersion"] = json!("400");
    server.set_object(&deployments(), changed);
    hold.release();
    assert_eq!(run.await.unwrap().unwrap_err(), WriteError::Conflict);
    let sent = writes(&server);
    assert_eq!(
        sent.len(),
        2,
        "the review's dry run and one PATCH, never retried"
    );
    assert!(!sent[1].0);
    assert_eq!(live(&server)["spec"]["template"], template("shop:4", None));
}
