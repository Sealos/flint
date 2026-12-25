//! flint-core against the fake API server: discovery, Table lists and watches, the relist after
//! a 410, 403s, log sessions on streaming logs through pod churn, and exec sessions over the
//! fake's WebSocket. No cluster needed; these run in plain `cargo test`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use flint_core::WriteRefusal;
use flint_core::exec::BracketedPaste;
use flint_core::handle::{Command, Event};
use flint_core::read::{self, ListQuery};
use flint_core::write::{
    WriteAction, WriteError, WriteOutcome, WriteReview, WriteTarget, WriteWarning,
};
use flint_core::{
    ExecFailureKind, ExecRequest, ExecSession, ExecSnapshot, ExecState, Freshness, KindId,
    KindSnapshot, LogOptions, LogRange, LogSession, LogSnapshot, LogState, LogTarget, PodSet,
    Settings, SlotBinding, Subscription, SyncState, TerminalSize, WorkloadKind, WorkloadTarget,
    cluster, table,
};
use flint_e2e::fake_api::{
    CONTEXT, ContainerLog, ExecEnd, FakeApiServer, FakePod, Fault, Gvr, Options, REMOTE_CONTEXT,
    RequestRecord, TtySize, Verb, WatchStep,
};

mod core_support;

use core_support::{
    Core, EDITED, WAIT, deployments, editable, reload_connected, three_replicas, write_target,
};

impl Core {
    async fn start(server: &FakeApiServer, namespace: Option<&str>) -> Core {
        Core::start_with(server, namespace, Settings::default()).await
    }

    fn subscribe(&self, kind: &KindId) -> Subscription {
        self.handle.subscribe(CONTEXT, kind)
    }
}

