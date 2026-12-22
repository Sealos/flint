//! Hold a HorizontalPodAutoscaler's replicas and resume it (UP-135) through `review_write` and
//! `run_write`, against the fake API server. No cluster needed.

use flint_core::autoscaler_hold::{
    HPA_HELD, HoldChange, HoldState, ReplicaRange, SavedHold, ScaleTarget, ScaledWorkload,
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

const NAME: &str = "web";
const PATH: &str = "/apis/autoscaling/v2/namespaces/demo/horizontalpodautoscalers/web";
const MERGE: &str = "application/merge-patch+json";

fn hpas() -> Gvr {
    Gvr::new("autoscaling", "v2", "horizontalpodautoscalers")
}

/// The saved hold as Flint writes it.
fn record(min: u32, max: u32, held: u32) -> String {
    format!(r#"{{"minReplicas":{min},"maxReplicas":{max},"heldReplicas":{held}}}"#)
}

/// A server with one HPA from `min` to `max`, with `metadata` merged into its own.
async fn server_with(min: u32, max: u32, metadata: Value) -> FakeApiServer {
    let server = FakeApiServer::start().await.unwrap();
    seed(&server, min, max, metadata);
    server
}

/// Puts the HPA of [`server_with`] on `server`.
fn seed(server: &FakeApiServer, min: u32, max: u32, metadata: Value) {
    let mut object = json!({
        "apiVersion": "autoscaling/v2",
        "kind": "HorizontalPodAutoscaler",
        "metadata": {
            "name": NAME,
            "namespace": "demo",
            "uid": "uid-hpa",
            "resourceVersion": "100",
            "generation": 1,
            "annotations": {"team": "web"},
        },
        "spec": {
            "scaleTargetRef": {"apiVersion": "apps/v1", "kind": "Deployment", "name": "checkout"},
            "minReplicas": min,
            "maxReplicas": max,
        },
        "status": {"currentReplicas": 4, "desiredReplicas": 4},
    });
    for (key, value) in metadata.as_object().unwrap() {
        object["metadata"][key] = value.clone();
    }
    server.set_object(&hpas(), object);
}

async fn start(server: &FakeApiServer) -> Core {
    Core::start_with(server, Some("demo"), Settings::default()).await
}

fn target(server: &FakeApiServer) -> WriteTarget {
    WriteTarget {
        cluster: CONTEXT.into(),
        server: Some(server.url()),
        kind: KindId::new("autoscaling", "horizontalpodautoscalers"),
        namespace: Some("demo".to_owned()),
        name: NAME.to_owned(),
        uid: None,
        resource_version: None,
    }
}

fn live(server: &FakeApiServer) -> Value {
    server.object(&hpas(), Some("demo"), NAME).expect("the HPA")
}

/// The HPA's range and annotations.
fn stored(server: &FakeApiServer) -> (Value, Value, Value) {
    let live = live(server);
    (
        live["spec"]["minReplicas"].clone(),
        live["spec"]["maxReplicas"].clone(),
        live["metadata"]["annotations"].clone(),
    )
}

fn version(server: &FakeApiServer) -> Value {
    live(server)["metadata"]["resourceVersion"].clone()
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

fn hold(replicas: u32) -> WriteProposal {
    WriteProposal::Autoscaler(HoldChange::Hold { replicas })
}

fn resume() -> WriteProposal {
    WriteProposal::Autoscaler(HoldChange::Resume)
}

fn range(min: u32, max: u32) -> ReplicaRange {
    ReplicaRange { min, max }
}

fn saved(min: u32, max: u32, held: u32) -> Option<SavedHold> {
    Some(SavedHold {
        range: range(min, max),
        held,
    })
}

/// Reviews `proposal`, checks it sent only its dry run, of `body`'s patch bound to the version
/// read, runs it, and checks the one write sent the same.
async fn review_and_run(
    core: &Core,
    server: &FakeApiServer,
    proposal: WriteProposal,
    from: HoldState,
    body: Value,
) {
    let before = server.writes().len();
    let mut body = body;
    body["metadata"]["uid"] = json!("uid-hpa");
    body["metadata"]["resourceVersion"] = version(server);
    let review = core
        .handle
        .review_write(target(server), proposal.clone())
        .await
        .unwrap();
    let WriteProposal::Autoscaler(change) = proposal else {
        unreachable!()
    };
    assert_eq!(
        change_of(&review),
        ResourceChange::Autoscaler {
            change,
            from,
            workload: ScaledWorkload {
                target: Some(ScaleTarget {
                    kind: "Deployment".to_owned(),
                    name: "checkout".to_owned(),
                }),
                replicas: Some(4),
                ..ScaledWorkload::default()
            },
        }
    );
    assert_eq!(
        patches(server, before),
        [(true, MERGE.to_owned(), body.clone())],
        "{change:?}: the review sends only its dry run"
    );
    let outcome = core.handle.run_write(review.into_intent()).await.unwrap();
    assert_eq!(outcome.stored, Stored::Generation(1), "{change:?}");
    assert_eq!(
        patches(server, before),
        [
            (true, MERGE.to_owned(), body.clone()),
            (false, MERGE.to_owned(), body)
        ],
        "{change:?}"
    );
}

// covers UP-135: a hold is a server dry run at review, then one JSON Merge Patch that sets both
// ends of the range and saves the range it had, bound to the uid and the version read; holding
// it again keeps the range saved first, and Resume restores it and removes the annotation.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hold_twice_then_resume_restores_the_first_saved_range() {
    let server = server_with(2, 10, json!({})).await;
    let core = start(&server).await;
    review_and_run(
        &core,
        &server,
        hold(3),
        HoldState::Range {
            now: range(2, 10),
            saved: None,
        },
        json!({
            "metadata": {"annotations": {HPA_HELD: record(2, 10, 3)}},
            "spec": {"minReplicas": 3, "maxReplicas": 3},
        }),
    )
    .await;
    assert_eq!(
        stored(&server),
        (
            json!(3),
            json!(3),
            json!({"team": "web", HPA_HELD: record(2, 10, 3)})
        )
    );

    review_and_run(
        &core,
        &server,
        hold(5),
        HoldState::Range {
            now: range(3, 3),
            saved: saved(2, 10, 3),
        },
        json!({
            "metadata": {"annotations": {HPA_HELD: record(2, 10, 5)}},
            "spec": {"minReplicas": 5, "maxReplicas": 5},
        }),
    )
    .await;
    assert_eq!(
        stored(&server),
        (
            json!(5),
            json!(5),
            json!({"team": "web", HPA_HELD: record(2, 10, 5)})
        ),
        "the second hold keeps the range saved first"
    );

    review_and_run(
        &core,
        &server,
        resume(),
        HoldState::Range {
            now: range(5, 5),
            saved: saved(2, 10, 5),
        },
        json!({
            "metadata": {"annotations": {HPA_HELD: null}},
            "spec": {"minReplicas": 2, "maxReplicas": 10},
        }),
    )
    .await;
    assert_eq!(
        stored(&server),
        (json!(2), json!(10), json!({"team": "web"}))
    );
    let target_ref = live(&server)["spec"]["scaleTargetRef"].clone();
    assert_eq!(
        target_ref["name"], "checkout",
        "nothing else of the spec moved"
    );
}

// covers UP-135: a range changed during the hold is kept: the review reads both the saved range
// and the current one, and Resume only removes the annotation.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resume_after_the_range_changed_keeps_it() {
    let server = server_with(1, 4, json!({"annotations": {HPA_HELD: record(2, 10, 3)}})).await;
    let core = start(&server).await;
    review_and_run(
        &core,
        &server,
        resume(),
        HoldState::Range {
            now: range(1, 4),
            saved: saved(2, 10, 3),
        },
        json!({"metadata": {"annotations": {HPA_HELD: null}}}),
    )
    .await;
    assert_eq!(stored(&server), (json!(1), json!(4), json!({})));
}

// covers UP-135: what a resume writes depends on the range it reviewed, so a range changed
// between the review and the run is a conflict, and nothing is written.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_range_changed_since_the_review_is_a_conflict() {
    for proposal in [resume(), hold(4)] {
        let server = server_with(3, 3, json!({"annotations": {HPA_HELD: record(2, 10, 3)}})).await;
        let core = start(&server).await;
        let review = core
            .handle
            .review_write(target(&server), proposal.clone())
            .await
            .unwrap();
        let mut changed = live(&server);
        changed["spec"]["maxReplicas"] = json!(6);
        server.set_object(&hpas(), changed);
        let before = server.writes().len();
        let result = core.handle.run_write(review.into_intent()).await;
        assert_eq!(result.unwrap_err(), WriteError::Conflict, "{proposal:?}");
        assert!(patches(&server, before).is_empty(), "{proposal:?}");
        assert_eq!(
            stored(&server),
            (json!(3), json!(6), json!({HPA_HELD: record(2, 10, 3)}))
        );
    }
}

