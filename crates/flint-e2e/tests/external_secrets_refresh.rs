//! Refreshing External Secrets (UP-131, ADR-0023) through the write gate, against the fake API
//! server: one `ExternalSecret`, and everything failing behind one store with a result per
//! target. No cluster needed.

use std::time::Duration;

use flint_core::external_secrets::refresh::{FORCE_SYNC, RefreshResult, RefreshTarget};
use flint_core::external_secrets::{StoreKey, StoreScope};
use flint_core::handle::{Command, Event};
use flint_core::write::{
    ReadBinding, ResourceChange, Stored, WriteAction, WriteError, WriteProposal,
};
use flint_core::{Settings, WriteRefusal};
use flint_e2e::fake_api::{CONTEXT, FakeApiServer, Fault, Gvr, Options, Verb};
use serde_json::{Value, json};

#[allow(dead_code, reason = "this binary uses only the started core")]
mod core_support;
mod eso_support;

use core_support::{Core, WAIT};
use eso_support::{GROUP, fixtures_with_operator};

const MERGE: &str = "application/merge-patch+json";

fn externalsecrets() -> Gvr {
    Gvr::new(GROUP, "v1", "externalsecrets")
}

/// A server serving the operator's kinds, with a failing `ExternalSecret` in `shop` for each of
/// `names`, all reading from the `vault` store.
async fn server_with(dir: &std::path::Path, names: &[&str]) -> FakeApiServer {
    let fixtures = dir.join("fixtures");
    fixtures_with_operator(&fixtures);
    let server = FakeApiServer::start_with(Options {
        fixtures,
        ..Options::default()
    })
    .await
    .unwrap();
    for name in names {
        server.set_object(
            &externalsecrets(),
            json!({
                "apiVersion": "external-secrets.io/v1",
                "kind": "ExternalSecret",
                "metadata": {"name": name, "namespace": "shop", "uid": format!("uid-{name}"),
                             "resourceVersion": "100", "annotations": {"team": "payments"}},
                "spec": {"secretStoreRef": {"name": "vault"}, "refreshInterval": "1h",
                         "target": {"name": format!("{name}-creds")}},
                "status": {"conditions": [{"type": "Ready", "status": "False",
                                           "reason": "SecretSyncedError"}]},
            }),
        );
    }
    server
}

fn target(name: &str) -> RefreshTarget {
    RefreshTarget {
        namespace: "shop".to_owned(),
        name: name.to_owned(),
        uid: Some(format!("uid-{name}")),
    }
}

fn vault() -> StoreKey {
    StoreKey {
        scope: StoreScope::Namespaced("shop".into()),
        name: "vault".into(),
    }
}

/// Has `name` read from the store `store` instead.
fn move_to_store(server: &FakeApiServer, name: &str, store: &str) {
    let mut moved = live(server, name);
    moved["spec"]["secretStoreRef"]["name"] = json!(store);
    server.set_object(&externalsecrets(), moved);
}

fn live(server: &FakeApiServer, name: &str) -> Value {
    server
        .object(&externalsecrets(), Some("shop"), name)
        .expect("the ExternalSecret")
}

fn annotations(server: &FakeApiServer, name: &str) -> Value {
    live(server, name)["metadata"]["annotations"].clone()
}

/// Every write sent since `from`, as (path, dry run, content type, body).
fn patches(server: &FakeApiServer, from: usize) -> Vec<(String, bool, String, Value)> {
    server.writes()[from..]
        .iter()
        .map(|w| {
            assert_eq!(w.method.as_str(), "PATCH", "{}", w.path);
            (
                w.path.clone(),
                w.is_dry_run(),
                w.content_type.clone(),
                w.json().unwrap(),
            )
        })
        .collect()
}

fn path(name: &str) -> String {
    format!("/apis/external-secrets.io/v1/namespaces/shop/externalsecrets/{name}")
}

