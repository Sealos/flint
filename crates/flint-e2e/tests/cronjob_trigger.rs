//! Trigger a CronJob now (UP-161): create one Job from its template through `review_write` and
//! `run_write`, against the fake API server. No cluster needed.

use flint_core::cronjob_suspend::SuspendChange;
use flint_core::cronjob_trigger::{INSTANTIATE, MANUAL};
use flint_core::write::{
    ResourceChange, Stored, WriteAction, WriteError, WriteProposal, WriteReview, WriteTarget,
    WriteWarning,
};
use flint_core::{KindId, Settings, WriteRefusal};
use flint_e2e::fake_api::{CONTEXT, FakeApiServer, Fault, Gvr, Options, Verb};
use serde_json::{Value, json};

#[allow(dead_code, reason = "this binary uses only the started core")]
mod core_support;

use core_support::Core;

const NAMESPACE: &str = "demo";
const NAME: &str = "nightly";
const JOBS_PATH: &str = "/apis/batch/v1/namespaces/demo/jobs";

fn cron_jobs() -> Gvr {
    Gvr::new("batch", "v1", "cronjobs")
}

fn jobs() -> Gvr {
    Gvr::new("batch", "v1", "jobs")
}

fn template() -> Value {
    json!({
        "metadata": {"labels": {"team": "data"}, "annotations": {"note": "kept"}},
        "spec": {"backoffLimit": 2, "template": {"spec": {
            "restartPolicy": "OnFailure",
            "containers": [{"name": "report", "image": "busybox"}],
        }}},
    })
}

/// A server that creates objects, with one CronJob carrying `labels`, suspended if `suspended`.
async fn server_with(labels: Value, suspended: bool) -> FakeApiServer {
    let server = FakeApiServer::start_with(Options {
        accept_creates: true,
        ..Options::default()
    })
    .await
    .unwrap();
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
                "labels": labels,
            },
            "spec": {
                "schedule": "0 3 * * *",
                "suspend": suspended,
                "concurrencyPolicy": "Forbid",
                "jobTemplate": template(),
            },
            "status": {"active": [{"kind": "Job", "name": "nightly-28800000"}]},
        }),
    );
    server
}