// covers UP-135: an HPA a KEDA ScaledObject runs is refused Hold and Resume at review, before
// anything reaches the server: hold the ScaledObject instead.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_hpa_run_by_keda_is_refused() {
    let owner = json!({"ownerReferences": [{
        "apiVersion": "keda.sh/v1alpha1", "kind": "ScaledObject", "name": "web",
        "uid": "uid-scaler", "controller": true,
    }]});
    let server = server_with(1, 5, owner).await;
    let core = start(&server).await;
    for proposal in [hold(2), resume()] {
        let result = core
            .handle
            .review_write(target(&server), proposal.clone())
            .await;
        assert!(
            matches!(&result, Err(WriteError::Rejected(why)) if why.contains("KEDA ScaledObject")),
            "{proposal:?}: {result:?}"
        );
    }
    assert!(server.writes().is_empty());
}

// covers UP-135: a saved hold Flint can't read for certain is server data it does not act on:
// Hold and Resume are refused, and nothing reaches the server.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unreadable_saved_hold_is_refused() {
    for bad in [
        json!(r#"{"minReplicas":2,"maxReplicas":10}"#),
        json!(r#"{"minReplicas":20,"maxReplicas":10,"heldReplicas":3}"#),
        json!(r#"{"minReplicas":2,"maxReplicas":10,"heldReplicas":3,"extra":true}"#),
        json!("not json"),
    ] {
        let server = server_with(3, 3, json!({"annotations": {HPA_HELD: bad}})).await;
        let core = start(&server).await;
        for proposal in [hold(2), resume()] {
            let result = core
                .handle
                .review_write(target(&server), proposal.clone())
                .await;
            assert!(
                matches!(&result, Err(WriteError::Rejected(why)) if why.contains("can't be read")),
                "{bad} {proposal:?}: {result:?}"
            );
        }
        assert!(server.writes().is_empty(), "{bad}");
    }
}

// covers UP-135, UP-54: a protected cluster refuses each change at review, and RBAC refusing the
// patch refuses it at the dry run; nothing is stored either way.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_protected_cluster_or_a_forbidden_patch_refuses_the_change() {
    let server = server_with(3, 3, json!({"annotations": {HPA_HELD: record(2, 10, 3)}})).await;
    let settings = Settings {
        protect_local_clusters: true,
        ..Settings::default()
    };
    let core = Core::start_with(&server, Some("demo"), settings).await;
    let protected = WriteError::Refused(WriteRefusal::Protected {
        cluster: CONTEXT.to_owned(),
    });
    for proposal in [hold(2), resume()] {
        let result = core.handle.review_write(target(&server), proposal).await;
        assert_eq!(result.unwrap_err(), protected);
    }
    assert!(server.writes().is_empty(), "no write reached the server");

    let server = server_with(2, 10, json!({})).await;
    server.inject(Fault::forbidden_as("patch").on(&hpas()).verb(Verb::Other));
    let core = start(&server).await;
    let result = core.handle.review_write(target(&server), hold(2)).await;
    assert!(
        matches!(&result, Err(WriteError::Failed(why)) if why.contains("cannot patch")),
        "{result:?}"
    );
    assert_eq!(
        stored(&server),
        (json!(2), json!(10), json!({"team": "web"}))
    );
}

// covers UP-135: each change is bound to the version its recheck read. A change between that
// read and the PATCH is a conflict: the one PATCH sent is refused, and the other change stays.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_after_the_recheck_is_a_conflict_not_overwritten() {
    for (min, max, metadata, proposal) in [
        (2, 10, json!({}), hold(4)),
        (
            3,
            3,
            json!({"annotations": {HPA_HELD: record(2, 10, 3)}}),
            resume(),
        ),
    ] {
        let server = server_with(min, max, metadata).await;
        let core = start(&server).await;
        let review = core
            .handle
            .review_write(target(&server), proposal.clone())
            .await
            .unwrap();
        let before = server.writes().len();
        let (fault, held) = Fault::hold();
        server.inject(fault.on(&hpas()).verb(Verb::Other).times(1));
        let handle = core.handle.clone();
        let run = tokio::spawn(async move { handle.run_write(review.into_intent()).await });
        held.reached().await;
        let mut changed = live(&server);
        changed["metadata"]["resourceVersion"] = json!("999");
        changed["spec"]["maxReplicas"] = json!(7);
        server.set_object(&hpas(), changed);
        held.release();
        let result = run.await.unwrap();
        assert_eq!(result.unwrap_err(), WriteError::Conflict, "{proposal:?}");
        let sent = server.writes()[before..].to_vec();
        assert_eq!(sent.len(), 1, "{proposal:?}: one PATCH, never retried");
        assert!(!sent[0].is_dry_run());
        assert_eq!(sent[0].status, Some(409), "{proposal:?}");
        assert_eq!(live(&server)["spec"]["maxReplicas"], 7, "{proposal:?}");
    }
}