/// The requests since `from` about `ExternalSecret`s other than the core's own lists and watches
/// of all `ExternalSecret`s and `ClusterExternalSecret`s (its problems), which run whenever the
/// context is connected and start again, in the background, after it is pointed elsewhere: what a
/// review reads and dry-runs, of any name in any namespace.
fn asked_about_one(server: &FakeApiServer, from: usize) -> Vec<String> {
    const ALL: [&str; 2] = [
        "/apis/external-secrets.io/v1/externalsecrets",
        "/apis/external-secrets.io/v1/clusterexternalsecrets",
    ];
    server.requests()[from..]
        .iter()
        .filter(|r| r.path.contains("externalsecrets"))
        .filter(|r| !(ALL.contains(&r.path.as_str()) && matches!(r.verb, Verb::List | Verb::Watch)))
        .map(|r| format!("{} {}", r.method, r.path))
        .collect()
}

impl Core {
    /// The core's read binding for `CONTEXT`, as the screen takes it when it opens.
    async fn read_pin(&self) -> ReadBinding {
        let events = self.handle.events();
        self.handle.send(Command::ReloadKubeconfig);
        tokio::time::timeout(WAIT, async {
            loop {
                if let Event::ClustersChanged(snapshot) = events.recv().await.expect("core running")
                    && let Some(cluster) = snapshot.clusters.iter().find(|c| c.info.name == CONTEXT)
                {
                    break ReadBinding {
                        pin: cluster.read_pin(),
                        slot: cluster.slot_binding(),
                    };
                }
            }
        })
        .await
        .expect("the cluster list")
    }

    /// Points the context at `server` and waits until it shows there, connected and discovered.
    async fn point_at(&self, server: &FakeApiServer) {
        self.point_at_with(server, None).await;
    }