async fn plain_server() -> FakeApiServer {
    server_with(json!({}), false).await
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

/// Every write sent since `from`, each a `POST` of a Job, as (dry run, body, answer status).
fn posts(server: &FakeApiServer, from: usize) -> Vec<(bool, Value, Option<u16>)> {
    server.writes()[from..]
        .iter()
        .map(|w| {
            assert_eq!((w.method.as_str(), w.path.as_str()), ("POST", JOBS_PATH));
            (w.is_dry_run(), w.json().unwrap(), w.status)
        })
        .collect()
}

async fn review(core: &Core, server: &FakeApiServer) -> WriteReview {
    core.handle
        .review_write(target(server), WriteProposal::TriggerNow)
        .await
        .unwrap()
}

/// The Job a review was made to create: its name and the body it sends.
fn reviewed_job(review: &WriteReview) -> (String, Value, bool, usize, String) {
    let WriteAction::Resource(action) = review.action() else {
        panic!("a resource action");
    };
    let ResourceChange::TriggerNow {
        job,
        suspended,
        active_jobs,
        concurrency_policy,
    } = action.change()
    else {
        panic!("a trigger: {:?}", action.change());
    };
    let body = serde_saphyr::from_str::<Value>(job.yaml()).unwrap();
    (
        job.name().to_owned(),
        body,
        *suspended,
        *active_jobs,
        concurrency_policy.clone(),
    )
}

fn expected_job(name: &str) -> Value {
    json!({
        "apiVersion": "batch/v1",
        "kind": "Job",
        "metadata": {
            "name": name,
            "namespace": NAMESPACE,
            "labels": {"team": "data"},
            "annotations": {"note": "kept", INSTANTIATE: MANUAL},
            "ownerReferences": [{
                "apiVersion": "batch/v1",
                "kind": "CronJob",
                "name": NAME,
                "uid": "uid-nightly",
                "controller": true,
            }],
        },
        "spec": template()["spec"],
    })
}

// covers UP-161: the review builds the Job from the live template, as kubectl does, and has the
// server dry-run its creation; the run sends that same Job once, and nothing else. The CronJob is
// not written, the Job is created with the template's labels and annotations, the manual
// annotation and the CronJob as its controller, and the outcome names the Job created.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trigger_now_creates_the_reviewed_job_once() {
    let server = server_with(json!({}), true).await;
    let core = Core::start_with(&server, None, Settings::default()).await;
    let read = live(&server)["metadata"]["resourceVersion"].clone();
    let before = server.writes().len();
    let review = review(&core, &server).await;
    let (name, shown, suspended, active_jobs, policy) = reviewed_job(&review);
    assert!(name.starts_with("nightly-manual-"), "{name}");
    assert_eq!(name.len(), "nightly-manual-".len() + 5, "{name}");
    assert_eq!(
        shown,
        expected_job(&name),
        "the confirmation shows the Job sent"
    );
    assert_eq!(
        (suspended, active_jobs, policy.as_str()),
        (true, 1, "Forbid")
    );
    assert_eq!(
        posts(&server, before),
        [(true, expected_job(&name), Some(201))],
        "the review sends only its dry run"
    );
    assert!(server.object(&jobs(), Some(NAMESPACE), &name).is_none());

    let outcome = core.handle.run_write(review.into_intent()).await.unwrap();
    assert!(
        matches!(outcome.stored, Stored::Generation(_)),
        "{:?}",
        outcome.stored
    );
    assert_eq!(
        posts(&server, before),
        [
            (true, expected_job(&name), Some(201)),
            (false, expected_job(&name), Some(201)),
        ]
    );
    let created = server
        .object(&jobs(), Some(NAMESPACE), &name)
        .expect("the Job");
    assert_eq!(
        outcome.uid.as_deref(),
        created["metadata"]["uid"].as_str(),
        "the outcome names the Job, not the CronJob"
    );
    assert_ne!(outcome.uid.as_deref(), Some("uid-nightly"));
    assert_eq!(created["metadata"]["annotations"][INSTANTIATE], MANUAL);
    assert_eq!(
        created["metadata"]["ownerReferences"][0]["uid"],
        "uid-nightly"
    );
    assert_eq!(created["spec"], template()["spec"]);
    let cron_job = live(&server);
    assert_eq!(
        cron_job["metadata"]["resourceVersion"], read,
        "the CronJob was not written"
    );
    assert_eq!(
        cron_job["spec"]["suspend"], true,
        "the schedule stays suspended"
    );
}

// covers UP-161: the CronJob's template changed since the review, its suspension or policy
// changed, or the CronJob replaced (another uid), is a conflict before any POST; nothing is
// created.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cron_job_changed_since_the_review_is_a_conflict_before_any_post() {
    type Change = fn(&mut Value);
    let changes: [(&str, Change); 4] = [
        ("image", |o| {
            o["spec"]["jobTemplate"]["spec"]["template"]["spec"]["containers"][0]["image"] =
                json!("busybox:2");
        }),
        ("label", |o| {
            o["spec"]["jobTemplate"]["metadata"]["labels"]["team"] = json!("ops");
        }),
        ("policy", |o| {
            o["spec"]["concurrencyPolicy"] = json!("Allow")
        }),
        ("uid", |o| o["metadata"]["uid"] = json!("uid-other")),
    ];
    for (what, change) in changes {
        let server = plain_server().await;
        let core = Core::start_with(&server, None, Settings::default()).await;
        let review = review(&core, &server).await;
        let (name, ..) = reviewed_job(&review);
        let mut changed = live(&server);
        changed["metadata"]["resourceVersion"] = json!("900");
        change(&mut changed);
        server.set_object(&cron_jobs(), changed);
        let before = server.writes().len();
        let result = core.handle.run_write(review.into_intent()).await;
        assert_eq!(result.unwrap_err(), WriteError::Conflict, "{what}");
        assert!(posts(&server, before).is_empty(), "{what}: no POST");
        assert!(server.object(&jobs(), Some(NAMESPACE), &name).is_none());
    }
}