// covers UP-135: a PATCH that fails is sent once: nothing retries it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_patch_is_sent_once() {
    let server = server_with(2, 10, json!({})).await;
    let core = start(&server).await;
    let review = core
        .handle
        .review_write(target(&server), hold(2))
        .await
        .unwrap();
    let before = server.writes().len();
    server.inject(Fault::status(500).on(&hpas()).verb(Verb::Other));
    let result = core.handle.run_write(review.into_intent()).await;
    assert!(result.is_err(), "{result:?}");
    let sent = patches(&server, before);
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(!sent[0].0, "the one PATCH is the write");
    assert_eq!(
        stored(&server),
        (json!(2), json!(10), json!({"team": "web"}))
    );
}

// covers UP-135: a hold or a resume is bound to the scale target its review read: an HPA pointed
// at another workload since is a conflict, and nothing is written.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_retargeted_hpa_is_a_conflict() {
    for (min, max, metadata, proposal) in [
        (2, 10, json!({}), hold(3)),
        (
            3,
            3,
            json!({"annotations": {HPA_HELD: record(2, 10, 3)}}),
            resume(),
        ),
    ] {
        let server = server_with(min, max, metadata).await;
        let core = start(&server).await;
        let review = core
            .handle
            .review_write(target(&server), proposal.clone())
            .await
            .unwrap();
        let mut moved = live(&server);
        moved["spec"]["scaleTargetRef"]["name"] = json!("payments");
        server.set_object(&hpas(), moved);
        let before = server.writes().len();
        let result = core.handle.run_write(review.into_intent()).await;
        assert_eq!(result.unwrap_err(), WriteError::Conflict, "{proposal:?}");
        assert!(patches(&server, before).is_empty(), "{proposal:?}");
        let (now_min, now_max, _) = stored(&server);
        assert_eq!((now_min, now_max), (json!(min), json!(max)), "{proposal:?}");
    }
}