async fn until(
    sub: &mut Subscription,
    what: &str,
    pred: impl Fn(&KindSnapshot) -> bool,
) -> Arc<KindSnapshot> {
    tokio::time::timeout(WAIT, async {
        loop {
            let snap = sub.latest();
            if pred(&snap) {
                return snap;
            }
            assert!(sub.changed().await, "core stopped");
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{what}: never reached, last state {:?}", sub.peek().state))
}

fn names(snap: &KindSnapshot, namespace: &str) -> Vec<String> {
    snap.rows
        .iter()
        .filter(|r| r.namespace.as_deref() == Some(namespace))
        .map(|r| r.name.to_string())
        .collect()
}

fn configmaps() -> (Gvr, KindId) {
    (Gvr::core("configmaps"), KindId::new("", "configmaps"))
}

fn kubeconfig_of(server: &FakeApiServer, dir: &Path) -> flint_core::kubeconfig::LoadedKubeconfig {
    let path = dir.join("kubeconfig");
    server.write_kubeconfig(&path, None).unwrap();
    flint_core::kubeconfig::load(&[path])
}

// covers UP-03
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connects_and_discovers_every_recorded_kind() {
    let server = FakeApiServer::start().await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let loaded = kubeconfig_of(&server, dir.path());
    let (client, version) = cluster::connect_and_check(&loaded.merged, CONTEXT, WAIT)
        .await
        .unwrap();
    assert_eq!(version.git_version, server.fixtures().version["gitVersion"]);
    let found = read::discover_kinds(&client).await.unwrap();
    assert!(
        found.skipped_groups.is_empty(),
        "{:?}",
        found.skipped_groups
    );
    let kinds = found.kinds;
    let find = |group: &str, plural: &str| {
        kinds
            .iter()
            .find(|k| k.group() == group && k.plural() == plural)
            .unwrap_or_else(|| panic!("{group}/{plural} not discovered"))
    };
    assert!(find("", "pods").is_watchable() && find("", "pods").namespaced);
    assert!(find("apps", "deployments").is_listable());
    assert!(!find("", "nodes").namespaced);
    let metrics = find("metrics.k8s.io", "pods");
    assert!(metrics.is_listable() && !metrics.is_watchable());
    // Every recorded Table belongs to a discovered kind at its preferred version.
    for gvr in server.fixtures().tables.keys() {
        let kind = find(&gvr.group, &gvr.resource);
        assert_eq!(kind.resource.version, gvr.version, "{gvr}");
    }

    // The same through the core, as the app connects. Short names come from the recorded
    // aggregated discovery, so what users type resolves.
    let core = Core::start(&server, None).await;
    let discovery = core.handle.discovery(CONTEXT).await.expect("discovery");
    assert!(discovery.kind(&KindId::pods()).is_some());
    assert!(!discovery.navigation.sections.is_empty());
    let deploy = discovery.resolve("deploy").unwrap();
    assert_eq!((deploy.group(), deploy.plural()), ("apps", "deployments"));
    assert_eq!(discovery.resolve("po").unwrap().plural(), "pods");
    assert_eq!(
        discovery.resolve("gdg").unwrap().group(),
        "fixtures.flint.dev"
    );
    assert_eq!(
        discovery.nav_entry("deploy").unwrap().id,
        KindId::new("apps", "deployments")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discovery_falls_back_per_group_only_when_aggregated_is_unsupported() {
    let server = FakeApiServer::start().await.unwrap();
    let client = server.client().await.unwrap();
    let discovery_requests = |server: &FakeApiServer| {
        server
            .requests()
            .into_iter()
            .filter(|r| r.verb == Verb::Discovery)
            .count()
    };
    // A server error is not "unsupported": discovery fails, no fallback.
    server.inject(Fault::status(500).verb(Verb::Discovery).times(1));
    let err = read::discover_kinds(&client).await.unwrap_err();
    assert_eq!(err.to_string(), "InternalError: injected fault: 500");
    assert_eq!(discovery_requests(&server), 1);

    // A 404 for aggregated discovery means "unsupported": the per-group fallback runs. The fake
    // server records no legacy discovery, so that fails too, but it was reached.
    server.inject(Fault::status(404).verb(Verb::Discovery).times(1));
    assert!(read::discover_kinds(&client).await.is_err());
    let after: Vec<_> = server
        .requests()
        .into_iter()
        .filter(|r| r.verb == Verb::Discovery)
        .skip(1)
        .collect();
    assert!(after.len() >= 2, "{after:?}");
    assert!(after[1..].iter().all(|r| r.status == Some(404)));

    // Without faults aggregated discovery works again.
    assert!(
        !read::discover_kinds(&client)
            .await
            .unwrap()
            .kinds
            .is_empty()
    );
}

// covers UP-20, UP-23
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lists_tables_with_columns_and_pages() {
    let server = FakeApiServer::start().await.unwrap();
    let client = server.client().await.unwrap();
    let kinds = read::discover_kinds(&client).await.unwrap().kinds;
    let kind = |plural: &str| kinds.iter().find(|k| k.plural() == plural).unwrap();

    let deployments = table::list_table(
        &client,
        kind("deployments"),
        &ListQuery {
            namespace: Some("demo".into()),
            ..ListQuery::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(deployments.format, flint_core::ListFormat::Table);
    let columns: Vec<&str> = deployments.columns.iter().map(|c| &*c.name).collect();
    assert!(
        columns.contains(&"Ready") && columns.contains(&"Up-to-date"),
        "{columns:?}"
    );
    let mut names: Vec<&str> = deployments.rows.iter().map(|r| &*r.name).collect();
    names.sort_unstable();
    assert_eq!(names, ["podinfo", "web"]);
    assert!(
        deployments
            .rows
            .iter()
            .all(|r| !r.uid.is_empty() && r.created.is_some())
    );

    let total = server.rows(&Gvr::core("pods")).len();
    let first = table::list_table(
        &client,
        kind("pods"),
        &ListQuery {
            limit: Some(2),
            ..ListQuery::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(first.rows.len(), 2);
    assert!(first.more);
    let rest = table::list_table(
        &client,
        kind("pods"),
        &ListQuery {
            continue_token: first.continue_token.clone(),
            ..ListQuery::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(first.rows.len() + rest.rows.len(), total);

    // The detail view: the object and the events about it, matched by uid.
    let core = Core::start(&server, None).await;
    let detail = core
        .handle
        .fetch_object(
            CONTEXT,
            &KindId::new("apps", "deployments"),
            Some("demo"),
            "web",
        )
        .await
        .unwrap();
    assert_eq!(detail.object["kind"], "Deployment");
    assert!(detail.managed_fields.is_some());
    assert!(
        !detail.events.is_empty(),
        "the recorded events about demo/web are found"
    );
}

// covers #1455: the events about an object are read again without the object, so one that did not
// change it is found; a refusal is an error, never no events.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn events_about_an_object_are_read_on_their_own() {
    let server = FakeApiServer::start().await.unwrap();
    let core = Core::start(&server, None).await;
    let web = server
        .object(&server.gvr("deployments"), Some("demo"), "web")
        .unwrap();
    let uid = web["metadata"]["uid"].as_str().unwrap().to_owned();
    let gets = || {
        let of = |r: &&RequestRecord| r.path.ends_with("/deployments/web");
        server.requests().iter().filter(of).count()
    };
    let gets_before = gets();
    let read = || core.handle.fetch_object_events(CONTEXT, Some("demo"), &uid);
    let before = read().await.unwrap().events.len();
    assert!(before > 0, "the recorded events about demo/web");
    server.set_object(
        &server.gvr("events"),
        serde_json::json!({
            "apiVersion": "v1", "kind": "Event",
            "metadata": {"name": "web.new", "namespace": "demo", "uid": "uid-new"},
            "involvedObject": {"kind": "Deployment", "name": "web", "namespace": "demo",
                               "uid": uid},
            "type": "Warning", "reason": "New", "message": "new",
            "lastTimestamp": "2099-01-01T00:00:00Z",
        }),
    );
    let after = read().await.unwrap();
    assert_eq!(after.events.len(), before + 1);
    assert_eq!(
        after.events[0].reason.as_deref(),
        Some("New"),
        "newest first"
    );
    assert_eq!(gets(), gets_before, "the object is not read again");

    server.inject(
        Fault::forbidden()
            .on(&Gvr::core("events"))
            .in_namespace("demo")
            .verb(Verb::List),
    );
    assert!(read().await.unwrap_err().contains("forbidden"));
}

// covers #449: a pinned read is the object's GET alone, and one whose pin no longer holds sends
// nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pinned_read_is_one_get_and_a_changed_pin_sends_nothing() {
    const OBJECT: &str = "/apis/apps/v1/namespaces/demo/deployments/web";
    let server = FakeApiServer::start().await.unwrap();
    let core = Core::start(&server, None).await;
    let events = core.handle.events();
    core.handle.send(Command::ReloadKubeconfig);
    let pin = tokio::time::timeout(WAIT, async {
        loop {
            if let Event::ClustersChanged(snapshot) = events.recv().await.expect("core running")
                && let Some(cluster) = snapshot.clusters.iter().find(|c| c.info.name == CONTEXT)
            {
                break cluster.read_pin();
            }
        }
    })
    .await
    .expect("the cluster list");
    let kind = KindId::new("apps", "deployments");
    let count = |wanted: &dyn Fn(&RequestRecord) -> bool| {
        server.requests().iter().filter(|r| wanted(r)).count()
    };
    // A detail's Events read names the object it is about. Problem detection runs in On view too
    // (#715), and its feed lists Warning events across the cluster: that is not a detail's read.
    let is_events = |r: &RequestRecord| {
        r.path.ends_with("/events")
            && r.parsed_query()
                .field_selector
                .is_some_and(|fields| fields.contains("involvedObject."))
    };
    let is_object = |r: &RequestRecord| r.path == OBJECT;
    let events_before = count(&is_events);

    let detail = core
        .handle
        .fetch_pinned_object(CONTEXT, &pin, &kind, Some("demo"), "web")
        .await
        .unwrap();
    assert_eq!(detail.object["kind"], "Deployment");
    assert!(detail.events.is_empty());
    assert_eq!(count(&is_object), 1);
    assert_eq!(count(&is_events), events_before, "no follow-up Events read");

    let moved = flint_core::handle::ReadPin {
        definition: pin.definition + 1,
        server: pin.server.clone(),
    };
    let refused = core
        .handle
        .fetch_pinned_object(CONTEXT, &moved, &kind, Some("demo"), "web")
        .await
        .unwrap_err();
    assert!(refused.contains("changed"), "{refused}");
    assert_eq!(count(&is_object), 1, "a changed pin sends no request");
}

// covers UP-20
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_lists_follow_watch_events() {
    let server = FakeApiServer::start().await.unwrap();
    let core = Core::start(&server, None).await;
    let (gvr, kind) = configmaps();
    let recorded = names_of(&server, &gvr, "demo");
    let mut sub = core.subscribe(&kind);
    let synced = until(&mut sub, "synced", |s| s.state == SyncState::Synced).await;
    assert_eq!(sorted(names(&synced, "demo")), recorded);
    // The initial sync was a streaming list that stays open as the watch.
    server.wait_for_watches(&gvr, 1, WAIT).await.unwrap();

    let data = server.column(&gvr, "Data").unwrap();
    let fresh = server.new_row(&gvr, Some("demo"), "fresh", &[("Data", "1")]);
    assert_eq!(server.send_watch(&gvr, WatchStep::Added(fresh.clone())), 1);
    until(&mut sub, "added", |s| {
        names(s, "demo").contains(&"fresh".to_owned())
    })
    .await;

    server.send_watch(&gvr, WatchStep::Modified(fresh.clone().with_cell(data, 3)));
    until(&mut sub, "modified", |s| {
        // The core's columns may differ from the server's (it adds Namespace).
        let shown = s.columns.iter().position(|c| &*c.name == "Data");
        s.rows
            .iter()
            .any(|r| &*r.name == "fresh" && shown.is_some_and(|i| r.cell_text(i, 0) == "3"))
    })
    .await;

    server.send_watch(&gvr, WatchStep::Bookmark);
    server.send_watch(&gvr, WatchStep::Deleted(fresh));
    let gone = until(&mut sub, "deleted", |s| {
        !names(s, "demo").contains(&"fresh".to_owned())
    })
    .await;
    assert_eq!(gone.state, SyncState::Synced);
    assert_eq!(sorted(names(&gone, "demo")), recorded);
    assert_eq!(
        server.open_watches(&gvr),
        1,
        "bookmarks and events never broke the watch"
    );
}

/// The Ready cell's facts of the row named `name`.
fn ready_of(snap: &KindSnapshot, name: &str) -> Option<flint_core::ReplicaFacts> {
    let at = snap
        .columns
        .iter()
        .position(|c| c.role == flint_core::ColumnRole::Ready)?;
    let row = snap.rows.iter().find(|r| &*r.name == name)?;
    match row.cells.get(at)? {
        flint_core::Cell::Replicas(facts) => Some((**facts).clone()),
        _ => None,
    }
}

// covers UP-58: Deployments are listed with their full objects, so the Ready column shows a
// rollout and a stuck rollout live, and the server's own counts stay as Wide columns.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ready_follows_a_deployment_through_a_rollout() {
    use flint_core::{Health, Rollout};

    let server = FakeApiServer::start().await.unwrap();
    let gvr = deployments();
    let kind = KindId::new("apps", "deployments");
    server.finish_rollout(&gvr, Some("demo"), "web");
    let core = Core::start(&server, None).await;
    let mut sub = core.subscribe(&kind);
    let synced = until(&mut sub, "synced", |s| s.state == SyncState::Synced).await;

    // One Ready of Flint's, before the server's raw counts, which only Wide shows.
    let shown: Vec<_> = synced
        .columns
        .iter()
        .map(|c| (&*c.name, c.role, c.priority))
        .collect();
    let ready_at = shown
        .iter()
        .position(|c| c.1 == flint_core::ColumnRole::Ready)
        .unwrap_or_else(|| panic!("no Ready column in {shown:?}"));
    assert_eq!(shown[ready_at].2, 0, "{shown:?}");
    for raw in ["Ready", "Up-to-date", "Available"] {
        let column = shown
            .iter()
            .find(|c| c.0 == raw && c.1 != flint_core::ColumnRole::Ready);
        assert!(column.is_some_and(|c| c.2 >= 1), "{raw} in {shown:?}");
    }
    let web = ready_of(&synced, "web").expect("web has a Ready cell");
    assert_eq!(web.health(), Health::Green);
    assert_eq!(web.rollout(), Rollout::None);
    assert_eq!(web.text(), "2/2");

    // A scale starts a rollout: the new generation is not observed, one pod is updated.
    let mut object = server.object(&gvr, Some("demo"), "web").unwrap();
    object["spec"]["replicas"] = 3.into();
    object["metadata"]["generation"] = 5.into();
    object["status"] = serde_json::json!({
        "observedGeneration": 4, "replicas": 3, "updatedReplicas": 1,
        "readyReplicas": 2, "availableReplicas": 2,
    });
    server.set_object(&gvr, object);
    let row = server.row(&gvr, Some("demo"), "web").unwrap();
    server.send_watch(&gvr, WatchStep::Modified(row.clone()));
    let rolling = until(&mut sub, "rolling out", |s| {
        ready_of(s, "web").is_some_and(|f| f.rollout() == Rollout::RollingOut)
    })
    .await;
    let facts = ready_of(&rolling, "web").unwrap();
    assert_eq!(facts.health(), Health::Amber);
    assert_eq!(facts.text(), "2/3 \u{21bb} rolling out");

    // The controller gives up: red, with its message on hover.
    server.fail_rollout(&gvr, Some("demo"), "web", "ReplicaSet web-2 has timed out");
    server.send_watch(&gvr, WatchStep::Modified(row));
    let stuck = until(&mut sub, "stuck", |s| {
        ready_of(s, "web").is_some_and(|f| f.rollout() == Rollout::Stuck)
    })
    .await;
    let facts = ready_of(&stuck, "web").unwrap();
    assert_eq!(facts.health(), Health::Red);
    assert!(facts.details().contains("timed out"), "{}", facts.details());

    // Deployments ask for whole objects, nothing else here does.
    let lists = |server: &FakeApiServer, gvr: &Gvr| -> Vec<String> {
        server
            .requests()
            .into_iter()
            .filter(|r| {
                r.is_about(gvr)
                    && matches!(r.verb, Verb::List | Verb::Watch)
                    && r.accept.contains("as=Table")
            })
            .map(|r| r.query)
            .collect()
    };
    let asked = lists(&server, &gvr);
    assert!(!asked.is_empty());
    assert!(
        asked.iter().all(|q| q.contains("includeObject=Object")),
        "{asked:?}"
    );
}

fn names_of(server: &FakeApiServer, gvr: &Gvr, namespace: &str) -> Vec<String> {
    sorted(
        server
            .rows(gvr)
            .iter()
            .filter(|r| r.namespace() == Some(namespace))
            .map(|r| r.name().to_owned())
            .collect(),
    )
}

fn sorted(mut v: Vec<String>) -> Vec<String> {
    v.sort();
    v
}

/// A 410 inside the watch makes the core list again: a change it missed shows up.
async fn relists_after_expiry(streaming_lists: bool) {
    let server = FakeApiServer::start_with(Options {
        streaming_lists,
        ..Options::default()
    })
    .await
    .unwrap();
    let core = Core::start(&server, None).await;
    let (gvr, kind) = configmaps();
    let mut sub = core.subscribe(&kind);
    let synced = until(&mut sub, "synced", |s| s.state == SyncState::Synced).await;
    let victim = names(&synced, "demo")
        .into_iter()
        .next()
        .expect("a demo configmap");
    server.wait_for_watches(&gvr, 1, WAIT).await.unwrap();
    let syncs_before = initial_syncs(&server, &gvr);

    // Missed while the watch was down: only a new list can show it.
    assert!(server.remove_row(&gvr, Some("demo"), &victim));
    server.send_watch(&gvr, WatchStep::Expired);
    until(&mut sub, "relisted", |s| {
        s.state == SyncState::Synced && !names(s, "demo").contains(&victim)
    })
    .await;
    assert_eq!(initial_syncs(&server, &gvr), syncs_before + 1);
    server.wait_for_watches(&gvr, 1, WAIT).await.unwrap();
}

/// Lists, or streaming lists, of `gvr` so far.
fn initial_syncs(server: &FakeApiServer, gvr: &Gvr) -> usize {
    server
        .requests()
        .iter()
        .filter(|r| r.is_about(gvr) && r.status == Some(200))
        // The problem feed reads Helm's ConfigMaps on its own, at its own time.
        .filter(|r| !r.is_problem_feed_helm_read())
        .filter(|r| r.verb == Verb::List || r.parsed_query().send_initial_events)
        .count()
}

// covers UP-27
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn relists_after_a_410_with_list_and_watch() {
    relists_after_expiry(false).await;
}

// covers UP-27
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn relists_after_a_410_with_streaming_lists() {
    relists_after_expiry(true).await;
}

// covers UP-27
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dropped_watch_reconnects() {
    let server = FakeApiServer::start().await.unwrap();
    let core = Core::start(&server, None).await;
    let (gvr, kind) = configmaps();
    let mut sub = core.subscribe(&kind);
    until(&mut sub, "synced", |s| s.state == SyncState::Synced).await;
    server.wait_for_watches(&gvr, 1, WAIT).await.unwrap();
    // Holds the reconnect long enough for this test to see a snapshot of it on a busy machine
    // (they come every 100 ms).
    server.inject(Fault::delay(Duration::from_secs(2)).on(&gvr).times(1));
    server.send_watch(&gvr, WatchStep::Drop);
    let stale = until(&mut sub, "reconnecting", |s| {
        matches!(s.state, SyncState::Reconnecting { .. })
    })
    .await;
    assert!(!stale.rows.is_empty(), "rows are kept while reconnecting");
    until(&mut sub, "synced again", |s| s.state == SyncState::Synced).await;
    server.wait_for_watches(&gvr, 1, WAIT).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn forbidden_lists_fail_or_fall_back_to_the_default_namespace() {
    let server = FakeApiServer::start().await.unwrap();
    let secrets = Gvr::core("secrets");
    let nodes = Gvr::core("nodes");
    for gvr in [&secrets, &nodes] {
        server.inject(
            Fault::forbidden()
                .on(gvr)
                .verb(Verb::List)
                .verb(Verb::Watch)
                .cluster_wide(),
        );
    }

    // A one-shot list reports the refusal.
    let client = server.client().await.unwrap();
    let kinds = read::discover_kinds(&client).await.unwrap().kinds;
    let node_kind = kinds.iter().find(|k| k.plural() == "nodes").unwrap();
    let err = table::list_table(&client, node_kind, &ListQuery::default())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("forbidden"), "{err}");

    let core = Core::start(&server, Some("demo")).await;
    // Both at once, so their retries overlap.
    let mut node_sub = core.subscribe(&KindId::new("", "nodes"));
    let mut secret_sub = core.subscribe(&KindId::new("", "secrets"));
    // A cluster-scoped kind cannot fall back: the list fails and says why.
    let failed = until(&mut node_sub, "nodes failed", |s| {
        matches!(s.state, SyncState::Failed { .. })
    })
    .await;
    let SyncState::Failed { error, .. } = &failed.state else {
        unreachable!()
    };
    assert!(error.contains("forbidden"), "{error}");

    // A namespaced kind is listed in the context's namespace instead.
    let limited = until(&mut secret_sub, "secrets in demo", |s| {
        s.state == SyncState::Synced && s.limited_to.is_some()
    })
    .await;
    assert_eq!(limited.limited_to.as_ref().unwrap().listed, ["demo"]);
    assert_eq!(
        sorted(names(&limited, "demo")),
        names_of(&server, &secrets, "demo")
    );
    assert!(
        limited
            .rows
            .iter()
            .all(|r| r.namespace.as_deref() == Some("demo"))
    );
}

// covers UP-22
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn custom_resources_show_their_printer_columns() {
    let server = FakeApiServer::start().await.unwrap();
    let client = server.client().await.unwrap();
    let kinds = read::discover_kinds(&client).await.unwrap().kinds;
    let gadgets = kinds
        .iter()
        .find(|k| k.group() == "fixtures.flint.dev" && k.plural() == "gadgets")
        .expect("the fixture CRD is discovered");
    let page = table::list_table(&client, gadgets, &ListQuery::default())
        .await
        .unwrap();
    let columns: Vec<&str> = page.columns.iter().map(|c| &*c.name).collect();
    assert!(
        columns.contains(&"Size") && columns.contains(&"Color"),
        "{columns:?}"
    );
    let size = page
        .columns
        .iter()
        .position(|c| &*c.name == "Size")
        .unwrap();
    let gadget = page.rows.iter().find(|r| &*r.name == "gadget-1").unwrap();
    assert_eq!(gadget.cell_text(size, 0), "3");
}

async fn until_log(
    session: &mut LogSession,
    what: &str,
    pred: impl Fn(&LogSnapshot) -> bool,
) -> Arc<LogSnapshot> {
    tokio::time::timeout(WAIT, async {
        loop {
            let snap = session.latest();
            if pred(&snap) {
                return snap;
            }
            assert!(session.changed().await, "log session stopped");
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "{what}: never reached, last state {:?}",
            session.peek().state
        )
    })
}

/// The texts of a snapshot's lines, prefixed with `pod/container` in a workload session.
fn log_texts(snap: &LogSnapshot) -> Vec<String> {
    snap.lines
        .iter()
        .map(|(_, line)| match &line.source {
            Some(source) => format!("{} {}", source.label(), line.text),
            None => line.text.to_string(),
        })
        .collect()
}

// covers UP-40
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pod_log_streams_resumes_without_repeats_and_ends_with_its_pod() {
    let server = FakeApiServer::start().await.unwrap();
    let core = Core::start(&server, Some("demo")).await;
    server.add_pod(FakePod::new("demo", "talker", &["app"]).label("app", "talker"));
    let log = ContainerLog::new("demo", "talker");
    let target = LogTarget {
        namespace: "demo".into(),
        pod: "talker".into(),
        container: None,
    };
    let mut session = core
        .handle
        .open_logs(CONTEXT, target, LogOptions::default());
    until_log(&mut session, "streaming", |s| {
        s.state == LogState::Streaming
    })
    .await;
    server.wait_for_log_streams(1, WAIT).await.unwrap();
    server.append_log(&log, "one\ntwo\n");
    until_log(&mut session, "two lines", |s| {
        log_texts(s) == ["one", "two"]
    })
    .await;

    // The connection breaks: Flint reconnects from the last timestamp it showed, and the lines
    // of that second the server sends again are not shown twice.
    assert_eq!(server.drop_log_streams(&log), 1);
    until_log(&mut session, "reconnecting", |s| {
        matches!(s.state, LogState::Reconnecting { .. })
    })
    .await;
    server.wait_for_log_streams(1, WAIT).await.unwrap();
    server.append_log(&log, "three\n");
    until_log(&mut session, "three lines", |s| {
        log_texts(s) == ["one", "two", "three"]
    })
    .await;
    let requests = server.log_requests();
    assert_eq!(requests.len(), 2, "{requests:?}");
    let resume = requests[1].parsed_query();
    assert!(resume.since_time.is_some() && resume.tail_lines.is_none() && resume.follow);
    assert!(resume.timestamps);

    // The pod is deleted as kubectl deletes it: it turns Terminating, its container stops and
    // the stream ends while the pod still exists (Succeeded), then it goes. The container's
    // last line reaches the log after the followed stream ended, while Flint looks the pod up
    // (held back here): only the last read (no follow) can catch it.
    server.inject(
        Fault::delay(Duration::from_millis(300))
            .on(&Gvr::core("pods"))
            .verb(Verb::Get)
            .named("talker")
            .times(1),
    );
    server.delete_pod("demo", "talker");
    assert_eq!(server.append_log(&log, "four\n"), 0, "no stream follows it");
    let ended = until_log(&mut session, "ended", |s| {
        matches!(s.state, LogState::Ended { .. })
    })
    .await;
    // The pod still exists when its stream ends, but it is being deleted: the session says so,
    // as an ordinary end rather than an error.
    assert_eq!(
        ended.state,
        LogState::Ended {
            hop: Default::default(),
            error: None,
            pod_deleted: true,
        }
    );
    assert_eq!(log_texts(&ended), ["one", "two", "three", "four"]);
    // Flint read the stopped container to its end once more (no follow), without repeats.
    let last = server.log_requests().pop().unwrap();
    assert!(!last.parsed_query().follow && last.parsed_query().since_time.is_some());
    server.finish_delete("demo", "talker");
}

// covers UP-40: a log tab's range goes to the API server as `tailLines` or `sinceSeconds`, one at
// a time (with the buffer's size as the tail otherwise), and the lines read are the range's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_log_range_is_asked_for_with_tail_lines_or_since_seconds() {
    let server = FakeApiServer::start().await.unwrap();
    let core = Core::start(&server, Some("demo")).await;
    server.add_pod(FakePod::new("demo", "talker", &["app"]).label("app", "talker"));
    let log = ContainerLog::new("demo", "talker");
    let now = std::time::SystemTime::now();
    let ago = |seconds| now - Duration::from_secs(seconds);
    server.append_log_at(&log, ago(2 * 3600), "old\n");
    server.append_log_at(&log, ago(1800), "middle\n");
    server.append_log_at(&log, ago(10), "new\n");
    let target = LogTarget {
        namespace: "demo".into(),
        pod: "talker".into(),
        container: None,
    };
    // (range, tailLines when it is not the buffer's size, sinceSeconds, the lines it reads)
    let cases = [
        (LogRange::Buffer, None, None, vec!["old", "middle", "new"]),
        (LogRange::Tail(2), Some(2), None, vec!["middle", "new"]),
        (LogRange::Last(300), None, Some(300), vec!["new"]),
        (
            LogRange::Last(3600),
            None,
            Some(3600),
            vec!["middle", "new"],
        ),
        (
            LogRange::Last(86_400),
            None,
            Some(86_400),
            vec!["old", "middle", "new"],
        ),
    ];
    let mut buffer_size = None;
    for (range, tail, since, lines) in cases {
        let before = server.log_requests().len();
        let mut session =
            core.handle
                .open_logs(CONTEXT, target.clone(), range.apply(LogOptions::default()));
        until_log(&mut session, "the range's lines", |s| {
            log_texts(s) == lines && s.state == LogState::Streaming
        })
        .await;
        let requests = server.log_requests();
        let query = requests[before].parsed_query();
        let buffer = *buffer_size.get_or_insert(query.tail_lines.expect("the buffer's size"));
        assert_eq!(
            (query.tail_lines, query.since_seconds, query.since_time),
            (Some(tail.unwrap_or(buffer)), since, None),
            "{range:?}"
        );
        assert!(query.follow, "{range:?}");
    }
}

// covers UP-40
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_terminating_pod_keeps_its_log_until_its_container_stops() {
    let server = FakeApiServer::start().await.unwrap();
    let core = Core::start(&server, Some("demo")).await;
    server.add_pod(FakePod::new("demo", "slow", &["app"]).label("app", "slow"));
    let log = ContainerLog::new("demo", "slow");
    let target = LogTarget {
        namespace: "demo".into(),
        pod: "slow".into(),
        container: None,
    };
    let mut session = core
        .handle
        .open_logs(CONTEXT, target, LogOptions::default());
    until_log(&mut session, "streaming", |s| {
        s.state == LogState::Streaming
    })
    .await;
    server.wait_for_log_streams(1, WAIT).await.unwrap();

    // Terminating, with a long grace period: the container still runs and logs its shutdown.
    server.begin_delete_pod("demo", "slow");
    server.append_log(&log, "draining\n");
    until_log(&mut session, "the first shutdown line", |s| {
        log_texts(s) == ["draining"]
    })
    .await;
    // The followed stream ends cleanly while the container still runs (an API server restart,
    // a proxy's idle timeout): Flint reconnects instead of ending the session.
    assert_eq!(server.end_log_streams(&log), 1);
    server.wait_for_log_streams(1, WAIT).await.unwrap();
    server.append_log(&log, "closing connections\n");
    until_log(&mut session, "a shutdown line after the reconnect", |s| {
        log_texts(s) == ["draining", "closing connections"]
    })
    .await;

    // The container stops: now the session ends, saying why.
    server.finish_shutdown("demo", "slow");
    let ended = until_log(&mut session, "ended", |s| {
        matches!(s.state, LogState::Ended { .. })
    })
    .await;
    assert_eq!(
        ended.state,
        LogState::Ended {
            hop: Default::default(),
            error: None,
            pod_deleted: true,
        }
    );
    assert_eq!(log_texts(&ended), ["draining", "closing connections"]);
    server.finish_delete("demo", "slow");
}

// covers UP-40
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pod_gone_before_its_status_caught_up_ends_as_deleted() {
    let server = FakeApiServer::start().await.unwrap();
    let core = Core::start(&server, Some("demo")).await;
    server.add_pod(FakePod::new("demo", "lagging", &["app"]).label("app", "lagging"));
    let log = ContainerLog::new("demo", "lagging");
    let target = LogTarget {
        namespace: "demo".into(),
        pod: "lagging".into(),
        container: None,
    };
    let mut session = core
        .handle
        .open_logs(CONTEXT, target, LogOptions::default());
    until_log(&mut session, "streaming", |s| {
        s.state == LogState::Streaming
    })
    .await;
    server.wait_for_log_streams(1, WAIT).await.unwrap();
    server.append_log(&log, "bye\n");
    until_log(&mut session, "the line", |s| log_texts(s) == ["bye"]).await;

    // The kubelet ends the stream before the pod's status shows the container stopped: Flint
    // looks, finds it Terminating but running, and waits to reconnect. Meanwhile the pod goes.
    server.begin_delete_pod("demo", "lagging");
    assert_eq!(server.end_log_streams(&log), 1);
    server
        .wait_for_request(WAIT, |r| {
            r.path == "/api/v1/namespaces/demo/pods/lagging" && r.status == Some(200)
        })
        .await
        .unwrap();
    server.finish_delete("demo", "lagging");

    // The reopen finds no pod: it was deleted, which is no error.
    let ended = until_log(&mut session, "ended", |s| {
        matches!(s.state, LogState::Ended { .. })
    })
    .await;
    assert_eq!(
        ended.state,
        LogState::Ended {
            hop: Default::default(),
            error: None,
            pod_deleted: true,
        }
    );
    assert_eq!(log_texts(&ended), ["bye"]);
}

// covers UP-45
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workload_log_outlives_a_deleted_pod() {
    let server = FakeApiServer::start().await.unwrap();
    let core = Core::start(&server, Some("demo")).await;
    let (a, b) = ("web-69c6f74b8b-qv4xv", "web-69c6f74b8b-x4gss");
    let target = WorkloadTarget {
        namespace: "demo".into(),
        pods: PodSet::Workload {
            kind: WorkloadKind::Deployment,
            name: "web".into(),
        },
        container: None,
    };
    let mut session = core
        .handle
        .open_logs(CONTEXT, target, LogOptions::default());
    until_log(&mut session, "two pods", |s| {
        s.pods.as_ref().is_some_and(|p| p.live() == 2)
    })
    .await;
    server.wait_for_log_streams(2, WAIT).await.unwrap();

    // One pod is deleted gracefully: its stream ends quietly, the session reads on.
    server.delete_pod("demo", b);
    server.finish_delete("demo", b);
    until_log(&mut session, "one pod left", |s| {
        s.pods
            .as_ref()
            .is_some_and(|p| p.pods == 1 && p.live() == 1 && p.failed() == 0)
    })
    .await;
    server.append_log(&ContainerLog::new("demo", a), "still here\n");
    let line = format!("{a}/nginx still here");
    let snap = until_log(&mut session, "the other pod's line", |s| {
        log_texts(s).contains(&line)
    })
    .await;
    assert_eq!(snap.state, LogState::Streaming);
}

// covers UP-42
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropping_a_live_pod_session_closes_its_stream() {
    let server = FakeApiServer::start().await.unwrap();
    let core = Core::start(&server, Some("demo")).await;
    let target = LogTarget {
        namespace: "demo".into(),
        pod: "web-69c6f74b8b-qv4xv".into(),
        container: None,
    };
    let mut session = core
        .handle
        .open_logs(CONTEXT, target, LogOptions::default());
    until_log(&mut session, "streaming", |s| {
        s.state == LogState::Streaming
    })
    .await;
    server.wait_for_log_streams(1, WAIT).await.unwrap();
    // The pod keeps running; only closing the session can close the stream.
    drop(session);
    server.wait_for_log_streams(0, WAIT).await.unwrap();
    assert!(server.pod("demo", "web-69c6f74b8b-qv4xv").is_some());
}

// covers UP-45
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workload_log_follows_its_pods_through_churn() {
    let server = FakeApiServer::start().await.unwrap();
    let core = Core::start(&server, Some("demo")).await;
    let (a, b) = ("web-69c6f74b8b-qv4xv", "web-69c6f74b8b-x4gss");
    server.set_log("demo", a, "a1\n");
    server.set_log("demo", b, "b1\n");
    let target = WorkloadTarget {
        namespace: "demo".into(),
        pods: PodSet::Workload {
            kind: WorkloadKind::Deployment,
            name: "web".into(),
        },
        container: None,
    };
    let mut session = core
        .handle
        .open_logs(CONTEXT, target, LogOptions::default());
    let live = |n: usize| move |s: &LogSnapshot| s.pods.as_ref().is_some_and(|p| p.live() == n);
    until_log(&mut session, "two pods", live(2)).await;
    server.wait_for_log_streams(2, WAIT).await.unwrap();
    let both = until_log(&mut session, "both pods' lines", |s| s.lines.len() == 2).await;
    let mut texts = log_texts(&both);
    texts.sort();
    assert_eq!(texts, [format!("{a}/nginx a1"), format!("{b}/nginx b1")]);

    // Scale up: the new pod is Pending first; Flint opens its log only once it started, and
    // follows it without reopening the session.
    let new = "web-69c6f74b8b-new01";
    let pending = server
        .pod("demo", a)
        .unwrap()
        .sibling(new)
        .waiting("nginx", "ContainerCreating");
    server.add_pod(pending);
    until_log(&mut session, "a waiting pod", |s| {
        s.pods
            .as_ref()
            .is_some_and(|p| p.pods == 3 && p.waiting == 1 && p.live() == 2)
    })
    .await;
    let new_log_path = format!("/api/v1/namespaces/demo/pods/{new}/log");
    assert!(
        server.log_requests().iter().all(|r| r.path != new_log_path),
        "no log request before the container started"
    );
    server.start_container("demo", new, "nginx");
    until_log(&mut session, "three pods", live(3)).await;
    server.wait_for_log_streams(3, WAIT).await.unwrap();
    server.append_log(&ContainerLog::new("demo", new), "n1\n");
    let line = format!("{new}/nginx n1");
    until_log(&mut session, "the new pod's line", |s| {
        log_texts(s).contains(&line)
    })
    .await;

    // A rollout replaces b with a pod whose log is refused: that stream fails, the rest go on.
    let refused = "web-69c6f74b8b-new02";
    server.inject(
        Fault::forbidden()
            .on(&Gvr::core("pods"))
            .named(refused)
            .subresource("log"),
    );
    server.replace_pod("demo", b, server.pod("demo", a).unwrap().sibling(refused));
    let snap = until_log(&mut session, "one failed stream", |s| {
        s.pods
            .as_ref()
            .is_some_and(|p| p.failed() == 1 && p.live() == 2 && p.pods == 3)
    })
    .await;
    let pods = snap.pods.as_ref().unwrap();
    assert!(pods.streams.iter().all(|s| s.source.pod() != b), "{pods:?}");

    // A crash: until the container starts again, Flint's reconnects (from a1's second) read
    // the stopped instance, a1 included; it must not show a1 twice.
    let a_log_path = format!("/api/v1/namespaces/demo/pods/{a}/log");
    let before = server.log_requests().len();
    server.crash_container("demo", a, "nginx");
    let replay = server
        .wait_for_request(WAIT, |r| {
            r.path == a_log_path && r.status == Some(200) && r.parsed_query().since_time.is_some()
        })
        .await
        .unwrap();
    assert!(server.log_requests().len() > before, "{replay}");
    server.start_container("demo", a, "nginx");
    server.wait_for_log_streams(2, WAIT).await.unwrap();
    server.append_log(&ContainerLog::new("demo", a), "a2\n");
    let line = format!("{a}/nginx a2");
    let snap = until_log(&mut session, "the restarted pod's line", |s| {
        log_texts(s).contains(&line)
    })
    .await;
    let texts = log_texts(&snap);
    assert_eq!(
        texts.iter().filter(|t| t.ends_with(" a1")).count(),
        1,
        "{texts:?}"
    );
}

async fn until_exec(
    session: &mut ExecSession,
    what: &str,
    pred: impl Fn(&ExecSnapshot) -> bool,
) -> Arc<ExecSnapshot> {
    tokio::time::timeout(WAIT, async {
        loop {
            let snap = session.latest();
            if pred(&snap) {
                return snap;
            }
            assert!(session.changed().await, "exec session stopped");
        }
    })
    .await
    .unwrap_or_else(|_| {
        let snap = session.peek();
        panic!(
            "{what}: never reached, last state {:?}\n{}",
            snap.state,
            snap.terminal.text()
        )
    })
}

fn has_line(snap: &ExecSnapshot, line: &str) -> bool {
    (0..snap.terminal.size.rows).any(|r| snap.terminal.row_text(r).trim_end() == line)
}

fn running(command: &str) -> ExecState {
    ExecState::Running {
        command: vec![command.to_owned()],
    }
}

/// The pod of the fixtures' web deployment: nginx, which has bash.
const WEB: &str = "web-69c6f74b8b-qv4xv";

/// Opens a shell in [`WEB`] and waits until it fails, returning its failure's kind.
async fn shell_failure(core: &Core) -> ExecFailureKind {
    let mut shell = core.handle.exec(ExecRequest::shell(CONTEXT, "demo", WEB));
    let snap = until_exec(&mut shell, "the failure", |s| s.state.is_finished()).await;
    match &snap.state {
        ExecState::Failed(failure) => failure.kind,
        other => panic!("{other:?}"),
    }
}

/// Opens a shell in [`WEB`] and waits for its bash prompt.
async fn shell_runs(core: &Core) {
    let mut shell = core.handle.exec(ExecRequest::shell(CONTEXT, "demo", WEB));
    let prompt = format!("root@{WEB}:/#");
    until_exec(&mut shell, "the bash prompt", |s| {
        s.state == running("bash") && has_line(s, &prompt)
    })
    .await;
}

/// The `PUT`s the server received: dry runs, and real ones.
fn puts(server: &FakeApiServer) -> (usize, usize) {
    let all: Vec<_> = server
        .requests()
        .into_iter()
        .filter(|r| r.method == http::Method::PUT)
        .collect();
    let dry = all.iter().filter(|r| r.parsed_query().dry_run).count();
    (dry, all.len() - dry)
}

fn replicas(server: &FakeApiServer) -> serde_json::Value {
    server
        .object(&deployments(), Some("demo"), EDITED)
        .expect("the object")["spec"]["replicas"]
        .clone()
}

// covers UP-51: Review is a server dry run that changes nothing; the confirmed write sends the
// same object once, under Flint's field manager.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reviewed_edit_is_dry_run_then_applied_once() {
    let server = FakeApiServer::start().await.unwrap();
    server.set_object(&deployments(), editable("5000", serde_json::json!({})));
    let core = Core::start(&server, Some("demo")).await;

    let review = core
        .handle
        .review_write(write_target(&server), three_replicas())
        .await
        .unwrap();
    assert_eq!(puts(&server), (1, 0));
    assert_eq!(replicas(&server), 1, "a review changes nothing");
    assert!(review.warnings().is_empty());
    assert_eq!(review.target().uid.as_deref(), Some("uid-edit"));
    let live = server.object(&deployments(), Some("demo"), EDITED).unwrap();
    assert_eq!(
        review.target().resource_version.as_deref(),
        live["metadata"]["resourceVersion"].as_str()
    );
    let WriteAction::ApplyYaml(edit) = review.action() else {
        panic!("an edit");
    };
    assert!(edit.before().contains("replicas: 1"), "{}", edit.before());
    assert!(edit.after().contains("replicas: 3"), "{}", edit.after());

    let outcome = core.handle.run_write(review.into_intent()).await.unwrap();
    assert_eq!(puts(&server), (1, 1));
    assert_eq!(replicas(&server), 3);
    let live = server.object(&deployments(), Some("demo"), EDITED).unwrap();
    assert_eq!(
        outcome.resource_version.as_deref(),
        live["metadata"]["resourceVersion"].as_str(),
        "the write answers with the version it stored"
    );
    assert_eq!(live["metadata"]["uid"], "uid-edit");
    let next = WriteTarget {
        resource_version: outcome.resource_version,
        ..write_target(&server)
    };
    core.handle
        .review_write(next, three_replicas())
        .await
        .expect("the version a write returned is the live one");
    let written = server
        .requests()
        .into_iter()
        .find(|r| r.method == http::Method::PUT && !r.parsed_query().dry_run)
        .unwrap();
    assert_eq!(
        written.parsed_query().field_manager.as_deref(),
        Some("flint")
    );
}

// covers UP-52: the object changed after the review: refused as a conflict, once, nothing
// overwritten.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_conflict_is_reported_and_never_retried() {
    let server = FakeApiServer::start().await.unwrap();
    server.set_object(&deployments(), editable("5000", serde_json::json!({})));
    let core = Core::start(&server, Some("demo")).await;
    let review = core
        .handle
        .review_write(write_target(&server), three_replicas())
        .await
        .unwrap();
    server.set_object(&deployments(), editable("5001", serde_json::json!({})));
    let result = core.handle.run_write(review.into_intent()).await;
    assert_eq!(result.unwrap_err(), WriteError::Conflict);
    assert_eq!(puts(&server), (1, 1), "one attempt");
    assert_eq!(replicas(&server), 1);
}

// covers UP-52: a retryable answer to the write is reported, and the write is sent only once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_write_answered_503_is_sent_once() {
    let server = FakeApiServer::start().await.unwrap();
    server.set_object(&deployments(), editable("5000", serde_json::json!({})));
    let core = Core::start(&server, Some("demo")).await;
    let review = core
        .handle
        .review_write(write_target(&server), three_replicas())
        .await
        .unwrap();
    server.inject(Fault::status(503).on(&deployments()));
    let result = core.handle.run_write(review.into_intent()).await;
    server.clear_faults();
    assert!(result.is_err(), "{result:?}");
    assert_eq!(puts(&server), (1, 1), "one attempt");
    assert_eq!(replicas(&server), 1);
}

/// The kubeconfig at `path` with its `users:` section moved into one file per token, in order.
/// Returns those files.
fn users_in_files(path: &Path, tokens: &[&str]) -> Vec<PathBuf> {
    let text = std::fs::read_to_string(path).unwrap();
    let (mut kept, mut users, mut inside) = (String::new(), String::new(), false);
    for line in text.lines() {
        if line.starts_with("users:") {
            inside = true;
        } else if inside && line.starts_with(|c: char| c.is_ascii_alphabetic()) {
            inside = false;
        }
        let out = if inside { &mut users } else { &mut kept };
        out.push_str(line);
        out.push('\n');
    }
    assert!(users.contains("user: {}"), "{text}");
    std::fs::write(path, kept).unwrap();
    let dir = path.parent().unwrap();
    tokens
        .iter()
        .map(|token| {
            let file = dir.join(format!("user-{token}"));
            let entry = format!("user:\n    token: {token}");
            let body = users.replace("user: {}", &entry);
            std::fs::write(&file, format!("apiVersion: v1\nkind: Config\n{body}")).unwrap();
            file
        })
        .collect()
}

/// Runs `review` once the core has reconnected after a reload. A refusal for not being connected
/// yet sends nothing.
async fn run_when_connected(core: &Core, review: &WriteReview) -> Result<WriteOutcome, WriteError> {
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let result = core.handle.run_write(review.clone().into_intent()).await;
        let waiting = matches!(
            &result,
            Err(WriteError::Refused(WriteRefusal::NotConnected { .. }))
                | Err(WriteError::NotServed(_))
        );
        if !waiting || tokio::time::Instant::now() > deadline {
            return result;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

// covers UP-54: an edit to the cluster entry that keeps its URL needs a new review.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_changed_cluster_entry_sends_no_write() {
    let server = FakeApiServer::start().await.unwrap();
    server.set_object(&deployments(), editable("5000", serde_json::json!({})));
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("kubeconfig");
    server.write_kubeconfig(&path, Some("demo")).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    let core = Core::start_on(dir, vec![path.clone()], Settings::default()).await;
    let review = core
        .handle
        .review_write(write_target(&server), three_replicas())
        .await
        .unwrap();

    let line = text.lines().find(|l| l.contains("server:")).unwrap();
    let indent = &line[..line.len() - line.trim_start().len()];
    let edited = text.replace(line, &format!("{line}\n{indent}disable-compression: true"));
    std::fs::write(&path, edited).unwrap();
    core.handle.reload_kubeconfig().await.unwrap();

    let result = run_when_connected(&core, &review).await;
    assert_eq!(result.unwrap_err(), WriteError::ConnectionChanged);
    assert_eq!(puts(&server), (1, 0), "no write request");
    assert_eq!(replicas(&server), 1);
}

// covers UP-54: an edit to the user entry needs a new review, and a new review goes through.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_changed_user_entry_sends_no_write() {
    let server = FakeApiServer::start().await.unwrap();
    server.set_object(&deployments(), editable("5000", serde_json::json!({})));
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("kubeconfig");
    server.write_kubeconfig(&path, Some("demo")).unwrap();
    let files = users_in_files(&path, &["one", "two"]);
    let two = std::fs::read_to_string(&files[1]).unwrap();
    let core = Core::start_on(dir, vec![path, files[0].clone()], Settings::default()).await;
    let review = core
        .handle
        .review_write(write_target(&server), three_replicas())
        .await
        .unwrap();

    std::fs::write(&files[0], two).unwrap();
    core.handle.reload_kubeconfig().await.unwrap();

    let result = run_when_connected(&core, &review).await;
    assert_eq!(result.unwrap_err(), WriteError::ConnectionChanged);
    assert_eq!(puts(&server), (1, 0), "no write request");
    assert_eq!(replicas(&server), 1);

    let deadline = tokio::time::Instant::now() + WAIT;
    let again = loop {
        match core
            .handle
            .review_write(write_target(&server), three_replicas())
            .await
        {
            Err(WriteError::Refused(WriteRefusal::NotConnected { .. }))
            | Err(WriteError::NotServed(_))
                if tokio::time::Instant::now() < deadline =>
            {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            other => break other.unwrap(),
        }
    };
    core.handle.run_write(again.into_intent()).await.unwrap();
    assert_eq!(replicas(&server), 3);
}

// covers UP-54: no write goes out while a file that could define the user entry is unreadable,
// and the review holds again once the same definition is back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_provisional_definition_sends_no_write() {
    let server = FakeApiServer::start().await.unwrap();
    server.set_object(&deployments(), editable("5000", serde_json::json!({})));
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("kubeconfig");
    server.write_kubeconfig(&path, Some("demo")).unwrap();
    let files = users_in_files(&path, &["one", "two"]);
    let one = std::fs::read_to_string(&files[0]).unwrap();
    let paths = vec![path, files[0].clone(), files[1].clone()];
    let core = Core::start_on(dir, paths, Settings::default()).await;
    let review = core
        .handle
        .review_write(write_target(&server), three_replicas())
        .await
        .unwrap();

    std::fs::write(&files[0], "not: [valid").unwrap();
    core.handle.reload_kubeconfig().await.unwrap();
    let result = run_when_connected(&core, &review).await;
    assert_eq!(result.unwrap_err(), WriteError::KubeconfigUnreadable);
    assert_eq!(puts(&server), (1, 0), "no write request");
    assert_eq!(replicas(&server), 1);

    std::fs::write(&files[0], one).unwrap();
    core.handle.reload_kubeconfig().await.unwrap();
    run_when_connected(&core, &review).await.unwrap();
    assert_eq!(puts(&server), (1, 1));
    assert_eq!(replicas(&server), 3);
}

/// Reviews `three_replicas` once the core has reconnected after a reload.
async fn review_when_connected(
    core: &Core,
    server: &FakeApiServer,
) -> Result<WriteReview, WriteError> {
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let result = core
            .handle
            .review_write(write_target(server), three_replicas())
            .await;
        let waiting = matches!(
            &result,
            Err(WriteError::Refused(WriteRefusal::NotConnected { .. }))
                | Err(WriteError::NotServed(_))
        );
        if !waiting || tokio::time::Instant::now() > deadline {
            return result;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// Whether the server received any request for the edited object.
fn object_requested(server: &FakeApiServer) -> bool {
    server.requests().iter().any(|r| r.path.ends_with(EDITED))
}

// covers UP-54: a new review on a provisional definition at the same URL is refused before it
// reads the object or sends a dry run.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_review_on_a_provisional_definition_sends_nothing() {
    let server = FakeApiServer::start().await.unwrap();
    server.set_object(&deployments(), editable("5000", serde_json::json!({})));
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("kubeconfig");
    server.write_kubeconfig(&path, Some("demo")).unwrap();
    let files = users_in_files(&path, &["one", "two"]);
    let paths = vec![path, files[0].clone(), files[1].clone()];
    let core = Core::start_on(dir, paths, Settings::default()).await;

    std::fs::write(&files[0], "not: [valid").unwrap();
    core.handle.reload_kubeconfig().await.unwrap();
    let result = review_when_connected(&core, &server).await;
    assert_eq!(result.unwrap_err(), WriteError::KubeconfigUnreadable);
    assert!(!object_requested(&server), "nothing read or written");
    assert_eq!(puts(&server), (0, 0));
}

// covers UP-54: a file that can't even be checked counts as unreadable. The cluster still
// connects and reads, and a review is refused until the file can be read.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_path_that_cannot_be_checked_refuses_a_review() {
    use std::os::unix::fs::PermissionsExt;
    let server = FakeApiServer::start().await.unwrap();
    server.set_object(&deployments(), editable("5000", serde_json::json!({})));
    let dir = tempfile::tempdir().unwrap();
    let locked = dir.path().join("locked");
    std::fs::create_dir(&locked).unwrap();
    let hidden = locked.join("kubeconfig");
    std::fs::write(&hidden, "apiVersion: v1\nkind: Config\n").unwrap();
    let path = dir.path().join("kubeconfig");
    server.write_kubeconfig(&path, Some("demo")).unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::metadata(&hidden).is_ok() {
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
        return; // Running as a user that permissions don't apply to.
    }
    let core = Core::start_on(dir, vec![hidden, path], Settings::default()).await;

    let result = review_when_connected(&core, &server).await;
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(result.unwrap_err(), WriteError::KubeconfigUnreadable);
    assert!(!object_requested(&server), "nothing read or written");

    core.handle.reload_kubeconfig().await.unwrap();
    review_when_connected(&core, &server).await.unwrap();
}

// covers UP-54: a cluster locked after the review refuses the write before it reaches the
// server, and a protected cluster refuses the review too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cluster_locked_after_review_refuses_the_write() {
    let server = FakeApiServer::start().await.unwrap();
    server.set_object(&deployments(), editable("5000", serde_json::json!({})));
    let settings = Settings {
        protect_local_clusters: true,
        ..Settings::default()
    };
    let core = Core::start_with(&server, Some("demo"), settings).await;
    let protected = WriteError::Refused(WriteRefusal::Protected {
        cluster: CONTEXT.to_owned(),
    });
    let refused = core
        .handle
        .review_write(write_target(&server), three_replicas())
        .await;
    assert_eq!(refused.unwrap_err(), protected);
    assert_eq!(puts(&server), (0, 0));

    core.handle.unlock(CONTEXT, &server.url());
    let review = core
        .handle
        .review_write(write_target(&server), three_replicas())
        .await
        .unwrap();
    assert!(core.handle.lock(CONTEXT));
    let result = core.handle.run_write(review.into_intent()).await;
    assert_eq!(result.unwrap_err(), protected);
    assert_eq!(puts(&server), (1, 0), "the write never reached the server");
    assert_eq!(replicas(&server), 1);
}

// The dialog awaits these on the UI executor, which has no tokio timer or reactor.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_write_runs_from_an_executor_without_tokio() {
    let server = FakeApiServer::start().await.unwrap();
    server.set_object(&deployments(), editable("5000", serde_json::json!({})));
    let core = Core::start(&server, Some("demo")).await;
    let handle = core.handle.clone();
    let target = write_target(&server);
    let written = tokio::task::spawn_blocking(move || {
        std::thread::spawn(move || {
            futures::executor::block_on(async {
                let review = handle.review_write(target, three_replicas()).await?;
                handle.run_write(review.into_intent()).await
            })
        })
        .join()
        .expect("no panic outside tokio")
    })
    .await
    .unwrap();
    written.unwrap();
    assert_eq!(replicas(&server), 3);
}

// covers UP-52: a review is for the object it read: another uid, a newer version, or an intent
// retargeted after the review are refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_review_is_bound_to_the_object_it_read() {
    let server = FakeApiServer::start().await.unwrap();
    server.set_object(&deployments(), editable("5000", serde_json::json!({})));
    let core = Core::start(&server, Some("demo")).await;
    let replaced = WriteTarget {
        uid: Some("uid-old".to_owned()),
        ..write_target(&server)
    };
    assert_eq!(
        core.handle
            .review_write(replaced, three_replicas())
            .await
            .unwrap_err(),
        WriteError::Replaced
    );
    let stale = WriteTarget {
        resource_version: Some("4999".to_owned()),
        ..write_target(&server)
    };
    assert_eq!(
        core.handle
            .review_write(stale, three_replicas())
            .await
            .unwrap_err(),
        WriteError::Conflict
    );
    assert_eq!(puts(&server), (0, 0));

    let mut intent = core
        .handle
        .review_write(write_target(&server), three_replicas())
        .await
        .unwrap()
        .into_intent();
    intent.target.name = "another".to_owned();
    assert_eq!(
        core.handle.run_write(intent).await.unwrap_err(),
        WriteError::ReviewMismatch
    );
    assert_eq!(puts(&server), (1, 0));
}

// covers UP-51: the GitOps warning comes from the live object, so an edit that removes the
// label still gets it, and the write stays allowed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_gitops_warning_survives_an_edit_that_removes_the_label() {
    let server = FakeApiServer::start().await.unwrap();
    let labels = serde_json::json!({
        "kustomize.toolkit.fluxcd.io/name": "apps",
        "kustomize.toolkit.fluxcd.io/namespace": "flux-system",
    });
    server.set_object(&deployments(), editable("5000", labels));
    let core = Core::start(&server, Some("demo")).await;
    // The proposal's YAML has no labels.
    let review = core
        .handle
        .review_write(write_target(&server), three_replicas())
        .await
        .unwrap();
    match review.warnings() {
        [WriteWarning::LikelyReverted(managed)] => assert_eq!(managed.name, "apps"),
        other => panic!("{other:?}"),
    }
    core.handle.run_write(review.into_intent()).await.unwrap();
    assert_eq!(replicas(&server), 3);
    let live = server.object(&deployments(), Some("demo"), EDITED).unwrap();
    assert_eq!(
        live["metadata"].get("labels"),
        None,
        "the edit removed them"
    );
    let next = core
        .handle
        .review_write(write_target(&server), three_replicas())
        .await
        .unwrap();
    assert!(next.warnings().is_empty(), "{:?}", next.warnings());
}

