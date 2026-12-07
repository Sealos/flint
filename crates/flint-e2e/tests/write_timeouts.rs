//! A write the API server never answers (#1169), against the fake API server: Secret edit,
//! create, scale, rollout restart, delete and a drain's eviction. Each gives up at the promised
//! limit, says the change may or may not have applied, and is sent once: never retried.
//!
//! The server holds the write and answers nothing, so each test takes the limit in real time.

use std::time::{Duration, Instant};

use flint_core::KindId;
use flint_core::Settings;
use flint_core::write::{
    BlockedReason, PodName, WriteError, WriteOutcome, WriteProposal, WriteReview, WriteTarget,
};
use flint_e2e::fake_api::{CONTEXT, FakeApiServer, FakePod, Fault, Gvr, Options, Verb};
use serde_json::{Value, json};

#[allow(dead_code, reason = "this binary uses only the started core")]
mod core_support;

use core_support::{Core, EDITED, deployments, editable, write_target};

/// How long one request of a write may take, written out: comparing with the core's own constant
/// would pass at any value.
const LIMIT: Duration = Duration::from_secs(30);
/// How far from [`LIMIT`] giving up may land: the timer starts as the request is sent, a moment
/// before the server holds it, and a loaded machine schedules late.
const SLACK: Duration = Duration::from_secs(3);
const NODE: &str = "worker-1";
const DEPLOYMENT_PATH: &str = "/apis/apps/v1/namespaces/demo/deployments/edit-me";

/// Runs `review` with the first write `narrow` picks out held on the server, never answered.
/// Returns what the run reported, once it has checked the run gave up at [`LIMIT`] after the
/// write was held, within [`SLACK`].
async fn run_unanswered(
    core: &Core,
    server: &FakeApiServer,
    review: WriteReview,
    narrow: impl FnOnce(Fault) -> Fault,
) -> Result<WriteOutcome, WriteError> {
    let (fault, hold) = Fault::hold();
    server.inject(narrow(fault).times(1));
    let handle = core.handle.clone();
    let mut run = tokio::spawn(async move { handle.run_write(review.into_intent()).await });
    tokio::select! {
        () = hold.reached() => {}
        ended = &mut run => panic!("the run ended before its write: {ended:?}"),
    }
    // Timed from when the server holds the write: the reads before it are not part of the limit.
    let held = Instant::now();
    let result = tokio::time::timeout(LIMIT * 2, &mut run)
        .await
        .expect("the write is bounded by its timeout")
        .unwrap();
    let took = held.elapsed();
    assert!(
        took >= LIMIT - SLACK && took <= LIMIT + SLACK,
        "gave up {took:?} after the write was held, not at {LIMIT:?}"
    );
    drop(hold);
    result
}

/// The result is unknown: neither success nor a refusal, and it says the change may have applied.
fn assert_unknown(why: &str) {
    assert_eq!(
        why,
        "the API server did not answer within 30 s; the change may or may not have applied"
    );
}

fn assert_failed_unknown(result: Result<WriteOutcome, WriteError>) {
    match result {
        Err(WriteError::Failed(why)) => assert_unknown(&why),
        other => panic!("an unknown outcome, not {other:?}"),
    }
}

/// The writes that are not dry runs, as (method, path).
fn real_writes(server: &FakeApiServer) -> Vec<(String, String)> {
    server
        .writes()
        .iter()
        .filter(|w| !w.is_dry_run())
        .map(|w| (w.method.to_string(), w.path.clone()))
        .collect()
}

fn sent_once(server: &FakeApiServer, method: &str, path: &str) {
    assert_eq!(
        real_writes(server),
        [(method.to_owned(), path.to_owned())],
        "one write, never retried"
    );
}

async fn deployment_server() -> (FakeApiServer, Core) {
    let server = FakeApiServer::start().await.unwrap();
    server.set_object(&deployments(), editable("5000", json!({})));
    let core = Core::start_with(&server, Some("demo"), Settings::default()).await;
    (server, core)
}