    /// [`Self::point_at`], with `namespace` as the context's default namespace.
    async fn point_at_with(&self, server: &FakeApiServer, namespace: Option<&str>) {
        server
            .write_kubeconfig(&self.dir.path().join("kubeconfig"), namespace)
            .unwrap();
        let events = self.handle.events();
        self.handle.send(Command::ReloadKubeconfig);
        let url = server.url();
        tokio::time::timeout(WAIT, async {
            loop {
                if let Event::ClustersChanged(snapshot) = events.recv().await.expect("core running")
                    && snapshot.clusters.iter().any(|c| {
                        c.info.name == CONTEXT && c.info.server.as_deref() == Some(url.as_str())
                    })
                {
                    break;
                }
            }
            while self.handle.discovery(CONTEXT).await.is_none() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the context shows the server");
    }
}

// covers UP-131: refreshing one ExternalSecret is a server dry run at review and one write at
// run, each a JSON Merge Patch of `force-sync` alone (the Unix time, as the operator's docs set
// it), bound to its uid and to the `resourceVersion` its recheck read. Nothing else is sent or
// changed, and no Secret is read.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn up_131_one_refresh_sends_only_the_force_sync_annotation() {
    let dir = tempfile::tempdir().unwrap();
    let server = server_with(dir.path(), &["api"]).await;
    let core = Core::start_with(&server, None, Settings::default()).await;
    let pin = core.read_pin().await;
    let mut synced = live(&server, "api");
    // Ten minutes before the fixtures' now, which the server serves as ten minutes ago.
    synced["status"]["refreshTime"] = json!("2025-12-31T23:50:00Z");
    server.set_object(&externalsecrets(), synced);
    let read = live(&server, "api")["metadata"]["resourceVersion"].clone();
    let review = core
        .handle
        .review_write_on(
            target("api").write_target(CONTEXT, &pin),
            WriteProposal::RefreshExternalSecret { store: None },
            &pin,
        )
        .await
        .unwrap();
    let WriteAction::Resource(action) = review.action() else {
        panic!("a resource action");
    };
    assert_eq!(
        *action.change(),
        ResourceChange::RefreshExternalSecret {
            from: None,
            store: None
        }
    );
    assert!(
        server
            .requests()
            .iter()
            .any(|r| r.verb == Verb::Get && r.path == path("api")),
        "the review read the object"
    );
    let reviewed = patches(&server, 0);
    assert_eq!(reviewed.len(), 1, "the review sends only its dry run");
    assert!(reviewed[0].1, "a dry run");

    let outcome = core.handle.run_write(review.into_intent()).await.unwrap();
    assert!(!matches!(outcome.stored, Stored::Altered(_)), "{outcome:?}");
    let before = outcome
        .synced_before
        .expect("when it had last synced as the refresh was stored");
    let ago = k8s_openapi::jiff::Timestamp::now()
        .duration_since(before)
        .as_secs();
    assert!((590..700).contains(&ago), "{ago} s ago");
    let sent = patches(&server, 0);
    assert_eq!(sent.len(), 2, "{sent:?}");
    let (at, dry_run, content_type, body) = &sent[1];
    assert_eq!(
        (at.as_str(), *dry_run, content_type.as_str()),
        (path("api").as_str(), false, MERGE)
    );
    let stamp = body["metadata"]["annotations"][FORCE_SYNC]
        .as_str()
        .expect("the annotation sent")
        .to_owned();
    assert!(stamp.parse::<i64>().is_ok(), "a Unix time: {stamp}");
    assert_eq!(
        *body,
        json!({"metadata": {"uid": "uid-api", "resourceVersion": read,
                            "annotations": {FORCE_SYNC: stamp}}})
    );
    assert_eq!(
        annotations(&server, "api"),
        json!({"team": "payments", FORCE_SYNC: stamp})
    );
    assert_eq!(live(&server, "api")["spec"]["refreshInterval"], "1h");
    // Secrets only: the core's own watches of the operator's kinds (`secretstores` among them)
    // run beside the refresh.
    let secrets = Gvr::core("secrets");
    let asked: Vec<_> = server
        .requests()
        .into_iter()
        .filter(|r| r.is_about(&secrets) && !r.is_problem_feed_helm_read())
        .collect();
    assert!(asked.is_empty(), "no Secret was asked for: {asked:?}");
}

// covers UP-131: a store's refresh reviews every target and lists each, one gone since the
// screen read it with why; the run writes each once, in order, and says what became of each.
// One failing (a 500) and one refreshed elsewhere since the review (a conflict) do not stop the
// others, and nothing is retried.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn up_131_a_store_refresh_reports_a_result_per_target() {
    let dir = tempfile::tempdir().unwrap();
    let server = server_with(dir.path(), &["api", "cache", "gone", "web", "worker"]).await;
    let core = Core::start_with(&server, None, Settings::default()).await;
    let pin = core.read_pin().await;
    assert!(server.remove_object(&externalsecrets(), Some("shop"), "gone"));
    let names = ["api", "cache", "gone", "web", "worker"];
    let review = core
        .handle
        .review_refresh(
            CONTEXT,
            &pin,
            &vault(),
            names.iter().map(|n| target(n)).collect(),
        )
        .await
        .unwrap();
    let listed: Vec<(&str, bool)> = review
        .entries()
        .iter()
        .map(|e| (e.target().name.as_str(), e.review().is_ok()))
        .collect();
    assert_eq!(
        listed,
        [
            ("api", true),
            ("cache", true),
            ("gone", false),
            ("web", true),
            ("worker", true)
        ]
    );
    assert_eq!(review.runnable(), 4);
    assert_eq!(review.server(), Some(server.url().as_str()));
    let before = server.writes().len();
    assert_eq!(before, 4, "one dry run per target reviewed");
    assert!(server.writes().iter().all(|w| w.is_dry_run()));