/// Reloads the kubeconfig and waits until the context shows `server`, connected and discovered,
/// as a `confirmed` definition or a fallback.
async fn reload_until_shown(core: &Core, server: &FakeApiServer, confirmed: bool) {
    reload_until_listed(core, server, confirmed).await;
    tokio::time::timeout(WAIT, async {
        while core.handle.discovery(CONTEXT).await.is_none() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the context is discovered");
}

/// Reloads the kubeconfig and waits until the context lists `server`, as a `confirmed` definition
/// or a fallback. A paused context stops here: it does not connect.
async fn reload_until_listed(core: &Core, server: &FakeApiServer, confirmed: bool) {
    let events = core.handle.events();
    core.handle.send(Command::ReloadKubeconfig);
    let url = server.url();
    tokio::time::timeout(WAIT, async {
        loop {
            if let Event::ClustersChanged(snapshot) = events.recv().await.expect("core running")
                && snapshot.clusters.iter().any(|c| {
                    c.info.name == CONTEXT
                        && c.info.server.as_deref() == Some(url.as_str())
                        && c.confirmed == confirmed
                })
            {
                break;
            }
        }
    })
    .await
    .expect("the context shows the server");
}

// covers UP-06, UP-54: while a later file's definition shows because the first file can't be
// read, a new review of that definition is refused by the fresh read of the files. A write
// reviewed earlier is pinned to the real server, which the slot no longer shows, so the loaded
// state refuses it as moved. Neither reaches a server, and writes work again once the file is
// back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_write_through_a_fallback_definition_is_refused() {
    let (real, fallback) = (
        FakeApiServer::start().await.unwrap(),
        FakeApiServer::start().await.unwrap(),
    );
    for server in [&real, &fallback] {
        server.set_object(&deployments(), editable("5000", serde_json::json!({})));
    }
    let dir = tempfile::tempdir().unwrap();
    let (first, second) = (dir.path().join("first"), dir.path().join("second"));
    real.write_kubeconfig(&first, Some("demo")).unwrap();
    fallback.write_kubeconfig(&second, Some("demo")).unwrap();
    let whole = std::fs::read(&first).unwrap();
    let paths = vec![first.clone(), second];
    let core = Core::start_on(dir, paths, Settings::default()).await;
    let reviewed = core
        .handle
        .review_write(write_target(&real), three_replicas())
        .await
        .unwrap();
    assert_eq!(puts(&real), (1, 0));

    std::fs::write(&first, "apiVersion: v1\nkind: Config\nclusters:\n- name: [").unwrap();
    reload_until_listed(&core, &fallback, false).await;
    let review = core
        .handle
        .review_write(write_target(&fallback), three_replicas())
        .await;
    assert_eq!(review.unwrap_err(), WriteError::KubeconfigUnreadable);
    let write = core.handle.run_write(reviewed.into_intent()).await;
    assert_eq!(
        write.unwrap_err(),
        WriteError::Refused(WriteRefusal::Moved {
            cluster: CONTEXT.to_owned(),
        })
    );
    assert_eq!(puts(&real), (1, 0), "the write never left");
    assert_eq!(puts(&fallback), (0, 0));
    assert!(
        !fallback.requests().iter().any(|r| r.path.ends_with(EDITED)),
        "the fallback's server was not even read"
    );
    assert_eq!(replicas(&real), 1);
    assert_eq!(replicas(&fallback), 1);

    std::fs::write(&first, whole).unwrap();
    reload_until_shown(&core, &real, true).await;
    let again = core
        .handle
        .review_write(write_target(&real), three_replicas())
        .await
        .unwrap();
    core.handle.run_write(again.into_intent()).await.unwrap();
    assert_eq!(replicas(&real), 3);
    assert_eq!(replicas(&fallback), 1);
    assert_eq!(puts(&fallback), (0, 0));
}

// A connected cluster that does not serve a kind says so, and nothing is sent for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_connected_cluster_without_the_kind_reports_it_not_served() {
    let server = FakeApiServer::start().await.unwrap();
    server.set_object(&deployments(), editable("5000", serde_json::json!({})));
    let core = Core::start(&server, Some("demo")).await;
    tokio::time::timeout(WAIT, async {
        while core.handle.discovery(CONTEXT).await.is_none() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the context is discovered");
    core.handle
        .review_write(write_target(&server), three_replicas())
        .await
        .expect("the gate is open for a kind the cluster serves");
    assert_eq!(puts(&server), (1, 0));

    let missing = KindId::new("example.com", "widgets");
    let target = WriteTarget {
        kind: missing.clone(),
        ..write_target(&server)
    };
    let review = core.handle.review_write(target, three_replicas()).await;
    assert_eq!(review.unwrap_err(), WriteError::NotServed(missing));
    assert_eq!(
        puts(&server),
        (1, 0),
        "nothing was sent for the missing kind"
    );
    assert!(
        !server.requests().iter().any(|r| r.path.contains("widgets")),
        "the missing kind was not read"
    );
}

// covers UP-54, UP-55: the core refuses a shell on a protected cluster before anything reaches
// the API server; an unlock pinned to the server lets it through until Lock Again, and so
// does trust, written to settings.toml. (The fake server is a known local cluster, which starts
// unlocked; `protect_local_clusters` protects it.)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_protected_cluster_refuses_shells_until_unlocked_or_trusted() {
    let server = FakeApiServer::start().await.unwrap();
    let settings = Settings {
        protect_local_clusters: true,
        ..Settings::default()
    };
    let core = Core::start_with(&server, Some("demo"), settings).await;
    assert_eq!(shell_failure(&core).await, ExecFailureKind::Protected);
    assert!(
        server.exec_requests().is_empty(),
        "nothing reached the cluster"
    );

    // An unlock at another server does not cover it.
    core.handle
        .unlock(CONTEXT, "https://elsewhere.example:6443");
    assert_eq!(shell_failure(&core).await, ExecFailureKind::Protected);
    core.handle.unlock(CONTEXT, &server.url());
    shell_runs(&core).await;
    assert_eq!(server.exec_requests().len(), 1);
    assert!(core.handle.lock(CONTEXT));
    assert_eq!(shell_failure(&core).await, ExecFailureKind::Protected);
    assert_eq!(server.exec_requests().len(), 1);

    let events = core.handle.events();
    core.handle.trust(CONTEXT, &server.url());
    tokio::time::timeout(WAIT, async {
        loop {
            match events.recv().await.expect("core running") {
                Event::SettingsChanged { settings, .. }
                    if !settings.trusted_clusters.is_empty() =>
                {
                    return;
                }
                Event::Error(e) => panic!("{e}"),
                _ => {}
            }
        }
    })
    .await
    .expect("trusted in time");
    shell_runs(&core).await;
    assert_eq!(server.exec_requests().len(), 2);
}

/// The uid [`WEB`] has now.
fn web_uid(server: &FakeApiServer) -> String {
    let pod = server.object(&Gvr::core("pods"), Some("demo"), WEB);
    let pod = pod.expect("the web pod");
    pod["metadata"]["uid"].as_str().expect("a uid").to_owned()
}

/// [`WEB`] deleted and created again under its name, with another uid.
fn replace_web(server: &FakeApiServer) {
    let before = web_uid(server);
    let again = server.pod("demo", WEB).unwrap().sibling(WEB);
    server.replace_pod("demo", WEB, again);
    assert_ne!(web_uid(server), before);
}

/// How many times [`WEB`] itself was read.
fn web_reads(server: &FakeApiServer) -> usize {
    let path = format!("/api/v1/namespaces/demo/pods/{WEB}");
    let requests = server.requests();
    requests.iter().filter(|r| r.path == path).count()
}

/// `env`, for [`WEB`] as it is now, on the connection `on`.
fn env_in_web(server: &FakeApiServer, on: SlotBinding) -> ExecRequest {
    ExecRequest::shell(CONTEXT, "demo", WEB)
        .in_pod(web_uid(server))
        .on_connection(on)
        .command(vec!["env".into()])
}

/// Runs `request` until it ends, and returns its failure's kind, if it failed.
async fn exec_ends(core: &Core, request: ExecRequest) -> Option<ExecFailureKind> {
    let mut shell = core.handle.exec(request);
    let snap = until_exec(&mut shell, "the end", |s| s.state.is_finished()).await;
    match &snap.state {
        ExecState::Failed(failure) => Some(failure.kind),
        _ => None,
    }
}

// covers UP-41: a command is for the pod with the uid it was chosen for. Once another has its name,
// no exec is sent: not the first time, not when the tab's shell is restarted, which sends the same
// request, and not when the pod is replaced while the client's first request waits.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replaced_pod_gets_no_chosen_command() {
    let server = FakeApiServer::start().await.unwrap();
    let core = Core::start(&server, Some("demo")).await;
    let on = reload_connected(&core).await;
    let first = env_in_web(&server, on);
    let kind = exec_ends(&core, first.clone()).await;
    assert_ne!(kind, Some(ExecFailureKind::NotStartedReplaced));
    assert_eq!(server.exec_requests().len(), 1, "the same pod");
    assert_eq!(web_reads(&server), 1);

    replace_web(&server);
    let replaced = Some(ExecFailureKind::NotStartedReplaced);
    assert_eq!(exec_ends(&core, first).await, replaced);
    assert_eq!(server.exec_requests().len(), 1, "no exec in the new pod");

    // Replaced while the read, the client's first request, is held.
    let pods = Gvr::core("pods");
    let (fault, hold) = Fault::hold();
    server.inject(fault.on(&pods).verb(Verb::Get).named(WEB).times(1));
    let request = env_in_web(&server, on);
    let (kind, ()) = tokio::join!(exec_ends(&core, request), async {
        tokio::time::timeout(WAIT, hold.reached())
            .await
            .expect("the pod is read first");
        replace_web(&server);
        hold.release();
    });
    assert_eq!(kind, replaced);

    let gone = env_in_web(&server, on);
    assert!(server.remove_object(&pods, Some("demo"), WEB));
    assert_eq!(exec_ends(&core, gone).await, replaced);
    assert_eq!(server.exec_requests().len(), 1);
}