async fn reviewed(core: &Core, target: WriteTarget, proposal: WriteProposal) -> WriteReview {
    core.handle
        .review_write(target, proposal)
        .await
        .expect("the review")
}

fn deployment_write(fault: Fault) -> Fault {
    fault.on(&deployments()).verb(Verb::Other).named(EDITED)
}

// covers UP-53: a scale the server never answers is reported as unknown, sent once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unanswered_scale_is_unknown_and_not_retried() {
    let (server, core) = deployment_server().await;
    let review = reviewed(&core, write_target(&server), WriteProposal::Scale { to: 4 }).await;
    let result = run_unanswered(&core, &server, review, deployment_write).await;
    assert_failed_unknown(result);
    sent_once(&server, "PATCH", &format!("{DEPLOYMENT_PATH}/scale"));
}

// covers UP-53: a rollout restart the server never answers is reported as unknown, sent once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unanswered_restart_is_unknown_and_not_retried() {
    let (server, core) = deployment_server().await;
    let mut object = editable("5000", json!({}));
    object["spec"]["template"] = json!({"metadata": {"labels": {"app": "web"}}});
    server.set_object(&deployments(), object);
    let review = reviewed(&core, write_target(&server), WriteProposal::RolloutRestart).await;
    let result = run_unanswered(&core, &server, review, deployment_write).await;
    assert_failed_unknown(result);
    sent_once(&server, "PATCH", DEPLOYMENT_PATH);
}

// covers UP-53: a delete the server never answers is reported as unknown, sent once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unanswered_delete_is_unknown_and_not_retried() {
    let (server, core) = deployment_server().await;
    let review = reviewed(&core, write_target(&server), WriteProposal::Delete).await;
    let result = run_unanswered(&core, &server, review, deployment_write).await;
    assert_failed_unknown(result);
    sent_once(&server, "DELETE", DEPLOYMENT_PATH);
}

// covers UP-101: a create the server never answers is reported as unknown, sent once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unanswered_create_is_unknown_and_not_retried() {
    let server = FakeApiServer::start_with(Options {
        accept_creates: true,
        ..Options::default()
    })
    .await
    .unwrap();
    let core = Core::start_with(&server, Some("demo"), Settings::default()).await;
    let manifest = WriteProposal::ApplyManifest {
        yaml: format!(
            "apiVersion: apps/v1\nkind: Deployment\nmetadata:\n  name: {EDITED}\n  \
             namespace: demo\nspec:\n  replicas: 1\n"
        ),
    };
    let review = reviewed(&core, write_target(&server), manifest).await;
    let result = run_unanswered(&core, &server, review, |fault| {
        fault.on(&deployments()).verb(Verb::Other)
    })
    .await;
    assert_failed_unknown(result);
    sent_once(&server, "POST", "/apis/apps/v1/namespaces/demo/deployments");
    assert_eq!(
        server.writes().len(),
        2,
        "the review's dry run and the write"
    );
}

// covers UP-52: a Secret edit the server never answers is reported as unknown, sent once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unanswered_secret_edit_is_unknown_and_not_retried() {
    let server = FakeApiServer::start().await.unwrap();
    let secrets = Gvr::core("secrets");
    server.set_object(
        &secrets,
        json!({
            "apiVersion": "v1", "kind": "Secret",
            "metadata": {"name": "db", "namespace": "demo", "uid": "uid-db",
                         "resourceVersion": "5000"},
            "type": "Opaque",
            "data": {"password": "b2xk"},
        }),
    );
    let core = Core::start_with(&server, Some("demo"), Settings::default()).await;
    // Bound to the Secret as stored: the fake server gives it a resourceVersion of its own.
    let stored = server
        .object(&secrets, Some("demo"), "db")
        .expect("the Secret");
    let version = stored["metadata"]["resourceVersion"]
        .as_str()
        .unwrap()
        .to_owned();
    let target = WriteTarget {
        cluster: CONTEXT.into(),
        server: Some(server.url()),
        kind: KindId::new("", "secrets"),
        namespace: Some("demo".to_owned()),
        name: "db".to_owned(),
        uid: Some("uid-db".to_owned()),
        resource_version: Some(version),
    };
    let edit = WriteProposal::ApplyYaml {
        yaml: "apiVersion: v1\nkind: Secret\nmetadata:\n  name: db\n  namespace: demo\n\
               type: Opaque\ndata:\n  password: bmV3\n"
            .to_owned(),
    };
    let review = reviewed(&core, target, edit).await;
    let result = run_unanswered(&core, &server, review, |fault| {
        fault.on(&secrets).verb(Verb::Other).named("db")
    })
    .await;
    assert_failed_unknown(result);
    sent_once(&server, "PATCH", "/api/v1/namespaces/demo/secrets/db");
}