// covers UP-135: a resume is bound to the saved hold it read: the annotation removed since the
// review is a conflict, not a resume done elsewhere, and nothing is written.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_saved_hold_removed_since_the_review_is_a_conflict() {
    let server = server_with(3, 3, json!({"annotations": {HPA_HELD: record(2, 10, 3)}})).await;
    let core = start(&server).await;
    let review = core
        .handle
        .review_write(target(&server), resume())
        .await
        .unwrap();
    let mut removed = live(&server);
    removed["metadata"]["annotations"] = json!({});
    server.set_object(&hpas(), removed);
    let before = server.writes().len();
    let result = core.handle.run_write(review.into_intent()).await;
    assert_eq!(result.unwrap_err(), WriteError::Conflict);
    assert!(patches(&server, before).is_empty());
    assert_eq!(stored(&server), (json!(3), json!(3), json!({})));
}

// covers UP-135: a cluster that does not keep the saved hold sent (a mutating webhook dropping
// it) is told as altered, not as held.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dropped_saved_hold_is_an_altered_outcome() {
    let server = FakeApiServer::start_with(Options {
        dropped_annotation: Some(HPA_HELD),
        ..Options::default()
    })
    .await
    .unwrap();
    seed(&server, 2, 10, json!({}));
    let core = start(&server).await;
    let review = core
        .handle
        .review_write(target(&server), hold(3))
        .await
        .unwrap();
    let outcome = core.handle.run_write(review.into_intent()).await.unwrap();
    assert!(
        matches!(&outcome.stored, Stored::Altered(why) if why.contains("did not keep")),
        "{:?}",
        outcome.stored
    );
    assert_eq!(
        stored(&server),
        (json!(3), json!(3), json!({"team": "web"}))
    );
}