// covers UP-41: a pod that cannot be read cannot be told from a replacement, so nothing is sent;
// nor is a command that names no exact pod, whatever the front end asks.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unconfirmed_pod_gets_no_chosen_command() {
    let server = FakeApiServer::start().await.unwrap();
    let core = Core::start(&server, Some("demo")).await;
    let on = reload_connected(&core).await;
    for fault in [Fault::forbidden(), Fault::status(500)] {
        let fault = fault.on(&Gvr::core("pods")).verb(Verb::Get).named(WEB);
        server.inject(fault);
        let mut shell = core.handle.exec(env_in_web(&server, on));
        let snap = until_exec(&mut shell, "the refusal", |s| s.state.is_finished()).await;
        assert!(
            matches!(&snap.state, ExecState::Failed(f)
                if f.kind == ExecFailureKind::NotStartedUnconfirmed && f.contains(WEB)),
            "{:?}",
            snap.state
        );
        server.clear_faults();
    }
    let reads = web_reads(&server);
    let bound = env_in_web(&server, on);
    let unbound = ExecRequest {
        uid: None,
        ..bound.clone()
    };
    let empty = bound.clone().in_pod("");
    let unconnected = ExecRequest { on: None, ..bound };
    for request in [unbound, empty, unconnected] {
        assert!(exec_ends(&core, request).await.is_some());
    }
    assert_eq!(web_reads(&server), reads, "refused before any request");
    assert!(server.exec_requests().is_empty());
}