fn pod_on_node(name: &str) -> Value {
    json!({
        "apiVersion": "v1",
        "kind": "Pod",
        "metadata": {
            "name": name, "namespace": "demo", "uid": format!("uid-{name}"),
            "resourceVersion": "5002", "creationTimestamp": "2026-01-01T00:00:00Z",
            "labels": {},
            "ownerReferences": [{"apiVersion": "apps/v1", "kind": "ReplicaSet", "name": "owner",
                                 "uid": "uid-owner", "controller": true}],
        },
        "spec": {"nodeName": NODE, "containers": [{"name": "c", "image": "busybox:1.37.0"}]},
        "status": {"phase": "Running"},
    })
}

// covers UP-53: a drain's eviction the server never answers reports that pod as unknown, is sent
// once, and the drain goes on to the next pod.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unanswered_eviction_is_unknown_and_not_retried() {
    let server = FakeApiServer::start().await.unwrap();
    server.set_object(
        &Gvr::core("nodes"),
        json!({"apiVersion": "v1", "kind": "Node",
               "metadata": {"name": NODE, "uid": "uid-node", "resourceVersion": "5001"},
               "spec": {}}),
    );
    for name in ["pod-a", "pod-b"] {
        server.add_pod(FakePod::from_json(pod_on_node(name)));
    }
    let core = Core::start_with(&server, Some("demo"), Settings::default()).await;
    let node = WriteTarget {
        cluster: CONTEXT.into(),
        server: Some(server.url()),
        kind: KindId::new("", "nodes"),
        namespace: None,
        name: NODE.to_owned(),
        uid: None,
        resource_version: None,
    };
    let drain = WriteProposal::Drain {
        delete_emptydir_data: false,
        force: false,
    };
    let review = reviewed(&core, node, drain).await;
    let outcome = run_unanswered(&core, &server, review, |fault| {
        fault
            .on(&Gvr::core("pods"))
            .verb(Verb::Other)
            .named("pod-a")
            .subresource("eviction")
    })
    .await
    .expect("a drain reports per pod");
    let report = outcome.drain.expect("a drain report");
    let pod = |name: &str| PodName {
        namespace: "demo".to_owned(),
        name: name.to_owned(),
    };
    let [(blocked, BlockedReason::Failed(why))] = report.blocked.as_slice() else {
        panic!("pod-a blocked as unknown: {report:?}");
    };
    assert_eq!(*blocked, pod("pod-a"));
    assert_unknown(why);
    assert_eq!(report.evicted, [pod("pod-b")], "the drain went on");
    let evictions: Vec<String> = real_writes(&server)
        .into_iter()
        .filter(|(method, path)| method == "POST" && path.ends_with("/eviction"))
        .map(|(_, path)| path)
        .collect();
    assert_eq!(
        evictions,
        [
            "/api/v1/namespaces/demo/pods/pod-a/eviction",
            "/api/v1/namespaces/demo/pods/pod-b/eviction",
        ],
        "one eviction per pod, the unanswered one never retried"
    );
}
