//! Suspend a CronJob and resume it (UP-160) through `review_write` and `run_write`, against the
//! fake API server. No cluster needed.

use flint_core::cronjob_suspend::SuspendChange;
use flint_core::write::{
    ResourceChange, Stored, WriteAction, WriteError, WriteProposal, WriteReview, WriteTarget,
};
use flint_core::{KindId, Settings, WriteRefusal};
use flint_e2e::fake_api::{CONTEXT, FakeApiServer, Fault, Gvr, Verb};
use serde_json::{Value, json};

#[allow(dead_code, reason = "this binary uses only the started core")]
mod core_support;

use core_support::Core;

const NAMESPACE: &str = "demo";
const NAME: &str = "nightly";
const PATH: &str = "/apis/batch/v1/namespaces/demo/cronjobs/nightly";
const MERGE: &str = "application/merge-patch+json";

fn cron_jobs() -> Gvr {
    Gvr::new("batch", "v1", "cronjobs")
}

/// A server with one CronJob, whose `spec` holds `suspend` if it is not `Null`.
async fn server_with(suspend: Value) -> FakeApiServer {
    let server = FakeApiServer::start().await.unwrap();
    let mut spec = json!({
        "schedule": "0 3 * * *",
        "startingDeadlineSeconds": 120,
        "jobTemplate": {"spec": {"template": {"spec": {
            "restartPolicy": "OnFailure",
            "containers": [{"name": "report", "image": "busybox"}],
        }}}},
    });
    if !suspend.is_null() {
        spec["suspend"] = suspend;
    }
    server.set_object(
        &cron_jobs(),
        json!({
            "apiVersion": "batch/v1",
            "kind": "CronJob",
            "metadata": {
                "name": NAME,
                "namespace": NAMESPACE,
                "uid": "uid-nightly",
                "resourceVersion": "500",
            },
            "spec": spec,
            "status": {"active": [{"kind": "Job", "name": "nightly-28800000"}]},
        }),
    );
    server
}

fn target(server: &FakeApiServer) -> WriteTarget {
    WriteTarget {
        cluster: CONTEXT.into(),
        server: Some(server.url()),
        kind: KindId::new("batch", "cronjobs"),
        namespace: Some(NAMESPACE.to_owned()),
        name: NAME.to_owned(),
        uid: None,
        resource_version: None,
    }
}

fn live(server: &FakeApiServer) -> Value {
    server
        .object(&cron_jobs(), Some(NAMESPACE), NAME)
        .expect("the CronJob")
}

fn suspend_field(server: &FakeApiServer) -> Value {
    live(server)["spec"]
        .get("suspend")
        .cloned()
        .unwrap_or(Value::Null)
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

async fn review(core: &Core, server: &FakeApiServer, change: SuspendChange) -> WriteReview {
    core.handle
        .review_write(target(server), WriteProposal::Suspend(change))
        .await
        .unwrap()
}

// covers UP-160: Suspend, then Resume, each a server dry run at review and one write at run: a
// JSON Merge Patch of `spec.suspend` alone, bound to the CronJob's uid and to the
// `resourceVersion` its recheck read. The review says what the live object said: the Job running
// and the starting deadline. Nothing else of the CronJob is sent or changed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn suspend_then_resume_send_only_spec_suspend() {
    let server = server_with(Value::Null).await;
    let core = Core::start_with(&server, None, Settings::default()).await;
    for (change, sent) in [
        (SuspendChange::Suspend, true),
        (SuspendChange::Resume, false),
    ] {
        let before = server.writes().len();
        let read = live(&server)["metadata"]["resourceVersion"].clone();
        let review = review(&core, &server, change).await;
        assert_eq!(
            change_of(&review),
            ResourceChange::Suspend {
                change,
                starting_deadline: Some(120),
                active_jobs: 1,
            }
        );
        let body = json!({
            "metadata": {"uid": "uid-nightly", "resourceVersion": read},
            "spec": {"suspend": sent},
        });
        assert_eq!(
            patches(&server, before),
            [(true, MERGE.to_owned(), body.clone())],
            "{change:?}: the review sends only its dry run"
        );
        let outcome = core.handle.run_write(review.into_intent()).await.unwrap();
        assert!(
            !matches!(outcome.stored, Stored::Altered(_)),
            "{change:?}: {:?}",
            outcome.stored
        );
        assert_eq!(
            patches(&server, before),
            [
                (true, MERGE.to_owned(), body.clone()),
                (false, MERGE.to_owned(), body)
            ],
            "{change:?}"
        );
        assert_eq!(suspend_field(&server), json!(sent), "{change:?}");
        assert_eq!(live(&server)["spec"]["schedule"], "0 3 * * *");
    }
}