/// Gives [`CONTEXT`] another user at the same server, and waits until it is connected again.
async fn change_user(server: &FakeApiServer, core: &Core, token: &str) -> SlotBinding {
    let mut config = server.kubeconfig(Some("demo"));
    for user in &mut config.auth_infos {
        let auth = user.auth_info.get_or_insert_with(Default::default);
        auth.token = Some(token.to_owned().into());
    }
    let path = core.dir.path().join("kubeconfig");
    flint_e2e::fake_api::kubeconfig::write(&path, &config).unwrap();
    reload_connected(core).await
}

// covers UP-41, UP-06: a command runs only on the connection it was chosen on. Another user at the
// same server is refused when the exec is asked for, and when the change arrives while the pod is
// checked; the same definition, loaded again, runs it. A plain Shell takes the context as it is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_chosen_command_is_not_sent_as_another_user() {
    let server = FakeApiServer::start().await.unwrap();
    let core = Core::start(&server, Some("demo")).await;
    let reconnected = Some(ExecFailureKind::NotStartedReconnected);
    let on = reload_connected(&core).await;
    assert_eq!(reload_connected(&core).await, on, "the same definition");
    assert_ne!(exec_ends(&core, env_in_web(&server, on)).await, reconnected);
    assert_eq!(server.exec_requests().len(), 1);

    let now = change_user(&server, &core, "another-user").await;
    assert_ne!(now, on);
    let reads = web_reads(&server);
    assert_eq!(exec_ends(&core, env_in_web(&server, on)).await, reconnected);
    assert_eq!(web_reads(&server), reads, "refused before any request");

    let pods = Gvr::core("pods");
    let (fault, hold) = Fault::hold();
    server.inject(fault.on(&pods).verb(Verb::Get).named(WEB).times(1));
    let (kind, ()) = tokio::join!(exec_ends(&core, env_in_web(&server, now)), async {
        tokio::time::timeout(WAIT, hold.reached())
            .await
            .expect("the pod is read first");
        change_user(&server, &core, "a-third-user").await;
        hold.release();
    });
    assert_eq!(kind, reconnected);
    assert_eq!(server.exec_requests().len(), 1, "nothing more was sent");
    shell_runs(&core).await;
}

// covers UP-41: a plain Shell goes by the pod's name, with no read of the pod before it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plain_shell_reads_no_pod() {
    let server = FakeApiServer::start().await.unwrap();
    let core = Core::start(&server, Some("demo")).await;
    shell_runs(&core).await;
    replace_web(&server);
    shell_runs(&core).await;
    assert_eq!(web_reads(&server), 0);
    assert_eq!(server.exec_requests().len(), 2);
}

// covers UP-41: a chosen command reaches the cluster as the arguments it has, one parameter each
// and nothing added; one the container lacks fails, naming it, and no other command is tried; on
// a protected cluster nothing is sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_chosen_command_is_sent_as_it_is_and_never_replaced() {
    let server = FakeApiServer::start().await.unwrap();
    let settings = Settings {
        protect_local_clusters: true,
        ..Settings::default()
    };
    let core = Core::start_with(&server, Some("demo"), settings).await;
    let on = reload_connected(&core).await;
    let chosen = |args: &[&str]| {
        ExecRequest::shell(CONTEXT, "demo", WEB)
            .in_pod(web_uid(&server))
            .on_connection(on)
            .command(args.iter().map(|a| (*a).to_owned()).collect())
    };
    let script = [
        "sh",
        "-c",
        "echo \"a  b\" & echo 100% +1",
        "",
        "--x=$HOME;é",
    ];

    let mut refused = core.handle.exec(chosen(&script));
    let snap = until_exec(&mut refused, "the refusal", |s| s.state.is_finished()).await;
    assert!(
        matches!(&snap.state, ExecState::Failed(f) if f.kind == ExecFailureKind::Protected),
        "{:?}",
        snap.state
    );
    assert!(server.exec_requests().is_empty(), "nothing was sent");

    core.handle.unlock(CONTEXT, &server.url());
    for nothing in [&[][..], &["", "-i"]] {
        let mut shell = core.handle.exec(chosen(nothing));
        let snap = until_exec(&mut shell, "the refusal", |s| s.state.is_finished()).await;
        assert!(
            matches!(snap.state, ExecState::Failed(_)),
            "{:?}",
            snap.state
        );
    }
    assert!(server.exec_requests().is_empty(), "no default in its place");
    let mut shell = core.handle.exec(chosen(&script));
    until_exec(&mut shell, "the end", |s| s.state.is_finished()).await;
    let mut missing = core.handle.exec(chosen(&["nu", "--login"]));
    let snap = until_exec(&mut missing, "the failure", |s| s.state.is_finished()).await;
    assert!(
        matches!(&snap.state, ExecState::Failed(f) if f.contains("\"nu\"")),
        "{:?}",
        snap.state
    );
    let sent: Vec<Vec<String>> = server
        .exec_requests()
        .iter()
        .map(|r| r.parsed_query().command)
        .collect();
    assert_eq!(sent, [script.to_vec(), vec!["nu", "--login"]]);
}