// covers UP-161: a status update of the CronJob since the review (a scheduled run started) is no
// conflict: the trigger binds the template, not the version.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_status_update_since_the_review_still_triggers() {
    let server = plain_server().await;
    let core = Core::start_with(&server, None, Settings::default()).await;
    let review = review(&core, &server).await;
    let (name, ..) = reviewed_job(&review);
    let mut changed = live(&server);
    changed["metadata"]["resourceVersion"] = json!("900");
    changed["status"]["active"] = json!([]);
    server.set_object(&cron_jobs(), changed);
    core.handle.run_write(review.into_intent()).await.unwrap();
    assert!(server.object(&jobs(), Some(NAMESPACE), &name).is_some());
}

// covers UP-161: a Job of the reviewed name made by then is a 409 to the one POST, told as that
// name taken (not as the CronJob changed), which asks for a new review: never retried under another name, and the Job there is left as it
// is. A new review names a new Job.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_name_taken_by_then_is_a_conflict_never_retried() {
    let server = plain_server().await;
    let core = Core::start_with(&server, None, Settings::default()).await;
    let review_before = review(&core, &server).await;
    let (name, ..) = reviewed_job(&review_before);
    let someone_elses = json!({
        "apiVersion": "batch/v1",
        "kind": "Job",
        "metadata": {"name": name, "namespace": NAMESPACE, "uid": "uid-theirs"},
        "spec": {"template": {"spec": {"containers": [{"name": "x", "image": "theirs"}]}}},
    });
    server.set_object(&jobs(), someone_elses);
    let before = server.writes().len();
    let result = core.handle.run_write(review_before.into_intent()).await;
    assert_eq!(result.unwrap_err(), WriteError::NameTaken(name.clone()));
    let sent = posts(&server, before);
    assert_eq!(sent.len(), 1, "one POST, never retried: {sent:?}");
    assert_eq!((sent[0].0, sent[0].2), (false, Some(409)));
    let there = server.object(&jobs(), Some(NAMESPACE), &name).unwrap();
    assert_eq!(there["metadata"]["uid"], "uid-theirs");

    let again = review(&core, &server).await;
    assert_ne!(reviewed_job(&again).0, name, "a new review, a new name");
}

// covers UP-161, UP-54: a protected cluster refuses the trigger at review, and RBAC refusing the
// Job's creation refuses it at the dry run; nothing is created either way.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_protected_cluster_or_a_forbidden_create_refuses_the_trigger() {
    let server = plain_server().await;
    let settings = Settings {
        protect_local_clusters: true,
        ..Settings::default()
    };
    let core = Core::start_with(&server, None, settings).await;
    let result = core
        .handle
        .review_write(target(&server), WriteProposal::TriggerNow)
        .await;
    assert_eq!(
        result.unwrap_err(),
        WriteError::Refused(WriteRefusal::Protected {
            cluster: CONTEXT.to_owned(),
        })
    );
    assert!(server.writes().is_empty(), "no write reached the server");

    let server = plain_server().await;
    server.inject(Fault::forbidden_as("create").on(&jobs()).verb(Verb::Other));
    let core = Core::start_with(&server, None, Settings::default()).await;
    let result = core
        .handle
        .review_write(target(&server), WriteProposal::TriggerNow)
        .await;
    assert!(
        matches!(&result, Err(WriteError::Failed(why)) if why.contains("cannot create")),
        "{result:?}"
    );
    assert!(
        server.writes().iter().all(|w| w.is_dry_run()),
        "only the refused dry run was sent"
    );
}

