//! Following a single cluster's write until its rollout is done, stuck or failed (#1073),
//! against the fake API server: `CoreHandle::rollout_follow` stamped before the write, then
//! `RolloutFollow::follow` after it. Following only reads.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use flint_core::handle::Command;
use flint_core::rollout_follow::{RolloutEnd, RolloutFailure, RolloutFollow};
use flint_core::write::{WriteIntent, WriteOutcome, WriteProposal};
use flint_core::{ConnectionIdentity, Settings};
use flint_e2e::fake_api::{CONTEXT, FakeApiServer, Options, Rollouts, Verb};
use serde_json::{Value, json};

#[allow(dead_code)]
mod core_support;

use core_support::{Core, EDITED, WAIT, deployments, write_target};

/// The controller's words for a rollout past its progress deadline.
const STALLED: &str = "ReplicaSet \"edit-me-1\" has timed out progressing.";

/// A Deployment of 2 replicas, at generation 1, whose rollout has finished.
fn workload() -> Value {
    json!({
        "apiVersion": "apps/v1",
        "kind": "Deployment",
        "metadata": {
            "name": EDITED, "namespace": "demo", "uid": "uid-edit", "resourceVersion": "100",
            "generation": 1,
        },
        "spec": {"replicas": 2, "template": {"metadata": {}}},
        "status": {"observedGeneration": 1, "replicas": 2, "updatedReplicas": 2,
                   "readyReplicas": 2, "availableReplicas": 2},
    })
}

/// A connected core on a server where a rollout a write starts goes on until the test ends it.
async fn start() -> (FakeApiServer, Core) {
    let server = FakeApiServer::start_with(Options {
        rollouts: Rollouts::Started,
        ..Options::default()
    })
    .await
    .unwrap();
    server.set_object(&deployments(), workload());
    let core = Core::start_with(&server, Some("demo"), Settings::default()).await;
    (server, core)
}

fn proposals() -> [WriteProposal; 3] {
    [
        WriteProposal::Scale { to: 3 },
        WriteProposal::RolloutRestart,
        WriteProposal::ApplyYaml {
            yaml: format!(
                "apiVersion: apps/v1\nkind: Deployment\nmetadata:\n  name: {EDITED}\n  \
                 namespace: demo\nspec:\n  replicas: 4\n  template:\n    \
                 metadata:\n      labels:\n        changed: \"yes\"\n"
            ),
        },
    ]
}

async fn connection(core: &Core) -> ConnectionIdentity {
    core.handle
        .connection_identities()
        .await
        .get(CONTEXT)
        .cloned()
        .expect("the context is connected")
}

/// Reviews `proposal`, stamps its follow and runs it, as a confirmation does.
async fn write(core: &Core, server: &FakeApiServer, proposal: WriteProposal) -> Written {
    let review = core
        .handle
        .review_write(write_target(server), proposal)
        .await
        .expect("the review");
    let intent: WriteIntent = review.into_intent();
    let connection = connection(core).await;
    let follow = core
        .handle
        .rollout_follow(&intent, Some(connection))
        .expect("a workload's change has a rollout to follow");
    let outcome = core.handle.run_write(intent).await.expect("the write");
    Written { follow, outcome }
}

struct Written {
    follow: RolloutFollow,
    outcome: WriteOutcome,
}

/// Where a follow said its rollout stood, in order.
type Heard = Arc<Mutex<Vec<String>>>;

/// Starts following `written`, with what it hears.
fn follow(written: Written) -> (tokio::task::JoinHandle<RolloutEnd>, Heard) {
    let heard: Heard = Arc::default();
    let told = heard.clone();
    let following = written.follow.follow(&written.outcome, move |at| {
        told.lock().unwrap().push(at.to_owned())
    });
    (tokio::spawn(following), heard)
}