// covers UP-41
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_shell_gets_a_bash_prompt_echoes_typing_and_resizes() {
    let server = FakeApiServer::start().await.unwrap();
    let core = Core::start(&server, Some("demo")).await;
    let request = ExecRequest::shell(CONTEXT, "demo", WEB).size(TerminalSize::new(90, 20));
    let mut shell = core.handle.exec(request);
    let prompt = format!("root@{WEB}:/#");
    until_exec(&mut shell, "the bash prompt", |s| {
        s.state == running("bash") && has_line(s, &prompt)
    })
    .await;
    let fake = server.last_exec().unwrap();
    assert_eq!(fake.command(), ["bash"]);
    assert!(fake.tty());
    // The terminal's size goes to the TTY before anything the test does.
    fake.wait_for_resizes(1, WAIT).await.unwrap();
    assert_eq!(
        fake.resizes()[0],
        TtySize {
            width: 90,
            height: 20
        }
    );

    // Enter is a carriage return; the echo and the output reach the screen.
    shell.write(b"echo hi\r".to_vec()).unwrap();
    fake.wait_for_stdin(b"echo hi\r", WAIT).await.unwrap();
    until_exec(&mut shell, "the echo", |s| {
        has_line(s, &format!("{prompt} echo hi")) && has_line(s, "hi")
    })
    .await;

    shell.resize(TerminalSize::new(100, 30));
    fake.wait_for_resizes(2, WAIT).await.unwrap();
    assert_eq!(
        fake.resizes()[1],
        TtySize {
            width: 100,
            height: 30
        }
    );
    shell.write(b"stty size\r".to_vec()).unwrap();
    until_exec(&mut shell, "the new size", |s| has_line(s, "30 100")).await;

    // bash turned bracketed paste on, so a paste arrives bracketed; Ctrl-C drops the line.
    shell.paste("echo a\necho b").unwrap();
    fake.wait_for_stdin(b"\x1b[200~echo a\necho b\x1b[201~", WAIT)
        .await
        .unwrap();
    shell.write(vec![0x03]).unwrap();
    fake.wait_for_stdin(b"\x1b[201~\x03", WAIT).await.unwrap();
    // Output the test pushes shows too.
    assert!(fake.print("\r\npushed by the test\r\n"));
    until_exec(&mut shell, "pushed output", |s| {
        has_line(s, "pushed by the test")
    })
    .await;
    assert_eq!(server.exec_requests().len(), 1);
}

// covers UP-41
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_container_without_bash_falls_back_to_sh() {
    let server = FakeApiServer::start().await.unwrap();
    let core = Core::start(&server, Some("demo")).await;
    let mut shell = core.handle.exec(ExecRequest::shell(
        CONTEXT,
        "demo",
        "podinfo-c6497595d-b8chj",
    ));
    until_exec(&mut shell, "sh to start", |s| {
        s.state == running("/bin/sh") && has_line(s, "~ $")
    })
    .await;
    let commands: Vec<Vec<String>> = server
        .exec_requests()
        .iter()
        .map(|r| r.parsed_query().command)
        .collect();
    assert_eq!(commands, [["bash"], ["/bin/sh"]]);
    let sessions = server.exec_sessions();
    assert!(matches!(
        sessions[0].wait_for_end(WAIT).await.unwrap(),
        ExecEnd::Failed(_)
    ));
    // busybox asked where the cursor is, and the terminal answered.
    sessions[1]
        .wait_for_stdin(b"\x1b[1;5R", WAIT)
        .await
        .unwrap();
    shell.write(b"echo from-sh\r".to_vec()).unwrap();
    until_exec(&mut shell, "the echo", |s| has_line(s, "from-sh")).await;
    assert_eq!(server.open_exec_sessions(), 1);
}

// covers UP-41
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exit_codes_end_the_session_and_keep_the_screen() {
    let server = FakeApiServer::start().await.unwrap();
    let core = Core::start(&server, Some("demo")).await;
    let mut shell = core.handle.exec(ExecRequest::shell(CONTEXT, "demo", WEB));
    until_exec(&mut shell, "bash", |s| s.state == running("bash")).await;
    server.wait_for_exec_sessions(1, WAIT).await.unwrap();
    shell.write(b"echo bye\r".to_vec()).unwrap();
    until_exec(&mut shell, "the echo", |s| has_line(s, "bye")).await;
    shell.write(b"exit 3\r".to_vec()).unwrap();
    let snap = until_exec(&mut shell, "the exit", |s| s.state.is_finished()).await;
    assert_eq!(snap.state, ExecState::Exited { code: Some(3) });
    assert!(has_line(&snap, "bye") && has_line(&snap, "exit"));
    let fake = server.last_exec().unwrap();
    assert_eq!(fake.wait_for_end(WAIT).await.unwrap(), ExecEnd::Exited(3));
    server.wait_for_exec_sessions(0, WAIT).await.unwrap();
    // Typing after the exit goes nowhere. The paste is answered after the write was handled
    // (inputs are handled in order), and says no program takes input any more: that is the
    // check that can fail. The screen and stdin checks below only document the outcome (Flint
    // doesn't echo locally, and the fake has closed the session).
    shell.write(b"echo late\r".to_vec()).unwrap();
    assert_eq!(
        shell.paste_if_bracketed("x").unwrap().await,
        BracketedPaste::Discarded
    );
    let snap = shell.latest();
    assert!(
        !snap.terminal.text().contains("late"),
        "{}",
        snap.terminal.text()
    );
    assert!(!String::from_utf8_lossy(&fake.stdin()).contains("late"));

    // Ctrl-D on an empty line ends bash with the last status.
    let mut shell = core.handle.exec(ExecRequest::shell(CONTEXT, "demo", WEB));
    until_exec(&mut shell, "bash", |s| s.state == running("bash")).await;
    shell.write(vec![0x04]).unwrap();
    let snap = until_exec(&mut shell, "the exit", |s| s.state.is_finished()).await;
    assert_eq!(snap.state, ExecState::Exited { code: Some(0) });
    assert!(server.last_exec_stdin().ends_with(&[0x04]));
}

// covers UP-41
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_broken_connection_fails_the_session() {
    let server = FakeApiServer::start().await.unwrap();
    let core = Core::start(&server, Some("demo")).await;
    let mut shell = core.handle.exec(ExecRequest::shell(CONTEXT, "demo", WEB));
    until_exec(&mut shell, "bash", |s| s.state == running("bash")).await;
    server.wait_for_exec_sessions(1, WAIT).await.unwrap();
    // Flint shows Running before it sends the first resize; break the connection after it, so
    // the resize does not fail on a connection already gone.
    let fake = server.last_exec().unwrap();
    fake.wait_for_resizes(1, WAIT).await.unwrap();
    assert_eq!(server.drop_exec_sessions(), 1);
    let snap = until_exec(&mut shell, "the failure", |s| s.state.is_finished()).await;
    match &snap.state {
        ExecState::Failed(failure) => {
            assert_eq!(failure.kind, ExecFailureKind::Connection, "{failure}");
            assert!(failure.contains("the exec connection broke"), "{failure}");
        }
        other => panic!("{other:?}"),
    }

    // A clean close without a status is an exit with no code.
    let mut shell = core.handle.exec(ExecRequest::shell(CONTEXT, "demo", WEB));
    until_exec(&mut shell, "bash", |s| s.state == running("bash")).await;
    server.wait_for_exec_sessions(1, WAIT).await.unwrap();
    // As above: closed before the first resize, the resize's failure would win.
    let fake = server.last_exec().unwrap();
    fake.wait_for_resizes(1, WAIT).await.unwrap();
    assert!(fake.close());
    let snap = until_exec(&mut shell, "the end", |s| s.state.is_finished()).await;
    assert_eq!(snap.state, ExecState::Exited { code: None });
}

// covers UP-41
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refused_upgrades_and_rbac_fail_with_their_cause() {
    let server = FakeApiServer::start().await.unwrap();
    let core = Core::start(&server, Some("demo")).await;
    server.inject(Fault::refuse_upgrade().times(1));
    let mut shell = core.handle.exec(ExecRequest::shell(CONTEXT, "demo", WEB));
    let snap = until_exec(&mut shell, "the failure", |s| s.state.is_finished()).await;
    match &snap.state {
        ExecState::Failed(failure) => {
            assert_eq!(failure.kind, ExecFailureKind::Upgrade, "{failure}");
        }
        other => panic!("{other:?}"),
    }
    // Only one request: a refused upgrade is not a missing shell.
    assert_eq!(server.exec_requests().len(), 1);
    assert!(server.exec_sessions().is_empty());

    server.inject(
        Fault::forbidden()
            .on(&Gvr::core("pods"))
            .subresource("exec")
            .times(1),
    );
    let mut shell = core.handle.exec(ExecRequest::shell(CONTEXT, "demo", WEB));
    let snap = until_exec(&mut shell, "the failure", |s| s.state.is_finished()).await;
    match &snap.state {
        ExecState::Failed(failure) => {
            assert_eq!(failure.kind, ExecFailureKind::Server, "{failure}");
            assert!(
                failure.contains("cannot get resource \"pods/exec\""),
                "{failure}"
            );
        }
        other => panic!("{other:?}"),
    }
}