// covers UP-161: a POST that fails is sent once: nothing retries it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_post_is_sent_once() {
    let server = plain_server().await;
    let core = Core::start_with(&server, None, Settings::default()).await;
    let review = review(&core, &server).await;
    let (name, ..) = reviewed_job(&review);
    let before = server.writes().len();
    server.inject(Fault::status(500).on(&jobs()).verb(Verb::Other));
    let result = core.handle.run_write(review.into_intent()).await;
    assert!(result.is_err(), "{result:?}");
    let sent = posts(&server, before);
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(!sent[0].0, "the one POST is the write");
    assert!(server.object(&jobs(), Some(NAMESPACE), &name).is_none());
}

// covers UP-161: a cluster that answers the POST with a Job other than the one sent (a mutating
// webhook changing its image) is told as altered, not as created.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_job_the_cluster_altered_is_an_altered_outcome() {
    let server = plain_server().await;
    let core = Core::start_with(&server, None, Settings::default()).await;
    let review = review(&core, &server).await;
    let (name, mut answer, ..) = reviewed_job(&review);
    answer["metadata"]["uid"] = json!("uid-job");
    answer["metadata"]["resourceVersion"] = json!("901");
    answer["spec"]["template"]["spec"]["containers"][0]["image"] = json!("busybox:patched");
    server.inject(
        Fault::body(&answer.to_string())
            .on(&jobs())
            .verb(Verb::Other)
            .times(1),
    );
    let outcome = core.handle.run_write(review.into_intent()).await.unwrap();
    assert!(
        matches!(&outcome.stored, Stored::Altered(why) if why.contains("its containers")
            && why.contains(&name)),
        "{:?}",
        outcome.stored
    );
    assert_eq!(outcome.uid.as_deref(), Some("uid-job"));
}

// covers UP-161: a CronJob a GitOps controller manages warns that a Suspend will likely be
// reverted, but not a trigger, which changes nothing of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_trigger_of_a_managed_cron_job_has_no_revert_warning() {
    let server = server_with(json!({"argocd.argoproj.io/instance": "batch-apps"}), false).await;
    let core = Core::start_with(&server, None, Settings::default()).await;
    let suspend = core
        .handle
        .review_write(
            target(&server),
            WriteProposal::Suspend(SuspendChange::Suspend),
        )
        .await
        .unwrap();
    assert!(
        matches!(suspend.warnings(), [WriteWarning::LikelyReverted(_)]),
        "{:?}",
        suspend.warnings()
    );
    let trigger = review(&core, &server).await;
    assert!(trigger.warnings().is_empty(), "{:?}", trigger.warnings());
}

// covers UP-161: neither a trigger's review nor the intent it makes prints the template: an
// environment value of the CronJob's Job template stays out of any `Debug` output.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_trigger_review_never_prints_the_template() {
    let server = plain_server().await;
    let mut cron_job = live(&server);
    cron_job["spec"]["jobTemplate"]["spec"]["template"]["spec"]["containers"][0]["env"] =
        json!([{"name": "TOKEN", "value": "SENTINEL-hunter2"}]);
    server.set_object(&cron_jobs(), cron_job);
    let core = Core::start_with(&server, None, Settings::default()).await;
    let review = review(&core, &server).await;
    let printed = format!("{review:?}");
    assert!(!printed.contains("SENTINEL"), "{printed}");
    let intent = review.into_intent();
    let printed = format!("{intent:?}");
    assert!(!printed.contains("SENTINEL"), "{printed}");
}

// covers UP-161, UP-54: a cluster locked after the confirmation, while the run's recheck read is
// on its way, refuses the trigger at its next request: the Job is never sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lock_just_before_the_post_sends_no_job() {
    let server = plain_server().await;
    let settings = Settings {
        protect_local_clusters: true,
        ..Settings::default()
    };
    let core = Core::start_with(&server, None, settings).await;
    core.handle.unlock(CONTEXT, &server.url());
    let review = review(&core, &server).await;
    let (name, ..) = reviewed_job(&review);
    let before = server.writes().len();
    let (fault, hold) = Fault::hold();
    server.inject(fault.on(&cron_jobs()).verb(Verb::Get).named(NAME).times(1));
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
    assert!(posts(&server, before).is_empty(), "no Job was sent");
    assert!(server.object(&jobs(), Some(NAMESPACE), &name).is_none());
}
