//! Following a single cluster's write until its rollout is done, stuck or failed (#1073),
//! against the fake API server: `CoreHandle::rollout_follow` stamped before the write, then
//! `RolloutFollow::follow` after it. Following only reads.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use flint_core::KindId;
use flint_core::handle::Command;
use flint_core::rollout_follow::{RolloutEnd, RolloutFailure, RolloutFollow};
use flint_core::write::{WriteError, WriteIntent, WriteOutcome, WriteProposal, WriteTarget};
use flint_core::{ConnectionIdentity, Settings};
use flint_e2e::fake_api::{CONTEXT, FakeApiServer, Fault, Gvr, Options, Rollouts, Verb};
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

/// A manifest of the edited Deployment with `spec` as YAML lines under `spec:`.
fn manifest(spec: &str) -> WriteProposal {
    WriteProposal::ApplyYaml {
        yaml: format!(
            "apiVersion: apps/v1\nkind: Deployment\nmetadata:\n  name: {EDITED}\n  \
             namespace: demo\n  labels:\n    team: web\nspec:\n{spec}"
        ),
    }
}

const SAME_SPEC: &str = "  replicas: 2\n  template:\n    metadata: {}\n";

// covers #1073: an apply that changes only metadata, and a scale to the count it already has,
// start no follow: an earlier rollout's failure is not theirs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_that_rolls_nothing_out_is_not_followed() {
    let (server, core) = start().await;
    for proposal in [manifest(SAME_SPEC), WriteProposal::Scale { to: 2 }] {
        // A review may refuse a scale to the same count; then there is nothing to follow either.
        let Ok(review) = core
            .handle
            .review_write(write_target(&server), proposal.clone())
            .await
        else {
            continue;
        };
        let intent = review.into_intent();
        assert!(
            core.handle.rollout_follow(&intent, None).is_none(),
            "{proposal:?}"
        );
    }
    // A change of the replica count alone is followed.
    let review = core
        .handle
        .review_write(
            write_target(&server),
            manifest("  replicas: 3\n  template:\n    metadata: {}\n"),
        )
        .await
        .expect("the review");
    assert!(
        core.handle
            .rollout_follow(&review.into_intent(), None)
            .is_some()
    );
}

// covers #1073: a new pod template applied to a paused Deployment is held, never reported as
// rolled out: its pods keep the old template until it is resumed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_template_applied_to_a_paused_deployment_is_not_rolled_out() {
    let (server, core) = start().await;
    let mut paused = workload();
    paused["spec"]["paused"] = json!(true);
    server.set_object(&deployments(), paused);
    let changed = manifest(
        "  paused: true\n  replicas: 2\n  template:\n    metadata:\n      labels:\n        \
         image: two\n",
    );
    let (following, heard) = follow(write(&core, &server, changed).await);
    until_heard(&heard).await;
    // The controller sees the change and reports every replica available: on the old template.
    server.finish_rollout(&deployments(), Some("demo"), EDITED);
    let end = tokio::time::timeout(WAIT, following)
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(&end, RolloutEnd::Held(why) if why.contains("paused")),
        "{end:?}"
    );
    assert_eq!(real_writes(&server), 1);
}

fn stateful_sets() -> Gvr {
    Gvr::new("apps", "v1", "statefulsets")
}

// covers #1073: a new pod template applied to a StatefulSet updated OnDelete is held: its pods
// change only when deleted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_template_applied_to_an_on_delete_stateful_set_is_not_rolled_out() {
    let (server, core) = start().await;
    server.set_object(
        &stateful_sets(),
        json!({
            "apiVersion": "apps/v1",
            "kind": "StatefulSet",
            "metadata": {"name": "db", "namespace": "demo", "uid": "uid-db",
                         "resourceVersion": "200", "generation": 1},
            "spec": {"replicas": 1, "serviceName": "db", "selector": {},
                     "updateStrategy": {"type": "OnDelete"}, "template": {"metadata": {}}},
            "status": {"observedGeneration": 1, "replicas": 1, "readyReplicas": 1,
                       "availableReplicas": 1, "currentRevision": "r1", "updateRevision": "r1"},
        }),
    );
    let target = WriteTarget {
        kind: KindId::new("apps", "statefulsets"),
        name: "db".to_owned(),
        ..write_target(&server)
    };
    let yaml = "apiVersion: apps/v1\nkind: StatefulSet\nmetadata:\n  name: db\n  namespace: \
                demo\nspec:\n  replicas: 1\n  serviceName: db\n  selector: {}\n  \
                updateStrategy:\n    type: OnDelete\n  template:\n    metadata:\n      \
                labels:\n        image: two\n";
    let review = core
        .handle
        .review_write(
            target,
            WriteProposal::ApplyYaml {
                yaml: yaml.to_owned(),
            },
        )
        .await
        .expect("the review");
    let intent = review.into_intent();
    let follow = core
        .handle
        .rollout_follow(&intent, Some(connection(&core).await))
        .expect("a template change is followed");
    let outcome = core.handle.run_write(intent).await.expect("the write");
    let end = tokio::time::timeout(WAIT, follow.follow(&outcome, |_| {}))
        .await
        .unwrap();
    assert!(
        matches!(&end, RolloutEnd::Held(why) if why.contains("OnDelete")),
        "{end:?}"
    );
    assert_eq!(real_writes(&server), 1);
}

// covers #1073: a context whose definition changes while its rollout is followed (the core now
// holds another connection for it, with no disconnect) stops the follow.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_follow_stops_when_the_core_holds_another_connection() {
    let (server, core) = start().await;
    let (following, heard) = follow(write(&core, &server, WriteProposal::Scale { to: 3 }).await);
    until_heard(&heard).await;
    let before = connection(&core).await;
    // The same server under another namespace: another definition of the context.
    server
        .write_kubeconfig(&core.dir.path().join("kubeconfig"), Some("other"))
        .unwrap();
    tokio::time::timeout(WAIT, async {
        while core.handle.reload_kubeconfig().await.is_err() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the kubeconfig reloads");
    let after = core.handle.connection_identity_of(CONTEXT).await;
    assert_ne!(after.as_ref(), Some(&before), "another connection");

    let end = tokio::time::timeout(WAIT, following)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        end,
        RolloutEnd::Failed(RolloutFailure::Unread(WriteError::ConnectionChanged))
    );
    assert_eq!(real_writes(&server), 1);
}

// covers #1073: a read sent before a disconnect and answered after it is discarded: the rollout
// it shows finished is not reported, since the connection it was read on is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_read_that_outlives_its_connection_is_discarded() {
    let (server, core) = start().await;
    let (following, heard) = follow(write(&core, &server, WriteProposal::Scale { to: 3 }).await);
    until_heard(&heard).await;
    server.inject(
        Fault::delay(Duration::from_secs(2))
            .on(&deployments())
            .verb(Verb::Get)
            .named(EDITED)
            .times(1),
    );
    // Finished once the held read is answered.
    server.finish_rollout(&deployments(), Some("demo"), EDITED);
    tokio::time::timeout(WAIT, async {
        while server.requests_in_flight() == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the next read is held");
    core.handle.send(Command::DisconnectCluster(CONTEXT.into()));

    let end = tokio::time::timeout(WAIT, following)
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(end, RolloutEnd::Failed(RolloutFailure::Unread(_))),
        "{end:?}"
    );
    assert_eq!(real_writes(&server), 1);
}