// covers UP-41
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_proxy_that_strips_the_upgrade_is_an_upgrade_failure() {
    let server = FakeApiServer::start().await.unwrap();
    let core = Core::start(&server, Some("demo")).await;
    server.inject(Fault::strip_upgrade().times(1));
    let mut shell = core.handle.exec(ExecRequest::shell(CONTEXT, "demo", WEB));
    let snap = until_exec(&mut shell, "the failure", |s| s.state.is_finished()).await;
    match &snap.state {
        ExecState::Failed(failure) => {
            assert_eq!(failure.kind, ExecFailureKind::Upgrade, "{failure}");
            assert!(failure.contains("Upgrade request required"), "{failure}");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(server.exec_requests().len(), 1);
}

// covers UP-41
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stopped_container_fails_with_the_kubelets_reason_before_or_after_the_upgrade() {
    for kubelet_websockets in [true, false] {
        let server = FakeApiServer::start_with(Options {
            kubelet_websockets,
            ..Options::default()
        })
        .await
        .unwrap();
        let core = Core::start(&server, Some("demo")).await;
        let mut shell = core
            .handle
            .exec(ExecRequest::shell(CONTEXT, "demo", "fixture-job-qd9jf"));
        let snap = until_exec(&mut shell, "the failure", |s| s.state.is_finished()).await;
        // After the upgrade the status says why; before it, the kubelet's plain-text reason,
        // which kube wraps as an unparsed body, is read as the server's too.
        let ExecState::Failed(failure) = &snap.state else {
            panic!("{kubelet_websockets}: {:?}", snap.state);
        };
        assert_eq!(
            failure.kind,
            ExecFailureKind::Server,
            "{kubelet_websockets}: {failure}"
        );
        assert!(
            failure.contains("container not found (\"job\")"),
            "{kubelet_websockets}: {failure}"
        );
        // Not a missing shell: `/bin/sh` is not tried.
        assert_eq!(server.exec_requests().len(), 1, "{kubelet_websockets}");
        assert_eq!(
            server.exec_sessions().len(),
            usize::from(!kubelet_websockets)
        );
    }
}

// covers UP-41, UP-42
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn closing_or_dropping_a_shell_closes_its_connection() {
    let server = FakeApiServer::start().await.unwrap();
    let core = Core::start(&server, Some("demo")).await;

    // Dropped, as closing a dock tab does. The pod is sent nothing, neither Ctrl-C nor Ctrl-D: only
    // what was typed before.
    let mut shell = core.handle.exec(ExecRequest::shell(CONTEXT, "demo", WEB));
    until_exec(&mut shell, "bash", |s| s.state == running("bash")).await;
    server.wait_for_exec_sessions(1, WAIT).await.unwrap();
    let fake = server.last_exec().unwrap();
    shell.write(b"yes\r".to_vec()).unwrap();
    fake.wait_for_stdin(b"yes\r", WAIT).await.unwrap();
    drop(shell);
    assert_eq!(fake.wait_for_end(WAIT).await.unwrap(), ExecEnd::ClientGone);
    assert_eq!(fake.stdin(), b"yes\r");
    server.wait_for_exec_sessions(0, WAIT).await.unwrap();

    // Closed explicitly.
    let mut shell = core.handle.exec(ExecRequest::shell(CONTEXT, "demo", WEB));
    until_exec(&mut shell, "bash", |s| s.state == running("bash")).await;
    server.wait_for_exec_sessions(1, WAIT).await.unwrap();
    let fake = server.last_exec().unwrap();
    shell.write(b"yes\r".to_vec()).unwrap();
    fake.wait_for_stdin(b"yes\r", WAIT).await.unwrap();
    shell.close();
    assert_eq!(fake.wait_for_end(WAIT).await.unwrap(), ExecEnd::ClientGone);
    assert_eq!(fake.stdin(), b"yes\r");
    server.wait_for_exec_sessions(0, WAIT).await.unwrap();
    assert_eq!(server.exec_sessions().len(), 2);
}

// covers UP-15
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_app_reads_logs_and_events_as_written() {
    // People see their own cluster's text unchanged: redaction is for logs Flint writes.
    let server = FakeApiServer::start().await.unwrap();
    let token = "Authorization: Bearer s3cr3t-t0ken-value-0123";
    let url = "https://bot:hunter2@registry.example.com";
    server.set_log("demo", "web-69c6f74b8b-qv4xv", &format!("{token}\n"));
    server.set_object(
        &server.gvr("events"),
        serde_json::json!({
            "apiVersion": "v1",
            "kind": "Event",
            "metadata": {"name": "web.pull", "namespace": "demo"},
            "involvedObject": {"kind": "Pod", "name": "web-69c6f74b8b-qv4xv", "namespace": "demo"},
            "reason": "Failed",
            "message": format!("Failed to pull from {url}"),
            "type": "Warning",
        }),
    );

    let core = Core::start(&server, Some("demo")).await;
    let target = LogTarget {
        namespace: "demo".into(),
        pod: "web-69c6f74b8b-qv4xv".into(),
        container: None,
    };
    let mut session = core
        .handle
        .open_logs(CONTEXT, target, LogOptions::default());
    let snap = until_log(&mut session, "the line", |s| !s.lines.is_empty()).await;
    assert_eq!(log_texts(&snap), [token]);

    let dir = tempfile::tempdir().unwrap();
    let loaded = kubeconfig_of(&server, dir.path());
    let (client, _) = cluster::connect_and_check(&loaded.merged, CONTEXT, WAIT)
        .await
        .unwrap();
    let (events, _) = read::events(
        &client,
        &read::EventQuery {
            namespace: Some("demo".into()),
            involved: Some(read::InvolvedObject {
                kind: None,
                name: Some("web-69c6f74b8b-qv4xv".into()),
            }),
            field_selector: None,
            fetch_limit: None,
        },
    )
    .await
    .unwrap();
    assert!(
        events
            .iter()
            .any(|e| e.message.as_deref().is_some_and(|m| m.contains(url))),
        "{events:?}"
    );
}

/// Events about objects never get an answer: the server accepts the list and stalls. Only the
/// detail reads' own requests, in their namespace, so a cluster-wide list can't take the stall.
fn stall_events(server: &FakeApiServer) {
    server.inject(
        Fault::delay(Duration::from_secs(3600))
            .on(&Gvr::core("events"))
            .in_namespace("demo")
            .verb(Verb::List),
    );
}

/// Waits up to `within` until the fake server is handling exactly `count` requests.
async fn until_in_flight(server: &FakeApiServer, count: usize, within: Duration, what: &str) {
    tokio::time::timeout(within, async {
        while server.requests_in_flight() != count {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!("{what}: requests in flight did not reach {count} within {within:?}")
    });
}

/// How many detail reads' events requests have reached the fake server.
fn events_requests(server: &FakeApiServer) -> usize {
    server
        .arrivals()
        .iter()
        .filter(|r| r.path == "/api/v1/namespaces/demo/events")
        .count()
}

/// Waits until `count` events requests have arrived and the server holds exactly those: the
/// detail reads got past their object and stalled on the events.
async fn until_events_stalled(server: &FakeApiServer, count: usize, held: usize, what: &str) {
    tokio::time::timeout(WAIT, async {
        while events_requests(server) < count || server.requests_in_flight() != held {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{what}: never stalled on the events"));
}

/// Far shorter than `read::DETAIL_TIMEOUT`, so a read let go only by its deadline fails here.
const GIVEN_UP: Duration = Duration::from_secs(5);

// covers UP-23: a closed detail pane stops its read, and with it the object it holds (#258).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropping_a_detail_request_cancels_its_read() {
    let server = FakeApiServer::start().await.unwrap();
    stall_events(&server);
    let core = Core::start(&server, None).await;
    let deployments = KindId::new("apps", "deployments");
    let fetch = core
        .handle
        .fetch_object(CONTEXT, &deployments, Some("demo"), "web");
    // The object came back; the events request is held.
    until_events_stalled(&server, 1, 1, "web's detail").await;
    // The pane closes: nobody waits for the answer any more.
    drop(fetch);
    until_in_flight(&server, 0, GIVEN_UP, "the stalled events request given up").await;
}

// covers UP-23: stepping through many rows on a stalled server leaves no reads behind (#258).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stepping_through_rows_leaves_no_detail_reads_behind() {
    let server = FakeApiServer::start().await.unwrap();
    stall_events(&server);
    let core = Core::start(&server, None).await;
    let pods = KindId::pods();
    let names: Vec<String> = server
        .rows(&Gvr::core("pods"))
        .into_iter()
        .filter(|r| r.namespace() == Some("demo"))
        .map(|r| r.name().to_string())
        .collect();
    assert!(names.len() >= 5, "{names:?}");
    // Each row visited asks for its detail, and the next one replaces it.
    for round in 0..4 {
        for name in &names {
            let asked = events_requests(&server) + 1;
            let fetch = core.handle.fetch_object(CONTEXT, &pods, Some("demo"), name);
            until_events_stalled(&server, asked, 1, &format!("round {round}: {name}")).await;
            drop(fetch);
            until_in_flight(
                &server,
                0,
                GIVEN_UP,
                &format!("round {round}: {name} given up"),
            )
            .await;
        }
    }
    // Several at once, then all closed.
    let asked = events_requests(&server) + names.len();
    let fetches: Vec<_> = names
        .iter()
        .map(|name| core.handle.fetch_object(CONTEXT, &pods, Some("demo"), name))
        .collect();
    until_events_stalled(&server, asked, names.len(), "every row").await;
    drop(fetches);
    until_in_flight(&server, 0, GIVEN_UP, "every read given up").await;
}

// covers UP-23: events that never come still show the object, with why they are missing (#258).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stalled_events_request_returns_the_object_after_the_deadline() {
    let server = FakeApiServer::start().await.unwrap();
    stall_events(&server);
    let client = server.client().await.unwrap();
    let kinds = read::discover_kinds(&client).await.unwrap().kinds;
    let deployments = kinds.iter().find(|k| k.plural() == "deployments").unwrap();
    let started = std::time::Instant::now();
    // Bounded here too: without a working deadline the read would wait out the fault's hour.
    let detail = tokio::time::timeout(
        Duration::from_secs(10),
        read::object_detail_within(
            &client,
            deployments,
            Some("demo"),
            "web",
            Duration::from_secs(1),
        ),
    )
    .await
    .expect("the deadline ends the read")
    .expect("the object, despite the events");
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(detail.object["kind"], "Deployment");
    assert!(detail.events.is_empty());
    let error = detail.events_error.expect("why the events are missing");
    assert!(error.contains("timed out"), "{error}");
    // Timing out dropped the events request.
    until_in_flight(&server, 0, GIVEN_UP, "the timed-out events request").await;
}

// covers UP-06 (#255): a reader that never reads holds a bounded queue while the core reloads
// kubeconfig and rediscovers the cluster again and again (each confirmed against the server, not
// through that reader), and what it then reads is the latest: the last list, and discovery of
// the slot that list names.
#[tokio::test]
async fn an_unread_event_queue_stays_bounded_through_reloads_and_discoveries() {
    let server = FakeApiServer::start().await.unwrap();
    let core = Core::start(&server, None).await;
    let events = core.handle.events();
    let kubeconfig = core.dir.path().join("kubeconfig");
    let discoveries = || {
        server
            .requests()
            .iter()
            .filter(|r| r.path == "/api" || r.path == "/apis")
            .count()
    };
    let runs = 8;
    for n in 0..runs {
        // A new namespace changes the context: a new slot, connected and discovered again.
        server
            .write_kubeconfig(&kubeconfig, Some(&format!("ns-{n}")))
            .unwrap();
        let before = discoveries();
        core.handle.send(Command::ReloadKubeconfig);
        tokio::time::timeout(WAIT, async {
            loop {
                if discoveries() > before && core.handle.discovery(CONTEXT).await.is_some() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("rediscovered");
    }
    // The list, the active cluster, its connection (both phases), its discovery, settings and
    // the cluster store's state at most: not one per run.
    assert!(events.len() <= 7, "{} events queued", events.len());
    let mut generation = None;
    let mut discovered = None;
    while !events.is_empty() {
        match events.recv().await.unwrap() {
            Event::ClustersChanged(snapshot) => {
                let summary = &snapshot.clusters[0];
                assert_eq!(summary.info.namespace.as_deref(), Some("ns-7"));
                generation = Some(summary.generation);
            }
            Event::DiscoveryChanged {
                generation: of,
                discovery,
                ..
            } => discovered = Some((of, discovery.is_some())),
            _ => {}
        }
    }
    let generation = generation.expect("the list");
    assert_eq!(
        discovered,
        Some((generation, true)),
        "the last slot's discovery"
    );
}

const UNPARSABLE: &str = "apiVersion: v1\nkind: Config\nclusters:\n- name: [";

/// Breaks `file` and waits for the load that reports it.
async fn break_kubeconfig(core: &Core, file: &Path) {
    let events = core.handle.events();
    std::fs::write(file, UNPARSABLE).unwrap();
    core.handle.send(Command::ReloadKubeconfig);
    tokio::time::timeout(WAIT, async {
        loop {
            if let Event::ClustersChanged(snapshot) = events.recv().await.unwrap()
                && !snapshot.errors.is_empty()
            {
                break;
            }
        }
    })
    .await
    .expect("the load reports the broken file");
}

/// A kubeconfig for `server` under `context`, with `user` as its user entry.
fn kubeconfig_with_user(server: &FakeApiServer, context: &str, user: serde_json::Value) -> String {
    let mut config = serde_json::to_value(server.kubeconfig_named(context, Some("demo"))).unwrap();
    config["users"][0]["user"] = user;
    config.to_string()
}

/// A core on two files giving `context` different tokens, active on the first. Broken, that file
/// leaves the second's definition showing, which pauses the context.
/// Waits until each of the eight kinds an overview needs has `open` watches or not.
async fn until_overview_watches(server: &FakeApiServer, open: bool, what: &str) {
    let kinds = [
        Gvr::core("pods"),
        Gvr::core("nodes"),
        Gvr::new("batch", "v1", "jobs"),
        Gvr::new("apps", "v1", "deployments"),
        Gvr::new("apps", "v1", "statefulsets"),
        Gvr::new("apps", "v1", "daemonsets"),
        Gvr::new("apps", "v1", "replicasets"),
        Gvr::new("autoscaling", "v2", "horizontalpodautoscalers"),
    ];
    tokio::time::timeout(WAIT, async {
        while !kinds
            .iter()
            .all(|kind| (server.open_watches(kind) > 0) == open)
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{what}: never reached"));
}

// covers UP-25: in On view the selected cluster still finds problems with no overview open
// (#715), a Pod Pending for longer than the default threshold among them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn in_on_view_problems_are_found_with_no_overview_open() {
    use flint_core::problems::ProblemKind;
    // The server's time runs a minute past the default threshold behind, so a pod it creates now
    // has been Pending that long.
    let threshold = flint_core::ThresholdMetric::PendingPodSeconds.default_value();
    let server = FakeApiServer::start_with(Options {
        now: Some(std::time::SystemTime::now() - Duration::from_secs(u64::from(threshold) + 60)),
        ..Options::default()
    })
    .await
    .unwrap();
    server.add_pod(FakePod::from_json(serde_json::json!({
        "apiVersion": "v1",
        "kind": "Pod",
        "metadata": {"name": "stuck", "namespace": "demo", "uid": "stuck-uid"},
        "spec": {"containers": [{"name": "app", "image": "busybox:1.37.0"}]},
        "status": {"phase": "Pending"},
    })));
    let core = Core::start(&server, None).await;
    core.handle.discovery(CONTEXT).await.expect("connected");
    until_overview_watches(&server, true, "watching with no overview").await;
    let pending = |core: &Core| {
        core.handle.telemetry(CONTEXT).is_some_and(|feed| {
            feed.snapshot
                .problems
                .iter()
                .any(|problem| problem.kind() == ProblemKind::PodPending)
        })
    };
    tokio::time::timeout(WAIT, async {
        while !pending(&core) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the Pending pod is counted");

    assert_eq!(server.open_watches(&Gvr::core("pods")), 1, "one feed");
    assert!(server.writes().is_empty());
}

/// Points `file`'s context at `server` and returns the slot generation of the load.
async fn point_at(core: &Core, file: &Path, server: &FakeApiServer, namespace: &str) -> u64 {
    let events = core.handle.events();
    let config = serde_json::to_value(server.kubeconfig_named(CONTEXT, Some(namespace))).unwrap();
    let url = config["clusters"][0]["cluster"]["server"]
        .as_str()
        .unwrap()
        .to_owned();
    std::fs::write(file, config.to_string()).unwrap();
    core.handle.reload_kubeconfig().await.unwrap();
    tokio::time::timeout(WAIT, async {
        loop {
            if let Event::ClustersChanged(snapshot) = events.recv().await.unwrap()
                && let Some(summary) = snapshot
                    .clusters
                    .iter()
                    .find(|c| c.info.name == CONTEXT && c.info.server.as_deref() == Some(&url))
            {
                return summary.generation;
            }
        }
    })
    .await
    .expect("the load is reported")
}

/// Opens an overview on `generation` and waits until it reads that slot's own feed. `point_at`
/// returns before the new slot has connected, and the previous definition's watches may still be
/// closing on their server, so server-side watch counts alone do not show the slot is up.
async fn open_own_feed(core: &Core, generation: u64) -> flint_core::OverviewInterest {
    let open = core.handle.open_overview_on(CONTEXT, generation);
    open.registered().await;
    tokio::time::timeout(WAIT, async {
        while open.telemetry().is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the slot's own feed is up");
    open
}

// An overview belongs to the slot it was opened on: the context's next definition is not read.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_overview_reads_nothing_from_a_replaced_context() {
    let (first, second) = (
        FakeApiServer::start().await.unwrap(),
        FakeApiServer::start().await.unwrap(),
    );
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("kubeconfig");
    let config = serde_json::to_value(first.kubeconfig_named(CONTEXT, Some("demo"))).unwrap();
    std::fs::write(&file, config.to_string()).unwrap();
    let core = Core::start_on(dir, vec![file.clone()], Settings::default()).await;
    let original = point_at(&core, &file, &first, "other").await;
    // Problem detection runs in On view (#715), so a replaced definition had a feed of its own on
    // its server, with watches that can still be closing. Only an overview that reads the slot's
    // own feed shows the slot is connected.
    let open = open_own_feed(&core, original).await;
    until_overview_watches(&first, true, "the first server's feed").await;

    let replacement = point_at(&core, &file, &second, "demo").await;
    assert_ne!(replacement, original);
    let current = open_own_feed(&core, replacement).await;
    until_overview_watches(&second, true, "the replacement's feed").await;
    assert!(core.handle.telemetry(CONTEXT).is_some());
    assert!(open.telemetry().is_none(), "opened before the move");

    let late = core.handle.open_overview_on(CONTEXT, original);
    late.registered().await;
    assert!(late.telemetry().is_none(), "asked for after the move");

    assert!(current.telemetry().is_some(), "the replacement's own");
    assert!(first.writes().is_empty() && second.writes().is_empty());
}

async fn core_on_two_definitions(server: &FakeApiServer, context: &str) -> (Core, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let (first, second) = (dir.path().join("first"), dir.path().join("second"));
    let token = |t: &str| serde_json::json!({ "token": t });
    std::fs::write(&first, kubeconfig_with_user(server, context, token("a"))).unwrap();
    std::fs::write(&second, kubeconfig_with_user(server, context, token("b"))).unwrap();
    let paths = vec![first.clone(), second];
    let core = Core::start_on_context(dir, paths, Settings::default(), context).await;
    (core, first)
}

/// An exec plugin whose credential is about to expire, so any new request runs it again, and the
/// file that counts its runs.
fn expiring_plugin(dir: &Path) -> (PathBuf, PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let runs = dir.join("plugin-runs");
    let script = dir.join("plugin.sh");
    let body = format!(
        "#!/bin/sh\necho run >> '{}'\n\
         exp=$(date -u -d '+1 second' +%Y-%m-%dT%H:%M:%SZ 2>/dev/null \
         || date -u -v+1S +%Y-%m-%dT%H:%M:%SZ)\n\
         printf '{{\"apiVersion\":\"client.authentication.k8s.io/v1\",\
         \"kind\":\"ExecCredential\",\
         \"status\":{{\"token\":\"t\",\"expirationTimestamp\":\"%s\"}}}}' \"$exp\"\n",
        runs.display()
    );
    std::fs::write(&script, body).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    (script, runs)
}

fn plugin_runs(file: &Path) -> usize {
    std::fs::read_to_string(file).map_or(0, |runs| runs.lines().count())
}

// covers UP-06: a held context with a client starts no new read and runs no plugin. A log stream
// that was already open goes on, and what was asked for works again when the file is back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_held_context_starts_no_new_read_and_its_open_log_goes_on() {
    let server = FakeApiServer::start().await.unwrap();
    server.add_pod(FakePod::new("demo", "talker", &["app"]).label("app", "talker"));
    server.add_pod(FakePod::new("demo", "other", &["app"]).label("app", "other"));
    let dir = tempfile::tempdir().unwrap();
    let (script, runs) = expiring_plugin(dir.path());
    let file = dir.path().join("kubeconfig");
    let user = serde_json::json!({ "exec": {
        "apiVersion": "client.authentication.k8s.io/v1",
        "command": script.to_str().unwrap(),
        "interactiveMode": "Never",
    }});
    let yaml = kubeconfig_with_user(&server, CONTEXT, user);
    std::fs::write(&file, &yaml).unwrap();
    let core = Core::start_on(dir, vec![file.clone()], Settings::default()).await;

    let log_target = |pod: &str| LogTarget {
        namespace: "demo".into(),
        pod: pod.into(),
        container: None,
    };
    let talker = ContainerLog::new("demo", "talker");
    let mut running = core
        .handle
        .open_logs(CONTEXT, log_target("talker"), LogOptions::default());
    until_log(&mut running, "streaming", |s| {
        s.state == LogState::Streaming
    })
    .await;
    server.wait_for_log_streams(1, WAIT).await.unwrap();

    break_kubeconfig(&core, &file).await;
    // Past the credential's expiry: a request now would have to run the plugin.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let plugin_before = plugin_runs(&runs);
    let new_reads = |s: &FakeApiServer| {
        s.requests()
            .iter()
            .filter(|r| {
                r.query.contains("labelSelector")
                    || r.path.ends_with("/pods/other")
                    || r.path.ends_with("/pods/other/log")
            })
            .count()
    };
    let reads_before = new_reads(&server);

    let selector = || PodSet::Selector("app=other".into());
    let listed = core
        .handle
        .workload_pods(CONTEXT, "demo", selector(), Freshness::Current)
        .await;
    assert_eq!(
        listed.unwrap_err(),
        format!("\"{CONTEXT}\" is not connected")
    );
    let fetched = core
        .handle
        .fetch_object(CONTEXT, &KindId::new("", "pods"), Some("demo"), "other")
        .await;
    assert_eq!(
        fetched.unwrap_err(),
        format!("\"{CONTEXT}\" is not connected")
    );
    let mut opened = core
        .handle
        .open_logs(CONTEXT, log_target("other"), LogOptions::default());
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_ne!(opened.latest().state, LogState::Streaming);
    assert_eq!(new_reads(&server), reads_before, "no new read went out");
    assert_eq!(plugin_runs(&runs), plugin_before, "the plugin did not run");

    assert!(server.append_log(&talker, "still here\n") >= 1);
    until_log(&mut running, "the open stream", |s| {
        log_texts(s).iter().any(|line| line == "still here")
    })
    .await;

    std::fs::write(&file, &yaml).unwrap();
    core.handle.send(Command::ReloadKubeconfig);
    tokio::time::timeout(WAIT, async {
        while core
            .handle
            .workload_pods(CONTEXT, "demo", selector(), Freshness::Current)
            .await
            .is_err()
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("reads work again once the file is back");
    until_log(&mut opened, "the session opened meanwhile", |s| {
        s.state == LogState::Streaming
    })
    .await;
}

// covers UP-06: a namespace filter set while a context is held starts no list there, and applies
// when the same definition comes back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_namespace_filter_set_while_held_waits_for_the_file() {
    let server = FakeApiServer::start().await.unwrap();
    let secrets = Gvr::core("secrets");
    server.inject(
        Fault::forbidden()
            .on(&secrets)
            .verb(Verb::List)
            .verb(Verb::Watch)
            .cluster_wide(),
    );
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("kubeconfig");
    server.write_kubeconfig(&file, Some("demo")).unwrap();
    let yaml = std::fs::read_to_string(&file).unwrap();
    let core = Core::start_on(dir, vec![file.clone()], Settings::default()).await;
    let mut sub = core.subscribe(&KindId::new("", "secrets"));
    until(&mut sub, "limited to the namespace", |s| {
        s.state == SyncState::Synced && s.limited_to.is_some()
    })
    .await;

    break_kubeconfig(&core, &file).await;
    let listed = |s: &FakeApiServer| {
        s.requests()
            .iter()
            .filter(|r| r.path.contains("/namespaces/kube-system/secrets"))
            .count()
    };
    core.handle.send(Command::SetNamespaceFilter {
        cluster: CONTEXT.into(),
        namespaces: vec!["kube-system".into()],
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(listed(&server), 0, "no lane starts while held");

    std::fs::write(&file, &yaml).unwrap();
    core.handle.send(Command::ReloadKubeconfig);
    tokio::time::timeout(WAIT, async {
        while listed(&server) == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the remembered filter applies when the file is back");
}

// covers UP-06: a shell on a paused context is refused as stale, not as an unreachable cluster.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_shell_on_a_paused_context_reports_it_stale() {
    let server = FakeApiServer::start().await.unwrap();
    let (core, first) = core_on_two_definitions(&server, CONTEXT).await;
    break_kubeconfig(&core, &first).await;
    let request = ExecRequest::shell(CONTEXT, "demo", "web").at(Some(server.url()));
    let mut shell = core.handle.exec(request);
    let state = tokio::time::timeout(WAIT, async {
        loop {
            let snapshot = shell.latest();
            if snapshot.state.is_finished() {
                break snapshot.state.clone();
            }
            shell.changed().await;
        }
    })
    .await
    .expect("the shell is refused");
    let ExecState::Failed(failure) = state else {
        panic!("the shell did not fail: {state:?}");
    };
    assert_eq!(failure.kind, ExecFailureKind::NotStartedStale);
}

// covers UP-06, UP-54: a protected context keeps its own refusal while paused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_protected_paused_context_is_refused_as_protected() {
    let server = FakeApiServer::start().await.unwrap();
    server.set_object(&deployments(), editable("5000", serde_json::json!({})));
    let (core, first) = core_on_two_definitions(&server, REMOTE_CONTEXT).await;
    break_kubeconfig(&core, &first).await;
    let target = WriteTarget {
        cluster: REMOTE_CONTEXT.into(),
        ..write_target(&server)
    };
    let refused = core.handle.review_write(target, three_replicas()).await;
    assert_eq!(
        refused.unwrap_err(),
        WriteError::Refused(WriteRefusal::Protected {
            cluster: REMOTE_CONTEXT.into(),
        })
    );
    assert_eq!(puts(&server), (0, 0), "nothing was sent");
}

/// Writes `yaml` to `file` and waits for the load that finds no broken file.
async fn restore_kubeconfig(core: &Core, file: &Path, yaml: &str) {
    let events = core.handle.events();
    std::fs::write(file, yaml).unwrap();
    core.handle.send(Command::ReloadKubeconfig);
    tokio::time::timeout(WAIT, async {
        loop {
            if let Event::ClustersChanged(snapshot) = events.recv().await.unwrap()
                && snapshot.errors.is_empty()
            {
                break;
            }
        }
    })
    .await
    .expect("the load finds the file readable");
}

// covers UP-06: a quiet watch tells its subscribers once when a pause ends on the same
// definition, so a pane that failed during the pause fetches again. Nothing is told while the
// pause lasts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pause_ending_on_the_same_definition_tells_a_quiet_watch() {
    let server = FakeApiServer::start().await.unwrap();
    server.add_pod(FakePod::new("demo", "web", &["app"]));
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("kubeconfig");
    let yaml = kubeconfig_with_user(&server, CONTEXT, serde_json::json!({ "token": "a" }));
    std::fs::write(&file, &yaml).unwrap();
    let core = Core::start_on(dir, vec![file.clone()], Settings::default()).await;
    let mut pods = core.handle.subscribe(CONTEXT, &KindId::pods());
    let synced = until(&mut pods, "synced", |s| s.state == SyncState::Synced).await;
    let kind = KindId::pods();
    let fetch = || {
        core.handle
            .fetch_object(CONTEXT, &kind, Some("demo"), "web")
    };
    fetch().await.expect("connected");

    break_kubeconfig(&core, &file).await;
    let refused = fetch().await.unwrap_err();
    assert!(refused.contains("not connected"), "{refused}");
    pods.latest();
    assert!(
        tokio::time::timeout(Duration::from_millis(400), pods.changed())
            .await
            .is_err(),
        "nothing is published while paused"
    );

    restore_kubeconfig(&core, &file, &yaml).await;
    tokio::time::timeout(WAIT, pods.changed())
        .await
        .expect("the end of the pause is published");
    let told = pods.latest();
    assert_eq!(told.revision, synced.revision, "the same rows");
    assert_eq!(told.state, SyncState::Synced);
    assert!(told.version > synced.version);
    fetch().await.expect("reads work again");
    assert!(
        tokio::time::timeout(Duration::from_millis(400), pods.changed())
            .await
            .is_err(),
        "told once"
    );
}

/// The OpenAPI paths `server` was sent for one read of apps/v1, once the read succeeds.
async fn schema_paths(core: &Core, server: &FakeApiServer) -> Vec<String> {
    tokio::time::timeout(WAIT, async {
        loop {
            let before = server.requests().len();
            if core.handle.fetch_schemas(CONTEXT, "apps/v1").await.is_ok() {
                return server
                    .requests()
                    .split_off(before)
                    .into_iter()
                    .map(|r| r.path)
                    .filter(|path| path.starts_with("/openapi/"))
                    .collect();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the schema is read")
}

// covers UP-50: a kept schema document ends with its connection. A reconnect reads it again, and
// a re-pointed context never gets the old server's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_kept_schema_ends_with_its_connection() {
    let old = FakeApiServer::start().await.unwrap();
    let new = FakeApiServer::start().await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("kubeconfig");
    let token = serde_json::json!({ "token": "a" });
    std::fs::write(&file, kubeconfig_with_user(&old, CONTEXT, token.clone())).unwrap();
    let core = Core::start_on(dir, vec![file.clone()], Settings::default()).await;
    let both = ["/openapi/v3", "/openapi/v3/apis/apps/v1"];
    assert_eq!(schema_paths(&core, &old).await, both);
    assert_eq!(schema_paths(&core, &old).await, both[..1], "kept");

    core.handle.send(Command::DisconnectCluster(CONTEXT.into()));
    tokio::time::timeout(WAIT, async {
        while core.handle.fetch_schemas(CONTEXT, "apps/v1").await.is_ok() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the cluster disconnects");
    core.handle.send(Command::Activate(CONTEXT.into()));
    assert_eq!(schema_paths(&core, &old).await, both, "a new connection");

    // Both servers name the same hash: only the connection tells their documents apart.
    restore_kubeconfig(&core, &file, &kubeconfig_with_user(&new, CONTEXT, token)).await;
    core.handle.send(Command::Activate(CONTEXT.into()));
    assert_eq!(schema_paths(&core, &new).await, both, "another server");
}

// covers UP-06: a pause ending on another definition reuses nothing: what the subscribers see
// next is a new list, never the old rows published again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pause_ending_on_a_changed_definition_republishes_nothing() {
    let server = FakeApiServer::start().await.unwrap();
    server.add_pod(FakePod::new("demo", "web", &["app"]));
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("kubeconfig");
    let token = |t: &str| serde_json::json!({ "token": t });
    let yaml = kubeconfig_with_user(&server, CONTEXT, token("a"));
    std::fs::write(&file, &yaml).unwrap();
    let core = Core::start_on(dir, vec![file.clone()], Settings::default()).await;
    let mut pods = core.handle.subscribe(CONTEXT, &KindId::pods());
    let synced = until(&mut pods, "synced", |s| s.state == SyncState::Synced).await;

    break_kubeconfig(&core, &file).await;
    pods.latest();
    let changed = kubeconfig_with_user(&server, CONTEXT, token("b"));
    restore_kubeconfig(&core, &file, &changed).await;
    tokio::time::timeout(WAIT, async {
        loop {
            assert!(pods.changed().await, "core running");
            let snapshot = pods.latest();
            assert_ne!(snapshot.revision, synced.revision, "the old rows came back");
            if snapshot.state == SyncState::Synced {
                break;
            }
        }
    })
    .await
    .expect("the new definition lists again");
}

// covers UP-50: the YAML editor's schemas are read by GET alone, from the document the index
// names, and find a wrong type in a recorded Deployment.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_editors_schemas_are_read_by_get_alone() {
    let server = FakeApiServer::start().await.unwrap();
    let core = Core::start(&server, Some("demo")).await;
    let before = server.requests().len();
    let schemas = core
        .handle
        .fetch_schemas(CONTEXT, "apps/v1")
        .await
        .expect("the apps/v1 schemas");
    let sent = server.requests().split_off(before);
    // The watches run on meanwhile: only the schema's requests are compared.
    let paths: Vec<&str> = sent
        .iter()
        .map(|r| r.path.as_str())
        .filter(|path| path.starts_with("/openapi/"))
        .collect();
    assert_eq!(
        paths,
        ["/openapi/v3", "/openapi/v3/apis/apps/v1"],
        "{sent:?}"
    );
    assert!(
        sent.iter().all(|r| r.method == http::Method::GET),
        "{sent:?}"
    );
    // The same connection keeps the document: only the index, which names its content, is
    // read again (#31).
    let before = server.requests().len();
    core.handle
        .fetch_schemas(CONTEXT, "apps/v1")
        .await
        .expect("the kept apps/v1 schemas");
    let again = server.requests().split_off(before);
    let paths: Vec<&str> = again
        .iter()
        .map(|r| r.path.as_str())
        .filter(|path| path.starts_with("/openapi/"))
        .collect();
    assert_eq!(paths, ["/openapi/v3"], "{again:?}");
    let yaml = "apiVersion: apps/v1\nkind: Deployment\nspec:\n  replicas: two\n  selector: {}\n  template: {}\n";
    let problems = flint_core::yaml_check::check(yaml, Some(&schemas));
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert_eq!(problems[0].line, 3);

    // A group the cluster does not serve: an error, and still no write.
    let missing = core.handle.fetch_schemas(CONTEXT, "example.dev/v1").await;
    assert!(missing.is_err());
    assert!(server.writes().is_empty(), "{:?}", server.writes());
}
