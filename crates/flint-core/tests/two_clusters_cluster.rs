//! Two clusters in one running set, against the dev cluster, through the public `CoreHandle` API
//! (UP-82, UP-78). Ignored by default; run with `--include-ignored` and `FLINT_TEST_KUBECONFIG`
//! pointing at the throwaway kind cluster (`scripts/dev-cluster.sh`).
//!
//! CI creates one kind cluster, so the second cluster is a second context of the same API server
//! (`support::two_context_kubeconfig`). Core treats each context as its own cluster: its own
//! connection, discovery and watches, so the set and the warm switch below do not depend on the
//! two contexts reaching different servers. A real second cluster would add only what the fake
//! API servers already cover (differing kinds and versions, an unreachable member).
//!
//! The test creates its objects in a namespace prefixed `two-test-` and deletes it again, also
//! when the test fails.

use std::time::Duration;

use flint_core::handle::{Command, Event, MemberStatus};
use flint_core::{KindId, KindSnapshot, Settings, Subscription, SyncState, WatchMode};
use k8s_openapi::api::core::v1::ConfigMap;
use kube::Client;
use kube::api::{Api, PostParams};
use serde_json::json;

mod support;

use support::{
    Core, client, create_namespace, delete_namespace, init_logging, test_kubeconfig,
    two_context_kubeconfig, unique_name,
};

const WAIT: Duration = Duration::from_secs(60);

async fn until(sub: &mut Subscription, done: impl Fn(&KindSnapshot) -> bool) {
    let found = tokio::time::timeout(WAIT, async {
        loop {
            if done(&sub.latest()) {
                return;
            }
            assert!(sub.changed().await, "core stopped");
        }
    })
    .await;
    found.unwrap_or_else(|_| panic!("snapshot condition not reached: {:?}", sub.peek().state));
}

/// Whether the list is synced and has a ConfigMap `name` in `namespace`.
fn has(snap: &KindSnapshot, namespace: &str, name: &str) -> bool {
    snap.state == SyncState::Synced
        && snap
            .rows
            .iter()
            .any(|r| &*r.name == name && r.namespace.as_deref() == Some(namespace))
}

async fn config_map(kube: &Client, namespace: &str, name: &str) {
    let maps: Api<ConfigMap> = Api::namespaced(kube.clone(), namespace);
    let map = serde_json::from_value(json!({"metadata": {"name": name}, "data": {"k": "v"}}));
    // A hung request must fail the test, so the namespace is still deleted.
    tokio::time::timeout(
        Duration::from_secs(30),
        maps.create(&PostParams::default(), &map.unwrap()),
    )
    .await
    .expect("the ConfigMap request answered in time")
    .unwrap();
}

// covers UP-82, UP-78
#[tokio::test]
#[ignore = "needs the dev cluster: set FLINT_TEST_KUBECONFIG and pass --include-ignored"]
async fn up_82_two_kind_clusters() {
    init_logging();
    let kube = client(&test_kubeconfig()).await;
    let ns = unique_name("two-test");
    create_namespace(&kube, &ns).await;
    let body = tokio::spawn(two_clusters_in_a_set(kube.clone(), ns.clone())).await;
    delete_namespace(&kube, &ns).await;
    if let Err(e) = body {
        std::panic::resume_unwind(e.into_panic());
    }
}

async fn two_clusters_in_a_set(kube: Client, ns: String) {
    config_map(&kube, &ns, "one").await;
    let kc_dir = tempfile::tempdir().unwrap();
    let (path, first, second) = two_context_kubeconfig(kc_dir.path(), None);
    let dir = tempfile::tempdir().unwrap();
    let config_dir = dir.path().join("config");
    std::fs::create_dir_all(&config_dir).unwrap();
    let settings = Settings {
        watch_mode: WatchMode::OnView,
        ..Default::default()
    };
    let core = Core::start(path, config_dir, settings);
    core.wait_for(10, |e| matches!(e, Event::ClustersChanged(_)).then_some(()))
        .await;

    let maps = KindId::new("", "configmaps");
    let mut in_first = core.handle.subscribe(&first, &maps);
    let mut in_second = core.handle.subscribe(&second, &maps);
    core.handle.send(Command::Activate(first.clone()));
    core.handle
        .send(Command::SetRunningSet(vec![first.clone(), second.clone()]));

    // Both members list the object, each through its own connection.
    until(&mut in_first, |s| has(s, &ns, "one")).await;
    until(&mut in_second, |s| has(s, &ns, "one")).await;
    let members = core.handle.running_set().await;
    assert_eq!(
        members.len(),
        2,
        "both contexts are in the set: {members:?}"
    );
    assert!(
        members.iter().all(|m| m.status == MemberStatus::Live),
        "{members:?}"
    );

    // A change reaches both lists while they are watched.
    config_map(&kube, &ns, "two").await;
    until(&mut in_first, |s| has(s, &ns, "two")).await;
    until(&mut in_second, |s| has(s, &ns, "two")).await;

    // Selecting the other cluster keeps the first one warm: it still sees a change made after
    // the switch, with no new subscription.
    core.handle.send(Command::Activate(second.clone()));
    // Only once the switch has happened: a change made before it would reach both feeds with the
    // first one still active, so the test would pass if the activation were ignored.
    core.wait_for(10, |e| {
        matches!(&e, Event::ActiveChanged(Some(c)) if *c == second).then_some(())
    })
    .await;
    config_map(&kube, &ns, "three").await;
    until(&mut in_second, |s| has(s, &ns, "three")).await;
    until(&mut in_first, |s| has(s, &ns, "three")).await;
    let members = core.handle.running_set().await;
    assert!(
        members.iter().all(|m| m.status == MemberStatus::Live),
        "{members:?}"
    );
}