// covers UP-160: a change that would do nothing is refused at review, and nothing is sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_that_does_nothing_is_refused_at_review() {
    for (suspend, change) in [
        (json!(true), SuspendChange::Suspend),
        (json!(false), SuspendChange::Resume),
        (Value::Null, SuspendChange::Resume),
    ] {
        let server = server_with(suspend.clone()).await;
        let core = Core::start_with(&server, None, Settings::default()).await;
        let result = core
            .handle
            .review_write(target(&server), WriteProposal::Suspend(change))
            .await;
        assert!(
            matches!(&result, Err(WriteError::Rejected(why)) if why.starts_with("Nothing to change")),
            "{suspend} {change:?}: {result:?}"
        );
        assert!(server.writes().is_empty(), "{suspend} {change:?}");
    }
}

// covers UP-160: a suspension is bound to the raw field its review read. Suspended or resumed
// elsewhere since the review is a conflict before any PATCH; changed between the recheck and the
// PATCH, the one PATCH sent is refused with a 409 and never retried. The other value stays.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_made_elsewhere_is_a_conflict_not_overwritten() {
    let server = server_with(Value::Null).await;
    let core = Core::start_with(&server, None, Settings::default()).await;
    let review_before = review(&core, &server, SuspendChange::Suspend).await;
    let mut changed = live(&server);
    changed["metadata"]["resourceVersion"] = json!("900");
    changed["spec"]["suspend"] = json!(false);
    server.set_object(&cron_jobs(), changed);
    let before = server.writes().len();
    let result = core.handle.run_write(review_before.into_intent()).await;
    assert_eq!(result.unwrap_err(), WriteError::Conflict);
    assert!(patches(&server, before).is_empty());
    assert_eq!(suspend_field(&server), json!(false));

    let server = server_with(Value::Null).await;
    let core = Core::start_with(&server, None, Settings::default()).await;
    let review = review(&core, &server, SuspendChange::Suspend).await;
    let before = server.writes().len();
    let (fault, hold) = Fault::hold();
    server.inject(fault.on(&cron_jobs()).verb(Verb::Other).times(1));
    let handle = core.handle.clone();
    let mut run = tokio::spawn(async move { handle.run_write(review.into_intent()).await });
    tokio::select! {
        () = hold.reached() => {}
        ended = &mut run => panic!("the write ended before its PATCH: {ended:?}"),
    }
    let mut changed = live(&server);
    changed["metadata"]["resourceVersion"] = json!("901");
    changed["spec"]["schedule"] = json!("0 4 * * *");
    server.set_object(&cron_jobs(), changed);
    hold.release();
    let result = run.await.unwrap();
    assert_eq!(result.unwrap_err(), WriteError::Conflict);
    let sent = server.writes()[before..].to_vec();
    assert_eq!(sent.len(), 1, "one PATCH, never retried");
    assert!(!sent[0].is_dry_run());
    assert_eq!(sent[0].status, Some(409));
    assert_eq!(suspend_field(&server), Value::Null);
    assert_eq!(live(&server)["spec"]["schedule"], "0 4 * * *");
}