/// Waits until the follow has said where the rollout stands at least once.
async fn until_heard(heard: &Heard) {
    tokio::time::timeout(WAIT, async {
        while heard.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the follow says where the rollout stands");
}

/// Writes that reached the server and were stored, not dry runs.
fn real_writes(server: &FakeApiServer) -> usize {
    server.writes().iter().filter(|w| !w.is_dry_run()).count()
}

/// Every request for the edited object itself.
fn reads_of_object(server: &FakeApiServer) -> usize {
    server
        .requests()
        .iter()
        .filter(|r| r.verb == Verb::Get && r.path.ends_with(&format!("/deployments/{EDITED}")))
        .count()
}

// covers #1073: a scale, a restart and an applied manifest on one cluster are followed until
// their rollout finishes, telling where it stands meanwhile, and nothing more is written.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rollout_that_completes_is_followed_to_the_end() {
    for proposal in proposals() {
        let (server, core) = start().await;
        let written = write(&core, &server, proposal.clone()).await;
        let (following, heard) = follow(written);
        until_heard(&heard).await;
        assert!(!following.is_finished(), "{proposal:?}: still rolling out");

        server.finish_rollout(&deployments(), Some("demo"), EDITED);
        let end = tokio::time::timeout(WAIT, following)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(end, RolloutEnd::RolledOut, "{proposal:?}");
        assert!(
            heard
                .lock()
                .unwrap()
                .iter()
                .any(|at| at == "the controller has not seen the change yet"),
            "{proposal:?}: {heard:?}"
        );
        assert_eq!(real_writes(&server), 1, "{proposal:?}: the write alone");
    }
}

// covers #1073: a rollout the controller gives up on is reported failed, in its own words.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rollout_that_fails_is_reported_with_the_controllers_reason() {
    for proposal in proposals() {
        let (server, core) = start().await;
        let (following, heard) = follow(write(&core, &server, proposal.clone()).await);
        until_heard(&heard).await;

        server.fail_rollout(&deployments(), Some("demo"), EDITED, STALLED);
        let end = tokio::time::timeout(WAIT, following)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            end,
            RolloutEnd::Failed(RolloutFailure::Failed(STALLED.to_owned())),
            "{proposal:?}"
        );
        assert_eq!(real_writes(&server), 1, "{proposal:?}: never written again");
    }
}

// covers #1073: a rollout that does not finish within the follow's time is stuck, and the write
// is not tried again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rollout_that_stalls_is_stuck_after_the_timeout() {
    let (server, core) = start().await;
    let timeout = Duration::from_millis(1500);
    let mut written = write(&core, &server, WriteProposal::Scale { to: 3 }).await;
    written.follow = written.follow.with_timeout(timeout);
    let (following, _) = follow(written);

    let end = tokio::time::timeout(WAIT, following)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(end, RolloutEnd::Failed(RolloutFailure::TimedOut(timeout)));
    assert_eq!(real_writes(&server), 1);
}

// covers #1073: a delete has no rollout to follow.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_delete_has_nothing_to_follow() {
    let (server, core) = start().await;
    let review = core
        .handle
        .review_write(write_target(&server), WriteProposal::Delete)
        .await
        .expect("the review");
    let intent = review.into_intent();
    assert!(core.handle.rollout_follow(&intent, None).is_none());
}

// covers #1073: a disconnect while a rollout is followed stops the follow without another read
// of the object, and nothing is written.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_disconnect_stops_the_follow() {
    let (server, core) = start().await;
    let (following, heard) = follow(write(&core, &server, WriteProposal::RolloutRestart).await);
    until_heard(&heard).await;

    core.handle.send(Command::DisconnectCluster(CONTEXT.into()));
    let end = tokio::time::timeout(WAIT, following)
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(end, RolloutEnd::Failed(RolloutFailure::Unread(_))),
        "{end:?}"
    );
    let reads = reads_of_object(&server);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(reads_of_object(&server), reads, "no read after it stopped");
    assert_eq!(real_writes(&server), 1);
}

// covers #1073: dropping a follow (its window closed) stops its reads.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropping_a_follow_stops_its_reads() {
    let (server, core) = start().await;
    let (following, heard) = follow(write(&core, &server, WriteProposal::Scale { to: 3 }).await);
    until_heard(&heard).await;
    following.abort();
    let _ = following.await;
    // A read already sent may still arrive.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let reads = reads_of_object(&server);
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(
        reads_of_object(&server),
        reads,
        "no read after it was dropped"
    );
    assert_eq!(real_writes(&server), 1);
}