    // `cache` is refreshed elsewhere since the review; `web`'s write fails once.
    let mut elsewhere = live(&server, "cache");
    elsewhere["metadata"]["annotations"][FORCE_SYNC] = json!("1");
    elsewhere["metadata"]["resourceVersion"] = json!("200");
    server.set_object(&externalsecrets(), elsewhere);
    server.inject(
        Fault::status(500)
            .on(&externalsecrets())
            .verb(Verb::Other)
            .named("web")
            .times(1),
    );
    let (tell, told) = std::sync::mpsc::channel();
    let results = core
        .handle
        .run_refresh_reporting(review, move |done| tell.send(done).unwrap())
        .await;
    assert_eq!(told.iter().collect::<Vec<_>>(), [1, 2, 3, 4, 5]);
    let summary: Vec<(&str, &str)> = results
        .iter()
        .map(|(target, result)| {
            let said = match result {
                RefreshResult::Refreshed(outcome) => {
                    assert_eq!(outcome.synced_before, None, "it never synced");
                    "refreshed"
                }
                RefreshResult::Failed(WriteError::Conflict) => "conflict",
                RefreshResult::Failed(_) => "failed",
                RefreshResult::NotReviewed(WriteError::Gone) => "gone",
                other => panic!("{other:?}"),
            };
            (target.name.as_str(), said)
        })
        .collect();
    assert_eq!(
        summary,
        [
            ("api", "refreshed"),
            ("cache", "conflict"),
            ("gone", "gone"),
            ("web", "failed"),
            ("worker", "refreshed"),
        ]
    );
    let written: Vec<String> = patches(&server, before)
        .into_iter()
        .map(|(at, dry_run, _, _)| {
            assert!(!dry_run);
            at
        })
        .collect();
    assert_eq!(
        written,
        [path("api"), path("web"), path("worker")],
        "one PATCH each, in order, never retried; the conflict is found before its PATCH"
    );
    assert_eq!(
        annotations(&server, "cache")[FORCE_SYNC],
        "1",
        "not overwritten"
    );
    assert!(annotations(&server, "web").get(FORCE_SYNC).is_none());
    assert!(annotations(&server, "worker").get(FORCE_SYNC).is_some());
}

// covers UP-131, UP-54: a cluster locked after the review stops the run at its first request:
// that target is refused and the ones after it are not tried. Nothing is written.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn up_131_a_lock_after_the_review_stops_the_run() {
    let dir = tempfile::tempdir().unwrap();
    let server = server_with(dir.path(), &["api", "worker"]).await;
    let settings = Settings {
        protect_local_clusters: true,
        ..Settings::default()
    };
    let core = Core::start_with(&server, None, settings).await;
    let pin = core.read_pin().await;
    let refresh = || {
        core.handle.review_refresh(
            CONTEXT,
            &pin,
            &vault(),
            vec![target("api"), target("worker")],
        )
    };
    let protected = WriteError::Refused(WriteRefusal::Protected {
        cluster: CONTEXT.to_owned(),
    });
    assert_eq!(refresh().await.unwrap_err(), protected);
    assert!(
        server.writes().is_empty(),
        "a protected cluster gets no dry run"
    );

    core.handle.unlock(CONTEXT, &server.url());
    let review = refresh().await.unwrap();
    assert_eq!(review.runnable(), 2);
    let before = server.writes().len();
    assert!(core.handle.lock(CONTEXT));
    let results = core.handle.run_refresh(review).await;
    assert_eq!(
        results,
        [
            (target("api"), RefreshResult::Failed(protected)),
            (target("worker"), RefreshResult::NotTried),
        ]
    );
    assert_eq!(server.writes().len(), before, "nothing was written");
}

// covers UP-131, UP-06: a refresh is bound to the connection the screen read on. A context moved
// and put back on the same server is another definition: the review is refused before any
// request, and a review made before the move is refused at its run. Neither server gets a write.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn up_131_a_refresh_is_bound_to_the_read_connection() {
    let dir = tempfile::tempdir().unwrap();
    let a = server_with(&dir.path().join("a"), &["api"]).await;
    let b = server_with(&dir.path().join("b"), &["api"]).await;
    let core = Core::start_with(&a, None, Settings::default()).await;
    let pin = core.read_pin().await;
    let reviewed = core
        .handle
        .review_refresh(CONTEXT, &pin, &vault(), vec![target("api")])
        .await
        .unwrap();
    let dry_runs = a.writes().len();

    core.point_at(&b).await;
    core.point_at(&a).await;
    let asked = a.requests().len();
    let single = core
        .handle
        .review_write_on(
            target("api").write_target(CONTEXT, &pin),
            WriteProposal::RefreshExternalSecret { store: None },
            &pin,
        )
        .await;
    assert_eq!(single.unwrap_err(), WriteError::ConnectionChanged);
    let store = core
        .handle
        .review_refresh(CONTEXT, &pin, &vault(), vec![target("api")])
        .await;
    assert_eq!(store.unwrap_err(), WriteError::ConnectionChanged);
    let read = asked_about_one(&a, asked);
    assert!(
        read.is_empty(),
        "refused before the object was read: {read:?}"
    );

    let results = core.handle.run_refresh(reviewed).await;
    assert_eq!(
        results,
        [(
            target("api"),
            RefreshResult::Failed(WriteError::ConnectionChanged)
        )]
    );
    assert_eq!(a.writes().len(), dry_runs, "only the review's dry run");
    assert!(b.writes().is_empty());

    let now = core.read_pin().await;
    core.handle
        .review_refresh(CONTEXT, &now, &vault(), vec![target("api")])
        .await
        .expect("a new read reviews on the context as it is now");
}

