//! Engine and watch manager tests against a scripted fake API server.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::future::BoxFuture;
use futures::{FutureExt as _, StreamExt as _};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::source::{EventStream, Source, WatchRequest};
use super::*;
use crate::discovery::tests::kind;
use crate::read::KindInfo;
use crate::store::RefusalCause;
use crate::table::tests::pod_table;
use crate::table::{FetchError, WireEvent, WireObject};

type Push = mpsc::UnboundedSender<Result<WireEvent, FetchError>>;

/// What the next watch call of a kind returns.
enum WatchScript {
    /// A stream fed by the test through the sender handed out by [`Fake::stream_sender`].
    Live,
    Fail(FetchError),
}

#[derive(Default)]
struct FakeState {
    /// List responses per plural (or `plural/namespace` for one namespace); the last one
    /// repeats.
    lists: HashMap<String, VecDeque<Value>>,
    /// Keys (as for `lists`) whose lists fail with this error, before any scripted page.
    list_errors: HashMap<String, VecDeque<FetchError>>,
    watches: HashMap<String, VecDeque<WatchScript>>,
    senders: HashMap<String, Vec<Push>>,
    list_calls: HashMap<String, usize>,
    /// How long each list takes to answer.
    list_delay: Duration,
    watch_requests: HashMap<String, Vec<WatchRequest>>,
}

#[derive(Default)]
struct Fake {
    state: Mutex<FakeState>,
    streaming: AtomicBool,
    /// Watch streams currently open (dropped streams decrement it).
    open_streams: Arc<AtomicUsize>,
}

struct OpenGuard(Arc<AtomicUsize>);
impl Drop for OpenGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Fake {
    fn new() -> Arc<Self> {
        Arc::new(Fake::default())
    }
    fn list(&self, plural: &str, page: Value) {
        let mut s = self.state.lock().unwrap();
        s.lists.entry(plural.into()).or_default().push_back(page);
    }
    /// The next list of `key` fails with `error`.
    fn list_error(&self, key: &str, error: FetchError) {
        let mut s = self.state.lock().unwrap();
        s.list_errors
            .entry(key.into())
            .or_default()
            .push_back(error);
    }
    fn script(&self, plural: &str, script: WatchScript) {
        let mut s = self.state.lock().unwrap();
        s.watches
            .entry(plural.into())
            .or_default()
            .push_back(script);
    }
    fn list_calls(&self, plural: &str) -> usize {
        *self
            .state
            .lock()
            .unwrap()
            .list_calls
            .get(plural)
            .unwrap_or(&0)
    }
    fn watch_requests(&self, plural: &str) -> Vec<WatchRequest> {
        self.state
            .lock()
            .unwrap()
            .watch_requests
            .get(plural)
            .cloned()
            .unwrap_or_default()
    }
    /// The sender of the newest live stream of `plural`.
    fn sender(&self, plural: &str) -> Option<Push> {
        self.state
            .lock()
            .unwrap()
            .senders
            .get(plural)
            .and_then(|v| v.last().cloned())
    }
    fn open_streams(&self) -> usize {
        self.open_streams.load(Ordering::SeqCst)
    }
}

impl Source for Fake {
    fn list(
        &self,
        kind: &KindInfo,
        namespace: Option<&str>,
        _limit: Option<u32>,
        _token: Option<String>,
    ) -> BoxFuture<'static, Result<WireObject, FetchError>> {
        let key = key(kind, namespace);
        let mut s = self.state.lock().unwrap();
        *s.list_calls.entry(key.clone()).or_default() += 1;
        if let Some(error) = s.list_errors.get_mut(&key).and_then(VecDeque::pop_front) {
            let delay = s.list_delay;
            return async move {
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                Err(error)
            }
            .boxed();
        }
        let queue = s.lists.entry(key).or_default();
        let page = if queue.len() > 1 {
            queue.pop_front()
        } else {
            queue.front().cloned()
        }
        .unwrap_or_else(|| json!({"kind":"Table","metadata":{"resourceVersion":"1"},"columnDefinitions":[],"rows":[]}));
        let parsed: WireObject = serde_json::from_value(page).unwrap();
        let delay = s.list_delay;
        async move {
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            Ok(parsed)
        }
        .boxed()
    }

    fn watch(
        &self,
        kind: &KindInfo,
        namespace: Option<&str>,
        request: WatchRequest,
    ) -> BoxFuture<'static, Result<EventStream, FetchError>> {
        let mut s = self.state.lock().unwrap();
        let plural = key(kind, namespace);
        s.watch_requests
            .entry(plural.clone())
            .or_default()
            .push(request);
        let script = s
            .watches
            .get_mut(&plural)
            .and_then(VecDeque::pop_front)
            .unwrap_or(WatchScript::Live);
        let result = match script {
            WatchScript::Fail(e) => Err(e),
            WatchScript::Live => {
                let (tx, rx) = mpsc::unbounded_channel();
                s.senders.entry(plural).or_default().push(tx);
                self.open_streams.fetch_add(1, Ordering::SeqCst);
                let guard = OpenGuard(self.open_streams.clone());
                let stream = futures::stream::unfold((rx, guard), |(mut rx, guard)| async move {
                    rx.recv().await.map(|item| (item, (rx, guard)))
                });
                Ok(stream.boxed())
            }
        };
        async move { result }.boxed()
    }

    fn streaming_lists(&self) -> bool {
        self.streaming.load(Ordering::SeqCst)
    }

    fn disable_streaming_lists(&self) {
        self.streaming.store(false, Ordering::SeqCst);
    }
}

/// How the fake keys a kind's lists and watches: `plural`, or `plural/namespace`.
fn key(kind: &KindInfo, namespace: Option<&str>) -> String {
    match namespace {
        Some(ns) => format!("{}/{ns}", kind.plural()),
        None => kind.plural().to_owned(),
    }
}

fn event(ty: &str, object: Value) -> Result<WireEvent, FetchError> {
    Ok(serde_json::from_value(json!({"type": ty, "object": object})).unwrap())
}

fn pod(uid: &str, name: &str, status: &str, rv: &str, columns: bool) -> Value {
    pod_table(&[(uid, "demo", name, status)], columns, rv)
}

const LW: &[&str] = &["get", "list", "watch"];

fn pods() -> KindInfo {
    kind("", "Pod", "pods", true, LW)
}

fn config() -> Arc<EngineConfig> {
    Arc::new(EngineConfig {
        backoff_min: Duration::from_millis(10),
        backoff_max: Duration::from_millis(50),
        poll_interval: Duration::from_millis(500),
        ..EngineConfig::default()
    })
}

/// Starts an engine for `kind` with a listener on its hub.
fn start_engine(
    fake: &Arc<Fake>,
    kind: KindInfo,
    feed: Feed,
) -> (
    tokio::task::JoinHandle<()>,
    tokio::sync::watch::Receiver<Arc<KindSnapshot>>,
) {
    let (task, rx, _) = start_engine_with(fake, kind, feed, None);
    (task, rx)
}

/// [`start_engine`] with a namespace scope for namespace-limited lists, returning the hub too.
fn start_engine_with(
    fake: &Arc<Fake>,
    kind: KindInfo,
    feed: Feed,
    scope: Option<engine::Scope>,
) -> (
    tokio::task::JoinHandle<()>,
    tokio::sync::watch::Receiver<Arc<KindSnapshot>>,
    Arc<Hub>,
) {
    start_engine_configured(fake, kind, feed, scope, config())
}

/// [`start_engine_with`] with other timings.
fn start_engine_configured(
    fake: &Arc<Fake>,
    kind: KindInfo,
    feed: Feed,
    scope: Option<engine::Scope>,
    config: Arc<EngineConfig>,
) -> (
    tokio::task::JoinHandle<()>,
    tokio::sync::watch::Receiver<Arc<KindSnapshot>>,
    Arc<Hub>,
) {
    let hub = Arc::new(Hub::new("c".into(), kind.id()));
    let rx = hub.subscribe();
    let epoch = hub.take_over(KindSnapshot::default());
    let engine = engine::Engine::new(
        "c".into(),
        kind,
        fake.clone(),
        hub.clone(),
        epoch,
        config,
        Arc::new(tokio::sync::Semaphore::new(4)),
    )
    .with_scope(scope);
    (tokio::spawn(engine.run(feed)), rx, hub)
}

fn forbidden() -> FetchError {
    FetchError::Denied("pods is forbidden: User \"dev\" cannot list resource \"pods\"".into())
}

/// Waits (in paused time) up to 30 s until the newest snapshot satisfies `pred`.
async fn until(
    rx: &mut tokio::sync::watch::Receiver<Arc<KindSnapshot>>,
    pred: impl Fn(&KindSnapshot) -> bool,
) -> Arc<KindSnapshot> {
    until_within(rx, Duration::from_secs(30), pred).await
}

/// [`until`] with another limit.
async fn until_within(
    rx: &mut tokio::sync::watch::Receiver<Arc<KindSnapshot>>,
    limit: Duration,
    pred: impl Fn(&KindSnapshot) -> bool,
) -> Arc<KindSnapshot> {
    tokio::time::timeout(limit, async {
        loop {
            let snap = rx.borrow_and_update().clone();
            if pred(&snap) {
                return snap;
            }
            rx.changed().await.unwrap();
        }
    })
    .await
    .expect("condition reached")
}

fn names(snap: &KindSnapshot) -> Vec<String> {
    snap.rows.iter().map(|r| r.name.to_string()).collect()
}

