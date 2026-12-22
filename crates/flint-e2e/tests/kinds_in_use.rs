//! Which kinds are in use (ADR-0019), read from the watches against the fake API server: a slow
//! first list leaves a kind unknown, a reconnect keeps what is known, a first object shows its
//! kind at once, and none of it sends a request of its own.

use std::time::Duration;

use flint_core::handle::Command;
use flint_core::{
    ClusterDiscovery, KindId, KindUse, NavEntry, Settings, SyncState, UseTracker, WatchMode,
};
use flint_e2e::fake_api::{CONTEXT, FakeApiServer, Fault, Gvr, RequestRecord, Verb, WatchStep};

#[allow(dead_code)]
mod core_support;

use core_support::{Core, WAIT};

fn pods() -> Gvr {
    Gvr::new("", "v1", "pods")
}

fn pod_kind() -> KindId {
    KindId::new("", "pods")
}

/// A core on `server` in watch mode All, with the discovery's entries.
async fn all_mode_core(server: &FakeApiServer) -> (Core, Vec<NavEntry>) {
    let core = Core::start_with(server, Some("demo"), Settings::default()).await;
    let discovery: std::sync::Arc<ClusterDiscovery> =
        core.handle.discovery(CONTEXT).await.expect("discovery");
    core.handle.send(Command::SetWatchMode {
        cluster: None,
        mode: Some(WatchMode::All),
    });
    let entries = discovery
        .navigation
        .sections
        .iter()
        .flat_map(|s| s.entries.iter().cloned())
        .collect();
    (core, entries)
}

fn read(core: &Core, tracker: &mut UseTracker, entries: &[NavEntry]) {
    let states = core.handle.sync_states(CONTEXT);
    let counts = core.handle.object_counts(CONTEXT);
    tracker.update(entries.iter(), &states, &counts);
}

/// Reads until `ready` holds of the tracker.
async fn until(
    core: &Core,
    tracker: &mut UseTracker,
    entries: &[NavEntry],
    what: &str,
    ready: impl Fn(&UseTracker) -> bool,
) {
    let waited = tokio::time::timeout(WAIT, async {
        loop {
            read(core, tracker, entries);
            if ready(tracker) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(waited.is_ok(), "timed out waiting for {what}");
}

fn lists_and_watches(server: &FakeApiServer) -> usize {
    server
        .requests()
        .iter()
        .filter(|r| matches!(r.verb, Verb::List | Verb::Watch))
        .count()
}

// covers UP-57: a kind whose first list is slow stays unknown, then settles from its objects.
#[tokio::test]
async fn a_slow_first_list_leaves_the_kind_unknown_until_it_finishes() {
    let server = FakeApiServer::start().await.unwrap();
    let (fault, hold) = Fault::hold();
    // The kind's first list streams as a watch; the core's own reads of pods are lists.
    let either = fault.on(&pods()).verb(Verb::List).verb(Verb::Watch);
    server.inject(either);
    let (core, entries) = all_mode_core(&server).await;
    let mut tracker = UseTracker::default();

    tokio::time::timeout(WAIT, async {
        let streams = |r: &RequestRecord| {
            r.is_about(&pods()) && r.verb == Verb::Watch && r.parsed_query().send_initial_events
        };
        while !server.arrivals().iter().any(streams) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        hold.reached().await;
    })
    .await
    .expect("the pods list starts");
    // The other kinds settle meanwhile; pods does not, and so is not folded.
    until(
        &core,
        &mut tracker,
        &entries,
        "other kinds to settle",
        |t| {
            entries
                .iter()
                .filter(|e| e.id != pod_kind())
                .any(|e| t.get(&e.id) != KindUse::Unknown)
        },
    )
    .await;
    assert_eq!(tracker.get(&pod_kind()), KindUse::Unknown);
    assert!(
        !core
            .handle
            .sync_states(CONTEXT)
            .iter()
            .any(|(k, s)| *k == pod_kind() && *s == SyncState::Synced),
        "pods has not listed"
    );

    hold.release();
    until(&core, &mut tracker, &entries, "pods to settle", |t| {
        t.get(&pod_kind()) != KindUse::Unknown
    })
    .await;
    assert_eq!(
        tracker.get(&pod_kind()),
        if server.rows(&pods()).is_empty() {
            KindUse::NotInUse
        } else {
            KindUse::InUse
        }
    );
}

// covers UP-57: a reconnecting watch changes nothing in the tree, a kind's first object makes it
// appear, and one that came and went between two reads still does.
#[tokio::test]
async fn a_reconnect_keeps_usage_and_the_first_object_shows_its_kind() {
    let server = FakeApiServer::start().await.unwrap();
    let (core, entries) = all_mode_core(&server).await;
    let mut tracker = UseTracker::default();
    until(&core, &mut tracker, &entries, "every kind to settle", |t| {
        entries
            .iter()
            .filter(|e| e.watched_in_all_mode())
            .all(|e| t.get(&e.id) != KindUse::Unknown)
    })
    .await;
    let used: Vec<KindId> = entries
        .iter()
        .filter(|e| tracker.get(&e.id) == KindUse::InUse)
        .map(|e| e.id.clone())
        .collect();
    let empty: Vec<KindId> = entries
        .iter()
        .filter(|e| e.watched_in_all_mode() && tracker.get(&e.id) == KindUse::NotInUse)
        .map(|e| e.id.clone())
        .collect();
    assert!(used.contains(&pod_kind()), "the fixtures have pods");
    assert!(!empty.is_empty(), "and kinds with no objects");

    // Break every watch: the kinds relist, and nothing pops in or out meanwhile.
    server.send_watch(&pods(), WatchStep::End);
    for _ in 0..25 {
        read(&core, &mut tracker, &entries);
        for id in &used {
            assert_eq!(tracker.get(id), KindUse::InUse, "{id} left the tree");
        }
        for id in &empty {
            assert_ne!(tracker.get(id), KindUse::Unknown, "{id} came back");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // An empty kind gains its first object, then loses it before the next read: it still shows.
    let rc = server.gvr("replicationcontrollers");
    assert!(server.rows(&rc).is_empty());
    let rc_kind = KindId::new("", "replicationcontrollers");
    assert_eq!(tracker.get(&rc_kind), KindUse::NotInUse);
    server.wait_for_watches(&rc, 1, WAIT).await.unwrap();
    let row = server.new_row(&rc, Some("demo"), "web", &[]);
    server.send_watch(&rc, WatchStep::Added(row.clone()));
    server.send_watch(&rc, WatchStep::Deleted(row));
    until(&core, &mut tracker, &entries, "the first object", |t| {
        t.get(&rc_kind) == KindUse::InUse
    })
    .await;
}

// covers UP-57: reading what the tree needs sends nothing to the cluster.
#[tokio::test]
async fn reading_the_usage_sends_no_list_or_watch_request() {
    let server = FakeApiServer::start().await.unwrap();
    let (core, entries) = all_mode_core(&server).await;
    let mut tracker = UseTracker::default();
    until(&core, &mut tracker, &entries, "every kind to settle", |t| {
        entries
            .iter()
            .filter(|e| e.watched_in_all_mode())
            .all(|e| t.get(&e.id) != KindUse::Unknown)
    })
    .await;
    // Let the last watches open, then count.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let before = lists_and_watches(&server);
    // No await in between: the reads are the only thing that runs.
    for _ in 0..2000 {
        read(&core, &mut tracker, &entries);
    }
    assert_eq!(lists_and_watches(&server), before, "no request was sent");
}