// covers UP-160, UP-54: a protected cluster refuses each change at review, and RBAC refusing the
// patch refuses it at the dry run; nothing is stored either way.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_protected_cluster_or_a_forbidden_patch_refuses_the_change() {
    let server = server_with(Value::Null).await;
    let settings = Settings {
        protect_local_clusters: true,
        ..Settings::default()
    };
    let core = Core::start_with(&server, None, settings).await;
    let protected = WriteError::Refused(WriteRefusal::Protected {
        cluster: CONTEXT.to_owned(),
    });
    let result = core
        .handle
        .review_write(
            target(&server),
            WriteProposal::Suspend(SuspendChange::Suspend),
        )
        .await;
    assert_eq!(result.unwrap_err(), protected);
    assert!(server.writes().is_empty(), "no write reached the server");

    let server = server_with(Value::Null).await;
    server.inject(
        Fault::forbidden_as("patch")
            .on(&cron_jobs())
            .verb(Verb::Other),
    );
    let core = Core::start_with(&server, None, Settings::default()).await;
    let result = core
        .handle
        .review_write(
            target(&server),
            WriteProposal::Suspend(SuspendChange::Suspend),
        )
        .await;
    assert!(
        matches!(&result, Err(WriteError::Failed(why)) if why.contains("cannot patch")),
        "{result:?}"
    );
    assert_eq!(suspend_field(&server), Value::Null);
}

// covers UP-160: a PATCH that fails is sent once: nothing retries it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_patch_is_sent_once() {
    let server = server_with(Value::Null).await;
    let core = Core::start_with(&server, None, Settings::default()).await;
    let review = review(&core, &server, SuspendChange::Suspend).await;
    let before = server.writes().len();
    server.inject(Fault::status(500).on(&cron_jobs()).verb(Verb::Other));
    let result = core.handle.run_write(review.into_intent()).await;
    assert!(result.is_err(), "{result:?}");
    let sent = patches(&server, before);
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(!sent[0].0, "the one PATCH is the write");
    assert_eq!(suspend_field(&server), Value::Null);
}

// covers UP-160: a Resume is bound to the `startingDeadlineSeconds` its review read, which its
// confirmation's promise about a missed run comes from. A deadline changed or removed elsewhere
// since the review is a conflict before any PATCH, and the CronJob stays suspended.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_starting_deadline_changed_since_the_review_is_a_conflict() {
    for deadline in [json!(300), Value::Null] {
        let server = server_with(json!(true)).await;
        let core = Core::start_with(&server, None, Settings::default()).await;
        let review = review(&core, &server, SuspendChange::Resume).await;
        let mut changed = live(&server);
        changed["metadata"]["resourceVersion"] = json!("900");
        let spec = changed["spec"].as_object_mut().unwrap();
        match &deadline {
            Value::Null => spec.remove("startingDeadlineSeconds"),
            value => spec.insert("startingDeadlineSeconds".to_owned(), value.clone()),
        };
        server.set_object(&cron_jobs(), changed);
        let before = server.writes().len();
        let result = core.handle.run_write(review.into_intent()).await;
        assert_eq!(result.unwrap_err(), WriteError::Conflict, "{deadline}");
        assert!(patches(&server, before).is_empty(), "{deadline}: no PATCH");
        assert_eq!(suspend_field(&server), json!(true), "{deadline}");
    }
}

// covers UP-160: a cluster that answers the Suspend PATCH without keeping `spec.suspend: true`
// (a mutating webhook resetting it) is told as altered, not as suspended.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_suspend_the_cluster_did_not_keep_is_an_altered_outcome() {
    let server = server_with(Value::Null).await;
    let core = Core::start_with(&server, None, Settings::default()).await;
    let review = review(&core, &server, SuspendChange::Suspend).await;
    let mut answer = live(&server);
    answer["metadata"]["resourceVersion"] = json!("901");
    answer["spec"]["suspend"] = json!(false);
    server.inject(
        Fault::body(&answer.to_string())
            .on(&cron_jobs())
            .verb(Verb::Other)
            .times(1),
    );
    let before = server.writes().len();
    let outcome = core.handle.run_write(review.into_intent()).await.unwrap();
    assert!(
        matches!(&outcome.stored, Stored::Altered(why) if why.contains("spec.suspend")),
        "{:?}",
        outcome.stored
    );
    let sent = server.writes()[before..].to_vec();
    assert_eq!(sent.len(), 1, "one PATCH, never retried");
    assert!(!sent[0].is_dry_run());
    assert_eq!(
        suspend_field(&server),
        Value::Null,
        "the answer stored nothing"
    );
}