// covers UP-20
#[tokio::test(start_paused = true)]
async fn lists_then_applies_watch_events_and_bookmarks() {
    let fake = Fake::new();
    fake.list(
        "pods",
        pod_table(&[("u1", "demo", "a", "Running")], true, "10"),
    );
    let (task, mut rx) = start_engine(&fake, pods(), Feed::Watch);
    let snap = until(&mut rx, |s| s.state == SyncState::Synced).await;
    assert_eq!(names(&snap), ["a"]);
    assert_eq!(fake.watch_requests("pods")[0].resource_version, "10");

    let tx = fake.sender("pods").unwrap();
    // Only the first watch event carries column definitions.
    tx.send(event("ADDED", pod("u2", "b", "Pending", "11", true)))
        .unwrap();
    tx.send(event("MODIFIED", pod("u2", "b", "Running", "12", false)))
        .unwrap();
    tx.send(event("DELETED", pod("u1", "a", "Running", "13", false)))
        .unwrap();
    // A bookmark's fake row is never a row.
    tx.send(event(
        "BOOKMARK",
        json!({"kind":"Table","metadata":{"resourceVersion":"20"},"columnDefinitions":null,
               "rows":[{"cells":["","0/0","","0","<unknown>",""],"object":{"metadata":{"resourceVersion":"20"}}}]}),
    ))
    .unwrap();
    let snap = until(&mut rx, |s| names(s) == ["b"]).await;
    assert_eq!(snap.rows[0].cell_text(3, 0), "Running");
    // The stream ends (server timeout): the watch resumes from the bookmark's version.
    drop(tx);
    fake.state.lock().unwrap().senders.clear();
    tokio::time::timeout(Duration::from_secs(5), async {
        while fake.watch_requests("pods").len() < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(fake.watch_requests("pods")[1].resource_version, "20");
    assert_eq!(fake.list_calls("pods"), 1, "no relist after a normal close");
    task.abort();
}

// covers UP-27
#[tokio::test(start_paused = true)]
async fn expired_error_event_inside_a_200_relists() {
    let fake = Fake::new();
    fake.list(
        "pods",
        pod_table(&[("u1", "demo", "old", "Running")], true, "10"),
    );
    fake.list(
        "pods",
        pod_table(&[("u2", "demo", "new", "Running")], true, "50"),
    );
    let (task, mut rx) = start_engine(&fake, pods(), Feed::Watch);
    until(&mut rx, |s| s.state == SyncState::Synced).await;
    let tx = fake.sender("pods").unwrap();
    tx.send(event(
        "ERROR",
        json!({"kind":"Status","apiVersion":"v1","metadata":{},"status":"Failure",
               "message":"too old resource version: 1 (773)","reason":"Expired","code":410}),
    ))
    .unwrap();
    let snap = until(&mut rx, |s| {
        names(s) == ["new"] && s.state == SyncState::Synced
    })
    .await;
    assert_eq!(snap.rows.len(), 1);
    assert_eq!(fake.list_calls("pods"), 2);
    let watches = fake.watch_requests("pods");
    assert_eq!(
        watches.last().unwrap().resource_version,
        "50",
        "watch from the new list"
    );
    task.abort();
}

// covers UP-27
#[tokio::test(start_paused = true)]
async fn a_relist_reports_synced_only_with_its_rows() {
    let fake = Fake::new();
    fake.list(
        "pods",
        pod_table(&[("u1", "demo", "old", "Running")], true, "10"),
    );
    fake.list(
        "pods",
        pod_table(&[("u2", "demo", "new", "Running")], true, "50"),
    );
    let (task, mut rx, hub) = start_engine_with(&fake, pods(), Feed::Watch, None);
    until(&mut rx, |s| s.state == SyncState::Synced).await;
    // Past the publish interval, so the reconnecting state is published just before the list
    // and the finished list falls inside the next interval.
    tokio::time::sleep(Duration::from_millis(200)).await;
    fake.sender("pods")
        .unwrap()
        .send(event(
            "ERROR",
            json!({"kind":"Status","apiVersion":"v1","metadata":{},"status":"Failure",
                   "message":"too old resource version: 1 (773)","reason":"Expired","code":410}),
        ))
        .unwrap();
    until(&mut rx, |s| {
        matches!(s.state, SyncState::Reconnecting { .. })
    })
    .await;
    let reconnecting = tokio::time::Instant::now();
    // Each step lets the paused clock advance. The state is read first: rows read after it
    // are at least as new as the snapshot that reported it.
    for _ in 0..1000 {
        if hub.state() == SyncState::Synced {
            assert_eq!(
                names(&hub.latest()),
                ["new"],
                "synced was reported before the rows"
            );
            assert_eq!(fake.list_calls("pods"), 2);
            assert!(
                reconnecting.elapsed() >= config().publish_interval,
                "two snapshots inside one publish interval"
            );
            task.abort();
            return;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    panic!("the relist was never reported as synced");
}

// covers UP-27
#[tokio::test(start_paused = true)]
async fn a_relist_reports_synced_after_its_last_listener_leaves() {
    let fake = Fake::new();
    fake.list(
        "pods",
        pod_table(&[("u1", "demo", "old", "Running")], true, "10"),
    );
    fake.list(
        "pods",
        pod_table(&[("u2", "demo", "new", "Running")], true, "50"),
    );
    let (task, mut rx, hub) = start_engine_with(&fake, pods(), Feed::Watch, None);
    until(&mut rx, |s| s.state == SyncState::Synced).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    fake.sender("pods")
        .unwrap()
        .send(event(
            "ERROR",
            json!({"kind":"Status","apiVersion":"v1","metadata":{},"status":"Failure",
                   "message":"too old resource version: 1 (773)","reason":"Expired","code":410}),
        ))
        .unwrap();
    until(&mut rx, |s| {
        matches!(s.state, SyncState::Reconnecting { .. })
    })
    .await;
    // The list is done and its synced state waits for the next snapshot.
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert_eq!(fake.list_calls("pods"), 2);
    assert!(matches!(hub.state(), SyncState::Reconnecting { .. }));
    drop(rx);
    tokio::time::sleep(config().publish_interval).await;
    assert_eq!(hub.state(), SyncState::Synced);
    let latest = hub.latest();
    assert!(
        latest.state != SyncState::Synced && latest.rows.is_empty(),
        "no snapshot is built for nobody, and the rows published before go: {latest:?}"
    );
    task.abort();
}

// An All-mode watch keeps running after its last subscriber leaves. The rows it last published
// go once it is told, so an object deleted meanwhile is released, not pinned until the kind is
// opened again (#143). A subscriber arriving later gets the current rows.
#[tokio::test(start_paused = true)]
async fn a_watch_nobody_reads_releases_its_published_rows() {
    let fake = Fake::new();
    fake.list(
        "pods",
        pod_table(&[("u1", "demo", "a", "Running")], true, "10"),
    );
    let (task, mut rx, hub) = start_engine_with(&fake, pods(), Feed::Watch, None);
    let snap = until(&mut rx, |s| names(s) == ["a"]).await;
    let row = Arc::downgrade(&snap.rows[0]);
    drop(snap);
    drop(rx);
    // What the manager does when the last subscription closes and the watch keeps running.
    hub.wake.notify_one();
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert!(hub.latest().rows.is_empty(), "the published rows go");
    assert_eq!(
        hub.state(),
        SyncState::Synced,
        "status displays see no change"
    );

    fake.sender("pods")
        .unwrap()
        .send(event("DELETED", pod("u1", "a", "Running", "11", false)))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert!(row.upgrade().is_none(), "the deleted object is released");

    fake.sender("pods")
        .unwrap()
        .send(event("ADDED", pod("u2", "b", "Running", "12", true)))
        .unwrap();
    let mut rx = hub.subscribe();
    hub.wake.notify_one();
    let snap = until(&mut rx, |s| {
        s.state == SyncState::Synced && !s.rows.is_empty()
    })
    .await;
    assert_eq!(names(&snap), ["b"]);
    task.abort();
}

// covers UP-21, UP-27
#[tokio::test(start_paused = true)]
async fn a_merged_relist_reports_synced_only_with_its_rows() {
    let fake = Fake::new();
    for _ in 0..10 {
        fake.list_error("pods", forbidden());
    }
    fake.list(
        "pods/a",
        pod_table(&[("u1", "a", "old", "Running")], true, "10"),
    );
    fake.list(
        "pods/a",
        pod_table(&[("u2", "a", "new", "Running")], true, "50"),
    );
    let (_scope_tx, scope) =
        tokio::sync::watch::channel::<Arc<[String]>>(Arc::from(vec!["a".to_owned()]));
    let (task, mut rx, hub) = start_engine_with(&fake, pods(), Feed::Watch, Some(scope));
    until(&mut rx, |s| {
        s.state == SyncState::Synced && names(s) == ["old"]
    })
    .await;
    // Halfway through the publish interval, with a relist that ends halfway through a later
    // one: the merged list has just published "reconnecting" when the lane is synced again.
    tokio::time::sleep(Duration::from_millis(50)).await;
    fake.state.lock().unwrap().list_delay = Duration::from_millis(200);
    fake.sender("pods/a")
        .unwrap()
        .send(event(
            "ERROR",
            json!({"kind":"Status","apiVersion":"v1","metadata":{},"status":"Failure",
                   "message":"too old resource version: 1 (773)","reason":"Expired","code":410}),
        ))
        .unwrap();
    let mut reconnected = false;
    for _ in 0..1000 {
        let state = hub.state();
        reconnected |= state != SyncState::Synced;
        let latest = hub.latest();
        if names(&latest) == ["new"] && latest.state == SyncState::Synced {
            assert_eq!(state, SyncState::Synced);
            assert!(reconnected, "the merged list never showed the reconnect");
            task.abort();
            return;
        }
        assert!(
            !(reconnected && state == SyncState::Synced),
            "synced was reported before the merged rows"
        );
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    panic!("the merged relist was never published");
}

// covers UP-27
#[tokio::test(start_paused = true)]
async fn repeated_410s_relist_with_growing_backoff() {
    let fake = Fake::new();
    fake.list(
        "pods",
        pod_table(&[("u1", "demo", "a", "Running")], true, "10"),
    );
    for _ in 0..50 {
        fake.script(
            "pods",
            WatchScript::Fail(FetchError::Expired("too old".into())),
        );
    }
    let (task, _rx) = start_engine(&fake, pods(), Feed::Watch);
    // backoff 10 ms doubling to 50 ms (test config): 2 s allows a few dozen relists at most,
    // where an unthrottled loop would run thousands.
    tokio::time::sleep(Duration::from_secs(2)).await;
    let lists = fake.list_calls("pods");
    assert!((3..=60).contains(&lists), "{lists} relists in 2 s");
    task.abort();
}

// covers UP-27
#[tokio::test(start_paused = true)]
async fn errors_back_off_and_show_reconnecting() {
    let fake = Fake::new();
    fake.list(
        "pods",
        pod_table(&[("u1", "demo", "a", "Running")], true, "10"),
    );
    fake.script("pods", WatchScript::Live);
    fake.script(
        "pods",
        WatchScript::Fail(FetchError::Other("connection refused".into())),
    );
    fake.script(
        "pods",
        WatchScript::Fail(FetchError::Other("connection refused".into())),
    );
    let (task, mut rx) = start_engine(&fake, pods(), Feed::Watch);
    until(&mut rx, |s| s.state == SyncState::Synced).await;
    // Past the publish interval, so the reconnect is not coalesced away.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let tx = fake.sender("pods").unwrap();
    tx.send(Err(FetchError::Other("stream broke".into())))
        .unwrap();
    let snap = until(&mut rx, |s| {
        matches!(s.state, SyncState::Reconnecting { .. })
    })
    .await;
    assert_eq!(
        names(&snap),
        ["a"],
        "last known rows stay, marked as reconnecting"
    );
    // After two refused attempts the watch is back, from the same version: no relist.
    until(&mut rx, |s| s.state == SyncState::Synced).await;
    let watches = fake.watch_requests("pods");
    assert_eq!(watches.len(), 4);
    assert!(watches.iter().all(|w| w.resource_version == "10"));
    assert_eq!(fake.list_calls("pods"), 1);
    task.abort();
}

/// A state as the tests below compare it, without its text.
fn shape(state: &SyncState) -> &'static str {
    match state {
        SyncState::Synced => "synced",
        SyncState::Reconnecting { error: None } => "relisting",
        SyncState::Reconnecting { error: Some(_) } => "error",
        SyncState::Failed { .. } => "failed",
        _ => "other",
    }
}

/// The hub's states, sampled every millisecond without repeats, until it is synced again.
/// Every synced sample must already have `rows` published.
async fn states_until_synced_again(hub: &Hub, rows: &[&str]) -> Vec<&'static str> {
    let mut seen = vec![shape(&hub.state())];
    for _ in 0..3000 {
        tokio::time::sleep(Duration::from_millis(1)).await;
        // The state is read first: rows read after it are at least as new.
        let state = hub.state();
        let now = shape(&state);
        if seen.last() != Some(&now) {
            seen.push(now);
            if state == SyncState::Synced {
                assert_eq!(
                    names(&hub.latest()),
                    rows,
                    "synced before its rows: {seen:?}"
                );
                return seen;
            }
        }
    }
    panic!("never synced again: {seen:?}");
}

fn expired_event() -> Result<WireEvent, FetchError> {
    event(
        "ERROR",
        json!({"kind":"Status","apiVersion":"v1","metadata":{},"status":"Failure",
               "message":"too old resource version: 1 (773)","reason":"Expired","code":410}),
    )
}

// covers UP-27
#[tokio::test(start_paused = true)]
async fn an_outage_keeps_its_error_across_relists() {
    let fake = Fake::new();
    fake.list("pods", pod("u1", "old", "Running", "10", true));
    fake.list("pods", pod("u2", "new", "Running", "50", true));
    let (task, mut rx, hub) = start_engine_with(&fake, pods(), Feed::Watch, None);
    until(&mut rx, |s| s.state == SyncState::Synced).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    for _ in 0..3 {
        fake.list_error("pods", FetchError::Other("connection refused".into()));
    }
    fake.state.lock().unwrap().list_delay = Duration::from_millis(5);
    fake.sender("pods").unwrap().send(expired_event()).unwrap();
    assert_eq!(
        states_until_synced_again(&hub, &["new"]).await,
        ["synced", "relisting", "error", "synced"]
    );
    task.abort();
}

// covers UP-27
#[tokio::test(start_paused = true)]
async fn a_held_synced_state_does_not_clear_the_outage_error() {
    let fake = Fake::new();
    fake.list("pods", pod("u1", "old", "Running", "10", true));
    fake.list("pods", pod("u2", "new", "Running", "50", true));
    fake.script("pods", WatchScript::Live);
    // The list after the outage works, but its watch expires before the snapshot is due.
    fake.script(
        "pods",
        WatchScript::Fail(FetchError::Expired("too old".into())),
    );
    let (task, mut rx, hub) = start_engine_with(&fake, pods(), Feed::Watch, None);
    until(&mut rx, |s| s.state == SyncState::Synced).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    for _ in 0..2 {
        fake.list_error("pods", FetchError::Other("connection refused".into()));
    }
    fake.state.lock().unwrap().list_delay = Duration::from_millis(5);
    fake.sender("pods").unwrap().send(expired_event()).unwrap();
    assert_eq!(
        states_until_synced_again(&hub, &["new"]).await,
        ["synced", "relisting", "error", "synced"]
    );
    task.abort();
}

/// Waits (in paused time) until `key` has been listed `calls` times.
async fn until_listed(fake: &Fake, key: &str, calls: usize) {
    for _ in 0..20_000 {
        if fake.list_calls(key) >= calls {
            return;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    panic!("{key} was not listed {calls} times");
}

// covers UP-27
#[tokio::test(start_paused = true)]
async fn a_relist_backoff_does_not_publish_a_held_synced_state() {
    let fake = Fake::new();
    fake.list("pods", pod("u1", "old", "Running", "10", true));
    fake.list("pods", pod("u2", "new", "Running", "50", true));
    fake.list("pods", pod("u3", "newer", "Running", "60", true));
    fake.script("pods", WatchScript::Live);
    // The list after the outage works, but its watch expires before the snapshot is due.
    fake.script(
        "pods",
        WatchScript::Fail(FetchError::Expired("too old".into())),
    );
    // Every backoff is longer than the publish interval, so the snapshot falls due during it.
    let timing = Arc::new(EngineConfig {
        backoff_min: Duration::from_millis(200),
        backoff_max: Duration::from_millis(200),
        ..EngineConfig::default()
    });
    let (task, mut rx, hub) = start_engine_configured(&fake, pods(), Feed::Watch, None, timing);
    until(&mut rx, |s| s.state == SyncState::Synced).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    fake.list_error("pods", FetchError::Other("connection refused".into()));
    fake.state.lock().unwrap().list_delay = Duration::from_millis(50);
    fake.sender("pods").unwrap().send(expired_event()).unwrap();
    until_listed(&fake, "pods", 3).await;
    assert_eq!(shape(&hub.state()), "error");
    // A snapshot now makes the one for the list in flight wait out the publish interval.
    let _peek = hub.peek();
    assert_eq!(
        states_until_synced_again(&hub, &["newer"]).await,
        ["error", "synced"]
    );
    task.abort();
}

// covers UP-21, UP-27
#[tokio::test(start_paused = true)]
async fn a_lane_recovering_from_a_refusal_keeps_its_rows_through_a_410() {
    let fake = Fake::new();
    for _ in 0..10 {
        fake.list_error("pods", forbidden());
    }
    for _ in 0..4 {
        fake.list_error("pods/a", forbidden());
    }
    fake.list(
        "pods/a",
        pod_table(&[("u1", "a", "fresh", "Running")], true, "10"),
    );
    fake.list(
        "pods/a",
        pod_table(&[("u2", "a", "newer", "Running")], true, "20"),
    );
    fake.script(
        "pods/a",
        WatchScript::Fail(FetchError::Expired("too old".into())),
    );
    let (_scope_tx, scope) =
        tokio::sync::watch::channel::<Arc<[String]>>(Arc::from(vec!["a".to_owned()]));
    let (task, mut rx, hub) = start_engine_with(&fake, pods(), Feed::Watch, Some(scope));
    until(&mut rx, |s| {
        matches!(s.state, SyncState::Failed { .. })
            && s.limited_to.as_ref().is_some_and(|l| l.denied == ["a"])
    })
    .await;
    fake.state.lock().unwrap().list_delay = Duration::from_millis(50);
    until_listed(&fake, "pods/a", 5).await;
    // The relist after the 410 takes long enough to be seen.
    fake.state.lock().unwrap().list_delay = Duration::from_millis(300);
    // A snapshot now makes the lane's recovery snapshot wait out the publish interval.
    let _peek = hub.peek();
    let snap = until(&mut rx, |s| {
        s.state == (SyncState::Reconnecting { error: None }) && names(s) == ["fresh"]
    })
    .await;
    let limit = snap.limited_to.as_ref().unwrap();
    assert_eq!(limit.listed, ["a"]);
    assert!(limit.denied.is_empty(), "{:?}", limit.denied);
    until(&mut rx, |s| {
        s.state == SyncState::Synced && names(s) == ["newer"]
    })
    .await;
    task.abort();
}

/// A server message with a quoted value, a token and a second line.
const NOISY_MESSAGE: &str =
    "denied value \"quoted-value\" Authorization: Bearer abcdefghijklmnop\nsecond line";

fn assert_clean(text: &str) {
    assert!(!text.contains("quoted-value"), "{text}");
    assert!(!text.contains("abcdefghijklmnop"), "{text}");
    assert!(!text.contains("second line"), "{text}");
    assert!(!text.chars().any(char::is_control), "{text}");
    assert!(text.contains("denied value"), "{text}");
}

fn reconnecting_error(snap: &KindSnapshot) -> Option<&str> {
    match &snap.state {
        SyncState::Reconnecting { error } => error.as_deref(),
        SyncState::RetryingRefusal { error, .. } => Some(error),
        _ => None,
    }
}

fn refusal(text: &str) -> SyncState {
    SyncState::RetryingRefusal {
        error: text.into(),
        cause: Some(RefusalCause::Denied),
    }
}

// covers UP-27
#[tokio::test(start_paused = true)]
async fn a_refused_list_carries_its_cause_from_retry_to_failure() {
    let cases: [(fn() -> FetchError, RefusalCause); 2] = [
        (forbidden, RefusalCause::Denied),
        (
            || FetchError::NotFound("not found".into()),
            RefusalCause::NotFound,
        ),
    ];
    for (error, expected) in cases {
        let fake = Fake::new();
        for _ in 0..10 {
            fake.list_error("pods", error());
        }
        let (task, mut rx) = start_engine(&fake, pods(), Feed::Watch);
        let snap = until(&mut rx, |s| {
            !matches!(s.state, SyncState::Idle | SyncState::Loading)
        })
        .await;
        let SyncState::RetryingRefusal { cause, .. } = &snap.state else {
            panic!("a refusal being retried: {:?}", snap.state);
        };
        assert_eq!(*cause, Some(expected));
        let snap = until(&mut rx, |s| {
            assert!(
                !matches!(s.state, SyncState::Reconnecting { .. }),
                "a refusal never reports a broken connection: {:?}",
                s.state
            );
            matches!(s.state, SyncState::Failed { .. })
        })
        .await;
        let SyncState::Failed { cause, .. } = &snap.state else {
            unreachable!()
        };
        assert_eq!(*cause, Some(expected));
        task.abort();
    }
}

// covers UP-27
#[tokio::test(start_paused = true)]
async fn a_refused_list_being_retried_is_typed_and_clean() {
    let fake = Fake::new();
    for _ in 0..10 {
        fake.list_error("pods", FetchError::Denied(NOISY_MESSAGE.into()));
    }
    let (task, mut rx) = start_engine(&fake, pods(), Feed::Watch);
    let snap = until(&mut rx, |s| {
        !matches!(s.state, SyncState::Idle | SyncState::Loading)
    })
    .await;
    let SyncState::RetryingRefusal { error, .. } = &snap.state else {
        panic!("a refusal being retried: {:?}", snap.state);
    };
    assert_clean(error);
    until(&mut rx, |s| matches!(s.state, SyncState::Failed { .. })).await;
    task.abort();
}

// covers UP-27
#[tokio::test(start_paused = true)]
async fn a_refused_watch_being_retried_is_typed_and_keeps_its_rows() {
    for error in [forbidden(), FetchError::NotFound("not found".into())] {
        let fake = Fake::new();
        fake.list("pods", pod("u1", "a", "Running", "10", true));
        fake.script("pods", WatchScript::Live);
        fake.script("pods", WatchScript::Fail(error));
        let (task, mut rx) = start_engine(&fake, pods(), Feed::Watch);
        until(&mut rx, |s| s.state == SyncState::Synced).await;
        tokio::time::sleep(Duration::from_secs(31)).await;
        drop(fake.state.lock().unwrap().senders.remove("pods"));
        let snap = until(&mut rx, |s| s.state != SyncState::Synced).await;
        assert!(
            matches!(snap.state, SyncState::RetryingRefusal { .. }),
            "{:?}",
            snap.state
        );
        assert_eq!(names(&snap), ["a"]);
        task.abort();
    }
}

#[test]
fn a_merged_list_reports_a_connection_error_over_a_refusal() {
    let relist = SyncState::Reconnecting { error: None };
    let down = SyncState::Reconnecting {
        error: Some("connection refused".into()),
    };
    let refused = refusal("forbidden");
    let pick = |states: &[&SyncState]| engine::most_troubled(states.iter().copied()).cloned();
    assert_eq!(pick(&[&refused, &relist, &down]), Some(down.clone()));
    // A denial must not hide another namespace's recovery.
    assert_eq!(pick(&[&relist, &refused]), Some(relist.clone()));
    assert_eq!(pick(&[&SyncState::Synced, &refused]), Some(refused.clone()));
    assert_eq!(pick(&[&SyncState::Synced, &relist]), Some(relist));
    assert_eq!(pick(&[&SyncState::Synced]), None);
}

#[tokio::test]
async fn stored_rows_include_a_kind_retrying_a_refusal() {
    let registry = HubRegistry::default();
    let hub = registry.get_or_create("c", &KindId::pods());
    let _rx = hub.subscribe();
    hub.take_over(KindSnapshot::empty(
        "c".into(),
        KindId::pods(),
        refusal("forbidden"),
    ));
    let stored = registry.stored("c", Duration::from_millis(10)).await;
    assert_eq!(stored.len(), 1);
}

// covers UP-27
#[tokio::test(start_paused = true)]
async fn a_relist_during_a_refusal_keeps_the_refusal() {
    let fake = Fake::new();
    fake.list("pods", pod("u1", "old", "Running", "10", true));
    fake.list("pods", pod("u2", "new", "Running", "50", true));
    let (task, mut rx, hub) = start_engine_with(&fake, pods(), Feed::Watch, None);
    until(&mut rx, |s| s.state == SyncState::Synced).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    for _ in 0..2 {
        fake.list_error("pods", forbidden());
    }
    fake.state.lock().unwrap().list_delay = Duration::from_millis(5);
    fake.sender("pods").unwrap().send(expired_event()).unwrap();
    assert_eq!(
        states_until_synced_again(&hub, &["new"]).await,
        ["synced", "relisting", "other", "synced"]
    );
    task.abort();
}

#[tokio::test(start_paused = true)]
async fn an_error_event_in_a_stream_shows_clean_text() {
    for (code, reason) in [
        (500, "InternalError"),
        (403, "Forbidden"),
        (404, "NotFound"),
    ] {
        let fake = Fake::new();
        fake.list(
            "pods",
            pod_table(&[("u1", "demo", "a", "Running")], true, "10"),
        );
        let (task, mut rx) = start_engine(&fake, pods(), Feed::Watch);
        until(&mut rx, |s| s.state == SyncState::Synced).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        fake.sender("pods")
            .unwrap()
            .send(event(
                "ERROR",
                json!({"kind":"Status","apiVersion":"v1","metadata":{},"status":"Failure",
                       "message":NOISY_MESSAGE,"reason":reason,"code":code}),
            ))
            .unwrap();
        let snap = until(&mut rx, |s| reconnecting_error(s).is_some()).await;
        assert_clean(reconnecting_error(&snap).unwrap());
        task.abort();
    }
}

#[tokio::test(start_paused = true)]
async fn a_failed_list_shows_clean_text() {
    let fake = Fake::new();
    for _ in 0..10 {
        fake.list_error("pods", FetchError::Denied(NOISY_MESSAGE.into()));
    }
    let (task, mut rx) = start_engine(&fake, pods(), Feed::Watch);
    let snap = until(&mut rx, |s| reconnecting_error(s).is_some()).await;
    assert_clean(reconnecting_error(&snap).unwrap());
    let snap = until(&mut rx, |s| matches!(s.state, SyncState::Failed { .. })).await;
    let SyncState::Failed { error, .. } = &snap.state else {
        unreachable!()
    };
    assert_clean(error);
    task.abort();
}

#[tokio::test(start_paused = true)]
async fn a_namespace_limited_list_shows_clean_text() {
    let fake = Fake::new();
    for _ in 0..10 {
        fake.list_error("pods", FetchError::Denied(NOISY_MESSAGE.into()));
    }
    let (_scope_tx, scope) = tokio::sync::watch::channel::<Arc<[String]>>(Arc::from(Vec::new()));
    let (task, mut rx, _) = start_engine_with(&fake, pods(), Feed::Watch, Some(scope));
    let snap = until(&mut rx, |s| {
        matches!(s.state, SyncState::Failed { .. }) && s.limited_to.is_some()
    })
    .await;
    let SyncState::Failed { error, .. } = &snap.state else {
        unreachable!()
    };
    assert_clean(error);
    assert!(error.contains("namespace filter"), "{error}");
    assert_clean(&snap.limited_to.as_ref().unwrap().reason);
    task.abort();
}

/// A 403 `Status` whose URL has its host past the length of a shown error.
fn long_url_status() -> kube::Error {
    let password = "placeholder-password-".repeat(20);
    kube::Error::Api(Box::new(kube::core::Status {
        code: 403,
        reason: "Forbidden".into(),
        message: format!("forbidden: https://placeholder:{password}@api.example.test/ refused"),
        ..Default::default()
    }))
}

#[tokio::test(start_paused = true)]
async fn an_api_status_is_hidden_from_its_full_text() {
    let target = crate::cluster::Target {
        server: None,
        has_exec_plugin: false,
        exec_command: None,
        program_by_path: false,
    };
    let fake = Fake::new();
    for _ in 0..10 {
        fake.list_error("pods", FetchError::from_kube(long_url_status(), &target));
    }
    let (task, mut rx) = start_engine(&fake, pods(), Feed::Watch);
    let snap = until(&mut rx, |s| reconnecting_error(s).is_some()).await;
    let text = reconnecting_error(&snap).unwrap();
    assert!(!text.contains("placeholder-password"), "{text}");
    assert!(text.contains("refused"), "{text}");
    task.abort();
}

#[tokio::test(start_paused = true)]
async fn a_very_long_list_error_is_cut() {
    let fake = Fake::new();
    // Enough failures in a row that one outlasts the publish interval.
    for _ in 0..50 {
        fake.list_error("pods", FetchError::Other("é".repeat(100_000)));
    }
    let (task, mut rx) = start_engine(&fake, pods(), Feed::Watch);
    let snap = until(&mut rx, |s| reconnecting_error(s).is_some()).await;
    assert!(reconnecting_error(&snap).unwrap().chars().count() <= 201);
    task.abort();
}

// covers UP-28
#[tokio::test(start_paused = true)]
async fn apis_that_cannot_watch_are_polled() {
    let fake = Fake::new();
    let metrics = kind(
        "metrics.k8s.io",
        "PodMetrics",
        "pods",
        true,
        &["get", "list"],
    );
    fake.list(
        "pods",
        json!({"kind":"PodMetricsList","metadata":{},"items":[{"metadata":{"name":"p","namespace":"demo"}}]}),
    );
    let (task, mut rx) = start_engine(&fake, metrics, Feed::Poll);
    let snap = until(&mut rx, |s| s.state == SyncState::Synced).await;
    assert_eq!(snap.feed, Feed::Poll);
    assert_eq!(snap.format, crate::table::ListFormat::Fallback);
    assert_eq!(names(&snap), ["p"]);
    // Two more polls: 500 ms each, plus up to 25% jitter.
    tokio::time::sleep(Duration::from_millis(1_300)).await;
    assert!(fake.list_calls("pods") >= 3, "listed again on an interval");
    assert!(fake.watch_requests("pods").is_empty(), "never watched");
    task.abort();

    // A kind discovery calls watchable whose watch answers 405 falls back to polling.
    let fake = Fake::new();
    fake.list(
        "pods",
        pod_table(&[("u1", "demo", "a", "Running")], true, "10"),
    );
    fake.script(
        "pods",
        WatchScript::Fail(FetchError::MethodNotAllowed("405".into())),
    );
    let (task, mut rx) = start_engine(&fake, pods(), Feed::Watch);
    until(&mut rx, |s| {
        s.feed == Feed::Poll && s.state == SyncState::Synced
    })
    .await;
    task.abort();
}

// covers UP-27
#[tokio::test(start_paused = true)]
async fn a_transient_403_or_404_is_retried_soon_instead_of_failing() {
    let fake = Fake::new();
    // An API server that just restarted: its authorizer refuses, then a recreated CRD is
    // briefly not served, then the list works.
    fake.list_error("pods", forbidden());
    fake.list_error("pods", FetchError::NotFound("not found".into()));
    fake.list(
        "pods",
        pod_table(&[("u1", "demo", "a", "Running")], true, "10"),
    );
    let (task, mut rx) = start_engine(&fake, pods(), Feed::Watch);
    let started = tokio::time::Instant::now();
    let mut seen_failed = false;
    let snap = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let snap = rx.borrow_and_update().clone();
            seen_failed |= matches!(snap.state, SyncState::Failed { .. });
            if snap.state == SyncState::Synced {
                return snap;
            }
            rx.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    assert!(!seen_failed, "a transient refusal is shown as reconnecting");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(names(&snap), ["a"]);
    assert_eq!(fake.list_calls("pods"), 3);
    task.abort();

    // A refusal that persists is believed after a few tries, and then retried slowly.
    let fake = Fake::new();
    for _ in 0..5 {
        fake.list_error("pods", forbidden());
    }
    let nodes = kind("", "Node", "nodes", false, LW);
    fake.list_error("nodes", forbidden());
    for _ in 0..5 {
        fake.list_error("nodes", forbidden());
    }
    let (task, mut rx) = start_engine(&fake, nodes, Feed::Watch);
    until(&mut rx, |s| matches!(s.state, SyncState::Failed { .. })).await;
    let calls = fake.list_calls("nodes");
    assert_eq!(calls, 4, "three quick retries, then failed");
    // Then less and less often: 5 s, 10 s, 20 s, 40 s… up to denied_retry.
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert_eq!(fake.list_calls("nodes"), calls, "not at once");
    tokio::time::sleep(Duration::from_secs(76)).await;
    let later = fake.list_calls("nodes");
    assert!((calls + 3..=calls + 5).contains(&later), "{later}");
    task.abort();
}

// covers UP-27, UP-28
#[tokio::test(start_paused = true)]
async fn a_refused_watch_is_polled_reported_as_polled_and_tried_again() {
    let fake = Fake::new();
    fake.list(
        "pods",
        pod_table(&[("u1", "demo", "a", "Running")], true, "10"),
    );
    for _ in 0..4 {
        fake.script("pods", WatchScript::Fail(forbidden()));
    }
    // The second retry finds the watch allowed again.
    fake.script("pods", WatchScript::Fail(forbidden()));
    fake.script("pods", WatchScript::Live);
    let (task, mut rx, hub) = start_engine_with(&fake, pods(), Feed::Watch, None);
    until(&mut rx, |s| {
        s.feed == Feed::Poll && s.state == SyncState::Synced
    })
    .await;
    assert_eq!(hub.feed(), Feed::Poll, "watched_kinds reports the poll");
    let refused = fake.watch_requests("pods").len();
    assert_eq!(refused, 4, "three quick retries, then polling");
    // Polls run every poll_interval; the watch is tried again after a successful poll, at a
    // growing interval, and taken back once it works.
    until(&mut rx, |s| {
        s.feed == Feed::Watch && s.state == SyncState::Synced
    })
    .await;
    assert_eq!(hub.feed(), Feed::Watch);
    assert_eq!(fake.watch_requests("pods").len(), 6);
    assert!(fake.list_calls("pods") >= 3, "polled meanwhile");
    task.abort();
}

// covers UP-22
#[tokio::test(start_paused = true)]
async fn new_columns_in_a_bookmark_relist_instead_of_relabelling_old_cells() {
    let fake = Fake::new();
    fake.list(
        "pods",
        pod_table(&[("u1", "demo", "a", "Running")], true, "10"),
    );
    let mut edited = pod_table(&[("u1", "demo", "a", "Running")], true, "30");
    edited["columnDefinitions"][1]["name"] = "Ready Now".into();
    fake.list("pods", edited);
    let (task, mut rx) = start_engine(&fake, pods(), Feed::Watch);
    let before = until(&mut rx, |s| s.state == SyncState::Synced).await;
    let tx = fake.sender("pods").unwrap();
    // A resumed watch whose first event is a bookmark with the edited CRD's columns.
    let mut bookmark = pod_table(&[], true, "20");
    bookmark["columnDefinitions"][1]["name"] = "Ready Now".into();
    tx.send(event("BOOKMARK", bookmark)).unwrap();
    let after = until(&mut rx, |s| {
        s.state == SyncState::Synced && s.columns.iter().any(|c| &*c.name == "Ready Now")
    })
    .await;
    assert_eq!(fake.list_calls("pods"), 2, "relisted");
    assert!(!Arc::ptr_eq(&before.columns, &after.columns));
    for row in &after.rows {
        assert_eq!(row.cells.len(), after.columns.len());
    }
    task.abort();
}

// covers UP-20, UP-21
#[tokio::test(start_paused = true)]
async fn a_refused_cluster_watch_can_still_watch_a_namespace() {
    let fake = Fake::new();
    for _ in 0..4 {
        fake.script("pods", WatchScript::Fail(forbidden()));
    }
    let (_tx, scope) = watch::channel::<Arc<[String]>>(Arc::from(vec!["demo".into()]));
    let (task, mut rx, _) = start_engine_with(&fake, pods(), Feed::Watch, Some(scope));
    until(&mut rx, |s| s.feed == Feed::Poll && s.state.is_current()).await;
    assert_eq!(fake.watch_requests("pods").len(), 4);
    for _ in 0..10 {
        fake.list_error("pods", forbidden());
    }
    until(&mut rx, |s| s.state.is_current() && s.limited_to.is_some()).await;
    assert_eq!(fake.watch_requests("pods/demo").len(), 1);
    task.abort();
}

#[tokio::test(start_paused = true)]
async fn polling_falls_back_to_the_permitted_namespace_without_watching() {
    let fake = Fake::new();
    for _ in 0..10 {
        fake.list_error("pods", forbidden());
    }
    fake.list("pods/demo", pod("u", "first", "Running", "2", true));
    fake.list("pods/demo", pod("v", "second", "Running", "3", true));
    let (_tx, scope) = watch::channel::<Arc<[String]>>(Arc::from(vec!["demo".into()]));
    let (task, mut rx, _) = start_engine_with(&fake, pods(), Feed::Poll, Some(scope));
    let snap = until(&mut rx, |s| s.state.is_current() && names(s) == ["second"]).await;
    assert_eq!(snap.feed, Feed::Poll);
    assert!(snap.limited_to.as_ref().unwrap().is_current("demo"));
    assert!(fake.watch_requests("pods/demo").is_empty());
    task.abort();
}

#[tokio::test(start_paused = true)]
async fn a_namespace_limited_user_gets_the_namespaces_they_may_list_merged() {
    let fake = Fake::new();
    for _ in 0..10 {
        fake.list_error("pods", forbidden());
    }
    fake.list(
        "pods/b",
        pod_table(&[("u2", "b", "y", "Running")], true, "20"),
    );
    fake.list(
        "pods/a",
        pod_table(&[("u1", "a", "x", "Running")], true, "10"),
    );
    for _ in 0..10 {
        fake.list_error("pods/secret", forbidden());
    }
    fake.list(
        "pods/c",
        pod_table(&[("u3", "c", "z", "Pending")], true, "30"),
    );
    let (scope_tx, scope) = tokio::sync::watch::channel::<Arc<[String]>>(Arc::from(Vec::new()));
    let (task, mut rx, _) = start_engine_with(&fake, pods(), Feed::Watch, Some(scope));

    // Nothing to fall back to yet: say how to get a list.
    let snap = until(&mut rx, |s| matches!(s.state, SyncState::Failed { .. })).await;
    let SyncState::Failed { error, .. } = &snap.state else {
        unreachable!()
    };
    assert!(error.contains("namespace filter"), "{error}");
    assert!(snap.limited_to.is_some());

    // The scope arrives (the filter, the default namespace, or the listable namespaces).
    scope_tx.send_replace(Arc::from(vec![
        "b".to_owned(),
        "a".to_owned(),
        "secret".to_owned(),
    ]));
    let snap = until(&mut rx, |s| {
        s.state == SyncState::Synced && s.limited_to.as_ref().is_some_and(|l| !l.denied.is_empty())
    })
    .await;
    assert_eq!(names(&snap), ["x", "y"], "merged in namespace order");
    let limit = snap.limited_to.as_ref().unwrap();
    assert_eq!(limit.listed, ["a", "b"]);
    assert_eq!(limit.denied, ["secret"]);
    assert!(limit.reason.contains("forbidden"));
    assert_eq!(snap.columns.len(), 7);
    assert!(fake.watch_requests("pods/a").len() == 1);

    // Live updates arrive per namespace.
    fake.sender("pods/b")
        .unwrap()
        .send(event(
            "ADDED",
            pod_table(&[("u4", "b", "y2", "Running")], true, "21"),
        ))
        .unwrap();
    let snap = until(&mut rx, |s| s.rows.len() == 3).await;
    assert_eq!(names(&snap), ["x", "y", "y2"]);

    // The scope changes: lanes follow, and the removed namespace's rows go.
    scope_tx.send_replace(Arc::from(vec!["c".to_owned()]));
    let snap = until(&mut rx, |s| {
        s.state == SyncState::Synced && names(s) == ["z"]
    })
    .await;
    assert_eq!(snap.limited_to.as_ref().unwrap().listed, ["c"]);
    assert_eq!(fake.open_streams(), 1, "the lanes of a and b stopped");
    task.abort();
}

// A namespace-limited list nobody reads any more lets go of its merged rows too, and so do its
// lanes: an object deleted meanwhile is released (#143).
#[tokio::test(start_paused = true)]
async fn a_merged_list_nobody_reads_releases_its_published_rows() {
    let fake = Fake::new();
    for _ in 0..10 {
        fake.list_error("pods", forbidden());
    }
    fake.list(
        "pods/a",
        pod_table(&[("u1", "a", "x", "Running")], true, "10"),
    );
    let (_scope_tx, scope) =
        tokio::sync::watch::channel::<Arc<[String]>>(Arc::from(vec!["a".to_owned()]));
    let (task, mut rx, hub) = start_engine_with(&fake, pods(), Feed::Watch, Some(scope));
    let snap = until(&mut rx, |s| names(s) == ["x"]).await;
    let row = Arc::downgrade(&snap.rows[0]);
    drop(snap);
    drop(rx);
    hub.wake.notify_one();
    // The merger may be waiting out its publish interval first.
    tokio::time::sleep(config().publish_interval * 2).await;
    assert!(hub.latest().rows.is_empty(), "the merged rows go");
    assert_eq!(hub.state(), SyncState::Synced);

    fake.sender("pods/a")
        .unwrap()
        .send(event(
            "DELETED",
            pod_table(&[("u1", "a", "x", "Running")], false, "11"),
        ))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert!(
        row.upgrade().is_none(),
        "the lane let go of the deleted object"
    );
    fake.sender("pods/a")
        .unwrap()
        .send(event(
            "ADDED",
            pod_table(&[("u2", "a", "y", "Running")], false, "12"),
        ))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(10)).await;

    // A new subscriber waits for the rows instead of reading an empty list.
    let mut rx = hub.subscribe_current();
    assert!(!rx.has_changed().unwrap(), "nothing to read yet");
    hub.wake.notify_one();
    rx.changed().await.unwrap();
    let snap = rx.borrow_and_update().clone();
    assert_eq!(names(&snap), ["y"]);
    assert_eq!(snap.state, SyncState::Synced);
    task.abort();
}

// A new subscriber of a watch that let its rows go never reads a made-up empty list: its first
// read is the rows the watch publishes when woken (#143).
#[tokio::test(start_paused = true)]
async fn a_subscriber_after_the_rows_went_reads_the_current_rows_first() {
    let fake = Fake::new();
    fake.list(
        "pods",
        pod_table(&[("u1", "demo", "a", "Running")], true, "10"),
    );
    let (task, mut rx, hub) = start_engine_with(&fake, pods(), Feed::Watch, None);
    until(&mut rx, |s| names(s) == ["a"]).await;
    drop(rx);
    hub.wake.notify_one();
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert!(hub.latest().rows.is_empty() && hub.is_unread());

    let mut rx = hub.subscribe_current();
    assert!(!rx.has_changed().unwrap(), "nothing to read yet");
    hub.wake.notify_one();
    rx.changed().await.unwrap();
    let first = rx.borrow_and_update().clone();
    assert_eq!(names(&first), ["a"]);
    assert_eq!(first.state, SyncState::Synced);
    assert!(!hub.is_unread());
    task.abort();
}

// A scope of more namespaces than a list lists one by one starts no more lanes than the cap,
// and the list says how many it left out (#143).
#[tokio::test(start_paused = true)]
async fn a_namespace_limited_list_caps_its_lanes_and_says_so() {
    let fake = Fake::new();
    for _ in 0..10 {
        fake.list_error("pods", forbidden());
    }
    let scope_names: Vec<String> = (0..engine::MAX_LANES + 5)
        .map(|n| format!("ns-{n:03}"))
        .collect();
    for ns in &scope_names {
        fake.list(&format!("pods/{ns}"), pod_table(&[], true, "10"));
    }
    let (_scope_tx, scope) =
        tokio::sync::watch::channel::<Arc<[String]>>(Arc::from(scope_names.clone()));
    let (task, mut rx, _) = start_engine_with(&fake, pods(), Feed::Watch, Some(scope));
    let snap = until(&mut rx, |s| {
        s.state == SyncState::Synced && s.limited_to.is_some()
    })
    .await;
    let limit = snap.limited_to.as_ref().unwrap();
    assert_eq!(limit.listed.len(), engine::MAX_LANES);
    assert_eq!(limit.listed.first(), scope_names.first(), "first by name");
    assert_eq!(limit.unlisted, 5);
    let listed = scope_names
        .iter()
        .filter(|ns| fake.list_calls(&format!("pods/{ns}")) > 0)
        .count();
    assert_eq!(listed, engine::MAX_LANES, "no lane past the cap");
    assert_eq!(fake.open_streams(), engine::MAX_LANES);
    task.abort();
}

// covers UP-31: a one-off read of a namespace-limited list nobody subscribes to gets every
// lane's current rows, and leaves the list's state (what status displays show) as it was.
#[tokio::test(start_paused = true)]
async fn a_peek_of_a_namespace_limited_list_reads_every_lane() {
    let fake = Fake::new();
    for _ in 0..10 {
        fake.list_error("pods", forbidden());
    }
    fake.list(
        "pods/a",
        pod_table(&[("u1", "a", "x", "Running")], true, "10"),
    );
    fake.list(
        "pods/b",
        pod_table(&[("u2", "b", "y", "Running")], true, "20"),
    );
    let (_scope_tx, scope) = tokio::sync::watch::channel::<Arc<[String]>>(Arc::from(vec![
        "a".to_owned(),
        "b".to_owned(),
    ]));
    let hub = Arc::new(Hub::new("c".into(), pods().id()));
    let epoch = hub.take_over(KindSnapshot::default());
    let engine = engine::Engine::new(
        "c".into(),
        pods(),
        fake.clone(),
        hub.clone(),
        epoch,
        config(),
        Arc::new(tokio::sync::Semaphore::new(4)),
    )
    .with_scope(Some(scope));
    let task = tokio::spawn(engine.run(Feed::Watch));
    tokio::time::timeout(Duration::from_secs(30), async {
        while hub.state() != SyncState::Synced {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("both namespaces list");
    assert_eq!(hub.listeners(), 0);

    let answer = tokio::time::timeout(Duration::from_secs(1), hub.peek())
        .await
        .expect("answered")
        .expect("answered");
    assert_eq!(names(&answer), ["x", "y"], "both namespaces' rows");
    assert_eq!(answer.state, SyncState::Synced);
    assert_eq!(hub.state(), SyncState::Synced);
    tokio::time::sleep(Duration::from_secs(20)).await;
    assert_eq!(
        hub.state(),
        SyncState::Synced,
        "the read left the state alone"
    );
    assert!(hub.latest().rows.is_empty(), "nothing published");
    task.abort();
}

// covers UP-27
#[tokio::test(start_paused = true)]
async fn a_namespace_limited_list_goes_back_to_all_namespaces_when_allowed_again() {
    let fake = Fake::new();
    // Refused long enough to be believed (an authorizer that took its time after a restart).
    for _ in 0..4 {
        fake.list_error("pods", forbidden());
    }
    fake.list(
        "pods",
        pod_table(
            &[("u1", "a", "x", "Running"), ("u2", "b", "y", "Running")],
            true,
            "10",
        ),
    );
    fake.list(
        "pods/a",
        pod_table(&[("u1", "a", "x", "Running")], true, "5"),
    );
    let (_scope_tx, scope) =
        tokio::sync::watch::channel::<Arc<[String]>>(Arc::from(vec!["a".to_owned()]));
    let (task, mut rx, _) = start_engine_with(&fake, pods(), Feed::Watch, Some(scope));
    let snap = until(&mut rx, |s| {
        s.state == SyncState::Synced && s.limited_to.is_some()
    })
    .await;
    assert_eq!(names(&snap), ["x"]);
    // The all-namespaces list is tried again after a while (30 s plus up to 25% jitter), and
    // taken back once it works.
    let snap = until_within(&mut rx, Duration::from_secs(45), |s| {
        s.state == SyncState::Synced && s.limited_to.is_none()
    })
    .await;
    assert_eq!(names(&snap), ["x", "y"]);
    assert_eq!(fake.open_streams(), 1, "the lane stopped");
    task.abort();
}

// covers UP-20
#[tokio::test(start_paused = true)]
async fn streaming_list_is_used_when_supported() {
    let fake = Fake::new();
    fake.streaming.store(true, Ordering::SeqCst);
    let (task, mut rx) = start_engine(&fake, pods(), Feed::Watch);
    tokio::time::timeout(Duration::from_secs(5), async {
        while fake.sender("pods").is_none() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap();
    let tx = fake.sender("pods").unwrap();
    tx.send(event("ADDED", pod("u1", "a", "Running", "5", true)))
        .unwrap();
    tx.send(event("ADDED", pod("u2", "b", "Running", "6", false)))
        .unwrap();
    // Nothing is shown before the end marker.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(rx.borrow().rows.is_empty());
    tx.send(event(
        "BOOKMARK",
        json!({"kind":"Table","metadata":{"resourceVersion":"7"},"columnDefinitions":null,
               "rows":[{"cells":[],"object":{"metadata":{"resourceVersion":"7",
               "annotations":{"k8s.io/initial-events-end":"true"}}}}]}),
    ))
    .unwrap();
    let snap = until(&mut rx, |s| s.state == SyncState::Synced).await;
    assert_eq!(names(&snap), ["a", "b"]);
    assert_eq!(fake.list_calls("pods"), 0);
    assert!(fake.watch_requests("pods")[0].initial_events);
    // The same stream keeps delivering changes.
    tx.send(event("DELETED", pod("u1", "a", "Running", "8", false)))
        .unwrap();
    until(&mut rx, |s| names(s) == ["b"]).await;
    task.abort();

    // A server that rejects streaming lists: list + watch, and not asked again.
    let fake = Fake::new();
    fake.streaming.store(true, Ordering::SeqCst);
    fake.script(
        "pods",
        WatchScript::Fail(FetchError::Invalid("sendInitialEvents is forbidden".into())),
    );
    fake.list(
        "pods",
        pod_table(&[("u1", "demo", "a", "Running")], true, "10"),
    );
    let (task, mut rx) = start_engine(&fake, pods(), Feed::Watch);
    until(&mut rx, |s| s.state == SyncState::Synced).await;
    assert!(!fake.streaming_lists());
    assert_eq!(fake.list_calls("pods"), 1);
    task.abort();
}

// covers UP-22
#[tokio::test(start_paused = true)]
async fn an_empty_streaming_list_still_learns_its_columns() {
    let fake = Fake::new();
    fake.streaming.store(true, Ordering::SeqCst);
    // The probe list: no rows, but column definitions.
    fake.list("pods", pod_table(&[], true, "7"));
    let (task, mut rx) = start_engine(&fake, pods(), Feed::Watch);
    tokio::time::timeout(Duration::from_secs(5), async {
        while fake.sender("pods").is_none() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap();
    let tx = fake.sender("pods").unwrap();
    // The first (and only) initial event is the end bookmark, without columns.
    tx.send(event(
        "BOOKMARK",
        json!({"kind":"Table","metadata":{"resourceVersion":"7"},"columnDefinitions":null,
               "rows":[{"cells":[],"object":{"metadata":{"resourceVersion":"7",
               "annotations":{"k8s.io/initial-events-end":"true"}}}}]}),
    ))
    .unwrap();
    let snap = until(&mut rx, |s| s.state == SyncState::Synced).await;
    assert_eq!(snap.columns.len(), 7, "server columns, not the fallback");
    // A later object arrives without definitions and still maps onto the columns.
    tx.send(event("ADDED", pod("u1", "a", "Running", "8", false)))
        .unwrap();
    let snap = until(&mut rx, |s| s.rows.len() == 1).await;
    assert_eq!(snap.rows[0].cell_text(3, 0), "Running");
    task.abort();
}

// covers UP-26
#[tokio::test(start_paused = true)]
async fn bursts_are_coalesced_to_one_snapshot_per_interval() {
    let fake = Fake::new();
    fake.list("pods", pod_table(&[], true, "1"));
    let (task, mut rx) = start_engine(&fake, pods(), Feed::Watch);
    until(&mut rx, |s| s.state == SyncState::Synced).await;
    let tx = fake.sender("pods").unwrap();
    rx.borrow_and_update();

    // A reader that wakes for every change notification, like the UI task.
    let counter = Arc::new(AtomicUsize::new(0));
    let reader = {
        let counter = counter.clone();
        let mut rx = rx.clone();
        tokio::spawn(async move {
            while rx.changed().await.is_ok() {
                rx.borrow_and_update();
                counter.fetch_add(1, Ordering::SeqCst);
            }
        })
    };
    // 1000 events over one second (a 200-pod scale-down is ~330).
    let n = 1000;
    let span = Duration::from_secs(1);
    let started = tokio::time::Instant::now();
    for i in 0..n {
        let uid = format!("u{i}");
        let name = format!("p{i:04}");
        tx.send(event(
            "ADDED",
            pod(&uid, &name, "Running", &format!("{}", i + 2), false),
        ))
        .unwrap();
        tokio::time::sleep(span / n).await;
    }
    let elapsed = started.elapsed();
    until(&mut rx, |s| s.rows.len() == n as usize).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    // The last snapshot may land up to one interval after the last event.
    let bound = (elapsed.as_millis() as u64).div_ceil(100) + 1;
    let notified = counter.load(Ordering::SeqCst) as u64;
    assert!(
        notified <= bound,
        "{notified} UI notifications for {n} events in {elapsed:?} (bound {bound})"
    );
    assert!(
        notified >= 5,
        "updates kept flowing during the burst: {notified}"
    );
    reader.abort();
    task.abort();
}

// covers UP-26
#[tokio::test(start_paused = true)]
async fn nothing_is_built_while_nobody_listens() {
    let fake = Fake::new();
    fake.list(
        "pods",
        pod_table(&[("u1", "demo", "a", "Running")], true, "10"),
    );
    let hub = Arc::new(Hub::new("c".into(), pods().id()));
    let epoch = hub.take_over(KindSnapshot::default());
    let engine = engine::Engine::new(
        "c".into(),
        pods(),
        fake.clone(),
        hub.clone(),
        epoch,
        config(),
        Arc::new(tokio::sync::Semaphore::new(4)),
    );
    let initial = hub.latest().version;
    let task = tokio::spawn(engine.run(Feed::Watch));
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(
        hub.latest().version,
        initial,
        "only the manager's initial snapshot"
    );
    // A subscriber arrives: the held-back state is published at once.
    let mut rx = hub.subscribe();
    hub.wake.notify_one();
    let snap = until(&mut rx, |s| s.state == SyncState::Synced).await;
    assert_eq!(names(&snap), ["a"]);
    task.abort();
}

// covers UP-31: the resource switcher reads a watch's rows from memory. The watch nobody
// subscribes to builds them from its store when woken; nothing is listed or watched again.
#[tokio::test(start_paused = true)]
async fn stored_rows_are_read_without_another_request() {
    let fake = Fake::new();
    fake.list(
        "pods",
        pod_table(
            &[
                ("u1", "demo", "a", "Running"),
                ("u2", "demo", "b", "Running"),
            ],
            true,
            "10",
        ),
    );
    let registry = HubRegistry::default();
    let hub = registry.get_or_create("c", &pods().id());
    let epoch = hub.take_over(KindSnapshot::default());
    let engine = engine::Engine::new(
        "c".into(),
        pods(),
        fake.clone(),
        hub.clone(),
        epoch,
        config(),
        Arc::new(tokio::sync::Semaphore::new(4)),
    );
    let task = tokio::spawn(engine.run(Feed::Watch));
    tokio::time::timeout(Duration::from_secs(5), async {
        while registry.states("c") != [(pods().id(), SyncState::Synced)] {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the watch lists");
    assert_eq!(hub.latest().rows.len(), 0, "nothing published while unread");
    let (lists, watches) = (fake.list_calls("pods"), fake.watch_requests("pods").len());

    let stored = registry.stored("c", Duration::from_secs(1)).await;
    assert_eq!(stored.len(), 1);
    assert_eq!(names(&stored[0]), ["a", "b"]);
    // Read again: built anew (a new version), but the same rows (the same revision).
    let again = registry.stored("c", Duration::from_secs(1)).await;
    assert_ne!(again[0].version, stored[0].version);
    assert_eq!(again[0].revision, stored[0].revision);
    assert!(stored[0].revision > 0);
    assert_eq!(fake.list_calls("pods"), lists, "no list");
    assert_eq!(fake.watch_requests("pods").len(), watches, "no watch");
    assert_eq!(hub.listeners(), 0, "the call let go of the hub");
    // Nothing stays built in the hub: it still holds no rows, as before the read.
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(
        hub.latest().rows.is_empty(),
        "the rows were left in the hub"
    );
    task.abort();
}

fn object_counts(registry: &HubRegistry, cluster: &str) -> Vec<(KindId, usize)> {
    registry
        .object_counts(cluster)
        .into_iter()
        .map(|(kind, count)| (kind, count.objects))
        .collect()
}

// covers UP-57: the navigation reads how many objects each watch holds without a subscriber
// and without another request. The count is in the hub before the state reads Synced, an
// empty first list reads as zero, and later events move it.
#[tokio::test(start_paused = true)]
async fn object_counts_are_read_from_the_watch_without_another_request() {
    let fake = Fake::new();
    fake.list(
        "pods",
        pod_table(
            &[
                ("u1", "demo", "a", "Running"),
                ("u2", "demo", "b", "Running"),
            ],
            true,
            "10",
        ),
    );
    let registry = HubRegistry::default();
    let hub = registry.get_or_create("c", &pods().id());
    let epoch = hub.take_over(KindSnapshot::default());
    let at_synced = Arc::new(Mutex::new(None));
    let seen = at_synced.clone();
    *hub.state_probe.lock().unwrap() = Some(Box::new(move |h: &Hub| {
        if h.state() == SyncState::Synced {
            seen.lock().unwrap().get_or_insert(h.objects());
        }
    }));
    let engine = engine::Engine::new(
        "c".into(),
        pods(),
        fake.clone(),
        hub.clone(),
        epoch,
        config(),
        Arc::new(tokio::sync::Semaphore::new(4)),
    );
    let task = tokio::spawn(engine.run(Feed::Watch));
    tokio::time::timeout(Duration::from_secs(5), async {
        while registry.states("c") != [(pods().id(), SyncState::Synced)] {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the watch lists");
    assert_eq!(*at_synced.lock().unwrap(), Some(2), "counted before Synced");
    let (lists, watches) = (fake.list_calls("pods"), fake.watch_requests("pods").len());
    assert_eq!(object_counts(&registry, "c"), [(pods().id(), 2)]);
    assert_eq!(hub.listeners(), 0);

    fake.sender("pods")
        .unwrap()
        .send(event("DELETED", pod("u1", "demo", "Running", "11", false)))
        .unwrap();
    fake.sender("pods")
        .unwrap()
        .send(event("ADDED", pod("u3", "c", "Running", "12", true)))
        .unwrap();
    fake.sender("pods")
        .unwrap()
        .send(event("ADDED", pod("u4", "d", "Running", "13", true)))
        .unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(object_counts(&registry, "c"), [(pods().id(), 3)]);
    assert!(hub.object_count().ever_had);
    assert_eq!(hub.object_count().limited_to, None);
    assert_eq!(fake.list_calls("pods"), lists, "no list");
    assert_eq!(fake.watch_requests("pods").len(), watches, "no watch");
    task.abort();
}

#[tokio::test(start_paused = true)]
async fn an_empty_first_list_reads_as_synced_with_no_objects() {
    let fake = Fake::new();
    fake.list("pods", pod_table(&[], true, "10"));
    let registry = HubRegistry::default();
    let hub = registry.get_or_create("c", &pods().id());
    let epoch = hub.take_over(KindSnapshot::default());
    let engine = engine::Engine::new(
        "c".into(),
        pods(),
        fake.clone(),
        hub.clone(),
        epoch,
        config(),
        Arc::new(tokio::sync::Semaphore::new(4)),
    );
    let task = tokio::spawn(engine.run(Feed::Watch));
    tokio::time::timeout(Duration::from_secs(5), async {
        while registry.states("c") != [(pods().id(), SyncState::Synced)] {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the watch lists");
    assert_eq!(object_counts(&registry, "c"), [(pods().id(), 0)]);
    task.abort();
}

// A namespace-limited kind counts the objects of the namespaces it lists, summed over its lanes.
#[tokio::test(start_paused = true)]
async fn a_namespace_limited_kind_counts_its_lanes_together() {
    let fake = Fake::new();
    for _ in 0..10 {
        fake.list_error("pods", forbidden());
    }
    fake.list(
        "pods/a",
        pod_table(&[("u1", "a", "x", "Running")], true, "10"),
    );
    fake.list(
        "pods/b",
        pod_table(
            &[("u2", "b", "y", "Running"), ("u3", "b", "z", "Running")],
            true,
            "20",
        ),
    );
    let (_scope_tx, scope) = tokio::sync::watch::channel::<Arc<[String]>>(Arc::from(vec![
        "a".to_owned(),
        "b".to_owned(),
    ]));
    let (task, rx, hub) = start_engine_with(&fake, pods(), Feed::Watch, Some(scope));
    drop(rx);
    tokio::time::timeout(Duration::from_secs(30), async {
        while hub.state() != SyncState::Synced {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the lanes list");
    assert_eq!(hub.objects(), 3);
    let count = hub.object_count();
    assert_eq!(
        count.limited_to.as_deref(),
        Some(&["a".to_owned(), "b".to_owned()][..])
    );
    assert!(count.ever_had);
    task.abort();
}

// ---- watch manager ----------------------------------------------------------------------

fn kinds() -> Vec<KindInfo> {
    vec![
        kind("", "Pod", "pods", true, LW),
        kind("", "ConfigMap", "configmaps", true, LW),
        kind("", "Binding", "bindings", true, &["create"]),
        kind("events.k8s.io", "Event", "events", true, LW),
        kind(
            "metrics.k8s.io",
            "PodMetrics",
            "pods",
            true,
            &["get", "list"],
        ),
        kind(
            "apiextensions.k8s.io",
            "CustomResourceDefinition",
            "customresourcedefinitions",
            false,
            LW,
        ),
    ]
}

fn watches(fake: &Arc<Fake>, hubs: &HubRegistry) -> ClusterWatches {
    let mut w = ClusterWatches::new("c".into(), hubs.clone(), config());
    w.set_source(Some(fake.clone()));
    w.set_kinds(&kinds());
    w
}

fn running(w: &ClusterWatches) -> Vec<(String, Feed)> {
    let mut v: Vec<(String, Feed)> = w
        .running()
        .into_iter()
        .map(|(k, f)| (k.to_string(), f))
        .collect();
    v.sort_by(|a, b| a.0.cmp(&b.0));
    v
}

fn subs(ids: &[KindId]) -> HashSet<KindId> {
    ids.iter().cloned().collect()
}

fn connection_lost() -> FetchError {
    FetchError::Other("the connection dropped".into())
}

/// From now on every list and watch of `plural` fails, and its open stream breaks.
fn lose_connection(fake: &Fake, plural: &str) {
    for _ in 0..2000 {
        fake.list_error(plural, connection_lost());
        fake.script(plural, WatchScript::Fail(connection_lost()));
    }
    if let Some(stream) = fake.sender(plural) {
        let _ = stream.send(Err(connection_lost()));
    }
}

fn is_reconnecting(snapshot: &KindSnapshot) -> bool {
    matches!(snapshot.state, SyncState::Reconnecting { error: Some(_) })
}

// covers UP-27: a view closed and reopened during an outage keeps its rows, marked stale from the
// first snapshot it reads; a kind with no earlier rows says reconnecting and never loading.
#[tokio::test(start_paused = true)]
async fn an_outage_keeps_a_closed_views_rows_until_the_kind_lists_again() {
    const CRDS: &str = "customresourcedefinitions";
    let fake = Fake::new();
    fake.list("pods", pod("u1", "web", "Running", "5", true));
    let hubs = HubRegistry::default();
    let mut w = watches(&fake, &hubs);
    let pods_id = KindId::pods();
    let crds_id = KindId::custom_resource_definitions();
    let open = subs(std::slice::from_ref(&pods_id));
    let (_crd_hub, mut crd_rx) = hubs.subscribe("c", &crds_id);
    let (hub, mut rx) = hubs.subscribe("c", &pods_id);
    assert_eq!(rx.borrow().state, SyncState::Idle, "no outage yet");
    w.reconcile(true, WatchMode::OnView, &open);
    assert_eq!(
        rx.borrow().state,
        SyncState::Loading,
        "a first connect loads"
    );
    until(&mut rx, |s| {
        s.state == SyncState::Synced && s.rows.len() == 1
    })
    .await;
    until(&mut crd_rx, |s| s.state == SyncState::Synced).await;
    tokio::time::sleep(Duration::from_millis(20)).await;

    lose_connection(&fake, "pods");
    lose_connection(&fake, CRDS);
    until(&mut rx, |s| is_reconnecting(s) && s.rows.len() == 1).await;
    until(&mut crd_rx, is_reconnecting).await;

    // The view closes, so its watch stops, and it opens again.
    drop((hub, rx));
    w.reconcile(true, WatchMode::OnView, &subs(&[]));
    let (_hub, mut rx) = hubs.subscribe("c", &pods_id);
    let first = rx.borrow_and_update().clone();
    assert!(is_reconnecting(&first), "{:?}", first.state);
    assert_eq!(first.rows.len(), 1, "the rows are there at once");
    w.reconcile(true, WatchMode::OnView, &open);
    assert!(is_reconnecting(&rx.borrow()));
    assert_eq!(rx.borrow().rows.len(), 1);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let during = rx.borrow().clone();
    assert!(is_reconnecting(&during), "{:?}", during.state);
    assert_eq!(during.rows.len(), 1, "a failed list keeps them");

    // A kind never listed: no rows to keep, and it does not claim to be loading.
    let (_other_hub, other) = hubs.subscribe("c", &KindId::new("", "configmaps"));
    assert!(is_reconnecting(&other.borrow()));
    assert!(other.borrow().rows.is_empty());

    // The server is back with other rows: they replace the kept ones.
    {
        let mut state = fake.state.lock().unwrap();
        state.list_errors.clear();
        state.watches.clear();
        state.lists.insert(
            "pods".into(),
            VecDeque::from([pod("u2", "api", "Running", "9", true)]),
        );
    }
    let back = until(&mut rx, |s| s.state == SyncState::Synced).await;
    assert_eq!(&*back.rows[0].name, "api");
    assert!(hubs.resume("c", &pods_id).is_none(), "the outage is over");
}

// covers UP-27: a watch whose rows went while nobody read them, and which then loses its
// connection, puts them back, so stopping it during the outage keeps them for the next view;
// once the connection is back, they go again (#143).
#[tokio::test(start_paused = true)]
async fn a_watch_nobody_reads_keeps_its_rows_for_an_outage() {
    let fake = Fake::new();
    fake.list("pods", pod("u1", "web", "Running", "5", true));
    let hubs = HubRegistry::default();
    let mut w = watches(&fake, &hubs);
    let pods_id = KindId::pods();
    let (hub, mut rx) = hubs.subscribe("c", &pods_id);
    w.reconcile(
        true,
        WatchMode::OnView,
        &subs(std::slice::from_ref(&pods_id)),
    );
    until(&mut rx, |s| {
        s.state == SyncState::Synced && s.rows.len() == 1
    })
    .await;
    drop(rx);
    hubs.wake_if_unread("c", &pods_id);
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert!(hub.latest().rows.is_empty(), "nobody reads them");

    lose_connection(&fake, "pods");
    for _ in 0..100 {
        if matches!(hub.state(), SyncState::Reconnecting { error: Some(_) }) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(is_reconnecting(&hub.latest()));
    assert_eq!(hub.latest().rows.len(), 1, "put back for the outage");

    // The watch stops during the outage; the kind opens again.
    w.reconcile(true, WatchMode::OnView, &subs(&[]));
    drop(hub);
    let (_hub, rx) = hubs.subscribe("c", &pods_id);
    let first = rx.borrow().clone();
    assert!(is_reconnecting(&first), "{:?}", first.state);
    assert_eq!(first.rows.len(), 1, "the outage kept them");
}

/// Calls `stop` on the hub's state, once, at the first moment another thread could read a lost
/// connection, as the manager stopping the watch right then would.
fn stop_when_outage_shows(
    hub: &Hub,
    mut stop: impl FnMut(&Hub) + Send + 'static,
) -> Arc<AtomicBool> {
    let stopped = Arc::new(AtomicBool::new(false));
    let seen = stopped.clone();
    *hub.state_probe.lock().unwrap() = Some(Box::new(move |hub: &Hub| {
        if matches!(hub.state(), SyncState::Reconnecting { error: Some(_) })
            && !seen.swap(true, Ordering::SeqCst)
        {
            stop(hub);
        }
    }));
    stopped
}

/// Waits (in paused time) until `flag` is set.
async fn until_set(flag: &AtomicBool) {
    for _ in 0..1000 {
        if flag.load(Ordering::SeqCst) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("never set");
}

// covers UP-27: a watch that let its rows go records a lost connection and puts the rows back
// in one step, so a stop at the very moment the outage shows keeps them for the next view
// (#143).
#[tokio::test(start_paused = true)]
async fn a_stop_as_the_outage_shows_keeps_the_rows_let_go() {
    let fake = Fake::new();
    fake.list("pods", pod("u1", "web", "Running", "5", true));
    let (task, mut rx, hub) = start_engine_with(&fake, pods(), Feed::Watch, None);
    until(&mut rx, |s| {
        s.state == SyncState::Synced && s.rows.len() == 1
    })
    .await;
    drop(rx);
    hub.wake.notify_one();
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert!(hub.is_unread());

    let hubs = HubRegistry::default();
    let kept = hubs.clone();
    let stopped = stop_when_outage_shows(&hub, move |hub| {
        kept.keep_for_outage("c", &KindId::pods(), hub);
    });
    lose_connection(&fake, "pods");
    until_set(&stopped).await;
    let resume = hubs.resume("c", &KindId::pods()).expect("in an outage");
    assert_eq!(resume.rows.map(|r| r.rows.len()), Some(1), "kept");
    task.abort();
}

// covers UP-27: a namespace-limited list nobody reads, one of whose namespaces loses its
// connection while the other still stands in for its rows, never makes the first namespace's
// rows alone its list: not for the next subscriber, nor for a stop during the outage. The next
// subscriber's first read has both namespaces (#143).
#[tokio::test(start_paused = true)]
async fn a_merged_list_never_shows_one_lanes_rows_as_the_outage() {
    let fake = Fake::new();
    for _ in 0..10 {
        fake.list_error("pods", forbidden());
    }
    fake.list(
        "pods/a",
        pod_table(&[("u1", "a", "x", "Running")], true, "10"),
    );
    fake.list(
        "pods/b",
        pod_table(&[("u2", "b", "y", "Running")], true, "10"),
    );
    let (_scope_tx, scope) = tokio::sync::watch::channel::<Arc<[String]>>(Arc::from(vec![
        "a".to_owned(),
        "b".to_owned(),
    ]));
    let (task, mut rx, hub) = start_engine_with(&fake, pods(), Feed::Watch, Some(scope));
    until(&mut rx, |s| names(s) == ["x", "y"]).await;
    drop(rx);
    hub.wake.notify_one();
    tokio::time::sleep(config().publish_interval * 2).await;
    assert!(hub.is_unread(), "the merged rows went");

    let hubs = HubRegistry::default();
    let kept = hubs.clone();
    let stopped = stop_when_outage_shows(&hub, move |hub| {
        kept.keep_for_outage("c", &KindId::pods(), hub);
    });
    lose_connection(&fake, "pods/a");
    until_set(&stopped).await;
    let resume = hubs.resume("c", &KindId::pods()).expect("in an outage");
    assert!(
        resume.rows.is_none(),
        "no partial list kept: {:?}",
        resume.rows
    );
    let latest = hub.latest();
    assert!(latest.stand_in && latest.rows.is_empty(), "{latest:?}");

    let mut rx = hub.subscribe_current();
    assert!(!rx.has_changed().unwrap(), "nothing to read yet");
    hub.wake.notify_one();
    rx.changed().await.unwrap();
    let first = rx.borrow_and_update().clone();
    assert_eq!(names(&first), ["x", "y"]);
    assert!(is_reconnecting(&first), "{:?}", first.state);
    task.abort();
}

// covers UP-27: rows from one connection never show on the next, and a synced kind ends it.
#[tokio::test]
async fn what_an_outage_kept_goes_with_the_connection_or_a_synced_kind() {
    let hubs = HubRegistry::default();
    let pods_id = KindId::pods();
    let keep = |state: SyncState| {
        let hub = hubs.get_or_create("c", &pods_id);
        let mut store = crate::store::Store::new(true);
        let page = serde_json::from_value(pod("u1", "web", "Running", "5", true)).unwrap();
        store.apply(page, false, 0);
        hub.take_over(store.snapshot(KindSnapshot::empty("c".into(), pods_id.clone(), state)));
        hubs.keep_for_outage("c", &pods_id, &hub);
        hub
    };
    let down = SyncState::Reconnecting {
        error: Some("dropped".into()),
    };
    let hub = keep(down.clone());
    hub.take_over(KindSnapshot::empty(
        "c".into(),
        pods_id.clone(),
        SyncState::Idle,
    ));
    assert!(hubs.resume("c", &pods_id).is_some_and(|r| r.rows.is_some()));

    keep(down.clone());
    hubs.forget_outage("c");
    hub.take_over(KindSnapshot::empty(
        "c".into(),
        pods_id.clone(),
        SyncState::Idle,
    ));
    assert!(hubs.resume("c", &pods_id).is_none(), "a new connection");

    keep(down);
    hub.take_over(KindSnapshot::empty(
        "c".into(),
        pods_id.clone(),
        SyncState::Synced,
    ));
    hub.take_over(KindSnapshot::empty(
        "c".into(),
        pods_id.clone(),
        SyncState::Idle,
    ));
    assert!(hubs.resume("c", &pods_id).is_none(), "listed again");
}

/// A hub for pods holding one row in `state`.
fn hub_with_row(hubs: &HubRegistry, state: SyncState) -> Arc<Hub> {
    let hub = hubs.get_or_create("c", &KindId::pods());
    let mut store = crate::store::Store::new(true);
    let page = serde_json::from_value(pod("u1", "web", "Running", "5", true)).unwrap();
    store.apply(page, false, 0);
    hub.take_over(store.snapshot(KindSnapshot::empty("c".into(), KindId::pods(), state)));
    hub
}

fn idle(kind: KindId) -> KindSnapshot {
    KindSnapshot::empty("c".into(), kind, SyncState::Idle)
}

fn down() -> SyncState {
    SyncState::Reconnecting {
        error: Some("dropped".into()),
    }
}

// covers UP-27: rows already shown to a subscriber go with the connection, the cluster going
// cold, or the kind's resource changing.
#[tokio::test]
async fn rows_shown_from_an_outage_are_taken_back() {
    let clears: [fn(&HubRegistry); 3] = [
        |hubs| hubs.forget_outage("c"),
        |hubs| hubs.release_kept_rows("c"),
        |hubs| hubs.forget_kept("c", &KindId::pods()),
    ];
    for clear in clears {
        let hubs = HubRegistry::default();
        let hub = hub_with_row(&hubs, down());
        hubs.keep_for_outage("c", &KindId::pods(), &hub);
        hub.take_over(idle(KindId::pods()));
        let (_hub, rx) = hubs.subscribe("c", &KindId::pods());
        assert_eq!(rx.borrow().rows.len(), 1, "shown from the outage");
        clear(&hubs);
        assert!(rx.borrow().rows.is_empty());
        assert_eq!(rx.borrow().state, SyncState::Idle);
        assert!(
            hubs.resume("c", &KindId::pods())
                .is_none_or(|r| r.rows.is_none())
        );
    }
}

// covers UP-27: a quiet watch that has not noticed the drop does not cost a failed kind its rows.
#[tokio::test]
async fn a_quiet_synced_kind_does_not_veto_the_rows_of_a_failed_one() {
    let hubs = HubRegistry::default();
    let crds = hubs.get_or_create("c", &KindId::custom_resource_definitions());
    crds.take_over(KindSnapshot::empty(
        "c".into(),
        KindId::custom_resource_definitions(),
        SyncState::Synced,
    ));
    let hub = hub_with_row(&hubs, down());
    hubs.keep_for_outage("c", &KindId::pods(), &hub);
    hub.take_over(idle(KindId::pods()));
    let (_hub, rx) = hubs.subscribe("c", &KindId::pods());
    assert_eq!(rx.borrow().state, down());
    assert_eq!(rx.borrow().rows.len(), 1);
    let resume = hubs.resume("c", &KindId::pods()).expect("kept");
    assert!(resume.rows.is_some());
}

// covers UP-27: discovery serving a closed kind from another resource drops its kept rows.
#[tokio::test]
async fn a_changed_resource_drops_the_rows_kept_for_it() {
    let fake = Fake::new();
    let hubs = HubRegistry::default();
    let mut w = watches(&fake, &hubs);
    let hub = hub_with_row(&hubs, down());
    hubs.keep_for_outage("c", &KindId::pods(), &hub);
    hub.take_over(idle(KindId::pods()));

    w.set_kinds(&kinds());
    assert!(
        hubs.resume("c", &KindId::pods())
            .is_some_and(|r| r.rows.is_some())
    );

    hubs.keep_for_outage("c", &KindId::pods(), &hub_with_row(&hubs, down()));
    hub.take_over(idle(KindId::pods()));
    let mut moved = kinds();
    moved[0].resource.version = "v2".into();
    w.set_kinds(&moved);
    assert!(
        hubs.resume("c", &KindId::pods())
            .is_none_or(|r| r.rows.is_none())
    );
}

// covers UP-24, UP-27: a cluster switched away from keeps no rows, only that it was down.
#[tokio::test]
async fn a_cold_cluster_keeps_no_rows() {
    let fake = Fake::new();
    let hubs = HubRegistry::default();
    let mut w = watches(&fake, &hubs);
    let hub = hub_with_row(&hubs, down());
    hubs.keep_for_outage("c", &KindId::pods(), &hub);
    hub.take_over(idle(KindId::pods()));
    w.reconcile(false, WatchMode::OnView, &subs(&[]));
    let resume = hubs.resume("c", &KindId::pods()).expect("still down");
    assert!(resume.rows.is_none());
    assert_eq!(resume.state, down());
}

// covers UP-25
#[tokio::test]
async fn watch_mode_transitions() {
    let fake = Fake::new();
    let hubs = HubRegistry::default();
    let mut w = watches(&fake, &hubs);
    let none = subs(&[]);
    let crds = (
        "customresourcedefinitions.apiextensions.k8s.io".to_owned(),
        Feed::Watch,
    );

    w.reconcile(true, WatchMode::All, &none);
    assert_eq!(
        running(&w),
        [
            ("configmaps".to_owned(), Feed::Watch),
            crds.clone(),
            ("pods".to_owned(), Feed::Watch),
        ],
        "All: every listable+watchable kind except duplicates; metrics are not watched"
    );

    w.reconcile(true, WatchMode::OnView, &none);
    assert_eq!(
        running(&w),
        std::slice::from_ref(&crds),
        "On view: only the CRD list for discovery"
    );

    let metrics = KindId::new("metrics.k8s.io", "pods");
    let open = subs(&[KindId::pods(), metrics.clone()]);
    w.reconcile(true, WatchMode::OnView, &open);
    assert_eq!(
        running(&w),
        [
            crds.clone(),
            ("pods".to_owned(), Feed::Watch),
            ("pods.metrics.k8s.io".to_owned(), Feed::Poll)
        ]
    );

    w.reconcile(true, WatchMode::All, &open);
    assert_eq!(
        running(&w).len(),
        4,
        "subscribed metrics stay polled in All mode"
    );

    // Closing the last view of a kind in On view mode stops it and drops its rows.
    w.reconcile(
        true,
        WatchMode::OnView,
        &subs(std::slice::from_ref(&metrics)),
    );
    assert!(!w.running().contains_key(&KindId::pods()));
    let pods_hub = hubs.get_or_create("c", &KindId::pods());
    assert_eq!(pods_hub.latest().state, SyncState::Idle);
    assert!(pods_hub.latest().rows.is_empty());

    // A subscription to a kind the cluster does not serve says so.
    let missing = KindId::new("example.com", "widgets");
    let (_hub, rx) = hubs.subscribe("c", &missing);
    w.reconcile(
        true,
        WatchMode::OnView,
        &subs(std::slice::from_ref(&missing)),
    );
    assert_eq!(rx.borrow().state, SyncState::Unavailable);
}

// covers UP-24
#[tokio::test]
async fn deactivating_stops_every_watch_and_reactivating_relists() {
    let fake = Fake::new();
    fake.list(
        "pods",
        pod_table(&[("u1", "demo", "a", "Running")], true, "10"),
    );
    let hubs = HubRegistry::default();
    let mut w = watches(&fake, &hubs);
    let (_hub, mut rx) = hubs.subscribe("c", &KindId::pods());
    let open = subs(&[KindId::pods()]);
    w.reconcile(true, WatchMode::All, &open);
    until(&mut rx, |s| s.state == SyncState::Synced).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while fake.open_streams() < 3 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("pods, configmaps and CRDs are watched");

    w.reconcile(false, WatchMode::All, &open);
    assert!(w.running().is_empty());
    let snap = until(&mut rx, |s| s.state == SyncState::Idle).await;
    assert!(
        snap.rows.is_empty(),
        "no stale rows from an inactive cluster"
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        while fake.open_streams() > 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("every watch stream closed");

    w.reconcile(true, WatchMode::All, &open);
    until(&mut rx, |s| s.state == SyncState::Synced).await;
    assert_eq!(fake.list_calls("pods"), 2, "a fresh list on reactivation");

    // A changed connection (new client) also restarts everything.
    w.set_source(None);
    assert!(w.running().is_empty());
}

#[tokio::test(start_paused = true)]
async fn in_stream_refusals_fall_back_to_polling() {
    let fake = Fake::new();
    let (task, mut rx, hub) = start_engine_with(&fake, pods(), Feed::Watch, None);
    until(&mut rx, |s| s.state.is_current()).await;
    for i in 1..=4 {
        tokio::time::timeout(Duration::from_secs(10), async {
            while fake.watch_requests("pods").len() < i {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .unwrap();
        fake.sender("pods")
            .unwrap()
            .send(event(
                "ERROR",
                json!({"kind":"Status","code":403,"message":"forbidden"}),
            ))
            .unwrap();
    }
    until(&mut rx, |s| s.feed == Feed::Poll).await;
    assert_eq!(hub.feed(), Feed::Poll);
    task.abort();
}

#[tokio::test(start_paused = true)]
async fn short_empty_watches_force_a_fresh_list() {
    let fake = Fake::new();
    fake.list("pods", pod("u1", "old", "Running", "1", true));
    fake.list("pods", pod("u2", "new", "Running", "2", true));
    let (task, mut rx) = start_engine(&fake, pods(), Feed::Watch);
    until(&mut rx, |s| s.state.is_current() && names(s) == ["old"]).await;
    fake.state.lock().unwrap().senders.clear();
    until(&mut rx, |s| s.state.is_current() && names(s) == ["new"]).await;
    assert_eq!(fake.watch_requests("pods")[1].resource_version, "2");
    task.abort();
}

#[tokio::test(start_paused = true)]
async fn a_stalled_poll_stops_being_current() {
    let fake = Fake::new();
    let (task, mut rx) = start_engine(&fake, pods(), Feed::Poll);
    until(&mut rx, |s| s.state.is_current()).await;
    fake.state.lock().unwrap().list_delay = Duration::from_secs(3600);
    until_within(&mut rx, Duration::from_secs(40), |s| {
        matches!(s.state, SyncState::Reconnecting { .. })
    })
    .await;
    assert!(fake.list_calls("pods") >= 2);
    task.abort();
}

#[tokio::test(start_paused = true)]
async fn a_short_streaming_list_resumes_without_resetting_empty_watch_backoff() {
    let fake = Fake::new();
    fake.streaming.store(true, Ordering::SeqCst);
    fake.list("pods", pod_table(&[], true, "7"));
    let (task, _rx) = start_engine(&fake, pods(), Feed::Watch);
    let fake_ref = &fake;
    let wait = |n| async move {
        tokio::time::timeout(Duration::from_secs(2), async {
            while fake_ref.watch_requests("pods").len() < n {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap();
    };
    wait(1).await;
    for cycle in 0..3 {
        assert!(fake.watch_requests("pods")[cycle * 2].initial_events);
        fake.sender("pods")
            .unwrap()
            .send(event(
                "BOOKMARK",
                json!({
                    "kind":"Table","metadata":{"resourceVersion":"7"},
                    "rows":[{"cells":[],"object":{"metadata":{
                        "annotations":{"k8s.io/initial-events-end":"true"}}}}]
                }),
            ))
            .unwrap();
        fake.state.lock().unwrap().senders.clear();
        wait(cycle * 2 + 2).await;
        assert_eq!(
            fake.watch_requests("pods")[cycle * 2 + 1].resource_version,
            "7"
        );
        let closed = tokio::time::Instant::now();
        fake.state.lock().unwrap().senders.clear();
        wait(cycle * 2 + 3).await;
        assert!(closed.elapsed() >= Duration::from_millis(10 << cycle));
    }
    task.abort();
}