// covers UP-131: a cluster whose dry run refuses the patch (RBAC) lists the target with why, and
// the run neither tries it nor stores anything.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn up_131_a_refused_dry_run_is_listed_not_run() {
    let dir = tempfile::tempdir().unwrap();
    let server = server_with(dir.path(), &["api"]).await;
    server.inject(
        Fault::forbidden_as("patch")
            .on(&externalsecrets())
            .verb(Verb::Other),
    );
    let core = Core::start_with(&server, None, Settings::default()).await;
    let pin = core.read_pin().await;
    let review = core
        .handle
        .review_refresh(CONTEXT, &pin, &vault(), vec![target("api")])
        .await
        .unwrap();
    assert_eq!(review.runnable(), 0);
    let refused = review.entries()[0].review().unwrap_err().clone();
    assert!(
        matches!(&refused, WriteError::Failed(why) if why.contains("cannot patch")),
        "{refused:?}"
    );
    let results = core.handle.run_refresh(review).await;
    assert_eq!(
        results,
        [(target("api"), RefreshResult::NotReviewed(refused))]
    );
    assert!(annotations(&server, "api").get(FORCE_SYNC).is_none());
}

// covers UP-131, UP-06: a kubeconfig edit that keeps the server (here the context's default
// namespace; a user or certificate change alike) is another connection than the screen read on:
// the review is refused before any request.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn up_131_a_same_server_edit_refuses_the_refresh() {
    let dir = tempfile::tempdir().unwrap();
    let server = server_with(dir.path(), &["api"]).await;
    let core = Core::start_with(&server, None, Settings::default()).await;
    let pin = core.read_pin().await;
    core.point_at_with(&server, Some("demo")).await;
    let asked = server.requests().len();
    let result = core
        .handle
        .review_refresh(CONTEXT, &pin, &vault(), vec![target("api")])
        .await;
    assert_eq!(result.unwrap_err(), WriteError::ConnectionChanged);
    let read = asked_about_one(&server, asked);
    assert!(
        read.is_empty(),
        "refused before the object was read: {read:?}"
    );
    assert!(server.writes().is_empty());
}

// covers UP-131: a store's refresh writes only what still reads from that store. One moved to
// another store before the review is listed with why; one moved between the review and the run
// is a conflict, and is not written.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn up_131_a_store_refresh_skips_what_left_the_store() {
    let dir = tempfile::tempdir().unwrap();
    let server = server_with(dir.path(), &["api", "worker"]).await;
    let core = Core::start_with(&server, None, Settings::default()).await;
    let pin = core.read_pin().await;
    move_to_store(&server, "api", "other");
    let review = core
        .handle
        .review_refresh(
            CONTEXT,
            &pin,
            &vault(),
            vec![target("api"), target("worker")],
        )
        .await
        .unwrap();
    let refused = review.entries()[0].review().unwrap_err().clone();
    assert!(
        matches!(&refused, WriteError::Rejected(why) if why.contains("no longer reads from SecretStore vault")),
        "{refused:?}"
    );
    assert_eq!(review.runnable(), 1);
    let before = server.writes().len();
    move_to_store(&server, "worker", "other");
    let results = core.handle.run_refresh(review).await;
    assert_eq!(
        results,
        [
            (target("api"), RefreshResult::NotReviewed(refused)),
            (
                target("worker"),
                RefreshResult::Failed(WriteError::Conflict)
            ),
        ]
    );
    assert_eq!(server.writes().len(), before, "nothing was written");
}
